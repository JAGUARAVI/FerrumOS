/* Cross-process SCM_RIGHTS: pass a Unix socket fd from parent to forked child.
 *
 * tests/linux/ipc.c deliberately uses CLONE_FILES threads, so its SCM_RIGHTS
 * coverage shares one fd table.  AudioIPC (Firefox's sandboxed cubeb server)
 * passes a socketpair end from the UI process to a separate content process;
 * this probe covers exactly that shape.  It is a regression probe for the
 * kernel, not a Firefox test.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static void fail(const char *what) {
    printf("XPROC-SCM-FAIL %s errno=%d (%s)\n", what, errno, strerror(errno));
    _exit(1);
}

int main(void) {
    int sv[2];   /* payload socketpair */
    int tx[2];   /* fd-passing socketpair */
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0)
        fail("payload socketpair");
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, tx) != 0)
        fail("control socketpair");

    pid_t pid = fork();
    if (pid < 0)
        fail("fork");
    if (pid == 0) {
        /* Child: receive one fd and write the marker through it. */
        close(sv[0]);
        close(tx[0]);
        char byte = 0;
        struct iovec iov = {.iov_base = &byte, .iov_len = 1};
        char ctrl[CMSG_SPACE(sizeof(int))];
        memset(ctrl, 0, sizeof ctrl);
        struct msghdr msg;
        memset(&msg, 0, sizeof msg);
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctrl;
        msg.msg_controllen = sizeof ctrl;
        ssize_t n = recvmsg(tx[1], &msg, 0);
        if (n < 0)
            fail("child recvmsg");
        struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
        if (!cm || cm->cmsg_level != SOL_SOCKET || cm->cmsg_type != SCM_RIGHTS)
            fail("child no SCM_RIGHTS");
        int fd;
        memcpy(&fd, CMSG_DATA(cm), sizeof fd);
        const char *msg_out = "XPROC-SCM-OK\n";
        ssize_t w = write(fd, msg_out, strlen(msg_out));
        if (w != (ssize_t)strlen(msg_out))
            fail("child write through passed socket");
        close(fd);
        close(tx[1]);
        _exit(0);
    }

    /* Parent: pass sv[1] and read the marker from sv[0].  Keep sv[1] open
       until sendmsg() so the receiver gets a live description; closing it
       first would pass a stale descriptor number. */
    close(tx[1]);
    char byte = 'x';
    struct iovec iov = {.iov_base = &byte, .iov_len = 1};
    char ctrl[CMSG_SPACE(sizeof(int))];
    memset(ctrl, 0, sizeof ctrl);
    struct msghdr msg;
    memset(&msg, 0, sizeof msg);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl;
    msg.msg_controllen = sizeof ctrl;
    struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
    cm->cmsg_level = SOL_SOCKET;
    cm->cmsg_type = SCM_RIGHTS;
    cm->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(cm), &sv[1], sizeof sv[1]);
    if (sendmsg(tx[0], &msg, 0) < 0)
        fail("parent sendmsg");
    close(sv[1]);

    char buf[64];
    memset(buf, 0, sizeof buf);
    ssize_t r = read(sv[0], buf, sizeof buf - 1);
    if (r <= 0)
        fail("parent read");
    printf("%s", buf);
    if (strstr(buf, "XPROC-SCM-OK") == NULL) {
        printf("XPROC-SCM-FAIL wrong payload: %s\n", buf);
        return 1;
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0) {
        printf("XPROC-SCM-FAIL child status=%d\n", status);
        return 1;
    }
    close(sv[0]);
    close(tx[0]);
    printf("XPROC-SCM-ALL-OK\n");
    return 0;
}
