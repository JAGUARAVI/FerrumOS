# In-guest toolchain gate — 2026-12-05 (branch `toolchain-full`)

Evidence for the staged-volume gate that `make test-toolchain` runs.

## What was run

```
make test-sdk                      # host SDK gate
python3 tests/toolchain/guest_toolchain_test.py --mode bios --mem 4096 \
        --timeout 2400            # this directory's gate-bios.log
```

Environment: QEMU 8.2 TCG, BIOS, `-M q35 -cpu max -smp 1 -m 4096`,
`-nic none`, no `/dev/kvm`.  Toolchain FFS2 volume copied per run (the guest
writes `/disk/tc/out`), boot image from the worktree.

## Result

`TOOLCHAIN: PASS` (exit 0).  Every guest command exited 0 and every required
marker appeared; the host-side artifact checks also passed (readelf/llvm-dis
on the files the guest produced, read back with `hostfs`).

Guest steps and their wall-clock (TCG, serial included — not a performance
claim):

| Area | Marker(s) | Time |
|---|---|---|
| Clang C | `C-OK argc=1 ...` | 117 s compile |
| Clang++ C++17 (STL, exceptions, RTTI, std::function) | `CXX17 OK` | 104 s |
| LLVM IR pipeline (`opt`/`llc`/link) | `LLVM-OK fib20=6765 sum0..19=10945` | — |
| pthread/libm/dlsym probe | `CPROBE OK` | 51 s |
| C++17 + std::thread | `CXXTHREAD OK` | 356 s |
| GNU as/ld/ar/objcopy + Clang-gnu | `GNU assembler`/`GNU ld`/… | — |
| GCC 13.3 C and C++ | `gcc version 13.3.0`, `C-OK`, `CXXTHREAD OK` | 125 s / 357 s |
| CPython 3.12 script | `PYTHON-OK True` | 142 s |
| **CPython interactive REPL** | `>>> 42`, `'ferrum'`, `[0, 1, 4, 9, 16]` | 108 s |
| **CPython ssl/sqlite3/http.server/urllib/socket** | `PYMOD-OK true`, `PYMOD-SOCKET-OK loopback=1` | 319 s |
| **Loopback TCP matrix** | `LOOP-TCP OK` (5 cases + 3 sequential + threaded req/resp) | 113 s compile, 3.4 s run |
| **Fully static C (`-lm`, pthreads)** | `STATICC ... OK` | 300 s |
| **Fully static C++17 (templates/STL/exceptions/RTTI/thread)** | `STATIC OK`, `readelf -d`: *no dynamic section* | 300 s |
| Node.js 18 script | `NODE-OK true` | 90 s |
| Node N-API addon + native build | `NODE-ADDON`, `NODE-NATIVE-BUILD` | 196 s |
| **Node timers + http server/client + fs** | `NODEHTTP-OK true` | 65 s |
| rustc 1.100 `hello` | `RUST-OK` | 1375 s |
| rustc 1.100 `std` (threads/fs/HashMap) | `RUSTSTD OK` | 1131 s |
| native-ABI C/C++/Rust/TLS/pthreads | `NATIVE-BUILD ok …`, `CXX-FULL OK`, `NATIVE-RUST OK`, `THREADS OK`, `NATIVE-TLS OK` | — |

Host artifact checks confirmed:

* `llvm.bc` parses with host `llvm-dis`;
* guest Clang/GCC/rustc outputs are Linux-ABI ELF with
  `PT_INTERP=/lib64/ld-linux-x86-64.so.2`;
* native outputs are static ET_EXEC at `0x10000400000` with no
  INTERP/DYNAMIC;
* the Python C extension and Node N-API addon are real DSOs.

## Per-run volume

The toolchain FFS2 is an input, not a target.  Each run copies it
(`cp --reflink=auto`) and the guest's compiles land in the copy, so a killed
guest cannot leave a torn superblock in the staged volume.  A destroyed
staged volume is what motivated this: one earlier run aborted inside an FFS2
COW commit and the next mount failed with "bad magic in superblock".

## Notes

* `-static` needs `-no-pie -Wl,--image-base=0x400000` on this toolchain:
  `-static` alone emits an ET_DYN whose first `PT_LOAD` is at `0x200000`,
  below the kernel's 4 MiB Linux low window, and the loader returns
  `ENOEXEC`.
* `PYMOD-HTTP` is CPython's own `http.server` answering CPython's
  `urllib.request` over `127.0.0.1`; it is not a TLS or external-network
  claim.
* Node `NODEHTTP` is an `http.createServer` on `127.0.0.1:0` with two
  sequential GETs; no TLS, no npm, no external network.
