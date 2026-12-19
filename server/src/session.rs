use crate::auth::{
    compute_client_auth_hmac, compute_server_welcome_hmac, ct_eq, derive_session_keys, fill_csprng,
    AuthRateLimiter, Token,
};
use crate::backend::{AndroidBackend, CapturedFrame, FrameColorSpace};
use crate::lut_v1::LUT_V1_VERSION;
use crate::pipeline::{lut_bytes, FramePipeline, TonePreset};
use crate::proto::{
    AuthPayload, ChallengePayload, FrameAckPayload, Header, HelloPayload, KeyCmdPayload,
    KeyframeReqPayload, MsgType, ProtoError, SessionCodec, TouchEventPayload, WelcomePayload,
    WelcomeStatus, FLAG_KEYFRAME, GRID_H, GRID_W, HEADER_SIZE, MAX_PAYLOAD_LEN, SESSION_MAC_SIZE,
};
use crate::scheduler::{CreditState, EpdcScheduler, RefreshProfile};

use std::io::{self, Read, Write};
use std::net::TcpStream;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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

fn read_wire_frame(stream: &mut TcpStream, authenticated: bool) -> Result<Vec<u8>, (io::Error, Option<ProtoError>)> {
    let mut hdr_buf = [0u8; HEADER_SIZE];
    if let Err(e) = stream.read_exact(&mut hdr_buf) {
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
    let extra = (hdr.payload_len as usize) + if authenticated { SESSION_MAC_SIZE } else { 0 };
    if extra > MAX_PAYLOAD_LEN + SESSION_MAC_SIZE {
        return Err((
            io::Error::new(io::ErrorKind::InvalidData, "oversized frame"),
            Some(ProtoError::PayloadTooLarge),
        ));
    }
    let mut wire = Vec::with_capacity(HEADER_SIZE + extra);
    wire.extend_from_slice(&hdr_buf);
    wire.resize(HEADER_SIZE + extra, 0);
    if let Err(e) = stream.read_exact(&mut wire[HEADER_SIZE..]) {
        return Err((e, None));
    }
    Ok(wire)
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
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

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

    // 1. Expect MSG_HELLO
    let hello_wire = match read_wire_frame(&mut stream, false) {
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
    let mut server_nonce = [0u8; 16];
    fill_csprng(&mut server_nonce)?;
    let challenge = ChallengePayload {
        server_nonce,
        server_caps: 0x0000_0007,
        lut_ver: LUT_V1_VERSION as u16,
    };
    let chal_bytes = challenge.encode();
    let chal_wire = codec
        .encode_frame(MsgType::Challenge, 0, &chal_bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
    stream.write_all(&chal_wire)?;
    stream.flush()?;

    // 3. Expect MSG_AUTH & verify client_hmac in constant time
    let auth_wire = read_wire_frame(&mut stream, false).map_err(|(e, _)| e)?;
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

    // 4. Send MSG_WELCOME & activate directional session MAC keys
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

    // Non-blocking drain on client socket + Condvar wait on Android backend -> minimal idle CPU & <1ms frame latency
    stream.set_nonblocking(true)?;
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
    let mut sched = EpdcScheduler::new(init_profile);
    if let Some(ref c) = live_cfg {
        sched.anti_flicker = c.anti_flicker.load(Ordering::Relaxed);
        sched.ultra_lite_y1 = c.ultra_lite_y1.load(Ordering::Relaxed);
    }
    let mut seen_cfg_ver = live_cfg
        .as_ref()
        .map(|c| c.version.load(Ordering::Acquire))
        .unwrap_or(0);
    let mut seen_gc16_epoch = live_cfg
        .as_ref()
        .map(|c| c.gc16_epoch.load(Ordering::Acquire))
        .unwrap_or(0);
    let mut last_frame_seq = 0u64;
    let mut force_keyframe = true;
    let mut force_gc16 = false;
    let mut last_sent_frame: Option<CapturedFrame> = None;
    let mut pending_tap_frame: Option<CapturedFrame> = None;
    let mut pending_tap_mask: u64 = 0;
    let mut deferred_throttled_mask: u64 = 0;
    let mut pay_buf: Vec<u8> = Vec::with_capacity(131072);
    let mut tele = Telemetry::default();
    let mut last_activity = Instant::now();

    loop {
        if stop
            .as_ref()
            .map(|s| s.load(Ordering::Relaxed))
            .unwrap_or(false)
        {
            maybe_sleep_backend(&backend, &active_clients);
            if let Some(ref out) = telemetry_out {
                *out.lock().unwrap_or_else(|e| e.into_inner()) = tele;
            }
            return Ok(());
        }

        // 0. Apply any live in-process settings changed from the native desktop server app
        if let Some(ref c) = live_cfg {
            let ver = c.version.load(Ordering::Acquire);
            if ver != seen_cfg_ver {
                seen_cfg_ver = ver;
                sched.profile = RefreshProfile::from_u8(c.profile.load(Ordering::Relaxed));
                sched.anti_flicker = c.anti_flicker.load(Ordering::Relaxed);
                let next_y1 = c.ultra_lite_y1.load(Ordering::Relaxed);
                if sched.ultra_lite_y1 != next_y1 {
                    sched.ultra_lite_y1 = next_y1;
                    force_keyframe = true;
                }
                let next_tone = TonePreset::from_u8(c.tone_preset.load(Ordering::Relaxed));
                if pipeline.tone_preset() != next_tone {
                    pipeline.set_tone_preset(next_tone);
                    let _ = backend.sync_tone_lut(lut_bytes(next_tone));
                    if last_sent_frame
                        .as_ref()
                        .map(|f| f.color_space == FrameColorSpace::MappedY8)
                        .unwrap_or(false)
                    {
                        last_sent_frame = None;
                    }
                    force_keyframe = true;
                }
                let ep = c.gc16_epoch.load(Ordering::Acquire);
                if ep != seen_gc16_epoch {
                    seen_gc16_epoch = ep;
                    force_gc16 = true;
                    force_keyframe = true;
                }
            }
        }
        // A. Drain ALL queued authenticated client messages without blocking
        let mut had_client_msg = false;
        loop {
            match read_wire_frame_nonblocking(&mut stream, true) {
                Ok(Some(wire)) => {
                    had_client_msg = true;
                    last_activity = Instant::now();
                    let (hdr, payload) = match codec.decode_frame(&wire) {
                        Ok(v) => v,
                        Err(ProtoError::BadMac) => {
                            rate_limiter
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .record_failure(&peer_ip, now_unix_sec());
                            maybe_sleep_backend(&backend, &active_clients);
                            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "bad session mac"));
                        }
                        Err(ProtoError::RekeyRequired) => {
                            maybe_sleep_backend(&backend, &active_clients);
                            return Ok(());
                        }
                        Err(e) => {
                            maybe_sleep_backend(&backend, &active_clients);
                            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)));
                        }
                    };
                    match hdr.msg_type {
                        MsgType::TouchEvent => {
                            if let Ok(t) = TouchEventPayload::decode(&payload) {
                                sched.on_touch(t.action, Instant::now());
                                let _ = backend.inject_touch(t.action, t.x, t.y);
                            }
                        }
                        MsgType::KeyCmd => {
                            if let Ok(k) = KeyCmdPayload::decode(&payload) {
                                sched.on_user_key(Instant::now());
                                match k.cmd {
                                    5 => {
                                        force_gc16 = true;
                                        force_keyframe = true;
                                    }
                                    6 => {
                                        let next_prof = RefreshProfile::from_u8(k.arg);
                                        sched.profile = next_prof;
                                        if let Some(ref c) = live_cfg {
                                            c.set_profile(next_prof);
                                            seen_cfg_ver = c.version.load(Ordering::Acquire);
                                        }
                                    }
                                    7 => {
                                        // Additive v1 extension: switch TonePreset (0=Reading, 1=Standard, 2=DarkInvert)
                                        let preset = TonePreset::from_u8(k.arg);
                                        pipeline.set_tone_preset(preset);
                                        let _ = backend.sync_tone_lut(lut_bytes(preset));
                                        if let Some(ref c) = live_cfg {
                                            c.set_tone_preset(preset);
                                            seen_cfg_ver = c.version.load(Ordering::Acquire);
                                        }
                                        if last_sent_frame
                                            .as_ref()
                                            .map(|f| f.color_space == FrameColorSpace::MappedY8)
                                            .unwrap_or(false)
                                        {
                                            last_sent_frame = None;
                                        }
                                        force_keyframe = true;
                                    }
                                    8 => {
                                        // Additive v1 extension: toggle anti-flicker (0=On, 1=Off)
                                        let on = k.arg == 0;
                                        sched.anti_flicker = on;
                                        if let Some(ref c) = live_cfg {
                                            c.set_anti_flicker(on);
                                            seen_cfg_ver = c.version.load(Ordering::Acquire);
                                        }
                                    }
                                    9 => {
                                        // Additive v1 extension: toggle Ultra-Lite Y1 prose mode (0=Smart4LevelY4, 1=UltraLiteY1)
                                        let y1 = k.arg != 0;
                                        sched.ultra_lite_y1 = y1;
                                        if let Some(ref c) = live_cfg {
                                            c.set_ultra_lite_y1(y1);
                                            seen_cfg_ver = c.version.load(Ordering::Acquire);
                                        }
                                        force_keyframe = true;
                                    }
                                    _ => {
                                        let _ = backend.inject_key(k.cmd);
                                    }
                                }
                            }
                        }
                        MsgType::FrameAck => {
                            if let Ok(ack) = FrameAckPayload::decode(&payload) {
                                if sched.on_ack_frame(ack.frame_id, ack.status, ack.wfm_used, ack.epdc_us) {
                                    tele.cli_dec_us_samples.push(ack.decode_us);
                                    tele.epdc_us_samples.push(ack.epdc_us);
                                    if ack.status == crate::proto::AckStatus::NeedKeyframe
                                        || ack.status == crate::proto::AckStatus::DecodeErr
                                    {
                                        force_keyframe = true;
                                        pipeline.invalidate();
                                    }
                                }
                            }
                        }
                        MsgType::KeyframeReq => {
                            if let Ok(req) = KeyframeReqPayload::decode(&payload) {
                                sched.on_user_key(Instant::now());
                                force_keyframe = true;
                                pipeline.invalidate();
                                if req.reason == 4 {
                                    force_gc16 = true;
                                }
                            }
                        }
                        MsgType::Ping => {
                            if payload.len() == 8 {
                                let pong = match codec.encode_frame(MsgType::Pong, 0, &payload) {
                                    Ok(f) => f,
                                    Err(e) => {
                                        finish_session(&backend, &active_clients, &telemetry_out, &tele);
                                        return Err(io::Error::new(io::ErrorKind::Other, format!("{:?}", e)));
                                    }
                                };
                                if let Err(e) = write_all_blocking(&mut stream, &pong) {
                                    finish_session(&backend, &active_clients, &telemetry_out, &tele);
                                    return Err(e);
                                }
                            }
                        }
                        MsgType::Pong => {
                            sched.on_pong();
                        }
                        _ => {}
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    maybe_sleep_backend(&backend, &active_clients);
                    if let Some(ref out) = telemetry_out {
                        *out.lock().unwrap_or_else(|e| e.into_inner()) = tele;
                    }
                    if e.kind() == io::ErrorKind::UnexpectedEof {
                        return Ok(());
                    }
                    return Err(e);
                }
            }
        }

        // B. Check EPDC credit + kernel TCP Send-Q backpressure (prevents 300KB+ stale frame buildup on Wi-Fi hiccups!)
        let now = Instant::now();
        match sched.check_credit(now) {
            CreditState::Ready | CreditState::RetryOnce => {}
            CreditState::SendPing => {
                // Send a tiny 8-byte PING (ts_us per PROTOCOL.md) instead of stuffing another frame into a stalled socket!
                let ts_bytes = now_unix_us().to_le_bytes();
                if let Ok(ping) = codec.encode_frame(MsgType::Ping, 0, &ts_bytes) {
                    if let Err(e) = write_all_blocking(&mut stream, &ping) {
                        finish_session(&backend, &active_clients, &telemetry_out, &tele);
                        return Err(e);
                    }
                }
                std::thread::sleep(Duration::from_millis(8));
                continue;
            }
            CreditState::Stalled => {
                // Close half-open zombie Kindle session cleanly after 25s of zero client RX while stalled
                if now.duration_since(last_activity) > Duration::from_secs(25) {
                    maybe_sleep_backend(&backend, &active_clients);
                    if let Some(ref out) = telemetry_out {
                        *out.lock().unwrap_or_else(|e| e.into_inner()) = tele;
                    }
                    return Ok(());
                }
                if !had_client_msg {
                    std::thread::sleep(Duration::from_millis(10));
                }
                continue;
            }
            CreditState::Busy => {
                if !had_client_msg {
                    std::thread::sleep(Duration::from_millis(2));
                }
                continue;
            }
        }
        // Hard guard against kernel TCP Send-Q congestion (> 64 KB unsent -> wait & coalesce to latest frame!)
        if tcp_sendq_bytes(&stream) > 65_536 {
            std::thread::sleep(Duration::from_millis(4));
            continue;
        }

        let settle_now = sched.poll_settle_due(now);
        let tap_flush_now = sched.poll_tap_flush_due(now);
        let new_frame = if force_keyframe || settle_now || tap_flush_now {
            backend.latest_frame(last_frame_seq)
        } else {
            // Adaptive Condvar wait: fast 8ms during active touch/scroll/settle/tap-coalesce, calm 35ms idle
            let wait_ms = if sched.touch_down
                || sched.scrolling
                || sched.settle_due.is_some()
                || sched.is_tap_hold_active()
                || now.duration_since(last_activity) < Duration::from_secs(2)
            {
                8
            } else {
                35
            };
            backend.wait_for_frame(last_frame_seq, Duration::from_millis(wait_ms))
        };

        let mut from_tap_flush = false;
        let frame_to_send: Option<CapturedFrame> = if let Some(mut f) = new_frame {
            last_frame_seq = f.seq;
            if pending_tap_frame.is_some() {
                // Accumulate dirty bands across skipped tap animation frames so zero bands are lost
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
            let keyframe_flag = force_keyframe || settle_now;
            if deferred_throttled_mask != 0 {
                frame.dirty_band_mask |= deferred_throttled_mask;
            }

            // Stage 1: Diff & classify (masked band scan when Y8/MappedY8 incremental)
            let prep_res = match frame.color_space {
                FrameColorSpace::Rgba => pipeline.prepare_rgba(&frame.data, keyframe_flag),
                FrameColorSpace::Y8 => {
                    pipeline.prepare_y8_masked(&frame.data, frame.dirty_band_mask, keyframe_flag)
                }
                FrameColorSpace::MappedY8 => {
                    pipeline.prepare_mapped_y8_masked(&frame.data, frame.dirty_band_mask, keyframe_flag)
                }
            };

            if let Ok(Some(prepared)) = prep_res {
                sched.on_prose_page = prepared.is_prose_page;
                if !settle_now {
                    sched.on_motion_frame(prepared.dirty_tile_count, Instant::now());
                }

                // Stage 1.25: Smart Tap Page-Turn Coalescing (skip mid-slide/curl frames after clean Tap)
                if !from_tap_flush
                    && sched.should_hold_tap_transition(
                        prepared.dirty_tile_count,
                        Instant::now(),
                        keyframe_flag,
                        settle_now,
                    )
                {
                    if pending_tap_frame.is_some() {
                        sched.tap_coalesced_frames = sched.tap_coalesced_frames.saturating_add(1);
                        tele.tap_coalesced_frames = sched.tap_coalesced_frames;
                    }
                    pending_tap_mask |= frame.dirty_band_mask;
                    pending_tap_frame = Some(frame);
                    continue;
                }
                pending_tap_frame = None;
                pending_tap_mask = 0;
                sched.clear_tap_hold();

                // Stage 1.5: Reading-time anti-flicker & Reader Focus Shield (does NOT commit prev_tile_hash!)
                let bbox = (
                    prepared.bbox_x,
                    prepared.bbox_y,
                    prepared.bbox_w,
                    prepared.bbox_h,
                );
                if sched.should_throttle_animation(
                    prepared.dirty_tile_count,
                    bbox,
                    Instant::now(),
                    keyframe_flag,
                    settle_now,
                ) {
                    deferred_throttled_mask |= frame.dirty_band_mask;
                    tele.throttled_frames = sched.throttled_frames;
                    continue;
                }
                deferred_throttled_mask = 0;

                // Stage 2: Select final (Waveform, PixelFmt) FIRST, then pack with the exact chosen format (Y1/Y4)!
                let (wfm, pixel_fmt) = sched.select_mode(
                    prepared.dirty_tile_count,
                    prepared.image_tile_count,
                    prepared.is_prose_page,
                    settle_now,
                    force_gc16,
                );
                let frame_id = sched.next_frame_id;
                if let Ok(delta) = pipeline.pack_prepared(&prepared, frame_id, wfm, pixel_fmt) {
                    pipeline.commit_prepared();
                    let enc_us = t_enc.elapsed().as_micros() as u32;

                    pay_buf.clear();
                    let meta_bytes = match delta.meta.encode() {
                        Ok(b) => b,
                        Err(e) => {
                            finish_session(&backend, &active_clients, &telemetry_out, &tele);
                            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)));
                        }
                    };
                    pay_buf.extend_from_slice(&meta_bytes);
                    pay_buf.extend_from_slice(&delta.body);
                    let flags = if keyframe_flag { FLAG_KEYFRAME } else { 0 };
                    let wire = match codec.encode_frame(MsgType::FrameDelta, flags, &pay_buf) {
                        Ok(w) => w,
                        Err(ProtoError::RekeyRequired) => {
                            finish_session(&backend, &active_clients, &telemetry_out, &tele);
                            return Ok(());
                        }
                        Err(e) => {
                            finish_session(&backend, &active_clients, &telemetry_out, &tele);
                            return Err(io::Error::new(io::ErrorKind::Other, format!("{:?}", e)));
                        }
                    };
                    if let Err(e) = write_all_blocking(&mut stream, &wire) {
                        finish_session(&backend, &active_clients, &telemetry_out, &tele);
                        return Err(e);
                    }
                    sched.mark_sent(Instant::now());
                    force_keyframe = false;
                    force_gc16 = false;
                    last_activity = Instant::now();
                    tele.frames_sent += 1;
                    tele.bytes_sent += wire.len() as u64;
                    tele.throttled_frames = sched.throttled_frames;
                    tele.tap_coalesced_frames = sched.tap_coalesced_frames;
                    tele.enc_us_samples.push(enc_us);
                    if let Some(ref out) = telemetry_out {
                        if let Ok(mut g) = out.try_lock() {
                            *g = tele.clone();
                        }
                    }
                }
            } else {
                force_keyframe = false;
                force_gc16 = false;
            }
        }
    }
}

/// Non-blocking header peek + blocking body completion so partial wire frames are never torn.
fn read_wire_frame_nonblocking(
    stream: &mut TcpStream,
    authenticated: bool,
) -> io::Result<Option<Vec<u8>>> {
    let mut hdr_buf = [0u8; HEADER_SIZE];
    match stream.read(&mut hdr_buf[..1]) {
        Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
        Ok(_) => {}
        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        Err(e) => return Err(e),
    }
    // We have the first byte of a frame -> finish reading the rest synchronously with bounded timeout
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let res = (|| -> io::Result<Vec<u8>> {
        stream.read_exact(&mut hdr_buf[1..])?;
        let hdr = Header::decode(&hdr_buf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
        let extra = (hdr.payload_len as usize) + if authenticated { SESSION_MAC_SIZE } else { 0 };
        if extra > MAX_PAYLOAD_LEN + SESSION_MAC_SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized frame"));
        }
        let mut wire = Vec::with_capacity(HEADER_SIZE + extra);
        wire.extend_from_slice(&hdr_buf);
        wire.resize(HEADER_SIZE + extra, 0);
        stream.read_exact(&mut wire[HEADER_SIZE..])?;
        Ok(wire)
    })();
    let _ = stream.set_nonblocking(true);
    res.map(Some)
}

fn write_all_blocking(stream: &mut TcpStream, mut data: &[u8]) -> io::Result<()> {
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
