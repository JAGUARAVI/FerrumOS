# PulseAudio monitor-gain classification (2026-12-02)

`make test-pulse` failed once on branch `audio-session` with:

```
monitor: source volume 25% produced amplitude ratio 0.06
```

The threshold is `0.08 <= amp_500 <= 0.60`.  This directory records the
classification.

## Method

The QEMU serial/audio workload is identical; the only branch audio-path
changes were uid/gid startup prints in the native server and the real-libpulse
probe.  The monitor loop is `tests/pulse/pulse_monitor.c`.

## Measurements

| Tree | Monitor `amp_500` | Result |
|---|---|---|
| unmodified main `a1c34fc6` (clean worktree `audio-baseline`) | **0.4720** | PASS |
| `audio-session` pre-fix run 1 | **0.0595** | FAIL (0.06) |
| `audio-session` pre-fix rerun, same binaries | **0.3645** | PASS |
| `audio-session` with monitor drain settle (`36bd0f98`) | **0.1117** | PASS |

Full fixed metrics (BIOS+UEFI, `make test-pulse`):

```
RESULT: PASS
volume_ratio=10.651  mute_ratio=0.0632
monitor: frames=342016 peak=12000 mean=271.6
         p700=1.3605e15 p500=1.6962e13 p400=2.5382e11
         amp_500=0.11166 mute_400=0.01366
```

## Cause

`paplay` can return before the 900 ms stream has been consumed.  The monitor
loop changed the source volume/mute immediately after `paplay` exited, so the
700 Hz reference tail was sometimes attenuated by the 25% source gain along
with the 500 Hz phase.  That made `amp_500` depend on host scheduling: the
same binaries produced 0.0595 in one run and 0.3645 in another.  Main passed
because its run happened to win that race.

## Fix

`tests/pulse/pulse_monitor.c` now inserts an explicit 1.5 s settle after each
`paplay` before changing source volume or mute (`MONITOR-SETTLE phase=N
ms=1500`).  The threshold was **not** changed, and no kernel/server/audio gain
code changed.  The fixed ratio 0.1117 is the deterministic source-volume
result; the earlier 0.472 was the race-inflated reference value.
