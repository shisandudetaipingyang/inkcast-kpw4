use crate::backend::{adb_command, AndroidBackend};
use crate::session::Telemetry;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct AndroidSnapshot {
    pub online: bool,
    pub sdk: String,
    pub native_bridge: String,
    pub fps: String,
    pub mtu: String,
    pub mainkeys: String,
    pub wm_size: String,
    pub wm_density: String,
    pub enabled_packages: u32,
    pub fanqie_pid: String,
    pub fanqie_rss_mb: u32,
    pub focused_app: String,
    pub dexopt_status: String,
    pub oat_art_kb: u64,
    pub oat_odex_kb: u64,
    pub oat_vdex_kb: u64,
    pub processes: Vec<(String, String, u32, String)>, // (user, pid, rss_mb, name)
}

#[derive(Clone, Debug, Default)]
pub struct PanelSnapshot {
    pub uptime_s: u64,
    pub backend: String,
    pub adb_serial: String,
    pub active_clients: usize,
    pub agent_connected: bool,
    pub agent_rx_frames: u64,
    pub agent_rx_wire_bytes: u64,
    pub agent_rx_equiv_rgba_bytes: u64,
    pub agent_reconnects: u64,
    pub frames_sent: u64,
    pub bytes_sent: u64,
    pub throttled_frames: u64,
    pub tap_coalesced_frames: u64,
    pub enc_p50_us: u32,
    pub enc_p95_us: u32,
    pub dec_p50_us: u32,
    pub epdc_p50_us: u32,
    pub enc_history: Vec<u32>,
    pub compile_running: bool,
    pub compile_status: String,
    pub android: AndroidSnapshot,
}

struct AndroidCache {
    fast_ts: Instant,
    full_ts: Instant,
    snap: AndroidSnapshot,
}

pub struct PanelContext {
    pub started_at: Instant,
    pub backend: Arc<dyn AndroidBackend>,
    pub telemetry: Arc<Mutex<Telemetry>>,
    pub active_clients: Arc<AtomicUsize>,
    pub repo_root: PathBuf,
    android_cache: Mutex<Option<AndroidCache>>,
    probing: AtomicBool,
    compile_running: Arc<AtomicBool>,
    compile_status: Arc<Mutex<String>>,
}

impl PanelContext {
    pub fn new(
        backend: Arc<dyn AndroidBackend>,
        telemetry: Arc<Mutex<Telemetry>>,
        active_clients: Arc<AtomicUsize>,
    ) -> Arc<Self> {
        let repo_root = std::env::current_exe()
            .ok()
            .and_then(|exe| {
                exe.ancestors()
                    .find(|a| a.join("deploy/debloat-redroid.sh").is_file())
                    .map(|p| p.to_path_buf())
            })
            .unwrap_or_else(|| PathBuf::from("."));
        Arc::new(Self {
            started_at: Instant::now(),
            backend,
            telemetry,
            active_clients,
            repo_root,
            android_cache: Mutex::new(None),
            probing: AtomicBool::new(false),
            compile_running: Arc::new(AtomicBool::new(false)),
            compile_status: Arc::new(Mutex::new("idle".to_string())),
        })
    }

    pub fn invalidate_cache(&self) {
        if let Ok(mut g) = self.android_cache.lock() {
            *g = None;
        }
    }
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn parse_action_field(body: &str) -> Option<String> {
    let pos = body.find("\"action\"")?;
    let rest = &body[pos + 8..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if !after.starts_with('"') {
        return None;
    }
    let val = &after[1..];
    let end = val.find('"')?;
    Some(val[..end].to_string())
}

/// Run `adb -s <serial> shell <script>` with a strict wall-clock timeout so a wedged `adbd`
/// can never hang UI polling or HTTP control handlers.
fn run_adb_shell_timeout(serial: &str, script: &str, timeout: Duration) -> Option<String> {
    let mut child = adb_command()
        .args(["-s", serial, "shell", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::with_capacity(4096);
        let _ = stdout.take(256 * 1024).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let exited_ok = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // Detach reader on timeout so a backgrounded daemon holding stdout can never deadlock probing!
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let bytes = reader.join().ok()?;
    if !exited_ok {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Lightweight 5s probe (zero `pm list` / zero `dumpsys package` lock contention inside Redroid!):
/// only reads Fanqie PID, `/proc/$PID/status` VmRSS, and current focused window.
fn probe_android_fast_into(serial: &str, base: &AndroidSnapshot) -> AndroidSnapshot {
    let script = r#"
FQ_PID=$(pidof com.dragon.read 2>/dev/null | awk '{print $1}')
[ -z "$FQ_PID" ] && FQ_PID="-"
echo "FQ_PID=$FQ_PID"
if [ "$FQ_PID" != "-" ] && [ -r "/proc/$FQ_PID/status" ]; then
  awk '/^VmRSS:/ {print "FQ_RSS=" int($2/1024)}' "/proc/$FQ_PID/status" 2>/dev/null
else
  echo "FQ_RSS=0"
fi
echo "FOCUS=$(dumpsys window displays 2>/dev/null | grep -m 1 mCurrentFocus)"
"#;
    let Some(text) = run_adb_shell_timeout(serial, script, Duration::from_secs(3)) else {
        let mut off = base.clone();
        off.online = false;
        return off;
    };
    let mut snap = base.clone();
    snap.online = true;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            match k {
                "FQ_PID" => snap.fanqie_pid = v.split_whitespace().next().unwrap_or("-").to_string(),
                "FQ_RSS" => snap.fanqie_rss_mb = v.parse().unwrap_or(snap.fanqie_rss_mb),
                "FOCUS" => {
                    if !v.is_empty() {
                        let clean = v
                            .split_whitespace()
                            .last()
                            .unwrap_or(v)
                            .trim_end_matches('}');
                        snap.focused_app = clean.to_string();
                    }
                }
                _ => {}
            }
        }
    }
    snap
}

pub fn probe_android_live(serial: &str) -> AndroidSnapshot {
    let script = r#"
echo "SDK=$(getprop ro.build.version.sdk)"
echo "BRIDGE=$(getprop ro.dalvik.vm.native.bridge)"
echo "FPS=$(getprop ro.boot.redroid_fps)"
echo "MAINKEYS=$(getprop qemu.hw.mainkeys)"
echo "MTU=$(cat /sys/class/net/eth0/mtu 2>/dev/null || echo -)"
echo "WM_SIZE=$(wm size 2>/dev/null | tail -n 1)"
echo "WM_DENS=$(wm density 2>/dev/null | tail -n 1)"
echo "EN_PKGS=$(pm list packages -e 2>/dev/null | wc -l)"
echo "FQ_PID=$(pidof com.dragon.read 2>/dev/null || echo -)"
echo "FOCUS=$(dumpsys window displays 2>/dev/null | grep -m 1 mCurrentFocus)"
echo "DEXOPT=$(dumpsys package com.dragon.read 2>/dev/null | grep -m 1 'status=')"
echo "OAT_ART=$(stat -c %s /data/app/*/com.dragon.read-*/oat/*/base.art 2>/dev/null | head -n 1 || echo 0)"
echo "OAT_ODEX=$(stat -c %s /data/app/*/com.dragon.read-*/oat/*/base.odex 2>/dev/null | head -n 1 || echo 0)"
echo "OAT_VDEX=$(stat -c %s /data/app/*/com.dragon.read-*/oat/*/base.vdex 2>/dev/null | head -n 1 || echo 0)"
echo "---PROCS---"
ps -A -o USER,PID,RSS,NAME 2>/dev/null | grep -E '^u0_a|^system|^radio|^bluetoo' | sort -k3 -nr | head -n 10
"#;
    let Some(text) = run_adb_shell_timeout(serial, script, Duration::from_secs(5)) else {
        return AndroidSnapshot::default();
    };
    let mut snap = AndroidSnapshot {
        online: true,
        ..Default::default()
    };
    let mut in_procs = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line == "---PROCS---" {
            in_procs = true;
            continue;
        }
        if !in_procs {
            if let Some((k, v)) = line.split_once('=') {
                let v = v.trim();
                match k {
                    "SDK" => snap.sdk = v.to_string(),
                    "BRIDGE" => snap.native_bridge = v.to_string(),
                    "FPS" => snap.fps = v.to_string(),
                    "MAINKEYS" => snap.mainkeys = v.to_string(),
                    "MTU" => snap.mtu = v.to_string(),
                    "WM_SIZE" => snap.wm_size = v.replace("Physical size:", "").replace("Override size:", "").trim().to_string(),
                    "WM_DENS" => snap.wm_density = v.replace("Physical density:", "").replace("Override density:", "").trim().to_string(),
                    "EN_PKGS" => snap.enabled_packages = v.parse().unwrap_or(0),
                    "FQ_PID" => snap.fanqie_pid = v.split_whitespace().next().unwrap_or("-").to_string(),
                    "FOCUS" => {
                        let clean = v
                            .split_whitespace()
                            .last()
                            .unwrap_or(v)
                            .trim_end_matches('}');
                        snap.focused_app = clean.to_string();
                    }
                    "DEXOPT" => snap.dexopt_status = v.to_string(),
                    "OAT_ART" => snap.oat_art_kb = v.parse::<u64>().unwrap_or(0) / 1024,
                    "OAT_ODEX" => snap.oat_odex_kb = v.parse::<u64>().unwrap_or(0) / 1024,
                    "OAT_VDEX" => snap.oat_vdex_kb = v.parse::<u64>().unwrap_or(0) / 1024,
                    _ => {}
                }
            }
        } else {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 4 {
                let user = parts[0].to_string();
                let pid = parts[1].to_string();
                let rss_kb: u32 = parts[2].parse().unwrap_or(0);
                let rss_mb = rss_kb / 1024;
                let name = parts[3].to_string();
                if name == "com.dragon.read" {
                    snap.fanqie_rss_mb = rss_mb;
                }
                snap.processes.push((user, pid, rss_mb, name));
            }
        }
    }
    snap
}

fn get_android_snapshot(ctx: &PanelContext, force_refresh: bool) -> AndroidSnapshot {
    let Some(serial) = ctx.backend.adb_serial() else {
        return AndroidSnapshot::default();
    };
    let cached = ctx
        .android_cache
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|c| (c.fast_ts, c.full_ts, c.snap.clone())));

    if !force_refresh {
        if let Some((fast_ts, _, ref snap)) = cached {
            if fast_ts.elapsed() < Duration::from_secs(5) {
                return snap.clone();
            }
        }
    }

    // Singleflight guard: if another thread is already probing ADB, return the latest cached snapshot
    // instead of stampeding concurrent `adb shell` processes into Redroid!
    if ctx.probing.swap(true, Ordering::AcqRel) {
        return cached.map(|(_, _, s)| s).unwrap_or_default();
    }

    struct ProbeGuard<'a>(&'a AtomicBool);
    impl Drop for ProbeGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let _pg = ProbeGuard(&ctx.probing);

    let now = Instant::now();
    let need_full = force_refresh
        || match cached {
            None => true,
            Some((_, full_ts, ref s)) => !s.online || full_ts.elapsed() >= Duration::from_secs(60),
        };

    let (fresh, full_ts) = if need_full {
        (probe_android_live(serial), now)
    } else {
        let (_, prev_full_ts, prev_snap) = cached.unwrap();
        (probe_android_fast_into(serial, &prev_snap), prev_full_ts)
    };

    if let Ok(mut g) = ctx.android_cache.lock() {
        *g = Some(AndroidCache {
            fast_ts: Instant::now(),
            full_ts,
            snap: fresh.clone(),
        });
    }
    fresh
}

pub fn collect_snapshot(ctx: &PanelContext, force_refresh: bool) -> PanelSnapshot {
    let uptime_s = ctx.started_at.elapsed().as_secs();
    let active_clients = ctx.active_clients.load(Ordering::Relaxed);
    let ag = ctx.backend.agent_metrics();
    let tele = ctx.telemetry.lock().map(|g| g.clone()).unwrap_or_default();

    let enc_slice = tele.enc_us_samples.as_slice();
    let dec_slice = tele.cli_dec_us_samples.as_slice();
    let epdc_slice = tele.epdc_us_samples.as_slice();
    let enc_p50 = Telemetry::percentile(enc_slice, 50);
    let enc_p95 = Telemetry::percentile(enc_slice, 95);
    let dec_p50 = Telemetry::percentile(dec_slice, 50);
    let epdc_p50 = Telemetry::percentile(epdc_slice, 50);
    let enc_history = tele.enc_us_samples.recent(48);

    let android = get_android_snapshot(ctx, force_refresh);
    let compile_running = ctx.compile_running.load(Ordering::Relaxed);
    let compile_status = ctx
        .compile_status
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "idle".to_string());

    PanelSnapshot {
        uptime_s,
        backend: ctx.backend.backend_name().to_string(),
        adb_serial: ctx.backend.adb_serial().unwrap_or("mock").to_string(),
        active_clients,
        agent_connected: ag.connected,
        agent_rx_frames: ag.rx_frames,
        agent_rx_wire_bytes: ag.rx_wire_bytes,
        agent_rx_equiv_rgba_bytes: ag.rx_equiv_rgba_bytes,
        agent_reconnects: ag.reconnects,
        frames_sent: tele.frames_sent,
        bytes_sent: tele.bytes_sent,
        throttled_frames: tele.throttled_frames,
        tap_coalesced_frames: tele.tap_coalesced_frames,
        enc_p50_us: enc_p50,
        enc_p95_us: enc_p95,
        dec_p50_us: dec_p50,
        epdc_p50_us: epdc_p50,
        enc_history,
        compile_running,
        compile_status,
        android,
    }
}

pub fn build_status_json(ctx: &PanelContext, force_refresh: bool) -> String {
    let uptime_s = ctx.started_at.elapsed().as_secs();
    let active_clients = ctx.active_clients.load(Ordering::Relaxed);
    let ag = ctx.backend.agent_metrics();
    let tele = ctx.telemetry.lock().map(|g| g.clone()).unwrap_or_default();

    let enc_slice = tele.enc_us_samples.as_slice();
    let dec_slice = tele.cli_dec_us_samples.as_slice();
    let epdc_slice = tele.epdc_us_samples.as_slice();
    let enc_p50 = Telemetry::percentile(enc_slice, 50);
    let enc_p95 = Telemetry::percentile(enc_slice, 95);
    let dec_p50 = Telemetry::percentile(dec_slice, 50);
    let epdc_p50 = Telemetry::percentile(epdc_slice, 50);

    let mut enc_hist = String::from("[");
    let recent_enc = tele.enc_us_samples.recent(48);
    for (idx, &v) in recent_enc.iter().enumerate() {
        if idx > 0 {
            enc_hist.push(',');
        }
        enc_hist.push_str(&v.to_string());
    }
    enc_hist.push(']');

    let android = get_android_snapshot(ctx, force_refresh);
    let mut procs_json = String::from("[");
    for (idx, (u, pid, rss_mb, name)) in android.processes.iter().enumerate() {
        if idx > 0 {
            procs_json.push(',');
        }
        procs_json.push_str(&format!(
            "{{\"user\":\"{}\",\"pid\":\"{}\",\"rss_mb\":{},\"name\":\"{}\"}}",
            json_escape(u),
            json_escape(pid),
            rss_mb,
            json_escape(name)
        ));
    }
    procs_json.push(']');

    let compile_running = ctx.compile_running.load(Ordering::Relaxed);
    let compile_status = ctx
        .compile_status
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "idle".to_string());

    format!(
        "{{\"uptime_s\":{},\"backend\":\"{}\",\"adb_serial\":\"{}\",\"active_clients\":{},\"agent\":{{\"connected\":{},\"rx_frames\":{},\"rx_wire_bytes\":{},\"rx_equiv_rgba_bytes\":{},\"reconnects\":{}}},\"stream\":{{\"frames_sent\":{},\"bytes_sent\":{},\"throttled_frames\":{},\"tap_coalesced_frames\":{},\"enc_p50_us\":{},\"enc_p95_us\":{},\"dec_p50_us\":{},\"epdc_p50_us\":{},\"enc_history\":{}}},\"precompile\":{{\"running\":{},\"status_msg\":\"{}\",\"dexopt\":\"{}\",\"oat_art_kb\":{},\"oat_odex_kb\":{},\"oat_vdex_kb\":{}}},\"android\":{{\"online\":{},\"sdk\":\"{}\",\"native_bridge\":\"{}\",\"fps\":\"{}\",\"mtu\":\"{}\",\"mainkeys\":\"{}\",\"wm_size\":\"{}\",\"wm_density\":\"{}\",\"enabled_packages\":{},\"fanqie_pid\":\"{}\",\"fanqie_rss_mb\":{},\"focused_app\":\"{}\",\"processes\":{}}}}}",
        uptime_s,
        json_escape(ctx.backend.backend_name()),
        json_escape(ctx.backend.adb_serial().unwrap_or("mock")),
        active_clients,
        ag.connected,
        ag.rx_frames,
        ag.rx_wire_bytes,
        ag.rx_equiv_rgba_bytes,
        ag.reconnects,
        tele.frames_sent,
        tele.bytes_sent,
        tele.throttled_frames,
        tele.tap_coalesced_frames,
        enc_p50,
        enc_p95,
        dec_p50,
        epdc_p50,
        enc_hist,
        compile_running,
        json_escape(&compile_status),
        json_escape(&android.dexopt_status),
        android.oat_art_kb,
        android.oat_odex_kb,
        android.oat_vdex_kb,
        android.online,
        json_escape(&android.sdk),
        json_escape(&android.native_bridge),
        json_escape(&android.fps),
        json_escape(&android.mtu),
        json_escape(&android.mainkeys),
        json_escape(&android.wm_size),
        json_escape(&android.wm_density),
        android.enabled_packages,
        json_escape(&android.fanqie_pid),
        android.fanqie_rss_mb,
        json_escape(&android.focused_app),
        procs_json
    )
}

pub fn execute_action(ctx: &Arc<PanelContext>, body: &str) -> (u16, String) {
    let Some(action) = parse_action_field(body) else {
        return (400, "{\"ok\":false,\"error\":\"missing action\"}".to_string());
    };

    match action.as_str() {
        "force_keyframe" => match ctx.backend.request_force_frame() {
            Ok(()) => (200, "{\"ok\":true,\"message\":\"已通知 InkcastAgent 强制推送全量关键帧\"}".to_string()),
            Err(e) => (502, format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()))),
        },
        "sleep_agent" => match ctx.backend.set_sleeping(true) {
            Ok(()) => (200, "{\"ok\":true,\"message\":\"InkcastAgent 已进入零功耗休眠采集态\"}".to_string()),
            Err(e) => (502, format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()))),
        },
        "wake_agent" => match ctx.backend.set_sleeping(false) {
            Ok(()) => (200, "{\"ok\":true,\"message\":\"InkcastAgent 已唤醒并恢复增量采集\"}".to_string()),
            Err(e) => (502, format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()))),
        },
        "launch_fanqie" | "restart_fanqie" | "trim_memory" | "fix_mtu" | "debloat" | "precompile_profile" | "precompile_speed" => {
            let Some(serial) = ctx.backend.adb_serial().map(|s| s.to_string()) else {
                return (400, "{\"ok\":false,\"error\":\"当前为 Mock 后端，无 ADB 设备\"}".to_string());
            };
            match action.as_str() {
                "launch_fanqie" => {
                    let res = adb_command()
                        .args([
                            "-s",
                            &serial,
                            "shell",
                            "COMP=$(cmd package resolve-activity --brief com.dragon.read 2>/dev/null | tail -n 1); case \"$COMP\" in com.dragon.read/*) ;; *) COMP='com.dragon.read/.pages.splash.SplashActivity' ;; esac; am start -n \"$COMP\" -f 0x10200000",
                        ])
                        .output();
                    ctx.invalidate_cache();
                    match res {
                        Ok(o) if o.status.success() => (200, "{\"ok\":true,\"message\":\"已切回番茄小说（保留当前阅读页）\"}".to_string()),
                        Ok(o) => {
                            let err = String::from_utf8_lossy(&o.stderr);
                            let out = String::from_utf8_lossy(&o.stdout);
                            let msg = if err.trim().is_empty() { out.trim() } else { err.trim() };
                            (502, format!("{{\"ok\":false,\"error\":\"切回番茄失败: {}\"}}", json_escape(msg)))
                        }
                        Err(e) => (502, format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()))),
                    }
                }
                "restart_fanqie" => {
                    let res = adb_command()
                        .args([
                            "-s",
                            &serial,
                            "shell",
                            "am force-stop com.dragon.read && COMP=$(cmd package resolve-activity --brief com.dragon.read 2>/dev/null | tail -n 1); case \"$COMP\" in com.dragon.read/*) ;; *) COMP='com.dragon.read/.pages.splash.SplashActivity' ;; esac; am start -n \"$COMP\" -f 0x10200000",
                        ])
                        .output();
                    ctx.invalidate_cache();
                    match res {
                        Ok(o) if o.status.success() => (200, "{\"ok\":true,\"message\":\"已重启番茄小说进程\"}".to_string()),
                        Ok(o) => (502, format!("{{\"ok\":false,\"error\":\"重启失败: {}\"}}", json_escape(String::from_utf8_lossy(&o.stderr).trim()))),
                        Err(e) => (502, format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()))),
                    }
                }
                "trim_memory" => {
                    let res = adb_command()
                        .args(["-s", &serial, "shell", "am send-trim-memory com.dragon.read RUNNING_CRITICAL && am send-trim-memory com.dragon.read COMPLETE"])
                        .output();
                    ctx.invalidate_cache();
                    match res {
                        Ok(o) if o.status.success() => (200, "{\"ok\":true,\"message\":\"已无感触发番茄小说内存缓存回收（不断开阅读页）\"}".to_string()),
                        Ok(o) => (502, format!("{{\"ok\":false,\"error\":\"内存回收失败: {}\"}}", json_escape(String::from_utf8_lossy(&o.stderr).trim()))),
                        Err(e) => (502, format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()))),
                    }
                }
                "fix_mtu" => {
                    let res = adb_command()
                        .args(["-s", &serial, "shell", "ip link set eth0 mtu 1280"])
                        .output();
                    ctx.invalidate_cache();
                    match res {
                        Ok(o) if o.status.success() => (200, "{\"ok\":true,\"message\":\"已设置容器 eth0 MTU = 1280（防 Tailscale PMTU 黑洞）\"}".to_string()),
                        Ok(o) => (502, format!("{{\"ok\":false,\"error\":\"设置 MTU 失败: {}\"}}", json_escape(String::from_utf8_lossy(&o.stderr).trim()))),
                        Err(e) => (502, format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()))),
                    }
                }
                "debloat" => {
                    let script = ctx.repo_root.join("deploy/debloat-redroid.sh");
                    if !script.is_file() {
                        return (404, "{\"ok\":false,\"error\":\"debloat-redroid.sh 未找到\"}".to_string());
                    }
                    let mut cmd = Command::new("bash");
                    cmd.arg(&script).arg(&serial);
                    #[cfg(target_os = "windows")]
                    {
                        use std::os::windows::process::CommandExt;
                        cmd.creation_flags(0x0800_0000);
                    }
                    let res = cmd.output();
                    ctx.invalidate_cache();
                    match res {
                        Ok(o) if o.status.success() => {
                            let tail = String::from_utf8_lossy(&o.stdout)
                                .lines()
                                .last()
                                .unwrap_or("REDROID_DEBLOAT_OK")
                                .to_string();
                            (200, format!("{{\"ok\":true,\"message\":\"去臃肿完成: {}\"}}", json_escape(&tail)))
                        }
                        Ok(o) => (500, format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&String::from_utf8_lossy(&o.stderr)))),
                        Err(e) => (500, format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()))),
                    }
                }
                "precompile_profile" | "precompile_speed" => {
                    if ctx.compile_running.swap(true, Ordering::SeqCst) {
                        return (200, "{\"ok\":true,\"message\":\"ART AOT 预编译已在后台执行中...\"}".to_string());
                    }
                    let mode = if action == "precompile_speed" { "speed" } else { "speed-profile" };
                    if let Ok(mut g) = ctx.compile_status.lock() {
                        *g = format!("compiling ({})", mode);
                    }
                    let ctx_bg = Arc::clone(ctx);
                    std::thread::spawn(move || {
                        let cmd_str = format!(
                            "cmd package compile -m {} -f com.dragon.read && (cmd package compile -m {} -f com.android.adbkeyboard || true) && (cmd package compile --compile-layouts com.dragon.read || true) && touch /data/local/tmp/.fanqie_aot_done",
                            mode, mode
                        );
                        let res = adb_command()
                            .args(["-s", &serial, "shell", &cmd_str])
                            .output();
                        let msg = match res {
                            Ok(o) if o.status.success() => format!("done ({})", mode),
                            Ok(o) => format!("failed: {}", String::from_utf8_lossy(&o.stderr).trim()),
                            Err(e) => format!("error: {}", e),
                        };
                        if let Ok(mut g) = ctx_bg.compile_status.lock() {
                            *g = msg;
                        }
                        ctx_bg.invalidate_cache();
                        ctx_bg.compile_running.store(false, Ordering::SeqCst);
                    });
                    (200, format!("{{\"ok\":true,\"message\":\"已启动后台 ART AOT 预编译（模式: {}），完成后自动刷新指标\"}}", mode))
                }
                _ => (400, "{\"ok\":false,\"error\":\"unknown action\"}".to_string()),
            }
        }
        _ => (400, "{\"ok\":false,\"error\":\"unsupported action\"}".to_string()),
    }
}
