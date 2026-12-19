#ifndef INKCAST_NET_H
#define INKCAST_NET_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    int      fd;
    int      authenticated;
    uint8_t  token[32];
    uint8_t  k_c2s[32];
    uint8_t  k_s2c[32];
    uint32_t tx_seq;
    uint32_t rx_last_seq;
    int      has_rx_seq;
    uint16_t web_port;
    char     host[64];
    uint16_t port;
} ink_net_t;

int  ink_parse_token_hex(const char *hex, uint8_t out[32]);
int  ink_discover_lan(const uint8_t token[32], char out_ip[64], uint16_t *out_port, int timeout_ms);
int  ink_scan_lan_server(const uint8_t token[32], uint16_t port, const char *hint_ip, char out_ip[64]);
int  ink_net_connect_and_auth(ink_net_t *n, const char *host, uint16_t port, const uint8_t token[32]);
void ink_net_close(ink_net_t *n);

int  ink_net_send_msg(ink_net_t *n, uint8_t msg_type, uint16_t flags,
                      const uint8_t *payload, uint32_t payload_len);
/* Blocking/timed receive of one authenticated message into caller's buf (>= 16 + MAX_PAYLOAD + 16).
 * Returns 1 if a valid message arrived, 0 on timeout/EAGAIN, <0 on error/MAC fail/EOF. */
int  ink_net_recv_msg(ink_net_t *n, uint8_t *wire_buf, size_t wire_cap,
                      uint8_t *out_type, uint16_t *out_flags,
                      const uint8_t **out_payload, uint32_t *out_payload_len,
                      int timeout_ms);

#ifdef __cplusplus
}
#endif
#endif /* INKCAST_NET_H */
