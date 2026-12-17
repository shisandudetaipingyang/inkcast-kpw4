#ifndef INKCAST_TOUCH_H
#define INKCAST_TOUCH_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    int      fd;
    int      proto; /* 0=MT-B, 1=MT-A, 2=single-touch */
    int32_t  min_x, max_x, min_y, max_y;
    uint32_t scale_x_q16; /* precomputed ((1071 << 16) / span_x) without hardware div */
    uint32_t scale_y_q16; /* precomputed ((1447 << 16) / span_y) without hardware div */
    int      cur_slot;
    int      active[2];
    uint16_t x[2], y[2];
    uint16_t sx, sy;
    uint64_t down_ms;
    int      grabbed;
    char     dev_path[128];
} ink_touch_t;

typedef struct {
    uint8_t  valid;
    uint8_t  slot;
    uint8_t  action; /* 0=DOWN, 1=MOVE, 2=UP, 3=CANCEL */
    uint8_t  hud_gesture; /* 1 if top-edge swipe-down or two-finger tap detected */
    uint16_t x;
    uint16_t y;
    uint32_t ts_ms;
} ink_touch_ev_t;

/* Opens touchscreen ONLY (explicitly skips power/key-only devices). */
int  ink_touch_open(ink_touch_t *t, const char *dev_path, int grab);
void ink_touch_close(ink_touch_t *t);
int  ink_touch_read(ink_touch_t *t, ink_touch_ev_t *out);

#ifdef __cplusplus
}
#endif
#endif /* INKCAST_TOUCH_H */
