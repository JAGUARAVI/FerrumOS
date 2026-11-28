/* Sandbox evidence probe for the Firefox Wayland-window harness.
 *
 * Static Linux-ABI helper, injected as /disk/bin/sandbox-status.  It scans the
 * kernel's read-only /proc/<pid>/status files for a task with `Seccomp: 2`
 * and prints the fields the harness asserts.  It does not inspect or modify
 * Firefox; it only reads the kernel's live task state.
 *
 * usage: sandbox-status [timeout-seconds]
 *
 * Output (one line per sandboxed task):
 *   SANDBOX-PROC pid=4 tgid=4 name=Isolated Web Co seccomp=2 nnp=1 nspid=4
 *
 * Exit 0 when a live content-process leader (tgid == pid, name contains
 * "Content") with Seccomp: 2 was seen, 1 on timeout.  Socket/utility process
 * threads are also printed as evidence, but they are not the security
 * boundary: on a fast KVM boot the socket process starts before the content
 * process, and returning on the first Seccomp: 2 task would miss the leader.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define MAX_PID 1024
#define STATUS_MAX 8192

static int field(const char *buf, const char *key, char *out, size_t outn,
                 int *value)
{
    const char *p = strstr(buf, key);
    if (!p)
        return 0;
    p += strlen(key);
    while (*p == ' ' || *p == '\t')
        p++;
    const char *end = p;
    while (*end && *end != '\n')
        end++;
    if (value) {
        char tmp[64];
        size_t n = (size_t)(end - p);
        if (n >= sizeof(tmp))
            n = sizeof(tmp) - 1;
        memcpy(tmp, p, n);
        tmp[n] = 0;
        *value = atoi(tmp);
    }
    if (out && outn) {
        size_t n = (size_t)(end - p);
        if (n >= outn)
            n = outn - 1;
        memcpy(out, p, n);
        out[n] = 0;
    }
    return 1;
}

/* One scan can see the socket process before the content process exists, and
 * printing every task on every 500 ms retry would flood the serial log.  Print
 * each pid once; the harness only needs the final set of live leaders. */
static unsigned char printed[MAX_PID + 1];
static int last_total;

/* Linux `comm` is 15 bytes plus NUL.  Firefox's content leader is either
 * "Web Content" or, when the site-isolation remote type is used, the
 * truncated "Isolated Web Co".  Both are the content security boundary; a
 * socket/utility/worker thread is not. */
static int is_content_name(const char *name)
{
    return strstr(name, "Content") != NULL ||
           strstr(name, "Isolated Web Co") != NULL;
}

static int scan_once(void)
{
    int found = 0;
    int content = 0;
    for (int pid = 1; pid <= MAX_PID; pid++) {
        char path[64];
        char buf[STATUS_MAX + 1];
        snprintf(path, sizeof(path), "/proc/%d/status", pid);
        int fd = open(path, O_RDONLY);
        if (fd < 0)
            continue;
        ssize_t n = read(fd, buf, STATUS_MAX);
        close(fd);
        if (n <= 0)
            continue;
        buf[n] = 0;
        int seccomp = -1;
        if (!field(buf, "Seccomp:", NULL, 0, &seccomp) || seccomp != 2)
            continue;
        int nnp = -1;
        int tgid = -1;
        char name[64] = "?";
        char nspid[128] = "?";
        field(buf, "Name:", name, sizeof(name), NULL);
        field(buf, "Tgid:", NULL, 0, &tgid);
        field(buf, "NoNewPrivs:", NULL, 0, &nnp);
        field(buf, "NSpid:", nspid, sizeof(nspid), NULL);
        found++;
        int is_content = tgid == pid && is_content_name(name);
        /* A Firefox child renames its main thread (for example
         * `WebExtensions` -> `file:// Content`).  Printing each pid only once
         * would hide the content leader's current name from the harness even
         * though this scan matched it.  Reprint a pid whenever its current
         * name is a content leader; the probe exits on the first match, so
         * this cannot flood the log. */
        if (!printed[pid] || is_content) {
            printf("SANDBOX-PROC pid=%d tgid=%d name=%s seccomp=2 nnp=%d "
                   "nspid=%s\n", pid, tgid, name, nnp, nspid);
            printed[pid] = 1;
        }
        if (is_content)
            content++;
    }
    last_total = found;
    return content;
}

int main(int argc, char **argv)
{
    int timeout = argc > 1 ? atoi(argv[1]) : 120;
    if (timeout < 0)
        timeout = 0;
    time_t deadline = time(NULL) + timeout;
    for (;;) {
        if (scan_once() > 0) {
            printf("SANDBOX-PROC count=%d\n", last_total);
            return 0;
        }
        if (time(NULL) >= deadline)
            break;
        struct timespec ts = {0, 500 * 1000 * 1000};
        nanosleep(&ts, NULL);
    }
    if (last_total > 0) {
        /* No content leader, but report the seccomp tasks that were seen so
         * the harness's failure names the actual process set. */
        printf("SANDBOX-PROC count=%d\n", last_total);
    } else {
        printf("SANDBOX-PROC none timeout=%d\n", timeout);
    }
    return 1;
}
