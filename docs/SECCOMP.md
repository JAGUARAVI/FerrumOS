# seccomp filter mode

FerrumOS implements both Linux seccomp modes for the Linux x86_64 ABI
(`kernel/src/linux.rs`).  This is a real kernel-side filter, not a libc shim:
the check runs before the syscall handler, sees the syscall number, arch,
instruction pointer and six raw arguments, and cannot read user memory.

## Interface

```
seccomp(SECCOMP_SET_MODE_STRICT, 0, 0)
seccomp(SECCOMP_SET_MODE_FILTER, 0, &sock_fprog)
seccomp(SECCOMP_GET_ACTION_AVAIL, 0, &u32_action)
```

`SECCOMP_SET_MODE_FILTER` requires `PR_SET_NO_NEW_PRIVS` because FerrumOS has
no capability model; an unprivileged Linux task needs the same flag.  Every
nonzero flag, including `SECCOMP_FILTER_FLAG_TSYNC`, is refused with
`EINVAL` instead of being silently accepted.  TSYNC is therefore **not
implemented**; filters are per-task and copied on write (see below).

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

`tests/linux/seccomp_probe.c` proves: no-NNP install is `EACCES`, flags and
action availability, strict mode, `ALLOW`/`ERRNO`/`KILL_PROCESS`/`TRAP`,
`seccomp_data.arch`, argument filters, invalid programs (length, final RET,
jumps, offset/alignment, memory index, division by zero, opcode), bad
pointers, TSYNC `EINVAL`, fork and exec inheritance, stacked filters and
copy-on-write isolation.  `make test-linux` runs the probe and requires its
`SECCOMP-*` markers.

## Honest gaps

No TSYNC, logging/audit backend, user notification/listener fd, ptrace
tracing, speculative-store filters, `SECCOMP_GET_NOTIF_SIZES`, or
`sock_fprog` extension beyond 4096 instructions.  Seccomp is not an LSM and
is not integrated with namespaces, capabilities or `dumpable`.
