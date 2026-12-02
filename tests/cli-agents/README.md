# Terminal coding agents on the FerrumOS Linux ABI

`make test-cli-agents` boots the shipped FerrumOS kernel on QEMU q35/AHCI and
runs a pinned terminal-agent matrix through the Linux ABI.  It uses:

* a 256 MiB BIOS boot image;
* a 1 GiB FerrumFS2 runtime volume mounted read-only at `/disk`;
* a 1 GiB FerrumFS2 native-agent volume mounted read-only at `/native`;
* a 16 MiB Node builtin volume mounted read-only at `/usr/share/nodejs`.

QEMU opens every image with `snapshot=on`, so a run cannot mutate the cached
images.  The guest is offline apart from QEMU user-net access to the gate's
local HTTP/HTTPS endpoints.  The host builds each image once and keys it by the
pinned artifact hashes and the image size.

## Verified result (2026-12-02, q35/AHCI, QEMU TCG)

`build/cli-agents-result.json` records **PASS-WITH-BLOCKERS, 37 checks,
0 failed, exit 0** (committed copy:
`tests/cli-agents/evidence-2026-12-02-ptyfix/result.json`).  The command was:

```
QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/cli-agents \
CLI_AGENTS_TIMEOUT_SCALE=6 \
CLI_AGENTS_HTTP_PORT=38080 CLI_AGENTS_HTTPS_PORT=38443 \
python3 tests/cli-agents/cli_agents_test.py
```

| Check | Artifact | Result |
|---|---|---|
| Node 22 version and probe | Fedora 41 `nodejs-22.21.1` PIE + `libnode.so.127` | **PASS** |
| Node 18 version | Ubuntu 24.04 `nodejs/libnode109 18.19.1` | **PASS** |
| Synchronous console/script output | `shim.js` synchronous fd streams | **PASS** |
| Async fs + event loop | Node 18 `fs.readFile` + `setTimeout` | **PASS** |
| DNS + local HTTP + local HTTPS | Node 18 `dns.lookup(A)`, test CA, TLS/ALPN | **PASS** |
| git 2.43.0, ripgrep 16.0.0 | init/add/commit/rev-parse plus `rg` | **PASS** |
| Linux `/bin/sh` child_process | Node 18 `execSync`, `execFileSync('/bin/sh', …)` and a `#!/bin/sh` script | **PASS** |
| PTY relay | `forkpty` child, `TIOCSCTTY`, slave output and exit status | **PASS** |
| Claude Code 2.1.112 `--version` | npm package, Node 18 | **PASS** |
| Claude Code 2.1.112 `--help` | npm package, Node 18 | **PASS** |
| Claude local HTTPS API request | test endpoint returns HTTP 400 `CLI-AGENTS-PROBE` (exit 1 expected) | **PASS** |
| Claude Code PTY TUI | `ptycli` sees raw mode and the `Welcome to Claude Code` screen | **PASS** |
| OpenCode 2.4.3 native | `@opencode/cli-linux-x64` | **BLOCKED** by the kernel |
| Claude Code 2.1.332 native | `@anthropic-ai/claude-code-linux-x64` | **BLOCKED** |

The native OpenCode and Claude Code binaries are staged on `/native` and
actually executed.  The kernel prints the exact rejection on the serial
console and the gate passes the rejection check:

```
linux: read_vfs_file /native/opencode: size 275695792 exceeds MAX_EXEC_IMAGE 134217728
```

`--strict` turns the recorded blockers into a non-zero exit; the default gate
exits 0 when every runnable check passes.  `--no-boot` runs the fetch plus host
ELF preflight only.

### Slow hosts

This workspace has no `/dev/kvm`; QEMU runs TCG.  With several other TCG
guests or compilers on the same four-vCPU host, guest time can advance about
15x slower than wall time.  Every guest-side timeout is multiplied by
`CLI_AGENTS_TIMEOUT_SCALE`:

```
QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/cli-agents \
  CLI_AGENTS_TIMEOUT_SCALE=6 make test-cli-agents
```

That is a wait bound, not a pass: a marker that never appears is still a
blocker or a failure.  The gate stops at the first required command that does
not return a shell prompt instead of cascading timeouts.  Parallel lanes can
choose `CLI_AGENTS_HTTP_PORT`/`CLI_AGENTS_HTTPS_PORT` to avoid colliding on
18080/18443; the guest probe receives the chosen ports as arguments.

### Writable FFS2 state

The 1 GiB runtime volume is mounted **read-only**.  A writable mount of a
768 MiB image took 115.5 s in a manual q35 probe on a loaded host, because
`Ffs2Writer::load` materialises the inode/extent/refcount/checksum maps for
the whole volume.  HOME and the git probe therefore live in the kernel's
writable `/tmp` (`/tmp/cli-home`).  This is a real FFS2 mount-performance
finding, not something the gate hides: a desktop login needs a fast writable
`/disk`.

## Pins

`pins.json` is the source of truth and is SHA-256 verified on every fetch.
Artifacts live under `build/cli-agents/cache` and are not committed.

* OpenCode `@opencode/cli-linux-x64@2.4.3`, tarball
  `e1fbde9c…ba7ae0`, binary `a96b460e…4ea184` (MIT).
* Claude Code native `@anthropic-ai/claude-code-linux-x64@2.1.332`, tarball
  `1c89f2f1…84af1`, binary `a2df1f41…d026` (Anthropic license).
* Claude Code JS `@anthropic-ai/claude-code@2.1.112`, tarball
  `84379969…de09`, `cli.js` `bc335828…163f` (Anthropic license).
* Node 22.21.1 Fedora 41 RPMs (`nodejs`, `nodejs-libs`, `libuv` 1.51.0,
  c-ares 1.34.5, sqlite 3.46.1).
* Node 18.19.1 Ubuntu `.deb` set plus the three externalized-builtin `.deb`s.
* git 2.43.0 Ubuntu `.deb` + libpcre2 10.42, ripgrep 16.0.0 musl static-PIE.
* Mozilla CA bundle `cacert-2026-11-05.pem` (`427c0642…7285`).

Host prerequisites: Ubuntu 24.04-era glibc 2.38+ (2.39 tested), `gcc`,
`dpkg-deb`, `rpm2cpio`+`cpio`, `python3-cryptography`.  `rpm2cpio` is in the
host `rpm2cpio` package; `cpio` is required too.

## Usage

```
make test-cli-agents                 # runnable matrix + recorded blockers
python3 tests/cli-agents/cli_agents_test.py --no-boot   # fetch/preflight
python3 tests/cli-agents/cli_agents_test.py --strict    # fail on blockers
python3 tests/cli-agents/cli_agents_test.py --rebuild-image
```

Relevant files: `preflight.py` (host ELF load-policy model), `artifacts.py`
(pinned fetch/stage), `guest/` (wrappers and probes), `ptycli.c` (real PTY +
raw-mode/restore probe), `runlimit2.c` (hard guest-command timeout),
`guest/shim.js` (synchronous stdout/stderr preload).

## Why the native coding agents are blocked

Both upstream native artifacts are Bun single-file executables:

| Binary | Type | Load span | File |
|---|---|---|---|
| OpenCode 2.4.3 | `ET_EXEC` | `0x200000..0x108e9000` (275 MiB) | 275,695,792 B |
| Claude Code 2.1.332 | `ET_EXEC` | `0x200000..0x181a5000` (402 MiB) | 402,325,736 B |

Current FerrumOS has three independent blockers:

1. `kernel/src/linux.rs MAX_EXEC_IMAGE = 128 MiB` rejects the file before ELF
   validation (`ENOEXEC`).  The interactive `linux PATH` shell path applies
   the same bound before its allocation, so the rejection is immediate rather
   than reading the whole image.
2. An `ET_EXEC` main image is loaded with `load_segment_at(..., low=true)`,
   which requires every PT_LOAD in the private 4..16 MiB window.  These images
   start at 2 MiB and extend to 253-402 MiB.
3. The Linux task PML4 identity-maps the kernel at 16 MiB.. (the linked image
   and stack are at 16..36 MiB today).  The agent image at 2 MiB overlaps the
   kernel, so merely widening the low window would overwrite kernel text/data.
   FerrumOS has no KPTI/entry trampoline to switch CR3 on syscall/interrupt.

Smallest honest fixes, in increasing cost:

* Get an upstream **PIE/ET_DYN** build.  Bun emits a non-PIE `ET_EXEC` at
  0x200000; a PIE would use FerrumOS's high arena and avoid the low-window and
  kernel-collision rules (the 128 MiB cap would still need a streamed/mmap ELF
  loader or a larger bound).  This is the smallest path if upstream can ship it.
* Raise `MAX_EXEC_IMAGE` and add a **streaming/mmap main-ELF loader**, then
  implement a **KPTI-style shared entry trampoline** (switch to the kernel PML4
  on syscall/interrupt and back on return) or relocate the kernel above the
  largest user image.  Both are kernel projects, not a test-harness flag.

## Linux ABI fixes this lane needed

Running the npm-distributed Node/Claude matrix exposed six real kernel/ABI
bugs; the gate now covers each one:

* **`MAP_FIXED_NOREPLACE` was treated as a hint.**  Node 22's loader asks for
  an exact address or `EEXIST`; the old dispatcher returned a different
  address, which broke startup.  The fix is the same commit the sibling CLI
  lane produced (`linux: honor MAP_FIXED_NOREPLACE instead of treating it as a
  hint`).
* **Memfs rename refused an existing destination.**  POSIX rename replaces a
  non-directory; git's `config.lock -> config` update failed with `EEXIST`, so
  `git init` could not set `core.filemode`.  `kernel/src/vfs.rs` now detaches
  the replaced destination under the VFS lock.
* **Infinite epoll/ppoll waits expired after ten minutes.**  libuv asserts
  `timeout != -1` if `epoll_wait` returns 0 for an infinite wait.  Claude hit
  this after idling; `epoll_wait` and `ppoll` now use a real infinite deadline.
* **The shell's `linux` path read the whole image before the size bound.**
  A 275 MiB native agent spent minutes in the VFS read and never produced the
  documented `MAX_EXEC_IMAGE` error.  `kernel/src/shell.rs` now checks the
  bound before allocating.
* **A PTY master acquired a controlling terminal.**  `forkpty` opens
  `/dev/ptmx` without `O_NOCTTY`; the session-leader driver then owned the
  slave, so the child's `login_tty` ran `setsid()` + `TIOCSCTTY()` and got
  `EPERM`, exiting 1 before `exec`.  A PTY master is not a terminal: only a
  slave open (or an explicit `TIOCSCTTY` from the session leader) may acquire
  the controlling terminal.  Fixed in `kernel/src/linux.rs` and
  `kernel/src/syscall.rs`.
* **Linux `/bin/sh` resolved to the native initrd shell.**  Native tasks must
  keep the native `/bin/sh`, but Linux `execve` and a `#!` interpreter must
  prefer the staged Linux tree.  The gate stages dash at `/disk/bin/sh`; the
  Linux exec path tries `/disk<absolute>` first and now uses the same rule for
  shebang interpreters.  `execSync`, `execFileSync('/bin/sh', …)` and
  `#!/bin/sh` scripts run as Linux tasks while native tasks keep `/bin/sh`.

## Node and Claude findings

Node 18/22 start, print their versions, run the synchronous-stdout preload,
async fs and timers, resolve `example.com` (A record), and complete local
HTTP/HTTPS requests with the test CA and ALPN `http/1.1`.  The gate still uses
`guest/shim.js` for non-TTY console output; the underlying async-stdout path
was not re-tested after the `MAP_FIXED_NOREPLACE` fix.

Claude Code 2.1.112 is an **ES module**.  The guest must stage the whole npm
package (including `package.json` with `"type": "module"`) next to `cli.js`, or
Node treats it as CommonJS and reports `Cannot use import statement outside a
module`.  With the package staged, `--version`, `--help` and a real HTTPS
`/v1/messages` request to the gate's local 400 endpoint all pass.  The local
server drains each POST body before answering; without that, a slow TCG run
could hit `EPIPE` on a reused keep-alive connection instead of reading the 400
marker.

The PTY path is fixed: `ptycli` observes the slave switch to raw mode and reads
the `Welcome to Claude Code v2.1.112` screen; `ptyrun /disk/bin/dash -c
"echo pty-ok"` relays `pty-ok` and exits 0.  The old zero-output result was the
`TIOCSCTTY` failure above, not a slave line-discipline bug.

Claude's `child_process.exec` calls `/bin/sh`; on a Linux task that resolves to
the staged `/disk/bin/sh` (dash), so `execSync('echo …')`,
`execFileSync('/bin/sh', ['-c', …])` and a `#!/bin/sh` script pass.  Native
tasks still run the initrd's native `/bin/sh`.

No real Anthropic/OpenCode API key is used.  The local HTTPS endpoint returns
HTTP 400 with the marker body `CLI-AGENTS-PROBE`; the gate records only
method/path/status/TLS version, never request bodies or credentials.  No model
response is fabricated, and no OpenCode/Claude native run is claimed.
