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
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/sysinfo.h>
#include <unistd.h>

/* renameat2(2) and its flags are glibc 2.28+ / _GNU_SOURCE territory; the
 * probe declares them itself so it builds against any host glibc. */
#ifndef RENAME_NOREPLACE
#define RENAME_NOREPLACE (1 << 0)
#endif
#ifndef RENAME_EXCHANGE
#define RENAME_EXCHANGE (1 << 1)
#endif
#ifndef RENAME_WHITEOUT
#define RENAME_WHITEOUT (1 << 2)
#endif
extern int renameat2(int olddirfd, const char *oldpath, int newdirfd,
                     const char *newpath, unsigned int flags);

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

    /* renameat2(2) flag semantics.  All three variants were previously
     * rejected with EINVAL, which silently broke `mv -n`/`mv -T`, dpkg's
     * unpack path and systemd's atomic-write helper.  Each assertion below
     * distinguishes the flags from plain rename, so a regression to "accept
     * the flag but ignore it" fails here rather than passing. */
    {
        int f1 = open("/tmp/rn2-a", O_CREAT | O_WRONLY | O_TRUNC, 0644);
        int f2 = open("/tmp/rn2-b", O_CREAT | O_WRONLY | O_TRUNC, 0644);
        if (f1 < 0 || f2 < 0) {
            perror("renameat2 setup");
            fail++;
        } else {
            if (write(f1, "AAA", 3) != 3 || write(f2, "BBB", 3) != 3) {
                perror("renameat2 write");
                fail++;
            }
        }
        if (f1 >= 0) close(f1);
        if (f2 >= 0) close(f2);

        /* NOREPLACE onto an existing name must be EEXIST and must not have
         * replaced it: a plain rename here would return 0 and clobber b. */
        errno = 0;
        if (renameat2(AT_FDCWD, "/tmp/rn2-a", AT_FDCWD, "/tmp/rn2-b",
                      RENAME_NOREPLACE) != -1 || errno != EEXIST) {
            printf("RENAME2-FAIL noreplace errno=%d\n", errno);
            fail++;
        } else {
            printf("RENAME2-OK noreplace=EEXIST\n");
        }

        /* NOREPLACE onto a free name must succeed. */
        errno = 0;
        if (renameat2(AT_FDCWD, "/tmp/rn2-a", AT_FDCWD, "/tmp/rn2-c",
                      RENAME_NOREPLACE) != 0 || access("/tmp/rn2-c", F_OK) != 0) {
            printf("RENAME2-FAIL noreplace-free errno=%d\n", errno);
            fail++;
        } else {
            printf("RENAME2-OK noreplace-free\n");
        }

        /* EXCHANGE must swap contents and leave both names present. */
        errno = 0;
        if (renameat2(AT_FDCWD, "/tmp/rn2-c", AT_FDCWD, "/tmp/rn2-b",
                      RENAME_EXCHANGE) != 0) {
            printf("RENAME2-FAIL exchange errno=%d\n", errno);
            fail++;
        } else {
            char buf[8];
            int fc = open("/tmp/rn2-c", O_RDONLY);
            int fb = open("/tmp/rn2-b", O_RDONLY);
            ssize_t nc = fc >= 0 ? read(fc, buf, sizeof(buf)) : -1;
            int c_ok = (nc == 3 && memcmp(buf, "BBB", 3) == 0);
            ssize_t nb = fb >= 0 ? read(fb, buf, sizeof(buf)) : -1;
            int b_ok = (nb == 3 && memcmp(buf, "AAA", 3) == 0);
            if (fc >= 0) close(fc);
            if (fb >= 0) close(fb);
            if (!c_ok || !b_ok) {
                printf("RENAME2-FAIL exchange contents c=%d b=%d\n",
                       c_ok, b_ok);
                fail++;
            } else {
                printf("RENAME2-OK exchange-swapped\n");
            }
        }

        /* EXCHANGE against a missing name must be ENOENT, never a create. */
        errno = 0;
        if (renameat2(AT_FDCWD, "/tmp/rn2-b", AT_FDCWD, "/tmp/rn2-missing",
                      RENAME_EXCHANGE) != -1 || errno != ENOENT) {
            printf("RENAME2-FAIL exchange-missing errno=%d\n", errno);
            fail++;
        } else {
            printf("RENAME2-OK exchange-missing=ENOENT\n");
        }

        /* WHITEOUT is a real overlayfs feature this kernel has no on-disk
         * encoding for; it must report EOPNOTSUPP rather than fake success. */
        errno = 0;
        if (renameat2(AT_FDCWD, "/tmp/rn2-b", AT_FDCWD, "/tmp/rn2-w",
                      RENAME_WHITEOUT) != -1 || errno != EOPNOTSUPP) {
            printf("RENAME2-FAIL whiteout errno=%d\n", errno);
            fail++;
        } else {
            printf("RENAME2-OK whiteout=EOPNOTSUPP\n");
        }

        /* An unknown flag bit must be EINVAL, not silently ignored. */
        errno = 0;
        if (renameat2(AT_FDCWD, "/tmp/rn2-b", AT_FDCWD, "/tmp/rn2-z", 0x80) != -1 ||
            errno != EINVAL) {
            printf("RENAME2-FAIL unknown-flag errno=%d\n", errno);
            fail++;
        } else {
            printf("RENAME2-OK unknown-flag=EINVAL\n");
        }

        unlink("/tmp/rn2-b");
        unlink("/tmp/rn2-c");
    }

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
        printf("RUSAGE-OK maxrss=%ld minflt=%ld majflt=%ld nvcsw=%ld nivcsw=%ld\n",
               (long)ru.ru_maxrss, (long)ru.ru_minflt, (long)ru.ru_majflt,
               (long)ru.ru_nvcsw, (long)ru.ru_nivcsw);
        // The struct used to be written as 144 zero bytes, so every consumer
        // (top, time(1), a shell's job accounting) saw a process that had
        // never faulted, never switched and used no memory.
        if (ru.ru_maxrss <= 0) {
            printf("RUSAGE-FAIL maxrss=%ld, expected resident KiB\n",
                   (long)ru.ru_maxrss);
            fail++;
        }
        // utime+stime must be structurally valid.
        long long cpu_us = (long long)ru.ru_utime.tv_sec * 1000000
                         + ru.ru_utime.tv_usec
                         + (long long)ru.ru_stime.tv_sec * 1000000
                         + ru.ru_stime.tv_usec;
        printf("RUSAGE-CPU utime=%ld.%06ld stime=%ld.%06ld\n",
               (long)ru.ru_utime.tv_sec, (long)ru.ru_utime.tv_usec,
               (long)ru.ru_stime.tv_sec, (long)ru.ru_stime.tv_usec);
        if (cpu_us < 0) {
            printf("RUSAGE-FAIL negative cpu time\n");
            fail++;
        }
    }

    // Force a known number of demand-zero faults instead of hoping for
    // incidental ones: this kernel faults anonymous mappings lazily, so
    // touching N fresh pages must add at least N minor faults.  Without this
    // the fault counters could stay zero forever and the assertion above
    // would still pass.
    {
        const size_t pages = 64;
        const size_t len = pages * 4096;
        struct rusage before, after;
        if (getrusage(RUSAGE_SELF, &before) != 0) {
            perror("getrusage before fault");
            fail++;
        }
        volatile unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE,
                                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) {
            perror("mmap fault probe");
            fail++;
        } else {
            for (size_t i = 0; i < pages; i++) {
                p[i * 4096] = (unsigned char)i;
            }
            if (getrusage(RUSAGE_SELF, &after) != 0) {
                perror("getrusage after fault");
                fail++;
            }
            long dmin = (long)(after.ru_minflt - before.ru_minflt);
            long dmaj = (long)(after.ru_majflt - before.ru_majflt);
            printf("RUSAGE-FAULTS minflt_delta=%ld majflt_delta=%ld\n", dmin, dmaj);
            if (dmin < (long)pages) {
                printf("RUSAGE-FAIL minflt_delta=%ld, expected >= %ld demand "
                       "faults\n", dmin, (long)pages);
                fail++;
            }
            if (dmaj != 0) {
                printf("RUSAGE-FAIL majflt_delta=%ld for anonymous pages\n", dmaj);
                fail++;
            }
            // A touched page must be resident: maxrss has to cover it.
            if (after.ru_maxrss <= before.ru_maxrss) {
                printf("RUSAGE-FAIL maxrss did not grow (%ld -> %ld) after "
                       "touching %ld pages\n", (long)before.ru_maxrss,
                       (long)after.ru_maxrss, (long)pages);
                fail++;
            }
            munmap((void *)p, len);
        }
    }

    // Context switches: blocking on a short sleep guarantees at least one
    // voluntary switch.  The old all-zero struct made this unreachable.
    {
        struct rusage before, after;
        if (getrusage(RUSAGE_SELF, &before) != 0) {
            perror("getrusage before sleep");
            fail++;
        }
        usleep(20000);
        if (getrusage(RUSAGE_SELF, &after) != 0) {
            perror("getrusage after sleep");
            fail++;
        }
        long dv = (long)(after.ru_nvcsw - before.ru_nvcsw);
        printf("RUSAGE-SWITCHES nvcsw_delta=%ld nivcsw=%ld\n",
               dv, (long)after.ru_nivcsw);
        if (dv < 1) {
            printf("RUSAGE-FAIL nvcsw_delta=%ld, expected a voluntary switch "
                   "while blocked in usleep\n", dv);
            fail++;
        }
    }

    // RUSAGE_CHILDREN must be structurally valid even before a child exits.
    struct rusage ruc;
    if (getrusage(RUSAGE_CHILDREN, &ruc) != 0) {
        perror("getrusage CHILDREN");
        fail++;
    } else {
        printf("RUSAGE-CHILDREN-OK cutime=%ld cstime=%ld\n",
               (long)ruc.ru_utime.tv_sec, (long)ruc.ru_stime.tv_sec);
    }

    struct sysinfo si;
    if (sysinfo(&si) != 0) {
        perror("sysinfo");
        fail++;
    } else {
        printf("SYSINFO-OK uptime=%ld totalram=%lu procs=%u mem_unit=%u\n",
               (long)si.uptime, (unsigned long)si.totalram,
               (unsigned)si.procs, (unsigned)si.mem_unit);
        if (si.totalram == 0) {
            printf("SYSINFO-FAIL totalram zero\n");
            fail++;
        }
        if (si.freeram > si.totalram) {
            printf("SYSINFO-FAIL freeram %lu > totalram %lu\n",
                   (unsigned long)si.freeram, (unsigned long)si.totalram);
            fail++;
        }
        /* loads[] used to be deliberately zero because no sampling existed.
         * The scheduler now folds the runnable count into real 1/5/15-minute
         * averages every 5 s, so a system that has been up for a while has
         * sampled at least once and avenrun[0] must have moved off zero --
         * this process alone has been runnable.  Asserting only "does not
         * crash" is what let the zeros survive. */
        if (si.loads[0] == 0 && si.uptime > 10) {
            printf("SYSINFO-FAIL loads[0] still zero after %lds uptime\n",
                   (long)si.uptime);
            fail++;
        }
        printf("SYSINFO-LOADS-OK a=%lu b=%lu c=%lu\n",
               (unsigned long)si.loads[0], (unsigned long)si.loads[1],
               (unsigned long)si.loads[2]);
        // `procs` used to be a hardcoded 1 while this probe alone has several
        // threads live, so any monitoring tool reading it saw a fake process
        // count.  The kernel now counts the live task table.
        if (si.procs < 2) {
            printf("SYSINFO-FAIL procs=%u, expected the live task count\n",
                   (unsigned)si.procs);
            fail++;
        }
        if (si.mem_unit != 1) {
            printf("SYSINFO-FAIL mem_unit=%u, expected 1 (byte units)\n",
                   (unsigned)si.mem_unit);
            fail++;
        }
        if (si.uptime <= 0) {
            printf("SYSINFO-FAIL uptime=%ld\n", (long)si.uptime);
            fail++;
        }
    }

    printf(fail ? "AT-FAIL %d\n" : "AT-PROBE-OK\n", fail);
    return fail ? 1 : 0;
}
