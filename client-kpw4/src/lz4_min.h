#ifndef INKCAST_LZ4_MIN_H
#define INKCAST_LZ4_MIN_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Strictly bounded LZ4 raw block decompressor (IDIV=0).
 * Returns 0 on exact expected_len match, negative error code on bomb/truncation/bad offset. */
int ink_lz4_decompress_exact(const uint8_t *src, size_t src_len,
                             uint8_t *dst, size_t expected_len);

#ifdef __cplusplus
}
#endif
#endif /* INKCAST_LZ4_MIN_H */
