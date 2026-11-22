# IPv6 / dual-stack M1

Status: **implemented and tested for `::1` (loopback) only**.  This is the first
bounded IPv6 milestone, not full IPv6 Internet connectivity.  IPv4 behaviour is
unchanged and `make test-net`, `make test-net-sockets`, `make test-tcp-server`
and `make test-linux` remain the regression gates.

## What is supported

### Packet layer (`kernel/src/net.rs`)

- Ethernet `0x86dd`, IPv6 fixed header parse/build (version, traffic class,
  flow label, 16-bit payload length, next header, hop limit, 128-bit source and
  destination).
- Upper-layer length is checked against the received frame; truncation,
  impossible payload lengths and a non-6 version nibble are dropped before any
  socket state is touched.
- Next-header walk for **Hop-by-Hop (0), Destination Options (60) and Routing
  (43)** with `(Hdr Ext Len + 1) * 8` bounds; at most 8 extension headers.
- **Fragment (44)** is rejected.  So are **AH (51)**, **ESP (50)** and
  **Mobility (135)**: there is no reassembly, IPsec or mobility code, and
  treating a fragment as a whole datagram would be wrong.
- ICMPv6 (next header 58) echo request/reply with the IPv6 pseudo-header
  checksum; only types 128/129 are handled, everything else is ignored.
- UDP and TCP checksums always use the IPv6 pseudo-header
  (source 16 + destination 16 + 32-bit length + zero/next-header).  IPv6 UDP
  checksums are mandatory; a zero or invalid checksum is dropped.
- All receive paths use fixed stack buffers.  No allocation, no unbounded
  extension-header loop, and every malformed case increments `ipv6_drops`
  without delivering payload (see `ipv6selftest`).

### Loopback / dual-stack

- `::1` is the only configured local IPv6 address.  It is delivered internally
  through the same `handle_ipv6` parser as a received frame, so the loopback
  path exercises header building, pseudo-header checksums and parsing rather
  than shortcutting to socket queues.
- `ping6 ::1` sends three real ICMPv6 echo requests and prints
  `32 bytes from ::1: icmp6_seq=N hlim=64 time=... ms`.
- UDP and TCP client/server work over `::1`, including bind, ephemeral ports,
  connect, listen/accept, send/recv, sendto/recvfrom, shutdown and retransmit
  paths.  The same bounded 16-entry socket table and poll/select/epoll
  readiness code is used; v4 and v6 sockets never match each other's packets.
- Packets to any destination other than `::1` are dropped on receive, and
  non-loopback connect/sendto returns `ENETUNREACH`.  The stack does not
  fabricate a link-local address or claim external IPv6 connectivity.

### Linux socket ABI (`kernel/src/linux.rs`)

- `socket(AF_INET6, SOCK_STREAM|SOCK_DGRAM, 0|IPPROTO_TCP|IPPROTO_UDP)`.
- `struct sockaddr_in6` is 28 bytes: family (native), port (network order),
  flowinfo, 16-byte address, scope ID.  Scope ID must be zero (link-local/NDP
  not implemented); a shorter address length is `EINVAL`.
- `bind`, `connect`, `sendto`, `recvfrom`, `getsockname`, `getpeername`,
  `listen`, `accept`/`accept4`, `send`, `recv`, `shutdown` return
  `sockaddr_in6` where the socket family is `AF_INET6`.
- `SO_DOMAIN` returns `AF_INET6`; `SO_TYPE`, `SO_ACCEPTCONN`,
  `SO_REUSEADDR`/`SO_REUSEPORT` keep working.
- `IPV6_V6ONLY` reports **1**.  Setting it to 0 returns `EOPNOTSUPP`: this stack
  does not implement IPv4-mapped IPv6 addresses or dual-stack listeners.
- `SO_REUSEADDR`/`SO_REUSEPORT` are stored (duplicate binds still
  `EADDRINUSE`, as on IPv4).  Port spaces are checked per address family.
- Failure semantics:
  - bind to a non-local address (for example `2001:db8::1`): `EADDRNOTAVAIL`
  - connect to a non-local or IPv4-mapped address (`::ffff:127.0.0.1`):
    `ENETUNREACH`
  - connect to a closed `::1` port: `ECONNREFUSED`
- Native sockets (`int 0x80`, AF_INET) are untouched.  IPv6 is currently
  exposed through the Linux ABI and the kernel shell, not through a new native
  syscall.

### Shell

```
ping6 <ipv6-address>   # only ::1 currently answers
ipv6selftest           # bounded in-kernel packet/socket self-test
net                    # IPv4 interface diagnostics remain unchanged
```

## Evidence

`make test-ipv6` builds `tests/net/ipv6_probe.c` with the host static glibc,
injects it into a FerrumFS copy, assembles a BIOS image, boots QEMU/TCG with an
e1000 and asserts:

- `ping6 ::1` -> `3 packets transmitted, 3 received, 0% packet loss`
- `ipv6selftest` -> every `IPV6-SELFTEST-OK` line and
  `IPV6-SELFTEST-DONE failures=0`, covering:
  - literal parse/format (`::1`, `2001:db8::1`) and rejection of `:::`,
    short literals, bad hex, bare IPv4 and `%scope`
  - a well-formed ICMPv6 echo request answered
  - truncated header, bad version, oversized payload length, fragment header,
    bad Hop-by-Hop length, bad ICMPv6/UDP/TCP checksums all rejected
  - valid Hop-by-Hop extension header followed by UDP delivered
  - UDP builder checksum, sendto/recvfrom source address
  - TCP connect/accept/send/recv over `::1`
  - a bad-checksum TCP SYN creates no child; a good SYN does
  - the socket table is restored to empty after bounded orphan cleanup
- `linux /disk/bin/ipv6probe loopback` -> `IPV6-GUEST-OK failures=0` with
  AF_INET6 `SO_DOMAIN`, `IPV6_V6ONLY`, bind/getsockname, TCP
  listen/accept/connect/send/recv/getpeername across `fork`, UDP
  bind/sendto/recvfrom source, poll readability, non-local failures and
  short-sockaddr rejection.
- `net` in the same boot -> IPv4 `10.0.2.15/255.255.255.0` still configured.

Observed BIOS evidence (`build/ipv6-bios.log`):

```
PING6 ::1: 32 data bytes
32 bytes from ::1: icmp6_seq=1 hlim=64 time=0 ms
32 bytes from ::1: icmp6_seq=2 hlim=64 time=0 ms
32 bytes from ::1: icmp6_seq=3 hlim=64 time=0 ms
3 packets transmitted, 3 received, 0% packet loss
ipv6: rx=28 tx=22 drops=8 echo_requests_answered=4
IPV6-SELFTEST-DONE failures=0
IPV6-GUEST-OK failures=0
```

UEFI was also run with `python3 tests/net/ipv6_test.py --mode uefi` and
produced the same three ping6 replies, `IPV6-SELFTEST-DONE failures=0` and
`IPV6-GUEST-OK failures=0` (`build/ipv6-uefi.log`).

Regression gates run on the same tree:

```
make test-ipv6        PASS
make test-net         PASS (ping/HTTP/DNS to 10.0.2.2/10.0.2.3)
make test-net-sockets PASS (poll/select over IPv4 TCP)
make test-tcp-server  PASS (IPv4 listen/accept/UDP + hostfwd)
make test-linux       PASS (Linux ABI + IPC)
make test             PASS (BIOS 12/12, UEFI 12/12)
make verify           PASS (20+20 checks)
```

## Explicit non-claims

Not implemented:

- external IPv6 connectivity: **no NDP, SLAAC, DHCPv6, router discovery,
  default route, link-local or global address configuration**
- IPv6 fragmentation/reassembly (fragments are dropped, including atomic
  fragments)
- IPv4-mapped IPv6 addresses and dual-stack (`IPV6_V6ONLY=0`) listeners;
  `::ffff:0:0/96` is not special-cased
- IPsec (AH/ESP), mobility headers, extension-header options processing
  (only the length walk is implemented)
- ICMPv6 error generation beyond echo reply (no Destination Unreachable,
  Packet Too Big, Time Exceeded, Router/Neighbor Solicitation/Advertisement)
- IPv6 multicast, MLD, jumbograms, flow labels, traffic-class policy
- DNS AAAA / `getaddrinfo`; `tests/net/ipv6_test.py` uses literals only
- IPv6 over the native socket ABI or a `net`/`ifconfig` IPv6 configuration
  command
- IPv6 TCP congestion control, SACK, window scaling, TIME_WAIT; the TCP state
  machine is the same deliberately simple one used for IPv4

The IPv6 receive path currently accepts only destination `::1`; external
frames are counted as drops.  This is intentional until NDP/SLAAC/DHCPv6 and a
real link-local/global address exist.
