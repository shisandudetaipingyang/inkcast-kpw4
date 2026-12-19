#ifndef INKCAST_HUD_H
#define INKCAST_HUD_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define INK_HUD_HEIGHT 128u
#define INK_NAV_X0     876u
#define INK_NAV_Y0     1236u
#define INK_NAV_W      184u
#define INK_NAV_H      80u

typedef enum {
    INK_HUD_ACT_NONE   = 0,
    INK_HUD_ACT_GC16   = 1,
    INK_HUD_ACT_BL_DN  = 2,
    INK_HUD_ACT_BL_UP  = 3,
    INK_HUD_ACT_MODE   = 4,
    INK_HUD_ACT_BACK   = 5,
    INK_HUD_ACT_EXIT   = 6,
    INK_HUD_ACT_CLOSE  = 7
} ink_hud_action_t;

typedef enum {
    INK_STATUS_NONE = 0,
    INK_STATUS_CONNECTING = 1,
    INK_STATUS_DISCONNECTED = 2,
    INK_STATUS_CONNECTED = 3
} ink_hud_status_t;

typedef struct {
    int     visible;
    uint8_t mode;              /* 0=ADAPT(DU4), 1=Y1(UltraLite), 2=FAST, 3=CRISP */
    int     frontlight;        /* 0..24 */
    int     frontlight_max;    /* sysfs max_brightness (default 240) */
    int     frontlight_synced; /* 1 once read from sysfs */
    char    bl_path[304];      /* auto-discovered /sys/class/backlight/<dev>/brightness */
    int     nav_visible;       /* 1 when floating ▲/▼ scroll buttons are composited on scrollable pages */
    int     status_visible;   /* 1 while a local connection status banner is shown */
    ink_hud_status_t status;  /* local banner state, never sent over the network */
    uint8_t saved_top[1072 * INK_HUD_HEIGHT];
    uint8_t saved_nav[INK_NAV_W * INK_NAV_H];
} ink_hud_t;

void ink_hud_init(ink_hud_t *h);
void ink_hud_open(ink_hud_t *h, uint8_t *shadow_y8);
void ink_hud_restore_top(const ink_hud_t *h, uint8_t *shadow_y8);
void ink_hud_on_remote_frame(ink_hud_t *h, uint8_t *shadow_y8);
void ink_hud_close(ink_hud_t *h, uint8_t *shadow_y8);
ink_hud_action_t ink_hud_hit(const ink_hud_t *h, uint16_t x, uint16_t y);
void ink_hud_adjust_frontlight(ink_hud_t *h, int delta, int dry_run);
void ink_hud_status_show(ink_hud_t *h, uint8_t *shadow_y8, ink_hud_status_t status);
void ink_hud_status_clear(ink_hud_t *h, uint8_t *shadow_y8);

void ink_hud_restore_nav(const ink_hud_t *h, uint8_t *shadow_y8);
void ink_hud_on_remote_nav(ink_hud_t *h, uint8_t *shadow_y8);
void ink_hud_close_nav(ink_hud_t *h, uint8_t *shadow_y8);
int  ink_hud_nav_hit(const ink_hud_t *h, uint16_t x, uint16_t y);

#ifdef __cplusplus
}
#endif
#endif /* INKCAST_HUD_H */
