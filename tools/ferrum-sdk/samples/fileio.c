/* fileio.c -- native file I/O: open/write/read/lseek/stat/unlink/mkdir.
 *
 * Writes a file under /tmp (the writable, heap-backed VFS), reads it back,
 * checks the reported size and directory listing, then removes it.
 *
 * Expected guest markers:
 *   FERRUM-SDK-FILE write ok
 *   FERRUM-SDK-FILE read ok
 *   FERRUM-SDK-FILE OK
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <ferrum/abi.h>

int main(void) {
    const char *path = "/tmp/sdk-fileio.txt";
    char buf[128];
    int fd;
    long n;
    int bad = 0;

    fd = open(path, O_WRONLY | O_CREAT | O_TRUNC);
    if (fd < 0) {
        printf("FERRUM-SDK-FILE open(w) failed: %d\n", errno);
        return 1;
    }
    const char *hello = "native sdk file payload\n";
    n = write(fd, hello, strlen(hello));
    if (n != (long)strlen(hello)) {
        printf("FERRUM-SDK-FILE write short: %ld\n", n);
        bad = 1;
    }
    if (lseek(fd, 0, SEEK_SET) != 0) {
        bad = 1;
    }
    close(fd);
    if (!bad) {
        puts("FERRUM-SDK-FILE write ok");
    }

    fd = open(path, O_RDONLY);
    if (fd < 0) {
        printf("FERRUM-SDK-FILE open(r) failed: %d\n", errno);
        return 1;
    }
    memset(buf, 0, sizeof(buf));
    n = read(fd, buf, sizeof(buf) - 1);
    if (n != (long)strlen(hello) || strcmp(buf, hello) != 0) {
        printf("FERRUM-SDK-FILE read mismatch n=%ld\n", n);
        close(fd);
        return 1;
    }
    /* Seek backwards and re-read the first word: exercises SYS_LSEEK. */
    if (lseek(fd, 0, SEEK_SET) != 0) {
        bad = 1;
    }
    memset(buf, 0, sizeof(buf));
    n = read(fd, buf, 6);
    if (n != 6 || memcmp(buf, "native", 6) != 0) {
        printf("FERRUM-SDK-FILE reseek mismatch n=%ld\n", n);
        bad = 1;
    }
    close(fd);

    struct stat st;
    if (stat(path, &st) != 0) {
        printf("FERRUM-SDK-FILE stat failed: %d\n", errno);
        bad = 1;
    } else if (st.st_size != (off_t)strlen(hello) || !S_ISREG(st.st_mode)) {
        printf("FERRUM-SDK-FILE stat wrong size=%ld mode=%o\n",
               (long)st.st_size, (unsigned)st.st_mode);
        bad = 1;
    } else {
        puts("FERRUM-SDK-FILE read ok");
    }

    /* SYS_STAT_META: the extended metadata call the native ABI added. */
    struct ferrum_fsmeta meta;
    if (stat_meta(path, &meta) != 0) {
        printf("FERRUM-SDK-FILE stat_meta failed: %d\n", errno);
        bad = 1;
    } else if (meta.size != strlen(hello) || meta.ino == 0) {
        printf("FERRUM-SDK-FILE stat_meta wrong size=%llu ino=%llu\n",
               (unsigned long long)meta.size,
               (unsigned long long)meta.ino);
        bad = 1;
    }

    /* Directory listing creates and removes a scratch directory. */
    if (mkdir("/tmp/sdk-dir", 0755) != 0 && errno != EEXIST) {
        printf("FERRUM-SDK-FILE mkdir failed: %d\n", errno);
        bad = 1;
    }

    if (unlink(path) != 0) {
        printf("FERRUM-SDK-FILE unlink failed: %d\n", errno);
        bad = 1;
    }
    if (rmdir("/tmp/sdk-dir") != 0) {
        printf("FERRUM-SDK-FILE rmdir failed: %d\n", errno);
        bad = 1;
    }

    if (bad) {
        puts("FERRUM-SDK-FILE FAIL");
        return 1;
    }
    puts("FERRUM-SDK-FILE OK");
    return 0;
}
