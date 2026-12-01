# Terminal coding agents on the FerrumOS Linux ABI

`make test-cli-agents` boots the shipped FerrumOS kernel on QEMU q35/AHCI and
runs a pinned terminal-agent matrix through the Linux ABI.  It uses three raw
images:

* a 256 MiB BIOS boot image;
* a 768 MiB FerrumFS2 runtime volume mounted read-only at `/disk`;
* a 1 GiB FerrumFS2 native-agent volume mounted read-only at `/native`;
* a 16 MiB Node builtin volume mounted read-only at `/usr/share/nodejs`.

QEMU opens every image with `snapshot=on`, so a run cannot mutate the cached
images.  The guest is offline apart from QEMU user-net access to the gate's
local HTTP/HTTPS endpoints.  The host builds each image once and keys it by the
pinned artifact hashes.

## What the gate checks

| Check | Artifact | Result |
|---|---|---|
| Node 22 version | Fedora 41 `nodejs-22.21.1` PIE + `libnode.so.127` | gate check |
| Node 18 version | Ubuntu 24.04 `nodejs/libnode109 18.19.1` | gate check |
| Synchronous console/script output | `shim.js` synchronous fd streams | gate check |
| Async fs + event loop | Node 18 `fs.readFile` + `setTimeout` | gate check |
| DNS + local HTTP + local HTTPS | Node 18 `dns.lookup`/`fetch`, test CA | gate check |
| git 2.43.0, ripgrep 16.0.0 | Ubuntu git PIE, static-PIE ripgrep | gate check |
| OpenCode 2.4.3 native | `@opencode/cli-linux-x64` | **BLOCKED** by the kernel |
| Claude Code 2.1.332 native | `@anthropic-ai/claude-code-linux-x64` | **BLOCKED** |
| Claude Code 2.1.112 (`cli.js`) | last upstream Node entry point | attempt/blocker |

The table is the check list, not a claim of a current pass.  The authoritative
result is `build/cli-agents-result.json`: it records every exact guest command,
the parsed exit code, the matched markers and a serial tail.  A blocker is
never printed as a pass.  The native OpenCode and Claude Code binaries are
staged on `/native` and actually executed; the kernel prints the exact
rejection on the serial console:

```
linux: read_vfs_file /native/opencode: size 275695792 exceeds MAX_EXEC_IMAGE 134217728
```

`--strict` turns the recorded agent blockers into a non-zero exit; the default
gate exits 0 only when every runnable check passes.  `--no-boot` runs the
fetch plus host ELF preflight only; on this worktree it records five loadable
runtime artifacts and the two native binaries as BLOCKED.

### Slow hosts

This workspace has no `/dev/kvm`; QEMU runs TCG.  With several other TCG
guests or compilers on the same four-vCPU host, guest time advances roughly
15x slower than wall time (a 1.8 s guest boot measured 28 s wall).  Every
guest-side timeout is multiplied by `CLI_AGENTS_TIMEOUT_SCALE`:

```
QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/cli-agents \
  CLI_AGENTS_TIMEOUT_SCALE=12 make test-cli-agents
```

That is a wait bound, not a pass: a marker that never appears is still a
blocker or a failure.  The gate aborts at the first required command that does
not return a shell prompt instead of cascading timeouts.

### Writable FFS2 state

The 768 MiB runtime volume is mounted **read-only**.  A writable mount of the
same image took 115.5 s in a manual q35 probe on a loaded host, because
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
python3 tests/cli-agents/cli_agents_test.py --no-boot   # fetch/preflight only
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

1. `kernel/src/linux.rs MAX_EXEC_IMAGE = 128 MiB` rejects the file in
   `read_vfs_file` before ELF validation (`ENOEXEC`).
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

## Node and Claude findings

The current kernel's **non-TTY console path hangs Node's async stdout stream**:
`node -e console.log(1)` starts, prints nothing and does not return, while
`node -e process.exit(0)` and `fs.writeSync(1, ...)` work.  A preload
(`guest/shim.js`) that replaces `process.stdout`/`process.stderr` with
`fs.writeSync` streams makes `console.log`, scripts and async fs work; that is
what the runnable checks use.  The root cause is in libuv's console-stream
setup on the serial console, not in the CLI bundle; the smallest kernel next
step is to make the console fd a proper pollable TTY or fix the epoll/stream
path.  This is a workaround, not a claim that the kernel stream path is fixed.

Claude Code **startup** has not been observed to complete on current main.
The gate attempts, in order, the last Node-based release `2.1.112` with the
synchronous-stdout preload, `--version`/`--help`, and the TUI under a real
`forkpty` PTY.  Observed behaviour: Node is exec'd (`build_stack` lines), then
no marker appears before the bound; `--strict` records this as a blocker and
the default run records the serial tail.  Earlier manual probes of 2.0.0 and
1.0.128 showed the same, with `UV_THREADPOOL_SIZE=1`, `--jitless`,
`--v8-pool-size=0`, and under a PTY.  Under the host contention described
above, "no marker before the bound" is not proof of a deadlock: the guest may
simply be much slower.  The smallest next step is a bounded kernel syscall
trace for the `node` task (kernel `linux_syscall_dispatch` entry) together with
a longer `CLI_AGENTS_TIMEOUT_SCALE` run to separate slow startup from a stall.
That trace is debug scaffolding and is not committed.

No real Anthropic/OpenCode API key is used.  The local HTTPS endpoint returns
HTTP 400 with the marker body `CLI-AGENTS-PROBE`; the gate records only
method/path/status/TLS version, never request bodies or credentials.  No model
response is fabricated, and no OpenCode/Claude native run is claimed.
