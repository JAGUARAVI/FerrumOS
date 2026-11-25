/* FerrumOS native SDK: C/C++ startup, process exit and atexit machinery.
 *
 * This is the C half of the crt0 contract:
 *
 *   crt0.S  _start            RSP -> [argc][argv..][NULL][envp..][NULL]
 *           __ferrum_start    decodes argc/argv/envp, aligns, calls us
 *   here    __ferrum_crt_enter
 *             1. publish `environ`/`ferrum_sdk_argc`/`ferrum_sdk_argv`
 *             2. push the `.fini_array` runner onto the exit table
 *             3. run `.preinit_array`, then `.init_array`
 *             4. call main(argc, argv, envp)
 *             5. exit(code)
 *
 * exit() runs the handler table in LIFO order (so the `.fini_array` runner
 * registered first runs last, exactly like glibc's `__cxa_finalize` entry),
 * then issues native SYS_EXIT.  Nothing here ever calls into the Linux ABI.
 */

#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <ferrum/abi.h>

typedef void (*ferrum_init_fn)(void);
typedef void (*ferrum_atexit_fn)(void);
typedef void (*ferrum_cxa_fn)(void *);

extern ferrum_init_fn __preinit_array_start[] __attribute__((weak));
extern ferrum_init_fn __preinit_array_end[] __attribute__((weak));
extern ferrum_init_fn __init_array_start[] __attribute__((weak));
extern ferrum_init_fn __init_array_end[] __attribute__((weak));
extern ferrum_init_fn __fini_array_start[] __attribute__((weak));
extern ferrum_init_fn __fini_array_end[] __attribute__((weak));

/* `main` is provided by the program.  It is declared with the full three
 * argument form; C, C++ and Rust all emit the plain symbol `main` with C
 * linkage, and a two- or zero-argument definition simply ignores the extra
 * registers (x86_64 SysV). */
int main(int argc, char **argv, char **envp);

char **environ = NULL;
int ferrum_sdk_argc = 0;
char **ferrum_sdk_argv = NULL;

/* Exit table.  Bounded by design; overflow aborts rather than silently
 * dropping a destructor. */
#define FERRUM_ATEXIT_MAX 64

struct ferrum_exit_ent {
    void (*fn)(void *);
    void *arg;
    void *dso;
    int kind; /* 0 = free slot, 1 = atexit(fn), 2 = __cxa_atexit(fn,arg,dso) */
};

static struct ferrum_exit_ent g_exit_table[FERRUM_ATEXIT_MAX];
static int g_exit_count;

/* Declared here to avoid pulling <stdio.h> into crt.c. */
long ferrum_write(int fd, const void *buf, size_t len);
void ferrum_abort(void);

static void ferrum_run_fini_array(void) {
    if (__fini_array_start == NULL || __fini_array_end == NULL) {
        return;
    }
    size_t n = (size_t)(__fini_array_end - __fini_array_start);
    while (n > 0) {
        n--;
        if (__fini_array_start[n] != NULL) {
            __fini_array_start[n]();
        }
    }
}

/* Push an exit handler.  Used by atexit() and __cxa_atexit(). */
int __ferrum_exit_push(void (*fn)(void *), void *arg, void *dso, int kind) {
    if (g_exit_count >= FERRUM_ATEXIT_MAX) {
        return -1;
    }
    g_exit_table[g_exit_count].fn = fn;
    g_exit_table[g_exit_count].arg = arg;
    g_exit_table[g_exit_count].dso = dso;
    g_exit_table[g_exit_count].kind = kind;
    g_exit_count++;
    return 0;
}

/* Run every registered handler in reverse registration order.  `dso` NULL
 * runs all; otherwise only handlers registered for that handle are run, which
 * is what `__cxa_finalize(handle)` promises. */
void __cxa_finalize(void *dso) {
    while (g_exit_count > 0) {
        int matched = 0;
        int last = -1;
        for (int i = g_exit_count - 1; i >= 0; i--) {
            if (dso == NULL || g_exit_table[i].dso == dso) {
                matched = 1;
                last = i;
                break;
            }
        }
        if (!matched) {
            break;
        }
        {
            struct ferrum_exit_ent e = g_exit_table[last];
            /* Clear the slot and compact the tail one entry. */
            g_exit_count--;
            for (int i = last; i < g_exit_count; i++) {
                g_exit_table[i] = g_exit_table[i + 1];
            }
            if (e.kind == 2) {
                ((ferrum_cxa_fn)(void *)e.fn)(e.arg);
            } else if (e.kind == 1) {
                ((ferrum_atexit_fn)(void *)e.fn)();
            }
        }
    }
}

void exit(int code) {
    __cxa_finalize(NULL);
    for (;;) {
        ferrum_syscall1(FERRUM_SYS_EXIT, (long)(unsigned)code);
    }
}

void _exit(int code) {
    for (;;) {
        ferrum_syscall1(FERRUM_SYS_EXIT, (long)(unsigned)code);
    }
}

int atexit(void (*fn)(void)) {
    return __ferrum_exit_push((void (*)(void *))(void *)fn, NULL, NULL, 1);
}

/* Native C++ runtime registration: `__cxa_atexit(dtor, obj, dso)`. */
int __cxa_atexit(void (*fn)(void *), void *arg, void *dso) {
    return __ferrum_exit_push(fn, arg, dso, 2);
}

void __ferrum_crt_enter(long argc, char **argv, char **envp) {
    environ = envp;
    ferrum_sdk_argc = (int)argc;
    ferrum_sdk_argv = argv;

    /* Register the .fini_array runner before any constructor can register its
     * own destructor, so fini_array runs last (LIFO). */
    (void)__ferrum_exit_push((void (*)(void *))(void *)ferrum_run_fini_array,
                             NULL, NULL, 2);

    if (__preinit_array_start != NULL && __preinit_array_end != NULL) {
        size_t n = (size_t)(__preinit_array_end - __preinit_array_start);
        for (size_t i = 0; i < n; i++) {
            if (__preinit_array_start[i] != NULL) {
                __preinit_array_start[i]();
            }
        }
    }
    if (__init_array_start != NULL && __init_array_end != NULL) {
        size_t n = (size_t)(__init_array_end - __init_array_start);
        for (size_t i = 0; i < n; i++) {
            if (__init_array_start[i] != NULL) {
                __init_array_start[i]();
            }
        }
    }

    exit(main((int)argc, argv, envp));
}

void __ferrum_abort(void) {
    /* Nothing to unwind in M1: report and exit.  Called from assert failure,
     * malloc corruption checks and C++ pure-virtual dispatch. */
    static const char msg[] = "ferrum: abort\n";
    ferrum_write(2, msg, sizeof(msg) - 1);
    for (;;) {
        ferrum_syscall1(FERRUM_SYS_EXIT, 134);
    }
}

void abort(void) __attribute__((alias("__ferrum_abort")));

/* Bounds/type sanity for the ABI structures the SDK hands to the kernel. */
_Static_assert(sizeof(struct ferrum_fsstat) == 16, "fsstat wire size");
_Static_assert(sizeof(struct ferrum_fsmeta) == 80, "fsmeta wire size");
_Static_assert(sizeof(struct ferrum_dirent) == 80, "dirent wire size");
