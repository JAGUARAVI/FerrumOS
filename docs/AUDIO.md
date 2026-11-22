# Intel HDA audio (M1)

Status: **QEMU-verified M1 playback only**.  FerrumOS has no ALSA, PulseAudio,
PipeWire, OSS or Wayland audio stack.  `/dev/audio` is a FerrumOS character
device with a fixed raw PCM format; it is not an OSS-compatible `/dev/dsp`.
No real-hardware HDA controller has been tested, and the driver makes no
claim beyond the QEMU `intel-hda`/`hda-duplex` model.

## What works

- Intel HDA PCI function discovery (vendor `0x8086`, class `04:03`, plus a
  small device-id allow-list: `0x2668`, `0x293E`, `0x15C8`, `0x1C98`,
  `0x0F04`, `0x811C`, `0x9C20`, `0xA170`, `0x43C8`, `0x51C8`).
- Memory decoding and bus-master DMA enable; BAR0 mapped identity when it is
  below the 64 GiB identity-map limit, otherwise through the private
  kernel-only PCD/NX window at `0xFFFF_C500_0000_0000`.
- Controller reset and bounded polling of `STATESTS` for codec presence.
- CORB/RIRB command transport (256 entries; one zeroed page each) and a
  bounded per-verb timeout.
- Codec root/Audio Function Group/widget enumeration through verbs:
  `GET_PARAMETERS`, `GET_CONNECTION_LIST`, `GET_CONFIG_DEFAULT`,
  `SET_POWER_STATE`, `SET_AMP_GAIN_MUTE`, `SET_CHANNEL_STREAMID`,
  `SET_STREAM_FORMAT` and `SET_PIN_WIDGET_CONTROL`.
- One output stream: 48 kHz, signed 16-bit little-endian, two channels,
  stream tag 1 on the first output stream descriptor (SDO0, descriptor 4).
- A 128 KiB physically contiguous PCM ring split into sixteen 8 KiB BDL
  entries, with the completion interrupt bit set on the last entry (the
  driver is polled and does not enable the codec/controller interrupt).
- `/dev/audio` write path shared by the native and Linux ABIs, and the native
  `/bin/tone` smoke-test program.
- QEMU WAV-capture proof: `make test-audio`.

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
   Each wait is bounded by the calibrated TSC; none can spin forever.
5. Verb encoding follows the HDA short/long rule: verb ids with bits 10:8 set
   (`0x7xx`, `0xFxx`) use a 12-bit id and 8-bit payload; `0x2xx`/`0x3xx` use a
   4-bit id and 16-bit payload.

### QEMU codec tree

The QEMU `hda-duplex` codec reported by the driver is:

| Node | Type | Role |
| --- | --- | --- |
| 0 | root | vendor/subsystem/revision, node count |
| 1 | Audio Function Group | function group capabilities |
| 2 | audio-out converter | playback DAC, stream format/stream id |
| 3 | pin complex (line out) | output-capable, connection list `{2}` |
| 4 | audio-in converter | capture ADC (not used) |
| 5 | pin complex (line in) | input-capable (not used) |

The driver does not hard-code those node numbers.  It walks the root node
count, finds the first Audio Function Group, logs every widget capability,
picks the first audio-out converter, and picks an output-capable pin complex
preferring one whose connection list names that converter, then line-out,
speaker or headphone default-device classes.  Amplifier setup is best-effort:
the output amp is unmuted at maximum gain when the widget advertises one.
There is no volume/mixer control exposed to userland.

## Stream programming

- Descriptor: SDO0, register base `0x80 + 4 * 0x20 = 0x100`.
- Controller format register and codec `SET_STREAM_FORMAT`: `0x0011`
  (48 kHz base, 16-bit, two channels).
- Codec `SET_CHANNEL_STREAMID`: `(tag << 4) | channel` = `0x10`.
- Pin control: output enable (`0x40`).
- BDL: sixteen 16-byte entries, each pointing at an 8 KiB slice of the
  128 KiB contiguous PCM buffer; the last entry has flags bit 0 set (IOC).
- `CBL` = 131072, `LVI` = 15, `BDLP` = 128-byte-aligned physical BDL page.
- The stream starts on the first write.  `LPIB` is polled and folded into a
  monotonic consumed-byte count; writes block for at most 3 seconds for ring
  space and return a short count/EAGAIN rather than spinning forever.
- DMA memory is allocated with `pmm::alloc_contig`, zeroed, and addressed
  through the kernel identity map.  The 64 GiB identity map covers the QEMU
  1 GiB guest; if `GCAP.64OK` is clear the driver rejects a buffer above
  4 GiB instead of truncating an address.

## `/dev/audio` userland surface

The devtmpfs node appears only when a controller was successfully brought up.

```
open("/dev/audio", O_WRONLY)
write(fd, pcm_s16le_stereo_48k, bytes)
close(fd)
```

- Raw interleaved S16LE, 48 kHz, two channels.  There is no `ioctl` format
  negotiation, no channel/rate conversion, no mmap and no seek.
- Writes are blocking and bounded; the native and Linux ABI share
  `devfs::write` → `hda::write_user` → `copy_from_user` + ring copy.
- `read()` returns `EINVAL`: capture/microphone is not implemented.
- `FIONREAD` reports zero; poll reports writable whenever the controller is
  present.
- The major/minor pair is `14:4` following the conventional `/dev/audio`
  numbering, but the OSS API is **not** implemented.  Do not use OSS or ALSA
  ioctls.

`/bin/tone` is a freestanding native program (no libc, no allocation) that
writes exactly one second (192000 bytes, 48000 frames) of a 64-point 440 Hz
sine at amplitude 12000, then 0.75 s of silence.  The trailing silence is
larger than the 128 KiB BDL ring, so the repeating ring does not loop the tone
after a one-shot player exits.  It prints `TONE-OPEN-OK`, `TONE-WRITE-OK`,
`TONE-SILENCE-OK` and `TONE-OK`.

## Build and test

```
make            # BIOS/UEFI images plus /bin/tone in the embedded initrd
make test-audio # q35 + intel-hda + hda-duplex + QEMU WAV backend
```

The test boots twice:

1. With `-device intel-hda -device hda-duplex,audiodev=snd0` and
   `-audiodev wav,id=snd0,path=build/audio.wav`.  It checks the HDA boot
   markers, runs `run /bin/tone`, verifies the exit status, takes a QMP
   screendump (`build/audio.ppm`), waits for the queued ring to drain, then
   sends `shutdown`.
2. Without the controller.  It checks that no HDA line is logged, that
   `/bin/tone` reports `TONE-OPEN-FAIL` and exits 1 (no panic).

After QEMU exits (the WAV backend finalises its header in `fini_out`), the
test parses `build/audio.wav`, checks the PCM header, rejects an all-zero
payload, and computes RMS/peak/duration and positive-going zero crossings
for both channels.  It requires the fundamental to be near 440 Hz and the
tone duration to be about one second.  The transcript and markers are in
`build/audio-test.log`.

The exact PASS lines are:

```
PASS Intel HDA PCI device + BAR0 + controller reset + codec STATESTS
PASS CORB/RIRB verbs enumerate root/AFG/DAC/pin widgets
PASS stream format 48 kHz S16LE stereo, tag 1, SDO0, 16-entry BDL
PASS /dev/audio write path (native /bin/tone, 192000 bytes)
PASS QEMU WAV header and non-zero 440 Hz stereo payload
PASS no controller: /dev/audio absent, tone exits cleanly
```

Observed WAV evidence from the reference run is recorded below once the test
has been run in this tree (path, size, header, RMS, frequency).  A WAV that is
only a valid header with no non-zero samples is a failure, not evidence.

Reference run (QEMU 8.2.2, BIOS, q35, TCG, 1024 MiB, `make test-audio`):

- Controller `8086:2668` at `00:02.0`, BAR0 `0xfebf0000` identity-mapped,
  codec 0 vendor `0x1af40022`, AFG 1, DAC 2, line-out pin 3.
- `build/audio.wav`: 429144 bytes, RIFF/WAVE PCM two-channel 16-bit at
  44100 Hz (QEMU resampled the guest's 48 kHz stream), 429100 data bytes.
- Measured left and right channels: 1.000 s non-zero tone, RMS 8481,
  peak 12000, positive-going zero crossings 439.0 Hz.  The 0.75 s silence
  tail leaves the WAV repeating silence rather than the tone.
- `build/audio.ppm`: 1024x768 QMP screendump, 2063 bright samples.
- `build/audio-test.log`: full two-boot transcript and PASS lines.

This is capture-side evidence from QEMU's WAV backend, not a recording of a
physical codec.  It proves that the controller fetched real PCM from the
guest ring through the programmed BDL and that the codec produced a
non-zero stereo stream at the requested format.


## Known gaps (do not overclaim)

- Playback only; no capture, microphone, line-in, ADC or jack sense.
- No mixer, volume, mute, gain or per-stream routing policy.
- One controller, one codec, one output converter/pin, one stream tag.
- No hotplug, jack detection, codec re-enumeration or runtime power management.
- No HDMI/DP audio, S/PDIF, USB audio, Bluetooth audio or isochronous USB.
- No 44.1 kHz, 24/32-bit, float, multichannel or non-PCM formats.
- No MSI/interrupt-driven completion, position buffer, period-elapsed or
  timestamp reporting; LPIB polling only.
- No ALSA/PulseAudio/PipeWire/OSS API, no Wayland/PipeWire graph integration,
  and no `/dev/snd/*` nodes.
- No suspend/resume and no multiple open-file mixing; concurrent writers are
  serialized but a second writer has no independent stream.
- No real-hardware validation.  The high-BAR PCD mapping path is implemented
  but untested on physical HDA controllers; firmware MTRRs are assumed for the
  low-BAR identity path.
- The ring can underrun into silence if a writer pauses for long enough; there
  is no explicit underrun recovery policy beyond continuing at the ring
  position.

## Files

- `kernel/src/hda.rs` — driver, codec enumeration, stream, `/dev/audio` core.
- `kernel/src/devfs.rs` — synthetic `/dev/audio` node and dispatch.
- `kernel/src/main.rs` — probe order (`hda::init` before `vfs::init`).
- `kernel/src/linux.rs` — supervisor mapping slot copied into Linux PML4s.
- `user/programs/tone.rs` — native S16LE 48 kHz stereo tone writer.
- `tests/audio/audio_test.py` — two-boot QEMU/WAV validation.
- `Makefile` — `test-audio`.
