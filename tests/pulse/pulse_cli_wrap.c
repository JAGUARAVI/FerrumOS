/* Set the FerrumOS PulseAudio cookie/server for a real pulseaudio-utils
 * client, then exec it.  The native shell has no per-command environment
 * syntax, so the gate uses this tiny Linux-ABI wrapper. */
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

int main(int argc, char **argv)
{
    if (argc < 2) {
        fprintf(stderr, "usage: pulse-cli PROGRAM [ARGS...]\n");
        return 2;
    }
    setenv("PULSE_COOKIE", "/disk/etc/pulse-cookie", 1);
    setenv("PULSE_SERVER", "unix:/tmp/pulse/native", 1);
    execv(argv[1], &argv[1]);
    perror("execv");
    return 127;
}
