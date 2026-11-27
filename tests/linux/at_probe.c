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
#include <sys/wait.h>
#include <time.h>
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

/* PR_SET_PDEATHSIG does not necessarily exist in the host headers this probe
 * builds against; the numbers are stable in Linux and in the guest. */
#ifndef PR_SET_PDEATHSIG
#define PR_SET_PDEATHSIG 1
#endif
#ifndef PR_GET_PDEATHSIG
#define PR_GET_PDEATHSIG 2
#endif

#include <signal.h>
#include <sys/wait.h>

static int pdeathsig_death_fd = -1;

static void pdeathsig_handler(int sig) {
    (void)sig;
    if (pdeathsig_death_fd >= 0) {
        ssize_t r = write(pdeathsig_death_fd, "D", 1);
        (void)r;
    }
}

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

    /* PR_SET_PDEATHSIG used to return 0 while storing nothing, so a
     * supervisor that armed it to clean up a helper was never told.  This
     * exercises the whole feature: the getter must read back what was set,
     * an invalid signal must be EINVAL, and a real child must actually
     * receive the signal when its parent dies. */
    {
        int got_sig = -1;
        if (prctl(PR_SET_PDEATHSIG, SIGTERM, 0, 0, 0) != 0) {
            printf("PDEATHSIG-FAIL set errno=%d\n", errno);
            fail++;
        } else if (prctl(PR_GET_PDEATHSIG, &got_sig, 0, 0, 0) != 0 ||
                   got_sig != SIGTERM) {
            printf("PDEATHSIG-FAIL get=%d errno=%d\n", got_sig, errno);
            fail++;
        } else {
            printf("PDEATHSIG-OK roundtrip=%d\n", got_sig);
        }
        /* An unrepresentable or uncatchable signal must be rejected; a
         * "store whatever" implementation would accept it. */
        errno = 0;
        if (prctl(PR_SET_PDEATHSIG, SIGKILL, 0, 0, 0) != -1 || errno != EINVAL) {
            printf("PDEATHSIG-FAIL sigkill-accepted errno=%d\n", errno);
            fail++;
        } else {
            printf("PDEATHSIG-OK sigkill=EINVAL\n");
        }
        /* Disable it again so the delivery test below is the only user. */
        prctl(PR_SET_PDEATHSIG, 0, 0, 0, 0);

        /* Delivery: parent -> child -> grandchild, where the *child* dies.
         * The grandchild arms SIGUSR1 and parks; when its parent exits it
         * must be signalled and its handler must run.  Two pipes make the
         * handshake race-free:
         *   ready: grandchild -> child   ("armed, you may exit")
         *   death: grandchild -> probe   ("the signal arrived and ran")
         * The grandchild is reparented to the reaper, so the probe cannot
         * waitpid on it; a handler that writes a byte is the observable
         * proof that delivery happened rather than a timeout. */
        {
            int ready[2], death[2];
            if (pipe(ready) != 0 || pipe(death) != 0) {
                printf("PDEATHSIG-FAIL pipe errno=%d\n", errno);
                fail++;
            } else {
                pid_t mid = fork();
                if (mid == 0) {
                    /* Middle process: create the grandchild, then exit. */
                    close(ready[0]);
                    close(death[0]);
                    pid_t g = fork();
                    if (g == 0) {
                        /* Grandchild. */
                        struct sigaction sa;
                        memset(&sa, 0, sizeof(sa));
                        sa.sa_handler = pdeathsig_handler;
                        sigaction(SIGUSR1, &sa, NULL);
                        close(death[0]);
                        pdeathsig_death_fd = death[1];
                        if (prctl(PR_SET_PDEATHSIG, SIGUSR1, 0, 0, 0) != 0)
                            _exit(11);
                        /* If the parent already exited between fork and the
                         * prctl, Linux signals immediately; this kernel does
                         * not implement that check, so the handshake below
                         * guarantees the parent is still alive at this point. */
                        if (write(ready[1], "R", 1) != 1)
                            _exit(12);
                        for (;;) pause();
                        _exit(0);
                    }
                    char c = 0;
                    if (read(ready[0], &c, 1) != 1 || c != 'R')
                        _exit(13);
                    _exit(0); /* parent of the grandchild dies here */
                }
                if (mid > 0) {
                    int st = 0;
                    close(ready[1]);
                    close(death[1]);
                    waitpid(mid, &st, 0);
                    /* Bounded wait: the read end is non-blocking so a broken
                     * implementation fails the gate instead of hanging it. */
                    fcntl(death[0], F_SETFL, O_NONBLOCK);
                    int got = -1;
                    for (int spin = 0; spin < 4000; spin++) {
                        char b;
                        if (read(death[0], &b, 1) == 1) { got = b; break; }
                        usleep(1000);
                    }
                    if (got == 'D') {
                        printf("PDEATHSIG-OK delivered-on-parent-exit\n");
                    } else {
                        printf("PDEATHSIG-FAIL no-delivery got=%d\n", got);
                        fail++;
                    }
                    close(ready[0]);
                    close(death[0]);
                }
            }
        }
    }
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

    // wait4's fourth argument must report the child's usage, not zeros.  A
    // shell or time(1) that measures a child through wait4 otherwise sees a
    // process that used no CPU.
    {
        pid_t w = fork();
        if (w == 0) {
            struct timespec t0, t;
            clock_gettime(CLOCK_MONOTONIC, &t0);
            do {
                clock_gettime(CLOCK_MONOTONIC, &t);
            } while ((t.tv_sec - t0.tv_sec) * 1000000000L +
                     (t.tv_nsec - t0.tv_nsec) < 50000000L);
            _exit(7);
        }
        if (w < 0) {
            perror("fork wait4");
            fail++;
        } else {
            int st = 0;
            struct rusage cru;
            memset(&cru, 0xff, sizeof(cru));   /* prove it is written */
            pid_t r = wait4(w, &st, 0, &cru);
            if (r != w) {
                printf("WAIT4-RUSAGE-FAIL wait4=%ld errno=%d\n", (long)r, errno);
                fail++;
            } else if (!WIFEXITED(st) || WEXITSTATUS(st) != 7) {
                printf("WAIT4-RUSAGE-FAIL status=%x\n", st);
                fail++;
            } else {
                long long us = (long long)cru.ru_utime.tv_sec * 1000000
                             + cru.ru_utime.tv_usec
                             + (long long)cru.ru_stime.tv_sec * 1000000
                             + cru.ru_stime.tv_usec;
                printf("WAIT4-RUSAGE-OK cpu_us=%lld maxrss=%ld\n", us,
                       (long)cru.ru_maxrss);
                if (us <= 0) {
                    printf("WAIT4-RUSAGE-FAIL cpu_us=%lld, expected > 0\n", us);
                    fail++;
                }
                if (cru.ru_maxrss <= 0) {
                    printf("WAIT4-RUSAGE-FAIL maxrss=%ld\n", (long)cru.ru_maxrss);
                    fail++;
                }
            }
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
        /* loads[] used to be hardcoded zero because no sampling existed.
         * Asserting "loads[0] != 0" would be wrong in the other direction: an
         * idle guest genuinely has no runnable task at the sampling instant,
         * and Linux would print 0.00 too.  What proves the sampler works is
         * that a *sustained* runnable load moves the average off zero, so
         * fork a spin child, keep it runnable across at least one 5 s sample
         * window, and read again. */
        {
            pid_t spinner = fork();
            if (spinner == 0) {
                volatile unsigned long x = 0;
                for (;;) { x++; if (x == 0) _exit(0); }
            } else if (spinner < 0) {
                printf("SYSINFO-FAIL load spin fork errno=%d\n", errno);
                fail++;
            } else {
                /* Longer than LOAD_SAMPLE_MS (5 s) plus scheduling slack. */
                sleep(7);
                struct sysinfo si2;
                if (sysinfo(&si2) != 0) {
                    printf("SYSINFO-FAIL sysinfo reload errno=%d\n", errno);
                    fail++;
                } else if (si2.loads[0] == 0) {
                    printf("SYSINFO-FAIL loads[0] still zero with a "
                           "spinning child for 7s\n");
                    fail++;
                } else {
                    printf("SYSINFO-LOADS-LIVE a=%lu b=%lu c=%lu\n",
                           (unsigned long)si2.loads[0],
                           (unsigned long)si2.loads[1],
                           (unsigned long)si2.loads[2]);
                }
                kill(spinner, SIGKILL);
                waitpid(spinner, NULL, 0);
            }
        }
        printf("SYSINFO-LOADS-OK a=%lu b=%lu c=%lu\n",
               (unsigned long)si.loads[0], (unsigned long)si.loads[1],
               (unsigned long)si.loads[2]);
        /* `procs` used to be a hardcoded 1 while this probe alone has several
         * threads live, so any monitoring tool reading it saw a fake process
         * count.  The kernel now counts the live task table. */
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
