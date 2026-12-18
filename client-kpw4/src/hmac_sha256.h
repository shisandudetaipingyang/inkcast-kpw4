#ifndef INKCAST_HMAC_SHA256_H
#define INKCAST_HMAC_SHA256_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    uint32_t h[8];
    uint8_t  buf[64];
    uint64_t len_bytes;
    size_t   used;
} ink_sha256_ctx;

void ink_sha256_init(ink_sha256_ctx *ctx);
void ink_sha256_update(ink_sha256_ctx *ctx, const uint8_t *data, size_t len);
void ink_sha256_final(ink_sha256_ctx *ctx, uint8_t out[32]);
void ink_sha256(const uint8_t *data, size_t len, uint8_t out[32]);

void ink_hmac_sha256(const uint8_t *key, size_t key_len,
                     const uint8_t *data, size_t data_len,
                     uint8_t out[32]);

int ink_ct_eq(const uint8_t *a, const uint8_t *b, size_t len);
void ink_secure_zero(void *ptr, size_t len);

/* InkCast v1 handshake & session key derivation (matches server/src/auth.rs 100%) */
void ink_client_auth_hmac(const uint8_t token[32],
                          const uint8_t client_nonce[16],
                          const uint8_t server_nonce[16],
                          uint8_t out[32]);

void ink_server_welcome_hmac(const uint8_t token[32],
                             const uint8_t server_nonce[16],
                             const uint8_t client_nonce[16],
                             uint8_t out[32]);

void ink_derive_session_keys(const uint8_t token[32],
                             const uint8_t hello_payload[24],
                             const uint8_t challenge_payload[24],
                             uint8_t k_c2s[32],
                             uint8_t k_s2c[32]);

void ink_compute_msg_mac(const uint8_t key[32],
                         const uint8_t *header_and_payload,
                         size_t len,
                         uint8_t mac16[16]);

int ink_verify_msg_mac(const uint8_t key[32],
                       const uint8_t *header_and_payload,
                       size_t len,
                       const uint8_t mac16[16]);

int ink_verify_discovery_resp_hmac(const uint8_t token[32],
                                   const uint8_t resp64[64]);

#ifdef __cplusplus
}
#endif
#endif /* INKCAST_HMAC_SHA256_H */
