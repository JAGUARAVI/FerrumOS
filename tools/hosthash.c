/* hosthash: fast host-side SHA-256 + CRC-32C for the package builder.
 *
 * The package wire format is CRC-32C and the metadata sidecar is SHA-256.
 * Hashing a 1.1 GiB toolchain in a Python byte loop is minutes; this helper
 * streams the same files at C speed and is compiled on demand by
 * tools/mkpkg.py (it is a host build tool, never shipped in the OS).
 *
 * Usage:
 *   hosthash FILE...              print "<size> <sha256> <crc32c> <path>"
 *   hosthash --ranges FILE        read "<offset> <length>" lines from stdin
 *                                 and print "<sha256> <crc32c>" per range
 *   hosthash --sha FILE           print the file SHA-256
 */
#define _FILE_OFFSET_BITS 64
#include <errno.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* ------------------------------------------------------------------ */
/* SHA-256                                                             */
/* ------------------------------------------------------------------ */

typedef struct {
    uint32_t h[8];
    uint64_t len;
    unsigned char buf[64];
    size_t n;
} Sha256;

static const uint32_t K256[64] = {
    0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u,
    0x3956c25bu, 0x59f111f1u, 0x923f82a4u, 0xab1c5ed5u,
    0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u,
    0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u,
    0xe49b69c1u, 0xefbe4786u, 0x0fc19dc6u, 0x240ca1ccu,
    0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau,
    0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u,
    0xc6e00bf3u, 0xd5a79147u, 0x06ca6351u, 0x14292967u,
    0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u,
    0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u,
    0xa2bfe8a1u, 0xa81a664bu, 0xc24b8b70u, 0xc76c51a3u,
    0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u,
    0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u,
    0x391c0cb3u, 0x4ed8aa4au, 0x5b9cca4fu, 0x682e6ff3u,
    0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u,
    0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u,
};

static uint32_t rotr(uint32_t x, int n) {
    return (x >> n) | (x << (32 - n));
}

static void sha256_block(Sha256 *s, const unsigned char *p) {
    uint32_t w[64];
    for (int i = 0; i < 16; i++) {
        w[i] = ((uint32_t)p[4 * i] << 24) |
               ((uint32_t)p[4 * i + 1] << 16) |
               ((uint32_t)p[4 * i + 2] << 8) |
               (uint32_t)p[4 * i + 3];
    }
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^
                      (w[i - 15] >> 3);
        uint32_t s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^
                      (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = s->h[0], b = s->h[1], c = s->h[2], d = s->h[3];
    uint32_t e = s->h[4], f = s->h[5], g = s->h[6], h = s->h[7];
    for (int i = 0; i < 64; i++) {
        uint32_t S1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t t1 = h + S1 + ch + K256[i] + w[i];
        uint32_t S0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
        uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t t2 = S0 + maj;
        h = g; g = f; f = e; e = d + t1;
        d = c; c = b; b = a; a = t1 + t2;
    }
    s->h[0] += a; s->h[1] += b; s->h[2] += c; s->h[3] += d;
    s->h[4] += e; s->h[5] += f; s->h[6] += g; s->h[7] += h;
}

static void sha256_init(Sha256 *s) {
    static const uint32_t iv[8] = {
        0x6a09e667u, 0xbb67ae85u, 0x3c6ef372u, 0xa54ff53au,
        0x510e527fu, 0x9b05688cu, 0x1f83d9abu, 0x5be0cd19u,
    };
    memcpy(s->h, iv, sizeof(iv));
    s->len = 0;
    s->n = 0;
}

static void sha256_update(Sha256 *s, const unsigned char *p, size_t n) {
    s->len += n;
    while (n) {
        size_t room = 64 - s->n;
        size_t take = n < room ? n : room;
        memcpy(s->buf + s->n, p, take);
        s->n += take;
        p += take;
        n -= take;
        if (s->n == 64) {
            sha256_block(s, s->buf);
            s->n = 0;
        }
    }
}

static void sha256_final(Sha256 *s, unsigned char out[32]) {
    uint64_t bits = s->len * 8;
    unsigned char pad = 0x80;
    sha256_update(s, &pad, 1);
    unsigned char zero = 0;
    while (s->n != 56) {
        sha256_update(s, &zero, 1);
    }
    unsigned char lenbuf[8];
    for (int i = 0; i < 8; i++) {
        lenbuf[7 - i] = (unsigned char)(bits >> (8 * i));
    }
    sha256_update(s, lenbuf, 8);
    for (int i = 0; i < 8; i++) {
        out[4 * i] = (unsigned char)(s->h[i] >> 24);
        out[4 * i + 1] = (unsigned char)(s->h[i] >> 16);
        out[4 * i + 2] = (unsigned char)(s->h[i] >> 8);
        out[4 * i + 3] = (unsigned char)s->h[i];
    }
}

static void hex32(const unsigned char d[32], char out[65]) {
    static const char hx[] = "0123456789abcdef";
    for (int i = 0; i < 32; i++) {
        out[2 * i] = hx[d[i] >> 4];
        out[2 * i + 1] = hx[d[i] & 15];
    }
    out[64] = 0;
}

/* ------------------------------------------------------------------ */
/* CRC-32C (Castagnoli)                                                */
/* ------------------------------------------------------------------ */

static uint32_t crc_table[256];

static void crc_init(void) {
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++) {
            c = (c & 1) ? (c >> 1) ^ 0x82F63B78u : c >> 1;
        }
        crc_table[i] = c;
    }
}

static uint32_t crc_update(uint32_t c, const unsigned char *p, size_t n) {
    for (size_t i = 0; i < n; i++) {
        c = crc_table[(c ^ p[i]) & 0xff] ^ (c >> 8);
    }
    return c;
}

/* ------------------------------------------------------------------ */

static int hash_stream(FILE *f, uint64_t *size_out, unsigned char sha[32],
                       uint32_t *crc_out) {
    static unsigned char buf[1 << 20];
    Sha256 s;
    uint32_t c = 0xffffffffu;
    uint64_t total = 0;
    sha256_init(&s);
    for (;;) {
        size_t n = fread(buf, 1, sizeof(buf), f);
        if (n == 0) {
            if (ferror(f)) {
                return -1;
            }
            break;
        }
        total += n;
        sha256_update(&s, buf, n);
        c = crc_update(c, buf, n);
    }
    sha256_final(&s, sha);
    *size_out = total;
    *crc_out = c ^ 0xffffffffu;
    return 0;
}

int main(int argc, char **argv) {
    crc_init();
    if (argc >= 3 && strcmp(argv[1], "--sha") == 0) {
        FILE *f = fopen(argv[2], "rb");
        if (!f) {
            perror(argv[2]);
            return 1;
        }
        uint64_t size;
        unsigned char d[32];
        uint32_t crc;
        if (hash_stream(f, &size, d, &crc) != 0) {
            perror(argv[2]);
            fclose(f);
            return 1;
        }
        fclose(f);
        char hex[65];
        hex32(d, hex);
        printf("%s\n", hex);
        return 0;
    }
    if (argc >= 3 && strcmp(argv[1], "--ranges") == 0) {
        FILE *data = fopen(argv[2], "rb");
        if (!data) {
            perror(argv[2]);
            return 1;
        }
        char line[128];
        while (fgets(line, sizeof(line), stdin)) {
            unsigned long long off, len;
            if (sscanf(line, "%llu %llu", &off, &len) != 2) {
                fprintf(stderr, "hosthash: bad range line: %s", line);
                fclose(data);
                return 1;
            }
            if (fseeko(data, (off_t)off, SEEK_SET) != 0) {
                perror("seek");
                fclose(data);
                return 1;
            }
            Sha256 s;
            uint32_t c = 0xffffffffu;
            static unsigned char buf[1 << 20];
            uint64_t left = len;
            sha256_init(&s);
            while (left) {
                size_t want = left < sizeof(buf) ? (size_t)left : sizeof(buf);
                size_t n = fread(buf, 1, want, data);
                if (n == 0) {
                    fprintf(stderr, "hosthash: short range\n");
                    fclose(data);
                    return 1;
                }
                left -= n;
                sha256_update(&s, buf, n);
                c = crc_update(c, buf, n);
            }
            unsigned char d[32];
            sha256_final(&s, d);
            char hex[65];
            hex32(d, hex);
            printf("%s %08x\n", hex, c ^ 0xffffffffu);
        }
        fclose(data);
        return 0;
    }
    for (int i = 1; i < argc; i++) {
        FILE *f = fopen(argv[i], "rb");
        if (!f) {
            perror(argv[i]);
            return 1;
        }
        uint64_t size;
        unsigned char d[32];
        uint32_t crc;
        if (hash_stream(f, &size, d, &crc) != 0) {
            perror(argv[i]);
            fclose(f);
            return 1;
        }
        fclose(f);
        char hex[65];
        hex32(d, hex);
        printf("%" PRIu64 " %s %08x %s\n", size, hex, crc, argv[i]);
    }
    return 0;
}
