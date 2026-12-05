# Audio lane evidence — ALSA mmap + mixer (2026-12-05)

All numbers below were produced on this host with `QEMU_SLOTS=1`,
`TEST_TMPDIR=/tmp/opencode/audio-full`, one guest at a time.  Host has no
`/dev/kvm` (QEMU TCG) and other lanes ran 5–10 concurrent guests, so the
serial-timing gates are noisy here; the load average is recorded per gate.

## Green gates (committed on branch `audio-full`)

| Gate | Result | Evidence |
|---|---|---|
| `make test-audio` | **PASS exit 0** | `gaps: B=23 A=10 C=20 master=30; 330/303 power ratio=345.1` |
| `make test-audio-alsa` | **PASS exit 0** | `volume_ratio=16.43 mute_ratio=0.018 mixer_ratio=0.73`; mixer lists 2 elements |
| `make test-audio-mmap` (new) | **PASS exit 0** | 1 kHz/880 Hz/700 Hz in the WAV; `REWIND-OK`, `FORWARD-OK`, `REWIND-TEST-OK`; 4 negotiation sizes |
| `make test-audio-session` | **PASS exit 0** | libpulse vol25=0.04 mute=0.018 simple=0.669; libasound vol25=0.06 mute=0.004 |

## New capability: ALSA mmap playback (zero copy)

The playback substream now advertises `SNDRV_PCM_INFO_MMAP|MMAP_VALID` and
negotiates `SNDRV_PCM_ACCESS_MMAP_INTERLEAVED` beside RW interleaved.  A plain
`mmap(2)` of `/dev/snd/pcmC0D0p` serves:

* the real 128 KiB HDA DMA ring at offset `0x0`;
* a read-only status page at `0x8000_0000` (32-bit timespec) / `0x8200_0000`
  (64-bit timespec) carrying live `state`, `hw_ptr` and timestamp;
* a read/write control page at `0x8100_0000` / `0x8300_0000` carrying the
  client-owned `appl_ptr` and `avail_min`.

There is no `SNDRV_PCM_IOCTL_MMAP` in the Linux UAPI — the pages are plain
mmaps.  The audio pump task and every pointer query fold the published span
into the DMA producer, apply the master copy gain in place and feed the
monitor FIFO only when a capture client is live.  `SNDRV_PCM_IOCTL_CHANNEL_INFO`
describes the interleaved S16LE stereo channel areas, which the hw plugin
requires before it accepts mmap access.

Measured client trace (`make test-audio-mmap`, real `libasound.so.2`):

```
ALSA-MMAP-ACCESS mmap=0 rw=0
ALSA-MMAP-HW access=0 period=2048 buffer=32768
ALSA-MMAP-STATE after-prepare=2
ALSA-MMAP-STATE after-start=3
ALSA-MMAP-WRITE-OK frames=57600 period=2048 commits=29 xruns=0
ALSA-MMAP-DRAIN-OK
ALSA-MMAP-OK frames=57600
```

Page mapping trace (each page really installed):

```
map_pcm off=0x80000000 len=0x1000 (status, PROT_READ)
map_pcm off=0x81000000 len=0x1000 (control, PROT_RW)
map_pcm off=0x0        len=0x20000 (data ring, PROT_RW)
```

### REWIND / FORWARD

`SNDRV_PCM_IOCTL_REWIND` moves the producer back by at most the
queued-but-unplayed span and zeroes the rewound tail; `FORWARD` commits real
silence and is `ENOTTY` on RW access (no client-visible pointer).  On the mmap
path the client owns `appl_ptr` and has already moved it before the ioctl, so
the kernel must not publish it again — doing so applied the rewind twice and
made libasound's next `avail` negative (EPIPE).  `hda::update_played` clamps
the LPIB-derived read pointer to the producer so a rewind never reads as a
hardware underrun.

Measured (`mmap-probe rewind 1200`):

```
ALSA-MMAP-FILL ok=4096
ALSA-MMAP-STATE after-fill=3
ALSA-MMAP-REWINDABLE frames=4096
ALSA-MMAP-REWIND-OK frames=2048
ALSA-MMAP-AVAIL after-rewind=14336
ALSA-MMAP-REWRITE-OK frames=2048
ALSA-MMAP-FORWARDABLE frames=11072
ALSA-MMAP-FORWARD-OK frames=2048
ALSA-MMAP-REWIND-TEST-OK
```

### Period/buffer negotiation

`mmap-probe hwparams` asks for four (period, buffer) pairs; the kernel echoes
the chosen whole-period buffer and clamps the period to the BDL's 2048 frames:

```
want=1024/8192   got=2048/8192
want=2048/16384  got=2048/16384
want=2048/32768  got=2048/32768
want=4096/32768  got=2048/32768
ALSA-MMAP-HWPARAMS-OK cases=4
```

A one-period write drains at every size.  The 2048-frame period and the
8192..32768-frame buffer are the hardware BDL truth; a 1024-frame period is
correctly reported as unsupported rather than faked.

### xrun / prepare / drain

* Underrun: the DMA passing the producer sets XRUN, stops the stream and zeros
  the free ring; the RW gate's deliberate 880 Hz pause proves prepare/recover.
* Overrun: a producer that keeps the ring at `stop_threshold` sets XRUN.
* `PREPARE`/`DROP` reset both the kernel pointers and the shared control page.
* `DRAIN` waits (bounded) for the engine to consume every queued frame.

## Mixer control surface

Two elements instead of one, so `snd_mixer`/`alsamixer`/`amixer` see a volume
and a mute:

```
ALSA-CTL-LIST count=2
ALSA-CTL-ELEM numid=1 name=Master Playback Volume count=2 min=0 max=100
ALSA-CTL-SWITCH numid=2 type=1 count=2
ALSA-CTL-SWITCH-READ l=1 r=1
ALSA-CTL-SWITCH-MUTED l=0 r=0
```

`Master Playback Switch` drives the codec output-amp mute and the software
mixer master mute together.

## Not done, with reasons

* **Multiple playback substreams.** The controller has one DAC and one stream
  descriptor, so independent ALSA substreams would be fiction.  The
  multi-client path is the bounded software mixer (`/dev/audio`, PulseAudio,
  32 client slots).  `make test-audio-alsa` and `make test-audio-session` also
  require a second `pcmC0D0p` open to return `EBUSY`, which an exposed
  multi-substream device would contradict.
* **PulseAudio SHM/memfd transport.** The in-tree server negotiates protocol
  v20 without the SHM feature flag, so real `libpulse` keeps every memblock
  in-band on the AF_UNIX stream and interoperates (proven by
  `make test-pulse` and `make test-audio-session`).  There is no `/dev/shm`
  dependency to satisfy.

## `make test-pulse` — one marginal assertion, host-load limited

Three runs of identical binaries (load average 16–21, 9–10 foreign guests):

| run | kernel | `mute_ratio` | `amp500` | `simple_ratio` | verdict |
|---|---|---|---|---|---|
| 1 | stop_threshold on | 0.126 | 0.03 | 0.26 | FAIL (mute + amp) |
| 2 | stop_threshold on | 0.125 | 0.24 | 0.11 | FAIL (mute) |
| 3 | stop_threshold off (A/B) | 0.106 | 0.13 | 0.94 | FAIL (mute) |

Thresholds are `mute <= 0.10` and `0.08 <= amp500 <= 0.60`; the recorded idle
host reference (`tests/pulse/evidence-2026-12-02-monitor-settle/README.md`) is
`mute_ratio=0.0632`, `amp_500=0.1117`.

`amp500` moves 0.03 → 0.24 (8×) with the same binaries, so that leg is host
noise.  `mute_ratio` sits at 0.106–0.126 in all three runs regardless of the
stop-threshold A/B, and the mute path
(`hda::set_master_volume(0,0)` codec amp mute + bounded copy gain 0) is
byte-identical to main `742a8929`.  Every other check in the gate passes on
both BIOS and UEFI (auth, protocol v20, introspection, playback, resampling,
`pa_simple`, real `pactl`, monitor capture).  This gate is **not claimed
green**; the smallest next step is to give the muted 660 Hz stream the same
explicit drain settle that the monitor loop received in `36bd0f98`, or rerun
on an idle host.

## Files

* `kernel/src/alsa.rs` — UAPI, mmap pages, REWIND/FORWARD, two-element mixer.
* `kernel/src/hda.rs` — `alsa_ring_pa`, `alsa_gain_span`, `alsa_commit`,
  `alsa_zero_span`, `alsa_rewind_frames`, read-pointer clamping.
* `kernel/src/linux.rs` — `mmap()` of `ROLE_SND_PCM`/`ROLE_SND_PCM_CAPTURE`
  into a `VMA_SND_PCM` (driver-owned shared pages).
* `kernel/src/audio.rs` — pump services the mmap producer each iteration.
* `tests/audio/mmap_probe.c`, `tests/audio/mmap_test.py` — the mmap gate.
* `tests/audio/alsa_probe.c`, `tests/audio/alsa_test.py` — two-element mixer.
* `docs/DRIVERS.md`, `AGENTS.md` — measured status.
