/* FerrumOS native SDK: unbuffered FILE* over a native descriptor.
 *
 * There is no stdio buffer, no pushback and no line discipline: `fwrite` and
 * `fread` are loops over write()/read().  `fflush` is a no-op and honest about
 * it.  Closing stdout/stderr through fclose closes the underlying fd.
 */

#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <ferrum/abi.h>

struct ferrum_file {
    int fd;
    int eof;
    int error;
    int owned; /* 1 = fclose closes fd */
};

static struct ferrum_file g_stdin = {0, 0, 0, 0};
static struct ferrum_file g_stdout = {1, 0, 0, 0};
static struct ferrum_file g_stderr = {2, 0, 0, 0};

FILE *stdin = &g_stdin;
FILE *stdout = &g_stdout;
FILE *stderr = &g_stderr;

int fileno(FILE *f) { return f == NULL ? -1 : f->fd; }

FILE *fdopen(int fd, const char *mode) {
    (void)mode;
    if (fd < 0) {
        return NULL;
    }
    if (fd == 0) {
        return stdin;
    }
    if (fd == 1) {
        return stdout;
    }
    if (fd == 2) {
        return stderr;
    }
    FILE *f = (FILE *)malloc(sizeof(*f));
    if (f == NULL) {
        return NULL;
    }
    f->fd = fd;
    f->eof = 0;
    f->error = 0;
    f->owned = 1;
    return f;
}

FILE *fopen(const char *path, const char *mode) {
    int flags;
    if (mode == NULL) {
        return NULL;
    }
    switch (mode[0]) {
    case 'r':
        flags = (strchr(mode, '+') != NULL) ? FERRUM_O_RDWR : FERRUM_O_RDONLY;
        break;
    case 'w':
        flags = FERRUM_O_WRONLY | FERRUM_O_CREAT | FERRUM_O_TRUNC;
        break;
    case 'a':
        flags = FERRUM_O_WRONLY | FERRUM_O_CREAT | FERRUM_O_APPEND;
        break;
    default:
        return NULL;
    }
    int fd = open(path, flags);
    if (fd < 0) {
        return NULL;
    }
    return fdopen(fd, mode);
}

int fclose(FILE *f) {
    if (f == NULL) {
        return EOF;
    }
    if (f->owned) {
        int fd = f->fd;
        free(f);
        return close(fd);
    }
    return 0;
}

size_t fwrite(const void *ptr, size_t size, size_t nmemb, FILE *f) {
    if (f == NULL || size == 0 || nmemb == 0) {
        return 0;
    }
    size_t total = size * nmemb;
    const char *p = (const char *)ptr;
    size_t done = 0;
    while (done < total) {
        long n = ferrum_write(f->fd, p + done, total - done);
        if (n <= 0) {
            f->error = 1;
            break;
        }
        done += (size_t)n;
    }
    return done / size;
}

size_t fread(void *ptr, size_t size, size_t nmemb, FILE *f) {
    if (f == NULL || size == 0 || nmemb == 0) {
        return 0;
    }
    size_t total = size * nmemb;
    char *p = (char *)ptr;
    size_t done = 0;
    while (done < total) {
        long n = ferrum_read(f->fd, p + done, total - done);
        if (n < 0) {
            f->error = 1;
            break;
        }
        if (n == 0) {
            f->eof = 1;
            break;
        }
        done += (size_t)n;
        /* A console/PTY read returns after one line; treat a short read as
         * complete rather than blocking for the rest of the request. */
        if (done < total && f->fd == 0) {
            break;
        }
    }
    return done / size;
}

int fflush(FILE *f) {
    (void)f;
    return 0;
}
