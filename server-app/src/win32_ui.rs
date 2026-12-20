//! Native zero-crate Windows Win32 GUI for InkCast Server Studio (`dist/inkcast-server-windows.exe`).
//! Uses standard Windows `user32.dll` / `gdi32.dll` / `kernel32.dll` with Microsoft YaHei UI and
//! presents the exact same simplified 6-button plain-language interface as the Linux desktop app.

use crate::deploy_core::state::DeploymentState;
use crate::engine::ServerEngine;
use crate::kindle_usb::detect_primary_lan_ipv4;
use crate::ui_model::{
    compute_primary_view, cycle_refresh_mode, cycle_tone_preset, refresh_mode_label,
    tone_preset_label, UiPrimaryInput,
};
use inkcast_server::panel::PanelSnapshot;
use std::ffi::c_void;
use std::net::Ipv4Addr;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[allow(clippy::upper_case_acronyms)]
type HWND = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HINSTANCE = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HICON = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HCURSOR = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HBRUSH = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HFONT = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HMENU = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type HDC = *mut c_void;
#[allow(clippy::upper_case_acronyms)]
type WPARAM = usize;
#[allow(clippy::upper_case_acronyms)]
type LPARAM = isize;
#[allow(clippy::upper_case_acronyms)]
type LRESULT = isize;

#[allow(clippy::upper_case_acronyms)]
#[repr(C)]
struct WNDCLASSW {
    style: u32,
    lpfn_wnd_proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: HINSTANCE,
    h_icon: HICON,
    h_cursor: HCURSOR,
    hbr_background: HBRUSH,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[allow(clippy::upper_case_acronyms)]
#[repr(C)]
struct RECT {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[allow(clippy::upper_case_acronyms)]
#[repr(C)]
struct POINT {
    x: i32,
    y: i32,
}

#[allow(clippy::upper_case_acronyms)]
#[repr(C)]
struct MSG {
    hwnd: HWND,
    message: u32,
    w_param: WPARAM,
    l_param: LPARAM,
    time: u32,
    pt: POINT,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> HINSTANCE;
    fn CreateMutexW(
        lp_mutex_attributes: *mut c_void,
        b_initial_owner: i32,
        lp_name: *const u16,
    ) -> *mut c_void;
    fn GetLastError() -> u32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(lp_wnd_class: *const WNDCLASSW) -> u16;
    fn UnregisterClassW(lp_class_name: *const u16, h_instance: HINSTANCE) -> i32;
    fn AdjustWindowRect(lp_rect: *mut RECT, dw_style: u32, b_menu: i32) -> i32;
    fn CreateWindowExW(
        dw_ex_style: u32,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
        dw_style: u32,
        x: i32,
        y: i32,
        n_width: i32,
        n_height: i32,
        h_wnd_parent: HWND,
        h_menu: HMENU,
        h_instance: HINSTANCE,
        lp_param: *mut c_void,
    ) -> HWND;
    fn ShowWindow(h_wnd: HWND, n_cmd_show: i32) -> i32;
    fn UpdateWindow(h_wnd: HWND) -> i32;
    fn GetMessageW(lp_msg: *mut MSG, h_wnd: HWND, w_msg_filter_min: u32, w_msg_filter_max: u32) -> i32;
    fn TranslateMessage(lp_msg: *const MSG) -> i32;
    fn DispatchMessageW(lp_msg: *const MSG) -> LRESULT;
    fn DefWindowProcW(h_wnd: HWND, msg: u32, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
    fn DestroyWindow(h_wnd: HWND) -> i32;
    fn PostQuitMessage(n_exit_code: i32);
    fn SendMessageW(h_wnd: HWND, msg: u32, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
    fn SetWindowTextW(h_wnd: HWND, lp_string: *const u16) -> i32;
    fn GetWindowTextLengthW(h_wnd: HWND) -> i32;
    fn GetWindowTextW(h_wnd: HWND, lp_string: *mut u16, n_max_count: i32) -> i32;
    fn EnableWindow(h_wnd: HWND, b_enable: i32) -> i32;
    fn SetTimer(h_wnd: HWND, n_id_event: usize, u_elapse: u32, lp_timer_func: *const c_void) -> usize;
    fn KillTimer(h_wnd: HWND, u_id_event: usize) -> i32;
    fn LoadCursorW(h_instance: HINSTANCE, lp_cursor_name: *const u16) -> HCURSOR;
    fn MessageBoxW(h_wnd: HWND, lp_text: *const u16, lp_caption: *const u16, u_type: u32) -> i32;
    fn FindWindowW(lp_class_name: *const u16, lp_window_name: *const u16) -> HWND;
    fn SetForegroundWindow(h_wnd: HWND) -> i32;
    fn SetProcessDPIAware() -> i32;
    fn GetDC(h_wnd: HWND) -> HDC;
    fn ReleaseDC(h_wnd: HWND, h_dc: HDC) -> i32;
}

const ERROR_ALREADY_EXISTS: u32 = 183;
const SW_RESTORE: i32 = 9;

const MB_YESNOCANCEL: u32 = 0x0000_0003;
const MB_OK: u32 = 0x0000_0000;
const MB_ICONINFORMATION: u32 = 0x0000_0040;
const IDYES: i32 = 6;
const IDNO: i32 = 7;

#[link(name = "gdi32")]
extern "system" {
    fn CreateFontW(
        c_height: i32,
        c_width: i32,
        c_escapement: i32,
        c_orientation: i32,
        c_weight: i32,
        b_italic: u32,
        b_underline: u32,
        b_strike_out: u32,
        i_char_set: u32,
        i_out_precision: u32,
        i_clip_precision: u32,
        i_quality: u32,
        i_pitch_and_family: u32,
        psz_face_name: *const u16,
    ) -> HFONT;
    fn CreateSolidBrush(color: u32) -> HBRUSH;
    fn DeleteObject(ho: *mut c_void) -> i32;
    fn SetTextColor(hdc: HDC, color: u32) -> u32;
    fn SetBkColor(hdc: HDC, color: u32) -> u32;
    fn GetDeviceCaps(hdc: HDC, index: i32) -> i32;
}

const LOGPIXELSX: i32 = 88;

const WS_OVERLAPPED: u32 = 0x0000_0000;
const WS_CAPTION: u32 = 0x00C0_0000;
const WS_SYSMENU: u32 = 0x0008_0000;
const WS_MINIMIZEBOX: u32 = 0x0002_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_CHILD: u32 = 0x4000_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const WS_BORDER: u32 = 0x0080_0000;
const ES_AUTOHSCROLL: u32 = 0x0080;
const BS_PUSHBUTTON: u32 = 0x0000;
const SS_LEFT: u32 = 0x0000;

const WM_DESTROY: u32 = 0x0002;
const WM_SETFONT: u32 = 0x0030;
const WM_KEYDOWN: u32 = 0x0100;
const WM_COMMAND: u32 = 0x0111;
const WM_TIMER: u32 = 0x0113;
const WM_CTLCOLORSTATIC: u32 = 0x0138;
const VK_RETURN: usize = 0x0D;
const CW_USEDEFAULT: i32 = -2147483648;
const SW_SHOW: i32 = 5;
const IDC_ARROW: usize = 32512;

const ID_BTN_TOGGLE: usize = 101;
const ID_BTN_GC16: usize = 102;
const ID_BTN_MODE: usize = 103;
const ID_BTN_NIGHT: usize = 104;
const ID_BTN_FANQIE: usize = 105;
const ID_BTN_EJECT: usize = 106;
const ID_BTN_SEND: usize = 107;
const ID_EDIT_TEXT: usize = 108;
const ID_BTN_UNINSTALL: usize = 109;
const TIMER_REFRESH: usize = 1;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[derive(Default)]
struct UiTextCache {
    status: String,
    toggle: String,
    kindle: String,
    addr: String,
    mode: String,
    night: String,
    fanqie: String,
    eject: String,
    hint: String,
}

struct WinApp {
    engine: Arc<ServerEngine>,
    latest_snap: Arc<Mutex<PanelSnapshot>>,
    cached_lan_ip: Arc<Mutex<Ipv4Addr>>,
    cached_needs_deploy: Arc<AtomicBool>,
    reboot_notified: AtomicBool,
    stop_bg: Arc<AtomicBool>,
    cache: Mutex<UiTextCache>,
    hwnd_main: usize,
    bg_brush: usize,
    lbl_status: usize,
    lbl_kindle: usize,
    lbl_addr: usize,
    lbl_hint: usize,
    btn_toggle: usize,
    btn_gc16: usize,
    btn_mode: usize,
    btn_night: usize,
    btn_fanqie: usize,
    btn_eject: usize,
    btn_uninstall: usize,
    edit_text: usize,
}

static WIN_APP: OnceLock<WinApp> = OnceLock::new();

unsafe fn set_text(hwnd_val: usize, text: &str) {
    let w = to_wide(text);
    SetWindowTextW(hwnd_val as HWND, w.as_ptr());
}

unsafe fn set_text_if_changed(hwnd_val: usize, cached: &mut String, text: &str) {
    if cached != text {
        cached.clear();
        cached.push_str(text);
        set_text(hwnd_val, text);
    }
}

unsafe fn get_text(hwnd_val: usize) -> String {
    let hwnd = hwnd_val as HWND;
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if got <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..got as usize])
}

unsafe fn refresh_ui() {
    let Some(app) = WIN_APP.get() else {
        return;
    };
    let snap = app
        .latest_snap
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let deployment = app.engine.deployment_status();
    let needs_reboot = deployment.state == DeploymentState::NeedsReboot;
    let needs_deploy = app.cached_needs_deploy.load(Ordering::Acquire);
    let usb = app.engine.kindle_usb_snapshot();
    let view = compute_primary_view(&UiPrimaryInput {
        deployment: &deployment,
        running: app.engine.is_running(),
        starting: app.engine.is_starting(),
        stopping: app.engine.is_stopping(),
        needs_deploy,
        fanqie_installed: app.engine.fanqie_installed.load(Ordering::Acquire),
        active_clients: snap.active_clients,
        usb_mounted: usb.mounted_path.is_some(),
        usb_net_ok: usb.net_ok,
        is_windows: true,
    });

    if needs_reboot && !app.reboot_notified.swap(true, Ordering::AcqRel) {
        let msg = to_wide("WSL2 基础组件已开启！\n\n请重启电脑，重新登录后「InkCast 番茄阅读助手」会自动弹出并完成最后一步部署。");
        let cap = to_wide("请重启电脑完成部署");
        MessageBoxW(app.hwnd_main as HWND, msg.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONINFORMATION);
    }

    let mut cache = app.cache.lock().unwrap_or_else(|e| e.into_inner());
    set_text_if_changed(app.lbl_status, &mut cache.status, &view.status_text);
    set_text_if_changed(app.btn_toggle, &mut cache.toggle, view.toggle_label);
    EnableWindow(app.btn_toggle as HWND, i32::from(view.toggle_enabled));
    EnableWindow(app.btn_gc16 as HWND, i32::from(view.gc16_enabled));
    EnableWindow(app.btn_fanqie as HWND, i32::from(view.fanqie_enabled));
    EnableWindow(app.btn_uninstall as HWND, i32::from(view.uninstall_enabled));
    set_text_if_changed(app.btn_fanqie, &mut cache.fanqie, view.fanqie_label);
    set_text_if_changed(app.lbl_kindle, &mut cache.kindle, &view.kindle_banner);

    let ip = app
        .cached_lan_ip
        .lock()
        .map(|g| *g)
        .unwrap_or(app.engine.cfg.advertise_ip);
    set_text_if_changed(app.lbl_addr, &mut cache.addr, &format!("本机局域网地址：{}", ip));

    set_text_if_changed(
        app.btn_mode,
        &mut cache.mode,
        refresh_mode_label(&app.engine.live_cfg),
    );
    set_text_if_changed(
        app.btn_night,
        &mut cache.night,
        tone_preset_label(&app.engine.live_cfg),
    );

    EnableWindow(app.btn_eject as HWND, i32::from(view.eject_enabled));
    set_text_if_changed(app.btn_eject, &mut cache.eject, view.eject_label);

    if let Some(last) = app.engine.logs_snapshot().last() {
        set_text_if_changed(app.lbl_hint, &mut cache.hint, last);
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            refresh_ui();
            0
        }
        WM_CTLCOLORSTATIC => {
            if let Some(app) = WIN_APP.get() {
                let hdc = wparam as HDC;
                SetTextColor(hdc, 0x00F4_F4F5);
                SetBkColor(hdc, 0x0014_1111);
                return app.bg_brush as LRESULT;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            let notify_code = (wparam >> 16) & 0xFFFF;
            // Ignore EDIT notifications (EN_CHANGE/EN_UPDATE/etc.); only handle BN_CLICKED (0)
            if notify_code != 0 {
                return 0;
            }
            if let Some(app) = WIN_APP.get() {
                match id {
                    ID_BTN_TOGGLE => {
                        if app.engine.is_running() {
                            app.engine.stop_async();
                        } else if !app.engine.is_stopping() && !app.engine.deployment_status().state.busy() {
                            if app.cached_needs_deploy.load(Ordering::Acquire) {
                                crate::win_deploy::run_one_click_deploy(Arc::clone(&app.engine), app.hwnd_main);
                            } else {
                                app.engine.start_async();
                            }
                        }
                    }
                    ID_BTN_GC16 => {
                        app.engine.live_cfg.trigger_gc16();
                        app.engine.log("✓ 已发送全屏清残影");
                    }
                    ID_BTN_MODE => {
                        cycle_refresh_mode(&app.engine);
                    }
                    ID_BTN_NIGHT => {
                        cycle_tone_preset(&app.engine);
                    }
                    ID_BTN_FANQIE => {
                        if !app.engine.fanqie_installed.load(Ordering::Acquire) {
                            crate::win_deploy::install_fanqie_auto_with_fallback_async(
                                Arc::clone(&app.engine),
                                app.hwnd_main,
                            );
                        } else {
                            app.engine.run_action_async("launch_fanqie".to_string());
                        }
                    }
                    ID_BTN_UNINSTALL => {
                        if !app.engine.deployment_status().state.busy()
                            && !app.engine.is_starting()
                            && !app.engine.is_stopping()
                        {
                            let prompt = to_wide(
                                "请选择卸载模式：\n\n• 点「是」：保留阅读数据卸载（保留番茄登录态与书架，仅停服务并还原配置）\n• 点「否」：完全卸载（将再次确认后永久删除 InkCast-Redroid 发行版与阅读数据）\n• 点「取消」：取消卸载",
                            );
                            let cap = to_wide("卸载 InkCast 环境");
                            let ans = MessageBoxW(
                                hwnd,
                                prompt.as_ptr(),
                                cap.as_ptr(),
                                MB_YESNOCANCEL | MB_ICONINFORMATION,
                            );
                            if ans == IDYES || ans == IDNO {
                                let purge = ans == IDNO;
                                match crate::win_deploy::uninstall::spawn_gui_uninstall(purge) {
                                    Ok(()) => {
                                        DestroyWindow(hwnd);
                                    }
                                    Err(e) => {
                                        app.engine.log(format!("✗ 启动卸载程序失败: {e}"));
                                    }
                                }
                            }
                        }
                    }
                    ID_BTN_EJECT => app.engine.eject_kindle_async(),
                    ID_BTN_SEND => {
                        let txt = get_text(app.edit_text).trim().to_string();
                        if !txt.is_empty() {
                            app.engine.inject_chinese_async(txt);
                            set_text(app.edit_text, "");
                        }
                    }
                    _ => {}
                }
                refresh_ui();
            }
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_REFRESH);
            if let Some(app) = WIN_APP.get() {
                app.stop_bg.store(true, Ordering::Relaxed);
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run(engine: Arc<ServerEngine>, resume_deploy: bool) {
    unsafe {
        let class_name = to_wide("InkCastServerStudioWin");
        // Single-instance guard: focus existing window instead of spawning duplicate server processes
        let mutex_name = to_wide("Local\\InkCastServerStudioGuiMutex");
        let h_mutex = CreateMutexW(ptr::null_mut(), 0, mutex_name.as_ptr());
        if !h_mutex.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
            let existing = FindWindowW(class_name.as_ptr(), ptr::null());
            if !existing.is_null() {
                ShowWindow(existing, SW_RESTORE);
                SetForegroundWindow(existing);
            }
            CloseHandle(h_mutex);
            return;
        }

        // Enable crisp HiDPI rendering on 125% / 150% / 200% Windows 10/11 displays (Windows Vista+ API)
        let _ = SetProcessDPIAware();
        let dpi = {
            let hdc = GetDC(ptr::null_mut());
            let d = if !hdc.is_null() {
                let v = GetDeviceCaps(hdc, LOGPIXELSX);
                ReleaseDC(ptr::null_mut(), hdc);
                v
            } else {
                96
            };
            d.clamp(96, 288)
        };
        let sc = |v: i32| -> i32 { (v * dpi + 48) / 96 };

        let hinst = GetModuleHandleW(ptr::null());
        let bg_brush = CreateSolidBrush(0x0014_1111); // Verdoid dark #111114
        let wc = WNDCLASSW {
            style: 0,
            lpfn_wnd_proc: wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: ptr::null_mut(),
            h_cursor: LoadCursorW(ptr::null_mut(), IDC_ARROW as *const u16),
            hbr_background: bg_brush,
            lpsz_menu_name: ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE;
        let mut wr = RECT {
            left: 0,
            top: 0,
            right: sc(504),
            bottom: sc(408),
        };
        AdjustWindowRect(&mut wr, style, 0);
        let title = to_wide("InkCast 番茄阅读助手 (Windows)");
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            wr.right - wr.left,
            wr.bottom - wr.top,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        if hwnd.is_null() {
            UnregisterClassW(class_name.as_ptr(), hinst);
            DeleteObject(bg_brush);
            if !h_mutex.is_null() {
                CloseHandle(h_mutex);
            }
            return;
        }

        let font_face = to_wide("Microsoft YaHei UI");
        let font_big = CreateFontW(-sc(20), 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, font_face.as_ptr());
        let font_ui = CreateFontW(-sc(15), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, font_face.as_ptr());

        let mk_static = |txt: &str, x: i32, y: i32, w: i32, h: i32, f: HFONT| -> usize {
            let cls = to_wide("STATIC");
            let t = to_wide(txt);
            let c = CreateWindowExW(
                0,
                cls.as_ptr(),
                t.as_ptr(),
                WS_CHILD | WS_VISIBLE | SS_LEFT,
                sc(x),
                sc(y),
                sc(w),
                sc(h),
                hwnd,
                ptr::null_mut(),
                hinst,
                ptr::null_mut(),
            );
            SendMessageW(c, WM_SETFONT, f as WPARAM, 1);
            c as usize
        };

        let mk_btn = |txt: &str, id: usize, x: i32, y: i32, w: i32, h: i32| -> usize {
            let cls = to_wide("BUTTON");
            let t = to_wide(txt);
            let c = CreateWindowExW(
                0,
                cls.as_ptr(),
                t.as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
                sc(x),
                sc(y),
                sc(w),
                sc(h),
                hwnd,
                id as HMENU,
                hinst,
                ptr::null_mut(),
            );
            SendMessageW(c, WM_SETFONT, font_ui as WPARAM, 1);
            c as usize
        };

        let lbl_status = mk_static("● 正在启动...", 22, 16, 460, 28, font_big);
        let lbl_kindle = mk_static("正在准备番茄小说环境，插上 Kindle 会自动同步配置...", 22, 48, 460, 22, font_ui);
        let lbl_addr = mk_static("本机局域网地址：检测中...", 22, 74, 460, 22, font_ui);

        let btn_toggle = mk_btn("启动服务", ID_BTN_TOGGLE, 22, 112, 224, 44);
        let btn_gc16 = mk_btn("全屏清残影", ID_BTN_GC16, 258, 112, 224, 44);
        let btn_mode = mk_btn("阅读模式：智能清晰", ID_BTN_MODE, 22, 168, 224, 44);
        let btn_night = mk_btn("画质色调：阅读高对比", ID_BTN_NIGHT, 258, 168, 224, 44);
        let btn_fanqie = mk_btn("回到番茄小说", ID_BTN_FANQIE, 22, 224, 224, 44);
        let btn_eject = mk_btn("未插入 Kindle USB", ID_BTN_EJECT, 258, 224, 224, 44);
        EnableWindow(btn_eject as HWND, 0);

        let edit_cls = to_wide("EDIT");
        let empty = to_wide("");
        let edit_hwnd = CreateWindowExW(
            0,
            edit_cls.as_ptr(),
            empty.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL,
            sc(22),
            sc(288),
            sc(364),
            sc(34),
            hwnd,
            ID_EDIT_TEXT as HMENU,
            hinst,
            ptr::null_mut(),
        );
        SendMessageW(edit_hwnd, WM_SETFONT, font_ui as WPARAM, 1);
        let _btn_send = mk_btn("发送", ID_BTN_SEND, 396, 286, 86, 38);

        let lbl_hint = mk_static("提示：上方输入框可输入中文直接发送到 Kindle 搜索框", 22, 338, 364, 48, font_ui);
        let btn_uninstall = mk_btn("卸载环境", ID_BTN_UNINSTALL, 396, 342, 86, 34);

        let latest_snap = Arc::new(Mutex::new(PanelSnapshot::default()));
        let cached_lan_ip = Arc::new(Mutex::new(
            detect_primary_lan_ipv4().unwrap_or(engine.cfg.advertise_ip),
        ));
        let cached_needs_deploy = Arc::new(AtomicBool::new(crate::win_deploy::needs_first_time_deploy()));
        let stop_bg = Arc::new(AtomicBool::new(false));
        let bg_handle = {
            let eng = Arc::clone(&engine);
            let sn = Arc::clone(&latest_snap);
            let ip_slot = Arc::clone(&cached_lan_ip);
            let dep_slot = Arc::clone(&cached_needs_deploy);
            let sb = Arc::clone(&stop_bg);
            std::thread::spawn(move || {
                let mut tick: u32 = 0;
                let mut was_deploying = false;
                while !sb.load(Ordering::Relaxed) {
                    eng.poll_kindle_usb(false);
                    let now_deploying = eng.deployment_status().state.busy();
                    if eng.is_running() {
                        dep_slot.store(false, Ordering::Release);
                    } else if !now_deploying && (was_deploying || (tick > 0 && tick.is_multiple_of(10))) {
                        dep_slot.store(crate::win_deploy::needs_first_time_deploy(), Ordering::Release);
                    }
                    was_deploying = now_deploying;
                    let cur = eng.collect_snapshot(false);
                    let active = cur.active_clients > 0 || now_deploying || eng.is_starting();
                    if let Ok(mut g) = sn.lock() {
                        *g = cur;
                    }
                    // Refresh cached LAN IP every ~25s (zero ipconfig.exe spam on Windows!)
                    if tick.is_multiple_of(10) {
                        if let Some(ip) = detect_primary_lan_ipv4() {
                            if let Ok(mut g) = ip_slot.lock() {
                                *g = ip;
                            }
                        }
                    }
                    tick = tick.wrapping_add(1);
                    // USB detection and LAN candidate enumeration are cached in
                    // the engine, so a slower cadence reduces idle CPU usage.
                    let sleep_ms = if active { 2500 } else { 5000 };
                    for _ in 0..(sleep_ms / 250) {
                        if sb.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(250));
                    }
                }
            })
        };

        let _ = WIN_APP.set(WinApp {
            engine: Arc::clone(&engine),
            latest_snap,
            cached_lan_ip,
            cached_needs_deploy: Arc::clone(&cached_needs_deploy),
            reboot_notified: AtomicBool::new(false),
            stop_bg: Arc::clone(&stop_bg),
            cache: Mutex::new(UiTextCache::default()),
            hwnd_main: hwnd as usize,
            bg_brush: bg_brush as usize,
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
            btn_uninstall,
            edit_text: edit_hwnd as usize,
        });

        if resume_deploy || crate::win_deploy::pending_here() {
            crate::win_deploy::run_one_click_deploy(Arc::clone(&engine), hwnd as usize);
        } else if !cached_needs_deploy.load(Ordering::Acquire) {
            engine.start_async();
        } else {
            engine.log("检测到未初始化环境，点击「一键部署并启动」即可全自动配置并启动");
        }
        SetTimer(hwnd, TIMER_REFRESH, 1000, ptr::null());
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        refresh_ui();

        let mut msg = MSG {
            hwnd: ptr::null_mut(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        };
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_KEYDOWN && msg.w_param == VK_RETURN && msg.hwnd == edit_hwnd {
                SendMessageW(hwnd, WM_COMMAND, ID_BTN_SEND, 0);
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Clean shutdown: wait for background USB/status thread BEFORE exiting so Kindle FAT32 writes finish cleanly!
        stop_bg.store(true, Ordering::Relaxed);
        let _ = bg_handle.join();
        engine.stop();
        UnregisterClassW(class_name.as_ptr(), hinst);
        DeleteObject(font_big);
        DeleteObject(font_ui);
        DeleteObject(bg_brush);
        if !h_mutex.is_null() {
            CloseHandle(h_mutex);
        }
    }
}
