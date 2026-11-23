// Linux namespace probe for FerrumOS.
//
// Exercises the implemented subset only: mount, UTS, PID and IPC namespaces.
// The test is intentionally split into parent/child processes with pipes so
// that isolation is observed from both sides rather than asserted from one
// task's own view.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;
static const char *mount_source = "ata1m";

static void ok(const char *tag) { printf("NS-%s-OK\n", tag); }

static void fail(const char *tag, const char *why) {
    printf("NS-FAIL %s: %s (errno=%d)\n", tag, why, errno);
    failures++;
}

static void expect_ok(const char *tag, long r) {
    if (r != 0) fail(tag, "syscall did not succeed");
    else ok(tag);
}

static void nodename_is(const char *want, const char *tag) {
    struct utsname u;
    if (uname(&u) != 0) { fail(tag, "uname failed"); return; }
    if (strcmp(u.nodename, want) != 0) {
        printf("NS-FAIL %s: nodename '%s' != '%s'\n", tag, u.nodename, want);
        failures++;
    } else {
        ok(tag);
    }
}

static int read_byte(int fd) {
    char c;
    return read(fd, &c, 1) == 1 ? (unsigned char)c : -1;
}

static void write_byte(int fd, char c) {
    if (write(fd, &c, 1) != 1) fail("PIPE", "write failed");
}

static void uts_test(int orig_uts) {
    int ready[2], go[2];
    if (pipe(ready) || pipe(go)) { fail("UTS", "pipe failed"); return; }
    pid_t pid = fork();
    if (pid < 0) { fail("UTS", "fork failed"); return; }
    if (pid == 0) {
        close(ready[0]); close(go[1]);
        if (syscall(SYS_unshare, CLONE_NEWUTS) != 0) {
            fail("UTS-CHILD", "unshare(CLONE_NEWUTS) failed");
            _exit(1);
        }
        const char *name = "ns-uts";
        if (syscall(SYS_sethostname, name, strlen(name)) != 0) {
            fail("UTS-CHILD", "sethostname failed");
            _exit(1);
        }
        if (syscall(SYS_setdomainname, "nsdom", 5) != 0) {
            fail("UTS-CHILD", "setdomainname failed");
            _exit(1);
        }
        struct utsname du;
        if (uname(&du) != 0 || strcmp(du.domainname, "nsdom") != 0) {
            fail("UTS-CHILD", "domainname not isolated");
            _exit(1);
        }
        nodename_is("ns-uts", "UTS-CHILD");
        pid_t g = fork();
        if (g == 0) {
            nodename_is("ns-uts", "UTS-INHERIT");
            _exit(0);
        }
        int st;
        if (g > 0) waitpid(g, &st, 0);
        write_byte(ready[1], 'R');
        read_byte(go[0]);
        _exit(0);
    }
    close(ready[1]); close(go[0]);
    if (read_byte(ready[0]) != 'R') { fail("UTS", "child did not become ready"); return; }
    nodename_is("ferrum", "UTS-PARENT");

    char path[64];
    snprintf(path, sizeof(path), "/proc/%d/ns/uts", (int)pid);
    int nfd = open(path, O_RDONLY);
    if (nfd < 0) {
        fail("SETNS-UTS", "open ns/uts failed");
    } else {
        if (syscall(SYS_setns, nfd, CLONE_NEWUTS) != 0) fail("SETNS-UTS", "setns failed");
        else {
            nodename_is("ns-uts", "SETNS-UTS");
            if (syscall(SYS_setns, orig_uts, CLONE_NEWUTS) != 0)
                fail("SETNS-UTS", "restore failed");
            else
                nodename_is("ferrum", "SETNS-UTS-RESTORE");
        }
        close(nfd);
    }
    write_byte(go[1], 'G');
    int st;
    waitpid(pid, &st, 0);
    close(ready[0]); close(go[1]);
}

static void mount_test(int orig_mnt) {
    int ready[2], go[2];
    if (pipe(ready) || pipe(go)) { fail("MNT", "pipe failed"); return; }
    pid_t pid = fork();
    if (pid < 0) { fail("MNT", "fork failed"); return; }
    if (pid == 0) {
        close(ready[0]); close(go[1]);
        if (syscall(SYS_unshare, CLONE_NEWNS) != 0) {
            fail("MNT-CHILD", "unshare(CLONE_NEWNS) failed");
            _exit(1);
        }
        long r = syscall(SYS_mount, mount_source, "/mnt/nsmnt", "ferrumfs2",
                         0UL, "");
        if (r != 0) {
            fail("MNT-CHILD", "mount failed");
            _exit(1);
        }
        struct stat st;
        struct statfs sf;
        if (stat("/mnt/nsmnt", &st) != 0 || !S_ISDIR(st.st_mode)) {
            fail("MNT-CHILD", "mountpoint is not a directory");
        } else if (statfs("/mnt/nsmnt", &sf) != 0) {
            fail("MNT-CHILD", "statfs failed");
        } else {
            ok("MNT-CHILD");
        }
        write_byte(ready[1], 'R');
        read_byte(go[0]);
        /* FFS2 images are seeded with three root fixtures by mkfs.  The VFS
         * refuses to unmount a non-empty root, so remove them in this private
         * view (the page-cache test does the same before its native umount). */
        unlink("/mnt/nsmnt/hello.txt");
        unlink("/mnt/nsmnt/data.bin");
        rmdir("/mnt/nsmnt/sub");
        if (syscall(SYS_umount2, "/mnt/nsmnt", 0) != 0) {
            fail("MNT-UMOUNT", "umount2 failed");
        } else if (stat("/mnt/nsmnt", &st) == 0) {
            fail("MNT-UMOUNT", "mountpoint still visible after umount");
        } else if (errno != ENOENT) {
            fail("MNT-UMOUNT", "unexpected errno after umount");
        } else {
            ok("MNT-UMOUNT");
        }
        _exit(0);
    }
    close(ready[1]); close(go[0]);
    if (read_byte(ready[0]) != 'R') { fail("MNT", "child did not become ready"); return; }
    struct stat st;
    if (stat("/mnt/nsmnt", &st) == 0) fail("MNT-PARENT", "private mount leaked to parent");
    else if (errno != ENOENT) fail("MNT-PARENT", "unexpected parent errno");
    else ok("MNT-PARENT");

    char path[64];
    snprintf(path, sizeof(path), "/proc/%d/ns/mnt", (int)pid);
    int nfd = open(path, O_RDONLY);
    if (nfd < 0) {
        fail("SETNS-MNT", "open ns/mnt failed");
    } else {
        if (syscall(SYS_setns, nfd, CLONE_NEWNS) != 0) fail("SETNS-MNT", "setns failed");
        else {
            if (stat("/mnt/nsmnt", &st) != 0) fail("SETNS-MNT", "child mount not visible");
            else ok("SETNS-MNT");
            if (syscall(SYS_setns, orig_mnt, CLONE_NEWNS) != 0)
                fail("SETNS-MNT", "restore failed");
            else if (stat("/mnt/nsmnt", &st) == 0)
                fail("SETNS-MNT", "restored namespace still sees private mount");
            else ok("SETNS-MNT-RESTORE");
        }
        close(nfd);
    }
    write_byte(go[1], 'G');
    int wst;
    waitpid(pid, &wst, 0);
    if (stat("/mnt/nsmnt", &st) == 0)
        fail("MNT-PARENT", "unmounted private mount became globally visible");
    close(ready[0]); close(go[1]);
}

static void ipc_test(int orig_ipc) {
    char before[64], after[64];
    ssize_t n1 = readlink("/proc/self/ns/ipc", before, sizeof(before) - 1);
    if (n1 <= 0) { fail("IPC", "readlink before failed"); return; }
    before[n1] = 0;
    if (syscall(SYS_unshare, CLONE_NEWIPC) != 0) { fail("IPC", "unshare failed"); return; }
    ssize_t n2 = readlink("/proc/self/ns/ipc", after, sizeof(after) - 1);
    if (n2 <= 0) { fail("IPC", "readlink after failed"); return; }
    after[n2] = 0;
    if (strcmp(before, after) == 0) fail("IPC", "namespace identity did not change");
    else ok("IPC-DIFF");
    ok("IPC");
    if (syscall(SYS_setns, orig_ipc, CLONE_NEWIPC) != 0)
        fail("IPC", "restore failed");
}

static void pid_test(void) {
    pid_t before = getpid();
    if (syscall(SYS_unshare, CLONE_NEWPID) != 0) { fail("PID", "unshare failed"); return; }
    if (getpid() != before) fail("PID", "unshare moved the caller");
    else ok("PID-CALLER");
    pid_t pid = fork();
    if (pid < 0) { fail("PID", "fork failed"); return; }
    if (pid == 0) {
        if (getpid() != 1) fail("PID-CHILD", "getpid != 1");
        else if (getppid() != 0) fail("PID-CHILD", "getppid != 0");
        else if (gettid() != 1) fail("PID-CHILD", "gettid != 1");
        else ok("PID-CHILD");
        if (kill(1, 0) != 0) fail("PID-KILL", "kill(1,0) failed");
        else if (kill(9999, 0) != -1 || errno != ESRCH)
            fail("PID-KILL", "kill(9999,0) did not report ESRCH");
        else ok("PID-KILL");
        pid_t g = fork();
        if (g == 0) {
            pid_t gp = getpid();
            pid_t gpp = getppid();
            pid_t gt = gettid();
            if (gp != 2) fail("PID-GRAND", "grandchild getpid != 2");
            else if (gpp != 1) {
                printf("NS-FAIL PID-GRAND: grandchild getppid=%d (want 1)\n", (int)gpp);
                failures++;
            } else if (gt != 2) fail("PID-GRAND", "grandchild gettid != 2");
            else ok("PID-GRAND");
            _exit(0);
        }
        int st;
        pid_t w = waitpid(g, &st, 0);
        if (w != 2) {
            printf("NS-FAIL PID-WAIT: waitpid returned %d (errno=%d)\n", (int)w, errno);
            failures++;
        } else {
            ok("PID-WAIT");
        }
        _exit(0);
    }
    int st;
    pid_t w = waitpid(pid, &st, 0);
    if (w != pid) fail("PID-PARENT", "parent waitpid did not return raw child pid");
    else ok("PID-PARENT");
}

static void negative_tests(int orig_uts) {
    errno = 0;
    if (syscall(SYS_unshare, CLONE_NEWNET) != -1 || errno != EINVAL)
        fail("NEG", "unshare(CLONE_NEWNET) was not EINVAL");
    errno = 0;
    if (syscall(SYS_unshare, CLONE_NEWUSER) != -1 || errno != EINVAL)
        fail("NEG", "unshare(CLONE_NEWUSER) was not EINVAL");
    errno = 0;
    if (syscall(SYS_unshare, 0) != 0) fail("NEG", "unshare(0) failed");
    errno = 0;
    if (syscall(SYS_setns, -1, CLONE_NEWUTS) != -1 || errno != EBADF)
        fail("NEG", "setns(-1) was not EBADF");
    errno = 0;
    if (syscall(SYS_setns, orig_uts, CLONE_NEWNET) != -1 || errno != EINVAL)
        fail("NEG", "setns with a mismatched type was not EINVAL");
    int p[2];
    if (pipe(p) == 0) {
        errno = 0;
        if (syscall(SYS_setns, p[0], CLONE_NEWUTS) != -1 || errno != EINVAL)
            fail("NEG", "setns on a pipe was not EINVAL");
        close(p[0]); close(p[1]);
    }
    errno = 0;
    if (syscall(SYS_mount, "ata1m", "/mnt/nsbad", "notafs",
                (unsigned long)MS_RDONLY, "") != -1 || errno != ENODEV)
        fail("NEG", "mount with an unknown fstype was not ENODEV");
    errno = 0;
    if (syscall(SYS_mount, "ata1m", "/", "ferrumfs2",
                (unsigned long)MS_RDONLY, "") != -1 || errno != EINVAL)
        fail("NEG", "mount on / was not EINVAL");
    errno = 0;
    if (syscall(SYS_umount2, "/mnt/does-not-exist", 0) != -1 || errno != EINVAL)
        fail("NEG", "umount2 of a missing mount was not EINVAL");
    char longname[65];
    memset(longname, 'x', sizeof(longname));
    errno = 0;
    if (syscall(SYS_sethostname, longname, sizeof(longname)) != -1 || errno != EINVAL)
        fail("NEG", "sethostname of 65 bytes was not EINVAL");
    ok("NEG");
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc > 1 && argv[1][0]) mount_source = argv[1];
    nodename_is("ferrum", "BASE");

    int orig_uts = open("/proc/self/ns/uts", O_RDONLY);
    int orig_mnt = open("/proc/self/ns/mnt", O_RDONLY);
    int orig_ipc = open("/proc/self/ns/ipc", O_RDONLY);
    if (orig_uts < 0 || orig_mnt < 0 || orig_ipc < 0) {
        fail("NSFD", "opening /proc/self/ns/* failed");
        return 1;
    }
    char link[64];
    ssize_t ln = readlink("/proc/self/ns/mnt", link, sizeof(link) - 1);
    if (ln > 0) link[ln] = 0;
    if (ln <= 0) fail("NSFD", "readlink of ns/mnt failed");
    else if (strncmp(link, "mnt:[", 5) != 0) {
        printf("NS-FAIL NSFD: ns symlink target '%s' malformed\n", link);
        failures++;
    } else ok("NSFD");

    negative_tests(orig_uts);
    uts_test(orig_uts);
    mount_test(orig_mnt);
    ipc_test(orig_ipc);
    pid_test();

    if (failures == 0) ok("PROBE");
    else printf("NS-PROBE-FAILED %d\n", failures);
    return failures ? 1 : 0;
}
