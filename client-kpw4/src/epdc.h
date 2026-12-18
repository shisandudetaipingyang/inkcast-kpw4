#ifndef INKCAST_EPDC_H
#define INKCAST_EPDC_H

#include "tile_decode.h"
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Verified KPW4 Linux 4.1.15-lab126 mxc_epdc_fb ABI (96-byte mxcfb_update_data) */
#define INK_MXCFB_WF_DU     1u
#define INK_MXCFB_WF_GC16   2u
#define INK_MXCFB_WF_A2     4u
#define INK_MXCFB_WF_GL16   5u
#define INK_MXCFB_WF_GLR16  6u
#define INK_MXCFB_WF_DU4    7u

#define INK_EPDC_TIMEOUT_MS 3000u

typedef struct {
    uint32_t frame_id;
    uint8_t  status;      /* INK_ACK_OK / INK_ACK_EPDC_ERR */
    uint8_t  wfm_used;
    uint32_t epdc_us;
} ink_epdc_done_t;

typedef struct {
    int             fb_fd;
    uint8_t        *fb_wc;            /* WRITE-ONLY WC /dev/fb0 mapping (or RAM in dry_run) */
    size_t          fb_map_len;
    uint32_t        fb_stride;
    uint32_t        fb_bpp;
    uint32_t        fb_yoffset;
    uint32_t        fb_xres;
    uint32_t        fb_yres;
    uint32_t        fb_grayscale;
    int             fb_inverted;      /* 1 when GRAYSCALE_8BIT_INVERTED (2) */
    int             mxcfb_abi;        /* 1=REX(PW4 80B), 2=ZELDA(88B), 3=LEGACY(72B), 4=IMX7(72B) */
    uint32_t        waveform_type;    /* 1=4bit, 2=5bit, 0=unknown */
    int32_t         pwrdown_orig;
    int             pwrdown_saved;
    int             dry_run;
    int             a2_supported;

    /* Strict single in_flight write barrier + monotonic ownership marker */
    _Atomic uint32_t in_flight;
    uint32_t         next_marker;
    uint32_t         active_marker;
    uint32_t         active_frame_id;
    uint8_t          active_wfm;
    uint64_t         active_submit_ns;
    uint32_t         consecutive_timeouts;

    /* Async completion waiter notifying main epoll loop via pipe */
    int              done_pipe[2];
    pthread_t        wait_tid;
    pthread_mutex_t  mu;
    pthread_cond_t   cv;
    int              wait_started;
    int              wait_shutdown;
    int              wait_has_job;
    _Atomic uint32_t wait_exited;
    int              wait_wedged;
    uint32_t         job_marker;
    uint32_t         job_frame_id;
    uint8_t          job_wfm;
    uint64_t         job_t0_ns;

    ink_epdc_done_t  last_done;
} ink_epdc_t;

int  ink_epdc_open(ink_epdc_t *e, const char *fb_path, int dry_run);
void ink_epdc_close(ink_epdc_t *e);

/* Submit pending dirty bbox from shadow_y8 to /dev/fb0.
 * MUST ONLY be called when ink_epdc_is_busy(e) == 0 (strict write barrier!). */
int  ink_epdc_submit(ink_epdc_t *e, const uint8_t *shadow_y8,
                     uint16_t x0, uint16_t y0, uint16_t w, uint16_t h,
                     uint8_t wfm, uint32_t frame_id, int full_flash);

/* Tile-aware submit: only writes dirty 32x32 tile spans across uncached WC /dev/fb0,
 * slashing ARM bus traffic by 50%-97% on prose page turns & header/footer updates. */
int  ink_epdc_submit_tiles(ink_epdc_t *e, const uint8_t *shadow_y8,
                           const ink_tile_mask_t *dirty_mask,
                           uint16_t x0, uint16_t y0, uint16_t w, uint16_t h,
                           uint8_t wfm, uint32_t frame_id, int full_flash);

int  ink_epdc_is_busy(const ink_epdc_t *e);
int  ink_epdc_poll_done(ink_epdc_t *e, ink_epdc_done_t *out);
/* Watchdog check for 3000ms timeout recovery: returns 1 if timeout triggered, 2 if fatal reopen needed */
int  ink_epdc_check_timeout(ink_epdc_t *e, ink_epdc_done_t *out_err);

/* Single blocking synchronous refresh (used by kpw4-probe). Returns duration_us or <0 on error. */
int  ink_epdc_probe_single_refresh(ink_epdc_t *e, const uint8_t *shadow_y8,
                                   uint16_t x0, uint16_t y0, uint16_t w, uint16_t h,
                                   uint8_t wfm, int full_flash, uint32_t *out_us);

uint64_t ink_now_ns(void);
uint64_t ink_now_us(void);
uint32_t ink_now_ms32(void);

#ifdef __cplusplus
}
#endif
#endif /* INKCAST_EPDC_H */
