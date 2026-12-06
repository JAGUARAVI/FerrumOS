# Terminal coding agents on the FerrumOS Linux ABI

`make test-cli-agents` boots the shipped FerrumOS kernel under QEMU
q35/AHCI on **BIOS and UEFI**, mounts three disposable FerrumFS2 volumes and
drives a pinned terminal-agent matrix through the Linux ABI.  The host builds
the images; the guest is offline apart from QEMU user-net access to the gate's
local HTTP/HTTPS endpoints.  `build/cli-agents-result.json` is the
authoritative record: every command, exit code, marker, blocker and
screenshot path is written there.  A blocker is never reported as a pass.

## Latest measured run

Both firmware lanes were run on 2026-12-02 against the same 256 MiB boot
image, 768 MiB runtime FFS2, 1024 MiB native FFS2 and 64 MiB writable FFS2:

| Lane | Result | Checks | Wall time |
|---|---|---|---|
| `make test-cli-agents` (both) | PASS-WITH-KNOWN-BLOCKERS | 75/75 | 1067.3 s |
| BIOS lane | PASS-WITH-KNOWN-BLOCKERS | 36 guest + 3 preflight | 498.8 s |
| UEFI lane | PASS-WITH-KNOWN-BLOCKERS | 36 guest + 3 preflight | 558.6 s |

The UEFI QMP screendump painted 1280x800 with 5 colours and 2.53% non-background
pixels; the BIOS lane painted 1024x768 with 5 colours and 3.31%.  The four
unique recorded blockers are the two native Bun binaries (host preflight and
guest `MAX_EXEC_IMAGE`), not failed gate checks.  `cli-agents-result-both.json`
(integrated run), `cli-agents-result-{bios,uefi}.json` (separate lane runs) and
`cli-agents-result.json` (live result) are saved evidence.

## What the gate proves

| Check | Artifact | Status |
|---|---|---|
| Node 22 runtime | Fedora 41 `nodejs-22.21.1` PIE + `libnode.so.127` | gate check |
| Async fs / event loop / DNS+HTTP+HTTPS | `async_probe.js`, `node_probe.mjs` | gate check |
| git 2.43.0 + ripgrep 16.0.0 | Ubuntu git PIE, static-PIE ripgrep | gate check |
| Claude Code `--version` / `--help` | `@anthropic-ai/claude-code@2.1.112` `cli.js` under Node 22 | gate check |
| Claude Code local auth status | `claude auth status` (`loggedIn:false`, no network) | gate check |
| Claude Code config discovery | seeded `~/.claude/agents/ferrum-probe.md` via `claude agents` | gate check |
| Claude Code local HTTPS request | `POST /v1/messages?beta=true`, TLS 1.3/ALPN, endpoint returns HTTP 400 marker | gate check |
| Claude Code PTY TUI | unauthenticated first-run welcome/login under real `forkpty`, raw mode, painted screen, QMP screendump | gate check |
| OpenCode 2.4.3 native | `@opencode/cli-linux-x64`, 275,695,792 B Bun ET_EXEC | **BLOCKED** by kernel loader |
| Claude Code 2.1.332 native | `@anthropic-ai/claude-code-linux-x64`, 402,325,736 B Bun ET_EXEC | **BLOCKED** by kernel loader |

The native OpenCode and Claude Code binaries are staged on a read-only FFS2
volume and actually executed.  The kernel prints the exact rejection on the
serial console:

```
linux: read_vfs_file /native/opencode: size 275695792 exceeds MAX_EXEC_IMAGE 134217728
```

The same happens for Claude Code native (402 MiB).  Both are Bun single-file
`ET_EXEC` images based at `0x200000`; the first PT_LOAD already lives outside
FerrumOS's private 4..16 MiB user window, the image span overlaps the kernel
identity map, and the kernel deliberately has no KPTI entry trampoline.  That
is a kernel architecture limit, not a test-harness flag.  OpenCode is therefore
**not claimed** as a running agent; the gate records the blocker.

## Runtime layout and pins

`pins.json` is the source of truth and is SHA-256 verified on every fetch.
Artifacts are cached under `build/cli-agents/cache` and never committed.

* **Runtime FFS2 (768 MiB, read-only at `/disk`)**: Node 22.21.1 Fedora RPMs
  (`nodejs`, `nodejs-libs`, `nodejs-full-i18n`, `libuv` 1.51.0, c-ares 1.34.5,
  sqlite 3.46.1), the complete Claude Code 2.1.112 npm package (`cli.js`,
  `package.json` and `vendor/`), git 2.43.0 + libpcre2 10.42, ripgrep 16.0.0
  musl static-PIE, glibc 2.39/OpenSSL 3 userland and the Mozilla CA bundle.
* **Native FFS2 (1 GiB, read-only at `/native`)**: the upstream standalone
  OpenCode 2.4.3 and Claude Code 2.1.332 Bun binaries.
* **Scratch FFS2 (64 MiB, writable at `/work`)**: HOME, Claude config, git
  repositories and editor output.  This proves a real writable FFS2 workspace;
  it is not `/tmp`.
* **Boot image (256 MiB)**: the same kernel/MBR/ESP image boots under SeaBIOS
  and OVMF.

Pinned hashes (short form; full values in `pins.json`):

* OpenCode `@opencode/cli-linux-x64@2.4.3` tarball `e1fbde9c…ba7ae0`,
  binary `a96b460e…4ea184` (MIT).
* Claude Code native `@anthropic-ai/claude-code-linux-x64@2.1.332` tarball
  `1c89f2f1…84af1`, binary `a2df1f41…d026` (Anthropic license).
* Claude Code JS `@anthropic-ai/claude-code@2.1.112` tarball
  `84379969…de09`, `cli.js` `bc335828…163f`; this is the last npm release whose
  `bin` entry is `cli.js`.  Later 2.1.x releases install the native package.
* Node 22.21.1 Fedora 41 RPMs, `libnode.so.127` `ae4e24e8…4e53`; the
  `nodejs-full-i18n` RPM provides `icudt77l.dat` (31,895,376 B,
  `310d9b2c…2d7b`).  Without that data file V8's `Intl.Segmenter` path
  dereferences a null ICU object; Claude Code then dies with `SIGSEGV` at
  `libnode.so.127` file offset `0x26da840` (`JSSegments::Create`).  The gate
  stages the data file and exports `NODE_ICU_DATA`, so `auth status`,
  `agents` and the TUI exercise the real internationalized runtime.
* git 2.43.0 Ubuntu `.deb` + libpcre2 10.42; ripgrep 16.0.0
  `a60f4ad2…2613`; Mozilla CA bundle `427c0642…7285`.

Host prerequisites: Ubuntu 24.04-era glibc 2.38+ (2.39 tested), `gcc`,
`dpkg-deb`, `rpm2cpio`+`cpio`, `python3-cryptography`, `qemu-system-x86_64`,
OVMF at `/usr/share/edk2/x64/OVMF_{CODE,VARS}.4m.fd`, and Pillow optional for
PNG copies of the screendumps.

## Usage

```
make test-cli-agents           # BIOS + UEFI, full matrix
make test-cli-agents-bios      # BIOS only
make test-cli-agents-uefi      # UEFI only
python3 tests/cli-agents/cli_agents_test.py --no-boot        # fetch + host ELF preflight
python3 tests/cli-agents/cli_agents_test.py --firmware bios  # focused run
```

The Make targets depend on `$(ESP_IMG)`.  Running the Python file directly
after a kernel change can boot a stale `build/efi-fat.img` (the UEFI loader's
kernel), which is how a pre-fix UEFI run panicked in the unbounded shell
allocation.  Rebuild with `make kernel` and `make esp` (or use the Make
target) before a UEFI lane.

`--no-boot` runs the host ELF preflight only and records the two native ELF
blockers.  `--strict` fails on any blocker that is not the documented native
Bun limit.

## Claude Code: what runs, what needs a key

Claude Code is run through its **real npm entry point** (the complete
`@anthropic-ai/claude-code@2.1.112` package, including `package.json` and
`vendor/`) under the staged Node 22 runtime.  `--version`, `--help`,
`auth status`, and `agents` (seeded user config on a PTY) are local and need no
credentials.

The PTY proof uses a fresh HOME with no credentials.  It paints the genuine
`Welcome to Claude Code v2.1.112` first-run screen, which is the UI an
unauthenticated user actually sees.  Without a real credential the CLI does
not open an authenticated chat session, so this gate makes **no claim** about
the main conversation screen; the screenshot is the welcome/login TUI.  The
seeded `claude-tui` config is used for `agents` discovery, not to fake login.

The gate also builds a real HTTPS request to its own endpoint at
`https://10.0.2.2:18443` with a test CA.  The endpoint answers HTTP 400 with
the marker body `CLI-AGENTS-PROBE`; the gate records only method, path, status,
TLS version and ALPN.  This proves DNS/TLS/HTTP request construction by the
real CLI.  It does **not** fabricate an authenticated model response.

To make an authenticated model call the user must supply their own credentials
on a host/guest with real network access, for example:

```
export ANTHROPIC_API_KEY=sk-ant-...        # Anthropic API key
# or: claude auth login
linux /disk/bin/dash /disk/cli/bin/claude -p "hello"
```

No key is used, stored or fabricated by this gate.

## OpenCode

The standalone Linux x86_64 OpenCode binary is staged and executed, but it is
a 275,695,792-byte Bun `ET_EXEC` at `0x200000` (253 MiB span).  FerrumOS
rejects it before ELF validation:

1. `MAX_EXEC_IMAGE = 128 MiB` in `linux::read_vfs_file`;
2. `ET_EXEC` main images must fit the private 4..16 MiB user window;
3. the image span overlaps the kernel identity map at 16 MiB, and FerrumOS has
   no KPTI shared-entry trampoline to switch address spaces on syscall/IRQ.

Running it needs a KPTI-style entry trampoline (and GDT/TSS/IDT aliases), or an
upstream PIE build that fits the high arena.  Neither is a test-harness flag.
The gate records the exact rejection and does not claim OpenCode as a running
agent.  A user API key alone cannot change that.

## Kernel/ABI work driven by this gate

* `MAP_FIXED_NOREPLACE` is honoured (`EEXIST` on a live VMA, `EINVAL` when
  combined with `MAP_FIXED`) instead of being treated as an address hint.
* AHCI's DMA bounce window is a static, identity-mapped, physically contiguous
  256 KiB buffer; the old `alloc_contig(16)` fallback silently dropped to one
  4 KiB page, turning every 64 KiB FFS2 read into sixteen polled commands
  (about 0.5 MiB/s under TCG).
* FFS2 readahead coalesces up to 64 blocks (256 KiB) per transfer.
* Private executable file mappings keep their private-copy shape but fill the
  copy from the page cache after a bounded 64-page readahead; fault-around is
  64 pages.
* `runlimit2` kills its child process group, so a bounded agent timeout cannot
  leave an orphan holding the console.
* `ptycli` relays the PTY to the console and holds the painted screen for the
  QMP screendump.

Measured on the gate host with `tests/cli-agents/readbench.c` (guest Linux
ABI), reading the 80,593,400-byte `libnode.so.127` from the 1.5 GiB FFS2 image:
the first sequential read was 166.7 s / 0.46 MiB/s before the AHCI/FFS2 work
and 132.9 s / 0.58 MiB/s after it; the mmap/fault pass was 67.6 s / 1.14 MiB/s
and 60.6 s / 1.27 MiB/s.  The remaining cost is guest CPU/page-fault work under
TCG, not device throughput.  The gate's per-command timeouts are sized for
this; the numbers are recorded so a real-hardware claim can be measured
separately.

The read-only runtime/native volumes and the writable 64 MiB scratch mount
quickly.  A writable mount of the 1.5 GiB image used for the probe did not
return within 120 s under TCG (read-only mounts return immediately); the gate
uses `/work` for writes and records this as an FFS2 mount-time finding rather
than hiding it.

### Slow / contended hosts

Every guest-side timeout is multiplied by `CLI_AGENTS_TIMEOUT_SCALE` (default
`1`).  Each Node 22 process exec re-reads the 80.6 MiB `libnode.so.127` through
the polled ATA path, so its cost tracks host contention rather than the probe.

Measured on this 4-vCPU host at load average 32 (other TCG lanes booting
concurrently), BIOS/q35 with the same cache images:

| command | wall time |
|---|---|
| `node --version` | 144.3 s |
| `node guest/version_probe.js` (cold) | 227.9 s |
| `node guest/version_probe.js` (warm) | 227.0 s |
| `node guest/async_probe.js` | 135.2 s |

All four printed their markers and exited 0.  The Node/Claude probes get 900 s
and the PTY stages 900 s, which covers that load; on an idle host the whole
lane took 498.8 s (BIOS) and 558.6 s (UEFI).  Set
`CLI_AGENTS_TIMEOUT_SCALE=2` or `3` when several gates share the host.  A
timeout is still a recorded blocker or failure, never a pass.

The gate binds host-side probe servers on `CLI_AGENTS_HTTP_PORT` (default
`18080`) and `CLI_AGENTS_HTTPS_PORT` (default `18443`) so lanes can share a
host.  It writes both ports to `/disk/cli/test/http_port` and
`/disk/cli/test/https_port` on the runtime volume, and the `node`/`claude-local`
wrappers plus `guest/node_probe.mjs` read them instead of assuming the
defaults.

Diagnostics committed with the gate: `systrace.c` (a minimal `PTRACE_SYSCALL`
tracer that works with the current ptrace subset; strace 6.8 requests
unsupported `PTRACE_O_TRACEFORK`), `ptyrun.c`, `ptycli.c`, `runlimit2.c`,
`readbench.c`, and `guest/` wrappers/probes.  The kernel's `ahci`/`blk` shell
commands report command/readahead counters for the same measurements.

## Evidence files

* `build/cli-agents-result.json` — commands, exits, markers, blockers, timings,
  screenshots, server records.
* `build/cli-agents-bios-tui.png` / `build/cli-agents-uefi-tui.png` — QMP
  framebuffer captures of the painted Claude Code TUI when the gate passes.
* `/tmp/ptycli.out` inside the guest (read back via the transcript check) —
  raw-mode/restore, screen text and result markers.
* `build/cli-agents/cache/` — verified downloaded artifacts and disposable
  images; never committed.

## Non-claims

* No authenticated OpenCode or Claude model call is made or claimed.
* OpenCode's standalone Bun binary does not run on this kernel (exact blocker
  above).
* Claude Code's native 2.1.332 Bun binary does not run; the npm `cli.js`
  entry point runs under Node 22.
* The local HTTPS 400 is request-construction evidence, not a model response.
* The TUI screenshot is the kernel framebuffer rendering the PTY relay and
  shows the unauthenticated welcome/login screen; QMP pixel checks prove it
  painted, not that every truecolour escape maps exactly.  No authenticated
  chat session is claimed.
* `claude agents` scans the user directory with the packaged ripgrep inside
  `AbortSignal.timeout(3000)`.  Under TCG the first cold exec + FFS2 walk can
  miss that 3 s window, so the gate runs the exact `rg --files` scan once as a
  warm-up and records a retry if the CLI still misses.  This is a test-harness
  accommodation for emulation latency, not a model/agent behavior change.
* QEMU TCG timings are not a performance claim for real hardware.
