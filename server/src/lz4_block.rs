/// Standard LZ4 raw block compressor and bounds-checked bomb-proof decompressor.
/// Wire-compatible with reference LZ4_compress_default / LZ4_decompress_safe (raw block, no size prefix).

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lz4Error {
    TruncatedInput,
    OutputOverflow,
    InvalidOffset,
    TrailingBytes,
}

const HASH_LOG: usize = 12;
const HASH_SIZE: usize = 1 << HASH_LOG;
const MIN_MATCH: usize = 4;
const LAST_LITERALS: usize = 5;
const MF_LIMIT: usize = 12;
const MAX_DISTANCE: usize = 65535;

#[inline]
fn hash4(seq: u32) -> usize {
    ((seq.wrapping_mul(2654435761)) >> (32 - HASH_LOG)) as usize
}

#[inline]
fn read_u32_le(src: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]])
}

pub fn compress_block(src: &[u8]) -> Vec<u8> {
    let n = src.len();
    if n == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n + (n >> 8) + 16);
    if n < MF_LIMIT {
        emit_last_literals(src, &mut out);
        return out;
    }

    let mut table = [usize::MAX; HASH_SIZE];
    let mut anchor = 0usize;
    let mut ip = 0usize;
    let mflimit = n - MF_LIMIT;
    let matchlimit = n - LAST_LITERALS;

    while ip <= mflimit {
        let h = hash4(read_u32_le(src, ip));
        let candidate = table[h];
        table[h] = ip;

        if candidate != usize::MAX
            && ip > candidate
            && ip - candidate <= MAX_DISTANCE
            && read_u32_le(src, candidate) == read_u32_le(src, ip)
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

            let mut mlen = MIN_MATCH;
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
        } else {
            ip += 1;
        }
    }

    emit_last_literals(&src[anchor..], &mut out);
    out
}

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
        for c in cases {
            let comp = compress_block(&c);
            let dec = decompress_block_exact(&comp, c.len()).unwrap();
            assert_eq!(dec, c);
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
