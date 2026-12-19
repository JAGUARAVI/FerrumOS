# Firefox bundle tooling

Scripts for running the real Mozilla Firefox Linux x86_64 build on FerrumOS.
The tarball and extracted 331 MiB bundle are **not committed**.

The image is an FFS2 volume (`build/firefox-ffs2.img`), injected with
`hostfs --put-list`.  Historical `ATA/FFS1` run labels refer to the retired
FerrumFS1 image format and are not a supported configuration.

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH

# 1. pinned Firefox 160.0.1 (SHA-256 in fetch.sh), extracted under cache/
compat/firefox/fetch.sh

# 2. host shared-library closure of libxul.so, flat under stage/lib/, plus
#    stage/manifest.json (tarball/bundle/library sizes and SHA-256 values)
python3 compat/firefox/stage-libs.py
#    path-free host record: compat/firefox/closure-ubuntu2404-160.0.1.json

# 3. real empty-password NSS SQL store + host CA bundle under stage/profile/
#    (host certutil/modutil; falls back to text-only only with a warning)
python3 compat/firefox/stage-profile.py

# 3b. pinned FFmpeg 7.1 DSOs under stage/ffmpeg/ (real decoders: PCM/MP3/
#     FLAC/Vorbis/Opus plus H.264/AAC/VP8/VP9/AV1; required by window images)
compat/firefox/build-libavcodec.sh

# 4. 2 GiB sparse hybrid image: 64 MiB ESP + 1.5 GiB FFS2, kernel after
#    the FS tail, bundle + libs + profile + local test page
make kernel bios esp
python3 compat/firefox/make_image.py

# 5. one-command gate (fails fast if the cache is absent; BIOS + UEFI serial)
make test-firefox
```

`make_image.py` verifies the 16 MiB load address, refreshes the ESP's
`\kernel.bin` (the UEFI loader reads the FAT copy; the BIOS copy at LBA 128 is
overlapped by a >960 KiB kernel), writes the kernel after the FFS2 tail
(LBA 3280896), and reserves a 64 MiB slot.  It does **not** use
`tests/net/fix_layout.py`, whose header still carries the old 1 MiB load
address.  `--extra HOST:GUEST` injects one test file; `--keep-fs` keeps the
intermediate FFS2 image.

The image carries these guest paths:

```
/disk/firefox/**                 pinned Mozilla bundle
/disk/lib/**                     89 host libraries from ldd libxul.so
/disk/lib64/ld-linux-x86-64.so.2
/disk/firefox-profile/           profiles.ini + writable default/ profile
/disk/firefox-test.html          local three-color render test page
/disk/fonts/*.ttf                DejaVu/Noto/Droid collection
/disk/fonts/licenses/            per-family licenses
/disk/etc/fonts.conf             fontconfig dirs + aliases
```

`stage/profile` contains `prefs.js`, `user.js`, `profiles.ini`, empty
cache/storage directories and a real NSS SQL store: `cert9.db`, `key4.db`,
`pkcs11.txt`, `ca-bundle.crt` and `nss-policy.json`.  The DB is generated with
host `certutil -N --empty-password`; 120 host CA roots are imported with the
explicit `C,,` TLS-server trust policy.  `make_image.py` requires those files
by default (`--allow-no-nss` accepts a text-only fallback).  The harness never
fakes a certificate store and reports whether the extracted DB is still
queryable.

Current measured status (2026-11-23, main `70a0e539` + Firefox harness
`7fe27aa4`): `firefox-bin --version` passes on BIOS with virtio-blk+FFS2 and
passed on `c00ffc7d` with ATA/FFS1 on BIOS+UEFI; the final ATA/FFS1 version
path can stall in `ata::Ata::wait_drq`.  Headless reaches GLib/GTK but then
blocks in a polled block completion (`ata::wait_drq` or
`virtio::Transport::wait_used`), so no current guest PNG/page is produced.
The seeded NSS DB is real: host Firefox opens it, writes it, keeps 120 roots
readable and produces a 1366x768 about:blank PNG.  Guest NSS open is blocked
with the guest render.  Exact monitor RIP/status, IDE trace sector, NSS hashes
and the historical A23 PASS are in `tests/firefox/evidence-2026-11-23.txt`,
`tests/firefox/evidence-2026-11-23-nss.txt` and `docs/COMPAT.md`.

`patch_kernel.py` updates only the kernel payload in an existing image; it can
grow the loader sector count inside the reserved tail.  `fetch.sh`,
`stage-libs.py`, `stage-profile.py` and `make_image.py` are deterministic and
repeatable.  See `tests/firefox/README.md`, `docs/COMPAT.md` and
`docs/COMPAT.md` for stages, profile layout and measured blockers.
