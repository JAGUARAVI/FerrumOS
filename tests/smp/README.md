# SMP tests

`tools/test_qemu.py` hard-codes `-smp 1`.  These tests boot the same images
with an explicit `-smp N` and assert on the kernel's own per-CPU counters and
on the APIC/IPI evidence lines.

Run the complete M1 gate from the repository root:

```sh
make test-smp                 # -smp 1 + -smp 4 BIOS, -smp 4 UEFI, then 1-CPU suites
make test-smp SMP_REGRESS=0   # boot matrix only (faster)
```

Or run the harness directly after `make image`:

```sh
python3 tests/smp/smp_test.py --image build/ferrum-bios.img --smp 1 \
    --log build/smp1-bios.log
python3 tests/smp/smp_test.py --image build/ferrum-bios.img --smp 4 \
    --log build/smp4-bios.log
python3 tests/smp/smp_test.py --image build/ferrum-uefi.img --mode uefi --smp 4 \
    --log build/smp4-uefi.log
# M1 policy cap: 8 detected CPUs, four APs started, five CPUs online.
python3 tests/smp/smp_test.py --image build/ferrum-bios.img --smp 8 \
    --expect-online 5 --log build/smp8-bios.log
```

The `-smp N` run:

1. verifies the MADT/BSP line and, for online CPUs > 1, the BSP
   `xAPIC base ... uncached=1` line;
2. verifies every `smp: cpu K apic K online (LAPIC ... ver ... svr ...
   uncached=1 timer ... ticks/ms)` line, so each AP reached and enabled its
   own local APIC and calibrated its timer;
3. verifies `scheduler: ... N CPU(s) online`; `--expect-online` distinguishes
   detected MADT CPUs from the four-AP M1 policy cap;
4. parses `smp: tlb shootdown ok=1 rounds=... targets=... acks=...
   timeouts=0 us=...` and requires the exact online-peer count, every
   acknowledgement and no timeout;
5. waits for the boot-time `smp: stress` line (one CPU-bound kernel worker
   per online CPU, 400 ms); requires at least two CPUs, including one AP, with
   non-zero per-CPU task-tick deltas **and** non-zero `worker_runs` for every
   CPU, proving marked worker code, not just timer ticks, ran there;
6. waits for a complete two-second `smp: t=...` heartbeat and requires a
   non-zero timer count for every online CPU;
7. rejects `KERNEL PANIC`, `KERNEL EXCEPTION`, `#UD`, `#GP` and
   `sched lock stall` in the transcript.

The transcript is written with `--log`; keep it as evidence.  The stress
task runs during boot before the shell input loop, so the whole test is
seconds rather than minutes.

`-smp 1` is the regression path used by `make test`: it must boot exactly as
before and must not print the AP bring-up, stress or per-CPU heartbeat lines
(which are enabled only when more than one CPU is online).
