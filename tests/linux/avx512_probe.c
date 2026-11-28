/*
 * AVX-512 XSAVE-state probe for FerrumOS.
 *
 * A x86-64-v4 userspace binary may execute EVEX/ZMM instructions
 * unconditionally.  Those #UD unless the kernel enabled XCR0 bits 5..7
 * (opmask, ZMM_Hi256, Hi16_ZMM) in addition to x87/SSE/AVX, which is what
 * Linux's xstate setup does.  The old FerrumOS 0x7 mask made modern static
 * glibc die in `_dl_aux_init` before `main`.
 *
 * The probe distinguishes three honest outcomes:
 *   AVX512-OK ...    CPU advertises AVX-512, XCR0 has bits 5..7 and a ZMM
 *                    store executed.
 *   AVX512-FAIL ...  CPU advertises AVX-512 but XCR0 lacks the state; the
 *                    kernel would fault a real x86-64-v4 binary.
 *   AVX512-SKIP ...  this CPU (e.g. QEMU 8.2 TCG `-cpu max`) does not
 *                    advertise AVX-512, so ZMM cannot be executed here.
 *
 * Build: gcc -static -O2 -no-pie -mavx512f avx512_probe.c -o avx512probe
 * Run:   linux /disk/bin/avx512probe
 */
#include <stdio.h>
#include <string.h>

static int cpu_has_avx512(void) {
    unsigned a, b, c, d;
    __asm__ volatile("cpuid"
                     : "=a"(a), "=b"(b), "=c"(c), "=d"(d)
                     : "a"(1), "c"(0));
    if (!(c & (1u << 27))) /* OSXSAVE */
        return 0;
    __asm__ volatile("cpuid"
                     : "=a"(a), "=b"(b), "=c"(c), "=d"(d)
                     : "a"(7), "c"(0));
    return (b & (1u << 16)) != 0; /* AVX512F */
}

static unsigned long long xcr0(void) {
    unsigned lo, hi;
    __asm__ volatile("xgetbv" : "=a"(lo), "=d"(hi) : "c"(0));
    return ((unsigned long long)hi << 32) | lo;
}

__attribute__((target("avx512f")))
static int zmm_touch(void) {
    unsigned char buf[64] __attribute__((aligned(64)));
    memset(buf, 0, sizeof(buf));
    __asm__ volatile("vmovdqu64 %%zmm0, %0" : "=m"(buf) : : "memory");
    return buf[0] + buf[63];
}

int main(void) {
    if (!cpu_has_avx512()) {
        printf("AVX512-SKIP no avx512f\n");
        return 0;
    }
    unsigned long long x = xcr0();
    if ((x & 0xe0) != 0xe0) {
        printf("AVX512-FAIL xcr0=%#llx\n", x);
        return 1;
    }
    int v = zmm_touch();
    printf("AVX512-OK zmm=%d xcr0=%#llx\n", v, x);
    return 0;
}
