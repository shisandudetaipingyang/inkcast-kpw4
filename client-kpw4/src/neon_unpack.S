/* ARMv7-A Cortex-A9 NEON fast row unpackers for InkCast v1 (IDIV_COUNT=0). */
    .syntax unified
    .arch armv7-a
    .fpu neon
    .text

/* void ink_unpack_y4_row32_neon(const uint8_t src16[16], uint8_t dst32[32])
 * Expands 16 packed bytes (hi nibble = even x, lo nibble = odd x) into 32 Y8 bytes
 * where each nibble n becomes (n << 4) | n. */
    .global ink_unpack_y4_row32_neon
    .type   ink_unpack_y4_row32_neon, %function
    .align  2
ink_unpack_y4_row32_neon:
    vld1.8      {q0}, [r0]          /* q0 = 16 packed bytes */
    vmov.u8     q3, #0x0f
    vshr.u8     q1, q0, #4          /* q1 = hi nibbles (even pixels) */
    vand        q2, q0, q3          /* q2 = lo nibbles (odd pixels) */
    vshl.u8     q3, q1, #4
    vorr        q1, q1, q3          /* q1 = (hi<<4)|hi */
    vshl.u8     q3, q2, #4
    vorr        q2, q2, q3          /* q2 = (lo<<4)|lo */
    /* Interleave even (q1 = d2,d3) and odd (q2 = d4,d5) into dst32 */
    vzip.8      d2, d4              /* d2,d4 = first 16 pixels */
    vzip.8      d3, d5              /* d3,d5 = last 16 pixels */
    vst1.8      {d2}, [r1]!
    vst1.8      {d4}, [r1]!
    vst1.8      {d3}, [r1]!
    vst1.8      {d5}, [r1]
    bx          lr
    .size ink_unpack_y4_row32_neon, .-ink_unpack_y4_row32_neon

/* void ink_unpack_y1_row32_neon(const uint8_t src4[4], uint8_t dst32[32])
 * Expands 4 MSB-first bit-packed bytes into 32 Y8 bytes (0x00 or 0xFF). */
    .global ink_unpack_y1_row32_neon
    .type   ink_unpack_y1_row32_neon, %function
    .align  2
ink_unpack_y1_row32_neon:
    adr         r2, .Lbit_masks
    vld1.8      {d4}, [r2]          /* d4 = {0x80,0x40,0x20,0x10,0x08,0x04,0x02,0x01} */
    vld1.8      {d0[]}, [r0]!       /* byte 0 replicated x8 */
    vld1.8      {d1[]}, [r0]!       /* byte 1 replicated x8 */
    vld1.8      {d2[]}, [r0]!       /* byte 2 replicated x8 */
    vld1.8      {d3[]}, [r0]        /* byte 3 replicated x8 */
    vtst.8      d0, d0, d4          /* nonzero bit -> 0xFF, zero -> 0x00 */
    vtst.8      d1, d1, d4
    vtst.8      d2, d2, d4
    vtst.8      d3, d3, d4
    vst1.8      {d0, d1}, [r1]!
    vst1.8      {d2, d3}, [r1]
    bx          lr
    .align  3
.Lbit_masks:
    .byte   0x80, 0x40, 0x20, 0x10, 0x08, 0x04, 0x02, 0x01
    .size ink_unpack_y1_row32_neon, .-ink_unpack_y1_row32_neon

    .section .note.GNU-stack,"",%progbits
