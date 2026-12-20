#![allow(dead_code)]

use crate::deploy_core::state::{DeploymentState, DeploymentStatus, DownloadProgress};
use crate::kindle_usb::{
    detect_alt_ipv4, detect_extra_ipv4s, detect_kindle_mount, detect_lan_candidates_fresh,
    detect_primary_lan_ipv4, diagnose_lan_health, embedded_bundle_version, safe_eject_kindle,
    sync_kindle_usb, KindleUsbState,
};
use inkcast_server::auth::{default_token_path, load_or_create_token_file, AuthRateLimiter};
use inkcast_server::backend::{adb_command, AndroidBackend, RedroidAgentBackend};
use inkcast_server::discovery::run_discovery_responder_dynamic;
use inkcast_server::panel::{collect_snapshot, execute_action, probe_android_live, PanelContext, PanelSnapshot};
use inkcast_server::pipeline::{lut_bytes, TonePreset};
use inkcast_server::scheduler::RefreshProfile;
use inkcast_server::session::{handle_client_session_managed, LiveSessionConfig, Telemetry};
use inkcast_server::web_input::run_web_input_server_stoppable;

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_ACTIVE_CLIENTS: usize = 16;

struct ClientCountGuard(Arc<AtomicUsize>);
impl Drop for ClientCountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub const EMBEDDED_AGENT_JAR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/inkcast-agent.jar"));
pub const EMBEDDED_DEBLOAT_PKGS: &str = include_str!(concat!(env!("OUT_DIR"), "/redroid-debloat.txt"));
pub const EMBEDDED_FANQIE_DOMAINS: &str =
    include_str!(concat!(env!("OUT_DIR"), "/fanqie-domains.txt"));

pub fn parse_manifest_lines(raw: &str) -> Vec<&str> {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect()
}

pub fn fanqie_allowed_domain_regex() -> String {
    let escaped: Vec<String> = parse_manifest_lines(EMBEDDED_FANQIE_DOMAINS)
        .into_iter()
        .map(|d| d.replace('.', "\\."))
        .collect();
    format!("(^|\\.)({})$", escaped.join("|"))
}

const MAX_LOG_LINES: usize = 120;

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub tcp_bind: String,
    pub control_bind: String,
    pub agent_listen: String,
    pub adb_serial: String,
    pub adb_serial_explicit: bool,
    pub token_file: PathBuf,
    pub enable_discovery: bool,
    pub advertise_ip: Ipv4Addr,
    pub advertise_ip_explicit: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        let lan_ip = detect_lan_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
        Self {
            tcp_bind: "0.0.0.0:8766".to_string(),
            control_bind: "127.0.0.1:8765".to_string(),
            agent_listen: "127.0.0.1:9766".to_string(),
            adb_serial: "127.0.0.1:5550".to_string(),
            adb_serial_explicit: false,
            token_file: default_token_path(),
            enable_discovery: true,
            advertise_ip: lan_ip,
            advertise_ip_explicit: false,
        }
    }
}

pub fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    detect_primary_lan_ipv4()
}

#[derive(Debug)]
struct SessionIdentity {
    serial: String,
    runtime_version: Option<String>,
}

impl SessionIdentity {
    fn ready_for(&self, serial: Option<&str>, version: Option<&str>, listening: bool, online: bool) -> bool {
        listening && online && serial.is_none_or(|s| s == self.serial)
            && version.is_none_or(|v| Some(v) == self.runtime_version.as_deref())
    }
}

struct RunningState {
    identity: SessionIdentity,
    listener_index: usize,
    stop_flag: Arc<AtomicBool>,
    backend: Arc<RedroidAgentBackend>,
    panel_ctx: Arc<PanelContext>,
    agent_child: Arc<Mutex<Option<Child>>>,
    bg_handles: Vec<JoinHandle<()>>,
}

pub struct ServerEngine {
    pub cfg: EngineConfig,
    pub live_cfg: Arc<LiveSessionConfig>,
    pub repo_root: PathBuf,
    running: Mutex<Option<RunningState>>,
    starting_cancel: Mutex<Option<Arc<AtomicBool>>>,
    active_serial: Mutex<String>,
    is_redroid: AtomicBool,
    starting: AtomicBool,
    stopping: AtomicBool,
    deployment: Mutex<DeploymentStatus>,
    lifecycle: Mutex<()>,
    pub fanqie_installed: AtomicBool,
    prebuild_running: AtomicBool,
    launcher_streak: AtomicUsize,
    kiosk_recover_inflight: Arc<AtomicBool>,
    kindle_state: Mutex<KindleUsbState>,
    last_usb_sig: Mutex<Option<String>>,
    usb_sync_inflight: AtomicBool,
    logs: Arc<Mutex<VecDeque<String>>>,
}

fn push_log_buf(logs: &Mutex<VecDeque<String>>, msg: impl Into<String>) {
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // UTC+8 local wall-clock HH:MM:SS fallback without extra chrono crate
    let local_s = now_s + 8 * 3600;
    let h = (local_s / 3600) % 24;
    let m = (local_s / 60) % 60;
    let s = local_s % 60;
    let line = format!("[{:02}:{:02}:{:02}] {}", h, m, s, msg.into());
    if let Ok(mut g) = logs.lock() {
        if g.len() >= MAX_LOG_LINES {
            g.pop_front();
        }
        g.push_back(line);
    }
}

/// Start the Android agent without placing the long-lived pairing token in argv.
/// The token is sent once over the adb stdin pipe and the pipe is then closed.
fn spawn_agent_process(serial: &str, agent_port: u16, token_hex: &str) -> io::Result<Child> {
    let mut child = adb_cmd()
        .args([
            "-s",
            serial,
            "shell",
            &format!(
                "CLASSPATH=/data/local/tmp/inkcast-agent.jar app_process / InkcastAgent 127.0.0.1 {} --token-stdin",
                agent_port
            ),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("adb agent stdin pipe unavailable"))?;
    input.write_all(token_hex.as_bytes())?;
    input.write_all(b"\n")?;
    drop(input);
    Ok(child)
}

impl ServerEngine {
    pub fn new(cfg: EngineConfig) -> Arc<Self> {
        let repo_root = detect_repo_root();
        let initial_serial = cfg.adb_serial.clone();
        let eng = Arc::new(Self {
            cfg,
            live_cfg: Arc::new(LiveSessionConfig::new(RefreshProfile::Adaptive)),
            repo_root,
            running: Mutex::new(None),
            starting_cancel: Mutex::new(None),
            active_serial: Mutex::new(initial_serial),
            is_redroid: AtomicBool::new(false),
            starting: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            deployment: Mutex::new(DeploymentStatus::default()),
            lifecycle: Mutex::new(()),
            fanqie_installed: AtomicBool::new(false),
            prebuild_running: AtomicBool::new(false),
            launcher_streak: AtomicUsize::new(0),
            kiosk_recover_inflight: Arc::new(AtomicBool::new(false)),
            kindle_state: Mutex::new(KindleUsbState::default()),
            last_usb_sig: Mutex::new(None),
            usb_sync_inflight: AtomicBool::new(false),
            logs: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES))),
        });
        eng.log(format!(
            "InkCast 独立编译服务端已就绪（内嵌 Y4 RLE Agent {} KB + KPW4 ARMv7 客户端 {} KB）",
            EMBEDDED_AGENT_JAR.len() / 1024,
            crate::kindle_usb::EMBEDDED_KPW4_ARM.len() / 1024
        ));
        eng
    }

    pub fn deployment_status(&self) -> DeploymentStatus {
        self.deployment.lock().unwrap().clone()
    }

    pub fn begin_deployment(&self) -> bool {
        let mut status = self.deployment.lock().unwrap();
        if status.state.busy() || status.state == DeploymentState::NeedsReboot {
            return false;
        }
        *status = DeploymentStatus::stage(DeploymentState::Checking, "检查部署环境");
        true
    }

    pub fn set_stage(&self, stage: DeploymentState, message: &str) {
        *self.deployment.lock().unwrap() = DeploymentStatus::stage(stage, message);
        self.log(message);
    }

    pub fn set_download_progress(&self, progress: DownloadProgress) {
        let mut status = self.deployment.lock().unwrap();
        if status.state == DeploymentState::Downloading {
            status.progress = Some(progress);
        }
    }

    pub fn current_adb_serial(&self) -> String {
        self.active_serial
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.cfg.adb_serial.clone())
    }

    pub fn kindle_usb_snapshot(&self) -> KindleUsbState {
        self.kindle_state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Background USB hot-plug monitor: the instant a Kindle is plugged in, automatically
    /// verifies LAN IP + TCP 8766 reachability and writes synced inkcast.conf + client + Scriptlets!
    pub fn poll_kindle_usb(&self, force_sync: bool) {
        let mount = detect_kindle_mount();
        let Some(mount_path) = mount else {
            if let Ok(mut sig) = self.last_usb_sig.lock() {
                if sig.is_some() {
                    *sig = None;
                    self.log("Kindle USB 已拔出 · 等待 Kindle 通过 Wi-Fi 连接...");
                }
            }
            if let Ok(mut ks) = self.kindle_state.lock() {
                *ks = KindleUsbState::default();
            }
            return;
        };

        if force_sync {
            let _ = detect_lan_candidates_fresh();
        }
        let lan_ip = detect_primary_lan_ipv4()
            .unwrap_or(self.cfg.advertise_ip)
            .to_string();
        let alt_ip = detect_alt_ipv4(&lan_ip).unwrap_or_default();
        let extra_hosts = detect_extra_ipv4s(&lan_ip, &alt_ip);
        let tcp_port: u16 = self
            .cfg
            .tcp_bind
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or(8766);

        let token = match load_or_create_token_file(&self.cfg.token_file) {
            Ok(t) => t,
            Err(_) => return,
        };
        let token_hex: String = token.as_bytes().iter().map(|b| format!("{:02x}", b)).collect();
        let cur_sig = format!(
            "{}|{}|{}|{}|{}|{}|{}|{}",
            mount_path.display(),
            lan_ip,
            alt_ip,
            extra_hosts,
            tcp_port,
            &token_hex[..12],
            self.is_running(),
            embedded_bundle_version(),
        );

        let need_sync = force_sync
            || self
                .last_usb_sig
                .lock()
                .map(|g| g.as_deref() != Some(cur_sig.as_str()))
                .unwrap_or(true);
        if !need_sync {
            return;
        }
        if self
            .usb_sync_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        struct SyncGuard<'a>(&'a AtomicBool);
        impl Drop for SyncGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _sync_guard = SyncGuard(&self.usb_sync_inflight);

        match sync_kindle_usb(
            &mount_path,
            &lan_ip,
            &alt_ip,
            &extra_hosts,
            tcp_port,
            &token_hex,
            force_sync,
        ) {
            Ok(rep) => {
                if let Ok(mut sig) = self.last_usb_sig.lock() {
                    *sig = Some(cur_sig);
                }
                let summary = if rep.net_ok {
                    format!("Kindle USB 已同步 ({}:{} · 网络自检 OK)", lan_ip, tcp_port)
                } else {
                    format!("Kindle USB 已写配置 ({}:{} · 服务端启动中)", lan_ip, tcp_port)
                };
                if let Ok(mut ks) = self.kindle_state.lock() {
                    *ks = KindleUsbState {
                        mounted_path: Some(mount_path.clone()),
                        net_ok: rep.net_ok,
                        summary,
                    };
                }
                self.log(format!(
                    "✓ 检测到 Kindle ({}) · {} · 更新 {} 个文件 · {}",
                    mount_path.display(),
                    rep.net_detail,
                    rep.updated_files,
                    if rep.net_ok { "可安全弹出拔线" } else { "等待服务端就绪" }
                ));
                if let Some(hint) = rep.last_run_hint {
                    self.log(format!("  ↳ 上次 Kindle 日志: {}", hint));
                }
            }
            Err(e) => {
                self.log(format!("✗ 自动同步 Kindle USB 失败: {}", e));
            }
        }
    }

    pub fn sync_kindle_now_async(self: &Arc<Self>) {
        let eng = Arc::clone(self);
        std::thread::spawn(move || eng.poll_kindle_usb(true));
    }

    pub fn eject_kindle_async(self: &Arc<Self>) {
        let eng = Arc::clone(self);
        std::thread::spawn(move || {
            let Some(mount) = eng.kindle_usb_snapshot().mounted_path else {
                eng.log("未检测到已挂载的 Kindle USB");
                return;
            };
            eng.log(format!("正在安全弹出 Kindle ({}) ...", mount.display()));
            match safe_eject_kindle(&mount) {
                Ok(msg) => {
                    eng.log(format!("✓ {}", msg));
                    if let Ok(mut sig) = eng.last_usb_sig.lock() {
                        *sig = None;
                    }
                    if let Ok(mut ks) = eng.kindle_state.lock() {
                        *ks = KindleUsbState::default();
                    }
                }
                Err(err) => eng.log(format!("✗ {}", err)),
            }
        });
    }

    pub fn is_running(&self) -> bool {
        self.running.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    pub fn is_starting(&self) -> bool {
        self.starting.load(Ordering::Relaxed)
    }

    pub fn is_prebuild_running(&self) -> bool {
        self.prebuild_running.load(Ordering::Relaxed)
    }

    pub fn log(&self, msg: impl Into<String>) {
        push_log_buf(&self.logs, msg);
    }

    pub fn logs_snapshot(&self) -> Vec<String> {
        self.logs
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn collect_snapshot(&self, force_refresh: bool) -> PanelSnapshot {
        // Clone PanelContext under a brief lock so synchronous ADB probing NEVER blocks UI/stop()!
        let panel_ctx = self
            .running
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|rs| Arc::clone(&rs.panel_ctx)));
        if let Some(panel_ctx) = panel_ctx {
            let snap = collect_snapshot(&panel_ctx, force_refresh);
            // Safe Fanqie Kiosk Watchdog:
            // - Dismiss NotificationShade cleanly via swipe-up (never resets reading page).
            // - ONLY recover from Launcher if focus stays on Launcher for 2 consecutive ticks,
            //   and resume the existing Fanqie task (NEVER SplashActivity, which kicks reader back to Bookstore!).
            // Auto-recover only on Redroid kiosk containers AND only when Fanqie is installed
            // (prevents infinite ADB launch loop before user installs com.dragon.read).
            let focus = snap.android.focused_app.as_str();
            let fanqie_ok = self.fanqie_installed.load(Ordering::Acquire);
            if self.is_redroid.load(Ordering::Relaxed) && snap.android.online && !focus.is_empty() {
                if focus.contains("NotificationShade") {
                    self.launcher_streak.store(0, Ordering::Relaxed);
                    if !self.kiosk_recover_inflight.swap(true, Ordering::AcqRel) {
                        let serial = self.current_adb_serial();
                        let ctx_ref = Arc::clone(&panel_ctx);
                        let guard = Arc::clone(&self.kiosk_recover_inflight);
                        std::thread::spawn(move || {
                            let _ = adb_cmd()
                                .args(["-s", &serial, "shell", "input swipe 536 1350 536 100 100; cmd statusbar collapse 2>/dev/null || true"])
                                .output();
                            ctx_ref.invalidate_cache();
                            guard.store(false, Ordering::Release);
                        });
                    }
                } else if fanqie_ok
                    && (focus.contains("launcher")
                        || focus.contains("Launcher")
                        || focus.contains("FallbackHome")
                        || snap.android.fanqie_pid == "-")
                {
                    let streak = self.launcher_streak.fetch_add(1, Ordering::Relaxed) + 1;
                    if streak >= 2 && !self.kiosk_recover_inflight.swap(true, Ordering::AcqRel) {
                        self.launcher_streak.store(0, Ordering::Relaxed);
                        let serial = self.current_adb_serial();
                        let ctx_ref = Arc::clone(&panel_ctx);
                        let guard = Arc::clone(&self.kiosk_recover_inflight);
                        std::thread::spawn(move || {
                            let _ = adb_cmd()
                                .args([
                                    "-s",
                                    &serial,
                                    "shell",
                                    "am force-stop com.android.launcher3 >/dev/null 2>&1 || true; COMP=$(cmd package resolve-activity --brief com.dragon.read 2>/dev/null | tail -n 1); case \"$COMP\" in com.dragon.read/*) ;; *) COMP='com.dragon.read/.pages.splash.SplashActivity' ;; esac; am start -n \"$COMP\" -f 0x10200000 >/dev/null 2>&1 || true",
                                ])
                                .output();
                            ctx_ref.invalidate_cache();
                            guard.store(false, Ordering::Release);
                        });
                    }
                } else {
                    self.launcher_streak.store(0, Ordering::Relaxed);
                }
            }
            return snap;
        }
        // Offline fallback: still probe device status directly via ADB
        let cur_serial = self.current_adb_serial();
        let mut snap = PanelSnapshot {
            backend: "stopped".to_string(),
            adb_serial: cur_serial.clone(),
            ..Default::default()
        };
        if force_refresh {
            snap.android = probe_android_live(&cur_serial);
        }
        snap
    }

    pub fn apply_tone_preset(&self, preset: TonePreset) {
        self.live_cfg.set_tone_preset(preset);
        if let Ok(g) = self.running.lock() {
            if let Some(ref rs) = *g {
                let _ = rs.backend.sync_tone_lut(lut_bytes(preset));
            }
        }
        let name = match preset {
            TonePreset::Reading => "阅读高对比",
            TonePreset::Standard => "标准 LUT",
            TonePreset::DarkInvert => "夜间反色",
        };
        self.log(format!("✓ 切换画质色调 -> {} (已通过 CMD_LUT 同步至 Agent)", name));
    }

    pub fn start_async(self: &Arc<Self>) {
        if self.is_running() || self.starting.swap(true, Ordering::SeqCst) {
            return;
        }
        let eng = Arc::clone(self);
        std::thread::spawn(move || {
            let res = eng.start_blocking();
            if let Err(e) = res {
                eng.log(format!("✗ 启动失败: {}", e));
            }
            eng.starting.store(false, Ordering::SeqCst);
        });
    }

    fn resolve_adb_device(&self) -> io::Result<String> {
        let ver = adb_cmd().arg("version").output();
        if let Err(e) = ver {
            if e.kind() == io::ErrorKind::NotFound {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "未找到 adb.exe：请安装 Android Platform-Tools 或将 adb.exe 放到本程序同目录",
                ));
            }
            return Err(e);
        }

        let is_online = |ser: &str| -> bool {
            adb_cmd()
                .args(["-s", ser, "get-state"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "device")
                .unwrap_or(false)
        };

        // 1. Try configured/explicit serial first (only adb connect if TCP endpoint responds or explicit)
        let primary = self.cfg.adb_serial.clone();
        if is_online(&primary) {
            return Ok(primary);
        }
        if primary.contains(':') {
            let tcp_open = primary
                .parse::<SocketAddr>()
                .ok()
                .map(|sa| TcpStream::connect_timeout(&sa, Duration::from_millis(250)).is_ok())
                .unwrap_or(true);
            if self.cfg.adb_serial_explicit || tcp_open {
                let _ = adb_cmd().args(["connect", &primary]).output();
                if is_online(&primary) {
                    return Ok(primary);
                }
            }
        }
        if self.cfg.adb_serial_explicit {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("ADB 设备 {} 未在线，请确认模拟器/Redroid 已启动", primary),
            ));
        }

        // 2. Auto-detect any already-attached ADB device (USB phone, emulator-5554, connected MuMu/LDPlayer)
        if let Ok(out) = adb_cmd().arg("devices").output() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines().skip(1) {
                let mut cols = line.split_whitespace();
                if let (Some(ser), Some(state)) = (cols.next(), cols.next()) {
                    if state == "device" {
                        return Ok(ser.to_string());
                    }
                }
            }
        }

        // 3. Fast TCP probe of common local Windows/Linux Android emulator ADB ports
        //    (MuMu 12: 16384/16416/7555, LDPlayer: 5555/5557, WSA: 58526, Nox: 62001, MEmu: 21503, AVD: 5554, Redroid: 5550)
        for port in [16384u16, 16416, 7555, 5555, 5557, 58526, 62001, 21503, 5554, 5550] {
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            if TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok() {
                let cand = format!("127.0.0.1:{}", port);
                let _ = adb_cmd().args(["connect", &cand]).output();
                if is_online(&cand) {
                    return Ok(cand);
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "未检测到安卓设备：请先打开 MuMu/雷电模拟器(开启ADB) 或连接 USB 手机/Redroid，再点「启动服务」",
        ))
    }

    pub fn start_blocking(&self) -> io::Result<()> {
        self.start_blocking_for_deploy(None, None, true)
    }

    fn session_ready(&self, serial: Option<&str>, version: Option<&str>) -> bool {
        self.running.lock().unwrap().as_ref().is_some_and(|r|
            r.identity.ready_for(serial, version,
                !r.stop_flag.load(Ordering::Acquire) && !r.bg_handles[r.listener_index].is_finished(),
                r.backend.agent_metrics().connected))
    }

    pub fn start_blocking_for_deploy(
        &self,
        target_serial: Option<&str>,
        target_version: Option<&str>,
        allow_fallback: bool,
    ) -> io::Result<()> {
        let _guard = self.lifecycle.lock().unwrap();
        if !allow_fallback && target_serial.is_none_or(|s| s.trim().is_empty()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "未验证目标 ADB 设备"));
        }
        if self.session_ready(target_serial, target_version) {
            return Ok(());
        }
        // Release the old listener and agent, without terminating the newly verified distro.
        self.stop_session(false);
        self.start_session(target_serial, target_version)?;
        if !self.session_ready(target_serial, target_version) {
            self.stop_session(false);
            return Err(io::Error::new(io::ErrorKind::NotConnected, "目标服务或 Agent 未就绪"));
        }
        Ok(())
    }

    fn start_session(&self, target_serial: Option<&str>, target_version: Option<&str>) -> io::Result<()> {
        // Register shared cancellation flag immediately so stop()/close mid-startup cancels cleanly (fixes A-05)
        let cancel_flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut g) = self.starting_cancel.lock() {
            *g = Some(Arc::clone(&cancel_flag));
        }
        struct CancelGuard<'a>(&'a Mutex<Option<Arc<AtomicBool>>>);
        impl Drop for CancelGuard<'_> {
            fn drop(&mut self) {
                if let Ok(mut g) = self.0.lock() {
                    *g = None;
                }
            }
        }
        let _cancel_guard = CancelGuard(&self.starting_cancel);

        self.log("正在探测 ADB 安卓设备（MuMu/雷电/Redroid/USB）并拉起服务...");

        // An explicit user-selected device may bypass the managed WSL path.
        #[cfg(target_os = "windows")]
        let managed = if target_serial.is_none() && !self.cfg.adb_serial_explicit && crate::win_deploy::managed_install() {
            Some(crate::win_deploy::ensure_wsl_redroid_awake(self)?)
        } else { None };
        #[cfg(target_os = "windows")]
        let target_serial = target_serial.or(managed.as_deref());
        if cancel_flag.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "启动已取消"));
        }

        let serial_owned = match target_serial {
            Some(serial) => serial.to_owned(),
            None => self.resolve_adb_device()?,
        };
        if let Ok(mut g) = self.active_serial.lock() {
            *g = serial_owned.clone();
        }
        let serial = serial_owned.as_str();

        // Detect whether Fanqie Novel (com.dragon.read) is installed on this Android instance
        let has_fanqie = adb_cmd()
            .args(["-s", serial, "shell", "pm path com.dragon.read"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("package:"))
            .unwrap_or(false);
        self.fanqie_installed.store(has_fanqie, Ordering::Release);
        if !has_fanqie {
            self.log("提示：安卓环境已就绪，尚未安装番茄小说，请点「安装番茄小说」一键安装");
        }

        // Detect whether target is a Redroid container vs Windows emulator / real Android phone
        let redroid_prop = adb_cmd()
            .args(["-s", serial, "shell", "getprop ro.boot.redroid_fps"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let is_redroid = !redroid_prop.is_empty() || serial.ends_with(":5550");
        self.is_redroid.store(is_redroid, Ordering::Relaxed);
        self.log(format!(
            "已连接安卓设备：{} ({})",
            serial,
            if is_redroid { "Redroid 容器" } else { "本地模拟器/安卓设备" }
        ));

        if is_redroid {
            let _ = adb_cmd().args(["-s", serial, "root"]).output();
            std::thread::sleep(Duration::from_millis(350));
            let _ = adb_cmd().args(["connect", serial]).output();

            let gw_dns = detect_lan_gateway_ipv4().unwrap_or_else(|| "192.168.1.1".to_string());
            let launch_tail = if has_fanqie {
                "pidof com.dragon.read >/dev/null 2>&1 || { COMP=$(cmd package resolve-activity --brief com.dragon.read 2>/dev/null | tail -n 1); case \"$COMP\" in com.dragon.read/*) ;; *) COMP='com.dragon.read/.pages.splash.SplashActivity' ;; esac; am start -n \"$COMP\" -f 0x10200000 >/dev/null 2>&1 || true; }"
            } else {
                "true"
            };
            let tune_cmd = format!(
                "ip link set eth0 mtu 1280 2>/dev/null || true; \
                 settings put global private_dns_mode off 2>/dev/null || true; \
                 NETID=$(dumpsys connectivity 2>/dev/null | sed -n 's/.*NetworkAgentInfo.*\\[.* - \\([0-9][0-9]*\\)\\].*/\\1/p' | head -n 1); \
                 [ -z \"$NETID\" ] && NETID=100; \
                 ndc resolver setnetdns \"$NETID\" '' {gw} 223.5.5.5 119.29.29.29 >/dev/null 2>&1 || true; \
                 setprop persist.sys.timezone Asia/Shanghai 2>/dev/null || true; \
                 wm size 1072x1448; wm density 300; \
                 settings put global window_animation_scale 0; \
                 settings put global transition_animation_scale 0; \
                 settings put global animator_duration_scale 0; \
                 settings delete global policy_control 2>/dev/null || true; \
                 cmd statusbar collapse 2>/dev/null || true; \
                 svc power stayon true; \
                 cmd lock_settings set-disabled true >/dev/null 2>&1 || true; \
                 cmd deviceidle whitelist +com.dragon.read >/dev/null 2>&1 || true; \
                 pm disable-user --user 0 com.android.launcher3 >/dev/null 2>&1 || true; \
                 am force-stop com.android.launcher3 >/dev/null 2>&1 || true; \
                 pm disable com.android.settings/.FallbackHome >/dev/null 2>&1 || true; \
                 am force-stop com.android.settings >/dev/null 2>&1 || true; \
                 pm enable --user 0 com.android.inputmethod.latin >/dev/null 2>&1 || true; \
                 ime enable com.android.inputmethod.latin/.LatinIME >/dev/null 2>&1 || true; \
                 ime enable com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true; \
                 ime set com.android.inputmethod.latin/.LatinIME >/dev/null 2>&1 || true; \
                 settings put secure show_ime_with_hard_keyboard 1 2>/dev/null || true; \
                 {launch}",
                gw = gw_dns,
                launch = launch_tail
            );
            let _ = adb_cmd().args(["-s", serial, "shell", &tune_cmd]).output();

            let ser_dns = serial_owned.clone();
            let logs_debloat = Arc::clone(&self.logs);
            std::thread::spawn(move || {
                warm_fanqie_hosts(&ser_dns);
                // Auto-debloat fresh Redroid containers (especially Windows WSL2 first boot!)
                // natively via pure `adb shell` (zero bash.exe needed): strips 52 unused AOSP apps
                // & caps background cached processes -> saves ~350-450 MB RAM & idle CPU!
                let en_cnt: usize = adb_cmd()
                    .args(["-s", &ser_dns, "shell", "pm list packages -e 2>/dev/null | wc -l"])
                    .output()
                    .ok()
                    .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
                    .unwrap_or(0);
                if en_cnt > 45 {
                    if let Ok(msg) = debloat_redroid_native(&ser_dns) {
                        push_log_buf(&logs_debloat, format!("✓ 已自动极简优化安卓环境（省内存 ~400MB）: {}", msg));
                    }
                }
            });
        } else {
            // Safe, non-destructive setup for Windows emulators (MuMu/LDPlayer/WSA) & real Android devices
            let launch_tail = if has_fanqie {
                "pidof com.dragon.read >/dev/null 2>&1 || { COMP=$(cmd package resolve-activity --brief com.dragon.read 2>/dev/null | tail -n 1); case \"$COMP\" in com.dragon.read/*) ;; *) COMP='com.dragon.read/.pages.splash.SplashActivity' ;; esac; am start -n \"$COMP\" -f 0x10200000 >/dev/null 2>&1 || true; }"
            } else {
                "true"
            };
            let safe_tune = format!(
                "wm size 1072x1448 2>/dev/null || true; \
                 wm density 300 2>/dev/null || true; \
                 settings put global window_animation_scale 0 2>/dev/null || true; \
                 settings put global transition_animation_scale 0 2>/dev/null || true; \
                 settings put global animator_duration_scale 0 2>/dev/null || true; \
                 svc power stayon true 2>/dev/null || true; \
                 ime enable com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true; \
                 {}",
                launch_tail
            );
            let _ = adb_cmd().args(["-s", serial, "shell", &safe_tune]).output();
        }

        // Extract embedded precompiled InkcastAgent DEX to user-private dir (fixes M-16 predictable /tmp)
        let private_run_dir = self
            .cfg
            .token_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("run"))
            .unwrap_or_else(|| std::env::temp_dir().join("inkcast-private"));
        let _ = fs::create_dir_all(&private_run_dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&private_run_dir, fs::Permissions::from_mode(0o700));
        }
        let tmp_jar = private_run_dir.join(format!("inkcast-agent-{}.jar", std::process::id()));
        let _ = fs::remove_file(&tmp_jar);
        {
            use std::io::Write;
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp_jar)?;
            f.write_all(EMBEDDED_AGENT_JAR)?;
        }
        let push_status = adb_cmd()
            .args(["-s", serial, "push", tmp_jar.to_str().unwrap_or(""), "/data/local/tmp/inkcast-agent.jar"])
            .output()?;
        let _ = fs::remove_file(&tmp_jar);
        if !push_status.status.success() {
            return Err(io::Error::other("adb push embedded InkcastAgent failed"));
        }
        if cancel_flag.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "启动已取消"));
        }

        let agent_port: u16 = self
            .cfg
            .agent_listen
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or(9766);
        let _ = adb_cmd()
            .args(["-s", serial, "reverse", "--remove", &format!("tcp:{}", agent_port)])
            .output();
        let _ = adb_cmd()
            .args(["-s", serial, "reverse", &format!("tcp:{}", agent_port), &format!("tcp:{}", agent_port)])
            .output();
        let _ = adb_cmd()
            .args(["-s", serial, "shell", "pkill -f '[I]nkcastAgent' >/dev/null 2>&1 || true"])
            .output();

        let token = load_or_create_token_file(&self.cfg.token_file)?;
        let token_hex: String = token.as_bytes().iter().map(|b| format!("{:02x}", b)).collect();

        // Bind KPW4 TCP port BEFORE spawning agent or companion threads so AddrInUse fails cleanly with 0 leaks.
        let listener = TcpListener::bind(&self.cfg.tcp_bind)?;
        listener.set_nonblocking(true)?;

        let stop_flag = Arc::new(AtomicBool::new(false));

        // Spawn InkcastAgent in Redroid right after binding the TCP accept socket on a helper thread
        let serial_s = serial_owned.clone();
        let tok_s = token_hex.clone();
        let stop_for_agent = Arc::clone(&stop_flag);
        let agent_spawn = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(220));
            if stop_for_agent.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "aborted before agent spawn"));
            }
            spawn_agent_process(&serial_s, agent_port, &tok_s)
        });

        let backend = match RedroidAgentBackend::bind_and_wait_stoppable(
            &self.cfg.agent_listen,
            serial,
            &token_hex,
            Duration::from_secs(20),
            Arc::clone(&stop_flag),
        ) {
            Ok(b) => b,
            Err(e) => {
                stop_flag.store(true, Ordering::SeqCst);
                if let Some(mut ch) = agent_spawn.join().ok().and_then(|r| r.ok()) {
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
                let _ = adb_cmd()
                    .args(["-s", serial, "shell", "pkill -f '[I]nkcastAgent' >/dev/null 2>&1 || true"])
                    .output();
                return Err(e);
            }
        };
        let agent_child = Arc::new(Mutex::new(agent_spawn.join().ok().and_then(|r| r.ok())));

        // Push currently selected tone preset immediately
        let cur_tone = TonePreset::from_u8(self.live_cfg.tone_preset.load(Ordering::Relaxed));
        let _ = backend.sync_tone_lut(lut_bytes(cur_tone));

        let backend_dyn: Arc<dyn AndroidBackend> = backend.clone();
        let rate_limiter = Arc::new(Mutex::new(AuthRateLimiter::new()));
        let tele = Arc::new(Mutex::new(Telemetry::default()));
        let active_clients = Arc::new(AtomicUsize::new(0));
        let panel_ctx = PanelContext::new(
            Arc::clone(&backend_dyn),
            Arc::clone(&tele),
            Arc::clone(&active_clients),
        );

        let web_port: u16 = self
            .cfg
            .control_bind
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or(8765);
        let tcp_port: u16 = self
            .cfg
            .tcp_bind
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or(8766);

        let mut bg_handles: Vec<JoinHandle<()>> = Vec::new();

        // 24/7 InkcastAgent self-healing supervisor:
        // - Sends 1-byte CMD_PING heartbeats every 15s of idle to detect silent ADB reverse drops early.
        // - Automatically re-establishes `adb reverse` and respawns InkcastAgent with exponential backoff
        //   whenever the agent disconnects or dies (OOM / SurfaceFlinger restart / adbd restart).
        {
            let be_sup = Arc::clone(&backend);
            let ch_sup = Arc::clone(&agent_child);
            let st_sup = Arc::clone(&stop_flag);
            let logs_sup = Arc::clone(&self.logs);
            let ser_sup = serial_owned.clone();
            let tok_sup = token_hex.clone();
            bg_handles.push(std::thread::spawn(move || {
                let mut disconnected_since: Option<std::time::Instant> = None;
                let mut last_respawn: Option<std::time::Instant> = None;
                let mut last_ping = std::time::Instant::now();
                let mut backoff_secs: u64 = 3;

                while !st_sup.load(Ordering::Acquire) {
                    // Sleep 2s in 250ms slices so stop() joins immediately
                    for _ in 0..8 {
                        if st_sup.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(250));
                    }

                    // Reap exited agent child if any so zero zombie processes accumulate
                    if let Ok(mut cg) = ch_sup.lock() {
                        if let Some(ch) = cg.as_mut() {
                            if let Ok(Some(_)) = ch.try_wait() {
                                *cg = None;
                            }
                        }
                    }

                    let connected = be_sup.agent_metrics().connected;
                    if connected {
                        if disconnected_since.take().is_some() {
                            backoff_secs = 3;
                            push_log_buf(&logs_sup, "✓ InkcastAgent 采集隧道已自动恢复连接");
                        }
                        let rx_age_ms = be_sup.last_rx_age_ms();
                        if rx_age_ms >= 35_000 {
                            push_log_buf(
                                &logs_sup,
                                "⚠ InkcastAgent 心跳超时 (35s 无响应)，断开僵死隧道并触发自动恢复...",
                            );
                            be_sup.drop_agent_stream_for_reconnect();
                        } else if rx_age_ms >= 15_000 && last_ping.elapsed() >= Duration::from_secs(15) {
                            last_ping = std::time::Instant::now();
                            let _ = be_sup.ping_agent();
                        }
                        continue;
                    }

                    let now = std::time::Instant::now();
                    let since = *disconnected_since.get_or_insert(now);
                    if since.elapsed() < Duration::from_secs(3)
                        || last_respawn.is_some_and(|t| t.elapsed() < Duration::from_secs(backoff_secs))
                    {
                        continue;
                    }
                    last_respawn = Some(now);
                    push_log_buf(
                        &logs_sup,
                        format!(
                            "⚠ 检测到 InkcastAgent 断连，正在自动重建 adb reverse 并拉起采集端（退避 {}s）...",
                            backoff_secs
                        ),
                    );
                    if let Ok(mut cg) = ch_sup.lock() {
                        if let Some(mut old) = cg.take() {
                            let _ = old.kill();
                            let _ = old.wait();
                        }
                    }
                    let _ = adb_cmd()
                        .args(["-s", &ser_sup, "reverse", "--remove", &format!("tcp:{}", agent_port)])
                        .output();
                    let _ = adb_cmd()
                        .args([
                            "-s",
                            &ser_sup,
                            "reverse",
                            &format!("tcp:{}", agent_port),
                            &format!("tcp:{}", agent_port),
                        ])
                        .output();
                    let _ = adb_cmd()
                        .args(["-s", &ser_sup, "shell", "pkill -f '[I]nkcastAgent' >/dev/null 2>&1 || true"])
                        .output();
                    if st_sup.load(Ordering::Acquire) {
                        return;
                    }
                    let spawned = spawn_agent_process(&ser_sup, agent_port, &tok_sup).ok();
                    if let Ok(mut cg) = ch_sup.lock() {
                        *cg = spawned;
                    }
                    backoff_secs = (backoff_secs * 2).min(15);
                }
            }));
        }

        // Local authenticated Control / Chinese-text companion API
        {
            let wb = self.cfg.control_bind.clone();
            let be = Arc::clone(&backend_dyn);
            let pc = Arc::clone(&panel_ctx);
            let st = Arc::clone(&stop_flag);
            let logs_ref = Arc::clone(&self.logs);
            bg_handles.push(std::thread::spawn(move || {
                if let Err(e) = run_web_input_server_stoppable(&wb, token, be, Some(pc), st) {
                    push_log_buf(&logs_ref, format!("⚠ 本地控制接口 {} 启动失败: {}", wb, e));
                }
            }));
        }

        let live_adv_ip = if self.cfg.advertise_ip_explicit {
            self.cfg.advertise_ip
        } else {
            detect_primary_lan_ipv4().unwrap_or(self.cfg.advertise_ip)
        };
        if self.cfg.enable_discovery {
            let adv_fallback = self.cfg.advertise_ip;
            let adv_explicit = self.cfg.advertise_ip_explicit;
            let st = Arc::clone(&stop_flag);
            let logs_ref = Arc::clone(&self.logs);
            bg_handles.push(std::thread::spawn(move || {
                let resolver = move || {
                    if adv_explicit {
                        adv_fallback
                    } else {
                        detect_primary_lan_ipv4().unwrap_or(adv_fallback)
                    }
                };
                if let Err(e) = run_discovery_responder_dynamic(
                    "0.0.0.0:8767",
                    resolver,
                    tcp_port,
                    web_port,
                    token,
                    st,
                ) {
                    push_log_buf(&logs_ref, format!("⚠ 局域网 UDP 8767 发现服务启动失败: {}", e));
                }
            }));
        }

        let listener_index = bg_handles.len();
        // Main InkCast v1 KPW4 TCP server loop (stoppable; listener already bound above)
        {
            let be = Arc::clone(&backend_dyn);
            let rl = Arc::clone(&rate_limiter);
            let tl = Arc::clone(&tele);
            let ac = Arc::clone(&active_clients);
            let lc = Arc::clone(&self.live_cfg);
            let st = Arc::clone(&stop_flag);
            bg_handles.push(std::thread::spawn(move || {
                while !st.load(Ordering::Relaxed) {
                    let stream = match listener.accept() {
                        Ok((s, _)) => s,
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(25));
                            continue;
                        }
                        Err(_) => continue,
                    };
                    let _ = stream.set_nonblocking(false);
                    if ac.fetch_add(1, Ordering::AcqRel) >= MAX_ACTIVE_CLIENTS {
                        ac.fetch_sub(1, Ordering::AcqRel);
                        continue;
                    }
                    let peer_ip = stream
                        .peer_addr()
                        .map(|a| a.ip().to_string())
                        .unwrap_or_else(|_| "unknown".to_string());
                    let be2 = Arc::clone(&be);
                    let rl2 = Arc::clone(&rl);
                    let tl2 = Arc::clone(&tl);
                    let ac2 = Arc::clone(&ac);
                    let lc2 = Arc::clone(&lc);
                    let st2 = Arc::clone(&st);
                    std::thread::spawn(move || {
                        let _guard = ClientCountGuard(Arc::clone(&ac2));
                        let _ = handle_client_session_managed(
                            stream,
                            peer_ip,
                            token,
                            web_port,
                            RefreshProfile::Adaptive,
                            be2,
                            rl2,
                            Some(tl2),
                            Some(lc2),
                            Some(ac2),
                            Some(st2),
                        );
                    });
                }
            }));
        }

        if cancel_flag.load(Ordering::Acquire) {
            stop_flag.store(true, Ordering::SeqCst);
            backend.close_agent_stream();
            for h in bg_handles.drain(..) {
                let _ = h.join();
            }
            if let Ok(mut cg) = agent_child.lock() {
                if let Some(mut ch) = cg.take() {
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
            }
            let _ = adb_cmd()
                .args(["-s", &serial_owned, "shell", "pkill -f '[I]nkcastAgent' >/dev/null 2>&1 || true"])
                .output();
            #[cfg(target_os = "windows")]
            if !self.cfg.adb_serial_explicit && self.is_redroid.load(Ordering::Relaxed) {
                if let Err(e) = crate::win_deploy::stop_wsl_redroid_graceful() { self.log(format!("未停止 WSL: {e}")); }
            }
            return Err(io::Error::new(io::ErrorKind::Interrupted, "启动已取消"));
        }

        if let Ok(mut g) = self.running.lock() {
            *g = Some(RunningState {
                identity: SessionIdentity { serial: serial_owned, runtime_version: target_version.map(str::to_owned) },
                listener_index,
                stop_flag,
                backend,
                panel_ctx,
                agent_child,
                bg_handles,
            });
        }

        self.log(format!(
            "✓ 进程内服务端已启动 · TCP {} · LAN 发现 {}:8767 · 4-bit Y4 RLE Agent 已连接",
            self.cfg.tcp_bind, live_adv_ip
        ));
        {
            let ip_s = live_adv_ip.to_string();
            let logs_diag = Arc::clone(&self.logs);
            std::thread::spawn(move || {
                for hint in diagnose_lan_health(&ip_s, tcp_port) {
                    push_log_buf(&logs_diag, hint);
                }
            });
        }
        Ok(())
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    pub fn stop_async(self: &Arc<Self>) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        let eng = Arc::clone(self);
        std::thread::spawn(move || {
            eng.stop();
            eng.stopping.store(false, Ordering::SeqCst);
        });
    }

    pub fn stop(&self) {
        // Cancel any in-progress start_blocking() cleanly so quitting during startup never leaks WSL2/Agent
        if let Ok(g) = self.starting_cancel.lock() {
            if let Some(ref flag) = *g {
                flag.store(true, Ordering::SeqCst);
            }
        }
        let _guard = self.lifecycle.lock().unwrap();
        self.stop_session(true);
    }

    fn stop_session(&self, _stop_distro: bool) {
        let taken = self.running.lock().ok().and_then(|mut g| g.take());
        if let Some(mut rs) = taken {
            rs.stop_flag.store(true, Ordering::SeqCst);
            rs.backend.close_agent_stream();
            for h in rs.bg_handles.drain(..) {
                let _ = h.join();
            }
            if let Ok(mut cg) = rs.agent_child.lock() {
                if let Some(mut ch) = cg.take() {
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
            }
            let cur_serial = self.current_adb_serial();
            let _ = adb_cmd()
                .args(["-s", &cur_serial, "shell", "pkill -f '[I]nkcastAgent' >/dev/null 2>&1 || true"])
                .output();
            // On Windows, stop our isolated WSL2 Redroid container on service stop/app close
            // so 100% of vmmemWSL / Redroid RAM & CPU is immediately returned to Windows!
            #[cfg(target_os = "windows")]
            if _stop_distro && !self.cfg.adb_serial_explicit && self.is_redroid.load(Ordering::Relaxed) {
                self.log("正在休眠释放内置 WSL2 安卓内存...");
                if let Err(e) = crate::win_deploy::stop_wsl_redroid_graceful() { self.log(format!("未停止 WSL: {e}")); }
            }
            self.log("✓ 服务已停止");
        }
    }

    pub fn run_action_async(self: &Arc<Self>, action: String) {
        let eng = Arc::clone(self);
        eng.log(format!("执行操作: {} ...", action));
        std::thread::spawn(move || {
            if action == "debloat" {
                // Pure-ADB native debloat: works identically on Linux AND vanilla Windows (zero bash.exe needed!)
                let cur_serial = eng.current_adb_serial();
                match debloat_redroid_native(&cur_serial) {
                    Ok(msg) => eng.log(format!("✓ 极简去臃肿完成: {}", msg)),
                    Err(e) => eng.log(format!("✗ 去臃肿失败: {}", e)),
                }
                if let Ok(g) = eng.running.lock() {
                    if let Some(ref rs) = *g {
                        rs.panel_ctx.invalidate_cache();
                    }
                }
                return;
            }

            let panel_ctx = eng.running.lock().ok().and_then(|g| g.as_ref().map(|r| Arc::clone(&r.panel_ctx)));
            if let Some(ctx) = panel_ctx {
                let body = format!("{{\"action\":\"{}\"}}", action);
                let (code, resp) = execute_action(&ctx, &body);
                if code == 200 {
                    // Extract message field simply
                    let msg = extract_json_str(&resp, "message").unwrap_or_else(|| "操作完成".to_string());
                    eng.log(format!("✓ {}", msg));
                } else {
                    let err = extract_json_str(&resp, "error").unwrap_or(resp);
                    eng.log(format!("✗ {}", err));
                }
            } else {
                eng.log("✗ 请先点击「启动服务端」");
            }
        });
    }

    pub fn inject_chinese_async(self: &Arc<Self>, text: String) {
        let eng = Arc::clone(self);
        eng.log(format!("直发中文到番茄: 「{}」", text));
        std::thread::spawn(move || {
            let be = eng.running.lock().ok().and_then(|g| g.as_ref().map(|r| Arc::clone(&r.backend)));
            if let Some(backend) = be {
                match backend.inject_utf8_text(&text) {
                    Ok(()) => eng.log(format!("✓ 已通过进程内 InkcastAgent 注入 ({} B)", text.len())),
                    Err(e) => eng.log(format!("✗ 注入失败: {}", e)),
                }
            } else {
                let b64 = inkcast_server::backend::base64_encode(text.as_bytes());
                let sh = format!(
                    "PREV=$(settings get secure default_input_method); \
                     ime enable com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true; \
                     ime set com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true; \
                     sleep 0.08; \
                     cmd activity broadcast -a ADB_INPUT_B64 --es msg '{}' >/dev/null 2>&1 || true; \
                     if [ -n \"$PREV\" ] && [ \"$PREV\" != \"com.android.adbkeyboard/.AdbIME\" ]; then \
                       sleep 0.06; ime set \"$PREV\" >/dev/null 2>&1 || true; \
                     fi",
                    b64.replace('\'', "")
                );
                let cur_serial = eng.current_adb_serial();
                let res = adb_cmd()
                    .args(["-s", &cur_serial, "shell", &sh])
                    .output();
                match res {
                    Ok(o) if o.status.success() => eng.log("✓ 已发送中文到番茄小说"),
                    _ => eng.log("✗ 发送失败（请先确认服务已启动）"),
                }
            }
        });
    }

    pub fn run_full_precompile_async(self: &Arc<Self>, full_aot: bool) {
        if self.prebuild_running.swap(true, Ordering::SeqCst) {
            self.log("预编译任务已在后台运行中...");
            return;
        }
        let eng = Arc::clone(self);
        let mode = if full_aot { "speed" } else { "speed-profile" };
        eng.log(format!("启动优化预编译（ART AOT {} + 布局 + 本地缓存增量编译）...", mode));
        std::thread::spawn(move || {
            let script = eng.repo_root.join("tools/prebuild.sh");
            let mut cmd = Command::new("bash");
            let cur_serial = eng.current_adb_serial();
            cmd.arg(&script).arg("--serial").arg(&cur_serial);
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            if full_aot {
                cmd.arg("--full-aot");
            }
            match cmd.output() {
                Ok(o) if o.status.success() => {
                    let out = String::from_utf8_lossy(&o.stdout);
                    for line in out.lines() {
                        let s = line.trim();
                        if s.starts_with("===") || s.contains("OK") || s.contains("CACHED") || s.contains("status=") {
                            eng.log(s.to_string());
                        }
                    }
                    eng.log(format!("✓ 全链路优化预编译完成 ({})", mode));
                }
                Ok(o) => {
                    eng.log(format!("✗ 预编译失败: {}", String::from_utf8_lossy(&o.stderr).trim()));
                }
                Err(e) => eng.log(format!("✗ 无法执行 prebuild.sh: {}", e)),
            }
            if let Ok(g) = eng.running.lock() {
                if let Some(ref rs) = *g {
                    rs.panel_ctx.invalidate_cache();
                }
            }
            eng.prebuild_running.store(false, Ordering::SeqCst);
        });
    }
}

/// Pure-ADB native Redroid debloat & low-RAM runtime tuning (works on Linux & vanilla Windows with 0 bash dependency).
/// Disables unrelated AOSP apps/services listed in `deploy/config/redroid-debloat.txt`, caps `max_cached_processes=4`,
/// disables BT/Wi-Fi scan/Location, and trims caches -> saves ~350-450 MB RAM & eliminates idle Android background wakeups.
fn debloat_redroid_native(serial: &str) -> io::Result<String> {
    let pkgs = parse_manifest_lines(EMBEDDED_DEBLOAT_PKGS);
    let mut sh = String::from("ENABLED=$(pm list packages -e); ");
    for pkg in pkgs {
        sh.push_str(&format!(
            "case \"$ENABLED\" in *\"package:{p}\"*) pm disable-user --user 0 {p} >/dev/null 2>&1 || true; am force-stop {p} >/dev/null 2>&1 || true ;; esac; ",
            p = pkg
        ));
    }
    sh.push_str(
        "settings put global activity_manager_constants max_cached_processes=4 >/dev/null 2>&1 || true; \
         settings put global cached_apps_freezer enabled >/dev/null 2>&1 || true; \
         settings put global app_standby_enabled 1 >/dev/null 2>&1 || true; \
         settings put global bluetooth_on 0 >/dev/null 2>&1 || true; \
         settings put global wifi_scan_always_enabled 0 >/dev/null 2>&1 || true; \
         settings put global location_mode 0 >/dev/null 2>&1 || true; \
         setprop persist.logd.size 128K >/dev/null 2>&1 || true; \
         pm trim-caches 128M >/dev/null 2>&1 || true; \
         echo \"REDROID_DEBLOAT_OK enabled=$(pm list packages -e 2>/dev/null | wc -l)\"",
    );
    let out = adb_cmd().args(["-s", serial, "shell", &sh]).output()?;
    if !out.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let tail = String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()
        .unwrap_or("REDROID_DEBLOAT_OK")
        .trim()
        .to_string();
    Ok(tail)
}

fn adb_cmd() -> Command {
    adb_command()
}

/// Detect the host's local LAN router IPv4 gateway (e.g. 192.168.1.1) so Redroid DNS resolves
/// in ~2ms over local Wi-Fi/Ethernet instead of 400ms+ over Tailscale/overseas DNS!
fn detect_lan_gateway_ipv4() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = fs::read_to_string("/proc/net/route") {
            for line in content.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() >= 3 && cols[1] == "00000000" && cols[0] != "tailscale0" {
                    if let Ok(gw_le) = u32::from_str_radix(cols[2], 16) {
                        let ip = Ipv4Addr::from(u32::from_be(gw_le));
                        if !ip.is_unspecified() && !ip.is_loopback() {
                            return Some(ip.to_string());
                        }
                    }
                }
            }
        }
    }
    // Derive `<lan_prefix>.1` fallback from local LAN IPv4
    let lan = detect_primary_lan_ipv4()?;
    let oct = lan.octets();
    Some(format!("{}.{}.{}.1", oct[0], oct[1], oct[2]))
}

/// Pre-warm Redroid `/etc/hosts` with Fanqie Bookstore/chapter/cover CDN IPs and block pure
/// ByteDance telemetry/log endpoints (inspired by VeraDroid vdshim), eliminating 1-5s Android DNS stalls.
fn warm_fanqie_hosts(serial: &str) {
    use std::net::ToSocketAddrs;
    const FANQIE_DOMAINS: &[&str] = &[
        "novel.snssdk.com",
        "reading.snssdk.com",
        "is.snssdk.com",
        "security.snssdk.com",
        "api5-normal-sinfonlineb.fqnovel.com",
        "api5-normal-sinfonlinec.fqnovel.com",
        "api3-normal-sinfonlineb.fqnovel.com",
        "api3-normal-sinfonlinec.fqnovel.com",
        "p3-novel.byteimg.com",
        "p6-novel.byteimg.com",
        "p9-novel.byteimg.com",
        "p3-reading-sign.fqnovelpic.com",
        "p6-reading-sign.fqnovelpic.com",
        "p9-reading-sign.fqnovelpic.com",
        "sf3-cdn-tos.douyinstatic.com",
        "lf3-static.bytednsdoc.com",
        "lf6-static.bytednsdoc.com",
    ];
    const TELEMETRY_BLOCK: &[&str] = &[
        "mon.snssdk.com",
        "log.snssdk.com",
        "mcs.snssdk.com",
        "toblog.ctobsnssdk.com",
    ];

    let mut lines = vec![
        "127.0.0.1 localhost".to_string(),
        "::1 ip6-localhost".to_string(),
    ];
    for d in TELEMETRY_BLOCK {
        lines.push(format!("0.0.0.0 {}", d));
    }
    #[cfg(not(target_os = "windows"))]
    let gw_dns = detect_lan_gateway_ipv4();
    for d in FANQIE_DOMAINS {
        let mut resolved: Option<Ipv4Addr> = None;
        #[cfg(not(target_os = "windows"))]
        if let Some(ref gw) = gw_dns {
            if let Ok(out) = Command::new("dig")
                .args(["+short", "+time=2", "+tries=1", &format!("@{}", gw), d, "A"])
                .output()
            {
                if out.status.success() {
                    for ln in String::from_utf8_lossy(&out.stdout).lines() {
                        if let Ok(ip) = ln.trim().parse::<Ipv4Addr>() {
                            if !ip.is_loopback() && !ip.is_unspecified() {
                                resolved = Some(ip);
                                break;
                            }
                        }
                    }
                }
            }
        }
        if resolved.is_none() {
            if let Ok(addrs) = (*d, 443u16).to_socket_addrs() {
                for sa in addrs {
                    if let SocketAddr::V4(v4) = sa {
                        if !v4.ip().is_loopback() && !v4.ip().is_unspecified() {
                            resolved = Some(*v4.ip());
                            break;
                        }
                    }
                }
            }
        }
        if let Some(ip) = resolved {
            lines.push(format!("{} {}", ip, d));
        }
    }
    if lines.len() <= 6 {
        return;
    }
    let body = lines.join("\n") + "\n";
    let tmp = std::env::temp_dir().join(format!("inkcast-redroid-hosts-{}", std::process::id()));
    if fs::write(&tmp, body).is_ok() {
        let _ = adb_cmd()
            .args(["-s", serial, "push", tmp.to_str().unwrap_or(""), "/etc/hosts"])
            .output();
        let _ = fs::remove_file(&tmp);
    }
}

fn detect_repo_root() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors() {
            if anc.join("tools/prebuild.sh").is_file() {
                return anc.to_path_buf();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn extract_json_str(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{}\"", key);
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let val = after.strip_prefix('"')?;
    let end = val.find('"')?;
    Some(val[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_reuse_requires_same_device_version_listener_and_agent() {
        let session = SessionIdentity { serial: "old".into(), runtime_version: Some("v1".into()) };
        assert!(session.ready_for(Some("old"), Some("v1"), true, true));
        assert!(!session.ready_for(Some("new"), Some("v1"), true, true));
        assert!(!session.ready_for(Some("old"), Some("v2"), true, true));
        assert!(!session.ready_for(Some("old"), Some("v1"), false, true));
        assert!(!session.ready_for(Some("old"), Some("v1"), true, false));
        let engine = ServerEngine::new(EngineConfig::default());
        assert!(engine.start_blocking_for_deploy(None, Some("v1"), false).is_err());
    }

    #[test]
    fn agent_timeout_is_fatal() {
        let result = RedroidAgentBackend::bind_and_wait("127.0.0.1:0", "target", "unused", Duration::ZERO);
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn control_port_conflict_does_not_invalidate_main_listener() {
        let main = TcpListener::bind("127.0.0.1:0").unwrap();
        let ctrl = TcpListener::bind("127.0.0.1:0").unwrap();
        let conflict = TcpListener::bind(ctrl.local_addr().unwrap()).unwrap_err();
        assert_eq!(conflict.kind(), io::ErrorKind::AddrInUse);
        let session = SessionIdentity { serial: "target".into(), runtime_version: None };
        assert!(session.ready_for(Some("target"), None, main.local_addr().is_ok(), true));
    }

    #[test]
    fn deployment_snapshot_clears_progress_on_failure() {
        let e = ServerEngine::new(EngineConfig::default());
        assert!(e.begin_deployment());
        assert!(!e.begin_deployment());
        e.set_stage(DeploymentState::Downloading, "downloading");
        e.set_download_progress(DownloadProgress::default());
        assert!(e.deployment_status().progress.is_some());
        e.set_stage(DeploymentState::Failed, "interrupted");
        let status = e.deployment_status();
        assert!(status.progress.is_none());
        assert_eq!(status.last_error.as_deref(), Some("interrupted"));
        assert!(e.begin_deployment());
    }

    #[test]
    fn embedded_debloat_manifest_parses_cleanly() {
        let pkgs = parse_manifest_lines(EMBEDDED_DEBLOAT_PKGS);
        assert!(pkgs.len() >= 50, "expected >= 50 debloat packages, got {}", pkgs.len());
        assert!(pkgs.contains(&"com.android.bluetooth"));
        assert!(pkgs.contains(&"com.android.cts.priv.ctsshim"));
        // Protected reader packages must never be in the debloat list
        assert!(!pkgs.contains(&"com.dragon.read"));
        assert!(!pkgs.contains(&"com.android.documentsui"));
        assert!(!pkgs.contains(&"com.android.providers.downloads.ui"));
        assert!(pkgs.iter().all(|p| !p.starts_with('#') && !p.contains(' ')));
    }

    #[test]
    fn embedded_fanqie_domains_manifest_parses_and_builds_regex() {
        let domains = parse_manifest_lines(EMBEDDED_FANQIE_DOMAINS);
        assert!(domains.contains(&"changdunovel.com"));
        assert!(domains.contains(&"fanqienovel.com"));
        assert!(domains.contains(&"ugurl.cn"));
        assert!(domains.contains(&"ugapk.cn"));
        let rx = fanqie_allowed_domain_regex();
        assert!(rx.starts_with("(^|\\.)("));
        assert!(rx.contains("fanqienovel\\.com"));
        assert!(rx.contains("ugapk\\.cn"));
        assert!(rx.ends_with(")$"));
    }
}
