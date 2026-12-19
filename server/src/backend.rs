use crate::auth::ct_eq;
use crate::lz4_block::decompress_block_exact;
use crate::pipeline::{lut_bytes, TonePreset, BAND_HEIGHT, FRAME_PIXELS};
use crate::proto::{GRID_H, GRID_TILES_Y, GRID_W};
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Resolve the `adb` binary path across bundled, PATH, Android SDK, and Windows emulator locations.
pub fn find_adb_path() -> std::path::PathBuf {
    if let Ok(custom) = std::env::var("INKCAST_ADB") {
        let p = std::path::PathBuf::from(custom.trim());
        if p.is_file() {
            return p;
        }
    }
    #[cfg(target_os = "windows")]
    let exe_name = "adb.exe";
    #[cfg(not(target_os = "windows"))]
    let exe_name = "adb";

    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.to_path_buf()))
    {
        for cand in [exe_dir.join(exe_name), exe_dir.join("runtime").join(exe_name)] {
            if cand.is_file() {
                return cand;
            }
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(exe_name);
            if cand.is_file() {
                return cand;
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let mut cands: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(la) = std::env::var("LOCALAPPDATA") {
            cands.push(std::path::PathBuf::from(la).join("Android\\Sdk\\platform-tools\\adb.exe"));
        }
        for env_k in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
            if let Ok(sdk) = std::env::var(env_k) {
                cands.push(std::path::PathBuf::from(sdk).join("platform-tools\\adb.exe"));
            }
        }
        for fixed in [
            r"C:\Program Files\Netease\MuMuPlayer-12.0\shell\adb.exe",
            r"C:\Program Files\Netease\MuMu Player 12\shell\adb.exe",
            r"D:\Program Files\Netease\MuMuPlayer-12.0\shell\adb.exe",
            r"D:\Program Files\Netease\MuMu Player 12\shell\adb.exe",
            r"C:\Program Files\Netease\MuMuPlayerGlobal-12.0\shell\adb.exe",
            r"C:\LDPlayer\LDPlayer9\adb.exe",
            r"C:\leidian\LDPlayer9\adb.exe",
            r"D:\LDPlayer\LDPlayer9\adb.exe",
            r"C:\Program Files\BlueStacks_nxt\HD-Adb.exe",
            r"C:\Program Files (x86)\Nox\bin\nox_adb.exe",
        ] {
            cands.push(std::path::PathBuf::from(fixed));
        }
        for cand in cands {
            if cand.is_file() {
                return cand;
            }
        }
    }

    std::path::PathBuf::from(exe_name)
}

/// Construct a platform-aware `adb` `Command`:
/// - Auto-discovers bundled, PATH, Android SDK, and Windows emulator `adb.exe`.
/// - On Windows, applies `CREATE_NO_WINDOW` so background polling never flashes console windows.
pub fn adb_command() -> Command {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new(find_adb_path());
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(target_os = "windows"))]
    {
        Command::new(find_adb_path())
    }
}

fn require_loopback_listener(addr: &str, purpose: &str) -> io::Result<()> {
    let parsed: SocketAddr = addr.parse().map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("invalid {} address", purpose))
    })?;
    if !matches!(parsed.ip(), IpAddr::V4(v4) if v4.is_loopback()) &&
       !matches!(parsed.ip(), IpAddr::V6(v6) if v6.is_loopback()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} must bind to loopback for token-only agent transport", purpose),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameColorSpace {
    Rgba,
    /// Raw Rec.601 luma (1 byte/pixel, before InkCast tone LUT).
    Y8,
    /// Already tone-LUT-mapped and 4-bit quantized by `InkcastAgent`, expanded to Y8 bytes.
    MappedY8,
    /// Native 4-bit packed Y4 stored as 46 per-band `Arc<[u8]>` slices (17.1 KB/band, zero 1.55MB frame copy).
    PackedY4,
}

#[derive(Clone, Debug)]
pub struct CapturedFrame {
    pub data: Arc<[u8]>,
    /// Populated when `color_space == FrameColorSpace::PackedY4`: 46 per-band packed-Y4 slices.
    pub bands_y4: Option<[Arc<[u8]>; GRID_TILES_Y as usize]>,
    pub color_space: FrameColorSpace,
    /// 46-bit mask of 32-row bands modified since previous frame (`u64::MAX` for full/coalesced).
    pub dirty_band_mask: u64,
    pub captured_at: Instant,
    pub seq: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AgentMetrics {
    pub connected: bool,
    pub rx_frames: u64,
    pub rx_wire_bytes: u64,
    pub rx_equiv_rgba_bytes: u64,
    pub reconnects: u64,
}

/// Pluggable Android backend interface.
/// Production builds MUST use `RedroidAgentBackend` (verified ADB + `app_process` + `ADBKeyboard`).
/// Synthetic `MockBackend` is strictly gated for offline CI/protocol testing only.
pub trait AndroidBackend: Send + Sync {
    fn latest_frame(&self, last_seen_seq: u64) -> Option<CapturedFrame>;
    fn wait_for_frame(&self, last_seen_seq: u64, timeout: Duration) -> Option<CapturedFrame> {
        if let Some(f) = self.latest_frame(last_seen_seq) {
            return Some(f);
        }
        std::thread::sleep(timeout.min(Duration::from_millis(8)));
        self.latest_frame(last_seen_seq)
    }
    fn inject_touch(&self, action: u8, x: u16, y: u16) -> io::Result<()>;
    fn inject_key(&self, cmd: u8) -> io::Result<()>;
    /// Inject a controlled zero-fling vertical page scroll (`down=true` reveals content below).
    fn inject_scroll(&self, _down: bool) -> io::Result<()> {
        Ok(())
    }
    fn inject_utf8_text(&self, text: &str) -> io::Result<()>;
    fn set_sleeping(&self, sleeping: bool) -> io::Result<()>;
    fn request_force_frame(&self) -> io::Result<()> {
        Ok(())
    }
    /// Lightweight 1-byte liveness probe (`CMD_PING 0x16 -> PKT_PONG 0x06`) to detect dead ADB reverse tunnels.
    fn ping_agent(&self) -> io::Result<()> {
        Ok(())
    }
    /// Wake any thread sleeping inside `wait_for_frame` (used by full-duplex session RX on urgent control msgs).
    fn wake_waiters(&self) {}
    /// Push the active 256-byte tone LUT to `InkcastAgent` (`CMD_LUT 0x15`) so tone mapping &
    /// 4-bit quantization happen at the capture source before delta RLE.
    fn sync_tone_lut(&self, _lut: &[u8; 256]) -> io::Result<()> {
        Ok(())
    }
    fn adb_serial(&self) -> Option<&str> {
        None
    }
    fn agent_metrics(&self) -> AgentMetrics {
        AgentMetrics {
            connected: true,
            ..Default::default()
        }
    }
    fn backend_name(&self) -> &'static str;
}

/// PackBits-style RLE decoder matching `InkcastAgent.encodeRle`.
///   ctrl 0x00..=0x7F -> (ctrl + 1) literal bytes
///   ctrl 0x80..=0xFF -> (ctrl - 0x80 + 3) repeated copies of next byte
pub fn decode_agent_rle_into(src: &[u8], dst: &mut [u8]) -> io::Result<()> {
    let mut ip = 0usize;
    let mut op = 0usize;
    let expected = dst.len();
    while ip < src.len() {
        let ctrl = src[ip];
        ip += 1;
        if ctrl < 0x80 {
            let lit = (ctrl as usize) + 1;
            if ip + lit > src.len() || op + lit > expected {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "bad rle literal"));
            }
            dst[op..op + lit].copy_from_slice(&src[ip..ip + lit]);
            ip += lit;
            op += lit;
        } else {
            let run = (ctrl as usize - 0x80) + 3;
            if ip >= src.len() || op + run > expected {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "bad rle run"));
            }
            let val = src[ip];
            ip += 1;
            dst[op..op + run].fill(val);
            op += run;
        }
    }
    if op != expected {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short rle output"));
    }
    Ok(())
}

/// Expand packed 4-bit Y4 bytes (2 pixels/byte, hi nibble first) into 8-bit `0x00..0xFF` luma.
#[inline]
pub fn expand_y4_packed_into(src_y4: &[u8], dst_y8: &mut [u8]) -> io::Result<()> {
    if dst_y8.len() != src_y4.len() * 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "y4 expand length mismatch",
        ));
    }
    for (i, &b) in src_y4.iter().enumerate() {
        let hi = b >> 4;
        let lo = b & 0x0F;
        let o = i * 2;
        dst_y8[o] = (hi << 4) | hi;
        dst_y8[o + 1] = (lo << 4) | lo;
    }
    Ok(())
}

struct LatestSlot {
    frame: Option<CapturedFrame>,
    seq: u64,
}

struct AgentCounters {
    rx_frames: AtomicU64,
    rx_wire_bytes: AtomicU64,
    rx_equiv_rgba_bytes: AtomicU64,
    reconnects: AtomicU64,
    last_rx_ms: AtomicU64,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Default for AgentCounters {
    fn default() -> Self {
        Self {
            rx_frames: AtomicU64::new(0),
            rx_wire_bytes: AtomicU64::new(0),
            rx_equiv_rgba_bytes: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            last_rx_ms: AtomicU64::new(now_epoch_ms()),
        }
    }
}

/// Primary production backend talking to `InkcastAgent` running inside Redroid (UID 0)
/// or ADB shell (UID 2000), plus verified `ADBKeyboard.apk` (`ADB_INPUT_B64`) for Chinese text.
/// Supports zero-copy `Arc<[u8]>` frames, `PKT_Y4_RLE_DELTA (0x05)` / `PKT_Y8_RLE_DELTA (0x04)`
/// incremental band decoding, `CMD_LUT (0x15)` tone sync, `Condvar` instant wakeup, and seamless
/// background `InkcastAgent` hot-reconnect.
pub struct RedroidAgentBackend {
    adb_serial: String,
    agent_stream: Arc<Mutex<Option<TcpStream>>>,
    active_lut: Arc<Mutex<[u8; 256]>>,
    latest: Arc<(Mutex<LatestSlot>, Condvar)>,
    counters: Arc<AgentCounters>,
    desired_sleeping: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    home_inflight: Arc<AtomicBool>,
    rx_thread: Mutex<Option<JoinHandle<()>>>,
}

fn read_exact_stream_deadline(
    stream: &mut TcpStream,
    mut dst: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> io::Result<()> {
    while !dst.is_empty() {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "agent auth timeout"));
        }
        match stream.read(dst) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
            Ok(n) => dst = &mut dst[n..],
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn authenticate_agent_stream(
    stream: &mut TcpStream,
    expected_auth_hex: &str,
    stop: &AtomicBool,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_millis(300)))?;
    let deadline = Instant::now() + Duration::from_secs(3);

    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while line.len() < 256 {
        read_exact_stream_deadline(stream, &mut b, deadline, stop)?;
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
    }
    let hello = String::from_utf8_lossy(&line);
    let expected_line = format!("INKAGENT1 {}", expected_auth_hex);
    if !ct_eq(hello.trim().as_bytes(), expected_line.as_bytes()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "AGENT_ERR_BAD_AUTH",
        ));
    }

    let mut pkt_type = [0u8; 1];
    read_exact_stream_deadline(stream, &mut pkt_type, deadline, stop)?;
    if pkt_type[0] == 0x7F {
        let mut lbuf = [0u8; 2];
        read_exact_stream_deadline(stream, &mut lbuf, deadline, stop)?;
        let elen = (u16::from_be_bytes(lbuf) as usize).min(512);
        let mut emsg = vec![0u8; elen];
        read_exact_stream_deadline(stream, &mut emsg, deadline, stop)?;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            String::from_utf8_lossy(&emsg).to_string(),
        ));
    }
    if pkt_type[0] != 0x01 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "AGENT_ERR_BAD_READY",
        ));
    }
    let mut dims = [0u8; 4];
    read_exact_stream_deadline(stream, &mut dims, deadline, stop)?;
    let w = u16::from_be_bytes([dims[0], dims[1]]);
    let h = u16::from_be_bytes([dims[2], dims[3]]);
    if w != GRID_W || h != GRID_H {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "AGENT_ERR_BAD_RESOLUTION: got {}x{}, expected {}x{}",
                w, h, GRID_W, GRID_H
            ),
        ));
    }
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(Duration::from_millis(800)))?;
    Ok(())
}

fn send_lut_on_stream(stream: &mut TcpStream, lut: &[u8; 256]) -> io::Result<()> {
    let mut pkt = [0u8; 257];
    pkt[0] = 0x15; // CMD_LUT
    pkt[1..257].copy_from_slice(lut);
    stream.write_all(&pkt)?;
    stream.flush()
}

/// Read exact bytes from a buffered TCP stream configured with a short 500ms read timeout,
/// respecting an overall body deadline and immediate `stop` cancellation with zero `setsockopt` churn.
fn read_exact_deadline(
    reader: &mut BufReader<TcpStream>,
    mut dst: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> io::Result<()> {
    while !dst.is_empty() {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "agent body timeout"));
        }
        match reader.read(dst) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
            Ok(n) => dst = &mut dst[n..],
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn init_y4_bands() -> [Arc<[u8]>; GRID_TILES_Y as usize] {
    let half_w = (GRID_W as usize) / 2;
    let h = GRID_H as usize;
    let full_white: Arc<[u8]> = Arc::from(vec![0xFFu8; BAND_HEIGHT * half_w]);
    std::array::from_fn(|b| {
        let rows = BAND_HEIGHT.min(h.saturating_sub(b * BAND_HEIGHT));
        if rows == BAND_HEIGHT {
            Arc::clone(&full_white)
        } else {
            Arc::from(vec![0xFFu8; rows * half_w])
        }
    })
}

fn pump_agent_rx(
    rx_stream: TcpStream,
    latest: &Arc<(Mutex<LatestSlot>, Condvar)>,
    counters: &Arc<AgentCounters>,
    stop: &Arc<AtomicBool>,
    y8_canvas: &mut Vec<u8>,
    y4_bands: &mut [Arc<[u8]>; GRID_TILES_Y as usize],
    rle_scratch: &mut Vec<u8>,
    y4_scratch: &mut Vec<u8>,
) {
    let _ = rx_stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut reader = BufReader::with_capacity(65_536, rx_stream);
    let mut pkt = [0u8; 1];
    let mut ts_buf = [0u8; 8];
    let w = GRID_W as usize;
    let half_w = w / 2;
    let h = GRID_H as usize;
    let empty_arc: Arc<[u8]> = Arc::from(&[][..]);
    let solid_white_32: Arc<[u8]> = Arc::from(vec![0xFFu8; BAND_HEIGHT * half_w]);
    let solid_black_32: Arc<[u8]> = Arc::from(vec![0x00u8; BAND_HEIGHT * half_w]);

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match reader.read(&mut pkt) {
            Ok(0) => break,
            Ok(_) => {}
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
        counters.last_rx_ms.store(now_epoch_ms(), Ordering::Relaxed);
        let body_deadline = Instant::now() + Duration::from_secs(5);
        match pkt[0] {
            0x06 => {
                // PKT_PONG (liveness heartbeat reply from InkcastAgent)
                continue;
            }
            0x02 => {
                // Legacy PKT_RGBA: [0x02][tsNs:8B][len:4B][rgba]
                let mut len_buf = [0u8; 4];
                if read_exact_deadline(&mut reader, &mut ts_buf, body_deadline, stop).is_err()
                    || read_exact_deadline(&mut reader, &mut len_buf, body_deadline, stop).is_err()
                {
                    break;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                if len != FRAME_PIXELS * 4 {
                    break;
                }
                let mut rgba = vec![0u8; len];
                if read_exact_deadline(&mut reader, &mut rgba, body_deadline, stop).is_err() {
                    break;
                }
                let data: Arc<[u8]> = Arc::from(rgba);
                counters.rx_frames.fetch_add(1, Ordering::Relaxed);
                counters.rx_wire_bytes.fetch_add((len + 13) as u64, Ordering::Relaxed);
                counters
                    .rx_equiv_rgba_bytes
                    .fetch_add((FRAME_PIXELS * 4) as u64, Ordering::Relaxed);
                let (lock, cv) = &**latest;
                if let Ok(mut g) = lock.lock() {
                    g.seq += 1;
                    g.frame = Some(CapturedFrame {
                        data,
                        bands_y4: None,
                        color_space: FrameColorSpace::Rgba,
                        dirty_band_mask: u64::MAX,
                        captured_at: Instant::now(),
                        seq: g.seq,
                    });
                    cv.notify_all();
                }
            }
            0x03 | 0x04 | 0x05 => {
                // PKT_Y8_DELTA (0x03) / PKT_Y8_RLE_DELTA (0x04) / PKT_Y4_RLE_DELTA (0x05):
                // [pkt][tsNs:8B][bandCount:2B] + per band:
                //   0x03: [bandIdx:2B][rows:2B][raw_y8]
                //   0x04: [bandIdx:2B][rows:2B][encFlag:1B][payLen:4B][payload_y8]
                //   0x05: [bandIdx:2B][rows:2B][encFlag:1B][payLen:4B][payload_y4_packed]
                //   encFlag: 0=raw, 1=PackBits RLE, 2=1B solid fill
                let is_rle_pkt = pkt[0] == 0x04 || pkt[0] == 0x05;
                let is_y4_pkt = pkt[0] == 0x05;
                let mut cnt_buf = [0u8; 2];
                if read_exact_deadline(&mut reader, &mut ts_buf, body_deadline, stop).is_err()
                    || read_exact_deadline(&mut reader, &mut cnt_buf, body_deadline, stop).is_err()
                {
                    break;
                }
                let band_count = u16::from_be_bytes(cnt_buf) as usize;
                if band_count == 0 || band_count > GRID_TILES_Y as usize {
                    break;
                }
                let mut mask: u64 = 0;
                let mut wire_bytes: u64 = 11;
                let mut ok = true;
                for _ in 0..band_count {
                    let mut bhdr = [0u8; 4];
                    if read_exact_deadline(&mut reader, &mut bhdr, body_deadline, stop).is_err() {
                        ok = false;
                        break;
                    }
                    wire_bytes += 4;
                    let band_idx = u16::from_be_bytes([bhdr[0], bhdr[1]]) as usize;
                    let rows = u16::from_be_bytes([bhdr[2], bhdr[3]]) as usize;
                    if band_idx >= GRID_TILES_Y as usize {
                        ok = false;
                        break;
                    }
                    let y0 = band_idx * BAND_HEIGHT;
                    let expected_rows = BAND_HEIGHT.min(h.saturating_sub(y0));
                    if rows != expected_rows || rows == 0 {
                        ok = false;
                        break;
                    }
                    let y8_len = rows * w;
                    let raw_len = if is_y4_pkt { rows * half_w } else { y8_len };

                    if is_rle_pkt {
                        let mut ehdr = [0u8; 5];
                        if read_exact_deadline(&mut reader, &mut ehdr, body_deadline, stop).is_err() {
                            ok = false;
                            break;
                        }
                        wire_bytes += 5;
                        let enc_flag = ehdr[0];
                        let pay_len =
                            u32::from_be_bytes([ehdr[1], ehdr[2], ehdr[3], ehdr[4]]) as usize;
                        if pay_len > raw_len + 1024 {
                            ok = false;
                            break;
                        }
                        wire_bytes += pay_len as u64;
                        if is_y4_pkt {
                            // Zero-copy per-band PackedY4 path (17 KB/band or 0 B for cached solid white/black!)
                            if enc_flag == 2 {
                                if pay_len != 1 {
                                    ok = false;
                                    break;
                                }
                                let mut fill = [0u8; 1];
                                if read_exact_deadline(&mut reader, &mut fill, body_deadline, stop).is_err() {
                                    ok = false;
                                    break;
                                }
                                y4_bands[band_idx] = if rows == BAND_HEIGHT && fill[0] == 0xFF {
                                    Arc::clone(&solid_white_32)
                                } else if rows == BAND_HEIGHT && fill[0] == 0x00 {
                                    Arc::clone(&solid_black_32)
                                } else {
                                    Arc::from(vec![fill[0]; raw_len])
                                };
                            } else if enc_flag == 0 {
                                if pay_len != raw_len {
                                    ok = false;
                                    break;
                                }
                                let mut band_vec = vec![0u8; raw_len];
                                if read_exact_deadline(&mut reader, &mut band_vec, body_deadline, stop).is_err() {
                                    ok = false;
                                    break;
                                }
                                y4_bands[band_idx] = Arc::from(band_vec);
                            } else if enc_flag == 1 {
                                rle_scratch.resize(pay_len, 0);
                                y4_scratch.resize(raw_len, 0);
                                if read_exact_deadline(&mut reader, rle_scratch, body_deadline, stop).is_err()
                                    || decode_agent_rle_into(rle_scratch, y4_scratch).is_err()
                                {
                                    ok = false;
                                    break;
                                }
                                y4_bands[band_idx] = Arc::from(y4_scratch.as_slice());
                            } else if enc_flag == 3 {
                                // encFlag = 3 (LZ4 raw block band from InkcastAgent)
                                rle_scratch.resize(pay_len, 0);
                                if read_exact_deadline(&mut reader, rle_scratch, body_deadline, stop).is_err() {
                                    ok = false;
                                    break;
                                }
                                match decompress_block_exact(rle_scratch, raw_len) {
                                    Ok(dec) => y4_bands[band_idx] = Arc::from(dec),
                                    Err(_) => {
                                        ok = false;
                                        break;
                                    }
                                }
                            } else {
                                ok = false;
                                break;
                            }
                        } else {
                            if y8_canvas.len() != FRAME_PIXELS {
                                y8_canvas.resize(FRAME_PIXELS, 0xFFu8);
                            }
                            let start = y0 * w;
                            let dst = &mut y8_canvas[start..start + y8_len];
                            if enc_flag == 2 {
                                if pay_len != 1 {
                                    ok = false;
                                    break;
                                }
                                let mut fill = [0u8; 1];
                                if read_exact_deadline(&mut reader, &mut fill, body_deadline, stop).is_err() {
                                    ok = false;
                                    break;
                                }
                                dst.fill(fill[0]);
                            } else if enc_flag == 0 {
                                if pay_len != raw_len
                                    || read_exact_deadline(&mut reader, dst, body_deadline, stop).is_err()
                                {
                                    ok = false;
                                    break;
                                }
                            } else if enc_flag == 1 {
                                rle_scratch.resize(pay_len, 0);
                                if read_exact_deadline(&mut reader, rle_scratch, body_deadline, stop).is_err()
                                    || decode_agent_rle_into(rle_scratch, dst).is_err()
                                {
                                    ok = false;
                                    break;
                                }
                            } else {
                                ok = false;
                                break;
                            }
                        }
                    } else {
                        if y8_canvas.len() != FRAME_PIXELS {
                            y8_canvas.resize(FRAME_PIXELS, 0xFFu8);
                        }
                        let start = y0 * w;
                        let dst = &mut y8_canvas[start..start + y8_len];
                        if read_exact_deadline(&mut reader, dst, body_deadline, stop).is_err() {
                            ok = false;
                            break;
                        }
                        wire_bytes += raw_len as u64;
                    }
                    mask |= 1u64 << band_idx;
                }
                if !ok {
                    break;
                }
                counters.rx_frames.fetch_add(1, Ordering::Relaxed);
                counters.rx_wire_bytes.fetch_add(wire_bytes, Ordering::Relaxed);
                counters
                    .rx_equiv_rgba_bytes
                    .fetch_add((FRAME_PIXELS * 4) as u64, Ordering::Relaxed);
                let frame = if is_y4_pkt {
                    CapturedFrame {
                        data: Arc::clone(&empty_arc),
                        bands_y4: Some(y4_bands.clone()),
                        color_space: FrameColorSpace::PackedY4,
                        dirty_band_mask: if band_count == GRID_TILES_Y as usize {
                            u64::MAX
                        } else {
                            mask
                        },
                        captured_at: Instant::now(),
                        seq: 0,
                    }
                } else {
                    CapturedFrame {
                        data: Arc::from(y8_canvas.as_slice()),
                        bands_y4: None,
                        color_space: FrameColorSpace::Y8,
                        dirty_band_mask: if band_count == GRID_TILES_Y as usize {
                            u64::MAX
                        } else {
                            mask
                        },
                        captured_at: Instant::now(),
                        seq: 0,
                    }
                };
                let (lock, cv) = &**latest;
                if let Ok(mut g) = lock.lock() {
                    g.seq += 1;
                    let mut f = frame;
                    f.seq = g.seq;
                    g.frame = Some(f);
                    cv.notify_all();
                }
            }
            _ => break,
        }
    }
}

impl RedroidAgentBackend {
    /// Fail-closed preflight & listener startup for `InkcastAgent`, with continuous background
    /// hot-reconnect support so `inkcast_server` survives `InkcastAgent` restarts cleanly.
    pub fn bind_and_wait(
        listen_addr: &str,
        adb_serial: &str,
        expected_auth_hex: &str,
        accept_timeout: Duration,
    ) -> io::Result<Arc<Self>> {
        Self::bind_and_wait_stoppable(
            listen_addr,
            adb_serial,
            expected_auth_hex,
            accept_timeout,
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub fn bind_and_wait_stoppable(
        listen_addr: &str,
        adb_serial: &str,
        expected_auth_hex: &str,
        accept_timeout: Duration,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Arc<Self>> {
        require_loopback_listener(listen_addr, "agent listener")?;
        let listener = TcpListener::bind(listen_addr)?;
        listener.set_nonblocking(true)?;
        let deadline = Instant::now() + accept_timeout;

        let mut stream = loop {
            if stop.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
            }
            match listener.accept() {
                Ok((mut s, _)) => match authenticate_agent_stream(&mut s, expected_auth_hex, &stop) {
                    Ok(()) => break s,
                    Err(e) => {
                        eprintln!("inkcast-server: rejected unauthorized agent connection: {}", e);
                        if Instant::now() >= deadline {
                            return Err(e);
                        }
                        continue;
                    }
                },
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

        // Start in idle sleep until a Kindle client actually connects (drops idle Redroid CPU from ~270% -> ~1%).
        let desired_sleeping = Arc::new(AtomicBool::new(true));
        let _ = stream.write_all(&[0x12, 1]);
        let _ = stream.flush();

        let first_rx = stream.try_clone()?;
        let active_lut = Arc::new(Mutex::new(*lut_bytes(TonePreset::Reading)));
        let agent_stream = Arc::new(Mutex::new(Some(stream)));
        let counters = Arc::new(AgentCounters::default());
        let latest = Arc::new((
            Mutex::new(LatestSlot {
                frame: None,
                seq: 0,
            }),
            Condvar::new(),
        ));

        let agent_stream_bg = Arc::clone(&agent_stream);
        let active_lut_bg = Arc::clone(&active_lut);
        let latest_bg = Arc::clone(&latest);
        let counters_bg = Arc::clone(&counters);
        let desired_sleeping_bg = Arc::clone(&desired_sleeping);
        let auth_bg = expected_auth_hex.to_string();
        let stop_bg = Arc::clone(&stop);

        // Single owner thread drives current agent RX, then loops accepting hot-reconnecting agents!
        let rx_handle = std::thread::spawn(move || {
            // Lazy-allocate legacy Y8 canvas (saves 1.55 MB in production PackedY4 mode!)
            let mut y8_canvas: Vec<u8> = Vec::new();
            let mut y4_bands = init_y4_bands();
            let mut rle_scratch = Vec::with_capacity((GRID_W as usize / 2) * BAND_HEIGHT + 64);
            let mut y4_scratch = Vec::with_capacity((GRID_W as usize / 2) * BAND_HEIGHT);

            pump_agent_rx(
                first_rx,
                &latest_bg,
                &counters_bg,
                &stop_bg,
                &mut y8_canvas,
                &mut y4_bands,
                &mut rle_scratch,
                &mut y4_scratch,
            );
            if let Ok(mut g) = agent_stream_bg.lock() {
                if let Some(s) = g.take() {
                    let _ = s.shutdown(Shutdown::Both);
                }
            }
            if stop_bg.load(Ordering::Acquire) {
                return;
            }
            eprintln!("inkcast-server: InkcastAgent disconnected; awaiting hot-reconnect...");

            let _ = listener.set_nonblocking(true);
            while !stop_bg.load(Ordering::Acquire) {
                let mut next = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(40));
                        continue;
                    }
                    Err(_) => break,
                };
                if let Err(e) = authenticate_agent_stream(&mut next, &auth_bg, &stop_bg) {
                    eprintln!("inkcast-server: rejected agent reconnect: {}", e);
                    continue;
                }
                if let Ok(lut) = active_lut_bg.lock() {
                    let _ = send_lut_on_stream(&mut next, &lut);
                }
                let sleep_byte = if desired_sleeping_bg.load(Ordering::Acquire) { 1u8 } else { 0u8 };
                let _ = next.write_all(&[0x12, sleep_byte]);
                let _ = next.flush();
                let rx_clone = match next.try_clone() {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                {
                    let mut g = agent_stream_bg.lock().unwrap_or_else(|e| e.into_inner());
                    if stop_bg.load(Ordering::Acquire) {
                        let _ = next.shutdown(Shutdown::Both);
                        break;
                    }
                    *g = Some(next);
                }
                counters_bg.last_rx_ms.store(now_epoch_ms(), Ordering::Relaxed);
                counters_bg.reconnects.fetch_add(1, Ordering::Relaxed);
                eprintln!("inkcast-server: InkcastAgent hot-reconnected cleanly");
                pump_agent_rx(
                    rx_clone,
                    &latest_bg,
                    &counters_bg,
                    &stop_bg,
                    &mut y8_canvas,
                    &mut y4_bands,
                    &mut rle_scratch,
                    &mut y4_scratch,
                );
                if let Ok(mut g) = agent_stream_bg.lock() {
                    if let Some(s) = g.take() {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                }
                if !stop_bg.load(Ordering::Acquire) {
                    eprintln!("inkcast-server: InkcastAgent disconnected; awaiting hot-reconnect...");
                }
            }
        });

        Ok(Arc::new(Self {
            adb_serial: adb_serial.to_string(),
            agent_stream,
            active_lut,
            latest,
            counters,
            desired_sleeping,
            stop_flag: stop,
            home_inflight: Arc::new(AtomicBool::new(false)),
            rx_thread: Mutex::new(Some(rx_handle)),
        }))
    }

    pub fn close_agent_stream(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.wake_waiters();
        if let Ok(mut g) = self.agent_stream.lock() {
            if let Some(s) = g.take() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        if let Ok(mut g) = self.rx_thread.lock() {
            if let Some(h) = g.take() {
                let _ = h.join();
            }
        }
    }

    pub fn last_rx_age_ms(&self) -> u64 {
        let last = self.counters.last_rx_ms.load(Ordering::Relaxed);
        now_epoch_ms().saturating_sub(last)
    }

    /// Close a silent/half-open agent socket without stopping the background reconnect loop.
    pub fn drop_agent_stream_for_reconnect(&self) {
        if let Ok(mut g) = self.agent_stream.lock() {
            if let Some(s) = g.take() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }

    /// Bounded write to InkcastAgent; on timeout/broken-pipe immediately closes the half-open
    /// stream so KPW4 sessions never stall and the reconnect supervisor heals the tunnel cleanly.
    fn write_agent_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        let mut g = self.agent_stream.lock().unwrap_or_else(|e| e.into_inner());
        let res = match g.as_mut() {
            Some(s) => s.write_all(bytes).and_then(|()| s.flush()),
            None => return Err(io::Error::new(io::ErrorKind::NotConnected, "agent closed")),
        };
        if res.is_err() {
            if let Some(s) = g.take() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        res
    }
}

impl AndroidBackend for RedroidAgentBackend {
    fn latest_frame(&self, last_seen_seq: u64) -> Option<CapturedFrame> {
        let (lock, _) = &*self.latest;
        let g = lock.lock().ok()?;
        let f = g.frame.as_ref()?;
        if f.seq > last_seen_seq {
            let mut out = f.clone();
            // If intermediate frames were coalesced while consumer was busy, force safe full-band scan
            if f.seq > last_seen_seq + 1 {
                out.dirty_band_mask = u64::MAX;
            }
            Some(out)
        } else {
            None
        }
    }

    fn wait_for_frame(&self, last_seen_seq: u64, timeout: Duration) -> Option<CapturedFrame> {
        let (lock, cv) = &*self.latest;
        let mut g = lock.lock().ok()?;
        if g.seq <= last_seen_seq {
            let (ng, _) = cv.wait_timeout(g, timeout).ok()?;
            g = ng;
        }
        let f = g.frame.as_ref()?;
        if f.seq > last_seen_seq {
            let mut out = f.clone();
            if f.seq > last_seen_seq + 1 {
                out.dirty_band_mask = u64::MAX;
            }
            Some(out)
        } else {
            None
        }
    }

    fn inject_touch(&self, action: u8, x: u16, y: u16) -> io::Result<()> {
        let mut buf = [0u8; 6];
        buf[0] = 0x10;
        buf[1] = action;
        buf[2..4].copy_from_slice(&x.to_be_bytes());
        buf[4..6].copy_from_slice(&y.to_be_bytes());
        self.write_agent_bytes(&buf)
    }

    fn inject_key(&self, cmd: u8) -> io::Result<()> {
        let keycode: i32 = match cmd {
            1 => 4,  // KEYCODE_BACK
            2 => {
                // Fanqie Kiosk Lock: NEVER exit com.dragon.read to AOSP Launcher; re-focus Fanqie asynchronously
                // so a slow ADB daemon never stalls the KPW4 session event loop (deduped with home_inflight).
                if !self.home_inflight.swap(true, Ordering::AcqRel) {
                    let serial = self.adb_serial.clone();
                    let guard = Arc::clone(&self.home_inflight);
                    std::thread::spawn(move || {
                        let _ = adb_command()
                            .args([
                                "-s",
                                &serial,
                                "shell",
                                "cmd statusbar collapse 2>/dev/null || true; COMP=$(cmd package resolve-activity --brief com.dragon.read 2>/dev/null | tail -n 1); case \"$COMP\" in com.dragon.read/*) ;; *) COMP='com.dragon.read/.pages.splash.SplashActivity' ;; esac; am start -n \"$COMP\" -f 0x10200000 >/dev/null 2>&1 || true",
                            ])
                            .output();
                        guard.store(false, Ordering::Release);
                    });
                }
                return Ok(());
            }
            3 => 24, // KEYCODE_VOLUME_UP
            4 => 25, // KEYCODE_VOLUME_DOWN
            _ => return Ok(()),
        };
        let mut buf = [0u8; 5];
        buf[0] = 0x11;
        buf[1..5].copy_from_slice(&keycode.to_be_bytes());
        self.write_agent_bytes(&buf)
    }

    fn inject_scroll(&self, down: bool) -> io::Result<()> {
        let buf = [0x17u8, if down { 1u8 } else { 0u8 }];
        self.write_agent_bytes(&buf)
    }

    fn inject_utf8_text(&self, text: &str) -> io::Result<()> {
        let b64 = base64_encode(text.as_bytes());
        // Fast path: send CMD_TEXT (0x14) directly over open InkcastAgent tunnel (~5ms vs ~400ms adb fork).
        // Match InkcastAgent.isValidBase64() 8192-byte cap so oversized payloads never get silently dropped.
        if b64.len() <= 8192 {
            let mut pkt = Vec::with_capacity(3 + b64.len());
            pkt.push(0x14);
            pkt.extend_from_slice(&(b64.len() as u16).to_be_bytes());
            pkt.extend_from_slice(b64.as_bytes());
            if self.write_agent_bytes(&pkt).is_ok() {
                return Ok(());
            }
        }
        // Fallback path: briefly switch to AdbIME, broadcast ADB_INPUT_B64, then restore previous IME
        let sh = format!(
            "PREV=$(settings get secure default_input_method 2>/dev/null || true); \
             ime enable com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true; \
             ime set com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true; \
             sleep 0.08; \
             cmd activity broadcast -a ADB_INPUT_B64 --es msg '{}'; \
             RC=$?; \
             if [ -n \"$PREV\" ] && [ \"$PREV\" != \"com.android.adbkeyboard/.AdbIME\" ]; then \
               sleep 0.06; ime set \"$PREV\" >/dev/null 2>&1 || true; \
             fi; \
             exit $RC",
            b64
        );
        let status = adb_command()
            .args(["-s", &self.adb_serial, "shell", &sh])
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
        self.desired_sleeping.store(sleeping, Ordering::Release);
        match self.write_agent_bytes(&[0x12, if sleeping { 1 } else { 0 }]) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn request_force_frame(&self) -> io::Result<()> {
        match self.write_agent_bytes(&[0x13]) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn ping_agent(&self) -> io::Result<()> {
        self.write_agent_bytes(&[0x16])
    }

    fn wake_waiters(&self) {
        let (_, cv) = &*self.latest;
        cv.notify_all();
    }

    fn sync_tone_lut(&self, lut: &[u8; 256]) -> io::Result<()> {
        if let Ok(mut saved) = self.active_lut.lock() {
            *saved = *lut;
        }
        let mut pkt = [0u8; 257];
        pkt[0] = 0x15;
        pkt[1..257].copy_from_slice(lut);
        match self.write_agent_bytes(&pkt) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn adb_serial(&self) -> Option<&str> {
        Some(&self.adb_serial)
    }

    fn agent_metrics(&self) -> AgentMetrics {
        let connected = self
            .agent_stream
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        AgentMetrics {
            connected,
            rx_frames: self.counters.rx_frames.load(Ordering::Relaxed),
            rx_wire_bytes: self.counters.rx_wire_bytes.load(Ordering::Relaxed),
            rx_equiv_rgba_bytes: self.counters.rx_equiv_rgba_bytes.load(Ordering::Relaxed),
            reconnects: self.counters.reconnects.load(Ordering::Relaxed),
        }
    }

    fn backend_name(&self) -> &'static str {
        "redroid-agent"
    }
}

/// Strictly dev/test harness backend (NEVER used in production without explicit dev flag).
pub struct MockFanqieBackend {
    state: Mutex<MockState>,
    cv: Condvar,
}

struct MockState {
    page: u32,
    scroll_y: i32,
    down_y: u16,
    last_move_y: u16,
    dragged: bool,
    seq: u64,
    input_count: u32,
    last_text: String,
    frame: Vec<u8>,
    frame_arc: Arc<[u8]>,
}

impl MockFanqieBackend {
    pub fn new() -> Arc<Self> {
        let mut frame = vec![0u8; FRAME_PIXELS * 4];
        render_synthetic_page(&mut frame, 1, 0, 0, "");
        let frame_arc: Arc<[u8]> = Arc::from(frame.as_slice());
        let st = MockState {
            page: 1,
            scroll_y: 0,
            down_y: 0,
            last_move_y: 0,
            dragged: false,
            seq: 1,
            input_count: 0,
            last_text: String::new(),
            frame,
            frame_arc,
        };
        Arc::new(Self {
            state: Mutex::new(st),
            cv: Condvar::new(),
        })
    }

    pub fn last_injected_text(&self) -> String {
        self.state.lock().unwrap().last_text.clone()
    }

    pub fn current_page(&self) -> u32 {
        self.state.lock().unwrap().page
    }
}

fn mock_glyph_row(c: u8, r: usize) -> u8 {
    match c {
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E][r],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E][r],
        b'2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F][r],
        b'3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E][r],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02][r],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E][r],
        b'6' => [0x0E, 0x10, 0x10, 0x1E, 0x11, 0x11, 0x0E][r],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08][r],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E][r],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E][r],
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11][r],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E][r],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E][r],
        b'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E][r],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F][r],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10][r],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0E][r],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11][r],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E][r],
        b'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C][r],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11][r],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F][r],
        b'M' => [0x11, 0x1B, 0x15, 0x11, 0x11, 0x11, 0x11][r],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11][r],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E][r],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10][r],
        b'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D][r],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11][r],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E][r],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04][r],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E][r],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x0A, 0x0A, 0x04][r],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11][r],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11][r],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04][r],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F][r],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C][r],
        b':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00][r],
        b'/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10][r],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00][r],
        b'#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00][r],
        b'[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E][r],
        b']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E][r],
        b'=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00][r],
        b'+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00][r],
        _ => 0,
    }
}

fn fill_rgba_rect(
    rgba: &mut [u8],
    x0: i32,
    y0: i32,
    rw: i32,
    rh: i32,
    rgb: [u8; 3],
    clip_y0: i32,
    clip_y1: i32,
) {
    let w = GRID_W as i32;
    let h = GRID_H as i32;
    let xa = x0.max(0).min(w);
    let xb = (x0 + rw).max(0).min(w);
    let ya = y0.max(clip_y0).max(0).min(h);
    let yb = (y0 + rh).min(clip_y1).max(0).min(h);
    if xa >= xb || ya >= yb {
        return;
    }
    for y in ya..yb {
        let row_off = (y as usize) * (GRID_W as usize);
        for x in xa..xb {
            let o = (row_off + x as usize) * 4;
            rgba[o] = rgb[0];
            rgba[o + 1] = rgb[1];
            rgba[o + 2] = rgb[2];
        }
    }
}

fn draw_mock_text(
    rgba: &mut [u8],
    x0: i32,
    y0: i32,
    scale: i32,
    text: &str,
    rgb: [u8; 3],
    clip_y0: i32,
    clip_y1: i32,
) {
    let mut cx = x0;
    for ch in text.bytes() {
        let up = ch.to_ascii_uppercase();
        if up != b' ' {
            for r in 0..7 {
                let bits = mock_glyph_row(up, r);
                for c in 0..5 {
                    if (bits & (0x10 >> c)) != 0 {
                        fill_rgba_rect(
                            rgba,
                            cx + (c as i32) * scale,
                            y0 + (r as i32) * scale,
                            scale,
                            scale,
                            rgb,
                            clip_y0,
                            clip_y1,
                        );
                    }
                }
            }
        }
        cx += 6 * scale;
    }
}

fn draw_pseudo_cjk_glyph(
    rgba: &mut [u8],
    gx: i32,
    gy: i32,
    seed: u32,
    ink: [u8; 3],
    clip_y0: i32,
    clip_y1: i32,
) {
    let h1 = 4 + ((seed & 3) as i32) * 2;
    let h2 = 13 + (((seed >> 2) & 3) as i32) * 2;
    let h3 = 22 + (((seed >> 4) & 1) as i32) * 2;
    let v1 = 5 + (((seed >> 5) & 3) as i32) * 2;
    let v2 = 17 + (((seed >> 7) & 3) as i32) * 2;

    fill_rgba_rect(rgba, gx + 2, gy + h1, 22, 3, ink, clip_y0, clip_y1);
    if (seed >> 9) & 1 == 1 {
        fill_rgba_rect(rgba, gx + 4, gy + h2, 18, 3, ink, clip_y0, clip_y1);
    }
    if (seed >> 10) & 3 != 0 {
        fill_rgba_rect(rgba, gx + 1, gy + h3, 24, 3, ink, clip_y0, clip_y1);
    }
    if (seed >> 12) & 1 == 0 {
        fill_rgba_rect(rgba, gx + 12, gy + 2, 3, 23, ink, clip_y0, clip_y1);
        if (seed >> 13) & 1 == 1 {
            fill_rgba_rect(rgba, gx + v1, gy + h1, 3, 14, ink, clip_y0, clip_y1);
            fill_rgba_rect(rgba, gx + v2, gy + h1, 3, 14, ink, clip_y0, clip_y1);
        }
    } else {
        fill_rgba_rect(rgba, gx + v1, gy + 3, 3, 21, ink, clip_y0, clip_y1);
        fill_rgba_rect(rgba, gx + v2, gy + 5, 3, 19, ink, clip_y0, clip_y1);
        fill_rgba_rect(rgba, gx + v1, gy + 11, v2 - v1 + 3, 3, ink, clip_y0, clip_y1);
    }
}

fn render_synthetic_page(rgba: &mut [u8], page: u32, scroll_y: i32, input_count: u32, last_text: &str) {
    let w = GRID_W as i32;
    let h = GRID_H as i32;
    for px in rgba.chunks_exact_mut(4) {
        px[0] = 246;
        px[1] = 240;
        px[2] = 224;
        px[3] = 255;
    }

    let ink = [24u8, 24, 24];
    let muted = [130u8, 128, 122];
    let rule = [180u8, 176, 168];
    let bubble_bg = [176u8, 174, 170];
    let chapter = (page.saturating_sub(1) / 5) + 1;

    let hdr_left = "INKCAST  FANQIE MOCK";
    let hdr_right = format!("CH.{:02}  P.{:03}", chapter, page);
    draw_mock_text(rgba, 64, 34, 3, hdr_left, muted, 0, h);
    draw_mock_text(rgba, w - 64 - (hdr_right.len() as i32) * 18, 34, 3, &hdr_right, muted, 0, h);
    fill_rgba_rect(rgba, 64, 80, w - 128, 2, rule, 0, h);

    let body_top = 96;
    let body_bot = 1352;
    let mut y = 120 - scroll_y;

    if input_count > 0 {
        fill_rgba_rect(rgba, 64, y, w - 128, 64, [222, 218, 208], body_top, body_bot);
        fill_rgba_rect(rgba, 64, y, w - 128, 3, ink, body_top, body_bot);
        fill_rgba_rect(rgba, 64, y + 61, w - 128, 3, ink, body_top, body_bot);
        let ascii_preview: String = last_text
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == ' ' || *c == '-' || *c == '.')
            .take(18)
            .collect();
        let msg = if ascii_preview.trim().is_empty() {
            format!("WEB INPUT #{}  UTF8={}B", input_count, last_text.len())
        } else {
            format!("WEB INPUT #{}  {}", input_count, ascii_preview.trim())
        };
        draw_mock_text(rgba, 88, y + 21, 3, &msg, ink, body_top, body_bot);
        y += 88;
    }

    if (page - 1) % 5 == 0 {
        let ch_title = format!("CHAPTER {:02}", chapter);
        draw_mock_text(rgba, 68, y, 5, &ch_title, ink, body_top, body_bot);
        y += 56;
        let subtitle = format!("PAGE {:03}  E-INK OFFLOAD DEMO", page);
        draw_mock_text(rgba, 68, y, 3, &subtitle, muted, body_top, body_bot);
        y += 42;
        fill_rgba_rect(rgba, 68, y, 220, 4, ink, body_top, body_bot);
        y += 28;

        let card_x = 68;
        let card_w = w - 136;
        let card_h = 148;
        for dy in 0..card_h {
            let py = y + dy;
            if py < body_top || py >= body_bot {
                continue;
            }
            for dx in 0..card_w {
                let px = card_x + dx;
                let grad = ((dx * 140) / card_w + (dy * 60) / card_h + ((chapter as i32 * 29) & 31))
                    .clamp(36, 226) as u8;
                let o = ((py as usize) * (GRID_W as usize) + (px as usize)) * 4;
                rgba[o] = grad;
                rgba[o + 1] = grad;
                rgba[o + 2] = grad;
            }
        }
        fill_rgba_rect(rgba, card_x, y, card_w, 3, ink, body_top, body_bot);
        fill_rgba_rect(rgba, card_x, y + card_h - 3, card_w, 3, ink, body_top, body_bot);
        draw_mock_text(rgba, card_x + 28, y + 32, 3, "Y4 BLUE-NOISE DITHER", [250, 250, 250], body_top, body_bot);
        draw_mock_text(rgba, card_x + 28, y + 76, 3, "DRAG TO SCROLL A2 + GL16", [20, 20, 20], body_top, body_bot);
        y += card_h + 36;
    }

    let page_seed = page.wrapping_mul(2654435761);
    let mut para_idx = 0u32;
    while y < body_bot + 600 && para_idx < 14 {
        let pseed = page_seed.wrapping_add(para_idx.wrapping_mul(0x9E37_79B9));
        let lines_in_para = 2 + ((pseed >> 3) % 3) as i32;
        for line in 0..lines_in_para {
            let indent = if line == 0 { 2 } else { 0 };
            let max_cols = if line + 1 == lines_in_para {
                12 + ((pseed.wrapping_add(line as u32 * 13)) % 12) as i32
            } else {
                25
            };
            if y + 30 >= body_top && y < body_bot {
                for col in indent..max_cols {
                    let gx = 68 + col * 36;
                    let gseed = pseed
                        .wrapping_mul(1664525)
                        .wrapping_add((line as u32).wrapping_mul(1013904223))
                        .wrapping_add((col as u32).wrapping_mul(2246822519));
                    draw_pseudo_cjk_glyph(rgba, gx, y, gseed, ink, body_top, body_bot);
                }
                if line + 1 == lines_in_para && para_idx % 2 == 0 {
                    let bx = (68 + max_cols * 36 + 12).min(w - 110);
                    fill_rgba_rect(rgba, bx, y + 2, 54, 24, bubble_bg, body_top, body_bot);
                    let cnt = 8 + ((pseed >> 11) % 88);
                    draw_mock_text(rgba, bx + 8, y + 7, 2, &format!("{:02}", cnt), [40, 40, 40], body_top, body_bot);
                }
            }
            y += 52;
        }
        y += 26;
        para_idx += 1;
    }

    fill_rgba_rect(rgba, 64, 1364, w - 128, 2, rule, 0, h);
    let prog_w = (((page % 100).max(1) as i32) * (w - 128)) / 100;
    fill_rgba_rect(rgba, 64, 1362, prog_w, 6, ink, 0, h);

    let foot_l = format!("PAGE {:03}", page);
    let foot_c = "TAP LEFT/RIGHT OR DRAG";
    let foot_r = "KPW4 300DPI";
    draw_mock_text(rgba, 64, 1388, 3, &foot_l, muted, 0, h);
    draw_mock_text(rgba, (w - (foot_c.len() as i32) * 18) / 2, 1388, 3, foot_c, muted, 0, h);
    draw_mock_text(rgba, w - 64 - (foot_r.len() as i32) * 18, 1388, 3, foot_r, muted, 0, h);
}

impl AndroidBackend for MockFanqieBackend {
    fn latest_frame(&self, last_seen_seq: u64) -> Option<CapturedFrame> {
        let g = self.state.lock().unwrap();
        if g.seq > last_seen_seq {
            Some(CapturedFrame {
                data: Arc::clone(&g.frame_arc),
                bands_y4: None,
                color_space: FrameColorSpace::Rgba,
                dirty_band_mask: u64::MAX,
                captured_at: Instant::now(),
                seq: g.seq,
            })
        } else {
            None
        }
    }

    fn wait_for_frame(&self, last_seen_seq: u64, timeout: Duration) -> Option<CapturedFrame> {
        let mut g = self.state.lock().unwrap();
        if g.seq <= last_seen_seq {
            let (ng, _) = self.cv.wait_timeout(g, timeout).unwrap();
            g = ng;
        }
        if g.seq > last_seen_seq {
            Some(CapturedFrame {
                data: Arc::clone(&g.frame_arc),
                bands_y4: None,
                color_space: FrameColorSpace::Rgba,
                dirty_band_mask: u64::MAX,
                captured_at: Instant::now(),
                seq: g.seq,
            })
        } else {
            None
        }
    }

    fn wake_waiters(&self) {
        self.cv.notify_all();
    }

    fn inject_touch(&self, action: u8, x: u16, y: u16) -> io::Result<()> {
        let mut g = self.state.lock().unwrap();
        match action {
            0 => {
                g.down_y = y;
                g.last_move_y = y;
                g.dragged = false;
            }
            1 => {
                let dy_total = (y as i32 - g.down_y as i32).abs();
                if dy_total > 18 {
                    g.dragged = true;
                }
                let dy = y as i32 - g.last_move_y as i32;
                if dy.abs() >= 12 {
                    g.scroll_y = (g.scroll_y - dy).clamp(0, 600);
                    g.last_move_y = y;
                    let (p, sy, ic, txt) = (g.page, g.scroll_y, g.input_count, g.last_text.clone());
                    render_synthetic_page(&mut g.frame, p, sy, ic, &txt);
                    g.frame_arc = Arc::from(g.frame.as_slice());
                    g.seq += 1;
                    self.cv.notify_all();
                }
            }
            2 => {
                if !g.dragged {
                    if x < 340 {
                        if g.page > 1 {
                            g.page -= 1;
                        }
                        g.scroll_y = 0;
                    } else {
                        g.page += 1;
                        g.scroll_y = 0;
                    }
                    let (p, sy, ic, txt) = (g.page, g.scroll_y, g.input_count, g.last_text.clone());
                    render_synthetic_page(&mut g.frame, p, sy, ic, &txt);
                    g.frame_arc = Arc::from(g.frame.as_slice());
                    g.seq += 1;
                    self.cv.notify_all();
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn inject_key(&self, cmd: u8) -> io::Result<()> {
        let mut g = self.state.lock().unwrap();
        let changed = match cmd {
            1 | 3 if g.page > 1 => {
                g.page -= 1;
                g.scroll_y = 0;
                true
            }
            2 => {
                g.page = 1;
                g.scroll_y = 0;
                true
            }
            4 => {
                g.page += 1;
                g.scroll_y = 0;
                true
            }
            _ => false,
        };
        if changed {
            let (p, sy, ic, txt) = (g.page, g.scroll_y, g.input_count, g.last_text.clone());
            render_synthetic_page(&mut g.frame, p, sy, ic, &txt);
            g.frame_arc = Arc::from(g.frame.as_slice());
            g.seq += 1;
            self.cv.notify_all();
        }
        Ok(())
    }

    fn inject_utf8_text(&self, text: &str) -> io::Result<()> {
        let mut g = self.state.lock().unwrap();
        g.last_text = text.to_string();
        g.input_count += 1;
        let (p, sy, ic, txt) = (g.page, g.scroll_y, g.input_count, g.last_text.clone());
        render_synthetic_page(&mut g.frame, p, sy, ic, &txt);
        g.frame_arc = Arc::from(g.frame.as_slice());
        g.seq += 1;
        self.cv.notify_all();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_rle_decode_literals_and_runs_and_bounds() {
        // 4 literals [1,2,3,4], run of 5 x 0xFF, run of 130 x 0xE2
        let enc = [3u8, 1, 2, 3, 4, 0x80 | 2, 0xFF, 0x80 | 127, 0xE2];
        let mut out = vec![0u8; 4 + 5 + 130];
        decode_agent_rle_into(&enc, &mut out).unwrap();
        assert_eq!(&out[0..4], &[1, 2, 3, 4]);
        assert!(out[4..9].iter().all(|&b| b == 0xFF));
        assert!(out[9..].iter().all(|&b| b == 0xE2));

        // Overflow rejected
        let mut tiny = vec![0u8; 5];
        assert!(decode_agent_rle_into(&enc, &mut tiny).is_err());
    }

    #[test]
    fn expand_y4_packed_nibbles_exact() {
        let packed = [0x0Fu8, 0xA5, 0xFF, 0x00];
        let mut y8 = [0u8; 8];
        expand_y4_packed_into(&packed, &mut y8).unwrap();
        assert_eq!(y8, [0x00, 0xFF, 0xAA, 0x55, 0xFF, 0xFF, 0x00, 0x00]);
        assert!(expand_y4_packed_into(&packed, &mut [0u8; 7]).is_err());
    }
}
