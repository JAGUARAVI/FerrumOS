/* glibc NSS user/group database probe for FerrumOS. */
#define _GNU_SOURCE
#include <errno.h>
#include <grp.h>
#include <pwd.h>
#include <stdio.h>
#include <string.h>

static int fail(const char *what) {
    printf("PASSWD-FAIL %s errno=%d\n", what, errno);
    fflush(stdout);
    return 1;
}

int main(void) {
    struct passwd *pw = getpwuid(0);
    if (!pw || strcmp(pw->pw_name, "root") != 0 || pw->pw_uid != 0
        || pw->pw_gid != 0 || strcmp(pw->pw_shell, "/bin/sh") != 0)
        return fail("getpwuid(0)");
    pw = getpwnam("ferrum");
    if (!pw || pw->pw_uid != 1000 || pw->pw_gid != 1000)
        return fail("getpwnam(ferrum)");

    struct group *gr = getgrgid(0);
    if (!gr || strcmp(gr->gr_name, "root") != 0 || gr->gr_gid != 0)
        return fail("getgrgid(0)");
    gr = getgrnam("ferrum");
    if (!gr || gr->gr_gid != 1000)
        return fail("getgrnam(ferrum)");

    printf("PASSWD-OK root/ferrum uid/gid/shell\n");
    fflush(stdout);
    return 0;
}
