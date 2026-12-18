#include "lz4_min.h"
#include <string.h>

int ink_lz4_decompress_exact(const uint8_t *src, size_t src_len,
                             uint8_t *dst, size_t expected_len) {
    if (expected_len == 0u) {
        return src_len == 0u ? 0 : -1;
    }
    if (src == NULL || dst == NULL || src_len == 0u) {
        return -2;
    }

    size_t ip = 0u;
    size_t op = 0u;

    while (ip < src_len) {
        uint8_t token = src[ip++];
        size_t lit_len = (size_t)(token >> 4);
        if (lit_len == 15u) {
            for (;;) {
                if (ip >= src_len) return -3;
                uint8_t b = src[ip++];
                if (b > expected_len - op || lit_len > (expected_len - op) - b) {
                    return -4; /* overflow / LZ4 bomb */
                }
                lit_len += (size_t)b;
                if (b != 255u) break;
            }
        }
        if (lit_len > src_len - ip) return -5;
        if (lit_len > expected_len - op) return -6;
        if (lit_len > 0u) {
            memcpy(dst + op, src + ip, lit_len);
            ip += lit_len;
            op += lit_len;
        }

        if (ip == src_len) {
            break;
        }

        if (src_len - ip < 2u) return -7;
        size_t offset = (size_t)src[ip] | ((size_t)src[ip + 1u] << 8);
        ip += 2u;
        if (offset == 0u || offset > op) return -8;

        size_t match_len = (size_t)(token & 0x0Fu) + 4u;
        if ((token & 0x0Fu) == 15u) {
            for (;;) {
                if (ip >= src_len) return -9;
                uint8_t b = src[ip++];
                if (b > expected_len - op || match_len > (expected_len - op) - b) {
                    return -10; /* overflow / LZ4 bomb */
                }
                match_len += (size_t)b;
                if (b != 255u) break;
            }
        }
        if (match_len > expected_len - op) return -11;

        size_t ref = op - offset;
        if (offset == 1u) {
            /* Fast pure-white / solid run path (~90% of reading-page bytes -> NEON memset speed!) */
            memset(dst + op, dst[ref], match_len);
            op += match_len;
        } else if (offset >= match_len) {
            /* Non-overlapping row/tile copy -> fast ARM memcpy */
            memcpy(dst + op, dst + ref, match_len);
            op += match_len;
        } else {
            /* Overlapping periodic pattern: chunk-copy when offset >= 4, then byte tail */
            size_t rem = match_len;
            if (offset >= 8u) {
                while (rem >= 8u) {
                    memcpy(dst + op, dst + ref, 8u);
                    op += 8u;
                    ref += 8u;
                    rem -= 8u;
                }
            } else if (offset >= 4u) {
                while (rem >= 4u) {
                    memcpy(dst + op, dst + ref, 4u);
                    op += 4u;
                    ref += 4u;
                    rem -= 4u;
                }
            }
            while (rem-- > 0u) {
                dst[op++] = dst[ref++];
            }
        }
    }

    return (op == expected_len) ? 0 : -12;
}
