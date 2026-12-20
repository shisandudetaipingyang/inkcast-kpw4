use crate::proto::{AckStatus, PixelFmt, Waveform};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshProfile {
    Adaptive = 0,
    Fast = 1,
    Crisp = 2,
}

impl RefreshProfile {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Fast,
            2 => Self::Crisp,
            _ => Self::Adaptive,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct EmaStats {
    pub du_us: u32,
    pub du4_us: u32,
    pub gc16_us: u32,
}

impl Default for EmaStats {
    fn default() -> Self {
        Self {
            du_us: 177_000,
            du4_us: 272_000,
            gc16_us: 380_000,
        }
    }
}

#[inline]
fn bboxes_overlap(a: (u16, u16, u16, u16), b: (u16, u16, u16, u16)) -> bool {
    let ax1 = a.0.saturating_add(a.2);
    let ay1 = a.1.saturating_add(a.3);
    let bx1 = b.0.saturating_add(b.2);
    let by1 = b.1.saturating_add(b.3);
    a.0 < bx1 && b.0 < ax1 && a.1 < by1 && b.1 < ay1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreditState {
    Ready,
    Busy,
    RetryOnce,
    SendPing,
    Stalled,
}

/// Intent-driven EPDC credit scheduler with zero-queue coalescing, fling-aware scroll-stop settle,
/// periodic GC16 ghosting clear every N full page turns, adaptive tap page-turn coalescing,
/// reading-time Chrome Focus Shield, TCP anti-backpressure credit guard, and Ultra-Lite Y1 prose mode.
pub struct EpdcScheduler {
    pub profile: RefreshProfile,
    pub anti_flicker: bool,
    pub ultra_lite_y1: bool,
    pub on_prose_page: bool,
    pub in_flight: bool,
    pub in_flight_frame_id: Option<u32>,
    pub in_flight_since: Option<Instant>,
    pub unacked_timeouts: u32,
    ping_sent_for_stall: bool,
    pub touch_down: bool,
    pub scrolling: bool,
    pub last_touch_at: Option<Instant>,
    pub settle_due: Option<Instant>,
    settle_deadline: Option<Instant>,
    scroll_a2_frames: u32,
    pub pages_since_flash: u32,
    pub cover_turns_since_flash: u32,
    pub flash_every_pages: u32,
    pub next_frame_id: u32,
    pub ema: EmaStats,
    pub coalesced_frames: u64,
    pub tap_coalesced_frames: u64,
    pub throttled_frames: u64,
    pub ack_ok_count: u64,
    pub ack_err_count: u64,
    tap_origin: Option<Instant>,
    tap_window_until: Option<Instant>,
    tap_hold_until: Option<Instant>,
    tap_frames_seen: u32,
    tap_anim_mode: bool,
    tap_single_streak: u8,
    touch_down_at: Option<Instant>,
    touch_down_pos: Option<(u16, u16)>,
    press_ripple_held: bool,
    button_scroll_hold_until: Option<Instant>,
    button_scroll_settled: bool,
    pub scroll_nav_visible: bool,
    scroll_nav_sticky: bool,
    last_small_bbox: Option<(u16, u16, u16, u16)>,
    last_small_sent_at: Option<Instant>,
    small_repeat_streak: u32,
}

impl EpdcScheduler {
    pub fn new(profile: RefreshProfile) -> Self {
        Self {
            profile,
            anti_flicker: true,
            ultra_lite_y1: false,
            on_prose_page: false,
            in_flight: false,
            in_flight_frame_id: None,
            in_flight_since: None,
            unacked_timeouts: 0,
            ping_sent_for_stall: false,
            touch_down: false,
            scrolling: false,
            last_touch_at: None,
            settle_due: None,
            settle_deadline: None,
            scroll_a2_frames: 0,
            pages_since_flash: 0,
            cover_turns_since_flash: 0,
            flash_every_pages: 12,
            next_frame_id: 1,
            ema: EmaStats::default(),
            coalesced_frames: 0,
            tap_coalesced_frames: 0,
            throttled_frames: 0,
            ack_ok_count: 0,
            ack_err_count: 0,
            tap_origin: None,
            tap_window_until: None,
            tap_hold_until: None,
            tap_frames_seen: 0,
            tap_anim_mode: false,
            tap_single_streak: 0,
            touch_down_at: None,
            touch_down_pos: None,
            press_ripple_held: false,
            button_scroll_hold_until: None,
            button_scroll_settled: false,
            scroll_nav_visible: false,
            scroll_nav_sticky: false,
            last_small_bbox: None,
            last_small_sent_at: None,
            small_repeat_streak: 0,
        }
    }

    pub fn on_touch(&mut self, action: u8, now: Instant) {
        self.on_touch_pos(action, 536, 724, now);
    }

    pub fn on_touch_pos(&mut self, action: u8, x: u16, y: u16, now: Instant) {
        self.last_touch_at = Some(now);
        self.small_repeat_streak = 0;
        self.last_small_bbox = None;
        self.button_scroll_hold_until = None;
        match action {
            0 => {
                // DOWN
                self.touch_down = true;
                self.touch_down_at = Some(now);
                self.touch_down_pos = Some((x, y));
                self.press_ripple_held = false;
                self.scrolling = false;
                self.settle_due = None;
                self.settle_deadline = None;
                self.tap_origin = None;
                self.tap_window_until = None;
                self.tap_hold_until = None;
                self.tap_frames_seen = 0;
            }
            1 => {
                // MOVE -> live finger drag scrolling active (0ms DU, no tap coalesce)
                self.touch_down = true;
                self.press_ripple_held = false;
                self.scrolling = true;
                if let Some((sx, sy)) = self.touch_down_pos {
                    let dx = x.abs_diff(sx);
                    let dy = y.abs_diff(sy);
                    if dy >= 72 && dy > dx {
                        // Explicit vertical drag -> show ▲/▼ scroll buttons even on text-only lists
                        self.scroll_nav_sticky = true;
                    }
                }
                self.settle_due = None;
                self.settle_deadline = None;
                self.tap_origin = None;
                self.tap_window_until = None;
                self.tap_hold_until = None;
                self.tap_frames_seen = 0;
            }
            2 | 3 => {
                // UP / CANCEL
                let was_ripple_held = self.press_ripple_held;
                self.press_ripple_held = false;
                self.touch_down_at = None;
                self.touch_down_pos = None;
                if self.scrolling {
                    // Scroll release -> arm fling-aware settle (300ms after last motion, capped at 1.1s)
                    // so Android Bookstore inertia finishes BEFORE we run the crisp ghost-clearing pass!
                    self.settle_due = Some(now + Duration::from_millis(300));
                    self.settle_deadline = Some(now + Duration::from_millis(1100));
                    self.tap_origin = None;
                    self.tap_window_until = None;
                    self.tap_hold_until = None;
                    self.tap_frames_seen = 0;
                } else {
                    // Clean horizontal tap on prose reading page -> exit sticky vertical-scroll nav
                    if self.on_prose_page && !(360..=712).contains(&x) {
                        self.scroll_nav_sticky = false;
                    }
                    // Clean tap release -> arm adaptive 240ms burst coalescing window.
                    // If a transient press ripple was held during DOWN, give Android 45ms to deliver
                    // the real post-click frame so the ripple never flashes separately on E-Ink!
                    self.tap_origin = Some(now);
                    self.tap_window_until = Some(now + Duration::from_millis(240));
                    self.tap_hold_until = if was_ripple_held {
                        Some(now + Duration::from_millis(45))
                    } else {
                        None
                    };
                    self.tap_frames_seen = 0;
                }
                self.touch_down = false;
                self.scrolling = false;
            }
            _ => {}
        }
    }

    pub fn on_user_key(&mut self, now: Instant) {
        self.last_touch_at = Some(now);
        self.small_repeat_streak = 0;
        self.last_small_bbox = None;
        self.press_ripple_held = false;
        self.button_scroll_hold_until = None;
        self.tap_origin = None;
        self.tap_window_until = None;
        self.tap_hold_until = None;
        self.tap_frames_seen = 0;
    }

    /// Invoked when the user taps the floating ▲/▼ page-scroll button on Kindle.
    /// Holds intermediate frames from the ~255ms true zero-fling Android swipe (120ms drag + 125ms
    /// stationary VelocityTracker reset + 10ms release) so E-Ink paints ONE single crisp GC16/GL16 frame!
    pub fn on_button_scroll(&mut self, now: Instant) {
        self.on_user_key(now);
        self.scroll_nav_sticky = true;
        self.settle_due = None;
        self.settle_deadline = None;
        self.button_scroll_settled = false;
        self.button_scroll_hold_until = Some(now + Duration::from_millis(295));
    }

    /// Decide whether the current page benefits from floating ▲/▼ vertical page-scroll buttons:
    /// - Non-prose pages (Bookstore, Bookshelf, Search, Rankings, Book Detail, Comments): SHOW.
    /// - Prose reading pages: HIDE (unless user explicitly scrolled vertically on a text-only list).
    /// - Blank white loading flashes (>= 1480 pure-white tiles): preserve previous state (zero flicker).
    pub fn update_scroll_nav(&mut self, is_prose_page: bool, pure_white_tiles: u16) -> bool {
        if pure_white_tiles >= 1480 {
            return self.scroll_nav_visible;
        }
        if !is_prose_page {
            self.scroll_nav_visible = true;
        } else {
            self.scroll_nav_visible = self.scroll_nav_sticky;
        }
        self.scroll_nav_visible
    }

    /// Adaptive Tap Page-Turn Coalescing + Press-Ripple Suppression + Button-Scroll Settle:
    /// - During a synthetic ▲/▼ button scroll (~235ms), holds intermediate frames for a single crisp repaint.
    /// - During the first 160ms of a still single-tap DOWN, holds tiny press-ripple highlights (<= 180 tiles)
    ///   so EPDC credit stays free for the real post-UP destination page (eliminates double-flash & 200ms stall!).
    /// - After clean UP, starts with 0ms instant 1st-frame dispatch and auto-adapts to 75ms coalescing on animated turns.
    pub fn should_hold_tap_transition(
        &mut self,
        dirty_tiles: u16,
        now: Instant,
        is_keyframe: bool,
        is_settle: bool,
    ) -> bool {
        if is_keyframe || is_settle {
            return false;
        }
        if let Some(until) = self.button_scroll_hold_until {
            if now < until {
                return true;
            }
            self.button_scroll_hold_until = None;
            self.button_scroll_settled = true;
        }
        // Single-tap press-ripple suppression: hold small press highlight while finger is resting (< 160ms)
        if self.touch_down && !self.scrolling && dirty_tiles <= 180 {
            if let Some(t_down) = self.touch_down_at {
                if now.duration_since(t_down) < Duration::from_millis(160) {
                    self.press_ripple_held = true;
                    self.tap_hold_until = Some(t_down + Duration::from_millis(160));
                    return true;
                }
            }
        }
        if self.touch_down || self.scrolling || dirty_tiles < 250 {
            return false;
        }
        // Detect post-ACK follow-up animation frame (e.g. Fanqie slide finished while KPW4 was refreshing Frame 1)
        if let Some(orig) = self.tap_origin {
            if self.tap_frames_seen >= 1 && now.duration_since(orig) <= Duration::from_millis(480) {
                self.tap_anim_mode = true;
                self.tap_single_streak = 0;
            }
        }
        let Some(win_end) = self.tap_window_until else {
            return false;
        };
        if now >= win_end {
            self.tap_window_until = None;
            self.tap_hold_until = None;
            return false;
        }
        self.tap_frames_seen = self.tap_frames_seen.saturating_add(1);
        if self.tap_frames_seen == 1 {
            if self.tap_anim_mode && self.on_prose_page {
                let hold_end = (now + Duration::from_millis(75)).min(win_end);
                self.tap_hold_until = Some(hold_end);
                return true;
            }
            // Instant 0ms dispatch for the 1st frame in instant-turn mode!
            return false;
        }
        // 2nd+ rapid animation frame within window -> definitely animated page turn!
        self.tap_anim_mode = true;
        self.tap_single_streak = 0;
        let hold_end = (now + Duration::from_millis(75)).min(win_end);
        self.tap_hold_until = Some(hold_end);
        true
    }

    pub fn is_tap_hold_active(&self) -> bool {
        self.tap_hold_until.is_some() || self.button_scroll_hold_until.is_some()
    }

    /// Returns `true` when a held tap transition, press-ripple, or button-scroll debounce window has expired.
    pub fn poll_tap_flush_due(&mut self, now: Instant) -> bool {
        if let Some(due) = self.button_scroll_hold_until {
            if now >= due {
                self.button_scroll_hold_until = None;
                self.button_scroll_settled = true;
                return true;
            }
        }
        if let Some(due) = self.tap_hold_until {
            if now >= due {
                self.tap_hold_until = None;
                self.tap_window_until = None;
                self.press_ripple_held = false;
                if self.tap_frames_seen <= 1 {
                    self.tap_single_streak = self.tap_single_streak.saturating_add(1);
                    if self.tap_single_streak >= 3 {
                        self.tap_anim_mode = false;
                        self.tap_single_streak = 0;
                    }
                } else {
                    self.tap_single_streak = 0;
                }
                return true;
            }
        }
        false
    }

    pub fn clear_tap_hold(&mut self) {
        self.tap_hold_until = None;
        self.press_ripple_held = false;
        self.button_scroll_hold_until = None;
    }

    /// Credit & anti-backpressure check: prevents stuffing stale frames into kernel TCP `Send-Q`
    /// when a Kindle's Wi-Fi sleeps or drops an ACK. Allows 1 recovery retry after 3.2s, then
    /// switches to lightweight 8-byte PING probes until the peer responds.
    pub fn check_credit(&mut self, now: Instant) -> CreditState {
        if !self.in_flight {
            return CreditState::Ready;
        }
        let Some(t0) = self.in_flight_since else {
            return CreditState::Busy;
        };
        if now.duration_since(t0) <= Duration::from_millis(3200) {
            return CreditState::Busy;
        }
        if self.unacked_timeouts == 0 {
            self.unacked_timeouts = 1;
            self.in_flight = false;
            self.in_flight_frame_id = None;
            self.in_flight_since = None;
            return CreditState::RetryOnce;
        }
        if !self.ping_sent_for_stall {
            self.ping_sent_for_stall = true;
            return CreditState::SendPing;
        }
        CreditState::Stalled
    }

    pub fn on_pong(&mut self) {
        self.unacked_timeouts = 0;
        self.ping_sent_for_stall = false;
        self.in_flight = false;
        self.in_flight_frame_id = None;
        self.in_flight_since = None;
    }

    pub fn can_send(&self, now: Instant) -> bool {
        if !self.in_flight {
            return true;
        }
        if self.unacked_timeouts == 0 {
            if let Some(t0) = self.in_flight_since {
                if now.duration_since(t0) > Duration::from_millis(3200) {
                    return true;
                }
            }
        }
        false
    }

    /// Suppresses looping background micro-animations (e.g. Fanqie rotating coin icon / loading spinner)
    /// during static reading (>1.5s after last user interaction) while keeping user-triggered updates instant.
    pub fn should_throttle_animation(
        &mut self,
        dirty_tiles: u16,
        bbox: (u16, u16, u16, u16),
        now: Instant,
        is_keyframe: bool,
        is_settle: bool,
    ) -> bool {
        self.should_throttle_animation_with_images(dirty_tiles, 0, bbox, now, is_keyframe, is_settle)
    }

    pub fn should_throttle_animation_with_images(
        &mut self,
        dirty_tiles: u16,
        image_tile_count: u16,
        bbox: (u16, u16, u16, u16),
        now: Instant,
        is_keyframe: bool,
        is_settle: bool,
    ) -> bool {
        // Real book cover async fade-in load (>=12 dirty tiles & >=4 image tiles) or button-scroll settle
        // must NEVER be silenced, while tiny 1..11 tile looping icons/badges/spinners ARE still throttled!
        let is_cover_load = dirty_tiles >= 12 && image_tile_count >= 4;
        if !self.anti_flicker
            || is_keyframe
            || is_settle
            || self.button_scroll_settled
            || self.touch_down
            || self.scrolling
            || is_cover_load
            || (!self.on_prose_page && dirty_tiles >= 24)
        {
            self.small_repeat_streak = 0;
            self.last_small_bbox = None;
            return false;
        }
        if let Some(t) = self.last_touch_at {
            if now.duration_since(t) < Duration::from_millis(1500) {
                self.small_repeat_streak = 0;
                self.last_small_bbox = None;
                return false;
            }
        }
        // Reader Focus Shield: during quiet prose reading (>1.5s idle), silence ONLY the top-right
        // Fanqie coin/reward badge (`x >= 780, y + h <= 88, <= 12 tiles`) so it never wastes EPDC flashes,
        // while ALWAYS allowing top-left chapter titles & bottom page-number/clock status bar updates!
        if self.on_prose_page
            && dirty_tiles <= 12
            && bbox.0 >= 780
            && bbox.1.saturating_add(bbox.3) <= 88
        {
            self.throttled_frames = self.throttled_frames.saturating_add(1);
            return true;
        }

        // Real content update / chapter load / dialog -> always pass immediately
        if dirty_tiles > 72 {
            self.small_repeat_streak = 0;
            self.last_small_bbox = None;
            return false;
        }

        let overlapping = self
            .last_small_bbox
            .map(|prev| bboxes_overlap(prev, bbox))
            .unwrap_or(false);

        if overlapping {
            self.small_repeat_streak = self.small_repeat_streak.saturating_add(1);
            // Tiny corner looping micro-animation during quiet reading (<= 32 tiles) -> hold silent until interaction
            if dirty_tiles <= 32 && self.small_repeat_streak >= 2 {
                self.throttled_frames = self.throttled_frames.saturating_add(1);
                return true;
            }
            // Medium spinner animation (33..=72 tiles) -> clamp to <= 1.25 Hz (800ms)
            if let Some(prev_t) = self.last_small_sent_at {
                if now.duration_since(prev_t) < Duration::from_millis(800) {
                    self.throttled_frames = self.throttled_frames.saturating_add(1);
                    return true;
                }
            }
        } else {
            self.small_repeat_streak = 1;
        }

        self.last_small_bbox = Some(bbox);
        self.last_small_sent_at = Some(now);
        false
    }

    /// Notify scheduler when a motion frame arrives while Android fling inertia is still gliding
    /// after finger UP; pushes `settle_due` forward (bounded by `settle_deadline`) so ghost-clearing
    /// settle runs AFTER the list truly comes to rest.
    pub fn on_motion_frame(&mut self, dirty_tiles: u16, now: Instant) {
        if self.settle_due.is_some() && !self.touch_down && dirty_tiles >= 120 {
            if let Some(cap) = self.settle_deadline {
                let next_due = (now + Duration::from_millis(320)).min(cap);
                self.settle_due = Some(next_due);
            }
        }
    }

    pub fn select_mode(
        &mut self,
        dirty_tiles: u16,
        image_tile_count: u16,
        is_prose_page: bool,
        is_settle: bool,
        force_gc16: bool,
    ) -> (Waveform, PixelFmt) {
        let from_btn_scroll = self.button_scroll_settled;
        self.button_scroll_settled = false;

        if force_gc16 {
            self.pages_since_flash = 0;
            self.cover_turns_since_flash = 0;
            self.scroll_a2_frames = 0;
            return (Waveform::Gc16, PixelFmt::Y4);
        }
        // True image threshold: ignore tiny 1..15 tile UI icons/badges on prose pages that previously falsely escalated.
        let has_real_image = image_tile_count >= 16
            || (dirty_tiles >= 64 && (image_tile_count as u32) * 4 >= (dirty_tiles as u32));

        if is_settle || from_btn_scroll {
            // After drag scrolling OR ▲/▼ button scroll on Bookstore/cover pages, run one crisp GC16 full flash
            // to wipe 100% of previous cover ghosting and restore razor-sharp 16-gray covers!
            let need_gc16_clear = has_real_image || !is_prose_page || self.scroll_a2_frames >= 2 || image_tile_count >= 1;
            self.scroll_a2_frames = 0;
            if need_gc16_clear {
                self.pages_since_flash = 0;
                self.cover_turns_since_flash = 0;
                return (Waveform::Gc16, PixelFmt::Y4);
            }
            return (Waveform::Gl16, PixelFmt::Y4);
        }
        if self.scrolling || (self.settle_due.is_some() && dirty_tiles >= 180) {
            // VeraDroid Fanqie strategy (`KFB_SCROLLWFM=0 / 滚动DU`): use clean crisp DU/Y1 during live scroll
            // instead of smeary A2, then run GC16/Y4 settle right after scroll stops!
            self.scroll_a2_frames = self.scroll_a2_frames.saturating_add(1);
            return (Waveform::Du, PixelFmt::Y1);
        }

        match self.profile {
            RefreshProfile::Fast => {
                if (has_real_image || (!is_prose_page && image_tile_count >= 4)) && !self.touch_down {
                    (Waveform::Gl16, PixelFmt::Y4)
                } else {
                    (Waveform::Du, PixelFmt::Y1)
                }
            }
            RefreshProfile::Crisp => {
                if dirty_tiles < 120 && !has_real_image && (is_prose_page || image_tile_count < 4) {
                    (Waveform::Du, PixelFmt::Y1)
                } else {
                    (Waveform::Gl16, PixelFmt::Y4)
                }
            }
            RefreshProfile::Adaptive => {
                // Small widget / statusbar clock / tiny 1..3 tile icon -> fast DU + Y1 (177ms, 4x smaller than Y4!)
                if dirty_tiles < 120 && !has_real_image && (is_prose_page || image_tile_count < 4) {
                    return (Waveform::Du, PixelFmt::Y1);
                }
                // Bookstore / Book Cover / non-prose pages:
                // - Async cover load (>=4 image tiles) -> smooth 16-gray GL16 + Y4 (never 1-bit DU!)
                // - Every 3rd full-page cover transition (>=300 dirty tiles) -> automatic GC16 ghosting clear!
                if has_real_image || (!is_prose_page && (dirty_tiles >= 120 || image_tile_count >= 4)) {
                    if dirty_tiles >= 300 {
                        self.cover_turns_since_flash = self.cover_turns_since_flash.saturating_add(1);
                        if self.cover_turns_since_flash >= 3 {
                            self.cover_turns_since_flash = 0;
                            self.pages_since_flash = 0;
                            return (Waveform::Gc16, PixelFmt::Y4);
                        }
                    }
                    return (Waveform::Gl16, PixelFmt::Y4);
                }
                // Only count full-page reading turns (>= 300 dirty tiles) toward periodic GC16 clear (KFB_FLASH=12)
                if dirty_tiles >= 300 {
                    self.pages_since_flash = self.pages_since_flash.saturating_add(1);
                    if self.pages_since_flash >= self.flash_every_pages {
                        self.pages_since_flash = 0;
                        self.cover_turns_since_flash = 0;
                        return (Waveform::Gc16, PixelFmt::Y4);
                    }
                }
                // Optional Ultra-Lite Y1 prose mode (KEY_CMD 9): ~18-24KB/page & 177ms DU refresh,
                // while covers/illustrations still auto-escalated above to GL16/GC16 + Y4!
                if self.ultra_lite_y1 && is_prose_page {
                    return (Waveform::Du, PixelFmt::Y1);
                }
                (Waveform::Du4, PixelFmt::Y4)
            }
        }
    }

    pub fn mark_sent(&mut self, now: Instant) -> u32 {
        let id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1).max(1);
        self.in_flight = true;
        self.in_flight_frame_id = Some(id);
        self.in_flight_since = Some(now);
        id
    }

    /// Validate `frame_id` before releasing EPDC credit so a delayed ACK from an earlier
    /// timed-out frame cannot prematurely clear `in_flight` for a newer frame.
    pub fn on_ack_frame(&mut self, frame_id: u32, status: AckStatus, wfm_used: u8, epdc_us: u32) -> bool {
        if frame_id != 0 {
            if let Some(expected) = self.in_flight_frame_id {
                if frame_id != expected {
                    return false;
                }
            }
        }
        self.on_ack(status, wfm_used, epdc_us);
        true
    }

    pub fn on_ack(&mut self, status: AckStatus, wfm_used: u8, epdc_us: u32) {
        self.in_flight = false;
        self.in_flight_frame_id = None;
        self.in_flight_since = None;
        self.unacked_timeouts = 0;
        self.ping_sent_for_stall = false;
        if status == AckStatus::Ok {
            self.ack_ok_count += 1;
            if (10_000..=3_000_000).contains(&epdc_us) {
                let slot = match wfm_used {
                    1 | 4 => &mut self.ema.du_us,
                    2 | 5 | 6 => &mut self.ema.gc16_us,
                    _ => &mut self.ema.du4_us,
                };
                let cur = *slot as i64;
                let next = cur + ((epdc_us as i64 - cur) >> 2);
                *slot = next.max(10_000) as u32;
            }
        } else {
            self.ack_err_count += 1;
        }
    }

    pub fn poll_settle_due(&mut self, now: Instant) -> bool {
        if let Some(due) = self.settle_due {
            if now >= due && !self.in_flight && !self.touch_down {
                self.settle_due = None;
                self.settle_deadline = None;
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_policy_page_turns_scroll_and_settle() {
        let mut s = EpdcScheduler::new(RefreshProfile::Adaptive);
        let t0 = Instant::now();

        // 11 full text page turns -> DU4/Y4, 12th -> GC16/Y4
        for i in 1..=11 {
            assert_eq!(
                s.select_mode(1000, 0, true, false, false),
                (Waveform::Du4, PixelFmt::Y4),
                "turn {}",
                i
            );
        }
        assert_eq!(
            s.select_mode(1000, 0, true, false, false),
            (Waveform::Gc16, PixelFmt::Y4)
        );

        // Partial medium update (< 300 tiles) does not increment full-page flash counter
        for _ in 0..20 {
            assert_eq!(
                s.select_mode(220, 0, true, false, false),
                (Waveform::Du4, PixelFmt::Y4)
            );
        }

        // Small icon update with 5..13 image tiles must NOT falsely trigger GL16!
        assert_eq!(
            s.select_mode(5, 5, true, false, false),
            (Waveform::Du, PixelFmt::Y1)
        );
        assert_eq!(
            s.select_mode(13, 13, true, false, false),
            (Waveform::Du, PixelFmt::Y1)
        );
        // Real book cover (>= 16 image tiles) DOES trigger GL16 + Y4!
        assert_eq!(
            s.select_mode(120, 24, false, false, false),
            (Waveform::Gl16, PixelFmt::Y4)
        );

        // Ultra-Lite Y1 mode uses DU/Y1 on prose pages, but still GL16/Y4 on covers!
        s.ultra_lite_y1 = true;
        assert_eq!(
            s.select_mode(800, 2, true, false, false),
            (Waveform::Du, PixelFmt::Y1)
        );
        assert_eq!(
            s.select_mode(800, 40, false, false, false),
            (Waveform::Gl16, PixelFmt::Y4)
        );
        s.ultra_lite_y1 = false;

        // Scroll -> DU/Y1 (VeraDroid Fanqie strategy), release -> fling-aware settle_due armed -> GC16/Y4 after 300ms
        s.on_touch(0, t0);
        s.on_touch(1, t0 + Duration::from_millis(20));
        assert_eq!(
            s.select_mode(1200, 60, false, false, false),
            (Waveform::Du, PixelFmt::Y1)
        );
        s.on_touch(2, t0 + Duration::from_millis(80));
        assert!(!s.poll_settle_due(t0 + Duration::from_millis(300)));
        assert!(s.poll_settle_due(t0 + Duration::from_millis(400)));
        assert_eq!(
            s.select_mode(1200, 60, false, true, false),
            (Waveform::Gc16, PixelFmt::Y4)
        );
    }

    #[test]
    fn tap_page_turn_coalescing_and_reader_focus_shield() {
        let mut s = EpdcScheduler::new(RefreshProfile::Adaptive);
        let t0 = Instant::now();

        // Clean tap DOWN -> UP arms 240ms burst coalescing window
        s.on_touch(0, t0);
        s.on_touch(2, t0 + Duration::from_millis(15));
        // Frame 1 at +35ms -> 0ms instant dispatch (never delays single-frame page turns!)
        assert!(!s.should_hold_tap_transition(900, t0 + Duration::from_millis(35), false, false));
        // Clearing hold after instant Frame 1 dispatch MUST preserve tap_window_until so Frame 2 is coalesced!
        s.clear_tap_hold();
        // Rapid burst animation frame 2 at +80ms -> held & coalesced!
        assert!(s.should_hold_tap_transition(900, t0 + Duration::from_millis(80), false, false));
        assert!(!s.poll_tap_flush_due(t0 + Duration::from_millis(120)));
        // Burst animation frame 3 at +130ms -> held & extends debounce up to +225ms (<= +235ms cap)
        assert!(s.should_hold_tap_transition(900, t0 + Duration::from_millis(130), false, false));
        assert!(!s.poll_tap_flush_due(t0 + Duration::from_millis(200)));
        // Flush fires after 95ms quiet
        assert!(s.poll_tap_flush_due(t0 + Duration::from_millis(230)));

        // Reader Focus Shield: on a prose page after 1.5s idle, ONLY the top-right coin badge is silenced;
        // bottom reading page status bar (page#/clock) and top-left chapter title ALWAYS pass cleanly!
        s.on_prose_page = true;
        let idle = t0 + Duration::from_millis(2000);
        assert!(s.should_throttle_animation(6, (832, 0, 192, 64), idle, false, false));
        assert!(!s.should_throttle_animation(14, (0, 1376, 1072, 72), idle, false, false));
        assert_eq!(s.throttled_frames, 1);

        // Adaptive Tap Coalescing: after detecting multi-frame tap burst above, next tap automatically
        // holds Frame 1 for 75ms on prose page so Fanqie slide animation turns into a single crisp flash!
        let t2 = idle + Duration::from_millis(500);
        s.on_touch(0, t2);
        s.on_touch(2, t2 + Duration::from_millis(15));
        assert!(s.should_hold_tap_transition(800, t2 + Duration::from_millis(40), false, false));
        assert!(!s.poll_tap_flush_due(t2 + Duration::from_millis(90)));
        assert!(s.poll_tap_flush_due(t2 + Duration::from_millis(120)));

        // TCP anti-backpressure credit guard: allows 1 retry after 3.2s, then sends PING instead of stuffing Send-Q!
        s.mark_sent(t2);
        assert_eq!(s.check_credit(t2 + Duration::from_millis(1000)), CreditState::Busy);
        assert_eq!(s.check_credit(t2 + Duration::from_millis(3300)), CreditState::RetryOnce);
        s.mark_sent(t2 + Duration::from_millis(3300));
        assert_eq!(s.check_credit(t2 + Duration::from_millis(6600)), CreditState::SendPing);
        assert_eq!(s.check_credit(t2 + Duration::from_millis(6700)), CreditState::Stalled);
        s.on_pong();
        assert_eq!(s.check_credit(t2 + Duration::from_millis(6800)), CreditState::Ready);
    }

    #[test]
    fn anti_flicker_suppresses_idle_corner_animation_but_allows_touch_updates() {
        let mut s = EpdcScheduler::new(RefreshProfile::Adaptive);
        let t0 = Instant::now();
        let coin_bbox = (832, 0, 192, 64);

        // Touch at t0 -> updates within 1.5s are NEVER throttled
        s.on_touch(0, t0);
        s.on_touch(2, t0 + Duration::from_millis(20));
        assert!(!s.should_throttle_animation(8, coin_bbox, t0 + Duration::from_millis(100), false, false));
        assert!(!s.should_throttle_animation(8, coin_bbox, t0 + Duration::from_millis(200), false, false));

        // After 2.0s of static reading: 1st corner tick passes, 2nd+ looping ticks are silenced
        let idle1 = t0 + Duration::from_millis(2000);
        assert!(!s.should_throttle_animation(8, coin_bbox, idle1, false, false));
        assert!(s.should_throttle_animation(8, coin_bbox, idle1 + Duration::from_millis(60), false, false));
        assert!(s.should_throttle_animation(8, coin_bbox, idle1 + Duration::from_millis(900), false, false));
        assert_eq!(s.throttled_frames, 2);

        // Large real content update (> 72 tiles) always passes immediately
        assert!(!s.should_throttle_animation(400, (0, 0, 1072, 1448), idle1 + Duration::from_millis(950), false, false));

        // Disabling anti_flicker lets all ticks pass
        s.anti_flicker = false;
        assert!(!s.should_throttle_animation(8, coin_bbox, idle1 + Duration::from_millis(1000), false, false));
    }

    #[test]
    fn stale_frame_ack_does_not_release_newer_in_flight_credit() {
        let mut s = EpdcScheduler::new(RefreshProfile::Adaptive);
        let t0 = Instant::now();
        let f1 = s.mark_sent(t0);
        assert_eq!(s.check_credit(t0 + Duration::from_millis(3300)), CreditState::RetryOnce);
        let f2 = s.mark_sent(t0 + Duration::from_millis(3300));
        assert_ne!(f1, f2);
        // Late ACK for f1 must be ignored while f2 is in flight
        assert!(!s.on_ack_frame(f1, AckStatus::Ok, 7, 200_000));
        assert!(s.in_flight);
        // Matching ACK for f2 releases credit cleanly
        assert!(s.on_ack_frame(f2, AckStatus::Ok, 7, 200_000));
        assert!(!s.in_flight);
    }

    #[test]
    fn press_ripple_hold_and_scroll_nav_button_lifecycle() {
        let mut s = EpdcScheduler::new(RefreshProfile::Adaptive);
        let t0 = Instant::now();

        // 1. Bookstore (non-prose) -> scroll nav buttons automatically shown
        assert!(s.update_scroll_nav(false, 400));
        // Blank white loading flash (>=1480 pure-white tiles) -> preserves visibility (no flicker!)
        assert!(s.update_scroll_nav(true, 1520));
        // Real prose reading page -> buttons automatically hidden
        assert!(!s.update_scroll_nav(true, 900));

        // 2. Single tap press-ripple suppression: small highlight during DOWN (<160ms) is held,
        //    then real click result after UP dispatches immediately at 0ms!
        s.on_touch_pos(0, 420, 600, t0);
        assert!(s.should_hold_tap_transition(48, t0 + Duration::from_millis(30), false, false));
        assert!(s.is_tap_hold_active());
        s.on_touch_pos(2, 420, 600, t0 + Duration::from_millis(70));
        // Real post-click page frame dispatches immediately (no double-flash!)
        assert!(!s.should_hold_tap_transition(900, t0 + Duration::from_millis(95), false, false));

        // 3. Explicit vertical drag on a text-only list -> keeps ▲/▼ buttons visible until horizontal prose tap
        let t1 = t0 + Duration::from_millis(500);
        s.on_prose_page = true;
        s.on_touch_pos(0, 500, 900, t1);
        s.on_touch_pos(1, 505, 760, t1 + Duration::from_millis(40));
        s.on_touch_pos(2, 505, 700, t1 + Duration::from_millis(80));
        assert!(s.update_scroll_nav(true, 900));
        // Horizontal tap on right edge of prose page -> exits sticky scroll nav and hides buttons
        s.on_touch_pos(0, 920, 720, t1 + Duration::from_millis(300));
        s.on_touch_pos(2, 920, 720, t1 + Duration::from_millis(340));
        assert!(!s.update_scroll_nav(true, 900));

        // 4. Button scroll coalescing: holds intermediate frames during 295ms true zero-fling swipe,
        //    then flushes ONE crisp GC16/Y4 ghost-free cover refresh!
        let t2 = t1 + Duration::from_millis(600);
        s.on_button_scroll(t2);
        assert!(s.update_scroll_nav(true, 900));
        assert!(s.should_hold_tap_transition(1100, t2 + Duration::from_millis(80), false, false));
        assert!(s.should_hold_tap_transition(1100, t2 + Duration::from_millis(240), false, false));
        assert!(!s.poll_tap_flush_due(t2 + Duration::from_millis(260)));
        assert!(s.poll_tap_flush_due(t2 + Duration::from_millis(300)));
        assert_eq!(
            s.select_mode(900, 40, false, false, false),
            (Waveform::Gc16, PixelFmt::Y4)
        );
        // Async real book cover fade-in (>=12 tiles, >=4 image tiles) must NEVER be throttled or downgraded to DU/Y1,
        // while tiny 2-tile looping icons/badges still get throttled & use fast DU/Y1 instead of 357ms GL16!
        let t3 = t2 + Duration::from_millis(3000);
        s.on_prose_page = false;
        assert!(!s.should_throttle_animation_with_images(24, 6, (100, 200, 128, 160), t3, false, false));
        assert_eq!(
            s.select_mode(24, 6, false, false, false),
            (Waveform::Gl16, PixelFmt::Y4)
        );
        assert_eq!(
            s.select_mode(4, 2, false, false, false),
            (Waveform::Du, PixelFmt::Y1)
        );
        assert!(!s.should_throttle_animation_with_images(4, 2, (920, 1040, 64, 64), t3 + Duration::from_millis(50), false, false));
        assert!(s.should_throttle_animation_with_images(4, 2, (920, 1040, 64, 64), t3 + Duration::from_millis(120), false, false));
    }
}
