# Changelog

FerrumOS uses release tags for public drops. This file is a short index; the
authoritative evidence and boundaries are in the owning document and the
`RELEASE-NOTES.md` attached to each release.

## 0.1.4 — full desktop alpha (2026-12-21)

- **All-in-one full image** (`ferrum-0.1.4-full.img.xz`): boots into the
  packaged SDDM Breeze greeter with one clean `ferrum` account and all eight
  installed sessions selectable — native Ferrum Nocturne desktop, Hyprland
  0.42/Aquamarine, Sway 1.9 + GTK3, GNOME Shell 46/Mutter, KDE Plasma 5.27,
  end-4/QuickShell 0.3.2, Ferrum GTK and Ferrum X11/Xwayland — plus real
  Firefox 160.0.1 with FFmpeg H.264/AAC/VP8/VP9/AV1 decoders, Mesa
  softpipe/virgl, libpam, D-Bus, ALSA/PulseAudio, GTK3/GTK4 and Qt6.
- Focused full-image smoke (BIOS/QEMU TCG): SDDM autostart, eight sessions
  listed, typed PAM login into native desktop, Hyprland and X11 sessions,
  `loginctl` visibility, QMP screenshots (`docs/media/full-image-*.png`).
- SDDM now creates `/run/user/<uid>` and `/run/hypr` for Hyprland/end-4
  before the credential switch; the session launcher rebases a compositor's
  relative `--socket=NAME` onto the per-login runtime directory.  X11
  helpers (`x11-launch`/`x11-wm`/`x11-probe`, dash) ship in the full image.
- QuickShell's host libpam copy is isolated under `/lib/host` so the native
  libpam/PAM stack is not overwritten; v2 package index validation accepts
  255-byte path components.
- Firefox window loads external `https://example.com/` over TLS 1.3/ALPN h2
  and plays a local H.264/AAC MP4; YouTube playback is not claimed (blocked
  by YouTube's server-side bot gate for this host IP).
- Not included: Weston in the full image (its `wl_shm_pool.resize` uses
  `mremap` on shared memfd pages, rejected by the Linux ABI); stale Weston
  descriptor is dropped from the release image.

## 0.1.3 — first public alpha (2026-11-29)

- Repository made public; README, media gallery, architecture diagram,
  provenance table and performance charts added.
- Typed SDDM-class display manager with an installed-session chooser:
  greeter → PAM/Argon2id → kernel/logind session → desktop → logout.
- Real GNOME Shell 46 / Mutter 46.2 nested on the native compositor through
  Xwayland 24.1.6, with QMP-evidenced pixels (partial nested session).
- In-guest native C/C++: Clang/LLVM 18, GNU binutils 2.42, musl + libc++
  runtime, `ferrum-cc`/`ferrum-c++` and TLS-aware linking.
- FerrumFS2 free/refcount/checksum fix and the Firefox network-window gate
  (HTTP → trusted HTTPS → rejected certificate; sandboxed e10s content).
- `/bin/larp`: the deterministic live system report behind the README
  "Is this a LARP?" section, with a canonical `--json` form and
  `fabricated_metrics: 0`; gated by `make test-larp`.
- `/bin/status`: one live report for identity, uptime, memory/storage,
  network/DHCP, session/privilege, busiest tasks and recent audit events,
  with ANSI colour, a neofetch-style `--fetch` layout, and
  `--json`/`--short`/`--check`; gated by `make test-status`.
- `/bin/htop`: native interactive process/resource view (scheduler-tick CPU
  share, memory/disk bars, sort/scroll, termios restore) and `/bin/flex`: an
  animated FLEX neon dashboard with a load-derived signal trace and live
  system panels. Both are PTY gates in `make test-tui`.
- Kernel image `.bss` win from main `40945029`: 13,268,224 -> 10,047,168
  bytes (-24.28%) by moving inotify, epoll and the diagnostic IPC ring out of
  `.data`; the Rust research report is [REPORT.md](REPORT.md) and its P0/P1/P2
  recommendations are not claimed as implemented.
- Mesa virgl 3D UAPI: 3D feature capset, context creation and submit path
  (`make test-virgl`, renderer `virgl`).
- ENOSYS/procfs/sysfs audit completion, open-file-description `ftruncate`/
  `flock` fixes, and the in-guest TinyCC boundary documentation.

Known limits: no Hyprland session, no YouTube/external-site Firefox page, no
GNOME/KDE/Hyprland parity, no GBM/EGL desktop GPU path, no physical-hardware
validation. See the release notes.

## 0.1.2 — testing alpha (2026-11-28)

- Native libpam-compatible ABI and graphical login manager; native D-Bus
  broker/logind; ALSA UAPI and HDA playback; DRM render node and softpipe
  EGL/GLES2; four-pane Settings GUI.
- Firefox test image: about:blank window, local page pixels, network-window
  gate with a test CA; Linux ABI /proc and /sys gaps closed.
- FFS2 free/refcount/checksum fix; 4Kn, NTFS, exFAT and ext4 read paths.

## 0.1.1 — testing alpha (2026-11-27)

- Desktop and Firefox page milestones, wider Linux ABI coverage, package
  repository and SDK runtime.

## 0.1.0-alpha.1 — first tagged alpha (2026-11-25)

- BIOS/UEFI hybrid images, native ABI, Linux ABI, FFS2, networking, USB,
  desktop, browser and the initial release asset set.
