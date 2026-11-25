/* FerrumOS native SDK: printf-family formatting.
 *
 * Bounded and reentrant: no locale, no floating point (documented gap), no
 * heap use in the formatter itself unless a caller asks for asprintf.  The
 * supported conversions are
 *
 *   %d %i %u %lu %ld %llu %lld %zu %zd %x %X %o %p %c %s %%
 *   %hhd/%hd/%hhu/%hu (integer promotions only)
 *
 * A width/precision/flags subset is honoured: `-`, `0`, `+`, ` `, `#`, `*`.
 * Unsupported conversions (%f, %e, %g, %n, wide characters) are printed
 * literally so a caller sees the mistake instead of reading garbage.
 */

#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <ferrum/abi.h>

struct outbuf {
    char *dst;
    size_t cap; /* 0 = unbuffered fd output */
    size_t len;
    int fd;
    int overflow;
};

static void out_char(struct outbuf *o, char c) {
    if (o->dst != NULL) {
        if (o->len + 1 < o->cap) {
            o->dst[o->len] = c;
        } else {
            o->overflow = 1;
        }
        o->len++;
    } else {
        char b = c;
        (void)ferrum_write(o->fd, &b, 1);
        o->len++;
    }
}

static void out_pad(struct outbuf *o, char c, int n) {
    while (n-- > 0) {
        out_char(o, c);
    }
}

static void out_str(struct outbuf *o, const char *s, size_t n) {
    if (o->dst != NULL) {
        for (size_t i = 0; i < n; i++) {
            out_char(o, s[i]);
        }
    } else {
        (void)ferrum_write(o->fd, s, n);
        o->len += n;
    }
}

/* Format an unsigned value in `base` into a scratch buffer (reverse). */
static int utoa_rev(char *buf, unsigned long long v, unsigned base, int upper) {
    const char *digits = upper ? "0123456789ABCDEF" : "0123456789abcdef";
    int n = 0;
    if (v == 0) {
        buf[n++] = '0';
        return n;
    }
    while (v) {
        buf[n++] = digits[v % base];
        v /= base;
    }
    return n;
}

static void emit_number(struct outbuf *o, unsigned long long v, int neg,
                        unsigned base, int upper, int width, int prec,
                        int left, int zero, int plus, int space, int alt) {
    char rev[72];
    int n = utoa_rev(rev, v, base, upper);
    if (prec >= 0) {
        zero = 0;
        while (n < prec) {
            rev[n++] = '0';
        }
    }
    char prefix[3];
    int pn = 0;
    if (neg) {
        prefix[pn++] = '-';
    } else if (plus) {
        prefix[pn++] = '+';
    } else if (space) {
        prefix[pn++] = ' ';
    }
    if (alt && base == 16 && v != 0) {
        prefix[pn++] = '0';
        prefix[pn++] = upper ? 'X' : 'x';
    } else if (alt && base == 8 && (n == 0 || rev[n - 1] != '0')) {
        prefix[pn++] = '0';
    }
    int body = n + pn;
    int pad = width > body ? width - body : 0;
    if (!left) {
        if (zero && prec < 0) {
            for (int i = 0; i < pn; i++) {
                out_char(o, prefix[i]);
            }
            out_pad(o, '0', pad);
            for (int i = n - 1; i >= 0; i--) {
                out_char(o, rev[i]);
            }
            return;
        }
        out_pad(o, ' ', pad);
    }
    for (int i = 0; i < pn; i++) {
        out_char(o, prefix[i]);
    }
    for (int i = n - 1; i >= 0; i--) {
        out_char(o, rev[i]);
    }
    if (left) {
        out_pad(o, ' ', pad);
    }
}

static int format(struct outbuf *o, const char *fmt, va_list ap) {
    int left, zero, plus, space, alt;
    for (const char *p = fmt; *p; p++) {
        if (*p != '%') {
            out_char(o, *p);
            continue;
        }
        p++;
        if (*p == '%') {
            out_char(o, '%');
            continue;
        }
        left = zero = plus = space = alt = 0;
        for (;; p++) {
            if (*p == '-') {
                left = 1;
            } else if (*p == '0') {
                zero = 1;
            } else if (*p == '+') {
                plus = 1;
            } else if (*p == ' ') {
                space = 1;
            } else if (*p == '#') {
                alt = 1;
            } else {
                break;
            }
        }
        int width = 0;
        if (*p == '*') {
            width = va_arg(ap, int);
            if (width < 0) {
                left = 1;
                width = -width;
            }
            p++;
        } else {
            while (*p >= '0' && *p <= '9') {
                width = width * 10 + (*p - '0');
                p++;
            }
        }
        int prec = -1;
        if (*p == '.') {
            p++;
            prec = 0;
            if (*p == '*') {
                prec = va_arg(ap, int);
                p++;
            } else {
                while (*p >= '0' && *p <= '9') {
                    prec = prec * 10 + (*p - '0');
                    p++;
                }
            }
        }
        int longs = 0;
        int half = 0;
        while (*p == 'l' || *p == 'h' || *p == 'z' || *p == 't' || *p == 'j') {
            if (*p == 'l') {
                longs++;
            } else if (*p == 'h') {
                half++;
            } else if (*p == 'z' || *p == 't') {
                longs = 2; /* size_t / ptrdiff_t = 64-bit here */
            } else {
                longs = 2;
            }
            p++;
        }
        (void)half;
        switch (*p) {
        case 'd':
        case 'i': {
            long long v;
            if (longs >= 2) {
                v = va_arg(ap, long long);
            } else if (longs == 1) {
                v = va_arg(ap, long);
            } else {
                v = va_arg(ap, int);
            }
            int neg = v < 0;
            unsigned long long u = neg ? (unsigned long long)(-(v + 1)) + 1ULL
                                       : (unsigned long long)v;
            emit_number(o, u, neg, 10, 0, width, prec, left, zero, plus, space,
                        0);
            break;
        }
        case 'u': {
            unsigned long long v;
            if (longs >= 2) {
                v = va_arg(ap, unsigned long long);
            } else if (longs == 1) {
                v = va_arg(ap, unsigned long);
            } else {
                v = va_arg(ap, unsigned);
            }
            emit_number(o, v, 0, 10, 0, width, prec, left, zero, 0, 0, 0);
            break;
        }
        case 'x':
        case 'X': {
            unsigned long long v;
            if (longs >= 2) {
                v = va_arg(ap, unsigned long long);
            } else if (longs == 1) {
                v = va_arg(ap, unsigned long);
            } else {
                v = va_arg(ap, unsigned);
            }
            emit_number(o, v, 0, 16, *p == 'X', width, prec, left, zero, 0, 0,
                        alt);
            break;
        }
        case 'o': {
            unsigned long long v;
            if (longs >= 2) {
                v = va_arg(ap, unsigned long long);
            } else if (longs == 1) {
                v = va_arg(ap, unsigned long);
            } else {
                v = va_arg(ap, unsigned);
            }
            emit_number(o, v, 0, 8, 0, width, prec, left, zero, 0, 0, alt);
            break;
        }
        case 'p': {
            void *ptr = va_arg(ap, void *);
            out_str(o, "0x", 2);
            emit_number(o, (unsigned long long)(uintptr_t)ptr, 0, 16, 0, width,
                        prec, left, zero, 0, 0, 0);
            break;
        }
        case 'c': {
            char c = (char)va_arg(ap, int);
            if (!left && width > 1) {
                out_pad(o, ' ', width - 1);
            }
            out_char(o, c);
            if (left && width > 1) {
                out_pad(o, ' ', width - 1);
            }
            break;
        }
        case 's': {
            const char *s = va_arg(ap, const char *);
            if (s == NULL) {
                s = "(null)";
            }
            size_t n = strlen(s);
            if (prec >= 0 && (size_t)prec < n) {
                n = (size_t)prec;
            }
            if (!left && width > (int)n) {
                out_pad(o, ' ', width - (int)n);
            }
            out_str(o, s, n);
            if (left && width > (int)n) {
                out_pad(o, ' ', width - (int)n);
            }
            break;
        }
        case '\0':
            out_char(o, '%');
            return (int)o->len;
        default:
            /* Unknown conversion: print it verbatim.  This is deliberate --
             * a silent wrong value is worse than visible noise. */
            out_char(o, '%');
            out_char(o, *p);
            break;
        }
    }
    return (int)o->len;
}

int vsnprintf(char *buf, size_t cap, const char *fmt, va_list ap) {
    struct outbuf o = {buf, cap, 0, -1, 0};
    int n = format(&o, fmt, ap);
    if (cap > 0) {
        size_t end = (size_t)n < cap ? (size_t)n : cap - 1;
        buf[end] = '\0';
    }
    return n;
}

int snprintf(char *buf, size_t cap, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, cap, fmt, ap);
    va_end(ap);
    return n;
}

int vsprintf(char *buf, const char *fmt, va_list ap) {
    return vsnprintf(buf, (size_t)-1 / 2, fmt, ap);
}

int sprintf(char *buf, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vsprintf(buf, fmt, ap);
    va_end(ap);
    return n;
}

int vdprintf(int fd, const char *fmt, va_list ap) {
    struct outbuf o = {NULL, 0, 0, fd, 0};
    return format(&o, fmt, ap);
}

int dprintf(int fd, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vdprintf(fd, fmt, ap);
    va_end(ap);
    return n;
}

int vprintf(const char *fmt, va_list ap) {
    struct outbuf o = {NULL, 0, 0, 1, 0};
    return format(&o, fmt, ap);
}

int printf(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vprintf(fmt, ap);
    va_end(ap);
    return n;
}

int vfprintf(FILE *f, const char *fmt, va_list ap) {
    return vdprintf(f == NULL ? 1 : fileno(f), fmt, ap);
}

int fprintf(FILE *f, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vfprintf(f, fmt, ap);
    va_end(ap);
    return n;
}

int fputc(int c, FILE *f) {
    char b = (char)c;
    return ferrum_write(fileno(f), &b, 1) == 1 ? c : EOF;
}

int fputs(const char *s, FILE *f) {
    size_t n = strlen(s);
    return ferrum_write(fileno(f), s, n) == (long)n ? 0 : EOF;
}

int puts(const char *s) {
    size_t n = strlen(s);
    if (ferrum_write(1, s, n) != (long)n) {
        return EOF;
    }
    if (ferrum_write(1, "\n", 1) != 1) {
        return EOF;
    }
    return 0;
}

int putchar(int c) {
    char b = (char)c;
    return ferrum_write(1, &b, 1) == 1 ? c : EOF;
}

/* asprintf: heap formatting.  The buffer can be freed with free(). */
int vasprintf(char **out, const char *fmt, va_list ap) {
    va_list copy;
    va_copy(copy, ap);
    int n = vsnprintf(NULL, 0, fmt, copy);
    va_end(copy);
    if (n < 0) {
        return -1;
    }
    char *buf = (char *)malloc((size_t)n + 1);
    if (buf == NULL) {
        return -1;
    }
    vsnprintf(buf, (size_t)n + 1, fmt, ap);
    *out = buf;
    return n;
}

int asprintf(char **out, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vasprintf(out, fmt, ap);
    va_end(ap);
    return n;
}
