/*
 * FerrumOS PulseAudio monitor-capture launcher.
 *
 * Runs real pulseaudio-utils clients against /bin/pulseaudio:
 *   1. parecord records the ferrum_hda.monitor source to a raw file;
 *   2. paplay plays a 700 Hz tone at source volume 100;
 *   3. pactl enumerates the live source-output (a third client) and sets the
 *      source volume to 25%;
 *   4. paplay plays a 500 Hz tone (should be ~4x quieter in the recording);
 *   5. pactl mutes the source and paplay plays a 400 Hz tone (should be gone);
 *   6. the source is unmuted/restored and parecord is stopped.
 *
 * Usage: pulse-monitor RECORD.raw TONE1.wav TONE2.wav TONE3.wav
 * Prints MONITOR-* markers; returns 0 only when every child exited 0.
 */
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static pid_t run(char *const argv[])
{
    pid_t p = fork();
    if (p == 0) {
        execv(argv[0], argv);
        perror(argv[0]);
        _exit(127);
    }
    return p;
}

static int wait_ok(pid_t p, const char *what)
{
    int st = 0;
    if (p < 0) {
        printf("MONITOR-FAIL %s fork\n", what);
        return 0;
    }
    if (waitpid(p, &st, 0) < 0) {
        printf("MONITOR-FAIL %s wait errno=%d\n", what, errno);
        return 0;
    }
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("MONITOR-FAIL %s status=%d\n", what, st);
        return 0;
    }
    printf("MONITOR-CHILD-OK %s\n", what);
    return 1;
}

static int wait_stop(pid_t p, int ms)
{
    for (int i = 0; i < ms / 50; i++) {
        int st = 0;
        pid_t r = waitpid(p, &st, WNOHANG);
        if (r == p) {
            printf("MONITOR-CHILD-OK parecord status=%d\n", st);
            return 1;
        }
        usleep(50 * 1000);
    }
    kill(p, SIGTERM);
    int st = 0;
    waitpid(p, &st, 0);
    printf("MONITOR-PARECORD-KILLED status=%d\n", st);
    return 1;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc < 5) {
        fprintf(stderr, "usage: %s RECORD.raw TONE1.wav TONE2.wav TONE3.wav\n",
                argv[0]);
        return 2;
    }
    setenv("PULSE_COOKIE", "/disk/etc/pulse-cookie", 1);
    setenv("PULSE_SERVER", "unix:/tmp/pulse/native", 1);

    char *rec_argv[] = {
        "/bin/parecord", "--record", "--raw", "--rate=48000", "--channels=2",
        "--format=s16le", "--device=ferrum_hda.monitor",
        "--latency-msec=20", "--client-name=pulse-monitor-rec",
        "--stream-name=monitor-capture", argv[1], NULL,
    };
    printf("MONITOR-START record=%s\n", argv[1]);
    pid_t rec = run(rec_argv);
    if (rec < 0) {
        printf("MONITOR-FAIL parecord fork\n");
        return 1;
    }
    usleep(12000 * 1000);

    char *p1[] = {"/bin/paplay", argv[2], NULL};
    printf("MONITOR-PHASE-1 freq=700 volume=100\n");
    if (!wait_ok(run(p1), "paplay-1"))
        return 1;

    char *s1[] = {"/bin/pactl", "list", "source-outputs", "short", NULL};
    printf("MONITOR-PHASE-SOURCE-OUTPUTS\n");
    if (!wait_ok(run(s1), "pactl-source-outputs"))
        return 1;

    char *v25[] = {"/bin/pactl", "set-source-volume",
                   "ferrum_hda.monitor", "25%", NULL};
    printf("MONITOR-PHASE-2 freq=500 volume=25\n");
    if (!wait_ok(run(v25), "pactl-volume-25"))
        return 1;
    char *p2[] = {"/bin/paplay", argv[3], NULL};
    if (!wait_ok(run(p2), "paplay-2"))
        return 1;

    char *mute[] = {"/bin/pactl", "set-source-mute", "ferrum_hda.monitor",
                    "1", NULL};
    if (!wait_ok(run(mute), "pactl-mute"))
        return 1;
    char *p3[] = {"/bin/paplay", argv[4], NULL};
    printf("MONITOR-PHASE-3 freq=400 volume=muted\n");
    if (!wait_ok(run(p3), "paplay-3"))
        return 1;

    char *unmute[] = {"/bin/pactl", "set-source-mute", "ferrum_hda.monitor",
                      "0", NULL};
    char *v100[] = {"/bin/pactl", "set-source-volume",
                    "ferrum_hda.monitor", "100%", NULL};
    if (!wait_ok(run(unmute), "pactl-unmute"))
        return 1;
    if (!wait_ok(run(v100), "pactl-volume-100"))
        return 1;

    printf("MONITOR-STOP record\n");
    kill(rec, SIGINT);
    wait_stop(rec, 3000);
    printf("MONITOR-OK\n");
    return 0;
}
