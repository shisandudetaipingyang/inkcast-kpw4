/* inkcast-kpw4: Ultra-thin native KPW4 E-Ink terminal (IDIV_COUNT=0, static ARMv7).
 * Strictly enforces:
 *   - Mutual HMAC-SHA256 handshake + 16B per-message MAC
 *   - Single in_flight EPDC write barrier + 3000ms timeout ownership recovery
 *   - Touchscreen-only EVIOCGRAB (never power key) + signal/atexit cleanup
 *   - Atomic RLE-Y8 + dual CRC32 instant-resume snapshot in /var/local/inkcast/ (0 handles on /mnt/us) */
#define _GNU_SOURCE
#include "epdc.h"
#include "hud.h"
#include "net.h"
#include "snapshot.h"
#include "tile_decode.h"
#include "touch.h"
#include "../../proto/inkcast_proto.h"

#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static volatile sig_atomic_t g_stop = 0;
static ink_touch_t *g_touch_ptr = NULL;
static ink_epdc_t  *g_epdc_ptr  = NULL;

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
}

static void send_ack(ink_net_t *net, uint32_t frame_id, uint8_t status,
                     uint8_t wfm, uint16_t pending_tiles,
                     uint32_t decode_us, uint32_t epdc_us) {
    uint8_t p[INKCAST_FRAME_ACK_SIZE];
    ink_wr_u32(p + 0u, frame_id);
    p[4] = status;
    p[5] = wfm;
    ink_wr_u16(p + 6u, pending_tiles);
    ink_wr_u32(p + 8u, decode_us);
    ink_wr_u32(p + 12u, epdc_us);
    (void)ink_net_send_msg(net, INK_MSG_FRAME_ACK, 0u, p, sizeof(p));
}

static void send_keyframe_req(ink_net_t *net, uint8_t reason) {
    uint8_t p[INKCAST_KEYFRAME_REQ_SIZE] = { reason, 0u, 0u, 0u };
    (void)ink_net_send_msg(net, INK_MSG_KEYFRAME_REQ, 0u, p, sizeof(p));
}

static void send_touch(ink_net_t *net, uint8_t slot, uint8_t action,
                       uint16_t x, uint16_t y, uint32_t ts_ms) {
    uint8_t p[INKCAST_TOUCH_EVENT_SIZE];
    p[0] = slot;
    p[1] = action;
    ink_wr_u16(p + 2u, x);
    ink_wr_u16(p + 4u, y);
    ink_wr_u16(p + 6u, 50u);
    ink_wr_u32(p + 8u, ts_ms);
    (void)ink_net_send_msg(net, INK_MSG_TOUCH_EVENT, 0u, p, sizeof(p));
}

static void send_key_cmd(ink_net_t *net, uint8_t cmd, uint8_t arg) {
    uint8_t p[INKCAST_KEY_CMD_SIZE] = { cmd, arg, 0u, 0u };
    (void)ink_net_send_msg(net, INK_MSG_KEY_CMD, 0u, p, sizeof(p));
}

int main(int argc, char **argv) {
    const char *host = "";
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

    signal(SIGINT, on_signal);
    signal(SIGTERM, on_signal);
    signal(SIGHUP, on_signal);
    signal(SIGPIPE, SIG_IGN);
    atexit(emergency_cleanup);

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

    ink_epdc_t epdc;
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

    ink_touch_t touch;
    int has_touch = 0;
    if (!dry_run && ink_touch_open(&touch, touch_path, 1) == 0) {
        has_touch = 1;
        g_touch_ptr = &touch;
    }

    char resolved_host[64];
    snprintf(resolved_host, sizeof(resolved_host), "%s", host);
    if (discover || resolved_host[0] == '\0') {
        if (ink_discover_lan(token, resolved_host, &port, 2000) != 0) {
            if (resolved_host[0] == '\0') {
                fprintf(stderr, "inkcast-kpw4: LAN discovery failed and no --host fallback\n");
                return 5;
            }
        }
    }

    ink_hud_t hud;
    ink_hud_init(&hud);

    ink_tile_mask_t pending_dirty;
    ink_tile_mask_clear(&pending_dirty);
    uint32_t pending_frame_id = 0u;
    uint8_t  pending_wfm = INK_MXCFB_WF_DU4;
    uint32_t last_decode_us = 0u;
    uint32_t frames_received = 0u;
    int      turns_sent = 0;

    ink_net_t net;
    memset(&net, 0, sizeof(net));
    net.fd = -1;
    int backoff_ms = 200;

    while (!g_stop) {
        if (net.fd < 0) {
            if (ink_net_connect_and_auth(&net, resolved_host, port, token) != 0) {
                if (sim_turns > 0) {
                    fprintf(stderr, "inkcast-kpw4: auth/connect failed in sim mode\n");
                    return 6;
                }
                usleep((useconds_t)backoff_ms * 1000u);
                backoff_ms = (backoff_ms < 1000) ? (backoff_ms * 2) : 1000;
                continue;
            }
            backoff_ms = 200;
            send_keyframe_req(&net, (frames_received == 0u) ? INK_KEYFRAME_INIT : INK_KEYFRAME_RECONNECT);
        }

        /* 1. Check EPDC completion or 3000ms timeout watchdog */
        ink_epdc_done_t done;
        if (ink_epdc_poll_done(&epdc, &done)) {
            if (done.frame_id > 0u) {
                send_ack(&net, done.frame_id, done.status, done.wfm_used,
                         pending_dirty.count, last_decode_us, done.epdc_us);
            }
        } else {
            int trc = ink_epdc_check_timeout(&epdc, &done);
            if (trc > 0) {
                send_ack(&net, done.frame_id, INK_ACK_EPDC_ERR, done.wfm_used,
                         pending_dirty.count, last_decode_us, done.epdc_us);
                if (trc >= 2 && !dry_run) {
                    /* Two consecutive 3000ms EPDC timeouts -> safe reopen /dev/fb0 */
                    ink_epdc_close(&epdc);
                    if (ink_epdc_open(&epdc, fb_path, 0) != 0) {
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
                if (ink_epdc_submit(&epdc, shadow_y8, bx, by, bw, bh,
                                    pending_wfm, pending_frame_id, full_flash) == 0) {
                    ink_tile_mask_clear(&pending_dirty);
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

        /* 4. Poll network, EPDC done pipe, and touchscreen together (0% idle CPU) */
        struct pollfd pfds[3];
        int nfds = 0;
        pfds[nfds].fd = net.fd; pfds[nfds].events = POLLIN; pfds[nfds].revents = 0; nfds++;
        pfds[nfds].fd = epdc.done_pipe[0]; pfds[nfds].events = POLLIN; pfds[nfds].revents = 0; nfds++;
        if (has_touch) {
            pfds[nfds].fd = touch.fd; pfds[nfds].events = POLLIN; pfds[nfds].revents = 0; nfds++;
        }

        int pr = poll(pfds, (nfds_t)nfds, 100);
        if (pr < 0 && errno != EINTR) break;

        /* Handle touchscreen events */
        if (has_touch && (pfds[2].revents & POLLIN)) {
            ink_touch_ev_t ev;
            while (ink_touch_read(&touch, &ev) > 0) {
                if (ev.hud_gesture) {
                    if (hud.visible) ink_hud_close(&hud, shadow_y8);
                    else ink_hud_open(&hud, shadow_y8);
                    if (!ink_epdc_is_busy(&epdc)) {
                        (void)ink_epdc_submit(&epdc, shadow_y8, 0u, 0u, INKCAST_GRID_W, INK_HUD_HEIGHT,
                                              INK_MXCFB_WF_DU, 0u, 0);
                    }
                } else if (hud.visible) {
                    if (ev.action == INK_TOUCH_UP) {
                        ink_hud_action_t act = ink_hud_hit(&hud, ev.x, ev.y);
                        if (act == INK_HUD_ACT_EXIT) { g_stop = 1; break; }
                        if (act == INK_HUD_ACT_GC16) {
                            ink_hud_close(&hud, shadow_y8);
                            send_key_cmd(&net, INK_KEY_FORCE_GC16, 0u);
                        } else if (act == INK_HUD_ACT_BL_DN) {
                            ink_hud_adjust_frontlight(&hud, -2, dry_run);
                        } else if (act == INK_HUD_ACT_BL_UP) {
                            ink_hud_adjust_frontlight(&hud, 2, dry_run);
                        } else if (act == INK_HUD_ACT_MODE) {
                            hud.mode = (hud.mode == 2u) ? 0u : (uint8_t)(hud.mode + 1u);
                            send_key_cmd(&net, INK_KEY_SET_MODE, hud.mode);
                            ink_hud_open(&hud, shadow_y8);
                            if (!ink_epdc_is_busy(&epdc)) {
                                (void)ink_epdc_submit(&epdc, shadow_y8, 0u, 0u, INKCAST_GRID_W, INK_HUD_HEIGHT,
                                                      INK_MXCFB_WF_DU, 0u, 0);
                            }
                        } else if (act == INK_HUD_ACT_BACK) {
                            ink_hud_close(&hud, shadow_y8);
                            send_key_cmd(&net, INK_KEY_BACK, 0u);
                        } else if (act == INK_HUD_ACT_CLOSE) {
                            ink_hud_close(&hud, shadow_y8);
                            if (!ink_epdc_is_busy(&epdc)) {
                                (void)ink_epdc_submit(&epdc, shadow_y8, 0u, 0u, INKCAST_GRID_W, INK_HUD_HEIGHT,
                                                      INK_MXCFB_WF_DU, 0u, 0);
                            }
                        }
                    }
                } else {
                    send_touch(&net, ev.slot, ev.action, ev.x, ev.y, ev.ts_ms);
                }
            }
        }

        /* Handle incoming network frame */
        if (pfds[0].revents & (POLLIN | POLLHUP | POLLERR)) {
            uint8_t mt = 0u; uint16_t fl = 0u; uint32_t plen = 0u;
            const uint8_t *pay = NULL;
            int rr = ink_net_recv_msg(&net, wire_buf, wire_cap, &mt, &fl, &pay, &plen, 200);
            if (rr < 0) {
                ink_net_close(&net);
                continue;
            }
            if (rr == 1 && mt == INK_MSG_FRAME_DELTA) {
                uint64_t t_dec0 = ink_now_ns();
                ink_tile_mask_t delta_dirty;
                ink_tile_mask_clear(&delta_dirty);
                uint32_t fid = 0u;
                uint8_t wfm = INK_MXCFB_WF_DU4;
                if (ink_decode_frame_delta(pay, plen, shadow_y8, scratch, INKCAST_MAX_PAYLOAD,
                                           &delta_dirty, &fid, &wfm) == 0) {
                    uint64_t t_dec1 = ink_now_ns();
                    last_decode_us = (uint32_t)(((t_dec1 - t_dec0) * 4294967ULL) >> 32);
                    ink_tile_mask_merge(&pending_dirty, &delta_dirty);
                    pending_frame_id = fid;
                    pending_wfm = wfm;
                    frames_received++;
                } else {
                    send_ack(&net, 0u, INK_ACK_DECODE_ERR, 0u, 0u, 0u, 0u);
                    send_keyframe_req(&net, INK_KEYFRAME_DECODE_ERR);
                }
            }
        }
    }

    /* Persist atomic RLE-Y8 snapshot on clean exit (0 handles on /mnt/us) */
    if (snap_path && snap_path[0] && frames_received > 0u) {
        (void)ink_snapshot_save_atomic(snap_path, shadow_y8, frame_sz);
    }

    ink_net_close(&net);
    emergency_cleanup();
    free(shadow_y8);
    free(scratch);
    free(wire_buf);

    printf("INKCAST_CLIENT_OK frames=%u turns=%d last_decode_us=%u\n",
           frames_received, turns_sent, last_decode_us);
    return 0;
}
