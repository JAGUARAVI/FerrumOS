/*
 * FerrumOS security regression: K-01 (Linux user_pa) and K-03 (ABI gate).
 *
 * Freestanding static Linux ELF at 0x400000.  It:
 *   1. creates a file with a 17-byte marker;
 *   2. asks Linux pread64 to write that marker to kernel address 0x1000000
 *      (16 MiB, the A26 kernel base; must return -EFAULT = -14, not 17);
 *   3. repeats through the non-canonical alias 0x1_0000_0100_0000;
 *   4. asks Linux write(1, 0x1000000, 17) (must return -EFAULT);
 *   5. verifies an ordinary user buffer still round-trips (17 bytes);
 *   6. executes `int 0x80` with native SYS_SHUTDOWN (32): a Linux task must
 *      get -ENOSYS (-8), not power off the machine.
 *
 * Exit status 0 means every check passed.
 */
typedef unsigned long u64;
typedef long i64;

static inline i64 sys1(i64 n, i64 a) {
    i64 r;
    __asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a) : "rcx", "r11", "memory");
    return r;
}
static inline i64 sys3(i64 n, i64 a, i64 b, i64 c) {
    i64 r;
    __asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c)
                     : "rcx", "r11", "memory");
    return r;
}
static inline i64 sys4(i64 n, i64 a, i64 b, i64 c, i64 d) {
    i64 r;
    register long r10 __asm__("r10") = d;
    __asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10)
                     : "rcx", "r11", "memory");
    return r;
}

static long slen(const char *s) { long n = 0; while (s[n]) n++; return n; }
static void put(const char *s) { sys3(1, 1, (i64)s, slen(s)); }
static void putn(i64 v) {
    char b[32];
    int i = 31;
    b[i] = 0;
    unsigned long u = v < 0 ? (unsigned long)(-v) : (unsigned long)v;
    if (u == 0) b[--i] = '0';
    while (u) { b[--i] = '0' + (u % 10); u /= 10; }
    if (v < 0) b[--i] = '-';
    put(&b[i]);
}

void _start(void) {
    const char *path = "/tmp/k01";
    const char *payload = "PWNED-USER-COPY!!";
    char userbuf[32];
    i64 fd = sys4(2, (i64)path, 0x242, 0644, 0); /* O_RDWR|O_CREAT|O_TRUNC */
    if (fd < 3) {
        put("K01 open="); putn(fd); put("\n");
        sys1(60, 1);
    }
    i64 w = sys3(1, fd, (i64)payload, 17);
    i64 kernel = sys4(17, fd, 0x1000000, 17, 0);          /* pread64 */
    i64 mprot = sys3(10, 0x1000000, 17, 3);               /* mprotect RW */
    i64 after = sys4(17, fd, 0x1000000, 17, 0);           /* still EFAULT */
    i64 alias = sys4(17, fd, 0x1000001000000, 17, 0);    /* 2^48 + 1 MiB */
    i64 leak = sys3(1, 1, 0x1000000, 17);                 /* write to console */
    for (int i = 0; i < 32; i++) userbuf[i] = 0;
    i64 ok = sys4(17, fd, (i64)userbuf, 17, 0);          /* normal user copy */
    int same = 1;
    for (int i = 0; i < 17; i++) if (userbuf[i] != payload[i]) same = 0;
    /* Native SYS_SHUTDOWN through the Linux task: must be ENOSYS. */
    register i64 rax __asm__("rax") = 32;
    register i64 rdi __asm__("rdi") = 0;
    __asm__ volatile("int $0x80" : "+a"(rax) : "D"(rdi) : "memory");
    i64 intr80 = rax;

    put("K01 pread="); putn(kernel);
    put(" alias="); putn(alias);
    put(" mprot="); putn(mprot);
    put(" after="); putn(after);
    put(" leak="); putn(leak);
    put(" ok="); putn(ok);
    put(" same="); putn(same);
    put(" intr80="); putn(intr80);
    put("\n");
    int fail = (w != 17 || kernel != -14 || alias != -14 || leak != -14 ||
                after != -14 || ok != 17 || !same || intr80 != -8);
    put(fail ? "K01 FAIL\n" : "K01 PASS\n");
    sys1(60, fail);
    for (;;) {}
}
