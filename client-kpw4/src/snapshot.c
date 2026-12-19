#define _GNU_SOURCE
#include "snapshot.h"
#include "../../proto/inkcast_proto.h"

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define SNAP_MAGIC 0x504E5349u /* "ISNP" */
#define SNAP_VER   1u
#define SNAP_HDR   24u

static uint32_t g_crc_tbl[256];
static int g_crc_ready = 0;

static void crc32_init(void) {
    if (g_crc_ready) return;
    for (uint32_t i = 0u; i < 256u; ++i) {
        uint32_t c = i;
        for (int k = 0; k < 8; ++k) {
            c = (c & 1u) ? (0xEDB88320u ^ (c >> 1)) : (c >> 1);
        }
        g_crc_tbl[i] = c;
    }
    g_crc_ready = 1;
}

uint32_t ink_crc32(const uint8_t *data, size_t len) {
    crc32_init();
    uint32_t c = 0xFFFFFFFFu;
    for (size_t i = 0u; i < len; ++i) {
        c = g_crc_tbl[(c ^ data[i]) & 0xFFu] ^ (c >> 8);
    }
    return c ^ 0xFFFFFFFFu;
}

/* PackBits RLE: 0..127 -> (n+1) literals; 128..255 -> (n-125) run of next byte */
static size_t rle_encode(const uint8_t *src, size_t len, uint8_t *dst, size_t cap) {
    size_t i = 0u, op = 0u;
    while (i < len) {
        size_t run = 1u;
        while (i + run < len && run < 130u && src[i + run] == src[i]) {
            run++;
        }
        if (run >= 3u) {
            if (op + 2u > cap) return 0u;
            dst[op++] = (uint8_t)(run + 125u);
            dst[op++] = src[i];
            i += run;
        } else {
            size_t start = i;
            size_t lit = 0u;
            while (i < len && lit < 128u) {
                if (i + 2u < len && src[i] == src[i + 1u] && src[i] == src[i + 2u]) break;
                i++;
                lit++;
            }
            if (op + 1u + lit > cap) return 0u;
            dst[op++] = (uint8_t)(lit - 1u);
            memcpy(dst + op, src + start, lit);
            op += lit;
        }
    }
    return op;
}

static int rle_decode(const uint8_t *src, size_t src_len, uint8_t *dst, size_t expected_len) {
    size_t ip = 0u, op = 0u;
    while (ip < src_len) {
        uint8_t ctrl = src[ip++];
        if (ctrl <= 127u) {
            size_t n = (size_t)ctrl + 1u;
            if (n > src_len - ip || n > expected_len - op) return -1;
            memcpy(dst + op, src + ip, n);
            ip += n;
            op += n;
        } else {
            size_t n = (size_t)ctrl - 125u;
            if (ip >= src_len || n > expected_len - op) return -2;
            uint8_t v = src[ip++];
            memset(dst + op, v, n);
            op += n;
        }
    }
    return (op == expected_len) ? 0 : -3;
}

static int write_all(int fd, const uint8_t *buf, size_t len) {
    size_t off = 0u;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -errno;
        }
        off += (size_t)n;
    }
    return 0;
}

int ink_snapshot_save_atomic(const char *path, const uint8_t *y8, size_t len) {
    if (!path || !y8 || len == 0u) return -EINVAL;
    size_t max_rle = len + (len >> 6) + 64u;
    uint8_t *rle = (uint8_t *)malloc(max_rle);
    if (!rle) return -ENOMEM;

    size_t rle_len = rle_encode(y8, len, rle, max_rle);
    if (rle_len == 0u) {
        free(rle);
        return -EOVERFLOW;
    }

    uint8_t hdr[SNAP_HDR];
    memset(hdr, 0, sizeof(hdr));
    ink_wr_u32(hdr + 0u, SNAP_MAGIC);
    ink_wr_u32(hdr + 4u, SNAP_VER);
    ink_wr_u32(hdr + 8u, (uint32_t)len);
    ink_wr_u32(hdr + 12u, (uint32_t)rle_len);
    ink_wr_u32(hdr + 16u, ink_crc32(rle, rle_len));
    ink_wr_u32(hdr + 20u, ink_crc32(hdr, 20u));

    char tmp_path[512];
    int n = snprintf(tmp_path, sizeof(tmp_path), "%s.tmp", path);
    if (n <= 0 || (size_t)n >= sizeof(tmp_path)) {
        free(rle);
        return -ENAMETOOLONG;
    }

    (void)unlink(tmp_path);
    int fd = open(tmp_path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (fd < 0) {
        int err = -errno;
        free(rle);
        return err;
    }
    int rc = write_all(fd, hdr, sizeof(hdr));
    if (rc == 0) rc = write_all(fd, rle, rle_len);
    if (rc == 0 && fsync(fd) != 0) rc = -errno;
    close(fd);
    free(rle);

    if (rc != 0) {
        unlink(tmp_path);
        return rc;
    }
    if (rename(tmp_path, path) != 0) {
        int err = -errno;
        unlink(tmp_path);
        return err;
    }

    /* fsync parent directory for power-loss durability */
    char dir_path[512];
    snprintf(dir_path, sizeof(dir_path), "%s", path);
    char *slash = strrchr(dir_path, '/');
    if (slash) {
        if (slash == dir_path) dir_path[1] = '\0';
        else *slash = '\0';
        int dfd = open(dir_path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        if (dfd >= 0) {
            (void)fsync(dfd);
            close(dfd);
        }
    }
    return 0;
}

int ink_snapshot_load_verified(const char *path, uint8_t *y8, size_t expected_len) {
    if (!path || !y8 || expected_len == 0u) return -EINVAL;
    int fd = open(path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) return -errno;
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
        close(fd);
        return -EINVAL;
    }

    uint8_t hdr[SNAP_HDR];
    ssize_t r = read(fd, hdr, sizeof(hdr));
    if (r != (ssize_t)sizeof(hdr)) {
        close(fd);
        return -EIO;
    }
    if (ink_rd_u32(hdr + 0u) != SNAP_MAGIC ||
        ink_rd_u32(hdr + 4u) != SNAP_VER ||
        ink_rd_u32(hdr + 8u) != (uint32_t)expected_len) {
        close(fd);
        return -EINVAL;
    }
    if (ink_crc32(hdr, 20u) != ink_rd_u32(hdr + 20u)) {
        close(fd);
        return -EBADMSG;
    }
    uint32_t rle_len = ink_rd_u32(hdr + 12u);
    uint32_t exp_crc = ink_rd_u32(hdr + 16u);
    if (rle_len == 0u || rle_len > expected_len + (expected_len >> 5) + 128u) {
        close(fd);
        return -EFBIG;
    }

    uint8_t *rle = (uint8_t *)malloc(rle_len);
    if (!rle) {
        close(fd);
        return -ENOMEM;
    }
    size_t got = 0u;
    while (got < rle_len) {
        ssize_t n = read(fd, rle + got, rle_len - got);
        if (n <= 0) {
            free(rle);
            close(fd);
            return -EIO;
        }
        got += (size_t)n;
    }
    close(fd);

    if (ink_crc32(rle, rle_len) != exp_crc) {
        free(rle);
        return -EBADMSG;
    }
    int rc = rle_decode(rle, rle_len, y8, expected_len);
    free(rle);
    return rc;
}
