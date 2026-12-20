#![allow(dead_code)]

use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const EMBEDDED_KPW4_ARM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/inkcast-kpw4-arm"));
pub const EMBEDDED_KPW4_PROBE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kpw4-probe-arm"));
pub const EMBEDDED_START_SH: &str = include_str!(concat!(env!("OUT_DIR"), "/start-inkcast.sh"));
pub const EMBEDDED_CONFIG_XML: &str = include_str!(concat!(env!("OUT_DIR"), "/config.xml"));
pub const EMBEDDED_MENU_JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/menu.json"));

/// Version marker written to the Kindle bundle. Content fingerprints make a
/// rebuilt client trigger USB re-sync even when artifact sizes are unchanged.
fn embedded_hash(data: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3u64);
    }
    hash
}

pub fn embedded_bundle_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        format!(
            "{}-client{:016x}-probe{:016x}-start{:016x}-config{:016x}-menu{:016x}-scriptlet{:016x}",
            env!("CARGO_PKG_VERSION"),
            embedded_hash(EMBEDDED_KPW4_ARM),
            embedded_hash(EMBEDDED_KPW4_PROBE),
            embedded_hash(EMBEDDED_START_SH.as_bytes()),
            embedded_hash(EMBEDDED_CONFIG_XML.as_bytes()),
            embedded_hash(EMBEDDED_MENU_JSON.as_bytes()),
            embedded_hash(SCRIPTLET_MAIN.as_bytes()),
        )
    })
}

const SCRIPTLET_MAIN: &str = "\
#!/bin/sh\n\
# Name: InkCast 番茄小说\n\
# Author: InkCast\n\
# DontUseFBInk\n\
exec /bin/sh /mnt/us/extensions/inkcast/bin/start-inkcast.sh </dev/null\n";

const SCRIPTLET_PROBE: &str = "\
#!/bin/sh\n\
# Name: InkCast 硬件探针\n\
# Author: InkCast\n\
# DontUseFBInk\n\
exec /bin/sh /mnt/us/extensions/inkcast/bin/start-inkcast.sh --probe </dev/null\n";

#[derive(Clone, Debug, Default)]
pub struct KindleUsbState {
    pub mounted_path: Option<PathBuf>,
    pub net_ok: bool,
    pub summary: String,
}

pub struct SyncReport {
    pub updated_files: usize,
    pub net_ok: bool,
    pub net_detail: String,
    pub last_run_hint: Option<String>,
}

/// Returns true for IPv4 ranges belonging to VPNs, Clash TUN/Fake-IP, Tailscale/CGNAT, APIPA, or loopback.
pub fn is_virtual_or_vpn_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_unspecified()
        || (a == 169 && b == 254)              // APIPA link-local
        || (a == 198 && (b == 18 || b == 19))  // Clash / Mihomo TUN Fake-IP (198.18.0.0/15)
        || (a == 100 && (64..=127).contains(&b)) // Tailscale / CGNAT (100.64.0.0/10)
}

fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 192 && b == 168 || a == 10 || (a == 172 && (16..=31).contains(&b))
}

fn is_virtual_iface_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("docker")
        || lower.starts_with("br-")
        || lower.starts_with("veth")
        || lower.starts_with("virbr")
        || lower.starts_with("tailscale")
        || lower.starts_with("utun")
        || lower.starts_with("tun")
        || lower.starts_with("tap")
        || lower.starts_with("wg")
        || lower.starts_with("zt")
        || lower.starts_with("mihomo")
        || lower.starts_with("clash")
        || lower.starts_with("meta")
        || lower.contains("vethernet")
        || lower.contains("wsl")
        || lower.contains("hyper-v")
        || lower.contains("vmware")
        || lower.contains("virtualbox")
        || lower.contains("loopback")
        || lower.contains("npcap")
        || lower.contains("zerotier")
        || lower.contains("radmin")
        || lower.contains("hamachi")
        || lower.contains("wintun")
        || lower.contains("sing-box")
}

type LanCandidatesEntry = Option<(Instant, Vec<Ipv4Addr>)>;

/// Cached LAN candidate list (20s TTL) so Windows GUI polling never spams `ipconfig.exe`
/// subprocesses (eliminates Windows Defender AV scan CPU overhead on idle polling).
static LAN_CANDIDATES_CACHE: OnceLock<Mutex<LanCandidatesEntry>> = OnceLock::new();

pub fn detect_lan_candidates() -> Vec<Ipv4Addr> {
    let lock = LAN_CANDIDATES_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = lock.lock() {
        if let Some((ts, ref list)) = *g {
            if ts.elapsed() < Duration::from_secs(20) {
                return list.clone();
            }
        }
    }
    detect_lan_candidates_fresh()
}

pub fn detect_lan_candidates_fresh() -> Vec<Ipv4Addr> {
    let list = detect_lan_candidates_uncached();
    let lock = LAN_CANDIDATES_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = lock.lock() {
        *g = Some((Instant::now(), list.clone()));
    }
    list
}

/// Enumerate all usable local LAN IPv4 addresses sorted by reliability for Kindle connectivity:
/// physical Wi-Fi/Ethernet with default gateway first, then Mobile Hotspot / USBNet fallbacks,
/// excluding Clash TUN (`198.18.*`), Tailscale (`100.64.*`), Docker, WSL, and VMware virtual NICs.
#[cfg(not(target_os = "windows"))]
fn detect_lan_candidates_uncached() -> Vec<Ipv4Addr> {
    // Identify physical default-route interface name from /proc/net/route
    let mut default_ifaces: Vec<String> = Vec::new();
    if let Ok(route) = fs::read_to_string("/proc/net/route") {
        for line in route.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 3 && cols[1] == "00000000" && !is_virtual_iface_name(cols[0]) {
                default_ifaces.push(cols[0].to_string());
            }
        }
    }

    let mut scored: Vec<(i32, Ipv4Addr)> = Vec::new();
    if let Ok(out) = Command::new("ip")
        .args(["-4", "-o", "addr", "show", "scope", "global"])
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 4 {
                    continue;
                }
                let iface = parts[1];
                let ip_str = parts[3].split('/').next().unwrap_or("");
                let Ok(ip) = ip_str.parse::<Ipv4Addr>() else {
                    continue;
                };
                if is_virtual_or_vpn_ipv4(ip) || is_virtual_iface_name(iface) {
                    continue;
                }
                let mut score = if is_rfc1918(ip) { 100 } else { 40 };
                let il = iface.to_ascii_lowercase();
                if default_ifaces.iter().any(|d| d == iface) {
                    score += 40;
                }
                if il.starts_with("wl") || il.starts_with("en") || il.starts_with("eth") {
                    score += 20;
                } else if il.starts_with("usb") || il.starts_with("rndis") {
                    score -= 10; // Keep USBNet as high-value secondary fallback
                }
                // Linux NetworkManager hotspot (10.42.0.1) is a great fallback but shouldn't beat main Wi-Fi
                if ip == Ipv4Addr::new(10, 42, 0, 1) {
                    score = 95;
                }
                scored.push((score, ip));
            }
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for (_, ip) in scored {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    if out.is_empty() {
        if let Some(ip) = udp_probe_lan_ipv4() {
            out.push(ip);
        }
    }
    out
}

#[cfg(target_os = "windows")]
fn detect_lan_candidates_uncached() -> Vec<Ipv4Addr> {
    use std::os::windows::process::CommandExt;
    let mut scored: Vec<(i32, Ipv4Addr)> = Vec::new();
    if let Ok(out) = Command::new("ipconfig")
        .creation_flags(0x0800_0000)
        .output()
    {
        // 100% codepage/locale-independent parser (works on Chinese GBK CP936, Japanese Shift-JIS,
        // English, European Windows identically — relies on IPv4 structure, never localized labels!).
        let text = String::from_utf8_lossy(&out.stdout);
        let mut cur_adapter = String::new();
        let mut cur_ip: Option<Ipv4Addr> = None;
        let mut saw_mask = false;
        let mut cur_has_gw = false;

        let flush = |adapter: &str, ip_opt: Option<Ipv4Addr>, has_gw: bool, list: &mut Vec<(i32, Ipv4Addr)>| {
            let Some(ip) = ip_opt else { return };
            if is_virtual_or_vpn_ipv4(ip) || is_virtual_iface_name(adapter) {
                return;
            }
            let al = adapter.to_ascii_lowercase();
            let mut score = if is_rfc1918(ip) { 100 } else { 40 };
            if has_gw {
                score += 40;
            }
            if al.contains("wi-fi") || al.contains("wlan") || al.contains("ethernet") {
                score += 20;
            }
            // Windows Mobile Hotspot (192.168.137.1) -> keep as top fallback without beating main router NIC
            if ip == Ipv4Addr::new(192, 168, 137, 1) || al.contains("local area connection*") {
                score = 95;
            }
            list.push((score, ip));
        };

        for line in text.lines() {
            let trimmed = line.trim_end();
            if !trimmed.is_empty() && !trimmed.starts_with(char::is_whitespace) && trimmed.ends_with(':') {
                flush(&cur_adapter, cur_ip, cur_has_gw, &mut scored);
                cur_adapter = trimmed.to_string();
                cur_ip = None;
                saw_mask = false;
                cur_has_gw = false;
                continue;
            }
            // Handle both normal `Key : 192.168.x.x` lines AND dual-stack continuation lines
            // where Windows ipconfig prints IPv6 gateway on the `:` line and IPv4 gateway indented on the next line!
            let cand_raw = if let Some((_, rhs)) = line.rsplit_once(':') {
                rhs.trim()
            } else if saw_mask && line.starts_with(char::is_whitespace) {
                line.trim()
            } else {
                ""
            };
            if !cand_raw.is_empty() {
                let cand = cand_raw.split('(').next().unwrap_or("").trim();
                if let Ok(v4) = cand.parse::<Ipv4Addr>() {
                    let oct = v4.octets();
                    let is_subnet_mask = oct[0] == 255 && (oct[1] == 255 || oct[1] == 0 || oct[1] >= 128 && oct[2] == 0 && oct[3] == 0);
                    if is_subnet_mask {
                        saw_mask = true;
                    } else if cur_ip.is_none() && !saw_mask {
                        cur_ip = Some(v4);
                    } else if saw_mask && !v4.is_unspecified() {
                        cur_has_gw = true;
                    }
                }
            }
        }
        flush(&cur_adapter, cur_ip, cur_has_gw, &mut scored);
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for (_, ip) in scored {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    if out.is_empty() {
        if let Some(ip) = udp_probe_lan_ipv4() {
            out.push(ip);
        }
    }
    out
}

fn udp_probe_lan_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    for target in ["192.168.1.1:80", "192.168.0.1:80", "192.168.31.1:80", "10.0.0.1:80", "8.8.8.8:80"] {
        if sock.connect(target).is_ok() {
            if let Ok(SocketAddr::V4(v4)) = sock.local_addr() {
                let ip = *v4.ip();
                if !is_virtual_or_vpn_ipv4(ip) {
                    return Some(ip);
                }
            }
        }
    }
    None
}

/// Detect primary physical LAN IPv4 (immune to Clash TUN 198.18.*, Tailscale 100.64.*, Docker, WSL, VMware).
pub fn detect_primary_lan_ipv4() -> Option<Ipv4Addr> {
    detect_lan_candidates().into_iter().next()
}

/// Detect optional secondary LAN/Hotspot/USBNet IPv4 fallback.
pub fn detect_alt_ipv4(primary: &str) -> Option<String> {
    detect_lan_candidates()
        .into_iter()
        .map(|ip| ip.to_string())
        .find(|s| s != primary)
}

/// Detect extra candidate IPv4s (3rd..6th NIC/Hotspot/USBNet) as comma-separated fallback list.
pub fn detect_extra_ipv4s(primary: &str, alt: &str) -> String {
    let mut extras: Vec<String> = detect_lan_candidates()
        .into_iter()
        .map(|ip| ip.to_string())
        .filter(|s| s != primary && s != alt)
        .take(4)
        .collect();
    // Always ensure standard PC Hotspot & USBNet gateway IPs can be tried by Kindle if present
    for well_known in ["192.168.137.1", "10.42.0.1", "192.168.2.1"] {
        if extras.len() >= 5 {
            break;
        }
        if well_known != primary && well_known != alt && !extras.iter().any(|e| e == well_known) {
            extras.push(well_known.to_string());
        }
    }
    extras.join(",")
}

/// Proactive LAN & firewall health doctor (non-blocking, read-only): detects VPN/Clash TUN,
/// missing Windows Firewall inbound rules / Public Wi-Fi profile, or active Linux ufw/firewalld.
pub fn diagnose_lan_health(primary_ip: &str, tcp_port: u16) -> Vec<String> {
    let mut hints = Vec::new();
    if primary_ip.is_empty() || primary_ip == "127.0.0.1" {
        hints.push("⚠ 未检测到物理局域网 IP：请确认电脑已连接 Wi-Fi/网线，或开启电脑「移动热点(2.4GHz)」让 Kindle 直连".to_string());
        return hints;
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(out) = Command::new("ip").args(["-4", "-o", "addr", "show"]).output() {
            let txt = String::from_utf8_lossy(&out.stdout);
            let has_vpn = txt.lines().any(|l| {
                let ll = l.to_ascii_lowercase();
                ll.contains("tailscale") || ll.contains("utun") || ll.contains("mihomo") || ll.contains("clash") || ll.contains("198.18.")
            });
            if has_vpn {
                hints.push(format!(
                    "ℹ 检测到 VPN/代理虚拟网卡，已自动锁定物理局域网 IP {}（若开启了 Clash TUN，请确认开启「绕过局域网 / Bypass LAN」）",
                    primary_ip
                ));
            }
        }
        if let Ok(out) = Command::new("ufw").arg("status").output() {
            let txt = String::from_utf8_lossy(&out.stdout);
            if txt.contains("Status: active") && !txt.contains(&tcp_port.to_string()) {
                hints.push(format!(
                    "⚠ 检测到 Linux UFW 防火墙已启用且未见 {} 规则，如 Kindle 连不上请执行: sudo ufw allow {}/tcp && sudo ufw allow 8767/udp",
                    tcp_port, tcp_port
                ));
            }
        } else if let Ok(out) = Command::new("firewall-cmd").args(["--state"]).output() {
            if String::from_utf8_lossy(&out.stdout).trim() == "running" {
                let ports = Command::new("firewall-cmd")
                    .args(["--list-ports"])
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                    .unwrap_or_default();
                if !ports.contains(&tcp_port.to_string()) {
                    hints.push(format!(
                        "⚠ 检测到 firewalld 正在运行，如 Kindle 连不上请执行: sudo firewall-cmd --add-port={}/tcp --add-port=8767/udp",
                        tcp_port
                    ));
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let ps = format!(
            "$r1=Get-NetFirewallRule -DisplayName 'InkCast-TCP-{}' -ErrorAction SilentlyContinue; \
             $r2=Get-NetFirewallRule -DisplayName 'InkCast-UDP-8767' -ErrorAction SilentlyContinue; \
             $pub=(Get-NetConnectionProfile -ErrorAction SilentlyContinue | Where-Object {{$_.NetworkCategory -eq 'Public'}} | Measure-Object).Count; \
             $vpn=(Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object {{$_.IPAddress -like '198.18.*' -or $_.IPAddress -like '100.*'}} | Measure-Object).Count; \
             Write-Output \"FW=$($null -ne $r1 -and $null -ne $r2);PUB=$pub;VPN=$vpn\"",
            tcp_port
        );
        if let Ok(out) = Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
            .creation_flags(0x0800_0000)
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            if txt.contains("FW=False") {
                hints.push(format!(
                    "⚠ Windows 防火墙尚未添加 InkCast 入站放行规则 (TCP {} / UDP 8767)；如 Kindle 超时连不上，请右键以管理员运行一次或手动放行",
                    tcp_port
                ));
            }
            if txt.contains("PUB=") && !txt.contains("PUB=0") {
                hints.push("ℹ 当前 Windows 网络被识别为「公用网络」：若防火墙拦截，建议在 Windows Wi-Fi 设置中切换为「专有网络」".to_string());
            }
            if txt.contains("VPN=") && !txt.contains("VPN=0") {
                hints.push(format!(
                    "ℹ 检测到代理/VPN 虚拟网卡，已自动锁定物理局域网 IP {}（如使用 Clash TUN 请开启「绕过局域网」）",
                    primary_ip
                ));
            }
        }
    }

    hints
}

fn explain_kindle_last_log(raw: &str) -> String {
    if raw.contains("ETIMEDOUT") || raw.contains("err=-110") {
        format!("{} -> 常见原因：电脑防火墙拦截 8766 端口，或路由器开启了「AP隔离 / 2.4G与5G隔离」（兜底：开启电脑 2.4GHz 移动热点直连）", raw)
    } else if raw.contains("ECONNREFUSED") || raw.contains("err=-111") {
        format!("{} -> 服务端当时未启动或监听端口不一致", raw)
    } else if raw.contains("ENETUNREACH") || raw.contains("EHOSTUNREACH") || raw.contains("err=-101") || raw.contains("err=-113") {
        format!("{} -> Kindle Wi-Fi 未连上或与电脑不在同一子网", raw)
    } else if raw.contains("EACCES") || raw.contains("err=-13") {
        format!("{} -> 配对 Token 不匹配（本次 USB 同步已自动更新）", raw)
    } else {
        raw.to_string()
    }
}

/// Detect a USB-mounted Kindle Paperwhite 4 root directory (Linux & Windows).
#[cfg(not(target_os = "windows"))]
pub fn detect_kindle_mount() -> Option<PathBuf> {
    if let Ok(user) = std::env::var("USER") {
        if !user.is_empty() {
            for p in [
                PathBuf::from(format!("/run/media/{}/Kindle", user)),
                PathBuf::from(format!("/media/{}/Kindle", user)),
            ] {
                if is_kindle_root(&p) {
                    return Some(p);
                }
            }
        }
    }
    let mnt_kindle = PathBuf::from("/mnt/kindle");
    if is_kindle_root(&mnt_kindle) {
        return Some(mnt_kindle);
    }
    for base in ["/run/media", "/media"] {
        if let Ok(entries) = fs::read_dir(base) {
            for ent in entries.flatten() {
                let cand = ent.path().join("Kindle");
                if is_kindle_root(&cand) {
                    return Some(cand);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
pub fn detect_kindle_mount() -> Option<PathBuf> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
        fn GetVolumeInformationW(
            lp_root_path_name: *const u16,
            lp_volume_name_buffer: *mut u16,
            n_volume_name_size: u32,
            lp_volume_serial_number: *mut u32,
            lp_maximum_component_length: *mut u32,
            lp_file_system_flags: *mut u32,
            lp_file_system_name_buffer: *mut u16,
            n_file_system_name_size: u32,
        ) -> i32;
    }
    const DRIVE_REMOVABLE: u32 = 2;

    for letter in b'D'..=b'Z' {
        let root_str = format!("{}:\\", letter as char);
        let wide: Vec<u16> = root_str.encode_utf16().chain(std::iter::once(0)).collect();
        let dtype = unsafe { GetDriveTypeW(wide.as_ptr()) };
        if dtype != DRIVE_REMOVABLE {
            continue;
        }
        let mut vol_buf = [0u16; 64];
        let ok = unsafe {
            GetVolumeInformationW(
                wide.as_ptr(),
                vol_buf.as_mut_ptr(),
                vol_buf.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        if ok == 0 {
            continue;
        }
        let nul = vol_buf.iter().position(|&c| c == 0).unwrap_or(vol_buf.len());
        let label = String::from_utf16_lossy(&vol_buf[..nul]);
        let p = PathBuf::from(&root_str);
        let label_is_kindle = label.eq_ignore_ascii_case("Kindle");
        let has_kindle_marker = p.join("system/.mrch").exists()
            || p.join("system/com.amazon.ebook.booklet.reader").is_dir()
            || p.join("system/thumbnails").is_dir()
            || p.join("DK_Documents").is_dir()
            || p.join(".active_content_sandbox").is_dir();
        if is_kindle_root(&p) && (label_is_kindle || has_kindle_marker) {
            return Some(p);
        }
    }
    None
}

fn is_kindle_root(p: &Path) -> bool {
    p.is_dir() && (p.join("documents").is_dir() || p.join("extensions").is_dir())
}

/// Self-test that the InkCast server TCP port is actually reachable on the LAN IP (not blocked/unbound).
pub fn verify_server_network(lan_ip: &str, tcp_port: u16) -> (bool, String) {
    let ip: Ipv4Addr = match lan_ip.parse::<Ipv4Addr>() {
        Ok(v) if !v.is_loopback() => v,
        _ => return (false, "未检测到有效局域网 IPv4（请确认电脑已连 Wi-Fi/网线）".to_string()),
    };
    let addr = SocketAddr::from((ip, tcp_port));
    match TcpStream::connect_timeout(&addr, Duration::from_millis(400)) {
        Ok(s) => {
            drop(s);
            (true, format!("TCP {}:{} 连通自检 OK · UDP 8767 发现就绪", lan_ip, tcp_port))
        }
        Err(e) => (
            false,
            format!("TCP {}:{} 暂未就绪 ({})，已先写入最新配置", lan_ip, tcp_port, e.kind()),
        ),
    }
}

fn write_if_changed(path: &Path, data: &[u8], force: bool) -> io::Result<bool> {
    if !force {
        if let Ok(existing) = fs::read(path) {
            if existing == data {
                return Ok(false);
            }
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(".{}.tmp-{}", path.file_name().and_then(|n| n.to_str()).unwrap_or("inkcast"), std::process::id()));
        fs::write(&tmp, data)?;
        #[cfg(target_os = "windows")]
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path)?;
    } else {
        fs::write(path, data)?;
    }
    Ok(true)
}

/// Automatically check network readiness & sync latest IP/Fallbacks/Token/Client/Scriptlets onto a USB-mounted Kindle.
pub fn sync_kindle_usb(
    mount: &Path,
    lan_ip: &str,
    alt_ip: &str,
    extra_hosts: &str,
    port: u16,
    token_hex: &str,
    force: bool,
) -> io::Result<SyncReport> {
    let ext = mount.join("extensions/inkcast");
    let bin = ext.join("bin");
    let docs = mount.join("documents");
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&docs)?;

    let conf = format!(
        "# InkCast KPW4 Client Configuration (auto-synced by InkCast Server Studio)\nHOST=\"{}\"\nALT_HOST=\"{}\"\nEXTRA_HOSTS=\"{}\"\nPORT=\"{}\"\nTOKEN_HEX=\"{}\"\n",
        lan_ip, alt_ip, extra_hosts, port, token_hex
    );
    let version = embedded_bundle_version();

    let mut updated = 0usize;
    let items: &[(PathBuf, &[u8])] = &[
        (ext.join("inkcast.conf"), conf.as_bytes()),
        (ext.join("VERSION"), version.as_bytes()),
        (ext.join("config.xml"), EMBEDDED_CONFIG_XML.as_bytes()),
        (ext.join("menu.json"), EMBEDDED_MENU_JSON.as_bytes()),
        (bin.join("start-inkcast.sh"), EMBEDDED_START_SH.as_bytes()),
        (bin.join("inkcast-kpw4-arm"), EMBEDDED_KPW4_ARM),
        (bin.join("kpw4-probe-arm"), EMBEDDED_KPW4_PROBE),
        (docs.join("InkCast-番茄小说.sh"), SCRIPTLET_MAIN.as_bytes()),
        (docs.join("InkCast-硬件探针.sh"), SCRIPTLET_PROBE.as_bytes()),
    ];

    for (path, bytes) in items {
        if write_if_changed(path, bytes, force)? {
            updated += 1;
        }
    }

    #[cfg(not(target_os = "windows"))]
    if updated > 0 {
        let _ = Command::new("sync").status();
    }

    let last_run_hint = fs::read_to_string(ext.join("last_run.log"))
        .ok()
        .and_then(|txt| {
            txt.lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(|l| explain_kindle_last_log(l.trim()))
        });

    let (net_ok, net_detail) = verify_server_network(lan_ip, port);
    Ok(SyncReport {
        updated_files: updated,
        net_ok,
        net_detail,
        last_run_hint,
    })
}

/// Safely flush buffers and unmount/eject the Kindle USB mass storage device (Linux & Windows).
#[cfg(not(target_os = "windows"))]
pub fn safe_eject_kindle(mount: &Path) -> Result<String, String> {
    let _ = Command::new("sync").status();
    let mount_str = mount.to_str().ok_or_else(|| "invalid mount path".to_string())?;
    let dev = Command::new("findmnt")
        .args(["-n", "-o", "SOURCE", mount_str])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    if !dev.is_empty() {
        if let Ok(o) = Command::new("udisksctl").args(["unmount", "-b", &dev]).output() {
            if o.status.success() {
                let _ = Command::new("udisksctl").args(["power-off", "-b", &dev]).output();
                return Ok("Kindle 已安全弹出，可直接拔线并在书架点「InkCast 番茄小说」".to_string());
            }
        }
    }
    match Command::new("umount").arg(mount_str).output() {
        Ok(o) if o.status.success() => {
            Ok("Kindle 已安全弹出，可直接拔线并在书架点「InkCast 番茄小说」".to_string())
        }
        Ok(o) => Err(format!("弹出失败: {}", String::from_utf8_lossy(&o.stderr).trim())),
        Err(e) => Err(format!("弹出异常: {}", e)),
    }
}

#[cfg(target_os = "windows")]
pub fn safe_eject_kindle(mount: &Path) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let s = mount.to_string_lossy();
    let drive = s.trim_end_matches('\\').replace('\'', "''");
    let ps = format!(
        "$ErrorActionPreference='Stop'; $item=(New-Object -comObject Shell.Application).Namespace(17).ParseName('{}'); if (-not $item) {{ exit 1 }}; $item.InvokeVerb('Eject')",
        drive
    );
    match Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
        .creation_flags(0x0800_0000)
        .output()
    {
        Ok(o) if o.status.success() => {
            Ok(format!("Kindle ({}) 已发送安全弹出指令，等待提示后拔线即可", drive))
        }
        Ok(o) => Err(format!("弹出失败: {}", String::from_utf8_lossy(&o.stderr).trim())),
        Err(e) => Err(format!("弹出异常: {}", e)),
    }
}
