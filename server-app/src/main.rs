pub mod deploy_core;
mod engine;
#[cfg(not(target_os = "windows"))]
mod gtk4_ffi;
mod kindle_usb;
#[cfg(target_os = "windows")]
mod win32_ui;
#[cfg(target_os = "windows")]
mod win_deploy;

use engine::{EngineConfig, ServerEngine};
#[cfg(not(target_os = "windows"))]
use inkcast_server::panel::PanelSnapshot;
#[cfg(not(target_os = "windows"))]
use inkcast_server::pipeline::TonePreset;
#[cfg(not(target_os = "windows"))]
use inkcast_server::scheduler::RefreshProfile;
use std::net::Ipv4Addr;
use std::path::PathBuf;
#[cfg(not(target_os = "windows"))]
use std::sync::atomic::Ordering;
#[cfg(not(target_os = "windows"))]
use std::sync::Arc;
use std::time::Duration;

fn parse_cli() -> (EngineConfig, bool, bool) {
    let mut cfg = EngineConfig::default();
    let mut headless = false;
    let mut resume_deploy = false;
    let args: Vec<String> = std::env::args().collect();
    match deploy_core::uninstall::Request::parse(&args[1..]) {
        Ok(None) => {}
        Ok(Some(request)) => {
            #[cfg(windows)]
            std::process::exit(win_deploy::uninstall::run_uninstall_cli(request));
            #[cfg(not(windows))]
            {
                let _ = request;
                eprintln!("--uninstall 仅适用于 Windows 部署");
                std::process::exit(2);
            }
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--headless" => headless = true,
            "--resume-deploy" => resume_deploy = true,
            "--adb-serial" if i + 1 < args.len() => {
                i += 1;
                cfg.adb_serial = args[i].clone();
                cfg.adb_serial_explicit = true;
            }
            "--tcp-bind" if i + 1 < args.len() => {
                i += 1;
                cfg.tcp_bind = args[i].clone();
            }
            "--control-bind" if i + 1 < args.len() => {
                i += 1;
                cfg.control_bind = args[i].clone();
            }
            "--agent-listen" if i + 1 < args.len() => {
                i += 1;
                cfg.agent_listen = args[i].clone();
            }
            "--token-file" if i + 1 < args.len() => {
                i += 1;
                cfg.token_file = PathBuf::from(&args[i]);
            }
            "--advertise-ip" if i + 1 < args.len() => {
                i += 1;
                if let Ok(ip) = args[i].parse::<Ipv4Addr>() {
                    cfg.advertise_ip = ip;
                    cfg.advertise_ip_explicit = true;
                }
            }
            "--no-discovery" => cfg.enable_discovery = false,
            _ => {}
        }
        i += 1;
    }
    (cfg, headless, resume_deploy)
}

#[cfg(unix)]
fn acquire_headless_lock() -> Option<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX_NB: i32 = 2 | 4;
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("inkcast-private"));
    let lock_dir = dir.join("inkcast");
    let _ = std::fs::create_dir_all(&lock_dir);
    let _ = std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o700));
    let lock_path = lock_dir.join("headless.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(lock_path)
        .ok()?;
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX_NB) };
    if rc == 0 {
        Some(file)
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
struct WinHeadlessMutex(*mut core::ffi::c_void);

#[cfg(target_os = "windows")]
impl Drop for WinHeadlessMutex {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
        }
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn acquire_headless_lock() -> Option<WinHeadlessMutex> {
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            lp_mutex_attributes: *mut core::ffi::c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> *mut core::ffi::c_void;
        fn GetLastError() -> u32;
        fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    let name: Vec<u16> = "Local\\InkCastServerHeadlessMutex\0".encode_utf16().collect();
    let h = unsafe { CreateMutexW(core::ptr::null_mut(), 0, name.as_ptr()) };
    if h.is_null() {
        return None;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(h);
        }
        None
    } else {
        Some(WinHeadlessMutex(h))
    }
}

fn main() {
    let (cfg, headless, resume_deploy) = parse_cli();
    let engine = ServerEngine::new(cfg);

    if headless {
        let _headless_lock = match acquire_headless_lock() {
            Some(g) => g,
            None => {
                eprintln!("ERR: another inkcast-server-app --headless instance is already running");
                std::process::exit(1);
            }
        };
        if let Err(e) = engine.start_blocking() {
            eprintln!("ERR: {}", e);
            std::process::exit(1);
        }
        engine.poll_kindle_usb(false);
        println!("INKCAST_SERVER_APP_HEADLESS_OK");
        loop {
            // USB hot-plug and LAN state are cached in the engine. Keep the
            // headless loop responsive without waking the process every second.
            std::thread::sleep(Duration::from_millis(2500));
            engine.poll_kindle_usb(false);
        }
    }

    #[cfg(target_os = "windows")]
    win32_ui::run(engine, resume_deploy);

    #[cfg(not(target_os = "windows"))]
    {
        let _ = resume_deploy;
        linux_ui::run(engine);
    }
}

#[cfg(not(target_os = "windows"))]
mod linux_ui {
    use super::*;
    use crate::gtk4_ffi::*;
    use std::ffi::{c_int, c_void};
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Mutex;

    const SIMPLE_DARK_CSS: &str = r#"
window, .background {
    background-color: #09090b;
    color: #f4f4f5;
    font-family: "PingFang SC", "Noto Sans CJK SC", "Microsoft YaHei", "Inter", sans-serif;
}
headerbar {
    background-color: #09090b;
    color: #f4f4f5;
    border-bottom: 1px solid #27272a;
    box-shadow: none;
    min-height: 44px;
    padding: 4px 12px;
}
.brand-title { font-size: 15px; font-weight: 700; color: #ffffff; }
.status-card {
    background-color: #111114;
    border: 1px solid #27272a;
    border-radius: 12px;
    padding: 16px 18px;
}
.status-main { font-size: 18px; font-weight: 700; color: #ffffff; }
.status-ok { color: #4ade80; }
.status-warn { color: #fbbf24; }
.status-sub { font-size: 13px; color: #a1a1aa; }
.status-ip { font-size: 12.5px; color: #71717a; font-family: "JetBrains Mono", monospace; }

button.s-btn {
    background-image: none;
    background-color: #18181b;
    color: #f4f4f5;
    border: 1px solid #2e2e34;
    border-radius: 10px;
    padding: 11px 14px;
    font-size: 14px;
    font-weight: 600;
    box-shadow: none;
    min-height: 44px;
}
button.s-btn:hover { background-color: #27272a; border-color: #52525b; }
button.s-btn:disabled { opacity: 0.4; }

button.s-primary {
    background-image: none;
    background-color: #ffffff;
    color: #09090b;
    border: 1px solid #ffffff;
    border-radius: 10px;
    padding: 11px 14px;
    font-size: 14px;
    font-weight: 700;
    box-shadow: none;
    min-height: 44px;
}
button.s-primary:hover { background-color: #e4e4e7; border-color: #e4e4e7; }

button.s-stop {
    background-image: none;
    background-color: rgba(239, 68, 68, 0.16);
    color: #fca5a5;
    border: 1px solid rgba(239, 68, 68, 0.45);
    border-radius: 10px;
    padding: 11px 14px;
    font-size: 14px;
    font-weight: 700;
    box-shadow: none;
    min-height: 44px;
}
button.s-stop:hover { background-color: rgba(239, 68, 68, 0.26); }

button.s-ready {
    background-image: none;
    background-color: rgba(34, 197, 94, 0.16);
    color: #86efac;
    border: 1px solid rgba(34, 197, 94, 0.45);
    border-radius: 10px;
    padding: 11px 14px;
    font-size: 14px;
    font-weight: 600;
    box-shadow: none;
    min-height: 44px;
}
button.s-ready:hover { background-color: rgba(34, 197, 94, 0.26); }

entry.s-entry {
    background-color: #111114;
    color: #f4f4f5;
    border: 1px solid #2e2e34;
    border-radius: 10px;
    padding: 9px 12px;
    font-size: 13.5px;
    min-height: 40px;
}
.hint-bar {
    font-size: 12px;
    color: #a1a1aa;
    padding: 2px 4px;
}
"#;

    struct UiHandles {
        engine: Arc<ServerEngine>,
        latest_snap: Arc<Mutex<PanelSnapshot>>,
        cached_lan_ip: Arc<Mutex<std::net::Ipv4Addr>>,
        stop_bg: Arc<AtomicBool>,
        lbl_status: Ptr,
        lbl_kindle: Ptr,
        lbl_addr: Ptr,
        lbl_hint: Ptr,
        btn_toggle: Ptr,
        btn_gc16: Ptr,
        btn_mode: Ptr,
        btn_night: Ptr,
        btn_fanqie: Ptr,
        btn_eject: Ptr,
        last_btn_state: u8, /* 0=init, 1=stopped, 2=starting, 3=running, 4=stopping */
        was_usb_mounted: bool,
    }

    extern "C" fn drop_ui_handles(data: *mut c_void) {
        if !data.is_null() {
            unsafe { drop(Box::from_raw(data as *mut UiHandles)); }
        }
    }

    extern "C" fn on_ui_tick(data: *mut c_void) -> c_int {
      std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        let ui = &mut *(data as *mut UiHandles);
        if ui.stop_bg.load(Ordering::Relaxed) {
            return 0;
        }
        let snap = ui
            .latest_snap
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let running = ui.engine.is_running();
        let starting = ui.engine.is_starting();
        let stopping = ui.engine.is_stopping();
        let usb = ui.engine.kindle_usb_snapshot();

        // 1. Service state label + 4-state start/stop button (never stuck on "启动中..." after failure!)
        if stopping {
            set_label(ui.lbl_status, "● 正在停止...");
            remove_css(ui.lbl_status, "status-ok");
            add_css(ui.lbl_status, "status-warn");
            if ui.last_btn_state != 4 {
                ui.last_btn_state = 4;
                let s = cstr("停止中...");
                gtk_button_set_label(ui.btn_toggle, s.as_ptr());
            }
        } else if running {
            set_label(ui.lbl_status, "● 正在运行");
            remove_css(ui.lbl_status, "status-warn");
            add_css(ui.lbl_status, "status-ok");
            if ui.last_btn_state != 3 {
                ui.last_btn_state = 3;
                let s = cstr("停止服务");
                gtk_button_set_label(ui.btn_toggle, s.as_ptr());
                remove_css(ui.btn_toggle, "s-primary");
                add_css(ui.btn_toggle, "s-stop");
            }
        } else if starting {
            set_label(ui.lbl_status, "● 正在启动...");
            remove_css(ui.lbl_status, "status-ok");
            add_css(ui.lbl_status, "status-warn");
            if ui.last_btn_state != 2 {
                ui.last_btn_state = 2;
                let s = cstr("启动中...");
                gtk_button_set_label(ui.btn_toggle, s.as_ptr());
            }
        } else {
            set_label(ui.lbl_status, "○ 未启动");
            remove_css(ui.lbl_status, "status-ok");
            remove_css(ui.lbl_status, "status-warn");
            if ui.last_btn_state != 1 {
                ui.last_btn_state = 1;
                let s = cstr("启动服务");
                gtk_button_set_label(ui.btn_toggle, s.as_ptr());
                remove_css(ui.btn_toggle, "s-stop");
                add_css(ui.btn_toggle, "s-primary");
            }
        }
        gtk_widget_set_sensitive(ui.btn_toggle, if starting || stopping { 0 } else { 1 });
        gtk_widget_set_sensitive(ui.btn_gc16, if running && !stopping { 1 } else { 0 });
        gtk_widget_set_sensitive(ui.btn_fanqie, if running && !stopping { 1 } else { 0 });

        // 2. Plain-language Kindle connection status
        let kindle_txt = if snap.active_clients > 0 {
            format!("Kindle 已连接（{} 台设备正在看书）", snap.active_clients)
        } else if usb.mounted_path.is_some() {
            if usb.net_ok {
                "已插上 Kindle，网络与配置已自动同步，点「安全弹出」后拔线即可看书".to_string()
            } else {
                "已插上 Kindle，配置已写入，正在等待服务启动完成...".to_string()
            }
        } else if running {
            "服务已就绪 · 在 Kindle 书架点「InkCast 番茄小说」即可连接".to_string()
        } else {
            "请先点击「启动服务」，插上 Kindle 数据线会自动配好网络".to_string()
        };
        set_label(ui.lbl_kindle, &kindle_txt);

        let ip = ui
            .cached_lan_ip
            .lock()
            .map(|g| *g)
            .unwrap_or(ui.engine.cfg.advertise_ip);
        set_label(ui.lbl_addr, &format!("本机局域网地址：{}", ip));

        // 3. Mode (4 modes aligned with KPW4 HUD) & Tone (3 presets) button labels
        let prof = RefreshProfile::from_u8(ui.engine.live_cfg.profile.load(Ordering::Relaxed));
        let lite = ui.engine.live_cfg.ultra_lite_y1.load(Ordering::Relaxed);
        let mode_lbl = cstr(match (prof, lite) {
            (RefreshProfile::Adaptive, true) => "阅读模式：极速省流",
            (RefreshProfile::Fast, _) => "阅读模式：极速翻页",
            (RefreshProfile::Crisp, _) => "阅读模式：精致图文",
            _ => "阅读模式：智能清晰",
        });
        gtk_button_set_label(ui.btn_mode, mode_lbl.as_ptr());

        let tone = TonePreset::from_u8(ui.engine.live_cfg.tone_preset.load(Ordering::Relaxed));
        let night_lbl = cstr(match tone {
            TonePreset::DarkInvert => "画质色调：夜间反色",
            TonePreset::Standard => "画质色调：标准原色",
            TonePreset::Reading => "画质色调：阅读高对比",
        });
        gtk_button_set_label(ui.btn_night, night_lbl.as_ptr());

        // 4. Eject button highlight when Kindle USB is plugged in
        let usb_mounted = usb.mounted_path.is_some();
        gtk_widget_set_sensitive(ui.btn_eject, if usb_mounted { 1 } else { 0 });
        if usb_mounted != ui.was_usb_mounted {
            ui.was_usb_mounted = usb_mounted;
            if usb_mounted {
                let s = cstr("安全弹出 Kindle");
                gtk_button_set_label(ui.btn_eject, s.as_ptr());
                remove_css(ui.btn_eject, "s-btn");
                add_css(ui.btn_eject, "s-ready");
            } else {
                let s = cstr("未插入 Kindle USB");
                gtk_button_set_label(ui.btn_eject, s.as_ptr());
                remove_css(ui.btn_eject, "s-ready");
                add_css(ui.btn_eject, "s-btn");
            }
        }

        // 5. Single plain-language latest hint line
        if let Some(last) = ui.engine.logs_snapshot().last() {
            set_label(ui.lbl_hint, last);
        }
        1
      })).unwrap_or(0)
    }

    struct ActivateData {
        engine: Arc<ServerEngine>,
        stop_bg: Arc<AtomicBool>,
        activated: AtomicBool,
        main_win: AtomicUsize,
    }

    unsafe extern "C" fn on_activate(app: Ptr, data: *mut c_void) {
        let act = &*(data as *const ActivateData);
        if act.activated.swap(true, Ordering::SeqCst) {
            let existing = act.main_win.load(Ordering::Acquire) as Ptr;
            if !existing.is_null() {
                gtk_window_present(existing);
            }
            return;
        }
        let engine = Arc::clone(&act.engine);
        let stop_bg = Arc::clone(&act.stop_bg);
        let prov = gtk_css_provider_new();
        let css_c = cstr(SIMPLE_DARK_CSS);
        gtk_css_provider_load_from_data(prov, css_c.as_ptr(), -1);
        gtk_style_context_add_provider_for_display(gdk_display_get_default(), prov, CSS_PRIO_APP);

        let win = gtk_application_window_new(app);
        act.main_win.store(win as usize, Ordering::Release);
        let wtitle = cstr("InkCast 番茄阅读助手");
        gtk_window_set_title(win, wtitle.as_ptr());
        gtk_window_set_default_size(win, 500, 400);

        let hb = gtk_header_bar_new();
        let title = make_label("▲ InkCast 番茄阅读助手", "brand-title", 0.5);
        gtk_header_bar_set_title_widget(hb, title);
        gtk_window_set_titlebar(win, hb);

        let root = gtk_box_new(ORIENT_V, 14);
        gtk_widget_set_margin_top(root, 18);
        gtk_widget_set_margin_bottom(root, 16);
        gtk_widget_set_margin_start(root, 18);
        gtk_widget_set_margin_end(root, 18);

        // Status card
        let card = gtk_box_new(ORIENT_V, 6);
        add_css(card, "status-card");
        let lbl_status = make_label("● 正在启动...", "status-main", 0.0);
        add_css(lbl_status, "status-warn");
        let lbl_kindle = make_label("正在准备番茄小说环境，插上 Kindle 会自动同步网络配置...", "status-sub", 0.0);
        gtk_label_set_ellipsize(lbl_kindle, ELLIPSIZE_END);
        let lbl_addr = make_label("本机局域网地址：检测中...", "status-ip", 0.0);
        gtk_box_append(card, lbl_status);
        gtk_box_append(card, lbl_kindle);
        gtk_box_append(card, lbl_addr);
        gtk_box_append(root, card);

        // 2x3 big plain-language buttons
        let row1 = gtk_box_new(ORIENT_H, 10);
        gtk_box_set_homogeneous(row1, 1);
        let btn_toggle = make_button("启动服务", "s-primary");
        let btn_gc16 = make_button("全屏清残影", "s-btn");
        gtk_box_append(row1, btn_toggle);
        gtk_box_append(row1, btn_gc16);
        gtk_box_append(root, row1);

        let row2 = gtk_box_new(ORIENT_H, 10);
        gtk_box_set_homogeneous(row2, 1);
        let btn_mode = make_button("阅读模式：智能清晰", "s-btn");
        let btn_night = make_button("画质色调：阅读高对比", "s-btn");
        gtk_box_append(row2, btn_mode);
        gtk_box_append(row2, btn_night);
        gtk_box_append(root, row2);

        let row3 = gtk_box_new(ORIENT_H, 10);
        gtk_box_set_homogeneous(row3, 1);
        let btn_fanqie = make_button("回到番茄小说", "s-btn");
        let btn_eject = make_button("未插入 Kindle USB", "s-btn");
        gtk_widget_set_sensitive(btn_eject, 0);
        gtk_box_append(row3, btn_fanqie);
        gtk_box_append(row3, btn_eject);
        gtk_box_append(root, row3);

        // Chinese search input bar
        let input_row = gtk_box_new(ORIENT_H, 8);
        let text_entry = gtk_entry_new();
        let ph = cstr("在电脑输入书名或中文，直接发到 Kindle 搜索框...");
        gtk_entry_set_placeholder_text(text_entry, ph.as_ptr());
        add_css(text_entry, "s-entry");
        gtk_widget_set_hexpand(text_entry, 1);
        let btn_send = make_button("发送", "s-primary");
        gtk_box_append(input_row, text_entry);
        gtk_box_append(input_row, btn_send);
        gtk_box_append(root, input_row);

        // Single plain-language hint line
        let lbl_hint = make_label("就绪", "hint-bar", 0.0);
        gtk_label_set_ellipsize(lbl_hint, ELLIPSIZE_END);
        gtk_box_append(root, lbl_hint);

        gtk_window_set_child(win, root);

        {
            let eng = Arc::clone(&engine);
            connect_clicked(btn_toggle, Box::new(move || {
                if eng.is_running() {
                    eng.stop_async();
                } else if !eng.is_stopping() {
                    eng.start_async();
                }
            }));
        }
        {
            let eng = Arc::clone(&engine);
            connect_clicked(btn_gc16, Box::new(move || {
                eng.live_cfg.trigger_gc16();
                eng.log("✓ 已发送全屏清残影");
            }));
        }
        {
            let eng = Arc::clone(&engine);
            connect_clicked(btn_mode, Box::new(move || {
                let prof = RefreshProfile::from_u8(eng.live_cfg.profile.load(Ordering::Relaxed));
                let lite = eng.live_cfg.ultra_lite_y1.load(Ordering::Relaxed);
                match (prof, lite) {
                    (RefreshProfile::Adaptive, false) => {
                        eng.live_cfg.set_profile(RefreshProfile::Adaptive);
                        eng.live_cfg.set_ultra_lite_y1(true);
                        eng.log("✓ 已切换：极速省流模式（Y1 黑白快翻）");
                    }
                    (RefreshProfile::Adaptive, true) => {
                        eng.live_cfg.set_ultra_lite_y1(false);
                        eng.live_cfg.set_profile(RefreshProfile::Fast);
                        eng.log("✓ 已切换：极速翻页模式（Fast）");
                    }
                    (RefreshProfile::Fast, _) => {
                        eng.live_cfg.set_ultra_lite_y1(false);
                        eng.live_cfg.set_profile(RefreshProfile::Crisp);
                        eng.log("✓ 已切换：精致图文模式（Crisp 16灰）");
                    }
                    _ => {
                        eng.live_cfg.set_ultra_lite_y1(false);
                        eng.live_cfg.set_profile(RefreshProfile::Adaptive);
                        eng.log("✓ 已切换：智能清晰模式（DU4 清晰文字）");
                    }
                }
            }));
        }
        {
            let eng = Arc::clone(&engine);
            connect_clicked(btn_night, Box::new(move || {
                let cur = TonePreset::from_u8(eng.live_cfg.tone_preset.load(Ordering::Relaxed));
                let next = match cur {
                    TonePreset::Reading => TonePreset::DarkInvert,
                    TonePreset::DarkInvert => TonePreset::Standard,
                    TonePreset::Standard => TonePreset::Reading,
                };
                eng.apply_tone_preset(next);
            }));
        }
        {
            let eng = Arc::clone(&engine);
            connect_clicked(btn_fanqie, Box::new(move || {
                eng.run_action_async("launch_fanqie".to_string());
            }));
        }
        {
            let eng = Arc::clone(&engine);
            connect_clicked(btn_eject, Box::new(move || {
                eng.eject_kindle_async();
            }));
        }
        {
            let eng = Arc::clone(&engine);
            let ent = text_entry as usize;
            connect_clicked(btn_send, Box::new(move || {
                let txt = get_entry_text(ent as Ptr).trim().to_string();
                if !txt.is_empty() {
                    eng.inject_chinese_async(txt);
                    clear_entry(ent as Ptr);
                }
            }));
        }
        {
            let eng = Arc::clone(&engine);
            let ent = text_entry as usize;
            connect_activate(text_entry, Box::new(move || {
                let txt = get_entry_text(ent as Ptr).trim().to_string();
                if !txt.is_empty() {
                    eng.inject_chinese_async(txt);
                    clear_entry(ent as Ptr);
                }
            }));
        }

        // Background poller (status + Kindle USB hot-plug)
        let latest_snap = Arc::new(Mutex::new(PanelSnapshot::default()));
        let cached_lan_ip = Arc::new(Mutex::new(
            crate::kindle_usb::detect_primary_lan_ipv4().unwrap_or(engine.cfg.advertise_ip),
        ));
        {
            let eng = Arc::clone(&engine);
            let sn = Arc::clone(&latest_snap);
            let ip_slot = Arc::clone(&cached_lan_ip);
            let sb = Arc::clone(&stop_bg);
            std::thread::spawn(move || {
                let mut tick: u32 = 0;
                while !sb.load(Ordering::Relaxed) {
                    eng.poll_kindle_usb(false);
                    let cur = eng.collect_snapshot(false);
                    if let Ok(mut g) = sn.lock() {
                        *g = cur;
                    }
                    if tick.is_multiple_of(15) {
                        if let Some(ip) = crate::kindle_usb::detect_primary_lan_ipv4() {
                            if let Ok(mut g) = ip_slot.lock() {
                                *g = ip;
                            }
                        }
                    }
                    tick = tick.wrapping_add(1);
                    // Kindle USB detection and LAN candidate enumeration are
                    // cached. This lowers idle CPU and subprocess churn.
                    std::thread::sleep(Duration::from_millis(2500));
                }
            });
        }

        let ui_ptr = Box::into_raw(Box::new(UiHandles {
            engine: Arc::clone(&engine),
            latest_snap,
            cached_lan_ip,
            stop_bg: Arc::clone(&stop_bg),
            lbl_status,
            lbl_kindle,
            lbl_addr,
            lbl_hint,
            btn_toggle,
            btn_gc16,
            btn_mode,
            btn_night,
            btn_fanqie,
            btn_eject,
            last_btn_state: 0,
            was_usb_mounted: false,
        }));
        // G_PRIORITY_DEFAULT = 0; detach timer cleanly on window destroy to eliminate UAF & UiHandles leak (fixes A-04)
        let timer_id = g_timeout_add_full(0, 650, on_ui_tick, ui_ptr as *mut c_void, drop_ui_handles);
        let sb_destroy = Arc::clone(&stop_bg);
        connect_destroy(
            win,
            Box::new(move || {
                sb_destroy.store(true, Ordering::Relaxed);
                unsafe {
                    if timer_id != 0 {
                        g_source_remove(timer_id);
                    }
                }
            }),
        );

        // Auto-start server immediately on launch
        engine.start_async();
        gtk_window_present(win);
    }

    pub fn run(engine: Arc<ServerEngine>) {
        unsafe {
            let app_id = cstr("com.inkcast.server.studio");
            let app = gtk_application_new(app_id.as_ptr(), 0);
            let stop_bg = Arc::new(AtomicBool::new(false));
            let act_box = Box::into_raw(Box::new(ActivateData {
                engine: Arc::clone(&engine),
                stop_bg: Arc::clone(&stop_bg),
                activated: AtomicBool::new(false),
                main_win: AtomicUsize::new(0),
            }));
            let sig = cstr("activate");
            g_signal_connect_data(
                app,
                sig.as_ptr(),
                on_activate as *const c_void,
                act_box as Ptr,
                std::ptr::null(),
                0,
            );
            let status = g_application_run(app, 0, std::ptr::null_mut());
            stop_bg.store(true, Ordering::Relaxed);
            engine.stop();
            g_object_unref(app);
            drop(Box::from_raw(act_box));
            std::process::exit(status);
        }
    }
}
