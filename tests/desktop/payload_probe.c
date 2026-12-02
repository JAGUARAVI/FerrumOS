/* payload-probe: read a file through the Linux-ABI file path and checksum it.
 *
 * The installable GNOME gate uses this as a focused regression for the FFS2
 * read path: after the runtime packages have performed many COW metadata
 * commits, it reads the whole 245 MiB ferrum-gnome package in 64 KiB chunks
 * and prints an FNV-1a digest.  A read error prints the exact byte offset and
 * errno, so a checksum-tree coverage gap is attributed without involving the
 * package manager's SHA pass.
 *
 * Build: gcc -O2 -static -no-pie tests/desktop/payload_probe.c -o build/payload-probe
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define CHUNK (64 * 1024)
#define REPORT (16u * 1024u * 1024u)

int main(int argc, char **argv)
{
    if (argc != 2) {
        fprintf(stderr, "usage: payload-probe PATH\n");
        return 2;
    }
    const char *path = argv[1];
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        fprintf(stderr, "PAYLOAD-READ-OPEN-FAIL path=%s errno=%d (%s)\n",
                path, errno, strerror(errno));
        return 1;
    }
    static unsigned char buf[CHUNK];
    uint64_t total = 0;
    uint64_t fnv = 14695981039346656037ULL;
    uint64_t next_report = REPORT;
    for (;;) {
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n < 0) {
            if (errno == EINTR)
                continue;
            fprintf(stderr,
                    "PAYLOAD-READ-ERR path=%s offset=%llu errno=%d (%s)\n",
                    path, (unsigned long long)total, errno, strerror(errno));
            close(fd);
            return 1;
        }
        if (n == 0)
            break;
        for (ssize_t i = 0; i < n; i++) {
            fnv ^= buf[i];
            fnv *= 1099511628211ULL;
        }
        total += (uint64_t)n;
        if (total >= next_report) {
            printf("PAYLOAD-READ-PROGRESS total=%llu\n",
                   (unsigned long long)total);
            fflush(stdout);
            next_report += REPORT;
        }
    }
    close(fd);
    printf("PAYLOAD-READ OK size=%llu fnv=0x%016llx\n",
           (unsigned long long)total, (unsigned long long)fnv);
    return 0;
}
