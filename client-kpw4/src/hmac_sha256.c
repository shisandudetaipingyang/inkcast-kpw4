#include "hmac_sha256.h"
#include <string.h>

static const uint32_t SHA256_K[64] = {
    0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u,
    0x3956c25bu, 0x59f111f1u, 0x923f82a4u, 0xab1c5ed5u,
    0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u,
    0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u,
    0xe49b69c1u, 0xefbe4786u, 0x0fc19dc6u, 0x240ca1ccu,
    0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau,
    0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u,
    0xc6e00bf3u, 0xd5a79147u, 0x06ca6351u, 0x14292967u,
    0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u,
    0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u,
    0xa2bfe8a1u, 0xa81a664bu, 0xc24b8b70u, 0xc76c51a3u,
    0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u,
    0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u,
    0x391c0cb3u, 0x4ed8aa4au, 0x5b9cca4fu, 0x682e6ff3u,
    0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u,
    0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u
};

static inline uint32_t rotr32(uint32_t x, uint32_t n) {
    return (x >> n) | (x << (32u - n));
}

static inline uint32_t rd_be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8)  | (uint32_t)p[3];
}

static inline void wr_be32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v >> 24);
    p[1] = (uint8_t)(v >> 16);
    p[2] = (uint8_t)(v >> 8);
    p[3] = (uint8_t)v;
}

static void sha256_compress(ink_sha256_ctx *ctx, const uint8_t block[64]) {
    uint32_t w[64];
    for (int i = 0; i < 16; ++i) {
        w[i] = rd_be32(block + (size_t)i * 4u);
    }
    for (int i = 16; i < 64; ++i) {
        uint32_t s0 = rotr32(w[i - 15], 7u) ^ rotr32(w[i - 15], 18u) ^ (w[i - 15] >> 3);
        uint32_t s1 = rotr32(w[i - 2], 17u) ^ rotr32(w[i - 2], 19u) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = ctx->h[0], b = ctx->h[1], c = ctx->h[2], d = ctx->h[3];
    uint32_t e = ctx->h[4], f = ctx->h[5], g = ctx->h[6], h = ctx->h[7];
    for (int i = 0; i < 64; ++i) {
        uint32_t s1 = rotr32(e, 6u) ^ rotr32(e, 11u) ^ rotr32(e, 25u);
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t t1 = h + s1 + ch + SHA256_K[i] + w[i];
        uint32_t s0 = rotr32(a, 2u) ^ rotr32(a, 13u) ^ rotr32(a, 22u);
        uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t t2 = s0 + maj;
        h = g; g = f; f = e; e = d + t1;
        d = c; c = b; b = a; a = t1 + t2;
    }
    ctx->h[0] += a; ctx->h[1] += b; ctx->h[2] += c; ctx->h[3] += d;
    ctx->h[4] += e; ctx->h[5] += f; ctx->h[6] += g; ctx->h[7] += h;
    ink_secure_zero(w, sizeof(w));
}

void ink_sha256_init(ink_sha256_ctx *ctx) {
    ctx->h[0] = 0x6a09e667u; ctx->h[1] = 0xbb67ae85u;
    ctx->h[2] = 0x3c6ef372u; ctx->h[3] = 0xa54ff53au;
    ctx->h[4] = 0x510e527fu; ctx->h[5] = 0x9b05688cu;
    ctx->h[6] = 0x1f83d9abu; ctx->h[7] = 0x5be0cd19u;
    ctx->len_bytes = 0;
    ctx->used = 0;
}

void ink_sha256_update(ink_sha256_ctx *ctx, const uint8_t *data, size_t len) {
    ctx->len_bytes += (uint64_t)len;
    size_t pos = 0;
    while (pos < len) {
        size_t take = 64u - ctx->used;
        if (take > len - pos) take = len - pos;
        memcpy(ctx->buf + ctx->used, data + pos, take);
        ctx->used += take;
        pos += take;
        if (ctx->used == 64u) {
            sha256_compress(ctx, ctx->buf);
            ctx->used = 0;
        }
    }
}

void ink_sha256_final(ink_sha256_ctx *ctx, uint8_t out[32]) {
    uint64_t bits = ctx->len_bytes << 3;
    ctx->buf[ctx->used++] = 0x80u;
    if (ctx->used > 56u) {
        memset(ctx->buf + ctx->used, 0, 64u - ctx->used);
        sha256_compress(ctx, ctx->buf);
        ctx->used = 0;
    }
    memset(ctx->buf + ctx->used, 0, 56u - ctx->used);
    wr_be32(ctx->buf + 56u, (uint32_t)(bits >> 32));
    wr_be32(ctx->buf + 60u, (uint32_t)(bits & 0xFFFFFFFFu));
    sha256_compress(ctx, ctx->buf);
    for (int i = 0; i < 8; ++i) {
        wr_be32(out + (size_t)i * 4u, ctx->h[i]);
    }
    ink_secure_zero(ctx, sizeof(*ctx));
}

void ink_sha256(const uint8_t *data, size_t len, uint8_t out[32]) {
    ink_sha256_ctx ctx;
    ink_sha256_init(&ctx);
    ink_sha256_update(&ctx, data, len);
    ink_sha256_final(&ctx, out);
}

void ink_hmac_sha256(const uint8_t *key, size_t key_len,
                     const uint8_t *data, size_t data_len,
                     uint8_t out[32]) {
    uint8_t k_pad[64];
    uint8_t ipad[64];
    uint8_t opad[64];
    uint8_t inner[32];

    memset(k_pad, 0, sizeof(k_pad));
    if (key_len > 64u) {
        ink_sha256(key, key_len, k_pad);
    } else if (key_len > 0u) {
        memcpy(k_pad, key, key_len);
    }
    for (size_t i = 0; i < 64u; ++i) {
        ipad[i] = k_pad[i] ^ 0x36u;
        opad[i] = k_pad[i] ^ 0x5cu;
    }

    ink_sha256_ctx ctx;
    ink_sha256_init(&ctx);
    ink_sha256_update(&ctx, ipad, 64u);
    ink_sha256_update(&ctx, data, data_len);
    ink_sha256_final(&ctx, inner);

    ink_sha256_init(&ctx);
    ink_sha256_update(&ctx, opad, 64u);
    ink_sha256_update(&ctx, inner, 32u);
    ink_sha256_final(&ctx, out);

    ink_secure_zero(k_pad, sizeof(k_pad));
    ink_secure_zero(ipad, sizeof(ipad));
    ink_secure_zero(opad, sizeof(opad));
    ink_secure_zero(inner, sizeof(inner));
}

void ink_secure_zero(void *ptr, size_t len) {
    volatile uint8_t *p = (volatile uint8_t *)ptr;
    while (len-- > 0u) {
        *p++ = 0u;
    }
}

int ink_ct_eq(const uint8_t *a, const uint8_t *b, size_t len) {
    volatile uint8_t diff = 0;
    for (size_t i = 0; i < len; ++i) {
        diff |= (uint8_t)(a[i] ^ b[i]);
    }
    return diff == 0u;
}

void ink_client_auth_hmac(const uint8_t token[32],
                          const uint8_t client_nonce[16],
                          const uint8_t server_nonce[16],
                          uint8_t out[32]) {
    uint8_t msg[40];
    memcpy(msg, client_nonce, 16u);
    memcpy(msg + 16u, server_nonce, 16u);
    memcpy(msg + 32u, "INK1-C2S", 8u);
    ink_hmac_sha256(token, 32u, msg, sizeof(msg), out);
}

void ink_server_welcome_hmac(const uint8_t token[32],
                             const uint8_t server_nonce[16],
                             const uint8_t client_nonce[16],
                             uint8_t out[32]) {
    uint8_t msg[40];
    memcpy(msg, server_nonce, 16u);
    memcpy(msg + 16u, client_nonce, 16u);
    memcpy(msg + 32u, "INK1-S2C", 8u);
    ink_hmac_sha256(token, 32u, msg, sizeof(msg), out);
}

void ink_derive_session_keys(const uint8_t token[32],
                             const uint8_t hello_payload[24],
                             const uint8_t challenge_payload[24],
                             uint8_t k_c2s[32],
                             uint8_t k_s2c[32]) {
    uint8_t msg[58];
    memcpy(msg, hello_payload, 24u);
    memcpy(msg + 24u, challenge_payload, 24u);
    memcpy(msg + 48u, "INK1-K-C2S", 10u);
    ink_hmac_sha256(token, 32u, msg, sizeof(msg), k_c2s);
    memcpy(msg + 48u, "INK1-K-S2C", 10u);
    ink_hmac_sha256(token, 32u, msg, sizeof(msg), k_s2c);
}

void ink_compute_msg_mac(const uint8_t key[32],
                         const uint8_t *header_and_payload,
                         size_t len,
                         uint8_t mac16[16]) {
    uint8_t full[32];
    ink_hmac_sha256(key, 32u, header_and_payload, len, full);
    memcpy(mac16, full, 16u);
}

int ink_verify_msg_mac(const uint8_t key[32],
                       const uint8_t *header_and_payload,
                       size_t len,
                       const uint8_t mac16[16]) {
    uint8_t expected[16];
    ink_compute_msg_mac(key, header_and_payload, len, expected);
    return ink_ct_eq(expected, mac16, 16u);
}

int ink_verify_discovery_resp_hmac(const uint8_t token[32],
                                   const uint8_t resp64[64]) {
    uint8_t expected[32];
    ink_hmac_sha256(token, 32u, resp64, 32u, expected);
    return ink_ct_eq(expected, resp64 + 32u, 32u);
}
