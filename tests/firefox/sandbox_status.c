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
 * Exit 0 when at least one Seccomp: 2 task was seen, 1 on timeout.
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

static int scan_once(void)
{
    int found = 0;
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
        printf("SANDBOX-PROC pid=%d tgid=%d name=%s seccomp=2 nnp=%d "
               "nspid=%s\n", pid, tgid, name, nnp, nspid);
        found++;
    }
    return found;
}

int main(int argc, char **argv)
{
    int timeout = argc > 1 ? atoi(argv[1]) : 120;
    if (timeout < 0)
        timeout = 0;
    time_t deadline = time(NULL) + timeout;
    for (;;) {
        int n = scan_once();
        if (n > 0) {
            printf("SANDBOX-PROC count=%d\n", n);
            return 0;
        }
        if (time(NULL) >= deadline)
            break;
        struct timespec ts = {0, 500 * 1000 * 1000};
        nanosleep(&ts, NULL);
    }
    printf("SANDBOX-PROC none timeout=%d\n", timeout);
    return 1;
}
