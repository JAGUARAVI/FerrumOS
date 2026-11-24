# FerrumOS on real hardware

This is the practical companion to [docs/BUILDING.md](BUILDING.md): how to get
the image onto a USB stick, what firmware settings matter, and what to expect
once it boots. It also states plainly what has and has not been verified.

## What has been verified

* **QEMU 11.1.2, `-M q35`, BIOS (SeaBIOS)** — boot, shell, userland, tests.
* **QEMU 11.1.2, `-M q35`, UEFI (OVMF 4 MiB pflash)** — boot, shell, userland,
  tests, GOP framebuffer.
* **QEMU KVM on this host** (AMD Ryzen 9 8945HS) — the performance numbers in
  [PERFORMANCE.md](PERFORMANCE.md).
* **QEMU q35, NVMe** — identify/read/write/selftest, 64-bit LBA, and a boot
  with no NVMe device (`tests/nvme/nvme_test.py`, BIOS and UEFI).
* **QEMU q35, AHCI SATA** — identify/48-bit read/write, host-side LBA
  verification (`tests/ahci/ahci_test.py`).
* **QEMU q35, xHCI USB** — HID keyboard/mouse reports, inputtest events,
  absolute USB tablet, and a no-USB boot (`make test-usb`, BIOS and UEFI).
* **QuickJS and Boa** — real ES2020/ES2024 engines through the Linux ABI
  (`tests/javascript/qjs_test.py`, `boa_test.py`).

What has **not** been verified in this tree: booting the image on a physical
machine, or any of the NVMe/AHCI/xHCI drivers on physical hardware. The loaders only use firmware services (INT 13h/E820/VBE, or UEFI
file protocol/GOP/ExitBootServices), so they should work on ordinary x86-64
firmware, but treat the first hardware boot as an experiment and read the
failure symptoms below rather than assuming it is a kernel bug.

## The target machine (as described)

| Component | Value | Relevance |
|-----------|-------|-----------|
| CPU | AMD Ryzen 9 8945HS, 8 cores / 16 threads | only the BSP is used; the other logical CPUs are counted from the MADT and ignored |
| RAM | 14 GiB usable | the kernel identity-maps and manages **8 GiB**; memory above 8 GiB is ignored |
| Firmware | UEFI | use the UEFI path (`EFI/BOOT/BOOTX64.EFI`); the BIOS path also exists |
| Graphics | Radeon 780M (integrated) | GOP gives a linear framebuffer; the kernel never touches the GPU driver |
| Storage | internal NVMe SSD (typical) | native NVMe and AHCI drivers are present; access is via the `nvme`/`ahci` shell commands, not yet mounted as `/disk` |
| USB | xHCI (USB 3.x) | xHCI HID and BOT mass storage work on root ports and USB 2.0 hubs; polled hotplug, mounted-removal EBUSY. SuperSpeed hubs, EHCI/UHCI and UAS are not implemented |
| Keyboard | laptop internal | **PS/2 via the 8042 controller or I²C HID** — see the caveats |
| Touchpad | laptop internal | usually I²C HID, **not** PS/2 — likely non-functional |

## Making the USB stick

### 1. Identify the device — carefully

```sh
lsblk -o NAME,SIZE,TYPE,TRAN,MODEL
```

You want the **whole disk** for the stick, e.g. `/dev/sdb`, with `TRAN` = `usb`
and the size of your stick. Partitions of it look like `/dev/sdb1`; writing to
those is wrong. If the stick is mounted, unmount it first
(`sudo umount /dev/sdb1`).

> **`dd` is irreversible and does not ask for confirmation.** Re-read the
> `lsblk` output before you press Enter. If you are not certain, stop.

### 2. Write the image

Either image works for both firmware types (they are identical in content);
use `ferrum-bios.img` for consistency with the docs:

```sh
sudo dd if=build/ferrum-bios.img of=/dev/sdX bs=4M status=progress conv=fsync
sync
```

`conv=fsync` matters: without it the command can return before the stick has
flushed its write cache.

### 3. Verify (optional but recommended)

```sh
sudo cmp -n 134217728 build/ferrum-bios.img /dev/sdX && echo "image matches"
```

The images are exactly 128 MiB (`134217728` bytes). `cmp` reading from the
device is safe; it only reads. Compare the first 128 MiB only — the stick is
usually larger and the extra space is untouched.

### 4. Eject

```sh
sync
sudo eject /dev/sdX
```

### 5. Alternative: copy the ESP only

If the machine refuses to boot the hybrid image but mounts FAT sticks fine,
you can build a UEFI-only stick by copying the ESP contents:

```sh
sudo mkfs.vfat -F 32 -n FERRUM /dev/sdX1
sudo mount /dev/sdX1 /mnt
sudo mkdir -p /mnt/EFI/BOOT
sudo cp boot/uefi/BOOTX64.EFI /mnt/EFI/BOOT/
sudo cp build/kernel.bin     /mnt/
sync && sudo umount /mnt
```

That stick boots on UEFI only (there is no MBR boot code). This is also the
quickest way to update a stick after a kernel change: replace `kernel.bin`
only.

## Firmware setup

1. Enter setup (usually `F2`, `Del`, or `F12` at power-on; on this class of
   laptop it is often `F2`).
2. **Disable Secure Boot.** FerrumOS images are unsigned; with Secure Boot
   enforced the loader is rejected. Look under Security → Secure Boot → Disabled,
   and clear the platform keys if the firmware insists.
3. **Disable Fast Boot** if the boot menu hides new USB devices. Some
   firmwares only enumerate USB on a cold boot.
4. Set the boot mode: **UEFI** (not Legacy/CSM) is recommended and is the
   better-tested path.
5. Save and reboot into the one-time boot menu (`F12` on most laptops) and
   pick the USB stick:
   * **`UEFI: <vendor> <stick>`** — the UEFI path.
   * `<vendor> <stick>` without the UEFI prefix — the BIOS/CSM path (if the
     firmware still offers it).

If the stick does not appear at all, re-check step 2 (some firmwares hide
unsigned/untrusted USB entries when Secure Boot is on) and try a different
USB port (USB 2.0 ports are more reliable for legacy boot).

## What you should see

### BIOS path

```
FerrumOS BIOS loader
  e820: NNNN          <- number of firmware memory-map entries, varies
  kernel: loaded
  vbe: linear framebuffer @ 0x…
  entering long mode
```

then the kernel banner, memory accounting, and after about 50 ms:

```
FerrumOS 0.1  monolithic x86_64 Rust kernel
  boot: BIOS   display: linear framebuffer   cpu: AMD Ryzen 9 8945HS …
  memory: … MiB usable, … MiB free, … KiB reserved
  paging: 8 GiB identity map, NX=true SMEP=true
  heap: bitmap pages + slab caches, stress=true (…)
  timer: 1000 Hz PIT, TSC … GHz
  vfs: initrd mounted, … nodes, /tmp writable
  acpi: 16 logical CPUs detected, S5 poweroff 5/5
  scheduler: O(1) bitmap queues, preemptive user tasks
boot complete in 50 ms

Welcome to the FerrumOS shell.
Try help, run /bin/hello, bench, or selftest.

ferrum:/#
```

### UEFI path

The firmware screen is replaced by the kernel banner directly; the loader's
own diagnostics go to the ESP console (visible on screen and, if you attached
one, on serial). Same shell afterwards.

`acpi: N logical CPUs detected` shows the MADT count — 16 logical CPUs on this
laptop, or 8 under QEMU `-smp 8`. That number is informational; the scheduler
still runs on one CPU (`cpuinfo` prints `scheduler online: 1 BSP`).

## Keyboard and mouse caveats

This is where real laptops differ most from QEMU.

* **Keyboard:** the driver speaks PS/2 scancode set 1 through the 8042
  controller. Most laptop keyboards are still exposed that way by the
  firmware's legacy emulation (SMM), so typing usually works. If the keyboard
  is dead, a **USB keyboard on an xHCI root port or USB 2.0 hub** is a working
  fallback: the native xHCI + boot-HID stack enumerates keyboard, mouse and
  tablet devices directly or behind hubs (hotplug supported; SuperSpeed hubs
  and EHCI/UHCI are not).
* **Touchpad:** laptop touchpads are almost always **I²C HID** (or SMBus)
  devices today. There is no I²C HID driver, so the internal touchpad will do
  nothing. Use an **external USB mouse** on an xHCI root port, or a PS/2 mouse
  (via a USB-to-PS/2 adapter if the firmware provides legacy emulation).
  The USB tablet is also decoded as absolute pointer events.
* **Serial console** is the reliable fallback: COM1 (115200 8N1) carries all
  console text and accepts input. If you have a USB-serial adapter, you can
  drive the whole OS from another machine with `screen /dev/ttyUSB0 115200`
  or `picocom -b 115200 /dev/ttyUSB0`.
* **Ctrl+Alt+Del** is not intercepted specially; use `reboot` or `shutdown` at
  the shell (ACPI S5) instead of holding the power button.

Key bindings that exist: `Ctrl+C` interrupts input / kills a running child,
`Ctrl+L` clears the screen, `Tab` inserts spaces, up/down walk an 8-entry
history.

## Display

* **UEFI** uses GOP. The loader keeps the current mode when it is a usable
  32-bpp RGBX/BGRX/BitMask mode, else tries 1024×768, 1280×800, 800×600.
* **BIOS** uses VBE. If mode setting fails, the console falls back to 80×25
  VGA text; everything still works, just without the framebuffer font.
* The console derives its text grid from the framebuffer size at 8×16 pixels
  per cell, so a 1920×1080 panel gives 240×67 characters.
* There is no GPU driver, no modesetting after boot, and no hardware cursor:
  the cursor is drawn as a text cell attribute / framebuffer glyph.

## The graphical desktop

At the shell, type `gui` (aliases `desktop`, `startx`) to start the graphical
desktop: a window manager with a terminal, file browser, monitor and about
box, plus a dock and a top bar showing live RAM, CPU and the clock.

* **Mouse:** needs a PS/2 pointing device. The internal touchpad is usually
  I²C HID and will not work; an external PS/2 mouse (or a trackpoint wired as
  PS/2) does.
* **Keyboard:** the desktop terminal takes keystrokes from the same PS/2
  keyboard; `Ctrl+Q` exits the desktop and returns to the text shell.
* **Reproduce it under QEMU:** `make gui` (screenshot) or `make test-gui`
  (automated: drives the mouse and keyboard, asserts on screenshots).
* **Not there yet:** window resize/maximise, clipboard, Unicode text. Text is
  ASCII in the built-in 8x16 font.

## Storage, network, power

* **Storage:** the kernel has an ATA block driver (bus-master READ/WRITE
  DMA with a bounded PIO fallback) and mounts a FerrumFS2 partition at
  `/disk` when the firmware exposes the disk through legacy IDE ports. Native AHCI and NVMe drivers are now present and tested for
  IDENTIFY/read/write and 48/64-bit LBA, but they are exposed through the
  `ahci`/`nvme` shell commands and are **not** mounted as `/disk` yet. On a
  real NVMe laptop, `/disk` may still be absent; use `nvme info` /
  `nvme selftest` to check the drive. `dd` to the wrong device still destroys
  it — the target check above matters.
* **Persistence:** `/tmp` is RAM and the initrd is read-only. `/disk` persists
  only when a FerrumFS image is reachable through the ATA path. A USB stick
  boot does not automatically become `/disk`.
* **Networking:** the polled e1000 driver works in QEMU and on Intel e1000
  hardware. Most laptops use Intel/Realtek WiFi or a Realtek Ethernet PHY,
  which are **not** supported; there is no WiFi stack.
* **Device tests in QEMU:**
  `make test-usb` (xHCI + HID), `python3 tests/nvme/nvme_test.py --mode bios
  --lba64`, and `python3 tests/ahci/ahci_test.py`. These use scratch disks and
  do not touch the boot image; the AHCI test verifies the written LBA from the
  host after shutdown.
* **Poweroff** uses ACPI S5 (the `_S5` package parsed from the DSDT); `shutdown`
  should power the machine off. If it does not, the fallback is a halt with a
  message; use the power button.
* **Reboot** tries the FADT reset register, then `0xCF9`, then the keyboard
  controller, then a triple fault.

## Device support matrix (real hardware)

| Device / bus | Driver | Status |
|---|---|---|
| PS/2 keyboard | `keyboard.rs` (8042, set 1) | working when firmware legacy emulation is on |
| PS/2 mouse | `mouse.rs` (IRQ 12) | working for an external PS/2 device |
| xHCI USB 3 | `usb.rs` + `usb_hid.rs` | working — HID keyboard/mouse/tablet on root ports |
| EHCI USB 2 / UHCI USB 1.1 | none | not implemented |
| USB mass storage | none | not implemented |
| I²C HID touchpad/keyboard | none | not implemented; needs ACPI I²C/GPIO enumeration |
| ATA DMA/PIO disk | `ata.rs` | working on legacy IDE ports; bus-master DMA with PIO fallback |
| AHCI SATA | `ahci.rs` | working — polled IDENTIFY/read/write, `ahci` shell command |
| NVMe SSD | `nvme.rs` | working — polled admin/I-O queues, `nvme` shell command |
| Intel e1000 NIC | `e1000.rs` | working |
| Realtek/Intel WiFi, other Ethernet | none | not implemented |
| Radeon/Intel/AMD GPU | none (GOP framebuffer only) | no modesetting, no acceleration |
| Audio, battery, thermal, fan control | none | not implemented |
| PCIe ECAM, MSI/MSI-X, IOAPIC, SMP | none | drivers are polled and run on the BSP |

“In progress” means the code is being written and tested in an isolated tree;
it is not part of the shipped image until its test evidence is merged. The
working drivers are the ones listed in [README.md](../README.md) and covered by
`make test`, `make test-fs`, `make test-net`, `make test-linux` or
`make test-browser`.

## Battery, thermals, fans

The kernel runs one core in a tight idle `hlt` loop. It does not implement
cpufreq, C-states beyond `hlt`, or thermal management. The firmware/EC handles
fan control. Expect the machine to run warm but not hot, and expect battery
life to be worse than under a real OS because the CPU never enters deep idle
states.

## When it does not boot

| Symptom | Likely cause | What to try |
|---------|--------------|-------------|
| Firmware says "Security Violation" and returns to the menu | Secure Boot enforced | disable Secure Boot, clear keys |
| USB stick not listed in the boot menu | Fast Boot, Secure Boot, or the port | cold boot, another port, disable Fast Boot |
| "no bootable device" / firmware shell | booted the ESP without an MBR, or wrong entry | pick the `UEFI:` entry explicitly |
| Black screen, no text | GOP/VBE mode problem, or the loader halted | try the other firmware path; attach a serial console to see the loader messages |
| Boots, then hangs before the shell | ACPI/firmware quirk, or a panic | read the serial output; the panic path prints registers before halting |
| Keyboard dead at the shell | no legacy PS/2 emulation | use the serial console |
| Touchpad dead | I²C HID touchpad | expected; use an external PS/2 mouse or the keyboard |
| `shutdown` leaves the machine on | firmware S5 semantics differ | hold the power button; the kernel has halted safely |
| Only 1 CPU reported used | by design | SMP is not implemented |

If you are reporting a hardware issue, include: the firmware version, the
boot path (BIOS/UEFI), the serial transcript up to the failure, and the output
of `cpuinfo` and `mem` if you reach the shell.

## Safety summary

* `dd` writes whatever device you name, with no confirmation. Check with
  `lsblk` and write to the **whole USB device**, never to an internal disk.
* The OS itself does not write to block devices, does not reprogram firmware,
  and does not modify NVRAM boot entries. It exits boot services and never
  calls back into firmware except through ACPI sleep/reset registers.
* Secure Boot must be disabled for the image to run; remember to re-enable it
  afterwards if you rely on it for your normal OS.
