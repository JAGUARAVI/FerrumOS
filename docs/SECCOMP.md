# seccomp filter mode

FerrumOS implements both Linux seccomp modes for the Linux x86_64 ABI
(`kernel/src/linux.rs`).  This is a real kernel-side filter, not a libc shim:
the check runs before the syscall handler, sees the syscall number, arch,
instruction pointer and six raw arguments, and cannot read user memory.

## Interface

```
seccomp(SECCOMP_SET_MODE_STRICT, 0, 0)
seccomp(SECCOMP_SET_MODE_FILTER, flags, &sock_fprog)
seccomp(SECCOMP_GET_ACTION_AVAIL, 0, &u32_action)
seccomp(SECCOMP_GET_NOTIF_SIZES, 0, &struct seccomp_notif_sizes)
```

`SECCOMP_SET_MODE_FILTER` requires `PR_SET_NO_NEW_PRIVS` **or**
`CAP_SYS_ADMIN` in the effective capability set, matching Linux; the gate is
checked before the flags, so an unprivileged caller sees `EACCES` for every
flag combination.  Every other nonzero bit is `EINVAL`.

Filter flags:

| flag | behaviour |
| --- | --- |
| `TSYNC` | real: verify every live thread shares the caller's chain and mode, then install on the whole group |
| `TSYNC_ESRCH` | with `TSYNC`: kill a diverging thread with `SIGSYS` and continue; without `TSYNC`: `EINVAL` |
| `NEW_LISTENER` | `EOPNOTSUPP`: there is no anonymous listener fd/notification queue |
| `WAIT_KILLABLE_RECV` | `EOPNOTSUPP` (only meaningful with `NEW_LISTENER`) |
| `LOG`, `SPEC_ALLOW` | accepted as hints; no audit backend and no speculative execution to filter |
| anything else | `EINVAL` |

`TSYNC` semantics are Linux's: if a sibling's chain pointer or mode differs,
`seccomp(2)` returns that thread's TID (a positive value, not an errno) and
installs nothing.  On success the caller's new chain is published to every
sibling with a reference per task, and siblings that already point at it are
left alone.  `SECCOMP_GET_NOTIF_SIZES` reports the truthful
`struct seccomp_notif` (80), `struct seccomp_notif_resp` (24) and
`struct seccomp_data` (64) sizes with flags 0 (`EINVAL` otherwise, `EFAULT`
for a bad pointer), but listener descriptors are still unavailable.

Strict mode keeps the Linux contract: only `read`, `write`, `_exit` and
`rt_sigreturn` are dispatched, and any other call terminates the process
with `SIGKILL`.

## Verifier

The filter is a classic-BPF program (`struct sock_filter`, 8 bytes per
instruction), bounded to 4096 instructions and 32 KiB per program.  The
verifier rejects, with `EINVAL`:

* an empty program, more than 4096 instructions, or a last instruction that
  is not `RET`;
* unknown classes/opcodes, bad `LD`/`LDX`/`ST`/`STX` memory indices (16
  words);
* `BPF_LD|BPF_W|BPF_ABS` / `BPF_LDX|BPF_W|BPF_ABS` offsets that are not
  4-byte aligned or reach past the 64-byte `struct seccomp_data`;
* out-of-range or backward `JA`/conditional jumps (classic BPF only has
  forward jumps, so termination is structural);
* constant division/modulo by zero.

`BPF_RET|BPF_A` and `BPF_RET|BPF_K` are both accepted, as are the classic
ALU and jump forms used by libseccomp-generated filters.  A and X start at
zero; division/modulo by a zero register yields zero, matching the kernel's
cBPF-to-eBPF translation semantics.

## Evaluation and actions

Filters are evaluated in install order, and the most restrictive action wins
using Linux's signed action comparison: `KILL_PROCESS` (0x80000000) >
`KILL_THREAD` > `TRAP` > `ERRNO` > `TRACE`/`USER_NOTIF` > `LOG` > `ALLOW`.

| Action | Behaviour |
| --- | --- |
| `KILL_PROCESS` / `KILL_THREAD` | terminate with `SIGSYS` (thread or whole group) |
| `TRAP` | queue `SIGSYS`; the syscall returns `ENOSYS` after the handler |
| `ERRNO` | skip the syscall and return `-data` (0..65535) |
| `TRACE` | `ENOSYS` (no ptrace/tracer support) |
| `USER_NOTIF` | `ENOSYS` (no listener fd support) |
| `LOG` | allow (no audit log backend) |
| `ALLOW` | dispatch normally |
| unknown | conservatively kills the process |

`SECCOMP_GET_ACTION_AVAIL` reports exactly the actions the kernel enforces;
`USER_NOTIF` is not advertised.

## Inheritance and lifetime

A filter chain is a refcounted immutable list.  `fork`, `vfork` and
`CLONE_THREAD` retain the parent chain; `execve` preserves it.  Installing a
new program while another task shares the chain copies the chain nodes and
retains the programs (copy-on-write), so a child's later install cannot
change the parent's filters.  Programs are bounded globally (32 live
programs) and per task (8 stacked programs); exhaustion returns `ENOMEM`.
The scheduler drops a task's chain reference in `finalize_reap`.

## Test coverage

`tests/linux/seccomp_probe.c` proves: the `CAP_SYS_ADMIN` install gate (a
root task installs without NNP, and `EACCES` returns once the effective
capability is dropped), flags and action availability, `GET_NOTIF_SIZES`,
`NEW_LISTENER`/`TSYNC_ESRCH` errors, strict mode,
`ALLOW`/`ERRNO`/`KILL_PROCESS`/`TRAP`, `seccomp_data.arch`, argument filters,
invalid programs (length, final RET, jumps, offset/alignment, memory index,
division by zero, opcode), bad pointers, a successful single-threaded `TSYNC`
install, fork and exec inheritance, stacked filters and copy-on-write
isolation.  `tests/linux/sec_probe.c` adds the multi-threaded `TSYNC` case: a
filter installed with `TSYNC` blocks `getppid` in a sibling thread, a later
private install diverges, and a second `TSYNC` install returns the diverging
thread's TID.  `make test-linux` runs both probes and requires their
`SECCOMP-*`/`SEC-*` markers.

## Honest gaps

No user notification/listener fd (`NEW_LISTENER` is `EOPNOTSUPP`, and a
`USER_NOTIF` action resolves to `ENOSYS`), no audit log backend, no ptrace
tracing, no speculative-store filtering and no `sock_fprog` extension beyond
4096 instructions.  `TSYNC_ESRCH`'s kill path is implemented but only its
flag validation is probed (delivering `SIGSYS` to a thread would terminate
the probe process, as it would on Linux).  Seccomp is not an LSM; it uses the
capability state but is not integrated with namespaces, dumpable or the
classic DAC checks.
