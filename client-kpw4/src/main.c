/* inkcast-kpw4: Ultra-thin native KPW4 E-Ink terminal (IDIV_COUNT=0, static ARMv7).
 * Strictly enforces:
 *   - Mutual HMAC-SHA256 handshake + 16B per-message MAC
 *   - Single in_flight EPDC write barrier + 3000ms timeout ownership recovery
 *   - Touchscreen-only EVIOCGRAB (never power key) + signal/atexit cleanup
 *   - Atomic RLE-Y8 + dual CRC32 instant-resume snapshot in /var/local/inkcast/ (0 handles on /mnt/us) */
#define _GNU_SOURCE
#include "epdc.h"
#include "hmac_sha256.h"
#include "hud.h"
#include "net.h"
#include "snapshot.h"
#include "tile_decode.h"
#include "touch.h"
#include "../../proto/inkcast_proto.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

static volatile sig_atomic_t g_stop = 0;
static ink_touch_t *g_touch_ptr = NULL;
static ink_epdc_t  *g_epdc_ptr  = NULL;
static int          g_lock_fd   = -1;

static uint8_t wfm_priority(uint8_t wfm) {
    switch (wfm) {
    case INK_MXCFB_WF_GC16:  return 5u;
    case INK_MXCFB_WF_GL16:
    case INK_MXCFB_WF_GLR16: return 4u;
    case INK_MXCFB_WF_DU4:   return 3u;
    case INK_MXCFB_WF_DU:    return 2u;
    case INK_MXCFB_WF_A2:    return 1u;
    default:                 return 0u;
    }
}

static void on_signal(int sig) {
    (void)sig;
    g_stop = 1;
}

static void emergency_cleanup(void) {
    if (g_touch_ptr) {
        ink_touch_close(g_touch_ptr);
        g_touch_ptr = NULL;
    }
    if (g_epdc_ptr) {
        ink_epdc_close(g_epdc_ptr);
        g_epdc_ptr = NULL;
    }
    if (g_lock_fd >= 0) {
        close(g_lock_fd);
        g_lock_fd = -1;
    }
}

static void mark_nav_tiles_dirty(ink_tile_mask_t *mask) {
    /* Tiles covering bottom-right side-by-side [▲][▼] buttons:
     * x=876..1060 -> tx 27..33, y=1236..1316 -> ty 38..41. */
    for (uint16_t ty = 38u; ty <= 41u; ++ty) {
        uint16_t row_base = (uint16_t)(ty * INKCAST_GRID_TILES_X);
        for (uint16_t tx = 27u; tx <= 33u; ++tx) {
            ink_tile_mask_set(mask, (uint16_t)(row_base + tx));
        }
    }
}

static void mark_status_tiles_dirty(ink_tile_mask_t *mask) {
    /* The local connection banner occupies the first 64 rows, two tile rows. */
    for (uint16_t idx = 0u; idx < (uint16_t)(INKCAST_GRID_TILES_X * 2u); ++idx) {
        ink_tile_mask_set(mask, idx);
    }
}

static void queue_hud_refresh(ink_epdc_t *epdc, const uint8_t *shadow_y8,
                              ink_tile_mask_t *pending_dirty, uint8_t *pending_wfm) {
    if (!ink_epdc_is_busy(epdc)) {
        if (ink_epdc_submit(epdc, shadow_y8, 0u, 0u, INKCAST_GRID_W, INK_HUD_HEIGHT,
                            INK_MXCFB_WF_DU, 0u, 0) == 0) {
            return;
        }
    }
    /* EPDC busy: mark top 4 tile rows dirty so HUD is guaranteed to paint the instant EPDC finishes! */
    if (pending_dirty->count == 0u) {
        *pending_wfm = INK_MXCFB_WF_DU;
    }
    for (uint16_t idx = 0u; idx < (uint16_t)(INKCAST_GRID_TILES_X * 4u); ++idx) {
        ink_tile_mask_set(pending_dirty, idx);
    }
}

static void show_connection_status(ink_hud_t *hud, uint8_t *shadow_y8,
                                   ink_epdc_t *epdc, ink_tile_mask_t *pending_dirty,
                                   uint8_t *pending_wfm, ink_hud_status_t status) {
    if (hud->status_visible && hud->status == status) return;
    if (hud->visible) {
        ink_hud_close(hud, shadow_y8);
    }
    ink_hud_status_show(hud, shadow_y8, status);
    queue_hud_refresh(epdc, shadow_y8, pending_dirty, pending_wfm);
}

static int send_ack(ink_net_t *net, uint32_t frame_id, uint8_t status,
                    uint8_t wfm, uint16_t pending_tiles,
                    uint32_t decode_us, uint32_t epdc_us) {
    uint8_t p[INKCAST_FRAME_ACK_SIZE];
    ink_wr_u32(p + 0u, frame_id);
    p[4] = status;
    p[5] = wfm;
    ink_wr_u16(p + 6u, pending_tiles);
    ink_wr_u32(p + 8u, decode_us);
    ink_wr_u32(p + 12u, epdc_us);
    int rc = ink_net_send_msg(net, INK_MSG_FRAME_ACK, 0u, p, sizeof(p));
    if (rc < 0) ink_net_close(net);
    return rc;
}

static int send_keyframe_req(ink_net_t *net, uint8_t reason) {
    uint8_t p[INKCAST_KEYFRAME_REQ_SIZE] = { reason, 0u, 0u, 0u };
    int rc = ink_net_send_msg(net, INK_MSG_KEYFRAME_REQ, 0u, p, sizeof(p));
    if (rc < 0) ink_net_close(net);
    return rc;
}

static int send_touch(ink_net_t *net, uint8_t slot, uint8_t action,
                      uint16_t x, uint16_t y, uint32_t ts_ms) {
    uint8_t p[INKCAST_TOUCH_EVENT_SIZE];
    p[0] = slot;
    p[1] = action;
    ink_wr_u16(p + 2u, x);
    ink_wr_u16(p + 4u, y);
    ink_wr_u16(p + 6u, 50u);
    ink_wr_u32(p + 8u, ts_ms);
    int rc = ink_net_send_msg(net, INK_MSG_TOUCH_EVENT, 0u, p, sizeof(p));
    if (rc < 0) ink_net_close(net);
    return rc;
}

static int send_key_cmd(ink_net_t *net, uint8_t cmd, uint8_t arg) {
    uint8_t p[INKCAST_KEY_CMD_SIZE] = { cmd, arg, 0u, 0u };
    int rc = ink_net_send_msg(net, INK_MSG_KEY_CMD, 0u, p, sizeof(p));
    if (rc < 0) ink_net_close(net);
    return rc;
}

static void add_host_candidate(char list[][64], size_t *count, size_t cap, const char *ip) {
    if (!ip || ip[0] == '\0' || *count >= cap) return;
    for (size_t i = 0u; i < *count; ++i) {
        if (strcmp(list[i], ip) == 0) return;
    }
    snprintf(list[*count], 64u, "%s", ip);
    (*count)++;
}

static void add_csv_candidates(char list[][64], size_t *count, size_t cap, const char *csv) {
    if (!csv || csv[0] == '\0') return;
    const char *p = csv;
    while (*p != '\0' && *count < cap) {
        while (*p == ',' || *p == ' ' || *p == '\t') p++;
        if (*p == '\0') break;
        char item[64];
        size_t len = 0u;
        while (*p != '\0' && *p != ',' && *p != ' ' && *p != '\t') {
            if (len + 1u < sizeof(item)) item[len++] = *p;
            p++;
        }
        item[len] = '\0';
        if (len > 0u) add_host_candidate(list, count, cap, item);
    }
}

static void save_last_good_host(const char *ip) {
    if (!ip || ip[0] == '\0') return;
    struct stat st;
    if (lstat("/var/tmp/inkcast-run", &st) != 0 || !S_ISDIR(st.st_mode) ||
        st.st_uid != geteuid()) return;
    int fd = open("/var/tmp/inkcast-run/last_good_host",
                  O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (fd < 0) return;
    FILE *fp = fdopen(fd, "w");
    if (fp) {
        (void)fprintf(fp, "%s\n", ip);
        (void)fchmod(fd, 0600);
        fclose(fp);
    } else {
        close(fd);
    }
}

static void load_last_good_host(char out[64]) {
    out[0] = '\0';
    struct stat st;
    if (lstat("/var/tmp/inkcast-run", &st) != 0 || !S_ISDIR(st.st_mode) ||
        st.st_uid != geteuid()) return;
    int fd = open("/var/tmp/inkcast-run/last_good_host", O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) return;
    FILE *fp = fdopen(fd, "r");
    if (!fp) {
        close(fd);
        return;
    }
    if (fgets(out, 64, fp)) {
        size_t n = strlen(out);
        while (n > 0u && (out[n - 1u] == '\n' || out[n - 1u] == '\r' || out[n - 1u] == ' ')) {
            out[--n] = '\0';
        }
    }
    fclose(fp);
}

int main(int argc, char **argv) {
    const char *host = "";
    const char *alt_host = "";
    const char *extra_hosts = "";
    uint16_t port = 8766u;
    const char *token_hex = NULL;
    const char *snap_path = "/var/local/inkcast/last_frame.rle";
    const char *fb_path = "/dev/fb0";
    const char *touch_path = NULL;
    int dry_run = 0;
    int discover = 0;
    int sim_turns = 0; /* >0: automated E2E vertical-slice driver for CI & qemu-arm */

    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--host") == 0 && i + 1 < argc) host = argv[++i];
        else if (strcmp(argv[i], "--alt-host") == 0 && i + 1 < argc) alt_host = argv[++i];
        else if (strcmp(argv[i], "--extra-hosts") == 0 && i + 1 < argc) extra_hosts = argv[++i];
        else if (strcmp(argv[i], "--port") == 0 && i + 1 < argc) port = (uint16_t)atoi(argv[++i]);
        else if (strcmp(argv[i], "--token-hex") == 0 && i + 1 < argc) token_hex = argv[++i];
        else if (strcmp(argv[i], "--snapshot") == 0 && i + 1 < argc) snap_path = argv[++i];
        else if (strcmp(argv[i], "--fb") == 0 && i + 1 < argc) fb_path = argv[++i];
        else if (strcmp(argv[i], "--touch") == 0 && i + 1 < argc) touch_path = argv[++i];
        else if (strcmp(argv[i], "--dry-run") == 0) dry_run = 1;
        else if (strcmp(argv[i], "--discover") == 0) discover = 1;
        else if (strcmp(argv[i], "--sim-turns") == 0 && i + 1 < argc) sim_turns = atoi(argv[++i]);
    }

    uint8_t token[32];
    if (!token_hex || ink_parse_token_hex(token_hex, token) != 0) {
        fprintf(stderr, "inkcast-kpw4: missing or invalid --token-hex (64 hex chars required)\n");
        return 2;
    }

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_signal;
    sa.sa_flags = 0; /* NO SA_RESTART so SIGTERM interrupts poll/recv promptly for clean emergency_cleanup */
    sigemptyset(&sa.sa_mask);
    (void)sigaction(SIGINT, &sa, NULL);
    (void)sigaction(SIGTERM, &sa, NULL);
    (void)sigaction(SIGHUP, &sa, NULL);
    signal(SIGPIPE, SIG_IGN);
    atexit(emergency_cleanup);

    /* Single-instance lock on real Kindle hardware so double-tapping KUAL/scriptlet
     * never launches two clients contending for /dev/fb0 and /dev/input. */
    if (!dry_run && sim_turns == 0) {
        if (mkdir("/var/tmp/inkcast-run", 0700) != 0 && errno != EEXIST) {
            fprintf(stderr, "inkcast-kpw4: cannot create private runtime directory\n");
            return 3;
        }
        struct stat run_st;
        if (lstat("/var/tmp/inkcast-run", &run_st) != 0 || !S_ISDIR(run_st.st_mode) ||
            run_st.st_uid != geteuid() || (run_st.st_mode & 0077u) != 0u) {
            fprintf(stderr, "inkcast-kpw4: insecure /var/tmp/inkcast-run ownership or mode\n");
            return 3;
        }
        int lfd = open("/var/tmp/inkcast-run/inkcast-kpw4.lock", O_CREAT | O_RDWR | O_CLOEXEC, 0600);
        if (lfd >= 0) {
            if (flock(lfd, LOCK_EX | LOCK_NB) != 0) {
                fprintf(stderr, "inkcast-kpw4: another instance is already running, exiting\n");
                close(lfd);
                return 0;
            }
            g_lock_fd = lfd;
        }
    }

    ink_tile_tables_init();
    size_t frame_sz = (size_t)INKCAST_GRID_W * (size_t)INKCAST_GRID_H;
    uint8_t *shadow_y8 = (uint8_t *)malloc(frame_sz);
    uint8_t *scratch   = (uint8_t *)malloc(INKCAST_MAX_PAYLOAD);
    size_t wire_cap    = INKCAST_HEADER_SIZE + INKCAST_MAX_PAYLOAD + INKCAST_SESSION_MAC_SIZE;
    uint8_t *wire_buf  = (uint8_t *)malloc(wire_cap);
    if (!shadow_y8 || !scratch || !wire_buf) {
        fprintf(stderr, "inkcast-kpw4: out of memory\n");
        return 3;
    }
    memset(shadow_y8, 0xFF, frame_sz);

    static ink_epdc_t epdc;
    if (ink_epdc_open(&epdc, fb_path, dry_run) != 0) {
        fprintf(stderr, "inkcast-kpw4: epdc open failed\n");
        return 4;
    }
    g_epdc_ptr = &epdc;

    /* Instant resume: render verified last-frame RLE snapshot before network connect */
    if (snap_path && snap_path[0] &&
        ink_snapshot_load_verified(snap_path, shadow_y8, frame_sz) == 0) {
        (void)ink_epdc_submit(&epdc, shadow_y8, 0u, 0u, INKCAST_GRID_W, INKCAST_GRID_H,
                              INK_MXCFB_WF_DU4, 0u, 0);
    }

    static ink_touch_t touch;
    int has_touch = 0;
    if (!dry_run && ink_touch_open(&touch, touch_path, 1) == 0) {
        has_touch = 1;
        g_touch_ptr = &touch;
        fprintf(stderr, "inkcast-touch: opened %s proto=%d x=[%d..%d] y=[%d..%d] grabbed=%d\n",
                touch.dev_path, touch.proto, touch.min_x, touch.max_x, touch.min_y, touch.max_y, touch.grabbed);
        fflush(stderr);
    } else if (!dry_run) {
        fprintf(stderr, "inkcast-touch: WARN no touchscreen opened\n");
        fflush(stderr);
    }

    /* Build prioritized multi-path candidate table (last-good -> primary -> alt -> extra/hotspot/USBNet) */
    char candidates[12][64];
    size_t cand_count = 0u;
    if (sim_turns == 0) {
        char cached_host[64];
        load_last_good_host(cached_host);
        add_host_candidate(candidates, &cand_count, 12u, cached_host);
    }
    add_host_candidate(candidates, &cand_count, 12u, host);
    add_host_candidate(candidates, &cand_count, 12u, alt_host);
    add_csv_candidates(candidates, &cand_count, 12u, extra_hosts);

    char resolved_host[64];
    snprintf(resolved_host, sizeof(resolved_host), "%s",
             (cand_count > 0u) ? candidates[0] : host);
    if (discover || resolved_host[0] == '\0') {
        if (ink_discover_lan(token, resolved_host, &port, 1600) != 0) {
            if (resolved_host[0] == '\0' &&
                ink_scan_lan_server(token, port, host, resolved_host) != 0) {
                fprintf(stderr, "inkcast-kpw4: LAN discovery & subnet scan failed and no --host fallback\n");
                return 5;
            }
        }
    }
    size_t cand_idx = 0u;

    ink_hud_t hud;
    ink_hud_init(&hud);
    int nav_pressed = 0; /* 0=none, 1=▲ scroll up, 2=▼ scroll down */

    ink_tile_mask_t pending_dirty;
    ink_tile_mask_clear(&pending_dirty);
    uint32_t pending_frame_id = 0u;
    uint8_t  pending_wfm = INK_MXCFB_WF_DU4;
    uint32_t last_decode_us = 0u;
    uint32_t dec_ema_us = 0u;
    uint32_t epdc_ema_us = 0u;
    uint32_t frames_received = 0u;
    int      turns_sent = 0;

    ink_net_t net;
    memset(&net, 0, sizeof(net));
    net.fd = -1;
    int backoff_ms = 200;
    int fail_streak = 0;
    uint64_t last_rx_ns = 0ULL;
    uint64_t ping_sent_ns = 0ULL;
    int ever_connected = 0;

    int      epdc_err_streak = 0;

    while (!g_stop) {
        if (net.fd < 0) {
            show_connection_status(&hud, shadow_y8, &epdc, &pending_dirty, &pending_wfm,
                                   ever_connected ? INK_STATUS_DISCONNECTED : INK_STATUS_CONNECTING);
            int conn_rc = ink_net_connect_and_auth(&net, resolved_host, port, token);
            if (conn_rc != 0) {
                if (sim_turns > 0) {
                    fprintf(stderr, "inkcast-kpw4: auth/connect failed in sim mode\n");
                    return 6;
                }
                show_connection_status(&hud, shadow_y8, &epdc, &pending_dirty, &pending_wfm,
                                       INK_STATUS_DISCONNECTED);
                fail_streak++;
                if (!dry_run && (fail_streak <= 4 || (fail_streak & 3) == 0)) {
                    fprintf(stderr, "inkcast-net: connect %s:%u failed err=%d (attempt=%d)\n",
                            resolved_host, (unsigned)port, conn_rc, fail_streak);
                    fflush(stderr);
                }
                /* 5-Tier LAN Failsafe Ladder (IDIV-free):
                 * - Tiers 1-2: Cycle all configured/cached/hotspot/USBNet candidate IPs
                 * - Tier 3: Dual-burst subnet + global UDP 8767 LAN discovery
                 * - Tier 4: Zero-broadcast ARP + parallel /24 subnet TCP scan (defeats UDP block, DHCP drift, clock skew) */
                cand_idx++;
                if (cand_idx < cand_count) {
                    snprintf(resolved_host, sizeof(resolved_host), "%s", candidates[cand_idx]);
                } else if (cand_idx == cand_count) {
                    char disc_host[64] = {0};
                    uint16_t disc_port = port;
                    if (ink_discover_lan(token, disc_host, &disc_port, 1000) == 0 && disc_host[0] != '\0') {
                        snprintf(resolved_host, sizeof(resolved_host), "%s", disc_host);
                        port = disc_port;
                        add_host_candidate(candidates, &cand_count, 12u, disc_host);
                    } else {
                        /* Proceed straight to Tier 4 subnet scan on next cycle */
                        if (cand_count > 0u) snprintf(resolved_host, sizeof(resolved_host), "%s", candidates[0]);
                    }
                } else {
                    char scan_host[64] = {0};
                    if (ink_scan_lan_server(token, port, host, scan_host) == 0 && scan_host[0] != '\0') {
                        fprintf(stderr, "inkcast-net: subnet scan located server at %s:%u\n",
                                scan_host, (unsigned)port);
                        fflush(stderr);
                        snprintf(resolved_host, sizeof(resolved_host), "%s", scan_host);
                        add_host_candidate(candidates, &cand_count, 12u, scan_host);
                    } else if (cand_count > 0u) {
                        snprintf(resolved_host, sizeof(resolved_host), "%s", candidates[0]);
                    }
                    cand_idx = 0u;
                }
                /* Keep touchscreen HUD responsive while reconnecting so user can always swipe down -> EXIT */
                if (has_touch) {
                    struct pollfd tpfd;
                    tpfd.fd = touch.fd;
                    tpfd.events = POLLIN;
                    tpfd.revents = 0;
                    if (poll(&tpfd, 1, backoff_ms) > 0 && (tpfd.revents & POLLIN)) {
                        ink_touch_ev_t ev;
                        while (ink_touch_read(&touch, &ev) > 0) {
                            if (ev.hud_gesture) {
                                if (hud.visible) ink_hud_close(&hud, shadow_y8);
                                else ink_hud_open(&hud, shadow_y8);
                                if (!ink_epdc_is_busy(&epdc)) {
                                    (void)ink_epdc_submit(&epdc, shadow_y8, 0u, 0u, INKCAST_GRID_W, INK_HUD_HEIGHT,
                                                          INK_MXCFB_WF_DU, 0u, 0);
                                }
                            } else if (hud.visible && ev.action == INK_TOUCH_UP) {
                                ink_hud_action_t act = ink_hud_hit(&hud, ev.x, ev.y);
                                if (act == INK_HUD_ACT_EXIT) { g_stop = 1; break; }
                                if (act == INK_HUD_ACT_BL_DN) ink_hud_adjust_frontlight(&hud, -2, dry_run);
                                else if (act == INK_HUD_ACT_BL_UP) ink_hud_adjust_frontlight(&hud, 2, dry_run);
                                else if (act == INK_HUD_ACT_CLOSE) {
                                    ink_hud_close(&hud, shadow_y8);
                                    if (!ink_epdc_is_busy(&epdc)) {
                                        (void)ink_epdc_submit(&epdc, shadow_y8, 0u, 0u, INKCAST_GRID_W, INK_HUD_HEIGHT,
                                                              INK_MXCFB_WF_DU, 0u, 0);
                                    }
                                }
                            }
                        }
                    }
                } else {
                    usleep((useconds_t)backoff_ms * 1000u);
                }
                backoff_ms = (backoff_ms < 1000) ? (backoff_ms * 2) : 1000;
                continue;
            }
            backoff_ms = 200;
            fail_streak = 0;
            cand_idx = 0u;
            ever_connected = 1;
            show_connection_status(&hud, shadow_y8, &epdc, &pending_dirty, &pending_wfm,
                                   INK_STATUS_CONNECTED);
            last_rx_ns = ink_now_ns();
            ping_sent_ns = 0ULL;
            if (!dry_run && sim_turns == 0) {
                save_last_good_host(resolved_host);
            }
            if (!dry_run) {
                fprintf(stderr, "inkcast-net: connected & authenticated to %s:%u\n", resolved_host, (unsigned)port);
                fflush(stderr);
            }
            send_keyframe_req(&net, (frames_received == 0u) ? INK_KEYFRAME_INIT : INK_KEYFRAME_RECONNECT);
        }

        /* 1. Check EPDC completion or 3000ms timeout watchdog */
        ink_epdc_done_t done;
        if (ink_epdc_poll_done(&epdc, &done)) {
            if (done.frame_id > 0u) {
                if (done.status == INK_ACK_OK && done.epdc_us > 0u) {
                    if (epdc_ema_us == 0u) epdc_ema_us = done.epdc_us;
                    else epdc_ema_us = (uint32_t)((int32_t)epdc_ema_us + (((int32_t)done.epdc_us - (int32_t)epdc_ema_us) >> 2));
                }
                send_ack(&net, done.frame_id, done.status, done.wfm_used,
                         pending_dirty.count, last_decode_us, done.epdc_us);
            }
        } else {
            int trc = ink_epdc_check_timeout(&epdc, &done);
            if (trc > 0) {
                if (done.frame_id > 0u) {
                    (void)send_ack(&net, done.frame_id, INK_ACK_EPDC_ERR, done.wfm_used,
                                   pending_dirty.count, last_decode_us, done.epdc_us);
                }
                if (trc >= 2 && !dry_run) {
                    /* Two consecutive 3000ms EPDC timeouts -> safe reopen /dev/fb0 (or exit if driver wedged) */
                    ink_epdc_close(&epdc);
                    if (atomic_load_explicit(&epdc.wait_exited, memory_order_acquire) == 0u ||
                        ink_epdc_open(&epdc, fb_path, 0) != 0) {
                        g_epdc_ptr = NULL;
                        g_stop = 1;
                        break;
                    }
                }
            }
        }

        /* 2. Strict single in_flight write barrier: flush pending shadow_y8 -> /dev/fb0 ONLY when idle */
        if (!ink_epdc_is_busy(&epdc) && pending_dirty.count > 0u) {
            uint16_t bx, by, bw, bh;
            if (ink_tile_mask_bbox(&pending_dirty, &bx, &by, &bw, &bh)) {
                int full_flash = (pending_wfm == INK_MXCFB_WF_GC16);
                int sub_rc = ink_epdc_submit_tiles(&epdc, shadow_y8, &pending_dirty, bx, by, bw, bh,
                                                   pending_wfm, pending_frame_id, full_flash);
                if (sub_rc == 0) {
                    epdc_err_streak = 0;
                    ink_tile_mask_clear(&pending_dirty);
                } else {
                    ink_tile_mask_clear(&pending_dirty);
                    send_ack(&net, pending_frame_id, INK_ACK_EPDC_ERR, pending_wfm, 0u, last_decode_us, 0u);
                    epdc_err_streak++;
                    if (epdc_err_streak >= 5 && !dry_run) {
                        fprintf(stderr, "inkcast-kpw4: fatal EPDC submit errors (%d), exiting to restore Kindle UI\n", sub_rc);
                        fflush(stderr);
                        g_stop = 1;
                        break;
                    }
                }
            } else {
                ink_tile_mask_clear(&pending_dirty);
            }
        }

        /* 3. Automated sim-turns vertical-slice driver */
        if (sim_turns > 0 && !ink_epdc_is_busy(&epdc) && frames_received > (uint32_t)turns_sent) {
            if (turns_sent >= sim_turns) {
                break;
            }
            turns_sent++;
            send_touch(&net, 0u, INK_TOUCH_DOWN, 900u, 720u, (uint32_t)(turns_sent * 100));
            send_touch(&net, 0u, INK_TOUCH_UP, 900u, 720u, (uint32_t)(turns_sent * 100 + 20));
        }

        /* 4. Poll network, EPDC done pipe, and touchscreen together (deep sleep when idle) */
        struct pollfd pfds[3];
        int nfds = 0;
        pfds[nfds].fd = net.fd; pfds[nfds].events = POLLIN; pfds[nfds].revents = 0; nfds++;
        pfds[nfds].fd = epdc.done_pipe[0]; pfds[nfds].events = POLLIN; pfds[nfds].revents = 0; nfds++;
        if (has_touch) {
            pfds[nfds].fd = touch.fd; pfds[nfds].events = POLLIN; pfds[nfds].revents = 0; nfds++;
        }

        int poll_ms = (ink_epdc_is_busy(&epdc) || sim_turns > 0) ? 100 : 2000;
        int pr = poll(pfds, (nfds_t)nfds, poll_ms);
        if (pr < 0 && errno != EINTR) break;

        /* Idle Wi-Fi keepalive (15s PING, 5s PONG timeout -> reconnect half-open socket) */
        if (sim_turns == 0 && net.fd >= 0) {
            uint64_t now_ns = ink_now_ns();
            if (ping_sent_ns != 0ULL) {
                if (now_ns - ping_sent_ns > 5000000000ULL) {
                    ink_net_close(&net);
                    continue;
                }
            } else if (now_ns - last_rx_ns > 15000000000ULL) {
                uint8_t ping_pay[8];
                ink_wr_u64(ping_pay, ink_now_us());
                if (ink_net_send_msg(&net, INK_MSG_PING, 0u, ping_pay, sizeof(ping_pay)) < 0) {
                    ink_net_close(&net);
                    continue;
                }
                ping_sent_ns = now_ns;
            }
        }

        /* Handle touchscreen events */
        if (has_touch && (pfds[2].revents & (POLLIN | POLLERR | POLLHUP))) {
            ink_touch_ev_t ev;
            int tr;
            while ((tr = ink_touch_read(&touch, &ev)) > 0) {
                if (ev.hud_gesture) {
                    nav_pressed = 0;
                    if (hud.visible) ink_hud_close(&hud, shadow_y8);
                    else {
                        /* Cancel any in-progress touch on Android before opening HUD */
                        send_touch(&net, 0u, INK_TOUCH_CANCEL, ev.x, ev.y, ev.ts_ms);
                        ink_hud_open(&hud, shadow_y8);
                    }
                    queue_hud_refresh(&epdc, shadow_y8, &pending_dirty, &pending_wfm);
                } else if (hud.visible) {
                    nav_pressed = 0;
                    if (ev.action == INK_TOUCH_UP) {
                        ink_hud_action_t act = ink_hud_hit(&hud, ev.x, ev.y);
                        if (act == INK_HUD_ACT_EXIT) { g_stop = 1; break; }
                        if (act == INK_HUD_ACT_GC16) {
                            ink_hud_close(&hud, shadow_y8);
                            queue_hud_refresh(&epdc, shadow_y8, &pending_dirty, &pending_wfm);
                            send_key_cmd(&net, INK_KEY_FORCE_GC16, 0u);
                        } else if (act == INK_HUD_ACT_BL_DN) {
                            ink_hud_adjust_frontlight(&hud, -2, dry_run);
                        } else if (act == INK_HUD_ACT_BL_UP) {
                            ink_hud_adjust_frontlight(&hud, 2, dry_run);
                        } else if (act == INK_HUD_ACT_MODE) {
                            hud.mode = (hud.mode >= 3u) ? 0u : (uint8_t)(hud.mode + 1u);
                            if (hud.mode == 0u) {
                                send_key_cmd(&net, INK_KEY_SET_MODE, 0u);
                                send_key_cmd(&net, INK_KEY_ULTRA_Y1, 0u);
                            } else if (hud.mode == 1u) {
                                send_key_cmd(&net, INK_KEY_SET_MODE, 0u);
                                send_key_cmd(&net, INK_KEY_ULTRA_Y1, 1u);
                            } else if (hud.mode == 2u) {
                                send_key_cmd(&net, INK_KEY_ULTRA_Y1, 0u);
                                send_key_cmd(&net, INK_KEY_SET_MODE, 1u);
                            } else {
                                send_key_cmd(&net, INK_KEY_ULTRA_Y1, 0u);
                                send_key_cmd(&net, INK_KEY_SET_MODE, 2u);
                            }
                            ink_hud_open(&hud, shadow_y8);
                            queue_hud_refresh(&epdc, shadow_y8, &pending_dirty, &pending_wfm);
                        } else if (act == INK_HUD_ACT_BACK) {
                            ink_hud_close(&hud, shadow_y8);
                            queue_hud_refresh(&epdc, shadow_y8, &pending_dirty, &pending_wfm);
                            send_key_cmd(&net, INK_KEY_BACK, 0u);
                        } else if (act == INK_HUD_ACT_CLOSE) {
                            ink_hud_close(&hud, shadow_y8);
                            queue_hud_refresh(&epdc, shadow_y8, &pending_dirty, &pending_wfm);
                        }
                    }
                } else if (hud.nav_visible && ev.action == INK_TOUCH_DOWN && ink_hud_nav_hit(&hud, ev.x, ev.y) != 0) {
                    /* Consume press on floating ▲/▼ scroll button locally so Android never sees stray click */
                    nav_pressed = ink_hud_nav_hit(&hud, ev.x, ev.y);
                } else if (nav_pressed != 0) {
                    if (ev.action == INK_TOUCH_UP) {
                        int hit = ink_hud_nav_hit(&hud, ev.x, ev.y);
                        if (hit == nav_pressed) {
                            send_key_cmd(&net, (hit == 1) ? INK_KEY_SCROLL_UP : INK_KEY_SCROLL_DOWN, 0u);
                        }
                        nav_pressed = 0;
                    } else if (ev.action == INK_TOUCH_CANCEL) {
                        nav_pressed = 0;
                    }
                } else {
                    (void)send_touch(&net, ev.slot, ev.action, ev.x, ev.y, ev.ts_ms);
                }
            }
            if (tr < 0) {
                /* Touchscreen device error/disconnect: stop polling it instead of spinning 100% CPU */
                ink_touch_close(&touch);
                g_touch_ptr = NULL;
                has_touch = 0;
            }
        }

        /* Handle incoming network frame */
        if (!g_stop && (pfds[0].revents & (POLLIN | POLLHUP | POLLERR))) {
            uint8_t mt = 0u; uint16_t fl = 0u; uint32_t plen = 0u;
            const uint8_t *pay = NULL;
            int rr = ink_net_recv_msg(&net, wire_buf, wire_cap, &mt, &fl, &pay, &plen, 200);
            if (rr < 0) {
                ink_net_close(&net);
                continue;
            }
            if (rr == 1) {
                last_rx_ns = ink_now_ns();
                ping_sent_ns = 0ULL;
            }
            if (rr == 1 && mt == INK_MSG_FRAME_DELTA) {
                uint64_t t_dec0 = ink_now_ns();
                ink_tile_mask_t delta_dirty;
                ink_tile_mask_clear(&delta_dirty);
                if (hud.status_visible) {
                    ink_hud_status_clear(&hud, shadow_y8);
                    mark_status_tiles_dirty(&delta_dirty);
                }
                uint32_t fid = 0u;
                uint8_t wfm = INK_MXCFB_WF_DU4;
                if (hud.visible) {
                    /* Restore real remote pixels under HUD before applying incremental delta tiles */
                    ink_hud_restore_top(&hud, shadow_y8);
                }
                if (hud.nav_visible) {
                    /* Restore real remote pixels under floating ▲/▼ scroll buttons before applying delta */
                    ink_hud_restore_nav(&hud, shadow_y8);
                }
                if (ink_decode_frame_delta(pay, plen, shadow_y8, scratch, INKCAST_MAX_PAYLOAD,
                                           &delta_dirty, &fid, &wfm) == 0) {
                    uint64_t t_dec1 = ink_now_ns();
                    last_decode_us = (uint32_t)(((t_dec1 - t_dec0) * 4294967ULL) >> 32);
                    if (dec_ema_us == 0u) dec_ema_us = last_decode_us;
                    else dec_ema_us = (uint32_t)((int32_t)dec_ema_us + (((int32_t)last_decode_us - (int32_t)dec_ema_us) >> 2));
                    int want_nav = ((fl & INKCAST_FLAG_SCROLL_NAV) != 0u) ? 1 : 0;
                    if (want_nav != hud.nav_visible) {
                        mark_nav_tiles_dirty(&delta_dirty);
                    }
                    if (want_nav) {
                        ink_hud_on_remote_nav(&hud, shadow_y8);
                    } else {
                        hud.nav_visible = 0;
                        nav_pressed = 0;
                    }
                    if (hud.visible) {
                        ink_hud_on_remote_frame(&hud, shadow_y8);
                    }
                    int had_pending = (pending_dirty.count > 0u);
                    ink_tile_mask_merge(&pending_dirty, &delta_dirty);
                    pending_frame_id = fid;
                    if (!had_pending || wfm_priority(wfm) >= wfm_priority(pending_wfm)) {
                        pending_wfm = wfm;
                    }
                    frames_received++;
                    if (!dry_run && (frames_received & 63u) == 0u) {
                        fprintf(stderr, "inkcast-stats: frames=%u dec_ema_us=%u epdc_ema_us=%u last_wfm=%u\n",
                                frames_received, dec_ema_us, epdc_ema_us, (unsigned)wfm);
                        fflush(stderr);
                    }
                } else {
                    if (hud.nav_visible) {
                        ink_hud_on_remote_nav(&hud, shadow_y8);
                    }
                    if (hud.visible) {
                        ink_hud_open(&hud, shadow_y8);
                    }
                    send_ack(&net, 0u, INK_ACK_DECODE_ERR, 0u, 0u, 0u, 0u);
                    send_keyframe_req(&net, INK_KEYFRAME_DECODE_ERR);
                }
            } else if (rr == 1 && mt == INK_MSG_PING && plen == 8u) {
                if (ink_net_send_msg(&net, INK_MSG_PONG, 0u, pay, 8u) < 0) {
                    ink_net_close(&net);
                    continue;
                }
            } else if (rr == 1 && !ink_validate_fixed_payload(mt, pay, plen)) {
                ink_net_close(&net);
                continue;
            }
        }
    }

    /* Persist atomic RLE-Y8 snapshot on clean exit (0 handles on /mnt/us) */
    if (snap_path && snap_path[0] && frames_received > 0u) {
        if (hud.visible) ink_hud_close(&hud, shadow_y8);
        if (hud.status_visible) ink_hud_status_clear(&hud, shadow_y8);
        if (hud.nav_visible) ink_hud_close_nav(&hud, shadow_y8);
        (void)ink_snapshot_save_atomic(snap_path, shadow_y8, frame_sz);
    }

    /* On real Kindle hardware exit, perform a clean full-white GC16 wipe so Fanqie vanishes before Home repaints */
    if (!dry_run && sim_turns == 0 && g_epdc_ptr != NULL && epdc.fb_wc != NULL) {
        for (int wait_i = 0; wait_i < 25 && ink_epdc_is_busy(&epdc); ++wait_i) {
            ink_epdc_done_t d;
            (void)ink_epdc_poll_done(&epdc, &d);
            usleep(20000);
        }
        memset(shadow_y8, 0xFF, frame_sz);
        uint32_t wipe_us = 0u;
        (void)ink_epdc_probe_single_refresh(&epdc, shadow_y8, 0u, 0u, INKCAST_GRID_W, INKCAST_GRID_H,
                                            INK_MXCFB_WF_GC16, 1, &wipe_us);
    }

    ink_net_close(&net);
    ink_secure_zero(token, sizeof(token));
    emergency_cleanup();
    free(shadow_y8);
    free(scratch);
    free(wire_buf);

    printf("INKCAST_CLIENT_OK frames=%u turns=%d last_decode_us=%u dec_ema_us=%u epdc_ema_us=%u\n",
           frames_received, turns_sent, last_decode_us, dec_ema_us, epdc_ema_us);
    return 0;
}
