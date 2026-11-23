/* Linux xattr/POSIX-ACL probe for the FerrumOS Linux ABI.
 *
 * Runs as a static glibc binary on /disk (FFS2). It exercises the classic
 * setxattr/getxattr/listxattr/removexattr family, including the l-prefixed
 * and f-prefixed variants, XATTR_CREATE/REPLACE, ENODATA, trusted policy, the Linux
 * version-2 system.posix_acl_* encoding, and default-ACL inheritance through
 * open(O_CREAT)/mkdir.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <unistd.h>

#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif

#define FERRUM_SYS_setxattrat 463
#define FERRUM_SYS_getxattrat 464
#define FERRUM_SYS_listxattrat 465
#define FERRUM_SYS_removexattrat 466

struct xattr_args {
    uint64_t value;
    uint32_t size;
    uint32_t flags;
};

static int failures;

static void ok(const char *name) {
    printf("XATTR-%s-OK\n", name);
}

static void fail(const char *name, const char *why) {
    printf("XATTR-FAIL %s: %s (errno=%d)\n", name, why, errno);
    failures++;
}

static void expect(int cond, const char *name, const char *why) {
    if (cond) {
        ok(name);
    } else {
        fail(name, why);
    }
}

static int create_file(const char *path, mode_t mode, const char *data) {
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, mode);
    if (fd < 0) return -1;
    size_t n = strlen(data);
    ssize_t w = write(fd, data, n);
    close(fd);
    return w == (ssize_t)n ? 0 : -1;
}

static int has_name(const char *list, ssize_t n, const char *name) {
    ssize_t i = 0;
    while (i < n) {
        size_t len = strlen(list + i);
        if (len == strlen(name) && memcmp(list + i, name, len) == 0) return 1;
        i += (ssize_t)len + 1;
    }
    return 0;
}

static void cleanup(void) {
    removexattr("/disk/xtest", "user.alpha");
    removexattr("/disk/xtest", "trusted.alpha");
    removexattr("/disk/xtest", "system.posix_acl_access");
    removexattr("/disk/xtestlink", "user.link");
    removexattr("/disk/xtestdir", "system.posix_acl_default");
    unlink("/disk/xtestdir/sub/child");
    rmdir("/disk/xtestdir/sub");
    rmdir("/disk/xtestdir");
    unlink("/disk/xtestlink");
    unlink("/disk/xtest");
}

static int acl_access_value(unsigned char *buf, unsigned user_obj,
                            unsigned group_obj, unsigned other) {
    /* Linux version-2: u32 version, then u16 tag,u16 perm,u32 id. */
    static const uint32_t undef = 0xFFFFFFFFu;
    uint32_t version = 2;
    memcpy(buf, &version, 4);
    size_t off = 4;
    struct {
        uint16_t tag;
        uint16_t perm;
        uint32_t id;
    } entries[3] = {
        {0x01, (uint16_t)user_obj, undef},
        {0x04, (uint16_t)group_obj, undef},
        {0x20, (uint16_t)other, undef},
    };
    for (int i = 0; i < 3; i++) {
        memcpy(buf + off, &entries[i].tag, 2);
        memcpy(buf + off + 2, &entries[i].perm, 2);
        memcpy(buf + off + 4, &entries[i].id, 4);
        off += 8;
    }
    return (int)off;
}

static int acl_mode(const unsigned char *buf, ssize_t n) {
    if (n < 4) return -1;
    uint32_t version;
    memcpy(&version, buf, 4);
    if (version != 2) return -1;
    unsigned user = 0, group = 0, other = 0;
    for (ssize_t off = 4; off + 8 <= n; off += 8) {
        uint16_t tag, perm;
        memcpy(&tag, buf + off, 2);
        memcpy(&perm, buf + off + 2, 2);
        if (tag == 0x01) user = perm;
        else if (tag == 0x04) group = perm;
        else if (tag == 0x20) other = perm;
    }
    return (int)((user << 6) | (group << 3) | other);
}

struct acl_ent {
    uint16_t tag;
    uint16_t perm;
    uint32_t id;
};

static int acl_encode(unsigned char *buf, const struct acl_ent *ents, int n) {
    const uint32_t undef = 0xFFFFFFFFu;
    uint32_t version = 2;
    memcpy(buf, &version, 4);
    for (int i = 0; i < n; i++) {
        struct acl_ent e = ents[i];
        if (e.id == 0 && e.tag != 0x02 && e.tag != 0x08) e.id = undef;
        memcpy(buf + 4 + i * 8, &e.tag, 2);
        memcpy(buf + 4 + i * 8 + 2, &e.perm, 2);
        memcpy(buf + 4 + i * 8 + 4, &e.id, 4);
    }
    return 4 + n * 8;
}

static int child_open(const char *path, int flags, uid_t uid, gid_t gid,
                      gid_t *groups, int ngroups) {
    pid_t pid = fork();
    if (pid < 0) return -1;
    if (pid == 0) {
        if (ngroups > 0 && setgroups(ngroups, groups) != 0) _exit(2);
        if (setresgid(gid, gid, gid) != 0) _exit(3);
        if (setresuid(uid, uid, uid) != 0) _exit(4);
        int fd = open(path, flags);
        if (fd >= 0) close(fd);
        _exit(fd >= 0 ? 0 : 1);
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid) return -1;
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static int child_access(const char *path, int mode, uid_t uid, gid_t gid,
                        gid_t *groups, int ngroups) {
    pid_t pid = fork();
    if (pid < 0) return -1;
    if (pid == 0) {
        if (ngroups > 0 && setgroups(ngroups, groups) != 0) _exit(2);
        if (setresgid(gid, gid, gid) != 0) _exit(3);
        if (setresuid(uid, uid, uid) != 0) _exit(4);
        _exit(access(path, mode) == 0 ? 0 : 1);
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid) return -1;
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static int set_named_acl(const char *path, const struct acl_ent *ents, int n) {
    unsigned char buf[260];
    int len = acl_encode(buf, ents, n);
    return setxattr(path, "system.posix_acl_access", buf, (size_t)len, 0);
}

static void acl_permissions(void) {
    struct stat st;
    const struct acl_ent read_grant[] = {
        {0x01, 6, 0}, {0x02, 4, 2000}, {0x04, 0, 0}, {0x10, 4, 0}, {0x20, 0, 0},
    };
    const struct acl_ent read_deny[] = {
        {0x01, 6, 0}, {0x02, 0, 2000}, {0x04, 4, 0}, {0x10, 4, 0}, {0x20, 4, 0},
    };
    const struct acl_ent write_grant[] = {
        {0x01, 6, 0}, {0x02, 2, 2000}, {0x04, 0, 0}, {0x10, 2, 0}, {0x20, 0, 0},
    };
    const struct acl_ent exec_grant[] = {
        {0x01, 7, 0}, {0x02, 1, 2000}, {0x04, 0, 0}, {0x10, 1, 0}, {0x20, 0, 0},
    };
    const struct acl_ent dir_grant[] = {
        {0x01, 7, 0}, {0x02, 1, 2000}, {0x04, 0, 0}, {0x10, 1, 0}, {0x20, 0, 0},
    };
    const struct acl_ent dir_deny[] = {
        {0x01, 7, 0}, {0x02, 0, 2000}, {0x04, 5, 0}, {0x10, 5, 0}, {0x20, 5, 0},
    };
    const struct acl_ent group_grant[] = {
        {0x01, 6, 0}, {0x04, 0, 0}, {0x08, 4, 3000}, {0x10, 4, 0}, {0x20, 0, 0},
    };
    gid_t g3000[1] = {3000};

    unlink("/disk/aclperm");
    unlink("/disk/aclpermexec");
    unlink("/disk/aclgroup");
    unlink("/disk/acldir/inside");
    rmdir("/disk/acldir");
    if (create_file("/disk/aclperm", 0600, "acl") != 0 ||
        create_file("/disk/aclpermexec", 0700, "#!/bin/sh\n") != 0 ||
        create_file("/disk/aclgroup", 0600, "group") != 0 ||
        mkdir("/disk/acldir", 0700) != 0 ||
        create_file("/disk/acldir/inside", 0644, "inside") != 0) {
        fail("ACL-PERM-SETUP", "cannot create ACL permission fixtures");
        return;
    }

    /* Mode is 0640 (other=0): uid 2000 is denied by the mode class but the
     * named-user ACL grants read. */
    expect(set_named_acl("/disk/aclperm", read_grant, 5) == 0,
           "ACL-PERM-SET-READ", "set named read ACL failed");
    expect(stat("/disk/aclperm", &st) == 0 && (st.st_mode & 0777) == 0640,
           "ACL-PERM-MODE-READ", "ACL mode sync did not produce 0640");
    expect(child_open("/disk/aclperm", O_RDONLY, 2000, 2000, NULL, 0) == 0,
           "ACL-PERM-NAMED-READ", "named user read denied despite ACL grant");
    expect(child_open("/disk/aclperm", O_WRONLY, 2000, 2000, NULL, 0) != 0,
           "ACL-PERM-NAMED-WRITE-DENY", "named user write allowed despite ACL deny");
    expect(child_open("/disk/aclperm", O_RDONLY, 2001, 2001, NULL, 0) != 0,
           "ACL-PERM-OTHER-DENY", "other user read allowed despite mode/ACL 0640");

    /* chmod rewrites the mask: 0600 must revoke the named-user grant. */
    expect(chmod("/disk/aclperm", 0600) == 0,
           "ACL-PERM-CHMOD-600", "chmod 0600 failed");
    expect(child_open("/disk/aclperm", O_RDONLY, 2000, 2000, NULL, 0) != 0,
           "ACL-PERM-CHMOD-REVOKE", "chmod 0600 did not revoke named-user read");
    expect(chmod("/disk/aclperm", 0644) == 0,
           "ACL-PERM-CHMOD-644", "chmod 0644 failed");
    expect(child_open("/disk/aclperm", O_RDONLY, 2000, 2000, NULL, 0) == 0,
           "ACL-PERM-CHMOD-RESTORE", "chmod 0644 did not restore named-user read");

    /* ACL denies a named user even though mode other=4 would allow. */
    expect(set_named_acl("/disk/aclperm", read_deny, 5) == 0,
           "ACL-PERM-SET-DENY", "set deny ACL failed");
    expect(stat("/disk/aclperm", &st) == 0 && (st.st_mode & 0777) == 0644,
           "ACL-PERM-MODE-DENY", "deny ACL mode is not 0644");
    expect(child_open("/disk/aclperm", O_RDONLY, 2000, 2000, NULL, 0) != 0,
           "ACL-PERM-NAMED-DENY", "named ACL did not deny despite mode other=4");
    expect(child_open("/disk/aclperm", O_RDONLY, 2001, 2001, NULL, 0) == 0,
           "ACL-PERM-OTHER-ALLOW", "mode other=4 did not allow an unrelated user");

    /* Write grant through a named user. */
    expect(set_named_acl("/disk/aclperm", write_grant, 5) == 0,
           "ACL-PERM-SET-WRITE", "set named write ACL failed");
    expect(child_open("/disk/aclperm", O_WRONLY, 2000, 2000, NULL, 0) == 0,
           "ACL-PERM-NAMED-WRITE", "named user write denied despite grant");
    expect(child_open("/disk/aclperm", O_WRONLY, 2001, 2001, NULL, 0) != 0,
           "ACL-PERM-NAMED-WRITE-OTHER", "other user write allowed");

    /* Execute/search checks use the same ACL path. */
    expect(set_named_acl("/disk/aclpermexec", exec_grant, 5) == 0,
           "ACL-PERM-SET-EXEC", "set execute ACL failed");
    expect(child_access("/disk/aclpermexec", X_OK, 2000, 2000, NULL, 0) == 0,
           "ACL-PERM-EXEC-GRANT", "named user execute denied despite ACL grant");
    expect(child_access("/disk/aclpermexec", X_OK, 2001, 2001, NULL, 0) != 0,
           "ACL-PERM-EXEC-DENY", "other user execute allowed despite mode 0710");

    expect(set_named_acl("/disk/acldir", dir_grant, 5) == 0,
           "ACL-PERM-SET-DIR", "set directory search ACL failed");
    expect(child_open("/disk/acldir/inside", O_RDONLY, 2000, 2000, NULL, 0) == 0,
           "ACL-PERM-DIR-SEARCH", "named user directory search denied despite ACL grant");
    expect(child_open("/disk/acldir/inside", O_RDONLY, 2001, 2001, NULL, 0) != 0,
           "ACL-PERM-DIR-SEARCH-DENY", "other user directory search allowed");

    expect(set_named_acl("/disk/acldir", dir_deny, 5) == 0,
           "ACL-PERM-SET-DIR-DENY", "set directory deny ACL failed");
    expect(stat("/disk/acldir", &st) == 0 && (st.st_mode & 0777) == 0755,
           "ACL-PERM-DIR-MODE-DENY", "directory deny mode is not 0755");
    expect(child_open("/disk/acldir/inside", O_RDONLY, 2000, 2000, NULL, 0) != 0,
           "ACL-PERM-DIR-NAMED-DENY", "named ACL did not deny directory search");
    expect(child_open("/disk/acldir/inside", O_RDONLY, 2001, 2001, NULL, 0) == 0,
           "ACL-PERM-DIR-OTHER-ALLOW", "directory mode other r-x was not honored");

    /* Named group class, with a supplementary group. */
    expect(set_named_acl("/disk/aclgroup", group_grant, 5) == 0,
           "ACL-PERM-SET-GROUP", "set named group ACL failed");
    expect(child_open("/disk/aclgroup", O_RDONLY, 3000, 3000, g3000, 1) == 0,
           "ACL-PERM-NAMED-GROUP", "named group read denied despite ACL grant");
    expect(child_open("/disk/aclgroup", O_RDONLY, 3001, 3001, NULL, 0) != 0,
           "ACL-PERM-GROUP-OTHER", "unrelated user read allowed");

    ok("ACL-PERM");
}

static void xattrat(void) {
    struct xattr_args args;
    char value[64];
    char list[256];
    long n;
    int fd;

    unlink("/disk/atlink");
    removexattr("/disk/xtest", "user.at");
    args.value = (uint64_t)(uintptr_t)"at-value";
    args.size = 8;
    args.flags = 0;
    expect(syscall(FERRUM_SYS_setxattrat, AT_FDCWD, "/disk/xtest", 0,
                   "user.at", &args, sizeof(args)) == 0,
           "AT-SET", "setxattrat failed");
    memset(value, 0, sizeof(value));
    args.value = (uint64_t)(uintptr_t)value;
    args.size = sizeof(value);
    args.flags = 0;
    n = syscall(FERRUM_SYS_getxattrat, AT_FDCWD, "/disk/xtest", 0,
                "user.at", &args, sizeof(args));
    expect(n == 8 && memcmp(value, "at-value", 8) == 0,
           "AT-GET", "getxattrat did not return the value");
    n = syscall(FERRUM_SYS_listxattrat, AT_FDCWD, "/disk/xtest", 0,
                list, sizeof(list));
    expect(n > 0 && has_name(list, n, "user.at"),
           "AT-LIST", "listxattrat missed user.at");

    fd = open("/disk", O_RDONLY | O_DIRECTORY);
    expect(fd >= 0, "AT-DIRFD-OPEN", "cannot open /disk as dirfd");
    if (fd >= 0) {
        args.value = (uint64_t)(uintptr_t)"dirfd";
        args.size = 5;
        args.flags = 0;
        expect(syscall(FERRUM_SYS_setxattrat, fd, "xtest", 0,
                       "user.at", &args, sizeof(args)) == 0,
               "AT-DIRFD-SET", "dirfd setxattrat failed");
        close(fd);
    }

    if (symlink("/disk/xtest", "/disk/atlink") == 0) {
        args.value = (uint64_t)(uintptr_t)"link";
        args.size = 4;
        args.flags = 0;
        expect(syscall(FERRUM_SYS_setxattrat, AT_FDCWD, "/disk/atlink",
                       AT_SYMLINK_NOFOLLOW, "user.link", &args, sizeof(args)) == 0,
               "AT-NOFOLLOW-SET", "lsetxattrat-style set failed");
        args.value = (uint64_t)(uintptr_t)value;
        args.size = sizeof(value);
        n = syscall(FERRUM_SYS_getxattrat, AT_FDCWD, "/disk/atlink",
                    AT_SYMLINK_NOFOLLOW, "user.link", &args, sizeof(args));
        expect(n == 4 && memcmp(value, "link", 4) == 0,
               "AT-NOFOLLOW-GET", "nofollow getxattrat failed");
        errno = 0;
        n = syscall(FERRUM_SYS_getxattrat, AT_FDCWD, "/disk/atlink", 0,
                    "user.link", &args, sizeof(args));
        expect(n == -1 && errno == ENODATA,
               "AT-NOFOLLOW-FOLLOW", "followed getxattrat saw the link xattr");
        expect(syscall(FERRUM_SYS_removexattrat, AT_FDCWD, "/disk/atlink",
                       AT_SYMLINK_NOFOLLOW, "user.link") == 0,
               "AT-NOFOLLOW-REMOVE", "nofollow removexattrat failed");
        unlink("/disk/atlink");
    } else {
        fail("AT-NOFOLLOW-SETUP", "cannot create symlink");
    }

    fd = open("/disk/xtest", O_RDONLY);
    if (fd >= 0) {
        args.value = (uint64_t)(uintptr_t)"empty";
        args.size = 5;
        args.flags = 0;
        expect(syscall(FERRUM_SYS_setxattrat, fd, "", AT_EMPTY_PATH,
                       "user.empty", &args, sizeof(args)) == 0,
               "AT-EMPTY-SET", "AT_EMPTY_PATH setxattrat failed");
        args.value = (uint64_t)(uintptr_t)value;
        args.size = sizeof(value);
        n = syscall(FERRUM_SYS_getxattrat, fd, "", AT_EMPTY_PATH,
                    "user.empty", &args, sizeof(args));
        expect(n == 5 && memcmp(value, "empty", 5) == 0,
               "AT-EMPTY-GET", "AT_EMPTY_PATH getxattrat failed");
        expect(syscall(FERRUM_SYS_removexattrat, fd, "", AT_EMPTY_PATH,
                       "user.empty") == 0,
               "AT-EMPTY-REMOVE", "AT_EMPTY_PATH removexattrat failed");
        close(fd);
    } else {
        fail("AT-EMPTY-SETUP", "cannot open /disk/xtest");
    }

    expect(syscall(FERRUM_SYS_removexattrat, AT_FDCWD, "/disk/xtest", 0,
                   "user.at") == 0,
           "AT-REMOVE", "removexattrat failed");
    ok("AT");
}

static void basic(void) {
    cleanup();
    if (create_file("/disk/xtest", 0644, "xattr target") != 0) {
        fail("SETUP", "cannot create /disk/xtest");
        return;
    }

    char value[256];
    ssize_t n;
    errno = 0;
    expect(setxattr("/disk/xtest", "user.alpha", "hello", 5, 0) == 0,
           "SET", "setxattr user.alpha failed");
    n = getxattr("/disk/xtest", "user.alpha", value, sizeof(value));
    expect(n == 5 && memcmp(value, "hello", 5) == 0,
           "GET", "getxattr did not return hello");
    errno = 0;
    expect(getxattr("/disk/xtest", "user.alpha", NULL, 0) == 5,
           "SIZE", "size probe did not return 5");
    errno = 0;
    expect(getxattr("/disk/xtest", "user.alpha", value, 3) == -1 && errno == ERANGE,
           "ERANGE", "short buffer did not report ERANGE");

    n = listxattr("/disk/xtest", value, sizeof(value));
    expect(n > 0 && has_name(value, n, "user.alpha"),
           "LIST", "listxattr did not contain user.alpha");

    /* fd variants */
    int fd = open("/disk/xtest", O_RDONLY);
    if (fd < 0) {
        fail("FD", "open failed");
    } else {
        expect(fsetxattr(fd, "user.fd", "viafd", 5, 0) == 0,
               "FSET", "fsetxattr failed");
        n = fgetxattr(fd, "user.fd", value, sizeof(value));
        expect(n == 5 && memcmp(value, "viafd", 5) == 0,
               "FGET", "fgetxattr did not return viafd");
        n = flistxattr(fd, value, sizeof(value));
        expect(n > 0 && has_name(value, n, "user.fd"),
               "FLIST", "flistxattr missed user.fd");
        expect(fremovexattr(fd, "user.fd") == 0,
               "FREMOVE", "fremovexattr failed");
        close(fd);
    }

    /* create/replace flags and ENODATA */
    errno = 0;
    expect(setxattr("/disk/xtest", "user.alpha", "x", 1, XATTR_CREATE) == -1
               && errno == EEXIST,
           "CREATE-EEXIST", "XATTR_CREATE on an existing name was not EEXIST");
    errno = 0;
    expect(setxattr("/disk/xtest", "user.nope", "x", 1, XATTR_REPLACE) == -1
               && errno == ENODATA,
           "REPLACE-ENODATA", "XATTR_REPLACE on a missing name was not ENODATA");
    expect(setxattr("/disk/xtest", "user.alpha", "HELLO", 5, XATTR_REPLACE) == 0,
           "REPLACE", "XATTR_REPLACE failed");
    n = getxattr("/disk/xtest", "user.alpha", value, sizeof(value));
    expect(n == 5 && memcmp(value, "HELLO", 5) == 0,
           "REPLACED", "replacement value not visible");

    expect(removexattr("/disk/xtest", "user.alpha") == 0,
           "REMOVE", "removexattr failed");
    errno = 0;
    expect(getxattr("/disk/xtest", "user.alpha", value, sizeof(value)) == -1
               && errno == ENODATA,
           "ENODATA", "getxattr after remove was not ENODATA");
    errno = 0;
    expect(removexattr("/disk/xtest", "user.alpha") == -1 && errno == ENODATA,
           "REMOVE-ENODATA", "second removexattr was not ENODATA");
    n = listxattr("/disk/xtest", value, sizeof(value));
    expect(n == 0, "LIST-EMPTY", "listxattr after remove was not empty");

    /* trusted.* is root-only policy and this probe runs as uid 0. */
    expect(setxattr("/disk/xtest", "trusted.alpha", "root", 4, 0) == 0,
           "TRUSTED-SET", "root setxattr trusted.alpha failed");
    n = getxattr("/disk/xtest", "trusted.alpha", value, sizeof(value));
    expect(n == 4 && memcmp(value, "root", 4) == 0,
           "TRUSTED-GET", "trusted.alpha read failed");
    expect(removexattr("/disk/xtest", "trusted.alpha") == 0,
           "TRUSTED-REMOVE", "trusted.alpha remove failed");

    /* l* variants act on the symlink inode itself. */
    unlink("/disk/xtestlink");
    if (symlink("/disk/xtest", "/disk/xtestlink") != 0) {
        fail("SYMLINK", "symlink failed");
    } else {
        expect(lsetxattr("/disk/xtestlink", "user.link", "L", 1, 0) == 0,
               "LSET", "lsetxattr failed");
        n = lgetxattr("/disk/xtestlink", "user.link", value, sizeof(value));
        expect(n == 1 && value[0] == 'L', "LGET", "lgetxattr failed");
        errno = 0;
        expect(getxattr("/disk/xtestlink", "user.link", value, sizeof(value)) == -1
                   && errno == ENODATA,
               "FOLLOW", "getxattr followed the symlink instead of using its target");
        n = llistxattr("/disk/xtestlink", value, sizeof(value));
        expect(n > 0 && has_name(value, n, "user.link"),
               "LLIST", "llistxattr missed user.link");
        expect(lremovexattr("/disk/xtestlink", "user.link") == 0,
               "LREMOVE", "lremovexattr failed");
    }
}

static void acl(void) {
    unsigned char acl[64];
    unsigned char got[128];
    struct stat st;
    int n = acl_access_value(acl, 6, 4, 0);
    expect(setxattr("/disk/xtest", "system.posix_acl_access", acl, (size_t)n, 0) == 0,
           "ACL-SET", "set access ACL failed");
    expect(stat("/disk/xtest", &st) == 0 && (st.st_mode & 0777) == 0640,
           "ACL-MODE", "access ACL did not update mode to 0640");
    ssize_t got_n = getxattr("/disk/xtest", "system.posix_acl_access", got, sizeof(got));
    expect(got_n == n && memcmp(got, acl, (size_t)n) == 0,
           "ACL-GET", "access ACL readback differs");
    expect(acl_mode(got, got_n) == 0640, "ACL-DECODE", "ACL mode decode differs");

    /* chmod updates the ACL class bits in the same transaction. */
    expect(chmod("/disk/xtest", 0600) == 0, "ACL-CHMOD", "chmod failed");
    got_n = getxattr("/disk/xtest", "system.posix_acl_access", got, sizeof(got));
    expect(got_n > 0 && acl_mode(got, got_n) == 0600,
           "ACL-CHMOD-SYNC", "chmod did not update the access ACL");
    expect(removexattr("/disk/xtest", "system.posix_acl_access") == 0,
           "ACL-REMOVE", "removexattr access ACL failed");

    /* Default ACL on a directory; default on a file must fail. */
    errno = 0;
    int dacl = acl_access_value(acl, 7, 5, 0);
    expect(setxattr("/disk/xtest", "system.posix_acl_default", acl, (size_t)dacl, 0) == -1,
           "ACL-DEFAULT-FILE", "default ACL on a regular file was accepted");
    mkdir("/disk/xtestdir", 0750);
    expect(setxattr("/disk/xtestdir", "system.posix_acl_default", acl, (size_t)dacl, 0) == 0,
           "ACL-DEFAULT-SET", "set default ACL on directory failed");

    if (create_file("/disk/xtestdir/child", 0644, "child") != 0) {
        fail("ACL-INHERIT", "cannot create child");
    } else {
        expect(stat("/disk/xtestdir/child", &st) == 0 && (st.st_mode & 0777) == 0640,
               "ACL-INHERIT-MODE", "child mode was not clamped to 0640");
        got_n = getxattr("/disk/xtestdir/child", "system.posix_acl_access", got, sizeof(got));
        expect(got_n > 0 && acl_mode(got, got_n) == 0640,
               "ACL-INHERIT-ACL", "child access ACL missing or wrong");
        errno = 0;
        got_n = getxattr("/disk/xtestdir/child", "system.posix_acl_default", got, sizeof(got));
        expect(got_n == -1 && errno == ENODATA,
               "ACL-INHERIT-NO-DEFAULT", "regular child received a default ACL");
    }
    if (mkdir("/disk/xtestdir/sub", 0755) == 0) {
        expect(stat("/disk/xtestdir/sub", &st) == 0 && (st.st_mode & 0777) == 0750,
               "ACL-INHERIT-DIR-MODE", "subdirectory mode was not clamped to 0750");
        got_n = getxattr("/disk/xtestdir/sub", "system.posix_acl_default", got, sizeof(got));
        expect(got_n > 0 && acl_mode(got, got_n) == 0750,
               "ACL-INHERIT-DIR-DEFAULT", "subdirectory did not inherit the default ACL");
    } else {
        fail("ACL-INHERIT-DIR", "cannot create subdirectory");
    }
    ok("ACL");
}

static void print_crash(void) {
    char value[256];
    ssize_t n = getxattr("/disk/crash-xattr-file", "user.crash", value, sizeof(value));
    if (n < 0) {
        printf("XATTR-CRASH none\n");
        return;
    }
    value[n] = 0;
    printf("XATTR-CRASH %s\n", value);
}

static void crash_set(const char *value) {
    if (setxattr("/disk/crash-xattr-file", "user.crash", value, strlen(value), 0) != 0) {
        printf("XATTR-CRASH-SET-FAIL %d\n", errno);
        failures++;
        return;
    }
    printf("XATTR-CRASH-SET %s\n", value);
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: xattr-probe basic|print|crash-set VALUE\n");
        return 2;
    }
    if (strcmp(argv[1], "basic") == 0) {
        basic();
        acl();
        acl_permissions();
        xattrat();
        printf("XATTR-ALL-%s\n", failures ? "FAIL" : "OK");
        return failures ? 1 : 0;
    }
    if (strcmp(argv[1], "print") == 0) {
        print_crash();
        return 0;
    }
    if (strcmp(argv[1], "crash-set") == 0 && argc >= 3) {
        crash_set(argv[2]);
        return failures ? 1 : 0;
    }
    fprintf(stderr, "unknown mode\n");
    return 2;
}
