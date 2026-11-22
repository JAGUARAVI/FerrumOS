# Native exec and the native → Linux spawn bridge

Status: implemented and gated by `make test-exec` and
`make test-native-linux` (BIOS + UEFI).  Native numbers are **56** and **57**;
the native table keeps its existing 0–53 entries, the shell's `dup2` (54) and
`spawn_ex` (55), plus these two additions.

The native ABI uses `int 0x80` (ABI v1) or `syscall` (ABI v2), never the Linux
`syscall` table.  Both native entries dispatch through the same table; the
`Task.abi` gate in `kernel/src/syscall.rs` keeps a native task out of the Linux
dispatcher and vice versa.

## SYS_EXEC (56)

```c
struct ExecString { uint64_t ptr, len; };

struct ExecReq {
    uint64_t path_ptr, path_len;
    uint64_t argv_ptr, argc;   /* ExecString[argc] */
    uint64_t envp_ptr, envc;   /* ExecString[envc], may be 0 */
    uint32_t flags;            /* must be 0; trailing C padding ignored */
};
/* rdi = &ExecReq */
```

`path_len` must be 1..127 bytes; argv/envp are bounded to 64 strings and
4096 bytes per string.  Strings need no NUL and may contain any bytes; the
kernel copies exactly `len` bytes through validated user page tables.  Paths
must be valid UTF-8 without NUL.  Violations return `EINVAL`/`EFAULT`; no
allocation happens beyond the bounded request.

On success the calling task's image is replaced in place:

* the ELF is loaded with the same native rules as `user::spawn_env`
  (static `ET_EXEC`, x86-64, `USER_BASE+4 MiB`, 2 MiB stack, read-only vDSO);
* `pid`, `tgid`, `parent`, Linux/native process group and session, the full
  `cred` (uid/gid families, supplementary groups, umask), current cwd and the
  pinned CPU are preserved;
* non-`FD_CLOEXEC` descriptors survive; `FD_CLOEXEC` descriptors are closed;
* `brk` restarts at the new image end and the anonymous `mmap` cursor returns
  to `USER_MMAP_BASE`;
* FPU/SSE state is reset, the old PML4 is installed out, its PCID reference is
  released, and the old native address space (including framebuffer page
  tables and the old vDSO page) is freed.

The new user RIP/RSP/RFLAGS are written into the saved 144-byte
`NativeRegs` return frame of the entry path (`isr128` for `int 0x80`, the
native branch of `linux_syscall_entry` for `syscall`).  The return
instruction therefore enters the new `_start` without a scheduler round trip.
The same frame is used by native signal delivery; caught handlers revert to
`SIG_DFL` (SIG_IGN stays ignored), pending signals are discarded and the
blocked mask is preserved, per POSIX exec.

**Failure is atomic.**  The whole new image, descriptor-table copy and PCID
tag are allocated before any live state is changed.  On any failure the old
image, pid and descriptors remain runnable and a negative errno is returned.
`/bin/execprobe` proves this with a missing image and a non-ELF, then checks
the pid and both descriptors are unchanged before a successful exec.

### Native initial stack (envp extension)

```
[argc][argv0..argvN-1][NULL][envp0..envpM-1][NULL][strings...]
```

`RDI=argc`, `RSI=&argv[0]`, `RSP` 16-byte aligned at `argc`.  The envp vector
lives between the argv NULL terminator and the strings; old code that only
walks argv still stops at the first NULL.  `env_get("NAME")` in
`user/userlib.rs` starts at `argv + argc + 1`, is bounded to 64 entries and
4096 bytes, and returns the bytes after `=`.

## SYS_SPAWN_LINUX (57)

```c
struct SpawnLinuxReq {
    uint64_t path_ptr, path_len;
    uint64_t argv_ptr, argc;   /* ExecString[argc] */
    uint64_t envp_ptr, envc;   /* ExecString[envc] */
    int32_t  stdin_fd;         /* parent fd, -1 = inherited */
    int32_t  stdout_fd;
    int32_t  stderr_fd;
    uint32_t flags;            /* must be 0 */
};
/* rdi = &SpawnLinuxReq */
```

The bridge reads the executable through `linux::read_vfs_file`, builds a
private Linux low-window address space through the same `build_exec_image`
path as Linux `execve` (including `PT_INTERP`, ld.so at `0x600000`,
`AT_BASE`/`AT_PHDR`/`AT_ENTRY` and the default
`LD_LIBRARY_PATH=/disk/lib:/disk/lib64:/disk/usr/lib/x86_64-linux-gnu` when
the caller supplies no environment), and creates a task with `ABI_LINUX`.
The child gets `mm_held=1`, `mmap_next=0x7f00_0000_0000`, `pgid=session=pid`
and a signal state.

Descriptor inheritance copies the parent's non-`CLOEXEC` table first.  Each
explicit non-negative stdio fd is acquired from the parent, then installed in
the child as fd 0/1/2 with interrupts disabled before the child can run.  The
parent keeps its own descriptor; a pipe write end passed as `stdout_fd` is
what makes output capture work.  An invalid explicit fd returns `EBADF`
without creating a child.  If a post-create install fails, the child is killed
and reaped.

The returned pid is an ordinary waitable child: native `SYS_WAIT` (14) returns
its exit status and reaps it, and native `SYS_KILL` (13) terminates it.  The
native parent can read the child's stdout from the pipe read end after
closing its own copy of the write end.

## Tests

* `make test-exec` — `/bin/execprobe` → `/bin/shtool` on BIOS and UEFI.
  shtool verifies pid, argv, `EXECPROBE_TOKEN`, a surviving non-CLOEXEC fd
  and a closed CLOEXEC fd, then exits 0.
* `make test-native-linux` — `/bin/linuxspawn` (native) spawns:
  * `/disk/bin/linux-child` (host-built static glibc) with explicit stdin,
    stdout and an extra inherited native pipe; checks env, stdin, file I/O and
    exit status 7;
  * `/disk/bin/linux-hello` (`compat/artifacts/linux-hello`, static fixture);
  * `/disk/bin/dash -c ...` through `/disk/lib64/ld-linux-x86-64.so.2` and
    `/disk/lib/libc.so.6`, checking dynamic-PIE execution and output;
  * `/disk/bin/linux-sleep`, then kills it and checks `wait` returns the kill
    code.

## Known gaps

* No native `fork`/`vfork`/`clone`.  Exec is in-place; a shell that wants a
  child still uses `SYS_SPAWN` (or `SYS_SPAWN_LINUX` for a Linux child).
* No shebang handling in the native exec path.  A script path returns
  `ENOEXEC`; only real native ELF images are accepted.
* Linux children spawned from native code are separate single-threaded
  processes.  Linux `fork`/`clone` inside them works through the existing
  Linux ABI, but the native parent cannot create a Linux thread group.
* Signal delivery from native to a Linux child is not implemented; native
  `SYS_KILL` only sets a termination code/zombie state for wait.
* Shell builtin `exec` / automatic native→Linux fallback for external
  commands is a follow-up; this commit provides the kernel ABI and probes.
* The bridge copies argv/envp once more in `linux::spawn_ex_io` because
  `build_exec_image` takes owned vectors.  It remains bounded by the same
  64 × 4096-byte limits.
