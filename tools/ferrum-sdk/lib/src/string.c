/* FerrumOS native SDK: freestanding string and memory helpers.
 *
 * These are the small, portable primitives the compiler is allowed to call
 * (`memcpy`, `memmove`, `memset`, `memcmp`) plus the bounded BSD/POSIX string
 * functions the SDK advertises.  Nothing here touches a syscall.
 *
 * The SDK is built with -ffreestanding and does not include a hosted libc; the
 * compiler may still emit calls to memcpy/memset for aggregate copies and
 * zero-initialisation, so the four memory primitives are required symbols.
 */

#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

void *memcpy(void *dst, const void *src, size_t n) {
    unsigned char *d = (unsigned char *)dst;
    const unsigned char *s = (const unsigned char *)src;
    /* Eight-byte copy when both sides agree on alignment: the SDK is built
     * for x86_64 where unaligned scalar loads are legal, so this is a pure
     * throughput choice, never a correctness requirement. */
    if (((uintptr_t)d & 7) == ((uintptr_t)s & 7)) {
        while (n >= 8 && ((uintptr_t)d & 7) != 0) {
            *d++ = *s++;
            n--;
        }
    }
    while (n >= 32) {
        ((uint64_t *)d)[0] = ((const uint64_t *)s)[0];
        ((uint64_t *)d)[1] = ((const uint64_t *)s)[1];
        ((uint64_t *)d)[2] = ((const uint64_t *)s)[2];
        ((uint64_t *)d)[3] = ((const uint64_t *)s)[3];
        d += 32;
        s += 32;
        n -= 32;
    }
    while (n >= 8) {
        *(uint64_t *)d = *(const uint64_t *)s;
        d += 8;
        s += 8;
        n -= 8;
    }
    while (n--) {
        *d++ = *s++;
    }
    return dst;
}

void *memmove(void *dst, const void *src, size_t n) {
    unsigned char *d = (unsigned char *)dst;
    const unsigned char *s = (const unsigned char *)src;
    if (d == s || n == 0) {
        return dst;
    }
    if (d < s) {
        return memcpy(dst, src, n);
    }
    d += n;
    s += n;
    while (n--) {
        *--d = *--s;
    }
    return dst;
}

void *memset(void *dst, int c, size_t n) {
    unsigned char *d = (unsigned char *)dst;
    unsigned char v = (unsigned char)c;
    uint64_t word = (uint64_t)v;
    word |= word << 8;
    word |= word << 16;
    word |= word << 32;
    while (n >= 8 && ((uintptr_t)d & 7) != 0) {
        *d++ = v;
        n--;
    }
    while (n >= 32) {
        ((uint64_t *)d)[0] = word;
        ((uint64_t *)d)[1] = word;
        ((uint64_t *)d)[2] = word;
        ((uint64_t *)d)[3] = word;
        d += 32;
        n -= 32;
    }
    while (n >= 8) {
        *(uint64_t *)d = word;
        d += 8;
        n -= 8;
    }
    while (n--) {
        *d++ = v;
    }
    return dst;
}

int memcmp(const void *a, const void *b, size_t n) {
    const unsigned char *x = (const unsigned char *)a;
    const unsigned char *y = (const unsigned char *)b;
    while (n--) {
        if (*x != *y) {
            return (int)*x - (int)*y;
        }
        x++;
        y++;
    }
    return 0;
}

void *memchr(const void *s, int c, size_t n) {
    const unsigned char *p = (const unsigned char *)s;
    unsigned char v = (unsigned char)c;
    while (n--) {
        if (*p == v) {
            return (void *)p;
        }
        p++;
    }
    return NULL;
}

size_t strlen(const char *s) {
    const char *p = s;
    while (*p) {
        p++;
    }
    return (size_t)(p - s);
}

size_t strnlen(const char *s, size_t max) {
    size_t n = 0;
    while (n < max && s[n]) {
        n++;
    }
    return n;
}

int strcmp(const char *a, const char *b) {
    while (*a && *a == *b) {
        a++;
        b++;
    }
    return (int)(unsigned char)*a - (int)(unsigned char)*b;
}

int strncmp(const char *a, const char *b, size_t n) {
    while (n && *a && *a == *b) {
        a++;
        b++;
        n--;
    }
    if (n == 0) {
        return 0;
    }
    return (int)(unsigned char)*a - (int)(unsigned char)*b;
}

char *strcpy(char *dst, const char *src) {
    char *d = dst;
    while ((*d++ = *src++) != '\0') {
    }
    return dst;
}

char *strncpy(char *dst, const char *src, size_t n) {
    size_t i = 0;
    for (; i < n && src[i]; i++) {
        dst[i] = src[i];
    }
    for (; i < n; i++) {
        dst[i] = '\0';
    }
    return dst;
}

char *strcat(char *dst, const char *src) {
    strcpy(dst + strlen(dst), src);
    return dst;
}

char *strncat(char *dst, const char *src, size_t n) {
    char *d = dst + strlen(dst);
    while (n-- && *src) {
        *d++ = *src++;
    }
    *d = '\0';
    return dst;
}

char *strchr(const char *s, int c) {
    char ch = (char)c;
    for (;;) {
        if (*s == ch) {
            return (char *)s;
        }
        if (*s == '\0') {
            return NULL;
        }
        s++;
    }
}

char *strrchr(const char *s, int c) {
    const char *last = NULL;
    char ch = (char)c;
    for (;;) {
        if (*s == ch) {
            last = s;
        }
        if (*s == '\0') {
            break;
        }
        s++;
    }
    return (char *)last;
}

char *strstr(const char *hay, const char *needle) {
    size_t n = strlen(needle);
    if (n == 0) {
        return (char *)hay;
    }
    for (; *hay; hay++) {
        if (strncmp(hay, needle, n) == 0) {
            return (char *)hay;
        }
    }
    return NULL;
}

char *strdup(const char *s) {
    size_t n = strlen(s) + 1;
    char *p = (char *)malloc(n);
    if (p) {
        memcpy(p, s, n);
    }
    return p;
}

char *strndup(const char *s, size_t max) {
    size_t n = strnlen(s, max);
    char *p = (char *)malloc(n + 1);
    if (p) {
        memcpy(p, s, n);
        p[n] = '\0';
    }
    return p;
}

/* Bounded decimal/hex conversion.  The SDK advertises strtol/strtoul only;
 * strtoll/strtoull are the same code with a wider accumulator. */
static int digit_value(int c) {
    if (c >= '0' && c <= '9') {
        return c - '0';
    }
    if (c >= 'a' && c <= 'z') {
        return c - 'a' + 10;
    }
    if (c >= 'A' && c <= 'Z') {
        return c - 'A' + 10;
    }
    return 99;
}

static unsigned long long strtoull_inner(const char *s, char **end, int base,
                                         int *neg) {
    const char *start = s;
    unsigned long long v = 0;
    int any = 0;
    *neg = 0;
    while (*s == ' ' || *s == '\t' || *s == '\n' || *s == '\r') {
        s++;
    }
    if (*s == '+' || *s == '-') {
        *neg = (*s == '-');
        s++;
    }
    if ((base == 0 || base == 16) && s[0] == '0' && (s[1] == 'x' || s[1] == 'X') &&
        digit_value(s[2]) < 16) {
        s += 2;
        base = 16;
    } else if (base == 0 && s[0] == '0') {
        base = 8;
    } else if (base == 0) {
        base = 10;
    }
    for (;;) {
        int d = digit_value(*s);
        if (d >= base) {
            break;
        }
        any = 1;
        v = v * (unsigned)base + (unsigned)d;
        s++;
    }
    if (end) {
        *end = (char *)(any ? s : start);
    }
    return v;
}

unsigned long long strtoull(const char *s, char **end, int base) {
    int neg;
    return strtoull_inner(s, end, base, &neg);
}

long long strtoll(const char *s, char **end, int base) {
    int neg;
    unsigned long long v = strtoull_inner(s, end, base, &neg);
    return neg ? -(long long)v : (long long)v;
}

unsigned long strtoul(const char *s, char **end, int base) {
    return (unsigned long)strtoull(s, end, base);
}

long strtol(const char *s, char **end, int base) {
    int neg;
    unsigned long long v = strtoull_inner(s, end, base, &neg);
    return neg ? -(long)v : (long)v;
}

int atoi(const char *s) { return (int)strtol(s, NULL, 10); }
long atol(const char *s) { return strtol(s, NULL, 10); }
