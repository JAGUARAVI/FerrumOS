/*
 * FerrumOS ENOSYS classification probe.
 *
 * Every syscall here is one Linux x86_64 itself answers with ENOSYS, either
 * because the number is `sys_ni_syscall` in the upstream table or because the
 * feature is compiled out in the configuration this kernel mirrors:
 *
 *   uselib/sysfs/_sysctl/create_module/get_kernel_syms/query_module/
 *   nfsservctl/getpmsg/putpmsg/afs_syscall/tuxcall/security/
 *   set_thread_area/get_thread_area/epoll_ctl_old/epoll_wait_old/vserver
 *       - upstream x86_64 has no implementation for these numbers.
 *   swapon/swapoff
 *       - CONFIG_SWAP=n model: no swap subsystem.
 *   init_module/finit_module/delete_module
 *       - CONFIG_MODULES=n model: no module loader.
 *   kexec_load/kexec_file_load
 *       - CONFIG_KEXEC=n model: no kexec image loader.
 *   lookup_dcookie
 *       - CONFIG_OPROFILE=n model: no dcookie registry.
 *   uretprobe
 *       - CONFIG_UPROBES=n model: no user return probes.
 *   fsopen/fsconfig/fsmount
 *       - no filesystem-context/superblock constructor; mounting is
 *         block-volume based (documented in docs/LINUX_ABI.md).
 *   fanotify_init/fanotify_mark
 *       - CONFIG_FANOTIFY=n model: no fanotify group or mark table.
 *   perf_event_open/bpf/userfaultfd/pkey_alloc, landlock_*, memfd_secret, lsm_*
 *       - calls with a live arm that classifies the absent facility
 *         (CONFIG_PERF_EVENTS=n, no BPF, CONFIG_USERFAULTFD=n, no PKU,
 *         CONFIG_SECURITY_LANDLOCK=n, CONFIG_SECRETMEM=n, no LSM).
 *   mseal
 *       - explicit gap: the VMA table has no seal state, so the call is
 *         refused rather than accepted as a no-op.  Linux 6.10+ implements
 *         it, so this is a FerrumOS gap, not a config-out model.
 *   map_shadow_stack
 *       - EOPNOTSUPP, the same answer Linux gives on a CPU without CET user
 *         shadow stacks.
 *   uprobe, open_tree_attr, file_getattr, file_setattr, listns,
 *   rseq_slice_yield, fchroot
 *       - numbers added in Linux 6.11-7.3 with no FerrumOS implementation.
 *         ENOSYS is a real gap, recorded in docs/LINUX_ABI.md §12/§13.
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
#define SYS_sysfs 139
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
#define SYS_lookup_dcookie 212
#define SYS_epoll_ctl_old 214
#define SYS_epoll_wait_old 215
#define SYS_vserver 236
#define SYS_kexec_load 246
#define SYS_fanotify_init 300
#define SYS_fanotify_mark 301
#define SYS_finit_module 313
#define SYS_kexec_file_load 320
#define SYS_uretprobe 335
#define SYS_fsopen 430
#define SYS_fsconfig 431
#define SYS_fsmount 432
#define SYS_perf_event_open 298
#define SYS_bpf 321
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
#define SYS_mseal 462
#define SYS_uprobe 336
#define SYS_open_tree_attr 467
#define SYS_file_getattr 468
#define SYS_file_setattr 469
#define SYS_listns 470
#define SYS_rseq_slice_yield 471
#define SYS_fchroot 472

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
    expect_enosys("sysfs", SYS_sysfs, 1, 0, 0, 0, 0, 0);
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
    expect_enosys("swapon", SYS_swapon, (long)"/nonexistent", 0, 0, 0, 0, 0);
    expect_enosys("swapoff", SYS_swapoff, (long)"/nonexistent", 0, 0, 0, 0, 0);
    expect_enosys("init_module", SYS_init_module, 0, 0, 0, 0, 0, 0);
    expect_enosys("finit_module", SYS_finit_module, -1, 0, 0, 0, 0, 0);
    expect_enosys("delete_module", SYS_delete_module, 0, 0, 0, 0, 0, 0);
    expect_enosys("kexec_load", SYS_kexec_load, 0, 0, 0, 0, 0, 0);
    expect_enosys("kexec_file_load", SYS_kexec_file_load, -1, -1, 0, 0, 0, 0);
    expect_enosys("lookup_dcookie", SYS_lookup_dcookie, 0, 0, 0, 0, 0, 0);
    expect_enosys("uretprobe", SYS_uretprobe, 0, 0, 0, 0, 0, 0);
    expect_enosys("fanotify_init", SYS_fanotify_init, 0, 0, 0, 0, 0, 0);
    expect_enosys("fanotify_mark", SYS_fanotify_mark, -1, 0, 0, 0, 0, 0);

    /* No filesystem-context constructor: the new mount API's context half is
       absent even though open_tree/fspick/mount_setattr are live. */
    expect_enosys("fsopen", SYS_fsopen, (long)"ext4", 0, 0, 0, 0, 0);
    expect_enosys("fsconfig", SYS_fsconfig, -1, 0, 0, 0, 0, 0);
    expect_enosys("fsmount", SYS_fsmount, -1, 0, 0, 0, 0, 0);

    /* Calls with a live arm that classifies an absent facility.  These are
       not `sys_ni_syscall` numbers, so a generic "unknown syscall" test would
       miss them; assert the same answer directly. */
    expect_enosys("perf_event_open", SYS_perf_event_open, 0, 0, 0, 0, 0, 0);
    expect_enosys("bpf", SYS_bpf, 0, 0, 0, 0, 0, 0);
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
    /* No VMA seal state: mseal is called out as an explicit gap rather than
       being wired to a no-op. */
    expect_enosys("mseal", SYS_mseal, 0, 4096, 0, 0, 0, 0);
    /* CET user shadow stacks are absent; Linux returns EOPNOTSUPP when the
       CPU has no USER_SHSTK, which is also this kernel's answer. */
    expect_errno("map_shadow_stack", SYS_map_shadow_stack, EOPNOTSUPP, 0, 4096,
                 0, 0, 0, 0);

    /* Linux 6.11-7.3 additions with no FerrumOS implementation.  These are
       real gaps, not config-out models (uprobe matches CONFIG_UPROBES=n):
       open_tree_attr, file_getattr/file_setattr, listns, rseq_slice_yield and
       fchroot all have kernels in the 6.x/7.x line.  ENOSYS keeps feature
       probes honest. */
    expect_enosys("uprobe", SYS_uprobe, 0, 0, 0, 0, 0, 0);
    expect_enosys("open_tree_attr", SYS_open_tree_attr, 0, 0, 0, 0, 0, 0);
    expect_enosys("file_getattr", SYS_file_getattr, 0, 0, 0, 0, 0, 0);
    expect_enosys("file_setattr", SYS_file_setattr, 0, 0, 0, 0, 0, 0);
    expect_enosys("listns", SYS_listns, 0, 0, 0, 0, 0, 0);
    expect_enosys("rseq_slice_yield", SYS_rseq_slice_yield, 0, 0, 0, 0, 0, 0);
    expect_enosys("fchroot", SYS_fchroot, 0, 0, 0, 0, 0, 0);

    if (failures) {
        printf("ENOSYS-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("ENOSYS-OK\n");
    return 0;
}
