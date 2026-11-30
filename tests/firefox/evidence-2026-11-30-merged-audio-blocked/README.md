# Merged-kernel sandboxed audio check: AudioIPC still blocks

Date: 2026-11-30 (UTC).  Branch: `ffx-next`.  Merge `2a3cfc8d` brings main
`49925655` (AF_UNIX listener epoll wakeups + `EPOLLET` refill) onto the
Firefox lane; the separate futex lost-wake fix is `6cae1a9e`.  The strict
window-audio gate still fails, so this directory records the exact block, not
an audio PASS.

## Run

```
FERRUM_FIREFOX_RAM_PROFILE=1 FERRUM_FIREFOX_TCG_TB=1024 \
FERRUM_FIREFOX_SERIAL_TEE=.../merged-audio.serial \
python3 tests/firefox/firefox_test.py --mode bios \
  --stage window-audio-headless --timeout 2400 \
  --image build/firefox-audio-merged-bios.img --skip-image-build
```

The 2 GiB disk was rebuilt with `tools/mkdisk.py` from the already-extracted
valid FFS2 (`/firefox-profile-ram/default` full seeded store + audio runtime);
no full image build was repeated.  The kernel was the merged `2a3cfc8d` build
(10,458,248 bytes, 20,427 sectors) with the committed futex lost-wake fix and
a local, uncommitted `futex_wait` demand-zero pre-read experiment.

## Observed markers

* `PULSE-SERVER-READY path=/tmp/pulse/native version=20 hda=yes capture=no`.
* Content `Child 95` reaches `media.cubeb.sandbox: true` and
  `media.audioipc.stack_size: 262144`; media utility `Child 120` starts and
  probes the FFmpeg paths (`.62` in `/disk/firefox`, `/disk/lib`,
  `/disk/lib64`; `.61`/`libswresample`/`libavutil` in `/disk/firefox`, all
  ENOENT).
* The media state server now receives the content states:
  `LOADING, METADATA, DATA, CANPLAY, PLAYING`
  (`slow_requests=1`, `state_requests=6`).  This is the new part relative to
  the earlier sandboxed runs, whose state server saw zero requests.
* `Screenshot saved to: /tmp/ff-audio-headless.png`.
* **No** `PULSE-CLIENT-ACCEPT`, **no** `PULSE-STREAM-NEW`; the QEMU WAV is a
  44-byte header (`audio-qemu-header-only.wav`).
* The element never reaches `DONE`; `firefox_exit`/`clean_exit` are absent
  (the known TCG shutdown hang).

## Test report

`audio-headless-blocked.json` records `result: FAIL`,
`error: media element did not reach DONE; states [...]`,
`content_sandbox: enabled`, `sandbox_claim: true`,
`profile_mode: ram-copy`, `profile_copy_seconds: 7.68`,
`state_server_requests: {slow_requests: 1, state_requests: 6}`.

The full seeded profile (`places.sqlite`, `cert9.db`, `key4.db`, `prefs.js`,
audio `user.js`) was copied from the FFS2 to `/tmp/profile` in 7.68 s; profile
writes are RAM-only.  This is a bounded test strategy, not FFS2 persistence of
browser writes.

## Non-claims

This is a headless diagnostic: **no QMP pixel, toplevel, sandboxed-audio,
network-media, TLS, render-parity, GPU or physical-hardware claim**.  The
content sandbox is enabled; e10s is enabled.  The only observed audio PASS
remains the earlier non-sandboxed headless run
(`tests/firefox/evidence-2026-11-30-audio-nss/`, WAV RMS 4073, peak 12000,
784 Hz 250.88x neighbours).

## Remaining blocker

The content-side AudioIPC client context is created (`media.audioipc.stack_size`)
but the content->parent `ClientConnect`/socket handshake never reaches the
native Pulse server: no accept, no stream, no samples.  Main's AF_UNIX/epoll
fixes now let the content process, media utility and state HTTP requests
through, so the remaining failure is narrower than before, but the AudioIPC
client/event-loop handshake is still not observed.  The next probe should name
the parked AudioIPC client/RPC thread without scanning task tables from the
timer tick (the earlier targeted scan was removed as unsafe during fork).
