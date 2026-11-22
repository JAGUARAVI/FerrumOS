/* Static Linux child used by the native -> Linux spawn bridge gate.
 *
 * argv[1] is an extra inherited pipe write fd.  The probe verifies envp,
 * stdin redirection from a native pipe, file I/O and an ordinary exit status.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    const char *token = getenv("NL_TOKEN");
    printf("LINUX-CHILD: hello pid=%d\n", (int)getpid());
    printf("LINUX-CHILD: env=%s\n", token ? token : "<missing>");

    char buf[128];
    ssize_t n = read(0, buf, sizeof(buf) - 1);
    if (n > 0) {
        buf[n] = 0;
        char *nl = strchr(buf, '\n');
        if (nl) *nl = 0;
        printf("LINUX-CHILD: stdin=%s\n", buf);
    } else {
        printf("LINUX-CHILD: stdin=<empty>\n");
    }

    if (argc > 1) {
        int fd = atoi(argv[1]);
        const char *msg = "EXTRA-PIPE-OK\n";
        if (write(fd, msg, strlen(msg)) != (ssize_t)strlen(msg)) {
            printf("LINUX-CHILD: extra fd write failed\n");
        }
    }

    FILE *f = fopen("/tmp/native-linux-child.txt", "w");
    if (!f) {
        printf("LINUX-CHILD: file create failed\n");
        return 8;
    }
    fputs("linux-file-ok\n", f);
    fclose(f);
    f = fopen("/tmp/native-linux-child.txt", "r");
    if (!f) {
        printf("LINUX-CHILD: file reopen failed\n");
        return 9;
    }
    char line[64] = {0};
    if (!fgets(line, sizeof(line), f)) {
        fclose(f);
        return 10;
    }
    fclose(f);
    if (strcmp(line, "linux-file-ok\n") != 0) {
        printf("LINUX-CHILD: file content mismatch\n");
        return 11;
    }
    printf("LINUX-CHILD: file ok\n");
    return 7;
}
