/* kpw4-probe: Repeatable KPW4 hardware & EPDC ABI diagnostic tool (IDIV_COUNT=0).
 * Probes /dev/fb0 geometry, mxc_epdc_fb waveform type & pwrdown delay,
 * performs a single 128x128 checkerboard dirty-rect refresh (unless --readonly),
 * and enumerates /dev/input/event* touch & key devices without grabbing power key. */
#define _GNU_SOURCE
#include "epdc.h"
#include "touch.h"
#include "../../proto/inkcast_proto.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/fb.h>
#include <linux/input.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

static void print_json_escaped(const char *s) {
    for (const unsigned char *p = (const unsigned char *)s; *p; ++p) {
        if (*p == '"' || *p == '\\') {
            putchar('\\');
            putchar((int)*p);
        } else if (*p >= 0x20u) {
            putchar((int)*p);
        }
    }
}

static void probe_input_devices(void) {
    DIR *d = opendir("/dev/input");
    if (!d) {
        printf("  \"input_devices\": [],\n");
        return;
    }
    printf("  \"input_devices\": [\n");
    struct dirent *de;
    int first = 1;
    while ((de = readdir(d)) != NULL) {
        if (strncmp(de->d_name, "event", 5u) != 0) continue;
        char path[128];
        snprintf(path, sizeof(path), "/dev/input/%.64s", de->d_name);
        int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
        if (fd < 0) continue;
        char name[128] = "unknown";
        (void)ioctl(fd, EVIOCGNAME(sizeof(name) - 1u), name);
        uint8_t ev_bits[(EV_MAX + 7) / 8];
        uint8_t abs_bits[(ABS_MAX + 7) / 8];
        memset(ev_bits, 0, sizeof(ev_bits));
        memset(abs_bits, 0, sizeof(abs_bits));
        (void)ioctl(fd, EVIOCGBIT(0, sizeof(ev_bits)), ev_bits);
        int has_abs = (ev_bits[EV_ABS >> 3] >> (EV_ABS & 7)) & 1;
        int has_key = (ev_bits[EV_KEY >> 3] >> (EV_KEY & 7)) & 1;
        struct input_absinfo aix = {0}, aiy = {0};
        const char *proto = "keys";
        if (has_abs && ioctl(fd, EVIOCGBIT(EV_ABS, sizeof(abs_bits)), abs_bits) >= 0) {
            if (((abs_bits[ABS_MT_SLOT >> 3] >> (ABS_MT_SLOT & 7)) & 1) &&
                ((abs_bits[ABS_MT_POSITION_X >> 3] >> (ABS_MT_POSITION_X & 7)) & 1)) {
                proto = "MT-B";
                (void)ioctl(fd, EVIOCGABS(ABS_MT_POSITION_X), &aix);
                (void)ioctl(fd, EVIOCGABS(ABS_MT_POSITION_Y), &aiy);
            } else if ((abs_bits[ABS_MT_POSITION_X >> 3] >> (ABS_MT_POSITION_X & 7)) & 1) {
                proto = "MT-A";
                (void)ioctl(fd, EVIOCGABS(ABS_MT_POSITION_X), &aix);
                (void)ioctl(fd, EVIOCGABS(ABS_MT_POSITION_Y), &aiy);
            } else if ((abs_bits[ABS_X >> 3] >> (ABS_X & 7)) & 1) {
                proto = "ABS-SINGLE";
                (void)ioctl(fd, EVIOCGABS(ABS_X), &aix);
                (void)ioctl(fd, EVIOCGABS(ABS_Y), &aiy);
            }
        }
        printf("%s    {\"path\": \"%s\", \"name\": \"", first ? "" : ",\n", path);
        print_json_escaped(name);
        printf("\", \"proto\": \"%s\", \"has_key\": %d, \"x_range\": [%d, %d], \"y_range\": [%d, %d]}",
               proto, has_key, aix.minimum, aix.maximum, aiy.minimum, aiy.maximum);
        first = 0;
        close(fd);
    }
    closedir(d);
    printf("\n  ],\n");
}

int main(int argc, char **argv) {
    int dry_run = 0;
    int do_refresh = 1;
    const char *fb_path = "/dev/fb0";

    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--dry-run") == 0) dry_run = 1;
        else if (strcmp(argv[i], "--readonly") == 0) do_refresh = 0;
        else if (strcmp(argv[i], "--fb") == 0 && i + 1 < argc) fb_path = argv[++i];
    }

    printf("{\n");
    printf("  \"tool\": \"kpw4-probe\",\n");
    printf("  \"dry_run\": %s,\n", dry_run ? "true" : "false");

    probe_input_devices();

    ink_epdc_t epdc;
    int rc = ink_epdc_open(&epdc, fb_path, dry_run);
    if (rc < 0) {
        printf("  \"epdc_open_rc\": %d,\n", rc);
        printf("  \"status\": \"EPDC_OPEN_FAILED\"\n}\n");
        return 1;
    }

    printf("  \"fb\": {\"xres\": %u, \"yres\": %u, \"bpp\": %u, \"stride\": %u, \"yoffset\": %u, \"map_len\": %zu, \"waveform_type\": %u, \"pwrdown_orig_ms\": %d},\n",
           epdc.fb_xres, epdc.fb_yres, epdc.fb_bpp, epdc.fb_stride,
           epdc.fb_yoffset, epdc.fb_map_len, epdc.waveform_type, epdc.pwrdown_orig);

    if (do_refresh) {
        size_t frame_sz = (size_t)INKCAST_GRID_W * (size_t)INKCAST_GRID_H;
        uint8_t *shadow = (uint8_t *)malloc(frame_sz);
        if (!shadow) {
            ink_epdc_close(&epdc);
            return 2;
        }
        memset(shadow, 0xFF, frame_sz);
        /* Draw 128x128 16px checkerboard at (64, 64) to verify polarity (0x00=black, 0xFF=white) */
        for (uint16_t y = 64u; y < 192u; ++y) {
            for (uint16_t x = 64u; x < 192u; ++x) {
                uint8_t v = (((x >> 4) ^ (y >> 4)) & 1u) ? 0x00u : 0xFFu;
                shadow[(size_t)y * INKCAST_GRID_W + x] = v;
            }
        }
        uint32_t du_us = 0u, du4_us = 0u, gl16_us = 0u;
        int r_du   = ink_epdc_probe_single_refresh(&epdc, shadow, 64u, 64u, 128u, 128u, INK_MXCFB_WF_DU, 0, &du_us);
        int r_du4  = ink_epdc_probe_single_refresh(&epdc, shadow, 64u, 64u, 128u, 128u, INK_MXCFB_WF_DU4, 0, &du4_us);
        int r_gl16 = ink_epdc_probe_single_refresh(&epdc, shadow, 64u, 64u, 128u, 128u, INK_MXCFB_WF_GL16, 0, &gl16_us);
        printf("  \"refresh_tests\": {\n");
        printf("    \"du\":   {\"rc\": %d, \"us\": %u},\n", r_du, du_us);
        printf("    \"du4\":  {\"rc\": %d, \"us\": %u},\n", r_du4, du4_us);
        printf("    \"gl16\": {\"rc\": %d, \"us\": %u}\n", r_gl16, gl16_us);
        printf("  },\n");
        free(shadow);
    }

    ink_epdc_close(&epdc);
    printf("  \"status\": \"OK\"\n}\n");
    return 0;
}
