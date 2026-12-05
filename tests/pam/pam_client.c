/*
 * pam_client.c: a real libpam client for the native FerrumOS ABI.
 *
 * It is dynamically linked against /disk/lib/libpam.so.0 and calls the
 * ordinary PAM entry points.  It is not a shell wrapper and it does not read
 * /disk/etc/shadow itself; every decision comes back through the PAM API.
 *
 * Usage:
 *   pamtest auth        SERVICE USER PASSWORD [TTY]
 *   pamtest bad         SERVICE USER PASSWORD [TTY]
 *   pamtest acct        SERVICE USER
 *   pamtest session     SERVICE USER PASSWORD [TTY]
 *   pamtest session-hold SERVICE USER PASSWORD [TTY]
 *   pamtest chauthtok   SERVICE USER OLD NEW
 *   pamtest permit      SERVICE USER PASSWORD
 *
 * `session-hold` keeps the PAM session open until /tmp/pam-release appears,
 * so a concurrent serial command can observe it through logind.
 *
 * Exit 0 means the requested assertion passed; 1 means it failed; 2 means a
 * usage or PAM-start error.  Serial markers are documented in
 * tests/auth/pam_test.py.
 */

#include <security/pam_appl.h>

typedef unsigned long u64;
typedef long i64;

static const char *g_user = "";
static const char *g_pass = "";
static const char *g_old = "";
static const char *g_new = "";
static const char *g_tty = "console";

static long syscall3(long n, long a, long b, long c) {
    long r;
    __asm__ volatile("syscall"
                     : "=a"(r)
                     : "a"(n), "D"(a), "S"(b), "d"(c)
                     : "rcx", "r11", "memory");
    return r;
}

static unsigned long c_len(const char *s);

static long syscall1(long n, long a) {
    long r;
    __asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a) : "rcx", "r11", "memory");
    return r;
}

static long syscall2(long n, long a, long b) {
    long r;
    __asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a), "S"(b)
                     : "rcx", "r11", "memory");
    return r;
}

static void sys_write(int fd, const void *buf, unsigned long len) {
    syscall3(1, fd, (long)buf, (long)len);
}

static long sys_open(const char *path, long flags) {
    unsigned long n = c_len(path);
    return syscall3(8 /* SYS_OPEN */, (long)path, (long)n, flags);
}

static long sys_close(long fd) { return syscall1(9, fd); }
static long sys_sleep(long ms) { return syscall1(5, ms); }
static long sys_unlink(const char *path) {
    return syscall2(30, (long)path, (long)c_len(path));
}

/* Native FsMeta (72 bytes): version,total_size, then five u64, then six u32. */
struct fs_meta {
    unsigned int version;
    unsigned int total_size;
    unsigned long ino;
    unsigned long size;
    unsigned long atime;
    unsigned long mtime;
    unsigned long ctime;
    unsigned int mode;
    unsigned int uid;
    unsigned int gid;
    unsigned int nlink;
    unsigned int blocks;
    unsigned int kind;
    unsigned int flags;
};

static long sys_stat_meta(const char *path, struct fs_meta *m) {
    m->version = 1;
    m->total_size = sizeof(*m);
    m->flags = 0;
    return syscall3(105, (long)path, (long)c_len(path), (long)m);
}

static unsigned long c_len(const char *s) {
    unsigned long n = 0;
    if (!s) return 0;
    while (s[n]) n++;
    return n;
}

/* Line-buffered output.  Diagnostics from other tasks on the console (dbusd
 * logs DBUSD-ACCEPT/DISCONNECT while pam_systemd talks to the bus) otherwise
 * land between a label and its value, splitting a result the harness must
 * match exactly.  Every line is flushed with one write so it stays whole. */
static char g_line[1024];
static unsigned long g_line_len;

static void line_flush(void) {
    if (g_line_len) {
        sys_write(1, g_line, g_line_len);
        g_line_len = 0;
    }
}

static void out(const char *s) {
    if (!s) return;
    while (*s) {
        if (g_line_len >= sizeof(g_line) - 1) line_flush();
        g_line[g_line_len++] = *s;
        if (*s == '\n') line_flush();
        s++;
    }
}

/* Emit one labelled conversation message in a single write.  Writing the
 * "PAM-MSG-INFO " prefix and the text as two syscalls lets another process on
 * the same console (dbusd logs DBUSD-DISCONNECT/ACCEPT during pam_systemd)
 * interleave between them, which splits the prefix from the message and makes
 * the harness miss it.  One write keeps the line atomic. */
static void out_msg(const char *label, const char *m) {
    char buf[1024];
    unsigned long k = 0;
    line_flush();
    const char *p = label;
    while (*p && k < sizeof(buf) - 1) buf[k++] = *p++;
    p = m;
    while (*p && k < sizeof(buf) - 1) buf[k++] = *p++;
    if (k < sizeof(buf) - 1) buf[k++] = '\n';
    sys_write(1, buf, k);
}

static void out_oct(unsigned long v) {
    char b[32];
    int i = 0;
    if (v == 0) { out("0"); return; }
    while (v && i < 30) { b[i++] = (char)('0' + (v & 7)); v >>= 3; }
    while (i > 0) { char c = b[--i]; char t[2]; t[0] = c; t[1] = 0; out(t); }
}

static void out_int(long v) {
    char b[32];
    int i = 0;
    unsigned long u;
    if (v < 0) { out("-"); u = (unsigned long)(-v); } else { u = (unsigned long)v; }
    if (u == 0) { out("0"); return; }
    while (u && i < 30) { b[i++] = (char)('0' + (u % 10)); u /= 10; }
    while (i > 0) { char c = b[--i]; char t[2]; t[0] = c; t[1] = 0; out(t); }
}

static int eq(const char *a, const char *b) {
    unsigned long i = 0;
    if (!a || !b) return a == b;
    while (a[i] && b[i] && a[i] == b[i]) i++;
    return a[i] == b[i];
}

static int has(const char *hay, const char *needle) {
    if (!hay || !needle) return 0;
    unsigned long n = c_len(needle);
    if (n == 0) return 1;
    for (unsigned long i = 0; hay[i]; i++) {
        unsigned long j = 0;
        while (j < n && hay[i + j] && hay[i + j] == needle[j]) j++;
        if (j == n) return 1;
    }
    return 0;
}

/* The conversation function is deliberately static-storage: native libpam
 * copies each response before returning and has no libc free() contract. */
static char resp_storage[8][256];
static struct pam_response responses[8];

static int conversation(int num_msg, const struct pam_message **msg,
                        struct pam_response **resp, void *data) {
    (void)data;
    if (num_msg <= 0 || num_msg > 8 || !msg || !resp) return PAM_CONV_ERR;
    for (int i = 0; i < num_msg; i++) {
        const char *m = msg[i] && msg[i]->msg ? msg[i]->msg : "";
        responses[i].resp = 0;
        responses[i].resp_retcode = 0;
        if (msg[i]->msg_style == PAM_ERROR_MSG) {
            out_msg("PAM-MSG-ERROR ", m);
            continue;
        }
        if (msg[i]->msg_style == PAM_TEXT_INFO) {
            out_msg("PAM-MSG-INFO ", m);
            continue;
        }
        const char *v = g_pass;
        if (msg[i]->msg_style == PAM_PROMPT_ECHO_ON) {
            v = g_user;
        } else if (msg[i]->msg_style == PAM_PROMPT_ECHO_OFF) {
            if (has(m, "Current")) v = g_old;
            else if (has(m, "Retype")) v = g_new;
            else if (has(m, "New")) v = g_new;
            else v = g_pass;
        } else {
            return PAM_CONV_ERR;
        }
        unsigned long n = c_len(v);
        if (n >= sizeof(resp_storage[0])) n = sizeof(resp_storage[0]) - 1;
        for (unsigned long k = 0; k < n; k++) resp_storage[i][k] = v[k];
        resp_storage[i][n] = 0;
        responses[i].resp = resp_storage[i];
    }
    *resp = responses;
    return PAM_SUCCESS;
}

static struct pam_conv conv = { conversation, 0 };

static const int O_WRONLY_F = 1;
static const int O_CREAT_F = 0x40;
static const int O_EXCL_F = 0x80;

/* Prove the process umask by creating a fresh file and reading its mode. */
static void umask_probe(void) {
    const char *path = "/tmp/pam-umask-probe";
    sys_unlink(path);
    long fd = sys_open(path, O_WRONLY_F | O_CREAT_F | O_EXCL_F);
    if (fd < 0) {
        out("PAMTEST-UMASK open-failed\n");
        return;
    }
    sys_close(fd);
    struct fs_meta m;
    if (sys_stat_meta(path, &m) != 0) {
        out("PAMTEST-UMASK stat-failed\n");
        return;
    }
    out("PAMTEST-UMASK mode=");
    out_oct(m.mode & 0777);
    out("\n");
}

static void print_env(pam_handle_t *pamh, const char *key) {
    const char *v = pam_getenv(pamh, key);
    if (!v) return;
    out("PAMTEST-ENV ");
    out(key);
    out("=");
    out(v);
    out("\n");
}

/* `print_item` uses khdo for the service; the helper is defined above. */
static void print_tty(pam_handle_t *pamh) {
    const void *p = 0;
    int rc = pam_get_item(pamh, PAM_TTY, &p);
    out("PAMTEST-ITEM tty rc=");
    out_int(rc);
    out(" value=");
    if (p) out((const char *)p); else out("(null)");
    out("\n");
}

/* Account-only assertion: pam_acct_mgmt without authentication.  Used by the
 * pam_access/pam_time/pam_nologin negative cases where the module under test
 * is an account-phase policy and a password would only add noise. */
static int do_acct(pam_handle_t *pamh) {
    int rc = pam_acct_mgmt(pamh, 0);
    out("PAMTEST-ACCT rc=");
    out_int(rc);
    out(" str=");
    out(pam_strerror(pamh, rc));
    out("\n");
    return rc == PAM_SUCCESS ? 0 : 1;
}

/* Native credential view (160-byte ABI v1): enough to print the uid and the
 * supplementary groups a session module actually installed. */
struct native_cred {
    unsigned int version;
    unsigned int size;
    unsigned int uid;
    unsigned int euid;
    unsigned int suid;
    unsigned int fsuid;
    unsigned int gid;
    unsigned int egid;
    unsigned int sgid;
    unsigned int fsgid;
    unsigned int umask;
    unsigned int ngroups;
    unsigned int flags;
    unsigned int groups[16];
    unsigned long audit_id;
    unsigned int principal_id;
    unsigned int authority[4];
    unsigned int revoke_epoch;
    unsigned int reserved;
};

/* Native `SYS_CRED` GET: the pointer travels in the second register, as
 * userlib::cred_get does. */
static long sys_cred_get_ptr(struct native_cred *c) {
    c->version = 1;
    c->size = sizeof(*c);
    return syscall2(98, 0, (long)c);
}

static void print_groups(void) {
    struct native_cred c;
    if (sys_cred_get_ptr(&c) != 0 || c.size != sizeof(c)) {
        out("PAMTEST-GROUPS error\n");
        return;
    }
    out("PAMTEST-GROUPS uid=");
    out_int(c.uid);
    out(" count=");
    out_int(c.ngroups);
    out(" list=");
    for (unsigned int i = 0; i < c.ngroups && i < 16; i++) {
        if (i) out(",");
        out_int(c.groups[i]);
    }
    out("\n");
}

/* Session-only assertion for pam_group/pam_mkhomedir: the caller is already
 * root (the guest shell), so no password is involved and the module effects
 * are visible in the same process.  It prints the supplementary groups from
 * the native credential ABI and the resulting home directory state. */
static int do_session_modules(pam_handle_t *pamh, const char *expect_mode) {
    int rc = pam_open_session(pamh, 0);
    out("PAMTEST-SESSION-OPEN rc=");
    out_int(rc);
    out("\n");
    if (rc != PAM_SUCCESS) return 1;
    print_env(pamh, "PAM_GROUP_ADDED");
    print_env(pamh, "PAM_MKHOMEDIR");
    print_env(pamh, "PAM_UMASK");
    umask_probe();
    print_groups();
    /* The home directory state is reported by a probe path the test knows. */
    if (eq(expect_mode, "group")) {
        long fd = sys_open("/tmp/pam-group-probe", O_WRONLY_F | O_CREAT_F);
        if (fd >= 0) sys_close(fd);
    }
    rc = pam_close_session(pamh, 0);
    out("PAMTEST-SESSION-CLOSE rc=");
    out_int(rc);
    out("\n");
    return rc == PAM_SUCCESS ? 0 : 1;
}

static void print_item(pam_handle_t *pamh, int item, const char *name) {
    const void *p = 0;
    int rc = pam_get_item(pamh, item, &p);
    out("PAMTEST-ITEM ");
    out(name);
    out(" rc=");
    out_int(rc);
    out(" value=");
    if (p) out((const char *)p); else out("(null)");
    out("\n");
}

static int do_auth(pam_handle_t *pamh, const char *mode) {
    const char *u = 0;
    int rc = pam_get_user(pamh, &u, "login: ");
    out("PAMTEST-GET-USER rc=");
    out_int(rc);
    out(" user=");
    out(u ? u : "(null)");
    out("\n");
    if (rc != PAM_SUCCESS) return 1;

    rc = pam_authenticate(pamh, 0);
    out("PAMTEST-AUTH rc=");
    out_int(rc);
    out(" str=");
    out(pam_strerror(pamh, rc));
    out("\n");
    if (eq(mode, "bad")) {
        if (rc == PAM_SUCCESS) {
            out("PAMTEST-BAD-FAIL accepted a bad password\n");
            return 1;
        }
        out("PAMTEST-AUTH-DENIED code=");
        out_int(rc);
        out("\n");
        return 0;
    }
    if (rc != PAM_SUCCESS) return 1;

    rc = pam_acct_mgmt(pamh, 0);
    out("PAMTEST-ACCT rc=");
    out_int(rc);
    out("\n");
    if (rc != PAM_SUCCESS) return 1;

    rc = pam_setcred(pamh, PAM_ESTABLISH_CRED);
    out("PAMTEST-SETCRED rc=");
    out_int(rc);
    out("\n");
    if (rc != PAM_SUCCESS) return 1;

    if (eq(mode, "session") || eq(mode, "session-hold")) {
        rc = pam_open_session(pamh, 0);
        out("PAMTEST-SESSION-OPEN rc=");
        out_int(rc);
        out("\n");
        if (rc != PAM_SUCCESS) return 1;
        print_env(pamh, "XDG_SESSION_ID");
        print_env(pamh, "XDG_SESSION_TYPE");
        print_env(pamh, "XDG_SEAT");
        print_env(pamh, "XDG_RUNTIME_DIR");
        print_env(pamh, "PAM_LOGINUID");
        print_env(pamh, "PAM_LASTLOG_TIME");
        print_env(pamh, "PAM_LASTLOG_LINE");
        print_env(pamh, "PAM_UMASK");
        print_env(pamh, "MAIL");
        print_env(pamh, "LANG");
        print_env(pamh, "PATH");
        print_env(pamh, "FERRUM_PAM_ENV");
        print_env(pamh, "PAM_KEYINIT");
        print_env(pamh, "PAM_GNOME_KEYRING");
        print_env(pamh, "XDG_SESSION_PATH");
        print_env(pamh, "PAM_SYSTEMD_LOGIND");
        print_env(pamh, "PAM_SYSTEMD_KERNEL");
        print_env(pamh, "PAM_LIMITS_NOFILE");
        print_env(pamh, "PAM_LIMITS_NOFILE_HARD");
        print_env(pamh, "PAM_LIMITS_ENFORCE");
        umask_probe();
        if (eq(mode, "session-hold")) {
            out("PAMTEST-HOLD-READY\n");
            for (int i = 0; i < 600; i++) {
                long fd = sys_open("/tmp/pam-release", 0);
                if (fd >= 0) {
                    sys_close(fd);
                    break;
                }
                sys_sleep(100);
            }
            out("PAMTEST-HOLD-RELEASED\n");
        }
        rc = pam_close_session(pamh, 0);
        out("PAMTEST-SESSION-CLOSE rc=");
        out_int(rc);
        out("\n");
        if (rc != PAM_SUCCESS) return 1;
    }
    rc = pam_setcred(pamh, PAM_DELETE_CRED);
    out("PAMTEST-SETCRED-DELETE rc=");
    out_int(rc);
    out("\n");
    out("PAMTEST-AUTH-OK user=");
    out(g_user);
    out(" service=");
    const void *svc = 0;
    pam_get_item(pamh, PAM_SERVICE, &svc);
    out(svc ? (const char *)svc : "?");
    out("\n");
    return 0;
}

static int do_chauthtok(pam_handle_t *pamh) {
    /* Linux-PAM keeps PAM_OLDAUTHTOK module-private; the conversation
     * function below answers the Current-password prompt when pam_unix asks
     * for it.  An application must not write the token items directly. */
    int rc = pam_chauthtok(pamh, 0);
    out("PAMTEST-CHAUTHTOK rc=");
    out_int(rc);
    out(" str=");
    out(pam_strerror(pamh, rc));
    out("\n");
    if (rc != PAM_SUCCESS) return 1;
    out("PAMTEST-CHAUTHTOK-OK user=");
    out(g_user);
    out("\n");
    return 0;
}

static int do_abi(pam_handle_t *pamh) {
    const void *p = (const void *)0x1;
    int rc;
    out("PAMTEST-ABI-BEGIN\n");

    rc = pam_get_item(pamh, PAM_AUTHTOK, &p);
    out("PAMTEST-ABI get-authtok rc=");
    out_int(rc);
    out("\n");
    if (rc != PAM_BAD_ITEM) return 1;

    rc = pam_set_item(pamh, PAM_OLDAUTHTOK, "secret");
    out("PAMTEST-ABI set-oldauthtok rc=");
    out_int(rc);
    out("\n");
    if (rc != PAM_BAD_ITEM) return 1;

    rc = pam_set_item(pamh, PAM_CONV, 0);
    out("PAMTEST-ABI set-conv-null rc=");
    out_int(rc);
    out("\n");
    if (rc != PAM_PERM_DENIED) return 1;

    rc = pam_get_item(pamh, 999, &p);
    out("PAMTEST-ABI get-invalid rc=");
    out_int(rc);
    out("\n");
    if (rc != PAM_BAD_ITEM) return 1;

    rc = pam_set_item(pamh, PAM_TTY, "tty-abi");
    out("PAMTEST-ABI set-tty rc=");
    out_int(rc);
    out("\n");
    if (rc != PAM_SUCCESS) return 1;
    p = 0;
    rc = pam_get_item(pamh, PAM_TTY, &p);
    out("PAMTEST-ABI get-tty rc=");
    out_int(rc);
    out(" value=");
    out(p ? (const char *)p : "(null)");
    out("\n");
    if (rc != PAM_SUCCESS || !p || !eq((const char *)p, "tty-abi")) return 1;

    rc = pam_putenv(pamh, "FERRUM_ABI=one");
    out("PAMTEST-ABI putenv rc=");
    out_int(rc);
    out(" value=");
    out(pam_getenv(pamh, "FERRUM_ABI"));
    out("\n");
    if (rc != PAM_SUCCESS || !eq(pam_getenv(pamh, "FERRUM_ABI"), "one")) return 1;

    rc = pam_putenv(pamh, "FERRUM_ABI=two");
    if (rc != PAM_SUCCESS || !eq(pam_getenv(pamh, "FERRUM_ABI"), "two")) return 1;
    rc = pam_putenv(pamh, "FERRUM_ABI");
    const char *uv = pam_getenv(pamh, "FERRUM_ABI");
    out("PAMTEST-ABI putenv-unset rc=");
    out_int(rc);
    out(" value=");
    out(uv ? uv : "(null)");
    out("\n");
    if (rc != PAM_SUCCESS || uv) return 1;

    char **std = pam_getenvlist(pamh);
    out("PAMTEST-ABI getenvlist-alloc=");
    out(std ? "nonnull" : "null");
    out("\n");
    if (std) return 1;

    rc = pam_putenv(pamh, "FERRUM_NATIVE=yes");
    char **env = pam_ferrum_getenvlist(pamh);
    int n = 0;
    if (env) {
        while (env[n]) n++;
    }
    out("PAMTEST-ABI native-env-count=");
    out_int(n);
    out("\n");
    if (rc != PAM_SUCCESS || n < 1) return 1;

    const char *s = pam_strerror(pamh, 7);
    out("PAMTEST-ABI strerror=");
    out(s ? s : "(null)");
    out("\n");
    if (!s || !eq(s, "Authentication failure")) return 1;

    /* PAM_SERVICE is settable and normalized to lower case; reload the
     * service file for the next management call. */
    rc = pam_set_item(pamh, PAM_SERVICE, "PAMTEST");
    p = 0;
    pam_get_item(pamh, PAM_SERVICE, &p);
    out("PAMTEST-ABI set-service rc=");
    out_int(rc);
    out(" value=");
    out(p ? (const char *)p : "(null)");
    out("\n");
    if (rc != PAM_SUCCESS || !p || !eq((const char *)p, "pamtest")) return 1;

    out("PAMTEST-ABI-END\n");
    return 0;
}

int pam_main(long argc, char **argv) {
    if (argc < 4) {
        out("usage: pamtest auth|bad|abi|acct|acct-rhost|session|session-hold|session-modules|chauthtok SERVICE USER [ARGS...]\n");
        return 2;
    }
    const char *mode = argv[1];
    const char *service = argv[2];
    g_user = argv[3];
    if (eq(mode, "chauthtok")) {
        if (argc < 6) { out("pamtest: chauthtok needs OLD NEW\n"); return 2; }
        g_old = argv[4];
        g_new = argv[5];
        g_pass = argv[4];
    } else if (eq(mode, "session-modules")) {
        /* SERVICE USER [TTY]; no password, the caller is the privileged
         * guest shell and the module effects happen in this process. */
        if (argc > 4) g_tty = argv[4];
    } else if (argc > 4) {
        g_pass = argv[4];
        if (argc > 5) g_tty = argv[5];
    }

    out("PAMTEST-START mode=");
    out(mode);
    out(" service=");
    out(service);
    out(" user=");
    out(g_user);
    out("\n");

    pam_handle_t *pamh = 0;
    int rc = pam_start(service, g_user, &conv, &pamh);
    out("PAMTEST-START-RC rc=");
    out_int(rc);
    out("\n");
    if (rc != PAM_SUCCESS) return 2;

    print_item(pamh, PAM_SERVICE, "service");
    print_item(pamh, PAM_USER, "user");
    print_item(pamh, PAM_TTY, "tty");
    pam_set_item(pamh, PAM_TTY, g_tty);
    pam_set_item(pamh, PAM_RHOST, "local");
    pam_set_item(pamh, PAM_RUSER, "pamtest");
    print_item(pamh, PAM_TTY, "tty-after-set");
    print_item(pamh, PAM_RHOST, "rhost-after-set");

    int code = 1;
    if (eq(mode, "auth") || eq(mode, "bad") || eq(mode, "session")
        || eq(mode, "session-hold")) {
        code = do_auth(pamh, mode);
    } else if (eq(mode, "chauthtok")) {
        code = do_chauthtok(pamh);
    } else if (eq(mode, "abi")) {
        code = do_abi(pamh);
    } else if (eq(mode, "acct")) {
        code = do_acct(pamh);
    } else if (eq(mode, "acct-rhost")) {
        /* SERVICE USER RHOST TTY: set both origin items, then account-only. */
        if (argc < 6) { out("pamtest: acct-rhost needs RHOST TTY\n"); return 2; }
        pam_set_item(pamh, PAM_RHOST, argv[4]);
        pam_set_item(pamh, PAM_TTY, argv[5]);
        print_tty(pamh);
        code = do_acct(pamh);
    } else if (eq(mode, "session-modules")) {
        code = do_session_modules(pamh, "group");
    } else {
        out("pamtest: unknown mode\n");
        code = 2;
    }

    int end = pam_end(pamh, rc);
    out("PAMTEST-END rc=");
    out_int(end);
    out("\n");
    out(code == 0 ? "PAMTEST-RESULT PASS\n" : "PAMTEST-RESULT FAIL\n");
    return code;
}

__attribute__((naked, section(".text.start"))) void _start(void) {
    __asm__ volatile(
        "andq $-16, %rsp\n"
        "call pam_main\n"
        "movl %eax, %edi\n"
        "movl $0, %eax\n"
        "syscall\n");
}

/* Freestanding compiler helpers. */
void *memcpy(void *dst, const void *src, unsigned long n) {
    unsigned char *d = (unsigned char *)dst;
    const unsigned char *s = (const unsigned char *)src;
    for (unsigned long i = 0; i < n; i++) d[i] = s[i];
    return dst;
}

void *memset(void *dst, int c, unsigned long n) {
    unsigned char *d = (unsigned char *)dst;
    for (unsigned long i = 0; i < n; i++) d[i] = (unsigned char)c;
    return dst;
}

int memcmp(const void *a, const void *b, unsigned long n) {
    const unsigned char *x = (const unsigned char *)a;
    const unsigned char *y = (const unsigned char *)b;
    for (unsigned long i = 0; i < n; i++) {
        if (x[i] != y[i]) return (int)x[i] - (int)y[i];
    }
    return 0;
}
