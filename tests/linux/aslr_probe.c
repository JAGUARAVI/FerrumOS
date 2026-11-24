/*
 * FerrumOS Linux-ABI ASLR M1 probe.
 *
 * Compile in four shapes:
 *   -DPROBE_STATIC   static non-PIE glibc       (stack / mmap / fixed ET_EXEC)
 *   -DPROBE_STATIC_PIE static PIE glibc         (adds randomized main base)
 *   -DPROBE_DYNAMIC  dynamic non-PIE glibc      (adds randomized ld.so base)
 *   -DPROBE_DYNAMIC -DPROBE_PIE  dynamic PIE    (adds randomized main-image base)
 *
 * A normal run prints one `ASLR-RUN` line with the stack, first high-arena
 * mmap, code address, PIE load base and AT_BASE.  It then forks three fixed
 * children; each child calls personality(ADDR_NO_RANDOMIZE) and execs this
 * same binary with `--fixed`.  The fixed lines must be identical: this proves
 * both that the flag was set and that it survived execve's image rebuild.
 * Any layout violation, differing fixed line, or failed child exits nonzero.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <elf.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/personality.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef ADDR_NO_RANDOMIZE
#define ADDR_NO_RANDOMIZE 0x00040000U
#endif

/* kernel/src/linux.rs (M1 bounded ranges). */
#define F_LOW_START   0x0000000000400000ULL
#define F_LOW_END     0x0000000001000000ULL
#define F_PIE_MAX     0x0000000000C00000ULL /* [4 MiB, 12 MiB) */
#define F_LD_BASE     0x0000000000E00000ULL
#define F_LD_SPAN     0x0000000000100000ULL /* 1 MiB downward */
#define F_STACK_TOP   0x00007FFFFFFFF000ULL
#define F_STACK_SPAN  0x0000000040000000ULL /* 1 GiB */
#define F_HIGH_START  0x0000400000000000ULL
#define F_HIGH_END    0x00007F0000000000ULL

struct sample {
    unsigned long stack;
    unsigned long mmap;
    unsigned long code;
    unsigned long pie;
    unsigned long ld;
};

__attribute__((noinline)) static unsigned long stack_sample(void) {
    volatile unsigned char buf[64];
    buf[0] = (unsigned char)getpid();
    buf[63] = (unsigned char)~buf[0];
    return (unsigned long)&buf[0];
}

static int collect(struct sample *s, int fixed) {
    memset(s, 0, sizeof(*s));
    s->stack = stack_sample();
    void *m = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) {
        printf("ASLR-FAIL mmap errno=%d\n", errno);
        return -1;
    }
    s->mmap = (unsigned long)m;
    s->code = (unsigned long)&collect;
    s->ld = (unsigned long)getauxval(AT_BASE);
#ifdef PROBE_PIE
    Dl_info info;
    if (!dladdr((void *)&collect, &info) || info.dli_fbase == NULL) {
        printf("ASLR-FAIL dladdr errno=%d\n", errno);
        return -1;
    }
    s->pie = (unsigned long)info.dli_fbase;
#elif defined(PROBE_STATIC_PIE)
    /* A static PIE has no dynamic loader, so dladdr cannot report its base.
     * AT_PHDR points into the first page of the image (p_vaddr of PT_PHDR);
     * page-aligning it yields the page-aligned load bias. */
    unsigned long phdr = (unsigned long)getauxval(AT_PHDR);
    if (phdr == 0) {
        printf("ASLR-FAIL static PIE AT_PHDR=0\n");
        return -1;
    }
    s->pie = phdr & ~0xfffUL;
#endif

    if (s->stack < F_STACK_TOP - F_STACK_SPAN || s->stack >= F_STACK_TOP) {
        printf("ASLR-FAIL stack=%#lx outside [%#llx,%#llx)\n",
               s->stack, (unsigned long long)(F_STACK_TOP - F_STACK_SPAN),
               (unsigned long long)F_STACK_TOP);
        return -1;
    }
    if (s->mmap < F_HIGH_START || s->mmap >= F_HIGH_END) {
        printf("ASLR-FAIL mmap=%#lx outside high arena [%#llx,%#llx)\n",
               s->mmap, (unsigned long long)F_HIGH_START,
               (unsigned long long)F_HIGH_END);
        return -1;
    }
    if (fixed) {
#if defined(PROBE_PIE) || defined(PROBE_STATIC_PIE)
        if (s->pie != F_LOW_START) {
            printf("ASLR-FAIL ADDR_NO_RANDOMIZE pie=%#lx expected %#llx\n",
                   s->pie, (unsigned long long)F_LOW_START);
            return -1;
        }
#endif
        if (s->code < F_LOW_START || s->code >= F_LOW_END) {
            printf("ASLR-FAIL code=%#lx outside low window\n", s->code);
            return -1;
        }
#ifdef PROBE_DYNAMIC
        if (s->ld != F_LD_BASE) {
            printf("ASLR-FAIL ADDR_NO_RANDOMIZE ld=%#lx expected %#llx\n",
                   s->ld, (unsigned long long)F_LD_BASE);
            return -1;
        }
#endif
    } else {
#if defined(PROBE_PIE) || defined(PROBE_STATIC_PIE)
        if (s->pie < F_LOW_START || s->pie >= F_PIE_MAX) {
            printf("ASLR-FAIL pie=%#lx outside [%#llx,%#llx)\n",
                   s->pie, (unsigned long long)F_LOW_START,
                   (unsigned long long)F_PIE_MAX);
            return -1;
        }
#endif
#ifdef PROBE_DYNAMIC
        if (s->ld < F_LD_BASE - F_LD_SPAN || s->ld > F_LD_BASE) {
            printf("ASLR-FAIL ld=%#lx outside [%#llx,%#llx]\n",
                   s->ld, (unsigned long long)(F_LD_BASE - F_LD_SPAN),
                   (unsigned long long)F_LD_BASE);
            return -1;
        }
#else
        /* A static ET_EXEC is never randomized, even when ASLR is on. */
#if defined(PROBE_STATIC)
        if (s->code < F_LOW_START || s->code >= 0x0000000000500000ULL) {
            printf("ASLR-FAIL static code=%#lx not at 0x400000\n", s->code);
            return -1;
        }
#endif
#endif
    }
    return 0;
}

static void print_sample(const char *kind, const struct sample *s) {
    printf("ASLR-%s stack=%#lx mmap=%#lx code=%#lx pie=%#lx ld=%#lx\n",
           kind, s->stack, s->mmap, s->code, s->pie, s->ld);
}

/* Run one `--fixed` child, returning its single output line. */
static int fixed_child(const char *self, char *out, size_t outlen) {
    int fds[2];
    if (pipe(fds) != 0) {
        printf("ASLR-FAIL pipe errno=%d\n", errno);
        return -1;
    }
    pid_t pid = fork();
    if (pid < 0) {
        printf("ASLR-FAIL fork errno=%d\n", errno);
        return -1;
    }
    if (pid == 0) {
        close(fds[0]);
        if (dup2(fds[1], STDOUT_FILENO) < 0) _exit(10);
        close(fds[1]);
        int old = personality(0xffffffffU);
        if (old == -1) _exit(11);
        if (personality((unsigned int)old | ADDR_NO_RANDOMIZE) == -1) _exit(12);
        int now = personality(0xffffffffU);
        if (now == -1 || ((unsigned int)now & ADDR_NO_RANDOMIZE) == 0) {
            _exit(13);
        }
        char *args[3];
        args[0] = (char *)self;
        args[1] = (char *)"--fixed";
        args[2] = NULL;
        execv(self, args);
        _exit(14);
    }
    close(fds[1]);
    size_t used = 0;
    for (;;) {
        char tmp[256];
        ssize_t n = read(fds[0], tmp, sizeof(tmp));
        if (n < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (n == 0) break;
        if (used + (size_t)n + 1 < outlen) {
            memcpy(out + used, tmp, (size_t)n);
            used += (size_t)n;
        }
    }
    close(fds[0]);
    int status = 0;
    if (waitpid(pid, &status, 0) != pid) {
        printf("ASLR-FAIL waitpid errno=%d\n", errno);
        return -1;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("ASLR-FAIL fixed child status=%#x\n", status);
        return -1;
    }
    out[used] = '\0';
    if (strncmp(out, "ASLR-FIXED ", 11) != 0) {
        printf("ASLR-FAIL fixed child output=%s\n", out);
        return -1;
    }
    return 0;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    int fixed = argc > 1 && strcmp(argv[1], "--fixed") == 0;

    struct sample s;
    if (collect(&s, fixed) != 0) return 1;
    print_sample(fixed ? "FIXED" : "RUN", &s);
    if (fixed) return 0;

    printf("ASLR-OK\n");

    char first[512];
    if (fixed_child(argv[0], first, sizeof(first)) != 0) return 1;
    fputs(first, stdout);
    for (int i = 0; i < 2; i++) {
        char again[512];
        if (fixed_child(argv[0], again, sizeof(again)) != 0) return 1;
        fputs(again, stdout);
        if (strcmp(first, again) != 0) {
            printf("ASLR-FAIL ADDR_NO_RANDOMIZE ineffective:\n  %s  %s",
                   first, again);
            return 1;
        }
    }
    printf("ASLR-FIXED-OK\n");
    return 0;
}
