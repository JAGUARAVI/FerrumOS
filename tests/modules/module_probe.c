/* Real load/unload exercise for FerrumOS kernel modules.
 *
 * Runs as a Linux-ABI static binary and drives the actual Linux syscall
 * numbers.  The module object is injected at /disk/fmodtest.ko; the negative
 * fixture at /disk/fmodbad.ko references a missing export.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <unistd.h>

#ifndef SYS_init_module
#define SYS_init_module 175
#endif
#ifndef SYS_delete_module
#define SYS_delete_module 176
#endif
#ifndef SYS_create_module
#define SYS_create_module 174
#endif
#ifndef SYS_get_kernel_syms
#define SYS_get_kernel_syms 177
#endif
#ifndef SYS_query_module
#define SYS_query_module 178
#endif
#ifndef SYS_finit_module
#define SYS_finit_module 313
#endif

static int failures;

#define CHECK(cond, ...)                                                       \
    do {                                                                       \
        if (!(cond)) {                                                         \
            failures++;                                                        \
            printf("MODULES-PROBE FAIL: ");                                    \
            printf(__VA_ARGS__);                                               \
            printf("\n");                                                      \
        }                                                                      \
    } while (0)

static long read_file(const char *path, char *out, size_t cap)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, out, cap - 1);
    close(fd);
    if (n < 0)
        return -1;
    out[n] = 0;
    return n;
}

static unsigned char *slurp(const char *path, size_t *len)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return NULL;
    struct stat st;
    if (fstat(fd, &st) != 0 || st.st_size <= 0 || st.st_size > 1024 * 1024) {
        close(fd);
        return NULL;
    }
    unsigned char *buf = malloc((size_t)st.st_size);
    if (!buf) {
        close(fd);
        return NULL;
    }
    size_t got = 0;
    while (got < (size_t)st.st_size) {
        ssize_t n = read(fd, buf + got, (size_t)st.st_size - got);
        if (n <= 0) {
            free(buf);
            close(fd);
            return NULL;
        }
        got += (size_t)n;
    }
    close(fd);
    *len = got;
    return buf;
}

static int load_init(const char *path, const char *params)
{
    size_t len = 0;
    unsigned char *img = slurp(path, &len);
    if (!img)
        return -1;
    errno = 0;
    long r = syscall(SYS_init_module, img, (unsigned long)len,
                     (unsigned long)params);
    int e = errno;
    free(img);
    errno = e;
    return (int)r;
}

static int load_finit(const char *path, const char *params)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    errno = 0;
    long r = syscall(SYS_finit_module, fd, (unsigned long)params, 0UL);
    int e = errno;
    close(fd);
    errno = e;
    return (int)r;
}

static long unload(const char *name, int nonblock)
{
    errno = 0;
    return syscall(SYS_delete_module, (unsigned long)name,
                   nonblock ? O_NONBLOCK : 0UL);
}

static int read_int(const char *path)
{
    char buf[128];
    if (read_file(path, buf, sizeof(buf)) < 0)
        return -1;
    return atoi(buf);
}

static void trim(char *s)
{
    size_t n = strlen(s);
    while (n && (s[n - 1] == '\n' || s[n - 1] == '\r' || s[n - 1] == ' '))
        s[--n] = 0;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    char buf[8192];
    char small[256] = {0};
    int fd;
    ssize_t n;

    CHECK(getuid() == 0, "probe must run as root, uid=%d", getuid());

    /* --- init_module: load, then observe live kernel state ---------------- */
    errno = 0;
    int r = load_init("/disk/fmodtest.ko", "greeting=modules-ok");
    CHECK(r == 0, "init_module(fmodtest) failed: r=%d errno=%d", r, errno);
    if (r != 0) {
        printf("MODULES-PROBE FAIL: cannot continue without a loaded module\n");
        return 1;
    }

    CHECK(read_file("/proc/modules", buf, sizeof(buf)) > 0 &&
              strstr(buf, "fmodtest ") != NULL,
          "/proc/modules missing fmodtest: %s", buf);
    CHECK(strstr(buf, "Live") != NULL, "/proc/modules has no Live state");

    CHECK(read_file("/sys/module/fmodtest/initstate", small, sizeof(small)) > 0,
          "missing initstate");
    trim(small);
    CHECK(strcmp(small, "live") == 0, "initstate='%s'", small);
    CHECK(read_int("/sys/module/fmodtest/refcnt") == 0,
          "initial refcnt is not 0");
    CHECK(read_int("/sys/module/fmodtest/size") > 0, "module size is not positive");
    CHECK(read_file("/sys/module/fmodtest/parameters/greeting", small,
                    sizeof(small)) > 0,
          "missing parameters/greeting");
    trim(small);
    CHECK(strcmp(small, "modules-ok") == 0,
          "greeting parameter='%s'", small);
    CHECK(read_file("/sys/module/fmodbad/refcnt", small, sizeof(small)) < 0,
          "unloaded module fmodbad exists in sysfs");

    struct stat st;
    memset(&st, 0, sizeof(st));
    CHECK(stat("/dev/fmodtest", &st) == 0 && S_ISCHR(st.st_mode),
          "/dev/fmodtest is not a character device (errno=%d)", errno);
    CHECK(stat("/dev/fmodtest", &st) == 0 && major(st.st_rdev) == 10,
          "unexpected device major %u", major(st.st_rdev));

    /* --- open/read/write through the module callbacks -------------------- */
    fd = open("/dev/fmodtest", O_RDWR);
    CHECK(fd >= 0, "open(/dev/fmodtest) failed: errno=%d", errno);
    if (fd >= 0) {
        n = read(fd, buf, sizeof(buf) - 1);
        CHECK(n > 0, "module read failed: n=%zd errno=%d", n, errno);
        if (n > 0) {
            buf[n] = 0;
            CHECK(strstr(buf, "greeting=modules-ok") != NULL,
                  "module read lacks greeting: %s", buf);
            CHECK(strstr(buf, "writes=0") != NULL,
                  "module read lacks writes=0: %s", buf);
        }
        CHECK(read_int("/sys/module/fmodtest/refcnt") == 1,
              "refcnt while open is not 1");

        errno = 0;
        long busy = unload("fmodtest", 1);
        CHECK(busy == -1 && errno == EWOULDBLOCK,
              "O_NONBLOCK unload of busy module: r=%ld errno=%d", busy, errno);
        CHECK(read_file("/proc/modules", buf, sizeof(buf)) > 0 &&
                  strstr(buf, "fmodtest ") != NULL,
              "busy module disappeared from /proc/modules");

        CHECK(write(fd, "ping", 4) == 4, "module write failed: errno=%d", errno);
        close(fd);
        fd = open("/dev/fmodtest", O_RDONLY);
        CHECK(fd >= 0, "reopen after write failed: errno=%d", errno);
        n = -1;
        if (fd >= 0) {
            n = read(fd, buf, sizeof(buf) - 1);
            CHECK(n > 0, "module second read failed: n=%zd", n);
            if (n > 0) {
                buf[n] = 0;
                CHECK(strstr(buf, "writes=1") != NULL,
                      "write counter not visible: %s", buf);
                CHECK(strstr(buf, "last=ping") != NULL,
                      "last write not visible: %s", buf);
            }
            close(fd);
        }
    }
    CHECK(read_int("/sys/module/fmodtest/refcnt") == 0,
          "refcnt after close is not 0");

    /* --- delete_module: unload and prove the device disappeared ---------- */
    errno = 0;
    CHECK(unload("fmodtest", 0) == 0, "delete_module failed: errno=%d", errno);
    CHECK(read_file("/proc/modules", buf, sizeof(buf)) >= 0 &&
              strstr(buf, "fmodtest ") == NULL,
          "fmodtest still in /proc/modules");
    errno = 0;
    CHECK(access("/dev/fmodtest", F_OK) != 0 && errno == ENOENT,
          "/dev/fmodtest still exists (errno=%d)", errno);
    errno = 0;
    CHECK(stat("/dev/fmodtest", &st) != 0 && errno == ENOENT,
          "stat(/dev/fmodtest) after unload (errno=%d)", errno);
    errno = 0;
    CHECK(read_file("/sys/module/fmodtest/refcnt", small, sizeof(small)) < 0,
          "sysfs module entry survived unload");

    /* --- finit_module loads the same image from an fd -------------------- */
    errno = 0;
    r = load_finit("/disk/fmodtest.ko", "greeting=finit-ok");
    CHECK(r == 0, "finit_module failed: r=%d errno=%d", r, errno);
    fd = open("/dev/fmodtest", O_RDONLY);
    CHECK(fd >= 0, "finit-loaded device missing: errno=%d", errno);
    if (fd >= 0) {
        n = read(fd, buf, sizeof(buf) - 1);
        if (n > 0) {
            buf[n] = 0;
            CHECK(strstr(buf, "greeting=finit-ok") != NULL,
                  "finit parameter not applied: %s", buf);
        }
        close(fd);
    }
    errno = 0;
    CHECK(unload("fmodtest", 0) == 0, "unload after finit: errno=%d", errno);

    /* --- duplicate load is EEXIST ---------------------------------------- */
    CHECK(load_init("/disk/fmodtest.ko", "") == 0,
          "duplicate-test first load failed: errno=%d", errno);
    errno = 0;
    r = load_init("/disk/fmodtest.ko", "");
    CHECK(r == -1 && errno == EEXIST,
          "duplicate load: r=%d errno=%d (want EEXIST)", r, errno);
    CHECK(unload("fmodtest", 0) == 0, "duplicate-test unload failed");

    /* --- unknown export is rejected before init runs --------------------- */
    errno = 0;
    r = load_init("/disk/fmodbad.ko", "");
    CHECK(r == -1 && errno == ENOENT,
          "unresolved-symbol module: r=%d errno=%d (want ENOENT)", r, errno);
    CHECK(read_file("/proc/modules", buf, sizeof(buf)) >= 0 &&
              strstr(buf, "fmodbad") == NULL,
          "failed module left a /proc/modules entry");

    /* --- init failure after device registration is fully undone ---------- */
    errno = 0;
    r = load_init("/disk/fmodfail.ko", "");
    CHECK(r == -1 && errno == ENOMEM,
          "failing-init module: r=%d errno=%d (want ENOMEM)", r, errno);
    errno = 0;
    CHECK(access("/dev/fmodfail", F_OK) != 0 && errno == ENOENT,
          "failed init left /dev/fmodfail (errno=%d)", errno);
    CHECK(read_file("/proc/modules", buf, sizeof(buf)) >= 0 &&
              strstr(buf, "fmodfail") == NULL,
          "failed init left a /proc/modules entry");
    errno = 0;
    CHECK(read_file("/sys/module/fmodfail/refcnt", small, sizeof(small)) < 0,
          "failed init left /sys/module/fmodfail/refcnt");

    /* --- removed/legacy module syscalls match Linux ---------------------- */
    errno = 0;
    CHECK(syscall(SYS_create_module, 0UL, 0UL) == -1 && errno == ENOSYS,
          "create_module did not return ENOSYS (errno=%d)", errno);
    errno = 0;
    CHECK(syscall(SYS_get_kernel_syms, 0UL) == -1 && errno == ENOSYS,
          "get_kernel_syms did not return ENOSYS (errno=%d)", errno);
    errno = 0;
    CHECK(syscall(SYS_query_module, 0UL, 0UL, 0UL, 0UL, 0UL) == -1 &&
              errno == ENOSYS,
          "query_module did not return ENOSYS (errno=%d)", errno);

    /* --- malformed ELF is ENOEXEC, not a crash ---------------------------- */
    {
        unsigned char bad[16] = {0x7f, 'E', 'L', 'F', 2, 1, 1};
        errno = 0;
        r = (int)syscall(SYS_init_module, bad, sizeof(bad), 0UL);
        CHECK(r == -1 && errno == ENOEXEC,
              "malformed image: r=%d errno=%d (want ENOEXEC)", r, errno);
    }

    /* --- root-only: drop uid and prove both mutators refuse -------------- */
    CHECK(setuid(65534) == 0, "setuid(65534) failed: errno=%d", errno);
    {
        unsigned char dummy[8] = {0};
        errno = 0;
        r = (int)syscall(SYS_init_module, dummy, sizeof(dummy), 0UL);
        CHECK(r == -1 && errno == EPERM,
              "non-root init_module: r=%d errno=%d (want EPERM)", r, errno);
        errno = 0;
        long d = syscall(SYS_delete_module, (unsigned long)"anything", 0UL);
        CHECK(d == -1 && errno == EPERM,
              "non-root delete_module: r=%ld errno=%d (want EPERM)", d, errno);
    }

    if (failures == 0) {
        printf("MODULES-PROBE PASS\n");
        return 0;
    }
    printf("MODULES-PROBE FAIL: %d check(s)\n", failures);
    return 1;
}
