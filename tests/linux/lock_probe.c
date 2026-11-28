/* POSIX fcntl record locks and flock probe.
 *
 * Parent holds a write lock; the child must see the conflict, be able to lock
 * a disjoint range, and succeed after the parent unlocks or after its own
 * descriptor is closed.  flock is tested independently.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static int lk(int fd, short type, off_t start, off_t len) {
    struct flock fl;
    memset(&fl, 0, sizeof(fl));
    fl.l_type = type;
    fl.l_whence = SEEK_SET;
    fl.l_start = start;
    fl.l_len = len;
    return fcntl(fd, F_SETLK, &fl);
}

static int fail(const char *what) {
    printf("LOCK-FAIL %s errno=%d\n", what, errno);
    return 1;
}

static int wait_byte(int fd) {
    char c;
    return read(fd, &c, 1) == 1 ? 0 : -1;
}

static void send_byte(int fd) {
    char c = 'x';
    (void)!write(fd, &c, 1);
}

int main(void) {
    const char *path = "/tmp/lockfile";
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return fail("open");
    if (ftruncate(fd, 4096) != 0) return fail("ftruncate");

    int c2p[2], p2c[2];
    if (pipe(c2p) || pipe(p2c)) return fail("pipe");

    /* Lock only [0,1024) so the child's [1024,2048) lock is truly disjoint. */
    if (lk(fd, F_WRLCK, 0, 1024) != 0) return fail("parent-lock");

    pid_t child = fork();
    if (child < 0) return fail("fork");
    if (child == 0) {
        close(c2p[0]);
        close(p2c[1]);
#define CFAIL(n) do { fprintf(stderr, "LOCK-CFAIL %d errno=%d\n", n, errno); _exit(n); } while (0)
        struct flock fl;
        memset(&fl, 0, sizeof(fl));
        fl.l_type = F_RDLCK;
        fl.l_whence = SEEK_SET;
        fl.l_start = 0;
        fl.l_len = 0;
        if (fcntl(fd, F_GETLK, &fl) != 0) CFAIL(10);
        if (fl.l_type != F_WRLCK || fl.l_pid != getppid()) {
            fprintf(stderr, "LOCK-CFAIL 11 type=%d pid=%d ppid=%d\n",
                    fl.l_type, fl.l_pid, getppid());
            _exit(11);
        }
        errno = 0;
        if (lk(fd, F_RDLCK, 0, 0) != -1 ||
            (errno != EAGAIN && errno != EACCES)) CFAIL(12);
        if (lk(fd, F_WRLCK, 1024, 1024) != 0) CFAIL(13);
        errno = 0;
        if (lk(fd, F_WRLCK, 0, 0) != -1 ||
            (errno != EAGAIN && errno != EACCES)) CFAIL(14);
        send_byte(c2p[1]);
        if (wait_byte(p2c[0]) != 0) CFAIL(15);
        if (lk(fd, F_WRLCK, 0, 0) != 0) CFAIL(16);
        close(fd); /* releases this process's record locks */
        send_byte(c2p[1]);
        if (wait_byte(p2c[0]) != 0) _exit(17);
        _exit(0);
    }
    close(c2p[1]);
    close(p2c[0]);
    if (wait_byte(c2p[0]) != 0) {
        int st0 = 0;
        waitpid(child, &st0, 0);
        fprintf(stderr, "LOCK-PARENT child status=%d\n", st0);
        return fail("child-ready");
    }
    if (lk(fd, F_UNLCK, 0, 0) != 0) return fail("unlock");
    send_byte(p2c[1]);
    if (wait_byte(c2p[0]) != 0) return fail("child-closed");
    if (lk(fd, F_WRLCK, 0, 0) != 0) return fail("lock-after-child-close");
    if (lk(fd, F_UNLCK, 0, 0) != 0) return fail("unlock2");
    send_byte(p2c[1]);
    int st = 0;
    if (waitpid(child, &st, 0) != child) return fail("waitpid");
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("LOCK-FAIL child-exit %d\n", WEXITSTATUS(st));
        return 1;
    }

    /* flock is per open file description, independent of fcntl locks. */
    int fa = open(path, O_RDWR);
    int fb = open(path, O_RDWR);
    if (fa < 0 || fb < 0) return fail("flock-open");
    if (flock(fa, LOCK_EX) != 0) return fail("flock-ex");
    errno = 0;
    if (flock(fb, LOCK_EX | LOCK_NB) != -1 || errno != EWOULDBLOCK)
        return fail("flock-conflict");
    errno = 0;
    if (flock(fb, LOCK_SH | LOCK_NB) != -1 || errno != EWOULDBLOCK)
        return fail("flock-sh-conflict");
    /* BSD flock conflicts only on the same file.  While fa holds LOCK_EX, a
     * lock on an unrelated file must still succeed; the old global table made
     * the first exclusive lock reject every later file lock in the system. */
    char path2[256];
    snprintf(path2, sizeof(path2), "%s.2", path);
    int fc = open(path2, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fc < 0) return fail("flock-open2");
    errno = 0;
    if (flock(fc, LOCK_EX | LOCK_NB) != 0)
        return fail("flock-unrelated-file");
    if (flock(fc, LOCK_UN) != 0) return fail("flock-un2-file");
    close(fc);
    unlink(path2);
    if (flock(fa, LOCK_UN) != 0) return fail("flock-un");
    if (flock(fb, LOCK_EX | LOCK_NB) != 0) return fail("flock-after-unlock");
    if (flock(fb, LOCK_UN) != 0) return fail("flock-un2");
    close(fa);
    close(fb);
    close(fd);
    unlink(path);
    printf("LOCK-OK\n");
    return 0;
}
