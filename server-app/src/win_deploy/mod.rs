//! Windows adapters for the portable deployment state machine.
mod apk;
mod download;
mod runtime;
pub mod uninstall;
mod wsl;
use crate::deploy_core::state::DeploymentState;
use crate::deploy_core::{
    lock::OperationLocks,
    state::{self, Completed, InstallState},
    txn,
};
use crate::engine::ServerEngine;
pub use apk::{download_and_install_fanqie_async, install_fanqie_local_async};
use base64::Engine;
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
pub use wsl::{ensure_wsl_redroid_awake, stop_wsl_redroid_graceful};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const WSL_DISTRO_NAME: &str = "InkCast-Redroid";
pub const EXIT_REBOOT_REQUIRED: u32 = 3010;
const WINDOWS_BUNDLE_URL: &str = "https://github.com/shisandudetaipingyang/inkcast-kpw4/releases/latest/download/InkCast-Windows-Offline.zip";

#[allow(clippy::upper_case_acronyms)]
type HWND = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HANDLE = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HINSTANCE = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HKEY = *mut c_void;

#[allow(clippy::upper_case_acronyms)]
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

#[allow(clippy::upper_case_acronyms)]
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
    let mut cmd = Command::new(system32().join("wsl.exe"));
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn ps_cmd() -> Command {
    let mut cmd = Command::new(ps_path());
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
        for ch in slice.as_chunks::<2>().0 {
            u16s.push(u16::from_le_bytes(*ch));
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

pub fn managed_install() -> bool {
    local().is_ok_and(|p| p.join("install-state.json").is_file()) || is_wsl_distro_installed()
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

fn system32() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()))
        .join("System32")
}
fn ps_path() -> PathBuf {
    system32().join(r"WindowsPowerShell\v1.0\powershell.exe")
}

fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
fn ps(script: &str) -> io::Result<String> {
    let script=format!("$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); {script}");
    checked(ps_cmd().args(["-NoProfile", "-NonInteractive", "-Command", &script]))
}
fn checked(cmd: &mut Command) -> io::Result<String> {
    let output = cmd.output()?;
    let text = decode_wsl_output(&output.stdout).trim().to_owned();
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{} {} {}",
            output.status,
            decode_wsl_output(&output.stderr).trim(),
            text
        )));
    }
    Ok(text)
}

fn elevated(hwnd: HWND, script: &str, args: &str) -> io::Result<u32> {
    // Execute the embedded script directly. No shared writable PS1 is re-opened after UAC.
    let script = format!("& {{\n{}\n}} {args}", script.trim_start_matches('\u{feff}'));
    let bytes: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let payload = base64::engine::general_purpose::STANDARD.encode(bytes);
    let params = format!("-NoProfile -NonInteractive -EncodedCommand {payload}");
    if params.len() > 32000 {
        return Err(io::Error::other("提权脚本超出 Windows 命令行长度"));
    }
    let rt = system32();
    let verb_w = to_wide("runas");
    let file_w = to_wide(&ps_path().to_string_lossy());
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
            "未获得管理员授权，无法更新共享资源",
        ));
    }

    let mut code: u32 = 1;
    unsafe {
        let valid = WaitForSingleObject(sei.h_process, INFINITE) == 0
            && GetExitCodeProcess(sei.h_process, &mut code) != 0;
        CloseHandle(sei.h_process);
        if !valid {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(code)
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

const SETUP: &str = include_str!(concat!(env!("OUT_DIR"), "/setup-elevated.ps1"));
const KERNEL: &str = "bzImage-wsl2-binderfs";
const ROOTFS: &str = "inkcast-wsl-rootfs.tar.gz";
const RUN_KEY: &str = r"HKCU:\Software\Microsoft\Windows\CurrentVersion\RunOnce";

fn local() -> io::Result<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("InkCast"))
        .ok_or_else(|| io::Error::other("缺少 LOCALAPPDATA"))
}
fn normal(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
}
struct Context {
    dir: PathBuf,
    user: PathBuf,
    sid: String,
    profile: PathBuf,
    machine: PathBuf,
}
impl Context {
    fn new() -> io::Result<Self> {
        let sid = ps("[Security.Principal.WindowsIdentity]::GetCurrent().User.Value")?;
        if !sid.starts_with("S-1-") || !sid[4..].bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            return Err(io::Error::other("无效的用户 SID"));
        }
        Ok(Self {
            dir: exe_dir().canonicalize()?,
            user: local()?,
            sid,
            profile: std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::other("缺少用户目录"))?,
            machine: PathBuf::from(
                std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into()),
            )
            .join("InkCast"),
        })
    }
    fn lock(&self) -> io::Result<OperationLocks> {
        OperationLocks::acquire(&self.user, &self.sid, &self.dir)
    }
    fn state_path(&self) -> PathBuf {
        self.user.join("install-state.json")
    }
    fn load(&self) -> io::Result<Option<InstallState>> {
        let st = state::read::<InstallState>(&self.state_path())?;
        if let Some(s) = &st {
            if s.schema_version != 1
                || s.owner_sid != self.sid
                || s.install_dir != self.dir
                || s.wsl_distro != WSL_DISTRO_NAME
                || s.kernel_path != self.machine.join(KERNEL)
                || !self.known_data().contains(&s.wsl_data_dir)
                || s.instance_id.len() != 32
                || !s.instance_id.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(io::Error::other("安装记录不匹配，请使用原账户在原目录操作"));
            }
        }
        Ok(st)
    }
    fn save(&self, s: &InstallState) -> io::Result<()> {
        state::save(&self.state_path(), s)
    }
    fn known_data(&self) -> Vec<PathBuf> {
        vec![
            self.user.join("wsl-redroid"),
            self.machine.join("wsl-data").join(&self.sid),
            self.machine.join("wsl-redroid"),
        ]
    }
    fn fresh(&self) -> io::Result<InstallState> {
        let paths = self.known_data();
        let mut data = paths[usize::from(!self.user.to_string_lossy().is_ascii())].clone();
        if let Some(old) = wsl::registered_path()? {
            if !paths.contains(&old) {
                return Err(io::Error::other("同名 WSL 发行版路径不属于 InkCast"));
            }
            data = old;
        }
        Ok(InstallState {
            schema_version: 1,
            owner_sid: self.sid.clone(),
            instance_id: state::random_id()?,
            app_version: env!("CARGO_PKG_VERSION").into(),
            install_dir: self.dir.clone(),
            wsl_distro: WSL_DISTRO_NAME.into(),
            wsl_data_dir: data,
            kernel_path: self.machine.join(KERNEL),
            firewall_rules: vec!["InkCast-TCP-8766".into(), "InkCast-UDP-8767".into()],
            wslconfig: Default::default(),
            pending_resume: None,
            last_commit: None,
            registered: false,
            provisioned: false,
        })
    }
    fn run_once(&self, enable: bool) -> io::Result<()> {
        let cmd = ps_quote(&format!(
            "\"{}\" --resume-deploy",
            normal(&std::env::current_exe()?).display()
        ));
        let action = if enable {
            "if($old -and $old -ne $cmd){throw 'Conflicting RunOnce'}; if($cmd.Length -gt 260){throw 'RunOnce path too long'}; if(!(Test-Path $p)){New-Item $p -Force|Out-Null}; Set-ItemProperty -Path $p -Name $n -Value $cmd"
        } else {
            "if($old -eq $cmd){Remove-ItemProperty -Path $p -Name $n}"
        };
        ps(&format!("$p='{RUN_KEY}';$n='InkCastDeployResume';$cmd={cmd};$old=(Get-ItemProperty -Path $p -Name $n -ErrorAction SilentlyContinue).$n;{action}"))?;
        Ok(())
    }
}
pub fn pending_here() -> bool {
    exe_dir().join(txn::JOURNAL).exists()
        || local()
            .ok()
            .and_then(|p| {
                state::read::<InstallState>(&p.join("install-state.json"))
                    .ok()
                    .flatten()
            })
            .is_some_and(|s| s.pending_resume.is_some())
}
pub fn needs_first_time_deploy() -> bool {
    !runtime::complete(&runtime_dir())
        || !is_wsl_distro_installed()
        || !is_wslconfig_ready()
        || local()
            .ok()
            .and_then(|p| {
                state::read::<InstallState>(&p.join("install-state.json"))
                    .ok()
                    .flatten()
            })
            .is_none_or(|s| !s.provisioned || !s.registered || s.pending_resume.is_some())
}
pub fn run_one_click_deploy(engine: Arc<ServerEngine>, hwnd_raw: usize) {
    if !engine.begin_deployment() {
        return;
    }
    std::thread::spawn(move || match deploy_inner(&engine, hwnd_raw as HWND) {
        Ok(true) => engine.set_stage(DeploymentState::NeedsReboot, "请重启电脑以继续部署"),
        Ok(false) => engine.set_stage(DeploymentState::Ready, "阅读服务已就绪"),
        Err(e) => engine.set_stage(DeploymentState::Failed, &format!("部署失败: {e}")),
    });
}
fn deploy_inner(engine: &ServerEngine, hwnd: HWND) -> io::Result<bool> {
    let ctx = Context::new()?;
    let _locks = ctx.lock()?;
    let mut st = match ctx.load()? {
        Some(s) => s,
        None => ctx.fresh()?,
    };
    let Some(mut tx) = runtime::prepare(engine, &ctx, &mut st)? else {
        // A committed journal only needed cleanup. Start normally without another upgrade.
        let serial = ensure_wsl_redroid_awake(engine)?;
        engine.start_blocking_for_deploy(
            Some(&serial),
            st.last_commit.as_ref().map(|b| b.target_version.as_str()),
            false,
        )?;
        return Ok(false);
    };
    let result = (|| {
        let completed = st.pending_resume.as_ref().unwrap().completed_phase;
        if completed == Completed::Prepared {
            engine.set_stage(DeploymentState::Configuring, "配置 WSL2 内核与防火墙");
            let kernel = runtime_dir().join(KERNEL);
            let hash = crate::deploy_core::download_meta::digest(fs::File::open(&kernel)?)?;
            let args = format!(
                "-TargetUserSid {} -KernelPath {} -KernelSha256 {}",
                ctx.sid,
                ps_quote(&kernel.to_string_lossy()),
                hash
            );
            let rc = elevated(hwnd, SETUP, &args)?;
            if !matches!(rc, 0 | EXIT_REBOOT_REQUIRED) {
                return Err(io::Error::other(format!(
                    "系统配置失败 {rc}，请检查机器状态和管理员权限"
                )));
            }
            st.registered = true;
            if rc == EXIT_REBOOT_REQUIRED {
                st.pending_resume.as_mut().unwrap().completed_phase = Completed::RebootRequired;
                ctx.save(&st)?;
                ctx.run_once(true)?;
                return Ok(true);
            }
        }
        wsl::configure(&ctx, &mut st)?;
        engine.set_stage(DeploymentState::Importing, "检查发行版归属并迁移 Redroid");
        wsl::provision(&ctx, &mut st)?;
        let verified_serial = ensure_wsl_redroid_awake(engine)?;
        apk::ensure_bundled_fanqie(hwnd, engine, &verified_serial)?;
        if !wsl::verified(&verified_serial, &st.instance_id) {
            return Err(io::Error::other("启动前设备身份发生变化"));
        }
        engine.set_stage(DeploymentState::Starting, "核验阅读服务");
        engine.start_blocking_for_deploy(
            Some(&verified_serial),
            Some(&tx.binding.target_version),
            false,
        )?;
        Ok(false)
    })();
    match result {
        Ok(true) => Ok(true),
        Ok(false) => {
            tx.record(txn::Phase::Committed)?;
            runtime::finish(&ctx, &mut st, &tx)?;
            Ok(false)
        }
        Err(e) => {
            if tx.has_backup {
                runtime::stop_local_adb(&ctx)?;
                tx.rollback()?;
            }
            Err(e)
        }
    }
}
