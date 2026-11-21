/* High-address Linux mmap probe.
 *
 * The kernel places non-MAP_FIXED mappings in a high arena just below
 * 0x7f00_0000_0000 (about 127 TiB).  This program checks both anonymous and
 * file-backed mappings, touching every page so copy-on-demand bugs, missing
 * page-table levels or a teardown leak show up in the next test run.
 *
 * Build: gcc -O2 -no-pie high_mmap.c -o high-mmap
 * Run:   linux-dyn /disk/bin/high-mmap
 */
#include <stdint.h>
#include <stdio.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/mman.h>

#define ANON_LEN (64UL * 1024 * 1024)
#define FILE_LEN (2UL * 1024 * 1024)
#define ABOVE_4G 0x100000000ULL

static int fail(const char *what, void *p) {
    fprintf(stderr, "HIGH-FAIL %s addr=%p\n", what, p);
    return 1;
}

int main(void) {
    unsigned long long sum = 0;
    size_t i;

    /* 64 MiB anonymous: every page must be real, writable and above 4 GiB. */
    unsigned char *anon = mmap(NULL, ANON_LEN, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (anon == MAP_FAILED)
        return fail("anon mmap", anon);
    if ((uintptr_t)anon <= ABOVE_4G)
        return fail("anon not above 4 GiB", anon);

    for (i = 0; i < ANON_LEN / 4096; i++) {
        anon[i * 4096] = (unsigned char)(i * 7 + 3);
        sum += anon[i * 4096];
    }
    printf("HIGH-ANON-OK %p %llu\n", (void *)anon, sum);

    /* 2 MiB of libc from FerrumFS, read-only and private. */
    int fd = open("/disk/lib/libc.so.6", O_RDONLY);
    if (fd < 0) {
        perror("open /disk/lib/libc.so.6");
        return 1;
    }
    unsigned char *file = mmap(NULL, FILE_LEN, PROT_READ, MAP_PRIVATE, fd, 0);
    if (file == MAP_FAILED) {
        close(fd);
        return fail("file mmap", file);
    }
    if ((uintptr_t)file <= ABOVE_4G) {
        close(fd);
        return fail("file not above 4 GiB", file);
    }
    if (!(file[0] == 0x7f && file[1] == 'E' && file[2] == 'L' && file[3] == 'F')) {
        close(fd);
        return fail("file lacks ELF magic", file);
    }

    sum = 0;
    for (i = 0; i < FILE_LEN; i++)
        sum += file[i];
    printf("HIGH-FILE-OK %p %llu\n", (void *)file, sum);
    close(fd);
    return 0;
}
