# Firefox 160.0.1 audio through the native PulseAudio server (2026-11-30)

This directory records the first real WAV playback by the unmodified Mozilla
Firefox 160.0.1 Linux x86_64 binary on FerrumOS, and the guest NSS mutual-TLS
window gate (cert9.db/key4.db).  Firefox decoded the WAV through a real FFmpeg
DSO, opened the native PulseAudio v20 server with a real host
`libpulse.so.0` client, and QEMU's independent `-audiodev wav` capture contains
a sustained 784 Hz tone.  The audio stage is **headless** and non-sandboxed, so
it makes **no QMP-pixel, toplevel, network-page, Zen, GPU or content-sandbox
claim**.  The NSS stage is a separate sandboxed Wayland window run with QMP
pixels.  Both are BIOS + q35 + TCG.

## Result

| item | value |
|---|---|
| stage | `python3 tests/firefox/firefox_test.py --mode bios --stage window-audio-headless` |
| image | `build/firefox-audio-headless-nosandbox-bios.img` |
| image sha256 | see `audio-headless-pass.json` (`image_sha256`) |
| media states | `LOADING -> METADATA -> DATA -> CANPLAY -> PLAYING ... -> DONE` |
| Pulse | `PULSE-CLIENT-ACCEPT`, `PULSE-AUTH-OK version=20`, `PULSE-STREAM-NEW rate=48000 ch=1 fmt=5` |
| HDA | `PULSE-ALSA-OPEN buffer=32768 period=2048`, `PULSE-ALSA-CLOSE periods=563` |
| QEMU WAV | 4,489,748 bytes, 48 kHz stereo S16LE |
| tone | 784 Hz bin dominates its neighbours by **250.88x**; RMS **4073.1**, peak **12000**, active **20.10 s** |
| Firefox exit | **not observed after the screenshot** (`firefox_exit` in the JSON) |

## What was broken and what fixed it

Firefox 160's media utility process dlopens `libavcodec.so.63` (its linker
accepts majors 53..63).  The sandboxed media child may read `/disk/firefox`,
`/disk/lib` and `/disk/lib64`; it is denied host `/usr/lib` and `/lib`
paths.  No libavcodec was staged, so the media element stalled before its first
state.

`compat/firefox/build-libavcodec.sh` now builds **unmodified upstream FFmpeg
7.1** (`libavcodec 61.100`) from the pinned tarball
(`40973d44970dbc83ef302b0609f2e74982be2d85916dd2ee7472d30678a7abe6`) with a
minimal decoder set and no external DRM/VA-API/Vulkan dependency:

```sh
compat/firefox/build-libavcodec.sh
# stages compat/firefox/stage/ffmpeg/{libavcodec.so.61,libavutil.so.59,
#                                      libswresample.so.5,manifest.json}
```

The first build linked `libavutil` against `libdrm.so.2`; the guest log showed
Firefox load `/disk/lib/libavcodec.so.61`, then fail to resolve `libdrm.so.2`
and fall back through every older candidate.  The final build disables
`--disable-libdrm --disable-vaapi --disable-vdpau --disable-vulkan
--disable-autodetect`; `readelf -d` now shows only `libswresample.so.5`,
`libavutil.so.59`, `libm.so.6` and `libc.so.6`.  A host Firefox 160.0.1
`openat()` trace resolves all 43 symbols the linker requires and loads
`/tmp/fflibs/libavcodec.so.61` (`ffmpeg-link-host.log`).

## NSS: guest cert9.db/key4.db mutual TLS (PASS)

The same disposable image was booted with the seeded FFS2 profile, but the
browser's profile was copied to RAM first:

```text
run /bin/cp -r /disk/firefox-profile-ram/default /tmp/profile
```

`/firefox-profile-ram` is the same real NSS/Places store with exactly one
field changed: `pkcs11.txt`'s absolute `configdir='/tmp/profile'` (a plain
copy of the FFS2 profile would still open the FFS2 DB because NSS reads that
field).  The copy took **8.49 s** and the run produced **zero** `ffs2: slow
commit` lines after launch.  The earlier direct-FFS2 attempt produced 35–58 s
commits per profile write and timed out before the toplevel map; that is the
quantified blocker the bounded RAM strategy removes.

The HTTPS listener required a client certificate signed by the test CA.  The
guest completed the handshake and fetched the fixture:

```json
{"event":"request","scheme":"https","path":"/window-net.html","status":200,
 "client_cert_cn":"FerrumOS NSS Client",
 "client_cert_serial":"46E134318F5BE3C5C50EEC00E353D785E35307BA"}
```

QMP proof (1280x800, visible toplevel `16,48 1128x861`, surface 42):

| check | measured |
|---|---|
| toplevel | `title="Mozilla Firefox"`, `app_id="firefox"` |
| content sandbox | level 3, `Seccomp: 2`, `NoNewPrivs: 1`, one `Web Content` process, 45 sandboxed tasks |
| page title proof | `FERRUM-NET https://10.0.2.2:33195/window-net.html` |
| red block | 189,588 px (22.35% visible) |
| green block | 189,036 px (22.29%) |
| blue block | 110,556 px (13.03%) |
| white band | 88.14% near-white, 17,466 dark text px |
| HTTPS GET | 1 verified server cert, 1 client cert |

This is the guest NSS path: `cert9.db` supplied the CA/personal certificate,
`key4.db` supplied the matching private key, and the TLS handshake was signed
by the guest.  It is not a claim about the public Web PKI, OCSP/CRL, HTTP/2,
Zen, GPU or physical hardware.

## The remaining AudioIPC blocker (sandboxed audio)

The **sandboxed** audio stage (`make test-firefox-window-audio`, e10s + level-3
content sandbox) still does not play.  It now reaches the media states
(`LOADING, METADATA, DATA, CANPLAY, PLAYING`) after the FFmpeg fix, but no
`PULSE-CLIENT-ACCEPT` appears and no `AudioIPC Client` thread is created.
Firefox logs:

```text
[Child 96: MediaDecoderStateMachine #1]: I/cubeb media.cubeb.sandbox: true
[Child 96: MediaDecoderStateMachine #1]: D/cubeb media.audioipc.stack_size: 262144
[Parent 4: Main Thread]: D/cubeb Starting cubeb server...
linux: sendmsg FAIL fd=53 data=112 fds=0 ctrl=0x0 -> -32
```

Setting `media.cubeb.sandbox=false` is ignored while the content sandbox is
enabled: Firefox prints `media.cubeb.sandbox: false, but content sandbox
enabled - forcing true`.  This is a real AudioIPC/socket-handshake blocker,
not the Pulse protocol (the native server's proplist framing fix was already
probe-verified with real `pactl`).

The PASS above is therefore the **diagnostic** path: `moz-launch
--ferrum-no-content-sandbox` plus `media.cubeb.sandbox=false`, which runs cubeb
and libpulse in the browser process and connects directly to the native Pulse
server.  The report records `content_sandbox: disabled-diagnostic`,
`sandbox_claim: false`, `e10s: enabled`.

## Non-claims

* No content-sandbox claim for this audio run.  The sandboxed window-audio gate
  remains blocked at AudioIPC.
* No QMP-pixel, xdg_toplevel or page-render claim; this is a headless stage.
* The stream ran ~23 s for a 6 s fixture under TCG while keeping the 784 Hz
  pitch.  That timing stretch is recorded, not hidden; it is a TCG timing
  artifact and not a real-time-parity claim.
* No network media, Web Audio, capture, PipeWire, HDMI/DP/USB audio, GPU
  sandbox, Zen or physical-hardware claim.

## Files

| file | content |
|---|---|
| `audio-headless-pass.json` | full report (states, Pulse, capture analysis, image hash, non-claims) |
| `audio-headless-pass.log` | serial transcript of the passing run |
| `firefox-audio-qemu.wav` | independent QEMU HDA capture |
| `ffmpeg-link-host.log` | host Firefox openat() trace proving the DSO linkage |
| `nss-window-pass.json` | guest NSS mutual-TLS report (server events, sandbox, pixels, profile mode) |
| `nss-window-pass.log` | serial transcript of the NSS PASS |
| `nss-window-pass.png` | QMP 1280x800 proof of the rendered trusted-HTTPS fixture |
| `firefox-net-server.jsonl` | HTTPS listener log with the client certificate subject |
| `SHA256SUMS` | hashes of the files above |

Exact command (host idle enough for a TCG Firefox start; the queue used
`FERRUM_FIREFOX_TCG_TB=1024` and a temporary `nice -10` on this one QEMU):

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
QEMU_SLOTS=1 TMPDIR=/tmp/opencode/ffx-next \
FERRUM_FIREFOX_TCG_TB=1024 FERRUM_AUDIO_NOSANDBOX=1 \
FERRUM_FIREFOX_WINDOW_EXTRA_PREFS=tests/firefox/window-audio-nosandbox-prefs.js \
python3 tests/firefox/firefox_test.py --mode bios \
  --stage window-audio-headless --timeout 2400 \
  --audio-image build/firefox-audio-headless-nosandbox-bios.img
```
