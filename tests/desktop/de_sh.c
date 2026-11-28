/*
 * libferrum-sh: a tiny libc compatibility shim for Linux binaries on
 * FerrumOS.  The guest's /bin/sh is the native FerrumOS shell, which a Linux
 * task cannot exec; glibc's popen()/system() hard-code /bin/sh.  This shim
 * implements both with the packaged Linux dash at /disk/bin/dash.
 *
 * It is loaded with LD_PRELOAD for the GNOME session (Xvfb uses popen() to
 * run xkbcomp).  It is not a general shell replacement.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stdarg.h>

#define MAX_PROCS 64

static struct {
    FILE *file;
    pid_t pid;
} procs[MAX_PROCS];

static void remember(FILE *f, pid_t pid) {
    for (int i = 0; i < MAX_PROCS; i++) {
        if (!procs[i].file) {
            procs[i].file = f;
            procs[i].pid = pid;
            return;
        }
    }
}

static FILE *spawn_shell(const char *command, const char *type) {
    if (!command || !type)
        return NULL;
    int fds[2];
    if (pipe(fds) != 0)
        return NULL;
    pid_t pid = fork();
    if (pid < 0) {
        close(fds[0]);
        close(fds[1]);
        return NULL;
    }
    if (pid == 0) {
        if (type[0] == 'r') {
            dup2(fds[1], STDOUT_FILENO);
        } else {
            dup2(fds[0], STDIN_FILENO);
        }
        close(fds[0]);
        close(fds[1]);
        execl("/disk/bin/dash", "dash", "-c", command, (char *)NULL);
        _exit(127);
    }
    FILE *f;
    if (type[0] == 'r') {
        close(fds[1]);
        f = fdopen(fds[0], "r");
    } else {
        close(fds[0]);
        f = fdopen(fds[1], "w");
    }
    if (!f) {
        close(fds[0]);
        close(fds[1]);
        return NULL;
    }
    remember(f, pid);
    return f;
}

FILE *popen(const char *command, const char *type) {
    return spawn_shell(command, type);
}

int pclose(FILE *stream) {
    pid_t pid = -1;
    for (int i = 0; i < MAX_PROCS; i++) {
        if (procs[i].file == stream) {
            pid = procs[i].pid;
            procs[i].file = NULL;
            procs[i].pid = 0;
            break;
        }
    }
    fclose(stream);
    if (pid < 0) {
        errno = ECHILD;
        return -1;
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR)
            return -1;
    }
    return status;
}

/* Xorg's Popen() calls execl("/bin/sh", ...) directly.  Rewrite only that
 * path; everything else keeps the normal libc behaviour. */
static int sh_exec(const char *path, const char *arg0, va_list ap, int use_path) {
    const char *argv[256];
    int n = 0;
    argv[n++] = arg0;
    for (;;) {
        const char *a = va_arg(ap, const char *);
        if (!a || n >= 255)
            break;
        argv[n++] = a;
    }
    argv[n] = NULL;
    if (strcmp(path, "/bin/sh") == 0) {
        if (n >= 3) {
            dprintf(2, "SHIMCMD %s\n", argv[2]);
            if (getenv("FERRUM_SHIM_FORCE_OK")) {
                size_t l2 = strlen(argv[2]) + 16;
                char *ok = malloc(l2);
                if (ok) {
                    snprintf(ok, l2, "%s; exit 0", argv[2]);
                    argv[2] = ok;
                }
            }
            if (getenv("FERRUM_SHIM_TEE")) {
                size_t l = strlen(argv[2]) + 64;
                char *wrapped = malloc(l);
                if (wrapped) {
                    snprintf(wrapped, l, "/disk/bin/tee /tmp/xkb-in | %s", argv[2]);
                    argv[2] = wrapped;
                }
            }
        }
        path = "/disk/bin/dash";
    }
    return use_path ? execvp(path, (char *const *)argv)
                    : execv(path, (char *const *)argv);
}

int execl(const char *path, const char *arg0, ...) {
    va_list ap;
    va_start(ap, arg0);
    int r = sh_exec(path, arg0, ap, 0);
    va_end(ap);
    return r;
}

int execlp(const char *path, const char *arg0, ...) {
    va_list ap;
    va_start(ap, arg0);
    int r = sh_exec(path, arg0, ap, 1);
    va_end(ap);
    return r;
}

int system(const char *command) {
    if (!command)
        return 1;
    pid_t pid = fork();
    if (pid < 0)
        return -1;
    if (pid == 0) {
        execl("/disk/bin/dash", "dash", "-c", command, (char *)NULL);
        _exit(127);
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR)
            return -1;
    }
    return status;
}
