/*
 * FerrumOS Linux-ABI security probe: credentials, capabilities, keyrings,
 * absent facilities and seccomp TSYNC.
 *
 * Every check inspects real kernel state: the fsuid changes what the VFS
 * allows, capget reads back the sets capset installed, key serials/permissions
 * are live objects with a per-uid quota, and the "absent facility" calls must
 * report the exact Linux error instead of a fabricated success.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_setfsuid
#define SYS_setfsuid 122
#endif
#ifndef SYS_setfsgid
#define SYS_setfsgid 123
#endif
#ifndef SYS_capget
#define SYS_capget 125
#endif
#ifndef SYS_capset
#define SYS_capset 126
#endif
#ifndef SYS_add_key
#define SYS_add_key 248
#endif
#ifndef SYS_request_key
#define SYS_request_key 249
#endif
#ifndef SYS_keyctl
#define SYS_keyctl 250
#endif
#ifndef SYS_perf_event_open
#define SYS_perf_event_open 298
#endif
#ifndef SYS_bpf
#define SYS_bpf 321
#endif
#ifndef SYS_userfaultfd
#define SYS_userfaultfd 323
#endif
#ifndef SYS_pkey_mprotect
#define SYS_pkey_mprotect 329
#define SYS_pkey_alloc 330
#define SYS_pkey_free 331
#endif
#ifndef SYS_landlock_create_ruleset
#define SYS_landlock_create_ruleset 444
#define SYS_landlock_add_rule 445
#define SYS_landlock_restrict_self 446
#endif
#ifndef SYS_memfd_secret
#define SYS_memfd_secret 447
#endif
#ifndef SYS_map_shadow_stack
#define SYS_map_shadow_stack 453
#endif
#ifndef SYS_lsm_get_self_attr
#define SYS_lsm_get_self_attr 459
#define SYS_lsm_set_self_attr 460
#define SYS_lsm_list_modules 461
#endif
#ifndef SYS_mseal
#define SYS_mseal 462
#endif
#ifndef SYS_seccomp
#define SYS_seccomp 317
#endif
#ifndef PR_CAPBSET_READ
#define PR_CAPBSET_READ 23
#define PR_CAPBSET_DROP 24
#endif
#ifndef PR_CAP_AMBIENT
#define PR_CAP_AMBIENT 47
#define PR_CAP_AMBIENT_IS_SET 1
#define PR_CAP_AMBIENT_RAISE 2
#define PR_CAP_AMBIENT_LOWER 3
#define PR_CAP_AMBIENT_CLEAR_ALL 4
#endif
#ifndef KEYCTL_GET_KEYRING_ID
#define KEYCTL_GET_KEYRING_ID 0
#define KEYCTL_JOIN_SESSION_KEYRING 1
#define KEYCTL_UPDATE 2
#define KEYCTL_REVOKE 3
#define KEYCTL_CHOWN 4
#define KEYCTL_SETPERM 5
#define KEYCTL_DESCRIBE 6
#define KEYCTL_CLEAR 7
#define KEYCTL_LINK 8
#define KEYCTL_UNLINK 9
#define KEYCTL_SEARCH 10
#define KEYCTL_READ 11
#define KEYCTL_INVALIDATE 21
#define KEY_SPEC_THREAD_KEYRING (-1L)
#define KEY_SPEC_PROCESS_KEYRING (-2L)
#define KEY_SPEC_SESSION_KEYRING (-3L)
#endif

#define CAP_CHOWN 0
#define CAP_KILL 5
#define CAP_SETGID 6
#define CAP_SETUID 7
#define CAP_SETPCAP 8
#define CAP_DAC_OVERRIDE 1
#define CAP_DAC_READ_SEARCH 2
#define CAP_SYS_ADMIN 21
#define CAP_LAST_CAP 40
#define CAP_FULL_SET ((1ULL << (CAP_LAST_CAP + 1)) - 1)

#define SECCOMP_SET_MODE_FILTER 1
#define SECCOMP_GET_NOTIF_SIZES 3
#define SECCOMP_FILTER_FLAG_TSYNC 1
#define SECCOMP_FILTER_FLAG_NEW_LISTENER 8
#define SECCOMP_FILTER_FLAG_TSYNC_ESRCH 16
#define SECCOMP_RET_KILL_PROCESS 0x80000000U
#define SECCOMP_RET_ERRNO 0x00050000U
#define SECCOMP_RET_ALLOW 0x7fff0000U

struct cap_hdr {
    uint32_t version;
    int32_t pid;
};
struct cap_data {
    uint32_t effective;
    uint32_t permitted;
    uint32_t inheritable;
};
#define CAP_VERSION_3 0x20080522U
#define CAP_VERSION_2 0x20071026U
#define CAP_VERSION_1 0x19980330U

struct sock_filter {
    uint16_t code;
    uint8_t jt;
    uint8_t jf;
    uint32_t k;
};
struct sock_fprog {
    uint16_t len;
    struct sock_filter *filter;
};
#define BPF_LD 0x00
#define BPF_W 0x00
#define BPF_ABS 0x20
#define BPF_JMP 0x05
#define BPF_JEQ 0x10
#define BPF_K 0x00
#define BPF_RET 0x06
#define BPF_STMT(code, k) \
    { (uint16_t)(code), 0, 0, (uint32_t)(k) }
#define BPF_JUMP(code, k, jt, jf) \
    { (uint16_t)(code), (uint8_t)(jt), (uint8_t)(jf), (uint32_t)(k) }

static int failures;

static void check(int cond, const char *msg) {
    if (!cond) {
        printf("SEC-FAIL %s (errno=%d %s)\n", msg, errno, strerror(errno));
        fflush(stdout);
        failures++;
    }
}

static int cap_get(struct cap_data *d) {
    struct cap_hdr h = { CAP_VERSION_3, 0 };
    memset(d, 0, 2 * sizeof(*d));
    return (int)syscall(SYS_capget, &h, d);
}

static int cap_set(uint64_t eff, uint64_t perm, uint64_t inh) {
    struct cap_hdr h = { CAP_VERSION_3, 0 };
    struct cap_data d[2];
    memset(d, 0, sizeof(d));
    d[0].effective = (uint32_t)eff;
    d[0].permitted = (uint32_t)perm;
    d[0].inheritable = (uint32_t)inh;
    d[1].effective = (uint32_t)(eff >> 32);
    d[1].permitted = (uint32_t)(perm >> 32);
    d[1].inheritable = (uint32_t)(inh >> 32);
    return (int)syscall(SYS_capset, &h, d);
}

static void cap_reset_full(void) {
    check(cap_set(CAP_FULL_SET, CAP_FULL_SET, 0) == 0, "capset restore full sets");
}

/* /proc/<pid>/status exposes the numeric Linux projection (never native
 * Authority handles) and the seccomp/nnp state. */
static void test_proc_status(void) {
    FILE *f = fopen("/proc/self/status", "r");
    check(f != NULL, "open /proc/self/status");
    if (!f) return;
    unsigned long long eff = 0, prm = 0, bnd = 0;
    int seen_inh = 0, seen_amb = 0, seen_nnp = 0, seen_seccomp = 0;
    int seen_nspid = 0;
    char line[256];
    while (fgets(line, sizeof(line), f)) {
        unsigned long long v;
        if (sscanf(line, "CapEff:\t%llx", &v) == 1) eff = v;
        else if (sscanf(line, "CapPrm:\t%llx", &v) == 1) prm = v;
        else if (sscanf(line, "CapBnd:\t%llx", &v) == 1) bnd = v;
        else if (strncmp(line, "CapInh:", 7) == 0) seen_inh = 1;
        else if (strncmp(line, "CapAmb:", 7) == 0) seen_amb = 1;
        else if (strncmp(line, "NoNewPrivs:", 11) == 0) seen_nnp = 1;
        else if (strncmp(line, "Seccomp:", 8) == 0) seen_seccomp = 1;
        else if (strncmp(line, "NSpid:", 6) == 0) seen_nspid = 1;
    }
    fclose(f);
    check(eff == CAP_FULL_SET && prm == CAP_FULL_SET && bnd == CAP_FULL_SET,
          "procfs CapEff/Prm/Bnd match the live full root sets");
    check(seen_inh && seen_amb, "procfs exposes CapInh and CapAmb");
    check(seen_nnp && seen_seccomp, "procfs exposes NoNewPrivs and Seccomp");
    check(seen_nspid, "procfs exposes NSpid");
}

/* ------------------------------------------------------------------ */
/* fsuid/fsgid: the VFS must honour the per-thread fsuid.             */
/* ------------------------------------------------------------------ */

static void test_fsuid(void) {
    const char *path = "/disk/sec-fsuid";
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600);
    check(fd >= 0, "create the 0600 fsuid file");
    if (fd >= 0) {
        check(write(fd, "x", 1) == 1, "write the fsuid file");
        close(fd);
    }
    check(chmod(path, 0600) == 0, "chmod 0600");
    check(getuid() == 0 && geteuid() == 0, "probe starts as root");

    /* Linux CAP_DAC_OVERRIDE applies regardless of fsuid, so the fsuid
     * class test only makes sense after dropping the DAC capabilities from
     * the effective set.  The VFS AuthView now projects the live capset. */
    check(cap_set(CAP_FULL_SET & ~((1ULL << CAP_DAC_OVERRIDE) |
                                   (1ULL << CAP_DAC_READ_SEARCH)),
                  CAP_FULL_SET, 0) == 0,
          "drop DAC capabilities for the fsuid test");

    errno = 0;
    check(syscall(SYS_setfsuid, 1234) == 0, "setfsuid(1234) returns the old fsuid 0");
    errno = 0;
    fd = open(path, O_RDONLY);
    check(fd == -1 && errno == EACCES,
          "fsuid 1234 loses read access to a 0600 root file");
    if (fd >= 0) close(fd);
    /* uid/euid are untouched: fsuid is the file-system identity only. */
    check(getuid() == 0 && geteuid() == 0, "setfsuid leaves uid/euid alone");

    errno = 0;
    check(syscall(SYS_setfsuid, 0) == 1234, "setfsuid(0) returns the old fsuid 1234");
    fd = open(path, O_RDONLY);
    check(fd >= 0, "fsuid 0 restores read access");
    if (fd >= 0) close(fd);

    /* (uid_t)-1 does not name a user: no change, still returns the old id. */
    errno = 0;
    check(syscall(SYS_setfsuid, (unsigned)-1) == 0, "setfsuid(-1) returns the old fsuid");
    fd = open(path, O_RDONLY);
    check(fd >= 0, "setfsuid(-1) changed nothing");
    if (fd >= 0) close(fd);

    /* fsgid selects the group class, but fsuid 0 would bypass DAC, so the
     * caller becomes a non-root fsuid first.  0640 root:root is readable via
     * the group bits only when fsgid is 0. */
    const char *gpath = "/disk/sec-fsgid";
    fd = open(gpath, O_CREAT | O_TRUNC | O_WRONLY, 0600);
    check(fd >= 0, "create the fsgid file");
    if (fd >= 0) close(fd);
    check(chmod(gpath, 0640) == 0, "chmod 0640 for the fsgid file");
    errno = 0;
    check(syscall(SYS_setfsuid, 1111) == 0, "setfsuid(1111) returns the old fsuid");
    errno = 0;
    check(syscall(SYS_setfsgid, 4242) == 0, "setfsgid(4242) returns the old fsgid");
    errno = 0;
    fd = open(gpath, O_RDONLY);
    check(fd == -1 && errno == EACCES,
          "fsgid 4242 does not match the file's group");
    if (fd >= 0) close(fd);
    errno = 0;
    check(syscall(SYS_setfsgid, 0) == 4242, "setfsgid(0) returns the old fsgid 4242");
    fd = open(gpath, O_RDONLY);
    check(fd >= 0, "fsgid 0 gets the group read bit");
    if (fd >= 0) close(fd);
    errno = 0;
    check(syscall(SYS_setfsuid, 0) == 1111, "setfsuid(0) restores the root fsuid");

    /* An unprivileged task cannot select an arbitrary fsuid: the syscall
     * silently refuses (old value returned, no errno) like Linux. */
    pid_t p = fork();
    if (p == 0) {
        if (setuid(1000) != 0) _exit(20);
        long r = syscall(SYS_setfsuid, 1234);
        int still = open(path, O_RDONLY);
        int ok = r == 1000 && still == -1 && errno == EACCES;
        _exit(ok ? 0 : 21);
    }
    int st = 0;
    check(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "unprivileged setfsuid(1234) is silently refused");

    /* Dropping CAP_SETUID from the effective set also blocks the change,
     * even with euid 0: this is a real capability check, not euid == 0. */
    check(cap_set(CAP_FULL_SET & ~(1ULL << CAP_SETUID), CAP_FULL_SET, 0) == 0,
          "drop CAP_SETUID from the effective set");
    errno = 0;
    long r = syscall(SYS_setfsuid, 1234);
    fd = open(path, O_RDONLY);
    check(r == 0 && fd >= 0, "without CAP_SETUID setfsuid(1234) is refused");
    if (fd >= 0) close(fd);
    cap_reset_full();

    unlink(path);
    unlink(gpath);
    puts("SEC-FSUID-OK");
}

/* ------------------------------------------------------------------ */
/* capget/capset, bounding set and ambient set.                       */
/* ------------------------------------------------------------------ */

static void cap_exec_child(void) {
    struct cap_data d[2];
    if (cap_get(d) != 0) {
        puts("SEC-FAIL exec child capget");
        _exit(1);
    }
    uint64_t eff = ((uint64_t)d[1].effective << 32) | d[0].effective;
    uint64_t perm = ((uint64_t)d[1].permitted << 32) | d[0].permitted;
    uint64_t inh = ((uint64_t)d[1].inheritable << 32) | d[0].inheritable;
    /* Root exec recomputes E = P = bounding; CAP_CHOWN was dropped from the
     * bounding set before this fork, so it must stay outside both sets. */
    int ok = eff == perm && (eff & (1ULL << CAP_SETUID)) &&
             (eff & (1ULL << CAP_SYS_ADMIN)) && !(eff & (1ULL << CAP_CHOWN)) &&
             inh == 0;
    printf("SEC-CAP-EXEC-CHILD-%s\n", ok ? "OK" : "FAIL");
    fflush(stdout);
    _exit(ok ? 0 : 1);
}

static void test_caps(void) {
    struct cap_data d[2];
    check(cap_get(d) == 0, "capget v3");
    uint64_t eff = ((uint64_t)d[1].effective << 32) | d[0].effective;
    uint64_t perm = ((uint64_t)d[1].permitted << 32) | d[0].permitted;
    check(eff == CAP_FULL_SET, "root effective set is the full 41 bits");
    check(perm == CAP_FULL_SET, "root permitted set is the full 41 bits");

    /* Bogus version: EINVAL and the header is rewritten with version 3. */
    struct cap_hdr h = { 0xdeadbeefU, 0 };
    errno = 0;
    check(syscall(SYS_capget, &h, d) == -1 && errno == EINVAL,
          "capget bogus version is EINVAL");
    check(h.version == CAP_VERSION_3, "capget rewrites the supported version");
    /* Version 1 and 2 headers are accepted. */
    h.version = CAP_VERSION_1;
    h.pid = 0;
    check(syscall(SYS_capget, &h, d) == 0, "capget v1 accepted");
    h.version = CAP_VERSION_2;
    check(syscall(SYS_capget, &h, d) == 0, "capget v2 accepted");
    /* Missing pid. */
    h.version = CAP_VERSION_3;
    h.pid = (int)getpid() + 100000;
    errno = 0;
    check(syscall(SYS_capget, &h, d) == -1 && errno == ESRCH,
          "capget on a missing pid is ESRCH");

    /* Transition rules: effective outside permitted and inheritable growth
     * without CAP_SETPCAP (root normally has it, so drop it first). */
    errno = 0;
    check(cap_set(1ULL << CAP_CHOWN, 0, 0) == -1 && errno == EPERM,
          "capset effective outside permitted is EPERM");
    check(cap_set(CAP_FULL_SET & ~(1ULL << CAP_SETPCAP), CAP_FULL_SET, 0) == 0,
          "drop CAP_SETPCAP from effective");
    errno = 0;
    check(cap_set(CAP_FULL_SET & ~(1ULL << CAP_SETPCAP), CAP_FULL_SET,
                  1ULL << CAP_CHOWN) == -1 && errno == EPERM,
          "capset inheritable growth without CAP_SETPCAP is EPERM");
    cap_reset_full();

    /* A drop is visible in the next capget, and effective may be restored
     * from permitted. */
    check(cap_set(CAP_FULL_SET & ~(1ULL << CAP_SYS_ADMIN), CAP_FULL_SET, 0) == 0,
          "capset drops CAP_SYS_ADMIN from effective");
    check(cap_get(d) == 0, "capget after the drop");
    eff = ((uint64_t)d[1].effective << 32) | d[0].effective;
    check((eff & (1ULL << CAP_SYS_ADMIN)) == 0, "dropped capability is really gone");
    check(cap_set(CAP_FULL_SET, CAP_FULL_SET, 0) == 0, "restore effective set");

    /* Bounding set: real readback and a real drop, CAP_SETPCAP gated. */
    errno = 0;
    check(prctl(PR_CAPBSET_READ, CAP_CHOWN, 0, 0, 0) == 1, "CAP_CHOWN is in the bounding set");
    errno = 0;
    check(prctl(PR_CAPBSET_READ, 1000, 0, 0, 0) == -1 && errno == EINVAL,
          "CAPBSET_READ above CAP_LAST_CAP is EINVAL");
    check(prctl(PR_CAPBSET_DROP, CAP_CHOWN, 0, 0, 0) == 0, "CAPBSET_DROP CAP_CHOWN");
    check(prctl(PR_CAPBSET_READ, CAP_CHOWN, 0, 0, 0) == 0, "dropped cap left the bounding set");
    errno = 0;
    check(prctl(PR_CAPBSET_DROP, 1000, 0, 0, 0) == -1 && errno == EINVAL,
          "CAPBSET_DROP above CAP_LAST_CAP is EINVAL");

    /* Fork inherits the sets. */
    check(cap_set(CAP_FULL_SET & ~(1ULL << CAP_SYS_ADMIN), CAP_FULL_SET, 0) == 0,
          "drop CAP_SYS_ADMIN before fork");
    pid_t p = fork();
    if (p == 0) {
        struct cap_data c[2];
        if (cap_get(c) != 0) _exit(30);
        uint64_t ce = ((uint64_t)c[1].effective << 32) | c[0].effective;
        _exit((ce & (1ULL << CAP_SYS_ADMIN)) == 0 ? 0 : 31);
    }
    int st = 0;
    check(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "fork inherits the capability sets");
    /* exec as root recomputes effective/permitted from the bounding set. */
    p = fork();
    if (p == 0) {
        execl("/disk/bin/secprobe", "secprobe", "--cap-exec-child", (char *)0);
        _exit(32);
    }
    check(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "root exec restores the full permitted/effective sets");
    check((st == 0), "exec child reported full capabilities");
    puts("SEC-CAP-EXEC-OK");
    cap_reset_full();

    /* Ambient set: raise needs the cap in permitted AND inheritable. */
    errno = 0;
    check(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, CAP_KILL, 0, 0) == -1 &&
              errno == EPERM,
          "ambient raise without the inheritable bit is EPERM");
    check(cap_set(CAP_FULL_SET, CAP_FULL_SET, 1ULL << CAP_KILL) == 0,
          "make CAP_KILL inheritable");
    check(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, CAP_KILL, 0, 0) == 0,
          "ambient raise CAP_KILL");
    check(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, CAP_KILL, 0, 0) == 1,
          "CAP_KILL is ambient");
    errno = 0;
    check(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_LOWER, CAP_KILL, 0, 0) == 0,
          "ambient lower CAP_KILL");
    check(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, CAP_KILL, 0, 0) == 0,
          "CAP_KILL is no longer ambient");
    check(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, CAP_KILL, 0, 0) == 0,
          "ambient raise CAP_KILL again");
    /* Dropping the inheritable bit must clear the ambient bit in capset. */
    check(cap_set(CAP_FULL_SET, CAP_FULL_SET, 0) == 0, "capset clears the inheritable set");
    check(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, CAP_KILL, 0, 0) == 0,
          "capset automatically cleared the ambient bit");
    cap_reset_full();

    /* An unprivileged task cannot drop bounding caps or raise ambient caps. */
    p = fork();
    if (p == 0) {
        if (cap_set(0, CAP_FULL_SET, 0) != 0) _exit(33);
        long a = prctl(PR_CAPBSET_DROP, CAP_CHOWN, 0, 0, 0);
        int ea = errno;
        long b = prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, CAP_CHOWN, 0, 0);
        int eb = errno;
        _exit((a == -1 && ea == EPERM && b == -1 && eb == EPERM) ? 0 : 34);
    }
    check(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "no CAP_SETPCAP means EPERM for bounding/ambient changes");
    /* Restore the bounding set entry we dropped (only a new exec can, so the
     * rest of the probe runs with CAP_CHOWN outside the bounding set). */
    puts("SEC-CAP-OK");
}

/* ------------------------------------------------------------------ */
/* keyrings.                                                          */
/* ------------------------------------------------------------------ */

static long key(const char *type, const char *desc, const char *payload, int ring) {
    errno = 0;
    return syscall(SYS_add_key, type, desc, payload,
                   payload ? strlen(payload) : 0, ring);
}

static int key_desc_contains(long serial, const char *needle) {
    char buf[256];
    memset(buf, 0, sizeof(buf));
    errno = 0;
    long n = syscall(SYS_keyctl, KEYCTL_DESCRIBE, serial, buf, sizeof(buf), 0);
    return n > 0 && strstr(buf, needle) != NULL;
}

static void test_keys(void) {
    long ses = syscall(SYS_keyctl, KEYCTL_JOIN_SESSION_KEYRING, "secprobe", 0, 0, 0);
    check(ses > 0, "join a named session keyring");
    if (ses <= 0) return;
    /* Joining the same name again must reuse the same keyring. */
    check(syscall(SYS_keyctl, KEYCTL_JOIN_SESSION_KEYRING, "secprobe", 0, 0, 0) == ses,
          "joining the same session keyring name reuses it");

    long a = key("user", "alpha", "payload1", (int)ses);
    check(a > 0, "add_key user alpha");
    long a2 = key("user", "alpha", "payload2", (int)ses);
    check(a2 == a, "add_key with the same description updates in place");
    char buf[64];
    memset(buf, 0, sizeof(buf));
    errno = 0;
    long n = syscall(SYS_keyctl, KEYCTL_READ, a, buf, sizeof(buf), 0);
    check(n == 8 && memcmp(buf, "payload2", 8) == 0, "updated payload reads back");
    check(syscall(SYS_keyctl, KEYCTL_READ, a, 0, 0, 0) == 8,
          "keyctl_read with a zero length returns the size");
    check(key_desc_contains(a, "user;0;0;3f010000;alpha"),
          "describe has the Linux type;uid;gid;perm;desc form");
    check(syscall(SYS_keyctl, KEYCTL_SEARCH, ses, "user", "alpha", 0) == a,
          "search finds the key in the session keyring");
    errno = 0;
    check(syscall(SYS_keyctl, KEYCTL_SEARCH, ses, "user", "missing", 0) == -1 &&
              errno == ENOKEY,
          "search for a missing key is ENOKEY");
    errno = 0;
    check(key("nosuchtype", "x", "y", (int)ses) == -1 && errno == ENODEV,
          "unknown key type is ENODEV");
    errno = 0;
    check(key("user", "", "y", (int)ses) == -1 && errno == EINVAL,
          "empty description is EINVAL");
    errno = 0;
    check(syscall(SYS_add_key, "user", "z", "", 0, ses) == -1 && errno == EINVAL,
          "zero-length payload is EINVAL");
    errno = 0;
    check(syscall(SYS_keyctl, 9999, 0, 0, 0, 0) == -1 && errno == EOPNOTSUPP,
          "unknown keyctl command is EOPNOTSUPP");

    /* Keyring read returns little-endian serials. */
    uint8_t list[64];
    memset(list, 0, sizeof(list));
    errno = 0;
    n = syscall(SYS_keyctl, KEYCTL_READ, ses, list, sizeof(list), 0);
    int found = 0;
    for (long i = 0; i + 4 <= n; i += 4) {
        uint32_t s;
        memcpy(&s, list + i, 4);
        if (s == (uint32_t)a) found = 1;
    }
    check(n >= 4 && found, "keyring read lists the linked serial");

    /* Permissions: setperm validates bits and describe reflects the word. */
    errno = 0;
    check(syscall(SYS_keyctl, KEYCTL_SETPERM, a, 0xffffffffU, 0, 0) == -1 &&
              errno == EINVAL,
          "setperm with undefined bits is EINVAL");
    check(syscall(SYS_keyctl, KEYCTL_SETPERM, a, 0x3f3f3f3f, 0, 0) == 0,
          "setperm with all defined bits");
    check(key_desc_contains(a, "3f3f3f3f"), "describe shows the new permission word");
    /* chown to another uid is privileged. */
    pid_t p = fork();
    if (p == 0) {
        if (cap_set(0, CAP_FULL_SET, 0) != 0) _exit(40);
        if (setuid(1000) != 0) _exit(41);
        errno = 0;
        long r = syscall(SYS_keyctl, KEYCTL_CHOWN, a, 1001, -1, 0);
        _exit(r == -1 && errno == EPERM ? 0 : 42);
    }
    int st = 0;
    check(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "unprivileged key chown is EPERM");

    /* Revoke: the serial survives but every use reports EKEYREVOKED. */
    check(syscall(SYS_keyctl, KEYCTL_REVOKE, a, 0, 0, 0) == 0, "revoke alpha");
    errno = 0;
    check(syscall(SYS_keyctl, KEYCTL_READ, a, buf, sizeof(buf), 0) == -1 &&
              errno == EKEYREVOKED,
          "reading a revoked key is EKEYREVOKED");
    errno = 0;
    check(syscall(SYS_keyctl, KEYCTL_SEARCH, ses, "user", "alpha", 0) == -1 &&
              errno == ENOKEY,
          "search skips a revoked key");

    /* Unlink drops the last reference and the key is gone. */
    long b = key("user", "beta", "b", (int)ses);
    check(b > 0, "add_key user beta");
    check(syscall(SYS_keyctl, KEYCTL_UNLINK, b, ses, 0, 0) == 0, "unlink beta");
    errno = 0;
    check(syscall(SYS_keyctl, KEYCTL_UNLINK, b, ses, 0, 0) == -1 && errno == ENOENT,
          "unlinking a missing link is ENOENT");
    errno = 0;
    check(syscall(SYS_keyctl, KEYCTL_READ, b, buf, sizeof(buf), 0) == -1 &&
              errno == ENOKEY,
          "an unlinked key with no references is freed");

    /* Invalidate unlinks the key everywhere and it is no longer findable. */
    long g = key("user", "gamma", "g", (int)ses);
    check(g > 0, "add_key user gamma");
    check(syscall(SYS_keyctl, KEYCTL_INVALIDATE, g, 0, 0, 0) == 0, "invalidate gamma");
    errno = 0;
    check(syscall(SYS_keyctl, KEYCTL_DESCRIBE, g, buf, sizeof(buf), 0) == -1 &&
              errno == ENOKEY,
          "an invalidated key is gone");

    /* Keyring cycles are EDEADLK, non-keyring destinations are ENOTDIR. */
    long r1 = key("keyring", "ring1", NULL, (int)ses);
    long r2 = key("keyring", "ring2", NULL, (int)ses);
    check(r1 > 0 && r2 > 0, "create two keyrings");
    check(syscall(SYS_keyctl, KEYCTL_LINK, r1, r2, 0, 0) == 0, "link ring1 into ring2");
    errno = 0;
    check(syscall(SYS_keyctl, KEYCTL_LINK, r2, r1, 0, 0) == -1 && errno == EDEADLK,
          "a keyring cycle is EDEADLK");
    errno = 0;
    check(syscall(SYS_keyctl, KEYCTL_LINK, r2, r2, 0, 0) == -1 && errno == EDEADLK,
          "linking a keyring into itself is EDEADLK");
    long u = key("user", "u", "u", (int)ses);
    errno = 0;
    check(syscall(SYS_keyctl, KEYCTL_LINK, u, u, 0, 0) == -1 && errno == ENOTDIR,
          "linking into a non-keyring is ENOTDIR");

    /* request_key finds an existing key and reports ENOKEY when absent: no
     * /sbin/request-key upcall helper exists in FerrumOS. */
    check(syscall(SYS_request_key, "user", "alpha", NULL, 0) == -1,
          "request_key does not resurrect a revoked key");
    long q = key("user", "req", "r", (int)ses);
    check(q > 0, "add_key user req");
    check(syscall(SYS_request_key, "user", "req", NULL, 0) == q,
          "request_key finds the existing key");
    errno = 0;
    check(syscall(SYS_request_key, "user", "absent", NULL, 0) == -1 && errno == ENOKEY,
          "request_key with no upcall helper is ENOKEY");

    /* Non-possessed access uses the user/group/other permission bits. */
    long pring = syscall(SYS_keyctl, KEYCTL_GET_KEYRING_ID, KEY_SPEC_PROCESS_KEYRING, 1, 0, 0);
    check(pring > 0, "create the process keyring");
    long inner = key("user", "inner", "i", (int)pring);
    check(inner > 0, "add a key to the process keyring");
    p = fork();
    if (p == 0) {
        /* The child is a different thread group: it does not possess the
         * parent's process keyring.  Default keyring user bits allow read
         * but not write. */
        char rbuf[64];
        int rd = (int)syscall(SYS_keyctl, KEYCTL_READ, pring, rbuf, sizeof(rbuf), 0);
        errno = 0;
        long clr = syscall(SYS_keyctl, KEYCTL_CLEAR, pring, 0, 0, 0);
        _exit(rd >= 0 && clr == -1 && errno == EACCES ? 0 : 43);
    }
    check(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "non-possessed keyring write is EACCES");
    check(syscall(SYS_keyctl, KEYCTL_SETPERM, pring, 0x3f3f3f3f, 0, 0) == 0,
          "grant user write on the process keyring");
    p = fork();
    if (p == 0) {
        errno = 0;
        long clr = syscall(SYS_keyctl, KEYCTL_CLEAR, pring, 0, 0, 0);
        _exit(clr == 0 ? 0 : 44);
    }
    check(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "granted user write lets another process clear the keyring");

    puts("SEC-KEY-OK");
}

/* Per-uid quota and cleanup: a dead process's keys must be reclaimed. */
static void test_key_quota(void) {
    long ses = syscall(SYS_keyctl, KEYCTL_JOIN_SESSION_KEYRING, "quota", 0, 0, 0);
    if (ses <= 0) {
        check(0, "join the quota session keyring");
        return;
    }
    /* The probe already owns a few keys (the process keyring and its inner
     * key); a child in a fresh thread group fills the rest of the uid quota
     * through its own process keyring and exits without unlinking. */
    pid_t p = fork();
    if (p == 0) {
        errno = 0;
        long s2 = syscall(SYS_keyctl, KEYCTL_GET_KEYRING_ID, KEY_SPEC_PROCESS_KEYRING, 1, 0, 0);
        if (s2 <= 0) _exit(50);
        int added = 0;
        for (int i = 0; i < 64; i++) {
            char d[32];
            snprintf(d, sizeof(d), "child%d", i);
            errno = 0;
            long k = key("user", d, "v", (int)s2);
            if (k < 0) _exit(errno == EDQUOT && added >= 20 ? 0 : 51);
            added++;
        }
        _exit(52);
    }
    int st = 0;
    check(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "a child fills the remaining uid key quota (>=20 keys) and sees EDQUOT");
    /* The next key syscall reaps the dead child's process keyring, so the
     * parent gets the quota back. */
    int extra = 0;
    for (;;) {
        char d[32];
        snprintf(d, sizeof(d), "after%d", extra);
        errno = 0;
        long k = key("user", d, "v", (int)ses);
        if (k < 0) {
            check(errno == EDQUOT, "refilled quota ends in EDQUOT");
            break;
        }
        extra++;
        if (extra > 64) break;
    }
    check(extra >= 20, "a dead process's keys are reclaimed for the same uid");
    puts("SEC-KEY-QUOTA-OK");
}

/* ------------------------------------------------------------------ */
/* absent facilities report the Linux error, never a fake success.    */
/* ------------------------------------------------------------------ */

static void test_absent(void) {
    errno = 0;
    check(syscall(SYS_perf_event_open, 0, 0, -1, -1, 0) == -1 &&
              errno == EFAULT,
          "perf_event_open validates the attr pointer (no fake ENOSYS)");
    uint8_t attr[64];
    memset(attr, 0, sizeof(attr));
    errno = 0;
    check(syscall(SYS_bpf, 0 /* BPF_MAP_CREATE */, attr, sizeof(attr), 0, 0) == -1 &&
              errno == EINVAL,
          "bpf rejects an undersized map-create attribute");
    errno = 0;
    int uffd = (int)syscall(SYS_userfaultfd, O_CLOEXEC | O_NONBLOCK, 0, 0, 0);
    check(uffd >= 0, "userfaultfd returns a live descriptor");
    if (uffd >= 0) {
        close(uffd);
    }
    void *pg = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(pg != MAP_FAILED, "anonymous page for the pkey call");
    /* Protection keys are live where the CPU has PKU.  If the CPU has no
     * PKU the calls keep the CONFIG_ARCH_HAS_PKEYS=n answer, ENOSYS. */
    errno = 0;
    long pk = syscall(SYS_pkey_alloc, 0, 0, 0, 0, 0);
    if (pk < 0) {
        check(errno == ENOSYS, "pkey_alloc is live or ENOSYS");
    } else {
        check(syscall(SYS_pkey_mprotect, pg, 4096, PROT_READ,
                      (int)pk, 0) == 0,
              "pkey_mprotect tags a page with an allocated key");
        check(syscall(SYS_pkey_free, (int)pk, 0, 0, 0, 0) == 0,
              "pkey_free releases an allocated key");
        check(syscall(SYS_pkey_mprotect, pg, 4096, PROT_READ, 0, 0) == 0,
              "pkey_mprotect returns the page to key 0");
    }
    long llv = syscall(SYS_landlock_create_ruleset, 0, 0, 1 /* VERSION */, 0, 0);
    check(llv >= 1, "landlock version query answers an ABI version");
    errno = 0;
    check(syscall(SYS_landlock_add_rule, 9999, 0, 0, 0, 0) == -1
              && errno == EBADF,
          "landlock_add_rule rejects an unknown ruleset fd");
    errno = 0;
    check(syscall(SYS_landlock_restrict_self, 9999, 0, 0, 0, 0) == -1
              && errno == EBADF,
          "landlock_restrict_self rejects an unknown ruleset fd");
    long msfd = syscall(SYS_memfd_secret, 0, 0, 0, 0, 0);
    if (msfd >= 0) {
        check(close((int)msfd) == 0, "memfd_secret descriptor closes");
    } else {
        check(errno == ENOSYS, "memfd_secret is live or ENOSYS");
    }
    errno = 0;
    check(syscall(SYS_map_shadow_stack, 0, 4096, 0, 0, 0) == -1 &&
              errno == EOPNOTSUPP,
          "map_shadow_stack is EOPNOTSUPP (no CET)");
    uint32_t lsm_size = 0;
    errno = 0;
    check(syscall(SYS_lsm_get_self_attr, 1, 0, &lsm_size, 0) == -1
              && (errno == ENODATA || errno == EOPNOTSUPP),
          "lsm_get_self_attr reports no provider data");
    errno = 0;
    check(syscall(SYS_lsm_set_self_attr, 1, 0, 0, 0) == -1
              && (errno == EINVAL || errno == EOPNOTSUPP),
          "lsm_set_self_attr rejects an invalid record");
    uint32_t lsm_sz2 = 0;
    check(syscall(SYS_lsm_list_modules, 0, &lsm_sz2, 0, 0) == 0 && lsm_sz2 == 0,
          "lsm_list_modules answers an empty module list");
    errno = 0;
    check(syscall(SYS_mseal, pg, 4096, 0, 0, 0) == 0,
          "mseal seals an anonymous page");
    errno = 0;
    check(mprotect(pg, 4096, PROT_READ) == -1 && errno == EPERM,
          "mprotect on a sealed VMA is EPERM");
    errno = 0;
    check(munmap(pg, 4096) == -1 && errno == EPERM,
          "munmap on a sealed VMA is EPERM");
    /* None of the calls may have produced a descriptor. */
    for (int fd = 3; fd < 10; fd++) {
        errno = 0;
        if (fcntl(fd, F_GETFD) != -1 || errno != EBADF) {
            check(0, "absent-facility calls created no descriptors");
            break;
        }
    }
    puts("SEC-ABSENT-OK");
}

/* ------------------------------------------------------------------ */
/* seccomp: TSYNC installs on every thread of the group.              */
/* ------------------------------------------------------------------ */

static volatile int tsync_stage;
static volatile long tsync_error;
static volatile long tsync_tid;
static pthread_t tsync_thread;

static void *tsync_worker(void *arg) {
    (void)arg;
    tsync_tid = syscall(SYS_gettid);
    /* Wait until the main thread has installed the TSYNC filter. */
    while (tsync_stage < 2) sched_yield();
    errno = 0;
    long r = syscall(SYS_getppid);
    tsync_error = (r == -1 && errno == EPERM) ? 0 : 1;
    tsync_stage = 3;
    /* A second, divergent filter: installed without TSYNC, so the chain
     * becomes private to this thread. */
    static const struct sock_filter allow[] = {
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog = { 1, (struct sock_filter *)allow };
    errno = 0;
    long inst = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog);
    tsync_stage = (inst == 0) ? 4 : 5;
    while (tsync_stage != 6) sched_yield();
    return NULL;
}

static void test_seccomp(void) {
    uint16_t sizes[3] = { 0, 0, 0 };
    check(syscall(SYS_seccomp, SECCOMP_GET_NOTIF_SIZES, 0, sizes, 0, 0) == 0,
          "GET_NOTIF_SIZES succeeds");
    check(sizes[0] == 80 && sizes[1] == 24 && sizes[2] == 64,
          "GET_NOTIF_SIZES reports the real structure sizes");
    errno = 0;
    check(syscall(SYS_seccomp, SECCOMP_GET_NOTIF_SIZES, 1, sizes, 0, 0) == -1 &&
              errno == EINVAL,
          "GET_NOTIF_SIZES with flags is EINVAL");

    static const struct sock_filter allow[] = {
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog = { 1, (struct sock_filter *)allow };
    errno = 0;
    check(syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_NEW_LISTENER,
                  &prog, 0, 0) == -1 && errno == EOPNOTSUPP,
          "NEW_LISTENER is EOPNOTSUPP (no listener fd)");
    errno = 0;
    check(syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC_ESRCH,
                  &prog, 0, 0) == -1 && errno == EINVAL,
          "TSYNC_ESRCH without TSYNC is EINVAL");
    errno = 0;
    check(syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0x40, &prog, 0, 0) == -1 &&
              errno == EINVAL,
          "unknown filter flags are EINVAL");

    /* A root task with CAP_SYS_ADMIN may install a filter without
     * PR_SET_NO_NEW_PRIVS, exactly like Linux. */
    pid_t p = fork();
    if (p == 0) {
        errno = 0;
        long r = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog);
        _exit(r == 0 ? 0 : 60);
    }
    int st = 0;
    check(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "CAP_SYS_ADMIN installs a filter without no_new_privs");
    /* Without CAP_SYS_ADMIN and without NNP the install is EACCES. */
    p = fork();
    if (p == 0) {
        if (cap_set(0, CAP_FULL_SET, 0) != 0) _exit(61);
        errno = 0;
        long r = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog);
        int e = errno;
        _exit(r == -1 && e == EACCES ? 0 : 62);
    }
    check(p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "a filter install without CAP_SYS_ADMIN or NNP is EACCES");

    /* TSYNC: a filter installed by one thread applies to its sibling. */
    static const struct sock_filter deny_ppid[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, 0),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getppid, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog deny = { 4, (struct sock_filter *)deny_ppid };
    if (pthread_create(&tsync_thread, NULL, tsync_worker, NULL) != 0) {
        check(0, "pthread_create for TSYNC");
        return;
    }
    tsync_stage = 1;
    check(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0, "set no_new_privs");
    check(syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC,
                  &deny, 0, 0) == 0,
          "TSYNC filter install succeeds");
    tsync_stage = 2;
    while (tsync_stage < 3) sched_yield();
    check(tsync_error == 0, "the sibling thread is subject to the TSYNC filter");
    while (tsync_stage != 4 && tsync_stage != 5) sched_yield();
    check(tsync_stage == 4, "the sibling installs a divergent private filter");
    /* The sibling now has a different chain: a TSYNC install must fail with
     * the diverging TID as the return value (not an errno). */
    errno = 0;
    long tr = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC,
                      &prog, 0, 0);
    check(tr == tsync_tid,
          "a diverged thread makes TSYNC return that thread's TID");
    tsync_stage = 6;
    pthread_join(tsync_thread, NULL);
    puts("SEC-SECCOMP-OK");
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "--cap-exec-child") == 0) {
        cap_exec_child();
        return 1;
    }
    setvbuf(stdout, NULL, _IONBF, 0);
    test_proc_status();
    test_fsuid();
    test_caps();
    test_keys();
    test_key_quota();
    test_absent();
    test_seccomp();
    if (failures == 0) {
        puts("SEC-PROBE-OK");
        return 0;
    }
    printf("SEC-PROBE-FAILED %d\n", failures);
    return 1;
}
