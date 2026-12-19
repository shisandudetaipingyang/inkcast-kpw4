#ifndef INKCAST_PROTO_H
#define INKCAST_PROTO_H

/* InkCast v1 protocol constants and unaligned-safe C11 helpers. */
#include <stddef.h>
#include <stdint.h>
#include <limits.h>

#ifdef __cplusplus
extern "C" {
#endif

#define INKCAST_PROTOCOL_VERSION ((uint8_t)1u)
#define INKCAST_HEADER_SIZE ((size_t)16u)
#define INKCAST_SESSION_MAC_SIZE ((size_t)16u)
#define INKCAST_SHA256_SIZE ((size_t)32u)
#define INKCAST_MAX_PAYLOAD ((uint32_t)2097152u)
#define INKCAST_SEQ_REKEY ((uint32_t)0xFFFF0000u)
#define INKCAST_MAGIC ((uint32_t)0x314B4E49u)
#define INKCAST_DISCOVERY_PORT ((uint16_t)8767u)
#define INKCAST_GRID_W ((uint16_t)1072u)
#define INKCAST_GRID_H ((uint16_t)1448u)
#define INKCAST_TILE_SIZE ((uint16_t)32u)
#define INKCAST_GRID_TILES_X ((uint16_t)34u)
#define INKCAST_GRID_TILES_Y ((uint16_t)46u)
#define INKCAST_GRID_TILE_COUNT ((uint16_t)1564u)
#define INKCAST_IDIV 0

#define INKCAST_OFF_MAGIC 0u
#define INKCAST_OFF_VERSION 4u
#define INKCAST_OFF_MSG_TYPE 5u
#define INKCAST_OFF_FLAGS 6u
#define INKCAST_OFF_SEQ 8u
#define INKCAST_OFF_PAYLOAD_LEN 12u
#define INKCAST_FLAG_KEYFRAME ((uint16_t)0x0001u)
#define INKCAST_FLAG_SCROLL_NAV ((uint16_t)0x0004u)
#define INKCAST_FLAG_RESERVED_MASK ((uint16_t)0xFFFAu)
#define INKCAST_CAP_COMPACT_CODEC ((uint32_t)0x00000008u)
#define INKCAST_CAP_SCROLL_NAV ((uint32_t)0x00000010u)

#define INKCAST_HELLO_SIZE 24u
#define INKCAST_CHALLENGE_SIZE 24u
#define INKCAST_AUTH_SIZE 32u
#define INKCAST_WELCOME_SIZE 36u
#define INKCAST_FRAME_DELTA_META_SIZE 24u
#define INKCAST_FRAME_ACK_SIZE 16u
#define INKCAST_KEYFRAME_REQ_SIZE 4u
#define INKCAST_TOUCH_EVENT_SIZE 12u
#define INKCAST_KEY_CMD_SIZE 4u
#define INKCAST_PING_SIZE 8u
#define INKCAST_PONG_SIZE 8u
#define INKCAST_DISCOVERY_REQUEST_SIZE 32u
#define INKCAST_DISCOVERY_RESPONSE_SIZE 64u

#define INKCAST_DISCOVERY_MAGIC_REQ ((uint32_t)0x444B4E49u) /* bytes INKD */
#define INKCAST_DISCOVERY_MAGIC_RESP ((uint32_t)0x524B4E49u) /* bytes INKR */

typedef enum ink_msg_type {
    INK_MSG_HELLO = 0x01,
    INK_MSG_CHALLENGE = 0x02,
    INK_MSG_AUTH = 0x03,
    INK_MSG_WELCOME = 0x04,
    INK_MSG_FRAME_DELTA = 0x10,
    INK_MSG_FRAME_ACK = 0x11,
    INK_MSG_KEYFRAME_REQ = 0x12,
    INK_MSG_TOUCH_EVENT = 0x20,
    INK_MSG_KEY_CMD = 0x21,
    INK_MSG_PING = 0x30,
    INK_MSG_PONG = 0x31
} ink_msg_type;

typedef enum ink_wfm { INK_WFM_DU = 1, INK_WFM_GC16 = 2, INK_WFM_A2 = 4, INK_WFM_GL16 = 5, INK_WFM_GLR16 = 6, INK_WFM_DU4 = 7 } ink_wfm;
typedef enum ink_pixel_fmt { INK_PIXEL_Y1 = 1, INK_PIXEL_Y4 = 2, INK_PIXEL_Y8 = 3 } ink_pixel_fmt;
typedef enum ink_codec { INK_CODEC_RAW = 0, INK_CODEC_LZ4_BLOCK = 1, INK_CODEC_LZ4_COMPACT = 2 } ink_codec;
typedef enum ink_ack_status { INK_ACK_OK = 0, INK_ACK_BUSY_DROPPED = 1, INK_ACK_DECODE_ERR = 2, INK_ACK_EPDC_ERR = 3, INK_ACK_NEED_KEYFRAME = 4 } ink_ack_status;
typedef enum ink_welcome_status { INK_WELCOME_OK = 0, INK_WELCOME_BAD_AUTH = 1, INK_WELCOME_VER_MISMATCH = 2, INK_WELCOME_RATE_LIMITED = 3 } ink_welcome_status;
typedef enum ink_touch_action { INK_TOUCH_DOWN = 0, INK_TOUCH_MOVE = 1, INK_TOUCH_UP = 2, INK_TOUCH_CANCEL = 3 } ink_touch_action;
typedef enum ink_key_cmd { INK_KEY_BACK = 1, INK_KEY_HOME = 2, INK_KEY_VOL_UP = 3, INK_KEY_VOL_DOWN = 4, INK_KEY_FORCE_GC16 = 5, INK_KEY_SET_MODE = 6, INK_KEY_SET_TONE = 7, INK_KEY_ANTI_FLICKER = 8, INK_KEY_ULTRA_Y1 = 9, INK_KEY_SCROLL_UP = 10, INK_KEY_SCROLL_DOWN = 11 } ink_key_cmd;
typedef enum ink_keyframe_reason { INK_KEYFRAME_INIT = 1, INK_KEYFRAME_RECONNECT = 2, INK_KEYFRAME_DECODE_ERR = 3, INK_KEYFRAME_MANUAL_GC16 = 4 } ink_keyframe_reason;

static inline uint16_t ink_rd_u16(const uint8_t *p) { return (uint16_t)p[0] | (uint16_t)((uint16_t)p[1] << 8); }
static inline uint32_t ink_rd_u32(const uint8_t *p) { return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24); }
static inline uint64_t ink_rd_u64(const uint8_t *p) { return (uint64_t)p[0] | ((uint64_t)p[1] << 8) | ((uint64_t)p[2] << 16) | ((uint64_t)p[3] << 24) | ((uint64_t)p[4] << 32) | ((uint64_t)p[5] << 40) | ((uint64_t)p[6] << 48) | ((uint64_t)p[7] << 56); }
static inline void ink_wr_u16(uint8_t *p, uint16_t v) { p[0] = (uint8_t)v; p[1] = (uint8_t)(v >> 8); }
static inline void ink_wr_u32(uint8_t *p, uint32_t v) { p[0] = (uint8_t)v; p[1] = (uint8_t)(v >> 8); p[2] = (uint8_t)(v >> 16); p[3] = (uint8_t)(v >> 24); }
static inline void ink_wr_u64(uint8_t *p, uint64_t v) { p[0] = (uint8_t)v; p[1] = (uint8_t)(v >> 8); p[2] = (uint8_t)(v >> 16); p[3] = (uint8_t)(v >> 24); p[4] = (uint8_t)(v >> 32); p[5] = (uint8_t)(v >> 40); p[6] = (uint8_t)(v >> 48); p[7] = (uint8_t)(v >> 56); }

static inline int ink_seq_is_strictly_newer(uint32_t seq, uint32_t previous) { return seq > previous; }
static inline int ink_seq_requires_rehandshake(uint32_t seq) { return seq >= INKCAST_SEQ_REKEY; }
static inline size_t ink_wire_size(uint32_t payload_len, int authenticated) { return INKCAST_HEADER_SIZE + (size_t)payload_len + (authenticated ? INKCAST_SESSION_MAC_SIZE : (size_t)0u); }

static inline int ink_validate_header(const uint8_t *buf, size_t len, uint32_t previous_seq, int check_sequence, uint8_t *msg_type_out, uint16_t *flags_out, uint32_t *seq_out, uint32_t *payload_len_out) {
    uint16_t flags;
    uint32_t seq;
    uint32_t payload_len;
    if (buf == NULL || len < INKCAST_HEADER_SIZE) return 0;
    if (ink_rd_u32(buf + INKCAST_OFF_MAGIC) != INKCAST_MAGIC) return 0;
    if (buf[INKCAST_OFF_VERSION] != INKCAST_PROTOCOL_VERSION) return 0;
    flags = ink_rd_u16(buf + INKCAST_OFF_FLAGS);
    if ((flags & INKCAST_FLAG_RESERVED_MASK) != 0u) return 0;
    seq = ink_rd_u32(buf + INKCAST_OFF_SEQ);
    if (check_sequence && !ink_seq_is_strictly_newer(seq, previous_seq)) return 0;
    payload_len = ink_rd_u32(buf + INKCAST_OFF_PAYLOAD_LEN);
    if (payload_len > INKCAST_MAX_PAYLOAD) return 0;
    if (msg_type_out != NULL) *msg_type_out = buf[INKCAST_OFF_MSG_TYPE];
    if (flags_out != NULL) *flags_out = flags;
    if (seq_out != NULL) *seq_out = seq;
    if (payload_len_out != NULL) *payload_len_out = payload_len;
    return 1;
}

static inline int ink_validate_message_type_flags(uint8_t msg_type, uint16_t flags) {
    if (msg_type != INK_MSG_HELLO && msg_type != INK_MSG_CHALLENGE &&
        msg_type != INK_MSG_AUTH && msg_type != INK_MSG_WELCOME &&
        msg_type != INK_MSG_FRAME_DELTA && msg_type != INK_MSG_FRAME_ACK &&
        msg_type != INK_MSG_KEYFRAME_REQ && msg_type != INK_MSG_TOUCH_EVENT &&
        msg_type != INK_MSG_KEY_CMD && msg_type != INK_MSG_PING &&
        msg_type != INK_MSG_PONG) return 0;
    if ((flags & INKCAST_FLAG_SCROLL_NAV) != 0u && msg_type != INK_MSG_FRAME_DELTA) return 0;
    return 1;
}

static inline size_t ink_tile_pixel_bytes(uint8_t pixel_fmt) {
    if (pixel_fmt == INK_PIXEL_Y1) return 128u;
    if (pixel_fmt == INK_PIXEL_Y4) return 512u;
    if (pixel_fmt == INK_PIXEL_Y8) return 1024u;
    return 0u;
}
static inline size_t ink_tile_record_size(uint8_t pixel_fmt) {
    size_t n = ink_tile_pixel_bytes(pixel_fmt);
    return n == 0u ? 0u : n + 2u;
}

static inline int ink_validate_frame_delta_meta(const uint8_t *p, size_t len, uint32_t *frame_id_out, uint8_t *pixel_fmt_out, uint8_t *codec_out, uint16_t *tile_count_out, uint32_t *uncompressed_len_out) {
    uint8_t pixel_fmt, codec;
    uint16_t bx, by, bw, bh;
    uint16_t tile_count;
    uint16_t reserved;
    uint32_t uncompressed_len;
    size_t rec_size;
    if (p == NULL || len < INKCAST_FRAME_DELTA_META_SIZE) return 0;
    pixel_fmt = p[5]; codec = p[6];
    if (p[7] != 1u || (codec != INK_CODEC_RAW && codec != INK_CODEC_LZ4_BLOCK && codec != INK_CODEC_LZ4_COMPACT)) return 0;
    if (p[4] != INK_WFM_DU && p[4] != INK_WFM_GC16 && p[4] != INK_WFM_A2 && p[4] != INK_WFM_GL16 && p[4] != INK_WFM_GLR16 && p[4] != INK_WFM_DU4) return 0;
    bx = ink_rd_u16(p + 8u); by = ink_rd_u16(p + 10u);
    bw = ink_rd_u16(p + 12u); bh = ink_rd_u16(p + 14u);
    if ((uint32_t)bx + (uint32_t)bw > (uint32_t)INKCAST_GRID_W || (uint32_t)by + (uint32_t)bh > (uint32_t)INKCAST_GRID_H) return 0;
    tile_count = ink_rd_u16(p + 16u); reserved = ink_rd_u16(p + 18u); uncompressed_len = ink_rd_u32(p + 20u);
    if (tile_count > INKCAST_GRID_TILE_COUNT || reserved != 0u) return 0;
    rec_size = ink_tile_record_size(pixel_fmt);
    if (rec_size == 0u) return 0;
    if (codec == INK_CODEC_LZ4_COMPACT) {
        uint32_t min_len = (uint32_t)tile_count * 3u;
        uint32_t max_len = (uint32_t)tile_count * (uint32_t)(ink_tile_pixel_bytes(pixel_fmt) + 3u);
        if (uncompressed_len < min_len || uncompressed_len > max_len || uncompressed_len > INKCAST_MAX_PAYLOAD) return 0;
    } else {
        if (uncompressed_len != (uint32_t)tile_count * (uint32_t)rec_size || uncompressed_len > INKCAST_MAX_PAYLOAD) return 0;
    }
    if (frame_id_out != NULL) *frame_id_out = ink_rd_u32(p);
    if (pixel_fmt_out != NULL) *pixel_fmt_out = pixel_fmt;
    if (codec_out != NULL) *codec_out = codec;
    if (tile_count_out != NULL) *tile_count_out = tile_count;
    if (uncompressed_len_out != NULL) *uncompressed_len_out = uncompressed_len;
    return 1;
}

static inline int ink_validate_raw_grid_records(const uint8_t *records, size_t len, uint8_t pixel_fmt, uint16_t tile_count, uint32_t uncompressed_len) {
    uint64_t seen[25] = { 0u };
    size_t rec_size = ink_tile_record_size(pixel_fmt);
    size_t off = 0u;
    uint16_t i;
    if (records == NULL || rec_size == 0u || tile_count > INKCAST_GRID_TILE_COUNT) return 0;
    if ((uint32_t)tile_count * (uint32_t)rec_size != uncompressed_len || len != (size_t)uncompressed_len) return 0;
    for (i = 0u; i < tile_count; ++i) {
        uint16_t tile_idx;
        uint64_t bit;
        if (off > len || rec_size > len - off) return 0;
        tile_idx = ink_rd_u16(records + off);
        if (tile_idx >= INKCAST_GRID_TILE_COUNT) return 0;
        bit = UINT64_C(1) << (tile_idx & 63u);
        if ((seen[tile_idx >> 6] & bit) != 0u) return 0;
        seen[tile_idx >> 6] |= bit;
        off += rec_size;
    }
    return off == len;
}

static inline int ink_validate_fixed_payload(uint8_t msg_type, const uint8_t *p, size_t len) {
    size_t expected = 0u;
    if (p == NULL) return 0;
    if (msg_type == INK_MSG_HELLO) expected = INKCAST_HELLO_SIZE;
    else if (msg_type == INK_MSG_CHALLENGE) { expected = INKCAST_CHALLENGE_SIZE; if (len >= 24u && ink_rd_u16(p + 22u) != 0u) return 0; }
    else if (msg_type == INK_MSG_AUTH) expected = INKCAST_AUTH_SIZE;
    else if (msg_type == INK_MSG_WELCOME) { expected = INKCAST_WELCOME_SIZE; if (len >= 2u && p[1] != 0u) return 0; }
    else if (msg_type == INK_MSG_FRAME_ACK) expected = INKCAST_FRAME_ACK_SIZE;
    else if (msg_type == INK_MSG_KEYFRAME_REQ) { expected = INKCAST_KEYFRAME_REQ_SIZE; if (len >= 4u && (p[1] != 0u || p[2] != 0u || p[3] != 0u)) return 0; }
    else if (msg_type == INK_MSG_TOUCH_EVENT) expected = INKCAST_TOUCH_EVENT_SIZE;
    else if (msg_type == INK_MSG_KEY_CMD) { expected = INKCAST_KEY_CMD_SIZE; if (len >= 4u && ink_rd_u16(p + 2u) != 0u) return 0; }
    else if (msg_type == INK_MSG_PING || msg_type == INK_MSG_PONG) expected = INKCAST_PING_SIZE;
    else if (msg_type == INK_MSG_FRAME_DELTA) return len >= INKCAST_FRAME_DELTA_META_SIZE && len <= INKCAST_MAX_PAYLOAD;
    else return 0;
    return len == expected;
}

static inline int ink_validate_discovery_request(const uint8_t *p, size_t len, uint64_t now_unix_s) {
    uint64_t ts;
    uint64_t diff;
    if (p == NULL || len != INKCAST_DISCOVERY_REQUEST_SIZE || ink_rd_u32(p) != INKCAST_DISCOVERY_MAGIC_REQ || p[4] != 1u || p[5] != 0u || p[6] != 0u || p[7] != 0u) return 0;
    ts = ink_rd_u64(p + 24u);
    diff = ts > now_unix_s ? ts - now_unix_s : now_unix_s - ts;
    return diff <= UINT64_C(10);
}
static inline int ink_validate_discovery_response_prefix(const uint8_t *p, size_t len) {
    if (p == NULL || len < INKCAST_DISCOVERY_RESPONSE_SIZE) return 0;
    return ink_rd_u32(p) == INKCAST_DISCOVERY_MAGIC_RESP && p[4] == 1u && p[5] == 0u;
}

#ifdef __cplusplus
} /* extern "C" */
#endif
#endif /* INKCAST_PROTO_H */
