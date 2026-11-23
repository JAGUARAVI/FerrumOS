# Read-only `/sys` compatibility layer (M1)

FerrumOS Linux tasks resolve a bounded, synthetic, **read-only** sysfs without
mounting a filesystem or creating VFS nodes.  `kernel/src/sysfs.rs` resolves a
path to an entry; `kernel/src/linux.rs` stores that entry in an
`fdtable::OpenFile` (`pipe` = entry class, `node` = object index) and generates
every byte from live kernel state on `read(2)`.  Unknown `/sys` paths return
`ENOENT`, so a failed lookup never leaves stale data behind.

This is a discovery layer for Linux software, not a general sysfs.  It is not
udev, has no writable attributes, no `uevent` trigger, no netlink hotplug
notifications and no `/sys` mount in the native VFS.  Native FerrumOS userland
continues to use `int 0x80`; only Linux tasks (`syscall`/`sysret`,
`Task.abi == 1`) reach this layer.

## Path matrix

| Path | Kind | Live source / behaviour |
|---|---|---|
| `/sys` | directory | `block`, `class`, `dev`, `devices`, `kernel` |
| `/sys/kernel/osrelease` | regular, read | `6.1.0-ferrum\n` (the compatibility release string) |
| `/sys/class/net` | directory | live interfaces: `lo`, plus `eth0` when a NIC is present |
| `/sys/class/net/<iface>` | symlink to `../../devices/virtual/net/<iface>` | follows to a directory; `O_NOFOLLOW` returns `ELOOP` |
| `/sys/class/net/<iface>/address` | regular, read | 48-bit MAC, lower-case colon form; `00:00:00:00:00:00` for `lo` |
| `/sys/class/net/<iface>/operstate` | regular, read | `up` when the NIC link is up, `down` otherwise; `lo` is `unknown` |
| `/sys/class/net/<iface>/ifindex` | regular, read | `1` for `eth0`, `2` for `lo` (same values as the netlink link dump) |
| `/sys/class/net/<iface>/type` | regular, read | `1` (ARPHRD_ETHER) or `772` (ARPHRD_LOOPBACK) |
| `/sys/class/net/<iface>/mtu` | regular, read | `1500` for `eth0`, `65536` for `lo` |
| `/sys/class/net/<iface>/uevent` | regular, read | `INTERFACE=...`, `IFINDEX=...` |
| `/sys/class/drm` | directory | present only when the virtio-gpu KMS driver exposed `card0` |
| `/sys/class/drm/card0` | symlink to `../../devices/virtual/drm/card0` | follows to a directory |
| `/sys/class/drm/card0/dev` | regular, read | `226:0` (matches `/dev/dri/card0`) |
| `/sys/class/drm/card0/uevent` | regular, read | `MAJOR=226`, `MINOR=0`, `DEVNAME=dri/card0`, `DEVTYPE=drm_minor` |
| `/sys/class/drm/card0/card0-Virtual-1` | directory | the driver's built-in connector |
| `/sys/class/drm/card0/card0-Virtual-1/status` | regular, read | `connected` |
| `/sys/block` | directory | every live block device registered with the block layer |
| `/sys/block/<dev>` | symlink to `../devices/virtual/block/<dev>` | follows to a directory |
| `/sys/block/<dev>/size` | regular, read | device capacity in 512-byte units, independent of the logical sector size |
| `/sys/block/<dev>/dev` | regular, read | synthetic `240:<index>` (see below) |
| `/sys/block/<dev>/ro` | regular, read | `1` when the driver marked the device read-only, else `0` |
| `/sys/block/<dev>/uevent` | regular, read | `MAJOR=240`, `MINOR=<index>`, `DEVNAME=<dev>`, `DEVTYPE=disk` |
| `/sys/dev/char` | directory | visible devtmpfs character nodes as `MAJOR:MINOR` symlinks |
| `/sys/dev/char/<maj>:<min>` | symlink to `../../devices/virtual/char/<name>` | follows to a directory |
| `/sys/dev/char/<maj>:<min>/{dev,uevent}` | regular, read | `MAJOR:MINOR`, `DEVNAME=...` (input/eventN, dri/card0, pts/ptmx prefixes preserved) |
| `/sys/dev/block` | directory | block devices as `240:<index>` symlinks |
| `/sys/dev/block/240:<index>` | symlink to `../../devices/virtual/block/<dev>` | follows to a directory |
| `/sys/dev/block/240:<index>/{size,dev,ro,uevent}` | regular, read | same attributes as `/sys/block/<dev>/*` |
| `/sys/devices/virtual` | directory | `block`, `char`, `drm` (when present), `net` |
| `/sys/devices/virtual/net/<iface>/...` | directories/files | same attributes as the class alias |
| `/sys/devices/virtual/block/<dev>/...` | directories/files | same attributes as the block alias |
| `/sys/devices/virtual/drm/card0/...` | directories/files | same attributes as the DRM alias |
| `/sys/devices/virtual/char/<name>/...` | directories/files | `dev`, `uevent` for visible devtmpfs nodes |
| anything else under `/sys` | — | `ENOENT` |

Device membership is live: `eth0` appears only when `net::present()`, `card0`
and its connector only when `drm::present()`, evdev/DRM/audio character nodes
only when the corresponding driver is present, and block devices only while
the block layer reports them as used.  No device is fabricated from a static
list that the driver does not back.

## Open, stat and error semantics

* Opens are read-only.  `O_WRONLY`, `O_RDWR`, `O_CREAT`, `O_EXCL` and
  `O_TRUNC` return `EACCES`.
* `O_DIRECTORY` on an attribute file returns `ENOTDIR`.  Opening a directory
  symlink normally follows it; `O_NOFOLLOW` returns `ELOOP`.
* Attributes are `0444`, directories are `0555`, links are `0777`, owner
  `root:root` (uid/gid 0), with zero timestamps.  `access(W_OK)` and
  `access(X_OK)` on a file return `EACCES`; `X_OK` on a directory succeeds.
* `stat`/`fstatat` follow directory symlinks; `lstat`/`AT_SYMLINK_NOFOLLOW`
  and `statx(..., AT_SYMLINK_NOFOLLOW, ...)` report a symlink whose `st_size`
  is the target length.  `readlink` on a non-link returns `EINVAL`.
* Attribute files report `st_size = 4096`, like Linux kernfs attributes.
  The generated stream is usually much shorter.  `lseek(SEEK_END)` therefore
  returns 4096, `SEEK_SET`/`SEEK_CUR` are real offsets, and a read at or past
  the generated end returns 0.  Directory offsets are the `getdents64`
  cookie.
* `read(2)` on a directory returns `EISDIR`; `getdents64` on a file returns
  `ENOTDIR`.  Unknown paths return `ENOENT` from `open`, `stat`, `lstat`,
  `access` and `readlink`, and do not fall through to the native VFS.
* One generation is bounded to 4 KiB, paths are bounded to 256 bytes, and no
  heap object, `Vec` or per-open buffer is allocated.  Short reads and
  truncated formatting are normal.

## Block device numbering

FerrumOS has no Linux block major/minor registry.  `/sys/block/<dev>/dev` and
`/sys/dev/block` use the locally administered major **240** with the block
layer's stable device index as the minor.  This keeps `dev`, `uevent` and
`/sys/dev/block` self-consistent and gives udev-style discovery a unique key;
it does not claim Linux driver numbers (`8:*` SCSI, `254:*` virtio-blk,
`259:*` NVMe).  There are no block device nodes in `/dev` yet, so sysfs is
discovery data, not a node-creation contract.

## Data sources and safety

| Data | Source |
|---|---|
| interfaces, MAC, link state | `net::present()`, `net::netinfo()` |
| block devices, capacity, read-only flag | `block::device_count()`, `block::device()`, `block::find_device()` |
| DRM card presence | `drm::present()` |
| character-device names and rdevs | `devfs::info()` plus the same driver-presence gates used by `devfs::populate()` |
| evdev/audio presence | `evdev::present()`, `hda::present()` |

The syscall path never formats kernel pointers, physical addresses or
page-table contents.  Interface and device names are copied into fixed
stack buffers; attribute lines go through a 256-byte formatter.

## Limits and explicit gaps

* Read-only discovery only: no writable attributes, no `store` handlers, no
  `uevent` trigger, and no `poll`-based sysfs notifications.
* No `udev` daemon integration: no `NETLINK_KOBJECT_UEVENT`, no hotplug
  event stream, no `/run/udev` database and no automatic `/dev` node
  creation for block devices.
* No partitions under `/sys/block/<dev>/<partN>`, no `/sys/class/block`
  aliases, no `/sys/class/tty`, `/sys/class/input`, `/sys/class/misc`,
  `/sys/bus`, `/sys/module`, `/sys/firmware`, `/sys/fs`, `/sys/power` or
  `/sys/kernel` files other than `osrelease`.
* No PCI/platform device tree: every device is presented under
  `/sys/devices/virtual`, not under a bus hierarchy.  Symlink traversal is
  limited to the explicit class/dev aliases; arbitrary sysfs symlink chains
  are not resolved.
* No generic `..`/`.` component normalization: paths are matched exactly after
  trimming trailing slashes.  Use canonical absolute paths.
* No mounted sysfs, no `statfs`/`fstatfs` filesystem identity, no `chdir`
  into `/sys` through the native VFS, no mount namespaces for `/sys`, and no
  permission/group policy beyond read-only root-owned entries.
* The DRM surface is a single built-in `Virtual-1` connector status.  EDID,
  modes, `enabled`, `dpms`, per-CRTC state and GPU render nodes are absent.
* Network attributes are limited to `address`, `operstate`, `ifindex`, `type`,
  `mtu` and `uevent`; statistics, carrier counters, duplex/speed and IPv4/IPv6
  address files are absent.
* `osrelease` is a compatibility string naming FerrumOS; it is not evidence
  that this is a Linux kernel.

## Reproduce

`tests/linux/sysfs_probe.c` is built as a static glibc binary, injected by
`tests/linux/abi_test.py` and run by `make test-linux` as
`linux /disk/bin/sysfsprobe`.  It prints `SYSFS-OK` plus per-area markers.
The QEMU test bench used by `make test-linux` attaches an e1000 user-mode
NIC, so `lo` and `eth0` are both exercised.  There is no virtio-gpu device, so
the probe prints `SYSFS-DRM-SKIP`; the DRM attribute code path is live when a
card0 exists, but the standard serial target does not exercise it.
