#define _GNU_SOURCE
#include "net.h"
#include "epdc.h"
#include "hmac_sha256.h"
#include "../../proto/inkcast_proto.h"

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static int hex_val(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

int ink_parse_token_hex(const char *hex, uint8_t out[32]) {
    if (!hex || strlen(hex) != 64u) return -1;
    for (size_t i = 0u; i < 32u; ++i) {
        int hi = hex_val(hex[i * 2u]);
        int lo = hex_val(hex[i * 2u + 1u]);
        if (hi < 0 || lo < 0) return -1;
        out[i] = (uint8_t)((hi << 4) | lo);
    }
    return 0;
}

static int fill_urandom(uint8_t *dst, size_t len) {
    int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return -errno;
    size_t got = 0u;
    while (got < len) {
        ssize_t n = read(fd, dst + got, len - got);
        if (n <= 0) {
            close(fd);
            return -EIO;
        }
        got += (size_t)n;
    }
    close(fd);
    return 0;
}

static int send_all(int fd, const uint8_t *buf, size_t len) {
    size_t off = 0u;
    while (off < len) {
        ssize_t n = send(fd, buf + off, len - off, MSG_NOSIGNAL);
        if (n < 0) {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) return -ETIMEDOUT;
            return -errno;
        }
        if (n == 0) return -EPIPE;
        off += (size_t)n;
    }
    return 0;
}

static int recv_exact_timeout(int fd, uint8_t *buf, size_t len, int timeout_ms) {
    size_t got = 0u;
    while (got < len) {
        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, timeout_ms);
        if (pr == 0) return (got == 0u) ? 0 : -ETIMEDOUT;
        if (pr < 0) {
            if (errno == EINTR) continue;
            return -errno;
        }
        ssize_t n = recv(fd, buf + got, len - got, 0);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -errno;
        }
        if (n == 0) return -ECONNRESET;
        got += (size_t)n;
    }
    return 1;
}

int ink_discover_lan(const uint8_t token[32], char out_ip[64], uint16_t *out_port, int timeout_ms) {
    int fd = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -errno;
    int one = 1;
    (void)setsockopt(fd, SOL_SOCKET, SO_BROADCAST, &one, sizeof(one));

    uint8_t req[INKCAST_DISCOVERY_REQUEST_SIZE];
    memset(req, 0, sizeof(req));
    ink_wr_u32(req + 0u, INKCAST_DISCOVERY_MAGIC_REQ);
    req[4] = 1u;
    if (fill_urandom(req + 8u, 16u) != 0) {
        close(fd);
        return -EIO;
    }
    ink_wr_u64(req + 24u, (uint64_t)time(NULL));

    struct sockaddr_in dst;
    memset(&dst, 0, sizeof(dst));
    dst.sin_family = AF_INET;
    dst.sin_port = htons(INKCAST_DISCOVERY_PORT);
    dst.sin_addr.s_addr = htonl(INADDR_BROADCAST);
    (void)sendto(fd, req, sizeof(req), 0, (struct sockaddr *)&dst, sizeof(dst));

    uint64_t deadline_us = ink_now_us() + (uint64_t)(timeout_ms > 0 ? timeout_ms : 1000) * 1000ULL;
    for (;;) {
        uint64_t now_us = ink_now_us();
        if (now_us >= deadline_us) {
            close(fd);
            return -ETIMEDOUT;
        }
        uint64_t rem_us = deadline_us - now_us;
        int wait_ms = (int)((rem_us * 4294967ULL) >> 32);
        if (wait_ms < 1) wait_ms = 1;

        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, wait_ms);
        if (pr == 0) {
            close(fd);
            return -ETIMEDOUT;
        }
        if (pr < 0) {
            if (errno == EINTR) continue;
            int err = -errno;
            close(fd);
            return err;
        }
        uint8_t resp[INKCAST_DISCOVERY_RESPONSE_SIZE];
        ssize_t n = recvfrom(fd, resp, sizeof(resp), 0, NULL, NULL);
        if (n != (ssize_t)sizeof(resp)) continue;
        if (!ink_validate_discovery_response_prefix(resp, sizeof(resp))) continue;
        if (!ink_ct_eq(resp + 16u, req + 8u, 16u)) continue;
        if (!ink_verify_discovery_resp_hmac(token, resp)) continue;
        uint16_t rport = ink_rd_u16(resp + 6u);
        if (rport == 0u || resp[8] == 127u ||
            (resp[8] == 0u && resp[9] == 0u && resp[10] == 0u && resp[11] == 0u)) {
            continue;
        }

        close(fd);
        snprintf(out_ip, 64u, "%u.%u.%u.%u", resp[8], resp[9], resp[10], resp[11]);
        *out_port = rport;
        return 0;
    }
}

int ink_net_send_msg(ink_net_t *n, uint8_t msg_type, uint16_t flags,
                     const uint8_t *payload, uint32_t payload_len) {
    if (!n || n->fd < 0) return -ENOTCONN;
    if (ink_seq_requires_rehandshake(n->tx_seq)) return -ECONNRESET;
    if (payload_len > INKCAST_MAX_PAYLOAD) return -EMSGSIZE;

    uint8_t hdr[INKCAST_HEADER_SIZE];
    ink_wr_u32(hdr + INKCAST_OFF_MAGIC, INKCAST_MAGIC);
    hdr[INKCAST_OFF_VERSION] = INKCAST_PROTOCOL_VERSION;
    hdr[INKCAST_OFF_MSG_TYPE] = msg_type;
    ink_wr_u16(hdr + INKCAST_OFF_FLAGS, flags);
    ink_wr_u32(hdr + INKCAST_OFF_SEQ, n->tx_seq++);
    ink_wr_u32(hdr + INKCAST_OFF_PAYLOAD_LEN, payload_len);

    if (!n->authenticated) {
        int rc = send_all(n->fd, hdr, sizeof(hdr));
        if (rc == 0 && payload_len > 0u) rc = send_all(n->fd, payload, payload_len);
        return rc;
    }

    /* Compute 16B session MAC over header || payload */
    ink_sha256_ctx inner, outer;
    uint8_t k_pad[64], ipad[64], opad[64], in_dig[32], full[32];
    memset(k_pad, 0, sizeof(k_pad));
    memcpy(k_pad, n->k_c2s, 32u);
    for (size_t i = 0u; i < 64u; ++i) {
        ipad[i] = k_pad[i] ^ 0x36u;
        opad[i] = k_pad[i] ^ 0x5cu;
    }
    ink_sha256_init(&inner);
    ink_sha256_update(&inner, ipad, 64u);
    ink_sha256_update(&inner, hdr, sizeof(hdr));
    if (payload_len > 0u) ink_sha256_update(&inner, payload, payload_len);
    ink_sha256_final(&inner, in_dig);

    ink_sha256_init(&outer);
    ink_sha256_update(&outer, opad, 64u);
    ink_sha256_update(&outer, in_dig, 32u);
    ink_sha256_final(&outer, full);

    int rc = send_all(n->fd, hdr, sizeof(hdr));
    if (rc == 0 && payload_len > 0u) rc = send_all(n->fd, payload, payload_len);
    if (rc == 0) rc = send_all(n->fd, full, INKCAST_SESSION_MAC_SIZE);
    ink_secure_zero(k_pad, sizeof(k_pad));
    ink_secure_zero(ipad, sizeof(ipad));
    ink_secure_zero(opad, sizeof(opad));
    ink_secure_zero(in_dig, sizeof(in_dig));
    ink_secure_zero(full, sizeof(full));
    return rc;
}

int ink_net_recv_msg(ink_net_t *n, uint8_t *wire_buf, size_t wire_cap,
                     uint8_t *out_type, uint16_t *out_flags,
                     const uint8_t **out_payload, uint32_t *out_payload_len,
                     int timeout_ms) {
    if (!n || n->fd < 0) return -ENOTCONN;
    int r = recv_exact_timeout(n->fd, wire_buf, INKCAST_HEADER_SIZE, timeout_ms);
    if (r <= 0) return r;

    uint8_t mt = 0u; uint16_t fl = 0u; uint32_t seq = 0u, plen = 0u;
    if (!ink_validate_header(wire_buf, INKCAST_HEADER_SIZE, n->rx_last_seq, n->has_rx_seq,
                             &mt, &fl, &seq, &plen)) {
        return -EBADMSG;
    }
    if (ink_seq_requires_rehandshake(seq)) return -ECONNRESET;

    size_t extra = (size_t)plen + (n->authenticated ? INKCAST_SESSION_MAC_SIZE : 0u);
    if (INKCAST_HEADER_SIZE + extra > wire_cap) return -EMSGSIZE;
    if (extra > 0u) {
        int r2 = recv_exact_timeout(n->fd, wire_buf + INKCAST_HEADER_SIZE, extra, 3000);
        if (r2 <= 0) return (r2 == 0) ? -ETIMEDOUT : r2;
    }
    if (n->authenticated) {
        size_t body_end = INKCAST_HEADER_SIZE + (size_t)plen;
        if (!ink_verify_msg_mac(n->k_s2c, wire_buf, body_end, wire_buf + body_end)) {
            return -EACCES;
        }
    }
    n->rx_last_seq = seq;
    n->has_rx_seq = 1;
    if (out_type) *out_type = mt;
    if (out_flags) *out_flags = fl;
    if (out_payload) *out_payload = wire_buf + INKCAST_HEADER_SIZE;
    if (out_payload_len) *out_payload_len = plen;
    return 1;
}

int ink_net_connect_and_auth(ink_net_t *n, const char *host, uint16_t port, const uint8_t token[32]) {
    memset(n, 0, sizeof(*n));
    n->fd = -1;
    n->tx_seq = 1u;
    memcpy(n->token, token, 32u);
    snprintf(n->host, sizeof(n->host), "%s", host);
    n->port = port;

    int fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -errno;
    int one = 1;
    (void)setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));

    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_port = htons(port);
    if (inet_pton(AF_INET, host, &sa.sin_addr) != 1) {
        close(fd);
        return -EINVAL;
    }
    /* Bounded 3000ms non-blocking connect so unreachable LAN/2.4G-5G hosts never hang 127s */
    int fd_flags = fcntl(fd, F_GETFL, 0);
    if (fd_flags >= 0) (void)fcntl(fd, F_SETFL, fd_flags | O_NONBLOCK);
    int crc = connect(fd, (struct sockaddr *)&sa, sizeof(sa));
    if (crc < 0) {
        if (errno != EINPROGRESS) {
            int err = -errno;
            close(fd);
            return err;
        }
        struct pollfd cpfd = { .fd = fd, .events = POLLOUT, .revents = 0 };
        int pr = poll(&cpfd, 1, 3000);
        if (pr <= 0) {
            close(fd);
            return (pr == 0) ? -ETIMEDOUT : -errno;
        }
        int so_err = 0;
        socklen_t slen = sizeof(so_err);
        if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &so_err, &slen) < 0 || so_err != 0) {
            close(fd);
            return so_err ? -so_err : -ECONNREFUSED;
        }
    }
    if (fd_flags >= 0) (void)fcntl(fd, F_SETFL, fd_flags);
    struct timeval snd_tv = { .tv_sec = 3, .tv_usec = 0 };
    (void)setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &snd_tv, sizeof(snd_tv));
    n->fd = fd;

    /* Step 1: Send MSG_HELLO */
    uint8_t hello[INKCAST_HELLO_SIZE];
    ink_wr_u16(hello + 0u, INKCAST_GRID_W);
    ink_wr_u16(hello + 2u, INKCAST_GRID_H);
    ink_wr_u32(hello + 4u, 0x00000007u);
    if (fill_urandom(hello + 8u, 16u) != 0) {
        ink_net_close(n);
        return -EIO;
    }
    if (ink_net_send_msg(n, INK_MSG_HELLO, 0u, hello, sizeof(hello)) != 0) {
        ink_net_close(n);
        return -EIO;
    }

    /* Step 2: Receive MSG_CHALLENGE */
    uint8_t tmp[128];
    uint8_t mt = 0u; uint16_t fl = 0u; uint32_t plen = 0u;
    const uint8_t *pay = NULL;
    if (ink_net_recv_msg(n, tmp, sizeof(tmp), &mt, &fl, &pay, &plen, 5000) != 1 ||
        mt != INK_MSG_CHALLENGE || !ink_validate_fixed_payload(mt, pay, plen)) {
        ink_net_close(n);
        return -EPROTO;
    }
    uint8_t chal[INKCAST_CHALLENGE_SIZE];
    memcpy(chal, pay, sizeof(chal));
    if (ink_rd_u16(chal + 20u) != 1u) {
        ink_net_close(n);
        return -EPROTO;
    }

    /* Step 3: Send MSG_AUTH */
    uint8_t auth_hmac[32];
    ink_client_auth_hmac(token, hello + 8u, chal, auth_hmac);
    if (ink_net_send_msg(n, INK_MSG_AUTH, 0u, auth_hmac, sizeof(auth_hmac)) != 0) {
        ink_net_close(n);
        return -EIO;
    }

    /* Step 4: Receive MSG_WELCOME & verify server_hmac */
    if (ink_net_recv_msg(n, tmp, sizeof(tmp), &mt, &fl, &pay, &plen, 5000) != 1 ||
        mt != INK_MSG_WELCOME || !ink_validate_fixed_payload(mt, pay, plen)) {
        ink_net_close(n);
        return -EPROTO;
    }
    if (pay[0] != INK_WELCOME_OK) {
        ink_net_close(n);
        return -EACCES;
    }
    uint8_t exp_srv[32];
    ink_server_welcome_hmac(token, chal, hello + 8u, exp_srv);
    if (!ink_ct_eq(exp_srv, pay + 4u, 32u)) {
        ink_net_close(n);
        return -EACCES;
    }
    n->web_port = ink_rd_u16(pay + 2u);
    ink_derive_session_keys(token, hello, chal, n->k_c2s, n->k_s2c);
    n->authenticated = 1;
    return 0;
}

void ink_net_close(ink_net_t *n) {
    if (!n) return;
    if (n->fd >= 0) {
        close(n->fd);
        n->fd = -1;
    }
    n->authenticated = 0;
    ink_secure_zero(n->token, sizeof(n->token));
    ink_secure_zero(n->k_c2s, sizeof(n->k_c2s));
    ink_secure_zero(n->k_s2c, sizeof(n->k_s2c));
}
