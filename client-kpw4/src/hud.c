#define _GNU_SOURCE
#include "hud.h"
#include "../../proto/inkcast_proto.h"

#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* 6 evenly spaced touch buttons across 1072px top bar (each 176px wide, 8px left margin) */
static const uint16_t BTN_X0[6] = { 8u, 184u, 360u, 536u, 712u, 888u };
static const uint16_t BTN_W = 172u;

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

/* Minimal 5x7 uppercase glyph bitmaps for clean zero-dependency HUD labels */
static uint8_t glyph_row(char c, int r) {
    switch (c) {
    case 'A': { static const uint8_t g[7]={0x0E,0x11,0x11,0x1F,0x11,0x11,0x11}; return g[r]; }
    case 'B': { static const uint8_t g[7]={0x1E,0x11,0x11,0x1E,0x11,0x11,0x1E}; return g[r]; }
    case 'C': { static const uint8_t g[7]={0x0E,0x11,0x10,0x10,0x10,0x11,0x0E}; return g[r]; }
    case 'D': { static const uint8_t g[7]={0x1E,0x11,0x11,0x11,0x11,0x11,0x1E}; return g[r]; }
    case 'E': { static const uint8_t g[7]={0x1F,0x10,0x10,0x1E,0x10,0x10,0x1F}; return g[r]; }
    case 'F': { static const uint8_t g[7]={0x1F,0x10,0x10,0x1E,0x10,0x10,0x10}; return g[r]; }
    case 'G': { static const uint8_t g[7]={0x0E,0x11,0x10,0x17,0x11,0x11,0x0E}; return g[r]; }
    case 'I': { static const uint8_t g[7]={0x0E,0x04,0x04,0x04,0x04,0x04,0x0E}; return g[r]; }
    case 'K': { static const uint8_t g[7]={0x11,0x12,0x14,0x18,0x14,0x12,0x11}; return g[r]; }
    case 'L': { static const uint8_t g[7]={0x10,0x10,0x10,0x10,0x10,0x10,0x1F}; return g[r]; }
    case 'M': { static const uint8_t g[7]={0x11,0x1B,0x15,0x11,0x11,0x11,0x11}; return g[r]; }
    case 'O': { static const uint8_t g[7]={0x0E,0x11,0x11,0x11,0x11,0x11,0x0E}; return g[r]; }
    case 'P': { static const uint8_t g[7]={0x1E,0x11,0x11,0x1E,0x10,0x10,0x10}; return g[r]; }
    case 'R': { static const uint8_t g[7]={0x1E,0x11,0x11,0x1E,0x14,0x12,0x11}; return g[r]; }
    case 'S': { static const uint8_t g[7]={0x0F,0x10,0x10,0x0E,0x01,0x01,0x1E}; return g[r]; }
    case 'T': { static const uint8_t g[7]={0x1F,0x04,0x04,0x04,0x04,0x04,0x04}; return g[r]; }
    case 'X': { static const uint8_t g[7]={0x11,0x11,0x0A,0x04,0x0A,0x11,0x11}; return g[r]; }
    case '1': { static const uint8_t g[7]={0x04,0x0C,0x04,0x04,0x04,0x04,0x0E}; return g[r]; }
    case '6': { static const uint8_t g[7]={0x0E,0x10,0x10,0x1E,0x11,0x11,0x0E}; return g[r]; }
    case '+': { static const uint8_t g[7]={0x00,0x04,0x04,0x1F,0x04,0x04,0x00}; return g[r]; }
    case '-': { static const uint8_t g[7]={0x00,0x00,0x00,0x1F,0x00,0x00,0x00}; return g[r]; }
    default:  return 0u;
    }
}

static void draw_label(uint8_t *y8, uint16_t x0, uint16_t y0, const char *s) {
    uint16_t cx = x0;
    for (; *s; ++s) {
        for (int r = 0; r < 7; ++r) {
            uint8_t bits = glyph_row(*s, r);
            for (int c = 0; c < 5; ++c) {
                if ((bits & (0x10u >> c)) != 0u) {
                    fill_rect(y8, (uint16_t)(cx + (uint16_t)(c * 4)),
                              (uint16_t)(y0 + (uint16_t)(r * 4)), 4u, 4u, 0x00u);
                }
            }
        }
        cx = (uint16_t)(cx + 24u);
    }
}

void ink_hud_init(ink_hud_t *h) {
    memset(h, 0, sizeof(*h));
    h->frontlight = 10;
}

void ink_hud_open(ink_hud_t *h, uint8_t *shadow_y8) {
    if (!h->visible) {
        memcpy(h->saved_top, shadow_y8, (size_t)INKCAST_GRID_W * INK_HUD_HEIGHT);
        h->visible = 1;
    }
    fill_rect(shadow_y8, 0u, 0u, INKCAST_GRID_W, INK_HUD_HEIGHT, 0xF0u);
    fill_rect(shadow_y8, 0u, (uint16_t)(INK_HUD_HEIGHT - 4u), INKCAST_GRID_W, 4u, 0x00u);

    const char *mode_lbl = (h->mode == 1u) ? "FAST" : (h->mode == 2u ? "CRISP" : "ADAPT");
    const char *labels[6] = { "GC16", "BL-", "BL+", mode_lbl, "BACK", "EXIT" };
    for (int i = 0; i < 6; ++i) {
        draw_box(shadow_y8, BTN_X0[i], 16u, BTN_W, 92u, 0x00u, 0xFFu);
        draw_label(shadow_y8, (uint16_t)(BTN_X0[i] + 20u), 48u, labels[i]);
    }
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

void ink_hud_adjust_frontlight(ink_hud_t *h, int delta, int dry_run) {
    h->frontlight += delta;
    if (h->frontlight < 0) h->frontlight = 0;
    if (h->frontlight > 24) h->frontlight = 24;
    if (dry_run) return;
    /* Direct sysfs backlight write on KPW4 (zero fork, zero lipc blocking) */
    int fd = open("/sys/class/backlight/max77696-bl/brightness", O_WRONLY | O_CLOEXEC);
    if (fd >= 0) {
        char buf[16];
        int val = h->frontlight * 10;
        int n = snprintf(buf, sizeof(buf), "%d\n", val);
        if (n > 0) {
            ssize_t w = write(fd, buf, (size_t)n);
            (void)w;
        }
        close(fd);
    }
}
