use crate::auth::{
    compute_client_auth_hmac, compute_server_welcome_hmac, ct_eq, derive_session_keys, fill_csprng,
    AuthRateLimiter, Token,
};
use crate::backend::AndroidBackend;
use crate::lut_v1::LUT_V1_VERSION;
use crate::pipeline::FramePipeline;
use crate::proto::{
    AuthPayload, ChallengePayload, FrameAckPayload, Header, HelloPayload, KeyCmdPayload,
    KeyframeReqPayload, MsgType, PixelFmt, ProtoError, SessionCodec, TouchEventPayload, Waveform,
    WelcomePayload, WelcomeStatus, FLAG_KEYFRAME, GRID_H, GRID_W, HEADER_SIZE, MAX_PAYLOAD_LEN,
    SESSION_MAC_SIZE,
};
use crate::scheduler::{EpdcScheduler, RefreshProfile};

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Default, Clone, Debug)]
pub struct Telemetry {
    pub frames_sent: u64,
    pub bytes_sent: u64,
    pub enc_us_samples: Vec<u32>,
    pub cli_dec_us_samples: Vec<u32>,
    pub epdc_us_samples: Vec<u32>,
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

fn read_wire_frame(stream: &mut TcpStream, authenticated: bool) -> io::Result<Vec<u8>> {
    let mut hdr_buf = [0u8; HEADER_SIZE];
    stream.read_exact(&mut hdr_buf)?;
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
}

pub fn handle_client_session(
    mut stream: TcpStream,
    peer_ip: String,
    token: Token,
    web_port: u16,
    profile: RefreshProfile,
    backend: Arc<dyn AndroidBackend>,
    rate_limiter: Arc<Mutex<AuthRateLimiter>>,
    telemetry_out: Option<Arc<Mutex<Telemetry>>>,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let now_s = now_unix_sec();
    {
        let rl = rate_limiter.lock().unwrap();
        if !rl.allow(&peer_ip, now_s) {
            let mut codec = SessionCodec::new_unauthenticated();
            let w = WelcomePayload {
                status: WelcomeStatus::RateLimited,
                web_port: 0,
                server_hmac: [0u8; 32],
            };
            let _ = stream.write_all(&codec.encode_frame(MsgType::Welcome, 0, &w.encode()).unwrap());
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "rate limited"));
        }
    }

    let mut codec = SessionCodec::new_unauthenticated();

    // 1. Expect MSG_HELLO
    let hello_wire = read_wire_frame(&mut stream, false)?;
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
    let auth_wire = read_wire_frame(&mut stream, false)?;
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
        rate_limiter.lock().unwrap().record_failure(&peer_ip, now_unix_sec());
        let w = WelcomePayload {
            status: WelcomeStatus::BadAuth,
            web_port: 0,
            server_hmac: [0u8; 32],
        };
        let _ = stream.write_all(&codec.encode_frame(MsgType::Welcome, 0, &w.encode()).unwrap());
        let _ = stream.flush();
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "bad auth hmac"));
    }

    rate_limiter.lock().unwrap().reset(&peer_ip);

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

    // Switch to short poll timeout so we can service both incoming touch/ACK and outgoing frames
    stream.set_read_timeout(Some(Duration::from_millis(8)))?;
    let _ = backend.set_sleeping(false);

    let mut pipeline = FramePipeline::new();
    let mut sched = EpdcScheduler::new(profile);
    let mut last_frame_seq = 0u64;
    let mut force_keyframe = true;
    let mut force_gc16 = false;
    let mut last_sent_rgba: Option<Vec<u8>> = None;
    let mut tele = Telemetry::default();

    loop {
        // A. Drain incoming authenticated client messages
        match read_wire_frame(&mut stream, true) {
            Ok(wire) => {
                let (hdr, payload) = match codec.decode_frame(&wire) {
                    Ok(v) => v,
                    Err(ProtoError::BadMac) => {
                        rate_limiter.lock().unwrap().record_failure(&peer_ip, now_unix_sec());
                        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "bad session mac"));
                    }
                    Err(ProtoError::RekeyRequired) => {
                        return Ok(());
                    }
                    Err(e) => {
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
                            match k.cmd {
                                5 => {
                                    force_gc16 = true;
                                    force_keyframe = true;
                                }
                                6 => {
                                    sched.profile = RefreshProfile::from_u8(k.arg);
                                }
                                _ => {
                                    let _ = backend.inject_key(k.cmd);
                                }
                            }
                        }
                    }
                    MsgType::FrameAck => {
                        if let Ok(ack) = FrameAckPayload::decode(&payload) {
                            sched.on_ack(ack.status, ack.wfm_used, ack.epdc_us);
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
                    MsgType::KeyframeReq => {
                        if let Ok(req) = KeyframeReqPayload::decode(&payload) {
                            force_keyframe = true;
                            pipeline.invalidate();
                            if req.reason == 4 {
                                force_gc16 = true;
                            }
                        }
                    }
                    MsgType::Ping => {
                        if payload.len() == 8 {
                            let pong = codec
                                .encode_frame(MsgType::Pong, 0, &payload)
                                .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
                            stream.write_all(&pong)?;
                            stream.flush()?;
                        }
                    }
                    _ => {}
                }
            }
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => {
                let _ = backend.set_sleeping(true);
                if let Some(ref out) = telemetry_out {
                    *out.lock().unwrap() = tele;
                }
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    return Ok(());
                }
                return Err(e);
            }
        }

        // B. Check if EPDC credit allows sending a frame (or 150ms scroll-stop GL16 settle)
        let now = Instant::now();
        if !sched.can_send(now) {
            continue;
        }

        let settle_now = sched.poll_settle_due(now);
        let new_frame = backend.latest_frame(last_frame_seq);

        let rgba_to_send: Option<Vec<u8>> = if let Some(f) = new_frame {
            last_frame_seq = f.seq;
            last_sent_rgba = Some(f.rgba.clone());
            Some(f.rgba)
        } else if (force_keyframe || settle_now) && last_sent_rgba.is_some() {
            last_sent_rgba.clone()
        } else {
            None
        };

        if let Some(rgba) = rgba_to_send {
            let t_enc = Instant::now();
            // First classify with preferred format; Y1 during scroll, Y4 for text/settle
            let prelim_fmt = if sched.scrolling { PixelFmt::Y1 } else { PixelFmt::Y4 };
            let prelim_wfm = if force_gc16 {
                Waveform::Gc16
            } else if settle_now {
                Waveform::Gl16
            } else if sched.scrolling {
                Waveform::A2
            } else {
                Waveform::Du4
            };
            let keyframe_flag = force_keyframe || settle_now;
            let frame_id = sched.next_frame_id;
            if let Ok(Some(mut delta)) =
                pipeline.encode_rgba(&rgba, frame_id, prelim_wfm, prelim_fmt, keyframe_flag)
            {
                let (wfm, _fmt) = sched.select_mode(
                    delta.dirty_tile_count,
                    delta.has_image_tiles,
                    settle_now,
                    force_gc16,
                );
                delta.meta.wfm = wfm;
                let enc_us = t_enc.elapsed().as_micros() as u32;
                let mut pay = Vec::with_capacity(24 + delta.body.len());
                pay.extend_from_slice(&delta.meta.encode().unwrap());
                pay.extend_from_slice(&delta.body);
                let flags = if keyframe_flag { FLAG_KEYFRAME } else { 0 };
                let wire = match codec.encode_frame(MsgType::FrameDelta, flags, &pay) {
                    Ok(w) => w,
                    Err(ProtoError::RekeyRequired) => return Ok(()),
                    Err(e) => return Err(io::Error::new(io::ErrorKind::Other, format!("{:?}", e))),
                };
                stream.write_all(&wire)?;
                stream.flush()?;
                sched.mark_sent(Instant::now());
                force_keyframe = false;
                force_gc16 = false;
                tele.frames_sent += 1;
                tele.bytes_sent += wire.len() as u64;
                tele.enc_us_samples.push(enc_us);
                if let Some(ref out) = telemetry_out {
                    *out.lock().unwrap() = tele.clone();
                }
            } else {
                force_keyframe = false;
                force_gc16 = false;
            }
        }
    }
}
