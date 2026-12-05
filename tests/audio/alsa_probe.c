/*
 * FerrumOS ALSA client probe.
 *
 * This is a normal dynamically linked Linux x86_64 program: it is linked
 * against the distribution's real libasound.so.2 and calls the public ALSA
 * library API.  On FerrumOS it runs through the Linux ABI and reaches the
 * kernel's /dev/snd/controlC0 and /dev/snd/pcmC0D0p nodes.
 *
 * Modes:
 *   ctl                          card/element info, read + write volume
 *   play <hz> <ms> <volume>      set Master Playback Volume, play a tone,
 *                                write period-sized chunks, drain
 *   probe                        open the PCM only (exclusive-open test)
 *   capture <hz> <ms> <file>     monitor-capture through the real libasound
 *                                hw plugin (snd_pcm_readi), raw S16LE stereo
 *   timer                        direct SNDRV_TIMER_* client on /dev/snd/timer
 *
 * The program deliberately avoids mmap: the kernel advertises no
 * SNDRV_PCM_INFO_MMAP, so libasound selects RW interleaved transfers.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <sound/asound.h>

typedef struct _snd_pcm snd_pcm_t;
typedef struct _snd_pcm_hw_params snd_pcm_hw_params_t;
typedef struct _snd_pcm_sw_params snd_pcm_sw_params_t;
typedef struct _snd_pcm_info snd_pcm_info_t;
typedef unsigned long snd_pcm_uframes_t;
typedef long snd_pcm_sframes_t;

extern int snd_pcm_open(snd_pcm_t **, const char *, int, int);
extern int snd_pcm_close(snd_pcm_t *);
extern int snd_pcm_hw_params_malloc(snd_pcm_hw_params_t **);
extern void snd_pcm_hw_params_free(snd_pcm_hw_params_t *);
extern int snd_pcm_hw_params_any(snd_pcm_t *, snd_pcm_hw_params_t *);
extern int snd_pcm_hw_params_set_access(snd_pcm_t *, snd_pcm_hw_params_t *, int);
extern int snd_pcm_hw_params_set_format(snd_pcm_t *, snd_pcm_hw_params_t *, int);
extern int snd_pcm_hw_params_set_channels(snd_pcm_t *, snd_pcm_hw_params_t *, unsigned);
extern int snd_pcm_hw_params_set_rate(snd_pcm_t *, snd_pcm_hw_params_t *, unsigned, int);
extern int snd_pcm_hw_params_set_period_size_near(snd_pcm_t *, snd_pcm_hw_params_t *,
                                                  snd_pcm_uframes_t *, int *);
extern int snd_pcm_hw_params_set_buffer_size_near(snd_pcm_t *, snd_pcm_hw_params_t *,
                                                  snd_pcm_uframes_t *);
extern int snd_pcm_hw_params(snd_pcm_t *, snd_pcm_hw_params_t *);
extern int snd_pcm_sw_params_malloc(snd_pcm_sw_params_t **);
extern void snd_pcm_sw_params_free(snd_pcm_sw_params_t *);
extern int snd_pcm_sw_params_current(snd_pcm_t *, snd_pcm_sw_params_t *);
extern int snd_pcm_sw_params_set_start_threshold(snd_pcm_t *, snd_pcm_sw_params_t *,
                                                 snd_pcm_uframes_t);
extern int snd_pcm_sw_params_set_avail_min(snd_pcm_t *, snd_pcm_sw_params_t *,
                                           snd_pcm_uframes_t);
extern int snd_pcm_sw_params(snd_pcm_t *, snd_pcm_sw_params_t *);
extern int snd_pcm_prepare(snd_pcm_t *);
extern snd_pcm_sframes_t snd_pcm_writei(snd_pcm_t *, const void *, snd_pcm_uframes_t);
extern snd_pcm_sframes_t snd_pcm_readi(snd_pcm_t *, void *, snd_pcm_uframes_t);
extern snd_pcm_sframes_t snd_pcm_avail_update(snd_pcm_t *);
extern int snd_pcm_wait(snd_pcm_t *, int);
extern int snd_pcm_drain(snd_pcm_t *);
extern int snd_pcm_drop(snd_pcm_t *);
extern const char *snd_strerror(int);
extern int snd_pcm_info_malloc(snd_pcm_info_t **);
extern void snd_pcm_info_free(snd_pcm_info_t *);
extern int snd_pcm_info(snd_pcm_t *, snd_pcm_info_t *);
extern const char *snd_pcm_info_get_name(const snd_pcm_info_t *);
extern int snd_pcm_info_get_stream(const snd_pcm_info_t *);
extern const char *snd_pcm_info_get_id(const snd_pcm_info_t *);

typedef struct _snd_ctl snd_ctl_t;
typedef struct _snd_ctl_card_info snd_ctl_card_info_t;
typedef struct _snd_ctl_elem_list snd_ctl_elem_list_t;
typedef struct _snd_ctl_elem_info snd_ctl_elem_info_t;
typedef struct _snd_ctl_elem_value snd_ctl_elem_value_t;
typedef struct _snd_ctl_elem_id snd_ctl_elem_id_t;

extern int snd_ctl_open(snd_ctl_t **, const char *, int);
extern int snd_ctl_close(snd_ctl_t *);
extern int snd_ctl_card_info_malloc(snd_ctl_card_info_t **);
extern void snd_ctl_card_info_free(snd_ctl_card_info_t *);
extern int snd_ctl_card_info(snd_ctl_t *, snd_ctl_card_info_t *);
extern const char *snd_ctl_card_info_get_id(const snd_ctl_card_info_t *);
extern const char *snd_ctl_card_info_get_name(const snd_ctl_card_info_t *);
extern const char *snd_ctl_card_info_get_mixername(const snd_ctl_card_info_t *);
extern int snd_ctl_elem_list_malloc(snd_ctl_elem_list_t **);
extern void snd_ctl_elem_list_free(snd_ctl_elem_list_t *);
extern int snd_ctl_elem_list(snd_ctl_t *, snd_ctl_elem_list_t *);
extern unsigned int snd_ctl_elem_list_get_count(const snd_ctl_elem_list_t *);
extern int snd_ctl_elem_list_alloc_space(snd_ctl_elem_list_t *, unsigned int);
extern void snd_ctl_elem_list_free_space(snd_ctl_elem_list_t *);
extern void snd_ctl_elem_list_get_id(const snd_ctl_elem_list_t *, unsigned int,
                                     snd_ctl_elem_id_t *);
extern unsigned int snd_ctl_elem_id_get_numid(const snd_ctl_elem_id_t *);
extern const char *snd_ctl_elem_id_get_name(const snd_ctl_elem_id_t *);
extern int snd_ctl_elem_id_malloc(snd_ctl_elem_id_t **);
extern void snd_ctl_elem_id_free(snd_ctl_elem_id_t *);
extern int snd_ctl_elem_info_malloc(snd_ctl_elem_info_t **);
extern void snd_ctl_elem_info_free(snd_ctl_elem_info_t *);
extern int snd_ctl_elem_info(snd_ctl_t *, snd_ctl_elem_info_t *);
extern void snd_ctl_elem_info_set_id(snd_ctl_elem_info_t *, const snd_ctl_elem_id_t *);
extern unsigned int snd_ctl_elem_info_get_count(const snd_ctl_elem_info_t *);
extern int snd_ctl_elem_info_get_type(const snd_ctl_elem_info_t *);
extern long snd_ctl_elem_info_get_min(const snd_ctl_elem_info_t *);
extern long snd_ctl_elem_info_get_max(const snd_ctl_elem_info_t *);
extern int snd_ctl_elem_value_malloc(snd_ctl_elem_value_t **);
extern void snd_ctl_elem_value_free(snd_ctl_elem_value_t *);
extern int snd_ctl_elem_read(snd_ctl_t *, snd_ctl_elem_value_t *);
extern int snd_ctl_elem_write(snd_ctl_t *, snd_ctl_elem_value_t *);
extern void snd_ctl_elem_value_set_id(snd_ctl_elem_value_t *, const snd_ctl_elem_id_t *);
extern void snd_ctl_elem_value_set_integer(snd_ctl_elem_value_t *, unsigned int, long);
extern long snd_ctl_elem_value_get_integer(const snd_ctl_elem_value_t *, unsigned int);

#define PCM_PLAYBACK 0
#define PCM_CAPTURE 1
#define ACCESS_RW_INTERLEAVED 3
#define FORMAT_S16_LE 2

static int fail(const char *what, int err)
{
    printf("ALSA-PROBE-FAIL %s err=%d (%s)\n", what, err, snd_strerror(err));
    return 1;
}

static int ctl_set_volume(int volume, int print)
{
    snd_ctl_t *ctl = NULL;
    snd_ctl_card_info_t *ci = NULL;
    snd_ctl_elem_list_t *list = NULL;
    snd_ctl_elem_id_t *id = NULL;
    snd_ctl_elem_info_t *ei = NULL;
    snd_ctl_elem_value_t *ev = NULL;
    int err, found = 0;

    err = snd_ctl_open(&ctl, "default", 0);
    if (err < 0) {
        printf("ALSA-CTL-OPEN-FAIL err=%d (%s)\n", err, snd_strerror(err));
        return err;
    }
    snd_ctl_card_info_malloc(&ci);
    err = snd_ctl_card_info(ctl, ci);
    if (err < 0) {
        snd_ctl_close(ctl);
        return fail("card-info", err);
    }
    if (print)
        printf("ALSA-CTL-CARD id=%s name=%s mixer=%s\n",
               snd_ctl_card_info_get_id(ci), snd_ctl_card_info_get_name(ci),
               snd_ctl_card_info_get_mixername(ci));

    snd_ctl_elem_list_malloc(&list);
    snd_ctl_elem_list(ctl, list);
    unsigned int count = snd_ctl_elem_list_get_count(list);
    snd_ctl_elem_list_alloc_space(list, count);
    snd_ctl_elem_list(ctl, list);
    snd_ctl_elem_id_malloc(&id);
    snd_ctl_elem_info_malloc(&ei);
    snd_ctl_elem_value_malloc(&ev);
    if (print)
        printf("ALSA-CTL-LIST count=%u\n", count);
    int found_switch = 0;
    for (unsigned int i = 0; i < count; i++) {
        snd_ctl_elem_list_get_id(list, i, id);
        const char *ename = snd_ctl_elem_id_get_name(id);
        if (strcmp(ename, "Master Playback Switch") == 0) {
            /* The mute switch is the second element a real snd_mixer
             * expects beside the volume.  Prove it enumerates, reads and
             * round-trips. */
            snd_ctl_elem_info_set_id(ei, id);
            if ((err = snd_ctl_elem_info(ctl, ei)) < 0)
                return fail("switch-info", err);
            if (print)
                printf("ALSA-CTL-SWITCH numid=%u type=%d count=%u\n",
                       snd_ctl_elem_id_get_numid(id),
                       (int)snd_ctl_elem_info_get_type(ei),
                       snd_ctl_elem_info_get_count(ei));
            snd_ctl_elem_value_set_id(ev, id);
            if ((err = snd_ctl_elem_read(ctl, ev)) < 0)
                return fail("switch-read", err);
            if (print)
                printf("ALSA-CTL-SWITCH-READ l=%ld r=%ld\n",
                       snd_ctl_elem_value_get_integer(ev, 0),
                       snd_ctl_elem_value_get_integer(ev, 1));
            snd_ctl_elem_value_set_integer(ev, 0, 0);
            snd_ctl_elem_value_set_integer(ev, 1, 0);
            if ((err = snd_ctl_elem_write(ctl, ev)) < 0)
                return fail("switch-write", err);
            if ((err = snd_ctl_elem_read(ctl, ev)) < 0)
                return fail("switch-readback", err);
            if (print)
                printf("ALSA-CTL-SWITCH-MUTED l=%ld r=%ld\n",
                       snd_ctl_elem_value_get_integer(ev, 0),
                       snd_ctl_elem_value_get_integer(ev, 1));
            snd_ctl_elem_value_set_integer(ev, 0, 1);
            snd_ctl_elem_value_set_integer(ev, 1, 1);
            if ((err = snd_ctl_elem_write(ctl, ev)) < 0)
                return fail("switch-unmute", err);
            found_switch = 1;
            continue;
        }
        if (strcmp(ename, "Master Playback Volume") != 0)
            continue;
        found = 1;
        snd_ctl_elem_info_set_id(ei, id);
        err = snd_ctl_elem_info(ctl, ei);
        if (err < 0)
            return fail("elem-info", err);
        if (print)
            printf("ALSA-CTL-ELEM numid=%u name=%s count=%u min=%ld max=%ld\n",
                   snd_ctl_elem_id_get_numid(id), snd_ctl_elem_id_get_name(id),
                   snd_ctl_elem_info_get_count(ei),
                   snd_ctl_elem_info_get_min(ei), snd_ctl_elem_info_get_max(ei));
        snd_ctl_elem_value_set_id(ev, id);
        err = snd_ctl_elem_read(ctl, ev);
        if (err < 0)
            return fail("elem-read", err);
        if (print)
            printf("ALSA-CTL-READ l=%ld r=%ld\n",
                   snd_ctl_elem_value_get_integer(ev, 0),
                   snd_ctl_elem_value_get_integer(ev, 1));
        snd_ctl_elem_value_set_integer(ev, 0, volume);
        snd_ctl_elem_value_set_integer(ev, 1, volume);
        err = snd_ctl_elem_write(ctl, ev);
        if (err < 0)
            return fail("elem-write", err);
        printf("ALSA-CTL-WRITE volume=%d\n", volume);
        err = snd_ctl_elem_read(ctl, ev);
        if (err < 0)
            return fail("elem-readback", err);
        printf("ALSA-CTL-READBACK l=%ld r=%ld\n",
               snd_ctl_elem_value_get_integer(ev, 0),
               snd_ctl_elem_value_get_integer(ev, 1));
    }
    snd_ctl_close(ctl);
    if (!found) {
        printf("ALSA-PROBE-FAIL no-master-volume\n");
        return -1;
    }
    if (!found_switch) {
        printf("ALSA-PROBE-FAIL no-master-switch\n");
        return -1;
    }
    return 0;
}

static int pcm_open_checked(snd_pcm_t **pcm, int print)
{
    int err = snd_pcm_open(pcm, "default", PCM_PLAYBACK, 0);
    if (err < 0) {
        printf("ALSA-PROBE-OPEN-FAIL err=%d (%s)\n", err, snd_strerror(err));
        return err;
    }
    if (print) {
        snd_pcm_info_t *inf = NULL;
        snd_pcm_info_malloc(&inf);
        if (snd_pcm_info(*pcm, inf) == 0)
            printf("ALSA-PROBE-INFO id=%s name=%s\n",
                   snd_pcm_info_get_id(inf), snd_pcm_info_get_name(inf));
        snd_pcm_info_free(inf);
        printf("ALSA-PROBE-OPEN-OK\n");
    }
    return 0;
}

static int mode_play(int freq, int ms, int volume)
{
    snd_pcm_t *pcm = NULL;
    snd_pcm_hw_params_t *hp = NULL;
    snd_pcm_sw_params_t *sw = NULL;
    int err, dir;
    snd_pcm_uframes_t period = 2048, buffer = 32768;

    err = ctl_set_volume(volume, 0);
    if (err < 0)
        return fail("ctl", err);
    err = pcm_open_checked(&pcm, 1);
    if (err < 0)
        return fail("pcm-open", err);

    snd_pcm_hw_params_malloc(&hp);
    if ((err = snd_pcm_hw_params_any(pcm, hp)) < 0)
        return fail("hw-any", err);
    if ((err = snd_pcm_hw_params_set_access(pcm, hp, ACCESS_RW_INTERLEAVED)) < 0)
        return fail("hw-access", err);
    if ((err = snd_pcm_hw_params_set_format(pcm, hp, FORMAT_S16_LE)) < 0)
        return fail("hw-format", err);
    if ((err = snd_pcm_hw_params_set_channels(pcm, hp, 2)) < 0)
        return fail("hw-channels", err);
    dir = 0;
    if ((err = snd_pcm_hw_params_set_rate(pcm, hp, 48000, dir)) < 0)
        return fail("hw-rate", err);
    dir = 0;
    if ((err = snd_pcm_hw_params_set_period_size_near(pcm, hp, &period, &dir)) < 0)
        return fail("hw-period", err);
    if ((err = snd_pcm_hw_params_set_buffer_size_near(pcm, hp, &buffer)) < 0)
        return fail("hw-buffer", err);
    if ((err = snd_pcm_hw_params(pcm, hp)) < 0)
        return fail("hw-params", err);
    snd_pcm_sw_params_malloc(&sw);
    if ((err = snd_pcm_sw_params_current(pcm, sw)) < 0)
        return fail("sw-current", err);
    if ((err = snd_pcm_sw_params_set_start_threshold(pcm, sw, buffer)) < 0)
        return fail("sw-start", err);
    if ((err = snd_pcm_sw_params(pcm, sw)) < 0)
        return fail("sw-params", err);
    if ((err = snd_pcm_prepare(pcm)) < 0)
        return fail("prepare", err);
    printf("ALSA-PROBE-HW rate=48000 channels=2 format=S16_LE access=RW_INTERLEAVED period=%lu buffer=%lu volume=%d\n",
           (unsigned long)period, (unsigned long)buffer, volume);

    int total = 48000 * ms / 1000;
    int16_t *chunk = malloc(period * 4);
    int done = 0, chunks = 0, polled = 0;
    while (done < total) {
        int n = total - done;
        if ((snd_pcm_uframes_t)n > period)
            n = (int)period;
        for (int i = 0; i < n; i++) {
            double t = (double)(done + i) / 48000.0;
            int16_t v = (int16_t)(0.5 * 32767.0 * sin(2.0 * M_PI * freq * t));
            chunk[2 * i] = v;
            chunk[2 * i + 1] = v;
        }
        int off = 0;
        while (off < n) {
            snd_pcm_sframes_t w = snd_pcm_writei(pcm, chunk + 2 * off, n - off);
            if (w == -EPIPE) {
                printf("ALSA-PROBE-XRUN recover\n");
                if ((err = snd_pcm_prepare(pcm)) < 0)
                    return fail("xrun-prepare", err);
                continue;
            }
            if (w == -EAGAIN) {
                if ((err = snd_pcm_wait(pcm, 1000)) < 0)
                    return fail("wait", err);
                polled = 1;
                continue;
            }
            if (w < 0)
                return fail("writei", (int)w);
            off += (int)w;
        }
        done += n;
        chunks++;
        if (!polled && done >= (int)buffer) {
            if ((err = snd_pcm_wait(pcm, 1000)) < 0)
                return fail("wait", err);
            snd_pcm_sframes_t avail = snd_pcm_avail_update(pcm);
            if (avail < 0)
                return fail("avail-update", (int)avail);
            printf("ALSA-PROBE-POLL-OK avail=%ld\n", (long)avail);
            polled = 1;
        }
    }
    printf("ALSA-PROBE-WRITE-OK frames=%d chunks=%d period=%lu\n",
           total, chunks, (unsigned long)period);
    if ((err = snd_pcm_drain(pcm)) < 0)
        return fail("drain", err);
    printf("ALSA-PROBE-DRAIN-OK\n");
    snd_pcm_close(pcm);
    free(chunk);
    snd_pcm_hw_params_free(hp);
    snd_pcm_sw_params_free(sw);
    printf("ALSA-PROBE-OK\n");
    return 0;
}

static int mode_capture(int freq, int ms, const char *path)
{
    snd_pcm_t *pcm = NULL;
    snd_pcm_hw_params_t *hp = NULL;
    snd_pcm_sw_params_t *sw = NULL;
    int err, dir;
    snd_pcm_uframes_t period = 2048, buffer = 131072;
    err = snd_pcm_open(&pcm, "default", PCM_CAPTURE, 0);
    if (err < 0) {
        printf("ALSA-CAPTURE-OPEN-FAIL err=%d (%s)\n", err, snd_strerror(err));
        return 1;
    }
    snd_pcm_info_t *inf = NULL;
    snd_pcm_info_malloc(&inf);
    if (snd_pcm_info(pcm, inf) == 0)
        printf("ALSA-CAPTURE-INFO id=%s name=%s stream=%d\n",
               snd_pcm_info_get_id(inf), snd_pcm_info_get_name(inf),
               snd_pcm_info_get_stream(inf));
    snd_pcm_info_free(inf);
    snd_pcm_hw_params_malloc(&hp);
    if ((err = snd_pcm_hw_params_any(pcm, hp)) < 0)
        return fail("cap-hw-any", err);
    if ((err = snd_pcm_hw_params_set_access(pcm, hp, ACCESS_RW_INTERLEAVED)) < 0)
        return fail("cap-hw-access", err);
    if ((err = snd_pcm_hw_params_set_format(pcm, hp, FORMAT_S16_LE)) < 0)
        return fail("cap-hw-format", err);
    if ((err = snd_pcm_hw_params_set_channels(pcm, hp, 2)) < 0)
        return fail("cap-hw-channels", err);
    dir = 0;
    if ((err = snd_pcm_hw_params_set_rate(pcm, hp, 48000, dir)) < 0)
        return fail("cap-hw-rate", err);
    dir = 0;
    if ((err = snd_pcm_hw_params_set_period_size_near(pcm, hp, &period, &dir)) < 0)
        return fail("cap-hw-period", err);
    if ((err = snd_pcm_hw_params_set_buffer_size_near(pcm, hp, &buffer)) < 0)
        return fail("cap-hw-buffer", err);
    if ((err = snd_pcm_hw_params(pcm, hp)) < 0)
        return fail("cap-hw-params", err);
    snd_pcm_sw_params_malloc(&sw);
    if ((err = snd_pcm_sw_params_current(pcm, sw)) < 0)
        return fail("cap-sw-current", err);
    if ((err = snd_pcm_sw_params_set_avail_min(pcm, sw, 1024)) < 0)
        return fail("cap-sw-avail", err);
    if ((err = snd_pcm_sw_params_set_start_threshold(pcm, sw, 1)) < 0)
        return fail("cap-sw-start", err);
    if ((err = snd_pcm_sw_params(pcm, sw)) < 0)
        return fail("cap-sw-params", err);
    if ((err = snd_pcm_prepare(pcm)) < 0)
        return fail("cap-prepare", err);
    printf("ALSA-CAPTURE-HW rate=48000 channels=2 format=S16_LE access=RW_INTERLEAVED period=%lu buffer=%lu hz=%d\n",
           (unsigned long)period, (unsigned long)buffer, freq);

    FILE *f = fopen(path, "wb");
    if (!f) {
        printf("ALSA-CAPTURE-FILE-FAIL path=%s\n", path);
        return 1;
    }
    int total = 48000 * ms / 1000;
    int16_t *chunk = malloc(period * 4);
    int done = 0, polls = 0, xruns = 0;
    int peak = 0;
    double sum = 0.0;
    while (done < total) {
        int n = total - done;
        if ((snd_pcm_uframes_t)n > period)
            n = (int)period;
        snd_pcm_sframes_t r = snd_pcm_readi(pcm, chunk, (snd_pcm_uframes_t)n);
        if (r == -EPIPE) {
            xruns++;
            printf("ALSA-CAPTURE-XRUN recover\n");
            if ((err = snd_pcm_prepare(pcm)) < 0)
                return fail("cap-xrun-prepare", err);
            continue;
        }
        if (r == -EAGAIN) {
            if ((err = snd_pcm_wait(pcm, 1000)) < 0)
                return fail("cap-wait", err);
            polls++;
            continue;
        }
        if (r < 0)
            return fail("cap-readi", (int)r);
        for (int i = 0; i < (int)r; i++) {
            int v = chunk[i * 2];
            if (v < 0)
                v = -v;
            if (v > peak)
                peak = v;
            sum += v;
        }
        fwrite(chunk, 4, (size_t)r, f);
        done += (int)r;
    }
    fclose(f);
    printf("ALSA-CAPTURE-WRITE-OK frames=%d path=%s\n", done, path);
    printf("ALSA-CAPTURE-STATS frames=%d peak=%d mean=%.1f polls=%d xruns=%d\n",
           done, peak, done ? sum / done : 0.0, polls, xruns);
    if ((err = snd_pcm_drop(pcm)) < 0)
        return fail("cap-drop", err);
    snd_pcm_close(pcm);
    free(chunk);
    snd_pcm_hw_params_free(hp);
    snd_pcm_sw_params_free(sw);
    int ok = done == total && peak > 500;
    printf("ALSA-CAPTURE-%s frames=%d\n", ok ? "OK" : "FAIL", done);
    return ok ? 0 : 1;
}

static int mode_probe(void)
{
    snd_pcm_t *pcm = NULL;
    int err = pcm_open_checked(&pcm, 0);
    if (err < 0)
        return 1;
    printf("ALSA-PROBE-OPEN-OK\n");
    snd_pcm_close(pcm);
    printf("ALSA-PROBE-OK\n");
    return 0;
}

static int mode_timer(void)
{
    int fd = open("/dev/snd/timer", O_RDWR);
    if (fd < 0) {
        printf("ALSA-TIMER-OPEN-FAIL errno=%d\n", errno);
        return 1;
    }
    struct snd_timer_select sel;
    memset(&sel, 0, sizeof sel);
    sel.id.dev_class = SNDRV_TIMER_CLASS_GLOBAL;
    sel.id.device = SNDRV_TIMER_GLOBAL_SYSTEM;
    if (ioctl(fd, SNDRV_TIMER_IOCTL_SELECT, &sel) < 0) {
        printf("ALSA-TIMER-SELECT-FAIL errno=%d\n", errno);
        return 1;
    }
    struct snd_timer_info info;
    memset(&info, 0, sizeof info);
    if (ioctl(fd, SNDRV_TIMER_IOCTL_INFO, &info) < 0) {
        printf("ALSA-TIMER-INFO-FAIL errno=%d\n", errno);
        return 1;
    }
    struct snd_timer_params params;
    memset(&params, 0, sizeof params);
    params.ticks = 1;
    params.queue_size = 64;
    if (ioctl(fd, SNDRV_TIMER_IOCTL_PARAMS, &params) < 0) {
        printf("ALSA-TIMER-PARAMS-FAIL errno=%d\n", errno);
        return 1;
    }
    if (ioctl(fd, SNDRV_TIMER_IOCTL_START, 0) < 0) {
        printf("ALSA-TIMER-START-FAIL errno=%d\n", errno);
        return 1;
    }
    usleep(5000);
    struct snd_timer_status st;
    memset(&st, 0, sizeof st);
    if (ioctl(fd, SNDRV_TIMER_IOCTL_STATUS, &st) < 0) {
        printf("ALSA-TIMER-STATUS-FAIL errno=%d\n", errno);
        return 1;
    }
    struct snd_timer_read rd;
    memset(&rd, 0, sizeof rd);
    if (read(fd, &rd, sizeof rd) < 0) {
        printf("ALSA-TIMER-READ-FAIL errno=%d\n", errno);
        return 1;
    }
    ioctl(fd, SNDRV_TIMER_IOCTL_STOP, 0);
    close(fd);
    printf("ALSA-TIMER-OK id=%s name=%s resolution=%lu ticks=%u\n",
           info.id, info.name, (unsigned long)info.resolution, rd.ticks);
    return 0;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("ALSA-PROBE-UID uid=%d gid=%d\n", (int)getuid(), (int)getgid());
    if (!getenv("ALSA_CONFIG_PATH"))
        setenv("ALSA_CONFIG_PATH", "/disk/etc/alsa-min.conf", 1);
    if (argc >= 2 && strcmp(argv[1], "ctl") == 0) {
        int err = ctl_set_volume(100, 1);
        if (err < 0)
            return 1;
        printf("ALSA-CTL-OK\n");
        return 0;
    }
    if (argc >= 5 && strcmp(argv[1], "play") == 0)
        return mode_play(atoi(argv[2]), atoi(argv[3]), atoi(argv[4]));
    if (argc >= 2 && strcmp(argv[1], "probe") == 0)
        return mode_probe();
    if (argc >= 5 && strcmp(argv[1], "capture") == 0)
        return mode_capture(atoi(argv[2]), atoi(argv[3]), argv[4]);
    if (argc >= 2 && strcmp(argv[1], "timer") == 0)
        return mode_timer();
    fprintf(stderr, "usage: %s ctl|probe|timer|capture <hz> <ms> <file>|play <hz> <ms> <volume>\n", argv[0]);
    return 2;
}
