/* Linux setuid exec / AT_SECURE / no_new_privs probe for `make test-auth`.
 *
 * Injected as /disk/bin/credexec mode 04755 root:root and launched by the
 * authenticated uid 1000 native shell.  It starts as uid 1000, then:
 *   parent      -> execve(self, child) with no_new_privs clear
 *   parent-nnp  -> PR_SET_NO_NEW_PRIVS then execve(self, child-nnp)
 *   child       -> expect euid 0, uid 1000, AT_SECURE 1
 *   child-nnp   -> expect euid 1000, AT_SECURE 0 (nnp suppresses setuid)
 * The kernel's Linux exec path, not the native setuid path, is under test.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/prctl.h>
#include <sys/types.h>
#include <unistd.h>

#ifndef AT_SECURE
#define AT_SECURE 23
#endif

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    if (strcmp(argv[1], "parent") == 0 || strcmp(argv[1], "parent-nnp") == 0) {
        if (getuid() != 1000 || geteuid() != 1000) {
            printf("CREDEXEC-FAIL parent uid=%d euid=%d\n", getuid(), geteuid());
            return 10;
        }
        if (strcmp(argv[1], "parent-nnp") == 0 &&
            prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) {
            perror("PR_SET_NO_NEW_PRIVS");
            return 11;
        }
        char *args[] = {
            (char *)"/disk/bin/credexec",
            strcmp(argv[1], "parent-nnp") == 0 ? (char *)"child-nnp"
                                               : (char *)"child",
            NULL,
        };
        char *env[] = { (char *)"PATH=/bin:/disk/bin", NULL };
        execve(args[0], args, env);
        perror("execve credexec");
        return 12;
    }

    int secure = getauxval(AT_SECURE) ? 1 : 0;
    if (strcmp(argv[1], "child") == 0) {
        if (getuid() != 1000 || geteuid() != 0 || secure != 1) {
            printf("CREDEXEC-FAIL child uid=%d euid=%d secure=%d\n",
                   getuid(), geteuid(), secure);
            return 20;
        }
        puts("CREDEXEC-SETID-OK");
        puts("CREDEXEC-OK");
        return 0;
    }
    if (strcmp(argv[1], "child-nnp") == 0) {
        if (getuid() != 1000 || geteuid() != 1000 || secure != 0) {
            printf("CREDEXEC-FAIL child-nnp uid=%d euid=%d secure=%d\n",
                   getuid(), geteuid(), secure);
            return 21;
        }
        puts("CREDEXEC-NNP-OK");
        puts("CREDEXEC-OK");
        return 0;
    }
    printf("CREDEXEC-FAIL unknown mode %s\n", argv[1]);
    return 22;
}
