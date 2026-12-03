/*
 * Bounded X11 failure diagnostics: dump the Linux-ABI state of the
 * compositor/Xwayland/WM/probe/xeyes processes while an xeyes map is
 * outstanding.  Test fixture only; reads the read-only /proc layer.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void line(const char *pid, const char *name)
{
    char path[128];
    char buf[4096];
    FILE *f;
    snprintf(path, sizeof(path), "/proc/%s/%s", pid, name);
    f = fopen(path, "r");
    if (!f) {
        printf("PROCDUMP pid=%s %s=<open failed>\n", pid, name);
        return;
    }
    while (fgets(buf, sizeof(buf), f)) {
        if (strcmp(name, "maps") == 0) {
            if (strstr(buf, "libXt") || strstr(buf, "libXaw") ||
                strstr(buf, "libXmu") || strstr(buf, "libSM") ||
                strstr(buf, "libICE") || strstr(buf, "libX11") ||
                strstr(buf, "libxcb") || strstr(buf, "libXau") ||
                strstr(buf, "libXdmcp") || strstr(buf, "xeyes") ||
                strstr(buf, "libc.so"))
                printf("PROCDUMP pid=%s map %s", pid, buf);
        } else {
            printf("PROCDUMP pid=%s %s %s", pid, name, buf);
        }
    }
    fclose(f);
}

/* Global AF_UNIX table.  During an X client stall this distinguishes "never
 * called connect" from "connected but the server did not accept/answer":
 * every live endpoint, including a pending server endpoint, is listed. */
static void dump_net_unix(void)
{
    FILE *f = fopen("/proc/net/unix", "r");
    char buf[512];
    int printed = 0, total = 0;
    if (!f) {
        printf("PROCDUMP net-unix=<open failed>\n");
        return;
    }
    while (fgets(buf, sizeof(buf), f)) {
        total++;
        if (printed < 64) {
            printf("PROCDUMP unix %s", buf);
            printed++;
        }
    }
    fclose(f);
    printf("PROCDUMP unix-lines=%d\n", total);
}

int main(int argc, char **argv)
{
    int i;
    printf("PROCDUMP begin\n");
    for (i = 1; i < argc; i++) {
        const char *pid = argv[i];
        char path[128];
        char buf[4096];
        FILE *f;
        snprintf(path, sizeof(path), "/proc/%s/stat", pid);
        f = fopen(path, "r");
        if (!f) {
            printf("PROCDUMP pid=%s absent\n", pid);
            continue;
        }
        if (fgets(buf, sizeof(buf), f)) {
            /* state (3), minflt (10), majflt (12), utime (14), stime (15),
             * vsize (23), rss (24). */
            char *p = buf;
            char *fields[48] = {0};
            int n = 0;
            while (n < 48) {
                fields[n++] = p;
                p = strchr(p, ' ');
                if (!p) break;
                *p++ = 0;
            }
            if (n >= 24)
                printf("PROCDUMP pid=%s state=%s utime=%s stime=%s "
                       "minflt=%s majflt=%s vsize=%s rss=%s prio=%s "
                       "nice=%s processor=%s policy=%s\n",
                       pid, fields[2], fields[13], fields[14],
                       fields[9], fields[11], fields[22], fields[23],
                       n > 17 ? fields[17] : "?",
                       n > 18 ? fields[18] : "?",
                       n > 38 ? fields[38] : "?",
                       n > 40 ? fields[40] : "?");
        }
        fclose(f);
        line(pid, "wchan");
        line(pid, "status");
        line(pid, "sched");
        line(pid, "maps");
    }
    dump_net_unix();
    printf("PROCDUMP done\n");
    return 0;
}
