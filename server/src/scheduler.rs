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

/// Intent-driven EPDC credit scheduler with zero-queue coalescing, 150ms scroll-stop GL16 settle,
/// and periodic GC16 ghosting clear every N page turns.
pub struct EpdcScheduler {
    pub profile: RefreshProfile,
    pub in_flight: bool,
    pub in_flight_since: Option<Instant>,
    pub touch_down: bool,
    pub scrolling: bool,
    pub settle_due: Option<Instant>,
    pub pages_since_flash: u32,
    pub flash_every_pages: u32,
    pub next_frame_id: u32,
    pub ema: EmaStats,
    pub coalesced_frames: u64,
    pub ack_ok_count: u64,
    pub ack_err_count: u64,
}

impl EpdcScheduler {
    pub fn new(profile: RefreshProfile) -> Self {
        Self {
            profile,
            in_flight: false,
            in_flight_since: None,
            touch_down: false,
            scrolling: false,
            settle_due: None,
            pages_since_flash: 0,
            flash_every_pages: 12,
            next_frame_id: 1,
            ema: EmaStats::default(),
            coalesced_frames: 0,
            ack_ok_count: 0,
            ack_err_count: 0,
        }
    }

    pub fn on_touch(&mut self, action: u8, now: Instant) {
        match action {
            0 => {
                // DOWN
                self.touch_down = true;
                self.settle_due = None;
            }
            1 => {
                // MOVE -> scrolling active
                self.touch_down = true;
                self.scrolling = true;
                self.settle_due = None;
            }
            2 | 3 => {
                // UP / CANCEL -> if we were scrolling, arm 150ms GL16 crisp settle
                if self.scrolling {
                    self.settle_due = Some(now + Duration::from_millis(150));
                }
                self.touch_down = false;
                self.scrolling = false;
            }
            _ => {}
        }
    }

    pub fn can_send(&self, now: Instant) -> bool {
        if !self.in_flight {
            return true;
        }
        // Fail-safe credit recovery if client ACK was lost for >3.2s
        if let Some(t0) = self.in_flight_since {
            if now.duration_since(t0) > Duration::from_millis(3200) {
                return true;
            }
        }
        false
    }

    pub fn select_mode(
        &mut self,
        dirty_tiles: u16,
        has_image_tiles: bool,
        is_settle: bool,
        force_gc16: bool,
    ) -> (Waveform, PixelFmt) {
        if force_gc16 {
            self.pages_since_flash = 0;
            return (Waveform::Gc16, PixelFmt::Y4);
        }
        if is_settle {
            return (Waveform::Gl16, PixelFmt::Y4);
        }
        if self.scrolling {
            return (Waveform::A2, PixelFmt::Y1);
        }

        match self.profile {
            RefreshProfile::Fast => {
                if has_image_tiles && !self.touch_down {
                    (Waveform::Gl16, PixelFmt::Y4)
                } else {
                    (Waveform::Du, PixelFmt::Y1)
                }
            }
            RefreshProfile::Crisp => {
                if dirty_tiles < 120 {
                    (Waveform::Du, PixelFmt::Y1)
                } else {
                    (Waveform::Gl16, PixelFmt::Y4)
                }
            }
            RefreshProfile::Adaptive => {
                // Small widget / comment bubble / keyboard key -> fast DU + Y1
                if dirty_tiles < 180 && !has_image_tiles {
                    return (Waveform::Du, PixelFmt::Y1);
                }
                // Rich cover / illustration -> crisp GL16 + Y4
                if has_image_tiles {
                    self.pages_since_flash = 0;
                    return (Waveform::Gl16, PixelFmt::Y4);
                }
                // Full-page reading turn -> DU4 + Y4, periodic GC16 every 12 pages
                self.pages_since_flash = self.pages_since_flash.saturating_add(1);
                if self.pages_since_flash >= self.flash_every_pages {
                    self.pages_since_flash = 0;
                    return (Waveform::Gc16, PixelFmt::Y4);
                }
                (Waveform::Du4, PixelFmt::Y4)
            }
        }
    }

    pub fn mark_sent(&mut self, now: Instant) -> u32 {
        let id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1).max(1);
        self.in_flight = true;
        self.in_flight_since = Some(now);
        id
    }

    pub fn on_ack(&mut self, status: AckStatus, wfm_used: u8, epdc_us: u32) {
        self.in_flight = false;
        self.in_flight_since = None;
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
            assert_eq!(s.select_mode(1000, false, false, false), (Waveform::Du4, PixelFmt::Y4), "turn {}", i);
        }
        assert_eq!(s.select_mode(1000, false, false, false), (Waveform::Gc16, PixelFmt::Y4));

        // Small comment bubble tap -> DU/Y1
        assert_eq!(s.select_mode(12, false, false, false), (Waveform::Du, PixelFmt::Y1));

        // Scroll -> A2/Y1, release -> settle_due armed -> GL16/Y4 after 150ms
        s.on_touch(0, t0);
        s.on_touch(1, t0 + Duration::from_millis(20));
        assert_eq!(s.select_mode(1200, true, false, false), (Waveform::A2, PixelFmt::Y1));
        s.on_touch(2, t0 + Duration::from_millis(80));
        assert!(!s.poll_settle_due(t0 + Duration::from_millis(180)));
        assert!(s.poll_settle_due(t0 + Duration::from_millis(235)));
        assert_eq!(s.select_mode(1200, true, true, false), (Waveform::Gl16, PixelFmt::Y4));
    }
}
