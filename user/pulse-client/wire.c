#define _GNU_SOURCE
#include "wire.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#define FP_TAG_STRING 't'
#define FP_TAG_NULL 'N'
#define FP_TAG_U32 'L'
#define FP_TAG_U8 'B'
#define FP_TAG_U64 'R'
#define FP_TAG_S64 'r'
#define FP_TAG_SS 'a'
#define FP_TAG_ARB 'x'
#define FP_TAG_TRUE '1'
#define FP_TAG_FALSE '0'
#define FP_TAG_TIMEVAL 'T'
#define FP_TAG_USEC 'U'
#define FP_TAG_CMAP 'm'
#define FP_TAG_CVOL 'v'
#define FP_TAG_PROPLIST 'P'
#define FP_TAG_VOLUME 'V'

#define FP_CMD_ERROR 0
#define FP_CMD_REPLY 2
#define FP_CMD_DELETE_PLAYBACK 4
#define FP_CMD_AUTH 8
#define FP_CMD_SET_CLIENT_NAME 9
#define FP_CMD_DRAIN_PLAYBACK 12
#define FP_CMD_GET_PLAYBACK_LATENCY 14
#define FP_CMD_GET_SERVER_INFO 20
#define FP_CMD_GET_SINK_INFO_LIST 22
#define FP_CMD_GET_SOURCE_INFO_LIST 24
#define FP_CMD_GET_SINK_INPUT_INFO_LIST 30
#define FP_CMD_CREATE_PLAYBACK 3
#define FP_CMD_CREATE_RECORD 5
#define FP_CMD_DELETE_RECORD 6
#define FP_CMD_GET_SOURCE_INFO_LIST 24
#define FP_CMD_SET_SOURCE_VOLUME 38
#define FP_CMD_SET_SOURCE_MUTE 40
#define FP_CMD_CORK_RECORD 58
#define FP_CMD_FLUSH_RECORD 59
#define FP_CMD_SET_SINK_VOLUME 36
#define FP_CMD_SET_SINK_MUTE 39
#define FP_CMD_CORK_PLAYBACK 41
#define FP_CMD_FLUSH_PLAYBACK 42
#define FP_CMD_REQUEST 61
#define FP_CMD_UNDERFLOW 63
#define FP_CMD_SUBSCRIBE_EVENT 66
#define FP_CMD_STARTED 86

static void seterr(struct fp_conn *c, int code, const char *msg)
{
    c->error = code;
    snprintf(c->errmsg, sizeof(c->errmsg), "%s", msg ? msg : "error");
}

void fp_conn_error(struct fp_conn *c, int code, const char *what)
{
    seterr(c, code, what);
}

void fp_buf_init(struct fp_buf *b)
{
    b->p = NULL;
    b->len = 0;
    b->cap = 0;
}

void fp_buf_free(struct fp_buf *b)
{
    free(b->p);
    fp_buf_init(b);
}

static int reserve(struct fp_buf *b, size_t n)
{
    if (b->len + n <= b->cap)
        return 0;
    size_t cap = b->cap ? b->cap : 256;
    while (cap < b->len + n)
        cap *= 2;
    uint8_t *p = realloc(b->p, cap);
    if (!p)
        return -1;
    b->p = p;
    b->cap = cap;
    return 0;
}

static void put(struct fp_buf *b, const void *p, size_t n)
{
    if (reserve(b, n) < 0)
        return;
    memcpy(b->p + b->len, p, n);
    b->len += n;
}

static void put_be32(struct fp_buf *b, uint32_t v)
{
    uint8_t x[4] = {(uint8_t)(v >> 24), (uint8_t)(v >> 16), (uint8_t)(v >> 8),
                    (uint8_t)v};
    put(b, x, 4);
}

static void put_be64(struct fp_buf *b, uint64_t v)
{
    put_be32(b, (uint32_t)(v >> 32));
    put_be32(b, (uint32_t)v);
}

void fp_buf_u8(struct fp_buf *b, uint8_t v)
{
    uint8_t t = FP_TAG_U8;
    put(b, &t, 1);
    put(b, &v, 1);
}

void fp_buf_u32(struct fp_buf *b, uint32_t v)
{
    uint8_t t = FP_TAG_U32;
    put(b, &t, 1);
    put_be32(b, v);
}

void fp_buf_u64(struct fp_buf *b, uint64_t v)
{
    uint8_t t = FP_TAG_U64;
    put(b, &t, 1);
    put_be64(b, v);
}

void fp_buf_str(struct fp_buf *b, const char *s)
{
    if (!s) {
        fp_buf_null(b);
        return;
    }
    uint8_t t = FP_TAG_STRING;
    put(b, &t, 1);
    put(b, s, strlen(s) + 1);
}

void fp_buf_null(struct fp_buf *b)
{
    uint8_t t = FP_TAG_NULL;
    put(b, &t, 1);
}

void fp_buf_ss(struct fp_buf *b, uint8_t format, uint8_t channels, uint32_t rate)
{
    uint8_t t = FP_TAG_SS;
    put(b, &t, 1);
    put(b, &format, 1);
    put(b, &channels, 1);
    put_be32(b, rate);
}

void fp_buf_cmap(struct fp_buf *b, uint8_t channels, const uint8_t *map)
{
    uint8_t t = FP_TAG_CMAP;
    put(b, &t, 1);
    put(b, &channels, 1);
    put(b, map, channels);
}

void fp_buf_cvol(struct fp_buf *b, uint8_t channels, const uint32_t *values)
{
    uint8_t t = FP_TAG_CVOL;
    put(b, &t, 1);
    put(b, &channels, 1);
    for (uint8_t i = 0; i < channels; i++)
        put_be32(b, values[i]);
}

void fp_buf_bool(struct fp_buf *b, int v)
{
    uint8_t t = v ? FP_TAG_TRUE : FP_TAG_FALSE;
    put(b, &t, 1);
}

void fp_buf_timeval(struct fp_buf *b, uint32_t sec, uint32_t usec)
{
    uint8_t t = FP_TAG_TIMEVAL;
    put(b, &t, 1);
    put_be32(b, sec);
    put_be32(b, usec);
}

void fp_buf_arbitrary(struct fp_buf *b, const void *data, size_t len)
{
    uint8_t t = FP_TAG_ARB;
    put(b, &t, 1);
    put_be32(b, (uint32_t)len);
    put(b, data, len);
}

void fp_buf_proplist_start(struct fp_buf *b)
{
    uint8_t t = FP_TAG_PROPLIST;
    put(b, &t, 1);
}

void fp_buf_proplist_kv(struct fp_buf *b, const char *k, const char *v)
{
    fp_buf_str(b, k);
    uint32_t n = (uint32_t)strlen(v);
    fp_buf_u32(b, n);
    fp_buf_arbitrary(b, v, n);
}

void fp_buf_proplist_end(struct fp_buf *b)
{
    fp_buf_null(b);
}

void fp_buf_begin(struct fp_buf *b, uint32_t cmd, uint32_t tag)
{
    fp_buf_init(b);
    fp_buf_u32(b, cmd);
    fp_buf_u32(b, tag);
}

uint32_t fp_new_tag(struct fp_conn *c)
{
    c->next_tag++;
    if (c->next_tag == 0 || c->next_tag == FP_INVALID_INDEX)
        c->next_tag = 1;
    return c->next_tag;
}

static int write_all(int fd, const void *data, size_t len)
{
    const uint8_t *p = data;
    while (len) {
        ssize_t n = write(fd, p, len);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (n == 0)
            return -1;
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

int fp_send(struct fp_conn *c, const struct fp_buf *b)
{
    uint8_t h[20];
    uint32_t len = (uint32_t)b->len;
    h[0] = len >> 24;
    h[1] = len >> 16;
    h[2] = len >> 8;
    h[3] = len;
    h[4] = 0xff;
    h[5] = 0xff;
    h[6] = 0xff;
    h[7] = 0xff;
    memset(h + 8, 0, 12);
    if (write_all(c->fd, h, sizeof(h)) < 0)
        return -1;
    return write_all(c->fd, b->p, b->len);
}

static int read_full(int fd, void *data, size_t len)
{
    uint8_t *p = data;
    while (len) {
        struct pollfd pf = {.fd = fd, .events = POLLIN};
        int pr = poll(&pf, 1, 5000);
        if (pr < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (pr == 0)
            return -2;
        ssize_t n = read(fd, p, len);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (n == 0)
            return 0;
        p += n;
        len -= (size_t)n;
    }
    return 1;
}

static void push_request(struct fp_conn *c, uint32_t stream, uint32_t bytes)
{
    if (c->req_n < FP_MAX_REQUESTS) {
        c->req_stream[c->req_n] = stream;
        c->req_bytes[c->req_n] = bytes;
        c->req_n++;
    }
}

void fp_note_credits(struct fp_conn *c, uint32_t stream, uint32_t bytes)
{
    push_request(c, stream, bytes);
}

uint32_t fp_take_credits(struct fp_conn *c, uint32_t stream)
{
    uint32_t total = 0;
    int w = 0;
    for (int i = 0; i < c->req_n; i++) {
        if (c->req_stream[i] == stream)
            total += c->req_bytes[i];
        else {
            c->req_stream[w] = c->req_stream[i];
            c->req_bytes[w] = c->req_bytes[i];
            w++;
        }
    }
    c->req_n = w;
    return total;
}

uint32_t fp_poll_credits(struct fp_conn *c, uint32_t stream, int timeout_ms)
{
    uint32_t have = fp_take_credits(c, stream);
    if (have)
        return have;
    struct pollfd pf = {.fd = c->fd, .events = POLLIN};
    int pr = poll(&pf, 1, timeout_ms);
    if (pr <= 0)
        return 0;
    uint8_t h[20];
    int r = read_full(c->fd, h, sizeof(h));
    if (r <= 0)
        return 0;
    uint32_t len = ((uint32_t)h[0] << 24) | ((uint32_t)h[1] << 16) |
                   ((uint32_t)h[2] << 8) | h[3];
    uint32_t channel = ((uint32_t)h[4] << 24) | ((uint32_t)h[5] << 16) |
                       ((uint32_t)h[6] << 8) | h[7];
    if (len > FP_MAX_PACKET)
        return 0;
    uint8_t *p = malloc(len ? len : 1);
    if (!p)
        return 0;
    if (len) {
        r = read_full(c->fd, p, len);
        if (r <= 0) {
            free(p);
            return 0;
        }
    }
    if (channel != FP_INVALID_INDEX) {
        free(p);
        return 0;
    }
    struct fp_rd rd;
    fp_rd_init(&rd, p, len);
    uint32_t cmd = 0, tag = 0, s = 0, bytes = 0;
    if (fp_rd_u32(&rd, &cmd) == 0 && fp_rd_u32(&rd, &tag) == 0 &&
        cmd == FP_CMD_REQUEST && fp_rd_u32(&rd, &s) == 0 &&
        fp_rd_u32(&rd, &bytes) == 0) {
        push_request(c, s, bytes);
    }
    free(p);
    return fp_take_credits(c, stream);
}

int fp_recv_packet(struct fp_conn *c, uint32_t *cmd, uint32_t *tag,
                   uint8_t **payload, size_t *plen)
{
    for (;;) {
        uint8_t h[20];
        int r = read_full(c->fd, h, sizeof(h));
        if (r == 0)
            return 0;
        if (r < 0) {
            seterr(c, FP_ERR_CONNECTIONTERMINATED, "connection read");
            return -1;
        }
        uint32_t len = ((uint32_t)h[0] << 24) | ((uint32_t)h[1] << 16) |
                       ((uint32_t)h[2] << 8) | h[3];
        uint32_t channel = ((uint32_t)h[4] << 24) | ((uint32_t)h[5] << 16) |
                           ((uint32_t)h[6] << 8) | h[7];
        if (len > FP_MAX_PACKET) {
            seterr(c, FP_ERR_INVALID, "oversized packet");
            return -1;
        }
        uint8_t *p = malloc(len ? len : 1);
        if (!p) {
            seterr(c, FP_ERR_INVALID, "out of memory");
            return -1;
        }
        if (len) {
            r = read_full(c->fd, p, len);
            if (r <= 0) {
                free(p);
                seterr(c, FP_ERR_CONNECTIONTERMINATED, "packet read");
                return -1;
            }
        }
        if (channel != FP_INVALID_INDEX) {
            /* Server->client memblocks are not used by this bounded client. */
            free(p);
            continue;
        }
        struct fp_rd rd;
        fp_rd_init(&rd, p, len);
        uint32_t cc = 0, tt = 0;
        if (fp_rd_u32(&rd, &cc) < 0 || fp_rd_u32(&rd, &tt) < 0) {
            free(p);
            seterr(c, FP_ERR_INVALID, "short packet");
            return -1;
        }
        if (cc == FP_CMD_REQUEST) {
            uint32_t stream = 0, bytes = 0;
            if (fp_rd_u32(&rd, &stream) == 0 && fp_rd_u32(&rd, &bytes) == 0)
                push_request(c, stream, bytes);
            free(p);
            continue;
        }
        if (cc == FP_CMD_UNDERFLOW || cc == FP_CMD_SUBSCRIBE_EVENT ||
            cc == FP_CMD_STARTED) {
            free(p);
            continue;
        }
        *cmd = cc;
        *tag = tt;
        *payload = p;
        *plen = len;
        return 1;
    }
}

void fp_packet_free(uint8_t *p)
{
    free(p);
}

static int wait_reply_inner(struct fp_conn *c, uint32_t tag, uint8_t **payload,
                            size_t *plen)
{
    for (;;) {
        uint32_t cmd = 0, t = 0;
        uint8_t *p = NULL;
        size_t n = 0;
        int r = fp_recv_packet(c, &cmd, &t, &p, &n);
        if (r <= 0)
            return -1;
        if (t != tag) {
            free(p);
            continue;
        }
        /* Strip the command and tag tags; the body starts at the first
         * argument tag. */
        struct fp_rd rd;
        fp_rd_init(&rd, p, n);
        uint32_t dummy = 0;
        if (fp_rd_u32(&rd, &dummy) < 0 || fp_rd_u32(&rd, &dummy) < 0) {
            free(p);
            seterr(c, FP_ERR_PROTOCOL, "short reply");
            return -1;
        }
        size_t off = rd.pos;
        if (cmd == FP_CMD_ERROR) {
            struct fp_rd er;
            fp_rd_init(&er, p + off, n - off);
            uint32_t e = FP_ERR_COMMAND;
            fp_rd_u32(&er, &e);
            free(p);
            seterr(c, (int)e, "server error");
            return -1;
        }
        if (cmd != FP_CMD_REPLY) {
            free(p);
            continue;
        }
        uint8_t *body = malloc(n - off ? n - off : 1);
        if (!body) {
            free(p);
            seterr(c, FP_ERR_INVALID, "out of memory");
            return -1;
        }
        memcpy(body, p + off, n - off);
        free(p);
        *payload = body;
        *plen = n - off;
        return 0;
    }
}

int fp_wait_reply(struct fp_conn *c, uint32_t tag, uint8_t **payload,
                  size_t *plen)
{
    return wait_reply_inner(c, tag, payload, plen);
}

int fp_wait_list_reply(struct fp_conn *c, uint32_t tag, uint8_t **payload,
                       size_t *plen)
{
    return wait_reply_inner(c, tag, payload, plen);
}

/* ---------------------------------------------------------------- reader */

void fp_rd_init(struct fp_rd *r, const uint8_t *p, size_t len)
{
    r->p = p;
    r->len = len;
    r->pos = 0;
}

static int rd_tag(struct fp_rd *r, uint8_t t)
{
    if (r->pos >= r->len || r->p[r->pos] != t)
        return -1;
    r->pos++;
    return 0;
}

int fp_rd_u8(struct fp_rd *r, uint8_t *v)
{
    if (rd_tag(r, FP_TAG_U8) < 0 || r->pos + 1 > r->len)
        return -1;
    *v = r->p[r->pos++];
    return 0;
}

int fp_rd_u32(struct fp_rd *r, uint32_t *v)
{
    if (rd_tag(r, FP_TAG_U32) < 0 || r->pos + 4 > r->len)
        return -1;
    *v = ((uint32_t)r->p[r->pos] << 24) |
         ((uint32_t)r->p[r->pos + 1] << 16) |
         ((uint32_t)r->p[r->pos + 2] << 8) | r->p[r->pos + 3];
    r->pos += 4;
    return 0;
}

int fp_rd_u64(struct fp_rd *r, uint64_t *v)
{
    if (rd_tag(r, FP_TAG_U64) < 0 || r->pos + 8 > r->len)
        return -1;
    uint64_t x = 0;
    for (int i = 0; i < 8; i++)
        x = (x << 8) | r->p[r->pos + i];
    r->pos += 8;
    *v = x;
    return 0;
}

int fp_rd_str(struct fp_rd *r, const char **s)
{
    if (r->pos >= r->len)
        return -1;
    if (r->p[r->pos] == FP_TAG_NULL) {
        r->pos++;
        *s = NULL;
        return 0;
    }
    if (r->p[r->pos] != FP_TAG_STRING)
        return -1;
    r->pos++;
    size_t start = r->pos;
    while (r->pos < r->len && r->p[r->pos] != 0)
        r->pos++;
    if (r->pos >= r->len)
        return -1;
    *s = (const char *)(r->p + start);
    r->pos++;
    return 0;
}

int fp_rd_ss(struct fp_rd *r, uint8_t *fmt, uint8_t *ch, uint32_t *rate)
{
    if (rd_tag(r, FP_TAG_SS) < 0 || r->pos + 6 > r->len)
        return -1;
    *fmt = r->p[r->pos];
    *ch = r->p[r->pos + 1];
    *rate = ((uint32_t)r->p[r->pos + 2] << 24) |
            ((uint32_t)r->p[r->pos + 3] << 16) |
            ((uint32_t)r->p[r->pos + 4] << 8) | r->p[r->pos + 5];
    r->pos += 6;
    return 0;
}

int fp_rd_cmap(struct fp_rd *r, uint8_t *ch, uint8_t *map, size_t mapcap)
{
    if (rd_tag(r, FP_TAG_CMAP) < 0 || r->pos >= r->len)
        return -1;
    uint8_t n = r->p[r->pos++];
    if (r->pos + n > r->len)
        return -1;
    *ch = n;
    for (uint8_t i = 0; i < n && i < mapcap; i++)
        map[i] = r->p[r->pos + i];
    r->pos += n;
    return 0;
}

int fp_rd_cvol(struct fp_rd *r, uint8_t *ch, uint32_t *values, size_t valcap)
{
    if (rd_tag(r, FP_TAG_CVOL) < 0 || r->pos >= r->len)
        return -1;
    uint8_t n = r->p[r->pos++];
    if (r->pos + (size_t)n * 4 > r->len)
        return -1;
    *ch = n;
    for (uint8_t i = 0; i < n; i++) {
        uint32_t v = ((uint32_t)r->p[r->pos] << 24) |
                     ((uint32_t)r->p[r->pos + 1] << 16) |
                     ((uint32_t)r->p[r->pos + 2] << 8) | r->p[r->pos + 3];
        r->pos += 4;
        if (i < valcap)
            values[i] = v;
    }
    return 0;
}

int fp_rd_bool(struct fp_rd *r, int *v)
{
    if (r->pos >= r->len)
        return -1;
    if (r->p[r->pos] == FP_TAG_TRUE)
        *v = 1;
    else if (r->p[r->pos] == FP_TAG_FALSE)
        *v = 0;
    else
        return -1;
    r->pos++;
    return 0;
}

int fp_rd_usec(struct fp_rd *r, uint64_t *v)
{
    if (rd_tag(r, FP_TAG_USEC) < 0 || r->pos + 8 > r->len)
        return -1;
    uint64_t x = 0;
    for (int i = 0; i < 8; i++)
        x = (x << 8) | r->p[r->pos + i];
    r->pos += 8;
    *v = x;
    return 0;
}

int fp_rd_timeval(struct fp_rd *r, uint32_t *sec, uint32_t *usec)
{
    if (rd_tag(r, FP_TAG_TIMEVAL) < 0 || r->pos + 8 > r->len)
        return -1;
    *sec = ((uint32_t)r->p[r->pos] << 24) |
           ((uint32_t)r->p[r->pos + 1] << 16) |
           ((uint32_t)r->p[r->pos + 2] << 8) | r->p[r->pos + 3];
    *usec = ((uint32_t)r->p[r->pos + 4] << 24) |
            ((uint32_t)r->p[r->pos + 5] << 16) |
            ((uint32_t)r->p[r->pos + 6] << 8) | r->p[r->pos + 7];
    r->pos += 8;
    return 0;
}

int fp_rd_skip_proplist(struct fp_rd *r)
{
    if (rd_tag(r, FP_TAG_PROPLIST) < 0)
        return -1;
    for (;;) {
        const char *k = NULL;
        if (fp_rd_str(r, &k) < 0)
            return -1;
        if (!k)
            return 0;
        if (rd_tag(r, FP_TAG_U32) < 0 || r->pos + 4 > r->len)
            return -1;
        uint32_t n = ((uint32_t)r->p[r->pos] << 24) |
                     ((uint32_t)r->p[r->pos + 1] << 16) |
                     ((uint32_t)r->p[r->pos + 2] << 8) | r->p[r->pos + 3];
        r->pos += 4;
        if (rd_tag(r, FP_TAG_ARB) < 0 || r->pos + 4 > r->len)
            return -1;
        uint32_t m = ((uint32_t)r->p[r->pos] << 24) |
                     ((uint32_t)r->p[r->pos + 1] << 16) |
                     ((uint32_t)r->p[r->pos + 2] << 8) | r->p[r->pos + 3];
        r->pos += 4;
        if (m != n || r->pos + m > r->len)
            return -1;
        r->pos += m;
    }
}

int fp_rd_eof(const struct fp_rd *r)
{
    return r->pos == r->len;
}

/* ---------------------------------------------------------------- connect */

static int load_cookie(uint8_t *cookie)
{
    memset(cookie, 0, FP_COOKIE_LEN);
    const char *paths[4];
    int n = 0;
    const char *env = getenv("PULSE_COOKIE");
    if (env && *env)
        paths[n++] = env;
    const char *home = getenv("HOME");
    static char a[512], b[512];
    if (home) {
        snprintf(a, sizeof(a), "%s/.config/pulse/cookie", home);
        snprintf(b, sizeof(b), "%s/.pulse-cookie", home);
        paths[n++] = a;
        paths[n++] = b;
    }
    paths[n++] = "/disk/etc/pulse-cookie";
    for (int i = 0; i < n; i++) {
        int fd = open(paths[i], O_RDONLY);
        if (fd < 0)
            continue;
        size_t got = 0;
        while (got < FP_COOKIE_LEN) {
            ssize_t r = read(fd, cookie + got, FP_COOKIE_LEN - got);
            if (r <= 0)
                break;
            got += (size_t)r;
        }
        close(fd);
        if (got == FP_COOKIE_LEN)
            return 0;
    }
    return -1;
}

static const char *server_path(const char *server)
{
    if (!server || !*server)
        server = getenv("PULSE_SERVER");
    if (!server || !*server)
        return "/tmp/pulse/native";
    if (strncmp(server, "unix:", 5) == 0)
        return server + 5;
    if (server[0] == '/')
        return server;
    return NULL;
}

int fp_conn_open(struct fp_conn *c, const char *server, const char *app)
{
    memset(c, 0, sizeof(*c));
    c->fd = -1;
    const char *path = server_path(server);
    if (!path) {
        seterr(c, FP_ERR_INVALIDSERVER, "only unix: servers are supported");
        return -1;
    }
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof(sa.sun_path)) {
        seterr(c, FP_ERR_INVALID, "socket path too long");
        return -1;
    }
    strcpy(sa.sun_path, path);
    c->fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (c->fd < 0) {
        seterr(c, FP_ERR_CONNECTIONREFUSED, "socket");
        return -1;
    }
    if (connect(c->fd, (struct sockaddr *)&sa, sizeof(sa)) < 0) {
        seterr(c, FP_ERR_CONNECTIONREFUSED, "connect");
        close(c->fd);
        c->fd = -1;
        return -1;
    }
    uint8_t cookie[FP_COOKIE_LEN];
    load_cookie(cookie);
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, FP_CMD_AUTH, tag);
    fp_buf_u32(&b, 20);
    fp_buf_arbitrary(&b, cookie, sizeof(cookie));
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0) {
        seterr(c, FP_ERR_IO, "auth send");
        fp_conn_close(c);
        return -1;
    }
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0) {
        fp_conn_close(c);
        return -1;
    }
    struct fp_rd rd;
    fp_rd_init(&rd, p, n);
    uint32_t ver = 0;
    if (fp_rd_u32(&rd, &ver) < 0) {
        fp_packet_free(p);
        seterr(c, FP_ERR_PROTOCOL, "auth reply");
        fp_conn_close(c);
        return -1;
    }
    fp_packet_free(p);
    c->version = ver & 0xffff;
    if (c->version > 20)
        c->version = 20;
    if (c->version < 8) {
        seterr(c, FP_ERR_VERSION, "server protocol too old");
        fp_conn_close(c);
        return -1;
    }
    tag = fp_new_tag(c);
    fp_buf_begin(&b, FP_CMD_SET_CLIENT_NAME, tag);
    fp_buf_proplist_start(&b);
    fp_buf_proplist_kv(&b, "application.name", app ? app : "ferrum-pulse-client");
    fp_buf_proplist_end(&b);
    r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0) {
        seterr(c, FP_ERR_IO, "set-name send");
        fp_conn_close(c);
        return -1;
    }
    p = NULL;
    n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0) {
        fp_conn_close(c);
        return -1;
    }
    fp_packet_free(p);
    return 0;
}

void fp_conn_close(struct fp_conn *c)
{
    if (c->fd >= 0) {
        close(c->fd);
        c->fd = -1;
    }
}

/* ------------------------------------------------------------- operations */

int fp_create_playback(struct fp_conn *c, uint8_t format, uint8_t channels,
                       uint32_t rate, const uint8_t *map,
                       const struct fp_attr *attr, uint32_t *stream,
                       uint32_t *missing, struct fp_attr *chosen)
{
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, FP_CMD_CREATE_PLAYBACK, tag);
    fp_buf_ss(&b, format, channels, rate);
    fp_buf_cmap(&b, channels, map);
    fp_buf_u32(&b, FP_INVALID_INDEX);
    fp_buf_null(&b);
    fp_buf_u32(&b, attr ? attr->maxlength : 0xffffffffu);
    fp_buf_bool(&b, 0); /* corked */
    fp_buf_u32(&b, attr ? attr->tlength : 0);
    fp_buf_u32(&b, attr ? attr->prebuf : 0);
    fp_buf_u32(&b, attr ? attr->minreq : 0);
    fp_buf_u32(&b, 0); /* syncid */
    uint32_t vol[2] = {0x10000, 0x10000};
    fp_buf_cvol(&b, channels, vol);
    for (int i = 0; i < 7; i++)
        fp_buf_bool(&b, 0); /* v12 flags */
    fp_buf_bool(&b, 0);     /* muted */
    fp_buf_bool(&b, 0);     /* adjust_latency */
    fp_buf_proplist_start(&b);
    fp_buf_proplist_kv(&b, "media.name", "Ferrum Pulse stream");
    fp_buf_proplist_end(&b);
    fp_buf_bool(&b, 1); /* volume_set */
    fp_buf_bool(&b, 0); /* early_requests */
    fp_buf_bool(&b, 0); /* muted_set */
    fp_buf_bool(&b, 0); /* dont_inhibit_auto_suspend */
    fp_buf_bool(&b, 0); /* fail_on_suspend */
    fp_buf_bool(&b, 0); /* relative_volume */
    fp_buf_bool(&b, 0); /* passthrough */
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0) {
        seterr(c, FP_ERR_IO, "create send");
        return -1;
    }
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0)
        return -1;
    struct fp_rd rd;
    fp_rd_init(&rd, p, n);
    uint32_t idx = 0, sink_input = 0, miss = 0, maxlength = 0, tlength = 0,
             prebuf = 0, minreq = 0, devidx = 0;
    uint8_t fmt = 0, ch = 0;
    uint32_t sr = 0;
    uint8_t cmap[16];
    uint8_t cmch = 0;
    const char *devname = NULL;
    int suspended = 0;
    uint64_t latency = 0;
    if (fp_rd_u32(&rd, &idx) < 0 || fp_rd_u32(&rd, &sink_input) < 0 ||
        fp_rd_u32(&rd, &miss) < 0 || fp_rd_u32(&rd, &maxlength) < 0 ||
        fp_rd_u32(&rd, &tlength) < 0 || fp_rd_u32(&rd, &prebuf) < 0 ||
        fp_rd_u32(&rd, &minreq) < 0 || fp_rd_ss(&rd, &fmt, &ch, &sr) < 0 ||
        fp_rd_cmap(&rd, &cmch, cmap, sizeof(cmap)) < 0 ||
        fp_rd_u32(&rd, &devidx) < 0 || fp_rd_str(&rd, &devname) < 0 ||
        fp_rd_bool(&rd, &suspended) < 0 || fp_rd_usec(&rd, &latency) < 0) {
        fp_packet_free(p);
        seterr(c, FP_ERR_PROTOCOL, "create reply");
        return -1;
    }
    fp_packet_free(p);
    *stream = idx;
    *missing = miss;
    if (chosen) {
        chosen->maxlength = maxlength;
        chosen->tlength = tlength;
        chosen->prebuf = prebuf;
        chosen->minreq = minreq;
    }
    return 0;
}

static int simple_cmd(struct fp_conn *c, uint32_t cmd, uint32_t stream,
                      int with_bool, int boolval)
{
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, cmd, tag);
    fp_buf_u32(&b, stream);
    if (with_bool)
        fp_buf_bool(&b, boolval);
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0) {
        seterr(c, FP_ERR_IO, "command send");
        return -1;
    }
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0)
        return -1;
    fp_packet_free(p);
    return 0;
}

int fp_delete_playback(struct fp_conn *c, uint32_t stream)
{
    return simple_cmd(c, FP_CMD_DELETE_PLAYBACK, stream, 0, 0);
}

int fp_drain(struct fp_conn *c, uint32_t stream)
{
    return simple_cmd(c, FP_CMD_DRAIN_PLAYBACK, stream, 0, 0);
}

int fp_flush(struct fp_conn *c, uint32_t stream)
{
    return simple_cmd(c, FP_CMD_FLUSH_PLAYBACK, stream, 0, 0);
}

int fp_cork(struct fp_conn *c, uint32_t stream, int cork)
{
    return simple_cmd(c, FP_CMD_CORK_PLAYBACK, stream, 1, cork);
}

int fp_write_memblock(struct fp_conn *c, uint32_t stream, uint64_t offset,
                      const void *data, size_t len)
{
    uint8_t h[20];
    h[0] = (uint8_t)(len >> 24);
    h[1] = (uint8_t)(len >> 16);
    h[2] = (uint8_t)(len >> 8);
    h[3] = (uint8_t)len;
    h[4] = (uint8_t)(stream >> 24);
    h[5] = (uint8_t)(stream >> 16);
    h[6] = (uint8_t)(stream >> 8);
    h[7] = (uint8_t)stream;
    h[8] = (uint8_t)(offset >> 56);
    h[9] = (uint8_t)(offset >> 48);
    h[10] = (uint8_t)(offset >> 40);
    h[11] = (uint8_t)(offset >> 32);
    h[12] = (uint8_t)(offset >> 24);
    h[13] = (uint8_t)(offset >> 16);
    h[14] = (uint8_t)(offset >> 8);
    h[15] = (uint8_t)offset;
    memset(h + 16, 0, 4); /* PA_SEEK_RELATIVE */
    if (write_all(c->fd, h, sizeof(h)) < 0)
        return -1;
    return write_all(c->fd, data, len);
}

int fp_get_latency(struct fp_conn *c, uint32_t stream, uint64_t *usec,
                   int *negative)
{
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, FP_CMD_GET_PLAYBACK_LATENCY, tag);
    fp_buf_u32(&b, stream);
    fp_buf_timeval(&b, 0, 0);
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0) {
        seterr(c, FP_ERR_IO, "latency send");
        return -1;
    }
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0)
        return -1;
    struct fp_rd rd;
    fp_rd_init(&rd, p, n);
    uint64_t u = 0, u2 = 0;
    int playing_flag = 0;
    uint32_t sec = 0, usec2 = 0;
    if (fp_rd_usec(&rd, &u) < 0 || fp_rd_usec(&rd, &u2) < 0 ||
        fp_rd_bool(&rd, &playing_flag) < 0 ||
        fp_rd_timeval(&rd, &sec, &usec2) < 0 ||
        fp_rd_timeval(&rd, &sec, &usec2) < 0) {
        fp_packet_free(p);
        seterr(c, FP_ERR_PROTOCOL, "latency reply");
        return -1;
    }
    /* write/read indices and the v13 counters are not needed here. */
    fp_packet_free(p);
    *usec = u;
    if (negative)
        *negative = 0;
    return 0;
}

int fp_set_sink_volume(struct fp_conn *c, const char *sink, uint32_t left,
                       uint32_t right)
{
    (void)sink;
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, FP_CMD_SET_SINK_VOLUME, tag);
    fp_buf_u32(&b, 0);
    fp_buf_null(&b); /* by-index: no sink name */
    uint32_t v[2] = {left, right};
    fp_buf_cvol(&b, 2, v);
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0)
        return -1;
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0)
        return -1;
    fp_packet_free(p);
    return 0;
}

int fp_set_sink_mute(struct fp_conn *c, const char *sink, int mute)
{
    (void)sink;
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, FP_CMD_SET_SINK_MUTE, tag);
    fp_buf_u32(&b, 0);
    fp_buf_null(&b); /* by-index: no sink name */
    fp_buf_bool(&b, mute);
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0)
        return -1;
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0)
        return -1;
    fp_packet_free(p);
    return 0;
}

int fp_get_server_info(struct fp_conn *c, struct fp_server_info *out)
{
    memset(out, 0, sizeof(*out));
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, FP_CMD_GET_SERVER_INFO, tag);
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0)
        return -1;
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0)
        return -1;
    struct fp_rd rd;
    fp_rd_init(&rd, p, n);
    const char *s = NULL;
#define COPYSTR(field)                                                        \
    do {                                                                      \
        if (fp_rd_str(&rd, &s) < 0) {                                         \
            fp_packet_free(p);                                                \
            seterr(c, FP_ERR_PROTOCOL, "server-info");                   \
            return -1;                                                        \
        }                                                                     \
        if (s)                                                                \
            snprintf(out->field, sizeof(out->field), "%s", s);                \
    } while (0)
    COPYSTR(server_name);
    COPYSTR(server_version);
    COPYSTR(user_name);
    COPYSTR(host_name);
    uint8_t fmt = 0, ch = 0;
    uint32_t rate = 0;
    if (fp_rd_ss(&rd, &fmt, &ch, &rate) < 0) {
        fp_packet_free(p);
        seterr(c, FP_ERR_PROTOCOL, "server-info ss");
        return -1;
    }
    out->format = fmt;
    out->channels = ch;
    out->rate = rate;
    COPYSTR(default_sink);
    COPYSTR(default_source);
    if (fp_rd_u32(&rd, &out->cookie) < 0) {
        fp_packet_free(p);
        seterr(c, FP_ERR_PROTOCOL, "server-info cookie");
        return -1;
    }
#undef COPYSTR
    fp_packet_free(p);
    return 0;
}

static int list_command(struct fp_conn *c, uint32_t cmd,
                        int (*cb)(const uint8_t *payload, size_t len, void *u),
                        void *u)
{
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, cmd, tag);
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0)
        return -1;
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0)
        return -1;
    int cr = cb ? cb(p, n, u) : 0;
    fp_packet_free(p);
    return cr < 0 ? -1 : 0;
}

int fp_get_sink_list(struct fp_conn *c,
                     int (*cb)(const uint8_t *payload, size_t len, void *u),
                     void *u)
{
    return list_command(c, FP_CMD_GET_SINK_INFO_LIST, cb, u);
}

int fp_get_source_list(struct fp_conn *c,
                       int (*cb)(const uint8_t *payload, size_t len, void *u),
                       void *u)
{
    return list_command(c, FP_CMD_GET_SOURCE_INFO_LIST, cb, u);
}

int fp_get_sink_input_list(struct fp_conn *c,
                           int (*cb)(const uint8_t *payload, size_t len,
                                     void *u),
                           void *u)
{
    return list_command(c, FP_CMD_GET_SINK_INPUT_INFO_LIST, cb, u);
}

/* --------------------------------------------------------------- record */

int fp_create_record(struct fp_conn *c, uint8_t format, uint8_t channels,
                     uint32_t rate, const uint8_t *map, const char *source,
                     uint32_t maxlength, uint32_t fragsize, uint32_t *stream,
                     uint32_t *chosen_maxlength, uint32_t *chosen_fragsize)
{
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, FP_CMD_CREATE_RECORD, tag);
    fp_buf_ss(&b, format, channels, rate);
    fp_buf_cmap(&b, channels, map);
    fp_buf_u32(&b, FP_INVALID_INDEX); /* source index */
    if (source)
        fp_buf_str(&b, source);
    else
        fp_buf_null(&b);
    fp_buf_u32(&b, maxlength);
    fp_buf_bool(&b, 0); /* corked */
    fp_buf_u32(&b, fragsize);
    for (int i = 0; i < 7; i++) /* v12 flags */
        fp_buf_bool(&b, 0);
    fp_buf_bool(&b, 0); /* peak_detect */
    fp_buf_bool(&b, 0); /* adjust_latency */
    fp_buf_proplist_start(&b);
    fp_buf_proplist_kv(&b, "media.name", "Ferrum Pulse record");
    fp_buf_proplist_end(&b);
    fp_buf_u32(&b, FP_INVALID_INDEX); /* direct_on_input */
    fp_buf_bool(&b, 0);               /* early_requests */
    fp_buf_bool(&b, 0);               /* dont_inhibit_auto_suspend */
    fp_buf_bool(&b, 0);               /* fail_on_suspend */
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0) {
        seterr(c, FP_ERR_IO, "create-record send");
        return -1;
    }
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0)
        return -1;
    struct fp_rd rd;
    fp_rd_init(&rd, p, n);
    uint32_t idx = 0, source_output = 0, maxlen = 0, frag = 0, srcidx = 0;
    uint8_t fmt = 0, ch = 0;
    uint32_t sr = 0;
    uint8_t cmap[16];
    uint8_t cmch = 0;
    const char *srcname = NULL;
    int suspended = 0;
    uint64_t latency = 0;
    if (fp_rd_u32(&rd, &idx) < 0 || fp_rd_u32(&rd, &source_output) < 0 ||
        fp_rd_u32(&rd, &maxlen) < 0 || fp_rd_u32(&rd, &frag) < 0 ||
        fp_rd_ss(&rd, &fmt, &ch, &sr) < 0 ||
        fp_rd_cmap(&rd, &cmch, cmap, sizeof(cmap)) < 0 ||
        fp_rd_u32(&rd, &srcidx) < 0 || fp_rd_str(&rd, &srcname) < 0 ||
        fp_rd_bool(&rd, &suspended) < 0 || fp_rd_usec(&rd, &latency) < 0) {
        fp_packet_free(p);
        seterr(c, FP_ERR_PROTOCOL, "create-record reply");
        return -1;
    }
    fp_packet_free(p);
    *stream = idx;
    if (chosen_maxlength)
        *chosen_maxlength = maxlen;
    if (chosen_fragsize)
        *chosen_fragsize = frag;
    return 0;
}

int fp_delete_record(struct fp_conn *c, uint32_t stream)
{
    return simple_cmd(c, FP_CMD_DELETE_RECORD, stream, 0, 0);
}

int fp_cork_record(struct fp_conn *c, uint32_t stream, int cork)
{
    return simple_cmd(c, FP_CMD_CORK_RECORD, stream, 1, cork);
}

int fp_flush_record(struct fp_conn *c, uint32_t stream)
{
    return simple_cmd(c, FP_CMD_FLUSH_RECORD, stream, 0, 0);
}

/* Receive one server memblock on a record stream.  Control packets (REQUEST /
 * UNDERFLOW / SUBSCRIBE_EVENT / STARTED) are ignored, an error packet sets the
 * connection error, and a timeout returns 0. */
int fp_recv_record(struct fp_conn *c, uint32_t stream, uint8_t **data,
                   size_t *len, int timeout_ms)
{
    struct pollfd pf = {.fd = c->fd, .events = POLLIN};
    int pr = poll(&pf, 1, timeout_ms);
    if (pr <= 0)
        return 0;
    uint8_t h[20];
    int r = read_full(c->fd, h, sizeof(h));
    if (r == 0)
        return 0;
    if (r < 0) {
        seterr(c, FP_ERR_CONNECTIONTERMINATED, "record header");
        return -1;
    }
    uint32_t plen = ((uint32_t)h[0] << 24) | ((uint32_t)h[1] << 16) |
                    ((uint32_t)h[2] << 8) | h[3];
    uint32_t channel = ((uint32_t)h[4] << 24) | ((uint32_t)h[5] << 16) |
                       ((uint32_t)h[6] << 8) | h[7];
    if (plen > FP_MAX_PACKET) {
        seterr(c, FP_ERR_INVALID, "oversized record packet");
        return -1;
    }
    uint8_t *p = malloc(plen ? plen : 1);
    if (!p) {
        seterr(c, FP_ERR_INVALID, "out of memory");
        return -1;
    }
    if (plen) {
        r = read_full(c->fd, p, plen);
        if (r <= 0) {
            free(p);
            seterr(c, FP_ERR_CONNECTIONTERMINATED, "record payload");
            return -1;
        }
    }
    if (channel != FP_INVALID_INDEX) {
        if (channel != stream) {
            free(p);
            return 0;
        }
        *data = p;
        *len = plen;
        return 1;
    }
    struct fp_rd rd;
    fp_rd_init(&rd, p, plen);
    uint32_t cmd = 0, tag = 0;
    if (fp_rd_u32(&rd, &cmd) < 0 || fp_rd_u32(&rd, &tag) < 0) {
        free(p);
        seterr(c, FP_ERR_PROTOCOL, "short record control packet");
        return -1;
    }
    if (cmd == FP_CMD_ERROR) {
        uint32_t e = FP_ERR_COMMAND;
        fp_rd_u32(&rd, &e);
        free(p);
        seterr(c, (int)e, "server error");
        return -1;
    }
    free(p);
    return 0;
}

int fp_set_source_volume(struct fp_conn *c, const char *source, uint32_t left,
                         uint32_t right)
{
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, FP_CMD_SET_SOURCE_VOLUME, tag);
    fp_buf_u32(&b, 0);
    if (source)
        fp_buf_str(&b, source);
    else
        fp_buf_null(&b);
    uint32_t v[2] = {left, right};
    fp_buf_cvol(&b, 2, v);
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0)
        return -1;
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0)
        return -1;
    fp_packet_free(p);
    return 0;
}

int fp_set_source_mute(struct fp_conn *c, const char *source, int mute)
{
    uint32_t tag = fp_new_tag(c);
    struct fp_buf b;
    fp_buf_begin(&b, FP_CMD_SET_SOURCE_MUTE, tag);
    fp_buf_u32(&b, 0);
    if (source)
        fp_buf_str(&b, source);
    else
        fp_buf_null(&b);
    fp_buf_bool(&b, mute);
    int r = fp_send(c, &b);
    fp_buf_free(&b);
    if (r < 0)
        return -1;
    uint8_t *p = NULL;
    size_t n = 0;
    if (fp_wait_reply(c, tag, &p, &n) < 0)
        return -1;
    fp_packet_free(p);
    return 0;
}
