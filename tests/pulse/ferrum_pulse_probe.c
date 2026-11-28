/*
 * FerrumOS in-tree libpulse.so.0 / libpulse-simple.so.0 ABI probe.
 *
 * Linked against build/pulse-client/libpulse.so.0 (not the host libpulse) and
 * run through the Linux ABI.  It exercises the bounded context/server/sink,
 * async pa_stream playback with REQUEST credits, pa_simple playback, and the
 * honest capture refusal.  The host libpulse probe is the full-ABI oracle;
 * this one proves the in-tree library is a real protocol client.
 */
#include <pulse/pulseaudio.h>
#include <pulse/simple.h>

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define DEFAULT_SERVER "unix:/tmp/pulse/native"
static const char *server = DEFAULT_SERVER;

static int16_t tone(uint64_t phase, int amp)
{
    static const int sine[64] = {
        0, 1176, 2341, 3483, 4592, 5657, 6667, 7613, 8485, 9276, 9978,
        10583, 11087, 11483, 11769, 11942, 12000, 11942, 11769, 11483,
        11087, 10583, 9978, 9276, 8485, 7613, 6667, 5657, 4592, 3483,
        2341, 1176, 0, -1176, -2341, -3483, -4592, -5657, -6667, -7613,
        -8485, -9276, -9978, -10583, -11087, -11483, -11769, -11942,
        -12000, -11942, -11769, -11483, -11087, -10583, -9978, -9276,
        -8485, -7613, -6667, -5657, -4592, -3483, -2341, -1176,
    };
    int idx = (phase >> 26) & 63;
    int sub = (int)((phase & 0x03ffffff) << 6);
    int a = sine[idx];
    int b = sine[(idx + 1) & 63];
    int raw = a + (int)(((int64_t)(b - a) * sub) >> 32);
    long v = (long)raw * amp / 12000;
    if (v < -32768) v = -32768;
    if (v > 32767) v = 32767;
    return (int16_t)v;
}

static void state_cb(pa_context *c, void *u)
{
    (void)c;
    (void)u;
}

static int server_info_seen;
static void server_info_cb(pa_context *c, const pa_server_info *i, void *u)
{
    (void)c;
    (void)u;
    if (!i)
        return;
    server_info_seen = 1;
    printf("FERRUM-PULSE-INFO name=%s version=%s rate=%u ch=%u sink=%s\n",
           i->server_name ? i->server_name : "?",
           i->server_version ? i->server_version : "?",
           i->sample_spec.rate, i->sample_spec.channels,
           i->default_sink_name ? i->default_sink_name : "?");
}

static int sink_seen;
static void sink_info_cb(pa_context *c, const pa_sink_info *i, int eol, void *u)
{
    (void)c;
    (void)u;
    if (eol || !i)
        return;
    sink_seen++;
    printf("FERRUM-PULSE-SINK index=%u name=%s rate=%u ch=%u vol=%u mute=%d\n",
           i->index, i->name ? i->name : "?", i->sample_spec.rate,
           i->sample_spec.channels, i->volume.values[0], i->mute);
}

static int play_async(int hz, int ms)
{
    pa_mainloop *m = pa_mainloop_new();
    if (!m)
        return 0;
    pa_context *c = pa_context_new(pa_mainloop_get_api(m), "ferrum-pulse-probe");
    if (!c) {
        pa_mainloop_free(m);
        return 0;
    }
    pa_context_set_state_callback(c, state_cb, NULL);
    if (pa_context_connect(c, server, PA_CONTEXT_NOAUTOSPAWN, NULL) < 0 ||
        pa_context_get_state(c) != PA_CONTEXT_READY) {
        printf("FERRUM-PULSE-CONNECT-FAIL err=%d\n", pa_context_errno(c));
        pa_context_unref(c);
        pa_mainloop_free(m);
        return 0;
    }
    pa_operation *o = pa_context_get_server_info(c, server_info_cb, NULL);
    if (o)
        pa_operation_unref(o);
    o = pa_context_get_sink_info_list(c, sink_info_cb, NULL);
    if (o)
        pa_operation_unref(o);

    pa_sample_spec ss;
    ss.format = PA_SAMPLE_S16LE;
    ss.rate = 48000;
    ss.channels = 2;
    pa_channel_map map;
    pa_channel_map_init_stereo(&map);
    pa_stream *s = pa_stream_new(c, "ferrum-async", &ss, &map);
    if (!s) {
        pa_context_disconnect(c);
        pa_context_unref(c);
        pa_mainloop_free(m);
        return 0;
    }
    pa_buffer_attr attr;
    memset(&attr, 0xff, sizeof(attr));
    attr.maxlength = (uint32_t)-1;
    attr.tlength = 32768;
    attr.prebuf = 0;
    attr.minreq = 1024;
    attr.fragsize = (uint32_t)-1;
    if (pa_stream_connect_playback(s, NULL, &attr, 0, NULL, NULL) < 0 ||
        pa_stream_get_state(s) != PA_STREAM_READY) {
        printf("FERRUM-PULSE-STREAM-FAIL err=%d\n", pa_context_errno(c));
        pa_stream_unref(s);
        pa_context_disconnect(c);
        pa_context_unref(c);
        pa_mainloop_free(m);
        return 0;
    }
    uint64_t total = (uint64_t)48000 * ms / 1000;
    uint64_t written = 0, phase = 0;
    uint64_t step = ((uint64_t)hz << 32) / 48000;
    int16_t buf[1024 * 2];
    printf("FERRUM-PULSE-ASYNC-START hz=%d total=%llu\n", hz,
           (unsigned long long)total);
    int spins = 0;
    while (written < total) {
        size_t w = pa_stream_writable_size(s);
        if (w == (size_t)-1) {
            printf("FERRUM-PULSE-WRITABLE-FAIL err=%d\n", pa_context_errno(c));
            break;
        }
        if (w == 0) {
            if (++spins < 5)
                printf("FERRUM-PULSE-ASYNC-WAIT written=%llu\n",
                       (unsigned long long)written);
            usleep(1000);
            continue;
        }
        size_t frames = w / 4;
        if (frames > 1024)
            frames = 1024;
        if (frames > total - written)
            frames = (size_t)(total - written);
        for (size_t i = 0; i < frames; i++) {
            int16_t v = tone(phase, 12000);
            phase += step;
            buf[i * 2] = v;
            buf[i * 2 + 1] = v;
        }
        if (pa_stream_write(s, buf, frames * 4, NULL, 0, PA_SEEK_RELATIVE) < 0) {
            printf("FERRUM-PULSE-WRITE-FAIL err=%d\n", pa_context_errno(c));
            break;
        }
        written += frames;
        if (written <= 4096)
            printf("FERRUM-PULSE-ASYNC-WROTE written=%llu w=%zu\n",
                   (unsigned long long)written, w);
    }
    o = pa_stream_drain(s, NULL, NULL);
    if (o)
        pa_operation_unref(o);
    printf("FERRUM-PULSE-ASYNC-OK frames=%llu\n", (unsigned long long)written);
    pa_stream_disconnect(s);
    pa_stream_unref(s);
    pa_context_disconnect(c);
    pa_context_unref(c);
    pa_mainloop_free(m);
    return written == total;
}

static int play_simple(int hz, int ms)
{
    pa_sample_spec ss;
    ss.format = PA_SAMPLE_S16LE;
    ss.rate = 48000;
    ss.channels = 2;
    int err = 0;
    pa_simple *p = pa_simple_new(server, "ferrum-pulse-simple",
                                 PA_STREAM_PLAYBACK, NULL, "simple", &ss, NULL,
                                 NULL, &err);
    if (!p) {
        printf("FERRUM-PULSE-SIMPLE-FAIL err=%d (%s)\n", err, pa_strerror(err));
        return 0;
    }
    uint64_t total = (uint64_t)48000 * ms / 1000;
    uint64_t written = 0, phase = 0;
    uint64_t step = ((uint64_t)hz << 32) / 48000;
    int16_t buf[512 * 2];
    while (written < total) {
        size_t frames = total - written;
        if (frames > 512)
            frames = 512;
        for (size_t i = 0; i < frames; i++) {
            int16_t v = tone(phase, 12000);
            phase += step;
            buf[i * 2] = v;
            buf[i * 2 + 1] = v;
        }
        if (pa_simple_write(p, buf, frames * 4, &err) < 0) {
            printf("FERRUM-PULSE-SIMPLE-WRITE-FAIL err=%d\n", err);
            pa_simple_free(p);
            return 0;
        }
        written += frames;
    }
    if (pa_simple_drain(p, &err) < 0) {
        printf("FERRUM-PULSE-SIMPLE-DRAIN-FAIL err=%d\n", err);
        pa_simple_free(p);
        return 0;
    }
    pa_simple_free(p);
    printf("FERRUM-PULSE-SIMPLE-OK frames=%llu\n", (unsigned long long)written);
    return written == total;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    if (getenv("PULSE_SERVER"))
        server = getenv("PULSE_SERVER");
    if (!getenv("PULSE_COOKIE"))
        setenv("PULSE_COOKIE", "/disk/etc/pulse-cookie", 1);
    int ok = 1;
    ok &= play_async(392, 600);
    ok &= play_simple(294, 300);
    pa_sample_spec ss = {PA_SAMPLE_S16LE, 48000, 2};
    int err = 0;
    pa_simple *r = pa_simple_new(server, "ferrum-pulse-record",
                                 PA_STREAM_RECORD, NULL, "record", &ss, NULL,
                                 NULL, &err);
    if (r) {
        printf("FERRUM-PULSE-RECORD-UNEXPECTED-OK\n");
        pa_simple_free(r);
        ok = 0;
    } else {
        printf("FERRUM-PULSE-RECORD-ERR err=%d (%s)\n", err, pa_strerror(err));
        if (err != PA_ERR_NOTSUPPORTED)
            ok = 0;
    }
    if (!server_info_seen || !sink_seen)
        ok = 0;
    printf("FERRUM-PULSE-%s info=%d sink=%d\n", ok ? "OK" : "FAIL",
           server_info_seen, sink_seen);
    return ok ? 0 : 1;
}
