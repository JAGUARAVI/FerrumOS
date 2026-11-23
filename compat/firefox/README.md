# Firefox bundle tooling

Scripts for running the real Mozilla Firefox Linux x86_64 build on FerrumOS.
The tarball and extracted 331 MiB bundle are **not committed**.

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH

# 1. pinned Firefox 160.0.1 (SHA-256 in fetch.sh), extracted under cache/
compat/firefox/fetch.sh

# 2. host shared-library closure of libxul.so, flat under stage/lib/, plus
#    stage/manifest.json (tarball/bundle/library sizes and SHA-256 values)
python3 compat/firefox/stage-libs.py
#    path-free host record: compat/firefox/closure-ubuntu2404-160.0.1.json

# 3. deterministic text-only profile under stage/profile/ (no cert DB)
python3 compat/firefox/stage-profile.py

# 4. 2 GiB sparse hybrid image: 64 MiB ESP + 1.5 GiB FerrumFS, kernel after
#    the FS tail, bundle + libs + profile + local test page
make kernel bios esp
python3 compat/firefox/make_image.py

# 5. one-command gate (fails fast if the cache is absent; BIOS + UEFI serial)
make test-firefox
```

`make_image.py` verifies the 16 MiB load address, refreshes the ESP's
`\kernel.bin` (the UEFI loader reads the FAT copy; the BIOS copy at LBA 128 is
overlapped by a >960 KiB kernel), writes the kernel after the FerrumFS tail
(LBA 3280896), and reserves a 64 MiB slot.  It does **not** use
`tests/net/fix_layout.py`, whose header still carries the old 1 MiB load
address.  `--extra HOST:GUEST` injects one test file; `--keep-fs` keeps the
intermediate FerrumFS image.

The image carries these guest paths:

```
/disk/firefox/**                 pinned Mozilla bundle
/disk/lib/**                     89 host libraries from ldd libxul.so
/disk/lib64/ld-linux-x86-64.so.2
/disk/firefox-profile/           profiles.ini + writable default/ profile
/disk/firefox-test.html          local three-color render test page
/disk/fonts/DejaVuSans.ttf       optional host font (recorded in build log)
/disk/etc/fonts.conf             fontconfig dirs + /tmp/fc-cache
```

`stage/profile` contains only `prefs.js`, `user.js`, `profiles.ini` and empty
cache/storage directories.  NSS `cert9.db`, `key4.db` and `pkcs11.txt` are
created by Firefox/NSS at runtime if FerrumFS semantics allow it; the harness
reports whether that happened.  No certificate store is faked.

Current measured status (2026-11-23, main `1f20415e`): `firefox-bin --version`
passes on BIOS with virtio-blk+FFS2 and passed on `c00ffc7d` with ATA/FFS1 on
BIOS+UEFI; the final ATA/FFS1 version path can stall in `ata::Ata::wait_drq`.
Headless reaches GLib/GTK but then blocks in a polled block completion
(`ata::wait_drq` or `virtio::Transport::wait_used`), so no current PNG/page is
produced; the profile is written but NSS creates no cert9.db/key4.db/
pkcs11.txt.  Exact monitor RIP/status, IDE trace sector and
the historical A23 PASS are in `tests/firefox/evidence-2026-11-23.txt` and
`docs/FIREFOX.md`.

`patch_kernel.py` updates only the kernel payload in an existing image; it can
grow the loader sector count inside the reserved tail.  `fetch.sh`,
`stage-libs.py`, `stage-profile.py` and `make_image.py` are deterministic and
repeatable.  See `tests/firefox/README.md`, `docs/FIREFOX.md` and
`docs/FIREFOX_PROFILE.md` for stages, profile layout and measured blockers.
