#ifndef INKCAST_SNAPSHOT_H
#define INKCAST_SNAPSHOT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Atomic RLE-Y8 + dual IEEE 802.3 CRC32 snapshot (IDIV_COUNT=0).
 * Saves to <path>.tmp -> write -> fsync(fd) -> close -> rename -> fsync(dir_fd), 0600 perms.
 * Default path: /var/local/inkcast/last_frame.rle (persistent across power loss, 0 handles on /mnt/us). */
uint32_t ink_crc32(const uint8_t *data, size_t len);
int ink_snapshot_save_atomic(const char *path, const uint8_t *y8, size_t len);
int ink_snapshot_load_verified(const char *path, uint8_t *y8, size_t expected_len);

#ifdef __cplusplus
}
#endif
#endif /* INKCAST_SNAPSHOT_H */
