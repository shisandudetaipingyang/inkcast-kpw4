use crate::auth::{
    compute_client_auth_hmac, compute_server_welcome_hmac, ct_eq, derive_session_keys, fill_csprng,
    AuthRateLimiter, Token,
};
use crate::backend::{AndroidBackend, CapturedFrame, FrameColorSpace};
use crate::lut_v1::LUT_V1_VERSION;
use crate::pipeline::{lut_bytes, FramePipeline, TonePreset};
use crate::proto::{
    AuthPayload, ChallengePayload, FrameAckPayload, Header, HelloPayload, KeyCmdPayload,
    KeyframeReqPayload, MsgType, ProtoError, SessionCodec, SessionRx, TouchEventPayload,
    WelcomePayload, WelcomeStatus, CAP_COMPACT_CODEC, CAP_SCROLL_NAV, FLAG_KEYFRAME,
    FLAG_SCROLL_NAV, GRID_H, GRID_W, HEADER_SIZE, MAX_PAYLOAD_LEN, SESSION_MAC_SIZE,
};
use crate::scheduler::{CreditState, EpdcScheduler, RefreshProfile};

use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Shared live reading-optimization configuration controlled directly in-process by the
/// standalone compiled desktop server application (`inkcast-app`) and reflected immediately
/// across active KPW4 client sessions.
pub struct LiveSessionConfig {
    pub profile: AtomicU8,
    pub tone_preset: AtomicU8,
    pub anti_flicker: AtomicBool,
    pub ultra_lite_y1: AtomicBool,
    pub version: AtomicU64,
    pub gc16_epoch: AtomicU64,
}

impl LiveSessionConfig {
    pub fn new(profile: RefreshProfile) -> Self {
        Self {
            profile: AtomicU8::new(profile as u8),
            tone_preset: AtomicU8::new(TonePreset::Reading as u8),
            anti_flicker: AtomicBool::new(true),
            ultra_lite_y1: AtomicBool::new(false),
            version: AtomicU64::new(1),
            gc16_epoch: AtomicU64::new(0),
        }
    }

    pub fn set_profile(&self, p: RefreshProfile) {
        self.profile.store(p as u8, Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn set_tone_preset(&self, t: TonePreset) {
        self.tone_preset.store(t as u8, Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn set_anti_flicker(&self, on: bool) {
        self.anti_flicker.store(on, Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn set_ultra_lite_y1(&self, on: bool) {
        self.ultra_lite_y1.store(on, Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn trigger_gc16(&self) {
        self.gc16_epoch.fetch_add(1, Ordering::Release);
        self.version.fetch_add(1, Ordering::Release);
    }
}

const TELE_RING_CAP: usize = 256;

/// O(1) constant-memory fixed-size ring buffer for latency telemetry (eliminates 24/7 Vec growth).
#[derive(Clone, Debug)]
pub struct SampleRing {
    buf: [u32; TELE_RING_CAP],
    len: usize,
    head: usize,
}

impl Default for SampleRing {
    fn default() -> Self {
        Self {
            buf: [0u32; TELE_RING_CAP],
            len: 0,
            head: 0,
        }
    }
}

impl SampleRing {
    #[inline]
    pub fn push(&mut self, v: u32) {
        self.buf[self.head] = v;
        self.head = (self.head + 1) % TELE_RING_CAP;
        if self.len < TELE_RING_CAP {
            self.len += 1;
        }
    }

    pub fn as_slice(&self) -> &[u32] {
        &self.buf[..self.len]
    }

    /// Return up to `max_n` most recent samples in chronological order (oldest -> newest).
    pub fn recent(&self, max_n: usize) -> Vec<u32> {
        let count = self.len.min(max_n);
        let mut out = Vec::with_capacity(count);
        if count == 0 {
            return out;
        }
        let start = (self.head + TELE_RING_CAP - count) % TELE_RING_CAP;
        for i in 0..count {
            out.push(self.buf[(start + i) % TELE_RING_CAP]);
        }
        out
    }
}

#[derive(Default, Clone, Debug)]
pub struct Telemetry {
    pub frames_sent: u64,
    pub bytes_sent: u64,
    pub throttled_frames: u64,
    pub tap_coalesced_frames: u64,
    pub enc_us_samples: SampleRing,
    pub cli_dec_us_samples: SampleRing,
    pub epdc_us_samples: SampleRing,
}

impl Telemetry {
    pub fn percentile(samples: &[u32], pct: usize) -> u32 {
        if samples.is_empty() {
            return 0;
        }
        let mut s = samples.to_vec();
        s.sort_unstable();
        let idx = ((s.len() - 1) * pct) / 100;
        s[idx]
    }
}

fn now_unix_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

fn maybe_sleep_backend(backend: &Arc<dyn AndroidBackend>, active_clients: &Option<Arc<AtomicUsize>>) {
    let is_last = active_clients
        .as_ref()
        .map(|ac| ac.load(Ordering::Acquire) <= 1)
        .unwrap_or(true);
    if is_last {
        let _ = backend.set_sleeping(true);
    }
}

fn finish_session(
    backend: &Arc<dyn AndroidBackend>,
    active_clients: &Option<Arc<AtomicUsize>>,
    telemetry_out: &Option<Arc<Mutex<Telemetry>>>,
    tele: &Telemetry,
) {
    maybe_sleep_backend(backend, active_clients);
    if let Some(ref out) = telemetry_out {
        *out.lock().unwrap_or_else(|e| e.into_inner()) = tele.clone();
    }
}

fn read_exact_deadline_plain(
    stream: &mut TcpStream,
    mut dst: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    while !dst.is_empty() {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "handshake deadline"));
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

fn read_wire_frame(
    stream: &mut TcpStream,
    authenticated: bool,
    max_payload: usize,
    deadline: Instant,
) -> Result<Vec<u8>, (io::Error, Option<ProtoError>)> {
    let mut hdr_buf = [0u8; HEADER_SIZE];
    if let Err(e) = read_exact_deadline_plain(stream, &mut hdr_buf, deadline) {
        return Err((e, None));
    }
    let hdr = match Header::decode(&hdr_buf) {
        Ok(h) => h,
        Err(pe) => {
            return Err((
                io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", pe)),
                Some(pe),
            ));
        }
    };
    if (hdr.payload_len as usize) > max_payload {
        return Err((
            io::Error::new(io::ErrorKind::InvalidData, "handshake payload exceeds cap"),
            Some(ProtoError::PayloadTooLarge),
        ));
    }
    let extra = (hdr.payload_len as usize) + if authenticated { SESSION_MAC_SIZE } else { 0 };
    if extra > max_payload + SESSION_MAC_SIZE {
        return Err((
            io::Error::new(io::ErrorKind::InvalidData, "oversized frame"),
            Some(ProtoError::PayloadTooLarge),
        ));
    }
    let mut wire = Vec::with_capacity(HEADER_SIZE + extra);
    wire.extend_from_slice(&hdr_buf);
    wire.resize(HEADER_SIZE + extra, 0);
    if let Err(e) = read_exact_deadline_plain(stream, &mut wire[HEADER_SIZE..], deadline) {
        return Err((e, None));
    }
    Ok(wire)
}

/// Zero-allocation buffered reader for authenticated client control messages (`TouchEvent`, `FrameAck`,
/// `KeyCmd`, `KeyframeReq`, `Ping`, `Pong`). Uses a single 500ms socket timeout so it wakes immediately
/// on incoming packets with zero `fcntl`/`set_nonblocking` toggling and exits cleanly on `stop`.
fn read_wire_frame_buf_stoppable(
    reader: &mut BufReader<TcpStream>,
    wire_buf: &mut Vec<u8>,
    local_stop: &AtomicBool,
    global_stop: Option<&AtomicBool>,
) -> io::Result<bool> {
    let is_stopped = || {
        local_stop.load(Ordering::Acquire)
            || global_stop.map(|s| s.load(Ordering::Relaxed)).unwrap_or(false)
    };

    wire_buf.resize(HEADER_SIZE, 0);
    let mut got = 0usize;
    while got < HEADER_SIZE {
        if is_stopped() {
            return Ok(false);
        }
        match reader.read(&mut wire_buf[got..HEADER_SIZE]) {
            Ok(0) => {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
            }
            Ok(n) => got += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                if got == 0 {
                    continue;
                }
                // Partial header timed out after 500ms -> allow up to 3s total via strict deadline
                let deadline = Instant::now() + Duration::from_secs(3);
                while got < HEADER_SIZE {
                    if is_stopped() {
                        return Ok(false);
                    }
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "partial header timeout"));
                    }
                    match reader.read(&mut wire_buf[got..HEADER_SIZE]) {
                        Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
                        Ok(n) => got += n,
                        Err(ref e2) if e2.kind() == io::ErrorKind::Interrupted => continue,
                        Err(ref e2)
                            if e2.kind() == io::ErrorKind::WouldBlock
                                || e2.kind() == io::ErrorKind::TimedOut =>
                        {
                            continue;
                        }
                        Err(e2) => return Err(e2),
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }

    let hdr = Header::decode(&wire_buf[..HEADER_SIZE])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
    // C2S control frames (TouchEvent=12B, FrameAck=16B, KeyCmd=4B, KeyframeReq=4B, Ping/Pong=8B)
    // never exceed 256B; reject oversized C2S payloads before allocating!
    const MAX_C2S_PAYLOAD: usize = 256;
    if (hdr.payload_len as usize) > MAX_C2S_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized c2s frame"));
    }
    let extra = (hdr.payload_len as usize) + SESSION_MAC_SIZE;
    if extra > MAX_PAYLOAD_LEN + SESSION_MAC_SIZE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized frame"));
    }
    let total = HEADER_SIZE + extra;
    wire_buf.resize(total, 0);
    let mut pos = HEADER_SIZE;
    let body_deadline = Instant::now() + Duration::from_secs(3);
    while pos < total {
        if is_stopped() {
            return Ok(false);
        }
        if Instant::now() >= body_deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "partial body timeout"));
        }
        match reader.read(&mut wire_buf[pos..total]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
            Ok(n) => pos += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

struct SessionShared {
    sched: EpdcScheduler,
    force_keyframe: bool,
    force_gc16: bool,
    invalidate_pipeline: bool,
    pending_tone: Option<TonePreset>,
    pending_pongs: Vec<[u8; 8]>,
    cli_dec_samples: Vec<u32>,
    epdc_samples: Vec<u32>,
    last_rx_at: Instant,
    rx_closed: bool,
    rx_err: Option<io::Error>,
}

struct RxThreadGuard {
    local_stop: Arc<AtomicBool>,
    stream: TcpStream,
    handle: Option<JoinHandle<()>>,
}

impl Drop for RxThreadGuard {
    fn drop(&mut self) {
        self.local_stop.store(true, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Both);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub fn handle_client_session(
    stream: TcpStream,
    peer_ip: String,
    token: Token,
    web_port: u16,
    profile: RefreshProfile,
    backend: Arc<dyn AndroidBackend>,
    rate_limiter: Arc<Mutex<AuthRateLimiter>>,
    telemetry_out: Option<Arc<Mutex<Telemetry>>>,
) -> io::Result<()> {
    handle_client_session_with_config(
        stream,
        peer_ip,
        token,
        web_port,
        profile,
        backend,
        rate_limiter,
        telemetry_out,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn handle_client_session_with_config(
    stream: TcpStream,
    peer_ip: String,
    token: Token,
    web_port: u16,
    profile: RefreshProfile,
    backend: Arc<dyn AndroidBackend>,
    rate_limiter: Arc<Mutex<AuthRateLimiter>>,
    telemetry_out: Option<Arc<Mutex<Telemetry>>>,
    live_cfg: Option<Arc<LiveSessionConfig>>,
) -> io::Result<()> {
    handle_client_session_managed(
        stream,
        peer_ip,
        token,
        web_port,
        profile,
        backend,
        rate_limiter,
        telemetry_out,
        live_cfg,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn handle_client_session_managed(
    mut stream: TcpStream,
    peer_ip: String,
    token: Token,
    web_port: u16,
    profile: RefreshProfile,
    backend: Arc<dyn AndroidBackend>,
    rate_limiter: Arc<Mutex<AuthRateLimiter>>,
    telemetry_out: Option<Arc<Mutex<Telemetry>>>,
    live_cfg: Option<Arc<LiveSessionConfig>>,
    active_clients: Option<Arc<AtomicUsize>>,
    stop: Option<Arc<AtomicBool>>,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_secs(4)))?;
    let hs_deadline = Instant::now() + Duration::from_secs(5);

    let now_s = now_unix_sec();
    {
        let rl = rate_limiter.lock().unwrap_or_else(|e| e.into_inner());
        if !rl.allow(&peer_ip, now_s) {
            let mut codec = SessionCodec::new_unauthenticated();
            let w = WelcomePayload {
                status: WelcomeStatus::RateLimited,
                web_port: 0,
                server_hmac: [0u8; 32],
            };
            if let Ok(frame) = codec.encode_frame(MsgType::Welcome, 0, &w.encode()) {
                let _ = stream.write_all(&frame);
                let _ = stream.flush();
            }
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "rate limited"));
        }
    }

    let mut codec = SessionCodec::new_unauthenticated();

    // 1. Expect MSG_HELLO (strict 24B max payload + 5s total handshake deadline -> anti-Slowloris)
    let hello_wire = match read_wire_frame(&mut stream, false, 24, hs_deadline) {
        Ok(w) => w,
        Err((e, Some(ProtoError::BadVersion))) => {
            let w = WelcomePayload {
                status: WelcomeStatus::VerMismatch,
                web_port: 0,
                server_hmac: [0u8; 32],
            };
            if let Ok(frame) = codec.encode_frame(MsgType::Welcome, 0, &w.encode()) {
                let _ = stream.write_all(&frame);
                let _ = stream.flush();
            }
            return Err(e);
        }
        Err((e, _)) => return Err(e),
    };
    let (h_hdr, h_pay) = codec
        .decode_frame(&hello_wire)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
    if h_hdr.msg_type != MsgType::Hello {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected HELLO"));
    }
    let hello = HelloPayload::decode(&h_pay)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
    if hello.panel_w != GRID_W || hello.panel_h != GRID_H {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "panel size mismatch"));
    }

    // 2. Send MSG_CHALLENGE with CSPRNG server_nonce
    let client_supports_compact = (hello.caps & CAP_COMPACT_CODEC) != 0;
    let client_supports_scroll_nav = (hello.caps & CAP_SCROLL_NAV) != 0;
    let mut server_nonce = [0u8; 16];
    fill_csprng(&mut server_nonce)?;
    let challenge = ChallengePayload {
        server_nonce,
        server_caps: 0x0000_001F,
        lut_ver: LUT_V1_VERSION as u16,
    };
    let chal_bytes = challenge.encode();
    let chal_wire = codec
        .encode_frame(MsgType::Challenge, 0, &chal_bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
    stream.write_all(&chal_wire)?;
    stream.flush()?;

    // 3. Expect MSG_AUTH & verify client_hmac in constant time (strict 32B max payload + 5s total deadline)
    let auth_wire = read_wire_frame(&mut stream, false, 32, hs_deadline).map_err(|(e, _)| e)?;
    let (a_hdr, a_pay) = codec
        .decode_frame(&auth_wire)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
    if a_hdr.msg_type != MsgType::Auth {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected AUTH"));
    }
    let auth = AuthPayload::decode(&a_pay)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
    let expected_client_hmac = compute_client_auth_hmac(&token, &hello.client_nonce, &server_nonce);
    if !ct_eq(&auth.client_hmac, &expected_client_hmac) {
        rate_limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_failure(&peer_ip, now_unix_sec());
        let w = WelcomePayload {
            status: WelcomeStatus::BadAuth,
            web_port: 0,
            server_hmac: [0u8; 32],
        };
        if let Ok(frame) = codec.encode_frame(MsgType::Welcome, 0, &w.encode()) {
            let _ = stream.write_all(&frame);
            let _ = stream.flush();
        }
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "bad auth hmac"));
    }

    rate_limiter
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reset(&peer_ip);

    // 4. Send MSG_WELCOME & activate directional precomputed HMAC-SHA256 session keys
    let server_hmac = compute_server_welcome_hmac(&token, &server_nonce, &hello.client_nonce);
    let welcome = WelcomePayload {
        status: WelcomeStatus::Ok,
        web_port,
        server_hmac,
    };
    let wel_wire = codec
        .encode_frame(MsgType::Welcome, 0, &welcome.encode())
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
    stream.write_all(&wel_wire)?;
    stream.flush()?;

    let hello_arr: [u8; 24] = hello.encode();
    let keys = derive_session_keys(&token, &hello_arr, &chal_bytes);
    codec.enable_session_mac(keys.s2c, keys.c2s);
    let (mut tx_codec, rx_codec) = codec.split();

    let _ = backend.set_sleeping(false);

    let init_tone = live_cfg
        .as_ref()
        .map(|c| TonePreset::from_u8(c.tone_preset.load(Ordering::Relaxed)))
        .unwrap_or(TonePreset::Reading);
    let init_profile = live_cfg
        .as_ref()
        .map(|c| RefreshProfile::from_u8(c.profile.load(Ordering::Relaxed)))
        .unwrap_or(profile);
    let mut pipeline = FramePipeline::new();
    pipeline.set_tone_preset(init_tone);
    let _ = backend.sync_tone_lut(lut_bytes(init_tone));

    let mut init_sched = EpdcScheduler::new(init_profile);
    if let Some(ref c) = live_cfg {
        init_sched.anti_flicker = c.anti_flicker.load(Ordering::Relaxed);
        init_sched.ultra_lite_y1 = c.ultra_lite_y1.load(Ordering::Relaxed);
    }

    let shared = Arc::new((
        Mutex::new(SessionShared {
            sched: init_sched,
            force_keyframe: true,
            force_gc16: false,
            invalidate_pipeline: false,
            pending_tone: None,
            pending_pongs: Vec::with_capacity(4),
            cli_dec_samples: Vec::with_capacity(16),
            epdc_samples: Vec::with_capacity(16),
            last_rx_at: Instant::now(),
            rx_closed: false,
            rx_err: None,
        }),
        Condvar::new(),
    ));

    // Spawn dedicated full-duplex blocking RX reader thread:
    // - <0.1ms touch-to-Android injection (never stalled by wait_for_frame or TCP frame writes!)
    // - <0.05ms Condvar wakeup on FrameAck / KeyframeReq / Ping (eliminates 2ms/35ms polling jitter!)
    let local_stop = Arc::new(AtomicBool::new(false));
    let rx_stream = stream.try_clone()?;
    let shutdown_clone = stream.try_clone()?;
    let rx_handle = spawn_rx_thread(
        rx_stream,
        rx_codec,
        peer_ip,
        Arc::clone(&backend),
        Arc::clone(&rate_limiter),
        live_cfg.clone(),
        Arc::clone(&shared),
        Arc::clone(&local_stop),
        stop.clone(),
    );
    let _rx_guard = RxThreadGuard {
        local_stop: Arc::clone(&local_stop),
        stream: shutdown_clone,
        handle: Some(rx_handle),
    };

    let mut seen_cfg_ver = live_cfg
        .as_ref()
        .map(|c| c.version.load(Ordering::Acquire))
        .unwrap_or(0);
    let mut seen_gc16_epoch = live_cfg
        .as_ref()
        .map(|c| c.gc16_epoch.load(Ordering::Acquire))
        .unwrap_or(0);
    let mut last_frame_seq = 0u64;
    let mut last_sent_frame: Option<CapturedFrame> = None;
    let mut pending_tap_frame: Option<CapturedFrame> = None;
    let mut pending_tap_mask: u64 = 0;
    let mut deferred_throttled_mask: u64 = 0;
    let mut wire_buf: Vec<u8> = Vec::with_capacity(131_072);
    let mut tele = Telemetry::default();
    let mut last_idle_ping_at = Instant::now();

    loop {
        if stop
            .as_ref()
            .map(|s| s.load(Ordering::Relaxed))
            .unwrap_or(false)
        {
            finish_session(&backend, &active_clients, &telemetry_out, &tele);
            return Ok(());
        }

        // 0. Pull RX-thread updates & apply live in-process settings under one brief lock
        let (
            pongs_to_send,
            rx_closed,
            rx_err,
            credit_state,
            last_rx_at,
            in_flight,
            settle_now,
            tap_flush_now,
            force_keyframe,
            force_gc16,
            active_hint,
        ) = {
            let (lock, cv) = &*shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());

            // Drain RX telemetry samples
            for v in st.cli_dec_samples.drain(..) {
                tele.cli_dec_us_samples.push(v);
            }
            for v in st.epdc_samples.drain(..) {
                tele.epdc_us_samples.push(v);
            }
            if st.invalidate_pipeline {
                pipeline.invalidate();
                st.invalidate_pipeline = false;
            }
            if let Some(tone) = st.pending_tone.take() {
                if pipeline.tone_preset() != tone {
                    pipeline.set_tone_preset(tone);
                    if last_sent_frame
                        .as_ref()
                        .map(|f| {
                            f.color_space == FrameColorSpace::MappedY8
                                || f.color_space == FrameColorSpace::PackedY4
                        })
                        .unwrap_or(false)
                    {
                        last_sent_frame = None;
                    }
                }
            }

            // Apply live desktop app settings
            if let Some(ref c) = live_cfg {
                let ver = c.version.load(Ordering::Acquire);
                if ver != seen_cfg_ver {
                    seen_cfg_ver = ver;
                    st.sched.profile = RefreshProfile::from_u8(c.profile.load(Ordering::Relaxed));
                    st.sched.anti_flicker = c.anti_flicker.load(Ordering::Relaxed);
                    let next_y1 = c.ultra_lite_y1.load(Ordering::Relaxed);
                    if st.sched.ultra_lite_y1 != next_y1 {
                        st.sched.ultra_lite_y1 = next_y1;
                        st.force_keyframe = true;
                    }
                    let next_tone = TonePreset::from_u8(c.tone_preset.load(Ordering::Relaxed));
                    if pipeline.tone_preset() != next_tone {
                        pipeline.set_tone_preset(next_tone);
                        let _ = backend.sync_tone_lut(lut_bytes(next_tone));
                        if last_sent_frame
                            .as_ref()
                            .map(|f| {
                                f.color_space == FrameColorSpace::MappedY8
                                    || f.color_space == FrameColorSpace::PackedY4
                            })
                            .unwrap_or(false)
                        {
                            last_sent_frame = None;
                        }
                        st.force_keyframe = true;
                    }
                    let ep = c.gc16_epoch.load(Ordering::Acquire);
                    if ep != seen_gc16_epoch {
                        seen_gc16_epoch = ep;
                        st.force_gc16 = true;
                        st.force_keyframe = true;
                    }
                }
            }

            let pongs = std::mem::take(&mut st.pending_pongs);
            if st.rx_closed {
                (
                    pongs,
                    true,
                    st.rx_err.take(),
                    CreditState::Ready,
                    st.last_rx_at,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                )
            } else if !pongs.is_empty() {
                (
                    pongs,
                    false,
                    None,
                    CreditState::Busy,
                    st.last_rx_at,
                    st.sched.in_flight,
                    false,
                    false,
                    st.force_keyframe,
                    st.force_gc16,
                    true,
                )
            } else {
                let now = Instant::now();
                let cs = st.sched.check_credit(now);
                if cs == CreditState::Busy {
                    // Event-driven wait for FrameAck / Ping / close (<0.05ms wakeup, 0% CPU!)
                    let (mut st2, _) = cv
                        .wait_timeout(st, Duration::from_millis(40))
                        .unwrap_or_else(|e| e.into_inner());
                    let pongs2 = std::mem::take(&mut st2.pending_pongs);
                    let closed2 = st2.rx_closed;
                    let err2 = st2.rx_err.take();
                    (
                        pongs2,
                        closed2,
                        err2,
                        CreditState::Busy,
                        st2.last_rx_at,
                        st2.sched.in_flight,
                        false,
                        false,
                        st2.force_keyframe,
                        st2.force_gc16,
                        true,
                    )
                } else if cs == CreditState::Stalled {
                    let rx_age = now.duration_since(st.last_rx_at);
                    if rx_age <= Duration::from_secs(25) {
                        let (mut st2, _) = cv
                            .wait_timeout(st, Duration::from_millis(120))
                            .unwrap_or_else(|e| e.into_inner());
                        let pongs2 = std::mem::take(&mut st2.pending_pongs);
                        let closed2 = st2.rx_closed;
                        let err2 = st2.rx_err.take();
                        (
                            pongs2,
                            closed2,
                            err2,
                            CreditState::Stalled,
                            st2.last_rx_at,
                            st2.sched.in_flight,
                            false,
                            false,
                            st2.force_keyframe,
                            st2.force_gc16,
                            false,
                        )
                    } else {
                        (
                            pongs,
                            false,
                            None,
                            CreditState::Stalled,
                            st.last_rx_at,
                            st.sched.in_flight,
                            false,
                            false,
                            false,
                            false,
                            false,
                        )
                    }
                } else {
                    let settle_now = st.sched.poll_settle_due(now);
                    let tap_flush_now = st.sched.poll_tap_flush_due(now);
                    let active = st.sched.touch_down
                        || st.sched.scrolling
                        || st.sched.settle_due.is_some()
                        || st.sched.is_tap_hold_active()
                        || now.duration_since(st.last_rx_at) < Duration::from_secs(2);
                    (
                        pongs,
                        false,
                        None,
                        cs,
                        st.last_rx_at,
                        st.sched.in_flight,
                        settle_now,
                        tap_flush_now,
                        st.force_keyframe,
                        st.force_gc16,
                        active,
                    )
                }
            }
        };

        // 1. Flush any urgent PONG replies immediately
        for pong_ts in pongs_to_send {
            if let Err(e) = tx_codec.encode_frame_into(&mut wire_buf, MsgType::Pong, 0, &pong_ts) {
                finish_session(&backend, &active_clients, &telemetry_out, &tele);
                return Err(io::Error::new(io::ErrorKind::Other, format!("{:?}", e)));
            }
            if let Err(e) = write_all_checked(&mut stream, &wire_buf) {
                finish_session(&backend, &active_clients, &telemetry_out, &tele);
                return Err(e);
            }
        }

        if rx_closed {
            finish_session(&backend, &active_clients, &telemetry_out, &tele);
            return match rx_err {
                None => Ok(()),
                Some(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
                Some(e) => Err(e),
            };
        }

        // 2. Handle EPDC credit state & idle keepalive PING / zombie reaping
        let now = Instant::now();
        match credit_state {
            CreditState::Busy => continue,
            CreditState::SendPing => {
                let ts_bytes = now_unix_us().to_le_bytes();
                match tx_codec.encode_frame_into(&mut wire_buf, MsgType::Ping, 0, &ts_bytes) {
                    Ok(()) => {
                        if let Err(e) = write_all_checked(&mut stream, &wire_buf) {
                            finish_session(&backend, &active_clients, &telemetry_out, &tele);
                            return Err(e);
                        }
                    }
                    Err(ProtoError::RekeyRequired) => {
                        finish_session(&backend, &active_clients, &telemetry_out, &tele);
                        return Ok(());
                    }
                    Err(_) => {}
                }
                continue;
            }
            CreditState::Stalled => {
                if now.duration_since(last_rx_at) > Duration::from_secs(25) {
                    finish_session(&backend, &active_clients, &telemetry_out, &tele);
                    return Ok(());
                }
                continue;
            }
            CreditState::Ready | CreditState::RetryOnce => {}
        }

        // Idle liveness keepalive: detect sleeping/dead Kindle Wi-Fi even on static reading pages
        // so zombie sockets are reaped cleanly and InkcastAgent enters zero-CPU sleep!
        if !in_flight {
            let rx_idle = now.duration_since(last_rx_at);
            if rx_idle > Duration::from_secs(45) {
                finish_session(&backend, &active_clients, &telemetry_out, &tele);
                return Ok(());
            }
            if rx_idle > Duration::from_secs(20)
                && now.duration_since(last_idle_ping_at) >= Duration::from_secs(15)
            {
                last_idle_ping_at = now;
                let ts_bytes = now_unix_us().to_le_bytes();
                match tx_codec.encode_frame_into(&mut wire_buf, MsgType::Ping, 0, &ts_bytes) {
                    Ok(()) => {
                        if let Err(e) = write_all_checked(&mut stream, &wire_buf) {
                            finish_session(&backend, &active_clients, &telemetry_out, &tele);
                            return Err(e);
                        }
                    }
                    Err(ProtoError::RekeyRequired) => {
                        finish_session(&backend, &active_clients, &telemetry_out, &tele);
                        return Ok(());
                    }
                    Err(_) => {}
                }
            }
        }

        // Hard guard against kernel TCP Send-Q congestion (> 64 KB unsent -> wait & coalesce!)
        if tcp_sendq_bytes(&stream) > 65_536 {
            std::thread::sleep(Duration::from_millis(4));
            continue;
        }

        // 3. Acquire next Android frame (event-driven Condvar wait; RX thread runs independently at 0ms!)
        let new_frame = if force_keyframe || settle_now || tap_flush_now {
            backend.latest_frame(last_frame_seq)
        } else {
            let wait_ms = if active_hint { 16 } else { 80 };
            backend.wait_for_frame(last_frame_seq, Duration::from_millis(wait_ms))
        };

        let mut from_tap_flush = false;
        let frame_to_send: Option<CapturedFrame> = if let Some(mut f) = new_frame {
            last_frame_seq = f.seq;
            if pending_tap_frame.is_some() {
                pending_tap_mask |= f.dirty_band_mask;
                f.dirty_band_mask = pending_tap_mask;
            }
            last_sent_frame = Some(f.clone());
            Some(f)
        } else if tap_flush_now && pending_tap_frame.is_some() {
            from_tap_flush = true;
            let mut f = pending_tap_frame.take().unwrap();
            f.dirty_band_mask = pending_tap_mask;
            pending_tap_mask = 0;
            Some(f)
        } else if (force_keyframe || settle_now) && last_sent_frame.is_some() {
            last_sent_frame.clone()
        } else {
            None
        };

        if let Some(mut frame) = frame_to_send {
            let t_enc = Instant::now();
            // Only true keyframes force all 1564 tiles; scroll-settle upgrades Y1-painted tiles cleanly!
            let keyframe_flag = force_keyframe;
            let upgrade_y1_settle = settle_now && !force_keyframe;
            if deferred_throttled_mask != 0 {
                frame.dirty_band_mask |= deferred_throttled_mask;
            }

            // Stage 1: Diff & classify (native zero-copy PackedY4 per-band fast path!)
            let prep_res = match frame.color_space {
                FrameColorSpace::PackedY4 => {
                    if let Some(ref bands) = frame.bands_y4 {
                        pipeline.prepare_packed_y4_bands(
                            bands,
                            frame.dirty_band_mask,
                            keyframe_flag,
                            upgrade_y1_settle,
                        )
                    } else {
                        Ok(None)
                    }
                }
                FrameColorSpace::Rgba => {
                    pipeline.prepare_rgba(&frame.data, keyframe_flag || upgrade_y1_settle)
                }
                FrameColorSpace::Y8 => pipeline.prepare_y8_masked(
                    &frame.data,
                    frame.dirty_band_mask,
                    keyframe_flag || upgrade_y1_settle,
                ),
                FrameColorSpace::MappedY8 => pipeline.prepare_mapped_y8_masked(
                    &frame.data,
                    frame.dirty_band_mask,
                    keyframe_flag || upgrade_y1_settle,
                ),
            };

            if let Ok(Some(prepared)) = prep_res {
                // Stage 1.25 + 1.5 + 2 mode selection under brief scheduler lock
                enum FrameDecision {
                    HoldTap,
                    ThrottleAnim,
                    Send(crate::proto::Waveform, crate::proto::PixelFmt, u32, bool),
                }

                let decision = {
                    let (lock, _) = &*shared;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.sched.on_prose_page = prepared.is_prose_page;
                    let show_scroll_nav = st
                        .sched
                        .update_scroll_nav(prepared.is_prose_page, prepared.pure_white_tiles);
                    let now_s1 = Instant::now();
                    if !settle_now {
                        st.sched.on_motion_frame(prepared.dirty_tile_count, now_s1);
                    }
                    if !from_tap_flush
                        && st.sched.should_hold_tap_transition(
                            prepared.dirty_tile_count,
                            now_s1,
                            keyframe_flag,
                            settle_now,
                        )
                    {
                        if pending_tap_frame.is_some() {
                            st.sched.tap_coalesced_frames =
                                st.sched.tap_coalesced_frames.saturating_add(1);
                            tele.tap_coalesced_frames = st.sched.tap_coalesced_frames;
                        }
                        FrameDecision::HoldTap
                    } else {
                        st.sched.clear_tap_hold();
                        let bbox = (
                            prepared.bbox_x,
                            prepared.bbox_y,
                            prepared.bbox_w,
                            prepared.bbox_h,
                        );
                        if st.sched.should_throttle_animation_with_images(
                            prepared.dirty_tile_count,
                            prepared.image_tile_count,
                            bbox,
                            now_s1,
                            keyframe_flag,
                            settle_now,
                        ) {
                            tele.throttled_frames = st.sched.throttled_frames;
                            FrameDecision::ThrottleAnim
                        } else {
                            let (wfm, pixel_fmt) = st.sched.select_mode(
                                prepared.dirty_tile_count,
                                prepared.image_tile_count,
                                prepared.is_prose_page,
                                settle_now,
                                force_gc16,
                            );
                            let fid = st.sched.next_frame_id;
                            FrameDecision::Send(wfm, pixel_fmt, fid, show_scroll_nav)
                        }
                    }
                };

                match decision {
                    FrameDecision::HoldTap => {
                        pending_tap_mask |= frame.dirty_band_mask;
                        pending_tap_frame = Some(frame);
                        continue;
                    }
                    FrameDecision::ThrottleAnim => {
                        pending_tap_frame = None;
                        pending_tap_mask = 0;
                        deferred_throttled_mask |= frame.dirty_band_mask;
                        continue;
                    }
                    FrameDecision::Send(wfm, pixel_fmt, frame_id, show_scroll_nav) => {
                        pending_tap_frame = None;
                        pending_tap_mask = 0;
                        deferred_throttled_mask = 0;

                        // Stage 2: Zero-clone pack + post-quantization tile dedup + Codec::Lz4Compact / LZ4-HC
                        let allow_dedup = !keyframe_flag && !force_gc16;
                        match pipeline.pack_prepared_compact_ref(
                            &prepared,
                            frame_id,
                            wfm,
                            pixel_fmt,
                            allow_dedup,
                            client_supports_compact,
                        ) {
                            Ok(Some((meta, body_ref))) => {
                                let meta_bytes = match meta.encode() {
                                    Ok(b) => b,
                                    Err(e) => {
                                        finish_session(
                                            &backend,
                                            &active_clients,
                                            &telemetry_out,
                                            &tele,
                                        );
                                        return Err(io::Error::new(
                                            io::ErrorKind::InvalidData,
                                            format!("{:?}", e),
                                        ));
                                    }
                                };
                                let mut flags = if keyframe_flag { FLAG_KEYFRAME } else { 0 };
                                if client_supports_scroll_nav && show_scroll_nav {
                                    flags |= FLAG_SCROLL_NAV;
                                }
                                if let Err(e) = tx_codec.encode_frame_parts_into(
                                    &mut wire_buf,
                                    MsgType::FrameDelta,
                                    flags,
                                    &meta_bytes,
                                    body_ref,
                                ) {
                                    finish_session(
                                        &backend,
                                        &active_clients,
                                        &telemetry_out,
                                        &tele,
                                    );
                                    if e == ProtoError::RekeyRequired {
                                        return Ok(());
                                    }
                                    return Err(io::Error::new(
                                        io::ErrorKind::Other,
                                        format!("{:?}", e),
                                    ));
                                }
                                let enc_us = t_enc.elapsed().as_micros() as u32;
                                // Mark in-flight BEFORE writing to socket so a fast full-duplex RX FrameAck
                                // can NEVER race ahead of mark_sent() and cause a 3.2s credit stall!
                                {
                                    let (lock, _) = &*shared;
                                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                    st.sched.mark_sent(Instant::now());
                                    if force_keyframe {
                                        st.force_keyframe = false;
                                    }
                                    if force_gc16 {
                                        st.force_gc16 = false;
                                    }
                                    tele.throttled_frames = st.sched.throttled_frames;
                                    tele.tap_coalesced_frames = st.sched.tap_coalesced_frames;
                                }
                                if let Err(e) = write_all_checked(&mut stream, &wire_buf) {
                                    finish_session(
                                        &backend,
                                        &active_clients,
                                        &telemetry_out,
                                        &tele,
                                    );
                                    return Err(e);
                                }
                                pipeline.commit_prepared();
                                tele.frames_sent += 1;
                                tele.bytes_sent += wire_buf.len() as u64;
                                tele.enc_us_samples.push(enc_us);
                                if let Some(ref out) = telemetry_out {
                                    if let Ok(mut g) = out.try_lock() {
                                        *g = tele.clone();
                                    }
                                }
                            }
                            Ok(None) => {
                                // Every dirty tile quantized identically to what is already on KPW4!
                                // 0 bytes sent over Wi-Fi, 0 unnecessary EPDC flashes!
                                let (lock, _) = &*shared;
                                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                if force_keyframe {
                                    st.force_keyframe = false;
                                }
                                if force_gc16 {
                                    st.force_gc16 = false;
                                }
                            }
                            Err(_) => {}
                        }
                    }
                }
            } else if force_keyframe || force_gc16 {
                let (lock, _) = &*shared;
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                if force_keyframe {
                    st.force_keyframe = false;
                }
                if force_gc16 {
                    st.force_gc16 = false;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_rx_thread(
    rx_stream: TcpStream,
    mut rx_codec: SessionRx,
    peer_ip: String,
    backend: Arc<dyn AndroidBackend>,
    rate_limiter: Arc<Mutex<AuthRateLimiter>>,
    live_cfg: Option<Arc<LiveSessionConfig>>,
    shared: Arc<(Mutex<SessionShared>, Condvar)>,
    local_stop: Arc<AtomicBool>,
    global_stop: Option<Arc<AtomicBool>>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let _ = rx_stream.set_nonblocking(false);
        let _ = rx_stream.set_read_timeout(Some(Duration::from_millis(500)));
        let mut reader = BufReader::with_capacity(8192, rx_stream);
        let mut wire_buf: Vec<u8> = Vec::with_capacity(256);

        let close_with = |err: Option<io::Error>| {
            let (lock, cv) = &*shared;
            if let Ok(mut st) = lock.lock() {
                st.rx_closed = true;
                st.rx_err = err;
            }
            cv.notify_all();
            backend.wake_waiters();
        };

        loop {
            let got = match read_wire_frame_buf_stoppable(
                &mut reader,
                &mut wire_buf,
                &local_stop,
                global_stop.as_deref(),
            ) {
                Ok(true) => true,
                Ok(false) => {
                    close_with(None);
                    return;
                }
                Err(e) => {
                    close_with(Some(e));
                    return;
                }
            };
            if !got {
                close_with(None);
                return;
            }

            let (hdr, payload) = match rx_codec.decode_frame_slice(&wire_buf) {
                Ok(v) => v,
                Err(ProtoError::BadMac) => {
                    rate_limiter
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_failure(&peer_ip, now_unix_sec());
                    close_with(Some(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "bad session mac",
                    )));
                    return;
                }
                Err(ProtoError::RekeyRequired) => {
                    close_with(None);
                    return;
                }
                Err(e) => {
                    close_with(Some(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{:?}", e),
                    )));
                    return;
                }
            };

            let now = Instant::now();
            match hdr.msg_type {
                MsgType::TouchEvent => {
                    if let Ok(t) = TouchEventPayload::decode(payload) {
                        {
                            let (lock, cv) = &*shared;
                            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                            st.last_rx_at = now;
                            st.sched.on_touch_pos(t.action, t.x, t.y, now);
                            if t.action == 2 || t.action == 3 {
                                cv.notify_all();
                            }
                        }
                        // Inject immediately outside lock (<0.1ms touch-to-Android latency!)
                        let _ = backend.inject_touch(t.action, t.x, t.y);
                        if t.action == 2 || t.action == 3 {
                            backend.wake_waiters();
                        }
                    }
                }
                MsgType::KeyCmd => {
                    if let Ok(k) = KeyCmdPayload::decode(payload) {
                        let mut inject_android_key = false;
                        let mut inject_scroll_dir: Option<bool> = None;
                        let mut sync_lut_preset: Option<TonePreset> = None;
                        {
                            let (lock, cv) = &*shared;
                            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                            st.last_rx_at = now;
                            match k.cmd {
                                10 => {
                                    st.sched.on_button_scroll(now);
                                    inject_scroll_dir = Some(false);
                                }
                                11 => {
                                    st.sched.on_button_scroll(now);
                                    inject_scroll_dir = Some(true);
                                }
                                _ => {
                                    st.sched.on_user_key(now);
                                }
                            }
                            match k.cmd {
                                5 => {
                                    st.force_gc16 = true;
                                    st.force_keyframe = true;
                                }
                                6 => {
                                    let next_prof = RefreshProfile::from_u8(k.arg);
                                    st.sched.profile = next_prof;
                                    if let Some(ref c) = live_cfg {
                                        c.set_profile(next_prof);
                                    }
                                }
                                7 => {
                                    let preset = TonePreset::from_u8(k.arg);
                                    st.pending_tone = Some(preset);
                                    st.force_keyframe = true;
                                    sync_lut_preset = Some(preset);
                                    if let Some(ref c) = live_cfg {
                                        c.set_tone_preset(preset);
                                    }
                                }
                                8 => {
                                    let on = k.arg == 0;
                                    st.sched.anti_flicker = on;
                                    if let Some(ref c) = live_cfg {
                                        c.set_anti_flicker(on);
                                    }
                                }
                                9 => {
                                    let y1 = k.arg != 0;
                                    st.sched.ultra_lite_y1 = y1;
                                    st.force_keyframe = true;
                                    if let Some(ref c) = live_cfg {
                                        c.set_ultra_lite_y1(y1);
                                    }
                                }
                                10 | 11 => {}
                                _ => {
                                    inject_android_key = true;
                                }
                            }
                            cv.notify_all();
                        }
                        if let Some(preset) = sync_lut_preset {
                            let _ = backend.sync_tone_lut(lut_bytes(preset));
                        }
                        if let Some(down) = inject_scroll_dir {
                            let _ = backend.inject_scroll(down);
                        }
                        if inject_android_key {
                            let _ = backend.inject_key(k.cmd);
                        }
                        backend.wake_waiters();
                    }
                }
                MsgType::FrameAck => {
                    if let Ok(ack) = FrameAckPayload::decode(payload) {
                        let (lock, cv) = &*shared;
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        st.last_rx_at = now;
                        if st.sched.on_ack_frame(ack.frame_id, ack.status, ack.wfm_used, ack.epdc_us)
                        {
                            if st.cli_dec_samples.len() < TELE_RING_CAP {
                                st.cli_dec_samples.push(ack.decode_us);
                            }
                            if st.epdc_samples.len() < TELE_RING_CAP {
                                st.epdc_samples.push(ack.epdc_us);
                            }
                            if ack.status == crate::proto::AckStatus::NeedKeyframe
                                || ack.status == crate::proto::AckStatus::DecodeErr
                            {
                                st.force_keyframe = true;
                                st.invalidate_pipeline = true;
                            }
                            cv.notify_all();
                        }
                    }
                }
                MsgType::KeyframeReq => {
                    if let Ok(req) = KeyframeReqPayload::decode(payload) {
                        let (lock, cv) = &*shared;
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        st.last_rx_at = now;
                        st.sched.on_user_key(now);
                        st.force_keyframe = true;
                        st.invalidate_pipeline = true;
                        if req.reason == 4 {
                            st.force_gc16 = true;
                        }
                        cv.notify_all();
                        backend.wake_waiters();
                    }
                }
                MsgType::Ping => {
                    if payload.len() == 8 {
                        let mut ts = [0u8; 8];
                        ts.copy_from_slice(payload);
                        let (lock, cv) = &*shared;
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        st.last_rx_at = now;
                        if st.pending_pongs.len() < 4 {
                            st.pending_pongs.push(ts);
                        }
                        cv.notify_all();
                        backend.wake_waiters();
                    }
                }
                MsgType::Pong => {
                    if payload.len() == 8 {
                        let (lock, cv) = &*shared;
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        st.last_rx_at = now;
                        st.sched.on_pong();
                        cv.notify_all();
                    } else {
                        close_with(Some(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid pong length",
                        )));
                        return;
                    }
                }
                _ => {
                    // Reject unexpected post-handshake C2S message types cleanly
                    close_with(Some(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected client message type",
                    )));
                    return;
                }
            }
        }
    })
}

fn write_all_checked(stream: &mut TcpStream, mut data: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !data.is_empty() {
        match stream.write(data) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "write zero")),
            Ok(n) => data = &data[n..],
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "tcp write timeout"));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Query unsent bytes sitting in the Linux kernel TCP Send-Q (`TIOCOUTQ` = `0x5411`).
/// Zero external crates (`extern "C" ioctl` directly from glibc/musl).
#[cfg(target_os = "linux")]
fn tcp_sendq_bytes(stream: &TcpStream) -> usize {
    extern "C" {
        fn ioctl(fd: i32, request: usize, ...) -> i32;
    }
    const TIOCOUTQ: usize = 0x5411;
    let mut queued: i32 = 0;
    let rc = unsafe { ioctl(stream.as_raw_fd(), TIOCOUTQ, &mut queued as *mut i32) };
    if rc == 0 && queued > 0 {
        queued as usize
    } else {
        0
    }
}

#[cfg(not(target_os = "linux"))]
fn tcp_sendq_bytes(_stream: &TcpStream) -> usize {
    0
}
