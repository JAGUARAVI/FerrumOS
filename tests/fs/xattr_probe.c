/* Linux xattr/POSIX-ACL probe for the FerrumOS Linux ABI.
 *
 * Runs as a static glibc binary on /disk (FFS2). It exercises the classic
 * setxattr/getxattr/listxattr/removexattr family, including the l-prefixed
 * and f-prefixed variants, XATTR_CREATE/REPLACE, ENODATA, trusted policy, the Linux
 * version-2 system.posix_acl_* encoding, and default-ACL inheritance through
 * open(O_CREAT)/mkdir.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/xattr.h>
#include <unistd.h>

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
