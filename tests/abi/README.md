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
`readv8_memfd`, `poll16_empty`, `regpoll16_empty`, `getpid_uid_gid`.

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
`poll16_empty / regpoll16_empty >= 1.10`.  The pipe rows are reported for
profiling but are not gated: pipe per-chunk bookkeeping dominates the saved
traps, and the ratio is host-load sensitive.  See `docs/NATIVE_API_PERF.md`
for methodology and caveats (QEMU TCG, shared host, guest TSC ticks).
