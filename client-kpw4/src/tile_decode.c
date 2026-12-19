#include "tile_decode.h"
#include "lz4_min.h"
#include "../../proto/inkcast_proto.h"
#include <string.h>

/* Precomputed tile_idx -> (x0, y0) lookup tables built purely by addition (IDIV_COUNT=0). */
static uint16_t g_tile_x0[INKCAST_GRID_TILE_COUNT];
static uint16_t g_tile_y0[INKCAST_GRID_TILE_COUNT];
static int g_tables_ready = 0;

void ink_tile_tables_init(void) {
    if (g_tables_ready) return;
    uint16_t idx = 0u;
    uint16_t y = 0u;
    for (uint16_t ty = 0u; ty < INKCAST_GRID_TILES_Y; ++ty, y = (uint16_t)(y + INKCAST_TILE_SIZE)) {
        uint16_t x = 0u;
        for (uint16_t tx = 0u; tx < INKCAST_GRID_TILES_X; ++tx, x = (uint16_t)(x + INKCAST_TILE_SIZE)) {
            g_tile_x0[idx] = x;
            g_tile_y0[idx] = y;
            idx++;
        }
    }
    g_tables_ready = 1;
}

void ink_tile_mask_clear(ink_tile_mask_t *m) {
    memset(m->bits, 0, sizeof(m->bits));
    m->count = 0u;
}

void ink_tile_mask_set(ink_tile_mask_t *m, uint16_t tile_idx) {
    if (tile_idx >= INKCAST_GRID_TILE_COUNT) return;
    uint64_t bit = UINT64_C(1) << (tile_idx & 63u);
    if ((m->bits[tile_idx >> 6] & bit) == 0u) {
        m->bits[tile_idx >> 6] |= bit;
        m->count++;
    }
}

void ink_tile_mask_merge(ink_tile_mask_t *dst, const ink_tile_mask_t *src) {
    uint16_t cnt = 0u;
    for (size_t i = 0u; i < 25u; ++i) {
        dst->bits[i] |= src->bits[i];
        cnt = (uint16_t)(cnt + (uint16_t)__builtin_popcountll(dst->bits[i]));
    }
    dst->count = cnt;
}

int ink_tile_mask_bbox(const ink_tile_mask_t *m,
                       uint16_t *x0, uint16_t *y0, uint16_t *w, uint16_t *h) {
    ink_tile_tables_init();
    if (m->count == 0u) {
        *x0 = 0; *y0 = 0; *w = 0; *h = 0;
        return 0;
    }
    uint16_t min_x = INKCAST_GRID_W;
    uint16_t min_y = INKCAST_GRID_H;
    uint16_t max_x = 0u;
    uint16_t max_y = 0u;

    for (size_t word = 0u; word < 25u; ++word) {
        uint64_t bits = m->bits[word];
        while (bits != 0u) {
            unsigned bit_pos = (unsigned)__builtin_ctzll(bits);
            uint16_t idx = (uint16_t)((word << 6) | bit_pos);
            bits &= bits - 1u;
            if (idx >= INKCAST_GRID_TILE_COUNT) break;
            uint16_t tx0 = g_tile_x0[idx];
            uint16_t ty0 = g_tile_y0[idx];
            uint16_t tx1 = (uint16_t)(tx0 + INKCAST_TILE_SIZE);
            uint16_t ty1 = (uint16_t)(ty0 + INKCAST_TILE_SIZE);
            if (tx1 > INKCAST_GRID_W) tx1 = INKCAST_GRID_W;
            if (ty1 > INKCAST_GRID_H) ty1 = INKCAST_GRID_H;
            if (tx0 < min_x) min_x = tx0;
            if (ty0 < min_y) min_y = ty0;
            if (tx1 > max_x) max_x = tx1;
            if (ty1 > max_y) max_y = ty1;
        }
    }
    if (max_x <= min_x || max_y <= min_y) {
        *x0 = 0; *y0 = 0; *w = 0; *h = 0;
        return 0;
    }
    *x0 = min_x;
    *y0 = min_y;
    *w = (uint16_t)(max_x - min_x);
    *h = (uint16_t)(max_y - min_y);
    return 1;
}

static inline void unpack_y4_row32(const uint8_t src16[16], uint8_t dst32[32]) {
#if defined(__ARM_NEON) || defined(__ARM_NEON__)
    ink_unpack_y4_row32_neon(src16, dst32);
#else
    for (size_t p = 0u; p < 16u; ++p) {
        uint8_t b = src16[p];
        uint8_t hi = (uint8_t)(b >> 4);
        uint8_t lo = (uint8_t)(b & 0x0Fu);
        dst32[p * 2u]      = (uint8_t)((hi << 4) | hi);
        dst32[p * 2u + 1u] = (uint8_t)((lo << 4) | lo);
    }
#endif
}

static inline void unpack_y1_row32(const uint8_t src4[4], uint8_t dst32[32]) {
#if defined(__ARM_NEON) || defined(__ARM_NEON__)
    ink_unpack_y1_row32_neon(src4, dst32);
#else
    for (size_t bx = 0u; bx < 4u; ++bx) {
        uint8_t b = src4[bx];
        for (size_t bit = 0u; bit < 8u; ++bit) {
            dst32[bx * 8u + bit] = (b & (uint8_t)(0x80u >> bit)) ? 0xFFu : 0x00u;
        }
    }
#endif
}

static void apply_tile_pixels(uint8_t *shadow_y8, uint16_t tidx, uint8_t pixel_fmt,
                              const uint8_t *pix) {
    uint16_t x0 = g_tile_x0[tidx];
    uint16_t y0 = g_tile_y0[tidx];
    size_t valid_w = (size_t)(INKCAST_GRID_W - x0);
    if (valid_w > 32u) valid_w = 32u;
    size_t valid_h = (size_t)(INKCAST_GRID_H - y0);
    if (valid_h > 32u) valid_h = 32u;
    uint8_t row_tmp[32];

    if (pixel_fmt == INK_PIXEL_Y4) {
        for (size_t dy = 0u; dy < valid_h; ++dy) {
            uint8_t *dst = shadow_y8 + (size_t)(y0 + dy) * INKCAST_GRID_W + x0;
            if (valid_w == 32u) {
                unpack_y4_row32(pix + dy * 16u, dst);
            } else {
                unpack_y4_row32(pix + dy * 16u, row_tmp);
                memcpy(dst, row_tmp, valid_w);
            }
        }
    } else if (pixel_fmt == INK_PIXEL_Y1) {
        for (size_t dy = 0u; dy < valid_h; ++dy) {
            uint8_t *dst = shadow_y8 + (size_t)(y0 + dy) * INKCAST_GRID_W + x0;
            if (valid_w == 32u) {
                unpack_y1_row32(pix + dy * 4u, dst);
            } else {
                unpack_y1_row32(pix + dy * 4u, row_tmp);
                memcpy(dst, row_tmp, valid_w);
            }
        }
    } else if (pixel_fmt == INK_PIXEL_Y8) {
        for (size_t dy = 0u; dy < valid_h; ++dy) {
            uint8_t *dst = shadow_y8 + (size_t)(y0 + dy) * INKCAST_GRID_W + x0;
            memcpy(dst, pix + dy * 32u, valid_w);
        }
    }
}

static void apply_tile_solid(uint8_t *shadow_y8, uint16_t tidx, uint8_t fill) {
    uint16_t x0 = g_tile_x0[tidx];
    uint16_t y0 = g_tile_y0[tidx];
    size_t valid_w = (size_t)(INKCAST_GRID_W - x0);
    if (valid_w > 32u) valid_w = 32u;
    size_t valid_h = (size_t)(INKCAST_GRID_H - y0);
    if (valid_h > 32u) valid_h = 32u;
    for (size_t dy = 0u; dy < valid_h; ++dy) {
        memset(shadow_y8 + (size_t)(y0 + dy) * INKCAST_GRID_W + x0, fill, valid_w);
    }
}

int ink_decode_frame_delta(const uint8_t *payload, size_t payload_len,
                           uint8_t *shadow_y8,
                           uint8_t *scratch_raw, size_t scratch_cap,
                           ink_tile_mask_t *out_dirty,
                           uint32_t *out_frame_id,
                           uint8_t *out_wfm) {
    ink_tile_tables_init();
    if (!payload || !shadow_y8 || !scratch_raw || !out_dirty) return -1;

    uint32_t frame_id = 0u;
    uint8_t pixel_fmt = 0u;
    uint8_t codec = 0u;
    uint16_t tile_count = 0u;
    uint32_t uncompressed_len = 0u;
    if (!ink_validate_frame_delta_meta(payload, payload_len, &frame_id, &pixel_fmt,
                                       &codec, &tile_count, &uncompressed_len)) {
        return -2;
    }
    if ((size_t)uncompressed_len > scratch_cap) return -3;

    const uint8_t *body = payload + INKCAST_FRAME_DELTA_META_SIZE;
    size_t body_len = payload_len - INKCAST_FRAME_DELTA_META_SIZE;

    if (codec == INK_CODEC_LZ4_COMPACT) {
        if (ink_lz4_decompress_exact(body, body_len, scratch_raw, (size_t)uncompressed_len) != 0) {
            return -5;
        }
        size_t hdr_bytes = (size_t)tile_count * 3u;
        size_t pix_bytes = ink_tile_pixel_bytes(pixel_fmt);
        size_t row_bytes = (pixel_fmt == INK_PIXEL_Y1) ? 4u : ((pixel_fmt == INK_PIXEL_Y4) ? 16u : 32u);
        if (hdr_bytes > (size_t)uncompressed_len || pix_bytes == 0u) return -7;

        /* Pass 1: Strict validation (no duplicate/out-of-range tiles, valid modes, exact length) */
        uint64_t seen[25] = { 0u };
        size_t mixed_count = 0u;
        for (uint16_t i = 0u; i < tile_count; ++i) {
            const uint8_t *ent = scratch_raw + (size_t)i * 3u;
            uint16_t tidx = ink_rd_u16(ent);
            uint8_t mode = ent[2];
            if (tidx >= INKCAST_GRID_TILE_COUNT) return -7;
            uint64_t bit = UINT64_C(1) << (tidx & 63u);
            if ((seen[tidx >> 6] & bit) != 0u) return -7;
            seen[tidx >> 6] |= bit;
            if (mode == 0x00u || mode == 0x01u || mode == 0x02u) {
                mixed_count++;
            } else if (mode != 0x80u && mode != 0x81u) {
                return -7;
            }
        }
        if (hdr_bytes + mixed_count * pix_bytes != (size_t)uncompressed_len) return -7;

        /* Pass 2: Apply solid fills & reverse row-XOR filter on mixed tiles */
        const uint8_t *pix_cursor = scratch_raw + hdr_bytes;
        uint8_t dec_tile[1024];
        for (uint16_t i = 0u; i < tile_count; ++i) {
            const uint8_t *ent = scratch_raw + (size_t)i * 3u;
            uint16_t tidx = ink_rd_u16(ent);
            uint8_t mode = ent[2];
            ink_tile_mask_set(out_dirty, tidx);
            if (mode == 0x80u) {
                apply_tile_solid(shadow_y8, tidx, 0xFFu);
            } else if (mode == 0x81u) {
                apply_tile_solid(shadow_y8, tidx, 0x00u);
            } else if (mode == 0x00u) {
                apply_tile_pixels(shadow_y8, tidx, pixel_fmt, pix_cursor);
                pix_cursor += pix_bytes;
            } else {
                size_t stride = (mode == 0x01u) ? row_bytes : (row_bytes << 2);
                memcpy(dec_tile, pix_cursor, pix_bytes);
                pix_cursor += pix_bytes;
                for (size_t k = stride; k < pix_bytes; ++k) {
                    dec_tile[k] ^= dec_tile[k - stride];
                }
                apply_tile_pixels(shadow_y8, tidx, pixel_fmt, dec_tile);
            }
        }
        if (out_frame_id) *out_frame_id = frame_id;
        if (out_wfm) *out_wfm = payload[4];
        return 0;
    }

    const uint8_t *raw = NULL;
    if (codec == INK_CODEC_RAW) {
        if (body_len != (size_t)uncompressed_len) return -4;
        raw = body;
    } else if (codec == INK_CODEC_LZ4_BLOCK) {
        if (ink_lz4_decompress_exact(body, body_len, scratch_raw, (size_t)uncompressed_len) != 0) {
            return -5;
        }
        raw = scratch_raw;
    } else {
        return -6;
    }

    if (!ink_validate_raw_grid_records(raw, (size_t)uncompressed_len, pixel_fmt,
                                       tile_count, uncompressed_len)) {
        return -7;
    }

    size_t rec_size = ink_tile_record_size(pixel_fmt);
    for (uint16_t i = 0u; i < tile_count; ++i) {
        const uint8_t *rec = raw + (size_t)i * rec_size;
        uint16_t tidx = ink_rd_u16(rec);
        ink_tile_mask_set(out_dirty, tidx);
        apply_tile_pixels(shadow_y8, tidx, pixel_fmt, rec + 2u);
    }

    if (out_frame_id) *out_frame_id = frame_id;
    if (out_wfm) *out_wfm = payload[4];
    return 0;
}
