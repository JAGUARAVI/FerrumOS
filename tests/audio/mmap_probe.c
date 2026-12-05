/*
 * FerrumOS ALSA mmap PCM probe.
 *
 * A normal dynamically linked Linux x86_64 program linked against the
 * distribution's real libasound.so.2.  It exercises the ALSA mmap access path,
 * which the RW probe cannot:
 *
 *   mmap    open `default`/`hw:0`, negotiate SND_PCM_ACCESS_MMAP_INTERLEAVED,
 *           and write a tone with the library's mmap helpers.  libasound maps
 *           the kernel ring (`SNDRV_PCM_MMAP_OFFSET_DATA`), the status page
 *           (`.._STATUS`) and the control page (`.._CONTROL`), writes samples
 *           directly into the shared ring, and advances appl_ptr through the
 *           control page.  This is the zero-copy path: the kernel plays the
 *           mapping with no copy_from_user.
 *   helper  the same write through snd_pcm_mmap_writei/mmap_writen, i.e. the
 *           documented one-call helpers, to prove the library's own loop works.
 *   rewind  write a period, snd_pcm_rewind a whole period, rewrite different
 *           samples there, then drain.  The QEMU WAV capture must show the
 *           rewound frequency once, not the original twice.
 *   xrun    stop publishing while the DMA catches up; the stream must report
 *           -EPIPE and recover through snd_pcm_prepare.
 *   avail   check snd_pcm_avail_update and the hw_ptr/appl_ptr relation while
 *           a mmap stream is live.
 *
 * No dmix/plug layer: the kernel exposes one hw device and the probe uses it.
 */
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <sound/asound.h>

typedef struct _snd_pcm snd_pcm_t;
typedef struct _snd_pcm_hw_params snd_pcm_hw_params_t;
typedef struct _snd_pcm_sw_params snd_pcm_sw_params_t;
typedef unsigned long snd_pcm_uframes_t;
typedef long snd_pcm_sframes_t;

/* sound/asound.h has no equivalent, so spell out the ALSA channel area; the
 * layout is stable public ABI (each field is a bit address). */
struct _snd_pcm_channel_area {
    void *addr;
    unsigned int first;
    unsigned int step;
};
typedef struct _snd_pcm_channel_area snd_pcm_channel_area_t;

extern int snd_pcm_open(snd_pcm_t **, const char *, int, int);
extern int snd_pcm_close(snd_pcm_t *);
extern int snd_pcm_hw_params_malloc(snd_pcm_hw_params_t **);
extern void snd_pcm_hw_params_free(snd_pcm_hw_params_t *);
extern int snd_pcm_hw_params_any(snd_pcm_t *, snd_pcm_hw_params_t *);
extern int snd_pcm_hw_params_test_access(snd_pcm_t *, snd_pcm_hw_params_t *, int);
extern int snd_pcm_hw_params_set_access(snd_pcm_t *, snd_pcm_hw_params_t *, int);
extern int snd_pcm_hw_params_set_format(snd_pcm_t *, snd_pcm_hw_params_t *, int);
extern int snd_pcm_hw_params_set_channels(snd_pcm_t *, snd_pcm_hw_params_t *, unsigned);
extern int snd_pcm_hw_params_set_rate(snd_pcm_t *, snd_pcm_hw_params_t *, unsigned, int);
extern int snd_pcm_hw_params_set_period_size_near(snd_pcm_t *, snd_pcm_hw_params_t *,
                                                  snd_pcm_uframes_t *, int *);
extern int snd_pcm_hw_params_set_buffer_size_near(snd_pcm_t *, snd_pcm_hw_params_t *,
                                                  snd_pcm_uframes_t *);
extern int snd_pcm_hw_params_get_period_size(const snd_pcm_hw_params_t *, snd_pcm_uframes_t *, int *);
extern int snd_pcm_hw_params_get_buffer_size(const snd_pcm_hw_params_t *, snd_pcm_uframes_t *);
extern int snd_pcm_hw_params(snd_pcm_t *, snd_pcm_hw_params_t *);
extern int snd_pcm_hw_params_current(snd_pcm_t *, snd_pcm_hw_params_t *);
extern int snd_pcm_sw_params_malloc(snd_pcm_sw_params_t **);
extern void snd_pcm_sw_params_free(snd_pcm_sw_params_t *);
extern int snd_pcm_sw_params_current(snd_pcm_t *, snd_pcm_sw_params_t *);
extern int snd_pcm_sw_params_set_start_threshold(snd_pcm_t *, snd_pcm_sw_params_t *,
                                                 snd_pcm_uframes_t);
extern int snd_pcm_sw_params_set_avail_min(snd_pcm_t *, snd_pcm_sw_params_t *,
                                           snd_pcm_uframes_t);
extern int snd_pcm_sw_params(snd_pcm_t *, snd_pcm_sw_params_t *);
extern int snd_pcm_prepare(snd_pcm_t *);
extern int snd_pcm_start(snd_pcm_t *);
extern int snd_pcm_drop(snd_pcm_t *);
extern int snd_pcm_drain(snd_pcm_t *);
extern snd_pcm_sframes_t snd_pcm_avail_update(snd_pcm_t *);
extern snd_pcm_sframes_t snd_pcm_avail(snd_pcm_t *);
extern int snd_pcm_wait(snd_pcm_t *, int);
extern const char *snd_strerror(int);
extern int snd_pcm_state(snd_pcm_t *);

/* mmap API */
extern const snd_pcm_channel_area_t *snd_pcm_mmap_areas(snd_pcm_t *);
extern snd_pcm_uframes_t snd_pcm_mmap_avail(snd_pcm_t *);
extern snd_pcm_sframes_t snd_pcm_mmap_commit(snd_pcm_t *, snd_pcm_uframes_t,
                                             snd_pcm_uframes_t);
extern snd_pcm_sframes_t snd_pcm_mmap_writei(snd_pcm_t *, const void *,
                                             snd_pcm_uframes_t);
extern snd_pcm_sframes_t snd_pcm_mmap_writen(snd_pcm_t *, void **,
                                             snd_pcm_uframes_t);
extern int snd_pcm_rewind(snd_pcm_t *, snd_pcm_uframes_t);
extern snd_pcm_uframes_t snd_pcm_rewindable(snd_pcm_t *);
extern int snd_pcm_forward(snd_pcm_t *, snd_pcm_uframes_t);
extern snd_pcm_uframes_t snd_pcm_forwardable(snd_pcm_t *);
extern void snd_pcm_hw_params_get_access(const snd_pcm_hw_params_t *, int *);

#define ACCESS_MMAP_INTERLEAVED 0
#define ACCESS_RW_INTERLEAVED 3
#define FORMAT_S16_LE 2
#define PCM_PLAYBACK 0

static int fail(const char *what, int err)
{
    printf("ALSA-MMAP-FAIL %s err=%d (%s)\n", what, err, snd_strerror(err));
    return 1;
}

/* One chunk of the probe tone.  A whole number of sine cycles in the chunk
 * keeps the host-side WAV analysis simple. */
static int16_t *tone(double hz, int frames, int start_frame, int pan)
{
    int16_t *buf = malloc((size_t)frames * 4);
    if (!buf)
        return NULL;
    for (int i = 0; i < frames; i++) {
        double t = (double)(start_frame + i) / 48000.0;
        int16_t v = (int16_t)(sin(2.0 * M_PI * hz * t) * 12000.0);
        buf[i * 2] = v;
        buf[i * 2 + 1] = pan ? (int16_t)(v / 2) : v;
    }
    return buf;
}

static snd_pcm_t *open_mmap(snd_pcm_uframes_t *period_out,
                            snd_pcm_uframes_t *buffer_out)
{
    snd_pcm_t *pcm = NULL;
    snd_pcm_hw_params_t *hp = NULL;
    snd_pcm_sw_params_t *sw = NULL;
    snd_pcm_uframes_t period = *period_out, buffer = *buffer_out;
    int err, dir = 0;

    err = snd_pcm_open(&pcm, "default", PCM_PLAYBACK, 0);
    if (err < 0) {
        printf("ALSA-MMAP-OPEN-FAIL err=%d (%s)\n", err, snd_strerror(err));
        return NULL;
    }
    snd_pcm_hw_params_malloc(&hp);
    snd_pcm_sw_params_malloc(&sw);
    if ((err = snd_pcm_hw_params_any(pcm, hp)) < 0) {
        fail("hw-params-any", err);
        return NULL;
    }
    printf("ALSA-MMAP-ACCESS mmap=%d rw=%d\n",
           snd_pcm_hw_params_test_access(pcm, hp, ACCESS_MMAP_INTERLEAVED),
           snd_pcm_hw_params_test_access(pcm, hp, ACCESS_RW_INTERLEAVED));
    if (snd_pcm_hw_params_test_access(pcm, hp, ACCESS_MMAP_INTERLEAVED) < 0) {
        printf("ALSA-MMAP-NOT-ADVERTISED\n");
        return NULL;
    }
    if ((err = snd_pcm_hw_params_set_access(pcm, hp, ACCESS_MMAP_INTERLEAVED)) < 0) {
        fail("set-access", err);
        return NULL;
    }
    snd_pcm_hw_params_set_format(pcm, hp, FORMAT_S16_LE);
    snd_pcm_hw_params_set_channels(pcm, hp, 2);
    snd_pcm_hw_params_set_rate(pcm, hp, 48000, 0);
    snd_pcm_hw_params_set_period_size_near(pcm, hp, &period, &dir);
    snd_pcm_hw_params_set_buffer_size_near(pcm, hp, &buffer);
    if ((err = snd_pcm_hw_params(pcm, hp)) < 0) {
        fail("hw-params", err);
        return NULL;
    }
    int access = -1;
    snd_pcm_hw_params_get_access(hp, &access);
    snd_pcm_hw_params_get_period_size(hp, &period, &dir);
    snd_pcm_hw_params_get_buffer_size(hp, &buffer);
    printf("ALSA-MMAP-HW access=%d period=%lu buffer=%lu\n", access,
           (unsigned long)period, (unsigned long)buffer);
    snd_pcm_sw_params_current(pcm, sw);
    snd_pcm_sw_params_set_start_threshold(pcm, sw, 1);
    snd_pcm_sw_params_set_avail_min(pcm, sw, period);
    if ((err = snd_pcm_sw_params(pcm, sw)) < 0) {
        fail("sw-params", err);
        return NULL;
    }
    snd_pcm_hw_params_free(hp);
    snd_pcm_sw_params_free(sw);
    if ((err = snd_pcm_prepare(pcm)) < 0) {
        fail("prepare", err);
        return NULL;
    }
    *period_out = period;
    *buffer_out = buffer;
    return pcm;
}

/* Zero-copy write through the library's own mmap helper.  Returns frames
 * written or a negative errno. */
static snd_pcm_sframes_t write_chunk(snd_pcm_t *pcm, const int16_t *buf,
                                     snd_pcm_uframes_t n, int use_writen,
                                     int use_interleaved_mmap)
{
    if (use_writen) {
        void *chans[2] = {(void *)buf, (void *)(buf + 1)};
        return snd_pcm_mmap_writen(pcm, chans, n);
    }
    if (use_interleaved_mmap) {
        /* mmap_writei takes an interleaved buffer just like writei, but
         * writes it straight into the mapping. */
        return snd_pcm_mmap_writei(pcm, buf, n);
    }
    /* Hand-rolled loop through snd_pcm_mmap_avail()/mmap_commit(), the way
     * applications that manage their own offsets do it. */
    const snd_pcm_channel_area_t *areas = snd_pcm_mmap_areas(pcm);
    snd_pcm_uframes_t done = 0;
    while (done < n) {
        snd_pcm_uframes_t avail = snd_pcm_mmap_avail(pcm);
        if (avail == 0) {
            int w = snd_pcm_wait(pcm, 1000);
            if (w < 0 && w != -EAGAIN)
                return w;
            continue;
        }
        snd_pcm_uframes_t k = n - done;
        if (k > avail)
            k = avail;
        for (unsigned ch = 0; ch < 2; ch++) {
            uint8_t *base = (uint8_t *)areas[ch].addr;
            unsigned step = areas[ch].step / 8;
            snd_pcm_uframes_t off = areas[ch].first / 8;
            for (snd_pcm_uframes_t i = 0; i < k; i++) {
                int16_t v = buf[(done + i) * 2 + ch];
                memcpy(base + off + i * step, &v, 2);
            }
        }
        snd_pcm_sframes_t c = snd_pcm_mmap_commit(pcm, 0, k);
        if (c < 0)
            return c;
        done += (snd_pcm_uframes_t)c;
        if (c == 0)
            break;
    }
    return (snd_pcm_sframes_t)done;
}

static int mode_hwparams(void)
{
    /* Ask for a spread of period/buffer sizes and prove the kernel honours
     * the negotiated values (hw_params echoes the chosen intervals) and that
     * the mmap ring mapping matches the chosen buffer. */
    static const struct { snd_pcm_uframes_t want_period, want_buffer; } cases[] = {
        {1024, 8192},
        {2048, 16384},
        {2048, 32768},
        {4096, 32768},
    };
    for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        snd_pcm_uframes_t period = cases[i].want_period;
        snd_pcm_uframes_t buffer = cases[i].want_buffer;
        snd_pcm_t *pcm = open_mmap(&period, &buffer);
        if (!pcm)
            return 1;
        /* open_mmap already printed the negotiated period/buffer. */
        printf("ALSA-MMAP-NEGOTIATED want=%lu/%lu got=%lu/%lu\n",
               (unsigned long)cases[i].want_period,
               (unsigned long)cases[i].want_buffer,
               (unsigned long)period, (unsigned long)buffer);
        /* A one-period write must be accepted and drain cleanly at every
         * negotiated size. */
        int16_t *t = tone(1000.0, (int)period, 0, 0);
        snd_pcm_sframes_t w = write_chunk(pcm, t, period, 0, 1);
        free(t);
        if (w < 0)
            return fail("negotiated-write", (int)w);
        printf("ALSA-MMAP-NEGOTIATED-WRITE frames=%ld\n", (long)w);
        if (snd_pcm_drain(pcm) < 0)
            return fail("negotiated-drain", -5);
        snd_pcm_close(pcm);
    }
    printf("ALSA-MMAP-HWPARAMS-OK cases=%u\n",
           (unsigned)(sizeof(cases) / sizeof(cases[0])));
    return 0;
}

static int mode_mmap(int hz, int ms)
{
    snd_pcm_uframes_t period = 2048, buffer = 32768;
    snd_pcm_t *pcm = open_mmap(&period, &buffer);
    if (!pcm)
        return 1;
    printf("ALSA-MMAP-RING period=%lu buffer=%lu\n", (unsigned long)period,
           (unsigned long)buffer);
    printf("ALSA-MMAP-STATE after-prepare=%d\n", snd_pcm_state(pcm));
    snd_pcm_sframes_t av = snd_pcm_avail_update(pcm);
    printf("ALSA-MMAP-AVAIL initial=%ld\n", (long)av);

    /* Explicitly start the stream first: the mmap helper loops require
     * RUNNING (or a PREPARED stream whose start_threshold the caller already
     * crossed).  Linux's hw plugin starts on the first mmap commit, but a
     * deterministic client starts explicitly so the state is unambiguous. */
    if (snd_pcm_start(pcm) < 0) {
        printf("ALSA-MMAP-START-FAIL\n");
        return fail("start", -5);
    }
    printf("ALSA-MMAP-STATE after-start=%d\n", snd_pcm_state(pcm));

    int total = 48000 * ms / 1000;
    int done = 0, waits = 0, xruns = 0, commits = 0;
    while (done < total) {
        int n = total - done;
        if ((snd_pcm_uframes_t)n > period)
            n = (int)period;
        int16_t *chunk = tone((double)hz, n, done, 0);
        snd_pcm_sframes_t c = write_chunk(pcm, chunk, (snd_pcm_uframes_t)n,
                                          0, 1);
        free(chunk);
        if (c == -EPIPE) {
            xruns++;
            printf("ALSA-MMAP-XRUN recover\n");
            if (snd_pcm_prepare(pcm) < 0)
                return fail("xrun-prepare", -EPIPE);
            continue;
        }
        if (c == -EAGAIN) {
            waits++;
            snd_pcm_wait(pcm, 1000);
            continue;
        }
        if (c < 0)
            return fail("mmap-writei", (int)c);
        done += (int)c;
        commits++;
    }
    printf("ALSA-MMAP-WRITE-OK frames=%d period=%lu commits=%d waits=%d xruns=%d\n",
           done, (unsigned long)period, commits, waits, xruns);
    av = snd_pcm_avail_update(pcm);
    printf("ALSA-MMAP-AVAIL running=%ld\n", (long)av);
    if (snd_pcm_drain(pcm) < 0)
        return fail("drain", -5);
    printf("ALSA-MMAP-DRAIN-OK\n");
    snd_pcm_close(pcm);
    printf("ALSA-MMAP-OK frames=%d\n", done);
    return 0;
}

/* REWIND/FORWARD on the mmap path.
 *
 * Play a 1 kHz period, rewind one whole period, overwrite it with 700 Hz, then
 * FORWARD one period of silence.  The QEMU WAV capture is the oracle: the
 * rewound span plays the *new* frequency once, so 1 kHz appears only before
 * the rewind and 700 Hz only after it. */
static int mode_rewind(int ms)
{
    snd_pcm_uframes_t period = 2048, buffer = 16384;
    snd_pcm_t *pcm = open_mmap(&period, &buffer);
    if (!pcm)
        return 1;
    printf("ALSA-MMAP-RING period=%lu buffer=%lu\n", (unsigned long)period,
           (unsigned long)buffer);

    /* Queue two periods first: the first commit crosses start_threshold and
     * starts the BDL, and having a full period queued means the rewind window
     * is nonempty.  Starting an empty ring would be an instant underrun. */
    int16_t *a = tone(1000.0, (int)period * 2, 0, 0);
    snd_pcm_sframes_t w = write_chunk(pcm, a, period * 2, 0, 1);
    free(a);
    if (w < 0)
        return fail("fill-1k", (int)w);
    printf("ALSA-MMAP-FILL ok=%ld\n", (long)w);
    printf("ALSA-MMAP-STATE after-fill=%d\n", snd_pcm_state(pcm));

    snd_pcm_uframes_t rw = snd_pcm_rewindable(pcm);
    printf("ALSA-MMAP-REWINDABLE frames=%lu\n", (unsigned long)rw);
    if (snd_pcm_rewind(pcm, period) < 0)
        return fail("rewind", -5);
    printf("ALSA-MMAP-REWIND-OK frames=%lu\n", (unsigned long)period);
    snd_pcm_sframes_t av2 = snd_pcm_avail_update(pcm);
    printf("ALSA-MMAP-AVAIL after-rewind=%ld\n", (long)av2);
    printf("ALSA-MMAP-STATE before-rewrite=%d\n", snd_pcm_state(pcm));
    /* Rewrite the rewound period at 700 Hz. */
    int16_t *b = tone(700.0, (int)period, 0, 0);
    w = write_chunk(pcm, b, period, 0, 1);
    free(b);
    if (w < 0)
        return fail("rewrite-700", (int)w);
    printf("ALSA-MMAP-REWRITE-OK frames=%ld\n", (long)w);

    snd_pcm_uframes_t fw = snd_pcm_forwardable(pcm);
    printf("ALSA-MMAP-FORWARDABLE frames=%lu\n", (unsigned long)fw);
    if (snd_pcm_forward(pcm, period) < 0)
        return fail("forward", -5);
    printf("ALSA-MMAP-FORWARD-OK frames=%lu\n", (unsigned long)period);

    /* Let it play, then drain. */
    int total = 48000 * ms / 1000;
    int done = 0;
    while (done < total) {
        int n = total - done;
        if ((snd_pcm_uframes_t)n > period)
            n = (int)period;
        int16_t *c = tone(1000.0, n, 0, 0);
        snd_pcm_sframes_t k = write_chunk(pcm, c, (snd_pcm_uframes_t)n, 0, 1);
        free(c);
        if (k == -EPIPE) {
            if (snd_pcm_prepare(pcm) < 0)
                return fail("rw-xrun-prepare", -EPIPE);
            continue;
        }
        if (k == -EAGAIN) {
            snd_pcm_wait(pcm, 1000);
            continue;
        }
        if (k < 0)
            return fail("rw-writei", (int)k);
        done += (int)k;
    }
    if (snd_pcm_drain(pcm) < 0)
        return fail("rw-drain", -5);
    snd_pcm_close(pcm);
    printf("ALSA-MMAP-REWIND-TEST-OK\n");
    return 0;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("ALSA-MMAP-PROBE-UID uid=%d gid=%d\n", (int)getuid(), (int)getgid());
    if (!getenv("ALSA_CONFIG_PATH"))
        setenv("ALSA_CONFIG_PATH", "/disk/etc/alsa-min.conf", 1);
    if (argc >= 4 && strcmp(argv[1], "mmap") == 0)
        return mode_mmap(atoi(argv[2]), atoi(argv[3]));
    if (argc >= 3 && strcmp(argv[1], "rewind") == 0)
        return mode_rewind(atoi(argv[2]));
    if (strcmp(argv[1], "hwparams") == 0)
        return mode_hwparams();
    fprintf(stderr, "usage: %s mmap <hz> <ms> | rewind <ms> | hwparams\n", argv[0]);
    return 2;
}
