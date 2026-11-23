# NETLINK_ROUTE M1

Status: **bounded read-only `NETLINK_ROUTE` dumps implemented and tested** for
`RTM_GETLINK`, `RTM_GETADDR` and `RTM_GETROUTE`.  This is a discovery
milestone, not a netlink configuration interface.  It is exposed through the
Linux ABI only; the native ABI has no netlink syscall.

## Socket surface

- `socket(AF_NETLINK, SOCK_RAW|SOCK_DGRAM, NETLINK_ROUTE)` creates a netlink
  socket.  `SOCK_RAW` reports `SO_TYPE=SOCK_RAW`; both types behave as
  datagram request/reply sockets here.
- `bind(sockaddr_nl)` accepts `nl_pid=0` (keep the kernel-assigned port ID) and
  `nl_groups=0`.  A non-zero requested PID is accepted when unique and returns
  `EADDRINUSE` otherwise.  Non-zero multicast groups return `EINVAL`.
- The kernel-assigned PID starts at `0x40000000 | (slot+1)` and is unique
  across the bounded socket table.
- `getsockname` returns a 12-byte `sockaddr_nl` with the bound PID.
  `getpeername` returns `ENOTCONN`; `connect` is not implemented.
- `sendto`/`write` accept one request datagram (up to 8 KiB) and queue one
  bounded reply datagram (up to 4 KiB) on the same socket.  `recv`/`recvfrom`
  read it; `recvfrom` reports kernel PID 0.  A request batch may contain up to
  eight messages; all replies are placed in one datagram.
- `SO_DOMAIN=AF_NETLINK`, `SO_TYPE=SOCK_RAW|SOCK_DGRAM`, and `SO_RCVBUF` is
  reported as 8192 (the fixed socket RX ring).
- `sendmsg`/`recvmsg` are **not** wired to netlink in this milestone; the
  probe uses `sendto`/`recvfrom`.  This is why a dynamically linked host
  `iproute2` binary was not staged: it needs libmnl/libbpf/libcap/libelf/zstd
  and libc, whereas the guest probe speaks the wire format directly.

## Message handling

Request parsing and reply construction are in `kernel/src/net.rs`:

- `nlmsghdr` length, type, flags, sequence and PID are native-endian.  Every
  reply echoes the request sequence and reports the requesting socket PID.
- `nlmsg_len` must be at least 16 and inside the request datagram; the next
  message is found with 4-byte `NLMSG_ALIGN`.  Attribute walks use
  `RTA_ALIGN`/`NLA_ALIGN` and reject a zero or overrunning length instead of
  reading past the datagram.
- `NLM_F_DUMP` is `NLM_F_ROOT|NLM_F_MATCH`.  Dump replies are `RTM_NEWLINK`,
  `RTM_NEWADDR` or `RTM_NEWROUTE` messages with `NLM_F_MULTI`, terminated by
  `NLMSG_DONE` (payload `int 0`).  Linux does not send a separate ACK for a
  dump; this implementation matches that and returns `NLMSG_DONE`.
- `NLM_F_ACK` on a non-dump request queues a zero `NLMSG_ERROR` after the
  result.  Unknown types, malformed lengths and unsupported requests return
  `NLMSG_ERROR` with `-EOPNOTSUPP`/`-EINVAL`.
- Replies are capped at 4096 bytes so one datagram always fits the existing
  `SOCK_RX` ring.  The fixed topology (two links, five addresses, seven
  routes) is far below that bound; if a future topology exceeds it the dump
  ends before overflow rather than splitting a message.

## What is dumped

Link indices are fixed: **eth0 = 1**, **lo = 2**.

`RTM_GETLINK` (`ifinfomsg`):
- eth0: `ARPHRD_ETHER`, MTU 1500, `IFF_UP|IFF_BROADCAST` plus `IFF_RUNNING`
  when the link is up, `IFLA_ADDRESS` with the NIC MAC, `IFLA_IFNAME`,
  `IFLA_MTU`, `IFLA_OPERSTATE`.
- lo: `ARPHRD_LOOPBACK`, MTU 65536, `IFF_UP|IFF_LOOPBACK|IFF_RUNNING`,
  `IFLA_IFNAME`, `IFLA_MTU`, `IFLA_OPERSTATE`.
- `RTM_GETLINK` without `NLM_F_DUMP` returns one link for `ifi_index` 1 or 2
  and `ENODEV` otherwise.

`RTM_GETADDR` (`ifaddrmsg`):
- `10.0.2.15/24` on eth0, scope universe, `IFA_ADDRESS`, `IFA_LOCAL`,
  `IFA_BROADCAST=10.0.2.255`, `IFA_LABEL="eth0"`, `IFA_FLAGS=0`.
- `fe80::<EUI-64>/64` on eth0, scope link, from the NIC MAC.
- the SLAAC `fec0::<EUI-64>/64` on eth0, scope universe, with
  `IFA_CACHEINFO` preferred/valid lifetimes from the Router Advertisement.
- `127.0.0.1/8` on lo, scope host.
- `::1/128` on lo, scope host.
- Only committed addresses are emitted; a tentative SLAAC address or one that
  failed DAD is not reported.  `IFA_CACHEINFO` values are `0xffffffff`
  (infinite) where the stack has no finite lifetime.

`RTM_GETROUTE` (`rtmsg`, table `RT_TABLE_MAIN=254`):
- IPv4 connected `10.0.2.0/24 dev eth0 proto kernel scope link src 10.0.2.15`.
- IPv4 default `via 10.0.2.2 dev eth0 proto boot`.
- `127.0.0.0/8 dev lo proto kernel scope host type local`.
- IPv6 `fe80::/64 dev eth0 proto kernel scope link src <link-local>`.
- IPv6 `<SLAAC prefix>/64 dev eth0 proto ra scope universe src <global>`
  only when a committed global address exists.
- IPv6 default `via fe80::2 dev eth0 proto ra` only while the router
  lifetime is valid and a global source exists.
- `::1/128 dev lo proto kernel scope host type local`.
- There is no fake route for an unconfigured family: without an IPv6 router,
  the IPv6 default route and SLAAC prefix route are simply absent.

Attributes emitted: `IFLA_ADDRESS`, `IFLA_IFNAME`, `IFLA_MTU`,
`IFLA_OPERSTATE`, `IFA_ADDRESS`, `IFA_LOCAL`, `IFA_LABEL`, `IFA_BROADCAST`,
`IFA_CACHEINFO`, `IFA_FLAGS`, `RTA_DST`, `RTA_GATEWAY`, `RTA_OIF`,
`RTA_PREFSRC`.

## Evidence

`make test-ipv6` now builds `tests/net/netlink_probe.c` (static glibc), injects
`/bin/netlinkprobe`, and runs it over the Linux ABI in the same QEMU/e1000
guest that proves SLAAC/NDP.  The probe validates the actual replies:

```
NETLINK-PROBE-OK socket-af-netlink-route
NETLINK-PROBE-OK bind
NETLINK-PROBE-OK getsockname-pid
NETLINK-PROBE-OK link-eth0
NETLINK-PROBE-OK link-lo
NETLINK-PROBE-OK addr-ipv4
NETLINK-PROBE-OK addr-ipv6-linklocal
NETLINK-PROBE-OK addr-ipv6-slaac
NETLINK-PROBE-OK addr-linklocal-eui64-from-mac
NETLINK-PROBE-OK route-ipv4-default
NETLINK-PROBE-OK route-ipv4-connected
NETLINK-PROBE-OK route-ipv6-default
NETLINK-PROBE-OK route-ipv6-slaac-prefix
NETLINK-PROBE-OK route-ipv6-linklocal-prefix
NETLINK-PROBE-OK route-loopback-v4
NETLINK-PROBE-OK route-loopback-v6
NETLINK-PROBE-OK ack-nondump-getlink
NETLINK-PROBE-OK error-unsupported-eopnotsupp
NETLINK-PROBE-OK error-short-header-einval
NETLINK-GUEST-OK failures=0
```

It independently checks that the SLAAC IID equals the link-local IID and that
the link-local IID is the modified EUI-64 of the MAC from `RTM_GETLINK`, so a
hard-coded address cannot pass.  It also checks every reply's sequence/PID,
4-byte alignment, `NLMSG_DONE` terminator, and that a short `nlmsg_len`
produces `-EINVAL` rather than an out-of-bounds read.

## Explicit non-claims

Not implemented:

- `RTM_NEWLINK`/`NEWADDR`/`NEWROUTE`, `DEL*`, `SET*` configuration; this is
  read-only discovery
- `RTM_GETNEIGH`, `RTM_GETRULE`, `RTM_GETQDISC`, `RTM_GETTCLASS`,
  `RTM_GETLINK` stats (`IFLA_STATS64`/`RTM_GETSTATS`), VF, bridge, MPLS,
  SR-IOV, nexthop objects or extended attributes
- route attributes other than the flat set above (metrics, multipath,
  realms, mark, uid, table IDs above 255, nexthop IDs)
- multicast netlink groups, `NETLINK_ADD_MEMBERSHIP`, and
  `NETLINK_KOBJECT_UEVENT`/udev
- `NETLINK_SOCK_DIAG`, `NETLINK_NETFILTER`, generic netlink or
  `NETLINK_AUDIT`
- `sendmsg`/`recvmsg`, `MSG_PEEK`, `MSG_TRUNC` and multi-datagram receive
  semantics; one request/reply datagram at a time is supported
- a real `iproute2` userland; only the raw static probe is staged
- namespace-aware tables, multiple interfaces, interface rename/MTU changes,
  or hotplug notifications
