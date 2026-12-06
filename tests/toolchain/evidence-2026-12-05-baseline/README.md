# Baseline toolchain gates — 2026-12-05 (`toolchain-full`)

Exit codes and final markers for every gate the lane claims.  All runs are
QEMU TCG (no `/dev/kvm`) on the shared 4-core host, BIOS and UEFI.

| Command | Result | Final marker |
|---|---|---|
| `make test-sdk` | **PASS, exit 0** | `SDK: PASS (9 programs …)` |
| `make test-sdk-guest` | **PASS, exit 0** | `SDK-GUEST: PASS (2 firmware target(s))` |
| `make test-sdk-cc` | **PASS, exit 0** | `SDK-CC-GUEST: PASS (2 firmware target(s))` |
| `make test-sdk-full-runtime` | **PASS, exit 0** | `SDK-FULL-GUEST: PASS (2 firmware target(s))` |
| `make test-sdk-rust-std` | **PASS, exit 0** | `SDK-STD-GUEST: PASS (2 firmware target(s))` |
| `python3 tests/toolchain/guest_toolchain_test.py --mode bios` | **PASS, exit 0** | `TOOLCHAIN: PASS` (see `evidence-2026-12-05-full/`) |
| packaged static closure (focused) | static steps PASS; run aborted in a host check | see `evidence-2026-12-05-pkg/` |

Guest evidence behind the SDK gates:

* `test-sdk-guest`: 9 subset programs + a Linux-syscall-number negative
  control on BIOS and UEFI (`PASS bios` / `PASS uefi`).
* `test-sdk-cc`: TinyCC ran **in the guest** and compiled/ran 3 programs,
  a `-c` + object link and a two-file link on both firmwares.
* `test-sdk-full-runtime`: musl 1.2.5 ISO C/POSIX probe, libc++ exceptions
  with 5 unwound frames, RTTI, 4 pthreads and 4 `std::thread` on both.
* `test-sdk-rust-std`: `Vec`/`String`/`HashMap`/`std::thread`/
  `std::fs`/`println!` on both.

## Not yet green (honest)

* `make test-toolchain-pkg` / `make test-toolchain-guest` as a **whole**:
  installing `ferrum-toolchain-python-01` (CPython stdlib tree) stalled the
  guest twice — see `evidence-2026-12-05-pkg/README.md`.  The closure's C
  and C++ compilers, sysroot and static archives install and work; the
  Python package install is the blocker.
* `make test-sdk-full` also pulls `test-sdk-guest`, `test-sdk-cc`,
  `test-sdk-full-runtime` and `test-sdk-rust-std`; each passed above, so
  the aggregate target's parts are proven, but the aggregate itself was not
  run end to end in one invocation.
