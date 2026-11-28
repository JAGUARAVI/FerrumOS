# Firefox network window gate: reset root cause and HTTP evidence (2026-11-28)

This directory records the diagnosis that followed
`evidence-2026-11-28-net-harness/`.  The red gate there ended every run at the
content process's `linux: build_stack exit`, with no `[EXC]`, no panic, and no
HTTP or TLS request at the fixture server.

## Root cause

`kernel/src/net.rs` built the 96 KiB socket receive ring as a stack temporary:

```rust
s.rx = Some(Box::new([0u8; SOCK_RX]));
```

`SOCK_RX` is 96 KiB and the kernel stack is 64 KiB (`vmm::KSTACK_SLOT`).  The
first socket operation in the Firefox content process — opening the HTTP
connection immediately after the `argc=20` exec — walked `%rsp` through the
guard page before the syscall could return.  The fault could not be delivered
on the overflowed stack, so the CPU triple-faulted and QEMU reset with no
serial dump.  That is exactly the red-gate signature: the last line is the
child's `build_stack exit`, and the fixture server sees only `ready`.

The fix (commit `bc59bb08`, branch `ffx-net-race`) allocates and zeroes the
ring directly in the heap:

```rust
fn box_zeroed<const N: usize>() -> Box<[u8; N]> {
    let v = alloc::vec![0u8; N];
    v.into_boxed_slice().try_into().ok().expect("box_zeroed length")
}
```

The same commit strips Firefox's `" — Mozilla Firefox"` xdg_toplevel suffix in
the window title proof, so the fixture's `FERRUM-NET <url>` title can be
compared.  The serial tee, `FERRUM_FIREFOX_QEMU_REBOOT` and `shell_returned`
harness diagnostics are opt-in.

## HTTP evidence

The first local 2 GiB TCG rerun after the net fix, using the fix image
`build/firefox-window-net-fix.img` (kernel
`15f5938a0888eeeda163af4ab9b22b595a0f5f9cc8070a0c6f37142e4bb83e5b`,
image `9592100819e1bff61fd716b4d25b9d46ff58d2842b5fcad02540547a9485b5f6`),
reached the fixture server.  `server-http.jsonl` contains:

```json
{"bytes": 1442, "event": "request", "path": "/window-net.html", "scheme": "http", "status": 200}
```

`http.json` records the toplevel and the page-controlled title:

```
title_proof: FERRUM-NET http://10.0.2.2:37137/window-net.html — Mozilla Firefox
toplevel:    {"app_id": "firefox", "client": 0, "x": 16, "y": 48, ...}
```

The title proves the content process loaded the exact HTTP URL and executed
the fixture script.  This run used the diagnostic kernel with the exec step
prints; the committed clean kernel has the same `net.rs` fix without the
prints.  The suffix in the recorded title is what the title normalization now
strips.

## Remaining gate blockers

The full three-stage gate is **not green**:

* `/disk` profile writes hit `ffs2: commit failed: Corrupt` (present even in
  the successful HTTP run).  In the clean-kernel rerun the profile storage
  then reports `PlacesUtils`, IndexedDB and RemoteSettings failures and the
  page never requests.  `http-ffs2-storage-fail.json`/`.log` records the
  clean-kernel HTTP stage: the toplevel maps, but the title is only
  `Mozilla Firefox` and the server has no guest request.
* A diagnostic `/tmp` profile copy exposed a second POSIX bug: the memfs
  `rename(2)` returns `EEXIST` instead of replacing a non-directory
  destination, so Firefox's atomic profile writes fail with
  `NS_ERROR_FILE_ALREADY_EXISTS`.  The mounted FFS2 path already replaces;
  `pending-vfs-rename-and-tmpfs-profile.patch` contains the unvalidated memfs
  replace and the opt-in `FERRUM_FIREFOX_TMPFS_PROFILE` harness path.  It is
  kept as a patch, not committed, until it is tested end to end.

## Jaguar status

The jaguar KVM host could not be used for this run.  Tailscale SSH now requires
an interactive re-authentication:

```
# Tailscale SSH requires an additional check.
# To authenticate, visit: https://login.tailscale.com/a/l3532b452a525c
```

The jaguar image `1e02d821901a0b9d93b5087e386220881f81918af3e3300d4bb662e5558e34a6`
predates the `net.rs` fix.  There are therefore **no jaguar
`firefox-net-server.jsonl` request lines and no jaguar QMP pixel/shell
evidence** for this change.  Rebuild the jaguar image from `bc59bb08` after
re-authenticating, then rerun the three stages.

## What is not claimed

* No three-stage pass: the HTTP request exists, but redirect/trusted-HTTPS/
  untrusted-TLS requests and the QMP pixel/shell proof were not completed
  with a passing title.
* No jaguar pass and no physical-hardware claim.
* The FFS2 commit corruption and memfs rename replacement are open.
