# Firefox network window gate: harness evidence (2026-11-28)

This directory records the first three-stage `window-net` rerun after the QEMU
session capture fix.  It is a **red gate**: the harness is now provably
connected and reading the guest, but the guest resets during the first network
page load.  The JSON/logs are kept so the blocker is not mistaken for a missing
socket or a harness path error.

## Inputs

* kernel `build/kernel.bin`: `623b6c9e537c8b3776b3cb7b923e27e39ffc745a9eaae3555098e5ac681a7788`
  (13,004,488 bytes; built on the KVM host from `kernel/src` with the
  `mmap`/seccomp serialization changes)
* image `build/firefox-window-net-bios.img`:
  `b37dfe51e38dfda828011f0fc86940c74ee3b76ae8d9d3177da7fe6535a5e19c` (2 GiB sparse; CA-bearing disposable profile)
* test CA `build/firefox-net-certs/ca.pem`:
  `2bfb69f20d78baf99400fd22eca85fb838e685b68d65230069f221df497c9a43`, subject `CN=FerrumOS Window Net Test CA`
* server certificate SAN: `IP:10.0.2.2,DNS:firefox.test`
* QEMU: `-M q35 -enable-kvm -cpu host -m 2048 -smp 1`, virtio-gpu,
  virtio-tablet, virtio-net (`user,model=virtio-net-pci`), IDE disk,
  `-snapshot`

## Command

```sh
cd /tmp/ferrum-mmapfix-jag/repo
TMPDIR=/tmp FERRUM_FIREFOX_ACCEL=kvm FERRUM_FIREFOX_MEMORY=2048 \
FERRUM_FIREFOX_SNAPSHOT=1 FERRUM_FIREFOX_PAGE_SETTLE=60 \
FERRUM_FIREFOX_QEMU_DEBUG=1 FERRUM_FIREFOX_KEEP_QEMU_DIR=1 \
PATH="$PWD/tools/qemu-slots:$PATH" QEMU_SLOTS=1 \
python3 -u tests/firefox/firefox_test.py --mode bios --stage window-net \
  --timeout 300 --net-image build/firefox-window-net-bios.img \
  --skip-image-build
```

The run boots three separate QEMU guests:

1. `http` at `http://10.0.2.2:<http>/window-net.html`
2. `redirect` at `http://10.0.2.2:<http>/redirect` -> `https://10.0.2.2:<https>/window-net.html`
3. `tls-fail` at `https://10.0.2.2:<bad>/window-net.html`

## Result

All three stages fail with the same harness-visible event:

```
RuntimeError: QEMU exited with status 0 while waiting for b'(?!)'
```

The new `report["qemu"]` block in each JSON records the exact session:

```
cmd:            the full qemu command (same Qemu class as window-page)
serial:         /tmp/ferrum-firefox-<run>/serial.sock
serial_exists:  false   (only after QEMU exited)
monitor_exists: false
qmp_exists:     false
exit_status:    0
qmp_status:     query-status failed: [Errno 32] Broken pipe
log:            qemu-system-x86_64: -serial unix:...,server=on,wait=on: info:
                QEMU waiting for connection ...
```

`serial_excerpt_tail` is **not empty**: it contains the full guest boot,
`WAYLAND-READY`, the `linux-spawn ... moz-launch` command, the Firefox
`MOZ-LAUNCH-*` markers, the compositor binds, and the last child
`build_stack enter/exit`.  The serial and QMP sockets therefore existed while
QEMU was alive; they disappear only after QEMU exits.  The QEMU monitor is
unavailable because the guest has already reset, not because the harness
connected to the wrong path.

`qemu-int.log` (kept from a run with `-d int,cpu_reset,guest_errors`) contains
only `CPU Reset (CPU 0)` entries and the power-on register state, with no
logged exception.  The guest is resetting itself (a triple fault or a kernel
reboot path) after the child's `build_stack exit`, before any HTTP or TLS
request reaches the host.

The host fixture server log (`server.jsonl`) contains only the `ready` event:
no HTTP GET, no 302, no trusted HTTPS GET and no failed TLS handshake.

## What the harness fix changed

* `window-net` now runs three stages (HTTP, redirect+trusted HTTPS, untrusted
  TLS) and uses the same `Qemu` class as `window-page`.
* `Qemu` records its command, serial/monitor/QMP paths, exit status and QMP
  status in every stage report; `read_until` fails immediately when QEMU exits
  instead of sleeping to the harness timeout.
* The diagnostic `QEMU_REAL` wrapper is not used for the gate rerun.
* `FERRUM_FIREFOX_SNAPSHOT=1` uses QEMU's temporary overlay when the host has
  no room for a second sparse image; the image hash and pixel/title/sandbox
  checks are unchanged.
* The CA is imported into the disposable profile with `certutil -A -t "C,,"`;
  verification is never disabled.

## Blocker / next step

The failure is now attributable to the guest, not the harness: the first
network page load resets the guest after Firefox starts a child process.  The
next diagnostic is a raw serial panic dump (or a QEMU run without `-no-reboot`
and with `-d int`) to capture the reset reason.  The same guest with
`-nic none` reaches the content process and the local page title, so the reset
is specific to the network load/child startup path.  No network page, TLS
trust, TLS-failure page or plaintext-fallback claim is made from this
directory.
