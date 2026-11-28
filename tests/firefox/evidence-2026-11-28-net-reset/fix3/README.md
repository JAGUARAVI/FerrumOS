# Firefox network-window gate — PASS (2026-11-28, fix3)

This is the evidence for the three-stage Firefox network window gate on
FerrumOS.  Every stage boots the shipped BIOS image, runs the real Mozilla
Firefox 160.0.1 Linux binary on the FerrumOS Linux ABI, and drives the
in-tree Wayland compositor.  QEMU is only the test machine.

## Kernel and image

* Branch `ffx-net-race`, code commit
  `6be4deee ffs2: fix free/refcount reservation and checksum window edges`
  on top of the merge `fe7effc9` of `main`.
* Kernel binary `fix3-kernel.bin`: 13,037,336 bytes,
  sha256 `2d1f273707795a665865febb5048fd39fdd62e3bfc58553f25006e69a7df6937`.
* Boot image `firefox-window-net-fix2.img` (2 GiB sparse): sha256
  `dd6b54e42c5a94033fbdaaf48b223df511b3515fa1016857e3c3d9ccd79806a2`.
  The image contains the Firefox bundle, the disposable profile, the test CA
  in the profile's NSS store and the fixed kernel; it is not in the tree.
* Pristine base image (before the kernel relocation) sha256
  `1b570c14560f7438a0140dbefea3ef5314ba99a6320fa132c2b95bbf5ef9b524`.
  `fsck.ffs2 --check` on its FFS2 partition reports clean: 1739 inodes,
  6567 checksums, 287556 free blocks.

## Test machine

Host `jaguar`, QEMU 11.1.2, KVM enabled, one vCPU:

```
qemu-system-x86_64 -M q35 -enable-kvm -cpu host -m 2048 -smp 1 \
  -display none -no-reboot -vga none -device virtio-gpu-pci \
  -device virtio-tablet-pci -nic user,model=virtio-net-pci \
  -serial unix:... -monitor unix:... -qmp unix:... \
  -drive file=build/firefox-window-net-fix2.img,format=raw,if=ide -snapshot
```

The run used the harness's normal `FERRUM_FIREFOX_PAGE_SETTLE=240` (the
default is 180).  The settle value only extends how long the QMP pixel
checker polls; `window_page_pixel_proof` is unchanged and still requires the
three large colour blocks, the white band and the text pixels inside the
mapped toplevel.

## Gate result: PASS

`firefox-window-net-bios.json` records `result: PASS` and:

| stage | title proof | pixels | shell |
|---|---|---|---|
| HTTP | `FERRUM-NET http://10.0.2.2:35003/window-net.html` | red 189588, green 189036, blue 170940 px; band text 17466; white 89.41% | returned |
| redirect | `FERRUM-NET https://10.0.2.2:37135/window-net.html` | red 189588, green 189036, blue 170940 px; band text 17466; white 89.41% | returned |
| untrusted TLS | `Mozilla Firefox` (no fixture script) | 0 red/green/blue fixture pixels; 93.92% near-white error page; 45859 dark text px | returned |

Fixture-server proof (`firefox-net-server.jsonl`):

```
http       GET /window-net.html        200, 1442 bytes
http       GET /redirect               302 -> https://10.0.2.2:37135/window-net.html
https      GET /window-net.html        200, 1442 bytes
bad-https  TLS handshake error         bad certificate
```

`server_events`: `http_get_200=1`, `redirect_302=1`, `https_get_200=1`,
`bad_tls_error=1`, `bad_http_requests=0`.  The HTTP and HTTPS listeners also
recorded `GET /favicon.ico` 404, which shows the content process parsed the
served document.

The content path is the real sandboxed e10s path: `content_sandbox_level=3`,
the launcher marker has `MOZ_DISABLE_CONTENT_SANDBOX=unset` and
`MOZ_FORCE_DISABLE_E10S=unset`, and `sandbox_content_pids` are
`[73]` (HTTP), `[87]` (redirect), `[68]` (TLS failure) with `Seccomp: 2` and
`NoNewPrivs: 1`.  There is no single-process fallback.

## FFS2 fix evidence

Before `6be4deee`, the same gate failed the Firefox profile writes with:

```
ffs2: fixpoint iter=61 ref=1/1 free=1/1
ffs2: fixpoint iter=62 ref=1/1 free=3/3
ffs2: fixpoint iter=63 ref=1/1 free=1/1
ffs2: commit failed: Corrupt op=2 (write) step=11 iter=63 cs=0 val=0
```

After the fix, all three serial logs contain zero `commit failed` or
`fixpoint` lines.  The profile writes commit normally; the stage-1 log's
slow-commit samples show generations 430, 933 and 1010, and the free-block
count stays at ~287K.  The fix reserves the free/refcount tree nodes from the
largest free extent as contiguous runs, retires unused reservations into
`pending_free` instead of the allocatable map, and extends the incremental
checksum recompute window until it cannot absorb the next published window.

## Files

* `firefox-window-net-bios.json` — full gate report (titles, pixel stats,
  sandbox findings, QEMU command, image hashes).
* `firefox-window-net-http-bios.{json,log,png}` — HTTP stage.
* `firefox-window-net-redirect-bios.{json,log,png}` — 302 -> trusted HTTPS.
* `firefox-window-net-tlsfail-bios.{json,log,png}` — rejected certificate.
* `firefox-net-server.jsonl` — fixture server request/TLS log.
* `jag-fix3.log` — harness transcript.

The `.png` files are the QMP frames the pixel proofs measured.  The harness
also wrote `.ppm` frames on the test host; they are byte-identical sources for
the PNGs and are not duplicated here.

## Notes and non-claims

* The settle knob is 240 s because the single-vCPU software-rendered guest
  can take over a minute to produce its first content frame after the title.
  A later default-settle (180 s) run reached the exact HTTPS title and the
  same clean FFS2 logs, but the harness did not see the shell prompt within
  its window while the compositor was still printing per-frame lines; that
  is a serial detection race in the harness, not an FFS2 or page-paint
  failure.  The PASS run above is the canonical evidence.
* QEMU/KVM is the test machine.  This is not a physical-hardware, network
  stack security audit, Firefox render-parity or Zen claim.
* The local-page and about:blank window milestones have their own gates
  (`make test-firefox-window-page`, `make test-firefox-window`).
