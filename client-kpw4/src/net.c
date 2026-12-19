#define _GNU_SOURCE
#include "net.h"
#include "epdc.h"
#include "hmac_sha256.h"
#include "../../proto/inkcast_proto.h"

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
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
    uint64_t deadline_us = ink_now_us() + (uint64_t)(timeout_ms > 0 ? timeout_ms : 1) * 1000ULL;
    while (got < len) {
        uint64_t now_us = ink_now_us();
        if (now_us >= deadline_us) return (got == 0u) ? 0 : -ETIMEDOUT;
        uint64_t rem_us = deadline_us - now_us;
        int wait_ms = (int)((rem_us * 4294967ULL) >> 32);
        if (wait_ms < 1) wait_ms = 1;
        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, wait_ms);
        if (pr == 0) return (got == 0u) ? 0 : -ETIMEDOUT;
        if (pr < 0) return -errno;
        ssize_t n = recv(fd, buf + got, len - got, MSG_DONTWAIT);
        if (n < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK) continue;
            return -errno;
        }
        if (n == 0) return -ECONNRESET;
        got += (size_t)n;
    }
    return 1;
}

static int get_iface_ipv4(const char *ifname, uint32_t *out_ip_host, uint32_t *out_brd_host) {
    int s = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (s < 0) return -1;
    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    snprintf(ifr.ifr_name, sizeof(ifr.ifr_name), "%s", ifname);
    if (ioctl(s, SIOCGIFADDR, &ifr) != 0) {
        close(s);
        return -1;
    }
    uint32_t ip_h = ntohl(((struct sockaddr_in *)&ifr.ifr_addr)->sin_addr.s_addr);
    if (ip_h == 0u || (ip_h >> 24) == 127u) {
        close(s);
        return -1;
    }
    if (out_ip_host) *out_ip_host = ip_h;
    if (out_brd_host) {
        uint32_t brd_h = (ip_h & 0xFFFFFF00u) | 0x000000FFu;
        memset(&ifr, 0, sizeof(ifr));
        snprintf(ifr.ifr_name, sizeof(ifr.ifr_name), "%s", ifname);
        if (ioctl(s, SIOCGIFBRDADDR, &ifr) == 0) {
            uint32_t b = ntohl(((struct sockaddr_in *)&ifr.ifr_broadaddr)->sin_addr.s_addr);
            if (b != 0u && b != 0xFFFFFFFFu) brd_h = b;
        }
        *out_brd_host = brd_h;
    }
    close(s);
    return 0;
}

static void send_discovery_burst(int fd, const uint8_t req[INKCAST_DISCOVERY_REQUEST_SIZE]) {
    struct sockaddr_in dst;
    memset(&dst, 0, sizeof(dst));
    dst.sin_family = AF_INET;
    dst.sin_port = htons(INKCAST_DISCOVERY_PORT);

    /* 1. Limited broadcast (255.255.255.255) */
    dst.sin_addr.s_addr = htonl(INADDR_BROADCAST);
    (void)sendto(fd, req, INKCAST_DISCOVERY_REQUEST_SIZE, 0, (struct sockaddr *)&dst, sizeof(dst));

    /* 2. Subnet-directed broadcasts on wlan0 and usb0 (survives routers that drop 255.255.255.255) */
    static const char *const ifaces[2] = { "wlan0", "usb0" };
    for (size_t i = 0u; i < 2u; ++i) {
        uint32_t brd_h = 0u;
        if (get_iface_ipv4(ifaces[i], NULL, &brd_h) == 0 && brd_h != 0u) {
            dst.sin_addr.s_addr = htonl(brd_h);
            (void)sendto(fd, req, INKCAST_DISCOVERY_REQUEST_SIZE, 0,
                         (struct sockaddr *)&dst, sizeof(dst));
        }
    }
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

    send_discovery_burst(fd, req);

    uint64_t start_us = ink_now_us();
    uint64_t total_us = (uint64_t)(timeout_ms > 0 ? timeout_ms : 1000) * 1000ULL;
    uint64_t deadline_us = start_us + total_us;
    uint64_t retry_us = start_us + 300000ULL;
    int sent_retry = 0;

    for (;;) {
        uint64_t now_us = ink_now_us();
        if (now_us >= deadline_us) {
            close(fd);
            return -ETIMEDOUT;
        }
        if (!sent_retry && now_us >= retry_us) {
            sent_retry = 1;
            ink_wr_u64(req + 24u, (uint64_t)time(NULL));
            send_discovery_burst(fd, req);
        }
        uint64_t next_stop = (!sent_retry && retry_us < deadline_us) ? retry_us : deadline_us;
        uint64_t rem_us = (next_stop > now_us) ? (next_stop - now_us) : 1000ULL;
        int wait_ms = (int)((rem_us * 4294967ULL) >> 32);
        if (wait_ms < 1) wait_ms = 1;

        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, wait_ms);
        if (pr == 0) continue;
        if (pr < 0) {
            if (errno == EINTR) continue;
            int err = -errno;
            close(fd);
            return err;
        }
        uint8_t resp[INKCAST_DISCOVERY_RESPONSE_SIZE + 1u];
        ssize_t n = recvfrom(fd, resp, sizeof(resp), MSG_DONTWAIT, NULL, NULL);
        if (n != (ssize_t)INKCAST_DISCOVERY_RESPONSE_SIZE) continue;
        if (!ink_validate_discovery_response_prefix(resp, INKCAST_DISCOVERY_RESPONSE_SIZE)) continue;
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

static size_t probe_tcp_batch(const uint32_t *ips_host, size_t count, uint16_t port,
                              int timeout_ms, uint32_t *open_ips, size_t max_open) {
    if (count == 0u) return 0u;
    if (count > 32u) count = 32u;

    int fds[32];
    struct pollfd pfds[32];
    int done[32];
    size_t active = 0u;

    for (size_t i = 0u; i < count; ++i) {
        fds[i] = -1;
        done[i] = 1;
        pfds[i].fd = -1;
        pfds[i].events = POLLOUT;
        pfds[i].revents = 0;

        int fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
        if (fd < 0) continue;
        struct sockaddr_in sa;
        memset(&sa, 0, sizeof(sa));
        sa.sin_family = AF_INET;
        sa.sin_port = htons(port);
        sa.sin_addr.s_addr = htonl(ips_host[i]);
        int rc = connect(fd, (struct sockaddr *)&sa, sizeof(sa));
        if (rc == 0) {
            fds[i] = fd;
            pfds[i].fd = fd;
            done[i] = 0;
            active++;
        } else if (errno == EINPROGRESS) {
            fds[i] = fd;
            pfds[i].fd = fd;
            done[i] = 0;
            active++;
        } else {
            close(fd);
        }
    }

    size_t found = 0u;
    uint64_t deadline_us = ink_now_us() + (uint64_t)timeout_ms * 1000ULL;
    while (active > 0u) {
        uint64_t now_us = ink_now_us();
        if (now_us >= deadline_us) break;
        uint64_t rem_us = deadline_us - now_us;
        int wait_ms = (int)((rem_us * 4294967ULL) >> 32);
        if (wait_ms < 1) wait_ms = 1;

        int pr = poll(pfds, (nfds_t)count, wait_ms);
        if (pr <= 0) {
            if (pr < 0 && errno == EINTR) continue;
            break;
        }
        for (size_t i = 0u; i < count; ++i) {
            if (done[i] || pfds[i].revents == 0) continue;
            int so_err = 0;
            socklen_t slen = sizeof(so_err);
            if ((pfds[i].revents & (POLLOUT | POLLERR | POLLHUP)) != 0) {
                if ((pfds[i].revents & POLLOUT) != 0 &&
                    getsockopt(fds[i], SOL_SOCKET, SO_ERROR, &so_err, &slen) == 0 &&
                    so_err == 0 && found < max_open) {
                    open_ips[found++] = ips_host[i];
                }
                close(fds[i]);
                fds[i] = -1;
                pfds[i].fd = -1;
                done[i] = 1;
                active--;
            }
        }
    }
    for (size_t i = 0u; i < count; ++i) {
        if (fds[i] >= 0) close(fds[i]);
    }
    return found;
}

static int verify_scanned_candidates(const uint32_t *open_ips, size_t n_open,
                                     uint16_t port, const uint8_t token[32], char out_ip[64]) {
    for (size_t i = 0u; i < n_open; ++i) {
        uint32_t h = open_ips[i];
        char cand[64];
        snprintf(cand, sizeof(cand), "%u.%u.%u.%u",
                 (unsigned)((h >> 24) & 0xFFu),
                 (unsigned)((h >> 16) & 0xFFu),
                 (unsigned)((h >> 8) & 0xFFu),
                 (unsigned)(h & 0xFFu));
        ink_net_t probe;
        if (ink_net_connect_and_auth(&probe, cand, port, token) == 0) {
            ink_net_close(&probe);
            snprintf(out_ip, 64u, "%s", cand);
            return 0;
        }
    }
    return -ENOENT;
}

static int ip_in_list(const uint32_t *list, size_t n, uint32_t ip) {
    for (size_t i = 0u; i < n; ++i) {
        if (list[i] == ip) return 1;
    }
    return 0;
}

/* Zero-broadcast, clock-skew-immune LAN failsafe:
 * 1) Fast ARP neighbor + router gateway + DHCP-drift (±8) probe (~250ms)
 * 2) Parallel 32-socket /24 subnet sweep (~1.8s) with full 32B HMAC-SHA256 verification. */
int ink_scan_lan_server(const uint8_t token[32], uint16_t port, const char *hint_ip, char out_ip[64]) {
    uint32_t self_ip = 0u;
    if (get_iface_ipv4("wlan0", &self_ip, NULL) != 0 &&
        get_iface_ipv4("usb0", &self_ip, NULL) != 0) {
        return -ENETUNREACH;
    }
    uint32_t net24 = self_ip & 0xFFFFFF00u;

    uint32_t fast_list[64];
    size_t fast_n = 0u;

    /* 1. Active ARP neighbors from /proc/net/arp */
    FILE *fp = fopen("/proc/net/arp", "r");
    if (fp) {
        char line[256];
        if (fgets(line, sizeof(line), fp)) {
            while (fgets(line, sizeof(line), fp) && fast_n < 40u) {
                char ip_s[64] = {0};
                unsigned hw = 0u, flags = 0u;
                if (sscanf(line, "%63s %x %x", ip_s, &hw, &flags) == 3 && flags != 0u) {
                    struct in_addr ia;
                    if (inet_pton(AF_INET, ip_s, &ia) == 1) {
                        uint32_t h = ntohl(ia.s_addr);
                        if (h != self_ip && (h >> 24) != 127u && !ip_in_list(fast_list, fast_n, h)) {
                            fast_list[fast_n++] = h;
                        }
                    }
                }
            }
        }
        fclose(fp);
    }

    /* 2. Gateway (.1) and ±8 around hint_ip last octet (catches DHCP lease drift in <250ms) */
    uint32_t gw = net24 | 1u;
    if (gw != self_ip && fast_n < 64u && !ip_in_list(fast_list, fast_n, gw)) {
        fast_list[fast_n++] = gw;
    }
    if (hint_ip && hint_ip[0] != '\0') {
        struct in_addr hia;
        if (inet_pton(AF_INET, hint_ip, &hia) == 1) {
            uint32_t hh = ntohl(hia.s_addr);
            if ((hh & 0xFFFFFF00u) == net24) {
                int base = (int)(hh & 0xFFu);
                for (int d = -8; d <= 8 && fast_n < 64u; ++d) {
                    int oct = base + d;
                    if (oct >= 1 && oct <= 254) {
                        uint32_t c = net24 | (uint32_t)oct;
                        if (c != self_ip && !ip_in_list(fast_list, fast_n, c)) {
                            fast_list[fast_n++] = c;
                        }
                    }
                }
            }
        }
    }

    for (size_t off = 0u; off < fast_n; off += 32u) {
        size_t chunk = fast_n - off;
        if (chunk > 32u) chunk = 32u;
        uint32_t open_ips[16];
        size_t n_open = probe_tcp_batch(fast_list + off, chunk, port, 240, open_ips, 16u);
        if (n_open > 0u && verify_scanned_candidates(open_ips, n_open, port, token, out_ip) == 0) {
            return 0;
        }
    }

    /* 3. Sweep remaining /24 subnet in 32-socket parallel batches (~1.8s total) */
    uint32_t batch[32];
    size_t bn = 0u;
    for (uint32_t oct = 1u; oct <= 254u; ++oct) {
        uint32_t c = net24 | oct;
        if (c == self_ip || ip_in_list(fast_list, fast_n, c)) continue;
        batch[bn++] = c;
        if (bn == 32u) {
            uint32_t open_ips[16];
            size_t n_open = probe_tcp_batch(batch, bn, port, 220, open_ips, 16u);
            if (n_open > 0u && verify_scanned_candidates(open_ips, n_open, port, token, out_ip) == 0) {
                return 0;
            }
            bn = 0u;
        }
    }
    /* Always flush trailing partial batch (fixes M-08 when .254 is self_ip or in fast_list!) */
    if (bn > 0u) {
        uint32_t open_ips[16];
        size_t n_open = probe_tcp_batch(batch, bn, port, 220, open_ips, 16u);
        if (n_open > 0u && verify_scanned_candidates(open_ips, n_open, port, token, out_ip) == 0) {
            return 0;
        }
    }
    return -ENOENT;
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

    int rc;
    if (payload_len <= 64u) {
        uint8_t pkt[INKCAST_HEADER_SIZE + 64u + INKCAST_SESSION_MAC_SIZE];
        memcpy(pkt, hdr, INKCAST_HEADER_SIZE);
        if (payload_len > 0u) memcpy(pkt + INKCAST_HEADER_SIZE, payload, payload_len);
        memcpy(pkt + INKCAST_HEADER_SIZE + payload_len, full, INKCAST_SESSION_MAC_SIZE);
        rc = send_all(n->fd, pkt, INKCAST_HEADER_SIZE + (size_t)payload_len + INKCAST_SESSION_MAC_SIZE);
        ink_secure_zero(pkt, sizeof(pkt));
    } else {
        rc = send_all(n->fd, hdr, sizeof(hdr));
        if (rc == 0 && payload_len > 0u) rc = send_all(n->fd, payload, payload_len);
        if (rc == 0) rc = send_all(n->fd, full, INKCAST_SESSION_MAC_SIZE);
    }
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
    if (!wire_buf || wire_cap < INKCAST_HEADER_SIZE) return -EINVAL;
    int r = recv_exact_timeout(n->fd, wire_buf, INKCAST_HEADER_SIZE, timeout_ms);
    if (r <= 0) return r;

    uint8_t mt = 0u; uint16_t fl = 0u; uint32_t seq = 0u, plen = 0u;
    /* Authenticate the complete frame before trusting sequence state or message flags. */
    if (!ink_validate_header(wire_buf, INKCAST_HEADER_SIZE, 0u, 0,
                             &mt, &fl, &seq, &plen)) {
        return -EBADMSG;
    }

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
    if (!ink_validate_message_type_flags(mt, fl)) return -EBADMSG;
    if (ink_seq_requires_rehandshake(seq)) return -ECONNRESET;
    if (n->has_rx_seq && !ink_seq_is_strictly_newer(seq, n->rx_last_seq)) return -EBADMSG;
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
    (void)setsockopt(fd, SOL_SOCKET, SO_KEEPALIVE, &one, sizeof(one));
#ifdef TCP_KEEPIDLE
    int ka_idle = 15, ka_intvl = 5, ka_cnt = 3;
    (void)setsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &ka_idle, sizeof(ka_idle));
    (void)setsockopt(fd, IPPROTO_TCP, TCP_KEEPINTVL, &ka_intvl, sizeof(ka_intvl));
    (void)setsockopt(fd, IPPROTO_TCP, TCP_KEEPCNT, &ka_cnt, sizeof(ka_cnt));
#endif
#ifdef TCP_USER_TIMEOUT
    unsigned int user_to_ms = 12000u;
    (void)setsockopt(fd, IPPROTO_TCP, TCP_USER_TIMEOUT, &user_to_ms, sizeof(user_to_ms));
#endif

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
    ink_wr_u32(hello + 4u, 0x0000001Fu);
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
