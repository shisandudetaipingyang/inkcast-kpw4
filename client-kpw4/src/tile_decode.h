#ifndef INKCAST_TILE_DECODE_H
#define INKCAST_TILE_DECODE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Bitset of 1564 tiles (25 * 64 = 1600 bits) for pending dirty-tile tracking */
typedef struct {
    uint64_t bits[25];
    uint16_t count;
} ink_tile_mask_t;

void ink_tile_tables_init(void);
void ink_tile_mask_clear(ink_tile_mask_t *m);
void ink_tile_mask_set(ink_tile_mask_t *m, uint16_t tile_idx);
void ink_tile_mask_merge(ink_tile_mask_t *dst, const ink_tile_mask_t *src);
int  ink_tile_mask_bbox(const ink_tile_mask_t *m,
                        uint16_t *x0, uint16_t *y0, uint16_t *w, uint16_t *h);

/* Decode MSG_FRAME_DELTA payload (24B meta + raw/LZ4 body) directly into shadow_y8
 * (1072*1448 bytes) using caller-provided scratch buffer (>= 1,604,664 B, zero malloc).
 * Populates out_dirty with all updated tile indices. Returns 0 on success, <0 on error. */
int ink_decode_frame_delta(const uint8_t *payload, size_t payload_len,
                           uint8_t *shadow_y8,
                           uint8_t *scratch_raw, size_t scratch_cap,
                           ink_tile_mask_t *out_dirty,
                           uint32_t *out_frame_id,
                           uint8_t *out_wfm);

/* ARMv7 NEON accelerated row unpackers (called internally on ARMv7, C fallback on x86) */
#if defined(__ARM_NEON) || defined(__ARM_NEON__)
void ink_unpack_y4_row32_neon(const uint8_t src16[16], uint8_t dst32[32]);
void ink_unpack_y1_row32_neon(const uint8_t src4[4], uint8_t dst32[32]);
#endif

#ifdef __cplusplus
}
#endif
#endif /* INKCAST_TILE_DECODE_H */
