use crate::auth::{compute_discovery_response_hmac, Token};
use crate::proto::{
    DISCOVERY_MAGIC_REQ, DISCOVERY_MAGIC_RESP, DISCOVERY_REQ_SIZE, DISCOVERY_RESP_SIZE,
};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Authenticated UDP LAN discovery responder (zero persistent state, ±10s replay window, 2 req/s per IP).
pub fn run_discovery_responder(
    bind_addr: &str,
    advertise_ipv4: Ipv4Addr,
    tcp_port: u16,
    web_port: u16,
    token: Token,
) -> std::io::Result<()> {
    run_discovery_responder_stoppable(
        bind_addr,
        advertise_ipv4,
        tcp_port,
        web_port,
        token,
        Arc::new(AtomicBool::new(false)),
    )
}

/// Stoppable authenticated UDP LAN discovery responder (releases UDP 8767 cleanly on stop).
pub fn run_discovery_responder_stoppable(
    bind_addr: &str,
    advertise_ipv4: Ipv4Addr,
    tcp_port: u16,
    web_port: u16,
    token: Token,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    run_discovery_responder_dynamic(
        bind_addr,
        move || advertise_ipv4,
        tcp_port,
        web_port,
        token,
        stop,
    )
}

/// Ask the OS kernel routing table which local IPv4 interface reaches `peer` directly.
/// Guarantees multi-NIC PCs (e.g. Ethernet + Windows Mobile Hotspot 192.168.137.1 + USBNet 192.168.2.1)
/// ALWAYS advertise the exact IP on the SAME subnet that received the Kindle's discovery packet!
pub fn local_ipv4_for_peer(peer: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V4(v4) = peer else {
        return None;
    };
    if v4.is_loopback() || v4.is_unspecified() {
        return None;
    }
    let probe = UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect(SocketAddr::from((v4, 8767))).ok()?;
    match probe.local_addr().ok()? {
        SocketAddr::V4(loc) => {
            let ip = *loc.ip();
            if ip.is_loopback() || ip.is_unspecified() {
                None
            } else {
                Some(ip)
            }
        }
        _ => None,
    }
}

/// Stoppable UDP LAN discovery responder that resolves the current advertised IPv4 dynamically
/// on each discovery request (prefers the exact local interface matching the requester's subnet,
/// falling back to `resolve_ipv4()`).
pub fn run_discovery_responder_dynamic<F>(
    bind_addr: &str,
    resolve_ipv4: F,
    tcp_port: u16,
    web_port: u16,
    token: Token,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()>
where
    F: Fn() -> Ipv4Addr,
{
    let sock = UdpSocket::bind(bind_addr)?;
    sock.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut buf = [0u8; 128];
    let mut last_seen: HashMap<IpAddr, Instant> = HashMap::new();

    while !stop.load(Ordering::Relaxed) {
        let (n, src) = match sock.recv_from(&mut buf) {
            Ok(v) => v,
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        if n != DISCOVERY_REQ_SIZE {
            continue;
        }
        // Pre-validate magic, version, reserved bytes, and ±10s window BEFORE updating rate table
        // or opening a routing probe socket (prevents spoofed junk packets from evicting/throttling real Kindles).
        let now_s = now_unix_s();
        let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let ts = u64::from_le_bytes([
            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
        ]);
        if magic != DISCOVERY_MAGIC_REQ
            || buf[4] != 1
            || buf[5] != 0
            || buf[6] != 0
            || buf[7] != 0
            || ts.abs_diff(now_s) > 10
        {
            continue;
        }
        // Per-IP rate limit: max 2 req/s (500ms spacing), evicting expired/oldest entries (never `.clear()`)
        let now_inst = Instant::now();
        if last_seen.len() >= 256 && !last_seen.contains_key(&src.ip()) {
            last_seen.retain(|_, &mut prev| now_inst.duration_since(prev) < Duration::from_secs(5));
            if last_seen.len() >= 256 {
                if let Some(oldest_ip) = last_seen
                    .iter()
                    .min_by_key(|(_, &t)| t)
                    .map(|(&ip, _)| ip)
                {
                    last_seen.remove(&oldest_ip);
                }
            }
        }
        if let Some(&prev) = last_seen.get(&src.ip()) {
            if now_inst.duration_since(prev).as_millis() < 500 {
                continue;
            }
        }
        last_seen.insert(src.ip(), now_inst);

        let adv_ip = local_ipv4_for_peer(src.ip()).unwrap_or_else(&resolve_ipv4);
        if adv_ip.is_loopback() || adv_ip.is_unspecified() {
            continue;
        }
        if let Some(resp) = build_discovery_response(
            &buf[..n],
            now_s,
            adv_ip,
            tcp_port,
            web_port,
            &token,
        ) {
            let _ = sock.send_to(&resp, SocketAddr::new(src.ip(), src.port()));
        }
    }
    Ok(())
}

pub fn build_discovery_response(
    req: &[u8],
    now_unix_s: u64,
    advertise_ipv4: Ipv4Addr,
    tcp_port: u16,
    web_port: u16,
    token: &Token,
) -> Option<[u8; DISCOVERY_RESP_SIZE]> {
    if req.len() != DISCOVERY_REQ_SIZE {
        return None;
    }
    let magic = u32::from_le_bytes(req[0..4].try_into().ok()?);
    if magic != DISCOVERY_MAGIC_REQ || req[4] != 1 || req[5] != 0 || req[6] != 0 || req[7] != 0 {
        return None;
    }
    let ts = u64::from_le_bytes(req[24..32].try_into().ok()?);
    let diff = ts.abs_diff(now_unix_s);
    if diff > 10 {
        return None;
    }

    let mut resp = [0u8; DISCOVERY_RESP_SIZE];
    resp[0..4].copy_from_slice(&DISCOVERY_MAGIC_RESP.to_le_bytes());
    resp[4] = 1;
    resp[5] = 0;
    resp[6..8].copy_from_slice(&tcp_port.to_le_bytes());
    resp[8..12].copy_from_slice(&advertise_ipv4.octets());
    resp[12..14].copy_from_slice(&web_port.to_le_bytes());
    resp[14..16].copy_from_slice(&0u16.to_le_bytes());
    resp[16..32].copy_from_slice(&req[8..24]); // echo client_nonce

    let mut prefix = [0u8; 32];
    prefix.copy_from_slice(&resp[0..32]);
    let tag = compute_discovery_response_hmac(token, &prefix);
    resp[32..64].copy_from_slice(&tag);
    Some(resp)
}

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::verify_discovery_response_hmac;

    #[test]
    fn discovery_valid_and_replay_window_rejected() {
        let token = Token([0x33; 32]);
        let mut req = [0u8; DISCOVERY_REQ_SIZE];
        req[0..4].copy_from_slice(&DISCOVERY_MAGIC_REQ.to_le_bytes());
        req[4] = 1;
        req[8..24].copy_from_slice(&[0x99; 16]);
        req[24..32].copy_from_slice(&1_700_000_000u64.to_le_bytes());

        let resp = build_discovery_response(
            &req,
            1_700_000_005,
            Ipv4Addr::new(192, 168, 1, 50),
            8766,
            8765,
            &token,
        )
        .unwrap();
        assert!(verify_discovery_response_hmac(&token, &resp));
        assert!(!verify_discovery_response_hmac(&Token([0x44; 32]), &resp));

        // Outside ±10s window rejected
        assert!(build_discovery_response(
            &req,
            1_700_000_020,
            Ipv4Addr::new(192, 168, 1, 50),
            8766,
            8765,
            &token,
        )
        .is_none());
    }
}
