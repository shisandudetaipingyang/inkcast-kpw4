#define _GNU_SOURCE
#include "hud.h"
#include "hud_zh_font.h"
#include "../../proto/inkcast_proto.h"

#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* 6 evenly spaced touch buttons across 1072px top bar (each 172px wide, 8px left margin) */
static const uint16_t BTN_X0[6] = { 8u, 184u, 360u, 536u, 712u, 888u };
static const uint16_t BTN_W = 172u;
static const uint16_t BTN_Y0 = 16u;
static const uint16_t BTN_H = 92u;

static void fill_rect(uint8_t *y8, uint16_t x0, uint16_t y0, uint16_t w, uint16_t h, uint8_t val) {
    for (uint16_t r = 0u; r < h; ++r) {
        memset(y8 + (size_t)(y0 + r) * INKCAST_GRID_W + x0, val, (size_t)w);
    }
}

static void draw_box(uint8_t *y8, uint16_t x0, uint16_t y0, uint16_t w, uint16_t h, uint8_t fg, uint8_t bg) {
    fill_rect(y8, x0, y0, w, h, bg);
    fill_rect(y8, x0, y0, w, 3u, fg);
    fill_rect(y8, x0, (uint16_t)(y0 + h - 3u), w, 3u, fg);
    for (uint16_t r = 0u; r < h; ++r) {
        y8[(size_t)(y0 + r) * INKCAST_GRID_W + x0] = fg;
        y8[(size_t)(y0 + r) * INKCAST_GRID_W + x0 + 1u] = fg;
        y8[(size_t)(y0 + r) * INKCAST_GRID_W + x0 + w - 2u] = fg;
        y8[(size_t)(y0 + r) * INKCAST_GRID_W + x0 + w - 1u] = fg;
    }
}

/* Blit pre-rendered 1-bit Chinese Noto Sans CJK Bold bitmap centered in button (IDIV=0) */
static void draw_bmp_centered(uint8_t *y8, uint16_t bx, uint16_t by, uint16_t bw, uint16_t bh,
                              const ink_hud_bmp_t *bmp, uint8_t ink) {
    uint16_t ox = (bw > bmp->w) ? (uint16_t)(bx + ((bw - bmp->w) >> 1)) : bx;
    uint16_t oy = (bh > bmp->h) ? (uint16_t)(by + ((bh - bmp->h) >> 1)) : by;
    for (uint16_t r = 0u; r < bmp->h; ++r) {
        uint16_t py = (uint16_t)(oy + r);
        if (py >= INKCAST_GRID_H) break;
        const uint8_t *src_row = bmp->bits + (size_t)r * (size_t)bmp->stride;
        uint8_t *dst_row = y8 + (size_t)py * INKCAST_GRID_W;
        for (uint16_t c = 0u; c < bmp->w; ++c) {
            if ((src_row[c >> 3] & (uint8_t)(0x80u >> (c & 7u))) != 0u) {
                uint16_t px = (uint16_t)(ox + c);
                if (px < INKCAST_GRID_W) {
                    dst_row[px] = ink;
                }
            }
        }
    }
}

void ink_hud_init(ink_hud_t *h) {
    memset(h, 0, sizeof(*h));
    h->frontlight = 10;
    h->frontlight_max = 240;
    h->frontlight_synced = 0;
}

void ink_hud_open(ink_hud_t *h, uint8_t *shadow_y8) {
    if (!h->visible) {
        memcpy(h->saved_top, shadow_y8, (size_t)INKCAST_GRID_W * INK_HUD_HEIGHT);
        h->visible = 1;
    }
    fill_rect(shadow_y8, 0u, 0u, INKCAST_GRID_W, INK_HUD_HEIGHT, 0xF0u);
    fill_rect(shadow_y8, 0u, (uint16_t)(INK_HUD_HEIGHT - 4u), INKCAST_GRID_W, 4u, 0x00u);

    const ink_hud_bmp_t *mode_bmp =
        (h->mode == 1u) ? &HUD_LBL_Y1 :
        (h->mode == 2u) ? &HUD_LBL_FAST :
        (h->mode == 3u) ? &HUD_LBL_CRISP : &HUD_LBL_ADAPT;
    const ink_hud_bmp_t *bmps[6] = {
        &HUD_LBL_GC16, &HUD_LBL_BL_DN, &HUD_LBL_BL_UP, mode_bmp, &HUD_LBL_BACK, &HUD_LBL_EXIT
    };
    for (int i = 0; i < 6; ++i) {
        /* High-contrast solid black button with crisp white Chinese text for "回Kindle" */
        if (i == 5) {
            draw_box(shadow_y8, BTN_X0[i], BTN_Y0, BTN_W, BTN_H, 0x00u, 0x00u);
            draw_bmp_centered(shadow_y8, BTN_X0[i], BTN_Y0, BTN_W, BTN_H, bmps[i], 0xFFu);
        } else {
            draw_box(shadow_y8, BTN_X0[i], BTN_Y0, BTN_W, BTN_H, 0x00u, 0xFFu);
            draw_bmp_centered(shadow_y8, BTN_X0[i], BTN_Y0, BTN_W, BTN_H, bmps[i], 0x00u);
        }
    }
}

void ink_hud_restore_top(const ink_hud_t *h, uint8_t *shadow_y8) {
    if (!h || !h->visible || !shadow_y8) return;
    memcpy(shadow_y8, h->saved_top, (size_t)INKCAST_GRID_W * INK_HUD_HEIGHT);
}

void ink_hud_on_remote_frame(ink_hud_t *h, uint8_t *shadow_y8) {
    if (!h || !h->visible || !shadow_y8) return;
    /* Preserve fresh remote pixels underneath the HUD before re-compositing the HUD bar */
    memcpy(h->saved_top, shadow_y8, (size_t)INKCAST_GRID_W * INK_HUD_HEIGHT);
    ink_hud_open(h, shadow_y8);
}

void ink_hud_close(ink_hud_t *h, uint8_t *shadow_y8) {
    if (!h->visible) return;
    memcpy(shadow_y8, h->saved_top, (size_t)INKCAST_GRID_W * INK_HUD_HEIGHT);
    h->visible = 0;
}

ink_hud_action_t ink_hud_hit(const ink_hud_t *h, uint16_t x, uint16_t y) {
    if (!h->visible) return INK_HUD_ACT_NONE;
    if (y >= INK_HUD_HEIGHT) return INK_HUD_ACT_CLOSE;
    for (int i = 0; i < 6; ++i) {
        if (x >= BTN_X0[i] && x < (uint16_t)(BTN_X0[i] + BTN_W)) {
            return (ink_hud_action_t)(i + 1);
        }
    }
    return INK_HUD_ACT_NONE;
}

static int read_sysfs_int(const char *path, int fallback) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return fallback;
    char buf[32];
    ssize_t n = read(fd, buf, sizeof(buf) - 1u);
    close(fd);
    if (n <= 0) return fallback;
    buf[n] = '\0';
    return atoi(buf);
}

void ink_hud_adjust_frontlight(ink_hud_t *h, int delta, int dry_run) {
    if (!dry_run && !h->frontlight_synced) {
        int max_br = read_sysfs_int("/sys/class/backlight/max77696-bl/max_brightness", 240);
        if (max_br <= 0) max_br = 240;
        h->frontlight_max = max_br;
        int cur = read_sysfs_int("/sys/class/backlight/max77696-bl/brightness", -1);
        if (cur >= 0) {
            /* Map cur in [0..max_br] -> [0..24] without hardware division (IDIV=0) */
            int lvl = 0;
            while (lvl < 24) {
                int next_thr = (int)(((uint32_t)(lvl + 1) * (uint32_t)max_br * 2731u) >> 16);
                if (cur < next_thr) break;
                lvl++;
            }
            h->frontlight = lvl;
        }
        h->frontlight_synced = 1;
    }
    h->frontlight += delta;
    if (h->frontlight < 0) h->frontlight = 0;
    if (h->frontlight > 24) h->frontlight = 24;
    if (dry_run) return;
    /* Direct sysfs backlight write on KPW4 (zero fork, zero lipc blocking) */
    int fd = open("/sys/class/backlight/max77696-bl/brightness", O_WRONLY | O_CLOEXEC);
    if (fd >= 0) {
        char buf[16];
        int max_br = (h->frontlight_max > 0) ? h->frontlight_max : 240;
        int val = (h->frontlight >= 24)
                      ? max_br
                      : (int)(((uint32_t)h->frontlight * (uint32_t)max_br * 2731u) >> 16);
        int n = snprintf(buf, sizeof(buf), "%d\n", val);
        if (n > 0) {
            ssize_t w = write(fd, buf, (size_t)n);
            (void)w;
        }
        close(fd);
    }
}
