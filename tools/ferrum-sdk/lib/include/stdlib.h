/* FerrumOS SDK freestanding stdlib.
 *
 * Subset: allocation (malloc/calloc/realloc/free, aligned_alloc,
 * posix_memalign), conversion (strtol/strtoul/strtoll/strtoull/atoi/atol),
 * process exit (exit/_exit/abort/atexit), environment lookup, absolute value.
 * There is no qsort/bsearch/rand/system/getenv-from-string in M1.
 */
#ifndef FERRUM_STDLIB_H
#define FERRUM_STDLIB_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define EXIT_SUCCESS 0
#define EXIT_FAILURE 1

#define RAND_MAX 0x7fffffff

void *malloc(size_t n);
void *calloc(size_t count, size_t size);
void *realloc(void *ptr, size_t n);
void free(void *ptr);
void *aligned_alloc(size_t align, size_t n);
void *memalign(size_t align, size_t n);
int posix_memalign(void **out, size_t align, size_t n);

void exit(int code) __attribute__((noreturn));
void _exit(int code) __attribute__((noreturn));
void abort(void) __attribute__((noreturn));
int atexit(void (*fn)(void));

long strtol(const char *s, char **end, int base);
unsigned long strtoul(const char *s, char **end, int base);
long long strtoll(const char *s, char **end, int base);
unsigned long long strtoull(const char *s, char **end, int base);
int atoi(const char *s);
long atol(const char *s);

int abs(int v);
long labs(long v);
long long llabs(long long v);

/* Environment: `environ` is published by crt0 from the native stack.  These
 * helpers walk it directly; there is no setenv/putenv. */
extern char **environ;
char *getenv(const char *name);

int system(const char *cmd);

/* Raw signed 64-bit division helpers live in libgcc/compiler-rt, not here. */

#ifdef __cplusplus
}
#endif

#endif /* FERRUM_STDLIB_H */
