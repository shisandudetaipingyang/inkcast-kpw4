use crate::auth::{ct_eq, Token};
use crate::backend::AndroidBackend;
use crate::panel::{build_status_json, execute_action, json_escape, PanelContext};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_TEXT_BYTES: usize = 4096;
const MAX_HTTP_CONNS: usize = 32;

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
    let listener = TcpListener::bind(bind_addr)?;
    listener.set_nonblocking(true)?;
    let token_hex: String = token.as_bytes().iter().map(|b| format!("{:02x}", b)).collect();
    let rate_map: Arc<Mutex<HashMap<String, (Instant, u32)>>> = Arc::new(Mutex::new(HashMap::new()));
    let active_conns = Arc::new(AtomicUsize::new(0));

    while !stop.load(Ordering::Relaxed) {
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
            Err(_) => continue,
        };
        let _ = stream.set_nonblocking(false);
        if active_conns.fetch_add(1, Ordering::AcqRel) >= MAX_HTTP_CONNS {
            active_conns.fetch_sub(1, Ordering::AcqRel);
            let _ = send_resp(&mut stream, "503 Service Unavailable", "text/plain", "", "server busy");
            continue;
        }
        let peer_ip = stream
            .peer_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let tok = token_hex.clone();
        let be = Arc::clone(&backend);
        let rm = Arc::clone(&rate_map);
        let pc = panel.clone();
        let ac = Arc::clone(&active_conns);
        std::thread::spawn(move || {
            let _guard = ConnGuard(ac);
            let _ = handle_http(&mut stream, &peer_ip, &tok, be.as_ref(), pc.as_ref(), &rm);
        });
    }
    Ok(())
}

fn check_rate(rm: &Mutex<HashMap<String, (Instant, u32)>>, ip: &str) -> bool {
    let mut g = rm.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() > 256 {
        g.clear();
    }
    let now = Instant::now();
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
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n{}\r\n{}",
        status,
        content_type,
        body.len(),
        extra_hdr,
        body
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn handle_http(
    stream: &mut TcpStream,
    peer_ip: &str,
    token_hex: &str,
    backend: &dyn AndroidBackend,
    panel: Option<&Arc<PanelContext>>,
    rm: &Mutex<HashMap<String, (Instant, u32)>>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    if !check_rate(rm, peer_ip) {
        return send_resp(stream, "429 Too Many Requests", "text/plain", "", "rate limited");
    }

    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let mut hdr_end: Option<usize> = None;
    let mut content_len: usize = 0;

    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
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
    let head = String::from_utf8_lossy(&raw[..he - 4]).into_owned();
    let body_end = (he + content_len).min(raw.len());
    let body = String::from_utf8_lossy(&raw[he..body_end]).into_owned();

    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or("");
    let mut rl = req_line.split_whitespace();
    let method = rl.next().unwrap_or("");
    let path = rl.next().unwrap_or("/");

    let mut auth_hdr = String::new();
    let mut cookie_hdr = String::new();
    let mut origin_hdr = String::new();
    let mut host_hdr = String::new();

    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vv = v.trim();
            match kl.as_str() {
                "authorization" => auth_hdr = vv.to_string(),
                "cookie" => cookie_hdr = vv.to_string(),
                "origin" => origin_hdr = vv.to_string(),
                "host" => host_hdr = vv.to_string(),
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
        .map(|t| ct_eq(t.as_bytes(), token_hex.as_bytes()))
        .unwrap_or(false);
    let cookie_ok = cookie_hdr
        .split(';')
        .filter_map(|c| c.trim().strip_prefix("inkcast_tok="))
        .any(|t| ct_eq(t.as_bytes(), token_hex.as_bytes()));

    if method == "GET" && path == "/health" {
        if !bearer_ok && !cookie_ok {
            return send_resp(stream, "401 Unauthorized", "application/json", "", "{\"error\":\"unauthorized\"}");
        }
        let j = format!("{{\"status\":\"ok\",\"backend\":\"{}\"}}", json_escape(backend.backend_name()));
        return send_resp(stream, "200 OK", "application/json", "", &j);
    }

    if method == "GET" && (path == "/" || path.starts_with("/?token=")) {
        if let Some(qtok) = path.strip_prefix("/?token=") {
            if ct_eq(qtok.as_bytes(), token_hex.as_bytes()) {
                let set_cookie = format!(
                    "Set-Cookie: inkcast_tok={}; HttpOnly; SameSite=Strict; Path=/\r\n",
                    token_hex
                );
                return send_resp(stream, "200 OK", "text/html; charset=utf-8", &set_cookie, HTML_PAGE);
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
        if !origin_hdr.is_empty() {
            let origin_host = origin_hdr
                .strip_prefix("http://")
                .or_else(|| origin_hdr.strip_prefix("https://"))
                .unwrap_or(&origin_hdr)
                .trim_end_matches('/');
            if host_hdr.is_empty() || origin_host != host_hdr {
                return send_resp(stream, "403 Forbidden", "application/json", "", "{\"error\":\"origin mismatch\"}");
            }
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
        // CSRF Origin check: if Origin present, its host must match Host header
        if !origin_hdr.is_empty() {
            let origin_host = origin_hdr
                .strip_prefix("http://")
                .or_else(|| origin_hdr.strip_prefix("https://"))
                .unwrap_or(&origin_hdr)
                .trim_end_matches('/');
            if host_hdr.is_empty() || origin_host != host_hdr {
                return send_resp(stream, "403 Forbidden", "application/json", "", "{\"error\":\"origin mismatch\"}");
            }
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
