# Firefox profile, NSS and writable-storage path

Status: **M1 profile harness**.  The real Firefox binary starts on FerrumOS
through the Linux ABI and gets a writable FerrumFS profile.  This document
records the exact profile layout and what NSS actually did; it does not claim
that Firefox is a supported browser or that a certificate store was provided.

## Layout

`compat/firefox/stage-profile.py` generates a deterministic, text-only tree:

```
compat/firefox/stage/profile/
  profiles.ini                 [Profile0] path=/disk/firefox-profile/default
  default/prefs.js             ordinary Firefox prefs
  default/user.js              deterministic M1 overrides
  default/cache2/entries/.keep
  default/startupCache/.keep
  default/storage/{default,temporary}/.keep
  default/{chrome,extensions,datareporting,crashes,minidumps,
           sessionstore-backups,saved-telemetry-pings,features}/.keep
  default/ferrum-profile.json  marker describing the test profile
```

The `.keep` files exist because `hostfs --put` creates parent directories but
has no standalone `mkdir` command; Firefox ignores them.  No binary database,
certificate, key or token is committed or injected.

Guest destination and invocation:

```
/disk/firefox-profile/profiles.ini
/disk/firefox-profile/default/
linux /disk/firefox/firefox-bin --headless --no-remote \
      --profile /disk/firefox-profile/default --screenshot /disk/ff-*.png URL
```

The kernel's Firefox environment is fixed to `HOME=/tmp` and
`XDG_RUNTIME_DIR=/tmp`; the explicit `--profile` path makes the persistent
FerrumFS profile authoritative instead of relying on `$HOME`.  `/disk` is the
writable FerrumFS partition in the disposable image.  Each harness run copies
the image sparsely before boot, so profile writes never leak between BIOS and
UEFI runs.

## Why text prefs only

Seeding `cert9.db` or `pkcs11.txt` from the host would hide the very thing this
milestone measures: whether Firefox's bundled NSS (`libnss3.so`,
`libsoftokn3.so`, `libfreeblpriv3.so`, `libmozsqlite3.so`) can initialize its
own database through FerrumOS's POSIX file, mmap, lock and fsync ABI.  A stub
profile is therefore the honest input.  If NSS cannot create `cert9.db` /
`key4.db` / `pkcs11.txt`, the harness records that as a blocker; it never
substitutes an empty fake store.

## Measured result (2026-11-23; profile run on `c00ffc7d`, storage matrix on `1f20415e`)

The profile is generated, injected and writable. A 120 s headless
`about:blank` run wrote ordinary Firefox state to FerrumFS:

| guest path | bytes |
|------------|------:|
| `default/prefs.js` | 2,946 (staged input was 1,962; Firefox rewrote it) |
| `default/compatibility.ini` | 157 (`LastVersion=160.0.1_20261116130455/20261116130455`) |
| `default/extensions.json` | 6,971 |
| `default/cookies.sqlite` | 0 |
| `default/lock` / `.parentlock` / `.startup-incomplete` | 12 / 0 / 0 |

No `cert9.db`, `key4.db` or `pkcs11.txt` was created, and no certificate/key/
trust entry was seeded. The browser did not finish startup: it entered headless
mode and GLib/GTK, then the kernel stalled in polled ATA PIO `wait_drq`
(`kernel/src/ata.rs:479/488`, called from `read_sectors` line 306, ATA status
`0xd0`). NSS softokn was never reached far enough to initialize its database;
the zero-byte `cookies.sqlite` is consistent with that incomplete startup, not
with a working SQLite/NSS store.

The harness extracts the profile after QEMU stops and records size/SHA-256 and
SQLite magic for the known files. The same profile layout is injected on final main `1f20415e`; the ATA/FFS1
and virtio/FFS2 headless attempts both stop in kernel storage waits before a
screenshot, so NSS still does not initialize. Current report: `build/firefox-report.json`;
manual profile dump evidence: `build/firefox-bios.log` and
`tests/firefox/evidence-2026-11-23.txt`.
## Prefs worth noting

* `browser.cache.disk.enable=false` and `offline.enable=false`: the test does
  not stress a 4,096-inode FerrumFS with a browsing cache.  Cache directories
  still exist so Firefox's probes exercise writable storage.
* `gfx.webrender.software=true`, `layers.acceleration.disabled=true`: no GPU
  or EGL path is claimed.
* `media.cubeb.backend=null`: no audio device is claimed.
* `datareporting`/telemetry/safebrowsing/update services are off so a headless
  run does not depend on external network endpoints.
* The kernel's Firefox environment disables the content/GPU sandbox
  (`MOZ_DISABLE_CONTENT_SANDBOX=1`, `MOZ_DISABLE_GPU_SANDBOX=1`) and GPU
  process for this test.  That is a **security regression**, documented in
  `docs/FIREFOX.md`; it is not a production configuration.

## Checking a run

```sh
make test-firefox
# or, after staging:
python3 tests/firefox/firefox_test.py --mode bios --stage page
```

The harness prints the profile listing from the guest and extracts
`prefs.js`, `cert9.db`, `key4.db`, `pkcs11.txt`, `times.json` and
`compatibility.ini` after QEMU stops.  `build/firefox-report.json` records each
file's size, SHA-256 and whether it starts with the SQLite magic
(`SQLite format 3\0`).  Serial logs and the classified error list are
`build/firefox-<mode>.log` and `build/firefox-errors.log`.
