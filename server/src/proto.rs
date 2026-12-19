use crate::auth::{HmacSha256Key};

pub const MAGIC: u32 = 0x314B_4E49; // "INK1" little-endian
pub const PROTOCOL_VERSION: u8 = 1;
pub const HEADER_SIZE: usize = 16;
pub const SESSION_MAC_SIZE: usize = 16;
pub const MAX_PAYLOAD_LEN: usize = 2_097_152;
pub const SEQ_REKEY_THRESHOLD: u32 = 0xFFFF_0000;

pub const GRID_W: u16 = 1072;
pub const GRID_H: u16 = 1448;
pub const TILE_SIZE: u16 = 32;
pub const GRID_TILES_X: u16 = 34;
pub const GRID_TILES_Y: u16 = 46;
pub const GRID_TILE_COUNT: u16 = 1564;

pub const FLAG_KEYFRAME: u16 = 0x0001;
/// Header flag on `FrameDelta` instructing capable clients to show floating ▲/▼ page-scroll buttons.
pub const FLAG_SCROLL_NAV: u16 = 0x0004;
pub const FLAG_RESERVED_MASK: u16 = 0xFFFA;
/// Capability bit negotiated in Hello.caps / Challenge.server_caps enabling `Codec::Lz4Compact (2)`.
pub const CAP_COMPACT_CODEC: u32 = 0x0000_0008;
/// Capability bit negotiated in Hello.caps / Challenge.server_caps enabling `FLAG_SCROLL_NAV` & scroll cmds.
pub const CAP_SCROLL_NAV: u32 = 0x0000_0010;

pub const DISCOVERY_PORT: u16 = 8767;
pub const DISCOVERY_MAGIC_REQ: u32 = 0x444B_4E49;  // "INKD"
pub const DISCOVERY_MAGIC_RESP: u32 = 0x524B_4E49; // "INKR"
pub const DISCOVERY_REQ_SIZE: usize = 32;
pub const DISCOVERY_RESP_SIZE: usize = 64;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsgType {
    Hello = 0x01,
    Challenge = 0x02,
    Auth = 0x03,
    Welcome = 0x04,
    FrameDelta = 0x10,
    FrameAck = 0x11,
    KeyframeReq = 0x12,
    TouchEvent = 0x20,
    KeyCmd = 0x21,
    Ping = 0x30,
    Pong = 0x31,
}

impl TryFrom<u8> for MsgType {
    type Error = ProtoError;
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0x01 => Ok(Self::Hello),
            0x02 => Ok(Self::Challenge),
            0x03 => Ok(Self::Auth),
            0x04 => Ok(Self::Welcome),
            0x10 => Ok(Self::FrameDelta),
            0x11 => Ok(Self::FrameAck),
            0x12 => Ok(Self::KeyframeReq),
            0x20 => Ok(Self::TouchEvent),
            0x21 => Ok(Self::KeyCmd),
            0x30 => Ok(Self::Ping),
            0x31 => Ok(Self::Pong),
            _ => Err(ProtoError::InvalidMsgType),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waveform {
    Du = 1,
    Gc16 = 2,
    A2 = 4,
    Gl16 = 5,
    Glr16 = 6,
    Du4 = 7,
}

impl TryFrom<u8> for Waveform {
    type Error = ProtoError;
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            1 => Ok(Self::Du),
            2 => Ok(Self::Gc16),
            4 => Ok(Self::A2),
            5 => Ok(Self::Gl16),
            6 => Ok(Self::Glr16),
            7 => Ok(Self::Du4),
            _ => Err(ProtoError::InvalidField),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFmt {
    Y1 = 1,
    Y4 = 2,
    Y8 = 3,
}

impl PixelFmt {
    pub const fn tile_pixel_bytes(self) -> usize {
        match self {
            Self::Y1 => 128,
            Self::Y4 => 512,
            Self::Y8 => 1024,
        }
    }

    pub const fn tile_record_bytes(self) -> usize {
        self.tile_pixel_bytes() + 2
    }
}

impl TryFrom<u8> for PixelFmt {
    type Error = ProtoError;
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            1 => Ok(Self::Y1),
            2 => Ok(Self::Y4),
            3 => Ok(Self::Y8),
            _ => Err(ProtoError::InvalidField),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Raw = 0,
    Lz4Block = 1,
    /// Solid-tile elision + row-XOR predictive filter + LZ4-HC (negotiated via `CAP_COMPACT_CODEC`).
    Lz4Compact = 2,
}

impl TryFrom<u8> for Codec {
    type Error = ProtoError;
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Lz4Block),
            2 => Ok(Self::Lz4Compact),
            _ => Err(ProtoError::InvalidField),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckStatus {
    Ok = 0,
    BusyDropped = 1,
    DecodeErr = 2,
    EpdcErr = 3,
    NeedKeyframe = 4,
}

impl TryFrom<u8> for AckStatus {
    type Error = ProtoError;
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0 => Ok(Self::Ok),
            1 => Ok(Self::BusyDropped),
            2 => Ok(Self::DecodeErr),
            3 => Ok(Self::EpdcErr),
            4 => Ok(Self::NeedKeyframe),
            _ => Err(ProtoError::InvalidField),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WelcomeStatus {
    Ok = 0,
    BadAuth = 1,
    VerMismatch = 2,
    RateLimited = 3,
}

impl TryFrom<u8> for WelcomeStatus {
    type Error = ProtoError;
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0 => Ok(Self::Ok),
            1 => Ok(Self::BadAuth),
            2 => Ok(Self::VerMismatch),
            3 => Ok(Self::RateLimited),
            _ => Err(ProtoError::InvalidField),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoError {
    Short,
    BadMagic,
    BadVersion,
    InvalidMsgType,
    ReservedNonZero,
    PayloadTooLarge,
    SeqReplay,
    RekeyRequired,
    BadMac,
    InvalidField,
    LengthMismatch,
    Overflow,
    TileOutOfRange,
    DuplicateTile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub msg_type: MsgType,
    pub flags: u16,
    pub seq: u32,
    pub payload_len: u32,
}

impl Header {
    pub fn encode(&self) -> Result<[u8; HEADER_SIZE], ProtoError> {
        if (self.flags & FLAG_RESERVED_MASK) != 0 {
            return Err(ProtoError::ReservedNonZero);
        }
        if (self.payload_len as usize) > MAX_PAYLOAD_LEN {
            return Err(ProtoError::PayloadTooLarge);
        }
        let mut out = [0u8; HEADER_SIZE];
        out[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        out[4] = PROTOCOL_VERSION;
        out[5] = self.msg_type as u8;
        out[6..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..12].copy_from_slice(&self.seq.to_le_bytes());
        out[12..16].copy_from_slice(&self.payload_len.to_le_bytes());
        Ok(out)
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < HEADER_SIZE {
            return Err(ProtoError::Short);
        }
        let magic = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        if magic != MAGIC {
            return Err(ProtoError::BadMagic);
        }
        if buf[4] != PROTOCOL_VERSION {
            return Err(ProtoError::BadVersion);
        }
        let msg_type = MsgType::try_from(buf[5])?;
        let flags = u16::from_le_bytes(buf[6..8].try_into().unwrap());
        if (flags & FLAG_RESERVED_MASK) != 0 {
            return Err(ProtoError::ReservedNonZero);
        }
        if (flags & FLAG_SCROLL_NAV) != 0 && msg_type != MsgType::FrameDelta {
            return Err(ProtoError::ReservedNonZero);
        }
        let seq = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let payload_len = u32::from_le_bytes(buf[12..16].try_into().unwrap());
        if (payload_len as usize) > MAX_PAYLOAD_LEN {
            return Err(ProtoError::PayloadTooLarge);
        }
        Ok(Self {
            msg_type,
            flags,
            seq,
            payload_len,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HelloPayload {
    pub panel_w: u16,
    pub panel_h: u16,
    pub caps: u32,
    pub client_nonce: [u8; 16],
}

impl HelloPayload {
    pub fn encode(&self) -> [u8; 24] {
        let mut out = [0u8; 24];
        out[0..2].copy_from_slice(&self.panel_w.to_le_bytes());
        out[2..4].copy_from_slice(&self.panel_h.to_le_bytes());
        out[4..8].copy_from_slice(&self.caps.to_le_bytes());
        out[8..24].copy_from_slice(&self.client_nonce);
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self, ProtoError> {
        if b.len() != 24 {
            return Err(ProtoError::LengthMismatch);
        }
        let mut client_nonce = [0u8; 16];
        client_nonce.copy_from_slice(&b[8..24]);
        Ok(Self {
            panel_w: u16::from_le_bytes(b[0..2].try_into().unwrap()),
            panel_h: u16::from_le_bytes(b[2..4].try_into().unwrap()),
            caps: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            client_nonce,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChallengePayload {
    pub server_nonce: [u8; 16],
    pub server_caps: u32,
    pub lut_ver: u16,
}

impl ChallengePayload {
    pub fn encode(&self) -> [u8; 24] {
        let mut out = [0u8; 24];
        out[0..16].copy_from_slice(&self.server_nonce);
        out[16..20].copy_from_slice(&self.server_caps.to_le_bytes());
        out[20..22].copy_from_slice(&self.lut_ver.to_le_bytes());
        out[22..24].copy_from_slice(&0u16.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self, ProtoError> {
        if b.len() != 24 {
            return Err(ProtoError::LengthMismatch);
        }
        if u16::from_le_bytes(b[22..24].try_into().unwrap()) != 0 {
            return Err(ProtoError::ReservedNonZero);
        }
        let mut server_nonce = [0u8; 16];
        server_nonce.copy_from_slice(&b[0..16]);
        Ok(Self {
            server_nonce,
            server_caps: u32::from_le_bytes(b[16..20].try_into().unwrap()),
            lut_ver: u16::from_le_bytes(b[20..22].try_into().unwrap()),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthPayload {
    pub client_hmac: [u8; 32],
}

impl AuthPayload {
    pub fn encode(&self) -> [u8; 32] {
        self.client_hmac
    }

    pub fn decode(b: &[u8]) -> Result<Self, ProtoError> {
        if b.len() != 32 {
            return Err(ProtoError::LengthMismatch);
        }
        let mut client_hmac = [0u8; 32];
        client_hmac.copy_from_slice(b);
        Ok(Self { client_hmac })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WelcomePayload {
    pub status: WelcomeStatus,
    pub web_port: u16,
    pub server_hmac: [u8; 32],
}

impl WelcomePayload {
    pub fn encode(&self) -> [u8; 36] {
        let mut out = [0u8; 36];
        out[0] = self.status as u8;
        out[1] = 0;
        out[2..4].copy_from_slice(&self.web_port.to_le_bytes());
        out[4..36].copy_from_slice(&self.server_hmac);
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self, ProtoError> {
        if b.len() != 36 {
            return Err(ProtoError::LengthMismatch);
        }
        if b[1] != 0 {
            return Err(ProtoError::ReservedNonZero);
        }
        let mut server_hmac = [0u8; 32];
        server_hmac.copy_from_slice(&b[4..36]);
        Ok(Self {
            status: WelcomeStatus::try_from(b[0])?,
            web_port: u16::from_le_bytes(b[2..4].try_into().unwrap()),
            server_hmac,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDeltaMeta {
    pub frame_id: u32,
    pub wfm: Waveform,
    pub pixel_fmt: PixelFmt,
    pub codec: Codec,
    pub lut_ver: u8,
    pub bbox_x: u16,
    pub bbox_y: u16,
    pub bbox_w: u16,
    pub bbox_h: u16,
    pub tile_count: u16,
    pub uncompressed_len: u32,
}

impl FrameDeltaMeta {
    pub const SIZE: usize = 24;

    pub fn encode(&self) -> Result<[u8; Self::SIZE], ProtoError> {
        self.validate()?;
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.frame_id.to_le_bytes());
        out[4] = self.wfm as u8;
        out[5] = self.pixel_fmt as u8;
        out[6] = self.codec as u8;
        out[7] = self.lut_ver;
        out[8..10].copy_from_slice(&self.bbox_x.to_le_bytes());
        out[10..12].copy_from_slice(&self.bbox_y.to_le_bytes());
        out[12..14].copy_from_slice(&self.bbox_w.to_le_bytes());
        out[14..16].copy_from_slice(&self.bbox_h.to_le_bytes());
        out[16..18].copy_from_slice(&self.tile_count.to_le_bytes());
        out[18..20].copy_from_slice(&0u16.to_le_bytes());
        out[20..24].copy_from_slice(&self.uncompressed_len.to_le_bytes());
        Ok(out)
    }

    pub fn decode(b: &[u8]) -> Result<Self, ProtoError> {
        if b.len() < Self::SIZE {
            return Err(ProtoError::Short);
        }
        if u16::from_le_bytes(b[18..20].try_into().unwrap()) != 0 {
            return Err(ProtoError::ReservedNonZero);
        }
        let meta = Self {
            frame_id: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            wfm: Waveform::try_from(b[4])?,
            pixel_fmt: PixelFmt::try_from(b[5])?,
            codec: Codec::try_from(b[6])?,
            lut_ver: b[7],
            bbox_x: u16::from_le_bytes(b[8..10].try_into().unwrap()),
            bbox_y: u16::from_le_bytes(b[10..12].try_into().unwrap()),
            bbox_w: u16::from_le_bytes(b[12..14].try_into().unwrap()),
            bbox_h: u16::from_le_bytes(b[14..16].try_into().unwrap()),
            tile_count: u16::from_le_bytes(b[16..18].try_into().unwrap()),
            uncompressed_len: u32::from_le_bytes(b[20..24].try_into().unwrap()),
        };
        meta.validate()?;
        Ok(meta)
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.lut_ver != 1 {
            return Err(ProtoError::InvalidField);
        }
        let x_end = (self.bbox_x as u32)
            .checked_add(self.bbox_w as u32)
            .ok_or(ProtoError::Overflow)?;
        let y_end = (self.bbox_y as u32)
            .checked_add(self.bbox_h as u32)
            .ok_or(ProtoError::Overflow)?;
        if x_end > GRID_W as u32 || y_end > GRID_H as u32 {
            return Err(ProtoError::InvalidField);
        }
        if self.tile_count > GRID_TILE_COUNT {
            return Err(ProtoError::TileOutOfRange);
        }
        if self.codec == Codec::Lz4Compact {
            let min_len = (self.tile_count as u32)
                .checked_mul(3)
                .ok_or(ProtoError::Overflow)?;
            let max_len = (self.tile_count as u32)
                .checked_mul((self.pixel_fmt.tile_pixel_bytes() + 3) as u32)
                .ok_or(ProtoError::Overflow)?;
            if self.uncompressed_len < min_len
                || self.uncompressed_len > max_len
                || (self.uncompressed_len as usize) > MAX_PAYLOAD_LEN
            {
                return Err(ProtoError::LengthMismatch);
            }
        } else {
            let expected = (self.tile_count as u32)
                .checked_mul(self.pixel_fmt.tile_record_bytes() as u32)
                .ok_or(ProtoError::Overflow)?;
            if self.uncompressed_len != expected
                || (self.uncompressed_len as usize) > MAX_PAYLOAD_LEN
            {
                return Err(ProtoError::LengthMismatch);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameAckPayload {
    pub frame_id: u32,
    pub status: AckStatus,
    pub wfm_used: u8,
    pub pending_tiles: u16,
    pub decode_us: u32,
    pub epdc_us: u32,
}

impl FrameAckPayload {
    pub fn encode(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.frame_id.to_le_bytes());
        out[4] = self.status as u8;
        out[5] = self.wfm_used;
        out[6..8].copy_from_slice(&self.pending_tiles.to_le_bytes());
        out[8..12].copy_from_slice(&self.decode_us.to_le_bytes());
        out[12..16].copy_from_slice(&self.epdc_us.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self, ProtoError> {
        if b.len() != 16 {
            return Err(ProtoError::LengthMismatch);
        }
        Ok(Self {
            frame_id: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            status: AckStatus::try_from(b[4])?,
            wfm_used: b[5],
            pending_tiles: u16::from_le_bytes(b[6..8].try_into().unwrap()),
            decode_us: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            epdc_us: u32::from_le_bytes(b[12..16].try_into().unwrap()),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyframeReqPayload {
    pub reason: u8,
}

impl KeyframeReqPayload {
    pub fn encode(&self) -> [u8; 4] {
        [self.reason, 0, 0, 0]
    }

    pub fn decode(b: &[u8]) -> Result<Self, ProtoError> {
        if b.len() != 4 {
            return Err(ProtoError::LengthMismatch);
        }
        if b[1] != 0 || b[2] != 0 || b[3] != 0 {
            return Err(ProtoError::ReservedNonZero);
        }
        if !(1..=4).contains(&b[0]) {
            return Err(ProtoError::InvalidField);
        }
        Ok(Self { reason: b[0] })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchEventPayload {
    pub slot: u8,
    pub action: u8,
    pub x: u16,
    pub y: u16,
    pub pressure: u16,
    pub client_ts_ms: u32,
}

impl TouchEventPayload {
    pub fn encode(&self) -> [u8; 12] {
        let mut out = [0u8; 12];
        out[0] = self.slot;
        out[1] = self.action;
        out[2..4].copy_from_slice(&self.x.to_le_bytes());
        out[4..6].copy_from_slice(&self.y.to_le_bytes());
        out[6..8].copy_from_slice(&self.pressure.to_le_bytes());
        out[8..12].copy_from_slice(&self.client_ts_ms.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self, ProtoError> {
        if b.len() != 12 {
            return Err(ProtoError::LengthMismatch);
        }
        if b[1] > 3 {
            return Err(ProtoError::InvalidField);
        }
        Ok(Self {
            slot: b[0],
            action: b[1],
            x: u16::from_le_bytes(b[2..4].try_into().unwrap()),
            y: u16::from_le_bytes(b[4..6].try_into().unwrap()),
            pressure: u16::from_le_bytes(b[6..8].try_into().unwrap()),
            client_ts_ms: u32::from_le_bytes(b[8..12].try_into().unwrap()),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyCmdPayload {
    pub cmd: u8,
    pub arg: u8,
}

impl KeyCmdPayload {
    pub fn encode(&self) -> [u8; 4] {
        [self.cmd, self.arg, 0, 0]
    }

    pub fn decode(b: &[u8]) -> Result<Self, ProtoError> {
        if b.len() != 4 {
            return Err(ProtoError::LengthMismatch);
        }
        if b[2] != 0 || b[3] != 0 {
            return Err(ProtoError::ReservedNonZero);
        }
        if !(1..=11).contains(&b[0]) {
            return Err(ProtoError::InvalidField);
        }
        Ok(Self {
            cmd: b[0],
            arg: b[1],
        })
    }
}

/// Validate uncompressed tile records `[u16 tile_idx][pixels]` against overflow, bounds, and duplicates.
pub fn validate_raw_tile_records(
    records: &[u8],
    pixel_fmt: PixelFmt,
    tile_count: u16,
    uncompressed_len: u32,
) -> Result<(), ProtoError> {
    if tile_count > GRID_TILE_COUNT {
        return Err(ProtoError::TileOutOfRange);
    }
    let rec_size = pixel_fmt.tile_record_bytes();
    let expected = (tile_count as usize)
        .checked_mul(rec_size)
        .ok_or(ProtoError::Overflow)?;
    if expected != uncompressed_len as usize || records.len() != expected {
        return Err(ProtoError::LengthMismatch);
    }
    let mut seen = [0u64; 25];
    let mut off = 0usize;
    for _ in 0..tile_count {
        let tile_idx = u16::from_le_bytes([records[off], records[off + 1]]) as usize;
        if tile_idx >= GRID_TILE_COUNT as usize {
            return Err(ProtoError::TileOutOfRange);
        }
        let word = tile_idx >> 6;
        let bit = 1u64 << (tile_idx & 63);
        if (seen[word] & bit) != 0 {
            return Err(ProtoError::DuplicateTile);
        }
        seen[word] |= bit;
        off += rec_size;
    }
    Ok(())
}

/// Half-duplex TX session codec (precomputed HMAC-SHA256 midstate + zero-alloc wire buffer encode).
pub struct SessionTx {
    tx_hmac: Option<HmacSha256Key>,
    tx_seq: u32,
}

impl SessionTx {
    pub fn is_authenticated(&self) -> bool {
        self.tx_hmac.is_some()
    }

    pub fn encode_frame_parts_into(
        &mut self,
        out: &mut Vec<u8>,
        msg_type: MsgType,
        flags: u16,
        part1: &[u8],
        part2: &[u8],
    ) -> Result<(), ProtoError> {
        if self.tx_seq >= SEQ_REKEY_THRESHOLD {
            return Err(ProtoError::RekeyRequired);
        }
        let payload_len = part1
            .len()
            .checked_add(part2.len())
            .ok_or(ProtoError::Overflow)?;
        if payload_len > MAX_PAYLOAD_LEN {
            return Err(ProtoError::PayloadTooLarge);
        }
        let hdr = Header {
            msg_type,
            flags,
            seq: self.tx_seq,
            payload_len: payload_len as u32,
        };
        let hdr_bytes = hdr.encode()?;
        self.tx_seq = self.tx_seq.checked_add(1).ok_or(ProtoError::RekeyRequired)?;

        let mac_len = if self.tx_hmac.is_some() { SESSION_MAC_SIZE } else { 0 };
        let total = HEADER_SIZE + payload_len + mac_len;
        out.clear();
        if out.capacity() < total {
            out.reserve(total - out.capacity());
        }
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(part1);
        out.extend_from_slice(part2);
        if let Some(ref hmac) = self.tx_hmac {
            let mac = hmac.sign_mac16(out);
            out.extend_from_slice(&mac);
        }
        Ok(())
    }

    pub fn encode_frame_into(
        &mut self,
        out: &mut Vec<u8>,
        msg_type: MsgType,
        flags: u16,
        payload: &[u8],
    ) -> Result<(), ProtoError> {
        self.encode_frame_parts_into(out, msg_type, flags, payload, &[])
    }

    pub fn encode_frame(
        &mut self,
        msg_type: MsgType,
        flags: u16,
        payload: &[u8],
    ) -> Result<Vec<u8>, ProtoError> {
        let mut wire = Vec::new();
        self.encode_frame_into(&mut wire, msg_type, flags, payload)?;
        Ok(wire)
    }
}

/// Half-duplex RX session codec (precomputed HMAC-SHA256 midstate + zero-alloc slice verification).
pub struct SessionRx {
    rx_hmac: Option<HmacSha256Key>,
    rx_last_seq: Option<u32>,
}

impl SessionRx {
    pub fn is_authenticated(&self) -> bool {
        self.rx_hmac.is_some()
    }

    pub fn decode_frame_slice<'a>(
        &mut self,
        wire: &'a [u8],
    ) -> Result<(Header, &'a [u8]), ProtoError> {
        let hdr = Header::decode(wire)?;
        let body_end = HEADER_SIZE
            .checked_add(hdr.payload_len as usize)
            .ok_or(ProtoError::Overflow)?;
        let expected_len = body_end
            .checked_add(if self.rx_hmac.is_some() { SESSION_MAC_SIZE } else { 0 })
            .ok_or(ProtoError::Overflow)?;
        if wire.len() != expected_len {
            return Err(ProtoError::LengthMismatch);
        }
        // Strict Authenticate-then-Parse: verify 16B session MAC BEFORE checking seq/rekey
        // so forged packets with seq >= 0xFFFF0000 always trigger BadMac & rate-limiter accounting!
        if let Some(ref hmac) = self.rx_hmac {
            if !hmac.verify_mac16(&wire[..body_end], &wire[body_end..]) {
                return Err(ProtoError::BadMac);
            }
        }
        if hdr.seq >= SEQ_REKEY_THRESHOLD {
            return Err(ProtoError::RekeyRequired);
        }
        if let Some(prev) = self.rx_last_seq {
            if hdr.seq <= prev {
                return Err(ProtoError::SeqReplay);
            }
        }
        self.rx_last_seq = Some(hdr.seq);
        Ok((hdr, &wire[HEADER_SIZE..body_end]))
    }
}

/// Per-connection session codec enforcing strict monotonic seq, rekey bound, and post-handshake 16B MAC.
pub struct SessionCodec {
    tx: SessionTx,
    rx: SessionRx,
}

impl SessionCodec {
    pub fn new_unauthenticated() -> Self {
        Self {
            tx: SessionTx {
                tx_hmac: None,
                tx_seq: 1,
            },
            rx: SessionRx {
                rx_hmac: None,
                rx_last_seq: None,
            },
        }
    }

    pub fn enable_session_mac(&mut self, tx_key: [u8; 32], rx_key: [u8; 32]) {
        self.tx.tx_hmac = Some(HmacSha256Key::new(&tx_key));
        self.rx.rx_hmac = Some(HmacSha256Key::new(&rx_key));
    }

    pub fn split(self) -> (SessionTx, SessionRx) {
        (self.tx, self.rx)
    }

    pub fn is_authenticated(&self) -> bool {
        self.tx.is_authenticated() && self.rx.is_authenticated()
    }

    pub fn encode_frame_parts_into(
        &mut self,
        out: &mut Vec<u8>,
        msg_type: MsgType,
        flags: u16,
        part1: &[u8],
        part2: &[u8],
    ) -> Result<(), ProtoError> {
        self.tx
            .encode_frame_parts_into(out, msg_type, flags, part1, part2)
    }

    pub fn encode_frame(
        &mut self,
        msg_type: MsgType,
        flags: u16,
        payload: &[u8],
    ) -> Result<Vec<u8>, ProtoError> {
        self.tx.encode_frame(msg_type, flags, payload)
    }

    pub fn decode_frame(&mut self, wire: &[u8]) -> Result<(Header, Vec<u8>), ProtoError> {
        let (hdr, slice) = self.rx.decode_frame_slice(wire)?;
        Ok((hdr, slice.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{derive_session_keys, Token};

    #[test]
    fn all_fixed_messages_roundtrip_with_session_mac() {
        let token = Token([0x5A; 32]);
        let hello = HelloPayload {
            panel_w: GRID_W,
            panel_h: GRID_H,
            caps: 0x03,
            client_nonce: [0x11; 16],
        };
        let challenge = ChallengePayload {
            server_nonce: [0x22; 16],
            server_caps: 0x03,
            lut_ver: 1,
        };
        let keys = derive_session_keys(&token, &hello.encode(), &challenge.encode());

        let mut cli = SessionCodec::new_unauthenticated();
        let mut srv = SessionCodec::new_unauthenticated();
        cli.enable_session_mac(keys.c2s, keys.s2c);
        srv.enable_session_mac(keys.s2c, keys.c2s);

        let touch = TouchEventPayload {
            slot: 0,
            action: 0,
            x: 900,
            y: 720,
            pressure: 50,
            client_ts_ms: 123456,
        };
        let w = cli
            .encode_frame(MsgType::TouchEvent, 0, &touch.encode())
            .unwrap();
        let (h, p) = srv.decode_frame(&w).unwrap();
        assert_eq!(h.msg_type, MsgType::TouchEvent);
        assert_eq!(TouchEventPayload::decode(&p).unwrap(), touch);

        // Replay must be rejected
        assert_eq!(srv.decode_frame(&w), Err(ProtoError::SeqReplay));

        // Tampered MAC must be rejected
        let ack = FrameAckPayload {
            frame_id: 7,
            status: AckStatus::Ok,
            wfm_used: Waveform::Du4 as u8,
            pending_tiles: 0,
            decode_us: 1400,
            epdc_us: 215000,
        };
        let mut w2 = cli
            .encode_frame(MsgType::FrameAck, 0, &ack.encode())
            .unwrap();
        let last = w2.len() - 1;
        w2[last] ^= 0x80;
        assert_eq!(srv.decode_frame(&w2), Err(ProtoError::BadMac));
    }

    #[test]
    fn negative_header_and_tile_checks() {
        // Non-zero reserved flags
        let bad_hdr = Header {
            msg_type: MsgType::Ping,
            flags: 0x0002,
            seq: 1,
            payload_len: 8,
        };
        assert_eq!(bad_hdr.encode(), Err(ProtoError::ReservedNonZero));

        // Oversized payload_len
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        raw[4] = 1;
        raw[5] = MsgType::FrameDelta as u8;
        raw[8..12].copy_from_slice(&1u32.to_le_bytes());
        raw[12..16].copy_from_slice(&(MAX_PAYLOAD_LEN as u32 + 1).to_le_bytes());
        assert_eq!(Header::decode(&raw), Err(ProtoError::PayloadTooLarge));

        // Duplicate tile_idx rejected
        let mut rec = vec![0u8; 2 * 130];
        rec[0..2].copy_from_slice(&42u16.to_le_bytes());
        rec[130..132].copy_from_slice(&42u16.to_le_bytes());
        assert_eq!(
            validate_raw_tile_records(&rec, PixelFmt::Y1, 2, 260),
            Err(ProtoError::DuplicateTile)
        );

        // Out-of-range tile_idx >= 1564 rejected
        let mut oob = vec![0u8; 130];
        oob[0..2].copy_from_slice(&1564u16.to_le_bytes());
        assert_eq!(
            validate_raw_tile_records(&oob, PixelFmt::Y1, 1, 130),
            Err(ProtoError::TileOutOfRange)
        );
    }
}
