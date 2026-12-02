/*
 * FerrumOS PulseAudio native-protocol probe.
 *
 * This is a normal dynamically linked Linux x86_64 program linked against the
 * distribution's real libpulse.so.0 / libpulse-simple.so.0.  On FerrumOS it
 * runs through the Linux ABI and talks to /bin/pulseaudio over AF_UNIX.
 *
 * Modes:
 *   info                         context/server/sink/source introspection
 *   play <hz> <ms> <vol> <mute> [rate] [fmt]
 *                                async pa_stream playback, latency, drain
 *   simple <hz> <ms> <vol> <mute>
 *                                real pa_simple_* playback
 *   bad-auth                     wrong 256-byte cookie -> PA_ERR_ACCESS
 *   unknown-sink                 connect to a sink that does not exist
 *   record <hz> <ms>             real libpulse-simple monitor recording
 *   abrupt                       exit without delete/drain; server reaps it
 *
 * The QEMU WAV backend is the independent audio oracle; the probe itself
 * only asserts protocol/ABI state.
 */
#include <pulse/pulseaudio.h>
#include <pulse/simple.h>
#include <errno.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define DEFAULT_SERVER "unix:/tmp/pulse/native"
#define SINK_NAME "ferrum_hda"

static const char *g_server = DEFAULT_SERVER;
static int g_rate = 48000;

static void fail(const char *what, int err)
{
    printf("PULSE-PROBE-FAIL %s err=%d (%s)\n", what, err, pa_strerror(err));
    fflush(stdout);
    exit(1);
}

static int iterate_until(pa_mainloop *m, int *done)
{
    int ret = 0;
    while (!*done) {
        if (pa_mainloop_iterate(m, 1, &ret) < 0)
            return -1;
    }
    return ret;
}

static void context_state_cb(pa_context *c, void *userdata)
{
    int *done = userdata;
    pa_context_state_t st = pa_context_get_state(c);
    if (st == PA_CONTEXT_READY || st == PA_CONTEXT_FAILED ||
        st == PA_CONTEXT_TERMINATED)
        *done = 1;
}

static pa_context *connect_context(pa_mainloop **mp, const char *server)
{
    pa_mainloop *m = pa_mainloop_new();
    if (!m)
        fail("mainloop_new", PA_ERR_UNKNOWN);
    pa_context *c = pa_context_new(pa_mainloop_get_api(m), "pulse-probe");
    if (!c)
        fail("context_new", PA_ERR_UNKNOWN);
    int done = 0;
    pa_context_set_state_callback(c, context_state_cb, &done);
    if (pa_context_connect(c, server, PA_CONTEXT_NOAUTOSPAWN, NULL) < 0) {
        int e = pa_context_errno(c);
        pa_context_unref(c);
        pa_mainloop_free(m);
        fail("context_connect", e);
    }
    iterate_until(m, &done);
    if (pa_context_get_state(c) != PA_CONTEXT_READY) {
        int e = pa_context_errno(c);
        printf("PULSE-CONNECT-FAIL err=%d (%s)\n", e, pa_strerror(e));
        pa_context_unref(c);
        pa_mainloop_free(m);
        return NULL;
    }
    *mp = m;
    return c;
}

static void wait_op(pa_mainloop *m, pa_operation *o, const char *what)
{
    if (!o)
        fail(what, PA_ERR_UNKNOWN);
    while (pa_operation_get_state(o) == PA_OPERATION_RUNNING) {
        int ret = 0;
        if (pa_mainloop_iterate(m, 1, &ret) < 0)
            fail(what, PA_ERR_UNKNOWN);
    }
    pa_operation_unref(o);
}

/* ------------------------------------------------------------------ info */

struct info_state {
    int sinks;
    int sources;
    int clients;
    int sink_inputs;
};

static void server_info_cb(pa_context *c, const pa_server_info *i, void *userdata)
{
    (void)c;
    (void)userdata;
    if (!i) {
        printf("PULSE-INFO-SERVER-FAIL\n");
        return;
    }
    printf("PULSE-INFO-PACKAGE=%s VERSION=%s USER=%s HOST=%s\n",
           i->server_name ? i->server_name : "?",
           i->server_version ? i->server_version : "?",
           i->user_name ? i->user_name : "?",
           i->host_name ? i->host_name : "?");
    printf("PULSE-INFO-DEFAULT-SINK=%s DEFAULT-SOURCE=%s\n",
           i->default_sink_name ? i->default_sink_name : "(null)",
           i->default_source_name ? i->default_source_name : "(null)");
    printf("PULSE-INFO-SAMPLE rate=%u channels=%u format=%s\n",
           i->sample_spec.rate, i->sample_spec.channels,
           pa_sample_format_to_string(i->sample_spec.format));
}

static void sink_info_cb(pa_context *c, const pa_sink_info *i, int eol, void *userdata)
{
    (void)c;
    struct info_state *st = userdata;
    if (eol)
        return;
    if (!i)
        return;
    st->sinks++;
    printf("PULSE-INFO-SINK index=%u name=%s desc=%s mute=%d vol=%u rate=%u ch=%u\n",
           i->index, i->name ? i->name : "?",
           i->description ? i->description : "?",
           i->mute, i->volume.values[0], i->sample_spec.rate,
           i->sample_spec.channels);
}

static void source_info_cb(pa_context *c, const pa_source_info *i, int eol, void *userdata)
{
    (void)c;
    struct info_state *st = userdata;
    if (eol)
        return;
    if (!i)
        return;
    st->sources++;
    printf("PULSE-INFO-SOURCE index=%u name=%s monitor_of_sink=%u sink=%s\n",
           i->index, i->name ? i->name : "?", i->monitor_of_sink,
           i->monitor_of_sink_name ? i->monitor_of_sink_name : "(null)");
}

static void client_info_cb(pa_context *c, const pa_client_info *i, int eol, void *userdata)
{
    (void)c;
    struct info_state *st = userdata;
    if (eol || !i)
        return;
    st->clients++;
}

static void sink_input_info_cb(pa_context *c, const pa_sink_input_info *i, int eol,
                               void *userdata)
{
    (void)c;
    struct info_state *st = userdata;
    if (eol || !i)
        return;
    st->sink_inputs++;
    printf("PULSE-INFO-SINK-INPUT index=%u name=%s vol=%u mute=%d corked=%d\n",
           i->index, i->name ? i->name : "?", i->volume.values[0], i->mute,
           i->corked);
}

static int mode_info(pa_mainloop *m, pa_context *c)
{
    struct info_state st = {0, 0, 0, 0};
    wait_op(m, pa_context_get_server_info(c, server_info_cb, NULL), "server-info");
    wait_op(m, pa_context_get_sink_info_list(c, sink_info_cb, &st), "sink-list");
    wait_op(m, pa_context_get_source_info_list(c, source_info_cb, &st), "source-list");
    printf("PULSE-INFO-OK sinks=%d sources=%d clients=%d sink_inputs=%d\n",
           st.sinks, st.sources, st.clients, st.sink_inputs);
    return st.sinks == 1 && st.sources == 1;
}

/* --------------------------------------------------------------- playback */

static int16_t tone_sample(uint64_t phase, int amp)
{
    /* 64-point sine table, linear interpolation: same generator as the
     * native audiotone probe, so WAV analysis sees a clean fundamental. */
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
    if (v < -32768)
        v = -32768;
    if (v > 32767)
        v = 32767;
    return (int16_t)v;
}

struct play_state {
    pa_stream *stream;
    int ready;
    int failed;
};

static void stream_state_cb(pa_stream *s, void *userdata)
{
    struct play_state *ps = userdata;
    pa_stream_state_t st = pa_stream_get_state(s);
    if (st == PA_STREAM_READY)
        ps->ready = 1;
    else if (st == PA_STREAM_FAILED || st == PA_STREAM_TERMINATED)
        ps->failed = 1;
}

static int set_sink(pa_mainloop *m, pa_context *c, uint32_t vol, int mute)
{
    pa_cvolume cv;
    pa_cvolume_set(&cv, 2, vol);
    if (pa_context_set_sink_volume_by_name(c, SINK_NAME, &cv, NULL, NULL) == NULL)
        return -1;
    if (pa_context_set_sink_mute_by_name(c, SINK_NAME, mute, NULL, NULL) == NULL)
        return -1;
    /* Both requests are asynchronous; pump the mainloop until the context has
     * no pending operations (bounded). */
    for (int i = 0; i < 2000; i++) {
        int ret = 0;
        if (pa_mainloop_iterate(m, 0, &ret) < 0)
            return -1;
        if (!pa_context_is_pending(c))
            break;
        usleep(1000);
    }
    return 0;
}

static int mode_play(pa_mainloop *m, pa_context *c, int hz, int ms, int vol,
                     int mute, int rate, int format)
{
    if (set_sink(m, c, (uint32_t)((uint64_t)vol * 65536 / 100), mute) < 0)
        fail("set-sink", pa_context_errno(c));
    pa_sample_spec ss;
    ss.format = (pa_sample_format_t)format;
    ss.rate = rate;
    ss.channels = 2;
    pa_channel_map map;
    pa_channel_map_init_stereo(&map);
    pa_stream *s = pa_stream_new(c, "pulse-probe", &ss, &map);
    if (!s)
        fail("stream_new", pa_context_errno(c));
    struct play_state ps = {s, 0, 0};
    pa_stream_set_state_callback(s, stream_state_cb, &ps);
    pa_buffer_attr attr;
    memset(&attr, 0xff, sizeof(attr));
    attr.maxlength = (uint32_t)-1;
    attr.tlength = 32768;
    attr.prebuf = 0;
    attr.minreq = 1024;
    attr.fragsize = (uint32_t)-1;
    if (pa_stream_connect_playback(s, NULL, &attr, 0, NULL, NULL) < 0)
        fail("connect_playback", pa_context_errno(c));
    while (!ps.ready && !ps.failed) {
        int ret = 0;
        if (pa_mainloop_iterate(m, 1, &ret) < 0)
            fail("stream-ready", pa_context_errno(c));
    }
    if (ps.failed) {
        int e = pa_context_errno(c);
        printf("PULSE-STREAM-FAIL err=%d (%s)\n", e, pa_strerror(e));
        return 0;
    }
    printf("PULSE-PLAY-START hz=%d ms=%d vol=%d mute=%d rate=%d fmt=%d\n",
           hz, ms, vol, mute, rate, format);

    uint64_t total = (uint64_t)rate * (uint64_t)ms / 1000;
    uint64_t written = 0;
    uint64_t phase = 0;
    uint64_t step = (((uint64_t)hz) << 32) / (uint64_t)rate;
    int16_t buf[2048 * 2];
    int latency_printed = 0;
    while (written < total) {
        size_t writable = pa_stream_writable_size(s);
        if (writable == (size_t)-1)
            fail("writable_size", pa_context_errno(c));
        if (writable == 0) {
            int ret = 0;
            if (pa_mainloop_iterate(m, 1, &ret) < 0)
                fail("write-wait", pa_context_errno(c));
            continue;
        }
        size_t frames = writable / 4;
        if (frames > 1024)
            frames = 1024;
        if (frames > total - written)
            frames = (size_t)(total - written);
        for (size_t i = 0; i < frames; i++) {
            int16_t v = tone_sample(phase, 12000);
            phase += step;
            buf[i * 2] = v;
            buf[i * 2 + 1] = v;
        }
        if (pa_stream_write(s, buf, frames * 4, NULL, 0, PA_SEEK_RELATIVE) < 0)
            fail("stream_write", pa_context_errno(c));
        written += frames;
        if (!latency_printed && written >= (uint64_t)rate / 10) {
            latency_printed = 1;
            pa_usec_t usec = 0;
            int neg = 0;
            if (pa_stream_get_latency(s, &usec, &neg) == 0)
                printf("PULSE-PLAY-LATENCY usec=%llu negative=%d\n",
                       (unsigned long long)usec, neg);
            else
                printf("PULSE-PLAY-LATENCY-ERR err=%d\n", pa_context_errno(c));
        }
    }
    printf("PULSE-PLAY-WRITTEN frames=%llu\n", (unsigned long long)written);
    wait_op(m, pa_stream_drain(s, NULL, NULL), "drain");
    printf("PULSE-PLAY-DRAIN\n");
    if (pa_stream_disconnect(s) < 0)
        fail("stream_disconnect", pa_context_errno(c));
    pa_stream_unref(s);
    /* Restore the sink for the next phase. */
    (void)set_sink(m, c, 65536, 0);
    printf("PULSE-PLAY-OK frames=%llu rate=%d fmt=%d\n",
           (unsigned long long)written, rate, format);
    return 1;
}

static int mode_simple(int hz, int ms, int vol, int mute, int rate)
{
    pa_sample_spec ss;
    ss.format = PA_SAMPLE_S16LE;
    ss.rate = rate;
    ss.channels = 2;
    int err = 0;
    pa_simple *p = pa_simple_new(g_server, "pulse-probe-simple",
                                 PA_STREAM_PLAYBACK, NULL, "simple", &ss, NULL,
                                 NULL, &err);
    if (!p) {
        printf("PULSE-SIMPLE-CONNECT-FAIL err=%d (%s)\n", err,
               pa_strerror(err));
        return 0;
    }
    uint64_t total = (uint64_t)rate * (uint64_t)ms / 1000;
    uint64_t written = 0;
    uint64_t phase = 0;
    uint64_t step = (((uint64_t)hz) << 32) / (uint64_t)rate;
    int16_t buf[1024 * 2];
    while (written < total) {
        size_t frames = total - written;
        if (frames > 1024)
            frames = 1024;
        for (size_t i = 0; i < frames; i++) {
            int16_t v = tone_sample(phase, 12000);
            phase += step;
            buf[i * 2] = v;
            buf[i * 2 + 1] = v;
        }
        if (pa_simple_write(p, buf, frames * 4, &err) < 0) {
            printf("PULSE-SIMPLE-WRITE-FAIL err=%d (%s)\n", err,
                   pa_strerror(err));
            pa_simple_free(p);
            return 0;
        }
        written += frames;
    }
    if (pa_simple_drain(p, &err) < 0) {
        printf("PULSE-SIMPLE-DRAIN-FAIL err=%d (%s)\n", err,
               pa_strerror(err));
        pa_simple_free(p);
        return 0;
    }
    pa_simple_free(p);
    printf("PULSE-SIMPLE-OK frames=%llu\n", (unsigned long long)written);
    return 1;
}

/* --------------------------------------------------------------- negative */

static int mode_bad_auth(void)
{
    setenv("PULSE_COOKIE", "/disk/etc/pulse-bad-cookie", 1);
    pa_mainloop *m = NULL;
    pa_context *c = connect_context(&m, g_server);
    if (c) {
        printf("PULSE-BAD-AUTH-UNEXPECTED-OK\n");
        pa_context_disconnect(c);
        pa_context_unref(c);
        pa_mainloop_free(m);
        return 0;
    }
    /* connect_context printed the error; the caller checks ACCESS below. */
    printf("PULSE-BAD-AUTH-DONE\n");
    return 1;
}

static int mode_unknown_sink(pa_mainloop *m, pa_context *c)
{
    pa_sample_spec ss = {PA_SAMPLE_S16LE, 48000, 2};
    pa_channel_map map;
    pa_channel_map_init_stereo(&map);
    pa_stream *s = pa_stream_new(c, "pulse-probe-unknown", &ss, &map);
    if (!s)
        fail("stream_new", pa_context_errno(c));
    struct play_state ps = {s, 0, 0};
    pa_stream_set_state_callback(s, stream_state_cb, &ps);
    if (pa_stream_connect_playback(s, "does-not-exist", NULL, 0, NULL, NULL) < 0) {
        int e = pa_context_errno(c);
        printf("PULSE-UNKNOWN-SINK err=%d (%s)\n", e, pa_strerror(e));
        pa_stream_unref(s);
        return e == PA_ERR_NOENTITY;
    }
    while (!ps.ready && !ps.failed) {
        int ret = 0;
        if (pa_mainloop_iterate(m, 1, &ret) < 0)
            break;
    }
    int e = pa_context_errno(c);
    printf("PULSE-UNKNOWN-SINK err=%d (%s) ready=%d failed=%d\n", e,
           pa_strerror(e), ps.ready, ps.failed);
    pa_stream_unref(s);
    return ps.failed && e == PA_ERR_NOENTITY;
}

static int mode_record(int hz, int ms)
{
    pa_sample_spec ss = {PA_SAMPLE_S16LE, 48000, 2};
    int err = 0;
    pa_simple *p = pa_simple_new(g_server, "pulse-probe-record",
                                 PA_STREAM_RECORD, SINK_NAME ".monitor",
                                 "monitor", &ss, NULL, NULL, &err);
    if (!p) {
        printf("PULSE-RECORD-CONNECT-FAIL err=%d (%s)\n", err,
               pa_strerror(err));
        return 0;
    }
    uint64_t total = (uint64_t)48000 * (uint64_t)ms / 1000;
    uint64_t got = 0;
    int16_t *cap = malloc((size_t)total * 2 * sizeof(int16_t));
    int16_t buf[1024 * 2];
    if (!cap) {
        pa_simple_free(p);
        return 0;
    }
    while (got < total) {
        size_t frames = (size_t)(total - got);
        if (frames > 1024)
            frames = 1024;
        if (pa_simple_read(p, buf, frames * 4, &err) < 0) {
            printf("PULSE-RECORD-READ-FAIL err=%d (%s) frames=%llu\n", err,
                   pa_strerror(err), (unsigned long long)got);
            free(cap);
            pa_simple_free(p);
            return 0;
        }
        memcpy(cap + got * 2, buf, frames * 4);
        got += frames;
    }
    pa_simple_free(p);
    double w = 2.0 * M_PI * hz / 48000.0;
    double c = 2.0 * cos(w);
    double s1 = 0.0, s2 = 0.0;
    double ww = 2.0 * M_PI * (hz + 200.0) / 48000.0;
    double cw = 2.0 * cos(ww);
    double t1 = 0.0, t2 = 0.0;
    int peak = 0;
    long sum = 0;
    for (int i = 0; i < (int)got; i++) {
        double x = (double)cap[i * 2];
        double s0 = x + c * s1 - s2;
        s2 = s1;
        s1 = s0;
        double u0 = x + cw * t1 - t2;
        t2 = t1;
        t1 = u0;
        int v = cap[i * 2];
        if (v < 0)
            v = -v;
        if (v > peak)
            peak = v;
        sum += v;
    }
    double p_hz = s1 * s1 + s2 * s2 - c * s1 * s2;
    double p_wrong = t1 * t1 + t2 * t2 - cw * t1 * t2;
    double ratio = sqrt(p_hz / (p_wrong > 1e-9 ? p_wrong : 1e-9));
    double mean = got ? (double)sum / (double)got : 0.0;
    printf("PULSE-RECORD-STATS frames=%llu peak=%d mean=%.1f hz=%d "
           "ratio=%.1f\n",
           (unsigned long long)got, peak, mean, hz, ratio);
    int ok = got == total && peak > 500 && mean > 100.0 && ratio > 4.0;
    printf("PULSE-RECORD-%s frames=%llu hz=%d\n", ok ? "OK" : "FAIL",
           (unsigned long long)got, hz);
    free(cap);
    return ok;
}

static int mode_exit_daemon(pa_mainloop *m, pa_context *c)
{
    pa_operation *o = pa_context_exit_daemon(c, NULL, NULL);
    if (!o) {
        printf("PULSE-EXIT-DAEMON-FAIL err=%d\n", pa_context_errno(c));
        return 0;
    }
    wait_op(m, o, "exit-daemon");
    printf("PULSE-EXIT-DAEMON-OK\n");
    return 1;
}

static int mode_abrupt(pa_mainloop *m, pa_context *c)
{
    pa_sample_spec ss = {PA_SAMPLE_S16LE, 48000, 2};
    pa_channel_map map;
    pa_channel_map_init_stereo(&map);
    pa_stream *s = pa_stream_new(c, "pulse-probe-abrupt", &ss, &map);
    if (!s)
        fail("stream_new", pa_context_errno(c));
    struct play_state ps = {s, 0, 0};
    pa_stream_set_state_callback(s, stream_state_cb, &ps);
    if (pa_stream_connect_playback(s, NULL, NULL, 0, NULL, NULL) < 0)
        fail("connect_playback", pa_context_errno(c));
    while (!ps.ready && !ps.failed) {
        int ret = 0;
        if (pa_mainloop_iterate(m, 1, &ret) < 0)
            break;
    }
    int16_t buf[1024 * 2];
    for (size_t i = 0; i < 1024; i++)
        buf[i * 2] = buf[i * 2 + 1] = 4000;
    pa_stream_write(s, buf, sizeof(buf), NULL, 0, PA_SEEK_RELATIVE);
    printf("PULSE-ABRUPT-OK\n");
    fflush(stdout);
    /* Deliberately no disconnect/drain: the server must reap the stream on
     * socket EOF and stay healthy for the next client. */
    _exit(0);
}

/* ------------------------------------------------------------------- main */

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("PULSE-PROBE-UID uid=%d gid=%d\n", (int)getuid(), (int)getgid());
    if (argc < 2) {
        fprintf(stderr, "usage: %s info|play|simple|bad-auth|unknown-sink|record <hz> <ms>|abrupt ...\n",
                argv[0]);
        return 2;
    }
    if (getenv("PULSE_SERVER"))
        g_server = getenv("PULSE_SERVER");
    if (!getenv("PULSE_COOKIE"))
        setenv("PULSE_COOKIE", "/disk/etc/pulse-cookie", 1);
    const char *mode = argv[1];
    if (!strcmp(mode, "bad-auth"))
        return mode_bad_auth() ? 0 : 1;
    if (!strcmp(mode, "record")) {
        int hz = argc > 2 ? atoi(argv[2]) : 700;
        int ms = argc > 3 ? atoi(argv[3]) : 1200;
        return mode_record(hz, ms) ? 0 : 1;
    }

    if (!strcmp(mode, "play") || !strcmp(mode, "simple")) {
        if (argc < 6) {
            fprintf(stderr, "play needs <hz> <ms> <vol> <mute> [rate] [fmt]\n");
            return 2;
        }
        int hz = atoi(argv[2]);
        int ms = atoi(argv[3]);
        int vol = atoi(argv[4]);
        int mute = atoi(argv[5]);
        int rate = argc > 6 ? atoi(argv[6]) : 48000;
        int fmt = argc > 7 ? atoi(argv[7]) : PA_SAMPLE_S16LE;
        g_rate = rate;
        if (!strcmp(mode, "simple"))
            return mode_simple(hz, ms, vol, mute, rate) ? 0 : 1;
        pa_mainloop *m = NULL;
        pa_context *c = connect_context(&m, g_server);
        if (!c)
            return 1;
        int ok = mode_play(m, c, hz, ms, vol, mute, rate, fmt);
        pa_context_disconnect(c);
        pa_context_unref(c);
        pa_mainloop_free(m);
        return ok ? 0 : 1;
    }

    pa_mainloop *m = NULL;
    pa_context *c = connect_context(&m, g_server);
    if (!c)
        return 1;
    int ok = 0;
    if (!strcmp(mode, "info"))
        ok = mode_info(m, c);
    else if (!strcmp(mode, "unknown-sink"))
        ok = mode_unknown_sink(m, c);
    else if (!strcmp(mode, "abrupt"))
        return mode_abrupt(m, c);
    else if (!strcmp(mode, "exit-daemon"))
        ok = mode_exit_daemon(m, c);
    else {
        fprintf(stderr, "unknown mode %s\n", mode);
        ok = 0;
    }
    pa_context_disconnect(c);
    pa_context_unref(c);
    pa_mainloop_free(m);
    return ok ? 0 : 1;
}
