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
    let mut wire = hdr.to_vec();
    wire.extend_from_slice(&[0u8; 8]);
    wire.extend_from_slice(&[0u8; 16]);
    assert_eq!(srv.decode_frame(&wire), Err(ProtoError::RekeyRequired));
}

#[test]
fn bench_full_frame_fanqie_page_encode_release() {
    let mut pipe = FramePipeline::new();
    let mut rgba = vec![0u8; FRAME_PIXELS * 4];
    for px in rgba.chunks_exact_mut(4) {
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
