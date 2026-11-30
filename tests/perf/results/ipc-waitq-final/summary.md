# PTY / AF_UNIX wait-queue benchmark

Kernel: `opt-waitq` (pinned intrusive wait queues).
Host: QEMU 8.2.2, TCG, BIOS image, 1 vCPU, same boot per table; `waitmode`
selects `waitq` or the historical single-waiter `block_ticks(2)` path around
the identical static glibc probe.

## Idle single reader (two samples in one boot, medians)

| Workload | waitq | legacy | ratio |
|---|---:|---:|---:|
| PTY 1-byte ping-pong | 26 us | 28.5 us | 0.91x |
| PTY 4 MiB stream | 12.82 MiB/s | 3.22 MiB/s | **3.98x** |
| AF_UNIX 1-byte ping-pong | 26.5 us | 26 us | 0.98x |
| AF_UNIX 4 MiB stream | 31.2 MiB/s | 38.1 MiB/s | 0.82x |

The earlier 512 KiB sample measured PTY 4.85 vs 1.81 MiB/s (2.68x) and
AF_UNIX 10.0 vs 8.77 MiB/s (1.14x).  AF_UNIX throughput is reported as
parity/no-win: the host's TCG variance exceeds the difference.

## Four readers on one endpoint (n=20, one boot)

Each reader is forced to block before the writer sends (1.5 ms settle and a
runnable background task); the writer sends one byte per reader and waits for
four acks.

| Endpoint | waitq median | legacy median | ratio |
|---|---:|---:|---:|
| PTY | **442 us** | 1,612 us | 3.65x lower |
| AF_UNIX | **97 us** | 4,592 us | 47.3x lower |

Per-run minima: PTY 68/38 us, AF_UNIX 36/162 us (waitq/legacy).  The medians
are the one-waiter limitation: the scalar legacy slot wakes one reader and the
others wait for the timer.

## Loaded single reader

A `sched_yield` hog does not make the single-reader case slower on either
path; both direct-wake or fall through the empty-run-queue fast path.  This is
recorded as a negative (no claim) in `loaded-lat.log`.

## Files

* `serial.log` - the 33-command idle/throughput boot (two samples per mode).
* `multi.log` - the four-reader boot.
* `loaded-lat.log` - the background-hog single-reader boot.

Raw serial logs are the source of record; `us` values use the guest TSC
calibration and are indicative, while ratios are within one boot.
