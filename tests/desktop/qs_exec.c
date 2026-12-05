/* qs-exec: invoke execve(2) with a literal vector, without glibc's execv
 * wrapper.  Used to separate a kernel exec bug from a libc/stack artifact.
 *
 * usage: qs-exec PROGRAM ARG
 */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static char *const ENV[] = {
    "PATH=/disk/bin:/bin",
    "HOME=/tmp/home",
    "LD_LIBRARY_PATH=/disk/lib:/disk/lib64:/lib:/lib64",
    NULL,
};

int main(int argc, char **argv)
{
    if (argc < 2) {
        fprintf(stderr, "usage: qs-exec PROGRAM [ARG...]\n");
        return 2;
    }
    /* A bare word is passed as `--<word>`: the kernel monitor tokenizer
     * treats a leading `--` as an option and would not deliver it. */
    char opt[128];
    const char *word = argc >= 3 ? argv[2] : NULL;
    if (word) snprintf(opt, sizeof opt, "--%s", word);
    char *const args[] = { argv[1], word ? opt : NULL, NULL };
    execve(args[0], args, ENV);
    fprintf(stderr, "qs-exec: execve errno=%d (%s)\n", errno, strerror(errno));
    return 127;
}
