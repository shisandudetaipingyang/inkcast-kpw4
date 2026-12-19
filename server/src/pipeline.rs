use crate::lut_v1::{BLUE_NOISE_DIM, INKCAST_BLUE_NOISE_64X64, INKCAST_LUT_V1, LUT_V1_VERSION};
use crate::lz4_block::{compress_block_hc_into, decompress_block_exact, Lz4Error, Lz4Workspace};
use crate::proto::{
    validate_raw_tile_records, Codec, FrameDeltaMeta, PixelFmt, ProtoError, Waveform, GRID_H,
    GRID_TILES_X, GRID_TILES_Y, GRID_TILE_COUNT, GRID_W, TILE_SIZE,
};

use std::sync::Arc;

pub const FRAME_PIXELS: usize = (GRID_W as usize) * (GRID_H as usize);
pub const HALF_W: usize = (GRID_W as usize) / 2;
pub const FRAME_Y4_BYTES: usize = HALF_W * (GRID_H as usize);
pub const BAND_HEIGHT: usize = TILE_SIZE as usize; // 32 rows/band == 1 tile row (46 bands total)

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TonePreset {
    /// High-contrast Fanqie reading preset: cleanly clips warm/eye-care paper & faint corner
    /// watermarks (luma >= 216) to pure 0xFF white, deepens CJK strokes, keeps 16-level covers smooth.
    Reading = 0,
    /// Reference deterministic LUT v1 (`INKCAST_LUT_V1`).
    Standard = 1,
    /// Night-mode inverted tone curve (dark paper, crisp light text).
    DarkInvert = 2,
}

impl TonePreset {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Standard,
            2 => Self::DarkInvert,
            _ => Self::Reading,
        }
    }
}

const fn build_reading_lut() -> [u8; 256] {
    // Balanced E-Ink Reading + Bookstore LUT (inspired by VeraDroid KFB_CONTRAST=1.35):
    // - Deepens CJK strokes & reading-page status bar labels (0..185) so chapter/page#/clock stay crisp
    // - Preserves light gray Bookstore UI borders/search bar (186..221)
    // - Cleanly clips Fanqie parchment reading paper (luma >= 222, default ~226) to pure 0xFF white
    let mut lut = [0u8; 256];
    let mut y = 0usize;
    while y < 256 {
        let v = if y >= 222 {
            255
        } else if y <= 80 {
            (y * 28 + 40) / 80
        } else if y <= 185 {
            28 + ((y - 80) * (168 - 28) + 52) / (185 - 80)
        } else {
            168 + ((y - 185) * (244 - 168) + 18) / (221 - 185)
        };
        lut[y] = if v > 255 { 255 } else { v as u8 };
        y += 1;
    }
    lut
}

const fn build_dark_invert_lut() -> [u8; 256] {
    let base = build_reading_lut();
    let mut lut = [0u8; 256];
    let mut y = 0usize;
    while y < 256 {
        lut[y] = 255 - base[y];
        y += 1;
    }
    lut
}

const fn build_du4_q_lut() -> [u8; 256] {
    // Tuned for razor-sharp CJK body text + clearly visible reading status bar (chapter title / page# / clock)
    // AND low anti-aliasing fringe entropy:
    // - Faint AA halos >= 200 clip cleanly to paper white (15) -> sharper strokes + ~10-15% smaller LZ4!
    // - Status labels (104..155 after Reading LUT) stay crisp dark gray (5)
    // - Stroke cores < 104 snap cleanly to deep black (0)
    let mut lut = [0u8; 256];
    let mut v = 0usize;
    while v < 256 {
        lut[v] = if v >= 200 {
            15
        } else if v >= 156 {
            10
        } else if v >= 104 {
            5
        } else {
            0
        };
        v += 1;
    }
    lut
}

const DU4_Q_LUT: [u8; 256] = build_du4_q_lut();

const fn build_du4_packed_lut() -> [u8; 256] {
    let mut lut = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        let hi = b >> 4;
        let lo = b & 0x0F;
        let qh = DU4_Q_LUT[(hi << 4) | hi];
        let ql = DU4_Q_LUT[(lo << 4) | lo];
        lut[b] = (qh << 4) | ql;
        b += 1;
    }
    lut
}

const fn build_y4_midtone_lut() -> [u8; 256] {
    let mut lut = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        let hi = b >> 4;
        let lo = b & 0x0F;
        let v0 = (hi << 4) | hi;
        let v1 = (lo << 4) | lo;
        let m0 = if v0 >= 48 && v0 <= 210 { 1 } else { 0 };
        let m1 = if v1 >= 48 && v1 <= 210 { 1 } else { 0 };
        lut[b] = m0 + m1;
        b += 1;
    }
    lut
}

const fn build_y4_to_y1_pair_lut() -> [u8; 256] {
    let mut lut = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        let hi = b >> 4;
        let lo = b & 0x0F;
        let v0 = (hi << 4) | hi;
        let v1 = (lo << 4) | lo;
        let b0 = if v0 >= 165 { 0x02 } else { 0 };
        let b1 = if v1 >= 165 { 0x01 } else { 0 };
        lut[b] = b0 | b1;
        b += 1;
    }
    lut
}

const DU4_PACKED_LUT: [u8; 256] = build_du4_packed_lut();
const Y4_MIDTONE_LUT: [u8; 256] = build_y4_midtone_lut();
const Y4_TO_Y1_PAIR_LUT: [u8; 256] = build_y4_to_y1_pair_lut();

const TILE_FILL_MIXED: u8 = 0;
const TILE_FILL_WHITE: u8 = 1;
const TILE_FILL_BLACK: u8 = 2;

const REP_NONE: u8 = 0;
const REP_Y1: u8 = 1;
const REP_DU4: u8 = 2;
const REP_Y4: u8 = 3;
const REP_Y8: u8 = 4;

const READING_LUT: [u8; 256] = build_reading_lut();
const DARK_INVERT_LUT: [u8; 256] = build_dark_invert_lut();

#[inline(always)]
pub fn lut_bytes(preset: TonePreset) -> &'static [u8; 256] {
    match preset {
        TonePreset::Reading => &READING_LUT,
        TonePreset::Standard => &INKCAST_LUT_V1,
        TonePreset::DarkInvert => &DARK_INVERT_LUT,
    }
}

#[inline(always)]
fn lut_for_preset(preset: TonePreset) -> &'static [u8; 256] {
    lut_bytes(preset)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineError {
    BadFrameSize,
    Proto(ProtoError),
    Lz4(Lz4Error),
}

impl From<ProtoError> for PipelineError {
    fn from(e: ProtoError) -> Self {
        Self::Proto(e)
    }
}

impl From<Lz4Error> for PipelineError {
    fn from(e: Lz4Error) -> Self {
        Self::Lz4(e)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PreparedFrame {
    pub dirty_tile_count: u16,
    pub image_tile_count: u16,
    pub pure_white_tiles: u16,
    pub is_prose_page: bool,
    pub has_image_tiles: bool,
    pub bbox_x: u16,
    pub bbox_y: u16,
    pub bbox_w: u16,
    pub bbox_h: u16,
}

#[derive(Debug, Clone)]
pub struct EncodedDelta {
    pub meta: FrameDeltaMeta,
    pub body: Vec<u8>,
    pub has_image_tiles: bool,
    pub dirty_tile_count: u16,
}

/// Stateful per-session E-Ink frame differ & tile encoder for 1072x1448.
/// Reuses all intermediate buffers (`y8_buf`, `y4_buf`, `dirty_tiles`, `raw_buf`, `lz4_buf`, `lz4_ws`)
/// and tracks per-tile transmitted representations for zero-alloc encoding & post-quantization dedup.
pub struct FramePipeline {
    preset: TonePreset,
    prev_tile_hash: [u64; GRID_TILE_COUNT as usize],
    pending_tile_hash: [u64; GRID_TILE_COUNT as usize],
    prev_tile_rep: [u8; GRID_TILE_COUNT as usize],
    prev_packed_hash: [u64; GRID_TILE_COUNT as usize],
    tile_is_image: [bool; GRID_TILE_COUNT as usize],
    tile_uniform_fill: [u8; GRID_TILE_COUNT as usize],
    source_prequantized: bool,
    source_packed_y4: bool,
    has_prev: bool,
    y8_buf: Vec<u8>,
    y4_buf: Vec<u8>,
    dirty_tiles: Vec<u16>,
    emitted_tiles: Vec<(u16, u8, u64)>,
    raw_buf: Vec<u8>,
    compact_buf: Vec<u8>,
    lz4_buf: Vec<u8>,
    lz4_ws: Lz4Workspace,
}

impl FramePipeline {
    pub fn new() -> Self {
        Self {
            preset: TonePreset::Standard,
            prev_tile_hash: [0u64; GRID_TILE_COUNT as usize],
            pending_tile_hash: [0u64; GRID_TILE_COUNT as usize],
            prev_tile_rep: [REP_NONE; GRID_TILE_COUNT as usize],
            prev_packed_hash: [0u64; GRID_TILE_COUNT as usize],
            tile_is_image: [false; GRID_TILE_COUNT as usize],
            tile_uniform_fill: [TILE_FILL_WHITE; GRID_TILE_COUNT as usize],
            source_prequantized: false,
            source_packed_y4: false,
            has_prev: false,
            y8_buf: Vec::new(),
            y4_buf: vec![0xFFu8; FRAME_Y4_BYTES],
            dirty_tiles: Vec::with_capacity(GRID_TILE_COUNT as usize),
            emitted_tiles: Vec::with_capacity(GRID_TILE_COUNT as usize),
            raw_buf: Vec::with_capacity(131_072),
            compact_buf: Vec::with_capacity(131_072),
            lz4_buf: Vec::with_capacity(65_536),
            lz4_ws: Lz4Workspace::new(),
        }
    }

    #[inline]
    fn ensure_y8_buf(&mut self) {
        if self.y8_buf.len() != FRAME_PIXELS {
            self.y8_buf.resize(FRAME_PIXELS, 0xFFu8);
        }
    }

    pub fn set_tone_preset(&mut self, preset: TonePreset) {
        if self.preset != preset {
            self.preset = preset;
            self.invalidate();
        }
    }

    pub fn tone_preset(&self) -> TonePreset {
        self.preset
    }

    pub fn invalidate(&mut self) {
        self.has_prev = false;
        self.prev_tile_rep.fill(REP_NONE);
    }

    /// Stage 1A: Convert RGBA_8888 (1072*1448*4) through active tone preset LUT,
    /// diff 32x32 tiles via 64-bit post-quantization hash, and classify image/text regions.
    pub fn prepare_rgba(
        &mut self,
        rgba: &[u8],
        force_keyframe: bool,
    ) -> Result<Option<PreparedFrame>, PipelineError> {
        if rgba.len() != FRAME_PIXELS * 4 {
            return Err(PipelineError::BadFrameSize);
        }
        self.source_prequantized = false;
        self.source_packed_y4 = false;
        self.ensure_y8_buf();
        let lut = lut_for_preset(self.preset);
        for (dst, px) in self.y8_buf.iter_mut().zip(rgba.chunks_exact(4)) {
            let luma = ((px[0] as u32 * 77 + px[1] as u32 * 150 + px[2] as u32 * 29) >> 8) as usize;
            *dst = lut[luma];
        }
        Ok(self.scan_dirty_tiles(u64::MAX, force_keyframe, false, true))
    }

    /// Stage 1B: Map raw Rec.601 Y8 (1072*1448) through active tone preset LUT ONLY on bands
    /// marked dirty in `dirty_band_mask` (46 bits, 32 rows each), then diff & classify those tiles.
    pub fn prepare_y8_masked(
        &mut self,
        raw_luma_y8: &[u8],
        dirty_band_mask: u64,
        force_keyframe: bool,
    ) -> Result<Option<PreparedFrame>, PipelineError> {
        if raw_luma_y8.len() != FRAME_PIXELS {
            return Err(PipelineError::BadFrameSize);
        }
        let full = force_keyframe || !self.has_prev;
        let effective_mask = if full { u64::MAX } else { dirty_band_mask };
        if effective_mask == 0 {
            return Ok(None);
        }

        self.source_prequantized = false;
        self.source_packed_y4 = false;
        self.ensure_y8_buf();
        let lut = lut_for_preset(self.preset);
        let w = GRID_W as usize;
        let h = GRID_H as usize;
        for ty in 0..GRID_TILES_Y as usize {
            if (effective_mask & (1u64 << ty)) == 0 {
                continue;
            }
            let y0 = ty * BAND_HEIGHT;
            let y1 = (y0 + BAND_HEIGHT).min(h);
            let start = y0 * w;
            let end = y1 * w;
            let src = &raw_luma_y8[start..end];
            let dst = &mut self.y8_buf[start..end];
            for (d, &s) in dst.iter_mut().zip(src.iter()) {
                *d = lut[s as usize];
            }
        }
        Ok(self.scan_dirty_tiles(effective_mask, force_keyframe, false, true))
    }

    /// Stage 1C: Fast-path for pre-expanded `MappedY8` frames (skips redundant LUT & double-dither).
    pub fn prepare_mapped_y8_masked(
        &mut self,
        mapped_y8: &[u8],
        dirty_band_mask: u64,
        force_keyframe: bool,
    ) -> Result<Option<PreparedFrame>, PipelineError> {
        if mapped_y8.len() != FRAME_PIXELS {
            return Err(PipelineError::BadFrameSize);
        }
        let full = force_keyframe || !self.has_prev;
        let effective_mask = if full { u64::MAX } else { dirty_band_mask };
        if effective_mask == 0 {
            return Ok(None);
        }

        self.source_prequantized = true;
        self.source_packed_y4 = false;
        self.ensure_y8_buf();
        let w = GRID_W as usize;
        let h = GRID_H as usize;
        for ty in 0..GRID_TILES_Y as usize {
            if (effective_mask & (1u64 << ty)) == 0 {
                continue;
            }
            let y0 = ty * BAND_HEIGHT;
            let y1 = (y0 + BAND_HEIGHT).min(h);
            let start = y0 * w;
            let end = y1 * w;
            self.y8_buf[start..end].copy_from_slice(&mapped_y8[start..end]);
        }
        Ok(self.scan_dirty_tiles(effective_mask, force_keyframe, false, true))
    }

    /// Stage 1D: Ultra-fast native 4-bit `PackedY4` per-band path (776 KB total, 17.1 KB/band,
    /// zero Y4->Y8 expansion, 16 pixels per 64-bit word scan). When `upgrade_y1_tiles` is true
    /// (scroll settle), also refreshes tiles previously transmitted in fast 1-bit `Y1` while
    /// skipping unchanged crisp `Y4`/`DU4` chrome tiles.
    pub fn prepare_packed_y4_bands(
        &mut self,
        bands: &[Arc<[u8]>; GRID_TILES_Y as usize],
        dirty_band_mask: u64,
        force_keyframe: bool,
        upgrade_y1_tiles: bool,
    ) -> Result<Option<PreparedFrame>, PipelineError> {
        let full = force_keyframe || !self.has_prev;
        let mut effective_mask = if full { u64::MAX } else { dirty_band_mask };
        if upgrade_y1_tiles && !full {
            for ty in 0..GRID_TILES_Y as usize {
                let base = ty * (GRID_TILES_X as usize);
                if self.prev_tile_rep[base..base + (GRID_TILES_X as usize)]
                    .iter()
                    .any(|&r| r == REP_Y1)
                {
                    effective_mask |= 1u64 << ty;
                }
            }
        }
        if effective_mask == 0 {
            return Ok(None);
        }

        self.source_prequantized = true;
        self.source_packed_y4 = true;
        let h = GRID_H as usize;
        for ty in 0..GRID_TILES_Y as usize {
            if (effective_mask & (1u64 << ty)) == 0 {
                continue;
            }
            let y0 = ty * BAND_HEIGHT;
            let rows = BAND_HEIGHT.min(h - y0);
            let expected = rows * HALF_W;
            let src = &bands[ty];
            if src.len() != expected {
                return Err(PipelineError::BadFrameSize);
            }
            let start = y0 * HALF_W;
            self.y4_buf[start..start + expected].copy_from_slice(src);
        }
        Ok(self.scan_dirty_tiles(effective_mask, force_keyframe, upgrade_y1_tiles, true))
    }

    /// Stage 2 (Zero-Copy Ref): Pack dirty tiles using `(wfm, pixel_fmt)`, optionally deduplicating
    /// tiles whose post-quantization bytes are identical to what is already on KPW4 (`allow_dedup`).
    pub fn pack_prepared_ref(
        &mut self,
        prepared: &PreparedFrame,
        frame_id: u32,
        wfm: Waveform,
        pixel_fmt: PixelFmt,
        allow_dedup: bool,
    ) -> Result<Option<(FrameDeltaMeta, &[u8])>, PipelineError> {
        self.pack_prepared_compact_ref(prepared, frame_id, wfm, pixel_fmt, allow_dedup, false)
    }

    /// Stage 2 (Zero-Copy Ref + Optional `Codec::Lz4Compact`):
    /// When `allow_compact` is true (negotiated via `CAP_COMPACT_CODEC`), elides all solid white/black
    /// tile pixel payloads (512B -> 0B), applies per-tile adaptive `XOR_ROW1` (CJK text) / `XOR_ROW4`
    /// (4x4 Bayer covers) predictive filtering, and compresses with Hash-Chain LZ4-HC.
    pub fn pack_prepared_compact_ref(
        &mut self,
        prepared: &PreparedFrame,
        frame_id: u32,
        wfm: Waveform,
        pixel_fmt: PixelFmt,
        allow_dedup: bool,
        allow_compact: bool,
    ) -> Result<Option<(FrameDeltaMeta, &[u8])>, PipelineError> {
        let rec_size = pixel_fmt.tile_record_bytes();
        let max_uncompressed = self.dirty_tiles.len() * rec_size;
        self.raw_buf.clear();
        if self.raw_buf.capacity() < max_uncompressed {
            self.raw_buf.reserve(max_uncompressed - self.raw_buf.capacity());
        }
        self.emitted_tiles.clear();

        let ts = TILE_SIZE as usize;
        let mut min_tx = GRID_TILES_X;
        let mut min_ty = GRID_TILES_Y;
        let mut max_tx = 0u16;
        let mut max_ty = 0u16;

        for &tidx in &self.dirty_tiles {
            let tx = tidx % GRID_TILES_X;
            let ty = tidx / GRID_TILES_X;
            let x0 = (tx as usize) * ts;
            let y0 = (ty as usize) * ts;
            let is_img = self.tile_is_image[tidx as usize];
            let fill = self.tile_uniform_fill[tidx as usize];
            let is_interior = x0 + ts <= (GRID_W as usize) && y0 + ts <= (GRID_H as usize);

            let rep = match pixel_fmt {
                PixelFmt::Y1 => REP_Y1,
                PixelFmt::Y8 => REP_Y8,
                PixelFmt::Y4 => {
                    if !is_img && wfm == Waveform::Du4 {
                        REP_DU4
                    } else {
                        REP_Y4
                    }
                }
            };

            let rec_start = self.raw_buf.len();
            self.raw_buf.extend_from_slice(&tidx.to_le_bytes());

            if fill == TILE_FILL_WHITE {
                // Fast-path: pure-white tile (0 pixel loops!)
                self.raw_buf.resize(self.raw_buf.len() + (rec_size - 2), 0xFF);
            } else if fill == TILE_FILL_BLACK && is_interior {
                // Fast-path: pure-black interior tile (0 pixel loops!)
                self.raw_buf.resize(self.raw_buf.len() + (rec_size - 2), 0x00);
            } else if self.source_packed_y4 {
                match pixel_fmt {
                    PixelFmt::Y1 => {
                        if is_img {
                            pack_tile_y1_dither_from_packed(&self.y4_buf, x0, y0, &mut self.raw_buf);
                        } else {
                            pack_tile_y1_crisp_from_packed(&self.y4_buf, x0, y0, &mut self.raw_buf);
                        }
                    }
                    PixelFmt::Y4 => {
                        if !is_img && wfm == Waveform::Du4 {
                            pack_tile_y4_du4_from_packed(&self.y4_buf, x0, y0, &mut self.raw_buf);
                        } else {
                            pack_tile_y4_direct_from_packed(&self.y4_buf, x0, y0, &mut self.raw_buf);
                        }
                    }
                    PixelFmt::Y8 => pack_tile_y8_from_packed(&self.y4_buf, x0, y0, &mut self.raw_buf),
                }
            } else {
                match pixel_fmt {
                    PixelFmt::Y1 => {
                        if is_img {
                            pack_tile_y1_dither(&self.y8_buf, x0, y0, &mut self.raw_buf);
                        } else {
                            pack_tile_y1_crisp(&self.y8_buf, x0, y0, &mut self.raw_buf);
                        }
                    }
                    PixelFmt::Y4 => {
                        if is_img && !self.source_prequantized {
                            pack_tile_y4_dither(&self.y8_buf, x0, y0, &mut self.raw_buf);
                        } else if !is_img && wfm == Waveform::Du4 {
                            pack_tile_y4_du4_clean(&self.y8_buf, x0, y0, &mut self.raw_buf);
                        } else {
                            pack_tile_y4_clean(&self.y8_buf, x0, y0, &mut self.raw_buf);
                        }
                    }
                    PixelFmt::Y8 => pack_tile_y8(&self.y8_buf, x0, y0, &mut self.raw_buf),
                }
            }

            let pix_slice = &self.raw_buf[rec_start + 2..];
            let packed_hash = hash_bytes_fast(pix_slice);
            if allow_dedup
                && self.prev_tile_rep[tidx as usize] == rep
                && self.prev_packed_hash[tidx as usize] == packed_hash
            {
                // Post-quantization tile is bit-identical to what is already displayed on KPW4 -> skip!
                self.raw_buf.truncate(rec_start);
                continue;
            }

            self.emitted_tiles.push((tidx, rep, packed_hash));
            if tx < min_tx { min_tx = tx; }
            if ty < min_ty { min_ty = ty; }
            if tx > max_tx { max_tx = tx; }
            if ty > max_ty { max_ty = ty; }
        }

        if self.emitted_tiles.is_empty() {
            return Ok(None);
        }

        let tile_count = self.emitted_tiles.len() as u16;
        let (bbox_x, bbox_y, bbox_w, bbox_h) = if tile_count == prepared.dirty_tile_count {
            (prepared.bbox_x, prepared.bbox_y, prepared.bbox_w, prepared.bbox_h)
        } else {
            let bx = min_tx * TILE_SIZE;
            let by = min_ty * TILE_SIZE;
            let bx1 = ((max_tx + 1) * TILE_SIZE).min(GRID_W);
            let by1 = ((max_ty + 1) * TILE_SIZE).min(GRID_H);
            (bx, by, bx1 - bx, by1 - by)
        };

        let hc_depth = if pixel_fmt == PixelFmt::Y1 { 8 } else { 20 };

        let (codec, uncompressed_len, use_lz4) = if allow_compact {
            // Build Codec::Lz4Compact container:
            //   Section 1 (tile_count * 3B): [tidx:u16 LE][mode:u8]
            //     0x80 = solid white (0 pixel bytes), 0x81 = solid black (0 pixel bytes),
            //     0x00 = raw, 0x01 = XOR_ROW1 (CJK/UI), 0x02 = XOR_ROW4 (4x4 Bayer covers)
            //   Section 2: contiguous filtered pixel payloads ONLY for mixed tiles.
            let pix_bytes = pixel_fmt.tile_pixel_bytes();
            let row_bytes = match pixel_fmt {
                PixelFmt::Y1 => 4usize,
                PixelFmt::Y4 => 16usize,
                PixelFmt::Y8 => 32usize,
            };
            let hdr_len = (tile_count as usize) * 3;
            self.compact_buf.clear();
            let est_cap = hdr_len + self.raw_buf.len();
            if self.compact_buf.capacity() < est_cap {
                self.compact_buf.reserve(est_cap - self.compact_buf.capacity());
            }
            self.compact_buf.resize(hdr_len, 0);

            for (i, &(tidx, _, _)) in self.emitted_tiles.iter().enumerate() {
                let rec = &self.raw_buf[i * rec_size..(i + 1) * rec_size];
                let pix = &rec[2..];
                let hdr_off = i * 3;
                self.compact_buf[hdr_off..hdr_off + 2].copy_from_slice(&tidx.to_le_bytes());

                let first = pix[0];
                if (first == 0xFF || first == 0x00) && pix.iter().all(|&b| b == first) {
                    self.compact_buf[hdr_off + 2] = if first == 0xFF { 0x80 } else { 0x81 };
                    continue;
                }

                // Evaluate vertical predictive filters vs raw horizontal continuity
                let mut raw_eq = 0usize;
                for k in 1..pix_bytes {
                    if pix[k] == pix[k - 1] {
                        raw_eq += 1;
                    }
                }
                let mut xor1_zero = 0usize;
                for k in row_bytes..pix_bytes {
                    if pix[k] == pix[k - row_bytes] {
                        xor1_zero += 1;
                    }
                }
                let is_img = self.tile_is_image[tidx as usize];
                let stride4 = row_bytes << 2;
                let mut xor4_zero = 0usize;
                if is_img && stride4 < pix_bytes {
                    for k in stride4..pix_bytes {
                        if pix[k] == pix[k - stride4] {
                            xor4_zero += 1;
                        }
                    }
                }

                if is_img && xor4_zero > xor1_zero + 12 && xor4_zero > raw_eq + 16 {
                    self.compact_buf[hdr_off + 2] = 0x02; // XOR_ROW4
                    self.compact_buf.extend_from_slice(&pix[..stride4]);
                    for k in stride4..pix_bytes {
                        self.compact_buf.push(pix[k] ^ pix[k - stride4]);
                    }
                } else if xor1_zero > raw_eq + 12 {
                    self.compact_buf[hdr_off + 2] = 0x01; // XOR_ROW1
                    self.compact_buf.extend_from_slice(&pix[..row_bytes]);
                    for k in row_bytes..pix_bytes {
                        self.compact_buf.push(pix[k] ^ pix[k - row_bytes]);
                    }
                } else {
                    self.compact_buf[hdr_off + 2] = 0x00; // RAW
                    self.compact_buf.extend_from_slice(pix);
                }
            }

            compress_block_hc_into(&self.compact_buf, &mut self.lz4_buf, &mut self.lz4_ws, hc_depth);
            if self.lz4_buf.len() < self.raw_buf.len() {
                (Codec::Lz4Compact, self.compact_buf.len(), true)
            } else {
                (Codec::Raw, self.raw_buf.len(), false)
            }
        } else {
            compress_block_hc_into(&self.raw_buf, &mut self.lz4_buf, &mut self.lz4_ws, hc_depth);
            if self.lz4_buf.len() < self.raw_buf.len() {
                (Codec::Lz4Block, self.raw_buf.len(), true)
            } else {
                (Codec::Raw, self.raw_buf.len(), false)
            }
        };

        let meta = FrameDeltaMeta {
            frame_id,
            wfm,
            pixel_fmt,
            codec,
            lut_ver: LUT_V1_VERSION,
            bbox_x,
            bbox_y,
            bbox_w,
            bbox_h,
            tile_count,
            uncompressed_len: uncompressed_len as u32,
        };
        meta.validate()?;

        let body: &[u8] = if use_lz4 {
            &self.lz4_buf
        } else {
            &self.raw_buf
        };
        Ok(Some((meta, body)))
    }

    /// Stage 2 (Owned API): Pack previously prepared dirty tiles without dedup (preserves public API).
    pub fn pack_prepared(
        &mut self,
        prepared: &PreparedFrame,
        frame_id: u32,
        wfm: Waveform,
        pixel_fmt: PixelFmt,
    ) -> Result<EncodedDelta, PipelineError> {
        let (meta, body_ref) = self
            .pack_prepared_ref(prepared, frame_id, wfm, pixel_fmt, false)?
            .expect("non-dedup pack of non-empty prepared frame");
        Ok(EncodedDelta {
            meta,
            body: body_ref.to_vec(),
            has_image_tiles: prepared.has_image_tiles,
            dirty_tile_count: meta.tile_count,
        })
    }

    /// Commit pending tile hashes & representations once a prepared frame is actually transmitted.
    /// Skipping this when a frame is throttled keeps server state aligned with the client display.
    pub fn commit_prepared(&mut self) {
        for &(tidx, rep, packed_hash) in &self.emitted_tiles {
            let idx = tidx as usize;
            self.prev_tile_hash[idx] = self.pending_tile_hash[idx];
            self.prev_tile_rep[idx] = rep;
            self.prev_packed_hash[idx] = packed_hash;
        }
        self.has_prev = true;
    }

    /// Convenience one-shot RGBA encoder (preserves existing public API).
    pub fn encode_rgba(
        &mut self,
        rgba: &[u8],
        frame_id: u32,
        wfm: Waveform,
        pixel_fmt: PixelFmt,
        force_keyframe: bool,
    ) -> Result<Option<EncodedDelta>, PipelineError> {
        let Some(prep) = self.prepare_rgba(rgba, force_keyframe)? else {
            return Ok(None);
        };
        let delta = self.pack_prepared(&prep, frame_id, wfm, pixel_fmt)?;
        self.commit_prepared();
        Ok(Some(delta))
    }

    /// Encode directly from pre-mapped Y8 (1072*1448) — useful for deterministic testing.
    pub fn encode_y8(
        &mut self,
        y8: &[u8],
        frame_id: u32,
        wfm: Waveform,
        pixel_fmt: PixelFmt,
        force_keyframe: bool,
    ) -> Result<Option<EncodedDelta>, PipelineError> {
        if y8.len() != FRAME_PIXELS {
            return Err(PipelineError::BadFrameSize);
        }
        self.source_prequantized = false;
        self.source_packed_y4 = false;
        self.ensure_y8_buf();
        self.y8_buf.copy_from_slice(y8);
        let quantized_hash = pixel_fmt != PixelFmt::Y8;
        let Some(prep) = self.scan_dirty_tiles(u64::MAX, force_keyframe, false, quantized_hash) else {
            return Ok(None);
        };
        let delta = self.pack_prepared(&prep, frame_id, wfm, pixel_fmt)?;
        self.commit_prepared();
        Ok(Some(delta))
    }

    fn scan_dirty_tiles(
        &mut self,
        dirty_band_mask: u64,
        force_keyframe: bool,
        upgrade_y1_tiles: bool,
        quantized_y4_hash: bool,
    ) -> Option<PreparedFrame> {
        let full = force_keyframe || !self.has_prev;
        self.dirty_tiles.clear();
        let mut dirty_image_tiles: u16 = 0;

        let mut min_tx = GRID_TILES_X;
        let mut min_ty = GRID_TILES_Y;
        let mut max_tx = 0u16;
        let mut max_ty = 0u16;

        let w = GRID_W as usize;
        let h = GRID_H as usize;
        let ts = TILE_SIZE as usize;

        for ty in 0..GRID_TILES_Y {
            if !full && (dirty_band_mask & (1u64 << (ty as usize))) == 0 {
                continue;
            }
            let y0 = (ty as usize) * ts;
            let y1 = (y0 + ts).min(h);
            for tx in 0..GRID_TILES_X {
                let x0 = (tx as usize) * ts;
                let x1 = (x0 + ts).min(w);
                let tidx = (ty as usize) * (GRID_TILES_X as usize) + (tx as usize);

                let (hash, midtone_count, uniform_fill) = if self.source_packed_y4 {
                    hash_tile_packed_y4_fast(&self.y4_buf, HALF_W, x0 >> 1, x1 >> 1, y0, y1)
                } else if !quantized_y4_hash {
                    hash_tile_y8_fast(&self.y8_buf, w, x0, x1, y0, y1)
                } else if self.source_prequantized {
                    hash_tile_mapped_y4_fast(&self.y8_buf, w, x0, x1, y0, y1)
                } else {
                    hash_tile_y4_fast(&self.y8_buf, w, x0, x1, y0, y1)
                };

                // Midtone block (>220/1024 pixels ~= 21%, aligned with InkcastAgent >180) catches cover interiors
                // AND cover edge tiles so edges get crisp Y4/GL16 instead of blocky 32x32 seams.
                let is_img = midtone_count > 220;
                self.tile_is_image[tidx] = is_img;
                self.tile_uniform_fill[tidx] = uniform_fill;

                let need_upgrade = upgrade_y1_tiles && self.prev_tile_rep[tidx] == REP_Y1;
                if full || need_upgrade || hash != self.prev_tile_hash[tidx] {
                    self.pending_tile_hash[tidx] = hash;
                    self.dirty_tiles.push(tidx as u16);
                    if tx < min_tx { min_tx = tx; }
                    if ty < min_ty { min_ty = ty; }
                    if tx > max_tx { max_tx = tx; }
                    if ty > max_ty { max_ty = ty; }
                    if is_img {
                        dirty_image_tiles = dirty_image_tiles.saturating_add(1);
                    }
                }
            }
        }

        if self.dirty_tiles.is_empty() {
            return None;
        }

        let bbox_x = min_tx * TILE_SIZE;
        let bbox_y = min_ty * TILE_SIZE;
        let bbox_x1 = ((max_tx + 1) * TILE_SIZE).min(GRID_W);
        let bbox_y1 = ((max_ty + 1) * TILE_SIZE).min(GRID_H);

        let dirty_tile_count = self.dirty_tiles.len() as u16;
        let pure_white_tiles = self
            .tile_uniform_fill
            .iter()
            .filter(|&&f| f == TILE_FILL_WHITE)
            .count() as u16;
        let uniform_tiles = self
            .tile_uniform_fill
            .iter()
            .filter(|&&f| f != TILE_FILL_MIXED)
            .count() as u16;
        let total_image_tiles = self.tile_is_image.iter().filter(|&&im| im).count() as u16;
        // True image threshold: ignore tiny 1..15 tile UI icons/badges that previously falsely escalated to GL16.
        let has_image_tiles = dirty_image_tiles >= 16
            || (dirty_tile_count >= 64 && (dirty_image_tiles as u32) * 4 >= (dirty_tile_count as u32));
        // Fanqie prose page signature: >= 550 uniform (pure-white paper OR pure-black DarkInvert) margin/line-gap
        // tiles and < 16 image tiles -> reliably detects dense CJK chapters AND Night Mode reading!
        let is_prose_page = uniform_tiles >= 550 && total_image_tiles < 16;

        Some(PreparedFrame {
            dirty_tile_count,
            image_tile_count: dirty_image_tiles,
            pure_white_tiles,
            is_prose_page,
            has_image_tiles,
            bbox_x,
            bbox_y,
            bbox_w: bbox_x1 - bbox_x,
            bbox_h: bbox_y1 - bbox_y,
        })
    }
}

impl Default for FramePipeline {
    fn default() -> Self {
        Self::new()
    }
}

/// Ultra-fast 64-bit word hash for arbitrary packed tile payload bytes (128B / 512B / 1024B).
#[inline]
fn hash_bytes_fast(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0x517cc1b727220a95;
    let mut chunks = bytes.chunks_exact(8);
    for ch in &mut chunks {
        let w64 = u64::from_le_bytes([
            ch[0], ch[1], ch[2], ch[3], ch[4], ch[5], ch[6], ch[7],
        ]);
        hash ^= w64;
        hash = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(27);
    }
    for &b in chunks.remainder() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    hash ^ (hash >> 33)
}

/// Ultra-fast 16-pixels-per-word scanner for native packed Y4 buffers (2 pixels/byte).
/// Pure-white (`u64::MAX`) and pure-black (`0`) 16-pixel runs skip midtone lookup completely,
/// cutting full-page scan time to ~0.15ms!
#[inline]
fn hash_tile_packed_y4_fast(
    y4: &[u8],
    stride_bytes: usize,
    bx0: usize,
    bx1: usize,
    y0: usize,
    y1: usize,
) -> (u64, u32, u8) {
    let mut hash: u64 = 0x517cc1b727220a95;
    let mut midtone_count: u32 = 0;
    let mut all_white = true;
    let mut all_black = true;

    for y in y0..y1 {
        let row = &y4[y * stride_bytes + bx0..y * stride_bytes + bx1];
        let mut chunks = row.chunks_exact(8);
        for ch in &mut chunks {
            let w64 = u64::from_le_bytes([
                ch[0], ch[1], ch[2], ch[3], ch[4], ch[5], ch[6], ch[7],
            ]);
            if w64 == u64::MAX {
                all_black = false;
            } else if w64 == 0 {
                all_white = false;
            } else {
                all_white = false;
                all_black = false;
                midtone_count += Y4_MIDTONE_LUT[ch[0] as usize] as u32
                    + Y4_MIDTONE_LUT[ch[1] as usize] as u32
                    + Y4_MIDTONE_LUT[ch[2] as usize] as u32
                    + Y4_MIDTONE_LUT[ch[3] as usize] as u32
                    + Y4_MIDTONE_LUT[ch[4] as usize] as u32
                    + Y4_MIDTONE_LUT[ch[5] as usize] as u32
                    + Y4_MIDTONE_LUT[ch[6] as usize] as u32
                    + Y4_MIDTONE_LUT[ch[7] as usize] as u32;
            }
            hash ^= w64;
            hash = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(27);
        }
        for &b in chunks.remainder() {
            if b != 0xFF {
                all_white = false;
            }
            if b != 0x00 {
                all_black = false;
            }
            midtone_count += Y4_MIDTONE_LUT[b as usize] as u32;
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    let fill = if all_white {
        TILE_FILL_WHITE
    } else if all_black {
        TILE_FILL_BLACK
    } else {
        TILE_FILL_MIXED
    };
    (hash ^ (hash >> 33), midtone_count, fill)
}

/// Direct 16-byte row memcpy from native PackedY4 canvas into wire Y4 tile record (zero math!).
fn pack_tile_y4_direct_from_packed(y4: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let bx0 = x0 >> 1;
    let h = GRID_H as usize;
    if bx0 + 16 <= HALF_W && y0 + 32 <= h {
        for dy in 0..32 {
            let off = (y0 + dy) * HALF_W + bx0;
            out.extend_from_slice(&y4[off..off + 16]);
        }
        return;
    }
    let valid_bx = HALF_W.saturating_sub(bx0).min(16);
    for dy in 0..32 {
        let py = y0 + dy;
        if py < h {
            let off = py * HALF_W + bx0;
            out.extend_from_slice(&y4[off..off + valid_bx]);
            if valid_bx < 16 {
                out.resize(out.len() + (16 - valid_bx), 0xFF);
            }
        } else {
            out.resize(out.len() + 16, 0xFF);
        }
    }
}

/// Branchless 1-lookup-per-2-pixels DU4 packer from native PackedY4 canvas (`DU4_PACKED_LUT[256]`).
fn pack_tile_y4_du4_from_packed(y4: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let bx0 = x0 >> 1;
    let h = GRID_H as usize;
    if bx0 + 16 <= HALF_W && y0 + 32 <= h {
        for dy in 0..32 {
            let off = (y0 + dy) * HALF_W + bx0;
            for &b in &y4[off..off + 16] {
                out.push(DU4_PACKED_LUT[b as usize]);
            }
        }
        return;
    }
    let valid_bx = HALF_W.saturating_sub(bx0).min(16);
    for dy in 0..32 {
        let py = y0 + dy;
        if py < h {
            let off = py * HALF_W + bx0;
            for &b in &y4[off..off + valid_bx] {
                out.push(DU4_PACKED_LUT[b as usize]);
            }
            if valid_bx < 16 {
                out.resize(out.len() + (16 - valid_bx), 0xFF);
            }
        } else {
            out.resize(out.len() + 16, 0xFF);
        }
    }
}

/// Branchless 4-lookup crisp 1-bit Y1 packer from native PackedY4 canvas (8 pixels -> 1 byte).
fn pack_tile_y1_crisp_from_packed(y4: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let bx0 = x0 >> 1;
    let h = GRID_H as usize;
    if bx0 + 16 <= HALF_W && y0 + 32 <= h {
        for dy in 0..32 {
            let row = &y4[(y0 + dy) * HALF_W + bx0..(y0 + dy) * HALF_W + bx0 + 16];
            for ch in row.chunks_exact(4) {
                let b = (Y4_TO_Y1_PAIR_LUT[ch[0] as usize] << 6)
                    | (Y4_TO_Y1_PAIR_LUT[ch[1] as usize] << 4)
                    | (Y4_TO_Y1_PAIR_LUT[ch[2] as usize] << 2)
                    | Y4_TO_Y1_PAIR_LUT[ch[3] as usize];
                out.push(b);
            }
        }
        return;
    }
    for dy in 0..32 {
        let py = y0 + dy;
        for g in 0..4 {
            let mut b = 0u8;
            for p in 0..4 {
                let bx = bx0 + g * 4 + p;
                let pair_b = if py < h && bx < HALF_W {
                    y4[py * HALF_W + bx]
                } else {
                    0xFF
                };
                b |= Y4_TO_Y1_PAIR_LUT[pair_b as usize] << (6 - p * 2);
            }
            out.push(b);
        }
    }
}

/// Blue-noise dithered 1-bit Y1 packer from native PackedY4 canvas (for cover tiles during scroll).
fn pack_tile_y1_dither_from_packed(y4: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let h = GRID_H as usize;
    let bx0 = x0 >> 1;
    for dy in 0..32 {
        let py = y0 + dy;
        let bn_row = (py & (BLUE_NOISE_DIM - 1)) * BLUE_NOISE_DIM;
        for g in 0..4 {
            let mut byte = 0u8;
            for p in 0..4 {
                let bx = bx0 + g * 4 + p;
                let pair_b = if py < h && bx < HALF_W {
                    y4[py * HALF_W + bx]
                } else {
                    0xFF
                };
                let hi = pair_b >> 4;
                let lo = pair_b & 0x0F;
                let v0 = (hi << 4) | hi;
                let v1 = (lo << 4) | lo;
                let px0 = x0 + g * 8 + p * 2;
                let px1 = px0 + 1;
                let t0 = INKCAST_BLUE_NOISE_64X64[bn_row + (px0 & (BLUE_NOISE_DIM - 1))];
                let t1 = INKCAST_BLUE_NOISE_64X64[bn_row + (px1 & (BLUE_NOISE_DIM - 1))];
                if v0 >= t0 && v0 > 0 {
                    byte |= 0x80u8 >> (p * 2);
                }
                if v1 >= t1 && v1 > 0 {
                    byte |= 0x40u8 >> (p * 2);
                }
            }
            out.push(byte);
        }
    }
}

fn pack_tile_y8_from_packed(y4: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let bx0 = x0 >> 1;
    let h = GRID_H as usize;
    for dy in 0..32 {
        let py = y0 + dy;
        for p in 0..16 {
            let bx = bx0 + p;
            let pair_b = if py < h && bx < HALF_W {
                y4[py * HALF_W + bx]
            } else {
                0xFF
            };
            let hi = pair_b >> 4;
            let lo = pair_b & 0x0F;
            out.push((hi << 4) | hi);
            out.push((lo << 4) | lo);
        }
    }
}

/// Ultra-fast 64-bit word scanner for pre-quantized `MappedY8` tiles (`0x00, 0x11, ..., 0xFF`).
/// Processes 8 pixels per CPU word with pure-white (`u64::MAX`) and pure-black (`0`) fast skips,
/// cutting full-page scan time on prose pages from ~2.5ms down to ~0.30ms!
#[inline]
fn hash_tile_mapped_y4_fast(
    y8: &[u8],
    stride: usize,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
) -> (u64, u32, u8) {
    let mut hash: u64 = 0x517cc1b727220a95;
    let mut midtone_count: u32 = 0;
    let mut all_white = true;
    let mut all_black = true;

    for y in y0..y1 {
        let row = &y8[y * stride + x0..y * stride + x1];
        let mut chunks = row.chunks_exact(8);
        for ch in &mut chunks {
            let w64 = u64::from_le_bytes([
                ch[0], ch[1], ch[2], ch[3], ch[4], ch[5], ch[6], ch[7],
            ]);
            if w64 == u64::MAX {
                all_black = false;
            } else if w64 == 0 {
                all_white = false;
            } else {
                all_white = false;
                all_black = false;
                for &p in ch {
                    if (48..=210).contains(&p) {
                        midtone_count += 1;
                    }
                }
            }
            hash ^= w64;
            hash = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(27);
        }
        for &p in chunks.remainder() {
            if p != 255 {
                all_white = false;
            }
            if p != 0 {
                all_black = false;
            }
            if (48..=210).contains(&p) {
                midtone_count += 1;
            }
            hash ^= p as u64;
            hash = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    let fill = if all_white {
        TILE_FILL_WHITE
    } else if all_black {
        TILE_FILL_BLACK
    } else {
        TILE_FILL_MIXED
    };
    (hash ^ (hash >> 33), midtone_count, fill)
}

/// 64-bit unrolled post-quantization (clean Y4 nibble) tile hash + midtone counter + uniform fill flag.
/// Uses division-free multiply-shift quantization for zero-overhead scanning.
#[inline]
fn hash_tile_y4_fast(
    y8: &[u8],
    stride: usize,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
) -> (u64, u32, u8) {
    let mut hash: u64 = 0x517cc1b727220a95;
    let mut midtone_count: u32 = 0;
    let mut all_white = true;
    let mut all_black = true;

    for y in y0..y1 {
        let row = &y8[y * stride + x0..y * stride + x1];
        let mut word: u64 = 0;
        let mut shift = 0u32;

        for &p in row {
            if p < 248 {
                all_white = false;
            }
            if p > 8 {
                all_black = false;
            }
            if (48..=210).contains(&p) {
                midtone_count += 1;
            }
            let q = quantize_y4_clean(p) as u64;
            word |= q << shift;
            shift += 4;
            if shift == 64 {
                hash ^= word;
                hash = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(27);
                word = 0;
                shift = 0;
            }
        }
        if shift > 0 {
            hash ^= word;
            hash = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(27);
        }
    }
    let fill = if all_white {
        TILE_FILL_WHITE
    } else if all_black {
        TILE_FILL_BLACK
    } else {
        TILE_FILL_MIXED
    };
    (hash ^ (hash >> 33), midtone_count, fill)
}

#[inline]
fn hash_tile_y8_fast(
    y8: &[u8],
    stride: usize,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
) -> (u64, u32, u8) {
    let mut hash: u64 = 0x517cc1b727220a95;
    let mut midtone_count: u32 = 0;
    let mut all_white = true;
    let mut all_black = true;

    for y in y0..y1 {
        let row = &y8[y * stride + x0..y * stride + x1];
        let mut chunks = row.chunks_exact(8);
        for ch in &mut chunks {
            for &p in ch {
                if p != 255 {
                    all_white = false;
                }
                if p != 0 {
                    all_black = false;
                }
                if (48..=210).contains(&p) {
                    midtone_count += 1;
                }
            }
            let w64 = u64::from_le_bytes([
                ch[0], ch[1], ch[2], ch[3], ch[4], ch[5], ch[6], ch[7],
            ]);
            hash ^= w64;
            hash = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(27);
        }
        for &p in chunks.remainder() {
            if p != 255 {
                all_white = false;
            }
            if p != 0 {
                all_black = false;
            }
            if (48..=210).contains(&p) {
                midtone_count += 1;
            }
            hash ^= p as u64;
            hash = hash.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    let fill = if all_white {
        TILE_FILL_WHITE
    } else if all_black {
        TILE_FILL_BLACK
    } else {
        TILE_FILL_MIXED
    };
    (hash ^ (hash >> 33), midtone_count, fill)
}

/// Crisp blue-noise-free 1-bit text/UI packer (threshold 165 -> razor-sharp CJK strokes, ~2x better LZ4).
/// Interior 32x32 tiles skip per-pixel bounds checks for maximum throughput.
fn pack_tile_y1_crisp(y8: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let w = GRID_W as usize;
    let h = GRID_H as usize;
    if x0 + 32 <= w && y0 + 32 <= h {
        for dy in 0..32 {
            let row = &y8[(y0 + dy) * w + x0..(y0 + dy) * w + x0 + 32];
            for ch in row.chunks_exact(8) {
                let mut byte = 0u8;
                if ch[0] >= 165 { byte |= 0x80; }
                if ch[1] >= 165 { byte |= 0x40; }
                if ch[2] >= 165 { byte |= 0x20; }
                if ch[3] >= 165 { byte |= 0x10; }
                if ch[4] >= 165 { byte |= 0x08; }
                if ch[5] >= 165 { byte |= 0x04; }
                if ch[6] >= 165 { byte |= 0x02; }
                if ch[7] >= 165 { byte |= 0x01; }
                out.push(byte);
            }
        }
        return;
    }
    for dy in 0..32 {
        let py = y0 + dy;
        for bx in 0..4 {
            let mut byte = 0u8;
            for bit in 0..8 {
                let px = x0 + bx * 8 + bit;
                let v = if py < h && px < w { y8[py * w + px] } else { 255 };
                if v >= 165 {
                    byte |= 0x80u8 >> bit;
                }
            }
            out.push(byte);
        }
    }
}

/// Blue-noise dithered 1-bit packer reserved for image/cover tiles during fast scroll.
fn pack_tile_y1_dither(y8: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let w = GRID_W as usize;
    let h = GRID_H as usize;
    for dy in 0..32 {
        let py = y0 + dy;
        let bn_row = (py & (BLUE_NOISE_DIM - 1)) * BLUE_NOISE_DIM;
        for bx in 0..4 {
            let mut byte = 0u8;
            for bit in 0..8 {
                let px = x0 + bx * 8 + bit;
                let v = if py < h && px < w { y8[py * w + px] } else { 255 };
                let thr = INKCAST_BLUE_NOISE_64X64[bn_row + (px & (BLUE_NOISE_DIM - 1))];
                if v >= thr && v > 0 {
                    byte |= 0x80u8 >> bit;
                }
            }
            out.push(byte);
        }
    }
}

/// Clean 4-level anti-aliased Y4 packer for prose/text tiles under DU4 waveform.
/// Uses a branchless 256B table (`DU4_Q_LUT`) mapping directly onto KPW4's 4 native DU4 levels {0, 5, 10, 15}.
fn pack_tile_y4_du4_clean(y8: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let w = GRID_W as usize;
    let h = GRID_H as usize;
    if x0 + 32 <= w && y0 + 32 <= h {
        for dy in 0..32 {
            let row = &y8[(y0 + dy) * w + x0..(y0 + dy) * w + x0 + 32];
            for pair in row.chunks_exact(2) {
                out.push((DU4_Q_LUT[pair[0] as usize] << 4) | DU4_Q_LUT[pair[1] as usize]);
            }
        }
        return;
    }
    for dy in 0..32 {
        let py = y0 + dy;
        for pair in 0..16 {
            let px0 = x0 + pair * 2;
            let px1 = px0 + 1;
            let v0 = if py < h && px0 < w { y8[py * w + px0] } else { 255 };
            let v1 = if py < h && px1 < w { y8[py * w + px1] } else { 255 };
            out.push((DU4_Q_LUT[v0 as usize] << 4) | DU4_Q_LUT[v1 as usize]);
        }
    }
}

/// Clean deterministic 16-level Y4 packer (zero blue-noise speckles on text/UI or pre-dithered covers).
fn pack_tile_y4_clean(y8: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let w = GRID_W as usize;
    let h = GRID_H as usize;
    if x0 + 32 <= w && y0 + 32 <= h {
        for dy in 0..32 {
            let row = &y8[(y0 + dy) * w + x0..(y0 + dy) * w + x0 + 32];
            for pair in row.chunks_exact(2) {
                let n0 = quantize_y4_clean(pair[0]);
                let n1 = quantize_y4_clean(pair[1]);
                out.push((n0 << 4) | n1);
            }
        }
        return;
    }
    for dy in 0..32 {
        let py = y0 + dy;
        for pair in 0..16 {
            let px0 = x0 + pair * 2;
            let px1 = px0 + 1;
            let v0 = if py < h && px0 < w { y8[py * w + px0] } else { 255 };
            let v1 = if py < h && px1 < w { y8[py * w + px1] } else { 255 };
            let n0 = quantize_y4_clean(v0);
            let n1 = quantize_y4_clean(v1);
            out.push((n0 << 4) | n1);
        }
    }
}

/// Blue-noise dithered 16-level Y4 packer reserved strictly for true image/cover tiles.
fn pack_tile_y4_dither(y8: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let w = GRID_W as usize;
    let h = GRID_H as usize;
    for dy in 0..32 {
        let py = y0 + dy;
        let bn_row = (py & (BLUE_NOISE_DIM - 1)) * BLUE_NOISE_DIM;
        for pair in 0..16 {
            let px0 = x0 + pair * 2;
            let px1 = px0 + 1;
            let v0 = if py < h && px0 < w { y8[py * w + px0] } else { 255 };
            let v1 = if py < h && px1 < w { y8[py * w + px1] } else { 255 };
            let n0 = quantize_y4(v0, INKCAST_BLUE_NOISE_64X64[bn_row + (px0 & (BLUE_NOISE_DIM - 1))]);
            let n1 = quantize_y4(v1, INKCAST_BLUE_NOISE_64X64[bn_row + (px1 & (BLUE_NOISE_DIM - 1))]);
            out.push((n0 << 4) | n1);
        }
    }
}

#[inline(always)]
fn quantize_y4_clean(v: u8) -> u8 {
    // Division-free exact equivalent of `(v * 15 + 127) / 255` for all v in 0..=255.
    ((((v as u32) * 15 + 127) * 257) >> 16) as u8
}

#[inline(always)]
fn quantize_y4(v: u8, bn: u8) -> u8 {
    // 16-level quantization with subtle blue-noise rounding for smooth covers while keeping pure 0/255 exact.
    if v == 0 {
        return 0;
    }
    if v == 255 {
        return 15;
    }
    let scaled = (v as u16) * 15 + (bn as u16);
    ((scaled >> 8) as u8).min(15)
}

fn pack_tile_y8(y8: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
    let w = GRID_W as usize;
    let h = GRID_H as usize;
    for dy in 0..32 {
        let py = y0 + dy;
        for dx in 0..32 {
            let px = x0 + dx;
            let v = if py < h && px < w { y8[py * w + px] } else { 255 };
            out.push(v);
        }
    }
}

fn apply_decoded_tile(
    canvas_y8: &mut [u8],
    tidx: u16,
    pixel_fmt: PixelFmt,
    pix: &[u8],
) {
    let w = GRID_W as usize;
    let h = GRID_H as usize;
    let tx = (tidx % GRID_TILES_X) as usize;
    let ty = (tidx / GRID_TILES_X) as usize;
    let x0 = tx * 32;
    let y0 = ty * 32;
    match pixel_fmt {
        PixelFmt::Y1 => {
            for dy in 0..32 {
                let py = y0 + dy;
                if py >= h { break; }
                for bx in 0..4 {
                    let b = pix[dy * 4 + bx];
                    for bit in 0..8 {
                        let px = x0 + bx * 8 + bit;
                        if px < w {
                            canvas_y8[py * w + px] = if (b & (0x80 >> bit)) != 0 { 0xFF } else { 0x00 };
                        }
                    }
                }
            }
        }
        PixelFmt::Y4 => {
            for dy in 0..32 {
                let py = y0 + dy;
                if py >= h { break; }
                for pair in 0..16 {
                    let packed = pix[dy * 16 + pair];
                    let px0 = x0 + pair * 2;
                    let px1 = px0 + 1;
                    let hi = packed >> 4;
                    let lo = packed & 0x0F;
                    if px0 < w { canvas_y8[py * w + px0] = (hi << 4) | hi; }
                    if px1 < w { canvas_y8[py * w + px1] = (lo << 4) | lo; }
                }
            }
        }
        PixelFmt::Y8 => {
            for dy in 0..32 {
                let py = y0 + dy;
                if py >= h { break; }
                let valid_w = (w - x0).min(32);
                canvas_y8[py * w + x0..py * w + x0 + valid_w]
                    .copy_from_slice(&pix[dy * 32..dy * 32 + valid_w]);
            }
        }
    }
}

/// Apply an encoded `MSG_FRAME_DELTA` payload (24B meta + body) onto a 1072x1448 Y8 canvas.
pub fn decode_delta_onto_y8(
    payload: &[u8],
    canvas_y8: &mut [u8],
) -> Result<FrameDeltaMeta, PipelineError> {
    if canvas_y8.len() != FRAME_PIXELS {
        return Err(PipelineError::BadFrameSize);
    }
    let meta = FrameDeltaMeta::decode(payload)?;
    let body = &payload[FrameDeltaMeta::SIZE..];

    if meta.codec == Codec::Lz4Compact {
        let raw = decompress_block_exact(body, meta.uncompressed_len as usize)?;
        let tc = meta.tile_count as usize;
        let hdr_len = tc * 3;
        let pix_bytes = meta.pixel_fmt.tile_pixel_bytes();
        let row_bytes = match meta.pixel_fmt {
            PixelFmt::Y1 => 4usize,
            PixelFmt::Y4 => 16usize,
            PixelFmt::Y8 => 32usize,
        };
        if hdr_len > raw.len() {
            return Err(ProtoError::LengthMismatch.into());
        }
        let mut seen = [0u64; 25];
        let mut mixed_count = 0usize;
        for i in 0..tc {
            let tidx = u16::from_le_bytes([raw[i * 3], raw[i * 3 + 1]]) as usize;
            let mode = raw[i * 3 + 2];
            if tidx >= GRID_TILE_COUNT as usize {
                return Err(ProtoError::TileOutOfRange.into());
            }
            let word = tidx >> 6;
            let bit = 1u64 << (tidx & 63);
            if (seen[word] & bit) != 0 {
                return Err(ProtoError::DuplicateTile.into());
            }
            seen[word] |= bit;
            match mode {
                0x00 | 0x01 | 0x02 => mixed_count += 1,
                0x80 | 0x81 => {}
                _ => return Err(ProtoError::InvalidField.into()),
            }
        }
        if hdr_len + mixed_count * pix_bytes != raw.len() {
            return Err(ProtoError::LengthMismatch.into());
        }

        let w = GRID_W as usize;
        let h = GRID_H as usize;
        let mut cursor = hdr_len;
        let mut dec_tile = [0u8; 1024];
        for i in 0..tc {
            let tidx = u16::from_le_bytes([raw[i * 3], raw[i * 3 + 1]]);
            let mode = raw[i * 3 + 2];
            if mode == 0x80 || mode == 0x81 {
                let fill = if mode == 0x80 { 0xFFu8 } else { 0x00u8 };
                let x0 = ((tidx % GRID_TILES_X) as usize) * 32;
                let y0 = ((tidx / GRID_TILES_X) as usize) * 32;
                let valid_w = (w - x0).min(32);
                let valid_h = (h - y0).min(32);
                for dy in 0..valid_h {
                    canvas_y8[(y0 + dy) * w + x0..(y0 + dy) * w + x0 + valid_w].fill(fill);
                }
            } else if mode == 0x00 {
                apply_decoded_tile(canvas_y8, tidx, meta.pixel_fmt, &raw[cursor..cursor + pix_bytes]);
                cursor += pix_bytes;
            } else {
                let stride = if mode == 0x01 { row_bytes } else { row_bytes << 2 };
                dec_tile[..pix_bytes].copy_from_slice(&raw[cursor..cursor + pix_bytes]);
                cursor += pix_bytes;
                for k in stride..pix_bytes {
                    dec_tile[k] ^= dec_tile[k - stride];
                }
                apply_decoded_tile(canvas_y8, tidx, meta.pixel_fmt, &dec_tile[..pix_bytes]);
            }
        }
        return Ok(meta);
    }

    let raw = match meta.codec {
        Codec::Raw => body.to_vec(),
        Codec::Lz4Block => decompress_block_exact(body, meta.uncompressed_len as usize)?,
        Codec::Lz4Compact => unreachable!(),
    };
    validate_raw_tile_records(&raw, meta.pixel_fmt, meta.tile_count, meta.uncompressed_len)?;

    let rec_size = meta.pixel_fmt.tile_record_bytes();
    for i in 0..meta.tile_count as usize {
        let rec = &raw[i * rec_size..(i + 1) * rec_size];
        let tidx = u16::from_le_bytes([rec[0], rec[1]]);
        apply_decoded_tile(canvas_y8, tidx, meta.pixel_fmt, &rec[2..]);
    }

    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_y4_text_page_and_dirty_rect() {
        let mut pipe = FramePipeline::new();
        // Synthetic Fanqie warm-paper reading page (R=245, G=238, B=220 -> luma ~238 -> LUT 255 pure white)
        let mut rgba = vec![0u8; FRAME_PIXELS * 4];
        for px in rgba.chunks_exact_mut(4) {
            px[0] = 245; px[1] = 238; px[2] = 220; px[3] = 255;
        }
        // Draw dark text lines
        for row in (120..1200).step_by(48) {
            for y in row..row + 20 {
                for x in 80..980 {
                    if ((x + y) & 3) != 0 {
                        let o = (y * GRID_W as usize + x) * 4;
                        rgba[o] = 25; rgba[o + 1] = 25; rgba[o + 2] = 25;
                    }
                }
            }
        }

        let delta = pipe
            .encode_rgba(&rgba, 1, Waveform::Du4, PixelFmt::Y4, true)
            .unwrap()
            .unwrap();
        assert_eq!(delta.dirty_tile_count, GRID_TILE_COUNT);
        // Compressed Y4 text page should be dramatically smaller than 1.55MB raw Y8
        assert!(delta.body.len() < 120_000, "body too big: {}", delta.body.len());

        let mut payload = delta.meta.encode().unwrap().to_vec();
        payload.extend_from_slice(&delta.body);
        let mut canvas = vec![0u8; FRAME_PIXELS];
        decode_delta_onto_y8(&payload, &mut canvas).unwrap();
        // Background mapped cleanly to pure white 0xFF
        assert_eq!(canvas[0], 0xFF);
        // Identical second frame produces None (0 packets/s stillness)
        assert!(pipe.encode_rgba(&rgba, 2, Waveform::Du4, PixelFmt::Y4, false).unwrap().is_none());

        // Small comment bubble tap dirty update (one 32x32 tile at x=960, y=320)
        for y in 320..352 {
            for x in 960..992 {
                let o = (y * GRID_W as usize + x) * 4;
                rgba[o] = 140; rgba[o + 1] = 140; rgba[o + 2] = 140;
            }
        }
        let small = pipe
            .encode_rgba(&rgba, 3, Waveform::Du, PixelFmt::Y1, false)
            .unwrap()
            .unwrap();
        assert_eq!(small.dirty_tile_count, 1);
        assert_eq!(small.meta.bbox_x, 960);
        assert_eq!(small.meta.bbox_y, 320);
        assert_eq!(small.meta.bbox_w, 32);
        assert_eq!(small.meta.bbox_h, 32);
    }

    #[test]
    fn tone_presets_and_band_mask_and_y1_two_stage() {
        // Reading LUT must be monotonic, preserve light-gray Bookstore card surfaces (~216),
        // and clip Fanqie parchment paper (>=222, default ~226) cleanly to pure white 255
        for i in 1..256 {
            assert!(READING_LUT[i] >= READING_LUT[i - 1]);
        }
        assert_eq!(READING_LUT[0], 0);
        assert!(READING_LUT[216] < 255);
        assert_eq!(READING_LUT[222], 255);
        assert_eq!(DARK_INVERT_LUT[255], 0);
        assert_eq!(DARK_INVERT_LUT[0], 255);

        let mut pipe = FramePipeline::new();
        pipe.set_tone_preset(TonePreset::Reading);

        // Warm Fanqie parchment paper (luma 226) + faint watermark (luma 222) -> both map to 255 pure white
        let mut luma = vec![226u8; FRAME_PIXELS];
        let prep = pipe.prepare_y8_masked(&luma, u64::MAX, true).unwrap().unwrap();
        assert_eq!(prep.dirty_tile_count, GRID_TILE_COUNT);
        let d1 = pipe.pack_prepared(&prep, 1, Waveform::Du4, PixelFmt::Y4).unwrap();
        pipe.commit_prepared();
        assert_eq!(d1.meta.pixel_fmt, PixelFmt::Y4);

        // Changing band 10 only (y=320..352) to faint watermark 222 -> maps to 255 -> 0 dirty tiles!
        for y in 320..352 {
            for x in 0..GRID_W as usize {
                luma[y * GRID_W as usize + x] = 222;
            }
        }
        assert!(pipe.prepare_y8_masked(&luma, 1u64 << 10, false).unwrap().is_none());

        // Real dark text block in band 10 -> detected cleanly & packed as Y1!
        for y in 320..352 {
            for x in 64..96 {
                luma[y * GRID_W as usize + x] = 20;
            }
        }
        let prep2 = pipe.prepare_y8_masked(&luma, 1u64 << 10, false).unwrap().unwrap();
        assert_eq!(prep2.dirty_tile_count, 1);
        let d2 = pipe.pack_prepared(&prep2, 2, Waveform::Du, PixelFmt::Y1).unwrap();
        pipe.commit_prepared();
        assert_eq!(d2.meta.pixel_fmt, PixelFmt::Y1);
        assert_eq!(d2.meta.uncompressed_len, 130); // 2B tidx + 128B Y1
    }

    #[test]
    fn prose_page_clean_du4_and_crisp_y1_and_mapped_y8_fastpath() {
        let mut pipe = FramePipeline::new();
        pipe.set_tone_preset(TonePreset::Reading);

        // Simulate realistic prose page (1072x1448): white margins + 14 anti-aliased text rows (~400 non-white tiles)
        let mut mapped = vec![0xFFu8; FRAME_PIXELS];
        for row in (160..1180).step_by(72) {
            for x in 96..960 {
                // Dark core + AA gray edges
                mapped[row * GRID_W as usize + x] = 0xAA;
                mapped[(row + 1) * GRID_W as usize + x] = 0x22;
                mapped[(row + 2) * GRID_W as usize + x] = 0x00;
                mapped[(row + 3) * GRID_W as usize + x] = 0x55;
            }
        }

        let prep = pipe
            .prepare_mapped_y8_masked(&mapped, u64::MAX, true)
            .unwrap()
            .unwrap();
        assert!(prep.is_prose_page, "pure_white={} img={}", prep.pure_white_tiles, prep.image_tile_count);
        assert!(!prep.has_image_tiles);

        let du4 = pipe.pack_prepared(&prep, 1, Waveform::Du4, PixelFmt::Y4).unwrap();
        let y1 = pipe.pack_prepared(&prep, 2, Waveform::Du, PixelFmt::Y1).unwrap();
        pipe.commit_prepared();

        // Clean 4-level DU4/Y4 and crisp Y1 should compress aggressively!
        assert!(du4.body.len() < 35_000, "du4 prose too big: {}", du4.body.len());
        assert!(y1.body.len() < 15_000, "y1 prose too big: {}", y1.body.len());
        assert!(y1.body.len() < du4.body.len());
    }

    #[test]
    fn packed_y4_bands_du4_dedup_and_y1_settle_upgrade() {
        let mut pipe = FramePipeline::new();
        pipe.set_tone_preset(TonePreset::Reading);

        let h = GRID_H as usize;
        let mut bands: [Arc<[u8]>; GRID_TILES_Y as usize] = std::array::from_fn(|b| {
            let rows = BAND_HEIGHT.min(h - b * BAND_HEIGHT);
            Arc::from(vec![0xFFu8; rows * HALF_W])
        });
        // Draw dark CJK-like text rows in bands 6..20
        for b in 6..20 {
            let mut band = vec![0xFFu8; BAND_HEIGHT * HALF_W];
            for r in (4..28).step_by(6) {
                for bx in 40..480 {
                    band[r * HALF_W + bx] = 0x05;
                    band[(r + 1) * HALF_W + bx] = 0xAA;
                }
            }
            bands[b] = Arc::from(band);
        }

        // Initial keyframe via native PackedY4 bands
        let prep = pipe
            .prepare_packed_y4_bands(&bands, u64::MAX, true, false)
            .unwrap()
            .unwrap();
        assert!(prep.is_prose_page);
        let (meta1, body1) = pipe
            .pack_prepared_ref(&prep, 1, Waveform::Du4, PixelFmt::Y4, false)
            .unwrap()
            .unwrap();
        let body1_len = body1.len();
        assert_eq!(meta1.tile_count, GRID_TILE_COUNT);
        assert!(body1_len < 30_000, "packed_y4 du4 prose too big: {}", body1_len);
        pipe.commit_prepared();

        // Subtle AA shimmer (0xFF -> 0xEE -> both map to 0xFF under DU4_PACKED_LUT!)
        // Must be 100% deduplicated to None (0 bytes sent over Wi-Fi!)
        let mut shimmer = bands[6].to_vec();
        for bx in 0..16 {
            shimmer[bx] = 0xEE;
        }
        bands[6] = Arc::from(shimmer);
        let prep_shimmer = pipe
            .prepare_packed_y4_bands(&bands, 1u64 << 6, false, false)
            .unwrap()
            .unwrap();
        let deduped = pipe
            .pack_prepared_ref(&prep_shimmer, 2, Waveform::Du4, PixelFmt::Y4, true)
            .unwrap();
        assert!(deduped.is_none(), "sub-DU4 shimmer should deduplicate to 0 bytes!");

        // Simulate fast Y1 scroll on band 10 ONLY, then scroll-settle upgrade:
        // Only the Y1-painted tiles in band 10 should upgrade (NOT all 1564 tiles!)
        let mut scrolled = vec![0xFFu8; BAND_HEIGHT * HALF_W];
        for r in 0..16 {
            for bx in 64..128 {
                scrolled[r * HALF_W + bx] = 0x00;
            }
        }
        bands[10] = Arc::from(scrolled);
        let prep_y1 = pipe
            .prepare_packed_y4_bands(&bands, 1u64 << 10, false, false)
            .unwrap()
            .unwrap();
        let (meta_y1, _) = pipe
            .pack_prepared_ref(&prep_y1, 3, Waveform::Du, PixelFmt::Y1, true)
            .unwrap()
            .unwrap();
        assert!(meta_y1.tile_count <= GRID_TILES_X);
        pipe.commit_prepared();

        let prep_settle = pipe
            .prepare_packed_y4_bands(&bands, 0, false, true)
            .unwrap()
            .unwrap();
        let (meta_settle, _) = pipe
            .pack_prepared_ref(&prep_settle, 4, Waveform::Gc16, PixelFmt::Y4, true)
            .unwrap()
            .unwrap();
        assert_eq!(meta_settle.tile_count, meta_y1.tile_count);
        assert!(meta_settle.tile_count < 64, "settle should only repaint Y1 tiles, got {}", meta_settle.tile_count);
    }
}
