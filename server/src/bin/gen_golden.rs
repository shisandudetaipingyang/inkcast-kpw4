use inkcast_server::auth::{
    compute_client_auth_hmac, compute_discovery_response_hmac, compute_server_welcome_hmac,
    derive_session_keys, sha256, Token,
};
use inkcast_server::lut_v1::{BLUE_NOISE_V1_SHA256, INKCAST_BLUE_NOISE_64X64, INKCAST_LUT_V1, LUT_V1_SHA256};
use inkcast_server::pipeline::{decode_delta_onto_y8, FramePipeline, FRAME_PIXELS};
use inkcast_server::proto::{
    AuthPayload, ChallengePayload, FrameAckPayload, HelloPayload, MsgType, PixelFmt, SessionCodec,
    TouchEventPayload, Waveform, WelcomePayload, WelcomeStatus, DISCOVERY_MAGIC_RESP, GRID_H,
    GRID_W,
};
use std::fs;
use std::path::Path;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn main() {
    let out_dir = Path::new("../proto/golden");
    fs::create_dir_all(out_dir).expect("create proto/golden");

    // 1. Verify LUT & Blue-Noise SHA-256 match generated constants
    assert_eq!(hex(&sha256(&INKCAST_LUT_V1)), LUT_V1_SHA256);
    assert_eq!(hex(&sha256(&INKCAST_BLUE_NOISE_64X64)), BLUE_NOISE_V1_SHA256);

    // 2. Deterministic Auth & Handshake Vector
    let token = Token([
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef,
        0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0xfe,
        0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10,
        0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01,
    ]);
    let client_nonce = [0xA1u8; 16];
    let server_nonce = [0xB2u8; 16];
    let hello = HelloPayload {
        panel_w: GRID_W,
        panel_h: GRID_H,
        caps: 0x0000_0007,
        client_nonce,
    };
    let challenge = ChallengePayload {
        server_nonce,
        server_caps: 0x0000_0007,
        lut_ver: 1,
    };
    let hello_bytes = hello.encode();
    let challenge_bytes = challenge.encode();
    let client_hmac = compute_client_auth_hmac(&token, &client_nonce, &server_nonce);
    let server_hmac = compute_server_welcome_hmac(&token, &server_nonce, &client_nonce);
    let keys = derive_session_keys(&token, &hello_bytes, &challenge_bytes);

    let mut srv = SessionCodec::new_unauthenticated();
    let mut cli = SessionCodec::new_unauthenticated();
    let wire_hello = cli.encode_frame(MsgType::Hello, 0, &hello_bytes).unwrap();
    let wire_challenge = srv.encode_frame(MsgType::Challenge, 0, &challenge_bytes).unwrap();
    let wire_auth = cli
        .encode_frame(MsgType::Auth, 0, &AuthPayload { client_hmac }.encode())
        .unwrap();
    let wire_welcome = srv
        .encode_frame(
            MsgType::Welcome,
            0,
            &WelcomePayload {
                status: WelcomeStatus::Ok,
                web_port: 8765,
                server_hmac,
            }
            .encode(),
        )
        .unwrap();

    cli.enable_session_mac(keys.c2s, keys.s2c);
    srv.enable_session_mac(keys.s2c, keys.c2s);

    // 3. Deterministic Authenticated Touch + FrameDelta (Y4 LZ4 + Y1 LZ4) + FrameAck
    let touch = TouchEventPayload {
        slot: 0,
        action: 0,
        x: 920,
        y: 724,
        pressure: 64,
        client_ts_ms: 42000,
    };
    let wire_touch = cli
        .encode_frame(MsgType::TouchEvent, 0, &touch.encode())
        .unwrap();

    let mut pipe = FramePipeline::new();
    let mut y8 = vec![0xFFu8; FRAME_PIXELS];
    // Deterministic 2-tile pattern at (32, 64) and right-edge (1056, 1440)
    for y in 64..96 {
        for x in 32..64 {
            y8[y * GRID_W as usize + x] = (((x + y) & 0x0F) << 4) as u8;
        }
    }
    for y in 1440..1448 {
        for x in 1056..1072 {
            y8[y * GRID_W as usize + x] = 0x22;
        }
    }
    let _ = pipe.encode_y8(&vec![0xFFu8; FRAME_PIXELS], 0, Waveform::Du4, PixelFmt::Y4, true);
    let delta_y4 = pipe
        .encode_y8(&y8, 1, Waveform::Du4, PixelFmt::Y4, false)
        .unwrap()
        .unwrap();
    let mut y4_payload = delta_y4.meta.encode().unwrap().to_vec();
    y4_payload.extend_from_slice(&delta_y4.body);
    let wire_delta_y4 = srv
        .encode_frame(MsgType::FrameDelta, 0, &y4_payload)
        .unwrap();

    // Decode back to get exact expected canvas SHA-256
    let mut canvas_y4 = vec![0xFFu8; FRAME_PIXELS];
    decode_delta_onto_y8(&y4_payload, &mut canvas_y4).unwrap();
    let canvas_y4_sha = sha256(&canvas_y4);

    // Y1 delta on a third tile (96, 128)
    for y in 128..160 {
        for x in 96..128 {
            y8[y * GRID_W as usize + x] = if ((x ^ y) & 1) == 0 { 0x00 } else { 0xFF };
        }
    }
    let delta_y1 = pipe
        .encode_y8(&y8, 2, Waveform::Du, PixelFmt::Y1, false)
        .unwrap()
        .unwrap();
    let mut y1_payload = delta_y1.meta.encode().unwrap().to_vec();
    y1_payload.extend_from_slice(&delta_y1.body);
    let wire_delta_y1 = srv
        .encode_frame(MsgType::FrameDelta, 0, &y1_payload)
        .unwrap();
    let mut canvas_y1 = canvas_y4.clone();
    decode_delta_onto_y8(&y1_payload, &mut canvas_y1).unwrap();
    let canvas_y1_sha = sha256(&canvas_y1);

    let ack = FrameAckPayload {
        frame_id: 2,
        status: inkcast_server::proto::AckStatus::Ok,
        wfm_used: Waveform::Du as u8,
        pending_tiles: 0,
        decode_us: 950,
        epdc_us: 175_000,
    };
    let wire_ack = cli.encode_frame(MsgType::FrameAck, 0, &ack.encode()).unwrap();

    // UDP discovery response golden vector
    let mut disc_resp = [0u8; 64];
    disc_resp[0..4].copy_from_slice(&DISCOVERY_MAGIC_RESP.to_le_bytes());
    disc_resp[4] = 1;
    disc_resp[5] = 0;
    disc_resp[6..8].copy_from_slice(&8766u16.to_le_bytes());
    disc_resp[8..12].copy_from_slice(&[192, 168, 1, 100]);
    disc_resp[12..14].copy_from_slice(&8765u16.to_le_bytes());
    disc_resp[14..16].copy_from_slice(&0u16.to_le_bytes());
    disc_resp[16..32].copy_from_slice(&client_nonce);
    let mut disc_prefix = [0u8; 32];
    disc_prefix.copy_from_slice(&disc_resp[0..32]);
    let disc_hmac = compute_discovery_response_hmac(&token, &disc_prefix);
    disc_resp[32..64].copy_from_slice(&disc_hmac);

    // Emit JSON for inspection & Python parity tests
    let json = format!(
        r#"{{
  "version": 1,
  "lut_v1_sha256": "{}",
  "blue_noise_v1_sha256": "{}",
  "token_hex": "{}",
  "client_nonce_hex": "{}",
  "server_nonce_hex": "{}",
  "client_hmac_hex": "{}",
  "server_hmac_hex": "{}",
  "k_c2s_hex": "{}",
  "k_s2c_hex": "{}",
  "wire_hello_hex": "{}",
  "wire_challenge_hex": "{}",
  "wire_auth_hex": "{}",
  "wire_welcome_hex": "{}",
  "wire_touch_hex": "{}",
  "wire_delta_y4_hex": "{}",
  "canvas_y4_sha256": "{}",
  "wire_delta_y1_hex": "{}",
  "canvas_y1_sha256": "{}",
  "wire_ack_hex": "{}",
  "udp_disc_resp_hex": "{}"
}}
"#,
        LUT_V1_SHA256,
        BLUE_NOISE_V1_SHA256,
        hex(&token.0),
        hex(&client_nonce),
        hex(&server_nonce),
        hex(&client_hmac),
        hex(&server_hmac),
        hex(&keys.c2s),
        hex(&keys.s2c),
        hex(&wire_hello),
        hex(&wire_challenge),
        hex(&wire_auth),
        hex(&wire_welcome),
        hex(&wire_touch),
        hex(&wire_delta_y4),
        hex(&canvas_y4_sha),
        hex(&wire_delta_y1),
        hex(&canvas_y1_sha),
        hex(&wire_ack),
        hex(&disc_resp),
    );
    fs::write(out_dir.join("vectors_v1.json"), json).expect("write vectors_v1.json");

    // Also emit compact binary blob for direct zero-parser C golden test
    let mut bin = Vec::new();
    let push_blob = |dst: &mut Vec<u8>, data: &[u8]| {
        dst.extend_from_slice(&(data.len() as u32).to_le_bytes());
        dst.extend_from_slice(data);
    };
    push_blob(&mut bin, &token.0);
    push_blob(&mut bin, &keys.c2s);
    push_blob(&mut bin, &keys.s2c);
    push_blob(&mut bin, &wire_hello);
    push_blob(&mut bin, &wire_challenge);
    push_blob(&mut bin, &wire_auth);
    push_blob(&mut bin, &wire_welcome);
    push_blob(&mut bin, &wire_touch);
    push_blob(&mut bin, &wire_delta_y4);
    push_blob(&mut bin, &canvas_y4_sha);
    push_blob(&mut bin, &wire_delta_y1);
    push_blob(&mut bin, &canvas_y1_sha);
    push_blob(&mut bin, &wire_ack);
    push_blob(&mut bin, &disc_resp);
    fs::write(out_dir.join("vectors_v1.bin"), &bin).expect("write vectors_v1.bin");

    println!(
        "GOLDEN_V1_OK json={}B bin={}B delta_y4={}B delta_y1={}B",
        fs::metadata(out_dir.join("vectors_v1.json")).unwrap().len(),
        bin.len(),
        wire_delta_y4.len(),
        wire_delta_y1.len()
    );
}
