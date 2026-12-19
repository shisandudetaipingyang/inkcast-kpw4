use inkcast_server::auth::{
    compute_client_auth_hmac, compute_server_welcome_hmac, ct_eq, default_token_path,
    derive_session_keys, fill_csprng, parse_token_hex, Token,
};
use inkcast_server::pipeline::{decode_delta_onto_y8, FRAME_PIXELS};
use inkcast_server::proto::{
    AckStatus, AuthPayload, ChallengePayload, Codec, FrameAckPayload, FrameDeltaMeta, Header,
    HelloPayload, KeyCmdPayload, KeyframeReqPayload, MsgType, PixelFmt, SessionCodec,
    TouchEventPayload, Waveform, WelcomePayload, WelcomeStatus, GRID_H, GRID_W, HEADER_SIZE,
    MAX_PAYLOAD_LEN, SESSION_MAC_SIZE,
};

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_LOG_LINES: usize = 60;
const MAX_HTTP_CONNS: usize = 32;

struct ConnGuard(Arc<AtomicUsize>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Debug)]
struct FrameSummary {
    frame_seq: u64,
    frame_id: u32,
    wfm: &'static str,
    pixel_fmt: &'static str,
    codec: &'static str,
    tile_count: u16,
    wire_bytes: usize,
    decode_us: u32,
    bbox_x: u16,
    bbox_y: u16,
    bbox_w: u16,
    bbox_h: u16,
}

impl Default for FrameSummary {
    fn default() -> Self {
        Self {
            frame_seq: 0,
            frame_id: 0,
            wfm: "NONE",
            pixel_fmt: "Y4",
            codec: "LZ4",
            tile_count: 0,
            wire_bytes: 0,
            decode_us: 0,
            bbox_x: 0,
            bbox_y: 0,
            bbox_w: 0,
            bbox_h: 0,
        }
    }
}

struct SharedState {
    connected: bool,
    status_msg: String,
    target_addr: String,
    web_port: u16,
    mode: u8,
    tone_preset: u8,
    anti_flicker: bool,
    ultra_lite_y1: bool,
    total_frames: u64,
    total_bytes: u64,
    last: FrameSummary,
    canvas_y8: Vec<u8>,
    logs: VecDeque<String>,
}

impl SharedState {
    fn new(target_addr: String) -> Self {
        Self {
            connected: false,
            status_msg: "connecting...".to_string(),
            target_addr,
            web_port: 8765,
            mode: 0,
            tone_preset: 0,
            anti_flicker: true,
            ultra_lite_y1: false,
            total_frames: 0,
            total_bytes: 0,
            last: FrameSummary::default(),
            canvas_y8: vec![0xFFu8; FRAME_PIXELS],
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
        }
    }

    fn push_log(&mut self, msg: String) {
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs.push_back(msg);
    }
}

struct SimHub {
    state: Mutex<SharedState>,
    frame_cv: Condvar,
}

enum OutboundCmd {
    Touch { action: u8, x: u16, y: u16 },
    Key { cmd: u8, arg: u8 },
    Keyframe { reason: u8 },
}

fn wfm_name(w: Waveform) -> &'static str {
    match w {
        Waveform::Du => "DU",
        Waveform::Gc16 => "GC16",
        Waveform::A2 => "A2",
        Waveform::Gl16 => "GL16",
        Waveform::Glr16 => "GLR16",
        Waveform::Du4 => "DU4",
    }
}

fn fmt_name(f: PixelFmt) -> &'static str {
    match f {
        PixelFmt::Y1 => "Y1",
        PixelFmt::Y4 => "Y4",
        PixelFmt::Y8 => "Y8",
    }
}

fn codec_name(c: Codec) -> &'static str {
    match c {
        Codec::Raw => "RAW",
        Codec::Lz4Block => "LZ4",
        Codec::Lz4Compact => "LZ4C",
    }
}

fn now_ms() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_millis() & 0xFFFF_FFFF) as u32)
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

/// Peek first byte with a short 8ms poll timeout; once a frame begins, read the complete
/// header + payload + MAC with a 3s timeout so partial TCP reads NEVER tear or desync the stream.
fn read_wire_frame_poll(stream: &mut TcpStream, authenticated: bool) -> io::Result<Option<Vec<u8>>> {
    stream.set_read_timeout(Some(Duration::from_millis(8)))?;
    let mut hdr_buf = [0u8; HEADER_SIZE];
    match stream.read(&mut hdr_buf[..1]) {
        Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
        Ok(_) => {}
        Err(ref e)
            if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    }
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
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
    Ok(Some(wire))
}

fn run_inkcast_client(
    host: String,
    port: u16,
    token: Token,
    epdc_delay_ms: u64,
    hub: Arc<SimHub>,
    rx_cmd: Receiver<OutboundCmd>,
) {
    let target = format!("{}:{}", host, port);
    loop {
        let res = run_single_session(&target, token, epdc_delay_ms, &hub, &rx_cmd);
        let msg = match res {
            Ok(()) => "disconnected, reconnecting...".to_string(),
            Err(e) => format!("session error: {}", e),
        };
        {
            let mut st = hub.state.lock().unwrap();
            st.connected = false;
            st.status_msg = msg.clone();
            st.push_log(format!("[NET] {}", msg));
        }
        hub.frame_cv.notify_all();
        // Drain stale commands while disconnected
        while rx_cmd.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_millis(600));
    }
}

fn run_single_session(
    target: &str,
    token: Token,
    epdc_delay_ms: u64,
    hub: &Arc<SimHub>,
    rx_cmd: &Receiver<OutboundCmd>,
) -> io::Result<()> {
    let sock_addr = target
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cannot resolve server addr"))?;
    let mut stream = TcpStream::connect_timeout(&sock_addr, Duration::from_secs(5))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let mut codec = SessionCodec::new_unauthenticated();

    // 1. Send MSG_HELLO
    let mut client_nonce = [0u8; 16];
    fill_csprng(&mut client_nonce)?;
    let hello = HelloPayload {
        panel_w: GRID_W,
        panel_h: GRID_H,
        caps: 0x0000_000F,
        client_nonce,
    };
    let hello_arr = hello.encode();
    let hello_wire = codec
        .encode_frame(MsgType::Hello, 0, &hello_arr)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
    stream.write_all(&hello_wire)?;
    stream.flush()?;

    // 2. Receive MSG_CHALLENGE
    let chal_wire = read_wire_frame(&mut stream, false)?;
    let (c_hdr, c_pay) = codec
        .decode_frame(&chal_wire)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
    if c_hdr.msg_type != MsgType::Challenge {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected CHALLENGE"));
    }
    let chal = ChallengePayload::decode(&c_pay)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
    if chal.lut_ver != 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported lut_ver"));
    }
    let chal_arr = chal.encode();

    // 3. Send MSG_AUTH
    let client_hmac = compute_client_auth_hmac(&token, &client_nonce, &chal.server_nonce);
    let auth = AuthPayload { client_hmac };
    let auth_wire = codec
        .encode_frame(MsgType::Auth, 0, &auth.encode())
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
    stream.write_all(&auth_wire)?;
    stream.flush()?;

    // 4. Receive MSG_WELCOME & verify server_hmac
    let wel_wire = read_wire_frame(&mut stream, false)?;
    let (w_hdr, w_pay) = codec
        .decode_frame(&wel_wire)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
    if w_hdr.msg_type != MsgType::Welcome {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected WELCOME"));
    }
    let wel = WelcomePayload::decode(&w_pay)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
    if wel.status != WelcomeStatus::Ok {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("auth rejected: {:?}", wel.status),
        ));
    }
    let expected_server_hmac = compute_server_welcome_hmac(&token, &chal.server_nonce, &client_nonce);
    if !ct_eq(&wel.server_hmac, &expected_server_hmac) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "server hmac verification failed",
        ));
    }

    let keys = derive_session_keys(&token, &hello_arr, &chal_arr);
    // Client transmits with c2s, receives with s2c
    codec.enable_session_mac(keys.c2s, keys.s2c);

    let (sync_mode, sync_tone, sync_af, sync_y1) = {
        let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        st.connected = true;
        if wel.web_port != 0 {
            st.web_port = wel.web_port;
        }
        st.status_msg = format!("authenticated ({})", target);
        st.push_log(format!(
            "[AUTH] Handshake OK · HMAC-SHA256 active · web_port={}",
            wel.web_port
        ));
        (st.mode, st.tone_preset, st.anti_flicker, st.ultra_lite_y1)
    };
    hub.frame_cv.notify_all();

    // Re-sync local UI settings (mode/tone/anti_flicker/ultra_y1) after reconnect
    for (cmd, arg) in [
        (6u8, sync_mode),
        (7u8, sync_tone),
        (8u8, if sync_af { 0 } else { 1 }),
        (9u8, if sync_y1 { 1 } else { 0 }),
    ] {
        let kw = codec
            .encode_frame(MsgType::KeyCmd, 0, &KeyCmdPayload { cmd, arg }.encode())
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
        stream.write_all(&kw)?;
    }

    // Request initial keyframe
    let kf = KeyframeReqPayload { reason: 1 };
    let kf_wire = codec
        .encode_frame(MsgType::KeyframeReq, 0, &kf.encode())
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
    stream.write_all(&kf_wire)?;
    stream.flush()?;

    let mut local_canvas = vec![0xFFu8; FRAME_PIXELS];

    loop {
        // 1. Drain outbound UI commands immediately
        while let Ok(cmd) = rx_cmd.try_recv() {
            let wire = match cmd {
                OutboundCmd::Touch { action, x, y } => {
                    let p = TouchEventPayload {
                        slot: 0,
                        action,
                        x: x.min(GRID_W - 1),
                        y: y.min(GRID_H - 1),
                        pressure: if action == 2 || action == 3 { 0 } else { 50 },
                        client_ts_ms: now_ms(),
                    };
                    if action != 1 {
                        let act_s = match action {
                            0 => "DOWN",
                            2 => "UP",
                            3 => "CANCEL",
                            _ => "MOVE",
                        };
                        hub.state
                            .lock()
                            .unwrap()
                            .push_log(format!("[TOUCH] {} ({}, {})", act_s, p.x, p.y));
                    }
                    codec.encode_frame(MsgType::TouchEvent, 0, &p.encode())
                }
                OutboundCmd::Key { cmd, arg } => {
                    let p = KeyCmdPayload { cmd, arg };
                    {
                        let mut st = hub.state.lock().unwrap();
                        if cmd == 6 {
                            st.mode = arg;
                        } else if cmd == 7 {
                            st.tone_preset = arg;
                        } else if cmd == 8 {
                            st.anti_flicker = arg == 0;
                        } else if cmd == 9 {
                            st.ultra_lite_y1 = arg != 0;
                        }
                        let cname = match cmd {
                            1 => "BACK",
                            2 => "HOME",
                            3 => "VOL_UP",
                            4 => "VOL_DOWN",
                            5 => "FORCE_GC16",
                            6 => match arg {
                                1 => "MODE=FAST",
                                2 => "MODE=CRISP",
                                _ => "MODE=ADAPT",
                            },
                            7 => match arg {
                                1 => "TONE=STANDARD",
                                2 => "TONE=DARK",
                                _ => "TONE=READING",
                            },
                            8 => if arg == 0 { "ANTI_FLICKER=ON" } else { "ANTI_FLICKER=OFF" },
                            9 => if arg != 0 { "PROSE_Y1=ULTRA_LITE" } else { "PROSE_Y1=SMART_4LVL_Y4" },
                            _ => "KEY",
                        };
                        st.push_log(format!("[KEY] {}", cname));
                    }
                    codec.encode_frame(MsgType::KeyCmd, 0, &p.encode())
                }
                OutboundCmd::Keyframe { reason } => {
                    let p = KeyframeReqPayload { reason };
                    hub.state
                        .lock()
                        .unwrap()
                        .push_log(format!("[REQ] KEYFRAME reason={}", reason));
                    codec.encode_frame(MsgType::KeyframeReq, 0, &p.encode())
                }
            }
            .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
            stream.write_all(&wire)?;
            stream.flush()?;
        }

        // 2. Poll incoming frames from inkcast_server without mid-frame timeout tearing
        match read_wire_frame_poll(&mut stream, true)? {
            Some(wire) => {
                let wire_bytes = wire.len();
                let (hdr, payload) = codec
                    .decode_frame(&wire)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{:?}", e)))?;
                if hdr.msg_type == MsgType::FrameDelta {
                    let t0 = Instant::now();
                    match decode_delta_onto_y8(&payload, &mut local_canvas) {
                        Ok(meta) => {
                            let decode_us = t0.elapsed().as_micros() as u32;
                            if epdc_delay_ms > 0 {
                                std::thread::sleep(Duration::from_millis(epdc_delay_ms));
                            }
                            let epdc_us = (epdc_delay_ms.min(4_000_000) as u32) * 1000;
                            update_frame_state(hub, &local_canvas, meta, wire_bytes, decode_us);

                            let ack = FrameAckPayload {
                                frame_id: meta.frame_id,
                                status: AckStatus::Ok,
                                wfm_used: meta.wfm as u8,
                                pending_tiles: 0,
                                decode_us,
                                epdc_us,
                            };
                            let ack_wire = codec
                                .encode_frame(MsgType::FrameAck, 0, &ack.encode())
                                .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
                            stream.write_all(&ack_wire)?;
                            stream.flush()?;
                        }
                        Err(e) => {
                            hub.state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .push_log(format!("[ERR] decode failed: {:?}", e));
                            let err_fid = if payload.len() >= 4 {
                                u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
                            } else {
                                0
                            };
                            let ack = FrameAckPayload {
                                frame_id: err_fid,
                                status: AckStatus::DecodeErr,
                                wfm_used: 0,
                                pending_tiles: 0,
                                decode_us: 0,
                                epdc_us: 0,
                            };
                            let ack_wire = codec
                                .encode_frame(MsgType::FrameAck, 0, &ack.encode())
                                .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
                            stream.write_all(&ack_wire)?;
                            let kf = KeyframeReqPayload { reason: 3 };
                            let kf_wire = codec
                                .encode_frame(MsgType::KeyframeReq, 0, &kf.encode())
                                .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
                            stream.write_all(&kf_wire)?;
                            stream.flush()?;
                        }
                    }
                } else if hdr.msg_type == MsgType::Ping && payload.len() == 8 {
                    let pong = codec
                        .encode_frame(MsgType::Pong, 0, &payload)
                        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{:?}", e)))?;
                    stream.write_all(&pong)?;
                    stream.flush()?;
                }
            }
            None => {}
        }
    }
}

fn update_frame_state(
    hub: &Arc<SimHub>,
    canvas: &[u8],
    meta: FrameDeltaMeta,
    wire_bytes: usize,
    decode_us: u32,
) {
    let mut st = hub.state.lock().unwrap();
    st.canvas_y8.copy_from_slice(canvas);
    st.total_frames += 1;
    st.total_bytes += wire_bytes as u64;
    let seq = st.total_frames;
    let wfm = wfm_name(meta.wfm);
    let pfmt = fmt_name(meta.pixel_fmt);
    let cod = codec_name(meta.codec);
    st.last = FrameSummary {
        frame_seq: seq,
        frame_id: meta.frame_id,
        wfm,
        pixel_fmt: pfmt,
        codec: cod,
        tile_count: meta.tile_count,
        wire_bytes,
        decode_us,
        bbox_x: meta.bbox_x,
        bbox_y: meta.bbox_y,
        bbox_w: meta.bbox_w,
        bbox_h: meta.bbox_h,
    };
    st.push_log(format!(
        "[FRAME #{}] {} {} {} · {} tiles · {:.1}KB · dec {}us",
        meta.frame_id,
        wfm,
        pfmt,
        cod,
        meta.tile_count,
        (wire_bytes as f64) / 1024.0,
        decode_us
    ));
    drop(st);
    hub.frame_cv.notify_all();
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn parse_u32_field(body: &str, key: &str) -> Option<u32> {
    let needle = format!("\"{}\"", key);
    let pos = body.find(&needle)?;
    let rest = &body[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn send_http(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) -> io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n{}\r\n",
        status,
        content_type,
        body.len(),
        extra_headers
    );
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn forward_web_proxy(
    host: &str,
    web_port: u16,
    token_hex: &str,
    method: &str,
    path_and_query: &str,
    content_type: &str,
    body: &str,
) -> io::Result<(u16, String, Vec<u8>)> {
    let addr = format!("{}:{}", host, web_port);
    let sock_addr = addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cannot resolve web addr"))?;
    let mut s = TcpStream::connect_timeout(&sock_addr, Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nOrigin: http://{}\r\nAuthorization: Bearer {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        method,
        path_and_query,
        addr,
        addr,
        token_hex,
        content_type,
        body.len(),
        body
    );
    s.write_all(req.as_bytes())?;
    s.flush()?;
    let mut resp = Vec::new();
    let _ = s.take(65536).read_to_end(&mut resp);
    let split = resp.windows(4).position(|w| w == b"\r\n\r\n");
    let (hdr_bytes, body_bytes) = match split {
        Some(pos) => (&resp[..pos], resp[pos + 4..].to_vec()),
        None => (&resp[..], Vec::new()),
    };
    let hdr_str = String::from_utf8_lossy(hdr_bytes);
    let code = hdr_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(502);
    let ct = hdr_str
        .lines()
        .skip(1)
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-type") {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "application/json".to_string());
    Ok((code, ct, body_bytes))
}

fn forward_web_text(host: &str, web_port: u16, token_hex: &str, text: &str) -> io::Result<(u16, String)> {
    let (code, _, body) = forward_web_proxy(
        host,
        web_port,
        token_hex,
        "POST",
        "/api/text",
        "text/plain; charset=utf-8",
        text,
    )?;
    Ok((code, String::from_utf8_lossy(&body).into_owned()))
}

fn handle_http_conn(
    mut stream: TcpStream,
    hub: Arc<SimHub>,
    tx_cmd: Mutex<Sender<OutboundCmd>>,
    server_host: String,
    token_hex: String,
    sim_cookie: String,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut raw = Vec::with_capacity(2048);
    let mut buf = [0u8; 2048];
    let mut hdr_end: Option<usize> = None;
    let mut content_len: usize = 0;

    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return,
        };
        raw.extend_from_slice(&buf[..n]);
        if raw.len() > 32768 {
            let _ = send_http(&mut stream, "413 Payload Too Large", "text/plain", "", b"too large");
            return;
        }
        if hdr_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                hdr_end = Some(pos + 4);
                let head = String::from_utf8_lossy(&raw[..pos]);
                let mut seen_cl: Option<usize> = None;
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            let parsed = match v.trim().parse::<usize>() {
                                Ok(n) => n,
                                Err(_) => {
                                    let _ = send_http(&mut stream, "400 Bad Request", "text/plain", "", b"bad content-length");
                                    return;
                                }
                            };
                            if let Some(prev) = seen_cl {
                                if prev != parsed {
                                    let _ = send_http(&mut stream, "400 Bad Request", "text/plain", "", b"conflicting content-length");
                                    return;
                                }
                            }
                            if parsed > 32768 {
                                let _ = send_http(&mut stream, "413 Payload Too Large", "text/plain", "", b"too large");
                                return;
                            }
                            seen_cl = Some(parsed);
                            content_len = parsed;
                        }
                    }
                }
            }
        }
        if let Some(he) = hdr_end {
            let need = match he.checked_add(content_len) {
                Some(v) => v,
                None => {
                    let _ = send_http(&mut stream, "413 Payload Too Large", "text/plain", "", b"too large");
                    return;
                }
            };
            if raw.len() >= need {
                break;
            }
        }
    }

    let he = match hdr_end {
        Some(v) => v,
        None => return,
    };
    let head = String::from_utf8_lossy(&raw[..he - 4]).into_owned();
    let body_end = he.saturating_add(content_len).min(raw.len());
    let body = String::from_utf8_lossy(&raw[he..body_end]).into_owned();

    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let mut cookie_hdr = String::new();
    let mut origin_hdr = String::new();
    let mut host_hdr = String::new();
    let mut fetch_site_hdr = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vv = v.trim();
            match kl.as_str() {
                "cookie" => cookie_hdr = vv.to_string(),
                "origin" => origin_hdr = vv.to_string(),
                "host" => host_hdr = vv.to_string(),
                "sec-fetch-site" => fetch_site_hdr = vv.to_string(),
                _ => {}
            }
        }
    }

    // CSRF & session protection on all mutating POST endpoints (prevents cross-site injection/proxy abuse)
    let cookie_ok = cookie_hdr
        .split(';')
        .filter_map(|c| c.trim().strip_prefix("inkcast_sim="))
        .any(|v| ct_eq(v.as_bytes(), sim_cookie.as_bytes()));
    if method == "GET" && path.starts_with("/api/") && !cookie_ok {
        let _ = send_http(
            &mut stream,
            "401 Unauthorized",
            "application/json",
            "",
            b"{\"ok\":false,\"error\":\"missing simulator session cookie\"}",
        );
        return;
    }
    if method == "POST" {
        if !cookie_ok {
            let _ = send_http(&mut stream, "401 Unauthorized", "application/json", "", b"{\"ok\":false,\"error\":\"missing simulator session cookie\"}");
            return;
        }
        if !origin_hdr.is_empty() {
            let origin_host = origin_hdr
                .strip_prefix("http://")
                .or_else(|| origin_hdr.strip_prefix("https://"))
                .unwrap_or(&origin_hdr)
                .trim_end_matches('/');
            if host_hdr.is_empty() || origin_host != host_hdr {
                let _ = send_http(&mut stream, "403 Forbidden", "application/json", "", b"{\"ok\":false,\"error\":\"origin mismatch\"}");
                return;
            }
        }
        if fetch_site_hdr.eq_ignore_ascii_case("cross-site") {
            let _ = send_http(&mut stream, "403 Forbidden", "application/json", "", b"{\"ok\":false,\"error\":\"cross-site blocked\"}");
            return;
        }
    }

    match (method, path) {
        ("GET", "/") => {
            let set_cookie = format!(
                "Set-Cookie: inkcast_sim={}; HttpOnly; SameSite=Strict; Path=/\r\n",
                sim_cookie
            );
            let _ = send_http(&mut stream, "200 OK", "text/html; charset=utf-8", &set_cookie, SIM_HTML.as_bytes());
        }
        ("GET", "/api/state") => {
            let st = hub.state.lock().unwrap();
            let mut logs_json = String::from("[");
            for (idx, line) in st.logs.iter().enumerate() {
                if idx > 0 {
                    logs_json.push(',');
                }
                logs_json.push('"');
                logs_json.push_str(&json_escape(line));
                logs_json.push('"');
            }
            logs_json.push(']');

            let json = format!(
                "{{\"connected\":{},\"status\":\"{}\",\"target\":\"{}\",\"web_port\":{},\"mode\":{},\"tone_preset\":{},\"anti_flicker\":{},\"ultra_lite_y1\":{},\"total_frames\":{},\"total_bytes\":{},\"frame_seq\":{},\"frame_id\":{},\"wfm\":\"{}\",\"pixel_fmt\":\"{}\",\"codec\":\"{}\",\"tile_count\":{},\"wire_bytes\":{},\"decode_us\":{},\"bbox\":[{},{},{},{}],\"logs\":{}}}",
                st.connected,
                json_escape(&st.status_msg),
                json_escape(&st.target_addr),
                st.web_port,
                st.mode,
                st.tone_preset,
                st.anti_flicker,
                st.ultra_lite_y1,
                st.total_frames,
                st.total_bytes,
                st.last.frame_seq,
                st.last.frame_id,
                st.last.wfm,
                st.last.pixel_fmt,
                st.last.codec,
                st.last.tile_count,
                st.last.wire_bytes,
                st.last.decode_us,
                st.last.bbox_x,
                st.last.bbox_y,
                st.last.bbox_w,
                st.last.bbox_h,
                logs_json
            );
            let _ = send_http(&mut stream, "200 OK", "application/json", "", json.as_bytes());
        }
        ("GET", "/api/frame.patch") => {
            let after: u64 = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("after="))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);

            let mut st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.last.frame_seq == 0 || st.last.frame_seq == after {
                let (guard, _) = hub
                    .frame_cv
                    .wait_timeout_while(st, Duration::from_secs(12), |s| {
                        s.last.frame_seq == 0 || s.last.frame_seq == after
                    })
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
            }
            if st.last.frame_seq == 0 || st.last.frame_seq == after {
                drop(st);
                let _ = send_http(&mut stream, "204 No Content", "application/octet-stream", "", b"");
                return;
            }
            let meta = st.last.clone();
            let connected = st.connected;
            let total_frames = st.total_frames;
            let total_bytes = st.total_bytes;

            // Send only dirty bbox rect when contiguous; fall back to full canvas on first paint, restart, or seq gap
            let send_full = after == 0
                || meta.frame_seq != after.saturating_add(1)
                || meta.bbox_w == 0
                || meta.bbox_h == 0
                || (meta.bbox_x as u32 + meta.bbox_w as u32) > GRID_W as u32
                || (meta.bbox_y as u32 + meta.bbox_h as u32) > GRID_H as u32;
            let (rx, ry, rw, rh) = if send_full {
                (0u16, 0u16, GRID_W, GRID_H)
            } else {
                (meta.bbox_x, meta.bbox_y, meta.bbox_w, meta.bbox_h)
            };

            let mut patch = Vec::with_capacity(16 + (rw as usize) * (rh as usize));
            patch.extend_from_slice(&(meta.frame_seq as u32).to_le_bytes());
            patch.extend_from_slice(&rx.to_le_bytes());
            patch.extend_from_slice(&ry.to_le_bytes());
            patch.extend_from_slice(&rw.to_le_bytes());
            patch.extend_from_slice(&rh.to_le_bytes());
            patch.push(if send_full { 1 } else { 0 });
            patch.extend_from_slice(&[0u8; 3]);

            let stride = GRID_W as usize;
            if send_full {
                patch.extend_from_slice(&st.canvas_y8);
            } else {
                for row in 0..(rh as usize) {
                    let off = ((ry as usize) + row) * stride + (rx as usize);
                    patch.extend_from_slice(&st.canvas_y8[off..off + (rw as usize)]);
                }
            }
            drop(st);

            let extra = format!(
                "X-Frame-Seq: {}\r\nX-Frame-Id: {}\r\nX-Wfm: {}\r\nX-Pixel-Fmt: {}\r\nX-Codec: {}\r\nX-Tile-Count: {}\r\nX-Wire-Bytes: {}\r\nX-Decode-Us: {}\r\nX-Bbox: {},{},{},{}\r\nX-Connected: {}\r\nX-Total-Frames: {}\r\nX-Total-Bytes: {}\r\n",
                meta.frame_seq,
                meta.frame_id,
                meta.wfm,
                meta.pixel_fmt,
                meta.codec,
                meta.tile_count,
                meta.wire_bytes,
                meta.decode_us,
                meta.bbox_x,
                meta.bbox_y,
                meta.bbox_w,
                meta.bbox_h,
                if connected { 1 } else { 0 },
                total_frames,
                total_bytes
            );
            let _ = send_http(&mut stream, "200 OK", "application/octet-stream", &extra, &patch);
        }
        ("GET", "/api/frame.raw") => {
            let after: u64 = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("after="))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);

            let mut st = hub.state.lock().unwrap();
            if st.last.frame_seq <= after {
                let (guard, _) = hub
                    .frame_cv
                    .wait_timeout_while(st, Duration::from_secs(12), |s| s.last.frame_seq <= after)
                    .unwrap();
                st = guard;
            }
            if st.last.frame_seq <= after {
                drop(st);
                let _ = send_http(&mut stream, "204 No Content", "application/octet-stream", "", b"");
                return;
            }
            let meta = st.last.clone();
            let connected = st.connected;
            let total_frames = st.total_frames;
            let total_bytes = st.total_bytes;
            let frame = st.canvas_y8.clone();
            drop(st);

            let extra = format!(
                "X-Frame-Seq: {}\r\nX-Frame-Id: {}\r\nX-Wfm: {}\r\nX-Pixel-Fmt: {}\r\nX-Codec: {}\r\nX-Tile-Count: {}\r\nX-Wire-Bytes: {}\r\nX-Decode-Us: {}\r\nX-Bbox: {},{},{},{}\r\nX-Connected: {}\r\nX-Total-Frames: {}\r\nX-Total-Bytes: {}\r\n",
                meta.frame_seq,
                meta.frame_id,
                meta.wfm,
                meta.pixel_fmt,
                meta.codec,
                meta.tile_count,
                meta.wire_bytes,
                meta.decode_us,
                meta.bbox_x,
                meta.bbox_y,
                meta.bbox_w,
                meta.bbox_h,
                if connected { 1 } else { 0 },
                total_frames,
                total_bytes
            );
            let _ = send_http(&mut stream, "200 OK", "application/octet-stream", &extra, &frame);
        }
        ("POST", "/api/touch") => {
            let action = parse_u32_field(&body, "action").unwrap_or(2).min(3) as u8;
            let x = parse_u32_field(&body, "x").unwrap_or(536).min((GRID_W - 1) as u32) as u16;
            let y = parse_u32_field(&body, "y").unwrap_or(724).min((GRID_H - 1) as u32) as u16;
            let _ = tx_cmd.lock().unwrap().send(OutboundCmd::Touch { action, x, y });
            let _ = send_http(&mut stream, "200 OK", "application/json", "", b"{\"ok\":true}");
        }
        ("POST", "/api/key") => {
            let cmd = parse_u32_field(&body, "cmd").unwrap_or(5).clamp(1, 9) as u8;
            let arg = parse_u32_field(&body, "arg").unwrap_or(0).min(2) as u8;
            let _ = tx_cmd.lock().unwrap().send(OutboundCmd::Key { cmd, arg });
            let _ = send_http(&mut stream, "200 OK", "application/json", "", b"{\"ok\":true}");
        }
        ("POST", "/api/keyframe") => {
            let reason = parse_u32_field(&body, "reason").unwrap_or(4).clamp(1, 4) as u8;
            let _ = tx_cmd.lock().unwrap().send(OutboundCmd::Keyframe { reason });
            let _ = send_http(&mut stream, "200 OK", "application/json", "", b"{\"ok\":true}");
        }
        ("POST", "/api/text") => {
            if body.len() > 4096 {
                let _ = send_http(&mut stream, "413 Payload Too Large", "application/json", "", b"{\"ok\":false,\"error\":\"too large\"}");
                return;
            }
            let text = body.trim();
            if text.is_empty() {
                let _ = send_http(&mut stream, "400 Bad Request", "application/json", "", b"{\"ok\":false,\"error\":\"empty\"}");
                return;
            }
            let web_port = hub.state.lock().unwrap().web_port;
            match forward_web_text(&server_host, web_port, &token_hex, text) {
                Ok((code, resp_body)) => {
                    hub.state
                        .lock()
                        .unwrap()
                        .push_log(format!("[WEB_INPUT] HTTP {} · {} bytes sent", code, text.len()));
                    let status = if code == 200 { "200 OK" } else { "502 Bad Gateway" };
                    let _ = send_http(&mut stream, status, "application/json", "", resp_body.as_bytes());
                }
                Err(e) => {
                    let msg = format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()));
                    let _ = send_http(&mut stream, "502 Bad Gateway", "application/json", "", msg.as_bytes());
                }
            }
        }
        _ => {
            let _ = send_http(&mut stream, "404 Not Found", "text/plain", "", b"not found");
        }
    }
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 8766;
    let mut ui_bind = "127.0.0.1:8780".to_string();
    let mut token_hex_arg: Option<String> = None;
    let mut token_file: Option<String> = None;
    let mut epdc_delay_ms: u64 = 0;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--host" if i + 1 < args.len() => { host = args[i + 1].clone(); i += 2; }
            "--port" if i + 1 < args.len() => { port = args[i + 1].parse().unwrap_or(8766); i += 2; }
            "--ui-bind" if i + 1 < args.len() => { ui_bind = args[i + 1].clone(); i += 2; }
            "--token-hex" if i + 1 < args.len() => { token_hex_arg = Some(args[i + 1].clone()); i += 2; }
            "--token-file" if i + 1 < args.len() => { token_file = Some(args[i + 1].clone()); i += 2; }
            "--epdc-delay-ms" if i + 1 < args.len() => { epdc_delay_ms = args[i + 1].parse().unwrap_or(0); i += 2; }
            _ => { i += 1; }
        }
    }

    let token_hex = if let Some(h) = token_hex_arg {
        h.trim().to_string()
    } else {
        let resolved_path = if let Some(p) = token_file {
            std::path::PathBuf::from(p)
        } else {
            let def = default_token_path();
            if def.is_file() {
                def
            } else {
                std::path::PathBuf::from("/tmp/inkcast_token.hex")
            }
        };
        std::fs::read_to_string(&resolved_path)
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("failed to read --token-file {} (or pass --token-hex): {}", resolved_path.display(), e),
                )
            })?
            .trim()
            .to_string()
    };
    let token = parse_token_hex(&token_hex)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid 64-hex token"))?;

    let hub = Arc::new(SimHub {
        state: Mutex::new(SharedState::new(format!("{}:{}", host, port))),
        frame_cv: Condvar::new(),
    });

    let (tx_cmd, rx_cmd) = mpsc::channel::<OutboundCmd>();
    let hub_cli = Arc::clone(&hub);
    let host_cli = host.clone();
    std::thread::spawn(move || {
        run_inkcast_client(host_cli, port, token, epdc_delay_ms, hub_cli, rx_cmd);
    });

    let listener = TcpListener::bind(&ui_bind)?;
    eprintln!(
        "kpw4-sim: UI listening on http://{}  (upstream inkcast_server={}:{})",
        ui_bind, host, port
    );

    let mut sim_cookie_raw = [0u8; 16];
    fill_csprng(&mut sim_cookie_raw)?;
    let sim_cookie: String = sim_cookie_raw.iter().map(|b| format!("{:02x}", b)).collect();

    let active_conns = Arc::new(AtomicUsize::new(0));
    let tx_shared = Arc::new(Mutex::new(tx_cmd));
    for conn in listener.incoming() {
        let mut stream = match conn {
            Ok(s) => s,
            Err(_) => continue,
        };
        if active_conns.fetch_add(1, Ordering::AcqRel) >= MAX_HTTP_CONNS {
            active_conns.fetch_sub(1, Ordering::AcqRel);
            let _ = send_http(&mut stream, "503 Service Unavailable", "text/plain", "", b"busy");
            continue;
        }
        let hub_c = Arc::clone(&hub);
        let tx_c = tx_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let host_c = host.clone();
        let tok_c = token_hex.clone();
        let cookie_c = sim_cookie.clone();
        let ac_c = Arc::clone(&active_conns);
        std::thread::spawn(move || {
            let _guard = ConnGuard(ac_c);
            handle_http_conn(stream, hub_c, Mutex::new(tx_c), host_c, tok_c, cookie_c);
        });
    }
    Ok(())
}

const SIM_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>InkCast · KPW4 桌面交互模拟器</title>
<style>
  :root {
    --bg: #121417;
    --panel: #1b1f25;
    --panel-border: #2b313c;
    --text: #e6ebf2;
    --muted: #8b95a5;
    --accent: #4ea8de;
    --ok: #38b000;
    --warn: #f59e0b;
    --bad: #ef4444;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    min-height: 100vh;
    background: radial-gradient(circle at 25% 15%, #1d222b 0%, #0f1115 70%);
    color: var(--text);
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Noto Sans CJK SC", sans-serif;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 20px;
  }
  .layout {
    display: flex;
    gap: 28px;
    align-items: flex-start;
    max-width: 1200px;
    width: 100%;
    justify-content: center;
    flex-wrap: wrap;
  }
  /* Kindle Paperwhite 4 Physical Bezel */
  .kpw4-device {
    background: linear-gradient(145deg, #27292e 0%, #17191d 55%, #111316 100%);
    padding: 28px 26px 56px 26px;
    border-radius: 26px;
    box-shadow:
      0 26px 60px rgba(0, 0, 0, 0.65),
      inset 0 1px 1px rgba(255, 255, 255, 0.12),
      inset 0 -2px 6px rgba(0, 0, 0, 0.7);
    border: 1px solid #2e323a;
    position: relative;
    user-select: none;
    -webkit-user-select: none;
  }
  .screen-frame {
    position: relative;
    width: min(500px, 86vw);
    aspect-ratio: 1072 / 1448;
    background: #e9e6dc;
    border-radius: 3px;
    overflow: hidden;
    box-shadow: inset 0 0 0 1px rgba(0,0,0,0.45), 0 0 0 2px #0c0d10;
    cursor: pointer;
    touch-action: none;
  }
  canvas#screen {
    width: 100%;
    height: 100%;
    display: block;
    background: #efede6;
  }
  canvas#overlay {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    pointer-events: none;
  }
  .flash-layer {
    position: absolute;
    inset: 0;
    pointer-events: none;
    opacity: 0;
    background: #111;
    transition: opacity 70ms linear;
  }
  .kpw4-chin {
    position: absolute;
    bottom: 16px;
    left: 0;
    right: 0;
    text-align: center;
    font-size: 16px;
    letter-spacing: 2.5px;
    font-weight: 500;
    color: rgba(255, 255, 255, 0.32);
    font-family: Georgia, serif;
  }
  .coord-pill {
    position: absolute;
    right: 8px;
    bottom: 8px;
    background: rgba(15, 17, 21, 0.72);
    color: #d6dde8;
    font-size: 11px;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    padding: 3px 7px;
    border-radius: 4px;
    pointer-events: none;
  }

  /* Right Sidebar */
  .sidebar {
    width: 390px;
    max-width: 92vw;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .card {
    background: var(--panel);
    border: 1px solid var(--panel-border);
    border-radius: 12px;
    padding: 14px 16px;
  }
  .card h3 {
    margin: 0 0 10px 0;
    font-size: 13px;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--muted);
    display: flex;
    justify-content: space-between;
    align-items: center;
  }
  .status-row {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 14px;
    font-weight: 600;
  }
  .dot {
    width: 10px;
    height: 10px;
    border-radius: 50%;
    background: var(--warn);
    box-shadow: 0 0 8px currentColor;
  }
  .dot.ok { background: var(--ok); color: var(--ok); }
  .dot.bad { background: var(--bad); color: var(--bad); }
  .sub-meta {
    margin-top: 4px;
    font-size: 12px;
    color: var(--muted);
    font-family: ui-monospace, monospace;
  }

  .btn-grid {
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    gap: 8px;
  }
  button {
    background: #252b35;
    color: var(--text);
    border: 1px solid #353d4b;
    border-radius: 8px;
    padding: 8px 10px;
    font-size: 13px;
    cursor: pointer;
    transition: background 120ms, border-color 120ms, transform 60ms;
  }
  button:hover { background: #2f3745; border-color: #4b5669; }
  button:active { transform: scale(0.97); }
  button.active {
    background: rgba(78, 168, 222, 0.2);
    border-color: var(--accent);
    color: #9ad4f8;
    font-weight: 600;
  }
  button.primary {
    background: #2563eb;
    border-color: #3b82f6;
    color: #fff;
    font-weight: 600;
  }
  button.primary:hover { background: #1d4ed8; }

  .metrics {
    display: grid;
    grid-template-columns: repeat(2, 1fr);
    gap: 8px;
  }
  .metric {
    background: #14181e;
    border: 1px solid #252b34;
    border-radius: 8px;
    padding: 8px 10px;
  }
  .metric .k { font-size: 11px; color: var(--muted); }
  .metric .v {
    font-size: 15px;
    font-weight: 600;
    margin-top: 2px;
    font-family: ui-monospace, monospace;
  }
  .badge {
    display: inline-block;
    padding: 1px 6px;
    border-radius: 4px;
    font-size: 12px;
    background: #2a3240;
    color: #93c5fd;
  }
  .badge.GC16 { background: #3f2d56; color: #d8b4fe; }
  .badge.GL16, .badge.GLR16 { background: #1f3b2c; color: #86efac; }
  .badge.A2, .badge.DU { background: #422c18; color: #fcd34d; }

  .toggle-row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    font-size: 13px;
    margin: 7px 0;
  }
  .slider-row {
    display: flex;
    align-items: center;
    gap: 10px;
    font-size: 13px;
    margin-top: 8px;
  }
  .slider-row input[type=range] { flex: 1; accent-color: var(--accent); }

  textarea#zhInput {
    width: 100%;
    height: 68px;
    background: #14181e;
    color: var(--text);
    border: 1px solid #2e3643;
    border-radius: 8px;
    padding: 8px 10px;
    font-size: 13px;
    resize: vertical;
  }
  .input-foot {
    display: flex;
    justify-content: space-between;
    align-items: center;
    margin-top: 8px;
    font-size: 12px;
    color: var(--muted);
  }
  .log-box {
    background: #0e1116;
    border: 1px solid #222730;
    border-radius: 8px;
    padding: 8px 10px;
    height: 130px;
    overflow-y: auto;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 11px;
    line-height: 1.5;
    color: #a9b4c6;
  }
  .hint {
    font-size: 11px;
    color: var(--muted);
    margin-top: 6px;
    line-height: 1.45;
  }

  /* Immersive Fullscreen Reader Mode */
  body.fs-mode {
    padding: 0;
    background: #0c0d10;
    overflow: hidden;
  }
  body.fs-mode .layout {
    max-width: none;
    height: 100vh;
    width: 100vw;
    align-items: center;
    justify-content: center;
    gap: 0;
  }
  body.fs-mode .sidebar { display: none; }
  body.fs-mode .kpw4-device {
    background: none;
    padding: 0;
    border-radius: 0;
    border: none;
    box-shadow: none;
    height: 100vh;
    display: flex;
    align-items: center;
    justify-content: center;
  }
  body.fs-mode .kpw4-chin,
  body.fs-mode .coord-pill { display: none; }
  body.fs-mode .screen-frame {
    height: 100vh;
    width: auto;
    max-width: 100vw;
    border-radius: 0;
    box-shadow: none;
  }
  .fs-fab {
    display: none;
    position: fixed;
    top: 12px;
    right: 12px;
    z-index: 50;
    gap: 6px;
    opacity: 0.25;
    transition: opacity 150ms;
  }
  .fs-fab:hover { opacity: 0.95; }
  body.fs-mode .fs-fab { display: flex; }
  .fs-fab button {
    padding: 6px 10px;
    font-size: 12px;
    background: rgba(20, 24, 30, 0.88);
    border-color: rgba(255, 255, 255, 0.2);
  }
</style>
</head>
<body>
<div class="fs-fab">
  <button onclick="sendKey(1,0)">返回</button>
  <button onclick="sendKey(5,0)">全刷</button>
  <button onclick="cycleTone()">切换画质</button>
  <button onclick="toggleFullscreen(false)">退出全屏 (F)</button>
</div>
<div class="layout">
  <div class="kpw4-device">
    <div class="screen-frame" id="screenFrame">
      <canvas id="screen" width="1072" height="1448"></canvas>
      <canvas id="overlay" width="1072" height="1448"></canvas>
      <div class="flash-layer" id="flashLayer"></div>
      <div class="coord-pill" id="coordPill">1072×1448</div>
    </div>
    <div class="kpw4-chin">kindle</div>
  </div>

  <div class="sidebar">
    <div class="card">
      <div class="status-row">
        <span class="dot" id="connDot"></span>
        <span id="connText">正在连接 InkCast 服务端...</span>
      </div>
      <div class="sub-meta" id="connMeta">等待握手与首帧...</div>
    </div>

    <div class="card">
      <h3>KPW4 刷新模式与按键 <span id="modeBadge" class="badge">ADAPT</span></h3>
      <div class="btn-grid" style="margin-bottom:8px;">
        <button id="mode0" class="active" onclick="setMode(0)">自适应 ADAPT</button>
        <button id="mode1" onclick="setMode(1)">极速 FAST</button>
        <button id="mode2" onclick="setMode(2)">高清 CRISP</button>
      </div>
      <div class="btn-grid">
        <button onclick="sendKey(5,0)">全刷 GC16</button>
        <button onclick="sendKey(1,0)">返回 BACK</button>
        <button onclick="sendKey(2,0)">主页 HOME</button>
        <button onclick="sendKey(3,0)">上翻 VOL+</button>
        <button onclick="sendKey(4,0)">下翻 VOL-</button>
        <button class="primary" onclick="toggleFullscreen()">全屏阅读 (F)</button>
      </div>
      <div class="hint">
        点按屏幕右侧下一页 / 左侧上一页，按住上下拖动触发 A2 滑动与 150ms GL16 精修；键盘支持 ← / → / Space / F(全屏) / G(全刷) / B(返回)。
      </div>
    </div>

    <div class="card">
      <h3>墨水屏画质与防频闪 <span id="toneBadge" class="badge">阅读高对比</span></h3>
      <div class="btn-grid" style="margin-bottom:8px;">
        <button id="tone0" class="active" onclick="setTone(0)">阅读高对比</button>
        <button id="tone1" onclick="setTone(1)">标准 LUT</button>
        <button id="tone2" onclick="setTone(2)">夜间反色</button>
      </div>
      <label class="toggle-row">
        <span>正文极速黑白 Y1（~18KB/页 · 插图自动切 Y4）</span>
        <input type="checkbox" id="optUltraLiteY1">
      </label>
      <label class="toggle-row">
        <span>防频闪（阅读专注屏蔽顶部金币/广告条）</span>
        <input type="checkbox" id="optAntiFlicker" checked>
      </label>
      <label class="toggle-row">
        <span>滚轮翻页（取消勾选则滚轮滑动列表）</span>
        <input type="checkbox" id="optWheelPage" checked>
      </label>
      <label class="toggle-row">
        <span>波形闪烁模拟（GC16 反色 / GL16 精修）</span>
        <input type="checkbox" id="optFlash" checked>
      </label>
      <label class="toggle-row">
        <span>高亮脏区 BBox（32×32 Tile 差分框）</span>
        <input type="checkbox" id="optBbox">
      </label>
      <label class="toggle-row">
        <span>显示触控翻页分区提示</span>
        <input type="checkbox" id="optZones">
      </label>
      <div class="slider-row">
        <span>前光亮度</span>
        <input type="range" id="optFrontlight" min="0" max="24" value="14">
        <span id="flVal" style="width:22px;text-align:right;font-family:monospace;">14</span>
      </div>
    </div>

    <div class="card">
      <h3>协议实时遥测</h3>
      <div class="metrics">
        <div class="metric"><div class="k">帧 ID / 波形</div><div class="v" id="mFrame">—</div></div>
        <div class="metric"><div class="k">格式 / 编码</div><div class="v" id="mFmt">—</div></div>
        <div class="metric"><div class="k">脏块 (32×32)</div><div class="v" id="mTiles">—</div></div>
        <div class="metric"><div class="k">线包 / 解码</div><div class="v" id="mWire">—</div></div>
        <div class="metric"><div class="k">累计帧数</div><div class="v" id="mTotalFrames">0</div></div>
        <div class="metric"><div class="k">累计流量</div><div class="v" id="mTotalBytes">0 KB</div></div>
      </div>
    </div>

    <div class="card">
      <h3>中文协同输入（经服务端 Web API）</h3>
      <textarea id="zhInput" placeholder="输入书名、作者或段评内容，按 Ctrl+Enter 发送..."></textarea>
      <div class="input-foot">
        <span id="zhStatus">就绪</span>
        <button class="primary" onclick="sendText()">发送到后端</button>
      </div>
    </div>

    <div class="card">
      <h3>协议事件日志</h3>
      <div class="log-box" id="logBox"></div>
    </div>
  </div>
</div>

<script>
const W = 1072, H = 1448;
const screen = document.getElementById('screen');
const ctx = screen.getContext('2d');
const overlay = document.getElementById('overlay');
const octx = overlay.getContext('2d');
const flashLayer = document.getElementById('flashLayer');
const imgData = ctx.createImageData(W, H);

let lastY8 = new Uint8Array(W * H);
lastY8.fill(255);
let hasFrame = false;
let frameSeq = 0;
let tonePreset = 0;
let lastBbox = null;
let bboxUntil = 0;
let touchRipples = [];
let wheelLockUntil = 0;

const optUltraLiteY1 = document.getElementById('optUltraLiteY1');
const optAntiFlicker = document.getElementById('optAntiFlicker');
const optWheelPage = document.getElementById('optWheelPage');
const optFlash = document.getElementById('optFlash');
const optBbox = document.getElementById('optBbox');
const optZones = document.getElementById('optZones');
const optFrontlight = document.getElementById('optFrontlight');
const flVal = document.getElementById('flVal');

const lutR = new Uint8Array(256);
const lutG = new Uint8Array(256);
const lutB = new Uint8Array(256);
function rebuildDisplayLut() {
  const fl = Number(optFrontlight.value) / 24.0;
  const whiteR = Math.round(212 + 36 * fl);
  const whiteG = Math.round(210 + 34 * fl);
  const whiteB = Math.round(202 + 34 * fl);
  const blackR = Math.round(24 + 8 * fl);
  const blackG = Math.round(24 + 8 * fl);
  const blackB = Math.round(25 + 8 * fl);
  for (let i = 0; i < 256; i++) {
    const t = i / 255.0;
    lutR[i] = Math.round(blackR + (whiteR - blackR) * t);
    lutG[i] = Math.round(blackG + (whiteG - blackG) * t);
    lutB[i] = Math.round(blackB + (whiteB - blackB) * t);
  }
}
rebuildDisplayLut();

optFrontlight.addEventListener('input', () => {
  flVal.textContent = optFrontlight.value;
  rebuildDisplayLut();
  if (hasFrame) paintY8Rect(0, 0, W, H);
});
optUltraLiteY1.addEventListener('change', () => {
  sendKey(9, optUltraLiteY1.checked ? 1 : 0);
});
optAntiFlicker.addEventListener('change', () => {
  sendKey(8, optAntiFlicker.checked ? 0 : 1);
});
optZones.addEventListener('change', drawOverlay);
optBbox.addEventListener('change', drawOverlay);

function paintY8Rect(rx, ry, rw, rh) {
  const d = imgData.data;
  for (let row = 0; row < rh; row++) {
    let si = (ry + row) * W + rx;
    let di = si * 4;
    for (let col = 0; col < rw; col++, si++, di += 4) {
      const v = lastY8[si];
      d[di]     = lutR[v];
      d[di + 1] = lutG[v];
      d[di + 2] = lutB[v];
      d[di + 3] = 255;
    }
  }
  ctx.putImageData(imgData, 0, 0, rx, ry, rw, rh);
}

function triggerWaveformFlash(wfm) {
  if (!optFlash.checked) return;
  if (wfm === 'GC16') {
    flashLayer.style.background = '#111';
    flashLayer.style.opacity = '0.82';
    setTimeout(() => { flashLayer.style.opacity = '0'; }, 140);
  } else if (wfm === 'GL16' || wfm === 'GLR16') {
    flashLayer.style.background = '#fff';
    flashLayer.style.opacity = '0.22';
    setTimeout(() => { flashLayer.style.opacity = '0'; }, 80);
  } else if (wfm === 'DU4') {
    flashLayer.style.background = '#222';
    flashLayer.style.opacity = '0.08';
    setTimeout(() => { flashLayer.style.opacity = '0'; }, 45);
  }
}

function drawOverlay() {
  octx.clearRect(0, 0, W, H);
  const now = performance.now();

  if (optZones.checked) {
    octx.save();
    octx.fillStyle = 'rgba(59, 130, 246, 0.08)';
    octx.fillRect(0, 0, 340, H);
    octx.fillStyle = 'rgba(16, 185, 129, 0.06)';
    octx.fillRect(340, 0, W - 340, H);
    octx.strokeStyle = 'rgba(59, 130, 246, 0.45)';
    octx.lineWidth = 3;
    octx.setLineDash([14, 10]);
    octx.beginPath();
    octx.moveTo(340, 0);
    octx.lineTo(340, H);
    octx.stroke();
    octx.fillStyle = 'rgba(30, 64, 175, 0.72)';
    octx.font = 'bold 34px sans-serif';
    octx.fillText('◀ 上一页', 84, H / 2);
    octx.fillStyle = 'rgba(6, 95, 70, 0.72)';
    octx.fillText('下一页 ▶', 620, H / 2);
    octx.restore();
  }

  if (optBbox.checked && lastBbox && now < bboxUntil) {
    octx.save();
    octx.strokeStyle = '#f59e0b';
    octx.lineWidth = 4;
    octx.setLineDash([12, 8]);
    octx.strokeRect(lastBbox[0] + 2, lastBbox[1] + 2, Math.max(0, lastBbox[2] - 4), Math.max(0, lastBbox[3] - 4));
    octx.restore();
  }

  touchRipples = touchRipples.filter(r => now - r.t < 420);
  for (const r of touchRipples) {
    const p = (now - r.t) / 420;
    octx.save();
    octx.beginPath();
    octx.arc(r.x, r.y, 14 + p * 36, 0, Math.PI * 2);
    octx.strokeStyle = `rgba(37, 99, 235, ${(1 - p) * 0.75})`;
    octx.lineWidth = 4;
    octx.stroke();
    octx.restore();
  }

  if (touchRipples.length > 0 || (optBbox.checked && now < bboxUntil)) {
    requestAnimationFrame(drawOverlay);
  }
}

function mapCoords(ev) {
  const rect = screen.getBoundingClientRect();
  const x = Math.max(0, Math.min(W - 1, Math.round(((ev.clientX - rect.left) / rect.width) * W)));
  const y = Math.max(0, Math.min(H - 1, Math.round(((ev.clientY - rect.top) / rect.height) * H)));
  return { x, y };
}

let touchQueue = Promise.resolve();
function sendTouch(action, x, y) {
  touchQueue = touchQueue.then(async () => {
    try {
      await fetch('/api/touch', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ action, x, y })
      });
    } catch (_) {}
  });
  return touchQueue;
}

async function sendKey(cmd, arg) {
  try {
    await fetch('/api/key', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ cmd, arg })
    });
    refreshStateOnce();
  } catch (_) {}
}

function setMode(m) {
  for (let i = 0; i < 3; i++) {
    document.getElementById('mode' + i).classList.toggle('active', i === m);
  }
  document.getElementById('modeBadge').textContent = m === 1 ? 'FAST' : (m === 2 ? 'CRISP' : 'ADAPT');
  sendKey(6, m);
}

function setTone(t) {
  tonePreset = t;
  for (let i = 0; i < 3; i++) {
    document.getElementById('tone' + i).classList.toggle('active', i === t);
  }
  document.getElementById('toneBadge').textContent = t === 1 ? '标准 LUT' : (t === 2 ? '夜间反色' : '阅读高对比');
  sendKey(7, t);
}

function cycleTone() {
  setTone((tonePreset + 1) % 3);
}

async function reqKeyframe() {
  try {
    await fetch('/api/keyframe', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ reason: 4 })
    });
  } catch (_) {}
}

async function sendText() {
  const el = document.getElementById('zhInput');
  const st = document.getElementById('zhStatus');
  const v = el.value.trim();
  if (!v) return;
  st.textContent = '发送中...';
  try {
    const r = await fetch('/api/text', { method: 'POST', body: v });
    st.textContent = r.ok ? '已发送至后端 ✓' : ('发送失败: ' + r.status);
    if (r.ok) el.value = '';
    refreshStateOnce();
  } catch (e) {
    st.textContent = '网络错误';
  }
}

document.getElementById('zhInput').addEventListener('keydown', (e) => {
  if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
    e.preventDefault();
    sendText();
  }
});

let isDown = false;
let lastMoveTs = 0;
const coordPill = document.getElementById('coordPill');

screen.addEventListener('pointerdown', (ev) => {
  ev.preventDefault();
  screen.setPointerCapture(ev.pointerId);
  isDown = true;
  const { x, y } = mapCoords(ev);
  coordPill.textContent = `DOWN (${x}, ${y})`;
  touchRipples.push({ x, y, t: performance.now() });
  drawOverlay();
  sendTouch(0, x, y);
});

screen.addEventListener('pointermove', (ev) => {
  const { x, y } = mapCoords(ev);
  coordPill.textContent = isDown ? `DRAG (${x}, ${y})` : `(${x}, ${y})`;
  if (!isDown) return;
  const now = performance.now();
  if (now - lastMoveTs >= 28) {
    lastMoveTs = now;
    sendTouch(1, x, y);
  }
});

function finishPointer(ev, action) {
  if (!isDown) return;
  isDown = false;
  const { x, y } = mapCoords(ev);
  coordPill.textContent = `(${x}, ${y})`;
  sendTouch(action, x, y);
}
screen.addEventListener('pointerup', (ev) => finishPointer(ev, 2));
screen.addEventListener('pointercancel', (ev) => finishPointer(ev, 3));

// Mouse wheel support: page-turn mode (tap left/right) or smooth list-scroll mode (drag)
screen.addEventListener('wheel', (ev) => {
  ev.preventDefault();
  const now = performance.now();
  if (now < wheelLockUntil) return;
  const down = ev.deltaY > 0;
  if (optWheelPage.checked) {
    wheelLockUntil = now + 260;
    const tx = down ? 880 : 160;
    touchRipples.push({ x: tx, y: 724, t: now });
    drawOverlay();
    sendTouch(0, tx, 724).then(() => sendTouch(2, tx, 724));
  } else {
    wheelLockUntil = now + 180;
    const y0 = down ? 960 : 480;
    const y1 = down ? 560 : 880;
    sendTouch(0, 536, y0)
      .then(() => sendTouch(1, 536, Math.round((y0 + y1) / 2)))
      .then(() => sendTouch(1, 536, y1))
      .then(() => sendTouch(2, 536, y1));
  }
}, { passive: false });

window.addEventListener('keydown', (ev) => {
  if (document.activeElement === document.getElementById('zhInput')) return;
  if (ev.key === 'ArrowRight' || ev.key === ' ' || ev.key === 'PageDown') {
    ev.preventDefault();
    touchRipples.push({ x: 880, y: 724, t: performance.now() });
    drawOverlay();
    sendTouch(0, 880, 724).then(() => sendTouch(2, 880, 724));
  } else if (ev.key === 'ArrowLeft' || ev.key === 'PageUp') {
    ev.preventDefault();
    touchRipples.push({ x: 160, y: 724, t: performance.now() });
    drawOverlay();
    sendTouch(0, 160, 724).then(() => sendTouch(2, 160, 724));
  } else if (ev.key === 'f' || ev.key === 'F') {
    ev.preventDefault();
    toggleFullscreen();
  } else if (ev.key === 'g' || ev.key === 'G') {
    sendKey(5, 0);
  } else if (ev.key === 'b' || ev.key === 'B') {
    sendKey(1, 0);
  } else if (ev.key === 'Escape') {
    if (document.body.classList.contains('fs-mode')) {
      toggleFullscreen(false);
    } else {
      sendKey(1, 0);
    }
  } else if (ev.key === 'h' || ev.key === 'H') {
    sendKey(2, 0);
  }
});

function toggleFullscreen(force) {
  const enable = typeof force === 'boolean' ? force : !document.body.classList.contains('fs-mode');
  document.body.classList.toggle('fs-mode', enable);
  try { localStorage.setItem('inkcast_fs', enable ? '1' : '0'); } catch (_) {}
  if (enable) {
    if (!document.fullscreenElement && document.documentElement.requestFullscreen) {
      document.documentElement.requestFullscreen().catch(() => {});
    }
  } else if (document.fullscreenElement && document.exitFullscreen) {
    document.exitFullscreen().catch(() => {});
  }
}
document.addEventListener('fullscreenchange', () => {
  if (!document.fullscreenElement && document.body.classList.contains('fs-mode')) {
    document.body.classList.remove('fs-mode');
    try { localStorage.setItem('inkcast_fs', '0'); } catch (_) {}
  }
});
// Restore fullscreen preference or honor ?fullscreen=1
(function initFs() {
  const params = new URLSearchParams(location.search);
  const wantFs = params.get('fullscreen') === '1' || (() => {
    try { return localStorage.getItem('inkcast_fs') === '1'; } catch (_) { return false; }
  })();
  if (wantFs) document.body.classList.add('fs-mode');
})();

function updateMetricsFromHeaders(h) {
  const fid = h.get('X-Frame-Id') || '0';
  const wfm = h.get('X-Wfm') || 'DU4';
  const pfmt = h.get('X-Pixel-Fmt') || 'Y4';
  const cod = h.get('X-Codec') || 'LZ4';
  const tiles = h.get('X-Tile-Count') || '0';
  const wb = Number(h.get('X-Wire-Bytes') || '0');
  const dec = h.get('X-Decode-Us') || '0';
  const tf = h.get('X-Total-Frames') || '0';
  const tb = Number(h.get('X-Total-Bytes') || '0');
  const bbox = (h.get('X-Bbox') || '0,0,0,0').split(',').map(Number);

  const mFrameEl = document.getElementById('mFrame');
  mFrameEl.textContent = `#${fid} `;
  const badge = document.createElement('span');
  badge.className = 'badge ' + wfm.replace(/[^A-Za-z0-9_-]/g, '');
  badge.textContent = wfm;
  mFrameEl.appendChild(badge);
  document.getElementById('mFmt').textContent = `${pfmt} / ${cod}`;
  document.getElementById('mTiles').textContent = `${tiles} / 1564`;
  document.getElementById('mWire').textContent = `${(wb / 1024).toFixed(1)} KB · ${dec}µs`;
  document.getElementById('mTotalFrames').textContent = tf;
  document.getElementById('mTotalBytes').textContent = tb > 1048576 ? `${(tb / 1048576).toFixed(2)} MB` : `${(tb / 1024).toFixed(1)} KB`;

  lastBbox = bbox;
  bboxUntil = performance.now() + 750;
  triggerWaveformFlash(wfm);
  drawOverlay();
}

async function pollFrameLoop() {
  while (true) {
    try {
      const resp = await fetch(`/api/frame.patch?after=${frameSeq}`, { cache: 'no-store' });
      if (resp.status === 200) {
        const seq = Number(resp.headers.get('X-Frame-Seq') || '0');
        const buf = await resp.arrayBuffer();
        if (buf.byteLength >= 16) {
          const dv = new DataView(buf);
          const rx = dv.getUint16(4, true);
          const ry = dv.getUint16(6, true);
          const rw = dv.getUint16(8, true);
          const rh = dv.getUint16(10, true);
          const pix = new Uint8Array(buf, 16);
          if (pix.byteLength === rw * rh && rx + rw <= W && ry + rh <= H) {
            frameSeq = seq;
            hasFrame = true;
            if (rx === 0 && ry === 0 && rw === W && rh === H) {
              lastY8.set(pix);
            } else {
              for (let row = 0; row < rh; row++) {
                lastY8.set(pix.subarray(row * rw, (row + 1) * rw), (ry + row) * W + rx);
              }
            }
            paintY8Rect(rx, ry, rw, rh);
            updateMetricsFromHeaders(resp.headers);
            refreshStateOnce();
          }
        }
      } else if (resp.status !== 204) {
        await new Promise(r => setTimeout(r, 500));
      }
    } catch (_) {
      await new Promise(r => setTimeout(r, 600));
    }
  }
}

async function refreshStateOnce() {
  try {
    const r = await fetch('/api/state', { cache: 'no-store' });
    if (!r.ok) return;
    const s = await r.json();
    const dot = document.getElementById('connDot');
    const txt = document.getElementById('connText');
    const meta = document.getElementById('connMeta');
    dot.className = 'dot ' + (s.connected ? 'ok' : 'bad');
    txt.textContent = s.connected ? '已连接 InkCast 服务端' : '未连接（自动重连中）';
    meta.textContent = `${s.target} · ${s.status}`;

    for (let i = 0; i < 3; i++) {
      document.getElementById('mode' + i).classList.toggle('active', i === s.mode);
      document.getElementById('tone' + i).classList.toggle('active', i === s.tone_preset);
    }
    tonePreset = s.tone_preset || 0;
    document.getElementById('modeBadge').textContent = s.mode === 1 ? 'FAST' : (s.mode === 2 ? 'CRISP' : 'ADAPT');
    document.getElementById('toneBadge').textContent = tonePreset === 1 ? '标准 LUT' : (tonePreset === 2 ? '夜间反色' : '阅读高对比');
    if (typeof s.anti_flicker === 'boolean') {
      optAntiFlicker.checked = s.anti_flicker;
    }
    if (typeof s.ultra_lite_y1 === 'boolean') {
      optUltraLiteY1.checked = s.ultra_lite_y1;
    }

    const logBox = document.getElementById('logBox');
    logBox.textContent = (s.logs || []).join('\n');
    logBox.scrollTop = logBox.scrollHeight;
  } catch (_) {}
}

refreshStateOnce();
setInterval(refreshStateOnce, 2500);
pollFrameLoop();
</script>
</body>
</html>
"#;
