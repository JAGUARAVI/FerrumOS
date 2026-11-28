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

static int failures;

static void expect_enosys(const char *name, long nr, long a1, long a2, long a3,
                          long a4, long a5, long a6) {
    errno = 0;
    long r = syscall(nr, a1, a2, a3, a4, a5, a6);
    if (r != -1 || errno != ENOSYS) {
        printf("ENOSYS-FAIL %s got=%ld errno=%d want ENOSYS(%d)\n", name, r,
               errno, ENOSYS);
        failures++;
    }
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

    if (failures) {
        printf("ENOSYS-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("ENOSYS-OK\n");
    return 0;
}
