/*
 * FerrumOS ENOSYS classification probe.
 *
 * Every syscall here is one Linux x86_64 itself answers with ENOSYS, either
 * because the number is `sys_ni_syscall` in the upstream table or because the
 * feature is compiled out in the configuration this kernel mirrors:
 *
 *   uselib/_sysctl/create_module/get_kernel_syms/query_module/
 *   nfsservctl/getpmsg/putpmsg/afs_syscall/tuxcall/security/
 *   set_thread_area/get_thread_area/epoll_ctl_old/epoll_wait_old/vserver
 *       - upstream x86_64 has no implementation for these numbers.
 *   swapon/swapoff are live now; their error paths are covered by the swap
 *   gate.
 *   (init_module/finit_module/delete_module are live; `make test-modules`
 *    loads and unloads a real ET_REL object.  create_module/get_kernel_syms/
 *    query_module remain sys_ni_syscall on Linux and stay ENOSYS here.)
 *   (kexec_load/kexec_file_load and lookup_dcookie are live; covered by
 *    tests/linux/kexec_probe.c.)
 *   fsopen/fsconfig/fsmount
 *       - now live: bounded fs_context handles, CREATE validation and
 *         fsmount of a real block filesystem are covered by
 *         tests/linux/syscall_next_probe.c.
 *   fanotify_init/fanotify_mark
 *       - now live: notification-class groups, inode/mount marks and the
 *         event queue are covered by tests/linux/fanotify_probe.c.
 *   uretprobe/uprobe
 *       - CONFIG_UPROBES=n model: numbers 335/336 are unassigned in the
 *         6.1-era table this kernel reports; with uprobes enabled Linux only
 *         accepts them from a kernel-installed trampoline.
 *   userfaultfd/pkey_alloc, landlock_*, memfd_secret, lsm_*
 *       - calls with a live arm that classifies the absent facility
 *         (CONFIG_USERFAULTFD=n, no PKU,
 *         CONFIG_SECURITY_LANDLOCK=n, CONFIG_SECRETMEM=n, no LSM).
 *   perf_event_open is live now: bounded software counting, groups, inherit
 *       and exact no-PMU errors are covered by tests/linux/perf_probe.c.
 *
 * Live calls that used to be in this probe are covered elsewhere:
 *   sysfs(2)             - tests/linux/kexec_probe.c (real fs-type list)
 *   lookup_dcookie(2)    - tests/linux/kexec_probe.c (bounded registry)
 *   kexec_load/file_load - tests/linux/kexec_probe.c (real handover)
 *   mseal                - syscall_next_probe.c (real per-VMA seal)
 *   map_shadow_stack     - EOPNOTSUPP on a CPU without CET user shadow stacks.
 *   bpf                  - now live: bounded array/hash maps, socket-filter
 *                          programs, verifier, test-run and SO_ATTACH_BPF are
 *                          covered by tests/linux/bpf_probe.c (make test-bpf).
 *   fsopen/fsconfig/fsmount - syscall_next_probe.c (bounded fs_context).
 *
 * The point is that the kernel must not return EINVAL or silently succeed for
 * these; glibc and runtimes distinguish "this kernel never implements it"
 * from "you passed a bad argument".
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

#define SYS_uselib 134
#define SYS__sysctl 156
#define SYS_swapon 167
#define SYS_swapoff 168
#define SYS_create_module 174
#define SYS_init_module 175
#define SYS_delete_module 176
#define SYS_get_kernel_syms 177
#define SYS_query_module 178
#define SYS_nfsservctl 180
#define SYS_getpmsg 181
#define SYS_putpmsg 182
#define SYS_afs_syscall 183
#define SYS_tuxcall 184
#define SYS_security 185
#define SYS_set_thread_area 205
#define SYS_get_thread_area 211
#define SYS_epoll_ctl_old 214
#define SYS_epoll_wait_old 215
#define SYS_vserver 236
/* kexec_load/file_load, sysfs, lookup_dcookie and fanotify are live now;
   their probes are tests/linux/kexec_probe.c and fanotify_probe.c. */
#define SYS_finit_module 313
#define SYS_uretprobe 335
#define SYS_userfaultfd 323
#define SYS_pkey_mprotect 329
#define SYS_pkey_alloc 330
#define SYS_pkey_free 331
#define SYS_landlock_create_ruleset 444
#define SYS_landlock_add_rule 445
#define SYS_landlock_restrict_self 446
#define SYS_memfd_secret 447
#define SYS_map_shadow_stack 453
#define SYS_lsm_get_self_attr 459
#define SYS_lsm_set_self_attr 460
#define SYS_lsm_list_modules 461
#define SYS_uprobe 336

static int failures;

static void expect_errno(const char *name, long nr, int want, long a1,
                         long a2, long a3, long a4, long a5, long a6) {
    errno = 0;
    long r = syscall(nr, a1, a2, a3, a4, a5, a6);
    if (r != -1 || errno != want) {
        printf("ENOSYS-FAIL %s got=%ld errno=%d want %d\n", name, r, errno,
               want);
        failures++;
    }
}

static void expect_enosys(const char *name, long nr, long a1, long a2, long a3,
                          long a4, long a5, long a6) {
    expect_errno(name, nr, ENOSYS, a1, a2, a3, a4, a5, a6);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);

    /* Upstream x86_64 sys_ni_syscall numbers. */
    expect_enosys("uselib", SYS_uselib, 0, 0, 0, 0, 0, 0);
    expect_enosys("_sysctl", SYS__sysctl, 0, 0, 0, 0, 0, 0);
    expect_enosys("create_module", SYS_create_module, 0, 0, 0, 0, 0, 0);
    expect_enosys("get_kernel_syms", SYS_get_kernel_syms, 0, 0, 0, 0, 0, 0);
    expect_enosys("query_module", SYS_query_module, 0, 0, 0, 0, 0, 0);
    expect_enosys("nfsservctl", SYS_nfsservctl, 0, 0, 0, 0, 0, 0);
    expect_enosys("getpmsg", SYS_getpmsg, 0, 0, 0, 0, 0, 0);
    expect_enosys("putpmsg", SYS_putpmsg, 0, 0, 0, 0, 0, 0);
    expect_enosys("afs_syscall", SYS_afs_syscall, 0, 0, 0, 0, 0, 0);
    expect_enosys("tuxcall", SYS_tuxcall, 0, 0, 0, 0, 0, 0);
    expect_enosys("security", SYS_security, 0, 0, 0, 0, 0, 0);
    expect_enosys("set_thread_area", SYS_set_thread_area, 0, 0, 0, 0, 0, 0);
    expect_enosys("get_thread_area", SYS_get_thread_area, 0, 0, 0, 0, 0, 0);
    expect_enosys("epoll_ctl_old", SYS_epoll_ctl_old, -1, 0, 0, 0, 0, 0);
    expect_enosys("epoll_wait_old", SYS_epoll_wait_old, -1, 0, 1, 0, 0, 0);
    expect_enosys("vserver", SYS_vserver, 0, 0, 0, 0, 0, 0);

    /* Compiled-out subsystems, matching the documented Linux config model. */
    expect_errno("swapon", SYS_swapon, ENOENT, (long)"/nonexistent", 0, 0, 0,
                 0, 0);
    expect_errno("swapoff", SYS_swapoff, ENOENT, (long)"/nonexistent", 0, 0, 0,
                 0, 0);
    expect_enosys("uretprobe", SYS_uretprobe, 0, 0, 0, 0, 0, 0);

    /* Calls with a live arm that classifies an absent facility.  These are
       not `sys_ni_syscall` numbers, so a generic "unknown syscall" test would
       miss them; assert the same answer directly. */
    /* perf_event_open and bpf are live now; their own probes own them. */
    expect_enosys("userfaultfd", SYS_userfaultfd, 0, 0, 0, 0, 0, 0);
    expect_enosys("pkey_mprotect", SYS_pkey_mprotect, 0, 0, 0, 0, 0, 0);
    expect_enosys("pkey_alloc", SYS_pkey_alloc, 0, 0, 0, 0, 0, 0);
    expect_enosys("pkey_free", SYS_pkey_free, 0, 0, 0, 0, 0, 0);
    expect_enosys("landlock_create_ruleset",
                  SYS_landlock_create_ruleset, 0, 0, 0, 0, 0, 0);
    expect_enosys("landlock_add_rule", SYS_landlock_add_rule, -1, 0, 0, 0, 0,
                  0);
    expect_enosys("landlock_restrict_self", SYS_landlock_restrict_self, 0, 0, 0,
                  0, 0, 0);
    expect_enosys("memfd_secret", SYS_memfd_secret, 0, 0, 0, 0, 0, 0);
    expect_enosys("lsm_get_self_attr", SYS_lsm_get_self_attr, 0, 0, 0, 0, 0, 0);
    expect_enosys("lsm_set_self_attr", SYS_lsm_set_self_attr, 0, 0, 0, 0, 0, 0);
    expect_enosys("lsm_list_modules", SYS_lsm_list_modules, 0, 0, 0, 0, 0, 0);
    /* CET user shadow stacks are absent; Linux returns EOPNOTSUPP when the
       CPU has no USER_SHSTK, which is also this kernel's answer. */
    expect_errno("map_shadow_stack", SYS_map_shadow_stack, EOPNOTSUPP, 0, 4096,
                 0, 0, 0, 0);

    /* uprobe matches CONFIG_UPROBES=n: no user-probe infrastructure. */
    expect_enosys("uprobe", SYS_uprobe, 0, 0, 0, 0, 0, 0);

    if (failures) {
        printf("ENOSYS-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("ENOSYS-OK\n");
    return 0;
}
