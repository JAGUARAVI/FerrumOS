# Loadable shell plugins on FerrumOS

Status: **real GNU bash 5.2.21 and real ELF loadable builtins work under the
FerrumOS Linux ABI on BIOS and UEFI** (merged `62b8c039`).  A native Ferrum shell plugin ABI does
not exist, and zsh's module ABI is not claimed.

This document records measured behaviour, not an intended design.  The
executable sources are `tests/plugins/` and `make test-bash-plugins`; the
logs are `build/bash-plugins-bios.log` and `build/bash-plugins-uefi.log`.

## Matrix

| Capability | Status | Evidence |
| --- | --- | --- |
| Real dynamic host bash under the Linux ABI | **Tested PASS** (BIOS + UEFI) | Host `/usr/bin/bash` 5.2.21, PIE, glibc `ld.so`, `libtinfo.so.6` and `libc.so.6` copied into FerrumFS; the guest shell reports `BASH_VERSION=5.2.21(1)-release` and exits 0. |
| Real loadable builtin through `enable -f` / `dlopen` | **Tested PASS** (BIOS + UEFI) | `tests/plugins/hello.c` is compiled by host `gcc -fPIC -shared`, loaded by the real bash's `enable -f /disk/plugins/hello.so hello`, executed, unloaded with `enable -d hello`, reloaded and executed again. |
| Bash exported helper API from a plugin | **Tested PASS** | `tests/plugins/hello_api.c` calls bash's exported `builtin_error` (present in the host bash dynamic symbol table) and libc `printf`. |
| `WORD_LIST`/`struct builtin` ABI | **Tested PASS** | `tests/plugins/second.c` walks every `WORD_LIST` element, reads `WORD_DESC->word`, and returns `EXECUTION_FAILURE` for two arguments. |
| Missing `NAME_struct` symbol | **Tested PASS (rejected)** | `enable -f /disk/plugins/no_such_struct.so missing` exits 1 and reports the missing symbol. |
| Non-ELF file | **Tested PASS (rejected)** | `enable -f /disk/plugins/bad.so bad` exits 1. |
| Missing plugin file | **Tested PASS (rejected)** | `enable -f /disk/plugins/absent.so absent` exits 1. |
| Second plugin / multiple objects | **Tested PASS** | `hello.so`, `hello_api.so` and `second.so` are separately `dlopen`ed in one bash process; `enable -a` lists all three. |
| Real zsh module | **Blocked / not tested** | No host `zsh` and no trivial zsh module were available in this environment.  zsh loads modules with `dlopen` internally, but they register through zsh's internal module ABI (`zsh/module.h`, `setup_`, `finish_`, `features_`, `enables_`, `boot_`, `cleanup_`, `zmodload`), so a bash `struct builtin` test is not evidence for zsh. |
| Native Ferrum shell plugin ABI | **Not implemented / not claimed** | The native kernel shell (`kernel/src/shell.rs`) has commands and a quote-aware tokenizer, but no plugin registration, native `.so` loader, or stable plugin ABI. |

"Not tested" is not "works".  The only claim is the measured bash/dlopen path
above.

## What the test actually runs

`make test-bash-plugins` builds the plugins with the host compiler, copies the
host dynamic bash and every `ldd` dependency into a disposable FerrumFS image,
builds a hybrid BIOS/UEFI disk, and boots FerrumOS twice (BIOS and UEFI).  The
host guest paths are FerrumFS-relative, so bash lives at `/disk/bin/bash` in
the running system and its libraries at `/disk/lib` and `/disk/lib64`.  The
kernel's existing Linux-ABI default environment supplies
`LD_LIBRARY_PATH=/disk/lib:/disk/lib64:...`.

The exact milestone command is:

```text
linux /disk/bin/bash --noprofile --norc -c 'enable -f /disk/plugins/hello.so hello; hello; echo status=$?'
```

Observed (both firmware paths):

```text
linux: pid 2 started (/disk/bin/bash)
hello: builtin_load hook OK
hello: real bash loadable builtin OK
status=0
linux: pid 2 exited (0)
```

The extended script `/disk/plugins/plugin_cases.sh` then checks unload/reload,
the bash-API plugin, the second object, `help` long documentation,
`enable -a`, missing symbol, bad ELF, missing file, and deleting every plugin.
The host harness asserts each marker; a missing marker is a test failure.

## The bash 5.x loadable-builtin ABI used

There is no separately installed bash development package in the image.  The
minimal declarations in `tests/plugins/bash_abi.h` match the real bash 5.2
headers (verified against the Ubuntu `bash-builtins` 5.2.21 headers), not an
invented ABI:

```c
typedef struct word_desc { char *word; int flags; } WORD_DESC;
typedef struct word_list {
  struct word_list *next;
  WORD_DESC *word;
} WORD_LIST;
typedef int sh_builtin_func_t (WORD_LIST *);

struct builtin {
  char *name;
  sh_builtin_func_t *function;
  int flags;
  char * const *long_doc;
  const char *short_doc;
  char *handle;
};
```

`WORD_LIST.word` is a `WORD_DESC *`, **not** a `char *`; getting this wrong is
the classic stale-ABI failure and produces pointer garbage instead of
arguments.  `enable -f FILE NAME` `dlopen`s `FILE` and resolves `NAME_struct`.
A plugin may also export `NAME_builtin_load` and `NAME_builtin_unload`; the
test observes both hooks.  `BUILTIN_ENABLED` (0x01) is required in `flags`.

`hello.c` deliberately uses a raw `write` syscall, so its object has no
`DT_NEEDED` entry and no libc dependency.  `hello_api.c` intentionally links
libc and calls `printf`; the plugin's `DT_NEEDED libc.so.6` resolves against
the libc already loaded for bash.  `builtin_error` is a defined text symbol in
bash's dynamic symbol table (2,578 total dynamic symbols in the tested
binary).

## Loader / kernel observations

No kernel or loader change was required for this milestone.  The existing
Linux ABI already handled the operations bash/glibc used:

* `openat`, `read`, `pread64`, `lseek`, `fstat`, `close` to open and inspect
  the shared objects;
* file-backed `mmap` with `MAP_PRIVATE`/`MAP_FIXED`, `mprotect` for RELRO and
  executable segments, and the high mmap arena for ld.so's library mappings;
* `arch_prctl`/TLS, `futex`, `getrandom`, `clock_gettime`, `rseq` fallback and
  the ordinary glibc startup path already proven by `make test-linux`;
* bash's command-substitution path used by the plugin script (`$(enable -a)`,
  `$(<file)`); external `execve` and pipeline programs were not exercised.

The serial logs contain no `[user fault]`, `KERNEL PANIC`, `linux: mmap FAIL`
or `linux: mprotect FAIL` markers.

Two honest limits remain around unloading:

* Linux `munmap` (syscall 11) is accepted and returns success but does not
  release the address space in the current kernel (`kernel/src/linux.rs`).
  `dlclose` therefore succeeds and reload works, but the unloaded object's
  pages/mappings are reclaimed only when the Linux task exits.
* The test does not claim full bash parity.  Interactive readline/job control,
  history and startup files, process substitution/coprocesses, and external
  dynamic programs were not exercised.  Only the plugin path and the builtins
  in `plugin_cases.sh` are demonstrated.

## Remaining blockers and smallest next steps

1. **zsh modules.**  Install a host zsh plus its headers/module examples, then
   write a trivial `zmodload` module using `zsh/module.h` and the
   `setup_`/`finish_`/`features_` registration ABI.  This is a separate
   `tests/plugins/zsh_*` fixture; it must not reuse the bash struct builtin.
2. **Native Ferrum shell plugin ABI.**  None exists.  Implementing one means
   defining a versioned native `struct`, a loader that maps a native ELF (the
   native ABI currently has no shared objects) and registration/lifetime
   rules, then testing it with `make test-<name>`.  Until then no native plugin
   support is claimed.
3. **Full bash surface.**  A future gate can copy a BusyBox/coreutils set and
   exercise pipeline/`execve`/`$(...)`/interactive PTY job control.  The
   current test intentionally proves only the `enable -f` builtin path.
4. **Real unmap.**  Implementing `munmap` would let `dlclose` release mapped
   pages; it is not needed for correctness of load/reload, only for memory
   reclamation before task exit.

## Files

| Path | Purpose |
| --- | --- |
| `tests/plugins/bash_abi.h` | Exact bash 5.2 `WORD_DESC`, `WORD_LIST`, `struct builtin` subset. |
| `tests/plugins/hello.c` | No-bash-API real builtin with load/unload hooks. |
| `tests/plugins/hello_api.c` | Real builtin calling `builtin_error` and libc `printf`. |
| `tests/plugins/second.c` | Walks `WORD_LIST`, returns success/failure status. |
| `tests/plugins/no_such_struct.c` | Valid ELF without the requested symbol. |
| `tests/plugins/bad.so` | Deliberately invalid ELF fixture. |
| `tests/plugins/plugin_cases.sh` | In-guest matrix run by the real bash. |
| `tests/plugins/plugin_test.py` | Host builder, BIOS/UEFI boot harness and assertions. |
| `make test-bash-plugins` | Runs the above. |
