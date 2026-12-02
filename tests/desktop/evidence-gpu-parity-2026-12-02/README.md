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

## GNOME 46 nested X11: PASS, renderer=virgl, non-black QMP pixels

Command: `FERRUM_GPU=require python3 tests/desktop/gnome_test.py --mode nested --gpu require`

* `GNOME-LAUNCH-GPU mode=virtio-gpu renderer=virgl render_node=/dev/dri/renderD128`
* `EGLPROBE-GL vendor=Mesa renderer=virgl (LLVMPIPE ...)`
* `EGLPROBE-PIXEL rgba=255,0,0,255 glerr=0x0 OK` (the old black DRI3
  window result is gone).
* Mutter/Cogl: `GL_RENDERER: virgl (LLVMPIPE ...)`, `GNOME Shell started`,
  `org.gnome.Shell` owns its session-bus name.
* Xwayland runs its own virgl context (not `GALLIUM_DRIVER=softpipe`); the
  native compositor maps its `wl_drm` prime buffers and calls
  `FERRUM_DMABUF_SYNC` before each commit.
* QMP 1024x768: GNOME stage 800x600 at `(100,116)`,
  `top-bar-dark=8783`, `Activities-bright=319`, `wallpaper=25896`.
  The frame palette is dominated by wallpaper `(2,60,136)` and shell gray,
  not black.
* Reproducibility fixes: the Linux `VIRTGPU_GETPARAM.value` field is a user
  pointer; the old zero pointer made the launcher report
  `reason=no-3d-features`.  Mutter's effect batch also submitted 104 BO
  handles in one `EXECBUFFER`; the old 64-handle bound returned `EINVAL` and
  made Xwayland composite black.  The kernel now accepts 512 and creates one
  virgl context per DRM open description.
* Artifacts: `nested-gnome/gnome-nested-serial.log`,
  `nested-gnome/gnome-nested-test.log`,
  `nested-gnome/gnome-nested-qmp.png`.

Presentation remains GPU render + CPU readback/composite through the native
`wl_shm`-style blitter; it is not dmabuf scanout or zero-copy.

## DM login as uid 1000: PASS, renderer=virgl

Command: `make test-dm-hyprland` on `34363307`.

* The unprivileged DM run initially failed at
  `SESSION-GPU-3D node=/dev/dri/renderD128 ioctl=-13 value=0 uid=1000`:
  devtmpfs had installed every node with the generic 0644 file mode, so uid
  1000 could stat the render node but not open it `O_RDWR`, while the root
  desktop gates used virgl.  `vfs::create_dev_node` now applies the declared
  `DevInfo` permission bits; `/dev/dri/renderD128` and `/dev/dri/card0` are
  0666, `/dev/console` stays root-only 0600, and evdev nodes are 0644.
* `SESSION-GPU mode=virtio-gpu renderer=virgl render_node=/dev/dri/renderD128`
  for the logged-in uid, and Hyprland logs
  `Renderer: virgl (LLVMPIPE (LLVM 20.1.2, 256 bits))`.
* QMP 1024x768: Hyprland background plus green `(128,208)` / blue
  `(448,208)` before the toggle and red/yellow at the same points after it;
  `loginctl` listed the session, logout returned to a painted greeter, and
  the greeter's Power off reached logind and exited QEMU.
* Artifacts: `dm-gpu/dm-gate.log`, `dm-gpu/dm-serial.log`,
  `dm-gpu/dm-test.log`, `dm-gpu/dm-session.png`, `dm-gpu/dm-toggled.png`,
  `dm-gpu/dm-greeter-first.png`, `dm-gpu/dm-greeter-return.png`.

## 2D compositor `--fb` fallback: focused PASS

The installable-Sway DM gate exposed a 2D-virtio-gpu regression: the kernel
reported `virtio-gpu: KMS card0 ...` but the DM's parent compositor logged
`WAYLAND-NODRM /dev/dri/card0 missing; headless scanout`, and QMP showed the
kernel text console (only `(16,16,20)` and `(208,208,208)`).  DM passes
`--fb` whenever `renderD128` exists, but a 2D `virtio-gpu-pci` guest has no
linear firmware framebuffer.  `--fb` is now a preference: the compositor tries
the firmware framebuffer, then falls back to KMS card0.

Focused BIOS 2D virtio-gpu boot with the rebuilt compositor:

```
WAYLAND-FB-FALLBACK scanout=drm reason=no-linear-framebuffer
WAYLAND-DRM card0 mode=1280x800 pitch=5120
WAYLAND-READY ... abi=native drm=1 scanout=drm keyboard=1 pointer=1
```

Artifacts: `fb-fallback/RUN.txt`, `fb-fallback/focused-2d-boot.log`.  The
full installable-Sway DM gate rerun was interrupted during a redundant
kernel/initrd rebuild under host load, so no full-gate claim is made here.

## Merged-tree GETPARAM and package reruns (main)

The merged-tree `VIRTGPU_GETPARAM` pointer fix (`1047826f`) and the
installable-package fixes have separate rerun records:
`RUN-getparam-fix.txt`, `gnome-headless-serial-getparam-fix.log`,
`de-hyprland-test-getparam-fix.log`, `verify-getparam-fix.log`,
`de-hyprland-qmp-getparam-fix.png`, and
`tests/desktop/evidence-gnome-pkg-2026-12-02/main-pass/` (2666 files, pkg
verify 65.9 s, softpipe QMP wallpaper).  The branch nested-GNOME artifacts
under `nested-gnome/` are the virgl pixel proof above.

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
`wl_shm`.  GNOME nested presentation is GPU render + `FERRUM_DMABUF_SYNC`
readback into the imported guest pages, composited by the native CPU blitter.
The host renderer inside virglrenderer is llvmpipe on this TCG host.
