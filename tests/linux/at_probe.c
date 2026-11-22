/* Linux path/directory and resource syscall probe.
 *
 * Exercises getdents64 via opendir/readdir, the *at path calls, prctl,
 * getrusage and sysinfo through the in-tree Linux loader/glibc.
 */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/sysinfo.h>
#include <unistd.h>

int main(void) {
    int fail = 0;

    DIR *d = opendir("/disk");
    if (!d) {
        perror("opendir /disk");
        return 2;
    }
    int entries = 0;
    struct dirent *de;
    while ((de = readdir(d)) != NULL) {
        entries++;
    }
    closedir(d);
    printf("DIR-OK entries=%d\n", entries);
    if (entries < 3) {
        printf("DIR-FAIL too few entries\n");
        fail++;
    }

    if (mkdirat(AT_FDCWD, "/tmp/atprobe-dir", 0755) != 0) {
        perror("mkdirat");
        fail++;
    }
    if (renameat(AT_FDCWD, "/tmp/atprobe-dir", AT_FDCWD, "/tmp/atprobe-dir2") != 0) {
        perror("renameat");
        fail++;
    }
    if (faccessat(AT_FDCWD, "/tmp/atprobe-dir2", F_OK, 0) != 0) {
        perror("faccessat");
        fail++;
    }
    if (unlinkat(AT_FDCWD, "/tmp/atprobe-dir2", AT_REMOVEDIR) != 0) {
        perror("unlinkat");
        fail++;
    }
    printf("AT-OK\n");

    char setname[16] = "atprobe";
    char got[16] = {0};
    if (prctl(PR_SET_NAME, setname, 0, 0, 0) != 0) {
        perror("prctl SET_NAME");
        fail++;
    }
    if (prctl(PR_GET_NAME, got, 0, 0, 0) != 0) {
        perror("prctl GET_NAME");
        fail++;
    }
    printf("PRCTL-OK name=%s\n", got);
    if (strcmp(got, "atprobe") != 0) {
        printf("PRCTL-FAIL name mismatch\n");
        fail++;
    }

    struct rusage ru;
    if (getrusage(RUSAGE_SELF, &ru) != 0) {
        perror("getrusage");
        fail++;
    } else {
        printf("RUSAGE-OK\n");
    }

    struct sysinfo si;
    if (sysinfo(&si) != 0) {
        perror("sysinfo");
        fail++;
    } else {
        printf("SYSINFO-OK uptime=%ld totalram=%lu\n",
               (long)si.uptime, (unsigned long)si.totalram);
        if (si.totalram == 0) {
            printf("SYSINFO-FAIL totalram zero\n");
            fail++;
        }
    }

    printf(fail ? "AT-FAIL %d\n" : "AT-PROBE-OK\n", fail);
    return fail ? 1 : 0;
}
