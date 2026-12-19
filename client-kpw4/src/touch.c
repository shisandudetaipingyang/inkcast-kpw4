#define _GNU_SOURCE
#include "touch.h"
#include "epdc.h"
#include "../../proto/inkcast_proto.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/input.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define INK_TEST_BIT(arr, bit) (((arr)[(bit) >> 3] >> ((bit) & 7)) & 1u)
/* 24px (~2.0mm on 300 DPI KPW4) touch-slop deadzone: filters capacitive finger jitter on taps
 * so single clicks never falsely emit MOVE / enter scroll mode or drift on lift-off. */
#define INK_TOUCH_SLOP_PX 24u

/* Software shift-subtract unsigned division for one-time open() scale setup (zero hardware div). */
static uint32_t u64_div_nodiv(uint64_t num, uint64_t den) {
    if (den == 0u) return 0u;
    uint64_t q = 0u, r = 0u;
    for (int i = 63; i >= 0; --i) {
        r = (r << 1) | ((num >> i) & 1u);
        if (r >= den) {
            r -= den;
            q |= (UINT64_C(1) << i);
        }
    }
    return (uint32_t)q;
}

static uint16_t scale_axis(int32_t raw, int32_t mn, uint32_t scale_q16, uint16_t max_out) {
    if (raw <= mn) return 0u;
    uint64_t d = (uint64_t)(uint32_t)(raw - mn);
    uint64_t v = (d * (uint64_t)scale_q16 + 32768ULL) >> 16;
    if (v > (uint64_t)max_out) return max_out;
    return (uint16_t)v;
}

static int probe_dev(const char *path, int *out_proto,
                     int32_t *mx0, int32_t *mx1, int32_t *my0, int32_t *my1) {
    int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) return -1;

    uint8_t ev_bits[(EV_MAX + 7) / 8];
    uint8_t abs_bits[(ABS_MAX + 7) / 8];
    memset(ev_bits, 0, sizeof(ev_bits));
    memset(abs_bits, 0, sizeof(abs_bits));

    if (ioctl(fd, EVIOCGBIT(0, sizeof(ev_bits)), ev_bits) < 0 ||
        !INK_TEST_BIT(ev_bits, EV_ABS) ||
        ioctl(fd, EVIOCGBIT(EV_ABS, sizeof(abs_bits)), abs_bits) < 0) {
        close(fd);
        return -1;
    }

    int proto = -1;
    int ax = ABS_MT_POSITION_X;
    int ay = ABS_MT_POSITION_Y;
    if (INK_TEST_BIT(abs_bits, ABS_MT_SLOT) && INK_TEST_BIT(abs_bits, ABS_MT_POSITION_X)) {
        proto = 0;
    } else if (INK_TEST_BIT(abs_bits, ABS_MT_POSITION_X) && INK_TEST_BIT(abs_bits, ABS_MT_POSITION_Y)) {
        proto = 1;
    } else if (INK_TEST_BIT(abs_bits, ABS_X) && INK_TEST_BIT(abs_bits, ABS_Y)) {
        proto = 2;
        ax = ABS_X;
        ay = ABS_Y;
    } else {
        close(fd);
        return -1;
    }

    struct input_absinfo aix, aiy;
    memset(&aix, 0, sizeof(aix));
    memset(&aiy, 0, sizeof(aiy));
    (void)ioctl(fd, EVIOCGABS(ax), &aix);
    (void)ioctl(fd, EVIOCGABS(ay), &aiy);
    *out_proto = proto;
    *mx0 = aix.minimum;
    *mx1 = (aix.maximum > aix.minimum) ? aix.maximum : (int32_t)(INKCAST_GRID_W - 1u);
    *my0 = aiy.minimum;
    *my1 = (aiy.maximum > aiy.minimum) ? aiy.maximum : (int32_t)(INKCAST_GRID_H - 1u);
    return fd;
}

int ink_touch_open(ink_touch_t *t, const char *dev_path, int grab) {
    memset(t, 0, sizeof(*t));
    t->fd = -1;

    int best_fd = -1, best_proto = 99;
    int32_t bx0 = 0, bx1 = (int32_t)(INKCAST_GRID_W - 1u);
    int32_t by0 = 0, by1 = (int32_t)(INKCAST_GRID_H - 1u);
    char best_path[128] = {0};

    if (dev_path && dev_path[0]) {
        best_fd = probe_dev(dev_path, &best_proto, &bx0, &bx1, &by0, &by1);
        if (best_fd < 0) return -ENOENT;
        snprintf(best_path, sizeof(best_path), "%s", dev_path);
    } else {
        DIR *d = opendir("/dev/input");
        if (!d) return -errno;
        struct dirent *de;
        while ((de = readdir(d)) != NULL) {
            if (strncmp(de->d_name, "event", 5u) != 0) continue;
            char p[128];
            snprintf(p, sizeof(p), "/dev/input/%.64s", de->d_name);
            int pr = 99;
            int32_t x0 = 0, x1 = 0, y0 = 0, y1 = 0;
            int fd = probe_dev(p, &pr, &x0, &x1, &y0, &y1);
            if (fd < 0) continue;
            if (pr < best_proto) {
                if (best_fd >= 0) close(best_fd);
                best_fd = fd; best_proto = pr;
                bx0 = x0; bx1 = x1; by0 = y0; by1 = y1;
                snprintf(best_path, sizeof(best_path), "%s", p);
            } else {
                close(fd);
            }
        }
        closedir(d);
        if (best_fd < 0) return -ENOENT;
    }

    t->fd = best_fd;
    t->proto = best_proto;
    t->min_x = bx0; t->max_x = bx1;
    t->min_y = by0; t->max_y = by1;
    uint64_t span_x = (bx1 > bx0) ? (uint64_t)(uint32_t)(bx1 - bx0) : 1ULL;
    uint64_t span_y = (by1 > by0) ? (uint64_t)(uint32_t)(by1 - by0) : 1ULL;
    t->scale_x_q16 = u64_div_nodiv(((uint64_t)(INKCAST_GRID_W - 1u) << 16), span_x);
    t->scale_y_q16 = u64_div_nodiv(((uint64_t)(INKCAST_GRID_H - 1u) << 16), span_y);
    snprintf(t->dev_path, sizeof(t->dev_path), "%s", best_path);

    if (grab) {
        if (ioctl(t->fd, EVIOCGRAB, 1) == 0) {
            t->grabbed = 1;
        }
    }
    return 0;
}

void ink_touch_close(ink_touch_t *t) {
    if (!t || t->fd < 0) return;
    if (t->grabbed) {
        (void)ioctl(t->fd, EVIOCGRAB, 0);
        t->grabbed = 0;
    }
    close(t->fd);
    t->fd = -1;
}

int ink_touch_read(ink_touch_t *t, ink_touch_ev_t *out) {
    memset(out, 0, sizeof(*out));
    if (!t || t->fd < 0) return 0;

    int prev0 = t->active[0];
    int got_down = 0, got_up = 0, got_two_finger = 0;

    for (;;) {
        if (t->ev_off + sizeof(struct input_event) > t->ev_len) {
            t->ev_off = 0u;
            t->ev_len = 0u;
            ssize_t n = read(t->fd, t->ev_buf, sizeof(t->ev_buf));
            if (n <= 0) {
                if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) return 0;
                return -1;
            }
            t->ev_len = (unsigned int)n;
        }

        /* sizeof(struct input_event) is 16 on ARM32 or 24 on x86_64; iterate by byte offset (no div) */
        while (t->ev_off + sizeof(struct input_event) <= t->ev_len) {
            struct input_event e;
            memcpy(&e, t->ev_buf + t->ev_off, sizeof(e));
            t->ev_off += (unsigned int)sizeof(e);

            if (e.type == EV_ABS) {
                if (e.code == ABS_MT_SLOT) {
                    t->cur_slot = e.value;
                } else if (e.code == ABS_MT_TRACKING_ID) {
                    if (t->cur_slot < 0 || t->cur_slot >= 2) continue;
                    int s = t->cur_slot;
                    if (e.value >= 0) {
                        if (s == 0 && !t->active[0]) got_down = 1;
                        t->active[s] = 1;
                        if (t->active[0] && t->active[1]) got_two_finger = 1;
                    } else {
                        if (s == 0 && t->active[0]) got_up = 1;
                        t->active[s] = 0;
                    }
                } else if (e.code == ABS_MT_POSITION_X || e.code == ABS_X) {
                    int s = (e.code == ABS_X) ? 0 : t->cur_slot;
                    if (s < 0 || s >= 2) continue;
                    t->x[s] = scale_axis(e.value, t->min_x, t->scale_x_q16, INKCAST_GRID_W - 1u);
                } else if (e.code == ABS_MT_POSITION_Y || e.code == ABS_Y) {
                    int s = (e.code == ABS_Y) ? 0 : t->cur_slot;
                    if (s < 0 || s >= 2) continue;
                    t->y[s] = scale_axis(e.value, t->min_y, t->scale_y_q16, INKCAST_GRID_H - 1u);
                }
            } else if (e.type == EV_KEY && (e.code == BTN_TOUCH || e.code == BTN_LEFT)) {
                if (e.value) {
                    if (!t->active[0]) got_down = 1;
                    t->active[0] = 1;
                } else {
                    if (t->active[0]) got_up = 1;
                    t->active[0] = 0;
                }
            } else if (e.type == EV_SYN && e.code == SYN_DROPPED) {
                t->active[0] = 0;
                t->active[1] = 0;
                t->drag_started = 0;
                t->hud_consumed = 0;
                got_down = 0;
                got_up = 0;
                got_two_finger = 0;
                prev0 = 0;
            } else if (e.type == EV_SYN && e.code == SYN_REPORT) {
                uint64_t now_ns = ink_now_ns();
                uint32_t ts_ms = ink_now_ms32();
                int ev_down = got_down;
                int ev_up = got_up;
                int ev_two = got_two_finger;
                got_down = 0;
                got_up = 0;
                got_two_finger = 0;

                if (ev_two) {
                    if (!t->hud_consumed) {
                        t->hud_consumed = 1;
                        out->valid = 1u;
                        out->hud_gesture = 1u;
                        out->x = t->x[0];
                        out->y = t->y[0];
                        out->ts_ms = ts_ms;
                        return 1;
                    }
                    prev0 = t->active[0];
                    continue;
                }
                if (ev_down || (!prev0 && t->active[0])) {
                    t->sx = t->x[0];
                    t->sy = t->y[0];
                    t->down_ms = ts_ms;
                    t->last_move_ns = now_ns;
                    t->drag_started = 0;
                    t->hud_consumed = 0;
                    out->valid = 1u;
                    out->slot = 0u;
                    out->action = INK_TOUCH_DOWN;
                    out->x = t->x[0];
                    out->y = t->y[0];
                    out->ts_ms = ts_ms;
                    return 1;
                }
                if (ev_up || (prev0 && !t->active[0])) {
                    /* If HUD already opened during this swipe (or two-finger tap), swallow trailing UP
                     * so lifting the finger below the HUD bar NEVER immediately closes the HUD! */
                    if (t->hud_consumed) {
                        t->hud_consumed = 0;
                        t->drag_started = 0;
                        prev0 = t->active[0];
                        continue;
                    }
                    /* Effortless top-edge pull-down (start y < 220, drag down >= 75px, mostly downward) */
                    uint16_t dy = (t->y[0] > t->sy) ? (uint16_t)(t->y[0] - t->sy) : 0u;
                    uint16_t dx = (t->x[0] > t->sx) ? (uint16_t)(t->x[0] - t->sx) : (uint16_t)(t->sx - t->x[0]);
                    if (t->sy < 220u && dy >= 75u && dy >= dx) {
                        t->drag_started = 0;
                        out->valid = 1u;
                        out->hud_gesture = 1u;
                        out->x = t->x[0];
                        out->y = t->y[0];
                        out->ts_ms = ts_ms;
                        return 1;
                    }
                    /* Clean single tap (never exceeded 24px slop): snap UP coordinate to DOWN (sx, sy)
                     * to eliminate capacitive lift-off drift and guarantee 100% crisp Android click hits! */
                    int was_clean_tap = !t->drag_started &&
                        dx < INK_TOUCH_SLOP_PX &&
                        ((t->y[0] > t->sy) ? (uint16_t)(t->y[0] - t->sy) : (uint16_t)(t->sy - t->y[0])) < INK_TOUCH_SLOP_PX;
                    t->drag_started = 0;
                    out->valid = 1u;
                    out->slot = 0u;
                    out->action = INK_TOUCH_UP;
                    out->x = was_clean_tap ? t->sx : t->x[0];
                    out->y = was_clean_tap ? t->sy : t->y[0];
                    out->ts_ms = ts_ms;
                    return 1;
                }
                if (t->active[0]) {
                    if (t->hud_consumed) {
                        prev0 = t->active[0];
                        continue;
                    }
                    /* Instant live HUD trigger during top-edge downward drag (start y < 220, dy >= 75px) */
                    uint16_t dy_down = (t->y[0] > t->sy) ? (uint16_t)(t->y[0] - t->sy) : 0u;
                    uint16_t dy_abs = (t->y[0] > t->sy) ? dy_down : (uint16_t)(t->sy - t->y[0]);
                    uint16_t dx = (t->x[0] > t->sx) ? (uint16_t)(t->x[0] - t->sx) : (uint16_t)(t->sx - t->x[0]);
                    if (t->sy < 220u && dy_down >= 75u && dy_down >= dx) {
                        t->hud_consumed = 1;
                        t->drag_started = 0;
                        out->valid = 1u;
                        out->hud_gesture = 1u;
                        out->x = t->x[0];
                        out->y = t->y[0];
                        out->ts_ms = ts_ms;
                        return 1;
                    }
                    /* Suppress micro-jitter MOVE while finger remains inside 24px single-tap deadzone */
                    if (!t->drag_started) {
                        if (dx < INK_TOUCH_SLOP_PX && dy_abs < INK_TOUCH_SLOP_PX) {
                            prev0 = t->active[0];
                            continue;
                        }
                        t->drag_started = 1;
                        t->last_move_ns = now_ns;
                        out->valid = 1u;
                        out->slot = 0u;
                        out->action = INK_TOUCH_MOVE;
                        out->x = t->x[0];
                        out->y = t->y[0];
                        out->ts_ms = ts_ms;
                        return 1;
                    }
                    /* 25ms MOVE throttling (~40Hz) reduces uplink Wi-Fi & HMAC wakeups without dropping DOWN/UP */
                    if (now_ns - t->last_move_ns < 25000000ULL) {
                        prev0 = t->active[0];
                        continue;
                    }
                    t->last_move_ns = now_ns;
                    out->valid = 1u;
                    out->slot = 0u;
                    out->action = INK_TOUCH_MOVE;
                    out->x = t->x[0];
                    out->y = t->y[0];
                    out->ts_ms = ts_ms;
                    return 1;
                }
                prev0 = t->active[0];
            }
        }
    }
}
