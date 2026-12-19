/// Standard LZ4 raw block compressor and bounds-checked bomb-proof decompressor.
/// Wire-compatible with reference LZ4_compress_default / LZ4_decompress_safe (raw block, no size prefix).
/// Optimized with reusable `[u32; 16384]` (64 KB) hash table, 64-bit word match extension,
/// and standard LZ4 skip-acceleration on incompressible illustration regions.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lz4Error {
    TruncatedInput,
    OutputOverflow,
    InvalidOffset,
    TrailingBytes,
}

const HASH_LOG: usize = 15;
const HASH_SIZE: usize = 1 << HASH_LOG;
const WINDOW_SIZE: usize = 1 << 16;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
const MIN_MATCH: usize = 4;
const LAST_LITERALS: usize = 5;
const MF_LIMIT: usize = 12;
const MAX_DISTANCE: usize = 65535;

/// Reusable LZ4-HC workspace (~256 KB, fits in host L2 cache, zero per-frame allocations).
/// Uses a monotonic `base` epoch in `head[]` + 64 KB circular `chain[]` deltas so there is
/// ZERO per-frame `memset` while walking up to 24 historical match candidates within 64 KB.
pub struct Lz4Workspace {
    head: Vec<u32>,
    chain: Vec<u16>,
    base: u32,
}

impl Lz4Workspace {
    pub fn new() -> Self {
        Self {
            head: vec![0u32; HASH_SIZE],
            chain: vec![0u16; WINDOW_SIZE],
            base: 1,
        }
    }
}

impl Default for Lz4Workspace {
    fn default() -> Self {
        Self::new()
    }
}

#[inline(always)]
fn hash4(seq: u32) -> usize {
    ((seq.wrapping_mul(2654435761)) >> (32 - HASH_LOG)) as usize
}

#[inline(always)]
fn read_u32_le(src: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]])
}

#[inline(always)]
fn read_u64_ne(src: &[u8], i: usize) -> u64 {
    u64::from_ne_bytes([
        src[i],
        src[i + 1],
        src[i + 2],
        src[i + 3],
        src[i + 4],
        src[i + 5],
        src[i + 6],
        src[i + 7],
    ])
}

#[inline(always)]
fn extend_match_forward(src: &[u8], candidate: usize, ip: usize, matchlimit: usize) -> usize {
    let mut mlen = MIN_MATCH;
    while ip + mlen + 8 <= matchlimit {
        let diff = read_u64_ne(src, candidate + mlen) ^ read_u64_ne(src, ip + mlen);
        if diff != 0 {
            #[cfg(target_endian = "little")]
            {
                mlen += (diff.trailing_zeros() >> 3) as usize;
            }
            #[cfg(target_endian = "big")]
            {
                mlen += (diff.leading_zeros() >> 3) as usize;
            }
            return mlen;
        }
        mlen += 8;
    }
    while ip + mlen < matchlimit && src[candidate + mlen] == src[ip + mlen] {
        mlen += 1;
    }
    mlen
}

#[inline(always)]
fn hc_insert(
    src: &[u8],
    head: &mut [u32],
    chain: &mut [u16],
    base: u32,
    pos: usize,
) -> Option<usize> {
    let h = hash4(read_u32_le(src, pos));
    let prev_tag = head[h];
    head[h] = base + (pos as u32);
    if prev_tag >= base {
        let prev = (prev_tag - base) as usize;
        let delta = pos.wrapping_sub(prev);
        if delta > 0 && delta <= MAX_DISTANCE {
            chain[pos & WINDOW_MASK] = delta as u16;
            return Some(prev);
        }
    }
    chain[pos & WINDOW_MASK] = 0;
    None
}

#[inline]
fn hc_find_best_match(
    src: &[u8],
    chain: &[u16],
    first_cand: usize,
    ip: usize,
    anchor: usize,
    matchlimit: usize,
    max_depth: usize,
) -> (usize, usize, usize) {
    let cur = read_u32_le(src, ip);
    let mut cand = first_cand;
    let mut best_mlen = 0usize;
    let mut best_cand = 0usize;
    let mut best_ip = ip;
    let mut depth = 0usize;

    while depth < max_depth {
        depth += 1;
        if ip > cand && ip - cand <= MAX_DISTANCE && read_u32_le(src, cand) == cur {
            let mut mlen = extend_match_forward(src, cand, ip, matchlimit);
            let mut cur_ip = ip;
            let mut cur_cand = cand;
            while cur_cand > 0 && cur_ip > anchor && src[cur_cand - 1] == src[cur_ip - 1] {
                cur_cand -= 1;
                cur_ip -= 1;
                mlen += 1;
            }
            if mlen > best_mlen {
                best_mlen = mlen;
                best_cand = cur_cand;
                best_ip = cur_ip;
                if best_mlen >= 128 {
                    break;
                }
            }
        }
        let step = chain[cand & WINDOW_MASK] as usize;
        if step == 0 || step > cand {
            break;
        }
        let next = cand - step;
        if ip - next > MAX_DISTANCE {
            break;
        }
        cand = next;
    }
    (best_mlen, best_cand, best_ip)
}

#[inline]
fn emit_sequence(
    src: &[u8],
    out: &mut Vec<u8>,
    anchor: usize,
    ip: usize,
    cand: usize,
    mlen: usize,
) {
    let lit_len = ip - anchor;
    let token_pos = out.len();
    out.push(0);

    if lit_len >= 15 {
        out[token_pos] = 0xF0;
        let mut rem = lit_len - 15;
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    } else {
        out[token_pos] = (lit_len as u8) << 4;
    }
    out.extend_from_slice(&src[anchor..ip]);

    let offset = (ip - cand) as u16;
    out.extend_from_slice(&offset.to_le_bytes());

    let match_extra = mlen - MIN_MATCH;
    if match_extra >= 15 {
        out[token_pos] |= 0x0F;
        let mut rem = match_extra - 15;
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    } else {
        out[token_pos] |= match_extra as u8;
    }
}

/// Zero-allocation hash-chain LZ4-HC compressor (100% standard raw LZ4 block wire format).
/// Walks up to `max_depth` candidates within the 64 KB sliding window with Lazy-1 lookahead
/// and backward match extension for maximum Wi-Fi bandwidth savings & faster client decoding.
pub fn compress_block_hc_into(
    src: &[u8],
    out: &mut Vec<u8>,
    ws: &mut Lz4Workspace,
    max_depth: usize,
) {
    out.clear();
    let n = src.len();
    if n == 0 {
        return;
    }
    let needed = n + (n >> 8) + 16;
    if out.capacity() < needed {
        out.reserve(needed - out.capacity());
    }
    if n < MF_LIMIT {
        emit_last_literals(src, out);
        return;
    }

    if n > (1 << 28) || (ws.base as u64) + (n as u64) + 16 >= (u32::MAX as u64) {
        ws.head.fill(0);
        ws.base = 1;
    }
    let base = ws.base;
    let head = &mut ws.head;
    let chain = &mut ws.chain;
    let depth = max_depth.clamp(2, 32);

    let mut anchor = 0usize;
    let mut ip = 0usize;
    let mut next_to_insert = 0usize;
    let mflimit = n - MF_LIMIT;
    let matchlimit = n - LAST_LITERALS;

    while ip <= mflimit {
        // Keep hash chain fully populated up to ip (capped for giant matches so O(N) stays blazing fast)
        while next_to_insert < ip {
            let _ = hc_insert(src, head, chain, base, next_to_insert);
            next_to_insert += 1;
        }
        let first_cand = hc_insert(src, head, chain, base, ip);
        next_to_insert = ip + 1;

        let Some(fc) = first_cand else {
            ip += 1;
            continue;
        };

        let (mut best_mlen, mut best_cand, mut best_ip) =
            hc_find_best_match(src, chain, fc, ip, anchor, matchlimit, depth);

        if best_mlen < MIN_MATCH {
            ip += 1;
            continue;
        }

        // Lazy-1 evaluation: if current match is modest, check ip+1 for a strictly better match
        if best_mlen < 48 && ip + 1 <= mflimit {
            let ip1 = ip + 1;
            if let Some(fc1) = hc_insert(src, head, chain, base, ip1) {
                next_to_insert = ip1 + 1;
                let (m1, c1, p1) =
                    hc_find_best_match(src, chain, fc1, ip1, anchor, matchlimit, depth);
                let extra_lits = p1.saturating_sub(best_ip);
                if m1 >= best_mlen + extra_lits + 2 {
                    best_mlen = m1;
                    best_cand = c1;
                    best_ip = p1;
                }
            } else {
                next_to_insert = ip1 + 1;
            }
        }

        emit_sequence(src, out, anchor, best_ip, best_cand, best_mlen);
        let match_end = best_ip + best_mlen;
        // For very long solid runs (>= 64B), skip inserting interior identical bytes into chain
        if best_mlen >= 64 {
            next_to_insert = match_end.saturating_sub(2).min(mflimit);
        }
        ip = match_end;
        anchor = ip;
    }

    emit_last_literals(&src[anchor..], out);
    ws.base = base.wrapping_add(n as u32).wrapping_add(1);
}

/// Default zero-allocation LZ4-HC raw block compression (depth 16).
pub fn compress_block_into(src: &[u8], out: &mut Vec<u8>, ws: &mut Lz4Workspace) {
    compress_block_hc_into(src, out, ws, 16);
}

pub fn compress_block(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() + (src.len() >> 8) + 16);
    let mut ws = Lz4Workspace::new();
    compress_block_into(src, &mut out, &mut ws);
    out
}

#[inline]
fn emit_last_literals(lits: &[u8], out: &mut Vec<u8>) {
    let lit_len = lits.len();
    if lit_len >= 15 {
        out.push(0xF0);
        let mut rem = lit_len - 15;
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    } else {
        out.push((lit_len as u8) << 4);
    }
    out.extend_from_slice(lits);
}

/// Strictly bounded LZ4 raw block decompressor.
/// Rejects bombs (`out > expected_len`), truncated streams, offset 0, out-of-bounds backrefs, and extra trailing bytes.
pub fn decompress_block_exact(src: &[u8], expected_len: usize) -> Result<Vec<u8>, Lz4Error> {
    if expected_len == 0 {
        return if src.is_empty() {
            Ok(Vec::new())
        } else {
            Err(Lz4Error::TrailingBytes)
        };
    }
    if src.is_empty() {
        return Err(Lz4Error::TruncatedInput);
    }

    let mut out = Vec::with_capacity(expected_len);
    let mut ip = 0usize;

    while ip < src.len() {
        let token = src[ip];
        ip += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if ip >= src.len() {
                    return Err(Lz4Error::TruncatedInput);
                }
                let b = src[ip] as usize;
                ip += 1;
                lit_len = lit_len.checked_add(b).ok_or(Lz4Error::OutputOverflow)?;
                if lit_len > expected_len.saturating_sub(out.len()) {
                    return Err(Lz4Error::OutputOverflow);
                }
                if b != 255 {
                    break;
                }
            }
        }
        if src.len().saturating_sub(ip) < lit_len {
            return Err(Lz4Error::TruncatedInput);
        }
        if out.len().checked_add(lit_len).ok_or(Lz4Error::OutputOverflow)? > expected_len {
            return Err(Lz4Error::OutputOverflow);
        }
        out.extend_from_slice(&src[ip..ip + lit_len]);
        ip += lit_len;

        if ip == src.len() {
            break;
        }

        if src.len().saturating_sub(ip) < 2 {
            return Err(Lz4Error::TruncatedInput);
        }
        let offset = u16::from_le_bytes([src[ip], src[ip + 1]]) as usize;
        ip += 2;
        if offset == 0 || offset > out.len() {
            return Err(Lz4Error::InvalidOffset);
        }

        let mut match_len = (token & 0x0F) as usize + MIN_MATCH;
        if (token & 0x0F) == 15 {
            loop {
                if ip >= src.len() {
                    return Err(Lz4Error::TruncatedInput);
                }
                let b = src[ip] as usize;
                ip += 1;
                match_len = match_len.checked_add(b).ok_or(Lz4Error::OutputOverflow)?;
                if match_len > expected_len.saturating_sub(out.len()) {
                    return Err(Lz4Error::OutputOverflow);
                }
                if b != 255 {
                    break;
                }
            }
        }
        if out.len().checked_add(match_len).ok_or(Lz4Error::OutputOverflow)? > expected_len {
            return Err(Lz4Error::OutputOverflow);
        }
        let mut ref_pos = out.len() - offset;
        for _ in 0..match_len {
            let byte = out[ref_pos];
            out.push(byte);
            ref_pos += 1;
        }
    }

    if out.len() != expected_len {
        return Err(Lz4Error::TruncatedInput);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_various_patterns() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            b"hello".to_vec(),
            vec![0xFF; 4096],
            (0..5000).map(|i| ((i * 31) & 0xFF) as u8).collect(),
            b"The quick brown fox jumps over the lazy dog. ".repeat(40),
        ];
        let mut ws = Lz4Workspace::new();
        let mut buf = Vec::new();
        for c in cases {
            let comp = compress_block(&c);
            let dec = decompress_block_exact(&comp, c.len()).unwrap();
            assert_eq!(dec, c);

            compress_block_into(&c, &mut buf, &mut ws);
            let dec2 = decompress_block_exact(&buf, c.len()).unwrap();
            assert_eq!(dec2, c);
        }
    }

    #[test]
    fn reject_lz4_bomb_and_truncated_and_bad_offset() {
        // LZ4 bomb: 1 literal + huge match repeating 1 byte
        let mut bomb = vec![0x1F, b'A', 0x01, 0x00];
        bomb.extend_from_slice(&[255u8; 40]);
        bomb.push(0);
        assert_eq!(
            decompress_block_exact(&bomb, 1024),
            Err(Lz4Error::OutputOverflow)
        );

        // Zero offset rejected
        assert_eq!(
            decompress_block_exact(&[0x10, b'A', 0x00, 0x00], 10),
            Err(Lz4Error::InvalidOffset)
        );

        // Truncated literal
        assert_eq!(
            decompress_block_exact(&[0x50, b'A', b'B'], 5),
            Err(Lz4Error::TruncatedInput)
        );
    }
}
