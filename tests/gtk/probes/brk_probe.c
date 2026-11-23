/* Linux-ABI brk/loader collision probe.
 *
 * FerrumOS maps the dynamic loader at a fixed low address (0x600000) and lets
 * Linux `brk` grow to 16 MiB without checking that range.  A PIE main image
 * starts its brk just above 0x400000, so a heap of more than ~2 MiB can
 * overwrite the loader's code/data.  This probe prints the initial brk, the
 * loader base from dl_iterate_phdr(), and the result of growing brk past the
 * loader.  It is evidence for tests/gtk/README.md and docs/GTK.md.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <link.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static uintptr_t loader_base;
static uintptr_t main_base;

static int phdr_cb(struct dl_phdr_info *info, size_t size, void *data)
{
    (void)size;
    (void)data;
    if (info->dlpi_name && strstr(info->dlpi_name, "ld-linux"))
        loader_base = info->dlpi_addr;
    if (!info->dlpi_name || info->dlpi_name[0] == '\0')
        main_base = info->dlpi_addr;
    return 0;
}

int main(void)
{
    void *initial;
    void *grown;
    void *p;

    printf("BRK-PROBE start\n");
    dl_iterate_phdr(phdr_cb, NULL);
    initial = sbrk(0);
    printf("BRK-PROBE main=%#lx loader=%#lx initial=%p\n",
           (unsigned long)main_base, (unsigned long)loader_base, initial);
    if (!loader_base) {
        printf("BRK-PROBE-NO-LOADER\n");
        return 1;
    }

    grown = sbrk(0x300000); /* 3 MiB: past 0x600000 from a 0x404000 brk */
    printf("BRK-PROBE grown=%p errno=%d\n", grown, errno);
    if (grown == (void *)-1) {
        printf("BRK-PROBE-GROW-FAIL\n");
        return 2;
    }

    p = (char *)initial + 0x200000; /* ~0x604000: inside the loader */
    printf("BRK-PROBE touch=%p loader_base=%#lx delta=%#lx\n",
           p, (unsigned long)loader_base,
           (unsigned long)((uintptr_t)p - loader_base));
    memset(p, 0xa5, 4096);
    printf("BRK-PROBE wrote-pattern; calling printf again\n");
    printf("BRK-PROBE-OK brk=%p\n", sbrk(0));
    return 0;
}
