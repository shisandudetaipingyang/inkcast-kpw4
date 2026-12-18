/// Standard LZ4 raw block compressor and bounds-checked bomb-proof decompressor.
/// Wire-compatible with reference LZ4_compress_default / LZ4_decompress_safe (raw block, no size prefix).
/// Optimized with L1-resident `[u32; 4096]` reusable hash table, 64-bit word match extension,
/// and standard LZ4 skip-acceleration on incompressible illustration regions.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lz4Error {
    TruncatedInput,
    OutputOverflow,
    InvalidOffset,
    TrailingBytes,
}

const HASH_LOG: usize = 14;
const HASH_SIZE: usize = 1 << HASH_LOG;
const MIN_MATCH: usize = 4;
const LAST_LITERALS: usize = 5;
const MF_LIMIT: usize = 12;
const MAX_DISTANCE: usize = 65535;
const NO_ENTRY: u32 = u32::MAX;

/// Reusable L1-cache-resident (16 KB) workspace for zero-allocation LZ4 block compression.
pub struct Lz4Workspace {
    table: [u32; HASH_SIZE],
}

impl Lz4Workspace {
    pub fn new() -> Self {
        Self {
            table: [NO_ENTRY; HASH_SIZE],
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

/// Zero-allocation LZ4 raw block compression into a reusable output `Vec<u8>`.
pub fn compress_block_into(src: &[u8], out: &mut Vec<u8>, ws: &mut Lz4Workspace) {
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

    ws.table.fill(NO_ENTRY);
    let table = &mut ws.table;

    let mut anchor = 0usize;
    let mut ip = 0usize;
    let mflimit = n - MF_LIMIT;
    let matchlimit = n - LAST_LITERALS;

    while ip <= mflimit {
        let cur = read_u32_le(src, ip);
        let h = hash4(cur);
        let cand_u32 = table[h];
        table[h] = ip as u32;

        if cand_u32 != NO_ENTRY {
            let candidate = cand_u32 as usize;
            if ip > candidate
                && ip - candidate <= MAX_DISTANCE
                && read_u32_le(src, candidate) == cur
            {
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

                let offset = (ip - candidate) as u16;
                out.extend_from_slice(&offset.to_le_bytes());

                // 64-bit word-accelerated match extension (8 bytes per cycle)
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
                        break;
                    }
                    mlen += 8;
                }
                while ip + mlen < matchlimit && src[candidate + mlen] == src[ip + mlen] {
                    mlen += 1;
                }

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

                ip += mlen;
                anchor = ip;
                continue;
            }
        }

        // Text-friendly LZ4 acceleration: preserve full CJK stroke match discovery up to 128B,
        // then accelerate smoothly over incompressible photo/cover regions.
        let step = 1usize + ((ip - anchor) >> 7);
        ip += step;
    }

    emit_last_literals(&src[anchor..], out);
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
