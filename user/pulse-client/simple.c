/*
 * FerrumOS bounded libpulse-simple.so.0.
 *
 * pa_simple_* over the same native-protocol wire client.  Playback only:
 * pa_simple_read() reports PA_ERR_NOTSUPPORTED because the HDA path has no
 * capture node.  The library really sends PCM to the server and really waits
 * for PA_COMMAND_DRAIN; it does not silently drop audio.
 */
#include <pulse/simple.h>

#include <stdlib.h>
#include <string.h>

#include "wire.h"

struct pa_simple {
    struct fp_conn conn;
    uint32_t stream;
    uint32_t credits;
    uint64_t offset;
    pa_sample_spec ss;
};

static void seterr(int *error, int code)
{
    if (error)
        *error = code;
}

pa_simple *pa_simple_new(const char *server, const char *name,
                         pa_stream_direction_t dir, const char *dev,
                         const char *stream_name, const pa_sample_spec *ss,
                         const pa_channel_map *map, const pa_buffer_attr *attr,
                         int *error)
{
    (void)dev;
    (void)stream_name;
    if (error)
        *error = PA_OK;
    if (dir != PA_STREAM_PLAYBACK) {
        seterr(error, PA_ERR_NOTSUPPORTED);
        return NULL;
    }
    if (!ss || ss->rate == 0 || ss->channels == 0 ||
        ss->channels > PA_CHANNELS_MAX) {
        seterr(error, PA_ERR_INVALID);
        return NULL;
    }
    pa_simple *s = calloc(1, sizeof(*s));
    if (!s) {
        seterr(error, PA_ERR_INVALID);
        return NULL;
    }
    if (fp_conn_open(&s->conn, server, name ? name : "ferrum-pa-simple") < 0) {
        seterr(error, s->conn.error ? s->conn.error : PA_ERR_CONNECTIONREFUSED);
        free(s);
        return NULL;
    }
    s->ss = *ss;
    uint8_t cmap[PA_CHANNELS_MAX];
    uint8_t channels = ss->channels;
    if (map && map->channels == channels) {
        for (uint8_t i = 0; i < channels; i++)
            cmap[i] = (uint8_t)map->map[i];
    } else {
        for (uint8_t i = 0; i < channels; i++)
            cmap[i] = i == 0 ? PA_CHANNEL_POSITION_MONO
                             : (i == 1 ? PA_CHANNEL_POSITION_FRONT_RIGHT
                                       : PA_CHANNEL_POSITION_AUX0);
    }
    struct fp_attr fa;
    memset(&fa, 0, sizeof(fa));
    if (attr) {
        fa.maxlength = attr->maxlength;
        fa.tlength = attr->tlength;
        fa.prebuf = attr->prebuf;
        fa.minreq = attr->minreq;
    }
    uint32_t missing = 0;
    if (fp_create_playback(&s->conn, (uint8_t)ss->format, channels, ss->rate,
                           cmap, &fa, &s->stream, &missing, NULL) < 0) {
        seterr(error, s->conn.error ? s->conn.error : PA_ERR_INVALID);
        fp_conn_close(&s->conn);
        free(s);
        return NULL;
    }
    s->credits = missing;
    return s;
}

int pa_simple_write(pa_simple *s, const void *data, size_t bytes, int *error)
{
    if (error)
        *error = PA_OK;
    if (!s || !data || bytes == 0) {
        seterr(error, PA_ERR_INVALID);
        return -1;
    }
    const uint8_t *p = data;
    while (bytes > 0) {
        if (s->credits == 0)
            s->credits += fp_poll_credits(&s->conn, s->stream, 1000);
        if (s->credits == 0)
            continue;
        size_t n = bytes;
        if (n > s->credits)
            n = s->credits;
        if (fp_write_memblock(&s->conn, s->stream, s->offset, p, n) < 0) {
            seterr(error, s->conn.error ? s->conn.error : PA_ERR_IO);
            return -1;
        }
        s->offset += n;
        s->credits -= (uint32_t)n;
        p += n;
        bytes -= n;
    }
    return 0;
}

int pa_simple_drain(pa_simple *s, int *error)
{
    if (error)
        *error = PA_OK;
    if (!s) {
        seterr(error, PA_ERR_INVALID);
        return -1;
    }
    if (fp_drain(&s->conn, s->stream) < 0) {
        seterr(error, s->conn.error ? s->conn.error : PA_ERR_IO);
        return -1;
    }
    return 0;
}

int pa_simple_flush(pa_simple *s, int *error)
{
    if (error)
        *error = PA_OK;
    if (!s) {
        seterr(error, PA_ERR_INVALID);
        return -1;
    }
    if (fp_flush(&s->conn, s->stream) < 0) {
        seterr(error, s->conn.error ? s->conn.error : PA_ERR_IO);
        return -1;
    }
    return 0;
}

pa_usec_t pa_simple_get_latency(pa_simple *s, int *error)
{
    if (error)
        *error = PA_OK;
    if (!s) {
        seterr(error, PA_ERR_INVALID);
        return 0;
    }
    uint64_t usec = 0;
    int neg = 0;
    if (fp_get_latency(&s->conn, s->stream, &usec, &neg) < 0) {
        seterr(error, s->conn.error ? s->conn.error : PA_ERR_IO);
        return 0;
    }
    return (pa_usec_t)usec;
}

int pa_simple_read(pa_simple *s, void *data, size_t bytes, int *error)
{
    (void)s;
    (void)data;
    (void)bytes;
    seterr(error, PA_ERR_NOTSUPPORTED);
    return -1;
}

void pa_simple_free(pa_simple *s)
{
    if (!s)
        return;
    (void)fp_delete_playback(&s->conn, s->stream);
    fp_conn_close(&s->conn);
    free(s);
}
