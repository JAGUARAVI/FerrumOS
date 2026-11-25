/* tls.c -- static TLS through the native PT_TLS program header.
 *
 * The kernel allocates the block, copies the `.tdata` initialisation image and
 * installs a variant-II thread pointer (FS.base = end of block).  The SDK
 * linker script emits PT_TLS only when a translation unit defines TLS
 * variables; this sample is the proof that path works, including a `.tbss`
 * (zero-initialised) variable and the address of a TLS object.
 *
 * There is no dynamic TLS and no per-thread block in SDK M1: one image, one
 * main thread.
 *
 * Expected guest markers:
 *   FERRUM-SDK-TLS init ok
 *   FERRUM-SDK-TLS OK
 */
#include <stdint.h>
#include <stdio.h>

_Thread_local int tls_initialised = 1234;
_Thread_local int tls_zeroed;
_Thread_local char tls_buffer[64];

int main(void) {
    int bad = 0;

    if (tls_initialised != 1234) {
        printf("FERRUM-SDK-TLS tdata wrong: %d\n", tls_initialised);
        bad = 1;
    }
    if (tls_zeroed != 0) {
        printf("FERRUM-SDK-TLS tbss not zero: %d\n", tls_zeroed);
        bad = 1;
    }
    /* Distinct addresses, stable across reads: the kernel placed them in one
     * block and the linker resolved @TPOFF against it. */
    if (&tls_zeroed == &tls_initialised) {
        bad = 1;
    }
    uintptr_t addr = (uintptr_t)&tls_initialised;
    if (addr == 0 || (addr & 3) != 0) {
        bad = 1;
    }
    tls_zeroed = 99;
    tls_buffer[0] = 'x';
    tls_buffer[63] = 'y';
    if (tls_zeroed != 99 || tls_buffer[0] != 'x' || tls_buffer[63] != 'y') {
        printf("FERRUM-SDK-TLS write-back failed\n");
        bad = 1;
    }
    if (!bad) {
        puts("FERRUM-SDK-TLS init ok");
    }
    if (bad) {
        puts("FERRUM-SDK-TLS FAIL");
        return 1;
    }
    puts("FERRUM-SDK-TLS OK");
    return 0;
}
