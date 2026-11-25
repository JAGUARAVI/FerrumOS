# AR9271 firmware (ath9k_htc)

This directory vendors the AR9271 firmware image used by the FerrumOS
`ath9k_htc` M0 driver.  It is **not** packed into the default disk images and
is **not** loaded at boot: `usb::init` runs before `/disk` is mounted, so the
driver waits for an explicit `wifi load` after the shell starts.

## File

| Field | Value |
|---|---|
| File | `htc_9271-1.4.0.fw` |
| Size | 51,008 bytes |
| SHA-256 | `78f7d592a95b419a02fde7440f30c606fc31a871cf0ce150ced40d4857173eb0` |
| Source | `linux-firmware` `ath9k_htc/htc_9271-1.4.0.fw`, commit `3de1c437e75320c0d2f23dc990fac741f0bcc3ca` ("Add v1.4.0 firmware for ath9k_htc", 2015-03-13) |
| Upstream | <https://github.com/qca/open-ath9k-htc-firmware> release 1.4.0 |
| License | ClearBSD (BSD-3-Clause-Clear) for the Qualcomm Atheros code, plus the notices in `LICENCE.open-ath9k-htc-firmware` |

The license file is a verbatim copy of
`LICENSES/LICENCE.open-ath9k-htc-firmware` from the same `linux-firmware`
project (commit `1221848f23764faab10ff63bc5d9ea5d5b39a506`, which moved the
license into `LICENSES/`).  It contains the upstream `LICENCE.txt` and
`NOTICE.txt`, including the eCos GPLv2 linking exception and the Tensilica
MIT notice.  The image is redistributed with those notices intact; the
ClearBSD text permits binary redistribution when the copyright notice,
conditions and disclaimer accompany the distribution.

## Staging on a FerrumOS image

The driver searches, in order:

1. `/disk/lib/firmware/ath9k_htc/htc_9271-1.4.0.fw`
2. `/disk/lib/firmware/htc_9271.fw` (legacy Linux filename)
3. `/lib/firmware/ath9k_htc/htc_9271-1.4.0.fw`
4. `/lib/firmware/htc_9271.fw`

An explicit path can be passed as `wifi load /path`.  To stage the vendored
image into a writable FFS2 data image from the host:

```sh
make hostfs
cp build/ffs2.img /tmp/ffs2-wifi.img
hostfs/target/release/hostfs --image /tmp/ffs2-wifi.img \
    --mkdir /lib/firmware/ath9k_htc
hostfs/target/release/hostfs --image /tmp/ffs2-wifi.img \
    --put system/firmware/ath9k_htc/htc_9271-1.4.0.fw \
          /lib/firmware/ath9k_htc/htc_9271-1.4.0.fw
```

`hostfs` operates on a raw `build/ffs2.img`, not the partitioned hybrid disk
image.  The default image builder does not yet stage firmware.

## Hardware status

QEMU has no AR9271 USB model and this build host has no WiFi adapter, so the
firmware download and HTC/WMI handshake are implemented against the Linux
`ath9k_htc` interface but are **not** exercised end to end here.  `wifi
selftest` covers only the pure parsers and framing; it is not a firmware or
RF test.  See `docs/NETWORKING.md`.
