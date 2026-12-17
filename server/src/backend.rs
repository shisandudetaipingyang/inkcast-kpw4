use crate::pipeline::FRAME_PIXELS;
use crate::proto::{GRID_H, GRID_W};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct CapturedFrame {
    pub rgba: Vec<u8>,
    pub captured_at: Instant,
    pub seq: u64,
}

/// Pluggable Android backend interface.
/// Production builds MUST use `RedroidAgentBackend` (verified ADB + `app_process` + `ADBKeyboard`).
/// Synthetic `MockBackend` is strictly gated for offline CI/protocol testing only.
pub trait AndroidBackend: Send + Sync {
    fn latest_frame(&self, last_seen_seq: u64) -> Option<CapturedFrame>;
    fn inject_touch(&self, action: u8, x: u16, y: u16) -> io::Result<()>;
    fn inject_key(&self, cmd: u8) -> io::Result<()>;
    fn inject_utf8_text(&self, text: &str) -> io::Result<()>;
    fn set_sleeping(&self, sleeping: bool) -> io::Result<()>;
    fn backend_name(&self) -> &'static str;
}

/// Primary production backend talking to `InkcastAgent` running inside Redroid (UID 0)
/// or ADB shell (UID 2000), plus verified `ADBKeyboard.apk` (`ADB_INPUT_B64`) for Chinese text.
pub struct RedroidAgentBackend {
    adb_serial: String,
    agent_stream: Mutex<Option<TcpStream>>,
    latest: Arc<Mutex<Option<CapturedFrame>>>,
}

impl RedroidAgentBackend {
    /// Fail-closed preflight & listener startup for `InkcastAgent`.
    pub fn bind_and_wait(
        listen_addr: &str,
        adb_serial: &str,
        expected_auth_hex: &str,
        accept_timeout: Duration,
    ) -> io::Result<Arc<Self>> {
        let listener = TcpListener::bind(listen_addr)?;
        listener.set_nonblocking(true)?;
        let deadline = Instant::now() + accept_timeout;

        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "AGENT_ERR_CONNECT_TIMEOUT: InkcastAgent did not connect",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(e),
            }
        };

        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;

        // Read hello line "INKAGENT1 <auth_hex>\n"
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        while line.len() < 256 {
            stream.read_exact(&mut b)?;
            if b[0] == b'\n' {
                break;
            }
            line.push(b[0]);
        }
        let hello = String::from_utf8_lossy(&line);
        let expected_line = format!("INKAGENT1 {}", expected_auth_hex);
        if hello.trim() != expected_line {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "AGENT_ERR_BAD_AUTH",
            ));
        }

        // Expect PKT_READY (0x01) or PKT_ERROR (0x7F)
        let mut pkt_type = [0u8; 1];
        stream.read_exact(&mut pkt_type)?;
        if pkt_type[0] == 0x7F {
            let mut lbuf = [0u8; 2];
            stream.read_exact(&mut lbuf)?;
            let elen = u16::from_be_bytes(lbuf) as usize;
            let mut emsg = vec![0u8; elen];
            stream.read_exact(&mut emsg)?;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                String::from_utf8_lossy(&emsg).to_string(),
            ));
        }
        if pkt_type[0] != 0x01 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "AGENT_ERR_BAD_READY"));
        }
        let mut dims = [0u8; 4];
        stream.read_exact(&mut dims)?;
        let w = u16::from_be_bytes([dims[0], dims[1]]);
        let h = u16::from_be_bytes([dims[2], dims[3]]);
        if w != GRID_W || h != GRID_H {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("AGENT_ERR_BAD_RESOLUTION: got {}x{}, expected {}x{}", w, h, GRID_W, GRID_H),
            ));
        }

        stream.set_read_timeout(None)?;
        let mut rx_stream = stream.try_clone()?;
        let latest: Arc<Mutex<Option<CapturedFrame>>> = Arc::new(Mutex::new(None));
        let latest_bg = Arc::clone(&latest);

        std::thread::spawn(move || {
            let mut seq = 0u64;
            let mut hdr = [0u8; 13];
            loop {
                if rx_stream.read_exact(&mut hdr).is_err() {
                    break;
                }
                if hdr[0] != 0x02 {
                    break;
                }
                let len = u32::from_be_bytes([hdr[9], hdr[10], hdr[11], hdr[12]]) as usize;
                if len != FRAME_PIXELS * 4 {
                    break;
                }
                let mut rgba = vec![0u8; len];
                if rx_stream.read_exact(&mut rgba).is_err() {
                    break;
                }
                seq += 1;
                if let Ok(mut guard) = latest_bg.lock() {
                    *guard = Some(CapturedFrame {
                        rgba,
                        captured_at: Instant::now(),
                        seq,
                    });
                }
            }
        });

        Ok(Arc::new(Self {
            adb_serial: adb_serial.to_string(),
            agent_stream: Mutex::new(Some(stream)),
            latest,
        }))
    }
}

impl AndroidBackend for RedroidAgentBackend {
    fn latest_frame(&self, last_seen_seq: u64) -> Option<CapturedFrame> {
        let g = self.latest.lock().ok()?;
        let f = g.as_ref()?;
        if f.seq > last_seen_seq {
            Some(f.clone())
        } else {
            None
        }
    }

    fn inject_touch(&self, action: u8, x: u16, y: u16) -> io::Result<()> {
        let mut g = self.agent_stream.lock().unwrap();
        let s = g.as_mut().ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "agent closed"))?;
        let mut buf = [0u8; 6];
        buf[0] = 0x10;
        buf[1] = action;
        buf[2..4].copy_from_slice(&x.to_be_bytes());
        buf[4..6].copy_from_slice(&y.to_be_bytes());
        s.write_all(&buf)?;
        s.flush()
    }

    fn inject_key(&self, cmd: u8) -> io::Result<()> {
        let keycode: i32 = match cmd {
            1 => 4,  // KEYCODE_BACK
            2 => 3,  // KEYCODE_HOME
            3 => 24, // KEYCODE_VOLUME_UP
            4 => 25, // KEYCODE_VOLUME_DOWN
            _ => return Ok(()),
        };
        let mut g = self.agent_stream.lock().unwrap();
        let s = g.as_mut().ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "agent closed"))?;
        let mut buf = [0u8; 5];
        buf[0] = 0x11;
        buf[1..5].copy_from_slice(&keycode.to_be_bytes());
        s.write_all(&buf)?;
        s.flush()
    }

    fn inject_utf8_text(&self, text: &str) -> io::Result<()> {
        // Production path: verified ADBKeyboard.apk broadcast (never fragile background clipboard).
        let b64 = base64_encode(text.as_bytes());
        let status = Command::new("adb")
            .args([
                "-s",
                &self.adb_serial,
                "shell",
                "am",
                "broadcast",
                "-a",
                "ADB_INPUT_B64",
                "--es",
                "msg",
                &b64,
            ])
            .status()?;
        if !status.success() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "ADBKeyboard broadcast failed (ensure com.android.adbkeyboard is enabled)",
            ));
        }
        Ok(())
    }

    fn set_sleeping(&self, sleeping: bool) -> io::Result<()> {
        let mut g = self.agent_stream.lock().unwrap();
        if let Some(s) = g.as_mut() {
            s.write_all(&[0x12, if sleeping { 1 } else { 0 }])?;
            s.flush()?;
        }
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "redroid-agent"
    }
}

/// Strictly dev/test harness backend (NEVER used in production without explicit dev flag).
pub struct MockFanqieBackend {
    state: Mutex<MockState>,
}

struct MockState {
    page: u32,
    seq: u64,
    last_text: String,
    frame: Vec<u8>,
}

impl MockFanqieBackend {
    pub fn new() -> Arc<Self> {
        let mut st = MockState {
            page: 1,
            seq: 1,
            last_text: String::new(),
            frame: vec![0u8; FRAME_PIXELS * 4],
        };
        render_synthetic_page(&mut st.frame, 1);
        Arc::new(Self {
            state: Mutex::new(st),
        })
    }

    pub fn last_injected_text(&self) -> String {
        self.state.lock().unwrap().last_text.clone()
    }

    pub fn current_page(&self) -> u32 {
        self.state.lock().unwrap().page
    }
}

fn render_synthetic_page(rgba: &mut [u8], page: u32) {
    // Warm Fanqie paper background (246, 240, 224) -> maps to pure 0xFF via LUT v1
    for px in rgba.chunks_exact_mut(4) {
        px[0] = 246; px[1] = 240; px[2] = 224; px[3] = 255;
    }
    // Page-dependent dense pseudo-CJK text bars + right-side light-gray comment bubble
    let w = GRID_W as usize;
    let seed = page.wrapping_mul(2654435761);
    for row in (120..1320).step_by(56) {
        let line_len = 700 + (((seed.wrapping_add(row as u32 * 17)) & 0xFF) as usize);
        for y in row..row + 22 {
            for x in 72..(72 + line_len).min(980) {
                if ((x * 5 + y * 11 + page as usize * 31) & 7) < 3 {
                    let o = (y * w + x) * 4;
                    rgba[o] = 24; rgba[o + 1] = 24; rgba[o + 2] = 24;
                }
            }
        }
        // Comment bubble [28] on every 3rd paragraph
        if (row / 56) % 3 == 0 {
            for y in row..row + 24 {
                for x in 990..1030 {
                    let o = (y * w + x) * 4;
                    rgba[o] = 170; rgba[o + 1] = 170; rgba[o + 2] = 170;
                }
            }
        }
    }
}

impl AndroidBackend for MockFanqieBackend {
    fn latest_frame(&self, last_seen_seq: u64) -> Option<CapturedFrame> {
        let g = self.state.lock().unwrap();
        if g.seq > last_seen_seq {
            Some(CapturedFrame {
                rgba: g.frame.clone(),
                captured_at: Instant::now(),
                seq: g.seq,
            })
        } else {
            None
        }
    }

    fn inject_touch(&self, action: u8, x: u16, _y: u16) -> io::Result<()> {
        // On TOUCH_UP right side -> next page; left side -> prev page; MOVE -> scroll page
        let mut g = self.state.lock().unwrap();
        if action == 2 || action == 1 {
            if x < 300 && g.page > 1 {
                g.page -= 1;
            } else {
                g.page += 1;
            }
            let p = g.page;
            render_synthetic_page(&mut g.frame, p);
            g.seq += 1;
        }
        Ok(())
    }

    fn inject_key(&self, cmd: u8) -> io::Result<()> {
        let mut g = self.state.lock().unwrap();
        if cmd == 1 && g.page > 1 {
            g.page -= 1;
            let p = g.page;
            render_synthetic_page(&mut g.frame, p);
            g.seq += 1;
        }
        Ok(())
    }

    fn inject_utf8_text(&self, text: &str) -> io::Result<()> {
        let mut g = self.state.lock().unwrap();
        g.last_text = text.to_string();
        g.seq += 1;
        Ok(())
    }

    fn set_sleeping(&self, _sleeping: bool) -> io::Result<()> {
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "dev-mock-harness"
    }
}

pub fn base64_encode(input: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let v = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((v >> 18) & 0x3F) as usize] as char);
        out.push(TBL[((v >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 { TBL[((v >> 6) & 0x3F) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TBL[(v & 0x3F) as usize] as char } else { '=' });
    }
    out
}
