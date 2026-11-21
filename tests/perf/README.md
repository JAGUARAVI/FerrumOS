# ABI performance benchmarks

Matched native (`int 0x80`) versus Linux (`syscall`) workloads. See
`docs/ABI_PERFORMANCE.md` for methodology, results and caveats.

## Run

```sh
export PATH=$HOME/.cargo/bin:$PATH
make -j4
python3 tests/perf/run_bench.py --runs 5 --tag baseline
# edit kernel, rebuild, then:
python3 tests/perf/run_bench.py --runs 5 --tag opt
python3 tests/perf/compare.py tests/perf/results/baseline \
                              tests/perf/results/opt --label opt
```

`run_bench.py` needs `gcc`, `hostfs` (built automatically), `mkdisk.py`,
`stage1.bin`/`stage2.bin` and QEMU. It builds the static C benchmark with
`gcc -static -O2 -no-pie`, injects it and two data files into a copy of
`build/ferrumfs.img`, and boots one QEMU/TCG guest per run. Raw serial logs
and `summary.md`/`summary.json` are written under `results/<tag>/`.

`--quick` reduces counts by 10 for smoke tests. `--kernel PATH` selects a
`kernel.bin` to boot (used for the interleaved A/B runs), and
`--summarize DIR` re-summarizes existing `runN.log` files.

## Files

* `linux_abi_bench.c` - Linux side; raw `syscall` inline asm only inside
  timed loops, static glibc for output between loops.
* `run_bench.py` - build, inject, boot, drive, parse, aggregate.
* `compare.py` - pair-by-pair A/B ratios between two result directories.
* `patches/linux_abi_opt.patch` - baseline-to-optimized `kernel/src/linux.rs`.
* `results/` - committed raw logs used by `docs/ABI_PERFORMANCE.md`.

## Notes

* QEMU TCG only on this machine; cycles are guest TSC ticks, not real CPU
  cycles.
* `/disk` probes are FerrumFS + ATA PIO bound (tens of ms per write sync under
  TCG) and use small iteration counts. `/tmp` probes are heap-backed and carry
  the high counts.
* The native ABI has no fd write for regular files; native write rows use
  path-based `SYS_WRITE_FILE` and are not directly comparable to Linux
  `write(2)`.
* Use two run directories and `compare.py` for before/after claims; host load
  changes absolute cycles by up to ~2x between sessions.
