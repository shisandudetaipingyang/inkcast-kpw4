#define _GNU_SOURCE
#include "epdc.h"
#include "../../proto/inkcast_proto.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/fb.h>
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

struct ink_mxcfb_update_data {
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

#define INK_MXCFB_SEND_UPDATE              _IOW('F', 0x2E, struct ink_mxcfb_update_data)
#define INK_MXCFB_WAIT_FOR_UPDATE_COMPLETE _IOWR('F', 0x2F, struct ink_mxcfb_marker_data)
#define INK_MXCFB_SET_PWRDOWN_DELAY        _IOW('F', 0x30, int32_t)
#define INK_MXCFB_GET_PWRDOWN_DELAY        _IOR('F', 0x31, int32_t)
#define INK_MXCFB_GET_WAVEFORM_TYPE        _IOR('F', 0x39, uint32_t)

#define INK_UPDATE_MODE_PARTIAL 0u
#define INK_UPDATE_MODE_FULL    1u
#define INK_TEMP_USE_AMBIENT    0x1000

uint64_t ink_now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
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

static void *wait_thread_fn(void *arg) {
    ink_epdc_t *e = (ink_epdc_t *)arg;
    for (;;) {
        pthread_mutex_lock(&e->mu);
        while (!e->wait_has_job && !e->wait_shutdown) {
            pthread_cond_wait(&e->cv, &e->mu);
        }
        if (e->wait_shutdown) {
            pthread_mutex_unlock(&e->mu);
            break;
        }
        uint32_t marker   = e->job_marker;
        uint32_t frame_id = e->job_frame_id;
        uint8_t  wfm      = e->job_wfm;
        uint64_t t0       = e->job_t0_ns;
        e->wait_has_job = 0;
        pthread_mutex_unlock(&e->mu);

        int rc = 0;
        if (!e->dry_run && e->fb_fd >= 0) {
            struct ink_mxcfb_marker_data md;
            md.update_marker = marker;
            md.collision_test = 0u;
            rc = ioctl(e->fb_fd, INK_MXCFB_WAIT_FOR_UPDATE_COMPLETE, &md);
        }
        uint64_t t1 = ink_now_ns();
        uint32_t dur_us = (t1 > t0) ? ns_to_us_nodiv(t1 - t0) : 0u;

        /* Ownership check: ignore stale completion if watchdog already timed out this marker */
        pthread_mutex_lock(&e->mu);
        if (atomic_load_explicit(&e->in_flight, memory_order_acquire) == 1u &&
            e->active_marker == marker) {
            e->last_done.frame_id = frame_id;
            e->last_done.wfm_used = wfm;
            e->last_done.status   = (rc == 0) ? (uint8_t)INK_ACK_OK : (uint8_t)INK_ACK_EPDC_ERR;
            e->last_done.epdc_us  = dur_us;
            if (rc == 0) {
                e->consecutive_timeouts = 0u;
            }
            atomic_store_explicit(&e->in_flight, 0u, memory_order_release);
            notify_pipe(e->done_pipe[1]);
        }
        pthread_mutex_unlock(&e->mu);
    }
    return NULL;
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
        if (e->fb_bpp != 8u || e->fb_stride < INKCAST_GRID_W ||
            e->fb_xres < INKCAST_GRID_W || e->fb_yres < INKCAST_GRID_H ||
            (uint64_t)e->fb_stride * (uint64_t)(e->fb_yoffset + INKCAST_GRID_H) > (uint64_t)finfo.smem_len) {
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
    }

    pthread_mutex_init(&e->mu, NULL);
    pthread_cond_init(&e->cv, NULL);
    int rc = pthread_create(&e->wait_tid, NULL, wait_thread_fn, e);
    if (rc != 0) {
        ink_epdc_close(e);
        return -rc;
    }
    e->wait_started = 1;
    return 0;
}

void ink_epdc_close(ink_epdc_t *e) {
    if (!e) return;
    if (e->wait_started) {
        pthread_mutex_lock(&e->mu);
        e->wait_shutdown = 1;
        pthread_cond_signal(&e->cv);
        pthread_mutex_unlock(&e->mu);
        pthread_join(e->wait_tid, NULL);
        pthread_cond_destroy(&e->cv);
        pthread_mutex_destroy(&e->mu);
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
    return atomic_load_explicit(&e->in_flight, memory_order_acquire) != 0u;
}

static void blit_rect_wc(ink_epdc_t *e, const uint8_t *shadow_y8,
                         uint16_t x0, uint16_t y0, uint16_t w, uint16_t h) {
    for (uint16_t r = 0u; r < h; ++r) {
        uint8_t *dst = e->fb_wc + (size_t)(e->fb_yoffset + y0 + r) * (size_t)e->fb_stride + (size_t)x0;
        const uint8_t *src = shadow_y8 + (size_t)(y0 + r) * (size_t)INKCAST_GRID_W + (size_t)x0;
        memcpy(dst, src, (size_t)w);
    }
    /* Ensure Write-Combining store buffer drains before MXCFB_SEND_UPDATE */
    __sync_synchronize();
}

static uint32_t sanitize_wfm(ink_epdc_t *e, uint8_t wfm) {
    if (wfm == INK_MXCFB_WF_A2 && !e->a2_supported) return INK_MXCFB_WF_DU;
    if (wfm == INK_MXCFB_WF_GLR16 && e->waveform_type == 1u) return INK_MXCFB_WF_GL16;
    return (uint32_t)wfm;
}

int ink_epdc_submit(ink_epdc_t *e, const uint8_t *shadow_y8,
                    uint16_t x0, uint16_t y0, uint16_t w, uint16_t h,
                    uint8_t wfm, uint32_t frame_id, int full_flash) {
    if (!e || !shadow_y8 || w == 0u || h == 0u) return -EINVAL;
    if ((uint32_t)x0 + w > INKCAST_GRID_W || (uint32_t)y0 + h > INKCAST_GRID_H) return -EINVAL;
    /* Strict write barrier: NEVER touch /dev/fb0 while an update is in flight */
    if (ink_epdc_is_busy(e)) return -EBUSY;

    blit_rect_wc(e, shadow_y8, x0, y0, w, h);

    uint32_t marker = e->next_marker++;
    if (marker == 0u) marker = e->next_marker++;
    uint32_t eff_wfm = sanitize_wfm(e, wfm);
    uint64_t t0 = ink_now_ns();

    if (!e->dry_run) {
        struct ink_mxcfb_update_data ud;
        memset(&ud, 0, sizeof(ud));
        ud.update_region.left   = x0;
        ud.update_region.top    = y0;
        ud.update_region.width  = w;
        ud.update_region.height = h;
        ud.waveform_mode = eff_wfm;
        ud.update_mode   = (full_flash || eff_wfm == INK_MXCFB_WF_GC16)
                               ? INK_UPDATE_MODE_FULL
                               : INK_UPDATE_MODE_PARTIAL;
        ud.update_marker = marker;
        ud.temp          = INK_TEMP_USE_AMBIENT;
        int rc = ioctl(e->fb_fd, INK_MXCFB_SEND_UPDATE, &ud);
        if (rc < 0 && eff_wfm == INK_MXCFB_WF_A2 && errno == EINVAL) {
            e->a2_supported = 0;
            eff_wfm = INK_MXCFB_WF_DU;
            ud.waveform_mode = eff_wfm;
            rc = ioctl(e->fb_fd, INK_MXCFB_SEND_UPDATE, &ud);
        }
        if (rc < 0) return -errno;
    }

    pthread_mutex_lock(&e->mu);
    e->active_marker    = marker;
    e->active_frame_id  = frame_id;
    e->active_wfm       = (uint8_t)eff_wfm;
    e->active_submit_ns = t0;
    e->job_marker       = marker;
    e->job_frame_id     = frame_id;
    e->job_wfm          = (uint8_t)eff_wfm;
    e->job_t0_ns        = t0;
    e->wait_has_job     = 1;
    atomic_store_explicit(&e->in_flight, 1u, memory_order_release);
    pthread_cond_signal(&e->cv);
    pthread_mutex_unlock(&e->mu);
    return 0;
}

int ink_epdc_poll_done(ink_epdc_t *e, ink_epdc_done_t *out) {
    uint8_t drain[16];
    ssize_t n = read(e->done_pipe[0], drain, sizeof(drain));
    if (n <= 0) return 0;
    pthread_mutex_lock(&e->mu);
    if (out) *out = e->last_done;
    pthread_mutex_unlock(&e->mu);
    return 1;
}

int ink_epdc_check_timeout(ink_epdc_t *e, ink_epdc_done_t *out_err) {
    if (!ink_epdc_is_busy(e)) return 0;
    uint64_t now = ink_now_ns();
    pthread_mutex_lock(&e->mu);
    if (atomic_load_explicit(&e->in_flight, memory_order_acquire) == 0u) {
        pthread_mutex_unlock(&e->mu);
        return 0;
    }
    uint64_t elapsed_ns = (now > e->active_submit_ns) ? (now - e->active_submit_ns) : 0ULL;
    if (elapsed_ns < (uint64_t)INK_EPDC_TIMEOUT_MS * 1000000ULL) {
        pthread_mutex_unlock(&e->mu);
        return 0;
    }
    /* Invalidate active_marker so any late WAIT_COMPLETE from worker is discarded */
    e->active_marker = 0u;
    e->consecutive_timeouts++;
    if (out_err) {
        out_err->frame_id = e->active_frame_id;
        out_err->status   = (uint8_t)INK_ACK_EPDC_ERR;
        out_err->wfm_used = e->active_wfm;
        out_err->epdc_us  = ns_to_us_nodiv(elapsed_ns);
    }
    uint32_t streak = e->consecutive_timeouts;
    atomic_store_explicit(&e->in_flight, 0u, memory_order_release);
    pthread_mutex_unlock(&e->mu);
    return (streak >= 2u) ? 2 : 1;
}

int ink_epdc_probe_single_refresh(ink_epdc_t *e, const uint8_t *shadow_y8,
                                  uint16_t x0, uint16_t y0, uint16_t w, uint16_t h,
                                  uint8_t wfm, int full_flash, uint32_t *out_us) {
    int rc = ink_epdc_submit(e, shadow_y8, x0, y0, w, h, wfm, 0u, full_flash);
    if (rc < 0) return rc;
    uint64_t deadline = ink_now_ns() + (uint64_t)INK_EPDC_TIMEOUT_MS * 1000000ULL;
    while (ink_epdc_is_busy(e)) {
        ink_epdc_done_t done;
        if (ink_epdc_poll_done(e, &done)) {
            if (out_us) *out_us = done.epdc_us;
            return (done.status == INK_ACK_OK) ? 0 : -EIO;
        }
        if (ink_now_ns() >= deadline) {
            ink_epdc_check_timeout(e, &done);
            return -ETIMEDOUT;
        }
        usleep(1000);
    }
    ink_epdc_done_t done;
    if (ink_epdc_poll_done(e, &done)) {
        if (out_us) *out_us = done.epdc_us;
        return (done.status == INK_ACK_OK) ? 0 : -EIO;
    }
    if (out_us) *out_us = e->last_done.epdc_us;
    return 0;
}
