/*
 * Modern static-glibc probe for FerrumOS.
 *
 * Built with the host gcc/glibc.  On a distro whose glibc is compiled for
 * x86-64-v4 (CachyOS/Arch glibc 2.44 is), the static startup path and libc
 * itself execute EVEX/ZMM instructions unconditionally.  A kernel that only
 * enables XCR0 bits 0..2 faults with #UD in `_dl_aux_init` before `main`, so
 * this program is the end-to-end check for the AVX-512 XSAVE state.
 *
 * It also proves the normal stdio/exit path: output appears and the process
 * returns 0.
 *
 * Build: gcc -static -O2 -no-pie glibc_modern_probe.c -o glibcmodern
 * Run:   linux /disk/bin/glibcmodern
 */
#include <stdio.h>
#include <string.h>

int main(void) {
    char buf[64];
    memset(buf, 0, sizeof(buf));
    printf("GLIBC-MODERN-OK %s\n", "static");
    return 0;
}
