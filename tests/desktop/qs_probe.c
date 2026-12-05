/* qs-probe: exercise the Linux-ABI filesystem calls QuickShell's QDir uses.
 *
 * Prints one line per step with errno, so a failure names the exact syscall
 * instead of "could not create runtime directory".
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

static void step(const char *what, const char *path, int rc)
{
    printf("QS-PROBE %-18s %-48s rc=%d errno=%d (%s)\n",
           what, path, rc, rc < 0 ? errno : 0,
           rc < 0 ? strerror(errno) : "ok");
}

int main(void)
{
    struct stat st;
    const char *dirs[] = {
        "/tmp/qs-probe",
        "/tmp/qs-probe/a",
        "/tmp/qs-probe/a/b",
        "/tmp/qs-probe/a/b/c",
    };
    for (unsigned i = 0; i < sizeof(dirs) / sizeof(dirs[0]); i++) {
        errno = 0;
        int rc = mkdir(dirs[i], 0700);
        step("mkdir", dirs[i], rc);
    }
    for (unsigned i = 0; i < sizeof(dirs) / sizeof(dirs[0]); i++) {
        errno = 0;
        int rc = stat(dirs[i], &st);
        step("stat", dirs[i], rc);
        if (rc == 0)
            printf("QS-PROBE   mode=%04o isdir=%d\n", st.st_mode & 07777,
                   S_ISDIR(st.st_mode));
    }
    errno = 0;
    int fd = open("/tmp/qs-probe/a/b/file", O_CREAT | O_WRONLY, 0600);
    step("open O_CREAT", "/tmp/qs-probe/a/b/file", fd);
    if (fd >= 0)
        close(fd);
    errno = 0;
    int rc = symlink("/tmp/qs-probe/a", "/tmp/qs-probe/link");
    step("symlink", "/tmp/qs-probe/link", rc);
    errno = 0;
    rc = unlink("/tmp/qs-probe/link");
    step("unlink", "/tmp/qs-probe/link", rc);
    printf("QS-PROBE DONE\n");
    return 0;
}
