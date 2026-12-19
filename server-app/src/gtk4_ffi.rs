#![allow(dead_code)]

use std::ffi::{c_char, c_double, c_float, c_int, c_uint, c_ulong, c_void, CStr, CString};

pub type Ptr = *mut c_void;

pub const ORIENT_H: c_int = 0;
pub const ORIENT_V: c_int = 1;
pub const POLICY_AUTO: c_int = 1;
pub const POLICY_NEVER: c_int = 2;
pub const ALIGN_CENTER: c_int = 3;
pub const WRAP_WORD_CHAR: c_int = 3;
pub const ELLIPSIZE_END: c_int = 3;
pub const CONTENT_FIT_FILL: c_int = 0;
pub const GDK_MEMORY_R8G8B8A8: c_int = 5;
pub const CSS_PRIO_APP: c_uint = 600;

extern "C" {
    // GLib / GObject / GIO
    pub fn g_application_run(app: Ptr, argc: c_int, argv: *mut *mut c_char) -> c_int;
    pub fn g_object_unref(obj: Ptr);
    pub fn g_signal_connect_data(
        instance: Ptr,
        detailed_signal: *const c_char,
        c_handler: *const c_void,
        data: Ptr,
        destroy_data: *const c_void,
        connect_flags: c_int,
    ) -> c_ulong;
    pub fn g_timeout_add_full(
        priority: c_int,
        interval_ms: c_uint,
        func: extern "C" fn(Ptr) -> c_int,
        data: Ptr,
        notify: extern "C" fn(Ptr),
    ) -> c_uint;
    pub fn g_source_remove(tag: c_uint) -> c_int;
    pub fn g_bytes_new(data: *const u8, size: usize) -> Ptr;
    pub fn g_bytes_unref(bytes: Ptr);

    // GTK4 Application / Window / HeaderBar / CSS
    pub fn gtk_application_new(app_id: *const c_char, flags: c_int) -> Ptr;
    pub fn gtk_application_window_new(app: Ptr) -> Ptr;
    pub fn gtk_window_set_title(win: Ptr, title: *const c_char);
    pub fn gtk_window_set_default_size(win: Ptr, width: c_int, height: c_int);
    pub fn gtk_window_set_titlebar(win: Ptr, titlebar: Ptr);
    pub fn gtk_window_set_child(win: Ptr, child: Ptr);
    pub fn gtk_window_present(win: Ptr);

    pub fn gtk_header_bar_new() -> Ptr;
    pub fn gtk_header_bar_set_show_title_buttons(hb: Ptr, setting: c_int);
    pub fn gtk_header_bar_set_title_widget(hb: Ptr, widget: Ptr);
    pub fn gtk_header_bar_pack_start(hb: Ptr, child: Ptr);
    pub fn gtk_header_bar_pack_end(hb: Ptr, child: Ptr);

    pub fn gdk_display_get_default() -> Ptr;
    pub fn gtk_css_provider_new() -> Ptr;
    pub fn gtk_css_provider_load_from_data(provider: Ptr, data: *const c_char, length: isize);
    pub fn gtk_style_context_add_provider_for_display(display: Ptr, provider: Ptr, priority: c_uint);

    // Widgets & Layout
    pub fn gtk_widget_add_css_class(w: Ptr, cls: *const c_char);
    pub fn gtk_widget_remove_css_class(w: Ptr, cls: *const c_char);
    pub fn gtk_widget_set_hexpand(w: Ptr, expand: c_int);
    pub fn gtk_widget_set_vexpand(w: Ptr, expand: c_int);
    pub fn gtk_widget_set_valign(w: Ptr, align: c_int);
    pub fn gtk_widget_set_sensitive(w: Ptr, sensitive: c_int);
    pub fn gtk_widget_set_size_request(w: Ptr, width: c_int, height: c_int);
    pub fn gtk_widget_set_margin_top(w: Ptr, margin: c_int);
    pub fn gtk_widget_set_margin_bottom(w: Ptr, margin: c_int);
    pub fn gtk_widget_set_margin_start(w: Ptr, margin: c_int);
    pub fn gtk_widget_set_margin_end(w: Ptr, margin: c_int);
    pub fn gtk_widget_get_first_child(w: Ptr) -> Ptr;
    pub fn gtk_widget_get_next_sibling(w: Ptr) -> Ptr;

    pub fn gtk_box_new(orientation: c_int, spacing: c_int) -> Ptr;
    pub fn gtk_box_append(box_w: Ptr, child: Ptr);
    pub fn gtk_box_remove(box_w: Ptr, child: Ptr);
    pub fn gtk_box_set_homogeneous(box_w: Ptr, homogeneous: c_int);

    pub fn gtk_scrolled_window_new() -> Ptr;
    pub fn gtk_scrolled_window_set_policy(sw: Ptr, h: c_int, v: c_int);
    pub fn gtk_scrolled_window_set_child(sw: Ptr, child: Ptr);
    pub fn gtk_scrolled_window_set_min_content_height(sw: Ptr, h: c_int);

    pub fn gtk_label_new(text: *const c_char) -> Ptr;
    pub fn gtk_label_set_text(lbl: Ptr, text: *const c_char);
    pub fn gtk_label_set_xalign(lbl: Ptr, xalign: c_float);
    pub fn gtk_label_set_ellipsize(lbl: Ptr, mode: c_int);
    pub fn gtk_label_set_width_chars(lbl: Ptr, n: c_int);

    pub fn gtk_button_new_with_label(label: *const c_char) -> Ptr;
    pub fn gtk_button_set_label(btn: Ptr, label: *const c_char);

    pub fn gtk_check_button_new_with_label(label: *const c_char) -> Ptr;
    pub fn gtk_check_button_set_active(cb: Ptr, active: c_int);
    pub fn gtk_check_button_get_active(cb: Ptr) -> c_int;

    pub fn gtk_entry_new() -> Ptr;
    pub fn gtk_entry_set_placeholder_text(entry: Ptr, text: *const c_char);
    pub fn gtk_editable_get_text(editable: Ptr) -> *const c_char;
    pub fn gtk_editable_set_text(editable: Ptr, text: *const c_char);

    pub fn gtk_progress_bar_new() -> Ptr;
    pub fn gtk_progress_bar_set_fraction(pb: Ptr, frac: c_double);

    pub fn gtk_picture_new() -> Ptr;
    pub fn gtk_picture_set_paintable(pic: Ptr, paintable: Ptr);
    pub fn gtk_picture_set_content_fit(pic: Ptr, fit: c_int);
    pub fn gdk_memory_texture_new(
        width: c_int,
        height: c_int,
        format: c_int,
        bytes: Ptr,
        stride: usize,
    ) -> Ptr;

    pub fn gtk_text_view_new() -> Ptr;
    pub fn gtk_text_view_set_editable(tv: Ptr, editable: c_int);
    pub fn gtk_text_view_set_cursor_visible(tv: Ptr, visible: c_int);
    pub fn gtk_text_view_set_wrap_mode(tv: Ptr, wrap: c_int);
    pub fn gtk_text_view_set_left_margin(tv: Ptr, m: c_int);
    pub fn gtk_text_view_set_right_margin(tv: Ptr, m: c_int);
    pub fn gtk_text_view_set_top_margin(tv: Ptr, m: c_int);
    pub fn gtk_text_view_set_bottom_margin(tv: Ptr, m: c_int);
    pub fn gtk_text_view_get_buffer(tv: Ptr) -> Ptr;
    pub fn gtk_text_buffer_set_text(buf: Ptr, text: *const c_char, len: c_int);
}

#[inline]
pub fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap()
}

pub unsafe fn add_css(w: Ptr, cls: &str) {
    let c = cstr(cls);
    gtk_widget_add_css_class(w, c.as_ptr());
}

pub unsafe fn remove_css(w: Ptr, cls: &str) {
    let c = cstr(cls);
    gtk_widget_remove_css_class(w, c.as_ptr());
}

pub unsafe fn set_label(lbl: Ptr, text: &str) {
    let c = cstr(text);
    gtk_label_set_text(lbl, c.as_ptr());
}

pub unsafe fn make_label(text: &str, cls: &str, xalign: f32) -> Ptr {
    let c = cstr(text);
    let w = gtk_label_new(c.as_ptr());
    gtk_label_set_xalign(w, xalign);
    if !cls.is_empty() {
        add_css(w, cls);
    }
    w
}

pub unsafe fn make_button(text: &str, cls: &str) -> Ptr {
    let c = cstr(text);
    let b = gtk_button_new_with_label(c.as_ptr());
    if !cls.is_empty() {
        add_css(b, cls);
    }
    b
}

pub unsafe fn set_pill_variant(w: Ptr, variant: &str) {
    remove_css(w, "pill-ok");
    remove_css(w, "pill-warn");
    remove_css(w, "pill-bad");
    match variant {
        "ok" => add_css(w, "pill-ok"),
        "warn" => add_css(w, "pill-warn"),
        "bad" => add_css(w, "pill-bad"),
        _ => {}
    }
}

pub unsafe fn connect_clicked(btn: Ptr, f: Box<dyn Fn()>) {
    extern "C" fn tramp(_btn: Ptr, data: Ptr) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let cb = &*(data as *const Box<dyn Fn()>);
            cb();
        }));
    }
    extern "C" fn destroy_cb(data: Ptr, _closure: Ptr) {
        unsafe { drop(Box::from_raw(data as *mut Box<dyn Fn()>)); }
    }
    let raw = Box::into_raw(Box::new(f)) as Ptr;
    let sig = cstr("clicked");
    g_signal_connect_data(btn, sig.as_ptr(), tramp as *const c_void, raw, destroy_cb as *const c_void, 0);
}

pub unsafe fn connect_toggled(cb: Ptr, f: Box<dyn Fn(bool)>) {
    extern "C" fn tramp(widget: Ptr, data: Ptr) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let active = gtk_check_button_get_active(widget) != 0;
            let handler = &*(data as *const Box<dyn Fn(bool)>);
            handler(active);
        }));
    }
    extern "C" fn destroy_cb(data: Ptr, _closure: Ptr) {
        unsafe { drop(Box::from_raw(data as *mut Box<dyn Fn(bool)>)); }
    }
    let raw = Box::into_raw(Box::new(f)) as Ptr;
    let sig = cstr("toggled");
    g_signal_connect_data(cb, sig.as_ptr(), tramp as *const c_void, raw, destroy_cb as *const c_void, 0);
}

pub unsafe fn connect_activate(entry: Ptr, f: Box<dyn Fn()>) {
    extern "C" fn tramp(_entry: Ptr, data: Ptr) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let cb = &*(data as *const Box<dyn Fn()>);
            cb();
        }));
    }
    extern "C" fn destroy_cb(data: Ptr, _closure: Ptr) {
        unsafe { drop(Box::from_raw(data as *mut Box<dyn Fn()>)); }
    }
    let raw = Box::into_raw(Box::new(f)) as Ptr;
    let sig = cstr("activate");
    g_signal_connect_data(entry, sig.as_ptr(), tramp as *const c_void, raw, destroy_cb as *const c_void, 0);
}

pub unsafe fn connect_destroy(widget: Ptr, f: Box<dyn Fn()>) {
    extern "C" fn tramp(_w: Ptr, data: Ptr) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let cb = &*(data as *const Box<dyn Fn()>);
            cb();
        }));
    }
    extern "C" fn destroy_cb(data: Ptr, _closure: Ptr) {
        unsafe { drop(Box::from_raw(data as *mut Box<dyn Fn()>)); }
    }
    let raw = Box::into_raw(Box::new(f)) as Ptr;
    let sig = cstr("destroy");
    g_signal_connect_data(widget, sig.as_ptr(), tramp as *const c_void, raw, destroy_cb as *const c_void, 0);
}

pub unsafe fn get_entry_text(entry: Ptr) -> String {
    let p = gtk_editable_get_text(entry);
    if p.is_null() {
        return String::new();
    }
    CStr::from_ptr(p).to_string_lossy().into_owned()
}

pub unsafe fn clear_entry(entry: Ptr) {
    let empty = cstr("");
    gtk_editable_set_text(entry, empty.as_ptr());
}
