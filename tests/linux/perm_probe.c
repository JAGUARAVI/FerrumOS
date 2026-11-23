#define _GNU_SOURCE
/*
 * K-18 M1 credentials/VFS permission probe (static glibc, Linux ABI).
 *
 * Runs as root, exercises the credential getters/setters and the owners of
 * files it creates, then forks a child that drops to uid 1234/gid 5678 and
 * verifies DAC enforcement from the unprivileged side.  Markers:
 *   PERM-OK           all checks passed
 *   PERM-FAIL: ...    first failing check
 * Any failure exits non-zero, so abi_test.py can require both marker + exit 0.
 */
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

static int fails;
static void check(int cond, const char *what);

struct id_guard {
    unsigned id;
    unsigned guard;
};

static void getres_isolated(unsigned want_uid, unsigned want_gid) {
    struct id_guard ua = {0x11111111u, 0xA5A5A5A5u};
    struct id_guard ub = {0x22222222u, 0x5A5A5A5Au};
    struct id_guard uc = {0x33333333u, 0xC3C3C3C3u};
    struct id_guard ga = {0x44444444u, 0x3C3C3C3Cu};
    struct id_guard gb = {0x55555555u, 0x96969696u};
    struct id_guard gc = {0x66666666u, 0x69696969u};
    int ok = getresuid((uid_t *)&ua.id, (uid_t *)&ub.id, (uid_t *)&uc.id) == 0 &&
             getresgid((gid_t *)&ga.id, (gid_t *)&gb.id, (gid_t *)&gc.id) == 0 &&
             ua.id == want_uid && ub.id == want_uid && uc.id == want_uid &&
             ga.id == want_gid && gb.id == want_gid && gc.id == want_gid;
    ok = ok && ua.guard == 0xA5A5A5A5u && ub.guard == 0x5A5A5A5Au &&
         uc.guard == 0xC3C3C3C3u && ga.guard == 0x3C3C3C3Cu &&
         gb.guard == 0x96969696u && gc.guard == 0x69696969u;
    check(ok, "getresuid/getresgid write each pointer only");
}

static void check(int cond, const char *what) {
    if (!cond) {
        printf("PERM-FAIL: %s (errno=%d %s)\n", what, errno, strerror(errno));
        fails++;
    }
}

static void expect_errno(long rc, int want, const char *what) {
    if (rc != -1 || errno != want) {
        printf("PERM-FAIL: %s rc=%ld errno=%d (%s), want errno=%d\n",
               what, rc, errno, strerror(errno), want);
        fails++;
    }
}

static int fd_open(const char *p, int flags, mode_t mode) {
    int fd = open(p, flags, mode);
    if (fd < 0) {
        printf("PERM-FAIL: open %s: %s\n", p, strerror(errno));
        fails++;
    }
    return fd;
}

static void make_file(const char *p, mode_t mode) {
    int fd = fd_open(p, O_CREAT | O_RDWR | O_TRUNC, mode);
    if (fd >= 0) {
        if (write(fd, "x", 1) != 1) {
            printf("PERM-FAIL: write %s: %s\n", p, strerror(errno));
            fails++;
        }
        close(fd);
    }
}

static void mode_is(const char *p, mode_t want, const char *what) {
    struct stat st;
    if (stat(p, &st) != 0) {
        printf("PERM-FAIL: stat %s: %s\n", p, strerror(errno));
        fails++;
        return;
    }
    if ((st.st_mode & 07777) != want) {
        printf("PERM-FAIL: %s mode=%04o want=%04o\n", what,
               st.st_mode & 07777, want);
        fails++;
    }
}

static void owner_is(const char *p, uid_t uid, gid_t gid, const char *what) {
    struct stat st;
    if (stat(p, &st) != 0) {
        printf("PERM-FAIL: stat %s: %s\n", p, strerror(errno));
        fails++;
        return;
    }
    if (st.st_uid != uid || st.st_gid != gid) {
        printf("PERM-FAIL: %s owner=%u:%u want=%u:%u\n", what,
               (unsigned)st.st_uid, (unsigned)st.st_gid,
               (unsigned)uid, (unsigned)gid);
        fails++;
    }
}

static void root_phase(void) {
    struct stat st;
    uid_t ru, eu, su;
    gid_t rg, eg, sg;
    gid_t groups[4];
    int n;

    check(getuid() == 0 && geteuid() == 0, "root uid starts at 0");
    check(getgid() == 0 && getegid() == 0, "root gid starts at 0");
    check(getresuid(&ru, &eu, &su) == 0 && ru == 0 && eu == 0 && su == 0,
          "getresuid root");
    getres_isolated(0, 0);
    check(getresgid(&rg, &eg, &sg) == 0 && rg == 0 && eg == 0 && sg == 0,
          "getresgid root");

    /* umask is applied by the VFS at creation time. */
    mode_t oldmask = umask(077);
    unlink("/tmp/perm-umask");
    int fd = fd_open("/tmp/perm-umask", O_CREAT | O_RDWR, 0666);
    if (fd >= 0) {
        fstat(fd, &st);
        check((st.st_mode & 0777) == 0600, "umask(077) gives 0600");
        close(fd);
    }
    umask(oldmask);
    unlink("/tmp/perm-umask");

    if (stat("/tmp", &st) == 0) {
        check((st.st_mode & 07777) == 01777, "/tmp is sticky 1777");
    } else {
        printf("PERM-FAIL: stat /tmp: %s\n", strerror(errno));
        fails++;
    }

    unlink("/tmp/perm-dir");
    rmdir("/tmp/perm-dir");
    if (mkdir("/tmp/perm-dir", 0700) != 0) {
        printf("PERM-FAIL: mkdir /tmp/perm-dir: %s\n", strerror(errno));
        fails++;
    }
    mode_is("/tmp/perm-dir", 0700, "mkdir(0700) keeps mode");

    make_file("/tmp/perm-root", 0600);
    make_file("/tmp/perm-user", 0644);
    make_file("/tmp/perm-sticky-root", 0644);
    make_file("/tmp/perm-sticky-user", 0644);
    check(chown("/tmp/perm-user", 1234, 5678) == 0, "chown user file");
    check(chown("/tmp/perm-sticky-user", 1234, 5678) == 0, "chown sticky user file");
    owner_is("/tmp/perm-user", 1234, 5678, "user file owner");

    /* chmod / fchmod / fchmodat / fchown / fchownat / lchown. */
    mode_is("/tmp/perm-root", 0600, "root file initial mode");
    fd = fd_open("/tmp/perm-root", O_RDWR, 0);
    if (fd >= 0) {
        check(fchmod(fd, 0640) == 0, "fchmod owner/root");
        mode_is("/tmp/perm-root", 0640, "fchmod applied");
        check(fchown(fd, 0, 0) == 0, "fchown root");
        close(fd);
    }
    check(fchmodat(AT_FDCWD, "/tmp/perm-root", 0644, 0) == 0, "fchmodat");
    mode_is("/tmp/perm-root", 0644, "fchmodat applied");
    check(fchownat(AT_FDCWD, "/tmp/perm-root", 0, 0, 0) == 0, "fchownat");
    check(lchown("/tmp/perm-root", 0, 0) == 0, "lchown");
    check(chmod("/tmp/perm-root", 0600) == 0, "chmod root file");

    /* Root bypasses read on a 0000 file, but not execute permission. */
    check(chmod("/tmp/perm-root", 0000) == 0, "chmod root 0000");
    fd = open("/tmp/perm-root", O_RDONLY);
    check(fd >= 0, "root reads mode 0000 file");
    if (fd >= 0) {
        char c;
        check(read(fd, &c, 1) == 1, "root read succeeds");
        close(fd);
    }
    chmod("/tmp/perm-root", 0644);
    errno = 0;
    expect_errno(access("/tmp/perm-root", X_OK), EACCES,
                 "root still needs an x bit for exec access");
    chmod("/tmp/perm-root", 0600);

    /* Directory search denial target: root-owned 0700 with a child. */
    unlink("/tmp/perm-deny/file");
    rmdir("/tmp/perm-deny");
    check(mkdir("/tmp/perm-deny", 0700) == 0, "mkdir deny dir");
    make_file("/tmp/perm-deny/file", 0644);

    /* Supplementary groups and gid setters (root). */
    n = getgroups(0, NULL);
    check(n == 0, "root has no supplementary groups");
    gid_t gl[1] = { 5678 };
    check(setgroups(1, gl) == 0, "setgroups root");
    n = getgroups(0, NULL);
    check(n == 1, "getgroups size after setgroups");
    n = getgroups(4, groups);
    check(n == 1 && groups[0] == 5678, "getgroups content");
    check(setgroups(0, NULL) == 0, "clear groups");
    check(setresgid(0, 0, 0) == 0, "setresgid root");
    check(setreuid(0, 0) == 0, "setreuid root no-op");
    check(setregid(0, 0) == 0, "setregid root no-op");

    /* FerrumFS2: metadata must reach the on-disk inode and stat it back. */
    unlink("/disk/perm-probe");
    fd = fd_open("/disk/perm-probe", O_CREAT | O_RDWR, 0600);
    if (fd >= 0) {
        check(fchmod(fd, 0640) == 0, "fchmod /disk");
        check(fchown(fd, 1234, 5678) == 0, "fchown /disk");
        close(fd);
    }
    owner_is("/disk/perm-probe", 1234, 5678, "/disk owner persisted");
    mode_is("/disk/perm-probe", 0640, "/disk mode persisted");
    check(chmod("/disk/perm-probe", 0755) == 0, "chmod /disk");
    mode_is("/disk/perm-probe", 0755, "/disk chmod persisted");
    unlink("/disk/perm-probe");
}

static void child_phase(void) {
    struct stat st;
    int fd;

    check(setgid(5678) == 0, "child setgid");
    check(getgid() == 5678 && getegid() == 5678, "child gid");
    check(setuid(1234) == 0, "child setuid");
    check(getuid() == 1234 && geteuid() == 1234, "child uid");
    check(setgroups(1, (gid_t[]){5678}) == -1 && errno == EPERM,
          "non-root setgroups is EPERM");
    uid_t ru, eu, su;
    check(getresuid(&ru, &eu, &su) == 0 && ru == 1234 && eu == 1234 && su == 1234,
          "child saved uid is 1234");
    getres_isolated(1234, 5678);
    errno = 0;
    expect_errno(setuid(0), EPERM, "non-root cannot setuid(0)");
    errno = 0;
    expect_errno(setresuid(0, 0, 0), EPERM, "non-root cannot setresuid(0)");
    check(setresuid(1234, 1234, 1234) == 0, "non-root setresuid to self");

    /* AF_UNIX peer/sender credentials must carry the dropped ids. */
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0) {
        struct ucred cr;
        socklen_t cl = sizeof cr;
        if (getsockopt(sv[0], SOL_SOCKET, SO_PEERCRED, &cr, &cl) != 0 ||
            cr.uid != 1234 || cr.gid != 5678) {
            printf("PERM-FAIL: SO_PEERCRED uid=%u gid=%u want 1234/5678\n",
                   (unsigned)cr.uid, (unsigned)cr.gid);
            fails++;
        }
        close(sv[0]);
        close(sv[1]);
    } else {
        printf("PERM-FAIL: socketpair: %s\n", strerror(errno));
        fails++;
    }

    /* Owner read/write succeeds; other read of a 0600 root file is denied. */
    fd = open("/tmp/perm-user", O_RDWR);
    check(fd >= 0, "owner opens own 0644 file");
    if (fd >= 0) close(fd);
    fd = open("/tmp/perm-root", O_RDONLY);
    expect_errno(fd, EACCES, "other read of 0600 is EACCES");
    if (fd >= 0) close(fd);
    errno = 0;
    expect_errno(access("/tmp/perm-root", R_OK), EACCES, "access R on 0600");
    errno = 0;
    expect_errno(access("/tmp/perm-root", W_OK), EACCES, "access W on 0600");
    errno = 0;
    expect_errno(access("/tmp/perm-root", X_OK), EACCES, "access X on 0644");
    check(access("/tmp/perm-user", R_OK | W_OK) == 0, "owner access R|W");

    /* Directory search permission on a 0700 root directory. */
    errno = 0;
    expect_errno(access("/tmp/perm-deny/file", R_OK), EACCES,
                 "directory search denial");
    fd = open("/tmp/perm-deny/file", O_RDONLY);
    expect_errno(fd, EACCES, "open below 0700 dir is EACCES");
    if (fd >= 0) close(fd);

    /* chmod/chown: owner may chmod, but not change uid or chown to root. */
    check(chmod("/tmp/perm-user", 0600) == 0, "owner chmod own file");
    mode_is("/tmp/perm-user", 0600, "owner chmod applied");
    check(chmod("/tmp/perm-user", 0644) == 0, "owner restores own mode");
    errno = 0;
    expect_errno(chmod("/tmp/perm-root", 0666), EPERM,
                 "non-owner chmod is EPERM");
    errno = 0;
    expect_errno(chown("/tmp/perm-root", 1234, 5678), EPERM,
                 "non-owner chown is EPERM");
    errno = 0;
    expect_errno(chown("/tmp/perm-user", 0, 0), EPERM,
                 "owner cannot chown uid to root");

    /* Sticky /tmp: cannot unlink another user's file, can unlink own. */
    errno = 0;
    expect_errno(unlink("/tmp/perm-sticky-root"), EPERM,
                 "sticky blocks deleting another owner's file");
    check(unlink("/tmp/perm-sticky-user") == 0, "sticky allows own file unlink");

    /* Root-owned 0700 directory rejects creation by another user. */
    errno = 0;
    fd = open("/tmp/perm-deny/new", O_CREAT | O_RDWR, 0600);
    expect_errno(fd, EACCES, "create below 0700 dir is EACCES");
    if (fd >= 0) close(fd);
}

int main(void) {
    printf("PERM-PROBE start uid=%u gid=%u\n",
           (unsigned)getuid(), (unsigned)getgid());
    root_phase();

    pid_t pid = fork();
    if (pid < 0) {
        printf("PERM-FAIL: fork: %s\n", strerror(errno));
        return 1;
    }
    if (pid == 0) {
        child_phase();
        _exit(fails ? 1 : 0);
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid) {
        printf("PERM-FAIL: waitpid: %s\n", strerror(errno));
        return 1;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("PERM-FAIL: child status=%d\n", status);
        fails++;
    }

    /* Cleanup (root may remove the sticky victim). */
    unlink("/tmp/perm-root");
    unlink("/tmp/perm-user");
    unlink("/tmp/perm-sticky-root");
    unlink("/tmp/perm-sticky-user");
    unlink("/tmp/perm-deny/file");
    rmdir("/tmp/perm-deny");
    rmdir("/tmp/perm-dir");

    if (fails) {
        printf("PERM-FAIL: %d check(s)\n", fails);
        return 1;
    }
    printf("PERM-OK uid=%u euid=%u gid=%u egid=%u\n",
           (unsigned)getuid(), (unsigned)geteuid(),
           (unsigned)getgid(), (unsigned)getegid());
    return 0;
}
