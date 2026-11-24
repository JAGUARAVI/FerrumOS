# IPv6 / NDP / SLAAC (external-capable M2)

Status: **implemented and tested for loopback, link-local NDP, Router
Advertisement/SLAAC and external IPv6 TCP through QEMU user-net (slirp)**.
This is a bounded IPv6 milestone, not full Internet parity.  IPv4 behaviour is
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
  checksum, plus NDP Router Solicitation (133), Router Advertisement (134),
  Neighbor Solicitation (135) and Neighbor Advertisement (136).
- UDP and TCP checksums always use the IPv6 pseudo-header
  (source 16 + destination 16 + 32-bit length + zero/next-header).  IPv6 UDP
  checksums are mandatory; a zero or invalid checksum is dropped.
- All receive paths use fixed stack buffers.  No allocation, no unbounded
  extension-header loop, and every malformed case increments `ipv6_drops`
  without delivering payload (see `ipv6selftest`).

### Interface addressing and NDP

- The link-local address is formed from the NIC MAC with a modified EUI-64
  interface identifier (`52:54:00:12:34:56` ->
  `fe80::5054:ff:fe12:3456`).
- At boot the stack sends a Router Solicitation to `ff02::2` instead of
  waiting for the router's 200-600 s periodic advertisement.  A Router
  Advertisement with an on-link/autonomous `/64` prefix is turned into a SLAAC
  global address using the same interface identifier.
- **Duplicate Address Detection** is real: the tentative address is probed
  with a Neighbor Solicitation from the unspecified address for 250 ms; a
  conflicting Advertisement or Solicitation marks it duplicate and the global
  address is not committed.  A committed address is announced with an
  unsolicited Neighbor Advertisement (`S=0`, all-nodes).
- NDP neighbours live in a fixed 8-entry cache with a 30 s reachability
  lifetime.  A cache miss transmits a Solicitation to the target's
  solicited-node multicast group; the Advertisement's Target Link-Layer option
  fills the cache.  There is no LRU table growth and no allocation.
- Router Advertisements must arrive with hop limit 255 and a link-local
  source, as RFC 4861 requires.  Router lifetime is stored; an expired
  lifetime removes the default route.
- On-link destinations (the advertised prefix and link-local) are resolved
  directly; other global destinations use the advertised router as the next
  hop.  Source selection is loopback for `::1`, link-local for `fe80::/10`,
  and the SLAAC global address for everything else.
- **No DHCPv6, no RDNSS resolver use, no prefix renumbering beyond
  invalidating a changed SLAAC prefix, no MLD, no redirect handling.**

### Local and external traffic

- `::1` is delivered internally through the same `handle_ipv6` parser as a
  received frame, so the loopback path exercises header building,
  pseudo-header checksums and parsing rather than shortcutting to socket
  queues.
- ICMPv6 echo to `fe80::2` (router link-local) and `fec0::2` (router on the
  SLAAC prefix) goes over the real Ethernet link and requires a completed NDP
  exchange.  `ping6 ::1` remains the guest-internal path.
- TCP and UDP use the same socket table and poll/select/epoll readiness code
  as IPv4; v4 and v6 sockets never match each other's packets.
- Incoming packets to a configured link-local or global address are accepted;
  other unicast destinations are counted as drops.  Multicast is accepted
  only for link-scope ICMPv6 NDP.
- IPv4-mapped destinations (`::ffff:0:0/96`) are rejected with
  `ENETUNREACH`/`EADDRNOTAVAIL`; `IPV6_V6ONLY` remains fixed at 1.  There is
  no dual-stack listener.
- No external ICMPv6 echo through slirp: libslirp 4.7 only answers echo
  requests addressed to its own virtual host/DNS addresses (`fec0::2/3`,
  `fe80::2/3`).  This is a limitation of the QEMU user-net backend, not of the
  guest stack; `ping6` to the router is the supported external-link echo test.

### Linux socket ABI (`kernel/src/linux.rs`)

- `socket(AF_INET6, SOCK_STREAM|SOCK_DGRAM, 0|IPPROTO_TCP|IPPROTO_UDP)`.
- `struct sockaddr_in6` is 28 bytes: family (native), port (network order),
  flowinfo, 16-byte address, scope ID.  Scope ID must be zero; a shorter
  address length is `EINVAL`.
- `bind`, `connect`, `sendto`, `recvfrom`, `getsockname`, `getpeername`,
  `listen`, `accept`/`accept4`, `send`, `recv`, `shutdown` return
  `sockaddr_in6` where the socket family is `AF_INET6`.
- `SO_DOMAIN` returns `AF_INET6`; `SO_TYPE`, `SO_ACCEPTCONN`,
  `SO_REUSEADDR`/`SO_REUSEPORT` keep working.
- `IPV6_V6ONLY` reports **1**.  Setting it to 0 returns `EOPNOTSUPP`.
- `SO_REUSEADDR`/`SO_REUSEPORT` are stored (duplicate binds still
  `EADDRINUSE`, as on IPv4).  Port spaces are checked per address family.
- Failure semantics:
  - bind to an address the interface does not own (for example
    `2001:db8::1`): `EADDRNOTAVAIL`
  - IPv4-mapped destinations: `ENETUNREACH`
  - unroutable destinations with no source address/default router:
    `ENETUNREACH`
  - routable but unreachable external destinations: `ETIMEDOUT` or
    `ECONNREFUSED` from the path
  - connect to a closed `::1` port: `ECONNREFUSED`
- `getsockname` after an external connect reports the SLAAC global source
  address and the ephemeral port; the probe asserts it is not loopback.
- Native sockets (`int 0x80`, AF_INET) are untouched.  IPv6 is exposed through
  the Linux ABI and the kernel shell, not a new native syscall.

### Shell

```
ping6 <ipv6-address>   # ::1, the NDP router, or an external IPv6 address
ipv6selftest           # bounded in-kernel packet/socket self-test and state
net                    # IPv4 interface diagnostics remain unchanged
```

`ipv6selftest` prints live `IPV6-IFACE` / `IPV6-NDP-STATS` / `IPV6-NDP` lines
in addition to its `IPV6-SELFTEST-OK` checks.  They are diagnostics, not
assertions: a boot with no router still passes the self-test.

## Evidence

`make test-ipv6` builds `tests/net/ipv6_probe.c` with the host static glibc,
injects it into a FerrumFS copy, assembles a BIOS image, boots QEMU/TCG with
`-nic user,model=e1000,ipv6=on` and asserts:

- Boot log: `net: ipv6 link-local=fe80::... router=fe80::2
  global=fec0::... slaac=yes` (slirp advertises `fec0::/64`).
- `ping6 ::1` -> `3 packets transmitted, 3 received, 0% packet loss`.
- `ping6 fe80::2` and `ping6 fec0::2` -> 3/3 replies each; both require a real
  NDP Solicitation/Advertisement over the e1000 link before the first echo.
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
- `ipv6selftest` state lines: `IPV6-IFACE` matches the boot addresses,
  `IPV6-NDP-STATS` shows `rs_tx>=1`, `ra_rx>=1`, `ns_tx>=1`, `na_rx>=1`,
  `na_tx>=1`, `dad_conflicts=0`, and the NDP cache contains both `fe80::2` and
  `fec0::2` with the slirp link-layer address `52:56:00:00:00:02`.
- `linux /disk/bin/ipv6probe loopback` -> `IPV6-GUEST-OK failures=0` with
  AF_INET6 `SO_DOMAIN`, `IPV6_V6ONLY`, bind/getsockname, TCP
  listen/accept/connect/send/recv/getpeername across `fork`, UDP
  bind/sendto/recvfrom source, poll readability, non-local failures and
  short-sockaddr rejection.
- **External IPv6 TCP** (`ipv6probe external <host-global-address> <port>`):
  the harness starts a real host-side IPv6 TCP server, the guest connects
  through slirp and sends `v6-ext-hello`, the host server verifies the exact
  payload and returns `v6-ext-ok`, and `IPV6-EXTERNAL-OK failures=0` is
  required.  The probe's `getsockname` source must be the SLAAC
  `fec0::...` address, not `::1`/`fe80::`.  If the host has no global IPv6
  address the harness records that exact environmental blocker, falls back to
  a host `::1` server reached through slirp's `fec0::2` mapping, and labels the
  fallback as virtual-host rather than external egress.
- `net` in the same boot -> IPv4 `10.0.2.15/255.255.255.0` still configured.

Observed BIOS evidence (see `build/ipv6-bios.log` after a run):

```
net: ipv6 link-local=fe80::5054:ff:fe12:3456 router=fe80::2 global=fec0::5054:ff:fe12:3456 slaac=yes
PING6 fe80::2: 32 data bytes
32 bytes from fe80::2: icmp6_seq=1 hlim=64 time=... ms
...
IPV6-NDP-STATS rs_tx=2 ra_rx=1 ns_tx=2 na_rx=1 na_tx=1 dad_conflicts=0
IPV6-NDP fe80::2 52:56:00:00:00:02 router=1
IPV6-NDP fec0::2 52:56:00:00:00:02 router=1
IPV6-SELFTEST-DONE failures=0
IPV6-GUEST-OK failures=0
IPV6-EXTERNAL-OK failures=0
```

## Explicit non-claims

Not implemented:

- IPv6 fragmentation/reassembly (fragments are dropped, including atomic
  fragments)
- DHCPv6, DHCPv6-PD, stateful address assignment
- RDNSS/DNSSL installation or an IPv6 DNS resolver (`getaddrinfo` AAAA);
  tests use literals
- IPv6 multicast beyond link-scope NDP, MLD, jumbograms, flow labels,
  traffic-class policy
- IPv4-mapped IPv6 addresses and dual-stack (`IPV6_V6ONLY=0`) listeners
- IPsec (AH/ESP), mobility headers, extension-header options processing
  (only the length walk is implemented)
- ICMPv6 error generation (Destination Unreachable, Packet Too Big, Time
  Exceeded) and redirect handling
- NAT64, 464XLAT, IPv6-in-IPv4 tunnels, or IPv4-in-IPv6 tunnels
- Netlink route/address/link discovery (`NETLINK_ROUTE`): the bounded
  read-only dump milestone is documented in `docs/NETLINK.md`; configuration,
  neighbour/rule dumps and udev/generic netlink are not implemented
- scope IDs other than zero, multiple IPv6 interfaces, policy routing,
  privacy/temporary addresses, or prefix delegation
- IPv6 TCP uses the same shared state machine, RFC 7323 window scaling,
  TIME_WAIT and Reno congestion control as IPv4 (see `docs/NETWORKING.md`);
  SACK is not implemented for either family.

The only tested external IPv6 data path is QEMU 8.2 user-net (slirp 4.7)
against a host with a global IPv6 address.  Physical-hardware IPv6 and
Internet-scale routing are **not** claimed.
