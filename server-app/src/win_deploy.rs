//! Zero-config Windows 1-click deployment & runtime manager (Docker-Desktop-free WSL2 + static runc + Redroid).
//! - Single UAC elevation (`setup-elevated.ps1`) enables WSL2, sets `.wslconfig` kernel (with backup),
//!   opens Firewall TCP 8766 / UDP 8767, and registers one-shot `RunOnce` if a reboot is needed.
//! - Daily startup runs completely unprivileged (`wsl.exe -d InkCast-Redroid -- /opt/inkcast/start-redroid.sh`).
//! - Built-in Fanqie APK installer (local file picker via `GetOpenFileNameW` or official download).

use crate::engine::ServerEngine;
use inkcast_server::backend::adb_command;
use std::ffi::c_void;
use std::fs;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const WSL_DISTRO_NAME: &str = "InkCast-Redroid";
pub const EXIT_REBOOT_REQUIRED: u32 = 3010;
const WINDOWS_BUNDLE_URL: &str = "https://github.com/shisandudetaipingyang/inkcast-kpw4/releases/latest/download/InkCast-Windows-Offline.zip";

type HWND = *mut c_void;
type HANDLE = *mut c_void;
type HINSTANCE = *mut c_void;
type HKEY = *mut c_void;

#[repr(C)]
struct SHELLEXECUTEINFOW {
    cb_size: u32,
    f_mask: u32,
    hwnd: HWND,
    lp_verb: *const u16,
    lp_file: *const u16,
    lp_parameters: *const u16,
    lp_directory: *const u16,
    n_show: i32,
    h_inst_app: HINSTANCE,
    lp_id_list: *mut c_void,
    lp_class: *const u16,
    hkey_class: HKEY,
    dw_hot_key: u32,
    h_icon_or_monitor: HANDLE,
    h_process: HANDLE,
}

#[repr(C)]
struct OPENFILENAMEW {
    l_struct_size: u32,
    hwnd_owner: HWND,
    h_instance: HINSTANCE,
    lpstr_filter: *const u16,
    lpstr_custom_filter: *mut u16,
    n_max_cust_filter: u32,
    n_filter_index: u32,
    lpstr_file: *mut u16,
    n_max_file: u32,
    lpstr_file_title: *mut u16,
    n_max_file_title: u32,
    lpstr_initial_dir: *const u16,
    lpstr_title: *const u16,
    flags: u32,
    n_file_offset: u16,
    n_file_extension: u16,
    lpstr_def_ext: *const u16,
    l_cust_data: isize,
    lpfn_hook: *const c_void,
    lp_template_name: *const u16,
    pv_reserved: *mut c_void,
    dw_reserved: u32,
    flags_ex: u32,
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteExW(p_exec_info: *mut SHELLEXECUTEINFOW) -> i32;
}

#[link(name = "comdlg32")]
extern "system" {
    fn GetOpenFileNameW(lpofn: *mut OPENFILENAMEW) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn WaitForSingleObject(h_handle: HANDLE, dw_milliseconds: u32) -> u32;
    fn GetExitCodeProcess(h_process: HANDLE, lp_exit_code: *mut u32) -> i32;
    fn CloseHandle(h_object: HANDLE) -> i32;
}

const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
const INFINITE: u32 = 0xFFFF_FFFF;
const SW_HIDE: i32 = 0;
const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
const OFN_NOCHANGEDIR: u32 = 0x0000_0008;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wsl_cmd() -> Command {
    let mut cmd = Command::new("wsl.exe");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn ps_cmd() -> Command {
    let mut cmd = Command::new("powershell.exe");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Decode `wsl.exe` stdout which is often UTF-16LE (with or without BOM, ASCII or CJK).
fn decode_wsl_output(bytes: &[u8]) -> String {
    let has_utf16_bom = bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE;
    let nul_count = bytes.iter().filter(|&&b| b == 0).count();
    let looks_utf16le = bytes.len() >= 2 && (has_utf16_bom || nul_count * 4 >= bytes.len());
    if looks_utf16le {
        let slice = if has_utf16_bom { &bytes[2..] } else { bytes };
        let mut u16s = Vec::with_capacity(slice.len() / 2);
        for ch in slice.chunks_exact(2) {
            u16s.push(u16::from_le_bytes([ch[0], ch[1]]));
        }
        String::from_utf16_lossy(&u16s)
            .trim_start_matches('\u{feff}')
            .to_string()
    } else {
        String::from_utf8_lossy(bytes).replace('\0', "").to_string()
    }
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn runtime_dir() -> PathBuf {
    exe_dir().join("runtime")
}

fn nonempty_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

pub fn has_offline_bundle() -> bool {
    let rt = runtime_dir();
    nonempty_file(&rt.join("inkcast-wsl-rootfs.tar.gz"))
        && nonempty_file(&rt.join("bzImage-wsl2-binderfs"))
        && nonempty_file(&rt.join("setup-elevated.ps1"))
        && nonempty_file(&rt.join("ADBKeyboard.apk"))
        && nonempty_file(&rt.join("adb.exe"))
        && nonempty_file(&rt.join("AdbWinApi.dll"))
        && nonempty_file(&rt.join("AdbWinUsbApi.dll"))
}

static WSL_INSTALLED_CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();

pub fn invalidate_wsl_cache() {
    if let Some(lock) = WSL_INSTALLED_CACHE.get() {
        if let Ok(mut g) = lock.lock() {
            *g = None;
        }
    }
}

pub fn is_wsl_distro_installed() -> bool {
    let lock = WSL_INSTALLED_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = lock.lock() {
        if let Some((ts, val)) = *g {
            if ts.elapsed() < Duration::from_secs(15) {
                return val;
            }
        }
    }
    let val = match wsl_cmd().args(["-l", "-q"]).output() {
        Ok(out) if out.status.success() => {
            let text = decode_wsl_output(&out.stdout);
            text.lines()
                .any(|l| l.trim().eq_ignore_ascii_case(WSL_DISTRO_NAME))
        }
        _ => false,
    };
    if let Ok(mut g) = lock.lock() {
        *g = Some((Instant::now(), val));
    }
    val
}

/// Gracefully stop Redroid inside our isolated `InkCast-Redroid` WSL2 distro and terminate ONLY
/// our own distro (never `--shutdown`, so other user WSL distros remain untouched). Reclaims 100%
/// of Redroid RAM & CPU immediately when the user stops the server or closes the Windows app.
pub fn stop_wsl_redroid_graceful() {
    if !is_wsl_distro_installed() {
        return;
    }
    let _ = wsl_cmd()
        .args(["-d", WSL_DISTRO_NAME, "--", "/opt/inkcast/stop-redroid.sh"])
        .output();
    let _ = wsl_cmd().args(["--terminate", WSL_DISTRO_NAME]).output();
}

pub fn is_wslconfig_ready() -> bool {
    let Ok(profile) = std::env::var("USERPROFILE") else {
        return false;
    };
    let path = PathBuf::from(profile).join(".wslconfig");
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    content
        .to_ascii_lowercase()
        .contains("bzimage-wsl2-binderfs")
}

pub fn needs_first_time_deploy() -> bool {
    !has_offline_bundle() || !is_wsl_distro_installed() || !is_wslconfig_ready()
}

fn wsl_data_dir() -> PathBuf {
    // Prefer %LOCALAPPDATA%\InkCast\wsl-redroid when ASCII-only; fall back to pure-ASCII
    // %ProgramData%\InkCast\wsl-redroid on Chinese/non-ASCII Windows usernames so WSL2 VHD import never fails.
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        if !la.is_empty() && la.is_ascii() {
            return PathBuf::from(la).join("InkCast").join("wsl-redroid");
        }
    }
    if let Ok(pd) = std::env::var("ProgramData") {
        if !pd.is_empty() && pd.is_ascii() {
            return PathBuf::from(pd).join("InkCast").join("wsl-redroid");
        }
    }
    PathBuf::from(r"C:\ProgramData\InkCast\wsl-redroid")
}

/// Run `runtime/setup-elevated.ps1` once with Windows UAC elevation.
/// Returns `Ok(0)` when system features/firewall/`.wslconfig` are ready,
/// `Ok(3010)` when WSL2 was just enabled and a reboot is required (RunOnce already armed).
fn run_elevated_setup(hwnd: HWND) -> io::Result<u32> {
    let rt = runtime_dir();
    let script = rt.join("setup-elevated.ps1");
    let kernel = rt.join("bzImage-wsl2-binderfs");
    let exe_path =
        std::env::current_exe().unwrap_or_else(|_| exe_dir().join("InkCast-Windows.exe"));

    if !script.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "缺少 runtime\\setup-elevated.ps1，请确认已完整解压离线包",
        ));
    }

    let target_profile = std::env::var("USERPROFILE").unwrap_or_default();
    let params = format!(
        "-NoProfile -ExecutionPolicy Bypass -File \"{}\" -KernelPath \"{}\" -ResumeExe \"{}\" -TargetUserProfile \"{}\"",
        script.display(),
        kernel.display(),
        exe_path.display(),
        target_profile
    );
    let verb_w = to_wide("runas");
    let file_w = to_wide("powershell.exe");
    let params_w = to_wide(&params);
    let dir_w = to_wide(&rt.display().to_string());

    let mut sei = SHELLEXECUTEINFOW {
        cb_size: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        f_mask: SEE_MASK_NOCLOSEPROCESS,
        hwnd,
        lp_verb: verb_w.as_ptr(),
        lp_file: file_w.as_ptr(),
        lp_parameters: params_w.as_ptr(),
        lp_directory: dir_w.as_ptr(),
        n_show: SW_HIDE,
        h_inst_app: ptr::null_mut(),
        lp_id_list: ptr::null_mut(),
        lp_class: ptr::null(),
        hkey_class: ptr::null_mut(),
        dw_hot_key: 0,
        h_icon_or_monitor: ptr::null_mut(),
        h_process: ptr::null_mut(),
    };

    let ok = unsafe { ShellExecuteExW(&mut sei) };
    if ok == 0 || sei.h_process.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "已取消管理员授权，无法自动开启 WSL2 和配置防火墙",
        ));
    }

    let mut code: u32 = 1;
    unsafe {
        WaitForSingleObject(sei.h_process, INFINITE);
        GetExitCodeProcess(sei.h_process, &mut code);
        CloseHandle(sei.h_process);
    }
    Ok(code)
}

fn clear_runonce_key() {
    let _ = ps_cmd()
        .args([
            "-NoProfile",
            "-Command",
            "Remove-ItemProperty -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\RunOnce' -Name 'InkCastDeployResume' -ErrorAction SilentlyContinue",
        ])
        .output();
}

fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn windows_bundle_url() -> String {
    let candidate = std::env::var("INKCAST_WINDOWS_BUNDLE_URL").unwrap_or_default();
    if candidate.starts_with("https://github.com/shisandudetaipingyang/inkcast-kpw4/releases/")
        && candidate.ends_with("InkCast-Windows-Offline.zip")
    {
        candidate
    } else {
        WINDOWS_BUNDLE_URL.to_string()
    }
}

/// Recover a partially copied or single-executable Windows package before any WSL work.
/// The release ZIP contains the exact Redroid rootfs, BinderFS kernel, ADB platform tools,
/// setup scripts and keyboard APK needed by a clean Windows 10/11 installation. The archive
/// is downloaded to a temporary file, checked against the published SHA256SUMS.txt, extracted
/// into a staging directory, and copied into the executable's runtime directory after validation.
fn ensure_runtime_bundle(engine: &ServerEngine) -> io::Result<()> {
    if has_offline_bundle() {
        return Ok(());
    }

    let rt = runtime_dir();
    fs::create_dir_all(&rt)?;
    let temp_root =
        std::env::temp_dir().join(format!("inkcast-windows-bootstrap-{}", std::process::id()));
    let zip_path = temp_root.join("InkCast-Windows-Offline.zip");
    let sum_path = temp_root.join("SHA256SUMS.txt");
    let extract_dir = temp_root.join("extract");
    let url = windows_bundle_url();
    let url_ps = ps_quote(&url);
    let sum_url = url.replace("/InkCast-Windows-Offline.zip", "/SHA256SUMS.txt");
    let sum_url_ps = ps_quote(&sum_url);
    let zip_ps = ps_quote(&zip_path.display().to_string());
    let sum_ps = ps_quote(&sum_path.display().to_string());
    let extract_ps = ps_quote(&extract_dir.display().to_string());
    let runtime_ps = ps_quote(&rt.display().to_string());
    let script = format!(
        r#"[Net.ServicePointManager]::SecurityProtocol=[Net.SecurityProtocolType]::Tls12;
$ProgressPreference='SilentlyContinue';
$ErrorActionPreference='Stop';
$tmp=Split-Path -Parent {zip};
New-Item -ItemType Directory -Force -Path $tmp | Out-Null;
Remove-Item -LiteralPath {zip},{sum},{extract} -Force -Recurse -ErrorAction SilentlyContinue;
function Download-WithRetry([string]$uri,[string]$out,[int]$timeout) {{
    for ($attempt=1; $attempt -le 3; $attempt++) {{
        try {{
            Invoke-WebRequest -UseBasicParsing -Uri $uri -OutFile $out -TimeoutSec $timeout;
            if ((Get-Item -LiteralPath $out).Length -gt 0) {{ return }}
        }} catch {{
            if ($attempt -eq 3) {{ throw }}
        }}
        Remove-Item -LiteralPath $out -Force -ErrorAction SilentlyContinue;
        Start-Sleep -Seconds 2;
    }}
    throw '下载失败'
}};
Download-WithRetry {url} ({zip} + '.part') 1800;
Move-Item -LiteralPath ({zip} + '.part') -Destination {zip} -Force;
Download-WithRetry {sumurl} {sum} 60;
$line=Get-Content -LiteralPath {sum} | Where-Object {{ $_ -match '\sInkCast-Windows-Offline\.zip$' }} | Select-Object -First 1;
if (-not $line) {{ throw '发布包缺少 SHA256 校验值' }};
$expected=($line -split '\s+')[0].ToLowerInvariant();
$actual=(Get-FileHash -Algorithm SHA256 -LiteralPath {zip}).Hash.ToLowerInvariant();
if ($actual -ne $expected) {{ throw ('Windows 包 SHA256 校验失败: ' + $actual) }};
Expand-Archive -LiteralPath {zip} -DestinationPath {extract} -Force;
$source=(Get-ChildItem -LiteralPath {extract} -Directory -Recurse | Where-Object {{ $_.Name -eq 'runtime' }} | Select-Object -First 1);
if (-not $source) {{ throw 'Windows 包内缺少 runtime 目录' }};
$required=@('inkcast-wsl-rootfs.tar.gz','bzImage-wsl2-binderfs','setup-elevated.ps1','ADBKeyboard.apk','adb.exe','AdbWinApi.dll','AdbWinUsbApi.dll');
foreach ($name in $required) {{ $item=Join-Path $source.FullName $name; if (-not (Test-Path -LiteralPath $item)) {{ throw ('Windows 包缺少 runtime\\' + $name) }} }};
New-Item -ItemType Directory -Force -Path {runtime} | Out-Null;
Copy-Item -Path (Join-Path $source.FullName '*') -Destination {runtime} -Recurse -Force;
if (-not (Test-Path -LiteralPath (Join-Path {runtime} 'inkcast-wsl-rootfs.tar.gz'))) {{ throw 'runtime 复制失败' }};
Remove-Item -LiteralPath {extract},{zip},{sum} -Force -Recurse -ErrorAction SilentlyContinue"#,
        zip = zip_ps,
        sum = sum_ps,
        extract = extract_ps,
        url = url_ps,
        sumurl = sum_url_ps,
        runtime = runtime_ps,
    );

    engine.log("未找到完整 Windows runtime，正在下载并校验 Redroid 一键部署包（约 1 GB）...");
    fs::create_dir_all(&temp_root)?;
    let result = ps_cmd()
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output()?;
    if !result.status.success() || !has_offline_bundle() {
        let stderr = String::from_utf8_lossy(&result.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&result.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(io::Error::new(
            io::ErrorKind::Other,
            if detail.is_empty() {
                format!("Redroid Windows 部署包下载失败，请检查网络或访问 {}", url)
            } else {
                format!("Redroid Windows 部署包下载失败: {}", detail)
            },
        ));
    }
    engine.log("✓ Redroid、ADB 依赖和 WSL 启动文件已准备完成");
    Ok(())
}

fn ensure_adb_keyboard(ser: &str) -> io::Result<()> {
    let adbkb = runtime_dir().join("ADBKeyboard.apk");
    if !adbkb.is_file() {
        return Ok(());
    }
    let has_kb = adb_command()
        .args(["-s", ser, "shell", "pm path com.android.adbkeyboard"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("package:"))
        .unwrap_or(false);
    if !has_kb {
        let out = adb_command()
            .args(["-s", ser, "install", "-r", &adbkb.display().to_string()])
            .output()?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(io::Error::new(
                io::ErrorKind::Other,
                if err.is_empty() {
                    "ADBKeyboard 安装失败".to_string()
                } else {
                    err
                },
            ));
        }
    }
    let verified = adb_command()
        .args(["-s", ser, "shell", "pm path com.android.adbkeyboard"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("package:"))
        .unwrap_or(false);
    if !verified {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ADBKeyboard 安装后未检测到 com.android.adbkeyboard",
        ));
    }
    Ok(())
}

fn install_fanqie_at_serial(engine: &ServerEngine, ser: &str, apk: &Path) -> io::Result<()> {
    engine.log(format!(
        "正在安装番茄小说 {} ...",
        apk.file_name().and_then(|s| s.to_str()).unwrap_or("APK")
    ));
    let out = adb_command()
        .args(["-s", ser, "install", "-r", &apk.display().to_string()])
        .output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Err(io::Error::new(
            io::ErrorKind::Other,
            if err.is_empty() { stdout } else { err },
        ));
    }
    let verified = adb_command()
        .args(["-s", ser, "shell", "pm path com.dragon.read"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("package:"))
        .unwrap_or(false);
    if !verified {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "安装后的 APK 未检测到 com.dragon.read",
        ));
    }
    engine.fanqie_installed.store(true, Ordering::Release);
    let _ = adb_command()
        .args([
            "-s",
            ser,
            "shell",
            "cmd deviceidle whitelist +com.dragon.read >/dev/null 2>&1 || true; \
             COMP=$(cmd package resolve-activity --brief com.dragon.read 2>/dev/null | tail -n 1); \
             case \"$COMP\" in com.dragon.read/*) ;; *) COMP='com.dragon.read/.pages.splash.SplashActivity' ;; esac; \
             am start -n \"$COMP\" -f 0x10200000 >/dev/null 2>&1 || true",
        ])
        .output();
    engine.log("✓ 番茄小说已安装到 Redroid 并启动");
    Ok(())
}

fn download_fanqie_apk_blocking(engine: &ServerEngine) -> io::Result<PathBuf> {
    engine.log("正在从番茄小说官网获取最新安装包（约 150 MB）...");
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dst =
        std::env::temp_dir().join(format!("inkcast_fanqie_{}_{}.apk", std::process::id(), ts));
    let dst_ps = dst
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('\'', "''");
    let ps_script = format!(
        "[Net.ServicePointManager]::SecurityProtocol=[Net.SecurityProtocolType]::Tls12; \
         $ProgressPreference='SilentlyContinue'; \
         $html=(Invoke-WebRequest -UseBasicParsing -Uri 'https://www.changdunovel.com/' -TimeoutSec 20).Content; \
         $m=[regex]::Match($html, 'https://[^\"\\x27\\s<>]+\\.apk[^\"\\x27\\s<>]*'); \
         if ($m.Success) {{ $downloadUrl=$m.Value }} else {{ $downloadUrl='https://fqnovel.ugurl.cn/ncX3' }}; \
         $u=[System.Uri]$downloadUrl; $h=$u.Host.ToLowerInvariant(); \
         if ($u.Scheme -ne 'https' -or -not ($h -match '(^|\\.)(changdunovel\\.com|fanqienovel\\.com|bytedance\\.com|byteimg\\.com|bytedtos\\.com|snssdk\\.com|toutiao\\.com|pstatp\\.com|bytecdn\\.cn|zjcdn\\.com|bytegoofy\\.com|ugurl\\.cn|ugapk\\.cn)$')) {{ exit 3 }}; \
         $resp=Invoke-WebRequest -UseBasicParsing -Uri $downloadUrl -OutFile '{}' -TimeoutSec 180 -PassThru; \
         $final=[System.Uri]$resp.BaseResponse.ResponseUri; $fh=$final.Host.ToLowerInvariant(); \
         if ($final.Scheme -ne 'https' -or -not ($fh -match '(^|\\.)(changdunovel\\.com|fanqienovel\\.com|bytedance\\.com|byteimg\\.com|bytedtos\\.com|snssdk\\.com|toutiao\\.com|pstatp\\.com|bytecdn\\.cn|zjcdn\\.com|bytegoofy\\.com|ugurl\\.cn|ugapk\\.cn)$') -or -not $final.AbsolutePath.ToLowerInvariant().EndsWith('.apk')) {{ Remove-Item '{}' -Force -ErrorAction SilentlyContinue; exit 4 }}; \
         if ((Get-Item '{}').Length -gt 536870912) {{ Remove-Item '{}' -Force -ErrorAction SilentlyContinue; exit 5 }}",
        dst_ps.clone(),
        dst_ps.clone(),
        dst_ps.clone(),
        dst_ps,
    );
    let res = ps_cmd()
        .args(["-NoProfile", "-Command", &ps_script])
        .output()?;
    if !res.status.success()
        || !dst.is_file()
        || fs::metadata(&dst).map(|m| m.len() == 0).unwrap_or(true)
    {
        let err = String::from_utf8_lossy(&res.stderr).trim().to_string();
        let _ = fs::remove_file(&dst);
        return Err(io::Error::new(
            io::ErrorKind::Other,
            if err.is_empty() {
                "番茄官网下载失败或返回地址未通过 HTTPS 域名校验".to_string()
            } else {
                err
            },
        ));
    }
    Ok(dst)
}

fn ensure_bundled_fanqie(engine: &ServerEngine, ser: &str) -> io::Result<()> {
    let installed = adb_command()
        .args(["-s", ser, "shell", "pm path com.dragon.read"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("package:"))
        .unwrap_or(false);
    if installed {
        engine.log("已检测到番茄小说，跳过离线安装");
        return Ok(());
    }

    let bundled = runtime_dir().join("fanqie.apk");
    if bundled.is_file() {
        return install_fanqie_at_serial(engine, ser, &bundled);
    }
    let downloaded = download_fanqie_apk_blocking(engine)?;
    let result = install_fanqie_at_serial(engine, ser, &downloaded);
    let _ = fs::remove_file(&downloaded);
    result
}

/// Start Redroid inside the isolated `InkCast-Redroid` WSL2 distro (no admin rights needed!)
/// and wait for ADB (`127.0.0.1:5550` or `5555`) to become online.
pub fn ensure_wsl_redroid_awake(engine: &ServerEngine) -> io::Result<()> {
    if !is_wsl_distro_installed() {
        return Ok(());
    }
    // Fast check: only skip WSL wake when Redroid is genuinely booted & responding over ADB
    // (avoids false positive when socat listens on 5550 after runc crashed).
    let sa5550 = SocketAddr::from(([127, 0, 0, 1], 5550));
    if TcpStream::connect_timeout(&sa5550, Duration::from_millis(200)).is_ok() {
        let ser = "127.0.0.1:5550";
        let _ = adb_command().args(["connect", ser]).output();
        let booted = adb_command()
            .args(["-s", ser, "shell", "getprop sys.boot_completed"])
            .output()
            .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "1")
            .unwrap_or(false);
        if booted {
            ensure_adb_keyboard(ser)?;
            return Ok(());
        }
    }

    engine.log("正在唤醒内置 Redroid 安卓环境（免 Docker Desktop · 省内存低占用模式）...");
    // Idempotently apply low-RAM/low-CPU Redroid OCI tuning (12fps, 384MB Dalvik cap, 128K logd)
    // so both fresh and already-imported Windows WSL2 distros get instant resource savings!
    let _ = wsl_cmd()
        .args([
            "-d",
            WSL_DISTRO_NAME,
            "--",
            "/bin/sh",
            "-c",
            "CFG=/opt/inkcast/bundle/config.json; [ -f \"$CFG\" ] && \
             sed -i 's/androidboot.redroid_fps=15/androidboot.redroid_fps=12/g; s/persist.logd.size=256K/persist.logd.size=128K/g' \"$CFG\" && \
             (grep -q 'dalvik.vm.heapsize' \"$CFG\" || sed -i 's|\"persist.logd.size=128K\",|\"persist.logd.size=128K\",\"dalvik.vm.heapstartsize=16m\",\"dalvik.vm.heapgrowthlimit=192m\",\"dalvik.vm.heapsize=384m\",\"dalvik.vm.heaptargetutilization=0.75\",\"ro.surface_flinger.max_frame_buffer_acquired_buffers=2\",|' \"$CFG\") || true",
        ])
        .output();
    let out = wsl_cmd()
        .args(["-d", WSL_DISTRO_NAME, "--", "/opt/inkcast/start-redroid.sh"])
        .output()?;
    if !out.status.success() {
        let err = decode_wsl_output(&out.stderr).trim().to_string();
        let stdout = decode_wsl_output(&out.stdout).trim().to_string();
        let diag = wsl_cmd()
            .args([
                "-d",
                WSL_DISTRO_NAME,
                "--",
                "/bin/sh",
                "-c",
                "printf '%s\\n' '--- runc state ---'; runc state inkcast-redroid 2>&1 || true; printf '%s\\n' '--- redroid log ---'; tail -n 80 /var/log/redroid-start.log 2>/dev/null || true",
            ])
            .output()
            .map(|o| decode_wsl_output(&o.stdout))
            .unwrap_or_default();
        let detail = [err, stdout, diag]
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!(
                "启动 Redroid 失败: {} {}",
                detail, "(请确认电脑已在 BIOS 开启虚拟化 VT-x/SVM)"
            ),
        ));
    }

    // Wait up to 40s for Redroid adbd to come online
    let deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < deadline {
        for port in [5550u16, 5555u16] {
            let sa = SocketAddr::from(([127, 0, 0, 1], port));
            if TcpStream::connect_timeout(&sa, Duration::from_millis(200)).is_ok() {
                let ser = format!("127.0.0.1:{}", port);
                let _ = adb_command().args(["connect", &ser]).output();
                let st = adb_command()
                    .args(["-s", &ser, "shell", "getprop sys.boot_completed"])
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_default();
                if st == "1" {
                    ensure_adb_keyboard(&ser)?;
                    return Ok(());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(800));
    }
    let diag = wsl_cmd()
        .args([
            "-d",
            WSL_DISTRO_NAME,
            "--",
            "/bin/sh",
            "-c",
            "printf '%s\\n' '--- runc state ---'; runc state inkcast-redroid 2>&1 || true; printf '%s\\n' '--- redroid log ---'; tail -n 80 /var/log/redroid-start.log 2>/dev/null || true",
        ])
        .output()
        .map(|o| decode_wsl_output(&o.stdout))
        .unwrap_or_default();
    let detail = if diag.trim().is_empty() {
        String::new()
    } else {
        format!("诊断信息：{}", diag.trim())
    };
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "Redroid 启动超时（40秒），请重试或检查是否开启 BIOS 虚拟化。{}",
            detail
        ),
    ))
}

/// Full zero-config 1-click deployment for a blank Windows 10/11 PC.
pub fn run_one_click_deploy(engine: Arc<ServerEngine>, hwnd_raw: usize) {
    if engine.deploying.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let res = deploy_inner(&engine, hwnd_raw as HWND);
        match res {
            Ok(true) => {
                // Reboot required after enabling WSL2 optional features
                engine.needs_reboot.store(true, Ordering::Release);
                engine.log("✓ WSL2 基础组件已开启！请重启电脑，重启后会自动继续完成最后一步");
            }
            Ok(false) => {
                engine.needs_reboot.store(false, Ordering::Release);
                clear_runonce_key();
                engine.log("✓ Windows 一键部署全部完成，正在自动启动阅读服务...");
                engine.deploying.store(false, Ordering::SeqCst);
                engine.start_async();
                return;
            }
            Err(e) => {
                engine.log(format!("✗ 一键部署失败: {}", e));
            }
        }
        engine.deploying.store(false, Ordering::SeqCst);
    });
}

fn deploy_inner(engine: &ServerEngine, hwnd: HWND) -> io::Result<bool> {
    // A copied executable or a partially extracted ZIP is recoverable. Download and verify
    // the complete runtime before asking for elevation so the first click stays self-contained.
    ensure_runtime_bundle(engine)?;

    // Step 1: Elevated one-time setup (WSL2 features + .wslconfig BinderFS kernel + Firewall rules)
    engine.log("步骤 1/3：正在配置 WSL2 内核与防火墙（请点击弹出的管理员「是」）...");
    let rc = run_elevated_setup(hwnd)?;
    if rc == EXIT_REBOOT_REQUIRED {
        return Ok(true);
    }
    if rc != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("系统环境配置脚本返回错误码 {}", rc),
        ));
    }

    // Ensure WSL uses our freshly written .wslconfig BinderFS kernel
    let _ = wsl_cmd().arg("--shutdown").output();

    // Step 2: Offline import InkCast-Redroid WSL2 distro (zero Docker Hub / zero network!)
    invalidate_wsl_cache();
    if !is_wsl_distro_installed() {
        engine.log("步骤 2/3：正在离线导入精简 Redroid 环境（约需 20–40 秒，全程免联网）...");
        let data_dir = wsl_data_dir();
        fs::create_dir_all(&data_dir)?;
        let rootfs = runtime_dir().join("inkcast-wsl-rootfs.tar.gz");
        let out = wsl_cmd()
            .args([
                "--import",
                WSL_DISTRO_NAME,
                &data_dir.display().to_string(),
                &rootfs.display().to_string(),
                "--version",
                "2",
            ])
            .output()?;
        if !out.status.success() {
            let err = decode_wsl_output(&out.stderr);
            let sout = decode_wsl_output(&out.stdout);
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("WSL2 导入失败: {} {}", err.trim(), sout.trim()),
            ));
        }
    } else {
        engine.log("步骤 2/3：检测到 InkCast-Redroid 环境已导入，跳过重复导入");
    }

    // Step 3: Boot Redroid via static runc inside WSL2, then install the bundled app.
    invalidate_wsl_cache();
    engine.log("步骤 3/3：正在首次拉起 Redroid 安卓内核与 ADB...");
    ensure_wsl_redroid_awake(engine)?;
    ensure_bundled_fanqie(engine, "127.0.0.1:5550")?;
    Ok(false)
}

/// Native Windows Open File dialog to pick a local Fanqie `.apk`.
pub fn pick_apk_file_dialog(hwnd: HWND) -> Option<PathBuf> {
    let mut file_buf = vec![0u16; 1024];
    let filter: Vec<u16> = "Android 安装包 (*.apk)\0*.apk\0所有文件 (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title = to_wide("请选择番茄小说 APK 安装包");
    let mut ofn = OPENFILENAMEW {
        l_struct_size: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwnd_owner: hwnd,
        h_instance: ptr::null_mut(),
        lpstr_filter: filter.as_ptr(),
        lpstr_custom_filter: ptr::null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: file_buf.as_mut_ptr(),
        n_max_file: file_buf.len() as u32,
        lpstr_file_title: ptr::null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: ptr::null(),
        lpstr_title: title.as_ptr(),
        flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: ptr::null(),
        l_cust_data: 0,
        lpfn_hook: ptr::null(),
        lp_template_name: ptr::null(),
        pv_reserved: ptr::null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let nul = file_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(file_buf.len());
    let path_str = String::from_utf16_lossy(&file_buf[..nul]);
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

/// Install a local Fanqie `.apk` into Redroid, optimize, and launch Fanqie.
pub fn install_fanqie_local_async(engine: Arc<ServerEngine>, apk_path: PathBuf) {
    std::thread::spawn(move || {
        if let Err(e) = install_apk_blocking(&engine, &apk_path) {
            engine.log(format!("✗ 安装番茄小说失败: {}", e));
        }
    });
}

/// Download official Fanqie Novel APK from changdunovel.com with strict HTTPS domain allowlist
/// and exclusive temp file (fixes A-03: domain whitelist, exclusive temp path, no silent `-g` grants).
pub fn download_and_install_fanqie_async(engine: Arc<ServerEngine>) {
    static DL_LOCK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if DL_LOCK.swap(true, Ordering::SeqCst) {
        engine.log("已在下载番茄小说安装包，请稍候...");
        return;
    }
    std::thread::spawn(move || {
        struct ResetFlag(&'static std::sync::atomic::AtomicBool);
        impl Drop for ResetFlag {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _dl_guard = ResetFlag(&DL_LOCK);
        match download_fanqie_apk_blocking(&engine) {
            Ok(dst) => {
                if let Err(e) = install_apk_blocking(&engine, &dst) {
                    engine.log(format!("✗ 安装番茄小说失败: {}", e));
                }
                let _ = fs::remove_file(&dst);
            }
            Err(e) => engine.log(format!("✗ 自动下载失败: {}", e)),
        }
    });
}

fn install_apk_blocking(engine: &ServerEngine, apk_path: &Path) -> io::Result<()> {
    let serial = engine.current_adb_serial();
    engine.log(format!(
        "正在安装 {} ...",
        apk_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("APK")
    ));
    // Do NOT pass `-g` (avoids silently granting all dangerous Android runtime permissions)
    let out = adb_command()
        .args([
            "-s",
            &serial,
            "install",
            "-r",
            &apk_path.display().to_string(),
        ])
        .output()?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let sout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Err(io::Error::new(
            io::ErrorKind::Other,
            if msg.is_empty() { sout } else { msg },
        ));
    }
    let has_fanqie = adb_command()
        .args(["-s", &serial, "shell", "pm path com.dragon.read"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("package:"))
        .unwrap_or(false);
    if !has_fanqie {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "安装的 APK 不是番茄小说 (com.dragon.read)",
        ));
    }
    engine.fanqie_installed.store(true, Ordering::Release);
    engine.log("✓ 番茄小说安装成功！正在启动并后台预编译加速...");
    let _ = adb_command()
        .args([
            "-s",
            &serial,
            "shell",
            "cmd deviceidle whitelist +com.dragon.read >/dev/null 2>&1 || true; \
             COMP=$(cmd package resolve-activity --brief com.dragon.read 2>/dev/null | tail -n 1); \
             case \"$COMP\" in com.dragon.read/*) ;; *) COMP='com.dragon.read/.pages.splash.SplashActivity' ;; esac; \
             am start -n \"$COMP\" -f 0x10200000 >/dev/null 2>&1 || true; \
             nohup sh -c 'cmd package compile -m speed-profile com.dragon.read >/dev/null 2>&1' >/dev/null 2>&1 &",
        ])
        .output();
    Ok(())
}
