# Firefox profile, NSS and writable-storage path

Status: **M1 profile harness with a real, writable NSS SQL store**.  The real
Firefox binary starts through FerrumOS's Linux ABI and gets a writable FerrumFS
profile.  The profile now contains a host-generated empty-password softokn
database and the host CA bundle; it is not a stub.  Guest headless startup
still blocks in the kernel's polled storage path before rendering, so this
document does not claim that guest Firefox has opened the DB or that a page
rendered.  Firefox and Zen remain unsupported.

## Layout

`compat/firefox/stage-profile.py` generates this tree:

```
compat/firefox/stage/profile/
  profiles.ini                 [Profile0] path=/disk/firefox-profile/default
  default/prefs.js             ordinary Firefox prefs
  default/user.js              deterministic M1 overrides
  default/cert9.db             NSS SQL certificate store (host certutil)
  default/key4.db              NSS SQL key store (host certutil)
  default/pkcs11.txt           NSS internal-module/token policy
  default/ca-bundle.crt        host CA bundle copied verbatim
  default/nss-policy.json      source, SHA-256, trust flags, root count
  default/cache2/entries/.keep
  default/startupCache/.keep
  default/storage/{default,temporary}/.keep
  default/{chrome,extensions,datareporting,crashes,minidumps,
           sessionstore-backups,saved-telemetry-pings,features}/.keep
  default/ferrum-profile.json  marker (nss=seeded/absent)
```

The `.keep` files exist because `hostfs --put` creates parent directories but
has no standalone `mkdir` command; Firefox ignores them.  Guest destination
and invocation:

```
/disk/firefox-profile/profiles.ini
/disk/firefox-profile/default/
linux /disk/firefox/firefox-bin --headless --no-remote \
      --profile /disk/firefox-profile/default --screenshot /disk/ff-*.png URL
```

The kernel's Firefox environment is fixed to `HOME=/tmp` and
`XDG_RUNTIME_DIR=/tmp`; the explicit `--profile` path makes the persistent
FerrumFS profile authoritative instead of relying on `$HOME`.  `/disk` is the
writable partition in the disposable image.  Each harness run copies the image
sparsely before boot, so profile writes never leak between BIOS and UEFI runs.

## How the NSS store is made

`stage-profile.py` requires the host NSS tools (`certutil`, and `modutil` for
the version record) and does the following:

1. `certutil -N -d sql:<default> --empty-password` creates `cert9.db`,
   `key4.db` and `pkcs11.txt` in NSS's real SQLite format.
2. Every unique root from `/usr/share/ca-certificates/mozilla` (the same roots
   as `/etc/ssl/certs/ca-certificates.crt`) is imported with
   `certutil -A -n 'Ferrum CA: <name>' -t C,,`.
   `C,,` means trusted CA for TLS server authentication only; it grants no
   S/MIME or JAR signing trust.
3. The host CA bundle is copied verbatim to `ca-bundle.crt`.
4. `nss-policy.json` records the NSS version, CA source and SHA-256, root
   count, per-file SHA-256 and any import failure.
5. Finally `pkcs11.txt`'s `configdir` is rewritten from the absolute host
   staging path to `sql:/disk/firefox-profile/default`.  This must be the last
   NSS-tool action: `certutil`/`modutil` rewrite the absolute path on every
   invocation.  The SQLite files themselves are independent of that field;
   `certutil -L -d sql:<dir>` still reads the DB before the path rewrite.

If the host lacks NSS tools, the script prints a warning, leaves `nss=absent`
in `ferrum-profile.json`, and `make_image.py` refuses the profile unless
`--allow-no-nss` is passed.  A text-only fallback can never be reported as a
seeded trust store.

## Measured result

### NSS store (host tooling)

Generated on the browser3 tree with NSS 3.98:

| file | bytes |
|------|------:|
| `cert9.db` | 335,872 |
| `key4.db` | 217,088 |
| `pkcs11.txt` | ~468 |
| `ca-bundle.crt` | 180,744 |
| `nss-policy.json` | ~1,100 |

`certutil -L -d sql:compat/firefox/stage/profile/default` lists 120
`Ferrum CA: … C,,` roots.  `pkcs11.txt` contains
`parameters=configdir='sql:/disk/firefox-profile/default'` and the normal
`NSS=Flags=internal,critical …` policy line.

### Firefox opens the store (host Linux proof)

The same pinned `firefox-bin` run on host Linux against a copy of the staged
profile (`configdir` rewritten to the host copy) exits 0, writes
`build/firefox-host-nss.png` (1366x768 RGBA, 5763 bytes; white about:blank),
changes the `cert9.db` SHA-256 from the staged input and remains queryable with
120 roots.  This is **host Linux** evidence that the generated DB is one real
Firefox opens, initializes and writes; it is not a FerrumOS guest-open claim.
The harness records it as `host: Firefox opens seeded NSS DB` and also extracts
the guest profile after QEMU stops, queries the extracted SQL store with
`certutil`, and reports whether the root count still matches.

### Guest startup (unchanged storage blocker)

The guest run still reaches `*** You are running in headless mode.`, GLib/GTK,
`gfxtest` and content-process creation, then blocks in a polled block
completion (`ata::Ata::wait_drq`, `virtio::Transport::wait_used`, or
`ahci::Port::issue`).  No current guest PNG/page is produced, so NSS open by
the guest Firefox is not demonstrated.  The profile is nevertheless staged on
the writable FerrumFS partition and the SQLite bytes survive image injection.
Measured on the browser3 image (`--stage nss --timeout 60`):

```
PASS host: Firefox opens seeded NSS DB: host Firefox exit 0, NSS DB written,
     120 roots readable, blank PNG
PASS bios: boot: shell prompt
BLOCKED bios: Firefox startup with seeded NSS profile: BLOCKED before shell
     return (storage/render); profile/NSS evidence extracted after QEMU stop
PASS bios: NSS DB queryable after guest run: 120 trusted CA roots (C,,)
     readable
BLOCKED bios: headless nss screenshot: guest did not write ff-nss.png
RESULT: PASS
```

The `RESULT: PASS` line is for the *NSS store stage only*: host Firefox opened
and wrote the DB, and the guest-side copy remained a valid 120-root SQL store.
It is not a guest page-render or guest-NSS-open PASS.  Exact monitor
RIP/status and the IDE trace are in `tests/firefox/evidence-2026-11-23.txt`;
the new NSS proof is in `tests/firefox/evidence-2026-11-23-nss.txt`.

## Prefs worth noting

* `browser.cache.disk.enable=false` and `offline.enable=false`: the test does
  not stress the small inode budget with a browsing cache.  Cache directories
  still exist so Firefox's probes exercise writable storage.
* `security.OCSP.enabled=0`: deterministic test policy; no live OCSP/CRLite
  network dependency is claimed.  `security.enterprise_roots.enabled=false`
  because the roots are already in the seeded NSS DB, not imported from the OS.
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
python3 tests/firefox/firefox_test.py --mode bios --stage nss
```

`--stage nss` runs the host Firefox proof, boots the guest with the seeded
profile, extracts `cert9.db`/`key4.db`/`pkcs11.txt`, and requires the extracted
SQL store to be queryable with the same root count.  A blocked guest startup is
reported as BLOCKED and does not become a page-render PASS.  The harness prints
the profile listing and writes `build/firefox-report.json` with staged and
post-run file sizes/SHA-256 values, SQLite magic, NSS root counts, PNG metrics
and classified errors.  Serial logs are `build/firefox-<mode>.log`; classified
errors are `build/firefox-errors.log`.
