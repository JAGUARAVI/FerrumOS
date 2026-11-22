/* Linux cwd + relative path probe: getcwd/chdir/fchdir/openat. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int fail(const char *what) {
    printf("CWD-FAIL %s errno=%d\n", what, errno);
    return 1;
}

static int is_cwd(const char *want) {
    char buf[512];
    if (!getcwd(buf, sizeof(buf))) return fail("getcwd");
    if (strcmp(buf, want) != 0) {
        printf("CWD-MISMATCH got=%s want=%s\n", buf, want);
        return -1;
    }
    return 0;
}

int main(void) {
    if (is_cwd("/")) return 1;
    if (mkdir("/tmp/cwdtest", 0755) != 0 && errno != EEXIST)
        return fail("mkdir");
    if (chdir("/tmp/cwdtest") != 0) return fail("chdir-abs");
    if (is_cwd("/tmp/cwdtest")) return 1;

    int fd = open("rel", O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return fail("open-rel");
    if (write(fd, "abc", 3) != 3) return fail("write-rel");
    close(fd);
    struct stat st;
    if (stat("rel", &st) != 0) return fail("stat-rel");
    if (st.st_size != 3) return fail("stat-rel-size");

    int dfd = open(".", O_RDONLY | O_DIRECTORY);
    if (dfd < 0) return fail("open-dot");
    int fd2 = openat(dfd, "rel2", O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd2 < 0) return fail("openat-rel");
    if (write(fd2, "xy", 2) != 2) return fail("write-rel2");
    close(fd2);

    /* fchdir through the directory descriptor, then relative access again. */
    if (fchdir(dfd) != 0) return fail("fchdir");
    close(dfd);
    if (is_cwd("/tmp/cwdtest")) return 1;
    if (stat("rel2", &st) != 0 || st.st_size != 2)
        return fail("stat-rel2-after-fchdir");

    if (chdir("..") != 0) return fail("chdir-dotdot");
    if (is_cwd("/tmp")) return 1;

    char small[4];
    errno = 0;
    if (getcwd(small, sizeof(small)) != NULL || errno != ERANGE)
        return fail("getcwd-erange");

    errno = 0;
    if (chdir("/no/such/dir") != -1 || errno != ENOENT)
        return fail("chdir-missing");

    if (chdir("/") != 0) return fail("chdir-root");
    if (is_cwd("/")) return 1;

    unlink("/tmp/cwdtest/rel");
    unlink("/tmp/cwdtest/rel2");
    if (rmdir("/tmp/cwdtest") != 0 && errno != ENOENT)
        return fail("rmdir");
    printf("CWD-OK\n");
    return 0;
}
