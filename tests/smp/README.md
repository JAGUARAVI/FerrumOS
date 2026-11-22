# SMP tests

`tools/test_qemu.py` hard-codes `-smp 1`.  These tests boot the same images
with an explicit `-smp N` and assert on the kernel's own per-CPU counters.

Run from the repository root after `make image`:

```sh
python3 tests/smp/smp_test.py --image build/ferrum-bios.img --smp 1 \
    --log /tmp/ferrum-smp1.log
python3 tests/smp/smp_test.py --image build/ferrum-bios.img --smp 2 \
    --log /tmp/ferrum-smp2.log
python3 tests/smp/smp_test.py --image build/ferrum-bios.img --smp 4 \
    --log /tmp/ferrum-smp4.log
python3 tests/smp/smp_test.py --image build/ferrum-uefi.img --mode uefi --smp 4 \
    --log /tmp/ferrum-smp4-uefi.log
```

The `-smp N` run:

1. verifies the MADT/BSP line and, for N > 1, every `smp: cpu K apic K
   online` line;
2. verifies `scheduler: ... N CPU(s) online`;
3. waits for the boot-time `smp: stress` line (one CPU-bound kernel worker
   per online CPU, 400 ms) and requires at least two CPUs, including one AP,
   with non-zero per-CPU task-tick deltas;
4. waits for a complete two-second `smp: t=...` heartbeat and requires timer
   statistics for every online CPU;
5. rejects `KERNEL PANIC`, `KERNEL EXCEPTION`, `#UD`, `#GP` and
   `sched lock stall` in the transcript.

The transcript is written with `--log`; keep it as evidence.  The stress
task runs during boot before the shell input loop, so the whole test is
seconds rather than minutes.

`-smp 1` is the regression path used by `make test`: it must boot exactly as
before and must not print the per-CPU stats line (which is enabled only when
more than one CPU is online).
