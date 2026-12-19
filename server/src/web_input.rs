use crate::auth::{ct_eq, fill_csprng, hmac_sha256, Token};
use crate::backend::AndroidBackend;
use crate::panel::{build_status_json, execute_action, json_escape, PanelContext};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_TEXT_BYTES: usize = 4096;
const MAX_HTTP_CONNS: usize = 32;
const MAX_WEB_SESSIONS: usize = 64;
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

fn require_loopback_listener(bind_addr: &str) -> std::io::Result<()> {
    let parsed: SocketAddr = bind_addr.parse().map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid web bind address")
    })?;
    if !matches!(parsed.ip(), IpAddr::V4(v4) if v4.is_loopback()) &&
       !matches!(parsed.ip(), IpAddr::V6(v6) if v6.is_loopback()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "web input server must bind to loopback; use a TLS reverse proxy for LAN access",
        ));
    }
    Ok(())
}

fn hex_encode_32(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Domain-separated web authentication secret derived from the master token (`HMAC-SHA256(token, "INK1-WEB-AUTH")`).
pub fn derive_web_auth_hex(token: &Token) -> String {
    hex_encode_32(&hmac_sha256(token.as_bytes(), b"INK1-WEB-AUTH"))
}

struct WebSecrets {
    master_hex: String,
    web_hex: String,
    sessions: Mutex<HashMap<String, Instant>>,
}

impl WebSecrets {
    fn new(token: &Token) -> Self {
        Self {
            master_hex: hex_encode_32(token.as_bytes()),
            web_hex: derive_web_auth_hex(token),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn verify_token_str(&self, candidate: &str) -> bool {
        ct_eq(candidate.as_bytes(), self.web_hex.as_bytes())
            || ct_eq(candidate.as_bytes(), self.master_hex.as_bytes())
    }

    fn issue_session_cookie(&self) -> Option<String> {
        let mut raw = [0u8; 32];
        fill_csprng(&mut raw).ok()?;
        let sid = hex_encode_32(&raw);
        let now = Instant::now();
        let mut g = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|_, &mut ts| now.duration_since(ts) < SESSION_TTL);
        if g.len() >= MAX_WEB_SESSIONS {
            if let Some(oldest) = g.iter().min_by_key(|(_, &t)| t).map(|(k, _)| k.clone()) {
                g.remove(&oldest);
            }
        }
        g.insert(sid.clone(), now);
        Some(sid)
    }

    fn verify_session_cookie(&self, candidate: &str) -> bool {
        let now = Instant::now();
        let g = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        g.iter().any(|(sid, &ts)| {
            now.duration_since(ts) < SESSION_TTL && ct_eq(candidate.as_bytes(), sid.as_bytes())
        })
    }
}

struct ConnGuard(Arc<AtomicUsize>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Lightweight authenticated HTTP companion input server.
/// Defaults to `127.0.0.1:8765` (loopback). Requires Bearer token or HttpOnly SameSite=Strict cookie,
/// checks Origin/Host on POST, enforces 4KB max body and 10 req/s rate limit.
pub fn run_web_input_server(
    bind_addr: &str,
    token: Token,
    backend: Arc<dyn AndroidBackend>,
) -> std::io::Result<()> {
    run_web_input_server_with_panel(bind_addr, token, backend, None)
}

pub fn run_web_input_server_with_panel(
    bind_addr: &str,
    token: Token,
    backend: Arc<dyn AndroidBackend>,
    panel: Option<Arc<PanelContext>>,
) -> std::io::Result<()> {
    run_web_input_server_stoppable(
        bind_addr,
        token,
        backend,
        panel,
        Arc::new(AtomicBool::new(false)),
    )
}

pub fn run_web_input_server_stoppable(
    bind_addr: &str,
    token: Token,
    backend: Arc<dyn AndroidBackend>,
    panel: Option<Arc<PanelContext>>,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    require_loopback_listener(bind_addr)?;
    let listener = TcpListener::bind(bind_addr)?;
    listener.set_nonblocking(true)?;
    let secrets = Arc::new(WebSecrets::new(&token));
    let rate_map: Arc<Mutex<HashMap<String, (Instant, u32)>>> = Arc::new(Mutex::new(HashMap::new()));
    let active_conns = Arc::new(AtomicUsize::new(0));

    while !stop.load(Ordering::Relaxed) {
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        if active_conns.fetch_add(1, Ordering::AcqRel) >= MAX_HTTP_CONNS {
            active_conns.fetch_sub(1, Ordering::AcqRel);
            let _ = send_resp(&mut stream, "503 Service Unavailable", "text/plain", "", "server busy");
            continue;
        }
        let peer_ip = stream
            .peer_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let sec = Arc::clone(&secrets);
        let be = Arc::clone(&backend);
        let rm = Arc::clone(&rate_map);
        let pc = panel.clone();
        let ac = Arc::clone(&active_conns);
        std::thread::spawn(move || {
            let _guard = ConnGuard(ac);
            let _ = handle_http(&mut stream, &peer_ip, &sec, be.as_ref(), pc.as_ref(), &rm);
        });
    }
    Ok(())
}

fn check_rate(rm: &Mutex<HashMap<String, (Instant, u32)>>, ip: &str) -> bool {
    let mut g = rm.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if g.len() >= 256 && !g.contains_key(ip) {
        g.retain(|_, &mut (t, _)| now.duration_since(t) < Duration::from_secs(2));
        if g.len() >= 256 {
            if let Some(oldest) = g.iter().min_by_key(|(_, &(t, _))| t).map(|(k, _)| k.clone()) {
                g.remove(&oldest);
            }
        }
    }
    let e = g.entry(ip.to_string()).or_insert((now, 0));
    if now.duration_since(e.0) >= Duration::from_secs(1) {
        *e = (now, 0);
    }
    if e.1 >= 10 {
        return false;
    }
    e.1 += 1;
    true
}

fn send_resp(stream: &mut TcpStream, status: &str, content_type: &str, extra_hdr: &str, body: &str) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n{}\r\n{}",
        status,
        content_type,
        body.len(),
        extra_hdr,
        body
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn check_post_csrf(bearer_ok: bool, origin_hdr: &str, host_hdr: &str, sec_fetch_site: &str) -> bool {
    if sec_fetch_site.eq_ignore_ascii_case("cross-site") {
        return false;
    }
    if !origin_hdr.is_empty() {
        let origin_host = origin_hdr
            .strip_prefix("http://")
            .or_else(|| origin_hdr.strip_prefix("https://"))
            .unwrap_or(origin_hdr)
            .trim_end_matches('/');
        if host_hdr.is_empty() || origin_host != host_hdr {
            return false;
        }
    } else if !bearer_ok {
        // Cookie-authenticated POST MUST include a matching Origin header
        return false;
    }
    true
}

fn handle_http(
    stream: &mut TcpStream,
    peer_ip: &str,
    secrets: &WebSecrets,
    backend: &dyn AndroidBackend,
    panel: Option<&Arc<PanelContext>>,
    rm: &Mutex<HashMap<String, (Instant, u32)>>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    if !check_rate(rm, peer_ip) {
        return send_resp(stream, "429 Too Many Requests", "text/plain", "", "rate limited");
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let mut hdr_end: Option<usize> = None;
    let mut content_len: usize = 0;

    loop {
        if Instant::now() >= deadline {
            return send_resp(stream, "408 Request Timeout", "text/plain", "", "timeout");
        }
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                continue;
            }
            Err(e) => return Err(e),
        };
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() > 8192 + MAX_TEXT_BYTES {
            return send_resp(stream, "413 Payload Too Large", "application/json", "", "{\"error\":\"too large\"}");
        }
        if hdr_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                hdr_end = Some(pos + 4);
                let head_str = String::from_utf8_lossy(&raw[..pos]);
                let mut seen_cl: Option<usize> = None;
                for line in head_str.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            let parsed = match v.trim().parse::<usize>() {
                                Ok(n) => n,
                                Err(_) => {
                                    return send_resp(stream, "400 Bad Request", "application/json", "", "{\"error\":\"invalid content-length\"}");
                                }
                            };
                            if let Some(prev) = seen_cl {
                                if prev != parsed {
                                    return send_resp(stream, "400 Bad Request", "application/json", "", "{\"error\":\"conflicting content-length\"}");
                                }
                            }
                            seen_cl = Some(parsed);
                            content_len = parsed;
                            if content_len > MAX_TEXT_BYTES {
                                return send_resp(stream, "413 Payload Too Large", "application/json", "", "{\"error\":\"too large\"}");
                            }
                        }
                    }
                }
            }
        }
        if let Some(he) = hdr_end {
            if raw.len() >= he + content_len {
                break;
            }
        }
    }
    let he = match hdr_end {
        Some(v) => v,
        None => return Ok(()),
    };
    if raw.len() < he + content_len {
        return send_resp(stream, "400 Bad Request", "application/json", "", "{\"error\":\"truncated body\"}");
    }
    let head = String::from_utf8_lossy(&raw[..he - 4]).into_owned();
    let body = String::from_utf8_lossy(&raw[he..he + content_len]).into_owned();

    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or("");
    let mut rl = req_line.split_whitespace();
    let method = rl.next().unwrap_or("");
    let path = rl.next().unwrap_or("/");

    let mut auth_hdr = String::new();
    let mut cookie_hdr = String::new();
    let mut origin_hdr = String::new();
    let mut host_hdr = String::new();
    let mut sec_fetch_site = String::new();
    let mut seen_host = false;
    let mut seen_origin = false;

    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vv = v.trim();
            match kl.as_str() {
                "authorization" => auth_hdr = vv.to_string(),
                "cookie" => cookie_hdr = vv.to_string(),
                "origin" => {
                    if seen_origin {
                        return send_resp(stream, "400 Bad Request", "application/json", "", "{\"error\":\"duplicate origin\"}");
                    }
                    seen_origin = true;
                    origin_hdr = vv.to_string();
                }
                "host" => {
                    if seen_host {
                        return send_resp(stream, "400 Bad Request", "application/json", "", "{\"error\":\"duplicate host\"}");
                    }
                    seen_host = true;
                    host_hdr = vv.to_string();
                }
                "sec-fetch-site" => sec_fetch_site = vv.to_string(),
                _ => {}
            }
        }
    }

    // Reject WebSocket upgrades explicitly (unsupported surface)
    if head.to_ascii_lowercase().contains("upgrade: websocket") {
        return send_resp(stream, "403 Forbidden", "text/plain", "", "websocket disabled");
    }

    let bearer_ok = auth_hdr
        .strip_prefix("Bearer ")
        .map(|t| secrets.verify_token_str(t))
        .unwrap_or(false);
    let cookie_ok = cookie_hdr
        .split(';')
        .filter_map(|c| c.trim().strip_prefix("inkcast_sid="))
        .any(|t| secrets.verify_session_cookie(t));

    if method == "GET" && path == "/health" {
        if !bearer_ok && !cookie_ok {
            return send_resp(stream, "401 Unauthorized", "application/json", "", "{\"error\":\"unauthorized\"}");
        }
        let j = format!("{{\"status\":\"ok\",\"backend\":\"{}\"}}", json_escape(backend.backend_name()));
        return send_resp(stream, "200 OK", "application/json", "", &j);
    }

    if method == "GET" && (path == "/" || path.starts_with("/?token=")) {
        if let Some(qtok) = path.strip_prefix("/?token=") {
            if secrets.verify_token_str(qtok) {
                let Some(sid) = secrets.issue_session_cookie() else {
                    return send_resp(stream, "500 Internal Server Error", "text/plain", "", "rng error");
                };
                // Issue opaque random session cookie (NEVER raw master token) & 303 redirect to clear URL bar
                let extra = format!(
                    "Set-Cookie: inkcast_sid={}; HttpOnly; SameSite=Strict; Path=/\r\nLocation: /\r\n",
                    sid
                );
                return send_resp(stream, "303 See Other", "text/plain; charset=utf-8", &extra, "Redirecting...");
            }
            return send_resp(stream, "401 Unauthorized", "text/plain", "", "invalid token");
        }
        if !bearer_ok && !cookie_ok {
            return send_resp(stream, "401 Unauthorized", "text/plain", "", "Unauthorized: supply Bearer token or /?token=...");
        }
        return send_resp(stream, "200 OK", "text/html; charset=utf-8", "", HTML_PAGE);
    }

    if method == "GET" && (path == "/api/panel/status" || path.starts_with("/api/panel/status?")) {
        if !bearer_ok && !cookie_ok {
            return send_resp(stream, "401 Unauthorized", "application/json", "", "{\"error\":\"unauthorized\"}");
        }
        let Some(pctx) = panel else {
            return send_resp(stream, "503 Service Unavailable", "application/json", "", "{\"error\":\"panel disabled\"}");
        };
        let refresh = path.contains("refresh=1");
        let j = build_status_json(pctx, refresh);
        return send_resp(stream, "200 OK", "application/json", "", &j);
    }

    if method == "POST" && path == "/api/panel/action" {
        if !bearer_ok && !cookie_ok {
            return send_resp(stream, "401 Unauthorized", "application/json", "", "{\"error\":\"unauthorized\"}");
        }
        if !check_post_csrf(bearer_ok, &origin_hdr, &host_hdr, &sec_fetch_site) {
            return send_resp(stream, "403 Forbidden", "application/json", "", "{\"error\":\"origin mismatch\"}");
        }
        let Some(pctx) = panel else {
            return send_resp(stream, "503 Service Unavailable", "application/json", "", "{\"error\":\"panel disabled\"}");
        };
        let (code, resp_body) = execute_action(pctx, &body);
        let status_str = match code {
            200 => "200 OK",
            400 => "400 Bad Request",
            404 => "404 Not Found",
            502 => "502 Bad Gateway",
            _ => "500 Internal Server Error",
        };
        return send_resp(stream, status_str, "application/json", "", &resp_body);
    }

    if method == "POST" && path == "/api/text" {
        if !bearer_ok && !cookie_ok {
            return send_resp(stream, "401 Unauthorized", "application/json", "", "{\"error\":\"unauthorized\"}");
        }
        if !check_post_csrf(bearer_ok, &origin_hdr, &host_hdr, &sec_fetch_site) {
            return send_resp(stream, "403 Forbidden", "application/json", "", "{\"error\":\"origin mismatch\"}");
        }
        if content_len > MAX_TEXT_BYTES || body.len() > MAX_TEXT_BYTES {
            return send_resp(stream, "413 Payload Too Large", "application/json", "", "{\"error\":\"too large\"}");
        }
        let text = body.trim();
        if text.is_empty() {
            return send_resp(stream, "400 Bad Request", "application/json", "", "{\"error\":\"empty text\"}");
        }
        match backend.inject_utf8_text(text) {
            Ok(()) => send_resp(stream, "200 OK", "application/json", "", "{\"ok\":true}"),
            Err(e) => {
                let msg = format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()));
                send_resp(stream, "502 Bad Gateway", "application/json", "", &msg)
            }
        }
    } else {
        send_resp(stream, "404 Not Found", "text/plain", "", "not found")
    }
}

const HTML_PAGE: &str = r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>InkCast 协同输入</title><style>body{font-family:sans-serif;max-width:480px;margin:2rem auto;padding:0 1rem}textarea{width:100%;height:120px;font-size:16px}button{margin-top:.8rem;padding:.6rem 1.2rem;font-size:16px}</style></head><body><h2>InkCast 番茄小说协同输入</h2><textarea id="t" placeholder="输入书名、作者或段评内容..."></textarea><br><button onclick="send()">发送到 KPW4</button><p id="s"></p><script>async function send(){const r=await fetch('/api/text',{method:'POST',body:document.getElementById('t').value});document.getElementById('s').textContent=r.ok?'已发送':'失败: '+r.status;}</script></body></html>"#;
