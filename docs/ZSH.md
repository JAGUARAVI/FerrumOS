# zsh 5.9 and zsh modules on FerrumOS

Status: **the real Ubuntu zsh 5.9 dynamically linked PIE runs under the
FerrumOS Linux ABI on BIOS and UEFI, and `zmodload` loads a real gcc-built zsh
module that registers and runs a builtin.**  The executable evidence is
`tests/zsh/` and `make test-zsh-module`; this is not a native FerrumOS shell
plugin ABI and not general zsh parity.

The guest runs FerrumOS.  There is no Linux kernel in the guest and no Linux
VM underneath it; the Linux x86_64 system-call ABI is implemented by the
FerrumOS kernel (`kernel/src/linux.rs`).  The zsh binary, glibc `ld.so`,
libc and the module are copied into a disposable FerrumFS image exactly like
the bash loadable-builtin test (`tests/plugins/plugin_test.py`).

## Capability matrix

| Capability | Status | Evidence |
| --- | --- | --- |
| Real dynamic host zsh 5.9 PIE | **Tested PASS** (BIOS + UEFI) | `/tmp/zshdev/root/bin/zsh` (Ubuntu 5.9, PIE, glibc ld.so) copied to `/disk/bin/zsh`; `zsh --version` prints `zsh 5.9 (x86_64-ubuntu-linux-gnu)` and exits 0. |
| `$ZSH_VERSION` in a real shell | **Tested PASS** | `zsh -f -c 'print -r -- ZSH-VERSION=$ZSH_VERSION'` prints `ZSH-VERSION=5.9` and exits 0. |
| Dynamic dependencies through glibc `ld.so` | **Tested PASS** | `libcap.so.2`, `libtinfo.so.6`, `libm.so.6`, `libc.so.6` and `ld-linux-x86-64.so.2` are injected; the kernel resolves the interpreter at `/disk/lib64/ld-linux-x86-64.so.2` and the libraries through `LD_LIBRARY_PATH=/disk/lib:/disk/lib64:...`. |
| Real ELF zsh module built with host gcc | **Tested PASS** | `tests/zsh/zsh_hello.c` compiled with `gcc -fPIC -shared -DMODULE` against the real zsh 5.9 headers; the result has `DT_NEEDED libc.so.6` and exports `setup_`, `features_`, `enables_`, `boot_`, `cleanup_`, `finish_`. |
| `zmodload` loads it by absolute path | **Tested PASS** | `module_path=(/); zmodload /disk/modules/zsh_hello` loads `///disk/modules/zsh_hello.so`, prints `zsh_hello: setup_ OK` / `boot_ OK`, and `$?` is 0.  See the path-syntax note below. |
| Module-provided builtin executes | **Tested PASS** | `zsh_hello alpha beta` prints `real zsh module builtin OK ... argc=2 argv[0]=alpha argv[1]=beta` and returns 0. |
| Module teardown | **Tested PASS** | `zmodload -u /disk/modules/zsh_hello` prints `cleanup_ OK` and `finish_ OK` and returns 0; the builtin is gone from the builtin table. |
| Unload then reload in one process | **Tested PASS** | A second `zmodload` prints `setup_`/`boot_` again; `zsh_hello gamma` works and returns 0. |
| Missing module rejected | **Tested PASS (status 1)** | `zmodload /disk/modules/absent` prints `failed to load module ... cannot open shared object file`, returns 1, and the zsh process exits 1. |
| Non-ELF file rejected | **Tested PASS (status 1)** | `zmodload /disk/modules/not_elf` where `not_elf.so` is a text file prints `file too short`, returns 1, and the process exits 1. |
| Literal `zmodload /disk/modules/zsh_hello.so` | **Rejected by zsh itself (status 1)** | zsh 5.9 `Src/module.c:modname_ok()` permits only identifier characters and `/`; it rejects the `.so` suffix before `dlopen` with `invalid module name`.  This is zsh path syntax, not a FerrumOS failure.  See below. |
| Interactive zsh, readline/ZLE | **Not tested / not claimed** | The test is non-interactive `-f -c`; no terminal line editor, key bindings, history or prompt was exercised. |
| zsh completion system | **Not tested / not claimed** | `compinit`, `zsh/complete`, `zsh/computil` and the `Completion/` functions were not run. |
| Stock modules (`zsh/zle`, `zsh/system`, ...) | **Not tested / not claimed** | Only the module in `tests/zsh/` is built and loaded.  Loading arbitrary distro modules is not claimed. |
| Job control, signals, pipelines, fork/exec | **Not tested / not claimed** | The matrix uses zsh builtins only.  The separate PTY/job-control probes do not cover zsh. |
| Native FerrumOS plugin ABI | **Not implemented / not claimed** | zsh modules are Linux ELF shared objects loaded by zsh's own `dlopen`; this says nothing about a native shell plugin ABI. |
| zsh startup files, locale, theme/prompt | **Not tested / not claimed** | Every command uses `-f`; `/etc/zsh` and `~/.zshrc` are deliberately not used. |

## The exact commands

All commands are issued at the FerrumOS kernel shell prompt.  They are the
same on BIOS and UEFI; the harness loops over both firmware paths.

```text
linux /disk/bin/zsh --version
linux /disk/bin/zsh -f -c 'print -r -- ZSH-VERSION=$ZSH_VERSION'
linux /disk/bin/zsh -f -c 'module_path=(/); zmodload /disk/modules/zsh_hello; print -r -- ZSH-LOAD-STATUS=$?'
linux /disk/bin/zsh -f -c 'module_path=(/); zmodload /disk/modules/zsh_hello; zsh_hello alpha beta; print -r -- ZSH-HELLO-STATUS=$?'
linux /disk/bin/zsh -f -c 'module_path=(/); zmodload /disk/modules/zsh_hello; zmodload -u /disk/modules/zsh_hello; print -r -- ZSH-UNLOAD-STATUS=$?'
linux /disk/bin/zsh -f -c 'module_path=(/); zmodload /disk/modules/zsh_hello; zmodload -u /disk/modules/zsh_hello; zmodload /disk/modules/zsh_hello; print ZL=$?; zsh_hello gamma; print ZH=$?'
linux /disk/bin/zsh -f -c 'module_path=(/); zmodload /disk/modules/zsh_hello.so; r=$?; print D=$r; exit $r'
linux /disk/bin/zsh -f -c 'module_path=(/); zmodload /disk/modules/absent; r=$?; print M=$r; exit $r'
linux /disk/bin/zsh -f -c 'module_path=(/); zmodload /disk/modules/not_elf; r=$?; print N=$r; exit $r'
```

The kernel shell caps an input line at 192 bytes
(`kernel/src/shell.rs: MAX_LINE`), so the harness uses several short `-c`
processes instead of one long script line.  That limit is a kernel-shell
input limit, not a Linux-ABI limit.

### Why the positive command has no `.so` suffix

The requested literal form `zmodload /disk/modules/zsh_hello.so` is **not
valid zsh syntax**, independent of FerrumOS.  In zsh 5.9, `bin_zmodload`
calls `modname_ok()` on the argument.  That function accepts only shell
identifier characters and `/`; a dot makes the whole load fail with
`invalid module name` before any `dlopen`.  zsh's own documented behaviour is:

* the argument is a module name without a suffix;
* zsh searches `module_path`;
* zsh appends `/` + name + `.so` and calls `dlopen`.

The test therefore proves the absolute path using `module_path=(/)` and the
absolute module name `/disk/modules/zsh_hello`.  The resulting `dlopen` name
is `///disk/modules/zsh_hello.so` (multiple slashes are equivalent to one).
The literal dotted form is kept as a negative probe: zsh rejects it with
status 1, no kernel panic, exactly as on a Linux host.  This is the honest
form of the requirement; making the dotted form load would require patching
zsh, not FerrumOS.

Observed load evidence (BIOS log):

```text
linux /disk/bin/zsh -f -c 'module_path=(/); zmodload /disk/modules/zsh_hello; print -r -- ZSH-LOAD-STATUS=$?'
linux: pid 2 started (/disk/bin/zsh)
zsh_hello: setup_ OK
zsh_hello: boot_ OK
ZSH-LOAD-STATUS=0
linux: pid 2 exited (0)
```

## The module ABI that is actually used

The source is `tests/zsh/zsh_hello.c`.  The signatures were checked against
the installed zsh 5.9 headers (`/usr/include/zsh/*.epro`, `zsh.h`,
`module.epro`), not written from memory:

```c
int setup_(Module m);
int features_(Module m, char ***features);
int enables_(Module m, int **enables);
int boot_(Module m);
int cleanup_(Module m);
int finish_(Module m);
```

It is compiled with `-DMODULE`, which stops `zsh.mdh` from renaming those
symbols to `setup_zshQsmain` etc.  `zsh/module.c` then resolves the six names
with `dlsym()` after `dlopen()`.

The module registers its builtin through the feature table:

```c
static struct features module_features = {
    bintab, sizeof(bintab) / sizeof(*bintab),
    NULL, 0, NULL, 0, NULL, 0, 0
};

int features_(Module m, char ***features) {
    *features = featuresarray(m, &module_features);
    return 0;
}
int enables_(Module m, int **enables) {
    return handlefeatures(m, &module_features, enables);
}
int cleanup_(Module m) {
    return setfeatureenables(m, &module_features, NULL);
}
```

`cleanup_` removes the builtin before `finish_` and `dlclose`, so a stale
handler cannot remain in zsh's builtin hash table.  The test observes
`cleanup_ OK` and `finish_ OK` on `zmodload -u`, then reloads the object and
runs the builtin again.

`struct builtin` layout, `HandlerFunc`, `BUILTIN()` and `struct features` come
from the real headers.  The module also uses libc `printf`/`fflush`, so its
dynamic dependencies and symbol resolution are exercised, not just a
self-contained blob.

## Evidence logs

`make test-zsh-module` writes complete serial transcripts:

* `build/zsh-module-bios.log`
* `build/zsh-module-uefi.log`

The UEFI log starts with the OVMF banner and `FERRUM-UEFI:` loader lines and
contains a `loader=UEFI` handoff.  Both logs contain the zsh commands above
and no `[user fault]`, `KERNEL PANIC`, `KERNEL EXCEPTION`, `linux: mmap FAIL`
or `spawn error` marker.

## Reproducing

Prerequisites:

* the FerrumOS images: `make` (or `make image` plus `hostfs`);
* host `gcc`;
* a host zsh 5.9 binary and the matching zsh development headers
  (`zsh.mdh`, `module.epro`, `zsh.h`, ...), plus `libcap-dev` because
  `zsh_system.h` includes `<sys/capability.h>` when the zsh build enabled
  capabilities;
* `qemu-system-x86_64` and OVMF for the UEFI half.

By default the harness looks for the extracted root at `/tmp/zshdev/root`,
then `/`.  Point it at another prefix with `ZSH_ROOT`:

```sh
make test-zsh-module
ZSH_ROOT=/ make test-zsh-module          # distro-installed zsh + zsh-dev
python3 tests/zsh/zsh_test.py --mode bios
```

The host binaries, headers and stock modules are **not committed**.  Only the
module source, the harness, this document and the Makefile target are in the
repository.  The harness copies the host zsh and every `ldd` dependency into
a disposable image in a temporary directory; `build/ferrumfs.img` is not
modified.

## Non-claims

This milestone does **not** prove:

* that zsh is usable interactively, with a PTY, readline/ZLE, completion,
  history, prompts, job control or signals;
* that arbitrary stock zsh modules (especially `zsh/zle`, `zsh/complete`,
  `zsh/system`, `zsh/zpty`, `zsh/net/*`) load or work;
* that zsh scripts using external commands, pipelines, `fork`/`execve`,
  process substitution, subshells or `$(...)` work;
* that zsh startup files, locale data, terminfo databases or the completion
  function tree are installed;
* that FerrumOS has a native shell plugin ABI, a native zsh port, or a
  package manager;
* that FerrumOS is Linux-compatible in general.  This is one real program and
  one real module exercising the Linux ABI surface they happen to use.

Only the commands and markers in the logs above are evidence.  "Not tested"
is not "works".

## Files

| Path | Purpose |
| --- | --- |
| `tests/zsh/zsh_hello.c` | Real zsh 5.9 module: six module entry points, feature table, `zsh_hello` builtin. |
| `tests/zsh/zsh_test.py` | Host builder, FerrumFS injection, BIOS + UEFI boot harness, marker/exit assertions. |
| `make test-zsh-module` | Runs the above and writes both serial logs. |
| `docs/ZSH.md` | This capability matrix and non-claims. |
