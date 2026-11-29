# Firefox audio + guest NSS evidence, 2026-11-29

This directory records the two Firefox gates that remain blocked on the
current TCG host.  Neither file is a PASS claim.

## `window-audio` (blocked)

Image: `build/firefox-window-audio-bios.img` from commit `a9d9ffc5` inputs
(2048 MiB hybrid, q35, TCG).  The harness starts the native PulseAudio server
with `/disk/etc/pulse-cookie`, then launches the normal sandboxed e10s window
at `file:///disk/window-audio.html`.

Observed evidence (`audio-serial-excerpt.log`, from a full 640 KiB serial
transcript):

```
PULSE-SERVER-READY path=/tmp/pulse/native version=20 hda=yes capture=no
[Parent 4: Main Thread]: D/cubeb Starting cubeb server...
[Parent 4: Main Thread]: D/cubeb media.audioipc.shm_area_size: 0
lt-diag ... rename ... AudioIPC Server ... AudioIP~ver RPC
lt-diag ... rename ... AudioIPC Server ... AudioIP~allback
WAYLAND-TITLE client=0 id=51 title="FERRUM-AUDIO LOADING — Mozilla Firefox"
[4] Sandbox: SandboxBroker: denied op=open ... path=/lib/x86_64-linux-gnu/libavcodec.so.63 for pid=129
```

Absent from the full transcript: `PULSE-CLIENT-ACCEPT`, `PULSE-STREAM-NEW`,
`AudioIPC Client` thread names, and `FERRUM-AUDIO DONE`.  The page sets the
loading title, but the media element never reaches `playing`; no Pulse client
is created and QEMU's WAV capture remains empty.

The decoder process (pid 129, a media/RDD process) is denied host
`libavcodec.so.63` paths by its own broker policy; the file content process
also traps `lstat`/`stat`/`openat` on `/disk/firefox-audio.wav` through the
SIGSYS broker path.  This is a Firefox media/AudioIPC sandbox blocker, not a
native Pulse protocol failure.

The native Pulse protocol fix in `f23a179a` is separately verified with real
libpulse in a probe image: `pactl list short clients`, `pactl list short sinks`
and `pactl list sinks` all exit 0 (the client-list reply previously ended in
`Connection failure: Protocol error`).

## `window-nss` (blocked)

Host-side NSS import proof (same PKCS#12 and CA as the image):

```
certutil -L -d sql:<profile>/default  ->  Ferrum Client  u,u,u
certutil -K -d sql:<profile>/default  ->  <0> rsa ... Ferrum Client
certutil -L ...                       ->  FerrumOS Window Net Test CA  C,,
```

The HTTPS listener is started with `ssl.CERT_REQUIRED` and `--client-ca`; the
first guest run is `nss-gate-first-run.log`.  Result:

```
FAIL window: window: timed out waiting for Firefox to map ...
FAIL HTTPS: no trusted request reached the listener
FAIL NSS client cert: the listener received no client certificate (key4.db/cert9.db not used)
```

The image build itself succeeded and contains the imported client identity.
The run was starved by FFS2 COW commits of 97-112 s on this loaded host; a
second attempt that copied the profile to `/tmp` before launch also failed
(the native copy did not finish inside 180 s).  No guest NSS/client-cert claim
is made.  The smallest next step is to rerun this gate on a host with KVM or a
fast FFS2 commit path; the HOST half of the import is proven.

## SHA-256s of the captured report files

See `SHA256SUMS`.
