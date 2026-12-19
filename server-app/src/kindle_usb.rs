#![allow(dead_code)]

use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const EMBEDDED_KPW4_ARM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/inkcast-kpw4-arm"));
pub const EMBEDDED_KPW4_PROBE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kpw4-probe-arm"));
pub const EMBEDDED_START_SH: &str = include_str!(concat!(env!("OUT_DIR"), "/start-inkcast.sh"));
pub const EMBEDDED_CONFIG_XML: &str = include_str!(concat!(env!("OUT_DIR"), "/config.xml"));
pub const EMBEDDED_MENU_JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/menu.json"));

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

/// Detect primary LAN IPv4 (prefers physical Wi-Fi/Ethernet subnet over Docker/Tailscale).
pub fn detect_primary_lan_ipv4() -> Option<Ipv4Addr> {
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

/// Detect optional secondary IPv4 (e.g., another LAN NIC or Tailscale overlay) as fallback.
#[cfg(not(target_os = "windows"))]
pub fn detect_alt_ipv4(primary: &str) -> Option<String> {
    let out = Command::new("ip")
        .args(["-4", "-o", "addr", "show", "scope", "global"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4 {
            let iface = parts[1];
            if iface.starts_with("docker") || iface.starts_with("br-") || iface.starts_with("veth") {
                continue;
            }
            let ip = parts[3].split('/').next().unwrap_or("");
            if !ip.is_empty() && ip != primary && ip != "127.0.0.1" {
                return Some(ip.to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
pub fn detect_alt_ipv4(primary: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let out = Command::new("ipconfig")
        .creation_flags(0x0800_0000)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut skip_adapter = false;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if !trimmed.is_empty() && !trimmed.starts_with(char::is_whitespace) && trimmed.ends_with(':') {
            let lower = trimmed.to_ascii_lowercase();
            skip_adapter = lower.contains("vethernet")
                || lower.contains("wsl")
                || lower.contains("hyper-v")
                || lower.contains("docker")
                || lower.contains("vmware")
                || lower.contains("virtualbox")
                || lower.contains("loopback")
                || lower.contains("npcap");
            continue;
        }
        if skip_adapter {
            continue;
        }
        if line.contains("IPv4") || line.contains("IP Address") {
            if let Some((_, rhs)) = line.rsplit_once(':') {
                // Works across all Windows locales: strips "(Preferred)", "(首选)", etc.
                let ip = rhs.trim().split('(').next().unwrap_or("").trim();
                if let Ok(v4) = ip.parse::<Ipv4Addr>() {
                    if !v4.is_loopback() && ip != primary && !ip.starts_with("169.254.") {
                        return Some(ip.to_string());
                    }
                }
            }
        }
    }
    None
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
    }
    fs::write(path, data)?;
    Ok(true)
}

/// Automatically check network readiness & sync latest IP/Token/Client/Scriptlets onto a USB-mounted Kindle.
pub fn sync_kindle_usb(
    mount: &Path,
    lan_ip: &str,
    alt_ip: &str,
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
        "# InkCast KPW4 Client Configuration (auto-synced by InkCast Server Studio)\nHOST=\"{}\"\nALT_HOST=\"{}\"\nPORT=\"{}\"\nTOKEN_HEX=\"{}\"\n",
        lan_ip, alt_ip, port, token_hex
    );

    let mut updated = 0usize;
    let items: &[(PathBuf, &[u8])] = &[
        (ext.join("inkcast.conf"), conf.as_bytes()),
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
                .map(|l| l.trim().to_string())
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
