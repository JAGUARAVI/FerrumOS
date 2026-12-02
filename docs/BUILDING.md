# Building, running and testing FerrumOS

FerrumOS builds from source with a Rust toolchain, a small set of host
utilities, and no root privileges, network access or cross-compiler beyond the
Rust targets. `make` produces userland, an embedded initrd, the kernel, two
boot loaders, a FAT32 ESP and two 512 MiB sparse hybrid disk images. QEMU is
the test bench; the tree contains no physical-machine test gate.

Status vocabulary: **Implemented** (code plus test gate), **Bounded** (works
within stated limits), **Partial**, **Not implemented**.

## Quick start

```sh
export PATH=$HOME/.cargo/bin:$PATH
make                 # userland, initrd, kernel, loaders, ESP, disk images
make run             # BIOS image in QEMU (KVM when /dev/kvm is usable)
make run-uefi        # UEFI image in QEMU with OVMF
make test            # harness selftest + BIOS + UEFI serial suites
make verify          # static image-layout checks, no boot
```

`make` writes only inside the tree (`build/`, `boot/uefi/obj/`,
`kernel/target/`); generated images are not tracked by git.

## Host prerequisites

| Tool | Used for | Notes |
|---|---|---|
| `rustc` + `cargo` | kernel and freestanding userland | Stable Rust, edition 2021. No nightly features and no crates.io dependency are used by the kernel. |
| Rust targets | kernel and userland | `x86_64-unknown-none` for the kernel; host `x86_64-unknown-linux-gnu` for freestanding userland linked `-nostdlib`, `-no-pie`, with `user/user.ld`. |
| `gcc` able to assemble 32-bit code, `ld`, `objcopy` | BIOS stage1/stage2 | `tools/build_boot.sh` uses `gcc -m32` and `ld -m elf_i386`; no 32-bit libc is linked. |
| `clang`, `lld-link`, `llvm-objcopy` | UEFI loader | Freestanding PE32+ `boot/uefi/BOOTX64.EFI`; no EDK2 or gnu-efi. |
| `qemu-system-x86_64` | run and test | `make run` uses KVM only when `/dev/kvm` is readable and writable, otherwise TCG with `-cpu max`. |
| `mtools`, `dosfstools` (`mkfs.vfat`) | FAT32 ESP | `mkfs.vfat` is normally in `/usr/sbin`; keep that directory on `PATH`. |
| `python3` (3.9 or newer) | initrd/disk images and test harness | Standard library only for the core harness. |
| OVMF 4 MiB (`OVMF_CODE.4m.fd`, `OVMF_VARS.4m.fd`) | `run-uefi`, `test-uefi` | Expected under `/usr/share/edk2/x64/`; override `OVMF_CODE`/`OVMF_VARS`. |
| Host `gcc` with static libc (and dynamic libc for `make test-linux`) | Linux-ABI probes | Probes are compiled on the host and injected into a temporary FFS2 image. |
| `curl` | TCP server test (optional) | The test falls back to a raw socket GET when `curl` is absent. |
| `curl`, `dpkg-deb`, host `xkbcomp`; libX11/libXcomposite headers | `make x11-artifacts`, `make test-x11` | Downloads and stages the pinned Ubuntu 24.04 Xwayland closure once; the test itself performs no network I/O. |

The vendored Boa engine and rustls transport are built from
`third_party/boa/vendor` and `third_party/tls/vendor` with `cargo --offline`;
those directories are part of the tree. `CC`, `LD` and `OBJCOPY` select the
UEFI tool names (for example `make uefi LD=lld-link-18`). The tree uses stable
Rust features; no `#![feature]` attributes are present. The kernel has one
in-tree path dependency (`kernel/ffs2_core`, a wrapper around
`ffs2/core/src`), not a crates.io dependency.

Evidence: `Makefile`, `kernel/Cargo.toml`, `kernel/.cargo/config.toml`,
`user/build.sh`, `tools/build_boot.sh`, `tools/build_uefi.sh`,
`third_party/boa/build.sh`, `third_party/tls/build.sh`.

## Build pipeline

`make` runs these steps in order; each step is also a target.

| Step | Command | Output |
|---|---|---|
| 1 | `./user/build.sh` (after Boa and TLS staging) | `build/user/*.elf`; each ELF is validated as static ET_EXEC at `USER_BASE + 4 MiB` (default mode), no interpreter and at most 1 MiB. The same script builds `/bin/ld-ferrum` and `build/nativedyn/` (native loader, `libferrumdemo.so`, static baseline, static-PIE and dynamic probes). |
| 2 | `python3 tools/mkinitrd.py -o build/initrd.img` | Deterministic FINITRD2/LZ4 initrd, embedded in the kernel with `include_bytes!`. |
| 3 | `cargo build --release` + `objcopy -O binary` | `build/kernel.bin`, linked at physical `0x01000000` (16 MiB) with a 64 MiB image+stack growth bound. |
| 4 | `./tools/build_boot.sh` | `build/stage1.bin` (512-byte MBR) and `build/stage2.bin` (64 sectors). |
| 5 | `bash tools/build_uefi.sh` | `boot/uefi/BOOTX64.EFI`. |
| 6 | `mkfs.vfat`, `mmd`, `mcopy` | `build/efi-fat.img`, 64 MiB FAT32 with `/EFI/BOOT/BOOTX64.EFI` and `/kernel.bin`. |
| 7 | `python3 tools/mkdisk.py` then `tests/net/fix_layout.py` | `build/ferrum-bios.img` and `build/ferrum-uefi.img`. |

`build/ffs2.img` is a separate 384 MiB FerrumFS2 image created by
`tools/mkffs2.py` with `/bin/js` and the system font stack (`/fonts`,
`/etc/fonts/fonts.conf`) injected; both hybrid images carry it as MBR
partition type `0x99` at LBA 135168. `build/initrd.img` and
`compat/artifacts/linux-hello` are compiled into the kernel, so both must
exist before the kernel cargo build. The Makefile builds them; deleting them
by hand breaks the kernel target.

Evidence: `Makefile` targets `$(USER_STAMP)`, `$(INITRD)`, `$(KERNEL_BIN)`,
`$(BOOT_STAMP)`, `$(UEFI_LOADER)`, `$(ESP_IMG)`, `$(BIOS_IMG)`,
`$(FFS2_IMG)`; `user/validate.sh`; `kernel/linker.ld`.

## Top-level targets

| Target | Builds or does |
|---|---|
| `make` / `make all` | Full build and prints both image paths. |
| `make image` | Both 512 MiB hybrid images plus the FFS2 image. |
| `make kernel` | initrd + kernel ELF + flat `build/kernel.bin`. |
| `make bios` | stage1 and stage2 only. |
| `make uefi` | `BOOTX64.EFI` only. |
| `make esp` | 64 MiB FAT32 ESP with the loader and kernel. |
| `make ffs2-image` / `make fs` | FerrumFS2 image; `fs` runs the host checker. |
| `make ffs2-inspect` / `make hostfs` | Host `ffs2-read`/`fsck.ffs2` inspection, or the host FFS2 `--put/--get/--ls/--check` tool. |
| `make run` / `make run-uefi` | Boot the BIOS or UEFI image in QEMU. |
| `make test` / `test-bios` / `test-uefi` | Harness selftest, the static task-stack gate and both firmware suites, or one suite. |
| `make test-stack` | Runtime kernel task-stack high-water meter (BIOS, QEMU TCG). |
| `make verify` | Static MBR, partition, kernel-placement and ESP checks for both images. |
| `make test-fonts` | Host check of the generated console table, font licenses, families and fontconfig aliases. |
| `make test-aslr` | Linux ASLR M1 variation and `ADDR_NO_RANDOMIZE` fixed layouts (BIOS, TCG). |
| `make clean` / `make distclean` | Remove generated binaries and images; `distclean` also removes `kernel/target/` and `build/`. |

Subsystem tests are separate targets (`test-net`, `test-fs`, `test-linux`,
`test-browser`, `test-desktop`, `test-usb`, `test-smp`, `test-ffs2`, ...).
`make test` deliberately does not run them; see the test matrix below.

Overridable variables: `QEMU`, `DISK_MB`, `ESP_MB`, `FS_MB`, `TEST_TMPDIR`,
`QEMU_SLOTS`, `QEMU_SLOT_DIR`, `OVMF_CODE`, `OVMF_VARS`. Keep `ESP_MB=64`
unless the image size and partition placement are reviewed together.

Evidence: `Makefile` (`help`, `clean`, `distclean`, `verify`, `screenshot`).

## Image layout

`tools/mkdisk.py` writes a hybrid MBR image; both output images have identical
payloads and differ only in the firmware entry point used.

| LBA | Size | Content |
|---|---|---|
| 0 | 512 B | stage1 MBR: boot code, ESP entry (type `0xEF`, bootable), FFS2 entry (type `0x99`), `0x55AA`, disk signature `FERR`. |
| 1..64 | 32 KiB | stage2, loaded to `0x0000:0x8000`; kernel header at file offset `0x1F00` (linear `0x9F00`). |
| 2048..135167 | 65 MiB | FAT32 ESP partition extent; the filesystem image itself is 64 MiB and holds `/EFI/BOOT/BOOTX64.EFI` and `/kernel.bin`. |
| 135168..921599 | 384 MiB | FerrumFS2 data partition, label `FERRUM`, 98,304 × 4096-byte blocks. |
| 921600.. | kernel | Flat kernel binary when relocation is required, loaded to physical `0x01000000` (16 MiB). |

The image is 512 MiB; FFS2 starts at LBA 135168 (66 MiB) and the nominal ESP
at 2048, leaving only 960 KiB between LBA 128 and 2048.
`tests/net/fix_layout.py` chooses the real layout:

1. If the kernel plus header fits before LBA 2048, the ESP stays at 2048 and
   the kernel starts at LBA 128.
2. Otherwise the ESP moves to the next 1 MiB boundary, if the full ESP still
   fits before the FFS2 partition.
3. Otherwise the ESP stays at LBA 2048 and the kernel is relocated after the
   last partition, with the stage2 header LBA patched to match. A kernel
   larger than the 960 KiB gap uses this path; `make verify` reports the exact
   LBA for the image being checked.

The BIOS loader follows the stage2 header. The UEFI loader ignores the disk
partition and reads `/kernel.bin` from the ESP into the 64 MiB reservation at
16 MiB. The ESP is found from the MBR entry, not a hard-coded LBA; for a manual
mount use `mdir -i image@@<esp_lba*512> ::/` or the equivalent loop offset.
`make verify` reads the real table and checks the MBR signature, ESP/FFS2
extents, the `KERN` header, load address, kernel bytes at the declared LBA,
FAT32 signature, `/EFI`, `/EFI/BOOT/BOOTX64.EFI` and `/kernel.bin`.

The images are sparse: zero runs are holes, so only metadata and real payload
bytes occupy disk. The layout is MBR only: no GPT boot table, bootloader
configuration file, NVRAM entry or Secure Boot signature.

Evidence: `tools/mkdisk.py`, `tests/net/fix_layout.py`,
`tools/verify_image.sh`, `boot/stage2.S`, `boot/uefi/loader.c`.

## Running in QEMU

```sh
make run          # BIOS: q35, 1 GiB, e1000, virtio-tablet, IDE disk
make run-uefi     # UEFI: same plus OVMF code/vars pflash
```

`make run` passes `-enable-kvm -cpu host` only when `/dev/kvm` exists and is
readable/writable; otherwise it prints the TCG notice and uses `-cpu max`.
`make run-uefi` copies the OVMF vars template to
`build/OVMF_VARS.run.fd` on every run, so the system vars image is never
written and Secure Boot remains off.

Both commands attach `-serial stdio` and `-no-reboot`; the kernel console is
available on the graphical window and on COM1 (115200 8N1). A NIC is optional:
without one the boot log and `net` report that networking is disabled instead
of failing the boot. The `virtio-tablet-pci` device supplies absolute pointer
input for the graphical desktop.

The serial test harness builds its own QEMU command line. It uses `-M q35`,
`-cpu max` (TCG, even if KVM is available), 1024 MiB, one vCPU,
`-display none`, a Unix-socket serial port and a Unix-socket QEMU monitor.
UEFI mode adds the OVMF code/vars pflash drives. There is no KVM dependency in
`make test`.

Evidence: `Makefile` targets `run` and `run-uefi`;
`tools/test_qemu.py` `QemuSession.build_cmdline`.

## Test harness

`tools/test_qemu.py` boots one image, waits for the shell prompt, sends each
command, waits for the next prompt, checks every attached `expect:` regex,
scans the transcript for panic markers, and finally asks the QEMU monitor for
a framebuffer screendump when the guest is still alive.

| Cases-file line | Meaning |
|---|---|
| `command` | Send the text plus CRLF and wait for the prompt. |
| `expect:<regex>` | Attach a Python `re` pattern (MULTILINE) to the preceding command; all attached patterns must match. |
| `send:<text>` | Send raw text plus CRLF without waiting for a prompt. |
| `sleep:<seconds>` | Pause without sending anything. |

Blank lines and `#` comments are ignored. The default prompt is
`(?m)^ferrum:.*[#$>] ?$`. The harness strips ANSI/VT escapes and normalises
CRLF before matching. Panic detection is deliberately narrow: uppercase
`PANIC`, uppercase `EXCEPTION`, or case-insensitive `triple fault`; the
lowercase phrase `panic handler: ok` does not fail a test.

`tests/cases.txt` currently has **36 command cases per firmware**: shell
basics, userland programs, VFS/initrd reads, kernel self-tests, native
identity/coreutils tools, mount/disk reporting, network interface status,
and a final `shutdown`. Thirty-five cases carry an `expect:` assertion; the
final `shutdown` intentionally has none and may close the console. A missing
prompt, a failed `expect:`, or a panic marker fails the run; the transcript
and the last framebuffer image are saved for diagnosis.

Options worth knowing:

| Option | Effect |
|---|---|
| `--image PATH`, `--mode bios/uefi`, `--commands FILE` | Image, firmware path and cases file (keep `shutdown` last in a focused file). |
| `--timeout`, `--boot-timeout`, `--memory` | Per-command timeout (120 s default, 300 on `test-bios`), boot timeout (300 on `test-uefi`), guest RAM (1024 MiB). |
| `--log`, `--serial-log`, `--screenshot` | Transcript files and validated P6 PPM screendump. |
| `--keep`, `--selftest` | Preserve the temporary workdir; run the mock-guest harness test with no QEMU or image. |

`make test-selftest` is the harness test alone. It exercises ANSI/CRLF
handling, the prompt regex, panic detection, the cases parser, a mock boot
transcript and mock screendump validation, and is the first step of
`make test`.

The screendump validator requires a binary P6 PPM with plausible dimensions,
the exact expected raster length, at least one non-black pixel and pixel
variation; an all-black or non-P6 image fails. A warning that no screenshot
was captured is normal when the final `shutdown` powers the guest off before
the dump.

**Bounded:** the serial console is polled and echo-based. Under TCG, burst
input can be lost, so suite commands are sent one at a time with prompt
synchronisation, not as a pasted script.

Evidence: `tools/test_qemu.py`, `tests/cases.txt`, `Makefile` targets
`test`, `test-bios`, `test-uefi`, `test-selftest`.

## Test matrix beyond `make test`

`make test` covers only the boot/shell/userland firmware regression. Run the
matching subsystem target for a change in that area:

| Area | Representative targets |
|---|---|
| Filesystems and storage | `test-fs`, `test-ffs2`, `test-ffs2-rw`, `test-ffs2-snap`, `test-largefile`, `test-4kn`, `test-fs-ahci` |
| Fonts and rendering assets | `test-fonts`, `tools/font2rs.py --check` |
| Linux ABI security | `test-aslr`, `test-security` |
| Networking | `test-net`, `test-net-e1000e`, `test-virtio-net`, `test-net-sockets`, `test-tcp-server`, `test-tcp-m4`, `test-ipv6`, `test-ipv4-frag` |
| Linux ABI and processes | `test-linux`, `test-threads`, `test-exec`, `test-native-linux`, `test-ptyjob`, `test-shelljobs`, `test-bpf` |
| Native ABI and shell | `test-nativeapi`, `test-nativeabi`, `test-nativepty`, `test-shell`, `test-shell-edit`, `test-security` |
| Native dynamic linking / static-PIE | `test-nativedyn` (= `python3 tests/nativeabi/nativedyn_test.py --uefi`; `NATIVEDYN_MODES`/`NATIVEDYN_REPS` tune it) |
| Browser and JS | `test-browser`, `test-browser-tls`, `test-browser-http2`, `test-browser-native`, `test-browser-img`, `test-nativejs`, `test-dom` |
| Graphics, desktop, audio | `test-drm`, `test-gpu`, `test-egl`, `test-virgl`, `test-egl-gbm`, `test-wayland`, `test-wayland-native`, `test-gui-shell`, `test-desktop`, `test-gtk`, `test-gui`, `test-audio`, `test-vulkan` |
| Devices and SMP | `test-usb`, `test-usb-storage`, `test-usb-hub`, `test-usb3`, `test-irq`, `test-smp`, `test-pmm` |
| Services and packaging | `test-dbus`, `test-dbus-full`, `test-dbus-services`, `test-svcd`, `test-pkg`, `test-pkg-repo` |
| Kernel stack budget | `check-stack` (static, in `make test`), `test-stack` (runtime high-water) |

Many of these compile a static glibc probe on the host, inject it into a copy
of `build/ffs2.img`, assemble a scratch disk image and boot QEMU. They need
`make`, `make hostfs`, a host `gcc` with static libc and the QEMU binary; they
do not modify the boot image in `build/`. `make test-linux` additionally needs
a dynamic glibc and the host `ld-linux-x86-64.so.2`/`libc.so.6` staged into a
temporary image. `make test-browser` needs Pillow (`PIL`) and `nc`; GTK and
Firefox targets need their own host inputs.

Evidence: `Makefile` target recipes; per-suite scripts under `tests/`.

### X11/Xwayland acquisition

`make test-x11` runs a real Ubuntu 24.04 Xwayland and real Xlib clients, but
the guest runtime closure is not tracked. Acquire it once per checkout:

```sh
make x11-artifacts
```

The target builds `build/diskbin/wayland`, downloads the seven pinned `.deb`
files into `compat/x11/cache/`, verifies every SHA-256 before extraction,
builds the X11 fixtures and stages `compat/x11/stage/`. It needs `curl`,
`dpkg-deb`, host `xkbcomp`, `gcc` and the libX11/libXcomposite development
headers. `make test-x11` reuses that stage and does not download anything;
remove `compat/x11/cache` and `compat/x11/stage` to force a fresh acquisition.
The pins, licenses and the `xkeyboard-config`/`xkb-data` pool-name mapping are
recorded in `compat/x11/README.md`.

## Test performance and parallel work

All tests boot a complete guest. On a host without `/dev/kvm` these are TCG
guests and the wall-clock cost is dominated by emulation, not by the
assertions.

* **Bounded QEMU admission.** `tools/qemu-slots/qemu-system-x86_64` is placed
  first on `PATH` by the Makefile. It admits at most `QEMU_SLOTS` guests
  (default `min(4, nproc)`); every test still runs, only overlap changes.
  `QEMU_SLOTS=2` lowers concurrency, `QEMU_NO_SLOT=1` bypasses the gate, and
  locks live under `QEMU_SLOT_DIR` (default `/tmp/ferrum-qemu-slots`).
* **Larger TCG translation cache.** When no accelerator was selected, the
  launcher adds `-accel tcg,tb-size=256`; `QEMU_NO_ACCEL=1` disables it. It
  never changes the guest CPU model, SMP count or kernel.
* **Test workdirs on tmpfs.** `TEST_TMPDIR ?= /dev/shm` is exported as
  `TMPDIR`, and harnesses use `tempfile.mkdtemp`, so 384–512 MiB disposable
  images do not fill the root filesystem. Override on a small-memory host with
  `make TEST_TMPDIR=/tmp test-linux`.
* **Seeded worktrees.** `tools/worktree-seed.sh $HOME/ferrum-worktrees/<stream>`
  copies `build/boa`, `build/tls`, `build/diskbin`, `ffs2/target` and
  `hostfs/target` into a fresh worktree, avoiding a multi-minute
  vendored-engine rebuild. Live work belongs under `$HOME/ferrum-worktrees`,
  not `/tmp`; `/tmp` is only for disposable test images and logs.
  `--images` also copies base images and is safe only when the tree does not
  change the kernel, loaders or userland.

A focused test is cheaper than a full suite, for example
`python3 tests/net/net_test.py --image build/ferrum-bios.img --mode bios`
after `make` and `make hostfs`. Use `--keep` with `test_qemu.py` to retain raw
sockets, transcript and screendump after a failure. Boot-once/snapshot-restore,
probe batching and virtio-console test control are **not implemented**, so each
suite pays its own boot.

Evidence: `Makefile` top (`TEST_TMPDIR`, `QEMU_SLOT_DIR`, `PATH`),
`tools/qemu-slots/qemu-system-x86_64`, `tools/worktree-seed.sh`.

## Writing the image to hardware

The image is a raw 512 MiB disk with an MBR; one stick boots both BIOS and UEFI
machines because both paths read the same ESP.

```sh
lsblk -o NAME,SIZE,TYPE,TRAN,MODEL    # find the whole stick, e.g. /dev/sdb
sudo dd if=build/ferrum-bios.img of=/dev/sdX bs=4M status=progress conv=fsync
sync
sudo cmp -n 536870912 build/ferrum-bios.img /dev/sdX && echo "image matches"
sudo eject /dev/sdX
```

Write the whole device, never a partition such as `/dev/sdb1`, and unmount it
first. `dd` is irreversible and asks no confirmation. Either image works for
both firmware types; `conv=fsync` prevents returning before the stick cache is
flushed. `cmp` only reads and compares the first 512 MiB (the image size); a
larger stick keeps its extra space untouched.

A UEFI-only stick is also possible: format one FAT32 partition, copy
`boot/uefi/BOOTX64.EFI` to `/EFI/BOOT/BOOTX64.EFI` and `build/kernel.bin` to
the root. That stick has no MBR boot code and will not boot the BIOS path;
replacing only `kernel.bin` is the quickest kernel update for it.

Evidence: `tools/mkdisk.py` (512 MiB, MBR), `Makefile` (`DISK_MB=512`),
`README.md` USB instructions, `boot/uefi/loader.c` (`\kernel.bin` path).

## Firmware and hardware constraints

Physical-hardware boot is **not verified by a test gate in this tree**. The
loaders use only firmware services, but the first boot on a real machine
should be treated as an experiment, not as a supported configuration.

* **Secure Boot must be off.** The loaders and images are unsigned; enforced
  Secure Boot rejects `BOOTX64.EFI`. There is no signing infrastructure.
* **BIOS path:** firmware must provide INT 13h extensions for the stage1 LBA
  reads, E820 and VBE for a linear framebuffer. Without VBE the console falls
  back to 80×25 VGA text and the desktop cannot start.
* **UEFI path:** 64-bit UEFI with GOP and `ExitBootServices`. The loader takes
  a usable 32-bpp GOP mode, otherwise tries 1024×768, 1280×800 and 800×600.
  Without GOP the text console runs but the desktop does not.
* **Boot order:** select the `UEFI: <stick>` entry on modern machines; the
  legacy/CSM entry uses the MBR path if the firmware offers it.
* **Serial fallback:** COM1 at 115200 8N1 carries the full console and accepts
  input, which is the recovery path when the panel or keyboard is unusable.
* **Input:** the kernel has PS/2 keyboard/mouse and xHCI boot-HID keyboard,
  mouse and tablet support (including behind USB 2.0 hubs). Laptop touchpads
  are commonly I²C HID and **not supported**; use an external USB mouse or a
  PS/2 device. No I²C HID, EHCI/UHCI, SuperSpeed hub or UAS support.
* **Storage:** `/disk` auto-mounts FerrumFS2 from the block layer (legacy ATA,
  AHCI, NVMe or enumerated USB mass storage). The boot stick is not treated
  specially: `/disk` is whichever FFS2 volume the block layer finds.
* **Network:** the polled e1000 driver matches the Intel 8254x/82574L/I21x
  device IDs in `kernel/src/pci.rs`; modern virtio-net and RTL8139 are
  fallbacks. Up to two NICs and eight software 802.1Q VLANs are supported;
  there is no WiFi, hardware VLAN offload, bridging or bonding.
* **Power and display:** `shutdown` uses ACPI S5 when a usable `_S5` package
  exists; `reboot` tries the FADT reset register, port `0xCF9`, the keyboard
  controller, then a triple fault. After boot there is no modesetting or GPU
  acceleration and no hardware cursor; the console paints the firmware
  framebuffer.

Expected BIOS diagnostics start with `FerrumOS BIOS loader`, an `e820:`
count, `kernel: loaded`, optionally `vbe: linear framebuffer @ 0x...` or
`vbe: VGA text fallback`, then `entering long mode`. The UEFI loader prints
`FERRUM-UEFI:` diagnostics for the kernel window, memory map, GOP, RSDP and
trampoline. Kernel boot failure markers (`KERNEL PANIC`, exception dumps) and
the loader's own fatal messages are the first things to capture.

If the machine does not boot: check Secure Boot, try a cold boot and another
port, and attach a serial console. A "no bootable device" message usually
means the ESP was booted without the MBR or the wrong firmware entry was
chosen. A black screen with no serial text points at the loader or firmware
mode, not at the shell.

Evidence: `boot/stage1.S`, `boot/stage2.S`, `boot/uefi/loader.c`,
`kernel/src/pci.rs` (`find_e1000`, `is_e1000`), `kernel/src/usb*.rs`,
`kernel/src/acpi.rs`, `kernel/src/console.rs`.

## Customising

| Want | Do |
|------|----|
| different image size | `make DISK_MB=256`, `make ESP_MB=128` |
| another QEMU binary | `make run QEMU=/usr/local/bin/qemu-system-x86_64` |
| more/fewer user programs | add/remove `user/programs/<name>.rs`, rebuild; `mkinitrd` picks up every `*.elf` |
| edit the message of the day | `python3 tools/mkinitrd.py --motd my-motd.txt` (or `write /etc/motd ...` at the shell, in-memory only) |
| different console font | edit/select the vendored BDF and regenerate: `python3 tools/font2rs.py --font system/fonts/spleen-8x16-ibm-437.bdf --out kernel/src/font.rs` (see `system/fonts/README.md` and `LICENSE`) |
| different OVMF firmware | override `OVMF_CODE`/`OVMF_VARS` in the Makefile or edit `tools/test_qemu.py` |
| boot without a graphical window | `qemu-system-x86_64 ... -display none -serial stdio` (drop `-serial stdio` if you want no console) |

## System fonts

`system/fonts/` is the source of truth for both font paths.

- **Console/native bitmap.** `kernel/src/font.rs` is generated by
  `tools/font2rs.py` from `system/fonts/spleen-8x16-ibm-437.bdf`
  (Spleen, BSD-2-Clause). The framebuffer console, native desktop toolkit,
  native browser and legacy GUI share that 8x16 CP437 table. Regenerate with
  the command in the table above; `python3 tools/font2rs.py --check` must stay
  clean. Do not restore the old GPL `default8x16.psfu` data.
- **Scalable text.** 12 TrueType faces across six families
  (`system/fonts/*.ttf`: DejaVu Sans/Serif/Sans Mono, Noto Sans Mono, Noto
  Mono and Droid Sans Fallback) are staged into the default FFS2 image under
  `/disk/fonts`, with
  `/disk/etc/fonts/fonts.conf` and `/disk/fonts/licenses/`. The Firefox and
  GTK image builders stage the same set. GTK/Pango/Firefox use these faces;
  the native browser and console use the bitmap face and do not use
  fontconfig.
- **Licenses.** Each family retains its own permissive notice under
  `system/fonts/licenses/`; the root `LICENSE` records the Spleen BSD-2-Clause
  data and the scalable-font notices. The MIT grant does not relicense font
  data.
- **Gate.** `make test-fonts` verifies the generated table, the absence of the
  old GPL font notice, the license files, the six families and the fontconfig
  aliases. After changing `kernel/src/font.rs`, run `./user/build.sh`, remove
  `build/initrd.img` and `build/kernel.bin`, then `make`.

Evidence: `system/fonts/README.md`, `system/fonts/fonts.conf`,
`system/fonts/licenses/`, `kernel/src/font.rs`, `tools/font2rs.py`,
`tests/fonts/font_test.py`, `Makefile` (`test-fonts`, font staging).


## Native dynamic-linking build and test

`user/native_ld/` owns the native shared-library and static-PIE toolchain.
`user/build.sh` invokes `user/native_ld/build.sh`, which produces:

| Artifact | Shape |
|---|---|
| `build/user/ld-ferrum.elf` | static ET_EXEC loader, packed into the initrd as `/bin/ld-ferrum` |
| `build/nativedyn/libferrumdemo.so` | `ET_DYN` shared object, two page-aligned LOADs, SysV hash |
| `build/nativedyn/statichello.elf` | static ET_EXEC baseline for the loader/ABI benchmark |
| `build/nativedyn/piehello.elf` | static-PIE (`ET_DYN`, no `PT_INTERP`); kernel applies relative relocations |
| `build/nativedyn/dynhello.elf` | `ET_DYN` + `PT_INTERP=/bin/ld-ferrum` + `DT_NEEDED=libferrumdemo.so` |

`user/validate.sh` takes `--mode static|pie|dso|interp` (default `static`) and
enforces the matching shape, W^X, page alignment, relocation allowlist and
SysV hash requirement. `mkinitrd.py` still rejects dynamic images, so the
shared object, the two PIE probes and the negative fixtures live outside
`build/user/` and `tests/nativeabi/nativedyn_test.py` injects them into a
disposable FFS2 image with `hostfs`. The focused test boots BIOS (add
`--uefi` or `NATIVEDYN_MODES=bios,uefi` for both) and checks:

* static, static-PIE and dynamic spawn, TLS, auxv and initial stack;
* shared-library `DT_NEEDED` mapping and two-way symbol resolution;
* eager and lazy JUMP_SLOT binding (`run /disk/bin/dynhello lazy`);
* static -> dynamic and dynamic -> static-PIE `SYS_EXEC`;
* a missing `PT_INTERP` fails with `ENOENT` and a truncated ELF with
  `ENOEXEC`, before any user code runs;
* the load-cycle and call-cycle benchmark rows (written to
  `build/nativedyn-bench.json`), plus a glibc/ld.so control using the Linux
  ABI (`linux-dyn /disk/bin/linuxbench`) when host gcc, ld.so and libc exist.

Commands (one guest at a time):

```sh
export PATH=$HOME/.cargo/bin:$PATH:/usr/sbin
export QEMU_SLOTS=1 QEMU_SLOT_DIR=/tmp/ferrum-native-dyn-slots
./user/build.sh
python3 tools/mkinitrd.py -o build/initrd.img
make -j4
python3 tests/nativeabi/nativedyn_test.py --uefi
```

The benchmark is QEMU TCG only. Host preemption contaminates `rdtsc`
deltas, so the harness records every sample and reports both the median and
the minimum; cite minima for ABI call cost and treat loader/load-cycle
absolute values as indicative, not as a hardware claim.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| `can't find crate for 'core'` | Missing `x86_64-unknown-none`; run `rustup target add x86_64-unknown-none`. |
| `lld-link: not found` | Install LLVM lld; if versioned, pass `LD=lld-link-18`. |
| OVMF code firmware not found | Install `ovmf`/`edk2-ovmf` or set `OVMF_CODE`/`OVMF_VARS` to the installed 4 MiB files. |
| `Could not access KVM kernel module` | `/dev/kvm` is not accessible; `make run` falls back to TCG automatically. Add the user to the `kvm` group for KVM. |
| `make test` reports `boot prompt not seen` | Read `build/test-bios.log`; it contains the raw loader/kernel output and the failure screenshot. |
| Empty or unbootable ESP | Check `mtools` and `mkfs.vfat` are installed; rebuild with `make esp`. |
| Kernel too large | `tools/mkdisk.py` and the UEFI loader reject a kernel above the 64 MiB reservation; the BIOS stage2 also enforces the 16..80 MiB window. |
| Stale disk image after a layout/format change | Delete `build/ferrum-bios.img`, `build/ferrum-uefi.img` and `build/ffs2.img`; the Makefile does not track `tools/mkdisk.py` or `tests/net/fix_layout.py` as image prerequisites. |
| Boa proc-macro load error | Rerun `third_party/boa/build.sh`, then `make`. |
| Out of space in test workdirs | Point `TEST_TMPDIR` at a larger filesystem; 384–512 MiB images are copied per harness. |
| Desktop black / no framebuffer | The GUI needs a linear framebuffer (`-vga std` on the BIOS QEMU path); `-display none` without a VGA device is not enough. |

**Not a supported configuration:** running the build on a host without the
required 32-bit assembler support, without `mtools`/`dosfstools`, or with an
incomplete vendored-crate tree. These fail during the build or produce an
empty ESP, not at runtime.

Evidence: `Makefile`, `tools/mkdisk.py`, `boot/uefi/loader.c`,
`boot/stage2.S`, `tools/build_uefi.sh`, `third_party/boa/build.sh`.

## Disk use and cleanup

A full build keeps `kernel/target/`, `build/` (user ELFs, initrd, kernel, ESP,
FFS2 image and two sparse disk images) and `boot/uefi/obj/`. The disk images
are logically 512 MiB and the FFS2 image 384 MiB; sparse allocation keeps
their real size near the payload size. `make clean` removes generated
binaries, the ESP, the FFS2 image and both disk images while keeping logs;
`make distclean` also removes `kernel/target/` and `build/`. Git ignores
`build/`, all `target/` directories and UEFI probe objects; build outputs
should not be committed.

### Stale FFS2 state can fail a clean suite

`build/ffs2.img` is git-ignored and persists between runs.  Several suites
(`test-settings`, `test-net`, `test-ping`, `test-vfs-dynamic`) boot a
*temporary copy* of `build/ferrum-bios.img`, so they do not modify the build
image themselves -- but any manual guest session that writes to `/disk/etc`
(a `settings ...` set, a `tiling on`, an auth change) dirties that copy's
source and a later suite can then see a store that already exists.  The
symptom is a defaults assertion failing with `store: loaded`.

If a suite that asserts fresh defaults fails this way, delete
`build/ffs2.img` and both hybrid images and rebuild.  A freshly built image
has no `/disk/etc/ferrum/settings.conf`; the store is created on first write.
