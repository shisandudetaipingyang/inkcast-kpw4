#define _GNU_SOURCE
#include "epdc.h"
#include "../../proto/inkcast_proto.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/fb.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

struct ink_mxcfb_rect {
    uint32_t top;
    uint32_t left;
    uint32_t width;
    uint32_t height;
};

struct ink_mxcfb_alt_buffer_data {
    uint32_t phys_addr;
    uint32_t width;
    uint32_t height;
    struct ink_mxcfb_rect alt_update_region;
};

/* Exact Kindle PW4 (Rex / i.MX6SLL / 4.1.15-lab126) mxcfb_update_data_rex (80 bytes) */
struct ink_mxcfb_update_data_rex {
    struct ink_mxcfb_rect update_region;
    uint32_t waveform_mode;
    uint32_t update_mode;
    uint32_t update_marker;
    int32_t  temp;
    uint32_t flags;
    int32_t  dither_mode;
    int32_t  quant_bit;
    struct ink_mxcfb_alt_buffer_data alt_buffer_data;
    uint32_t hist_bw_waveform_mode;
    uint32_t hist_gray_waveform_mode;
};

/* Kindle Oasis 2/3 (Zelda) mxcfb_update_data_zelda (88 bytes) */
struct ink_mxcfb_update_data_zelda {
    struct ink_mxcfb_rect update_region;
    uint32_t waveform_mode;
    uint32_t update_mode;
    uint32_t update_marker;
    int32_t  temp;
    uint32_t flags;
    int32_t  dither_mode;
    int32_t  quant_bit;
    struct ink_mxcfb_alt_buffer_data alt_buffer_data;
    uint32_t hist_bw_waveform_mode;
    uint32_t hist_gray_waveform_mode;
    uint32_t ts_pxp;
    uint32_t ts_epdc;
};

/* Legacy Kindle PW2/PW3/KV mxcfb_update_data (72 bytes) */
struct ink_mxcfb_update_data_legacy {
    struct ink_mxcfb_rect update_region;
    uint32_t waveform_mode;
    uint32_t update_mode;
    uint32_t update_marker;
    uint32_t hist_bw_waveform_mode;
    uint32_t hist_gray_waveform_mode;
    int32_t  temp;
    uint32_t flags;
    struct ink_mxcfb_alt_buffer_data alt_buffer_data;
};

/* Generic i.MX7D mxcfb_update_data (72 bytes) */
struct ink_mxcfb_update_data_imx7 {
    struct ink_mxcfb_rect update_region;
    uint32_t waveform_mode;
    uint32_t update_mode;
    uint32_t update_marker;
    int32_t  temp;
    uint32_t flags;
    int32_t  dither_mode;
    int32_t  quant_bit;
    struct ink_mxcfb_alt_buffer_data alt_buffer_data;
};

struct ink_mxcfb_marker_data {
    uint32_t update_marker;
    uint32_t collision_test;
};

#define INK_MXCFB_SEND_UPDATE_REX          _IOW('F', 0x2E, struct ink_mxcfb_update_data_rex)
#define INK_MXCFB_SEND_UPDATE_ZELDA        _IOW('F', 0x2E, struct ink_mxcfb_update_data_zelda)
#define INK_MXCFB_SEND_UPDATE_LEGACY       _IOW('F', 0x2E, struct ink_mxcfb_update_data_legacy)
#define INK_MXCFB_SEND_UPDATE_IMX7         _IOW('F', 0x2E, struct ink_mxcfb_update_data_imx7)
#define INK_MXCFB_WAIT_FOR_UPDATE_COMPLETE _IOWR('F', 0x2F, struct ink_mxcfb_marker_data)
#define INK_MXCFB_WAIT_COMPLETE_PEARL      _IOW('F', 0x2F, uint32_t)
#define INK_MXCFB_SET_PWRDOWN_DELAY        _IOW('F', 0x30, int32_t)
#define INK_MXCFB_GET_PWRDOWN_DELAY        _IOR('F', 0x31, int32_t)
#define INK_MXCFB_GET_WAVEFORM_TYPE        _IOR('F', 0x39, uint32_t)

#define INK_ABI_REX    1
#define INK_ABI_ZELDA  2
#define INK_ABI_LEGACY 3
#define INK_ABI_IMX7   4

#define INK_UPDATE_MODE_PARTIAL 0u
#define INK_UPDATE_MODE_FULL    1u
#define INK_TEMP_USE_AMBIENT    0x1000
#define INK_GRAYSCALE_8BIT_INV  2u

uint64_t ink_now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

/* Overflow-free monotonic clock helpers (zero hardware division, IDIV=0). */
uint64_t ink_now_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    uint64_t frac_us = ((uint64_t)ts.tv_nsec * 4294967ULL) >> 32;
    return (uint64_t)ts.tv_sec * 1000000ULL + frac_us;
}

uint32_t ink_now_ms32(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    uint64_t frac_us = ((uint64_t)ts.tv_nsec * 4294967ULL) >> 32;
    uint64_t frac_ms = (frac_us * 4294967ULL) >> 32;
    return (uint32_t)((uint64_t)ts.tv_sec * 1000ULL + frac_ms);
}

/* Division-free ns -> us conversion: (ns * 4294967ULL) >> 32 ~= ns / 1000 */
static inline uint32_t ns_to_us_nodiv(uint64_t ns) {
    return (uint32_t)((ns * 4294967ULL) >> 32);
}

static void notify_pipe(int fd) {
    if (fd >= 0) {
        uint8_t b = 1u;
        ssize_t r = write(fd, &b, 1u);
        (void)r;
    }
}

/* Ref-counted heap context shared safely between main thread & EPDC waiter thread.
 * Prevents data races and stack Use-After-Return even if a wedged kernel ioctl forces detach! */
struct ink_epdc_worker {
    pthread_mutex_t  mu;
    pthread_cond_t   cv;
    int              refs;
    int              dry_run;
    int              wait_fb_fd;   /* duplicated fb_fd owned exclusively by worker */
    int              notify_fd;    /* duplicated done_pipe[1] owned exclusively by worker */
    int              shutdown;
    int              has_job;
    int              done_ready;
    uint32_t         job_marker;
    uint32_t         job_frame_id;
    uint8_t          job_wfm;
    uint64_t         job_t0_ns;
    uint32_t         active_marker;
    uint32_t         active_frame_id;
    uint8_t          active_wfm;
    uint64_t         active_submit_ns;
    uint32_t         consecutive_timeouts;
    _Atomic uint32_t in_flight;
    _Atomic uint32_t exited;
    ink_epdc_done_t  last_done;
};

static void worker_release(ink_epdc_worker_t *w) {
    if (!w) return;
    pthread_mutex_lock(&w->mu);
    int rem = --w->refs;
    pthread_mutex_unlock(&w->mu);
    if (rem == 0) {
        if (w->wait_fb_fd >= 0) close(w->wait_fb_fd);
        if (w->notify_fd >= 0) close(w->notify_fd);
        pthread_cond_destroy(&w->cv);
        pthread_mutex_destroy(&w->mu);
        free(w);
    }
}

static void *wait_thread_fn(void *arg) {
    ink_epdc_worker_t *w = (ink_epdc_worker_t *)arg;
    for (;;) {
        pthread_mutex_lock(&w->mu);
        while (!w->has_job && !w->shutdown) {
            pthread_cond_wait(&w->cv, &w->mu);
        }
        if (w->shutdown) {
            pthread_mutex_unlock(&w->mu);
            break;
        }
        uint32_t marker   = w->job_marker;
        uint32_t frame_id = w->job_frame_id;
        uint8_t  wfm      = w->job_wfm;
        uint64_t t0       = w->job_t0_ns;
        int      dry_run  = w->dry_run;
        int      fb_fd    = w->wait_fb_fd;
        w->has_job = 0;
        pthread_mutex_unlock(&w->mu);

        int rc = 0;
        if (!dry_run && fb_fd >= 0) {
            struct ink_mxcfb_marker_data md;
            md.update_marker = marker;
            md.collision_test = 0u;
            rc = ioctl(fb_fd, INK_MXCFB_WAIT_FOR_UPDATE_COMPLETE, &md);
            if (rc < 0 && (errno == ENOTTY || errno == EINVAL)) {
                uint32_t m_legacy = marker;
                rc = ioctl(fb_fd, INK_MXCFB_WAIT_COMPLETE_PEARL, &m_legacy);
            }
        }
        uint64_t t1 = ink_now_ns();
        uint32_t dur_us = (t1 > t0) ? ns_to_us_nodiv(t1 - t0) : 0u;

        /* Ownership check: notify pipe BEFORE releasing in_flight so main thread NEVER observes
         * in_flight==0 with an empty pipe or stale leftover notification byte (fixes C-01)! */
        pthread_mutex_lock(&w->mu);
        if (!w->shutdown &&
            atomic_load_explicit(&w->in_flight, memory_order_acquire) == 1u &&
            w->active_marker == marker) {
            w->last_done.frame_id = frame_id;
            w->last_done.wfm_used = wfm;
            w->last_done.status   = (rc >= 0) ? (uint8_t)INK_ACK_OK : (uint8_t)INK_ACK_EPDC_ERR;
            w->last_done.epdc_us  = dur_us;
            w->done_ready = 1;
            if (rc >= 0) {
                w->consecutive_timeouts = 0u;
            }
            notify_pipe(w->notify_fd);
            atomic_store_explicit(&w->in_flight, 0u, memory_order_release);
        }
        pthread_mutex_unlock(&w->mu);
    }
    atomic_store_explicit(&w->exited, 1u, memory_order_release);
    worker_release(w);
    return NULL;
}

static int send_update_with_abi(int fb_fd, int abi, uint16_t x0, uint16_t y0,
                                uint16_t w, uint16_t h, uint32_t kern_wfm,
                                uint32_t update_mode, uint32_t marker) {
    if (abi == INK_ABI_REX) {
        struct ink_mxcfb_update_data_rex ud;
        memset(&ud, 0, sizeof(ud));
        ud.update_region.left   = x0;
        ud.update_region.top    = y0;
        ud.update_region.width  = w;
        ud.update_region.height = h;
        ud.waveform_mode = kern_wfm;
        ud.update_mode   = update_mode;
        ud.update_marker = marker;
        ud.temp          = INK_TEMP_USE_AMBIENT;
        ud.hist_bw_waveform_mode   = INK_MXCFB_WF_DU;
        ud.hist_gray_waveform_mode = INK_MXCFB_WF_GC16;
        return ioctl(fb_fd, INK_MXCFB_SEND_UPDATE_REX, &ud);
    }
    if (abi == INK_ABI_ZELDA) {
        struct ink_mxcfb_update_data_zelda ud;
        memset(&ud, 0, sizeof(ud));
        ud.update_region.left   = x0;
        ud.update_region.top    = y0;
        ud.update_region.width  = w;
        ud.update_region.height = h;
        ud.waveform_mode = kern_wfm;
        ud.update_mode   = update_mode;
        ud.update_marker = marker;
        ud.temp          = INK_TEMP_USE_AMBIENT;
        ud.hist_bw_waveform_mode   = INK_MXCFB_WF_DU;
        ud.hist_gray_waveform_mode = INK_MXCFB_WF_GC16;
        return ioctl(fb_fd, INK_MXCFB_SEND_UPDATE_ZELDA, &ud);
    }
    if (abi == INK_ABI_LEGACY) {
        struct ink_mxcfb_update_data_legacy ud;
        memset(&ud, 0, sizeof(ud));
        ud.update_region.left   = x0;
        ud.update_region.top    = y0;
        ud.update_region.width  = w;
        ud.update_region.height = h;
        ud.waveform_mode = kern_wfm;
        ud.update_mode   = update_mode;
        ud.update_marker = marker;
        ud.hist_bw_waveform_mode   = INK_MXCFB_WF_DU;
        ud.hist_gray_waveform_mode = INK_MXCFB_WF_GC16;
        ud.temp          = INK_TEMP_USE_AMBIENT;
        return ioctl(fb_fd, INK_MXCFB_SEND_UPDATE_LEGACY, &ud);
    }
    struct ink_mxcfb_update_data_imx7 ud;
    memset(&ud, 0, sizeof(ud));
    ud.update_region.left   = x0;
    ud.update_region.top    = y0;
    ud.update_region.width  = w;
    ud.update_region.height = h;
    ud.waveform_mode = kern_wfm;
    ud.update_mode   = update_mode;
    ud.update_marker = marker;
    ud.temp          = INK_TEMP_USE_AMBIENT;
    return ioctl(fb_fd, INK_MXCFB_SEND_UPDATE_IMX7, &ud);
}

static int probe_mxcfb_abi(int fb_fd) {
    /* Try PW4 Rex (80B) first, then Zelda (88B), then Legacy (72B), then generic i.MX7 (72B) */
    const int order[4] = { INK_ABI_REX, INK_ABI_ZELDA, INK_ABI_LEGACY, INK_ABI_IMX7 };
    for (int i = 0; i < 4; ++i) {
        int rc = send_update_with_abi(fb_fd, order[i], 0u, 0u, 4u, 4u,
                                      INK_MXCFB_WF_DU, INK_UPDATE_MODE_PARTIAL, 0u);
        if (rc == 0) {
            return order[i];
        }
    }
    return INK_ABI_REX;
}

int ink_epdc_open(ink_epdc_t *e, const char *fb_path, int dry_run) {
    memset(e, 0, sizeof(*e));
    e->fb_fd = -1;
    e->done_pipe[0] = -1;
    e->done_pipe[1] = -1;
    e->dry_run = dry_run;
    e->fb_xres = INKCAST_GRID_W;
    e->fb_yres = INKCAST_GRID_H;
    e->fb_stride = INKCAST_GRID_W;
    e->fb_bpp = 8u;
    e->mxcfb_abi = INK_ABI_REX;
    e->a2_supported = 1;
    e->next_marker = 1u;

    if (pipe2(e->done_pipe, O_NONBLOCK | O_CLOEXEC) != 0) {
        return -errno;
    }

    if (dry_run) {
        e->fb_map_len = (size_t)INKCAST_GRID_W * (size_t)INKCAST_GRID_H;
        e->fb_wc = (uint8_t *)malloc(e->fb_map_len);
        if (!e->fb_wc) {
            close(e->done_pipe[0]); close(e->done_pipe[1]);
            return -ENOMEM;
        }
        memset(e->fb_wc, 0xFF, e->fb_map_len);
    } else {
        const char *path = (fb_path && fb_path[0]) ? fb_path : "/dev/fb0";
        e->fb_fd = open(path, O_RDWR | O_CLOEXEC);
        if (e->fb_fd < 0) {
            int err = -errno;
            close(e->done_pipe[0]); close(e->done_pipe[1]);
            return err;
        }
        struct fb_fix_screeninfo finfo;
        struct fb_var_screeninfo vinfo;
        memset(&finfo, 0, sizeof(finfo));
        memset(&vinfo, 0, sizeof(vinfo));
        if (ioctl(e->fb_fd, FBIOGET_FSCREENINFO, &finfo) < 0 ||
            ioctl(e->fb_fd, FBIOGET_VSCREENINFO, &vinfo) < 0) {
            int err = -errno;
            close(e->fb_fd); e->fb_fd = -1;
            close(e->done_pipe[0]); close(e->done_pipe[1]);
            return err;
        }
        e->fb_stride = finfo.line_length;
        e->fb_bpp = vinfo.bits_per_pixel;
        e->fb_yoffset = vinfo.yoffset;
        e->fb_xres = vinfo.xres;
        e->fb_yres = vinfo.yres;
        e->fb_grayscale = vinfo.grayscale;
        e->fb_inverted = (vinfo.bits_per_pixel == 8u && vinfo.grayscale == INK_GRAYSCALE_8BIT_INV) ? 1 : 0;
        if (e->fb_bpp != 8u || e->fb_stride < INKCAST_GRID_W ||
            e->fb_xres < INKCAST_GRID_W || e->fb_yres < INKCAST_GRID_H ||
            (uint64_t)e->fb_stride * ((uint64_t)e->fb_yoffset + (uint64_t)INKCAST_GRID_H) > (uint64_t)finfo.smem_len) {
            close(e->fb_fd); e->fb_fd = -1;
            close(e->done_pipe[0]); close(e->done_pipe[1]);
            return -ENOTSUP;
        }
        void *p = mmap(NULL, finfo.smem_len, PROT_WRITE, MAP_SHARED, e->fb_fd, 0);
        if (p == MAP_FAILED) {
            int err = -errno;
            close(e->fb_fd); e->fb_fd = -1;
            close(e->done_pipe[0]); close(e->done_pipe[1]);
            return err;
        }
        e->fb_wc = (uint8_t *)p;
        e->fb_map_len = finfo.smem_len;

        uint32_t wt = 0u;
        if (ioctl(e->fb_fd, INK_MXCFB_GET_WAVEFORM_TYPE, &wt) == 0) {
            e->waveform_type = wt;
        }
        int32_t orig_pd = 0;
        if (ioctl(e->fb_fd, INK_MXCFB_GET_PWRDOWN_DELAY, &orig_pd) == 0) {
            e->pwrdown_orig = orig_pd;
            e->pwrdown_saved = 1;
            int32_t fast_pd = 5000;
            (void)ioctl(e->fb_fd, INK_MXCFB_SET_PWRDOWN_DELAY, &fast_pd);
        }
        e->mxcfb_abi = probe_mxcfb_abi(e->fb_fd);
        fprintf(stderr, "inkcast-epdc: opened %s %ux%u stride=%u bpp=%u yoff=%u gray=%u inv=%d abi=%d wfm_type=%u\n",
                path, e->fb_xres, e->fb_yres, e->fb_stride, e->fb_bpp, e->fb_yoffset,
                e->fb_grayscale, e->fb_inverted, e->mxcfb_abi, e->waveform_type);
        fflush(stderr);
    }

    ink_epdc_worker_t *w = (ink_epdc_worker_t *)calloc(1u, sizeof(*w));
    if (!w) {
        ink_epdc_close(e);
        return -ENOMEM;
    }
    pthread_mutex_init(&w->mu, NULL);
    pthread_cond_init(&w->cv, NULL);
    w->refs = 2;
    w->dry_run = e->dry_run;
    w->wait_fb_fd = (!e->dry_run && e->fb_fd >= 0) ? fcntl(e->fb_fd, F_DUPFD_CLOEXEC, 0) : -1;
    w->notify_fd = fcntl(e->done_pipe[1], F_DUPFD_CLOEXEC, 0);
    if (w->notify_fd < 0 || (!e->dry_run && e->fb_fd >= 0 && w->wait_fb_fd < 0)) {
        w->refs = 1;
        worker_release(w);
        ink_epdc_close(e);
        return -errno;
    }
    atomic_store_explicit(&w->in_flight, 0u, memory_order_relaxed);
    atomic_store_explicit(&w->exited, 0u, memory_order_relaxed);
    e->wctx = w;
    atomic_store_explicit(&e->wait_exited, 0u, memory_order_relaxed);

    int rc = pthread_create(&e->wait_tid, NULL, wait_thread_fn, w);
    if (rc != 0) {
        w->refs = 1;
        worker_release(w);
        e->wctx = NULL;
        ink_epdc_close(e);
        return -rc;
    }
    e->wait_started = 1;
    return 0;
}

void ink_epdc_close(ink_epdc_t *e) {
    if (!e) return;
    if (e->wait_started && e->wctx) {
        ink_epdc_worker_t *w = e->wctx;
        pthread_mutex_lock(&w->mu);
        w->shutdown = 1;
        pthread_cond_signal(&w->cv);
        pthread_mutex_unlock(&w->mu);

        if (e->wait_wedged) {
            for (int i = 0; i < 20; ++i) {
                if (atomic_load_explicit(&w->exited, memory_order_acquire) != 0u) break;
                usleep(10000);
            }
            if (atomic_load_explicit(&w->exited, memory_order_acquire) != 0u) {
                pthread_join(e->wait_tid, NULL);
                atomic_store_explicit(&e->wait_exited, 1u, memory_order_release);
            } else {
                pthread_detach(e->wait_tid);
            }
        } else {
            pthread_join(e->wait_tid, NULL);
            atomic_store_explicit(&e->wait_exited, 1u, memory_order_release);
        }
        worker_release(w);
        e->wctx = NULL;
        e->wait_started = 0;
    }
    if (e->dry_run) {
        free(e->fb_wc);
        e->fb_wc = NULL;
    } else {
        if (e->fb_fd >= 0) {
            if (e->pwrdown_saved) {
                (void)ioctl(e->fb_fd, INK_MXCFB_SET_PWRDOWN_DELAY, &e->pwrdown_orig);
                e->pwrdown_saved = 0;
            }
            if (e->fb_wc && e->fb_map_len > 0u) {
                munmap(e->fb_wc, e->fb_map_len);
                e->fb_wc = NULL;
            }
            close(e->fb_fd);
            e->fb_fd = -1;
        }
    }
    if (e->done_pipe[0] >= 0) { close(e->done_pipe[0]); e->done_pipe[0] = -1; }
    if (e->done_pipe[1] >= 0) { close(e->done_pipe[1]); e->done_pipe[1] = -1; }
}

int ink_epdc_is_busy(const ink_epdc_t *e) {
    if (!e || !e->wctx) return 0;
    return atomic_load_explicit(&e->wctx->in_flight, memory_order_acquire) != 0u;
}

static void blit_rect_wc_nosync(ink_epdc_t *e, const uint8_t *shadow_y8,
                                uint16_t x0, uint16_t y0, uint16_t w, uint16_t h) {
    if (!e->fb_inverted) {
        for (uint16_t r = 0u; r < h; ++r) {
            uint8_t *dst = e->fb_wc + (size_t)(e->fb_yoffset + y0 + r) * (size_t)e->fb_stride + (size_t)x0;
            const uint8_t *src = shadow_y8 + (size_t)(y0 + r) * (size_t)INKCAST_GRID_W + (size_t)x0;
            memcpy(dst, src, (size_t)w);
        }
    } else {
        /* PW4 GRAYSCALE_8BIT_INVERTED: 0x00=white, 0xFF=black -> invert without reading WC fb */
        for (uint16_t r = 0u; r < h; ++r) {
            uint8_t *dst = e->fb_wc + (size_t)(e->fb_yoffset + y0 + r) * (size_t)e->fb_stride + (size_t)x0;
            const uint8_t *src = shadow_y8 + (size_t)(y0 + r) * (size_t)INKCAST_GRID_W + (size_t)x0;
            for (uint16_t c = 0u; c < w; ++c) {
                dst[c] = (uint8_t)(src[c] ^ 0xFFu);
            }
        }
    }
}

/* Tile-aware WC blit: coalesces contiguous dirty tiles per 32px row into wide memcpy spans,
 * skipping unchanged white paper tiles completely (zero division, 50%-97% less WC bus traffic!). */
static void blit_dirty_tiles_wc(ink_epdc_t *e, const uint8_t *shadow_y8,
                                const ink_tile_mask_t *dirty) {
    uint16_t row_base_idx = 0u;
    uint16_t ry0 = 0u;
    for (uint16_t ty = 0u; ty < INKCAST_GRID_TILES_Y;
         ++ty, row_base_idx = (uint16_t)(row_base_idx + INKCAST_GRID_TILES_X),
         ry0 = (uint16_t)(ry0 + INKCAST_TILE_SIZE)) {
        uint16_t rh = (uint16_t)(INKCAST_GRID_H - ry0);
        if (rh > INKCAST_TILE_SIZE) rh = INKCAST_TILE_SIZE;

        uint16_t tx = 0u;
        while (tx < INKCAST_GRID_TILES_X) {
            uint16_t tidx = (uint16_t)(row_base_idx + tx);
            if (((dirty->bits[tidx >> 6] >> (tidx & 63u)) & 1ULL) == 0ULL) {
                tx++;
                continue;
            }
            uint16_t span_start = tx;
            tx++;
            while (tx < INKCAST_GRID_TILES_X) {
                uint16_t ntidx = (uint16_t)(row_base_idx + tx);
                if (((dirty->bits[ntidx >> 6] >> (ntidx & 63u)) & 1ULL) == 0ULL) {
                    break;
                }
                tx++;
            }
            uint16_t rx0 = (uint16_t)(span_start << 5);
            uint16_t rx1 = (uint16_t)(tx << 5);
            if (rx1 > INKCAST_GRID_W) rx1 = INKCAST_GRID_W;
            blit_rect_wc_nosync(e, shadow_y8, rx0, ry0, (uint16_t)(rx1 - rx0), rh);
        }
    }
    /* Ensure Write-Combining store buffer drains before MXCFB_SEND_UPDATE */
    __sync_synchronize();
}

static void blit_rect_wc(ink_epdc_t *e, const uint8_t *shadow_y8,
                         uint16_t x0, uint16_t y0, uint16_t w, uint16_t h) {
    blit_rect_wc_nosync(e, shadow_y8, x0, y0, w, h);
    /* Ensure Write-Combining store buffer drains before MXCFB_SEND_UPDATE */
    __sync_synchronize();
}

static uint32_t map_kernel_wfm(const ink_epdc_t *e, uint8_t proto_wfm) {
    uint8_t w = proto_wfm;
    if (w == INK_MXCFB_WF_A2 && !e->a2_supported) w = INK_MXCFB_WF_DU;
    if (w == INK_MXCFB_WF_GLR16 && e->waveform_type == 1u) w = INK_MXCFB_WF_GL16;

    /* PW4 (Rex) & Oasis 2/3 (Zelda) use the Zelda kernel waveform table:
     * DU=1, GC16=2, GL16=3, GLR16=4, A2=6, DU4=7 */
    if (e->mxcfb_abi == INK_ABI_REX || e->mxcfb_abi == INK_ABI_ZELDA) {
        switch (w) {
        case INK_MXCFB_WF_DU:    return 1u;
        case INK_MXCFB_WF_GC16:  return 2u;
        case INK_MXCFB_WF_GL16:  return 3u;
        case INK_MXCFB_WF_GLR16: return 4u;
        case INK_MXCFB_WF_A2:    return 6u;
        case INK_MXCFB_WF_DU4:   return 7u;
        default:                 return 7u;
        }
    }
    return (uint32_t)w;
}

int ink_epdc_submit(ink_epdc_t *e, const uint8_t *shadow_y8,
                    uint16_t x0, uint16_t y0, uint16_t w, uint16_t h,
                    uint8_t wfm, uint32_t frame_id, int full_flash) {
    return ink_epdc_submit_tiles(e, shadow_y8, NULL, x0, y0, w, h, wfm, frame_id, full_flash);
}

int ink_epdc_submit_tiles(ink_epdc_t *e, const uint8_t *shadow_y8,
                          const ink_tile_mask_t *dirty_mask,
                          uint16_t x0, uint16_t y0, uint16_t w, uint16_t h,
                          uint8_t wfm, uint32_t frame_id, int full_flash) {
    if (!e || !e->fb_wc || !shadow_y8 || w == 0u || h == 0u) return -EINVAL;
    if ((uint32_t)x0 + w > INKCAST_GRID_W || (uint32_t)y0 + h > INKCAST_GRID_H) return -EINVAL;
    /* Strict write barrier: NEVER touch /dev/fb0 while an update is in flight */
    if (ink_epdc_is_busy(e)) return -EBUSY;

    if (dirty_mask != NULL && dirty_mask->count > 0u &&
        dirty_mask->count < (INKCAST_GRID_TILE_COUNT - 128u)) {
        blit_dirty_tiles_wc(e, shadow_y8, dirty_mask);
    } else {
        blit_rect_wc(e, shadow_y8, x0, y0, w, h);
    }

    uint32_t marker = e->next_marker++;
    if (marker == 0u) marker = e->next_marker++;
    uint32_t kern_wfm = map_kernel_wfm(e, wfm);
    uint32_t update_mode = (full_flash || wfm == INK_MXCFB_WF_GC16)
                               ? INK_UPDATE_MODE_FULL
                               : INK_UPDATE_MODE_PARTIAL;
    uint64_t t0 = ink_now_ns();

    if (!e->dry_run) {
        int rc = send_update_with_abi(e->fb_fd, e->mxcfb_abi, x0, y0, w, h,
                                      kern_wfm, update_mode, marker);
        if (rc < 0 && wfm == INK_MXCFB_WF_A2 && errno == EINVAL) {
            e->a2_supported = 0;
            wfm = INK_MXCFB_WF_DU;
            kern_wfm = map_kernel_wfm(e, wfm);
            rc = send_update_with_abi(e->fb_fd, e->mxcfb_abi, x0, y0, w, h,
                                      kern_wfm, update_mode, marker);
        }
        if (rc < 0) {
            int err = -errno;
            fprintf(stderr, "inkcast-epdc: SEND_UPDATE failed abi=%d wfm=%u(kern=%u) rect=%ux%u+%u+%u err=%d\n",
                    e->mxcfb_abi, (unsigned)wfm, (unsigned)kern_wfm, w, h, x0, y0, err);
            fflush(stderr);
            return err;
        }
    }

    ink_epdc_worker_t *wctx = e->wctx;
    if (!wctx) return -EINVAL;
    pthread_mutex_lock(&wctx->mu);
    wctx->active_marker    = marker;
    wctx->active_frame_id  = frame_id;
    wctx->active_wfm       = wfm;
    wctx->active_submit_ns = t0;
    wctx->job_marker       = marker;
    wctx->job_frame_id     = frame_id;
    wctx->job_wfm          = wfm;
    wctx->job_t0_ns        = t0;
    wctx->done_ready       = 0;
    wctx->has_job          = 1;
    atomic_store_explicit(&wctx->in_flight, 1u, memory_order_release);
    pthread_cond_signal(&wctx->cv);
    pthread_mutex_unlock(&wctx->mu);
    return 0;
}

int ink_epdc_poll_done(ink_epdc_t *e, ink_epdc_done_t *out) {
    if (!e || !e->wctx) return 0;
    uint8_t drain[16];
    ssize_t n = read(e->done_pipe[0], drain, sizeof(drain));
    (void)n;
    ink_epdc_worker_t *w = e->wctx;
    pthread_mutex_lock(&w->mu);
    if (!w->done_ready) {
        pthread_mutex_unlock(&w->mu);
        return 0;
    }
    w->done_ready = 0;
    e->last_done = w->last_done;
    if (out) *out = w->last_done;
    pthread_mutex_unlock(&w->mu);
    return 1;
}

int ink_epdc_check_timeout(ink_epdc_t *e, ink_epdc_done_t *out_err) {
    if (!e || !e->wctx || !ink_epdc_is_busy(e)) return 0;
    uint64_t now = ink_now_ns();
    ink_epdc_worker_t *w = e->wctx;
    pthread_mutex_lock(&w->mu);
    if (atomic_load_explicit(&w->in_flight, memory_order_acquire) == 0u) {
        pthread_mutex_unlock(&w->mu);
        return 0;
    }
    uint64_t elapsed_ns = (now > w->active_submit_ns) ? (now - w->active_submit_ns) : 0ULL;
    if (elapsed_ns < (uint64_t)INK_EPDC_TIMEOUT_MS * 1000000ULL) {
        pthread_mutex_unlock(&w->mu);
        return 0;
    }
    /* Invalidate active_marker so any late WAIT_COMPLETE from worker is discarded */
    w->active_marker = 0u;
    w->consecutive_timeouts++;
    if (out_err) {
        out_err->frame_id = w->active_frame_id;
        out_err->status   = (uint8_t)INK_ACK_EPDC_ERR;
        out_err->wfm_used = w->active_wfm;
        out_err->epdc_us  = ns_to_us_nodiv(elapsed_ns);
    }
    uint32_t streak = w->consecutive_timeouts;
    if (streak >= 2u) {
        e->wait_wedged = 1;
    }
    atomic_store_explicit(&w->in_flight, 0u, memory_order_release);
    pthread_mutex_unlock(&w->mu);
    return (streak >= 2u) ? 2 : 1;
}

int ink_epdc_probe_single_refresh(ink_epdc_t *e, const uint8_t *shadow_y8,
                                  uint16_t x0, uint16_t y0, uint16_t w, uint16_t h,
                                  uint8_t wfm, int full_flash, uint32_t *out_us) {
    int rc = ink_epdc_submit(e, shadow_y8, x0, y0, w, h, wfm, 0u, full_flash);
    if (rc < 0) return rc;
    uint64_t deadline = ink_now_ns() + (uint64_t)INK_EPDC_TIMEOUT_MS * 1000000ULL;
    for (;;) {
        ink_epdc_done_t done;
        if (ink_epdc_poll_done(e, &done)) {
            if (out_us) *out_us = done.epdc_us;
            return (done.status == INK_ACK_OK) ? 0 : -EIO;
        }
        uint64_t now = ink_now_ns();
        if (now >= deadline) {
            ink_epdc_check_timeout(e, &done);
            return -ETIMEDOUT;
        }
        uint64_t rem_us = ns_to_us_nodiv(deadline - now);
        int wait_ms = (int)((rem_us * 4294967ULL) >> 32);
        if (wait_ms < 1) wait_ms = 1;
        if (wait_ms > 50) wait_ms = 50;
        struct pollfd pfd = { .fd = e->done_pipe[0], .events = POLLIN, .revents = 0 };
        (void)poll(&pfd, 1, wait_ms);
    }
}
