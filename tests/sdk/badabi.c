/* badabi.c -- negative control: a program whose only job is to try a Linux
 * syscall number through the native `syscall` instruction.
 *
 * It must NOT be shipped as a sample.  `tests/sdk/sdk_guest.py` builds an
 * otherwise normal SDK binary from this file with the guard disabled, then
 * patches nothing: the SDK stubs still route through `syscall`, so the kernel
 * sees `Task.abi == 0` with `rax == 231` (Linux exit_group).  The kernel's
 * native dispatcher returns ENOSYS instead of performing the call, and this
 * program reports that it observed ENOSYS.  Exit code 0 means "the kernel
 * refused the Linux number", which is the property the SDK relies on.
 *
 * The guard would reject this image (`--scan` sees number 231 outside the
 * native table), so the guest test builds it with --no-validate on purpose.
 */
#include <stdio.h>
#include <ferrum/abi.h>

int main(void) {
    long r = ferrum_syscall1(231, 0); /* Linux exit_group(0) */
    /* Syscall returns are negative native errno; the <errno.h> constants are
     * the positive values the SDK stores in `errno`. */
    if (r == -FERRUM_ENOSYS) {
        puts("FERRUM-SDK-NEG linux number refused (ENOSYS)");
        return 0;
    }
    if (r >= 0) {
        /* Should be unreachable: the kernel only dispatches the native table
         * for this task, and 231 is not in it. */
        printf("FERRUM-SDK-NEG linux number executed! r=%ld\n", r);
        return 1;
    }
    printf("FERRUM-SDK-NEG unexpected error %ld\n", r);
    return 1;
}
