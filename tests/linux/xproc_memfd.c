/* Cross-process SCM_RIGHTS + MAP_SHARED memfd probe.
 *
 * Firefox's multi-process compositor hands rendered frames from the content
 * process to the UI process as a shared memory object: the UI process creates
 * memfd_create(), the content process receives the fd over an AF_UNIX socket
 * with SCM_RIGHTS, mmaps it MAP_SHARED, draws, and the UI process must observe
 * those writes.  tests/linux/ipc.c covers memfd and SCM_RIGHTS, but both of its
 * ends are pthreads sharing one fd table and one address space
 * (CLONE_VM|CLONE_FILES), so it cannot catch a bug in the cross-process case.
 *
 * This probe uses two real processes (fork + exec of itself), each with its
 * own fd table and page tables:
 *
 *   parent: memfd_create, ftruncate, mmap MAP_SHARED, write pattern A
 *           -> send fd over SOCK_STREAM SCM_RIGHTS
 *   child:  recvmsg, fstat size, mmap MAP_SHARED, verify pattern A,
 *           write pattern B, exit 0
 *   parent: waitpid, verify pattern B in its own mapping
 *
 * Markers are machine-checkable:
 *   XPROC-OK MEMFD-CREATE|FTRUNCATE|SEND|RECV|FSTAT-SIZE|MAP|SEE-PARENT|
 *           CHILD-WRITE|SEE-CHILD|EXIT-0
 *   XPROC-FAIL <reason>
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_memfd_create
#define SYS_memfd_create 319
#endif
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#endif
#ifndef MFD_ALLOW_SEALING
#define MFD_ALLOW_SEALING 0x0002U
#endif
#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#endif
#ifndef F_GET_SEALS
#define F_GET_SEALS 1034
#endif
#ifndef F_SEAL_SHRINK
#define F_SEAL_SHRINK 0x0002
#endif
#ifndef F_SEAL_GROW
#define F_SEAL_GROW 0x0004
#endif
#ifndef F_SEAL_WRITE
#define F_SEAL_WRITE 0x0008
#endif

#define MAP_LEN 65536UL
#define PATTERN_A 0xa5
#define PATTERN_B 0x5a

static int failures;

static void ok(const char *what) {
    printf("XPROC-OK %s\n", what);
    fflush(stdout);
}

static void fail(const char *what, const char *why) {
    printf("XPROC-FAIL %s: %s\n", what, why ? why : "error");
    fflush(stdout);
    failures++;
}

/* ---- child ------------------------------------------------------------- */
static int child_main(int sock) {
    char data[4] = {0};
    char cbuf[CMSG_SPACE(sizeof(int))];
    struct iovec iov = {.iov_base = data, .iov_len = sizeof data};
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    memset(cbuf, 0, sizeof cbuf);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf;
    msg.msg_controllen = sizeof cbuf;

    ssize_t n = recvmsg(sock, &msg, 0);
    if (n != (ssize_t)sizeof data) {
        fail("RECV", strerror(errno));
        return 1;
    }
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    if (!c || c->cmsg_level != SOL_SOCKET || c->cmsg_type != SCM_RIGHTS ||
        c->cmsg_len != CMSG_LEN(sizeof(int))) {
        fail("RECV", "missing/malformed SCM_RIGHTS");
        return 1;
    }
    int fd = -1;
    memcpy(&fd, CMSG_DATA(c), sizeof fd);
    if (fd < 0) {
        fail("RECV", "negative fd");
        return 1;
    }
    ok("RECV");

    struct stat st;
    if (fstat(fd, &st) != 0) {
        fail("FSTAT-SIZE", strerror(errno));
        return 1;
    }
    if ((unsigned long)st.st_size != MAP_LEN) {
        char buf[96];
        snprintf(buf, sizeof buf, "st_size=%lld want %lu",
                 (long long)st.st_size, MAP_LEN);
        fail("FSTAT-SIZE", buf);
        return 1;
    }
    ok("FSTAT-SIZE");

    int cseals = fcntl(fd, F_GET_SEALS);
    if (cseals < 0 || (cseals & (F_SEAL_SHRINK | F_SEAL_GROW)) == 0) {
        fail("RECV-SEALS", "seal state did not survive SCM_RIGHTS");
        return 1;
    }
    ok("RECV-SEALS");

    unsigned char *p = mmap(NULL, MAP_LEN, PROT_READ | PROT_WRITE, MAP_SHARED,
                            fd, 0);
    if (p == MAP_FAILED) {
        fail("MAP", strerror(errno));
        return 1;
    }
    for (unsigned long i = 0; i < MAP_LEN; i += 4096) {
        if (p[i] != PATTERN_A) {
            char buf[96];
            snprintf(buf, sizeof buf, "byte %lu = 0x%02x want 0x%02x", i,
                     p[i], PATTERN_A);
            fail("SEE-PARENT", buf);
            return 1;
        }
    }
    ok("SEE-PARENT");

    /* Write the child pattern the parent must observe. */
    for (unsigned long i = 0; i < MAP_LEN; i++) {
        p[i] = (unsigned char)(PATTERN_B ^ (unsigned char)(i & 0xff));
    }
    if (msync(p, MAP_LEN, MS_SYNC) != 0 && errno != EINVAL) {
        /* msync is not required for MAP_SHARED coherency. */
    }
    ok("CHILD-WRITE");
    return 0;
}

/* ---- parent ------------------------------------------------------------ */
int main(int argc, char **argv) {
    if (argc > 2 && strcmp(argv[1], "--child") == 0) {
        return child_main(atoi(argv[2]));
    }

    printf("xproc-memfd: cross-process SCM_RIGHTS + MAP_SHARED memfd\n");
    fflush(stdout);

    /* Firefox's IPC SharedMap is created with MFD_ALLOW_SEALING and sealed;
     * the seal state travels with the fd and the receiver checks it. */
    int fd = (int)syscall(SYS_memfd_create, "xproc-shm",
                          MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) {
        fail("MEMFD-CREATE", strerror(errno));
        printf("XPROC: FAIL\n");
        return 1;
    }
    ok("MEMFD-CREATE");

    if (ftruncate(fd, (off_t)MAP_LEN) != 0) {
        fail("FTRUNCATE", strerror(errno));
        printf("XPROC: FAIL\n");
        return 1;
    }
    ok("FTRUNCATE");

    /* Seal after sizing but before mapping: this is the order Firefox uses
     * (size, add seals, then share).  A writable mapping does not block
     * SHRINK/GROW seals. */
    if (fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW) != 0) {
        fail("ADD-SEALS", strerror(errno));
        printf("XPROC: FAIL\n");
        return 1;
    }
    int seals = fcntl(fd, F_GET_SEALS);
    if (seals < 0 || (seals & (F_SEAL_SHRINK | F_SEAL_GROW)) !=
                         (F_SEAL_SHRINK | F_SEAL_GROW)) {
        fail("GET-SEALS", "seals did not stick");
        printf("XPROC: FAIL\n");
        return 1;
    }
    ok("SEALS");

    /* Gecko's ipc::SharedMemory::Freeze() seals with F_SEAL_WRITE.  Linux
     * allows that once no writable mapping exists, so a map/unmap cycle must
     * not leave a permanent EBUSY behind. */
    {
        void *tmp = mmap(NULL, MAP_LEN, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (tmp == MAP_FAILED) {
            fail("MAP-UNMAP", strerror(errno));
            printf("XPROC: FAIL\n");
            return 1;
        }
        munmap(tmp, MAP_LEN);
        if (fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) != 0) {
            char buf[96];
            snprintf(buf, sizeof buf, "F_SEAL_WRITE after munmap: %s", strerror(errno));
            fail("FREEZE", buf);
            printf("XPROC: FAIL\n");
            return 1;
        }
    }
    ok("FREEZE");

    unsigned char *p = mmap(NULL, MAP_LEN, PROT_READ | PROT_WRITE, MAP_SHARED,
                            fd, 0);
    if (p == MAP_FAILED) {
        fail("PARENT-MAP", strerror(errno));
        printf("XPROC: FAIL\n");
        return 1;
    }
    for (unsigned long i = 0; i < MAP_LEN; i++) {
        p[i] = (unsigned char)(PATTERN_A ^ (unsigned char)(i & 0xff));
    }
    /* Parent pattern is PATTERN_A at page starts; keep the child check simple
     * by making page starts exactly PATTERN_A. */
    for (unsigned long i = 0; i < MAP_LEN; i += 4096) {
        p[i] = PATTERN_A;
    }

    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) {
        fail("SOCKETPAIR", strerror(errno));
        printf("XPROC: FAIL\n");
        return 1;
    }

    pid_t pid = fork();
    if (pid < 0) {
        fail("FORK", strerror(errno));
        printf("XPROC: FAIL\n");
        return 1;
    }
    if (pid == 0) {
        close(sv[0]);
        close(fd);
        char arg[16];
        snprintf(arg, sizeof arg, "%d", sv[1]);
        execl("/disk/bin/xproc", "xproc", "--child", arg, (char *)NULL);
        _exit(127);
    }
    close(sv[1]);

    char data[4] = "go!";
    char cbuf[CMSG_SPACE(sizeof(int))];
    memset(cbuf, 0, sizeof cbuf);
    struct iovec iov = {.iov_base = data, .iov_len = sizeof data};
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf;
    msg.msg_controllen = sizeof cbuf;
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(c), &fd, sizeof fd);

    if (sendmsg(sv[0], &msg, 0) != (ssize_t)sizeof data) {
        fail("SEND", strerror(errno));
        printf("XPROC: FAIL\n");
        return 1;
    }
    ok("SEND");

    int status = 0;
    if (waitpid(pid, &status, 0) != pid) {
        fail("WAITPID", strerror(errno));
        printf("XPROC: FAIL\n");
        return 1;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fail("EXIT-0", "child did not exit 0");
        printf("XPROC: FAIL\n");
        return 1;
    }
    ok("EXIT-0");

    /* The child mapped the same memfd in a separate address space and wrote
     * it.  The parent's live mapping must show those bytes: this is exactly
     * how a content process hands a rendered frame to the UI process. */
    for (unsigned long i = 0; i < MAP_LEN; i++) {
        unsigned char want = (unsigned char)(PATTERN_B ^ (unsigned char)(i & 0xff));
        if (p[i] != want) {
            char buf[96];
            snprintf(buf, sizeof buf, "byte %lu = 0x%02x want 0x%02x", i,
                     p[i], want);
            fail("SEE-CHILD", buf);
            printf("XPROC: FAIL\n");
            return 1;
        }
    }
    ok("SEE-CHILD");
    munmap(p, MAP_LEN);
    close(fd);
    close(sv[0]);

    printf("XPROC: %s (%d failure%s)\n", failures ? "FAIL" : "PASS", failures,
           failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
