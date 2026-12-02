# Compositor linux-dmabuf zero-copy scanout evidence (2026-12-02)

Branch `dmabuf-scanout`, based on main `a1c34fc6`; worktree
`/home/ubuntu/ferrum-worktrees/dmabuf-scanout`.

## Command

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/dmabuf-scanout make test-dmabuf
```

Host: Ubuntu 24.04, QEMU 8.2.2, no `/dev/kvm` (TCG), virtual `vgem` render
node, `-display egl-headless -device virtio-gpu-gl-pci`; the host renderer
inside virglrenderer is llvmpipe.

## Result

`RESULT: PASS` (exit 0).

```
compositor ready scanout=drm ids=('48', '32', '16')
running wl_shm fallback/QMP companion (before GL scanout)
QMP unavailable for the wl_shm companion too: ... 'no surface'
PASS wl_shm companion CPU composite at 16,48 640x480 (QMP blocked by egl-headless)
client reached direct-scanout hold
QMP unavailable for the GL scanout: ... 'no surface'
QEMU trace 237 events, 5 set_scanout, 101 res_flush, 0 host->guest transfers
PASS QEMU bound imported resources 0x4001 and 0x4005 to scanout 0, flushed both, no host->guest transfer
PASS zero-copy linux-dmabuf -> PRIME import -> ADDFB2 scanout
```

Guest serial (`dmabuf-serial.log`) records the producer and compositor sides:

```
WAYLAND-LINUX-DMABUF-BIND ... version=3 formats=2 modifiers=linear
DMBUF-FORMAT format=0x34325258
DMBUF-MODIFIER format=0x34325258 modifier=0x0
DMBUF-RESOURCE-1 handle=268435456 res=0x4001 1280x800 stride=5120 format=0x34325258 modifier=0x0 fd=8
WAYLAND-LINUX-DMABUF-ADD ... plane=0 fd=9 offset=0 stride=5120 modifier=0x0
WAYLAND-DMABUF-DIRECT ... fb=1073741825 handle=268435460 res=0x4001 1280x800 stride=5120 connector=48 crtc=16
DMBUF-FRAME-1 done=1 released=0
WAYLAND-DMABUF-RELEASE ... buffer=... reason=replaced restored=0
DMBUF-RELEASE ... slot=0 total=1
DMBUF-RESOURCE-2 handle=268435461 res=0x4005 1280x800 stride=5120 format=0x34325258 modifier=0x0 fd=8
WAYLAND-DMABUF-DIRECT ... fb=1073741826 handle=268435464 res=0x4005 1280x800 stride=5120 connector=48 crtc=16
DMBUF-FRAME-2 done=2 released=1
DMBUF-RELEASE-OK released=1
DMBUF-HOLD seconds=12
WAYLAND-DMABUF-DROP ... reason=buffer-destroyed
DMBUF-DONE failures=0
DMBUF-PASS
```

QEMU trace (`dmabuf-trace.log`) shows the imported host resources on scanout
0 and no host-to-guest transfer:

```
virtio_gpu_cmd_set_scanout id 0, res 0x4001, w 1280, h 800, x 0, y 0
virtio_gpu_cmd_res_flush res 0x4001, w 1280, h 800, x 0, y 0
virtio_gpu_cmd_set_scanout id 0, res 0x4005, w 1280, h 800, x 0, y 0
virtio_gpu_cmd_res_flush res 0x4005, w 1280, h 800, x 0, y 0
```

The client never calls `gbm_bo_map` or `glReadPixels`; it exports each GBM
front buffer with `gbm_bo_get_fd` and commits it through
`zwp_linux_dmabuf_v1` v3.  The compositor imports the fd with
`PRIME_FD_TO_HANDLE`, registers it with `ADDFB2`, and calls `SETCRTC`.
`wl_buffer.release` for frame 1 arrives only when frame 2 replaces it on
scanout 0 (hold-until-replaced), not immediately after the first frame.

## Sibling regressions on the same branch

All run with `QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/dmabuf-scanout`:

* `make test-virgl` -- `RESULT: PASS`; `renderer=virgl`, shader draw, host
  readback, submit counter `0 -> 3`.
* `make test-egl-gbm` -- `RESULT: PASS`; `SET_SCANOUT res 0x4001`, QMP
  `no surface` recorded as the same QEMU limitation.
* `make test-wayland-native` -- `WAYLAND-NATIVE: PASS`; native wire client,
  real `libwayland-client`, QMP pixels, no-DRM firmware scanout, clipboard,
  subsurfaces, popups, viewporter and touch honesty.
* `make test-desktop` -- `DESKTOP: PASS`; 1280x800 QMP desktop, input,
  PTY shell, drag/snap/maximize and the no-DRM fallback.
* `make verify` -- 21/21 checks on both `ferrum-bios.img` and
  `ferrum-uefi.img`.

The packaged Hyprland/GNOME gates were not rerun in this lane; the focused
linux-dmabuf gate and the Wayland/desktop regressions above are the evidence
for this change.  The default desktop still composes on the CPU; direct
scanout is opt-in.

## Non-claims

* No physical GPU, KVM, hardware compositor or Zen/Firefox GPU path.
* No QMP capture of the GL scanout: QEMU 8.2 egl-headless returns
  `no surface`.  It also refuses QMP for the 2D virtio-gpu-gl console in
  this configuration, so this gate makes no QMP pixel claim; wl_shm QMP
  pixels are covered by `make test-wayland-native` / `make test-desktop`.
* Direct scanout is one fullscreen linear XRGB8888 buffer on one CRTC.  No
  atomic KMS, explicit dma-fence, hardware cursor/overlay plane, scaling,
  multi-plane composition or vblank event.  Any second surface, cursor,
  scale/crop or ARGB buffer uses the CPU composite fallback.
* Release is a bounded hold-until-replaced rule, not a dma-fence.
