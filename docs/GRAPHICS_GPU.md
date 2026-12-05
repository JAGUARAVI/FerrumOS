# Native GPU (AMD / NVIDIA) — evidence and limits

This document is the owning document for `gpu/core/` and
`kernel/src/drm_hw.rs`: the native AMD and NVIDIA drivers and the
vendor-neutral core beneath them.  The virtio-gpu driver and the Mesa/virgl
paths live in `docs/GRAPHICS.md` and are not repeated here.

## What exists

`gpu/core` is a `no_std` crate with no third-party dependency, shared by the
kernel (`kernel/gpu_core`) and the host tests (`gpu/core/tests`).  The kernel
therefore runs exactly the code the host tests exercise.

| Module | Contents |
| --- | --- |
| `pci` | PCI id tables GCN1..RDNA3 and Kepler..Blackwell, BAR validation, vendor classification |
| `mmio` | `Bus`/`SystemMem` traits, `MmioBus` over a mapped BAR; the only `unsafe` in the crate |
| `vram` | VRAM and GTT best-fit arenas, aligned allocation, page tables and PTE encoding |
| `ring` | bounded command rings with wrap padding, submission bookkeeping, monotonic fences |
| `kms` | CRTC/encoder/connector/plane objects and atomic-commit validation (mode vs. clock vs. connector vs. plane rectangles) |
| `edid` | strict EDID 1.3/1.4 parsing, established/standard timings, detailed timing, CEA-861 VIC |
| `dp` | DPCD capability read, link-rate/lane choice, banded link training, EDID over I2C-over-AUX |
| `vbios` | AMD ATOMBIOS master data and `firmware_info`; NVIDIA BIT/DEVINIT and its display records |
| `fw` | AMD `amdgpu` headers and PSP directory; NVIDIA `NVFW` containers, WPR2 layout, GSP queue mechanics and message framing |
| `amd` | IP discovery, GMC programming, PSP mailbox, SMU messages, GFX/SDMA rings, DCN timing + scanout |
| `nvidia` | PMC/engine enable, WPR2 + GSP bootstrap, PFIFO runlist/channel, SOR AUX + link training, head timing + scanout |
| `sim` | deterministic register model for both vendors |

## What actually executed

`gpu/core/tests/driver_sim.rs` drives the **real** `amd`/`nvidia` functions
against `sim::SimBus`.  Eleven tests exercise:

* AMD probe: ATOMBIOS parse, IP discovery parse, VRAM size, rejection of a
  truncated or fingerprint-less VBIOS;
* AMD firmware: `amdgpu` header validation rejecting a bad blob before any
  ring is touched, PSP directory staging, one PSP mailbox round-trip per IP
  block (`psp:loaded`), SMU version/interface/UCLK/voltage messages;
* AMD memory: GMC VRAM/GTT apertures, context-0 page table programmed at the
  arena's physical address, TLB invalidate;
* AMD submission: a GFX batch whose `EVENT_WRITE(EOP)` fence lands in memory,
  and an SDMA copy whose bytes are verified after the fence retires;
* AMD display: EDID read over AUX, DP link training to HBR3 ×4, DCN totals and
  scanout address read back, a flip to a second surface;
* NVIDIA probe and GSP: architecture cross-check, WPR2 placement/lock, staged
  `NVFW` image, queue boot message, GSP-ready mailbox, `AwaitingRpcDefinitions`
  state;
* NVIDIA pre-GSP: Kepler and Pascal bring up display and FIFO without WPR2;
* NVIDIA submission: a GPFIFO entry whose method releases a semaphore;
* NVIDIA display: EDID over SOR AUX, link training, head timing/scanout
  read-back;
* KMS atomic validation: a valid committed timing, an out-of-range
  destination, a disconnected connector and a plane on the wrong CRTC;
* arena partition invariants (fixed state never overlaps VRAM) and the
  backing-offset conversion rejecting addresses past the arena;
* hot-plug connect/disconnect on both vendors.

Run it with:

```sh
cd gpu/core && cargo test
```

That is 50 unit tests plus 19 end-to-end tests.  `make test-gpu-hw` runs the
same suite and, when a QEMU build exposes `virtio`/vendor overrides, adds a
guest enumeration run (see below).

## What is only simulated

The simulator implements **the register contract this repository documents**.
It is not a cycle-accurate model and it cannot prove that a register value is
correct on silicon.  Specifically, the following are *not* hardware-proven:

1. Every offset marked `contract` in `kernel/src/../gpu/core/src/regs_amd.rs`
   and `regs_nv.rs`.  The files mark each block; the contract ones are
   Ferrum's own numbering and must be reconciled against a VBIOS/IP-discovery
   dump on a real card.
2. Firmware authentication.  The PSP/GSP models accept a structurally valid
   container and return success; real firmware cryptographically verifies
   signatures and will reject a spliced image.
3. Display electrical behaviour: DP link training against a real sink,
   pre-emphasis/voltage-swing tables per silicon revision, and panel power
   sequencing.
4. Interrupt delivery.  A ring-completion MSI-X vector is allocated,
   programmed and its handler counts interrupts (`irq_vector`/`irq_count` in
   the HW_INFO UAPI), but `submit_gfx`/`submit_gpfifo` still *poll* the fence
   in memory; the interrupt does not yet wake the waiter.  Converting the
   wait to a blocking interrupt wait is the next step.
5. GSP-RPC.  The queue mechanics and message framing are implemented; the
   *opcodes* are not published and are deliberately not invented.  A physical
   Turing+ bring-up must import the command definitions from the MIT-licensed
   `open-gpu-kernel-modules` headers (`gsp.h`) and implement the RPC client.
6. VRAM/GTT placement above 4 GiB, IOMMU interaction, resizable BAR, power
   management (DPM/clock/voltage), fan/thermal control and suspend/resume.
7. An HPD-driven display service: `poll_hotplug`/`hpd_ack` read and clear the
   line, but nothing yet schedules an EDID re-read or a udev event when it
   changes.

## The QEMU enumeration leg

QEMU 8.2's `pci-testdev` does not accept a vendor/device override
(`vendor-id`/`x-pci-vendor-id` are rejected by the device), so a synthetic
AMD/NVIDIA function cannot be presented to the guest on this host.  The
enumeration test therefore proves the *kernel probe path* differently:

* `make test-gpu-hw` runs the host suite, and
* a guest run boots with no AMD/NVIDIA device and asserts that the driver
  declines cleanly (`card1` absent, no panic, virtio card0 unchanged).

That is honest but weak.  A machine with a real card, or a QEMU tree that
accepts a custom vendor id, would exercise `drm_hw::init` against actual
configuration space.

## The card1 UAPI

`/dev/dri/card1` exposes a KMS subset over the native driver's real
resources.  Everything below reads or programs live state; nothing is stubbed.

| ioctl | Behaviour |
| --- | --- |
| `VERSION` | driver name (`ferrum-amdgpu` / `ferrum-nouveau`) and date |
| `GET_CAP` | dumb buffer, PRIME (import\|export), monotonic timestamps |
| `GETRESOURCES` | one CRTC, one encoder, one connector, live framebuffers |
| `GETCRTC` / `GETENCODER` / `GETCONNECTOR` | the programmed timing and the connector's EDID mode |
| `CREATE/MAP/DESTROY_DUMB`, `ADDFB(2)`, `RMFB`, `GETFB` | buffers in the driver's VRAM arena |
| `SETCRTC` / `PAGE_FLIP` / `DIRTYFB` | program the scanout register and wait for its fence |
| `MODE_ATOMIC` | `kms::validate` over the property list; `TEST_ONLY` returns the same verdict without programming |
| `FERRUM_GEM_CREATE/INFO/MAP/DESTROY` | native GEM in VRAM with a CPU map |
| `PRIME_HANDLE_TO_FD` / `PRIME_FD_TO_HANDLE` | dma-buf export/import; the fd reads/writes/maps the real surface |
| `FERRUM_HW_INFO` | vendor, PCI address, VRAM/GTT, EDID/mode count, PSP/SMU version, WPR2 and GSP state, MSI-X vector and interrupt count, live hot-plug state |

Hot-plug: `drm_hw::poll_hotplug` reads the DIO `HPD0_STATUS` bit (AMD) or the
SOR attach/HPD bank (NVIDIA) and refreshes the cached connector state, so
`GETCONNECTOR` and `HW_INFO` report the line rather than a probe-time
constant.  `hpd_ack` consumes a latched interrupt.  A periodic display
service that re-reads EDID on a state change is the next step; the read path
exists and is tested, the service that calls it on an interrupt does not.

The `FD_DMABUF` id carries a marker bit (`DMABUF_NATIVE`) so the shared
read/write/mmap/sync/release paths dispatch to this card without colliding
with the virtio driver's GEM slots.

## Physical bring-up checklist

Smallest first step, then in order:

1. Boot on hardware with an AMD card whose PCI id is in `AMD_IDS`.  Check the
   log line for `gpu: AMD <name>` and whether VBIOS/IP discovery parsed.  If
   it says "no readable VBIOS", the ROM BAR read in `read_vbios` needs the
   machine's actual ROM enable sequence.
2. Dump the VBIOS (`/sys/bus/pci/devices/.../rom`) and compare every `contract`
   offset in `regs_amd.rs` with the real IP-discovery block bases.  Fix the
   table; the sequencing above it does not change.
3. Install `linux-firmware` under `/disk/lib/firmware` and confirm the PSP
   accepts each blob (the log distinguishes missing vs. rejected).
4. Attach a DP/HDMI panel; verify EDID and link training, then a modeset.
5. Replace the polled fence wait in `gfx_kick_and_wait`/`submit_gpfifo` with
   a blocking wait on the (already programmed) completion vector, and add one
   vector per ring.
6. For NVIDIA Turing+: provide the GSP blobs, verify WPR2 lock and GSP-ready,
   then port the RPC opcode table from `open-gpu-kernel-modules` and issue the
   first real RPC (e.g. `GET_SUPPORTED_FEATURES`).

Each step has a marker in the boot log so it can be checked without a debugger.

## Licensing

The register offsets and packet formats are written from publicly documented
material: AMD's published register databases and `psp_gfx_if.h`, and the
MIT-licensed NVIDIA `open-gpu-kernel-modules` headers.  No GPL kernel driver
source (nouveau, amdgpu) was copied.  Firmware blobs are **not** vendored:
they are loaded from the machine's firmware tree at run time, and the driver
never redistributes them.  The simulator's synthetic VBIOS/EDID images are
generated in-tree and contain no vendor data.
