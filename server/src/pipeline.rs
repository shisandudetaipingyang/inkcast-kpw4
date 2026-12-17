use crate::lut_v1::{BLUE_NOISE_DIM, INKCAST_BLUE_NOISE_64X64, INKCAST_LUT_V1, LUT_V1_VERSION};
use crate::lz4_block::{compress_block, decompress_block_exact, Lz4Error};
use crate::proto::{
    validate_raw_tile_records, Codec, FrameDeltaMeta, PixelFmt, ProtoError, Waveform, GRID_H,
    GRID_TILES_X, GRID_TILES_Y, GRID_TILE_COUNT, GRID_W, TILE_SIZE,
};

pub const FRAME_PIXELS: usize = (GRID_W as usize) * (GRID_H as usize);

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

#[derive(Debug, Clone)]
pub struct EncodedDelta {
    pub meta: FrameDeltaMeta,
    pub body: Vec<u8>,
    pub has_image_tiles: bool,
    pub dirty_tile_count: u16,
}

/// Stateful per-session E-Ink frame differ & tile encoder for 1072x1448.
pub struct FramePipeline {
    prev_tile_hash: [u64; GRID_TILE_COUNT as usize],
    has_prev: bool,
    y8_buf: Vec<u8>,
}

impl FramePipeline {
    pub fn new() -> Self {
        Self {
            prev_tile_hash: [0u64; GRID_TILE_COUNT as usize],
            has_prev: false,
            y8_buf: vec![0xFFu8; FRAME_PIXELS],
        }
    }

    pub fn invalidate(&mut self) {
        self.has_prev = false;
    }

    /// Convert RGBA_8888 (1072*1448*4) through Fanqie LUT v1, diff 32x32 tiles,
    /// pack dirty tiles into Y1/Y4/Y8, and LZ4-compress the record stream.
    pub fn encode_rgba(
        &mut self,
        rgba: &[u8],
        frame_id: u32,
        wfm: Waveform,
        pixel_fmt: PixelFmt,
        force_keyframe: bool,
    ) -> Result<Option<EncodedDelta>, PipelineError> {
        if rgba.len() != FRAME_PIXELS * 4 {
            return Err(PipelineError::BadFrameSize);
        }

        // Convert RGBA -> Y8 via integer Rec.601 luminance + Fanqie LUT v1
        for (dst, px) in self.y8_buf.iter_mut().zip(rgba.chunks_exact(4)) {
            let luma = ((px[0] as u32 * 77 + px[1] as u32 * 150 + px[2] as u32 * 29) >> 8) as usize;
            *dst = INKCAST_LUT_V1[luma];
        }

        self.encode_y8_internal(frame_id, wfm, pixel_fmt, force_keyframe)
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
        self.y8_buf.copy_from_slice(y8);
        self.encode_y8_internal(frame_id, wfm, pixel_fmt, force_keyframe)
    }

    fn encode_y8_internal(
        &mut self,
        frame_id: u32,
        wfm: Waveform,
        pixel_fmt: PixelFmt,
        force_keyframe: bool,
    ) -> Result<Option<EncodedDelta>, PipelineError> {
        let full = force_keyframe || !self.has_prev;
        let mut dirty_tiles: Vec<u16> = Vec::with_capacity(if full { GRID_TILE_COUNT as usize } else { 128 });
        let mut has_image_tiles = false;

        let mut min_tx = GRID_TILES_X;
        let mut min_ty = GRID_TILES_Y;
        let mut max_tx = 0u16;
        let mut max_ty = 0u16;

        let w = GRID_W as usize;
        let h = GRID_H as usize;
        let ts = TILE_SIZE as usize;

        for ty in 0..GRID_TILES_Y {
            let y0 = (ty as usize) * ts;
            let y1 = (y0 + ts).min(h);
            for tx in 0..GRID_TILES_X {
                let x0 = (tx as usize) * ts;
                let x1 = (x0 + ts).min(w);
                let tidx = (ty as usize) * (GRID_TILES_X as usize) + (tx as usize);

                let mut hash: u64 = 0xcbf29ce484222325;
                let mut midtone_count: u32 = 0;
                for y in y0..y1 {
                    let row = &self.y8_buf[y * w + x0..y * w + x1];
                    for &p in row {
                        hash ^= p as u64;
                        hash = hash.wrapping_mul(0x100000001b3);
                        if (48..=210).contains(&p) {
                            midtone_count += 1;
                        }
                    }
                }

                if full || hash != self.prev_tile_hash[tidx] {
                    self.prev_tile_hash[tidx] = hash;
                    dirty_tiles.push(tidx as u16);
                    if tx < min_tx { min_tx = tx; }
                    if ty < min_ty { min_ty = ty; }
                    if tx > max_tx { max_tx = tx; }
                    if ty > max_ty { max_ty = ty; }
                    // Dense midtone block (>35% gray pixels) indicates cover/illustration
                    if midtone_count > 360 {
                        has_image_tiles = true;
                    }
                }
            }
        }
        self.has_prev = true;

        if dirty_tiles.is_empty() {
            return Ok(None);
        }

        let rec_size = pixel_fmt.tile_record_bytes();
        let uncompressed_len = dirty_tiles.len() * rec_size;
        let mut raw = Vec::with_capacity(uncompressed_len);

        for &tidx in &dirty_tiles {
            raw.extend_from_slice(&tidx.to_le_bytes());
            let tx = (tidx % GRID_TILES_X) as usize;
            let ty = (tidx / GRID_TILES_X) as usize;
            let x0 = tx * ts;
            let y0 = ty * ts;
            match pixel_fmt {
                PixelFmt::Y1 => pack_tile_y1(&self.y8_buf, x0, y0, &mut raw),
                PixelFmt::Y4 => pack_tile_y4(&self.y8_buf, x0, y0, &mut raw),
                PixelFmt::Y8 => pack_tile_y8(&self.y8_buf, x0, y0, &mut raw),
            }
        }

        let compressed = compress_block(&raw);
        let (codec, body) = if compressed.len() < raw.len() {
            (Codec::Lz4Block, compressed)
        } else {
            (Codec::Raw, raw)
        };

        let bbox_x = min_tx * TILE_SIZE;
        let bbox_y = min_ty * TILE_SIZE;
        let bbox_x1 = ((max_tx + 1) * TILE_SIZE).min(GRID_W);
        let bbox_y1 = ((max_ty + 1) * TILE_SIZE).min(GRID_H);

        let meta = FrameDeltaMeta {
            frame_id,
            wfm,
            pixel_fmt,
            codec,
            lut_ver: LUT_V1_VERSION,
            bbox_x,
            bbox_y,
            bbox_w: bbox_x1 - bbox_x,
            bbox_h: bbox_y1 - bbox_y,
            tile_count: dirty_tiles.len() as u16,
            uncompressed_len: uncompressed_len as u32,
        };
        meta.validate()?;

        Ok(Some(EncodedDelta {
            meta,
            body,
            has_image_tiles,
            dirty_tile_count: dirty_tiles.len() as u16,
        }))
    }
}

impl Default for FramePipeline {
    fn default() -> Self {
        Self::new()
    }
}

fn pack_tile_y1(y8: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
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

fn pack_tile_y4(y8: &[u8], x0: usize, y0: usize, out: &mut Vec<u8>) {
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

#[inline]
fn quantize_y4(v: u8, bn: u8) -> u8 {
    // 16-level quantization with subtle blue-noise rounding for smooth covers while keeping pure 0/255 exact.
    if v == 0 {
        return 0;
    }
    if v == 255 {
        return 15;
    }
    let scaled = (v as u16) * 15 + ((bn as u16) >> 0);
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
}
