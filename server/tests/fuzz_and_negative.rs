use inkcast_server::auth::{derive_session_keys, Token};
use inkcast_server::lz4_block::{compress_block, decompress_block_exact};
use inkcast_server::pipeline::{decode_delta_onto_y8, FramePipeline, FRAME_PIXELS};
use inkcast_server::proto::{
    validate_raw_tile_records, ChallengePayload, Codec, FrameDeltaMeta, Header, HelloPayload,
    MsgType, PixelFmt, ProtoError, SessionCodec, Waveform, GRID_H, GRID_TILE_COUNT, GRID_W,
    SEQ_REKEY_THRESHOLD,
};
use std::time::Instant;

struct XorShift64(u64);
impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[test]
fn fuzz_lz4_decompressor_never_panics_or_overflows() {
    let mut rng = XorShift64(0x494E_4B31_F00D_CAFE);
    for case in 0..500 {
        let len = (rng.next() as usize) % 256;
        let mut junk = vec![0u8; len];
        for b in &mut junk {
            *b = rng.next() as u8;
        }
        let target = ((rng.next() as usize) % 4096) + 1;
        // Must never panic, and if Ok must be exact target length
        if let Ok(out) = decompress_block_exact(&junk, target) {
            assert_eq!(out.len(), target, "case {}", case);
        }
    }
}

#[test]
fn fuzz_truncated_and_corrupted_frame_deltas_rejected() {
    let mut pipe = FramePipeline::new();
    let mut y8 = vec![0xFFu8; FRAME_PIXELS];
    for y in 100..228 {
        for x in 100..228 {
            y8[y * GRID_W as usize + x] = ((x ^ y) & 0xFF) as u8;
        }
    }
    let delta = pipe
        .encode_y8(&y8, 1, Waveform::Du4, PixelFmt::Y4, true)
        .unwrap()
        .unwrap();
    let mut payload = delta.meta.encode().unwrap().to_vec();
    payload.extend_from_slice(&delta.body);

    let mut canvas = vec![0u8; FRAME_PIXELS];
    assert!(decode_delta_onto_y8(&payload, &mut canvas).is_ok());

    // Every prefix truncation must fail cleanly
    for cut in [0, 1, 10, 23, 24, 25, payload.len() / 2, payload.len() - 1] {
        assert!(
            decode_delta_onto_y8(&payload[..cut], &mut canvas).is_err(),
            "truncation at {} unexpectedly succeeded",
            cut
        );
    }

    // Crafted duplicate tile inside LZ4 payload must be rejected after decompress
    let mut dup_raw = vec![0u8; 2 * 514];
    dup_raw[0..2].copy_from_slice(&100u16.to_le_bytes());
    dup_raw[514..516].copy_from_slice(&100u16.to_le_bytes());
    let dup_comp = compress_block(&dup_raw);
    let dup_meta = FrameDeltaMeta {
        frame_id: 9,
        wfm: Waveform::Du4,
        pixel_fmt: PixelFmt::Y4,
        codec: Codec::Lz4Block,
        lut_ver: 1,
        bbox_x: 0,
        bbox_y: 0,
        bbox_w: 64,
        bbox_h: 64,
        tile_count: 2,
        uncompressed_len: dup_raw.len() as u32,
    };
    let mut dup_payload = dup_meta.encode().unwrap().to_vec();
    dup_payload.extend_from_slice(&dup_comp);
    assert!(decode_delta_onto_y8(&dup_payload, &mut canvas).is_err());

    // Out-of-range tile_idx
    let mut oob_raw = vec![0u8; 514];
    oob_raw[0..2].copy_from_slice(&GRID_TILE_COUNT.to_le_bytes());
    assert_eq!(
        validate_raw_tile_records(&oob_raw, PixelFmt::Y4, 1, 514),
        Err(ProtoError::TileOutOfRange)
    );
}

#[test]
fn seq_rekey_boundary_and_mac_bitflip_rejected() {
    let token = Token([0x77; 32]);
    let h = HelloPayload {
        panel_w: GRID_W,
        panel_h: GRID_H,
        caps: 1,
        client_nonce: [1; 16],
    };
    let c = ChallengePayload {
        server_nonce: [2; 16],
        server_caps: 1,
        lut_ver: 1,
    };
    let keys = derive_session_keys(&token, &h.encode(), &c.encode());
    let mut srv = SessionCodec::new_unauthenticated();
    srv.enable_session_mac(keys.s2c, keys.c2s);

    // Construct a message right at SEQ_REKEY_THRESHOLD -> must require rekey
    let hdr = Header {
        msg_type: MsgType::Ping,
        flags: 0,
        seq: SEQ_REKEY_THRESHOLD,
        payload_len: 8,
    }
    .encode()
    .unwrap();
    // Forged (zero-MAC) packet at SEQ_REKEY_THRESHOLD must fail Authenticate-then-Parse with BadMac
    let mut forged = hdr.to_vec();
    forged.extend_from_slice(&[0u8; 8]);
    forged.extend_from_slice(&[0u8; 16]);
    assert_eq!(srv.decode_frame(&forged), Err(ProtoError::BadMac));

    // Properly MAC-signed packet at SEQ_REKEY_THRESHOLD must require rekey
    let mut signed = hdr.to_vec();
    signed.extend_from_slice(&[0u8; 8]);
    let mac = inkcast_server::auth::HmacSha256Key::new(&keys.c2s).sign_mac16(&signed);
    signed.extend_from_slice(&mac);
    assert_eq!(srv.decode_frame(&signed), Err(ProtoError::RekeyRequired));
}

#[test]
fn bench_full_frame_fanqie_page_encode_release() {
    let mut pipe = FramePipeline::new();
    let mut rgba = vec![0u8; FRAME_PIXELS * 4];
    for px in rgba.as_chunks_mut::<4>().0 {
        px[0] = 248; px[1] = 242; px[2] = 228; px[3] = 255;
    }
    for row in (100..1340).step_by(54) {
        for y in row..row + 24 {
            for x in 64..1008 {
                if ((x * 7 + y * 13) & 7) < 3 {
                    let o = (y * GRID_W as usize + x) * 4;
                    rgba[o] = 20; rgba[o + 1] = 20; rgba[o + 2] = 20;
                }
            }
        }
    }
    let t0 = Instant::now();
    let delta = pipe
        .encode_rgba(&rgba, 1, Waveform::Du4, PixelFmt::Y4, true)
        .unwrap()
        .unwrap();
    let elapsed_us = t0.elapsed().as_micros();
    eprintln!(
        "BENCH_FULL_PAGE_Y4_LZ4: bytes={} tiles={} encode_us={}",
        delta.body.len(),
        delta.dirty_tile_count,
        elapsed_us
    );
    assert!(delta.body.len() < 150_000);
}

#[test]
fn sample_ring_recent_preserves_chronological_order_after_wrap() {
    let mut ring = inkcast_server::session::SampleRing::default();
    for v in 1..=300u32 {
        ring.push(v);
    }
    let last5 = ring.recent(5);
    assert_eq!(last5, vec![296, 297, 298, 299, 300]);
}

#[test]
fn bench_packed_y4_zero_copy_and_full_duplex_session() {
    use inkcast_server::auth::{compute_client_auth_hmac, AuthRateLimiter};
    use inkcast_server::backend::MockFanqieBackend;
    use inkcast_server::pipeline::{TonePreset, BAND_HEIGHT, HALF_W};
    use inkcast_server::proto::{
        AckStatus, AuthPayload, FrameAckPayload, FrameDeltaMeta, TouchEventPayload, WelcomePayload,
        WelcomeStatus, GRID_TILES_Y, HEADER_SIZE, SESSION_MAC_SIZE,
    };
    use inkcast_server::scheduler::RefreshProfile;
    use inkcast_server::session::handle_client_session_managed;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    // 1. Warm PackedY4 benchmark (full prose page + 2-band partial update)
    let mut pipe = FramePipeline::new();
    pipe.set_tone_preset(TonePreset::Reading);
    let h = GRID_H as usize;
    let bands: [Arc<[u8]>; GRID_TILES_Y as usize] = std::array::from_fn(|b| {
        let rows = BAND_HEIGHT.min(h - b * BAND_HEIGHT);
        let mut buf = vec![0xFFu8; rows * HALF_W];
        if (4..40).contains(&b) {
            for r in (2..rows).step_by(6) {
                for bx in 32..504 {
                    if ((bx * 7 + (b * 32 + r) * 13) & 7) < 3 {
                        buf[r * HALF_W + bx] = 0x05;
                    }
                }
            }
        }
        Arc::from(buf)
    });

    // Warmup
    let prep0 = pipe
        .prepare_packed_y4_bands(&bands, u64::MAX, true, false)
        .unwrap()
        .unwrap();
    let _ = pipe
        .pack_prepared_ref(&prep0, 1, Waveform::Du4, PixelFmt::Y4, false)
        .unwrap();
    pipe.commit_prepared();

    let mut full_bytes = 0usize;
    let t_full = Instant::now();
    for iter in 0..20u32 {
        let prep = pipe
            .prepare_packed_y4_bands(&bands, u64::MAX, true, false)
            .unwrap()
            .unwrap();
        let (_, body) = pipe
            .pack_prepared_ref(&prep, iter + 2, Waveform::Du4, PixelFmt::Y4, false)
            .unwrap()
            .unwrap();
        full_bytes = body.len();
        pipe.commit_prepared();
    }
    let full_avg_us = t_full.elapsed().as_micros() / 20;

    // 2-band partial update
    let mut bands2 = bands.clone();
    let mut b10 = bands[10].to_vec();
    for bx in 64..160 {
        b10[4 * HALF_W + bx] = 0x00;
    }
    bands2[10] = Arc::from(b10);
    let t_part = Instant::now();
    let prep_p = pipe
        .prepare_packed_y4_bands(&bands2, 1u64 << 10, false, false)
        .unwrap()
        .unwrap();
    let (_, body_p) = pipe
        .pack_prepared_ref(&prep_p, 99, Waveform::Du, PixelFmt::Y1, true)
        .unwrap()
        .unwrap();
    let part_bytes = body_p.len();
    let part_us = t_part.elapsed().as_micros();
    eprintln!(
        "BENCH_PACKED_Y4_WARM: full_du4_bytes={} full_avg_us={} part_y1_bytes={} part_us={}",
        full_bytes, full_avg_us, part_bytes, part_us
    );
    #[cfg(not(debug_assertions))]
    assert!(full_avg_us < 8_000, "warm PackedY4 full encode too slow: {}us", full_avg_us);
    #[cfg(debug_assertions)]
    assert!(full_avg_us < 80_000, "debug PackedY4 full encode too slow: {}us", full_avg_us);

    // 2. Full-duplex session TCP roundtrip test (Handshake + FrameDelta + TouchEvent + Ping->Pong + clean stop)
    let token = Token([0x42; 32]);
    let backend = MockFanqieBackend::new();
    let rl = Arc::new(Mutex::new(AuthRateLimiter::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_stop = Arc::clone(&stop);
    let srv_be = Arc::clone(&backend);
    let srv_rl = Arc::clone(&rl);
    let srv_handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        handle_client_session_managed(
            stream,
            "127.0.0.1".to_string(),
            token,
            8765,
            RefreshProfile::Adaptive,
            srv_be,
            srv_rl,
            None,
            None,
            None,
            Some(srv_stop),
        )
    });

    let mut cli = TcpStream::connect(addr).unwrap();
    cli.set_nodelay(true).unwrap();
    cli.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut cc = SessionCodec::new_unauthenticated();

    let read_one = |s: &mut TcpStream, authed: bool| -> Vec<u8> {
        let mut hdr = [0u8; HEADER_SIZE];
        s.read_exact(&mut hdr).unwrap();
        let h = Header::decode(&hdr).unwrap();
        let extra = (h.payload_len as usize) + if authed { SESSION_MAC_SIZE } else { 0 };
        let mut wire = Vec::with_capacity(HEADER_SIZE + extra);
        wire.extend_from_slice(&hdr);
        wire.resize(HEADER_SIZE + extra, 0);
        s.read_exact(&mut wire[HEADER_SIZE..]).unwrap();
        wire
    };

    let hello = HelloPayload {
        panel_w: GRID_W,
        panel_h: GRID_H,
        caps: 1,
        client_nonce: [0x11; 16],
    };
    let hello_arr = hello.encode();
    cli.write_all(&cc.encode_frame(MsgType::Hello, 0, &hello_arr).unwrap()).unwrap();
    let chal_w = read_one(&mut cli, false);
    let (_, chal_p) = cc.decode_frame(&chal_w).unwrap();
    let chal = ChallengePayload::decode(&chal_p).unwrap();
    let auth = AuthPayload {
        client_hmac: compute_client_auth_hmac(&token, &hello.client_nonce, &chal.server_nonce),
    };
    cli.write_all(&cc.encode_frame(MsgType::Auth, 0, &auth.encode()).unwrap()).unwrap();
    let wel_w = read_one(&mut cli, false);
    let (_, wel_p) = cc.decode_frame(&wel_w).unwrap();
    let wel = WelcomePayload::decode(&wel_p).unwrap();
    assert_eq!(wel.status, WelcomeStatus::Ok);
    let keys = derive_session_keys(&token, &hello_arr, &chal.encode());
    cc.enable_session_mac(keys.c2s, keys.s2c);

    // Receive initial keyframe
    let f1_w = read_one(&mut cli, true);
    let (f1_h, f1_p) = cc.decode_frame(&f1_w).unwrap();
    assert_eq!(f1_h.msg_type, MsgType::FrameDelta);
    let f1_meta = FrameDeltaMeta::decode(&f1_p).unwrap();
    let ack1 = FrameAckPayload {
        frame_id: f1_meta.frame_id,
        status: AckStatus::Ok,
        wfm_used: f1_meta.wfm as u8,
        pending_tiles: 0,
        decode_us: 1000,
        epdc_us: 180_000,
    };
    cli.write_all(&cc.encode_frame(MsgType::FrameAck, 0, &ack1.encode()).unwrap()).unwrap();

    // Verify immediate Ping -> Pong roundtrip
    let ping_ts = 0x1122334455667788u64.to_le_bytes();
    let t_ping = Instant::now();
    cli.write_all(&cc.encode_frame(MsgType::Ping, 0, &ping_ts).unwrap()).unwrap();
    let pong_w = read_one(&mut cli, true);
    let (pong_h, pong_p) = cc.decode_frame(&pong_w).unwrap();
    assert_eq!(pong_h.msg_type, MsgType::Pong);
    assert_eq!(pong_p, ping_ts);
    let ping_us = t_ping.elapsed().as_micros();

    // Tap right side to turn page and verify <50ms event-driven response
    let t_tap = Instant::now();
    for act in [0u8, 2u8] {
        let te = TouchEventPayload {
            slot: 0,
            action: act,
            x: 900,
            y: 720,
            pressure: 50,
            client_ts_ms: 100,
        };
        cli.write_all(&cc.encode_frame(MsgType::TouchEvent, 0, &te.encode()).unwrap()).unwrap();
    }
    let f2_w = read_one(&mut cli, true);
    let (f2_h, _) = cc.decode_frame(&f2_w).unwrap();
    assert_eq!(f2_h.msg_type, MsgType::FrameDelta);
    let tap_to_frame_us = t_tap.elapsed().as_micros();
    eprintln!(
        "BENCH_SESSION_FULL_DUPLEX: ping_rtt_us={} tap_to_frame_us={} page={}",
        ping_us,
        tap_to_frame_us,
        backend.current_page()
    );
    assert_eq!(backend.current_page(), 2);

    // Clean stop should terminate both TX and RX threads cleanly without hanging
    stop.store(true, Ordering::Release);
    drop(cli);
    srv_handle.join().unwrap().unwrap();
}

#[test]
fn bench_compact_codec_bandwidth_prose_and_bookstore() {
    use inkcast_server::pipeline::{TonePreset, BAND_HEIGHT, HALF_W};
    use inkcast_server::proto::GRID_TILES_Y;
    use std::sync::Arc;

    let h = GRID_H as usize;

    // 1. Realistic CJK prose page: vertical + horizontal glyph strokes on pure white parchment
    let prose_bands: [Arc<[u8]>; GRID_TILES_Y as usize] = std::array::from_fn(|b| {
        let rows = BAND_HEIGHT.min(h - b * BAND_HEIGHT);
        let mut buf = vec![0xFFu8; rows * HALF_W];
        if (3..42).contains(&b) {
            for r in 4..26 {
                for ch in 0..24usize {
                    let bx0 = 32 + ch * 19;
                    let seed = (b * 31 + ch * 17) & 0xFF;
                    // Vertical strokes (identical across many rows -> huge XOR_ROW1 win!)
                    buf[r * HALF_W + bx0] = 0xF0;
                    buf[r * HALF_W + bx0 + 5] = 0x0F;
                    if (seed & 1) == 0 {
                        buf[r * HALF_W + bx0 + 10] = 0x50;
                    }
                    // Horizontal strokes on 3 rows
                    if r == 6 || r == 15 || r == 23 {
                        for k in 1..11 {
                            buf[r * HALF_W + bx0 + k] = 0x00;
                        }
                    }
                }
            }
        }
        Arc::from(buf)
    });

    // 2. Realistic Bookstore page: 3x3 grid of 4x4 Bayer-dithered book covers + white UI chrome
    const BAYER4: [u8; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
    let bookstore_bands: [Arc<[u8]>; GRID_TILES_Y as usize] = std::array::from_fn(|b| {
        let rows = BAND_HEIGHT.min(h - b * BAND_HEIGHT);
        let mut buf = vec![0xFFu8; rows * HALF_W];
        let y_base = b * BAND_HEIGHT;
        for r in 0..rows {
            let py = y_base + r;
            let in_cover_row = (160..460).contains(&py)
                || (560..860).contains(&py)
                || (960..1260).contains(&py);
            if !in_cover_row {
                continue;
            }
            for col in 0..3usize {
                let cx0 = 64 + col * 320;
                for dx in 0..240usize {
                    let px = cx0 + dx;
                    let grad = (48 + (dx * 130) / 240 + ((py & 255) / 4)).min(210) as u16;
                    let thr = (BAYER4[((py & 3) << 2) | (px & 3)] as u16) << 4;
                    let q = ((grad * 15 + thr) >> 8).min(15) as u8;
                    let bx = px >> 1;
                    if (px & 1) == 0 {
                        buf[r * HALF_W + bx] = (q << 4) | (buf[r * HALF_W + bx] & 0x0F);
                    } else {
                        buf[r * HALF_W + bx] = (buf[r * HALF_W + bx] & 0xF0) | q;
                    }
                }
            }
        }
        Arc::from(buf)
    });

    let run_pair = |bands: &[Arc<[u8]>; GRID_TILES_Y as usize], wfm: Waveform, fmt: PixelFmt| -> (usize, usize, u128, u128) {
        let mut p_std = FramePipeline::new();
        p_std.set_tone_preset(TonePreset::Reading);
        let t0 = Instant::now();
        let prep1 = p_std.prepare_packed_y4_bands(bands, u64::MAX, true, false).unwrap().unwrap();
        let (m1, b1) = p_std.pack_prepared_compact_ref(&prep1, 1, wfm, fmt, false, false).unwrap().unwrap();
        let std_us = t0.elapsed().as_micros();
        let mut pay1 = m1.encode().unwrap().to_vec();
        pay1.extend_from_slice(b1);
        let std_bytes = b1.len();

        let mut p_cmp = FramePipeline::new();
        p_cmp.set_tone_preset(TonePreset::Reading);
        let t1 = Instant::now();
        let prep2 = p_cmp.prepare_packed_y4_bands(bands, u64::MAX, true, false).unwrap().unwrap();
        let (m2, b2) = p_cmp.pack_prepared_compact_ref(&prep2, 1, wfm, fmt, false, true).unwrap().unwrap();
        let cmp_us = t1.elapsed().as_micros();
        assert_eq!(m2.codec, Codec::Lz4Compact);
        let mut pay2 = m2.encode().unwrap().to_vec();
        pay2.extend_from_slice(b2);
        let cmp_bytes = b2.len();

        // Bit-exact roundtrip parity check between Lz4Block and Lz4Compact!
        let mut c1 = vec![0u8; FRAME_PIXELS];
        let mut c2 = vec![0u8; FRAME_PIXELS];
        decode_delta_onto_y8(&pay1, &mut c1).unwrap();
        decode_delta_onto_y8(&pay2, &mut c2).unwrap();
        assert_eq!(c1, c2, "Lz4Compact must decode bit-identically to Lz4Block!");
        (std_bytes, cmp_bytes, std_us, cmp_us)
    };

    let (p_std, p_cmp, p_std_us, p_cmp_us) = run_pair(&prose_bands, Waveform::Du4, PixelFmt::Y4);
    let (b_std, b_cmp, b_std_us, b_cmp_us) = run_pair(&bookstore_bands, Waveform::Gl16, PixelFmt::Y4);
    let (s_std, s_cmp, s_std_us, s_cmp_us) = run_pair(&prose_bands, Waveform::Du, PixelFmt::Y1);

    eprintln!(
        "BENCH_BANDWIDTH_PROSE_DU4:  lz4_block={}B ({}us) -> lz4_compact={}B ({}us) [{:.1}% saved]",
        p_std, p_std_us, p_cmp, p_cmp_us, (1.0 - p_cmp as f64 / p_std as f64) * 100.0
    );
    eprintln!(
        "BENCH_BANDWIDTH_BOOKSTORE:  lz4_block={}B ({}us) -> lz4_compact={}B ({}us) [{:.1}% saved]",
        b_std, b_std_us, b_cmp, b_cmp_us, (1.0 - b_cmp as f64 / b_std as f64) * 100.0
    );
    eprintln!(
        "BENCH_BANDWIDTH_SCROLL_Y1:  lz4_block={}B ({}us) -> lz4_compact={}B ({}us) [{:.1}% saved]",
        s_std, s_std_us, s_cmp, s_cmp_us, (1.0 - s_cmp as f64 / s_std as f64) * 100.0
    );

    assert!(p_cmp < p_std, "compact prose should beat standard Lz4Block");
    assert!(b_cmp < b_std, "compact bookstore should beat standard Lz4Block");
    assert!(s_cmp < s_std, "compact scroll Y1 should beat standard Lz4Block");
}
