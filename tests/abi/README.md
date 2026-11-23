# Native ABI M1/M2 probe

`native_abi_probe.rs` is the self-checking native-ABI probe for the vDSO
v2/v3 clock, the `SYS_READV`/`SYS_WRITEV` additions (M1) and the registered
poll sets `SYS_POLLSET_REGISTER`/`WAIT`/`FREE` (M2).  The same binary runs on
a pre-M1 kernel (new calls return `ENOSYS`, wrappers take the old path) and
on the candidate kernel, so each before/after row is measured by identical
code.

Rows: `clock_mono_vdso`, `clock_mono_trap`, `clock_real_vdso`,
`clock_real_trap`, `write4_pipe`, `writev4_pipe`, `read4_pipe`,
`readv4_pipe`, `write8_memfd`, `writev8_memfd`, `read8_memfd`,
`readv8_memfd`, `poll16_empty`, `regpoll16_empty`, `poll64_cheap`,
`regpoll64_cheap`, `getpid_uid_gid`.

Correctness checks cover: vDSO pid/ppid/uid/gid agreement, v3 seqlock/rate/
cap fields, monotonic-clock sanity and non-decreasing ring-3 reads,
sub-millisecond resolution, ring-3 extrapolation during a busy wait, trap
agreement and a lag bound, wall clock after 2020 and bad clock ids, readv/
writev round-trips and bounds, and the registered poll sets:
empty/ready/writable readiness, `POLLNVAL` after close, no following of a
reused descriptor number, readiness equal to `SYS_POLL`, pin release on
close and on `pollset_free` (a closed registered write end must still give
its peer HUP), handle validation, size limits, bad descriptors, spawn
isolation and `exec` teardown.

`abi_perf_test.py` injects the probe into a copy of `build/ferrumfs.img` at
`/disk/bin/abi-probe`, boots one QEMU/TCG guest per kernel, enforces the
`ABI-CHECK` lines and the within-boot performance thresholds, and writes
`results/<tag>/{baseline,candidate}.log` plus `summary.{md,json}`.

```sh
python3 tests/abi/abi_perf_test.py --no-build --reps 2 --tag current
python3 tests/abi/abi_perf_test.py --no-build --reps 2 \
    --baseline-kernel /path/to/pre-m2/kernel.bin --tag before-after
# or from the repo root:
make test-abi-perf
BASE_KERNEL=/path/to/pre-m2/kernel.bin make test-abi-perf
```

The gate thresholds are `clock_mono_trap / clock_mono_vdso >= 3`,
`write8_memfd / writev8_memfd >= 1.10`,
`read8_memfd / readv8_memfd >= 1.10` and
`poll16_empty / regpoll16_empty >= 1.10` and
`poll64_cheap / regpoll64_cheap >= 1.10`.  The memfd and poll rows are
measured with **paired per-iteration timing**: variant A and variant B are
timed inside the same iteration over 1,000-5,000 iterations with the order
alternated, and each row reports the minimum latency observed for that
variant.  A QEMU TCG host can change speed by ~10x between 50 ms windows and
a host preemption can add milliseconds to any single sample; summing
per-iteration times includes those stalls and made the same code's ratio
swing from 0.5 to 3x, while separate minimum-per-round timing let one row
catch a lucky window.  Per-iteration minima with alternating order gave
reproducible ratios in repeated boots (see `results/m2-final*`).

The `poll16_empty` row spends most of its time in the same shared pipe
readiness lock on both sides and still wins on the saved fd-table round trip
and copies (measured 1.55x, gated).  The `poll64_cheap` row uses 64
descriptors of one memfd (`dup2`ed), where readiness is a constant, so it
isolates what registration removes: one fd-table lookup + refcount pair and
16 bytes of user copy-in/out per descriptor (measured 1.84x, gated).  The registered rows fall back to `SYS_POLL` on a kernel
without `SYS_POLLSET_*`, so the baseline ratio is ~1 and the candidate ratio
is the API's measured win.

`clock_mono_vdso` is measured in three rounds with one cheap `getpid`
between rounds, which is what a real program does (a native time/identity
syscall re-anchors the vDSO page); the deliberate one-trap-per-window
fallback is exercised by the correctness checks, not by the benchmark.  See
`docs/NATIVE_API_PERF.md` for methodology and caveats (QEMU TCG, shared
host, guest TSC ticks, no hardware claim).
