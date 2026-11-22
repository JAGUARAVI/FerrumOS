/* Symbolic- and hard-link probe for the FerrumOS Linux ABI.
 *
 * Static glibc, no /proc dependency.  Exercises symlink/symlinkat,
 * readlink/readlinkat, lstat/newfstatat(AT_SYMLINK_NOFOLLOW), O_NOFOLLOW,
 * ELOOP, dangling links, symlink-to-directory traversal, unlink/rename of a
 * link, execve through a link, and link/linkat link counts and shared bytes.
 *
 * Markers: LINK-DISK-OK, LINK-TMP-OK, LINK-PROBE-OK.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;

static void fail(const char *fmt, ...) {
    va_list ap;
    failures++;
    fprintf(stderr, "LINK-FAIL: ");
    va_start(ap, fmt);
    vfprintf(stderr, fmt, ap);
    va_end(ap);
    fputc('\n', stderr);
}

static int write_file(const char *path, const void *data, size_t len) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0)
        return -1;
    const char *p = data;
    while (len) {
        ssize_t n = write(fd, p, len);
        if (n <= 0) {
            close(fd);
            return -1;
        }
        p += n;
        len -= (size_t)n;
    }
    close(fd);
    return 0;
}

static int read_file(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0)
        return -1;
    buf[n] = 0;
    return (int)n;
}

static int read_link(const char *path, char *buf, size_t cap) {
    ssize_t n = readlink(path, buf, cap - 1);
    if (n < 0)
        return -1;
    buf[n] = 0;
    return (int)n;
}

static void expect_errno(const char *what, int rc, int want) {
    if (rc != -1) {
        fail("%s unexpectedly succeeded", what);
        return;
    }
    if (errno != want) {
        fail("%s errno=%d expected %d", what, errno, want);
    }
}

static void probe_root(const char *root, const char *marker) {
    char dir[512], path[640], path2[640], path3[640], target[640];
    char linkbuf[1024];
    struct stat st, st2;
    int dfd;

    snprintf(dir, sizeof(dir), "%s/linkprobe.XXXXXX", root);
    if (!mkdtemp(dir)) {
        fail("mkdtemp(%s): %s", root, strerror(errno));
        return;
    }
    dfd = open(dir, O_RDONLY | O_DIRECTORY);
    if (dfd < 0) {
        fail("open dir %s: %s", dir, strerror(errno));
        return;
    }

    snprintf(target, sizeof(target), "%s/target.txt", dir);
    if (write_file(target, "hello-link", 10) != 0) {
        fail("write target: %s", strerror(errno));
    }

    /* Relative symlink, readlink, lstat vs stat. */
    snprintf(path, sizeof(path), "%s/rel", dir);
    if (symlink("target.txt", path) != 0)
        fail("symlink(relative): %s", strerror(errno));
    if (read_link(path, linkbuf, sizeof(linkbuf)) != 10 ||
        strcmp(linkbuf, "target.txt") != 0)
        fail("readlink(relative) got %d '%s'", (int)strlen(linkbuf), linkbuf);
    if (lstat(path, &st) != 0 || !S_ISLNK(st.st_mode) || st.st_nlink != 1)
        fail("lstat(rel) not a 1-link symlink");
    if (st.st_size != 10)
        fail("lstat(rel) size=%lld expected 10", (long long)st.st_size);
    if (stat(path, &st2) != 0 || !S_ISREG(st2.st_mode) || st2.st_size != 10)
        fail("stat(rel) did not follow to target");
    if (st.st_ino == st2.st_ino)
        fail("symlink and target share an inode");

    /* Absolute symlink. */
    snprintf(path2, sizeof(path2), "%s/abs", dir);
    if (symlink(target, path2) != 0)
        fail("symlink(absolute): %s", strerror(errno));
    if (read_link(path2, linkbuf, sizeof(linkbuf)) < 0 ||
        strcmp(linkbuf, target) != 0)
        fail("readlink(absolute) '%s' != '%s'", linkbuf, target);

    /* `/..` clamps at the root instead of escaping it. */
    if (stat("/", &st) != 0 || stat("/..", &st2) != 0 ||
        st.st_ino != st2.st_ino)
        fail("stat(/..) does not clamp to /");

    /* A target containing `..` is applied to the link's directory. */
    snprintf(path3, sizeof(path3), "%s/sub", dir);
    if (mkdir(path3, 0755) != 0)
        fail("mkdir(sub for ..): %s", strerror(errno));
    snprintf(path2, sizeof(path2), "%s/sub/up", dir);
    if (symlink("../target.txt", path2) != 0)
        fail("symlink(..): %s", strerror(errno));
    if (read_file(path2, linkbuf, sizeof(linkbuf)) != 10 ||
        strcmp(linkbuf, "hello-link") != 0)
        fail("symlink target with .. did not resolve from the link directory");

    /* symlinkat/readlinkat relative to a directory fd. */
    if (symlinkat("target.txt", dfd, "at") != 0)
        fail("symlinkat: %s", strerror(errno));
    memset(linkbuf, 0, sizeof(linkbuf));
    if (readlinkat(dfd, "at", linkbuf, sizeof(linkbuf)) != 10 ||
        strcmp(linkbuf, "target.txt") != 0)
        fail("readlinkat got '%s'", linkbuf);

    /* Following open vs O_NOFOLLOW. */
    if (read_file(path, linkbuf, sizeof(linkbuf)) != 10 ||
        strcmp(linkbuf, "hello-link") != 0)
        fail("open(rel) did not read target");
    errno = 0;
    expect_errno("open(O_NOFOLLOW)",
                 open(path, O_RDONLY | O_NOFOLLOW), ELOOP);
    errno = 0;
    expect_errno("openat(O_NOFOLLOW)",
                 openat(dfd, "rel", O_RDONLY | O_NOFOLLOW), ELOOP);

    /* fstatat follow/no-follow. */
    if (fstatat(dfd, "rel", &st, AT_SYMLINK_NOFOLLOW) != 0 || !S_ISLNK(st.st_mode))
        fail("fstatat(AT_SYMLINK_NOFOLLOW) did not return link");
    if (fstatat(dfd, "rel", &st, 0) != 0 || !S_ISREG(st.st_mode))
        fail("fstatat(0) did not follow link");

    /* Loop: 40-expansion limit returns ELOOP. */
    snprintf(path3, sizeof(path3), "%s/loop-a", dir);
    if (symlink("loop-b", path3) != 0)
        fail("symlink(loop-a): %s", strerror(errno));
    snprintf(path2, sizeof(path2), "%s/loop-b", dir);
    if (symlink("loop-a", path2) != 0)
        fail("symlink(loop-b): %s", strerror(errno));
    errno = 0;
    expect_errno("stat(loop)", stat(path3, &st), ELOOP);
    errno = 0;
    expect_errno("open(loop)", open(path3, O_RDONLY), ELOOP);

    /* Dangling link: lstat works, stat/open are ENOENT. */
    snprintf(path2, sizeof(path2), "%s/dangling", dir);
    if (symlink("missing-target", path2) != 0)
        fail("symlink(dangling): %s", strerror(errno));
    if (lstat(path2, &st) != 0 || !S_ISLNK(st.st_mode))
        fail("lstat(dangling) failed");
    errno = 0;
    expect_errno("stat(dangling)", stat(path2, &st), ENOENT);
    errno = 0;
    expect_errno("open(dangling)", open(path2, O_RDONLY), ENOENT);

    /* Symlink to a directory: traversal through the link. */
    snprintf(path3, sizeof(path3), "%s/sub", dir);
    snprintf(path2, sizeof(path2), "%s/sub/file", dir);
    if (write_file(path2, "in-sub", 6) != 0)
        fail("write sub/file: %s", strerror(errno));
    snprintf(path2, sizeof(path2), "%s/dlink", dir);
    if (symlink("sub", path2) != 0)
        fail("symlink(dir): %s", strerror(errno));
    snprintf(path3, sizeof(path3), "%s/dlink/file", dir);
    if (read_file(path3, linkbuf, sizeof(linkbuf)) != 6 ||
        strcmp(linkbuf, "in-sub") != 0)
        fail("traversal through symlink-to-dir failed");
    snprintf(path3, sizeof(path3), "%s/dlink/newfile", dir);
    if (write_file(path3, "created", 7) != 0)
        fail("create through symlink-to-dir: %s", strerror(errno));
    snprintf(path2, sizeof(path2), "%s/sub/newfile", dir);
    if (read_file(path2, linkbuf, sizeof(linkbuf)) != 7)
        fail("create through symlink did not land in target dir");

    /* unlink of a symlink removes the link, not the target. */
    if (unlink(path) != 0)
        fail("unlink(rel): %s", strerror(errno));
    if (lstat(path, &st) == 0 || errno != ENOENT)
        fail("unlinked symlink still visible");
    if (stat(target, &st) != 0)
        fail("target disappeared after unlinking link");

    /* rename of a symlink. */
    snprintf(path, sizeof(path), "%s/rename-a", dir);
    snprintf(path2, sizeof(path2), "%s/rename-b", dir);
    if (symlink("target.txt", path) != 0)
        fail("symlink(rename): %s", strerror(errno));
    if (rename(path, path2) != 0)
        fail("rename(symlink): %s", strerror(errno));
    if (read_link(path2, linkbuf, sizeof(linkbuf)) != 10 ||
        strcmp(linkbuf, "target.txt") != 0)
        fail("renamed symlink target lost");
    if (lstat(path, &st) == 0)
        fail("old symlink name still present");

    /* Hard links: same inode, shared bytes, nlink, last unlink. */
    snprintf(path, sizeof(path), "%s/hard-a", dir);
    snprintf(path2, sizeof(path2), "%s/hard-b", dir);
    snprintf(path3, sizeof(path3), "%s/hard-c", dir);
    if (write_file(path, "hard-data", 9) != 0)
        fail("write hard-a: %s", strerror(errno));
    if (link(path, path2) != 0)
        fail("link: %s", strerror(errno));
    if (stat(path, &st) != 0 || stat(path2, &st2) != 0)
        fail("stat hard links: %s", strerror(errno));
    if (st.st_ino != st2.st_ino || st.st_nlink != 2)
        fail("hard links ino/nlink wrong (%llu/%llu nlink=%llu)",
             (unsigned long long)st.st_ino, (unsigned long long)st2.st_ino,
             (unsigned long long)st.st_nlink);
    if (read_file(path2, linkbuf, sizeof(linkbuf)) != 9 ||
        strcmp(linkbuf, "hard-data") != 0)
        fail("hard link did not share original bytes");
    if (write_file(path2, "updated", 7) != 0)
        fail("rewrite through hard link: %s", strerror(errno));
    if (read_file(path, linkbuf, sizeof(linkbuf)) != 7 ||
        strcmp(linkbuf, "updated") != 0)
        fail("write through one hard link not visible through the other");
    if (unlink(path) != 0)
        fail("unlink(hard-a): %s", strerror(errno));
    if (stat(path2, &st) != 0 || st.st_nlink != 1)
        fail("remaining hard link nlink != 1");
    if (read_file(path2, linkbuf, sizeof(linkbuf)) != 7 ||
        strcmp(linkbuf, "updated") != 0)
        fail("remaining hard link lost data");
    if (linkat(dfd, "hard-b", dfd, "hard-c", 0) != 0)
        fail("linkat: %s", strerror(errno));
    if (stat(path2, &st) != 0 || st.st_nlink != 2)
        fail("linkat did not raise nlink");
    if (unlink(path2) != 0 || unlink(path3) != 0)
        fail("unlink last hard links: %s", strerror(errno));
    if (stat(path2, &st) == 0 || errno != ENOENT)
        fail("last hard link still exists");

    /* Hard link to a directory is EPERM. */
    errno = 0;
    expect_errno("link(dir)", link(dir, path), EPERM);

    /* linkat(AT_SYMLINK_FOLLOW) links the target, not the link. */
    snprintf(path3, sizeof(path3), "%s/follow-link", dir);
    if (symlink("target.txt", path3) != 0)
        fail("symlink(follow): %s", strerror(errno));
    snprintf(path2, sizeof(path2), "%s/follow-target", dir);
    if (linkat(dfd, "follow-link", dfd, "follow-target", AT_SYMLINK_FOLLOW) != 0)
        fail("linkat(FOLLOW): %s", strerror(errno));
    if (stat(path2, &st) != 0 || !S_ISREG(st.st_mode) ||
        stat(target, &st2) != 0 || st.st_ino != st2.st_ino)
        fail("linkat(FOLLOW) did not link the target inode");
    unlink(path2);
    unlink(path3);

    /* Link to the symlink itself (no follow). */
    snprintf(path3, sizeof(path3), "%s/self-link", dir);
    if (symlink("target.txt", path3) != 0)
        fail("symlink(self): %s", strerror(errno));
    snprintf(path2, sizeof(path2), "%s/self-link-2", dir);
    if (link(path3, path2) != 0)
        fail("link(symlink): %s", strerror(errno));
    if (lstat(path2, &st) != 0 || !S_ISLNK(st.st_mode) || st.st_nlink != 2)
        fail("hard-linked symlink type/nlink wrong");
    unlink(path2);
    unlink(path3);

    close(dfd);
    printf("%s\n", marker);
}

static void probe_exec(void) {
    char dir[512], link[640];
    struct stat st;
    snprintf(dir, sizeof(dir), "/disk/linkexec");
    mkdir(dir, 0755);
    snprintf(link, sizeof(link), "%s/hello", dir);
    unlink(link);
    if (symlink("/disk/bin/hello-glibc", link) != 0) {
        fail("symlink(exec): %s", strerror(errno));
        return;
    }
    if (stat("/disk/bin/hello-glibc", &st) != 0) {
        /* The ABI test injects the glibc fixture; skip if absent. */
        return;
    }
    pid_t pid = fork();
    if (pid == 0) {
        char *const argv[] = { (char *)"hello-through-link", NULL };
        execve(link, argv, environ);
        _exit(127);
    }
    if (pid < 0) {
        fail("fork(exec): %s", strerror(errno));
        return;
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0)
        fail("execve through symlink failed status=%d", status);
    unlink(link);
    rmdir(dir);
}

int main(void) {
    printf("LINK-PROBE start\n");
    probe_root("/disk", "LINK-DISK-OK");
    probe_root("/tmp", "LINK-TMP-OK");
    probe_exec();
    if (failures) {
        printf("LINK-PROBE-FAIL %d\n", failures);
        return 1;
    }
    printf("LINK-PROBE-OK\n");
    return 0;
}
