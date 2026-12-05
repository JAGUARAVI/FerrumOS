/* CRC-32C (Castagnoli) for the host package builder.
 *
 * The guest `pkg` implementation owns the wire format's CRC; this helper only
 * accelerates the host-side builder and verifier, whose pure-Python bitwise
 * loop is ~0.4 MB/s and turns a 1 GiB toolchain package into a 40-minute
 * build.  The polynomial and reflected update match user/programs/pkg.rs
 * (0x82F63B78, init/final 0xFFFFFFFF).
 *
 * Slicing-by-8, no external dependency.  MIT, like the rest of FerrumOS.
 */
#include <stddef.h>
#include <stdint.h>

static uint32_t table[8][256];
static int ready;

static void build_table(void)
{
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++)
            c = (c >> 1) ^ (0x82F63B78u & (0u - (c & 1u)));
        table[0][i] = c;
    }
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = table[0][i];
        for (int k = 1; k < 8; k++) {
            c = table[0][c & 0xFF] ^ (c >> 8);
            table[k][i] = c;
        }
    }
    ready = 1;
}

/* Streaming form: continue from a caller-held state.
 *
 * `mkpkg.py` hashes a payload that can be 208 MiB in 1 MiB chunks and never
 * holds it in one buffer, so the one-shot entry point alone cannot accelerate
 * the real build.  The state is the un-inverted running value: start with
 * 0xFFFFFFFF and invert the final result.  This is exactly
 * `mkpkg.crc32c_update`.
 */
uint32_t ferrum_crc32c_update(uint32_t state, const void *data, size_t len)
{
    const uint8_t *p = (const uint8_t *)data;
    uint32_t c = state;

    if (!ready)
        build_table();

    while (len >= 8) {
        uint32_t lo = c ^ ((uint32_t)p[0] | ((uint32_t)p[1] << 8) |
                           ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24));
        uint32_t hi = (uint32_t)p[4] | ((uint32_t)p[5] << 8) |
                      ((uint32_t)p[6] << 16) | ((uint32_t)p[7] << 24);
        c = table[7][lo & 0xFF] ^ table[6][(lo >> 8) & 0xFF] ^
            table[5][(lo >> 16) & 0xFF] ^ table[4][(lo >> 24) & 0xFF] ^
            table[3][hi & 0xFF] ^ table[2][(hi >> 8) & 0xFF] ^
            table[1][(hi >> 16) & 0xFF] ^ table[0][(hi >> 24) & 0xFF];
        p += 8;
        len -= 8;
    }
    while (len--) {
        c = table[0][(c ^ *p++) & 0xFF] ^ (c >> 8);
    }
    return c;
}

uint32_t ferrum_crc32c(const void *data, size_t len)
{
    return ferrum_crc32c_update(0xFFFFFFFFu, data, len) ^ 0xFFFFFFFFu;
}
