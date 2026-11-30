# FerrumOS boot tests

`tests/cases.txt` drives a real boot of FerrumOS under QEMU over the serial
console. `tools/test_qemu.py` is the runner; `make test` will call it once the
kernel image exists.

```
make test                                   # BIOS + UEFI, defaults
make test-bios                              # BIOS only
make test-uefi                              # UEFI only (OVMF)
python3 tools/test_qemu.py --image build/ferrum-bios.img --mode uefi \
        --screenshot build/screenshot.ppm --log build/test.log
```

## Hardware acceleration

The default remains QEMU TCG so a local run never changes emulation silently.
On a host with `/dev/kvm`, pass `--accel kvm` or set
`FERRUM_QEMU_ACCEL=kvm`; the harness then adds `-accel kvm -cpu host` instead
of the TCG CPU model, and the shared `tools/qemu-slots` wrapper honours the
same environment variable.  The BIOS and UEFI serial cases are identical in
both modes.

## What a run does

1. Starts `qemu-system-x86_64` (`-M q35 -cpu max -m 1024 -smp 1 -display none
   -no-reboot`) with the image attached as an IDE disk.
2. Serial is a **unix socket with `server=on,wait=on`**, so QEMU is paused until
   the harness connects and no boot output is ever lost. A second unix socket
   (`wait=off`) is the QEMU monitor, used for `screendump` and `quit`.
3. Waits (up to `--timeout`) for the shell prompt, then sends each case plus
   CRLF, waits for the prompt again and records the transcript.
4. Strips ANSI/VT escapes before matching. `expect:` patterns and panic
   detection run against the stripped text.
5. After the last case, asks the monitor for `screendump`, validates the PPM
   (P6 header, exact raster size, not all black, more than one colour) and
   saves it to `--screenshot`.
6. Terminates QEMU in a `finally` block (monitor `quit`, then SIGTERM/KILL),
   prints a PASS/FAIL summary and exits non-zero on any failure, timeout,
   panic or boot problem. Ctrl-C is handled the same way.

## Cases file

`tests/cases.txt`, one case per line. `#` comments and blank lines are
ignored.

| line | meaning |
|------|---------|
| `uname` | send `uname` + CRLF, wait for the prompt, record output |
| `expect:<regex>` | attaches to the previous command; it must match that command's output |
| `send:<text>` | send raw text + CRLF without waiting for a prompt (logins, passwords) |
| `sleep:<seconds>` | pause |

A plain command **passes** when the prompt arrives before the timeout, every
`expect:` attached to it matches, and the output contains no panic marker.
If the guest powers off (`shutdown`), a closed console after the command counts
as success rather than a missing prompt. `send:`/`sleep:` lines do not wait for
a prompt; `sleep:` shows as `SKIP`.

`expect:` values are Python regular expressions (MULTILINE), not literals:
escape `.` `(` `)` `+`.

## Pinned wait-queue gate

`tests/waitq/waitq_test.py` builds `tests/perf/ipc_waitq.c`, injects it into a
scratch FFS2 image and boots BIOS and UEFI.  It runs the kernel `waitqtest`
queue selftest (FIFO, head/middle/tail removal, duplicate task slots, batch
drain and waiter accounting) and then the probe's `gate` mode: reader wake,
multi-waiter wake, signal cancellation and reuse, write-before-read
lost-wakeup boundary, EOF, blocked socket/PTY writers, PTY multi-waiter and a
blocked `accept`.  Run it with `make test-waitq`.  The matched before/after
timing is separate (`make bench-ipc-waitq`).

## Prerequisites

* `qemu-system-x86_64` (Arch: `qemu-system-x86`; Debian: `qemu-system-x86`)
* For `--mode uefi`: OVMF 4 MiB firmware
  * `/usr/share/edk2/x64/OVMF_CODE.4m.fd`
  * `/usr/share/edk2/x64/OVMF_VARS.4m.fd`
  * Debian/Ubuntu install `ovmf`; Arch installs `edk2-ovmf` (same paths).
  The vars image is copied to a temp file and given to QEMU read-write, so the
  system template is never modified.
* Python 3.9+ (standard library only). No root, no KVM required.

BIOS mode uses QEMU's built-in SeaBIOS: the image's MBR must be bootable
(see `docs/ARCHITECTURE.md`). UEFI mode needs `EFI/BOOT/BOOTX64.EFI` on a FAT ESP.

## Kernel-stack runtime meter

`tests/stack/stack_meter_test.py` (`make test-stack`) boots the BIOS image,
repaints the shell task's 60 KiB kernel stack with `stack reset`, drives the
mount, `mount(2)`, `ps` and IPv4-fragment paths, and reads the
`STACK-MARK`/`STACK-ROW`/`STACK-LAST` lines from the shell's `stack` command.
The numbers are absolute bytes from `kstack_top` (they include the shell
command frames), not estimates.  The test runs on a disposable copy of the
image because `ffs2snap create` mutates `/disk`.

The static counterpart is `make check-stack` (part of `make test`); see
`docs/MEMORY.md` for the estimator's limits.

## Options

| flag | default | notes |
|------|---------|-------|
| `--image PATH` | required | raw disk image (`build/ferrum-bios.img`) |
| `--mode bios\|uefi` | `bios` | selects SeaBIOS or OVMF pflash |
| `--timeout SECONDS` | `120` | per step: boot prompt and each command |
| `--log PATH` | `build/qemu-test.log` | full transcript (boot output, per-case output, summary) |
| `--screenshot PATH` | temp file (deleted with the run) | post-run framebuffer PPM; pass a path to keep it |
| `--commands FILE` | `tests/cases.txt` | case list |
| `--qemu PATH` | `qemu-system-x86_64` | QEMU binary |
| `--memory MIB` | `1024` | guest RAM |
| `--keep` | off | keep temp sockets, screendumps, `qemu.stderr` |
| `--prompt REGEX` | `(?m)^ferrum:.*[#$>] ?$` | shell prompt |
| `--selftest` | off | exercise the harness against a mock guest (no image, no QEMU) |

`--selftest` spins up fake serial and monitor unix sockets, replays a scripted
mock shell, and checks ANSI stripping, case parsing, prompt matching, panic
detection, screenshot validation (including rejecting all-black and non-P6
files) and the monitor path. It is the way to validate changes to the harness
without a kernel:

```
python3 tools/test_qemu.py --selftest   # prints SELFTEST PASS, exit 0
```

## Failure handling

A run fails (exit 1) on any of: boot prompt not seen, a kernel panic string
(`PANIC`, `EXCEPTION`, `triple fault`), an unmatched `expect:`, a command
timeout, a missing/invalid/blank screenshot, or a QEMU launch error. Exit 130
means interrupted. QEMU stderr is appended to the log, and with `--keep` the
raw screendump and stderr file are kept for inspection.

## Troubleshooting

* **`QEMU waiting for connection`** — normal: `-serial ... wait=on` means QEMU
  holds the CPU until the harness connects. If it never continues, the socket
  path was not created (check `--keep` output for `serial.sock`).
* **`boot prompt not seen`** — the image did not boot. The log contains the raw
  serial bytes; with `--screenshot` you also get the framebuffer at failure
  time (SeaBIOS banner, OVMF "not found", a panic, etc.).
* **Immediate `guest exited during boot`** — the loader rejected the image.
  Verify the disk layout in `docs/ARCHITECTURE.md` and that the image is raw.
* **UEFI falls through to PXE** — the ESP has no `EFI/BOOT/BOOTX64.EFI`, or the
  image is not FAT. Check with `mdir -i build/ferrum-bios.img ::/EFI/BOOT`.
* **`OVMF ... not found`** — install the OVMF package or run BIOS mode.
* **Screenshot rejected as black** — the guest had already powered off, or the
  kernel never enabled a linear framebuffer. `--mode uefi` always has GOP; BIOS
  mode may fall back to VGA text (`fb_present = 0`), which QEMU still
  screendumps as text-mode pixels.
* **Everything times out** — confirm the kernel writes to COM1 and prints
  `ferrum:...#`; override with `--prompt '...'` for an earlier shell prompt.
* **Leftover sockets** — each run uses a fresh temp dir; with `--keep` remove it
  manually afterwards.
