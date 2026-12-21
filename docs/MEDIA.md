# Media provenance

Every bitmap or animated image in `media/` is a real QMP/serial capture
from a FerrumOS run, or a diagram hand-authored in this repository. **No
synthetic UI, stock screenshot or host-desktop capture is presented as
FerrumOS.** The two hand-authored SVGs (`hero.svg`, `architecture.svg`) are
diagrams, not screenshots; they are labelled as such below.

The release rule is simple: a media file without a row here does not go into
the README. Each row names where the bytes came from, the command or test that
produced them, and the non-claim.

| File | Kind | Source | Command / run | SHA-256 | Honest caption |
|---|---|---|---|---|---|
| `full-image-greeter.png` | QMP capture | `build/full-image-greeter.png` (0.1.4 full image) | `python3 tests/desktop/full_image_test.py` on `build/ferrum-full-bios.img`, BIOS/QEMU TCG, 2026-12-21: SDDM autostart with the single `ferrum` account and the 8 installed-session chooser | `9425f68d…` | The shipped 0.1.4 all-in-one full image at the packaged SDDM Breeze greeter. It boots into this screen automatically; sessions are selectable with arrows/Enter, not all shown in the closed dropdown. |
| `full-image-desktop.png` | QMP capture | `build/full-image-desktop.png` (0.1.4 full image) | Same run: typed PAM login as `ferrum` -> kernel/logind session -> installed `ferrum.desktop` native Nocturne desktop; QMP scanout | `2192c6f2…` | The native Ferrum Nocturne desktop after a real SDDM/PAM login from the full image: panel, workspaces, terminal, clock and dock. |
| `login-greeter.png` | QMP capture | `build/dm-greeter-first.png` (final 0.1.3 DM run) | `make test-dm`, QMP scanout 2026-11-29 | `b2afaacd…` | The FerrumOS display manager before login. Account, masked password, session chooser and PAM sign-in. |
| `login-flow.gif` | QMP sequence | `dm-greeter-first.png`, `dm-desktop.png`, `dm-greeter-return.png` | One `test-dm` run, three QMP frames: greeter → desktop → greeter; 180/240/180 ms, looped | `69a54839…` | A three-frame login/logout sequence from one run, not a video or a composited UI. |
| `desktop-session.png` | QMP capture | `build/dm-desktop.png` (final 0.1.3 DM run) | `make test-dm`, QMP scanout 2026-11-29 | `d0d9b2fb…` | The native Nocturne desktop after a real DM login: panel, workspaces, terminal, clock and dock. |
| `gnome-shell-46.png` | QMP capture | `tests/desktop/evidence-gnome-2026-11-28/mapped/fullscreen.png` | `make test-gnome` on the KVM host `jaguar`, 2026-11-28; `gnome-shell --nested --wayland --no-x11` | `47883d96…` | A real GNOME Shell 46.0 / Mutter 46.2 nested session on the native compositor. The checkerboard is the parent compositor background, not a GNOME wallpaper. Partial session: no gsd/polkit/NetworkManager/GPU. |
| `browser-https-example-com.png` | QMP capture | `build/browser-external-example.png` (final 0.1.3 gate) | `make test-browser-external` 2026-11-29 (BIOS, e1000, slirp, TCG); URL `https://example.com/` | `b2e8791f…` | The in-tree browser loading a real external HTTPS page: DNS → TCP → TLS 1.3 → ALPN h2 → HTTP/2 → paint. Not Firefox. |
| `browser-https-wikipedia.png` | QMP capture | `tests/browser/evidence-2026-11-27/browser-external-wikipedia.png` | `make test-browser-external`; URL `https://en.wikipedia.org/wiki/Ferrum` | `f75dc9ca…` | The same native browser on a real Wikipedia article. Layout is a bounded subset; the title/bytes/TLS path are real. |
| `firefox-network-window.png` | QMP capture | `tests/firefox/evidence-2026-11-28-net-reset/fix3/firefox-window-net-redirect-bios.png` | `make test-firefox-window-net`, stage 2; real Firefox 160.0.1, HTTP 302 → trusted HTTPS loopback listener | `4e699c96…` | Real Firefox in a Wayland toplevel after the HTTP→HTTPS redirect. **Loopback fixture, not YouTube and not an external site.** |
| `firefox-local-page.png` | QMP capture | `tests/firefox/evidence-2026-11-24/page-local.png` | `make test-firefox-window-page`; `file:///disk/window-page.html` | `3c99cae9…` | Real Firefox painting the local three-colour fixture. This stage uses the explicit single-process render fallback; it makes no e10s/sandbox claim. |
| `settings-system.png` | QMP capture | `build/desktop-settings-system.png` | `make test-settings-gui` on the 0.1.3 tree, QMP scanout 2026-11-29 | `cab99999…` | The native Settings System pane on 0.1.3; live values, not a mock. The About pane states the root/no-auth boundary. |
| `settings-about.png` | QMP capture | `build/desktop-settings-about.png` | same run | `dc939c15…` | Settings About pane: release 0.1.3, native ABI v2, compositor and the explicit "no security boundary" text. |
| `x11-session.png` | QMP capture | `docs/screenshot-dm-x11.png` (committed 2026-11-28) | `make test-dm-x11`; X11 colour client inside the opt-in DM X11 session | `05536a6a…` | An X11 client in the greeter-launched Xwayland session. The checkerboard is the parent compositor background; not an Xorg desktop. |
| `sway-gtk-session.png` | QMP capture | `/tmp/ferrum-sddm/build/sddm-sway.png` | `test-dm-sddm` session chooser → Sway/GTK session, QMP scanout 2026-11-28 | `7ebd132f…` | A real GTK3 client in the Sway/GTK session package. The checkerboard is the parent compositor background; this is a session proof, not a configured Sway desktop with a bar/dotfiles. |
| `hyprland-session.png` | QMP capture | `build/dm-hyprland-session.png` | `make test-dm-hyprland` on 2026-11-30 (BIOS, virtio-gpu, TCG); fixed `ferrum-hyprland` `.fpkg` install, reboot, DM → PAM/logind → Hyprland | `a7bd6f5d…` | Real Hyprland 0.42/Aquamarine 0.2 nested on the native `wl_shm` compositor, GTK probe green/blue; no config-error banner. Not GBM/DRM/EGL parity. |
| `tiling-browser.png` | QMP capture | `build/wayland-tiling-browser-tile.png` (main build, 2026-11-27) | `make test-wayland-tiling`; `about:ferrum` in a tiled browser client | `a3453479…` | The native `--tiling` M1 compositor: master/stack, gaps, borders and a real browser tile. **Not Hyprland/Sway.** |
| `larp-console.png` | QMP capture | `docs/media/larp-console.png` (QMP framebuffer) | `python3 tests/larp/larp_test.py --capture docs/media/larp-console.png`, BIOS, 2026-11-29 | `66dbf0e0…` | The live `/bin/larp` report on the FerrumOS framebuffer console. It reads kernel facts through native syscalls; it is a diagnostic, not a benchmark. |
| `system-status.png` | QMP capture | `docs/media/system-status.png` (QMP framebuffer) | `python3 tests/status/status_test.py --capture docs/media/system-status.png`, BIOS, 2026-11-29 | `7153a242…` | The live `/bin/status --fetch` neofetch-style layout with ANSI colour: iron-cube logo, identity, uptime, CPU, memory, disk, network, session, tasks, audit and health. Diagnostic, not a benchmark. |
| `perf/perf-abi-entry.svg` | Generated chart | `media/perf/perf-data.csv` rows `abi_entry` | `python3 tools/perf_chart.py`; data from `docs/PERFORMANCE.md` §3.3 and `tests/perf/results/fast-opt/` | `7401a009…` | TCG cycles/call in one boot. Not wall-clock, not physical hardware. |
| `perf/perf-vdso.svg` | Generated chart | CSV rows `vdso` | same | `bf960c8f…` | vDSO page read vs trapped syscall/ Linux syscall. Log scale. |
| `perf/perf-ffs2.svg` | Generated chart | CSV rows `ffs2` | same; source `tests/perf/results/ffs2-commit-ab-*` | `3f683bef…` | FFS2 baseline vs batched COW commit. Log scale. |
| `perf/perf-pipe.svg` | Generated chart | CSV rows `pipe` | same; source `tests/perf/results/pipe-waitq-final` | `98442f39…` | Pipe wait queue vs 2 ms polling. Same workload/fixture. |
| `flex-dashboard.png` | QMP capture | `docs/media/flex-dashboard.png` (QMP framebuffer) | `run /bin/flex --demo` on the final 0.1.3 BIOS image, 2026-11-29 | `14639d93…` | One complete FLEX dashboard frame from the same draw path as the animated TUI: live identity, memory, disk, network, tasks, session, audit and health, with the neon FERRUMOS block wordmark and signal trace. Static demo frame; animation is driven by `make test-tui` through PTYs. |
| `hero.svg` | Hand-authored diagram | This repository | Text/geometry edited in-tree; no external assets | `d88e4ea7…` | Brand banner. The terminal excerpt is an illustration of `/bin/status`; the real report is in `system-status.png` and the test log. |
| `architecture.svg` | Hand-authored diagram | This repository | Text/geometry edited in-tree | `49f6b0b6…` | A component map, not a screenshot. Claims in it are owned by the linked docs. |

`media/perf/perf-data.csv` is the source of record for every chart value;
each row cites `docs/PERFORMANCE.md` and the result directory. The chart
generator refuses to claim a measurement it cannot find in that CSV and can
verify its output with `python3 tools/perf_chart.py --check`.

## Known gaps in this release

- Weston is not included in the 0.1.4 full image: its `wl_shm_pool.resize`
  uses `mremap` on MAP_SHARED memfd pages, which the Linux ABI rejects, so
  the release image drops the stale Weston descriptor.  Its `--no-config`
  path and `/usr/lib` compatibility link remain outside the release image.
- Firefox has not played YouTube: YouTube returned its server-side
  sign-in/bot gate for this host IP.  The external HTTPS proof for Firefox is
  `https://example.com/` in the window; the local H.264/AAC MP4 plays with
  the in-tree FFmpeg decoders.  No render-parity, GPU or general-site claim
  is made.
- The GNOME, Hyprland, Sway, Plasma and end-4 captures run as nested sessions
  on the native `wl_shm` compositor; the GNOME capture shows the parent
  compositor’s checkerboard because a nested compositor has no output of its
  own.  These are session proofs, not GBM/DRM/Weston/KWin/Mutter desktop
  parity.
- QMP frames are the source for UI captures; serial transcripts are the
  source for console screenshots such as `system-status.png`.

## Reproducing a capture

QMP captures are written by the gate itself. The typical pattern is:

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/media make test-desktop
QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/media make test-dm
QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/media make test-wayland-tiling
```

The Firefox and GNOME gates need their staged payloads and, for the GNOME
session, a KVM host with enough memory; see
[tests/firefox/README.md](../tests/firefox/README.md) and
[tests/desktop/evidence-gnome-2026-11-28/mapped/README.md](../tests/desktop/evidence-gnome-2026-11-28/mapped/README.md).
A capture that was not produced by a run is not added to this table.
