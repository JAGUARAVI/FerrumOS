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

## 1. Full SDK, running on the guest — **TODO**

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

## 2. Native Wayland terminal scrolling — **TODO**

`user/desktop/term.rs` keeps a `scroll` buffer but the terminal does not scroll
it. Acceptance: wheel/PageUp-PageDown move the viewport over scrollback, the
prompt returns to the live edge, and a gate proves it with pixel or log
evidence.

## 3. Defect fixes from the review patch — **DONE (committed, one gap found)**

All five applied in `571e977a` and the kernel builds clean. `make test-desktop`
PASSES (27 checks, exit 0). **But a serial `gui` run hangs**, so the command
itself does not yet work end to end; a dedicated agent plus a missing
`make test-gui-shell` acceptance test are in progress.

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

## 4. Filesystem write support — **TODO**

Write paths for **ext2/ext3/ext4** and **FAT12/FAT16/FAT32**. The FAT32 driver
is already read-write; ext4 is read-only and FAT12/16 are read-only. Acceptance:
create/write/truncate/rename/unlink/mkdir on each format, verified with host
`fsck`, `e2fsck`/`debugfs` oracles, and a clean unmount.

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

Leading hypothesis: `nsFileChannel::MakeFileInputStream`'s MIME-service lookup
in the content process returns that bare error. Ten agents are aimed at the
child side. Ten parallel investigations were commissioned. Acceptance:
`make test-firefox-window-page` passes with real page pixels, content sandbox
level 3 still on, e10s on, and no single-process fallback in the passing path.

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

## 7. External websites in the native browser — **TODO**

`/bin/browser` must open real external sites such as `google.com`. Acceptance:
a guest run fetches and renders a live external page over HTTPS with a
screenshot, and DNS + TLS + HTTP are all exercised.

## 8. `ping` must accept domain names — **TODO**

`ping <hostname>` currently refuses and says "no userland resolver". It must
resolve through DNS and then echo. Acceptance: `ping google.com` resolves and
reports replies, or reports a truthful, specific failure.

## 9. Working style — standing instruction

- Delegate aggressively to parallel subagents in isolated worktrees; do not
  hand-wave work that can be delegated.
- No cut corners, no "by design" excuses for missing features the owner asked
  for.
- No unverified claims. A test that was not run is not evidence.
