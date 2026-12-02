# GPU-parity evidence (2026-12-02, branch `gpu-parity`)

Host: Ubuntu 24.04, QEMU 8.2.2, no `/dev/kvm` (TCG), no physical GPU.
`vgem` provides `/dev/dri/renderD128`; QEMU uses `-display egl-headless` +
`virtio-gpu-gl-pci`, so the host renderer inside virglrenderer is llvmpipe.
This is guest virgl over QEMU TCG, not hardware-GPU parity.

Host setup used:

```sh
tools/gpu-virgl-host.sh status
tools/gpu-virgl-host.sh enable     # modprobe vgem + chmod 666 renderD128
```

## Hyprland installable session: PASS, renderer=virgl, QMP pixels

Command: `FERRUM_GPU=require python3 tests/desktop/de_hyprland_test.py --gpu require`

* `SESSION-GPU mode=virtio-gpu renderer=virgl render_node=/dev/dri/renderD128`
* Hyprland log: `Renderer: virgl (LLVMPIPE (LLVM 20.1.2, 256 bits))`
* Hyprland's Aquamarine output is `WAYLAND-1`; the parent has no dmabuf, so
  Mesa renders on the virtio render node and the output FBO is read back into
  the `wl_shm` swapchain.
* QMP frame 1024x768: Hyprland `0xff203040` background (32 sampled points),
  GTK client green/blue before toggle; after `c`, red at `(96,176)` and
  yellow at `(416,176)`.
* Pointer button/keyboard reached the GTK client; `q` exited, package state
  survived a real reboot with post-install FFS2 fsck.
* Artifacts: `de-hyprland-serial.log`, `de-hyprland-test.log`,
  `de-hyprland-qmp.png`.

## GNOME installable package gate (2D/softpipe QMP): PASS

Command: `python3 tests/desktop/gnome_pkg_test.py --gpu off --probe-timerfd --evidence tests/desktop/evidence-gnome-pkg-2026-12-02/gpu-softpipe`

* Fresh FFS2 base, local `.fpkg` repo, `ferrum-de-runtime-1/2`,
  `ferrum-session`, then `ferrum-gnome` installed by the guest `pkg`
  manager (v2 package, 2666 files), reboot, descriptor scan, then
  `ferrum-session --session gnome`.
* `GNOME-LAUNCH-GPU mode=softpipe reason=no-3d-features` (2D virtio-gpu
  model), `EGLPROBE-GL renderer=softpipe`.
* QMP 1280x800: GNOME stage 800x600 at `(100,116)`, top-bar-dark `9976`,
  Activities-bright `319`, wallpaper-red `99830` (`87.57%` of sampled
  stage), 9 capture attempts.
* `pkg verify ferrum-gnome` PASS in 59.9 s; post-gate host fsck PASS.
* Artifacts: `gnome-pkg-report.json`, `gnome-pkg-session.png`,
  `gnome-pkg-window.png`, `gnome-pkg-serial.log`, `gnome-pkg-test.log`.

## GNOME 46 headless: PASS, Cogl/EGL renderer=virgl

Command: `FERRUM_GPU=require python3 tests/desktop/gnome_test.py --mode headless --gpu require`

* `GNOME-LAUNCH-GPU mode=virtio-gpu renderer=virgl render_node=/dev/dri/renderD128`
* Mutter/Cogl: `GL_VENDOR: Mesa`, `GL_RENDERER: virgl (LLVMPIPE ...)`,
  `Added virtual monitor Meta-0`, `GNOME Shell started`.
* Artifacts: `gnome-headless-serial.log`, `gnome-headless-test.log`.

### Merged-tree GETPARAM fix and rerun (main, 2026-12-02)

The first merged-tree rerun fell back to softpipe even though QEMU was on
`virtio-gpu-gl-pci`: both desktop launchers passed `value=0` in
`struct drm_virtgpu_getparam`.  Linux defines `value` as a user pointer to
the u64 output, so the kernel correctly returned `EFAULT`.  The fix passes
`&value` in `tests/desktop/gnome_launch.c` and
`user/programs/session.rs`.

Re-run on main `76e3b29e` + the fix:

* `make test-gnome-gpu` PASS: `GNOME-LAUNCH-GPU mode=virtio-gpu
  renderer=virgl`, `GL_VENDOR: Mesa`, `GL_RENDERER: virgl (LLVMPIPE ...)`,
  `Added virtual monitor Meta-0`, `GNOME Shell started`.
* `make test-de-hyprland` PASS: the gate requires
  `SESSION-GPU mode=virtio-gpu renderer=virgl` and Hyprland's
  `Renderer: virgl`; QMP 1024x768 red `(96,176)` / yellow `(416,176)`.
* `make verify` 21/21.
* Artifacts: `RUN-getparam-fix.txt`,
  `gnome-headless-serial-getparam-fix.log`,
  `de-hyprland-test-getparam-fix.log`,
  `de-hyprland-qmp-getparam-fix.png`, `verify-getparam-fix.log`.

The nested-X11 blocker below is unchanged.

### GNOME nested-X11 blocker (not claimed)

The same launcher selects virgl for the nested session and Mutter logs
`GL_RENDERER: virgl`, but the EGL Xlib/DRI3 window buffer stays black:

* `EGLPROBE-PIXEL rgba=0,0,0,0 glerr=0x0 BAD` and
  `EGLPROBE-FRONT rgba=0,0,0,0 glerr=0x0` after `glClear` + `glFinish`.
* Xwayland's window GEM is exported with `res=0` (never wrapped as a virgl
  resource), so the native compositor imports and composites zero pages.
* Consequence: `make test-gnome` / `make test-gnome-pkg` default to the
  truthful 2D + softpipe path for their QMP wallpaper evidence.  Passing
  `--gpu require` to the nested gate fails instead of claiming black pixels.

The blocker is the guest Mesa virgl DRI3/X11 window-buffer path, not QEMU's
host virglrenderer and not renderer selection.

## Raw GPU gates

* `make test-virgl`: PASS; `renderer=virgl`, shader draw, host readback,
  submit counter `0 -> 3` (`test-virgl.log`).
* `make test-egl-gbm`: PASS; `renderer=virgl`, EGL/GBM window, PRIME fd mmap
  pixels (`tl=0xff0000ff`, `tr=0xffffffff`, `bl=0xffff0000`), ADDFB2 direct
  scanout resource `0x4001`, QEMU trace `SET_SCANOUT`/`RESOURCE_FLUSH`.
  QMP has no 2D surface for this GL scanout on QEMU 8.2 (`test-egl-gbm.log`).
* `make verify`: 21/21 (`verify.log`).

## Non-claims

No physical GPU, KVM, Venus/Vulkan, dmabuf presentation/scanout, zero-copy,
hardware cursor/overlay, multi-GPU, multi-output, or native Firefox/Zen GPU
compositing.  Hyprland presentation is GPU render + CPU FBO readback into
`wl_shm`.  GNOME nested GPU pixels are not claimed (see blocker above).
