# Building FerrumOS

## TL;DR

```sh
git clone <this tree> ferrumos && cd ferrumos   # or just cd into it
make                                            # everything
make run                                        # BIOS, QEMU
make run-uefi                                   # UEFI, QEMU + OVMF
make test                                       # both serial suites + harness selftest
```

`make` needs no root, no network and no cross-compiler beyond the Rust target.
It writes only inside the source tree (`build/`, `boot/uefi/obj/`,
`kernel/target/`).

## Prerequisites

| Tool | Why | Debian/Ubuntu | Arch |
|------|-----|---------------|------|
| `rustc` + `cargo` (rustup recommended) | kernel and userland | `rustup` | `rustup` |
| Rust target `x86_64-unknown-none` | kernel | `rustup target add x86_64-unknown-none` | same |
| Rust target `x86_64-unknown-linux-gnu` | userland (freestanding, no libc linked) | usually installed with the toolchain | same |
| `gcc` + `ld` + `objcopy` (binutils) | BIOS stage1/stage2 (32-bit) | `build-essential binutils` | `base-devel binutils` |
| `clang` | UEFI loader | `clang` | `clang` |
| `lld-link` (LLVM linker) | UEFI PE32+ link | `lld` (package `lld`/`lld-XX`) | `lld` |
| `llvm-objcopy` | trampoline blob extraction | `llvm` / `llvm-XX` | `llvm` |
| `qemu-system-x86_64` | run and test | `qemu-system-x86` | `qemu-system-x86` |
| `mtools` (`mcopy`, `mmd`, `mdir`) | FAT32 ESP | `mtools` | `mtools` |
| `dosfstools` (`mkfs.vfat`) | FAT32 ESP | `dosfstools` | `dosfstools` |
| `make`, `python3` (3.9+) | build + harness | `make python3` | `make python` |
| OVMF 4 MiB firmware (optional, for UEFI) | `run-uefi`, `test-uefi` | `ovmf` | `edk2-ovmf` |

Notes:

* **Rust nightly is not required.** The kernel and userland build on stable
  (verified with rustc 1.94.0). No `#![feature]` attributes are used.
* **No crates.** `kernel/Cargo.toml` has no dependencies, so `make` works
  offline after the toolchain and target are installed.
* **No cross gcc.** The userland is built with the host `rustc` for
  `x86_64-unknown-linux-gnu`, but nothing from the host libc is linked
  (`-nostdlib`, `-no-pie`, a custom linker script, and `validate.sh` rejects a
  `PT_INTERP` or `DT_NEEDED`).
* **`lld-link` naming.** Some distributions ship it as `lld-link-18` etc. Put
  the unversioned name on `PATH` or run
  `CC=clang LD=lld-link-18 OBJCOPY=llvm-objcopy-18 make uefi`.
* **`--enable-kvm`** requires read/write access to `/dev/kvm`. The Makefile
  only uses KVM when that is true; otherwise it falls back to TCG (`-cpu max`)
  and says so.

Check what you have:

```sh
rustc --version && cargo --version
rustup target list --installed        # want x86_64-unknown-none
gcc --version | head -1
clang --version | head -1
lld-link --version
qemu-system-x86_64 --version | head -1
mkfs.vfat --help | head -1
mcopy --version | head -1
ls /usr/share/edk2/x64/               # OVMF_CODE.4m.fd, OVMF_VARS.4m.fd
```

## Exact build commands

Each step can be run alone; `make` chains them.

```sh
# 1. userland: rustc each user/programs/*.rs -> build/user/*.elf, then validate
./user/build.sh

# 2. initrd: pack build/user/*.elf + /etc/motd + /etc/version
python3 tools/mkinitrd.py -o build/initrd.img

# 3. kernel: cargo (target/linker come from kernel/.cargo/config.toml), then
#    flatten the ELF to the binary the loaders expect
(cd kernel && cargo build --release)
objcopy -O binary kernel/target/x86_64-unknown-none/release/ferrum-kernel build/kernel.bin

# 4. BIOS loaders
./tools/build_boot.sh

# 5. UEFI loader (clang + lld-link, no EDK2)
bash tools/build_uefi.sh

# 6. 64 MiB FAT32 ESP with EFI/BOOT/BOOTX64.EFI and kernel.bin
truncate -s 64M build/efi-fat.img
mkfs.vfat -F 32 -n FERRUMESP build/efi-fat.img
mmd  -i build/efi-fat.img ::/EFI
mmd  -i build/efi-fat.img ::/EFI/BOOT
mcopy -i build/efi-fat.img boot/uefi/BOOTX64.EFI ::/EFI/BOOT/BOOTX64.EFI
mcopy -i build/efi-fat.img build/kernel.bin      ::/kernel.bin

# 7. hybrid disk images (MBR + kernel + ESP)
python3 tools/mkdisk.py --stage1 build/stage1.bin --stage2 build/stage2.bin \
    --kernel build/kernel.bin --efi build/efi-fat.img \
    --out build/ferrum-bios.img --size-mb 128
```

`make` does the same with change tracking: it only rebuilds a step when its
sources are newer than its output. `make -n` prints the commands without
running them.

## Targets

| Target | Does |
|--------|------|
| `make` / `make all` | full build, prints both image paths |
| `make image` | just the two disk images |
| `make kernel` | initrd + cargo + objcopy |
| `make bios` | stage1/stage2 only |
| `make uefi` | `BOOTX64.EFI` only |
| `make esp` | the 64 MiB FAT32 ESP |
| `make run` | boot `ferrum-bios.img` in QEMU (KVM if `/dev/kvm` is writable) |
| `make run-uefi` | boot `ferrum-uefi.img` with OVMF pflash |
| `make test` | mock-guest selftest, then BIOS and UEFI serial suites (the GUI tests are separate: `test-gui`, `test-gui-uefi`) |
| `make test-bios` / `make test-uefi` | one suite; logs in `build/` |
| `make test-selftest` | harness only, no QEMU, no image |
| `make verify` | static check of MBR, partition, kernel placement, ESP entries |
| `make screenshot` | boot, run `uname`, save `build/screenshot.ppm/.png` |
| `make gui` | boot, run `gui`, sleep 3 s, save `build/gui.ppm` (and `.png`) |
| `make test-gui` | desktop end-to-end test, BIOS (`user/gui/test_gui.py`); needs a VGA device, KVM if available |
| `make test-gui-uefi` | the same test on UEFI at 1280x800; needs OVMF |
| `make clean` | remove generated binaries and images (keeps logs) |
| `make distclean` | also remove `kernel/target/` and `build/` |
| `make help` | target list |

`make test` deliberately does **not** include the desktop tests: they need a
graphical device (and OVMF for the UEFI variant) and take longer, so they are
opt-in via `make test-gui` / `make test-gui-uefi`. Both write screenshots to
`build/gui-0N-<step>-{bios,uefi}.png`.

Overridable variables: `QEMU=/path/to/qemu-system-x86_64`, `DISK_MB=…`,
`ESP_MB=…`. For the UEFI loader, `CC`, `LD`, `OBJCOPY` select the LLVM tools.

## Image layout

Both output images are **512 MiB sparse hybrid disks with the same content**;
the only difference is which firmware entry point you use.

| LBA | Bytes | Content |
|-----|-------|---------|
| 0 | 512 | stage1 MBR: boot code, ESP entry (type `0xEF`, bootable) and FFS2 entry (type `0x99`), `0x55AA` |
| 1..64 | 32 KiB | stage2 (loaded to `0x8000`); kernel header patched at file offset `0x1F00` |
| 128.. | ≤ 64 MiB | kernel flat binary (loaded to `0x1000000`, 16 MiB) |
| 4096.. | 64 MiB | FAT32 ESP: `/EFI/BOOT/BOOTX64.EFI`, `/kernel.bin` (moved by `fix_layout.py` when the kernel grows) |
| 135168.. | 384 MiB | FFS2 data partition (label `FERRUM`, 98,304 × 4 KiB blocks) |

The ESP is discovered from the MBR (currently LBA 4096), so use
`mdir -i image@@2097152 ::/` and `mount -o loop,offset=2097152` for this image;
`tools/verify_image.sh` discovers the actual LBA. Because the same ESP is
inside both images, a single USB stick boots BIOS and UEFI machines.

`make verify` checks all of the above without booting both images (MBR
signature, discovered ESP/FFS2 extents, `KERN` header, load address,
kernel sector count/non-overlap
and bytes, FAT32 signature, `/EFI`, `BOOTX64.EFI`, `/kernel.bin`).

## Customising

| Want | Do |
|------|----|
| different image size | `make DISK_MB=256`, `make ESP_MB=128` |
| another QEMU binary | `make run QEMU=/usr/local/bin/qemu-system-x86_64` |
| more/fewer user programs | add/remove `user/programs/<name>.rs`, rebuild; `mkinitrd` picks up every `*.elf` |
| edit the message of the day | `python3 tools/mkinitrd.py --motd my-motd.txt` (or `write /etc/motd …` at the shell, in-memory only) |
| different console font | edit/select the vendored BDF and regenerate: `python3 tools/font2rs.py --font system/fonts/spleen-8x16-ibm-437.bdf --out kernel/src/font.rs` (see `system/fonts/README.md` and `LICENSE`) |
| different OVMF firmware | override `OVMF_CODE`/`OVMF_VARS` in the Makefile or edit `tools/test_qemu.py` |
| boot without a graphical window | `qemu-system-x86_64 … -display none -serial stdio` (drop `-serial stdio` if you want no console) |

## Troubleshooting

### Rust

**`error[E0463]: can't find crate for 'core'` (kernel build)**
The bare-metal target is missing: `rustup target add x86_64-unknown-none`.

**`error: failed to run custom build command` / linker not found**
The kernel uses `ld` via `kernel/.cargo/config.toml`. Install `binutils`. If you
use a non-standard toolchain, pass `RUSTFLAGS` carefully — the file already
sets `relocation-model=static` and `code-model=kernel`.

**`undefined symbol: user_main` when building userland**
A program in `user/programs/` does not define
`#[no_mangle] pub extern "C" fn user_main(...)`. Every file there is compiled;
remove the incomplete one or add the entry point.

**User ELF validation fails** (`! entry point is …, expected 0x10000400000`)
`user/user.ld` must link at `USER_BASE + 4 MiB`; a stray linker argument or a
modified script moves it. Re-run `./user/build.sh` and read the message — it
names the mismatched field.

### UEFI

**`OVMF code firmware not found: /usr/share/edk2/x64/OVMF_CODE.4m.fd`**
Install `ovmf` (Debian/Ubuntu) or `edk2-ovmf` (Arch). On some distributions
the files are under `/usr/share/OVMF/` (`OVMF_CODE.fd`, `OVMF_VARS.fd`, the
2 MiB variants). Point the Makefile at them:

```sh
make run-uefi OVMF_CODE=/usr/share/OVMF/OVMF_CODE.fd \
              OVMF_VARS=/usr/share/OVMF/OVMF_VARS.fd
```

or edit the variables at the top of the Makefile. Firmware must be the 4 MiB
build for the pflash drive layout used here; the 2 MiB files work too but the
variable store is smaller.

**`lld-link: not found`**
Install `lld`; if the binary is versioned (`lld-link-18`), use
`make uefi LD=lld-link-18`.

**The loader prints `FERRUM-UEFI: FATAL: …`**
That is the loader refusing the handoff and halting deliberately — see
`boot/uefi/README.md`. Common causes: `/kernel.bin` missing from the ESP (copy
it again), a kernel larger than 8 MiB, or `ExitBootServices` never accepting a
memory-map key (rare, firmware-specific).

**UEFI falls through to PXE / the firmware shell**
`/EFI/BOOT/BOOTX64.EFI` is not on the ESP or the ESP is not FAT. Check with
`mdir -i build/efi-fat.img ::/EFI/BOOT` and rebuild with `make esp`.

**`make run-uefi` boots but nothing appears on serial**
OVMF's own output goes to the graphical console, not COM1, and the FerrumOS
kernel only starts writing after the loader has jumped. Give it a few seconds;
the test suite allows 120 s per step for this reason.

### QEMU / KVM

**`Could not access KVM kernel module: Permission denied`**
Add yourself to the `kvm` group (`sudo usermod -aG kvm $USER`, then log out
and in) or run without KVM: `make run` detects an unreadable `/dev/kvm` and
falls back to TCG automatically.

**`-cpu host` fails under TCG**
The Makefile only passes `-cpu host` together with `-enable-kvm`; TCG uses
`-cpu max`. If you invoke QEMU by hand, do the same.

**The guest is very slow**
That is TCG. Check `ls -l /dev/kvm`; KVM is roughly 10–30× faster for this
workload (see `docs/PERFORMANCE.md`).

**`make test` fails with `boot prompt not seen`**
Open `build/test-bios.log` — it contains the raw boot output and the failure
screenshot. A panic marker, a loader error or an early triple fault all show
up there verbatim.

**`warning: no screenshot was captured`**
Normal when the last test case powers the machine off (`shutdown`); the
harness only dumps the framebuffer if QEMU is still alive. It is not a failure.

**`make test-gui` fails to find the mouse cursor or the desktop is black**
The desktop needs a linear framebuffer. BIOS mode passes `-vga std`; if you
replace the QEMU arguments with `-display none` and no VGA device, GOP/VBE is
absent and the desktop exits with `no usable framebuffer`. Keep the defaults.

**Serial output is garbled or absent**
Make sure nothing else holds the same socket/PTY. The harness uses a fresh
temporary directory per run; `--keep` preserves it for inspection.

### Disk space and time

A clean build needs roughly:

| Item | Size |
|------|------|
| `kernel/target/` (first build, debug info off) | a few hundred MB |
| `build/` images (two × 128 MiB + 64 MiB ESP) | ~330 MiB |
| user ELFs + initrd | < 1 MiB |

`make clean` frees the images; `make distclean` also frees `kernel/target`.
A cold `make` takes about a minute on this machine (most of it is cargo
compiling the kernel); an incremental `make` after a userland change is a few
seconds. The test suite takes about 10–40 s per firmware under KVM.

### Secure Boot

The images are **unsigned**. If the firmware has Secure Boot enforced, the
UEFI loader will be rejected (`Security Violation`) and the BIOS path will be
blocked too on machines that only allow signed bootloaders. Disable Secure
Boot in the firmware setup before booting from USB, or use a machine where it
is off. There is no signing infrastructure in this tree.

### Nothing works at all

In order of likelihood: misconfigured Rust target, missing `mtools`/`dosfstools`
(the ESP silently ends up empty), a stale `build/efi-fat.img` from an older
kernel (the Makefile refreshes it, but a hand-built image may not be), or a
`kernel.bin` larger than the 8 MiB reservation (the build fails loudly if so).
Run `make verify` — it catches most of these without booting.

## Boa JS runtime build

The vendored no_std Boa build stages every target `*.rlib`, build-script
`*.so`, and the host proc-macro dylibs from both
`target/release/deps/*.so` and
`target/x86_64-unknown-linux-gnu/release/deps/*.so`.  The freestanding
`/disk/bin/js` link uses `-C panic=abort -C opt-level=z -C strip=symbols`
and deliberately no fat LTO; without `panic=abort` the sysroot's unwinding
core pulls in an unwinder that a `-nostdlib` binary cannot link.  If rustc
reports that `boa_macros` cannot be loaded, rerun
`third_party/boa/build.sh` and then `make`.  `build/ffs2.img` is the
deterministic FFS2 fixture used by `hostfs` and the tests; the booted `/disk`
is FFS2 (`docs/FFS2_DEFAULT.md`).
