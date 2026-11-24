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
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <unistd.h>

static int fails;
static int checks;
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
    checks++;
    if (!cond) {
        printf("PERM-FAIL: %s (errno=%d %s)\n", what, errno, strerror(errno));
        fails++;
    }
}

static void expect_errno(long rc, int want, const char *what) {
    checks++;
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

/* ------------------------------------------------------------------ */
/* POSIX ACL helpers: Linux version-2 encoding, no libacl.            */
/* ------------------------------------------------------------------ */

#define ACL_UNDEF 0xFFFFFFFFu
#define ACL_USER_OBJ 0x01
#define ACL_USER 0x02
#define ACL_GROUP_OBJ 0x04
#define ACL_GROUP 0x08
#define ACL_MASK 0x10
#define ACL_OTHER 0x20

struct acl_ent {
    uint16_t tag;
    uint16_t perm;
    uint32_t id;
};

static int acl_encode(unsigned char *buf, const struct acl_ent *ents, int n) {
    uint32_t version = 2;
    memcpy(buf, &version, 4);
    for (int i = 0; i < n; i++) {
        struct acl_ent e = ents[i];
        if (e.id == 0 && e.tag != ACL_USER && e.tag != ACL_GROUP) e.id = ACL_UNDEF;
        memcpy(buf + 4 + i * 8, &e.tag, 2);
        memcpy(buf + 4 + i * 8 + 2, &e.perm, 2);
        memcpy(buf + 4 + i * 8 + 4, &e.id, 4);
    }
    return 4 + n * 8;
}

static int acl_set(const char *path, const struct acl_ent *ents, int n) {
    unsigned char buf[260];
    int len = acl_encode(buf, ents, n);
    return setxattr(path, "system.posix_acl_access", buf, (size_t)len, 0);
}

static int dacl_set(const char *path, const struct acl_ent *ents, int n) {
    unsigned char buf[260];
    int len = acl_encode(buf, ents, n);
    return setxattr(path, "system.posix_acl_default", buf, (size_t)len, 0);
}

/* Read an ACL's owner/group/other mode projection. */
static int acl_mode_of(const char *path, const char *name) {
    unsigned char buf[260];
    ssize_t n = getxattr(path, name, buf, sizeof(buf));
    if (n < 4) return -1;
    uint32_t version;
    memcpy(&version, buf, 4);
    if (version != 2) return -1;
    unsigned user = 0, group = 0, other = 0;
    for (ssize_t off = 4; off + 8 <= n; off += 8) {
        uint16_t tag, perm;
        memcpy(&tag, buf + off, 2);
        memcpy(&perm, buf + off + 2, 2);
        if (tag == ACL_USER_OBJ) user = perm;
        else if (tag == ACL_GROUP_OBJ) group = perm;
        else if (tag == ACL_MASK) group = perm;
        else if (tag == ACL_OTHER) other = perm;
    }
    return (int)((user << 6) | (group << 3) | other);
}

/* Run one file operation in a child that drops to the requested identity.
 * Returns the child's exit status (0 success) or -1 if fork/wait failed. */
enum child_op { OP_READ, OP_WRITE, OP_ACCESS_R, OP_ACCESS_X, OP_MKDIR, OP_CREATE };

static int run_as(uid_t uid, gid_t gid, gid_t *groups, int ngroups,
                  const char *path, enum child_op op) {
    pid_t pid = fork();
    if (pid < 0) return -1;
    if (pid == 0) {
        if (setgroups((size_t)ngroups, groups) != 0) _exit(9);
        if (setresgid(gid, gid, gid) != 0) _exit(8);
        if (setresuid(uid, uid, uid) != 0) _exit(7);
        int rc = 1;
        switch (op) {
        case OP_READ: {
            int fd = open(path, O_RDONLY);
            rc = fd >= 0 ? 0 : 1;
            if (fd >= 0) close(fd);
            break;
        }
        case OP_WRITE: {
            int fd = open(path, O_WRONLY);
            rc = fd >= 0 ? 0 : 1;
            if (fd >= 0) close(fd);
            break;
        }
        case OP_ACCESS_R:
            rc = access(path, R_OK) == 0 ? 0 : 1;
            break;
        case OP_ACCESS_X:
            rc = access(path, X_OK) == 0 ? 0 : 1;
            break;
        case OP_MKDIR:
            rc = mkdir(path, 0755) == 0 ? 0 : 1;
            break;
        case OP_CREATE: {
            int fd = open(path, O_CREAT | O_WRONLY, 0600);
            rc = fd >= 0 ? 0 : 1;
            if (fd >= 0) close(fd);
            break;
        }
        }
        _exit(rc);
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid) return -1;
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static void acl_phase(void) {
    const char *p = "/disk/perm-acl";
    const char *d = "/disk/perm-dacl";
    const char *child = "/disk/perm-dacl/child";
    const char *sub = "/disk/perm-dacl/sub";
    unsigned char bad[8];
    struct stat st;
    int fd;

    /* A named-user grant bypasses the 0640 mode class only for uid 2000. */
    unlink(p);
    make_file(p, 0600);
    const struct acl_ent grant[] = {
        {ACL_USER_OBJ, 6, 0}, {ACL_USER, 4, 2000}, {ACL_GROUP_OBJ, 0, 0},
        {ACL_MASK, 4, 0}, {ACL_OTHER, 0, 0},
    };
    check(acl_set(p, grant, 5) == 0, "set named-user read ACL");
    mode_is(p, 0640, "ACL sets mode class to 0640");
    check(run_as(2000, 2000, NULL, 0, p, OP_READ) == 0,
          "named-user ACL grants read");
    check(run_as(2000, 2000, NULL, 0, p, OP_WRITE) != 0,
          "named-user ACL does not grant write");
    check(run_as(2001, 2001, NULL, 0, p, OP_READ) != 0,
          "unrelated user denied by ACL other class");

    /* Mask limits a named-user grant without changing its entry. */
    const struct acl_ent mask_rw[] = {
        {ACL_USER_OBJ, 6, 0}, {ACL_USER, 6, 2000}, {ACL_GROUP_OBJ, 0, 0},
        {ACL_MASK, 4, 0}, {ACL_OTHER, 0, 0},
    };
    check(acl_set(p, mask_rw, 5) == 0, "set named-user rw with mask r");
    check(run_as(2000, 2000, NULL, 0, p, OP_WRITE) != 0,
          "mask r strips named-user write");
    const struct acl_ent mask_rw2[] = {
        {ACL_USER_OBJ, 6, 0}, {ACL_USER, 6, 2000}, {ACL_GROUP_OBJ, 0, 0},
        {ACL_MASK, 6, 0}, {ACL_OTHER, 0, 0},
    };
    check(acl_set(p, mask_rw2, 5) == 0, "raise mask to rw");
    check(run_as(2000, 2000, NULL, 0, p, OP_WRITE) == 0,
          "mask rw restores named-user write");

    /* A named-user deny wins even though the other class would allow. */
    const struct acl_ent deny[] = {
        {ACL_USER_OBJ, 6, 0}, {ACL_USER, 0, 2000}, {ACL_GROUP_OBJ, 4, 0},
        {ACL_MASK, 4, 0}, {ACL_OTHER, 4, 0},
    };
    check(acl_set(p, deny, 5) == 0, "set named-user deny ACL");
    mode_is(p, 0644, "deny ACL projects 0644");
    check(run_as(2000, 2000, NULL, 0, p, OP_READ) != 0,
          "named-user deny beats other read");
    check(run_as(2001, 2001, NULL, 0, p, OP_READ) == 0,
          "other class still reads under named-user deny");

    /* Execute permission is still an x-bit decision for the VFS. */
    const struct acl_ent xgrant[] = {
        {ACL_USER_OBJ, 7, 0}, {ACL_USER, 1, 2000}, {ACL_GROUP_OBJ, 0, 0},
        {ACL_MASK, 1, 0}, {ACL_OTHER, 0, 0},
    };
    check(acl_set(p, xgrant, 5) == 0, "set named-user execute ACL");
    check(run_as(2000, 2000, NULL, 0, p, OP_ACCESS_X) == 0,
          "named-user ACL grants execute");
    check(run_as(2001, 2001, NULL, 0, p, OP_ACCESS_X) != 0,
          "other class denied execute");

    /* A malformed ACL is refused rather than stored (corrupt on-disk ACLs
     * deny in the VFS; this is the reachable fail-closed boundary). */
    bad[0] = 2; bad[1] = 0; bad[2] = 0; bad[3] = 0;
    bad[4] = 1; bad[5] = 0; bad[6] = 4; bad[7] = 0;
    errno = 0;
    expect_errno(setxattr(p, "system.posix_acl_access", bad, sizeof(bad), 0),
                 EINVAL, "malformed ACL set is EINVAL");
    unlink(p);

    /* Mode group class: 0640 root:5678 allows gid 5678, rejects others. */
    const char *g = "/disk/perm-group";
    unlink(g);
    make_file(g, 0640);
    check(chown(g, 0, 5678) == 0, "chown group-class file to 0:5678");
    check(run_as(1234, 5678, NULL, 0, g, OP_READ) == 0,
          "group class grants read to gid 5678");
    check(run_as(2222, 2222, NULL, 0, g, OP_READ) != 0,
          "group class denies an unrelated gid");
    unlink(g);

    /* Default ACL beats umask: requested 0666 with umask 077 must become
     * 0666 because posix_acl_create inherits before mode selection. */
    unlink(child);
    rmdir(sub);
    rmdir(d);
    check(mkdir(d, 0777) == 0, "mkdir default-ACL dir");
    const struct acl_ent dacl777[] = {
        {ACL_USER_OBJ, 7, 0}, {ACL_GROUP_OBJ, 7, 0}, {ACL_OTHER, 7, 0},
    };
    check(dacl_set(d, dacl777, 3) == 0, "set default ACL 0777");
    mode_t oldmask = umask(077);
    fd = open(child, O_CREAT | O_RDWR, 0666);
    check(fd >= 0, "create child under default ACL");
    if (fd >= 0) {
        if (fstat(fd, &st) == 0) {
            check((st.st_mode & 0777) == 0666,
                  "default ACL suppresses umask on new file");
        } else {
            printf("PERM-FAIL: fstat default ACL child: %s\n", strerror(errno));
            fails++;
        }
        close(fd);
    }
    check(run_as(2001, 2001, NULL, 0, child, OP_READ) == 0,
          "default-ACL child is readable by other uid");
    check(mkdir(sub, 0777) == 0, "mkdir under default-ACL dir");
    mode_is(sub, 0777, "new directory inherits default ACL mode");
    check(acl_mode_of(sub, "system.posix_acl_default") == 0777,
          "new directory inherits the default ACL itself");
    umask(oldmask);
    unlink(child);
    rmdir(sub);
    rmdir(d);

    /* Setgid parent supplies the group and S_ISGID to new directories. */
    const char *s = "/disk/perm-sgid";
    const char *sf = "/disk/perm-sgid/file";
    const char *sd = "/disk/perm-sgid/sub";
    unlink(sf);
    rmdir(sd);
    rmdir(s);
    check(mkdir(s, 0777) == 0, "mkdir setgid parent");
    check(chown(s, 0, 5678) == 0, "chown setgid parent to gid 5678");
    check(chmod(s, 02777) == 0, "chmod setgid parent 02777");
    oldmask = umask(077);
    fd = open(sf, O_CREAT | O_RDWR, 0666);
    if (fd >= 0) {
        if (fstat(fd, &st) == 0) {
            check((st.st_mode & 0777) == 0600,
                  "umask applies when no default ACL exists");
            check(st.st_gid == 5678, "setgid parent supplies file gid");
        } else {
            printf("PERM-FAIL: fstat setgid child: %s\n", strerror(errno));
            fails++;
        }
        close(fd);
    } else {
        printf("PERM-FAIL: create setgid child: %s\n", strerror(errno));
        fails++;
    }
    if (mkdir(sd, 0777) == 0) {
        if (stat(sd, &st) == 0) {
            check((st.st_mode & 07777) == 02700,
                  "setgid parent sets S_ISGID on new directory");
            check(st.st_gid == 5678, "setgid parent supplies directory gid");
        } else {
            printf("PERM-FAIL: stat setgid subdir: %s\n", strerror(errno));
            fails++;
        }
    } else {
        printf("PERM-FAIL: mkdir setgid subdir: %s\n", strerror(errno));
        fails++;
    }
    umask(oldmask);
    unlink(sf);
    rmdir(sd);
    rmdir(s);
}

/* Read-only mount policy: create/chmod/unlink must report EROFS.  The test
 * volume is the writable FFS2 image attached as ata1m by abi_test.py. */
static void ro_mount_phase(void) {
    const char *mnt = "/mnt/perm-ro";
    const char *file = "/mnt/perm-ro/rofile";

    mkdir("/mnt", 0755);
    rmdir(mnt);
    if (mount("ata1m", mnt, "ffs2", 0, "") != 0) {
        printf("PERM-FAIL: mount rw ata1m: %s\n", strerror(errno));
        fails++;
        return;
    }
    /* mkfs.ffs2 seeds hello.txt, data.bin and an empty sub/ directory.  An
     * ordinary mount is only detachable when its root is empty. */
    unlink("/mnt/perm-ro/hello.txt");
    unlink("/mnt/perm-ro/data.bin");
    rmdir("/mnt/perm-ro/sub");
    int fd = open(file, O_CREAT | O_RDWR, 0600);
    if (fd >= 0) close(fd);
    else {
        printf("PERM-FAIL: create ro fixture: %s\n", strerror(errno));
        fails++;
    }
    if (unlink(file) != 0) {
        printf("PERM-FAIL: unlink ro fixture: %s\n", strerror(errno));
        fails++;
    }
    check(umount2(mnt, 0) == 0, "umount rw fixture");
    if (mount("ata1m", mnt, "ffs2", MS_RDONLY, "") != 0) {
        printf("PERM-FAIL: mount ro ata1m: %s\n", strerror(errno));
        fails++;
        return;
    }
    errno = 0;
    fd = open("/mnt/perm-ro/new", O_CREAT | O_WRONLY, 0600);
    expect_errno(fd, EROFS, "create on read-only mount is EROFS");
    if (fd >= 0) close(fd);
    errno = 0;
    expect_errno(mkdir("/mnt/perm-ro/newdir", 0755), EROFS,
                 "mkdir on read-only mount is EROFS");
    errno = 0;
    expect_errno(chmod(mnt, 0700), EROFS,
                 "chmod on read-only mount is EROFS");
    check(umount2(mnt, 0) == 0, "umount read-only mount");
    rmdir(mnt);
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

    acl_phase();
    ro_mount_phase();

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
    printf("PERM-OK uid=%u euid=%u gid=%u egid=%u checks=%d\n",
           (unsigned)getuid(), (unsigned)geteuid(),
           (unsigned)getgid(), (unsigned)getegid(), checks);
    return 0;
}
