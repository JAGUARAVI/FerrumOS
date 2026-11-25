/* FerrumOS SDK freestanding stdio.
 *
 * Subset: formatted output (printf/snprintf/vsnprintf/dprintf/asprintf),
 * line output (puts/putchar/fputs/fputc), and unbuffered FILE* built on a
 * native fd.  There is no buffering layer, no fread/fwrite/seek/tell and no
 * scanf in M1: use read/write/lseek from <unistd.h> for binary I/O.
 */
#ifndef FERRUM_STDIO_H
#define FERRUM_STDIO_H

#include <stdarg.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct ferrum_file FILE;

#define EOF (-1)

/* The three standard streams are thin wrappers over fds 0/1/2.  They never
 * need to be closed and are not buffered. */
extern FILE *stdin;
extern FILE *stdout;
extern FILE *stderr;

int printf(const char *fmt, ...);
int vprintf(const char *fmt, va_list ap);
int fprintf(FILE *f, const char *fmt, ...);
int vfprintf(FILE *f, const char *fmt, va_list ap);
int dprintf(int fd, const char *fmt, ...);
int vdprintf(int fd, const char *fmt, va_list ap);
int snprintf(char *buf, size_t cap, const char *fmt, ...);
int vsnprintf(char *buf, size_t cap, const char *fmt, va_list ap);
int sprintf(char *buf, const char *fmt, ...);
int vsprintf(char *buf, const char *fmt, va_list ap);
int asprintf(char **out, const char *fmt, ...);
int vasprintf(char **out, const char *fmt, va_list ap);

int puts(const char *s);
int putchar(int c);
int fputs(const char *s, FILE *f);
int fputc(int c, FILE *f);

int fileno(FILE *f);
FILE *fdopen(int fd, const char *mode);
FILE *fopen(const char *path, const char *mode);
int fclose(FILE *f);
size_t fwrite(const void *ptr, size_t size, size_t nmemb, FILE *f);
size_t fread(void *ptr, size_t size, size_t nmemb, FILE *f);
int fflush(FILE *f);

#ifdef __cplusplus
}
#endif

#endif /* FERRUM_STDIO_H */
