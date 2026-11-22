/* Linux /dev devtmpfs + evdev probe for FerrumOS.
 *
 * Verifies the synthetic /dev character devices (read/write/lseek/fstat/poll
 * and errno paths), then opens every /dev/input/eventN node, checks the
 * EVIOCG* metadata and waits for real injected events:
 *   - a PS/2 key press/release  (EV_KEY + EV_SYN on event0)
 *   - virtio-tablet ABS/BTN     (EV_ABS + EV_KEY + EV_SYN on event2)
 *   - a relative mouse motion   (EV_REL + EV_SYN on event1)
 *
 * The harness watches the EVDEV-WAIT-* lines and injects through QMP/HMP.
 * Success is EVDEV-OK and exit 0.
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/input.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <time.h>
#include <unistd.h>

#ifndef FIONREAD
#define FIONREAD 0x541B
#endif

static int failures;
static int usb_mode;

static void fail(const char *what)
{
    printf("EVDEV-FAIL %s errno=%d (%s)\n", what, errno, strerror(errno));
    fflush(stdout);
    failures++;
}

static void check(int ok, const char *what)
{
    if (!ok) {
        printf("EVDEV-FAIL %s\n", what);
        fflush(stdout);
        failures++;
    }
}

static int expect_errno(int rc, int want, const char *what)
{
    if (rc != -1) {
        printf("EVDEV-FAIL %s: expected -1, got %d\n", what, rc);
        fflush(stdout);
        failures++;
        return 0;
    }
    if (errno != want) {
        printf("EVDEV-FAIL %s: errno=%d (%s), want %d\n",
               what, errno, strerror(errno), want);
        fflush(stdout);
        failures++;
        return 0;
    }
    return 1;
}

static int check_chr(const struct stat *st, int maj, int min, const char *what)
{
    int ok = 1;
    if (!S_ISCHR(st->st_mode)) {
        printf("EVDEV-FAIL %s: not a char device mode=%o\n", what, st->st_mode);
        ok = 0;
    }
    if ((st->st_mode & 07777) != 0666) {
        printf("EVDEV-FAIL %s: mode=%o want 0666\n", what, st->st_mode & 07777);
        ok = 0;
    }
    if ((int)major(st->st_rdev) != maj || (int)minor(st->st_rdev) != min) {
        printf("EVDEV-FAIL %s: rdev=%d:%d want %d:%d\n", what,
               (int)major(st->st_rdev), (int)minor(st->st_rdev), maj, min);
        ok = 0;
    }
    if (!ok)
        failures++;
    return ok;
}

static void test_basic(void)
{
    struct stat st;
    char buf[64];
    struct pollfd pfd;
    int fd, rc;

    /* /dev/null: read EOF, write discard, lseek 0, poll always ready. */
    fd = open("/dev/null", O_RDWR);
    if (fd < 0) { fail("open /dev/null"); return; }
    memset(buf, 0xaa, sizeof(buf));
    rc = read(fd, buf, sizeof(buf));
    check(rc == 0, "read /dev/null returns 0");
    rc = write(fd, "hello", 5);
    check(rc == 5, "write /dev/null returns count");
    check(lseek(fd, 123, SEEK_SET) == 0, "lseek /dev/null returns 0");
    check(fstat(fd, &st) == 0, "fstat /dev/null");
    check_chr(&st, 1, 3, "/dev/null");
    pfd.fd = fd;
    pfd.events = POLLIN | POLLOUT;
    pfd.revents = 0;
    rc = poll(&pfd, 1, 0);
    check(rc == 1 && (pfd.revents & POLLIN) && (pfd.revents & POLLOUT),
          "poll /dev/null POLLIN|POLLOUT");
    close(fd);
    printf("EVDEV-OK NULL\n");
    fflush(stdout);

    /* /dev/zero: zeros on read, writes are discarded. */
    fd = open("/dev/zero", O_RDWR);
    if (fd < 0) { fail("open /dev/zero"); return; }
    memset(buf, 0xaa, sizeof(buf));
    rc = read(fd, buf, 16);
    check(rc == 16, "read /dev/zero returns 16");
    for (int i = 0; i < 16; i++)
        if (buf[i] != 0) { check(0, "read /dev/zero is zeroed"); break; }
    check(write(fd, "x", 1) == 1, "write /dev/zero discards");
    check(fstat(fd, &st) == 0, "fstat /dev/zero");
    check_chr(&st, 1, 5, "/dev/zero");
    close(fd);
    printf("EVDEV-OK ZERO\n");
    fflush(stdout);

    /* /dev/full: zeros on read, ENOSPC on write. */
    fd = open("/dev/full", O_RDWR);
    if (fd < 0) { fail("open /dev/full"); return; }
    memset(buf, 0xaa, sizeof(buf));
    rc = read(fd, buf, 16);
    check(rc == 16, "read /dev/full returns zeros");
    errno = 0;
    rc = write(fd, "x", 1);
    expect_errno(rc, ENOSPC, "write /dev/full");
    check(fstat(fd, &st) == 0, "fstat /dev/full");
    check_chr(&st, 1, 7, "/dev/full");
    close(fd);
    printf("EVDEV-OK FULL\n");
    fflush(stdout);

    /* /dev/random and /dev/urandom: bounded CSPRNG reads. */
    for (int i = 0; i < 2; i++) {
        const char *path = i ? "/dev/urandom" : "/dev/random";
        int maj = i ? 1 : 1, min = i ? 9 : 8;
        fd = open(path, O_RDONLY);
        if (fd < 0) { fail(path); continue; }
        unsigned char r[32];
        memset(r, 0, sizeof(r));
        rc = read(fd, r, sizeof(r));
        check(rc == (int)sizeof(r), "read random 32 bytes");
        int any = 0;
        for (size_t j = 0; j < sizeof(r); j++)
            any |= r[j];
        check(any != 0, "random bytes are not all zero");
        check(fstat(fd, &st) == 0, "fstat random");
        check_chr(&st, maj, min, path);
        close(fd);
        printf("EVDEV-OK %s\n", i ? "URANDOM" : "RANDOM");
        fflush(stdout);
    }

    /* /dev/console exists as a char device; /dev/tty has no controlling tty. */
    fd = open("/dev/console", O_RDWR | O_NONBLOCK);
    if (fd >= 0) {
        check(fstat(fd, &st) == 0, "fstat /dev/console");
        check_chr(&st, 5, 1, "/dev/console");
        close(fd);
        printf("EVDEV-OK CONSOLE\n");
    } else {
        fail("open /dev/console");
    }
    errno = 0;
    fd = open("/dev/tty", O_RDWR);
    expect_errno(fd, ENXIO, "open /dev/tty without controlling tty");
    if (fd >= 0)
        close(fd);
    if (stat("/dev/tty", &st) == 0) {
        check(S_ISCHR(st.st_mode), "stat /dev/tty is char");
        check(major(st.st_rdev) == 5 && minor(st.st_rdev) == 0,
              "stat /dev/tty rdev 5:0");
    } else {
        fail("stat /dev/tty");
    }
    printf("EVDEV-OK TTY-ENXIO\n");
    fflush(stdout);

    /* Path stat / statx-style lookup and /dev/ptmx. */
    if (stat("/dev/null", &st) == 0)
        check_chr(&st, 1, 3, "stat /dev/null");
    else
        fail("stat /dev/null");
    if (fstatat(AT_FDCWD, "/dev/zero", &st, 0) == 0)
        check_chr(&st, 1, 5, "fstatat /dev/zero");
    else
        fail("fstatat /dev/zero");
    if (stat("/dev/ptmx", &st) == 0) {
        check(S_ISCHR(st.st_mode) && major(st.st_rdev) == 5 &&
              minor(st.st_rdev) == 2, "stat /dev/ptmx is 5:2");
    } else {
        fail("stat /dev/ptmx");
    }

    /* /dev is a real directory listing with no on-disk files. */
    DIR *d = opendir("/dev");
    if (!d) {
        fail("opendir /dev");
    } else {
        int seen_null = 0, seen_input = 0, seen_ptmx = 0;
        struct dirent *de;
        while ((de = readdir(d)) != NULL) {
            if (!strcmp(de->d_name, "null")) seen_null = 1;
            if (!strcmp(de->d_name, "input")) seen_input = 1;
            if (!strcmp(de->d_name, "ptmx")) seen_ptmx = 1;
        }
        closedir(d);
        check(seen_null && seen_input && seen_ptmx, "readdir /dev entries");
        if (seen_null && seen_input && seen_ptmx) {
            printf("EVDEV-OK READDIR\n");
            fflush(stdout);
        }
    }

    /* Unknown and non-device operations fail with a clear errno. */
    errno = 0;
    fd = open("/dev/this-node-does-not-exist", O_RDONLY);
    expect_errno(fd, ENOENT, "open unknown /dev node");
    if (fd >= 0)
        close(fd);
    errno = 0;
    fd = open("/dev", O_WRONLY);
    expect_errno(fd, EISDIR, "open /dev O_WRONLY");
    if (fd >= 0)
        close(fd);
    printf("EVDEV-OK BASIC\n");
    fflush(stdout);
}

struct ev {
    int fd;
    char path[384];
    char name[128];
    unsigned long evbits[8];
    unsigned long keybits[12];
    unsigned long relbits[8];
    unsigned long absbits[8];
    int has_key, has_rel, has_abs;
};

static int read_events(int fd, struct input_event *out, int max)
{
    int n = 0;
    while (n < max) {
        ssize_t r = read(fd, &out[n], sizeof(out[n]));
        if (r == (ssize_t)sizeof(out[n])) {
            n++;
            continue;
        }
        if (r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK))
            break;
        if (r == 0)
            break;
        if (r < 0)
            break;
        /* Partial event: Linux never returns one; treat as failure. */
        check(0, "short evdev read");
        break;
    }
    return n;
}

static int wait_events(int fd, struct input_event *out, int max, int ms)
{
    struct pollfd p = { .fd = fd, .events = POLLIN };
    int pr = poll(&p, 1, ms);
    if (pr < 0)
        return -1;
    if (pr == 0)
        return 0;
    return read_events(fd, out, max);
}

static void scan_event_nodes(struct ev *evs, int *count)
{
    DIR *d = opendir("/dev/input");
    if (!d) {
        fail("opendir /dev/input");
        return;
    }
    struct dirent *de;
    while ((de = readdir(d)) != NULL && *count < 8) {
        if (strncmp(de->d_name, "event", 5) != 0)
            continue;
        char path[512];
        snprintf(path, sizeof(path), "/dev/input/%s", de->d_name);
        int fd = open(path, O_RDONLY | O_NONBLOCK);
        if (fd < 0) {
            printf("EVDEV-FAIL open %s errno=%d\n", path, errno);
            failures++;
            continue;
        }
        struct ev *e = &evs[*count];
        memset(e, 0, sizeof(*e));
        e->fd = fd;
        snprintf(e->path, sizeof(e->path), "/dev/input/%s", de->d_name);
        if (ioctl(fd, EVIOCGNAME(sizeof(e->name)), e->name) < 0) {
            fail("EVIOCGNAME");
            e->name[0] = 0;
        }
        e->has_key = ioctl(fd, EVIOCGBIT(EV_KEY, sizeof(e->keybits)), e->keybits) >= 0;
        e->has_rel = ioctl(fd, EVIOCGBIT(EV_REL, sizeof(e->relbits)), e->relbits) >= 0;
        e->has_abs = ioctl(fd, EVIOCGBIT(EV_ABS, sizeof(e->absbits)), e->absbits) >= 0;
        if (ioctl(fd, EVIOCGBIT(0, sizeof(e->evbits)), e->evbits) < 0)
            fail("EVIOCGBIT(0)");
        printf("EVDEV-INPUT %s name=\"%s\" key=%d rel=%d abs=%d\n",
               de->d_name, e->name, e->has_key, e->has_rel, e->has_abs);
        fflush(stdout);
        (*count)++;
    }
    closedir(d);
}

static int bit(const unsigned long *bits, int n)
{
    return (bits[n / (sizeof(unsigned long) * 8)] >>
            (n % (sizeof(unsigned long) * 8))) & 1UL;
}

static void test_evdev(void)
{
    struct ev evs[8];
    int n = 0;
    scan_event_nodes(evs, &n);
    check(n >= 2, "/dev/input has at least keyboard and pointer nodes");
    if (n < 2) {
        for (int i = 0; i < n; i++) close(evs[i].fd);
        return;
    }

    int kbd = -1, mouse = -1, tablet = -1;
    for (int i = 0; i < n; i++) {
        struct ev *e = &evs[i];
        struct input_id id;
        int ver = 0;
        int is_usb = strstr(e->name, "USB") != NULL;
        if (usb_mode && !is_usb)
            continue;
        if (ioctl(e->fd, EVIOCGVERSION, &ver) < 0)
            fail("EVIOCGVERSION");
        check(ver == 0x010001, "EVIOCGVERSION is 1.0.1");
        if (ioctl(e->fd, EVIOCGID, &id) < 0)
            fail("EVIOCGID");
        check(id.bustype != 0, "EVIOCGID bustype non-zero");
        check(bit(e->evbits, EV_SYN) && bit(e->evbits, EV_KEY),
              "EV_SYN and EV_KEY advertised");
        if (e->has_key && bit(e->keybits, KEY_A)) {
            if (usb_mode) {
                if (is_usb) kbd = i;
            } else if (!is_usb || strstr(e->name, "PS/2")) {
                kbd = i;
            }
        }
        if (e->has_rel && bit(e->relbits, REL_X) && bit(e->relbits, REL_Y)) {
            if (usb_mode) {
                if (is_usb) mouse = i;
            } else if (!is_usb) {
                mouse = i;
            }
        }
        if (e->has_abs && bit(e->absbits, ABS_X) && bit(e->absbits, ABS_Y)) {
            if (usb_mode) {
                if (is_usb && strstr(e->name, "Tablet")) tablet = i;
            } else {
                tablet = i;
            }
        }
        printf("EVDEV-META name=\"%s\" bustype=0x%x vendor=0x%x product=0x%x version=0x%x syn=%d key=%d rel=%d abs=%d key_a=%d rel_x=%d abs_x=%d\n",
               e->name, id.bustype, id.vendor, id.product, id.version,
               bit(e->evbits, EV_SYN), bit(e->evbits, EV_KEY),
               bit(e->evbits, EV_REL), bit(e->evbits, EV_ABS),
               bit(e->keybits, KEY_A), bit(e->relbits, REL_X),
               bit(e->absbits, ABS_X));
        fflush(stdout);
    }
    if (usb_mode) {
        check(kbd >= 0, "USB HID keyboard event node with KEY_A");
        check(mouse >= 0, "USB HID pointer event node with REL_X/REL_Y");
        check(tablet >= 0, "USB HID tablet event node with ABS_X/ABS_Y");
        if (kbd >= 0 && mouse >= 0) {
            printf("EVDEV-OK USB-NODES\n");
            fflush(stdout);
        }
        if (tablet >= 0) {
            printf("EVDEV-OK USB-TABLET-NODE\n");
            fflush(stdout);
        }
    } else {
        check(kbd >= 0, "keyboard event node with KEY_A");
        check(mouse >= 0, "relative pointer event node with REL_X/REL_Y");
    }
    if (tablet < 0 && !usb_mode) {
        printf("EVDEV-SKIP no ABS tablet node (run with virtio-tablet-pci)\n");
        fflush(stdout);
    }

    if (tablet >= 0) {
        struct input_absinfo ai;
        memset(&ai, 0, sizeof(ai));
        if (ioctl(evs[tablet].fd, EVIOCGABS(ABS_X), &ai) < 0) {
            fail("EVIOCGABS ABS_X");
        } else {
            check(ai.maximum > ai.minimum, "EVIOCGABS ABS_X range");
            printf("EVDEV-ABSINFO ABS_X value=%d min=%d max=%d\n",
                   ai.value, ai.minimum, ai.maximum);
            fflush(stdout);
        }
        if (ioctl(evs[tablet].fd, EVIOCGABS(ABS_Y), &ai) < 0)
            fail("EVIOCGABS ABS_Y");
    }

    /* Fresh opens start at the current sequence: no stale events. */
    struct input_event ev[32];
    for (int i = 0; i < n; i++) {
        int got = read_events(evs[i].fd, ev, 32);
        check(got == 0 && (errno == EAGAIN || errno == EWOULDBLOCK || got == 0),
              "fresh evdev open has no queued events");
        struct pollfd p = { .fd = evs[i].fd, .events = POLLIN };
        check(poll(&p, 1, 0) == 0, "fresh evdev poll is not readable");
    }
    printf("EVDEV-OK NONBLOCK-EAGAIN\n");
    fflush(stdout);

    if (kbd >= 0) {
        printf("EVDEV-WAIT-KEY\n");
        fflush(stdout);
        int got_a_down = 0, got_a_up = 0, got_syn = 0;
        struct timespec start, now;
        clock_gettime(CLOCK_MONOTONIC, &start);
        while (1) {
            int got = wait_events(evs[kbd].fd, ev, 32, 500);
            if (got < 0)
                break;
            for (int i = 0; i < got; i++) {
                if (ev[i].type == EV_SYN && ev[i].code == SYN_REPORT)
                    got_syn = 1;
                if (ev[i].type == EV_KEY && ev[i].code == KEY_A) {
                    if (ev[i].value == 1) got_a_down = 1;
                    if (ev[i].value == 0) got_a_up = 1;
                }
            }
            clock_gettime(CLOCK_MONOTONIC, &now);
            if (got_a_down && got_a_up && got_syn)
                break;
            if ((now.tv_sec - start.tv_sec) * 1000 +
                (now.tv_nsec - start.tv_nsec) / 1000000 > 15000)
                break;
        }
        check(got_a_down, "EV_KEY KEY_A press on keyboard");
        check(got_a_up, "EV_KEY KEY_A release on keyboard");
        check(got_syn, "EV_SYN after keyboard events");
        if (got_a_down && got_a_up && got_syn) {
            printf("EVDEV-OK KEY\n");
            fflush(stdout);
        }
    }

    if (tablet >= 0) {
        printf("EVDEV-WAIT-TABLET\n");
        fflush(stdout);
        int got_x = 0, got_y = 0, got_btn = 0, got_syn = 0;
        struct timespec start, now;
        clock_gettime(CLOCK_MONOTONIC, &start);
        while (1) {
            int got = wait_events(evs[tablet].fd, ev, 32, 500);
            if (got < 0)
                break;
            for (int i = 0; i < got; i++) {
                if (ev[i].type == EV_SYN && ev[i].code == SYN_REPORT)
                    got_syn = 1;
                if (ev[i].type == EV_ABS && ev[i].code == ABS_X && ev[i].value >= 0)
                    got_x = 1;
                if (ev[i].type == EV_ABS && ev[i].code == ABS_Y && ev[i].value >= 0)
                    got_y = 1;
                if (ev[i].type == EV_KEY && ev[i].code == BTN_LEFT && ev[i].value == 1)
                    got_btn = 1;
            }
            clock_gettime(CLOCK_MONOTONIC, &now);
            if (got_x && got_y && got_btn && got_syn)
                break;
            if ((now.tv_sec - start.tv_sec) * 1000 +
                (now.tv_nsec - start.tv_nsec) / 1000000 > 15000)
                break;
        }
        check(got_x && got_y, "EV_ABS ABS_X/ABS_Y on tablet");
        check(got_btn, "EV_KEY BTN_LEFT on tablet");
        check(got_syn, "EV_SYN after tablet events");
        if (got_x && got_y && got_btn && got_syn) {
            printf("EVDEV-OK ABS\n");
            fflush(stdout);
        }
    }

    if (mouse >= 0) {
        printf("EVDEV-WAIT-REL\n");
        fflush(stdout);
        int got_rel = 0, got_syn = 0;
        struct timespec start, now;
        clock_gettime(CLOCK_MONOTONIC, &start);
        while (1) {
            int got = wait_events(evs[mouse].fd, ev, 32, 500);
            if (got < 0)
                break;
            for (int i = 0; i < got; i++) {
                if (ev[i].type == EV_SYN && ev[i].code == SYN_REPORT)
                    got_syn = 1;
                if (ev[i].type == EV_REL &&
                    (ev[i].code == REL_X || ev[i].code == REL_Y) &&
                    ev[i].value != 0)
                    got_rel = 1;
            }
            clock_gettime(CLOCK_MONOTONIC, &now);
            if (got_rel && got_syn)
                break;
            if ((now.tv_sec - start.tv_sec) * 1000 +
                (now.tv_nsec - start.tv_nsec) / 1000000 > 15000)
                break;
        }
        check(got_rel, "EV_REL motion on relative pointer");
        check(got_syn, "EV_SYN after relative motion");
        if (got_rel && got_syn) {
            printf("EVDEV-OK REL\n");
            fflush(stdout);
        }
    }

    /* FIONREAD is meaningful for evdev: the harness injected events above,
     * then this description may already have consumed them.  Trigger one
     * more key and check the pending byte count before reading it. */
    if (kbd >= 0) {
        int kbd2 = open(evs[kbd].path, O_RDONLY | O_NONBLOCK);
        if (kbd2 >= 0)
            printf("EVDEV-MULTI-OPEN %s\n", evs[kbd].path);
        fflush(stdout);
        printf("EVDEV-WAIT-FIONREAD\n");
        fflush(stdout);
        struct timespec start, now;
        clock_gettime(CLOCK_MONOTONIC, &start);
        int pending = -1;
        while (1) {
            int v = 0;
            if (ioctl(evs[kbd].fd, FIONREAD, &v) == 0 && v >= (int)sizeof(struct input_event)) {
                pending = v;
                break;
            }
            clock_gettime(CLOCK_MONOTONIC, &now);
            if ((now.tv_sec - start.tv_sec) * 1000 +
                (now.tv_nsec - start.tv_nsec) / 1000000 > 8000)
                break;
            usleep(20000);
        }
        check(pending >= (int)sizeof(struct input_event), "FIONREAD evdev pending bytes");
        if (pending > 0) {
            printf("EVDEV-OK FIONREAD %d\n", pending);
            fflush(stdout);
        }
        (void)read_events(evs[kbd].fd, ev, 32);
        if (kbd2 >= 0) {
            /* A second open has its own cursor and must see the same
             * post-open events instead of stealing them from the first. */
            int got2 = read_events(kbd2, ev, 32);
            int saw_b = 0;
            for (int i = 0; i < got2; i++)
                if (ev[i].type == EV_KEY && ev[i].code == KEY_B &&
                    ev[i].value == 1)
                    saw_b = 1;
            check(saw_b, "second evdev open sees independent events");
            if (saw_b) {
                printf("EVDEV-OK MULTI-OPEN\n");
                fflush(stdout);
            }
            close(kbd2);
        }
    }

    /* evdev is a stream device. */
    errno = 0;
    check(lseek(evs[kbd >= 0 ? kbd : 0].fd, 0, SEEK_SET) == -1 && errno == ESPIPE,
          "lseek evdev returns ESPIPE");

    for (int i = 0; i < n; i++)
        close(evs[i].fd);
    printf("EVDEV-OK EVDEV\n");
    fflush(stdout);
}

int main(int argc, char **argv)
{
    if (argc > 1 && !strcmp(argv[1], "--usb")) {
        usb_mode = 1;
        printf("EVDEV-GATE USB\n");
    } else {
        printf("EVDEV-GATE\n");
    }
    fflush(stdout);
    test_basic();
    test_evdev();
    if (failures) {
        printf("EVDEV-RESULT failures=%d\n", failures);
        fflush(stdout);
        return 1;
    }
    printf(usb_mode ? "EVDEV-OK USB\n" : "EVDEV-OK\n");
    fflush(stdout);
    return 0;
}
