/*
 * FerrumOS bounded libpulse-simple.so.0.
 *
 * pa_simple_* over the same native-protocol wire client.  Playback sends PCM
 * and waits for PA_COMMAND_DRAIN; recording receives server memblocks from the
 * monitor source.  Neither direction silently drops audio.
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
    int record;
    uint8_t *rec_buf;
    size_t rec_len;
    size_t rec_off;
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
    (void)stream_name;
    if (error)
        *error = PA_OK;
    if (dir != PA_STREAM_PLAYBACK && dir != PA_STREAM_RECORD) {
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
    if (dir == PA_STREAM_RECORD) {
        uint32_t maxlen = 0, frag = 0;
        uint32_t want_frag = attr && attr->fragsize != (uint32_t)-1
                                 ? attr->fragsize
                                 : (uint32_t)-1;
        if (fp_create_record(&s->conn, (uint8_t)ss->format, channels, ss->rate,
                             cmap, dev, (uint32_t)-1, want_frag, &s->stream,
                             &maxlen, &frag) < 0) {
            seterr(error, s->conn.error ? s->conn.error : PA_ERR_INVALID);
            fp_conn_close(&s->conn);
            free(s);
            return NULL;
        }
        s->record = 1;
    } else if (fp_create_playback(&s->conn, (uint8_t)ss->format, channels,
                                  ss->rate, cmap, &fa, &s->stream, &missing,
                                  NULL) < 0) {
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
    int r = s->record ? fp_flush_record(&s->conn, s->stream)
                      : fp_flush(&s->conn, s->stream);
    if (r < 0 || s->record) {
        if (s->record) {
            free(s->rec_buf);
            s->rec_buf = NULL;
            s->rec_len = 0;
            s->rec_off = 0;
        }
        if (r < 0) {
            seterr(error, s->conn.error ? s->conn.error : PA_ERR_IO);
            return -1;
        }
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
    if (error)
        *error = PA_OK;
    if (!s || !data || bytes == 0 || !s->record) {
        seterr(error, PA_ERR_INVALID);
        return -1;
    }
    uint8_t *out = data;
    size_t done = 0;
    int waited_ms = 0;
    while (done < bytes) {
        if (s->rec_off < s->rec_len) {
            size_t n = s->rec_len - s->rec_off;
            if (n > bytes - done)
                n = bytes - done;
            memcpy(out + done, s->rec_buf + s->rec_off, n);
            s->rec_off += n;
            done += n;
            continue;
        }
        free(s->rec_buf);
        s->rec_buf = NULL;
        s->rec_len = 0;
        s->rec_off = 0;
        uint8_t *p = NULL;
        size_t n = 0;
        int r = fp_recv_record(&s->conn, s->stream, &p, &n, 1000);
        if (r > 0) {
            s->rec_buf = p;
            s->rec_len = n;
            waited_ms = 0;
            continue;
        }
        if (r < 0) {
            seterr(error, s->conn.error ? s->conn.error : PA_ERR_IO);
            return -1;
        }
        waited_ms += 1000;
        if (waited_ms >= 5000) {
            seterr(error, PA_ERR_TIMEOUT);
            return -1;
        }
    }
    return 0;
}

void pa_simple_free(pa_simple *s)
{
    if (!s)
        return;
    if (s->record)
        (void)fp_delete_record(&s->conn, s->stream);
    else
        (void)fp_delete_playback(&s->conn, s->stream);
    fp_conn_close(&s->conn);
    free(s->rec_buf);
    free(s);
}
