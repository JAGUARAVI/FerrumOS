/*
 * FerrumOS bounded libpulse.so.0 subset.
 *
 * Implements the public pa_context / pa_stream / pa_mainloop / pa_operation
 * ABI for Linux-ABI programs, backed by the from-scratch native-protocol wire
 * client in wire.c.  Operations are synchronous: a get/set call completes
 * before it returns and its callback has already run.  The mainloop object is
 * present for source compatibility; it does not add an asynchronous event
 * loop.  This is a real protocol client (not a stub), but it is not the full
 * libpulse API surface and it is not used by Firefox (which uses the host
 * libpulse.so.0 proven by the QEMU gate).
 */
#include <pulse/pulseaudio.h>

#include <errno.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "wire.h"

struct pa_mainloop {
    pa_mainloop_api api;
    int quit;
};

struct pa_context {
    int ref;
    pa_mainloop_api *api;
    char *name;
    struct fp_conn conn;
    uint32_t version;
    pa_context_state_t state;
    int error;
    pa_context_notify_cb_t state_cb;
    void *state_ud;
};

struct pa_stream {
    int ref;
    pa_context *c;
    uint32_t index;
    uint32_t credits;
    uint64_t offset;
    pa_stream_state_t state;
    pa_sample_spec ss;
    pa_channel_map map;
    pa_buffer_attr attr;
    pa_stream_notify_cb_t state_cb;
    void *state_ud;
    pa_stream_request_cb_t write_cb;
    void *write_ud;
    int record;
    uint8_t *peek_buf;
    size_t peek_len;
};

struct pa_operation {
    int ref;
    pa_operation_state_t state;
};

static void *xmalloc(size_t n) { return calloc(1, n ? n : 1); }

void *pa_xmalloc(size_t size) { return xmalloc(size); }
void *pa_xmalloc0(size_t size) { return xmalloc(size); }
void *pa_xrealloc(void *p, size_t size) { return realloc(p, size); }
void pa_xfree(void *p) { free(p); }
char *pa_xstrdup(const char *s) { return s ? strdup(s) : NULL; }
char *pa_xstrndup(const char *s, size_t n) { return s ? strndup(s, n) : NULL; }

static pa_operation *op_done(void)
{
    pa_operation *o = xmalloc(sizeof(*o));
    if (!o)
        return NULL;
    o->ref = 1;
    o->state = PA_OPERATION_DONE;
    return o;
}

pa_operation *pa_operation_ref(pa_operation *o)
{
    if (o)
        o->ref++;
    return o;
}

void pa_operation_unref(pa_operation *o)
{
    if (o && --o->ref <= 0)
        free(o);
}

void pa_operation_cancel(pa_operation *o)
{
    if (o)
        o->state = PA_OPERATION_CANCELLED;
}

pa_operation_state_t pa_operation_get_state(const pa_operation *o)
{
    return o ? o->state : PA_OPERATION_DONE;
}

/* ----------------------------------------------------------------- mainloop */

static void api_quit(pa_mainloop_api *a, int retval)
{
    (void)retval;
    if (a && a->userdata)
        ((pa_mainloop *)a->userdata)->quit = 1;
}

pa_mainloop *pa_mainloop_new(void)
{
    pa_mainloop *m = xmalloc(sizeof(*m));
    if (!m)
        return NULL;
    m->api.userdata = m;
    m->api.quit = api_quit;
    return m;
}

void pa_mainloop_free(pa_mainloop *m) { free(m); }

pa_mainloop_api *pa_mainloop_get_api(pa_mainloop *m) { return m ? &m->api : NULL; }

int pa_mainloop_iterate(pa_mainloop *m, int block, int *retval)
{
    (void)m;
    (void)block;
    if (retval)
        *retval = 0;
    return 0;
}

int pa_mainloop_run(pa_mainloop *m, int *retval)
{
    (void)m;
    if (retval)
        *retval = 0;
    return 0;
}

void pa_mainloop_quit(pa_mainloop *m, int retval)
{
    (void)retval;
    if (m)
        m->quit = 1;
}

void pa_mainloop_wakeup(pa_mainloop *m) { (void)m; }

/* ------------------------------------------------------------------ context */

static void set_state(pa_context *c, pa_context_state_t st)
{
    if (c->state == st)
        return;
    c->state = st;
    if (c->state_cb)
        c->state_cb(c, c->state_ud);
}

pa_context *pa_context_new_with_proplist(pa_mainloop_api *api, const char *name,
                                         const pa_proplist *p)
{
    (void)p;
    pa_context *c = xmalloc(sizeof(*c));
    if (!c)
        return NULL;
    c->ref = 1;
    c->api = api;
    c->name = strdup(name ? name : "ferrum-pulse-client");
    c->state = PA_CONTEXT_UNCONNECTED;
    c->error = PA_OK;
    return c;
}

pa_context *pa_context_new(pa_mainloop_api *api, const char *name)
{
    return pa_context_new_with_proplist(api, name, NULL);
}

pa_context *pa_context_ref(pa_context *c)
{
    if (c)
        c->ref++;
    return c;
}

void pa_context_unref(pa_context *c)
{
    if (!c || --c->ref > 0)
        return;
    fp_conn_close(&c->conn);
    free(c->name);
    free(c);
}

void pa_context_set_state_callback(pa_context *c, pa_context_notify_cb_t cb,
                                   void *userdata)
{
    if (!c)
        return;
    c->state_cb = cb;
    c->state_ud = userdata;
}

pa_context_state_t pa_context_get_state(const pa_context *c)
{
    return c ? c->state : PA_CONTEXT_FAILED;
}

int pa_context_errno(const pa_context *c) { return c ? c->error : PA_ERR_INVALID; }

int pa_context_connect(pa_context *c, const char *server, pa_context_flags_t flags,
                       const pa_spawn_api *api)
{
    (void)flags;
    (void)api;
    if (!c)
        return -1;
    if (c->state == PA_CONTEXT_READY)
        return 0;
    set_state(c, PA_CONTEXT_CONNECTING);
    if (fp_conn_open(&c->conn, server, c->name) < 0) {
        c->error = c->conn.error ? c->conn.error : PA_ERR_CONNECTIONREFUSED;
        set_state(c, PA_CONTEXT_FAILED);
        return 0; /* asynchronous API: failure is reported through state */
    }
    c->version = c->conn.version;
    c->error = PA_OK;
    set_state(c, PA_CONTEXT_READY);
    return 0;
}

void pa_context_disconnect(pa_context *c)
{
    if (!c)
        return;
    fp_conn_close(&c->conn);
    set_state(c, PA_CONTEXT_TERMINATED);
}

uint32_t pa_context_get_protocol_version(const pa_context *c)
{
    (void)c;
    return 35;
}

uint32_t pa_context_get_server_protocol_version(const pa_context *c)
{
    return c ? c->version : 0;
}

int pa_context_is_local(const pa_context *c) { (void)c; return 1; }

int pa_context_is_pending(const pa_context *c) { (void)c; return 0; }

uint32_t pa_context_get_index(const pa_context *c) { (void)c; return 0; }

/* --------------------------------------------------------------- operations */

pa_operation *pa_context_get_server_info(pa_context *c, pa_server_info_cb_t cb,
                                         void *userdata)
{
    if (!c || c->state != PA_CONTEXT_READY)
        return NULL;
    struct fp_server_info si;
    if (fp_get_server_info(&c->conn, &si) < 0) {
        c->error = c->conn.error;
        return NULL;
    }
    pa_server_info out;
    memset(&out, 0, sizeof(out));
    out.user_name = si.user_name;
    out.host_name = si.host_name;
    out.server_version = si.server_version;
    out.server_name = si.server_name;
    out.sample_spec.format = (pa_sample_format_t)si.format;
    out.sample_spec.rate = si.rate;
    out.sample_spec.channels = si.channels;
    out.default_sink_name = si.default_sink[0] ? si.default_sink : NULL;
    out.default_source_name = si.default_source[0] ? si.default_source : NULL;
    out.cookie = si.cookie;
    out.channel_map.channels = 2;
    out.channel_map.map[0] = PA_CHANNEL_POSITION_FRONT_LEFT;
    out.channel_map.map[1] = PA_CHANNEL_POSITION_FRONT_RIGHT;
    if (cb)
        cb(c, &out, userdata);
    return op_done();
}

struct sink_parse_ctx {
    pa_context *c;
    pa_sink_info_cb_t cb;
    void *userdata;
    int count;
};

static int parse_sink_items(const uint8_t *p, size_t n, void *u)
{
    struct sink_parse_ctx *ctx = u;
    struct fp_rd r;
    fp_rd_init(&r, p, n);
    while (!fp_rd_eof(&r)) {
        pa_sink_info si;
        memset(&si, 0, sizeof(si));
        uint32_t module = 0, monitor = 0, flags = 0, state = 0, steps = 0,
                 card = 0, nports = 0;
        uint8_t ch = 0, fmt = 0;
        uint8_t map[PA_CHANNELS_MAX];
        uint8_t vch = 0;
        uint32_t vol[PA_CHANNELS_MAX];
        int mute = 0;
        const char *name = NULL, *desc = NULL, *monname = NULL, *driver = NULL;
        uint64_t latency = 0, configured = 0;
        if (fp_rd_u32(&r, &si.index) < 0 || fp_rd_str(&r, &name) < 0 ||
            fp_rd_str(&r, &desc) < 0 ||
            fp_rd_ss(&r, &fmt, &si.sample_spec.channels,
                     &si.sample_spec.rate) < 0 ||
            fp_rd_cmap(&r, &ch, map, PA_CHANNELS_MAX) < 0 ||
            fp_rd_u32(&r, &module) < 0 ||
            fp_rd_cvol(&r, &vch, vol, PA_CHANNELS_MAX) < 0 ||
            fp_rd_bool(&r, &mute) < 0 || fp_rd_u32(&r, &monitor) < 0 ||
            fp_rd_str(&r, &monname) < 0 || fp_rd_usec(&r, &latency) < 0 ||
            fp_rd_str(&r, &driver) < 0 || fp_rd_u32(&r, &flags) < 0 ||
            fp_rd_skip_proplist(&r) < 0 || fp_rd_usec(&r, &configured) < 0)
            return -1;
        /* base volume ('V' + u32) */
        if (r.pos >= r.len || r.p[r.pos] != 'V')
            return -1;
        r.pos += 5;
        if (fp_rd_u32(&r, &state) < 0 || fp_rd_u32(&r, &steps) < 0 ||
            fp_rd_u32(&r, &card) < 0 || fp_rd_u32(&r, &nports) < 0)
            return -1;
        for (uint32_t i = 0; i < nports; i++) {
            const char *pn = NULL, *pd = NULL;
            uint32_t prio = 0;
            if (fp_rd_str(&r, &pn) < 0 || fp_rd_str(&r, &pd) < 0 ||
                fp_rd_u32(&r, &prio) < 0)
                return -1;
        }
        const char *active = NULL;
        if (fp_rd_str(&r, &active) < 0)
            return -1;
        si.sample_spec.format = (pa_sample_format_t)fmt;
        si.name = name;
        si.description = desc;
        si.owner_module = module;
        si.mute = mute;
        si.monitor_source = monitor;
        si.monitor_source_name = monname;
        si.latency = latency;
        si.driver = driver;
        si.flags = (pa_sink_flags_t)flags;
        si.proplist = NULL;
        si.configured_latency = configured;
        si.base_volume = PA_VOLUME_NORM;
        si.state = (pa_sink_state_t)state;
        si.n_volume_steps = steps;
        si.card = card;
        si.n_ports = nports;
        si.ports = NULL;
        si.active_port = NULL;
        si.n_formats = 0;
        si.formats = NULL;
        si.channel_map.channels = ch;
        for (uint8_t i = 0; i < ch && i < PA_CHANNELS_MAX; i++)
            si.channel_map.map[i] = (pa_channel_position_t)map[i];
        si.volume.channels = vch;
        for (uint8_t i = 0; i < vch && i < PA_CHANNELS_MAX; i++)
            si.volume.values[i] = vol[i];
        if (ctx->cb)
            ctx->cb(ctx->c, &si, 0, ctx->userdata);
        ctx->count++;
    }
    return 0;
}

pa_operation *pa_context_get_sink_info_list(pa_context *c, pa_sink_info_cb_t cb,
                                            void *userdata)
{
    if (!c || c->state != PA_CONTEXT_READY)
        return NULL;
    struct sink_parse_ctx ctx = {c, cb, userdata, 0};
    if (fp_get_sink_list(&c->conn, parse_sink_items, &ctx) < 0) {
        c->error = c->conn.error;
        return NULL;
    }
    if (cb)
        cb(c, NULL, 1, userdata);
    return op_done();
}

struct source_parse_ctx {
    pa_context *c;
    pa_source_info_cb_t cb;
    void *userdata;
    int count;
};

static int parse_source_items(const uint8_t *p, size_t n, void *u)
{
    struct source_parse_ctx *ctx = u;
    struct fp_rd r;
    fp_rd_init(&r, p, n);
    while (!fp_rd_eof(&r)) {
        pa_source_info si;
        memset(&si, 0, sizeof(si));
        uint32_t module = 0, monitor = 0, flags = 0, state = 0, steps = 0,
                 card = 0, nports = 0;
        uint8_t ch = 0, fmt = 0;
        uint8_t map[PA_CHANNELS_MAX];
        uint8_t vch = 0;
        uint32_t vol[PA_CHANNELS_MAX];
        int mute = 0;
        const char *name = NULL, *desc = NULL, *monname = NULL, *driver = NULL;
        uint64_t latency = 0, configured = 0;
        if (fp_rd_u32(&r, &si.index) < 0 || fp_rd_str(&r, &name) < 0 ||
            fp_rd_str(&r, &desc) < 0 ||
            fp_rd_ss(&r, &fmt, &si.sample_spec.channels,
                     &si.sample_spec.rate) < 0 ||
            fp_rd_cmap(&r, &ch, map, PA_CHANNELS_MAX) < 0 ||
            fp_rd_u32(&r, &module) < 0 ||
            fp_rd_cvol(&r, &vch, vol, PA_CHANNELS_MAX) < 0 ||
            fp_rd_bool(&r, &mute) < 0 || fp_rd_u32(&r, &monitor) < 0 ||
            fp_rd_str(&r, &monname) < 0 || fp_rd_usec(&r, &latency) < 0 ||
            fp_rd_str(&r, &driver) < 0 || fp_rd_u32(&r, &flags) < 0 ||
            fp_rd_skip_proplist(&r) < 0 || fp_rd_usec(&r, &configured) < 0)
            return -1;
        if (r.pos >= r.len || r.p[r.pos] != 'V')
            return -1;
        r.pos += 5;
        if (fp_rd_u32(&r, &state) < 0 || fp_rd_u32(&r, &steps) < 0 ||
            fp_rd_u32(&r, &card) < 0 || fp_rd_u32(&r, &nports) < 0)
            return -1;
        for (uint32_t i = 0; i < nports; i++) {
            const char *pn = NULL, *pd = NULL;
            uint32_t prio = 0;
            if (fp_rd_str(&r, &pn) < 0 || fp_rd_str(&r, &pd) < 0 ||
                fp_rd_u32(&r, &prio) < 0)
                return -1;
        }
        const char *active = NULL;
        if (fp_rd_str(&r, &active) < 0)
            return -1;
        si.sample_spec.format = (pa_sample_format_t)fmt;
        si.name = name;
        si.description = desc;
        si.owner_module = module;
        si.mute = mute;
        si.monitor_of_sink = monitor;
        si.monitor_of_sink_name = monname;
        si.latency = latency;
        si.driver = driver;
        si.flags = (pa_source_flags_t)flags;
        si.proplist = NULL;
        si.configured_latency = configured;
        si.base_volume = PA_VOLUME_NORM;
        si.state = (pa_source_state_t)state;
        si.n_volume_steps = steps;
        si.card = card;
        si.n_ports = nports;
        si.ports = NULL;
        si.active_port = NULL;
        si.n_formats = 0;
        si.formats = NULL;
        si.channel_map.channels = ch;
        for (uint8_t i = 0; i < ch && i < PA_CHANNELS_MAX; i++)
            si.channel_map.map[i] = (pa_channel_position_t)map[i];
        si.volume.channels = vch;
        for (uint8_t i = 0; i < vch && i < PA_CHANNELS_MAX; i++)
            si.volume.values[i] = vol[i];
        if (ctx->cb)
            ctx->cb(ctx->c, &si, 0, ctx->userdata);
        ctx->count++;
    }
    return 0;
}

pa_operation *pa_context_get_source_info_list(pa_context *c,
                                              pa_source_info_cb_t cb,
                                              void *userdata)
{
    if (!c || c->state != PA_CONTEXT_READY)
        return NULL;
    struct source_parse_ctx ctx = {c, cb, userdata, 0};
    if (fp_get_source_list(&c->conn, parse_source_items, &ctx) < 0) {
        c->error = c->conn.error;
        return NULL;
    }
    if (cb)
        cb(c, NULL, 1, userdata);
    return op_done();
}

pa_operation *pa_context_set_source_volume_by_name(pa_context *c,
                                                    const char *name,
                                                    const pa_cvolume *volume,
                                                    pa_context_success_cb_t cb,
                                                    void *userdata)
{
    if (!c || c->state != PA_CONTEXT_READY || !volume)
        return NULL;
    uint32_t l = volume->channels > 0 ? volume->values[0] : PA_VOLUME_NORM;
    uint32_t r = volume->channels > 1 ? volume->values[1] : l;
    int ok = fp_set_source_volume(&c->conn, name, l, r) == 0;
    if (!ok)
        c->error = c->conn.error;
    if (cb)
        cb(c, ok, userdata);
    return op_done();
}

pa_operation *pa_context_set_source_mute_by_name(pa_context *c,
                                                  const char *name, int mute,
                                                  pa_context_success_cb_t cb,
                                                  void *userdata)
{
    if (!c || c->state != PA_CONTEXT_READY)
        return NULL;
    int ok = fp_set_source_mute(&c->conn, name, mute) == 0;
    if (!ok)
        c->error = c->conn.error;
    if (cb)
        cb(c, ok, userdata);
    return op_done();
}

pa_operation *pa_context_set_sink_volume_by_name(pa_context *c, const char *name,
                                                 const pa_cvolume *volume,
                                                 pa_context_success_cb_t cb,
                                                 void *userdata)
{
    if (!c || c->state != PA_CONTEXT_READY || !volume)
        return NULL;
    uint32_t l = volume->channels > 0 ? volume->values[0] : PA_VOLUME_NORM;
    uint32_t r = volume->channels > 1 ? volume->values[1] : l;
    int ok = fp_set_sink_volume(&c->conn, name, l, r) == 0;
    if (!ok)
        c->error = c->conn.error;
    if (cb)
        cb(c, ok, userdata);
    return op_done();
}

pa_operation *pa_context_set_sink_mute_by_name(pa_context *c, const char *name,
                                               int mute,
                                               pa_context_success_cb_t cb,
                                               void *userdata)
{
    if (!c || c->state != PA_CONTEXT_READY)
        return NULL;
    int ok = fp_set_sink_mute(&c->conn, name, mute) == 0;
    if (!ok)
        c->error = c->conn.error;
    if (cb)
        cb(c, ok, userdata);
    return op_done();
}

/* ------------------------------------------------------------------- stream */

static void stream_state(pa_stream *s, pa_stream_state_t st)
{
    if (s->state == st)
        return;
    s->state = st;
    if (s->state_cb)
        s->state_cb(s, s->state_ud);
}

pa_stream *pa_stream_new_with_proplist(pa_context *c, const char *name,
                                       const pa_sample_spec *ss,
                                       const pa_channel_map *map,
                                       pa_proplist *p)
{
    (void)name;
    (void)p;
    if (!c || !ss)
        return NULL;
    pa_stream *s = xmalloc(sizeof(*s));
    if (!s)
        return NULL;
    s->ref = 1;
    s->c = c;
    s->ss = *ss;
    if (map)
        s->map = *map;
    else {
        s->map.channels = ss->channels;
        for (uint8_t i = 0; i < ss->channels && i < PA_CHANNELS_MAX; i++)
            s->map.map[i] = i == 0 ? PA_CHANNEL_POSITION_MONO
                                   : (i == 1 ? PA_CHANNEL_POSITION_FRONT_RIGHT
                                             : PA_CHANNEL_POSITION_AUX0);
    }
    s->state = PA_STREAM_UNCONNECTED;
    return s;
}

pa_stream *pa_stream_new(pa_context *c, const char *name,
                         const pa_sample_spec *ss, const pa_channel_map *map)
{
    return pa_stream_new_with_proplist(c, name, ss, map, NULL);
}

pa_stream *pa_stream_ref(pa_stream *s)
{
    if (s)
        s->ref++;
    return s;
}

void pa_stream_unref(pa_stream *s)
{
    if (s && --s->ref <= 0) {
        free(s->peek_buf);
        free(s);
    }
}

void pa_stream_set_state_callback(pa_stream *s, pa_stream_notify_cb_t cb,
                                  void *userdata)
{
    if (!s)
        return;
    s->state_cb = cb;
    s->state_ud = userdata;
}

void pa_stream_set_write_callback(pa_stream *s, pa_stream_request_cb_t cb,
                                  void *userdata)
{
    if (!s)
        return;
    s->write_cb = cb;
    s->write_ud = userdata;
}

int pa_stream_connect_playback(pa_stream *s, const char *dev,
                               const pa_buffer_attr *attr,
                               pa_stream_flags_t flags,
                               const pa_cvolume *volume, pa_stream *sync)
{
    (void)dev;
    (void)flags;
    (void)volume;
    (void)sync;
    if (!s || !s->c || s->c->state != PA_CONTEXT_READY)
        return -1;
    struct fp_attr fa;
    memset(&fa, 0, sizeof(fa));
    if (attr) {
        fa.maxlength = attr->maxlength;
        fa.tlength = attr->tlength;
        fa.prebuf = attr->prebuf;
        fa.minreq = attr->minreq;
    }
    uint8_t map[PA_CHANNELS_MAX];
    for (uint8_t i = 0; i < s->map.channels && i < PA_CHANNELS_MAX; i++)
        map[i] = (uint8_t)s->map.map[i];
    uint32_t missing = 0;
    struct fp_attr chosen;
    if (fp_create_playback(&s->c->conn, (uint8_t)s->ss.format,
                           s->ss.channels, s->ss.rate, map, &fa, &s->index,
                           &missing, &chosen) < 0) {
        s->c->error = s->c->conn.error;
        stream_state(s, PA_STREAM_FAILED);
        return -1;
    }
    s->credits = missing;
    s->offset = 0;
    s->attr.maxlength = chosen.maxlength;
    s->attr.tlength = chosen.tlength;
    s->attr.prebuf = chosen.prebuf;
    s->attr.minreq = chosen.minreq;
    s->attr.fragsize = (uint32_t)-1;
    stream_state(s, PA_STREAM_READY);
    return 0;
}

int pa_stream_connect_record(pa_stream *s, const char *dev,
                             const pa_buffer_attr *attr,
                             pa_stream_flags_t flags)
{
    (void)flags;
    if (!s || !s->c || s->c->state != PA_CONTEXT_READY)
        return -1;
    uint8_t map[PA_CHANNELS_MAX];
    for (uint8_t i = 0; i < s->map.channels && i < PA_CHANNELS_MAX; i++)
        map[i] = (uint8_t)s->map.map[i];
    uint32_t want_frag = attr && attr->fragsize != (uint32_t)-1
                             ? attr->fragsize
                             : (uint32_t)-1;
    uint32_t maxlen = 0, frag = 0;
    if (fp_create_record(&s->c->conn, (uint8_t)s->ss.format, s->ss.channels,
                         s->ss.rate, map, dev, (uint32_t)-1, want_frag,
                         &s->index, &maxlen, &frag) < 0) {
        s->c->error = s->c->conn.error;
        stream_state(s, PA_STREAM_FAILED);
        return -1;
    }
    s->record = 1;
    s->attr.maxlength = maxlen;
    s->attr.fragsize = frag;
    s->attr.tlength = (uint32_t)-1;
    s->attr.prebuf = (uint32_t)-1;
    s->attr.minreq = (uint32_t)-1;
    stream_state(s, PA_STREAM_READY);
    return 0;
}

int pa_stream_peek(pa_stream *s, const void **data, size_t *nbytes)
{
    if (!s || !data || !nbytes)
        return -1;
    *data = NULL;
    *nbytes = 0;
    if (s->peek_buf) {
        *data = s->peek_buf;
        *nbytes = s->peek_len;
        return 0;
    }
    if (!s->record || s->state != PA_STREAM_READY)
        return -1;
    uint8_t *p = NULL;
    size_t n = 0;
    int r = fp_recv_record(&s->c->conn, s->index, &p, &n, 1000);
    if (r < 0) {
        s->c->error = s->c->conn.error;
        return -1;
    }
    if (r == 0)
        return 0;
    s->peek_buf = p;
    s->peek_len = n;
    *data = p;
    *nbytes = n;
    return 0;
}

int pa_stream_drop(pa_stream *s)
{
    if (!s)
        return -1;
    free(s->peek_buf);
    s->peek_buf = NULL;
    s->peek_len = 0;
    return 0;
}

size_t pa_stream_readable_size(const pa_stream *s)
{
    if (!s || !s->record)
        return (size_t)-1;
    return 0; /* caller peeks; the synchronous subset does not prebuffer */
}

int pa_stream_write(pa_stream *s, const void *data, size_t nbytes,
                    pa_free_cb_t free_cb, int64_t offset,
                    pa_seek_mode_t seek)
{
    (void)free_cb;
    (void)seek;
    if (!s || s->state != PA_STREAM_READY || !data || nbytes == 0)
        return -1;
    if (fp_write_memblock(&s->c->conn, s->index, s->offset + (uint64_t)offset,
                          data, nbytes) < 0) {
        s->c->error = s->c->conn.error;
        return -1;
    }
    s->offset += nbytes;
    if (s->credits >= nbytes)
        s->credits -= (uint32_t)nbytes;
    else
        s->credits = 0;
    return 0;
}

size_t pa_stream_writable_size(const pa_stream *s)
{
    if (!s || s->state != PA_STREAM_READY)
        return (size_t)-1;
    pa_stream *m = (pa_stream *)s;
    m->credits += fp_poll_credits(&m->c->conn, m->index, 0);
    return m->credits;
}

pa_operation *pa_stream_drain(pa_stream *s, pa_stream_success_cb_t cb,
                              void *userdata)
{
    if (!s || s->state != PA_STREAM_READY)
        return NULL;
    int ok = fp_drain(&s->c->conn, s->index) == 0;
    if (!ok)
        s->c->error = s->c->conn.error;
    if (cb)
        cb(s, ok, userdata);
    return op_done();
}

pa_operation *pa_stream_flush(pa_stream *s, pa_stream_success_cb_t cb,
                              void *userdata)
{
    if (!s || s->state != PA_STREAM_READY)
        return NULL;
    int ok = fp_flush(&s->c->conn, s->index) == 0;
    if (!ok)
        s->c->error = s->c->conn.error;
    if (cb)
        cb(s, ok, userdata);
    return op_done();
}

int pa_stream_disconnect(pa_stream *s)
{
    if (!s || s->state != PA_STREAM_READY)
        return -1;
    int ok = (s->record ? fp_delete_record(&s->c->conn, s->index)
                        : fp_delete_playback(&s->c->conn, s->index)) == 0;
    if (!ok)
        s->c->error = s->c->conn.error;
    stream_state(s, PA_STREAM_TERMINATED);
    return ok ? 0 : -1;
}

pa_stream_state_t pa_stream_get_state(const pa_stream *s)
{
    return s ? s->state : PA_STREAM_FAILED;
}

const pa_sample_spec *pa_stream_get_sample_spec(pa_stream *s)
{
    return s ? &s->ss : NULL;
}

const pa_channel_map *pa_stream_get_channel_map(pa_stream *s)
{
    return s ? &s->map : NULL;
}

const pa_buffer_attr *pa_stream_get_buffer_attr(pa_stream *s)
{
    return s ? &s->attr : NULL;
}

const char *pa_stream_get_device_name(const pa_stream *s)
{
    (void)s;
    return "ferrum_hda";
}

uint32_t pa_stream_get_device_index(const pa_stream *s)
{
    (void)s;
    return 0;
}

int pa_stream_is_suspended(const pa_stream *s)
{
    (void)s;
    return 0;
}

int pa_stream_is_corked(const pa_stream *s) { (void)s; return 0; }

pa_context *pa_stream_get_context(const pa_stream *s)
{
    return s ? s->c : NULL;
}

int pa_stream_get_latency(pa_stream *s, pa_usec_t *usec, int *negative)
{
    if (!s || !usec)
        return -1;
    if (s->record) {
        /* The bounded in-tree client does not issue GET_RECORD_LATENCY; the
         * server-side monitor latency is reported as the configured 20 ms. */
        *usec = 20000;
        if (negative)
            *negative = 0;
        return 0;
    }
    uint64_t u = 0;
    int neg = 0;
    if (fp_get_latency(&s->c->conn, s->index, &u, &neg) < 0) {
        s->c->error = s->c->conn.error;
        return -1;
    }
    *usec = (pa_usec_t)u;
    if (negative)
        *negative = neg;
    return 0;
}

int pa_stream_get_time(pa_stream *s, pa_usec_t *usec)
{
    if (!s || !usec)
        return -1;
    *usec = (pa_usec_t)(s->offset * 1000000ull /
                        ((uint64_t)s->ss.rate * pa_frame_size(&s->ss)));
    return 0;
}

/* --------------------------------------------------------------- utilities */

const char *pa_strerror(int error)
{
    switch (error) {
    case PA_OK: return "OK";
    case PA_ERR_ACCESS: return "Access denied";
    case PA_ERR_COMMAND: return "Unknown command";
    case PA_ERR_INVALID: return "Invalid argument";
    case PA_ERR_EXIST: return "Entity exists";
    case PA_ERR_NOENTITY: return "No such entity";
    case PA_ERR_CONNECTIONREFUSED: return "Connection refused";
    case PA_ERR_PROTOCOL: return "Protocol error";
    case PA_ERR_TIMEOUT: return "Timeout";
    case PA_ERR_AUTHKEY: return "No authentication key";
    case PA_ERR_INTERNAL: return "Internal error";
    case PA_ERR_CONNECTIONTERMINATED: return "Connection terminated";
    case PA_ERR_VERSION: return "Incompatible protocol version";
    case PA_ERR_NOTSUPPORTED: return "Operation not supported";
    case PA_ERR_IO: return "I/O error";
    case PA_ERR_BUSY: return "Device or resource busy";
    default: return "Unknown error";
    }
}

const char *pa_get_library_version(void) { return "16.1-ferrum"; }

pa_usec_t pa_rtclock_now(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) < 0)
        return 0;
    return (pa_usec_t)ts.tv_sec * 1000000ull + (pa_usec_t)ts.tv_nsec / 1000;
}

size_t pa_frame_size(const pa_sample_spec *ss)
{
    if (!ss)
        return 0;
    size_t bps = 0;
    switch (ss->format) {
    case PA_SAMPLE_U8: bps = 1; break;
    case PA_SAMPLE_S16LE:
    case PA_SAMPLE_S16BE: bps = 2; break;
    case PA_SAMPLE_S24LE:
    case PA_SAMPLE_S24BE: bps = 3; break;
    case PA_SAMPLE_S32LE:
    case PA_SAMPLE_S32BE:
    case PA_SAMPLE_FLOAT32LE:
    case PA_SAMPLE_FLOAT32BE: bps = 4; break;
    default: bps = 2; break;
    }
    return bps * ss->channels;
}

int pa_sample_spec_valid(const pa_sample_spec *ss)
{
    return ss && ss->rate > 0 && ss->rate <= 192000 && ss->channels > 0 &&
           ss->channels <= PA_CHANNELS_MAX;
}

pa_channel_map *pa_channel_map_init_stereo(pa_channel_map *m)
{
    if (!m)
        return NULL;
    m->channels = 2;
    m->map[0] = PA_CHANNEL_POSITION_FRONT_LEFT;
    m->map[1] = PA_CHANNEL_POSITION_FRONT_RIGHT;
    return m;
}

int pa_cvolume_valid(const pa_cvolume *v)
{
    return v && v->channels > 0 && v->channels <= PA_CHANNELS_MAX;
}

pa_cvolume *pa_cvolume_set(pa_cvolume *v, unsigned channels, pa_volume_t vol)
{
    if (!v)
        return NULL;
    if (channels > PA_CHANNELS_MAX)
        channels = PA_CHANNELS_MAX;
    v->channels = (uint8_t)channels;
    for (unsigned i = 0; i < channels; i++)
        v->values[i] = vol;
    return v;
}

pa_usec_t pa_bytes_to_usec(uint64_t length, const pa_sample_spec *ss)
{
    size_t fs = pa_frame_size(ss);
    if (!fs || !ss->rate)
        return 0;
    return (pa_usec_t)(length * 1000000ull / ((uint64_t)fs * ss->rate));
}

size_t pa_usec_to_bytes(pa_usec_t usec, const pa_sample_spec *ss)
{
    size_t fs = pa_frame_size(ss);
    if (!fs || !ss->rate)
        return 0;
    return (size_t)(usec * (uint64_t)fs * ss->rate / 1000000ull);
}
