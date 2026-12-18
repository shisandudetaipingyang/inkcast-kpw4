use inkcast_server::auth::{fill_csprng, AuthRateLimiter, Token};
use inkcast_server::backend::{AndroidBackend, MockFanqieBackend, RedroidAgentBackend};
use inkcast_server::discovery::run_discovery_responder;
use inkcast_server::panel::PanelContext;
use inkcast_server::scheduler::RefreshProfile;
use inkcast_server::session::{handle_client_session, Telemetry};
use inkcast_server::web_input::run_web_input_server_with_panel;

use std::net::{Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct ClientCountGuard(Arc<AtomicUsize>);
impl Drop for ClientCountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn parse_token_hex(s: &str) -> Option<Token> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(Token(out))
}

fn load_or_create_token(path: &str) -> std::io::Result<Token> {
    if let Ok(content) = std::fs::read_to_string(path) {
        if let Some(t) = parse_token_hex(&content) {
            return Ok(t);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid 64-hex token file",
        ));
    }
    let mut raw = [0u8; 32];
    fill_csprng(&mut raw)?;
    let hex: String = raw.iter().map(|b| format!("{:02x}", b)).collect();
    std::fs::write(path, format!("{}\n", hex))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(Token(raw))
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut bind_addr = "127.0.0.1:8766".to_string();
    let mut web_bind = "127.0.0.1:8765".to_string();
    let mut agent_listen = "127.0.0.1:9766".to_string();
    let mut adb_serial = "127.0.0.1:5550".to_string();
    let mut token_file = "/tmp/inkcast_token.hex".to_string();
    let mut token_hex_arg: Option<String> = None;
    let mut unsafe_dev_mock = false;
    let mut enable_discovery = false;
    let mut advertise_ip = Ipv4Addr::new(127, 0, 0, 1);
    let mut profile = RefreshProfile::Adaptive;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--bind" if i + 1 < args.len() => { bind_addr = args[i + 1].clone(); i += 2; }
            "--web-bind" if i + 1 < args.len() => { web_bind = args[i + 1].clone(); i += 2; }
            "--agent-listen" if i + 1 < args.len() => { agent_listen = args[i + 1].clone(); i += 2; }
            "--adb-serial" if i + 1 < args.len() => { adb_serial = args[i + 1].clone(); i += 2; }
            "--token-file" if i + 1 < args.len() => { token_file = args[i + 1].clone(); i += 2; }
            "--token-hex" if i + 1 < args.len() => { token_hex_arg = Some(args[i + 1].clone()); i += 2; }
            "--unsafe-dev-mock" => { unsafe_dev_mock = true; i += 1; }
            "--enable-discovery" => { enable_discovery = true; i += 1; }
            "--advertise-ip" if i + 1 < args.len() => {
                advertise_ip = args[i + 1].parse().unwrap_or(Ipv4Addr::LOCALHOST);
                i += 2;
            }
            "--mode" if i + 1 < args.len() => {
                profile = match args[i + 1].as_str() {
                    "fast" => RefreshProfile::Fast,
                    "crisp" => RefreshProfile::Crisp,
                    _ => RefreshProfile::Adaptive,
                };
                i += 2;
            }
            _ => { i += 1; }
        }
    }

    let token = if let Some(h) = token_hex_arg {
        parse_token_hex(&h).expect("invalid --token-hex (need 64 hex chars)")
    } else {
        load_or_create_token(&token_file)?
    };
    let token_hex_for_agent: String = token.as_bytes().iter().map(|b| format!("{:02x}", b)).collect();

    // Fail-closed backend initialization: production NEVER falls back to mock
    let backend: Arc<dyn AndroidBackend> = if unsafe_dev_mock {
        eprintln!("inkcast-server: WARNING running with --unsafe-dev-mock harness");
        MockFanqieBackend::new()
    } else {
        eprintln!("inkcast-server: waiting for InkcastAgent on {} (adb={})", agent_listen, adb_serial);
        RedroidAgentBackend::bind_and_wait(
            &agent_listen,
            &adb_serial,
            &token_hex_for_agent,
            Duration::from_secs(30),
        )?
    };

    let web_port: u16 = web_bind
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8765);
    let tcp_port: u16 = bind_addr
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8766);

    let rate_limiter = Arc::new(Mutex::new(AuthRateLimiter::new()));
    let tele = Arc::new(Mutex::new(Telemetry::default()));
    let active_clients = Arc::new(AtomicUsize::new(0));
    let panel_ctx = PanelContext::new(
        Arc::clone(&backend),
        Arc::clone(&tele),
        Arc::clone(&active_clients),
    );

    // Spawn web input + server console companion server (defaults to loopback 127.0.0.1:8765)
    {
        let wb = web_bind.clone();
        let be = Arc::clone(&backend);
        let pc = Arc::clone(&panel_ctx);
        std::thread::spawn(move || {
            if let Err(e) = run_web_input_server_with_panel(&wb, token, be, Some(pc)) {
                eprintln!("web_input error: {}", e);
            }
        });
    }

    if enable_discovery {
        std::thread::spawn(move || {
            if let Err(e) = run_discovery_responder("0.0.0.0:8767", advertise_ip, tcp_port, web_port, token) {
                eprintln!("discovery error: {}", e);
            }
        });
    }

    let listener = TcpListener::bind(&bind_addr)?;
    eprintln!(
        "inkcast-server: listening tcp={} control={} backend={} token={:?}",
        bind_addr, web_bind, backend.backend_name(), token
    );

    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(_) => continue,
        };
        let peer_ip = stream
            .peer_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let be = Arc::clone(&backend);
        let rl = Arc::clone(&rate_limiter);
        let tl = Arc::clone(&tele);
        let ac = Arc::clone(&active_clients);
        std::thread::spawn(move || {
            ac.fetch_add(1, Ordering::Relaxed);
            let _guard = ClientCountGuard(ac);
            if let Err(e) = handle_client_session(stream, peer_ip, token, web_port, profile, be, rl, Some(tl)) {
                eprintln!("session ended: {}", e);
            }
        });
    }
    Ok(())
}
