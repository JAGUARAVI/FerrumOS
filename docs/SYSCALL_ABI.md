# FerrumOS Syscall ABI v0.2

User code calls `int 0x80`. The kernel uses an interrupt gate, so `IF` is clear
inside the kernel and restored by `iretq`.

* `rax` = syscall number
* args: `rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9`
* return: `rax` (>=0 success, negative errno)
* all other registers are preserved

Errnos: `-1 EINVAL`, `-2 ENOMEM`, `-3 ENOENT`, `-4 EBADF`, `-5 EFAULT`,
`-6 EAGAIN`, `-7 EINTR`, `-8 ENOSYS`.

## User address space

User programs are static ET_EXEC images linked at `USER_BASE + 4 MiB`, where
`USER_BASE = 0x0000_0100_0000_0000` (1 TiB). They must be linked with
`-C code-model=large` because of the high base.

| range | use |
|-------|-----|
| `USER_BASE + 4 MiB` | ELF image (`p_vaddr` is absolute) |
| `USER_BASE + 16 MiB - 64 KiB .. +16 MiB` | initial stack (16 pages, guard below) |
| after the image .. `USER_BASE + 15.9 MiB` | `brk` heap |
| `USER_BASE + 24 MiB .. +64 MiB` | anonymous `mmap` region (40 MiB) |
| `0x2000_0000_0000` (2 TiB) | framebuffer mapping (`fb_map`) |
| `USER_BASE + 64 MiB` | hard user VA limit |

Entry state: `RDI`=argc, `RSI`=&argv[0], `RSP` 16-byte aligned pointing at
`argc`, then `argv[]`, NULL, envp NULL.

## Syscalls

| nr | name | args (rdi, rsi, rdx, r10) | returns |
|---:|------|---------------------------|---------|
| 0 | exit | code | does not return |
| 1 | write | fd, buf, len | bytes written |
| 2 | read | fd, buf, len | bytes read (blocks for fd 0/pipe) |
| 3 | getpid | — | pid |
| 4 | yield | — | 0 |
| 5 | sleep | ms | 0 |
| 6 | uptime | — | milliseconds |
| 7 | brk | new_break (0=query) | current break |
| 8 | open | path, len, flags (0=read) | fd >= 3 |
| 9 | close | fd | 0 |
| 10 | ticks | — | raw TSC |
| 11 | getppid | — | ppid |
| 12 | uname | buf, len | bytes copied |
| 13 | kill | pid, code | 0 / -ENOENT |
| 14 | wait | pid | exit code, reaps child |
| 15 | spawn | path, len, stdout_fd (-1=console) | pid |
| 16 | readdir | path, len, out, max | entry count |
| 17 | stat | path, len, out | 0 |
| 18 | time | buf, len | bytes of `YYYY-MM-DD HH:MM:SS\n` |
| 19 | info | out | 0 |
| 20 | fb_info | out | 0 |
| 21 | fb_map | — | user VA (2 TiB) |
| 22 | input | buf, max, timeout_ms | event count |
| 23 | mmap | len, prot (1=write, 2=exec) | addr |
| 24 | munmap | addr, len | 0 |
| 25 | pipe | fds_ptr (`[i32;2]`) | 0 |
| 26 | random | buf, len | bytes |
| 27 | gui | enable (0/1) | 0 |
| 28 | ps | out, max | entry count |
| 29 | mkdir | path, len | 0 |
| 30 | unlink | path, len | 0 |
| 31 | write_file | path, len, data, data_len | bytes |
| 32 | shutdown | mode (0=poweroff, 1=reboot) | does not return |

`fd 0` = console input, `fd 1/2` = console output unless redirected to a pipe.
Pipes are created with `pipe`; `spawn` may redirect the child's fd 1/2 to a pipe
write fd. Reading a pipe blocks until data is available; it returns 0 at EOF
after all writers close.

## Structures (repr(C), little endian)

```c
struct FbInfo {                 // 48 bytes
    u64 addr; u32 width, height, pitch, bpp;
    u32 red_mask, green_mask, blue_mask, present;
    u64 _pad;
};
struct SysInfo {                // 72 bytes
    u64 uptime_ms, total_mem, free_mem, used_mem, tsc_hz;
    u32 cpu_count, tasks, fb_width, fb_height, fb_pitch, fb_bpp, gui, _pad;
};
struct Dirent {                 // 76 bytes
    char name[64]; u8 kind; u8 _pad[3]; u32 size; u32 _pad2;
};
struct FsStat { u64 size; u32 kind; u32 _pad; };          // 16 bytes, kind 1=dir
struct PsEntry {                // 64 bytes
    u32 pid, ppid; u64 cpu_ticks;
    u8 state, user, prio, _pad; char name[32]; u8 _pad2[8];
};
struct InputEvent {             // 12 bytes
    u8 kind; u8 code; u8 scancode; u8 pressed;
    u8 buttons; u8 _pad; i16 dx; i16 dy;
};
```

Process states in `PsEntry`: 1 ready, 2 running, 3 blocked, 4 sleeping,
5 zombie.

## Input events

`kind=1` (key): `code` is ASCII for printable keys, or
`0x80` up, `0x81` down, `0x82` left, `0x83` right, `0x0d` enter,
`0x08` backspace, `0x09` tab, `0x1b` escape. `scancode` is the raw make code;
track Shift (0x2a/0x36), Ctrl (0x1d) and Alt (0x38) from scancode + `pressed`.
`kind=2` (mouse): relative `dx`, `dy` (positive `dy` is **up**, like the raw
PS/2 axis), and `buttons` bit 0=left, 1=right, 2=middle.

## Framebuffer

`fb_info` returns the physical address, geometry, pitch and channel masks.
`fb_map` maps the live framebuffer at 2 TiB with user/read-write pages and
returns that VA. The mapping is device memory: do not unmap it; the kernel
frees only the page tables when the process exits. 32bpp is required for the
graphical path.

## Notes

* The kernel copies user buffers through validated page tables, so pointers
  must lie inside the user window and be mapped; otherwise `EFAULT`.
* User pages are NX except executable image pages; SMEP/SMAP/NX are enabled
  when the CPU supports them.
* There is no `fork`, `execve`, `socket`, or demand paging; spawn is the
  process-creation primitive and `brk`/`mmap` are the memory primitives.
* The ABI is stable within FerrumOS 0.2; the canonical definitions live in
  `user/userlib.rs` and `kernel/src/syscall.rs`.
