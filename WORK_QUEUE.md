# FerrumOS — Open Work Queue (must-do)

This is the authoritative list of work the repository owner has asked for and
has **not** yet been completed. Every row is a commitment. Do not delete a row
until its acceptance evidence exists; mark it done with the commit and the gate
output instead. Prose claims are not evidence.

Status legend: **TODO** / **WIP** / **DONE (evidence)**.

**Active delegation (17 agents):** Firefox rendering streams A–J (parent nav
trace, profile/startup, pref matrix, kernel syscall surface, Gecko source
analysis, minimal repro, IPC channel audit, compositor toplevel, crash/hang,
filesystem/fonts); plus terminal scrollback + keyboard, ext4 write, FAT write,
ping DNS, full on-guest SDK, external websites in the browser, console→DRM
handoff, and a dedicated `gui` end-to-end fixer.

Standing policy: **subagents have no file-scope restrictions** — any file, any
new file, any refactor, for the best outcome.

---

## 1. Full SDK, running on the guest — **MOSTLY DONE (`fff8c49e`, `ce13cc7d`)**

**Landed:** musl (full ISO C11/POSIX) and libc++/libc++abi/libunwind build
against the native ABI, so C++17 with `std::vector/string/map/function`,
exceptions and RTTI compiles and runs. pthreads and C++ `std::thread`,
`std::mutex`, `std::condition_variable` and `std::atomic` run on top of the
translated futex. **TinyCC runs inside FerrumOS**: `/disk/bin/tcc` is a
523,032-byte native ET_EXEC at `0x10000400000` with a guest sysroot at
`/disk/sdkcc`, and `make test-sdk-cc` compiles and runs C programs from the
guest shell. `make sdk-musl`, `make sdk-tcc`, `make test-sdk-cc` and
`make test-sdk-full` are the new opt-in targets.

**Still open:** Rust `std` (the target has no `std` platform layer), an
in-guest **C++/Rust** compiler (TinyCC is C-only), and DSO/`dlopen`.

The owner's instruction, verbatim in substance: *"MAKE THE SDK FULL. FULL MEANS
FULL. IT SHOULD COVER EVERYTHING SO ANY PROGRAM CAN BE COMPILED … ALSO I WANT
THE SDK AND COMPILER TO RUN ON THE GUEST NOT MY HOST PC."*

Today the SDK says these are "not available, by design":

- full ISO C / C++
- libc++ / libstdc++
- Rust `std`
- exceptions
- RTTI
- threads
- dynamic linking
- in-guest compiler

**All of that is now in scope and must be delivered.** Acceptance:

- A C program using a broad ISO C11 surface compiles and runs.
- A C++17 program using `std::vector`, `std::string`, `std::map`, exceptions
  and RTTI compiles and runs.
- A Rust `std` program compiles and runs.
- Threaded programs (pthreads) compile and run.
- A dynamically linked program (DSO + `dlopen`) compiles and runs.
- **The compiler runs inside FerrumOS.** A user can boot the image and compile
  a program from the guest shell with no host toolchain involved.
- The evidence is gate output from a guest boot, not a host-side build.

## 2. Native Wayland terminal scrolling — **DONE (`33c6a14a`)**

Two real defects, both fixed. `scroll_view` computed `view - delta` while every
caller meant "positive = older", so each request clamped to 0; and
`user/desktop/toolkit.rs` parsed `wl_pointer.axis` then discarded it, so the
wheel never reached the shell. Wheel (3 rows/notch), PageUp/PageDown
(`rows - 1`), Shift+PageUp/Down scroll; plain PageUp/PageDown is forwarded
when an app holds the alternate screen; any other key snaps to the live edge
before bytes reach the PTY; new output grows the offset. Status bar paints
`SCROLL n/m`.

Evidence (`make test-desktop`, 5 new assertions): `PASS wheel-up scrollback:
view=3/46 indicator=SCROLL 3/46 top='SCROLL-LINE-040'`, `PASS SCROLL indicator
painted in the status bar (249 samples)`, `PASS PageUp scrolls back: view=20`,
`PASS PageDown returns to the live edge`, `PASS typing while scrolled back
snaps to the live edge and runs`. Reproduced twice, including after the
commit.

The accompanying keyboard report **refuted** its own hypothesis: `wl_keyboard.key`
is raw evdev on both sides (`a=30 q=16 z=44`). The mistyping was
`translate_key` assuming a contiguous z row; evdev is z=44 x=45 c=46 v=47 b=48
n=49 m=50. Fixed with an explicit table; `make test-browser-desktop` PASS with
all 26 letters decoding to themselves.

Not covered: scrollback search, copy mode, history beyond 200 rows.

## 3. Defect fixes from the review patch — **DONE (`794e15a0`)**

All five applied in `571e977a`. The follow-up gap is closed: `gui` now works
from a **CLI-only boot on the shipped image with the default machine (no
virtio-gpu)**. The real defect was that the shipped boot has no
`/dev/dri/card0`, so the compositor took its headless path and never touched
the firmware framebuffer the text console was using. A `Scanout` enum now
prefers KMS and falls back to the boot framebuffer (`SYS_FB_INFO`/`SYS_FB_MAP`,
`WAYLAND-FBSCANOUT`, `scanout=fb`), console framebuffer painting stops while a
GUI process owns the pixels (reference-counted, reset after a SIGKILLed
compositor), and `gui` clears the console before the first frame and tears the
compositor down before returning the scanout.

New gate `make test-gui-shell` boots the unmodified image with no virtio-gpu,
types `gui`, and requires `WAYLAND-READY scanout=fb`, `DESKTOP-READY`, a mapped
Clock toplevel and QMP pixels for bar/pills/dock; a second boot proves
`gui --tiling`. Evidence: `GUI-SHELL: PASS` (14 PASS lines, four consecutive
runs), `DESKTOP: PASS`, plus `test-wayland*`, `test-launcher-cycles`,
`test-settings-gui` and `make test` 36/36 BIOS+UEFI.

Applied by hand (patch file was not on disk):

1. **DONE** `gui` passed `--socket` as `argv[0]`; array now starts with the
   program path and `argc` counts the entries actually passed.
2. **DONE** `gui` waited for a VFS path that can never exist; added
   `unix_socket::name_bound()` and `shell::wait_for_socket()`.
3. **DONE** `ferrum-desktop` spawned with an empty argv; now `["ferrum-desktop"]`.
4. **DONE** `third_party/tls/build.sh` and `boa/build.sh` use `find -L` so a
   symlinked `target/` is descended.
5. **DONE** `ferrum-rustc.py` no longer passes `-Zjson-target-spec`.

Still required for this row: rebuild, `make verify`, `make test`, and a GUI
proof showing the desktop actually comes up.

## 4. Filesystem write support — **ext4 PASS; FAT12/16 gate pending; exFAT/NTFS started**

**ext2/ext3/ext4 write support is merged and gated** (`7ce362d3`, T117):
`make test-ext4` passes both the read-only and the read-write matrix, with
`e2fsck -fn` clean on all five fixtures and `debugfs`/`dumpe2fs` oracles.
Three real bugs were found and fixed by the gate (indirect directory append
lost `i_size`; depth-0 extent rewrite wrote `eh_entries=0`; ext2 group
descriptor wrote a nonzero `bg_itable_unused`).

**FAT12/FAT16 write support is merged; its gate is running** (`make
test-fat12-16`). The shared FAT mutators, width-aware FAT writer, fixed-root
slot writer, partial writes, FSInfo and clean-shutdown bit are in.

**Priority correction (owner's question):** FAT12/16 was incremental
completion of the existing FAT family, but it is not what people plug in
today. **exFAT** (SDXC cards, most USB drives) and **NTFS** (Windows-formatted
disks) had zero support and are now the active filesystem workstreams, each in
an isolated worktree with a real driver and a guest gate:
- exFAT M1: read-only first, then create/write/unlink/mkdir/rename; fixtures
  from `mkfs.exfat` (1.2.2 installed) with `fsck.exfat -n` as the oracle.
- NTFS M1: read-only ($MFT, attributes, runlists, `$INDEX_ROOT`/
  `$INDEX_ALLOCATION`); fixtures from `mkfs.ntfs` with `ntfscat`/`ntfsls`/
  `ntfsinfo` as oracles; dirty volumes refused or read-only with a diagnostic.
Acceptance for each: exact contents/sizes/modes from a guest serial
transcript, a host oracle, and the boot image sha256 unchanged. Write support
is exFAT's stretch goal and explicitly out of scope for NTFS M1.

## 5. Firefox local-page rendering — **TODO, highest priority**

**Premise corrected (T98).** The parent *does* hand the document to a real
`file:// Content` child, and the child *accepts* the redirect
(`OnRedirectVerifyCallback aRv=0`), then its own replacement channel fails with
bare `NS_ERROR_FAILURE` and no stream pump ever starts:

```
[Parent] OpenDocument uri=file:///disk/window-page.html
[Parent] TriggerRedirectToRealChannel -> aRv=80004005
[Child ] RecvRedirectToRealChannel; OnRedirectVerifyCallback aRv=0
[Child ] ShutdownListeners 80004005; OnStopRequest NS_ERROR_FAILURE
nsStreamPump/nsPipe: 11,194 in parent, 0 in the child
```

The earlier "the parent never mentions the URL" finding was **a bug in our own
log clipping** (400 KB head + 40 KB tail over a 2.7 MB log), now fixed and
pinned by `make test-firefox-log-evidence` (21/21).

**Since then, four measured steps narrow it to a synchronous in-child channel
setup failure** (`docs/COMPAT.md` carries the transcripts):

1. **T101 (kernel IPC trace).** In the abort window — between
   `OnRedirectVerifyCallback aRv=0` and `ShutdownListeners 80004005` — the child
   sends **zero** messages and receives **zero** beyond the redirect. Its whole
   run has two synchronous sends, both compositor ones, both answered. It never
   opens `/disk/window-page.html` and no document-related syscall fails. So the
   child is not waiting for the parent, and the parent withholds nothing.
2. **T103 (kernel lifecycle trace).** One content leader pid for the whole run,
   zero content exit/kill/reap/signal/fault records, no hang-monitor kill. The
   only SIGSEGV is the known WebExtensions font MOZ_CRASH that also occurs in
   PASS runs. There was never a dead content child to notice.
3. **T100 (`SECCOMP_RET_TRAP` ABI).** Fixed on its own merit: the kernel raised
   a bare SIGSYS with no filter payload and passed a private register frame
   instead of a `ucontext_t`, which makes Chromium's `Trap::SigSys` drop a
   brokered syscall and surfaces as bare `NS_ERROR_FAILURE`. Merged with a host
   Linux oracle and a 1-minute guest probe; the Firefox gate is being re-run
   under it.
4. **Compositor/protocol.** `xdg_wm_base` v5, `configure_bounds`,
   `wm_capabilities` and `wl_surface.enter/leave` are implemented and gated;
   recorded as protocol progress, not as a Firefox fix.

**Current state (T104/T105 merged).** The named root cause is fixed: the
`SECCOMP_RET_TRAP` frame is now a real Linux `rt_sigframe` with a
`ucontext_t`, `encode_siginfo` writes the `_sigsys` union selected by signal
(not `si_code`, where `SYS_SECCOMP == CLD_EXITED == 1` collided), and a trap
is delivered to the trapping thread with a per-thread SIGSYS intent. The host
oracle and the guest `make test-seccomp-thread` gate pass. The pixel gate has
**not yet produced a verdict on the merged tree**: one run was killed by host
memory pressure during the image build, and the independent Firefox lane is
running its own gate. The decisive command remains
`make test-firefox-window-page` with real page pixels, content sandbox level 3
still on, e10s on, and no single-process fallback in the passing path.

## 6. Known problems the reviewer did not fix — **TODO**

1. **Keyboard mistypes in `/bin/browser`.** Hypothesis: the compositor sends
   `wl_keyboard.key` as evdev+8 while `user/browser/wayland.rs:translate_key`
   matches raw evdev. Decide which side owns translation and fix one.
2. **Settings uptime shows hours instead of seconds/minutes.** Needs a fresh
   reproduction before changing anything.
3. **Console and desktop are separate surfaces.** With `-vga none -device
   virtio-gpu-pci` boot text has nowhere to go; with `-vga std` the window
   shows the console, not the desktop. Needs a console→DRM handoff or a stated
   default with an explicit note of which surface the user sees.
4. **No Firefox image on a plain `make` tree.** Document or automate building
   it; the base image browser is `/bin/browser`, never Firefox.

## 7. External websites in the native browser — **DONE (`c0e69b7e`)**

`https://example.com/` loads and paints in `/bin/browser` (TLS 1.3, h2, 200,
title `Example Domain`, non-blank pixels), and by hand `https://www.google.com/`
(92 colours, 145k bright px) and `https://en.wikipedia.org/wiki/Ferrum` (47
colours). The missing pieces were HTTPS subresource resolution, a gzip/deflate
decoder, and a console-write frame restore. `make test-browser-external` PASS
15/15, re-confirmed on the merged tree. Limits: synchronous loads (a
subresource-heavy page can miss its first paint under TCG), no layout parity,
no non-Latin fallback, no SVG/JPEG/GIF/WebP, no `br`, no async subresources.

`/bin/browser` must open real external sites such as `google.com`. Acceptance:
a guest run fetches and renders a live external page over HTTPS with a
screenshot, and DNS + TLS + HTTP are all exercised.

## 8. `ping` must accept domain names — **DONE (`c73ba99c`)**

`ping google.com` now resolves in userland on the existing socket ABI (no
syscall added or changed): numeric literal -> `/etc/hosts` -> one A/AAAA query
to the DNS server from `SYS_NETINFO` over connected UDP with a bounded
2 x 1200 ms poll. NXDOMAIN, "no IPv4 record (AAAA-only ...)" and "link down"
are now three distinct messages instead of one "no reply".

Gate: `make test-ping` PASS, exit 0, BIOS/e1000. The same branch found that
**`make test-ping` had never passed on main** — it died on a missing
`args.nic_device` before QEMU started, invoked `/bin/ping` instead of `run
/bin/ping`, and its regexes lacked `re.MULTILINE`. All three fixed; 12 cases.

`ping <hostname>` currently refuses and says "no userland resolver". It must
resolve through DNS and then echo. Acceptance: `ping google.com` resolves and
reports replies, or reports a truthful, specific failure.

## 9. Working style — standing instruction

- Delegate aggressively to parallel subagents in isolated worktrees; do not
  hand-wave work that can be delegated.
- No cut corners, no "by design" excuses for missing features the owner asked
  for.
- No unverified claims. A test that was not run is not evidence.
