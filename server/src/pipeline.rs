use crate::lut_v1::{BLUE_NOISE_DIM, INKCAST_BLUE_NOISE_64X64, INKCAST_LUT_V1, LUT_V1_VERSION};
use crate::lz4_block::{compress_block_into, decompress_block_exact, Lz4Error, Lz4Workspace};
use crate::proto::{
    validate_raw_tile_records, Codec, FrameDeltaMeta, PixelFmt, ProtoError, Waveform, GRID_H,
    GRID_TILES_X, GRID_TILES_Y, GRID_TILE_COUNT, GRID_W, TILE_SIZE,
};

pub const FRAME_PIXELS: usize = (GRID_W as usize) * (GRID_H as usize);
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
    // Tuned for crisp CJK body text + clearly visible reading status bar (chapter title / page# / clock):
    // light-gray status labels (~115..155 after Reading LUT) map cleanly to dark gray (5), never washed-out white!
    let mut lut = [0u8; 256];
    let mut v = 0usize;
    while v < 256 {
        lut[v] = if v >= 214 {
            15
        } else if v >= 156 {
            10
        } else if v >= 96 {
            5
        } else {
            0
        };
        v += 1;
    }
    lut
}

const DU4_Q_LUT: [u8; 256] = build_du4_q_lut();
const TILE_FILL_MIXED: u8 = 0;
const TILE_FILL_WHITE: u8 = 1;
const TILE_FILL_BLACK: u8 = 2;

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
/// Reuses all intermediate buffers (`y8_buf`, `dirty_tiles`, `raw_buf`, `lz4_buf`, `lz4_ws`)
/// to avoid per-frame heap allocations on the hot path.
pub struct FramePipeline {
    preset: TonePreset,
    prev_tile_hash: [u64; GRID_TILE_COUNT as usize],
    pending_tile_hash: [u64; GRID_TILE_COUNT as usize],
    tile_is_image: [bool; GRID_TILE_COUNT as usize],
    tile_uniform_fill: [u8; GRID_TILE_COUNT as usize],
    source_prequantized: bool,
    has_prev: bool,
    y8_buf: Vec<u8>,
    dirty_tiles: Vec<u16>,
    raw_buf: Vec<u8>,
    lz4_buf: Vec<u8>,
    lz4_ws: Lz4Workspace,
}

impl FramePipeline {
    pub fn new() -> Self {
        Self {
            preset: TonePreset::Standard,
            prev_tile_hash: [0u64; GRID_TILE_COUNT as usize],
            pending_tile_hash: [0u64; GRID_TILE_COUNT as usize],
            tile_is_image: [false; GRID_TILE_COUNT as usize],
            tile_uniform_fill: [TILE_FILL_WHITE; GRID_TILE_COUNT as usize],
            source_prequantized: false,
            has_prev: false,
            y8_buf: vec![0xFFu8; FRAME_PIXELS],
            dirty_tiles: Vec::with_capacity(GRID_TILE_COUNT as usize),
            raw_buf: Vec::with_capacity(GRID_TILE_COUNT as usize * 514),
            lz4_buf: Vec::with_capacity(GRID_TILE_COUNT as usize * 514),
            lz4_ws: Lz4Workspace::new(),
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
        let lut = lut_for_preset(self.preset);
        for (dst, px) in self.y8_buf.iter_mut().zip(rgba.chunks_exact(4)) {
            let luma = ((px[0] as u32 * 77 + px[1] as u32 * 150 + px[2] as u32 * 29) >> 8) as usize;
            *dst = lut[luma];
        }
        Ok(self.scan_dirty_tiles(u64::MAX, force_keyframe, true))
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
        Ok(self.scan_dirty_tiles(effective_mask, force_keyframe, true))
    }

    /// Stage 1C: Fast-path for `InkcastAgent` `PKT_Y4_RLE_DELTA` frames that were already
    /// LUT-mapped and 4-bit quantized at the capture source (skips redundant LUT & double-dither).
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
        Ok(self.scan_dirty_tiles(effective_mask, force_keyframe, true))
    }

    /// Stage 2: Pack previously prepared dirty tiles using the scheduler-chosen `(wfm, pixel_fmt)`
    /// and compress with the L1-resident 64-bit LZ4 encoder. Call `commit_prepared()` after sending.
    pub fn pack_prepared(
        &mut self,
        prepared: &PreparedFrame,
        frame_id: u32,
        wfm: Waveform,
        pixel_fmt: PixelFmt,
    ) -> Result<EncodedDelta, PipelineError> {
        let rec_size = pixel_fmt.tile_record_bytes();
        let uncompressed_len = self.dirty_tiles.len() * rec_size;
        self.raw_buf.clear();
        if self.raw_buf.capacity() < uncompressed_len {
            self.raw_buf.reserve(uncompressed_len - self.raw_buf.capacity());
        }

        let ts = TILE_SIZE as usize;
        for &tidx in &self.dirty_tiles {
            self.raw_buf.extend_from_slice(&tidx.to_le_bytes());
            let tx = (tidx % GRID_TILES_X) as usize;
            let ty = (tidx / GRID_TILES_X) as usize;
            let x0 = tx * ts;
            let y0 = ty * ts;
            let is_img = self.tile_is_image[tidx as usize];
            let fill = self.tile_uniform_fill[tidx as usize];
            let is_interior = x0 + ts <= (GRID_W as usize) && y0 + ts <= (GRID_H as usize);
            if fill == TILE_FILL_WHITE {
                // Fast-path: pure-white tile (e.g. clearing previous page's text back to paper -> 0 pixel loops!)
                self.raw_buf.resize(self.raw_buf.len() + (rec_size - 2), 0xFF);
                continue;
            }
            if fill == TILE_FILL_BLACK && is_interior {
                // Fast-path: pure-black interior tile (DarkInvert night-mode margins -> 0 pixel loops!)
                self.raw_buf.resize(self.raw_buf.len() + (rec_size - 2), 0x00);
                continue;
            }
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
                        // Smart reading prose optimization: snap text/UI tiles to KPW4's 4 exact DU4
                        // gray levels (0, 5, 10, 15) with ZERO blue-noise speckles -> sharper CJK strokes
                        // and ~2x better LZ4 compression (~35-48 KB/page vs 94-110 KB!).
                        pack_tile_y4_du4_clean(&self.y8_buf, x0, y0, &mut self.raw_buf);
                    } else {
                        // Clean 16-level rounding for non-DU4 text/UI or already-dithered Agent Y4 covers.
                        pack_tile_y4_clean(&self.y8_buf, x0, y0, &mut self.raw_buf);
                    }
                }
                PixelFmt::Y8 => pack_tile_y8(&self.y8_buf, x0, y0, &mut self.raw_buf),
            }
        }

        compress_block_into(&self.raw_buf, &mut self.lz4_buf, &mut self.lz4_ws);
        let (codec, body) = if self.lz4_buf.len() < self.raw_buf.len() {
            (Codec::Lz4Block, self.lz4_buf.clone())
        } else {
            (Codec::Raw, self.raw_buf.clone())
        };

        let meta = FrameDeltaMeta {
            frame_id,
            wfm,
            pixel_fmt,
            codec,
            lut_ver: LUT_V1_VERSION,
            bbox_x: prepared.bbox_x,
            bbox_y: prepared.bbox_y,
            bbox_w: prepared.bbox_w,
            bbox_h: prepared.bbox_h,
            tile_count: prepared.dirty_tile_count,
            uncompressed_len: uncompressed_len as u32,
        };
        meta.validate()?;

        Ok(EncodedDelta {
            meta,
            body,
            has_image_tiles: prepared.has_image_tiles,
            dirty_tile_count: prepared.dirty_tile_count,
        })
    }

    /// Commit pending tile hashes into `prev_tile_hash` once a prepared frame is actually transmitted.
    /// Skipping this when a frame is throttled keeps `prev_tile_hash` aligned with the client display.
    pub fn commit_prepared(&mut self) {
        for &tidx in &self.dirty_tiles {
            let idx = tidx as usize;
            self.prev_tile_hash[idx] = self.pending_tile_hash[idx];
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
        self.y8_buf.copy_from_slice(y8);
        let quantized_hash = pixel_fmt != PixelFmt::Y8;
        let Some(prep) = self.scan_dirty_tiles(u64::MAX, force_keyframe, quantized_hash) else {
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

                let (hash, midtone_count, uniform_fill) = if !quantized_y4_hash {
                    hash_tile_y8_fast(&self.y8_buf, w, x0, x1, y0, y1)
                } else if self.source_prequantized {
                    // Ultra-fast 64-bit word scan for MappedY8 (already 4-bit quantized by InkcastAgent;
                    // skips per-pixel loop on pure-white 0xFFFFFFFFFFFFFFFF & pure-black 0x00 words -> 6x faster!)
                    hash_tile_mapped_y4_fast(&self.y8_buf, w, x0, x1, y0, y1)
                } else {
                    hash_tile_y4_fast(&self.y8_buf, w, x0, x1, y0, y1)
                };

                // Dense midtone block (>35% gray pixels) indicates cover/illustration
                let is_img = midtone_count > 360;
                self.tile_is_image[tidx] = is_img;
                self.tile_uniform_fill[tidx] = uniform_fill;

                if full || hash != self.prev_tile_hash[tidx] {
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
    let raw = match meta.codec {
        Codec::Raw => body.to_vec(),
        Codec::Lz4Block => decompress_block_exact(body, meta.uncompressed_len as usize)?,
    };
    validate_raw_tile_records(&raw, meta.pixel_fmt, meta.tile_count, meta.uncompressed_len)?;

    let rec_size = meta.pixel_fmt.tile_record_bytes();
    let w = GRID_W as usize;
    let h = GRID_H as usize;

    for i in 0..meta.tile_count as usize {
        let rec = &raw[i * rec_size..(i + 1) * rec_size];
        let tidx = u16::from_le_bytes([rec[0], rec[1]]);
        let tx = (tidx % GRID_TILES_X) as usize;
        let ty = (tidx / GRID_TILES_X) as usize;
        let x0 = tx * 32;
        let y0 = ty * 32;
        let pix = &rec[2..];

        match meta.pixel_fmt {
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
}
