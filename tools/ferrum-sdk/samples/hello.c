/* hello.c -- the smallest SDK C program: printf, argv, exit.
 *
 * Expected guest output (verified by `make test-sdk-guest`):
 *   FERRUM-SDK-C hello argc=1
 *   FERRUM-SDK-C argv[0]=/disk/bin/sdk-hello-c
 *   FERRUM-SDK-C OK
 */
#include <stdio.h>
#include <string.h>

int main(int argc, char **argv, char **envp) {
    (void)envp;
    printf("FERRUM-SDK-C hello argc=%d\n", argc);
    for (int i = 0; i < argc; i++) {
        printf("FERRUM-SDK-C argv[%d]=%s\n", i, argv[i]);
    }
    /* Prove the string helpers and the native exit path. */
    if (strcmp("ferrum", "ferrum") != 0) {
        return 1;
    }
    puts("FERRUM-SDK-C OK");
    return 0;
}
