# Firefox bundle tooling

Scripts for running the real Mozilla Firefox Linux x86_64 build on FerrumOS.
The tarball and extracted 331 MiB bundle are **not committed**.

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH

# 1. pinned Firefox 160.0.1 (SHA-256 in fetch.sh), extracted under cache/
compat/firefox/fetch.sh

# 2. host shared-library closure of libxul.so, flat under stage/lib/
python3 compat/firefox/stage-libs.py

# 3. 2 GiB sparse image: 64 MiB ESP + 1.5 GiB FerrumFS, kernel after the FS
make kernel bios esp
python3 compat/firefox/make_image.py

# 4. BIOS/UEFI version proof and headless attempt
python3 tests/firefox/firefox_test.py --stage version --mode bios
python3 tests/firefox/firefox_test.py --stage version --mode uefi
python3 tests/firefox/firefox_test.py --stage headless --mode bios
```

`make_image.py` verifies the 16 MiB load address, writes the kernel after the
FerrumFS tail (LBA 3280896), and reserves a 64 MiB slot. It does **not** use
`tests/net/fix_layout.py`, whose header still carries the old 1 MiB load
address. `--extra HOST:GUEST` injects a single test file and `--keep-fs` keeps
the intermediate FerrumFS image.

`patch_kernel.py` updates only the kernel payload in an existing image; it can
grow the loader sector count inside the reserved tail. `fetch.sh`,
`stage-libs.py` and `make_image.py` are deterministic and repeatable.

See `docs/FIREFOX.md` for the measured stages, exact blockers and syscall
list.
