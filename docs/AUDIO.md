# Intel HDA audio: one hardware stream, bounded software mixer

Status: **QEMU-verified playback**, multiple simultaneous clients mixed in
software to the single 48 kHz S16LE stereo Intel HDA output stream.  There is
no capture/microphone, no HDMI/DP audio, no hotplug, no ALSA/PulseAudio/OSS
compatibility and no physical-hardware validation.

Executable sources are authoritative: `kernel/src/hda.rs` (controller, codec,
ring), `kernel/src/audio.rs` (clients, resampling, gain, ioctls),
`kernel/src/devfs.rs` (nodes), `user/programs/audiotone.rs`,
`user/programs/audiocontrol.rs`, `user/programs/tone.rs` and
`tests/audio/audio_test.py`.

## What works

- Intel HDA PCI function discovery (vendor `0x8086`, class `04:03`, plus the
  device-id allow-list `0x2668`, `0x293E`, `0x15C8`, `0x1C98`, `0x0F04`,
  `0x811C`, `0x9C20`, `0xA170`, `0x43C8`, `0x51C8`).
- Memory decoding/bus-master DMA enable; BAR0 identity-mapped when below the
  64 GiB identity limit, otherwise through the private kernel-only PCD/NX
  window at `0xFFFF_C500_0000_0000`.
- Controller reset, bounded `STATESTS` codec poll, CORB/RIRB verbs and
  root/AFG/widget enumeration.  QEMU's codec tree is not hard-coded.
- One output stream descriptor (`SDO0`, index 4), stream tag 1, one 128 KiB
  physically contiguous PCM ring, sixteen 8 KiB BDL entries (IOC on the last).
- Fixed hardware format 48 kHz, S16LE, stereo (`STREAM_FORMAT_48K_S16_2CH`).
  The driver logs `GCAP`/`OSS`, selects the first output converter and an
  output-capable pin, and opens the output amp at maximum gain.  It does not
  claim 5.1/7.1, multiple hardware endpoints or HDMI/DP.
- `/dev/audio` with up to eight per-task playback clients, a canonical
  48 kHz stereo ring per client, 44.1 kHz linear resampling, mono/stereo
  conversion, per-client left/right volume and mute, master left/right volume
  and mute, and explicit drain/close.
- `/dev/audioctl` for mixer/format/statistics control through the documented
  FerrumOS ioctl ABI (not OSS).
- `make test-audio`: two QEMU boots (controller and no controller), three
  simultaneous tones, pan/mute/master controls, a 44.1 kHz mono client, a
  separate 880 Hz underrun-pause client, WAV spectral analysis and clean
  shutdown.

`/dev/audio` and `/dev/audioctl` appear only when the controller is usable.
The hardware-format and "one stream" claims are proven only for QEMU's
`intel-hda`/`hda-duplex` model.

## PCI and MMIO

QEMU q35 exposes the controller as `8086:2668` at `00:04.0` with a 16 KiB
BAR0 (typically `0xFEBF0000`, below the identity-map limit, so the normal path
is identity-mapped).  The PCI command register gets `MEM | BUS_MASTER` before
any register access.

The high-BAR path is the same pattern as NVMe/AHCI/DRM: each 4 KiB page is
mapped with `PRESENT | WRITE | PCD | NX` into a private kernel PML4 slot.
Linux task PML4s copy that slot (PML4 indices 384..=394) as supervisor-only
pages; user mappings are never created for MMIO.  With a low BAR, firmware
MTRRs must have marked the region uncached, as with the other PCI drivers.

### Controller bring-up

1. Enter and leave reset through `GCTL.RESET` with bounded delays.
2. Clear stale `STATESTS`, disable `INTCTL`, then poll `STATESTS` for a codec
   address (0..14) for at most 500 ms.
3. Program CORB/RIRB base addresses (128-byte aligned zeroed pages), select
   256 entries, reset `CORBRP`/`RIRBWP`, enable RIRB DMA and CORB run.
4. Every verb writes one command to the CORB ring, advances `CORBWP`, then
   waits at most 100 ms for `RIRBWP` to change and reads the 8-byte response.
   Every wait is bounded by the calibrated TSC; none can spin forever.
5. Verb encoding follows the HDA short/long rule: verb ids with bits 10:8 set
   (`0x7xx`, `0xFxx`) use a 12-bit id and 8-bit payload; `0x2xx`/`0x3xx` use a
   4-bit id and 16-bit payload.

### QEMU codec tree

The QEMU `hda-duplex` codec observed by the driver is:

| Node | Type | Role |
| --- | --- | --- |
| 0 | root | vendor/subsystem/revision, node count |
| 1 | Audio Function Group | function group capabilities |
| 2 | audio-out converter | playback DAC, stream format/stream id |
| 3 | pin complex (line out) | output-capable, connection list `{2}` |
| 4 | audio-in converter | capture ADC (not used) |
| 5 | pin complex (line in) | input-capable (not used) |

The driver walks the root node count, finds the first Audio Function Group,
logs every widget capability, picks the first audio-out converter, and picks
an output-capable pin preferring one whose connection list names that
converter, then line-out/speaker/headphone default-device classes.  Amplifier
setup is best-effort: the output amp is unmuted at maximum gain when present.
All user-visible gain/mute is applied by the kernel mixer, not a codec mixer
matrix.  The boot log reports `GCAP` and `OSS`; this implementation still uses
one converter/pin pair even if more stream descriptors exist.

## Stream programming

- Descriptor: SDO0, register base `0x80 + 4 * 0x20 = 0x100`.
- Controller format register and codec `SET_STREAM_FORMAT`: `0x0011`
  (48 kHz base, 16-bit, two channels).
- Codec `SET_CHANNEL_STREAMID`: `(tag << 4) | channel` = `0x10`.
- Pin control: output enable (`0x40`).
- BDL: sixteen 16-byte entries, each pointing at an 8 KiB slice of the
  128 KiB contiguous PCM buffer; the last entry has flags bit 0 set (IOC).
- `CBL` = 131072, `LVI` = 15, `BDLP` = 128-byte-aligned physical BDL page.
- The stream starts on the first mixer push.  `LPIB` is polled and folded into
  a monotonic consumed-byte counter.  If the DMA engine catches the producer
  during an idle underrun, the producer position is re-synchronized to the
  LPIB-derived read position; occupancy is never negative and a write never
  lands in a stale slot.
- The HDA ring push is non-blocking and returns a short count; the mixer owns
  all waiting policy.  There is no interrupt-driven completion or position
  timestamp yet.
- DMA memory comes from `pmm::alloc_contig`, is zeroed, and is addressed
  through the kernel identity map.  If `GCAP.64OK` is clear the driver rejects
  a buffer above 4 GiB instead of truncating an address.

## Clients, limits and lifecycle

`/dev/audio` is a char device (14:4) with one playback client **per task**.
Separate processes therefore get independent positions, format, gain and
mute.  Opening `/dev/audio` twice inside one task shares that task's client;
the native device path currently has no per-open driver hook that does not
also change the shared fd core.

| property | bound |
|---|---|
| simultaneous clients | 8 (boot-time allocations) |
| canonical ring per client | 16384 frames = 64 KiB |
| client memory | 512 KiB total, allocated once from the kernel heap |
| hardware ring | 128 KiB (32,768 frames, about 0.68 s) |
| queued output target | the full 128 KiB ring |
| silence cushion when dry | 4 KiB |
| mixer chunk | 512 frames |
| write call | at most 1 MiB, frame-aligned |
| blocked-writer wait | 250 ms, then short count / `EAGAIN` |
| close drain | 5 s bound |
| pulse/flush wait | 3 s bound |

A client is created by the first write or by `AUDIO_IOC_GET_CLIENT`.  If its
task becomes a zombie, the periodic mixer drains the remaining canonical
frames and reclaims the slot.  `AUDIO_IOC_CLOSE` performs the deterministic
clean close: mark end-of-stream, flush the resampler tail, drain the client
ring through the mixer, free the slot, and, when it was the last client, fill
the HDA ring with silence so an old tone cannot loop forever.

## Mixer architecture

1. User frames are copied in 1 KiB chunks with `copy_from_user`; the caller's
   page table is never used for DMA.
2. Each client keeps a canonical 48 kHz S16LE stereo ring.  Input is converted
   before it enters the ring:
   * stereo 48 kHz passes through;
   * mono 48 kHz is duplicated to both channels;
   * 44.1 kHz uses a per-client linear interpolator with Q32 phase and a
     one-input-frame lookahead;
   * mono 44.1 kHz does both.
3. A 5 ms low-priority BSP kernel task (`audiomix`, priority 12, created on
   first audio use because `hda::init` runs before `sched::init`) and every
   write path call the mixer.  The pump is demand driven and never waits for
   hardware while holding the audio lock.
4. Mixing sums the canonical frames of every client that currently has data.
   Per-client left/right gain (0..100), per-client mute and master left/right
   gain/mute are applied as `sample * client_vol * master_vol / 10000` in
   64-bit arithmetic, then saturated to S16.
5. The ring is filled to hardware capacity (128 KiB).  That is deliberate:
   the Intel codec has only an 8 KiB internal buffer, and a TCG guest can be
   descheduled for a long interval.  Filling the whole ring avoids splicing
   stale ring contents into the stream.  If all clients are momentarily dry,
   the mixer maintains a 4 KiB silence cushion.  Missing client data counts an
   underrun per pump and is mixed as silence.  With no clients and a running
   stream, the ring is filled with silence once.
6. Writes are bounded and non-overwriting: a full client ring yields a short
   write (or `EAGAIN` when nothing was consumed), counts an overrun and sleeps
   outside the lock.  No path holds the mixer lock across a sleep.  A slow or
   killed writer can stall only its own client.

## Device nodes

| node | number | purpose |
|---|---|---|
| `/dev/audio` | 14:4 | write S16LE PCM; per-task playback client and ioctls |
| `/dev/audioctl` | 10:200 | mixer/format/statistics control (`O_RDWR` or any access) |

Both nodes appear only when the HDA controller was brought up.  Without a
controller `/dev/audio` is absent and `open` fails with `ENOENT`; the mixer is
not initialised and no kernel audio task is created.  `/dev/audioctl` is a
FerrumOS-private device; it is **not** OSS `/dev/mixer` or `/dev/dsp`, has no
OSS ioctl numbers and provides no ALSA/Pulse compatibility.

## ABI

All structures are little-endian, naturally aligned and fixed-size.  Unknown
ioctls return `ENOTTY`.  Errors use Linux errno numbering in the driver core;
the native syscall layer maps them to native numbers.

### `/dev/audio`

| ioctl | value | argument |
|---|---|---|
| `AUDIO_IOC_GET_FORMAT` | `0x4101` | writes `AudioFormat` (16 B) |
| `AUDIO_IOC_SET_FORMAT` | `0x4102` | reads `AudioFormat` |
| `AUDIO_IOC_GET_GAIN` | `0x4103` | writes `AudioGain` (16 B) |
| `AUDIO_IOC_SET_GAIN` | `0x4104` | reads `AudioGain` (client field ignored) |
| `AUDIO_IOC_GET_CLIENT` | `0x4105` | writes `u32` client id |
| `AUDIO_IOC_GET_STATS` | `0x4106` | writes 26 x `u64` (208 B) |
| `AUDIO_IOC_CLOSE` | `0x4107` | none; drain and release the caller's client |

`AudioFormat`:

| offset | type | field |
|---|---|---|
| 0 | u32 | rate: 48000 or 44100 |
| 4 | u32 | channels: 1 or 2 |
| 8 | u32 | format: `1` = S16LE |
| 12 | u32 | frame_bytes: `channels * 2` (output of `GET_FORMAT`) |

`SET_FORMAT` (on `/dev/audio`) or `AUDIOCTL_IOC_SET_CLIENT_FORMAT` (on the
control node, by client id) is accepted only while the client ring is empty
and the client is not closing.  Unsupported rate/channel/format combinations
return `EINVAL`; a dirty stream returns `EBUSY`.  Writes must be a whole
number of frames of the negotiated format (`EINVAL` otherwise).

`AudioGain`:

| offset | type | field |
|---|---|---|
| 0 | u32 | client id |
| 4 | u32 | left volume 0..100 |
| 8 | u32 | right volume 0..100 |
| 12 | u32 | mute 0|1 |

### `/dev/audioctl`

| ioctl | value | argument |
|---|---|---|
| `AUDIOCTL_IOC_GET_INFO` | `0x4110` | writes 26 x `u64` (208 B) |
| `AUDIOCTL_IOC_SET_MASTER` | `0x4111` | reads `AudioGain` (client ignored) |
| `AUDIOCTL_IOC_SET_CLIENT` | `0x4112` | reads `AudioGain`, applies by id |
| `AUDIOCTL_IOC_QUERY_CLIENT` | `0x4113` | reads/writes 16 x `u64` (128 B) |
| `AUDIOCTL_IOC_FLUSH_SILENCE` | `0x4114` | none; wait for clients=0, replace queued audio with silence |
| `AUDIOCTL_IOC_SET_CLIENT_FORMAT` | `0x4115` | reads 8 x `u32`: client id, rate, channels, format, 4 pad |

`GET_INFO` / `GET_STATS` words (same layout; `GET_STATS` fills words 14..19
for the calling client, `GET_INFO` leaves them at `u32::MAX` / 0):

| word | meaning |
|---|---|
| 0 | ABI version = 1 |
| 1 | hardware rate = 48000 |
| 2 | hardware channels = 2 |
| 3 | hardware format = 1 (S16LE) |
| 4 | allocated client slots |
| 5 | master left volume |
| 6 | master right volume |
| 7 | master mute |
| 8 | active clients |
| 9 | mixed output frames |
| 10 | mixer underrun events |
| 11 | mixer overrun events |
| 12 | HDA ring bytes |
| 13 | stream started (0/1) |
| 14 | calling client id (`u32::MAX` for `GET_INFO`) |
| 15 | calling client buffered canonical frames |
| 16 | calling client underrun events |
| 17 | calling client overrun events |
| 18 | calling client canonical frames consumed by the mixer |
| 19 | calling client source bytes accepted |
| 20 | HDA producer bytes (`write_total`) |
| 21 | HDA LPIB-derived consumed bytes (`played_total`) |
| 22 | last LPIB value read |
| 23 | HDA stream running (0/1) |
| 24 | HDA hardware underrun detections |
| 25 | HDA stream broken (0/1) |

`QUERY_CLIENT` words:

| word | meaning |
|---|---|
| 0 | client id (input and output) |
| 1 | used |
| 2 | owner task id |
| 3 | rate |
| 4 | channels |
| 5 | format |
| 6 | left volume |
| 7 | right volume |
| 8 | mute |
| 9 | buffered canonical frames |
| 10 | canonical frames consumed |
| 11 | underruns |
| 12 | overruns |
| 13 | end-of-stream flag |
| 14 | source bytes accepted |
| 15 | reserved 0 |

`FLUSH_SILENCE` returns `EBUSY` while any client is still open.  It waits up
to 3 s for the queued mixed audio to play, then fills the HDA ring with
silence; this is the test/cleanup aid used before `shutdown`.

## User programs

`/bin/tone` remains the freestanding single-client smoke test: 440 Hz S16LE
stereo for one second, 0.75 s of trailing silence, one second of source data
(192000 bytes/48000 frames), then `AUDIO_IOC_CLOSE`.  It prints `TONE-*`
markers and exits 1 cleanly when `/dev/audio` is absent.

`/bin/audiotone freq ms channels rate amp vol_l vol_r pause_ms pause_at_ms`
is the configurable mixer client: it negotiates its format, applies its own
pan/gain, synthesizes a linearly interpolated 64-point sine, can pause at a
known frame to induce a client-buffer underrun, queries `AUDIO_IOC_GET_STATS`
and calls `AUDIO_IOC_CLOSE`.  It prints `AUDIOTONE-CLIENT`,
`AUDIOTONE-WRITE-OK`, `AUDIOTONE-CLOSE-OK` and `AUDIOTONE-OK`.

`/bin/audiocontrol info|gain|master|query|silence` drives `/dev/audioctl`:
per-client gain/mute by id, master gain/mute, client query, mixer info and the
silence flush.

## Build and test

```
make            # BIOS/UEFI images with the mixer and all three programs
make test-audio # q35 + intel-hda + hda-duplex + QEMU WAV backend
```

`make test-audio` boots twice:

1. With `-device intel-hda -device hda-duplex,audiodev=snd0,use-timer=off`
   and `-audiodev wav,id=snd0,path=build/audio.wav`.  It checks the HDA/mixer
   boot markers, runs the legacy `/bin/tone`, then spawns three simultaneous
   `/bin/audiotone` clients:
   * A: 523 Hz, 16 s, stereo 48 kHz, amplitude 12000, gain 100/50;
   * B: 659 Hz, 15 s, stereo 48 kHz, amplitude 7000, gain 100/100;
   * C: 330 Hz, 14 s, **mono 44.1 kHz**, amplitude 9000, no pause.
   While all three write, it runs `/bin/audiocontrol` to mute B, mute A,
   master-mute and unmute.  It collects the close markers, then spawns a
   separate 880 Hz, 2 s client that pauses for 1.5 s after 1.5 s of audio and
   resumes; its counter proves the underrun path without removing C from the
   simultaneous-mix window.  It checks the final mixer state (`clients=0`,
   underruns and overruns observed), flushes silence, takes a QMP screendump
   (`build/audio.ppm`) and shuts down.
2. Without the controller.  It checks that no HDA or mixer line is logged and
   that `/bin/tone` reports `TONE-OPEN-FAIL` and exits 1 (no panic).

After QEMU exits (the WAV backend finalizes its header in `fini_out`), the
test parses `build/audio.wav`, checks the PCM header and non-zero payload,
measures the baseline 440 Hz tone, and runs Goertzel windows over both
channels for 440/523/659/330/303 Hz.  It requires:

* all three clients active simultaneously;
* the 523 Hz client's left/right amplitude ratio near 2 and the centered
  clients near 1;
* the mono 330 Hz client equal in both channels;
* the 330/303 Hz power ratio far above 1 (a blind 44.1-as-48 stream would move
  the tone to 303 Hz);
* a 659 Hz mute gap while 523 Hz remains, a 523 Hz mute gap while 659 Hz
  remains, and a master-mute window between active windows (the 330 Hz gap is
  reported as extra evidence, while the deterministic underrun proof is the
  880 Hz client's counter);
* zero remaining clients, non-zero overrun accounting, a successful silence
  flush and a clean shutdown.

The captured WAV path is printed by the test (`build/audio.wav`), together
with its size, spectral metrics and the full serial log
(`build/audio-test.log`).

### PASS lines

The exact PASS lines produced by the test are:

```
PASS HDA PCI/BAR0/reset/codec STATESTS and CORB/RIRB widget enumeration
PASS one 48 kHz S16LE stereo HDA stream, 128 KiB/16-entry BDL, software mix
PASS 8 bounded client slots, independent positions/gain/mute, minimal pump task
PASS /dev/audioctl format negotiation: 48 kHz stereo + 44.1 kHz mono
PASS linear 44.1->48 kHz resampling and mono->stereo upmix
PASS per-client 100/50 pan, centered clients and 2:1 channel level evidence
PASS audioctl per-client mute gaps and master-mute window in the WAV
PASS deliberate 880 Hz client pause underrun and bounded-writer overruns
PASS AUDIO_IOC_CLOSE drain, final clients=0 and silence flush
PASS no controller: /dev/audio absent, mixer absent, tone exits cleanly
```

Reference run in this tree (QEMU 8.2, BIOS/q35, TCG, heavily loaded host):

- `build/audio.wav`: 8,917,416 bytes, PCM two-channel 16-bit at 44,100 Hz
  (QEMU resamples the guest's 48 kHz stream), 8,917,372 data bytes (50.55 s).
- Baseline `/bin/tone`: 1 s window, RMS 8436, peak 12000, positive-crossing
  estimate 436.0 Hz (test tolerance 430..450 Hz).
- Mixer windows: 504 total, 65 with all three clients active; amplitude ratios
  A(523) L/R = 2.001, B(659) = 1.0003, C(330 mono) = 1.0000; 330/303 power
  ratio = 317.5 (a blind 44.1-as-48 stream would be near 1).
- Gap windows: B mute 64, A mute 51, master mute 24; the informational C 330
  gap was 3 (the deterministic underrun proof is the separate client).
- Client counters: A 768000 frames (16.0 s), underruns 938, overruns 51;
  B 720000 frames (15.0 s), underruns 395, overruns 49; C 617400 source frames
  mono/44.1 kHz, underruns 724, overruns 62; 880 Hz underrun client 96000
  frames, underruns 289, overruns 6.  Final mixer info: `clients=0`,
  `mixed=1450129`, `underruns=2346`, `overruns=183`.
- HDA diagnostics at the end: `write=8599552 played=8472320 lpib=83712
  running=1 hw_underruns=249 broken=0`.  `hw_underruns` counts polls where the
  DMA read pointer had passed the producer (the deliberate pause plus a
  starved TCG guest); the stream stays running, the producer position is
  re-synchronized, and the capture remains valid.  Guest-time (`uptime`) is
  not a wall-clock reference under TCG starvation.
- `build/audio.ppm`: QMP screendump; `build/audio-test.log`: full two-boot
  transcript.

This is capture-side evidence from QEMU's WAV backend, not a recording of a
physical codec.  A WAV that is only a valid header with no non-zero samples is
a failure, not evidence.

## Explicit gaps (do not overclaim)

* No ALSA, PulseAudio, PipeWire, OSS or JACK ABI, and no `/dev/dsp`/`/dev/mixer`
  compatibility; applications must use the FerrumOS ioctls above.
* Playback only: no capture, microphone, ADC, loopback, monitor or record node.
* No HDMI/DP audio, S/PDIF, USB audio, Bluetooth audio or isochronous USB.
* No jack/HDMI hotplug, codec re-enumeration after boot or runtime power
  management; no suspend/resume.
* No hardware multi-stream test and no >stereo claim: QEMU `hda-duplex` capture
  is stereo and the driver uses one converter/pin pair.  More stream
  descriptors would still be software-mixed in this milestone.
* No hardware mixer/amp policy, per-codec gain tables or dB units; gain is
  linear 0..100 applied in kernel software.
* No DSP effects, equalizer, channel map beyond mono/stereo, or sample formats
  other than S16LE; no mmap, seek or timestamp/position reporting.
* No per-open client in one task and no cross-process shared client object;
  client lifetime is the task plus explicit `AUDIO_IOC_CLOSE`.  Concurrent
  writes from one task share one stream.
* No MSI/interrupt-driven completion; the stream is polled from the mixer task
  and write path.
* No real-hardware validation.  The high-BAR PCD mapping path is implemented
  but untested on physical HDA controllers; firmware MTRRs are assumed for the
  low-BAR identity path.

## Files

- `kernel/src/hda.rs` — controller, codec enumeration, BDL, non-blocking ring.
- `kernel/src/audio.rs` — bounded clients, resampler, gain/mute, ioctl ABI and
  the periodic mixer task.
- `kernel/src/devfs.rs` — `/dev/audio` and `/dev/audioctl` nodes/dispatch.
- `user/programs/tone.rs` — legacy native S16LE tone smoke test.
- `user/programs/audiotone.rs` — configurable native mixer client.
- `user/programs/audiocontrol.rs` — `/dev/audioctl` control CLI.
- `tests/audio/audio_test.py` — two-boot QEMU/WAV mixer validation.
- `Makefile` — `test-audio`.
