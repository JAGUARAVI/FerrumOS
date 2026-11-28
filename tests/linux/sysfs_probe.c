/* Linux /sys compatibility probe for FerrumOS.
 *
 * Proves the bounded read-only sysfs M1:
 *   - directory reads (getdents64) for /sys, class/net, block, dev and devices
 *   - live net attributes from the network stack (lo always, eth0 if present)
 *   - live block device size/dev/ro backed by the block layer
 *   - devtmpfs char/block major:minor symlinks under /sys/dev
 *   - DRM card status when virtio-gpu exposed a card
 *   - symlink readlink/follow/O_NOFOLLOW, stat/lstat/statx
 *   - attr st_size=4096 and lseek/short-read/pread semantics
 *   - ENOENT for unknown paths, EISDIR on directory reads, ENOTDIR on files
 *   - read-only permissions: 0444 attrs, 0555 dirs, 0777 symlinks
 *
 * Build: gcc -static -O2 -no-pie sysfs_probe.c -o sysfsprobe
 * Run:   linux /disk/bin/sysfsprobe
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <unistd.h>

#ifndef SYS_getdents64
#define SYS_getdents64 217
#endif

struct linux_dirent64 {
    uint64_t d_ino;
    int64_t d_off;
    unsigned short d_reclen;
    unsigned char d_type;
    char d_name[];
};

static int failures;

static int fail(const char *fmt, ...) {
    va_list ap;
    printf("SYSFS-FAIL ");
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    printf("\n");
    failures++;
    return -1;
}

static ssize_t read_all(const char *path, char *buf, size_t cap) {
    if (cap == 0)
        return -1;
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    size_t used = 0;
    while (used + 1 < cap) {
        ssize_t n = read(fd, buf + used, cap - 1 - used);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            close(fd);
            return -1;
        }
        if (n == 0)
            break;
        used += (size_t)n;
    }
    close(fd);
    buf[used] = 0;
    return (ssize_t)used;
}

static int read_expect(const char *path, const char *want) {
    char buf[512];
    ssize_t n = read_all(path, buf, sizeof(buf));
    if (n < 0)
        return fail("read %s: errno=%d", path, errno);
    if (strcmp(buf, want) != 0)
        return fail("read %s: got '%s' want '%s'", path, buf, want);
    return 0;
}

static int link_expect(const char *path, const char *want) {
    char buf[512];
    ssize_t n = readlink(path, buf, sizeof(buf) - 1);
    if (n < 0)
        return fail("readlink %s: errno=%d", path, errno);
    buf[n] = 0;
    if (strcmp(buf, want) != 0)
        return fail("readlink %s: got '%s' want '%s'", path, buf, want);
    return 0;
}

static int mode_expect(const char *path, mode_t want) {
    struct stat st;
    if (lstat(path, &st) != 0)
        return fail("lstat %s: errno=%d", path, errno);
    if ((st.st_mode & 07777) != (want & 07777))
        return fail("mode %s: got %04o want %04o", path,
                    (unsigned)(st.st_mode & 07777), (unsigned)(want & 07777));
    return 0;
}

/* Collect non-dot names; verifies the directory starts with . and .. and
 * returns a bounded entry count. */
static int dir_list(const char *path, char names[][32], unsigned char types[],
                    int max, int *count) {
    int fd = open(path, O_RDONLY | O_DIRECTORY);
    if (fd < 0)
        return fail("open dir %s: errno=%d", path, errno);
    char buf[4096];
    int seen_dot = 0, seen_dotdot = 0;
    *count = 0;
    for (;;) {
        int n = (int)syscall(SYS_getdents64, fd, buf, sizeof(buf));
        if (n < 0) {
            close(fd);
            return fail("getdents %s: errno=%d", path, errno);
        }
        if (n == 0)
            break;
        int off = 0;
        while (off < n) {
            struct linux_dirent64 *d = (struct linux_dirent64 *)(buf + off);
            if (d->d_reclen == 0 || off + d->d_reclen > n) {
                close(fd);
                return fail("getdents %s: malformed dirent", path);
            }
            if (strcmp(d->d_name, ".") == 0) {
                seen_dot = 1;
            } else if (strcmp(d->d_name, "..") == 0) {
                seen_dotdot = 1;
            } else {
                if (*count >= max) {
                    close(fd);
                    return fail("dir %s: more than %d entries", path, max);
                }
                snprintf(names[*count], 32, "%s", d->d_name);
                types[*count] = d->d_type;
                (*count)++;
            }
            off += d->d_reclen;
        }
    }
    close(fd);
    if (!seen_dot || !seen_dotdot)
        return fail("dir %s: missing . or ..", path);
    return 0;
}

static int check_osrelease(void) {
    char buf[256];
    ssize_t n = read_all("/sys/kernel/osrelease", buf, sizeof(buf));
    if (n <= 0)
        return fail("osrelease: read errno=%d", errno);
    if (strcmp(buf, "6.1.0-ferrum\n") != 0)
        return fail("osrelease: got '%s'", buf);
    char content[256];
    snprintf(content, sizeof(content), "%s", buf);

    struct stat st;
    if (stat("/sys/kernel/osrelease", &st) != 0)
        return fail("osrelease: stat errno=%d", errno);
    if (!S_ISREG(st.st_mode))
        return fail("osrelease: not regular mode=%o", st.st_mode);
    if ((st.st_mode & 07777) != 0444)
        return fail("osrelease: mode=%04o", (unsigned)(st.st_mode & 07777));
    if (st.st_size != 4096)
        return fail("osrelease: st_size=%lld", (long long)st.st_size);
    if (st.st_nlink < 1)
        return fail("osrelease: st_nlink=%lu", (unsigned long)st.st_nlink);

    int fd = open("/sys/kernel/osrelease", O_RDONLY);
    if (fd < 0)
        return fail("osrelease: open errno=%d", errno);
    off_t end = lseek(fd, 0, SEEK_END);
    if (end != 4096)
        return fail("osrelease: SEEK_END=%lld", (long long)end);
    if (read(fd, buf, sizeof(buf)) != 0)
        return fail("osrelease: read at end did not return 0");
    if (lseek(fd, 0, SEEK_SET) != 0)
        return fail("osrelease: rewind errno=%d", errno);
    n = read(fd, buf, 4);
    if (n != 4 || memcmp(buf, "6.1.", 4) != 0)
        return fail("osrelease: short prefix read n=%zd", n);
    if (pread(fd, buf, 5, 0) != 5 || memcmp(buf, "6.1.0", 5) != 0)
        return fail("osrelease: pread prefix mismatch");
    if (lseek(fd, 2, SEEK_SET) != 2 || read(fd, buf, 5) != 5 ||
        memcmp(buf, "1.0-f", 5) != 0)
        return fail("osrelease: SEEK_SET/read window mismatch");
    if (fstat(fd, &st) != 0 || st.st_size != 4096)
        return fail("osrelease: fstat size mismatch");
    close(fd);
    printf("SYSFS-OSRELEASE-OK %s", content);
    return 0;
}

static int check_dirs(void) {
    static const char *const root_names[] = {
        "block", "class", "dev", "devices", "kernel",
    };
    char names[32][32];
    unsigned char types[32];
    int count = 0;
    if (dir_list("/sys", names, types, 32, &count) != 0)
        return -1;
    for (size_t i = 0; i < sizeof(root_names) / sizeof(root_names[0]); i++) {
        int found = 0;
        for (int j = 0; j < count; j++)
            if (strcmp(names[j], root_names[i]) == 0)
                found = 1;
        if (!found)
            return fail("/sys: missing %s", root_names[i]);
    }
    static const char *const dirs[] = {
        "/sys", "/sys/class", "/sys/class/net", "/sys/block", "/sys/kernel",
        "/sys/dev", "/sys/dev/char", "/sys/dev/block", "/sys/devices",
        "/sys/devices/virtual", "/sys/devices/virtual/net",
        "/sys/devices/virtual/block", "/sys/devices/virtual/char",
    };
    for (size_t i = 0; i < sizeof(dirs) / sizeof(dirs[0]); i++) {
        struct stat st;
        if (stat(dirs[i], &st) != 0)
            return fail("stat dir %s: errno=%d", dirs[i], errno);
        if (!S_ISDIR(st.st_mode))
            return fail("%s: not a directory mode=%o", dirs[i], st.st_mode);
        if ((st.st_mode & 07777) != 0555)
            return fail("%s: mode=%04o", dirs[i],
                        (unsigned)(st.st_mode & 07777));
    }
    struct stat st;
    if (stat("/sys/class/net/", &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("trailing-slash directory stat failed errno=%d", errno);
    printf("SYSFS-DIRS-OK root_entries=%d\n", count);
    return 0;
}

static int check_iface(const char *name, const char *address,
                       const char *operstate, const char *ifindex,
                       const char *type, const char *mtu) {
    char path[128];
    snprintf(path, sizeof(path), "/sys/class/net/%s/address", name);
    if (read_expect(path, address) != 0)
        return -1;
    snprintf(path, sizeof(path), "/sys/class/net/%s/operstate", name);
    if (read_expect(path, operstate) != 0)
        return -1;
    snprintf(path, sizeof(path), "/sys/class/net/%s/ifindex", name);
    if (read_expect(path, ifindex) != 0)
        return -1;
    snprintf(path, sizeof(path), "/sys/class/net/%s/type", name);
    if (read_expect(path, type) != 0)
        return -1;
    snprintf(path, sizeof(path), "/sys/class/net/%s/mtu", name);
    if (read_expect(path, mtu) != 0)
        return -1;

    /* The discovery alias and the /sys/devices/virtual target must agree. */
    char devpath[128];
    char a[64], b[64];
    snprintf(path, sizeof(path), "/sys/class/net/%s/address", name);
    snprintf(devpath, sizeof(devpath), "/sys/devices/virtual/net/%s/address", name);
    if (read_all(path, a, sizeof(a)) <= 0 || read_all(devpath, b, sizeof(b)) <= 0)
        return fail("net %s: address alias read errno=%d", name, errno);
    if (strcmp(a, b) != 0)
        return fail("net %s: class/devices address differ", name);

    snprintf(path, sizeof(path), "/sys/class/net/%s", name);
    struct stat st;
    if (lstat(path, &st) != 0 || !S_ISLNK(st.st_mode))
        return fail("net %s: lstat is not a symlink errno=%d", name, errno);
    if ((st.st_mode & 07777) != 0777)
        return fail("net %s: symlink mode=%04o", name,
                    (unsigned)(st.st_mode & 07777));
    if (stat(path, &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("net %s: stat did not follow to a directory", name);
    char want[128];
    snprintf(want, sizeof(want), "../../devices/virtual/net/%s", name);
    if (link_expect(path, want) != 0)
        return -1;

    int dirfd = open(path, O_RDONLY | O_DIRECTORY);
    if (dirfd < 0)
        return fail("net %s: open dir errno=%d", name, errno);
    close(dirfd);
    errno = 0;
    if (open(path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW) != -1 ||
        errno != ELOOP)
        return fail("net %s: O_NOFOLLOW errno=%d want ELOOP", name, errno);
    return 0;
}

static int check_net(void) {
    char names[8][32];
    unsigned char types[8];
    int count = 0;
    if (dir_list("/sys/class/net", names, types, 8, &count) != 0)
        return -1;
    int have_lo = 0, have_eth = 0;
    for (int i = 0; i < count; i++) {
        if (strcmp(names[i], "lo") == 0) {
            have_lo = 1;
            if (types[i] != DT_LNK)
                return fail("net: lo dtype=%u not DT_LNK", types[i]);
        }
        if (strcmp(names[i], "eth0") == 0)
            have_eth = 1;
    }
    if (!have_lo)
        return fail("net: lo missing");
    if (check_iface("lo", "00:00:00:00:00:00\n", "unknown\n", "2\n",
                    "772\n", "65536\n") != 0)
        return -1;
    printf("SYSFS-NET-OK lo ifindex=2 mtu=65536\n");
    if (have_eth) {
        char addr[64];
        if (read_all("/sys/class/net/eth0/address", addr, sizeof(addr)) <= 0)
            return fail("net: eth0 address read errno=%d", errno);
        if (strlen(addr) != 18 || addr[17] != '\n' ||
            addr[2] != ':' || addr[5] != ':' || addr[8] != ':' ||
            addr[11] != ':' || addr[14] != ':')
            return fail("net: eth0 address format '%s'", addr);
        for (int i = 0; i < 17; i++) {
            if (i == 2 || i == 5 || i == 8 || i == 11 || i == 14)
                continue;
            char c = addr[i];
            if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')))
                return fail("net: eth0 address digit '%c'", c);
        }
        const char *op = "down\n";
        char state[32];
        if (read_all("/sys/class/net/eth0/operstate", state, sizeof(state)) > 0) {
            if (strcmp(state, "up\n") == 0)
                op = "up\n";
            else if (strcmp(state, "down\n") != 0)
                return fail("net: eth0 operstate '%s'", state);
        }
            if (check_iface("eth0", addr, op, "1\n", "1\n", "1500\n") != 0)
            return -1;
        printf("SYSFS-NET-ETH-OK addr=%s", addr);
    } else {
        printf("SYSFS-NET-ETH-SKIP no NIC present\n");
    }

    /* /sys/class/net/<iface>/statistics counters: what `ip -s link` reads
     * instead of
     * /proc/net/dev.  Every standard counter must be openable (a missing one
     * is ENOENT to a monitoring agent), and the byte/packet totals must be
     * live unsigned integers rather than an error or a fixed constant. */
    {
        char names2[16][32];
        unsigned char types2[16];
        int n2 = 0;
        if (dir_list("/sys/class/net/lo/statistics", names2, types2, 16, &n2) != 0)
            return -1;
        static const char *want[] = {
            "rx_bytes", "rx_packets", "rx_errors", "rx_dropped",
            "tx_bytes", "tx_packets", "tx_errors", "tx_dropped",
            "multicast",
        };
        for (size_t i = 0; i < sizeof(want) / sizeof(want[0]); i++) {
            int seen = 0;
            for (int j = 0; j < n2; j++) {
                if (strcmp(names2[j], want[i]) == 0) {
                    seen = 1;
                    break;
                }
            }
            if (!seen)
                return fail("net statistics: %s missing", want[i]);
        }
        char buf[64];
        if (read_all("/sys/class/net/lo/statistics/rx_bytes", buf,
                     sizeof(buf)) <= 0)
            return fail("net statistics: rx_bytes read errno=%d", errno);
        char *end = NULL;
        errno = 0;
        unsigned long long before = strtoull(buf, &end, 10);
        if (errno != 0 || end == buf || (*end != '\n' && *end != 0))
            return fail("net statistics: rx_bytes '%s' not a number", buf);

        /* Generate real loopback traffic rather than assuming earlier probes
         * touched 127.0.0.1: a listening socket, a connect, a few bytes each
         * way.  This exercises the actual loopback send path, so the counter
         * must move. */
        int lfd = socket(AF_INET, SOCK_STREAM, 0);
        if (lfd < 0)
            return fail("net statistics: socket errno=%d", errno);
        struct sockaddr_in sa;
        memset(&sa, 0, sizeof sa);
        sa.sin_family = AF_INET;
        sa.sin_port = 0;
        sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        if (bind(lfd, (struct sockaddr *)&sa, sizeof sa) != 0) {
            close(lfd);
            return fail("net statistics: bind errno=%d", errno);
        }
        socklen_t sl = sizeof sa;
        if (getsockname(lfd, (struct sockaddr *)&sa, &sl) != 0 ||
            listen(lfd, 4) != 0) {
            close(lfd);
            return fail("net statistics: listen errno=%d", errno);
        }
        int cfd = socket(AF_INET, SOCK_STREAM, 0);
        if (cfd < 0 || connect(cfd, (struct sockaddr *)&sa, sizeof sa) != 0) {
            close(lfd);
            if (cfd >= 0)
                close(cfd);
            return fail("net statistics: connect errno=%d", errno);
        }
        int afd = accept(lfd, NULL, NULL);
        if (afd < 0) {
            close(cfd);
            close(lfd);
            return fail("net statistics: accept errno=%d", errno);
        }
        static const char msg[] = "loopback-statistics-probe";
        if (write(cfd, msg, sizeof msg - 1) != (ssize_t)(sizeof msg - 1)) {
            close(afd);
            close(cfd);
            close(lfd);
            return fail("net statistics: write errno=%d", errno);
        }
        char got[64];
        ssize_t rn = read(afd, got, sizeof msg - 1);
        int traffic_ok = (rn == (ssize_t)(sizeof msg - 1) &&
                          memcmp(got, msg, sizeof msg - 1) == 0);
        close(afd);
        close(cfd);
        close(lfd);
        if (!traffic_ok)
            return fail("net statistics: loopback round-trip failed");

        /* Retry briefly: the counter is updated on the send path, so it is
         * already visible by the time the read returned, but a scheduling
         * delay must not turn a real pass into a flake. */
        unsigned long long after = before;
        for (int i = 0; i < 50 && after <= before; i++) {
            if (read_all("/sys/class/net/lo/statistics/rx_bytes", buf,
                         sizeof(buf)) > 0) {
                errno = 0;
                end = NULL;
                unsigned long long v = strtoull(buf, &end, 10);
                if (errno == 0 && end != buf)
                    after = v;
            }
            if (after <= before && i < 49)
                usleep(10000);
        }
        if (after <= before)
            return fail("net statistics: lo rx_bytes did not grow "
                        "(%llu -> %llu) after loopback TCP",
                        before, after);
        printf("SYSFS-NET-STATS-OK lo rx_bytes %llu -> %llu entries=%d\n",
               before, after, n2);
    }
    return 0;
}

static int check_one_block(const char *name) {
    char path[160], devpath[160], buf[128], devline[32], want[160];
    unsigned long long size = 0;
    int read_only = 0;

    snprintf(path, sizeof(path), "/sys/block/%s", name);
    struct stat st;
    if (lstat(path, &st) != 0 || !S_ISLNK(st.st_mode))
        return fail("block %s: lstat not symlink errno=%d", name, errno);
    snprintf(want, sizeof(want), "../devices/virtual/block/%s", name);
    if (link_expect(path, want) != 0)
        return -1;
    if (stat(path, &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("block %s: stat did not follow directory", name);

    snprintf(path, sizeof(path), "/sys/block/%s/dev", name);
    if (read_all(path, devline, sizeof(devline)) <= 0)
        return fail("block %s: dev read errno=%d", name, errno);
    unsigned maj = 0, min = 0;
    if (sscanf(devline, "%u:%u", &maj, &min) != 2)
        return fail("block %s: dev parse '%s'", name, devline);
    if (maj != 240)
        return fail("block %s: major=%u want 240", name, maj);

    snprintf(path, sizeof(path), "/sys/block/%s/size", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("block %s: size read errno=%d", name, errno);
    size = strtoull(buf, NULL, 10);
    if (size == 0)
        return fail("block %s: size=0", name);

    snprintf(path, sizeof(path), "/sys/block/%s/ro", name);
    if (read_all(path, buf, sizeof(buf)) <= 0)
        return fail("block %s: ro read errno=%d", name, errno);
    if (strcmp(buf, "0\n") != 0 && strcmp(buf, "1\n") != 0)
        return fail("block %s: ro='%s'", name, buf);
    read_only = buf[0] == '1';

    snprintf(path, sizeof(path), "/sys/block/%s/size", name);
    snprintf(devpath, sizeof(devpath), "/sys/devices/virtual/block/%s/size", name);
    char a[64], b[64];
    if (read_all(path, a, sizeof(a)) <= 0 || read_all(devpath, b, sizeof(b)) <= 0)
        return fail("block %s: devices alias read errno=%d", name, errno);
    if (strcmp(a, b) != 0)
        return fail("block %s: class/devices size differ", name);

    char devstr[32];
    snprintf(devstr, sizeof(devstr), "%s", devline);
    devstr[strcspn(devstr, "\n")] = 0;
    snprintf(path, sizeof(path), "/sys/dev/block/%s", devstr);
    if (lstat(path, &st) != 0 || !S_ISLNK(st.st_mode))
        return fail("block %s: /sys/dev/block/%s not symlink errno=%d",
                    name, devstr, errno);
    snprintf(want, sizeof(want), "../../devices/virtual/block/%s", name);
    if (link_expect(path, want) != 0)
        return -1;
    snprintf(path, sizeof(path), "/sys/dev/block/%s/dev", devstr);
    if (read_expect(path, devline) != 0)
        return -1;

    printf("SYSFS-BLOCK-OK name=%s dev=%s size512=%llu ro=%d\n", name, devstr,
           size, read_only);
    return 0;
}

static int check_blocks(void) {
    char names[8][32];
    unsigned char types[8];
    int count = 0;
    if (dir_list("/sys/block", names, types, 8, &count) != 0)
        return -1;
    if (count < 1)
        return fail("block: no live block devices");
    if (check_one_block(names[0]) != 0)
        return -1;
    for (int i = 1; i < count; i++)
        if (check_one_block(names[i]) != 0)
            return -1;
    return 0;
}

static int check_char(void) {
    char names[32][32];
    unsigned char types[32];
    int count = 0;
    if (dir_list("/sys/dev/char", names, types, 32, &count) != 0)
        return -1;
    static const char *const required[] = {"1:3", "5:0", "5:1", "5:2"};
    for (size_t i = 0; i < sizeof(required) / sizeof(required[0]); i++) {
        int found = 0;
        for (int j = 0; j < count; j++) {
            if (strcmp(names[j], required[i]) == 0)
                found = 1;
        }
        if (!found)
            return fail("char: %s missing", required[i]);
    }
    int ptmx_count = 0;
    for (int j = 0; j < count; j++)
        if (strcmp(names[j], "5:2") == 0)
            ptmx_count++;
    if (ptmx_count != 1)
        return fail("char: 5:2 appears %d times", ptmx_count);

    if (link_expect("/sys/dev/char/5:1",
                    "../../devices/virtual/char/console") != 0)
        return -1;
    if (read_expect("/sys/dev/char/5:1/dev", "5:1\n") != 0)
        return -1;
    char uevent[256];
    if (read_all("/sys/dev/char/5:1/uevent", uevent, sizeof(uevent)) <= 0)
        return fail("char: console uevent errno=%d", errno);
    if (!strstr(uevent, "MAJOR=5") || !strstr(uevent, "MINOR=1") ||
        !strstr(uevent, "DEVNAME=console"))
        return fail("char: console uevent '%s'", uevent);
    if (read_expect("/sys/devices/virtual/char/console/dev", "5:1\n") != 0)
        return -1;
    if (mode_expect("/sys/dev/char/5:1", S_IFLNK | 0777) != 0)
        return -1;
    struct stat st;
    if (stat("/sys/dev/char/5:1", &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("char: 5:1 did not follow to a directory");
    printf("SYSFS-CHAR-OK count=%d\n", count);
    return 0;
}

static int check_drm(void) {
    struct stat st;
    if (lstat("/sys/class/drm/card0", &st) != 0) {
        if (errno == ENOENT) {
            printf("SYSFS-DRM-SKIP no DRM card0\n");
            return 0;
        }
        return fail("drm: lstat card0 errno=%d", errno);
    }
    if (!S_ISLNK(st.st_mode))
        return fail("drm: card0 not a symlink");
    if (link_expect("/sys/class/drm/card0",
                    "../../devices/virtual/drm/card0") != 0)
        return -1;
    if (stat("/sys/class/drm/card0", &st) != 0 || !S_ISDIR(st.st_mode))
        return fail("drm: card0 did not follow to a directory");
    if (read_expect("/sys/class/drm/card0/dev", "226:0\n") != 0)
        return -1;
    char uevent[256];
    if (read_all("/sys/class/drm/card0/uevent", uevent, sizeof(uevent)) <= 0)
        return fail("drm: uevent errno=%d", errno);
    if (!strstr(uevent, "DEVNAME=dri/card0") ||
        !strstr(uevent, "DEVTYPE=drm_minor"))
        return fail("drm: uevent '%s'", uevent);
    if (read_expect("/sys/class/drm/card0/card0-Virtual-1/status",
                    "connected\n") != 0)
        return -1;
    printf("SYSFS-DRM-OK card0 226:0\n");
    return 0;
}

static int expect_enoent(const char *path) {
    struct stat st;
    errno = 0;
    int fd = open(path, O_RDONLY);
    if (fd >= 0) {
        close(fd);
        return fail("enoent: open(%s) succeeded", path);
    }
    if (errno != ENOENT)
        return fail("enoent: open(%s) errno=%d", path, errno);
    errno = 0;
    if (stat(path, &st) != -1 || errno != ENOENT)
        return fail("enoent: stat(%s) errno=%d", path, errno);
    errno = 0;
    if (lstat(path, &st) != -1 || errno != ENOENT)
        return fail("enoent: lstat(%s) errno=%d", path, errno);
    errno = 0;
    if (access(path, F_OK) != -1 || errno != ENOENT)
        return fail("enoent: access(%s) errno=%d", path, errno);
    char buf[64];
    errno = 0;
    if (readlink(path, buf, sizeof(buf)) != -1 || errno != ENOENT)
        return fail("enoent: readlink(%s) errno=%d", path, errno);
    return 0;
}

static int check_errors(void) {
    static const char *const missing[] = {
        "/sys/does/not/exist",
        "/sys/kernel/nope",
        "/sys/class/net/nope/address",
        "/sys/block/nope/size",
        "/sys/dev/char/99:99",
        "/sys/dev/block/240:99",
    };
    for (size_t i = 0; i < sizeof(missing) / sizeof(missing[0]); i++)
        if (expect_enoent(missing[i]) != 0)
            return -1;
    /* Unknown sysfs opens must not create stale VFS nodes. */
    if (expect_enoent("/sys/does/not/exist") != 0)
        return -1;

    int dirfd = open("/sys/class/net", O_RDONLY | O_DIRECTORY);
    if (dirfd < 0)
        return fail("errors: open dir errno=%d", errno);
    char buf[64];
    errno = 0;
    if (read(dirfd, buf, sizeof(buf)) != -1 || errno != EISDIR)
        return fail("errors: read dir errno=%d want EISDIR", errno);
    close(dirfd);

    int fd = open("/sys/kernel/osrelease", O_RDONLY);
    if (fd < 0)
        return fail("errors: open file errno=%d", errno);
    errno = 0;
    if (syscall(SYS_getdents64, fd, buf, sizeof(buf)) != -1 || errno != ENOTDIR)
        return fail("errors: getdents file errno=%d want ENOTDIR", errno);
    errno = 0;
    if (readlink("/sys/kernel/osrelease", buf, sizeof(buf)) != -1 ||
        errno != EINVAL)
        return fail("errors: readlink file errno=%d want EINVAL", errno);
    close(fd);

    errno = 0;
    if (open("/sys/kernel/osrelease", O_RDONLY | O_DIRECTORY) != -1 ||
        errno != ENOTDIR)
        return fail("errors: O_DIRECTORY file errno=%d want ENOTDIR", errno);

    if (access("/sys/kernel/osrelease", R_OK) != 0)
        return fail("perm: R_OK file errno=%d", errno);
    errno = 0;
    if (access("/sys/kernel/osrelease", W_OK) != -1 || errno != EACCES)
        return fail("perm: W_OK file errno=%d want EACCES", errno);
    errno = 0;
    if (access("/sys/kernel/osrelease", X_OK) != -1 || errno != EACCES)
        return fail("perm: X_OK file errno=%d want EACCES", errno);
    if (access("/sys/class/net", X_OK) != 0)
        return fail("perm: X_OK dir errno=%d", errno);

    static const int badflags[] = {O_WRONLY, O_RDWR, O_RDONLY | O_CREAT,
                                   O_RDONLY | O_TRUNC};
    for (size_t i = 0; i < sizeof(badflags) / sizeof(badflags[0]); i++) {
        errno = 0;
        int bad = open("/sys/kernel/osrelease", badflags[i], 0600);
        if (bad != -1 || errno != EACCES)
            return fail("perm: open flags=%#x errno=%d want EACCES",
                        badflags[i], errno);
    }

    struct stat st;
    if (lstat("/sys/class/net/lo", &st) != 0 || !S_ISLNK(st.st_mode))
        return fail("meta: lstat lo not symlink");
    errno = 0;
    if (readlink("/sys/class/net", buf, sizeof(buf)) != -1 || errno != EINVAL)
        return fail("meta: readlink dir errno=%d want EINVAL", errno);

    struct statx stx;
    if (statx(AT_FDCWD, "/sys/class/net/lo",
              AT_SYMLINK_NOFOLLOW, STATX_TYPE | STATX_MODE | STATX_SIZE,
              &stx) != 0)
        return fail("meta: statx nofollow errno=%d", errno);
    if (!S_ISLNK(stx.stx_mode))
        return fail("meta: statx nofollow mode=%o", stx.stx_mode);
    if (statx(AT_FDCWD, "/sys/kernel/osrelease", 0,
              STATX_TYPE | STATX_MODE | STATX_SIZE, &stx) != 0)
        return fail("meta: statx file errno=%d", errno);
    if (!S_ISREG(stx.stx_mode) || stx.stx_size != 4096)
        return fail("meta: statx file mode/size=%o/%llu", stx.stx_mode,
                    (unsigned long long)stx.stx_size);

    printf("SYSFS-ERRORS-OK\n");
    return 0;
}

int main(void) {
    check_osrelease();
    fflush(stdout);
    check_dirs();
    fflush(stdout);
    check_net();
    fflush(stdout);
    check_blocks();
    fflush(stdout);
    check_char();
    fflush(stdout);
    check_drm();
    fflush(stdout);
    check_errors();
    fflush(stdout);

    if (failures) {
        printf("SYSFS-FAILURES %d\n", failures);
        fflush(stdout);
        return 1;
    }
    printf("SYSFS-OK\n");
    fflush(stdout);
    return 0;
}
