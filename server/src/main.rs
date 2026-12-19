use inkcast_server::auth::{default_token_path, load_or_create_token_file, parse_token_hex, AuthRateLimiter};
use inkcast_server::backend::{AndroidBackend, MockFanqieBackend, RedroidAgentBackend};
use inkcast_server::discovery::run_discovery_responder_dynamic;
use inkcast_server::panel::PanelContext;
use inkcast_server::scheduler::RefreshProfile;
use inkcast_server::session::{handle_client_session_managed, Telemetry};
use inkcast_server::web_input::run_web_input_server_with_panel;

use std::net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.168.1.1:80")
        .or_else(|_| sock.connect("192.168.0.1:80"))
        .or_else(|_| sock.connect("10.0.0.1:80"))
        .or_else(|_| sock.connect("8.8.8.8:80"))
        .ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V4(v4) if !v4.ip().is_loopback() => Some(*v4.ip()),
        _ => None,
    }
}

const MAX_ACTIVE_CLIENTS: usize = 16;

struct ClientCountGuard(Arc<AtomicUsize>);
impl Drop for ClientCountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut bind_addr = "127.0.0.1:8766".to_string();
    let mut web_bind = "127.0.0.1:8765".to_string();
    let mut agent_listen = "127.0.0.1:9766".to_string();
    let mut adb_serial = "127.0.0.1:5550".to_string();
    let mut token_file = default_token_path();
    let mut token_hex_arg: Option<String> = None;
    let mut unsafe_dev_mock = false;
    let mut enable_discovery = false;
    let mut advertise_ip: Option<Ipv4Addr> = None;
    let mut profile = RefreshProfile::Adaptive;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--bind" if i + 1 < args.len() => { bind_addr = args[i + 1].clone(); i += 2; }
            "--web-bind" if i + 1 < args.len() => { web_bind = args[i + 1].clone(); i += 2; }
            "--agent-listen" if i + 1 < args.len() => { agent_listen = args[i + 1].clone(); i += 2; }
            "--adb-serial" if i + 1 < args.len() => { adb_serial = args[i + 1].clone(); i += 2; }
            "--token-file" if i + 1 < args.len() => { token_file = PathBuf::from(&args[i + 1]); i += 2; }
            "--token-hex" if i + 1 < args.len() => { token_hex_arg = Some(args[i + 1].clone()); i += 2; }
            "--unsafe-dev-mock" => { unsafe_dev_mock = true; i += 1; }
            "--enable-discovery" => { enable_discovery = true; i += 1; }
            "--advertise-ip" if i + 1 < args.len() => {
                advertise_ip = args[i + 1].parse().ok();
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
        load_or_create_token_file(&token_file)?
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
        let stop_disc = Arc::new(AtomicBool::new(false));
        std::thread::spawn(move || {
            let resolver = move || {
                advertise_ip
                    .or_else(detect_lan_ipv4)
                    .unwrap_or(Ipv4Addr::LOCALHOST)
            };
            if let Err(e) = run_discovery_responder_dynamic(
                "0.0.0.0:8767",
                resolver,
                tcp_port,
                web_port,
                token,
                stop_disc,
            ) {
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
        if ac.fetch_add(1, Ordering::AcqRel) >= MAX_ACTIVE_CLIENTS {
            ac.fetch_sub(1, Ordering::AcqRel);
            eprintln!("inkcast-server: max concurrent clients ({}) reached, dropping {}", MAX_ACTIVE_CLIENTS, peer_ip);
            continue;
        }
        std::thread::spawn(move || {
            let _guard = ClientCountGuard(Arc::clone(&ac));
            if let Err(e) = handle_client_session_managed(
                stream,
                peer_ip,
                token,
                web_port,
                profile,
                be,
                rl,
                Some(tl),
                None,
                Some(ac),
                None,
            ) {
                eprintln!("session ended: {}", e);
            }
        });
    }
    Ok(())
}
