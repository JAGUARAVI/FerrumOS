/*
 * FerrumOS kexec + lookup_dcookie + sysfs probe (Linux x86_64 ABI).
 *
 * The probe is run from the kernel shell after the shell has registered a
 * dentry cookie for a path that is then renamed.  It checks that
 * lookup_dcookie resolves the *current* path, then loads the stripped
 * FerrumOS kernel ELF (`/disk/bin/ferrum-kernel`, a scratch-FFS2 injection)
 * through both kexec_load (one ELF-bearing segment) and kexec_file_load,
 * exercises the documented error paths, and finally calls
 * reboot(LINUX_REBOOT_CMD_KEXEC).  A successful run makes the serial log show
 * a second FerrumOS boot and a new shell; the new image was copied from the
 * staged bytes, not simulated.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/reboot.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_sysfs
#define SYS_sysfs 139
#endif
#ifndef SYS_reboot
#define SYS_reboot 169
#endif
#ifndef SYS_lookup_dcookie
#define SYS_lookup_dcookie 212
#endif
#ifndef SYS_kexec_load
#define SYS_kexec_load 246
#endif
#ifndef SYS_kexec_file_load
#define SYS_kexec_file_load 320
#endif

#define LINUX_REBOOT_MAGIC1 0xfee1dead
#define LINUX_REBOOT_MAGIC2 672274793
#define LINUX_REBOOT_CMD_KEXEC 0x45584543
#define KEXEC_FILE_UNLOAD 0x1
#define KEXEC_FILE_NO_INITRAMFS 0x4
#define KERNEL_PHYS_BASE 0x01000000ULL

struct kexec_segment {
    void *buf;
    size_t bufsz;
    void *mem;
    size_t memsz;
};

static int failures;

static void fail(const char *what, long got, int err) {
    printf("KEXEC-PROBE-FAIL %s got=%ld errno=%d\n", what, got, err);
    failures++;
}

static void check_dcookie(long cookie, const char *want) {
    char buf[512];
    int n = (int)syscall(SYS_lookup_dcookie, (unsigned long)cookie, buf,
                         sizeof(buf));
    if (n <= 0 || strcmp(buf, want) != 0) {
        fail("lookup_dcookie current path", n, errno);
        return;
    }
    if ((size_t)n != strlen(want) + 1) {
        fail("lookup_dcookie length", n, 0);
        return;
    }
    errno = 0;
    long bad = syscall(SYS_lookup_dcookie, (unsigned long)cookie + 0x1000000ULL,
                       buf, sizeof(buf));
    if (bad != -1 || errno != EINVAL) {
        fail("lookup_dcookie unknown EINVAL", bad, errno);
        return;
    }
    errno = 0;
    bad = syscall(SYS_lookup_dcookie, (unsigned long)cookie, buf, 1);
    if (bad != -1 || errno != ERANGE) {
        fail("lookup_dcookie short buffer ERANGE", bad, errno);
        return;
    }
    errno = 0;
    bad = syscall(SYS_lookup_dcookie, (unsigned long)cookie, (char *)1, 256);
    if (bad != -1 || errno != EFAULT) {
        fail("lookup_dcookie bad pointer EFAULT", bad, errno);
        return;
    }
    pid_t pid = fork();
    if (pid < 0) {
        fail("fork", pid, errno);
        return;
    }
    if (pid == 0) {
        if (setuid(65534) != 0) _exit(2);
        errno = 0;
        long r = syscall(SYS_lookup_dcookie, (unsigned long)cookie, buf,
                         sizeof(buf));
        _exit(r == -1 && errno == EPERM ? 0 : 1);
    }
    int status = 0;
    if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0) {
        fail("lookup_dcookie non-root EPERM", status, 0);
    }
}

static void check_sysfs(void) {
    long max = syscall(SYS_sysfs, 3, 0, 0);
    if (max < 5) {
        fail("sysfs maxindex", max, errno);
        return;
    }
    for (long i = 0; i < max; i++) {
        char name[64];
        memset(name, 0, sizeof(name));
        long r = syscall(SYS_sysfs, 2, i, name);
        if (r != 0 || name[0] == 0) {
            fail("sysfs fs_name", r, errno);
            return;
        }
        long idx = syscall(SYS_sysfs, 1, name, 0);
        if (idx != i) {
            fail("sysfs fs_index roundtrip", idx, errno);
            return;
        }
    }
    if (syscall(SYS_sysfs, 1, "ferrumfs2", 0) < 0 ||
        syscall(SYS_sysfs, 1, "tmpfs", 0) < 0) {
        fail("sysfs known names", -1, errno);
        return;
    }
    errno = 0;
    if (syscall(SYS_sysfs, 1, "no-such-filesystem", 0) != -1 ||
        errno != EINVAL) {
        fail("sysfs unknown name EINVAL", -1, errno);
        return;
    }
    errno = 0;
    if (syscall(SYS_sysfs, 2, max, (char *)1) != -1 || errno != EINVAL) {
        fail("sysfs bad index EINVAL", -1, errno);
        return;
    }
    errno = 0;
    if (syscall(SYS_sysfs, 99, 0, 0) != -1 || errno != EINVAL) {
        fail("sysfs bad option EINVAL", -1, errno);
    }
}

static void check_kexec(long fd, void *image, size_t image_size) {
    struct kexec_segment seg = {
        .buf = image,
        .bufsz = image_size,
        .mem = (void *)(uintptr_t)KERNEL_PHYS_BASE,
        .memsz = image_size,
    };
    long r = syscall(SYS_kexec_load, KERNEL_PHYS_BASE, 1, &seg, 0);
    if (r != 0) {
        fail("kexec_load valid ELF segment", r, errno);
        return;
    }
    errno = 0;
    r = syscall(SYS_kexec_load, KERNEL_PHYS_BASE, 1, &seg, 1);
    if (r != -1 || errno != EINVAL) {
        fail("kexec_load bad flags EINVAL", r, errno);
        return;
    }
    errno = 0;
    r = syscall(SYS_kexec_load, KERNEL_PHYS_BASE, 0, NULL, 0);
    if (r != -1 || errno != EINVAL) {
        fail("kexec_load no segments EINVAL", r, errno);
        return;
    }
    errno = 0;
    r = syscall(SYS_kexec_load, 0x400000, 1, &seg, 0);
    if (r != -1 || errno != ENOEXEC) {
        fail("kexec_load wrong entry ENOEXEC", r, errno);
        return;
    }

    r = syscall(SYS_kexec_file_load, fd, -1, 0, 0, 0);
    if (r != 0) {
        fail("kexec_file_load valid ELF", r, errno);
        return;
    }
    errno = 0;
    r = syscall(SYS_kexec_file_load, -1, -1, 0, 0, 0);
    if (r != -1 || errno != EBADF) {
        fail("kexec_file_load bad fd EBADF", r, errno);
        return;
    }
    errno = 0;
    r = syscall(SYS_kexec_file_load, fd, -1, 0, 0, 2);
    if (r != -1 || errno != EINVAL) {
        fail("kexec_file_load crash flag EINVAL", r, errno);
        return;
    }
    errno = 0;
    r = syscall(SYS_kexec_file_load, fd, -1, 4, (void *)"cmd", 0);
    if (r != -1 || errno != EINVAL) {
        fail("kexec_file_load cmdline EINVAL", r, errno);
        return;
    }
    errno = 0;
    r = syscall(SYS_kexec_file_load, fd, fd, 0, 0, 0);
    if (r != -1 || errno != EOPNOTSUPP) {
        fail("kexec_file_load initrd EOPNOTSUPP", r, errno);
        return;
    }
    r = syscall(SYS_kexec_file_load, -1, -1, 0, 0, KEXEC_FILE_UNLOAD);
    if (r != 0) {
        fail("kexec_file_load unload", r, errno);
        return;
    }
    r = syscall(SYS_kexec_file_load, fd, -1, 0, 0, KEXEC_FILE_NO_INITRAMFS);
    if (r != 0) {
        fail("kexec_file_load final arm", r, errno);
    }
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc != 3) {
        printf("KEXEC-PROBE-FAIL usage: kexec-probe <cookie> <current-path>\n");
        return 1;
    }
    long cookie = strtol(argv[1], NULL, 10);
    if (cookie <= 0) {
        printf("KEXEC-PROBE-FAIL bad cookie\n");
        return 1;
    }
    check_dcookie(cookie, argv[2]);
    check_sysfs();

    int fd = open("/disk/bin/ferrum-kernel", O_RDONLY);
    if (fd < 0) {
        fail("open kernel ELF", fd, errno);
        printf("KEXEC-PROBE-FAILED failures=%d\n", failures);
        return 1;
    }
    struct stat st;
    if (fstat(fd, &st) != 0 || st.st_size <= 0) {
        fail("fstat kernel ELF", -1, errno);
        printf("KEXEC-PROBE-FAILED failures=%d\n", failures);
        return 1;
    }
    void *image = mmap(NULL, (size_t)st.st_size, PROT_READ, MAP_PRIVATE, fd, 0);
    if (image == MAP_FAILED) {
        fail("mmap kernel ELF", -1, errno);
        printf("KEXEC-PROBE-FAILED failures=%d\n", failures);
        return 1;
    }
    if (st.st_size < 64 || memcmp(image, "\177ELF", 4) != 0) {
        fail("kernel ELF header", st.st_size, 0);
        printf("KEXEC-PROBE-FAILED failures=%d\n", failures);
        return 1;
    }
    check_kexec(fd, image, (size_t)st.st_size);

    if (failures) {
        printf("KEXEC-PROBE-FAILED failures=%d\n", failures);
        return 1;
    }
    printf("KEXEC-PROBE-OK\n");
    printf("KEXEC-PROBE-REBOOTING\n");
    sync();
    syscall(SYS_reboot, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
            LINUX_REBOOT_CMD_KEXEC, 0);
    fail("reboot(KEXEC) returned", -1, errno);
    printf("KEXEC-PROBE-FAILED failures=%d\n", failures);
    return 1;
}
