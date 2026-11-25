# Networking

FerrumOS has a native, in-kernel TCP/IP stack: polled Ethernet, ARP, IPv4,
ICMP, UDP, TCP, DNS A, DHCP, SNTP and a bounded IPv6 path with NDP and SLAAC.
The stack serves the kernel shell, native programs (native ABI `syscall` v2 or
legacy `int 0x80`) and Linux-ABI programs.

Status: **Implemented and tested under QEMU TCG** with emulated e1000, e1000e,
modern virtio-net or RTL8139. No physical NIC or Internet-scale validation is
recorded in this tree. The stack is bounded: there is no WiFi, VLAN, raw IP,
IPsec, SACK, TCP timestamps, or general routing/firewall subsystem.

NET-M1a adds a bounded driver model, a low-priority polled `netd` task,
two-sample carrier debounce and truthful down/up reporting. It does not add
MSI-X, multi-queue, VLAN, offloads or a second interface.  NET-M1b adds a
bounded boot DHCP attempt with a safe fallback, native `SYS_NETCTL` (102) /
`SYS_HOSTNAME` (103) control, and the `/bin/settings` store/CLI; it still has
no WiFi, VLAN, MSI-X, offload, IOMMU or physical-NIC validation.

## Driver layer

### e1000 (preferred)

`kernel/src/e1000.rs` drives Intel 8254x-family and 82574L/I21x controllers.
`pci::find_e1000` matches vendor `0x8086`; the exact device IDs are in
`kernel/src/pci.rs` (`0x100E`/`0x100F`/`0x1004`/`0x1010`–`0x1018`, `0x10D3`,
`0x10D5`, `0x10D6`, `0x150C`, `0x153A`/`0x153B`, `0x15A0`–`0x15A3`, `0x15B8`,
`0x15D8`, `0x15E3`).

* Poll mode only: every interrupt is masked (`IMC=0xFFFFFFFF`); there is no
  MSI/MSI-X and no interrupt handler.
* RX ring is 128 × 2048-byte buffers (256 KiB); TX ring is 32 descriptors.
  TX completion is reclaimed lazily and a full ring waits at most 2 ms.
* `net` exposes RX/TX packet and byte counters plus `rx_errors`, `tx_errors`,
  `rx_missed` and `rx_no_buffers` (the last two are hardware RX overruns). The
  boot log names the NIC, PCI address and link state.
* `make test-net-e1000e` repeats the network gate on QEMU's 82574L model
  (`0x10D3`); that is a model result, not physical 82574L validation.

### virtio-net (modern PCI, fallback)

`kernel/src/virtio_net.rs` implements a virtio 1.0 modern PCI function with
queue 0 RX and queue 1 TX, 64 descriptors each and 2048-byte buffers. It
negotiates only `VIRTIO_NET_F_MAC` and `VIRTIO_NET_F_STATUS`; mergeable RX
buffers, checksum/TSO offloads, VLAN, control virtqueues, multi-queue and
packed rings are deliberately not negotiated. Completion is polled from the
used rings; no interrupt or MSI vector is requested. A legacy-only device is
rejected.

### RTL8139 (legacy fallback)

`kernel/src/rtl8139.rs` drives the conventional-PCI Realtek RTL8139
(vendor `0x10EC`, device `0x8139`) through its 256-byte I/O BAR. It uses a
64 KiB receive ring with split header/payload reads across the ring end, four
2 KiB transmit buffers, 32-bit bus-master DMA and polled completion. Both DMA
rings are allocated with `pmm::alloc_contig_below(..., 4 GiB)`, because the
chip cannot address memory above 4 GiB. Link state is the Media Status
register's inverse LINKB bit. The driver masks interrupts (`IMR=0`) and does
not implement C+ descriptor mode, MSI/MSI-X, offloads, VLAN, jumbo frames or
multiple queues.

### Driver model and `netd`

`kernel/src/netdev.rs` owns the single-interface `Nic` dispatcher, the
bounded `NetDevice` trait, `LinkState` (up/speed/duplex; speed is reported
unknown until M1b) and `LinkTracker`. `LinkTracker` requires two consecutive
samples before a carrier edge becomes visible. `net::init()` keeps the fixed
preference order e1000/e1000e, then modern virtio-net, then RTL8139, so a
machine exposing more than one NIC has deterministic behaviour.

`netd` is a BSP-pinned kernel task at scheduler priority 18 (the shell is 5)
created by `sched::init`. Its first schedulable iteration is the boot hook: it
reads `/disk/etc/ferrum/settings.conf` (bounded 2 KiB), applies the persisted
hostname through the initial UTS nodename, and either applies `net.mode=static`
or runs **one** bounded 3000 ms DHCP exchange when the link is up. The kernel
shell waits up to 6000 ms for this one-shot phase before printing its banner,
so boot DHCP diagnostics cannot interleave with the first prompt line; the
wait is capped and the shell starts with the fallback if the attempt/data is
missing. A down link leaves the attempt pending for the next carrier up edge.
The attempt is never run from poll/IRQ context; a missing DHCP server leaves
the documented QEMU fallback in place and prints
`net: boot DHCP failed: ...`. Every 250 ms after that it drains at most the
normal poll budget (32 RX frames), reclaims TX completion, samples/debounces
link state, logs `net: link down` / `net: link up` changes and runs one bounded
DHCP attempt after a post-boot up edge. Packet and protocol processing never
run in IRQ context. `net`/`ifconfig` print the actual driver name and
link-change counters; `pci` lists vendor/device/class/BARs and capability IDs
including MSI (0x05) and MSI-X (0x11) vector counts.

Boot starts from the static QEMU-user-net configuration as a safe fallback;
`netd` then attempts DHCP on a real LAN. QEMU user-net leases the same
`10.0.2.15/24` (`gw 10.0.2.2`, `dns 10.0.2.3`), so the existing serial gates
keep their addressing. The link-up service is additionally armed when the
interactive shell starts, so a cable that arrives during boot cannot silently
replace the fallback before the first prompt. DHCP on a later down/up edge
renews an existing lease or runs a full DISCOVER/OFFER/REQUEST/ACK, bounded to
3 s and never in IRQ context. Concurrent exchanges (boot `netd`, shell
`dhcp`, CLI) are serialised by a bounded in-flight guard.

Evidence: `kernel/src/e1000.rs`, `kernel/src/pci.rs`, `kernel/src/virtio.rs`,
`kernel/src/virtio_net.rs`, `kernel/src/rtl8139.rs`, `kernel/src/netdev.rs`,
`kernel/src/net.rs` (`init`, `apply_boot_settings`, `netd_tick`,
`service_link_events`, `link_info`), `kernel/src/sched.rs`,
`tests/virtio/virtio_net_test.py`, `tests/net/net_link_test.py`,
`tests/net/rtl8139_test.py`, `tests/net/settings_test.py`.

## Interface, ARP and link layer

One Ethernet interface (netlink additionally reports a synthetic `lo`), fixed
MTU 1500 (`MAX_FRAME` 1518), MAC from the NIC.
At boot the stack installs a QEMU-user-net-compatible fallback configuration:
`10.0.2.15/24`, gateway `10.0.2.2`, DNS `10.0.2.3`, and an IPv6 link-local
derived from the MAC with a modified EUI-64 IID. `netd` then runs one bounded
boot DHCP exchange (3000 ms) when the carrier is up; on a real LAN this
replaces the fallback, and on QEMU user-net it leases the same address. A
failure keeps the fallback and is reported. `dhcp`, `dhcp renew`,
`net set`/`net dhcp` and `/bin/settings net ...` replace it at runtime. A
post-boot down/up edge is debounced by two samples, increments a bounded change
counter, flushes the link state and runs the link-up DHCP hook (renew, else
full acquisition). There is no netlink carrier-event group, VLAN tagging,
bonding/bridging or promiscuous-mode control. ARP is a fixed 8-entry cache
with a 60-second TTL; `net arp` prints it and `net arp flush` clears it.

Guest-internal IPv4 loopback is real packet processing: traffic to
`127.0.0.0/8` or the interface address is fed back through the IPv4 receive
path with correct source address and checksums, so two guest processes can run
a TCP server and client without QEMU `hostfwd`.

Evidence: `kernel/src/net.rs` (`arp_lookup`, `arp_store`, `handle_arp`,
`is_local_dst`, `send_ip_parts_from`), `kernel/src/shell.rs` (`net_cmd`).

## IPv4, ICMP and UDP

The IPv4 receive path validates version, IHL, total length, the reserved flag
and the header checksum. Atomic datagrams take the normal UDP/ICMP path;
non-atomic fragments go through bounded reassembly.

### IPv4 fragmentation and reassembly (M1)

Outbound UDP and ICMP datagrams up to 8192 bytes (including the protocol
header) are split at a 1480-byte payload boundary, which is 8-byte aligned.
Fragments share one IP ID, set MF on every non-final part, carry the byte
offset divided by eight, clear DF, and compute a fresh header checksum. TCP is
not fragmented here: it advertises and obeys `TCP_MSS = 1200` and refuses a
segment that does not fit instead of silently fragmenting it. Native and Linux
UDP writes keep one application datagram per `send`/`sendto`; the IP layer,
not the socket layer, preserves the datagram boundary. `ping <ip> [bytes]`
accepts 8..8192 payload bytes and verifies the returned length and FNV-1a tag.

Inbound reassembly keys on `(src, dst, protocol, IP ID)` and accepts first,
middle and last fragments in any order. Only UDP and ICMP fragments are
reassembled; TCP fragments are dropped. Non-local destinations are dropped
except the first fragment of a DHCP reply to port 68. The policy is strict:
overlap (including an identical duplicate), conflicting total lengths,
non-final payloads not a multiple of 8, out-of-cap offsets, oversized
datagrams and zero-length fragments all drop the whole datagram. There are
four concurrent datagrams, 32 KiB of fixed buffers (4 x 8192), an 8192-byte
datagram cap and a 30-second expiry; slot pressure drops the new datagram
rather than allocating. Completed payloads are delivered through the existing
`handle_udp`/`handle_icmp` paths with checksums validated over the reassembled
bytes.

`net` reports transmit/receive fragment counters, reassemblies, active
entries, bytes and drop reasons. `ipv4fragselftest` drives synthetic fragment
lists through `handle_frame`; `make test-ipv4-frag` also exchanges a real
4000-byte ICMP echo through QEMU slirp and one 4000-byte native UDP datagram
with a host echo server. No PMTUD/DF probing, IPv6 fragmentation, IP-option
preservation or 65,535-byte datagram support is implemented.

UDP uses the shared socket table. `sendto` on a bound-but-unconnected socket
keeps the local port and does not connect it, so a UDP server can answer many
clients; `recvfrom` reports the actual source. Checksums are computed in
software; there is no checksum offload.

Evidence: `kernel/src/net.rs` (`handle_frame`, `handle_icmp`, `handle_udp`,
`socket_send_to`, `socket_last_sender`), `kernel/src/linux.rs`
(`sys_sendto`, `sys_recvfrom`).

## DHCP and static configuration

The DHCP client is a bounded RFC 2131/2132 UDP 68→67 exchange: up to three
DISCOVER attempts (one third of the timeout each, minimum 300 ms), then OFFER,
REQUEST and ACK. It parses options 1 (mask), 3 (router), 6 (DNS), 51 (lease),
53 (type) and 54 (server); a NAK is an error. On success it stores address,
mask, gateway, DNS, lease duration/start and server, and flushes ARP. There is
no background renewal timer: `dhcp renew` sends a REQUEST for the current
address without a new DISCOVER. `net set <ip> <mask> <gw> [dns]` applies a
static configuration, clears the lease flag and flushes ARP; omitting DNS
sets `0.0.0.0`, so resolution fails until a server is configured. `net`
reports the remaining lease and server.

Evidence: `kernel/src/net.rs` (`dhcp`, `dhcp_renew`, `set_static`,
`dhcp_lease_info`, `netctl_status`), `kernel/src/syscall.rs` (`sys_netctl`),
`kernel/src/shell.rs` (`dhcp_cmd`, `net_cmd`), `user/programs/settings.rs`,
`tests/net/net_test.py` (DHCP, renew, static set, lease flag checks),
`tests/net/settings_test.py` (boot DHCP, CLI, reboot persistence).

## Settings store and control ABI

`/disk/etc/ferrum/settings.conf` is a bounded key=value file
(`hostname`, `net.mode=dhcp|static`, `net.ip`, `net.prefix`, `net.gw`,
`net.dns`, `theme`). `/bin/settings` (native ABI v2 only) owns writes: it
creates `/disk/etc/ferrum` (0755), writes `settings.conf.tmp`, chmods it 0644,
and renames it over the destination so a crash leaves the old or the new file.
The CLI commands are `show`, `get KEY`, `set KEY VALUE`, `hostname NAME`,
`net dhcp`, `net static <ip/prefix> <gw> [dns]`, `theme NAME`, `about` and
`apply`; `apply` re-reads the store and re-applies hostname + network.

Runtime control uses `SYS_NETCTL` (102): GET snapshot, bounded DHCP and SET
static, with fixed version/size-checked 40-byte request and 64-byte response
structs. `SYS_HOSTNAME` (103) GET/SET the initial UTS nodename (root-only for
SET, 64-byte bound), which is also what Linux `uname(2)` and the native prompt
read. `netd` applies the persisted hostname/net.mode at boot; the Settings GUI
is expected to share `user/settings_core.rs` and the same userlib wrappers.
There is no authenticated settings daemon in M1: the serial console/desktop
run as root, so this is a convenience/configuration boundary, not a security
boundary. Persistence is FFS2-backed and verified across a reboot by
`make test-settings`; an absent store means documented defaults and DHCP.

## DNS and NTP

`resolve()` accepts a dotted-quad IPv4 literal or queries the configured DNS
server on UDP 53. It sends one A/IN question, retries up to three times with a
one-second wait, verifies response ID, response bit, opcode, question count and
question name, and returns the first A/IN record. It does **not** handle AAAA,
CNAME chains (beyond skipping them), MX/PTR/SRV, EDNS, TCP fallback, search
domains, `/etc/resolv.conf` or a resolver cache. Hostnames are limited to 200
bytes and labels to 63.

`ntp <server[:port]>` is a 48-byte SNTP client (mode 3, default port 123). It
requires mode 4 or 5 and non-zero stratum, rejects timestamps before 1970, and
writes the wall clock into the RTC cache so `date` and `CLOCK_REALTIME` move.
`tests/net/ntp_test.py` checks this against a mock server but is not a `make`
target. glibc `getaddrinfo` works through Linux AF_INET sockets for
`/etc/hosts` and DNS A; `make test-net-sockets` requires both `localhost` and
`example.com` to resolve.

Evidence: `kernel/src/net.rs` (`resolve`, `parse_dns_a`, `ntp_sync`),
`kernel/src/linux.rs` socket paths, `tests/net/socket_poll_test.py`,
`tests/linux/getaddrinfo_probe.c`, `tests/net/ntp_test.py`.

## TCP

TCP is a single shared implementation for IPv4 and IPv6, clients and servers.
The receive and send paths are bounded and do not allocate per connection.

### Receive window and scaling

* Per-socket receive ring: **96 KiB** (`SOCK_RX`).
* Every SYN/SYN-ACK offers RFC 7323 window scaling with shift **1**: the
  16-bit field carries `98,304 >> 1 = 49,152`, so a scaling peer may have
  **98,304 bytes** in flight. A peer that does not echo the option gets a
  32 KiB logical window that shrinks as data is buffered, never a constant
  65,535 (which overran the ring against QEMU slirp).
* Every ACK advertises actual free ring space, rounded down by the negotiated
  shift; `recv` sends a window update after draining if the last advertised
  window was below two MSS. The peer's shift is clamped to 14 and option
  parsing is bounds-checked. Receive is in-order only: out-of-order segments
  are ACKed but not queued; there is no SACK, reassembly queue or
  delayed-ACK timer.

### Send queue, MSS and congestion control

* Send queue: **24 KiB** with 24 segment records; `send` reports a short write
  past the bound, and a blocking send waits up to 10 s for space while polling.
* MSS 1200; a smaller peer MSS is honored and clamped to 64..1200.
* Initial cwnd is 4 MSS. Slow start grows by acknowledged bytes; after loss
  `ssthresh` becomes half the flight (at least 2 MSS) and the Reno-style
  `MSS*MSS/cwnd` increase applies. cwnd is capped by the 24 KiB send queue,
  so the queue bound is the ordinary ceiling.
* RTT/RTO follows RFC 6298 from non-retransmitted segments (Karn), clamped to
  200 ms..3 s with at most five backoff doublings.
* RTO sets `ssthresh = max(inflight/2, 2*MSS)`, `cwnd = MSS` and rewinds to
  `snd_una`; three duplicate ACKs retransmit the oldest unacknowledged
  segment. After 10 consecutive timeout recoveries without an ACK advance the
  connection is reset and the reader sees EOF.
* Loopback (`127.0.0.0/8`, `::1`) bypasses congestion control but obeys the
  peer window and queue bound. FIN is queued behind all unsent data.

### Close and TIME_WAIT

* FIN_WAIT_2 lasts up to 60 s (`TCP_FIN_WAIT2_MS`) waiting for the peer FIN.
  Receiving it enters TIME_WAIT for 2 × MSL = **60 s** (MSL 30 s); a duplicate
  FIN is re-ACKed and restarts the timer, while ACKs, data and RSTs are
  absorbed.
* At most **16** TIME_WAIT holds exist; the oldest is released when a new hold
  or socket allocation needs the slot. A new SYN for the same 4-tuple releases
  the entry and follows the listener path. `bind` to a TIME_WAIT port returns
  `EADDRINUSE` unless the new socket set `SO_REUSEADDR`.
* An fd-less closing socket with unacknowledged data or FIN retransmits for at
  most 15 s (`TCP_ORPHAN_MS`).

### Verification

`tcpselftest` runs a real loopback handshake between two kernel sockets and
checks shift 1 in both directions, the client's 98,304-byte advertisement, the
server's scaled peer window, an 8 KiB scaled transfer, TIME_WAIT entry by the
active closer, duplicate-FIN refresh, `SO_REUSEADDR` rebinding, and a new SYN
replacing the hold and completing a second connection.

`make test-tcp-m4` runs `tcpselftest` and `sockstat`, transfers 2 MiB each way
to a host server with QEMU `filter-dump`, checks the guest SYN (MSS 1200,
window scale shift 1), and waits 65 s to prove the TIME_WAIT row disappears.
QEMU slirp does not echo window scaling, so the external path on that bench is
correctly the unscaled fallback; the >65,535 negotiation is proven by the
loopback self-test. `tests/net/tcp_bench_test.py` measures throughput from
host pcap timestamps because a TCG-starved guest can lose `CLOCK_MONOTONIC`
ticks; absolute rates are test-bench numbers, not hardware claims.

Evidence: `kernel/src/net.rs` (`SOCK_RX`, `TCP_RCV_SCALE`,
`TCP_UNSCALED_WINDOW`, `TCP_SNDBUF`, `TCP_MSS`, congestion and TIME_WAIT
constants, `tcp_emit`, `tcp_input_ack`, `tcp_receive`, `tcp_selftest`),
`tests/net/tcp_m4_test.py`, `tests/net/tcp_bench_test.py`.

## IPv6, NDP and SLAAC

IPv6 is **Implemented** for loopback, link-local NDP, Router
Advertisement/SLAAC and external TCP through QEMU user-net.

* Ethernet `0x86dd` with fixed 40-byte header validation. Hop-by-Hop,
  Destination Options and Routing headers are walked with
  `(Hdr Ext Len + 1) * 8` bounds and at most eight headers. Fragment, AH, ESP
  and Mobility headers are rejected outright; there is no reassembly, IPsec or
  mobility code. ICMPv6 echo uses the IPv6 pseudo-header checksum; RS/RA/NS/NA
  (133–136) require hop limit 255 and a link-local RA source.
* The link-local address is the modified EUI-64 of the NIC MAC
  (`52:54:00:12:34:56` → `fe80::5054:ff:fe12:3456`). At boot the stack sends an
  RS to `ff02::2`; an on-link/autonomous `/64` RA prefix produces a SLAAC
  global address with the same IID. DAD probes for 250 ms and blocks
  commitment on a conflict; a committed address gets an unsolicited NA.
* NDP neighbours use a fixed 8-entry cache with a 30 s lifetime. On-link
  destinations are resolved directly; others use the advertised router, whose
  finite lifetime removes the default route on expiry. Source selection is
  `::1` for loopback, link-local for `fe80::/10`, SLAAC global otherwise.
* `::1` goes through the same `handle_ipv6` parser as received frames,
  exercising header building and pseudo-header checksums rather than a socket
  shortcut.

### IPv6 socket ABI

`socket(AF_INET6, SOCK_STREAM|SOCK_DGRAM, 0|IPPROTO_TCP|IPPROTO_UDP)` works.
`struct sockaddr_in6` is 28 bytes; a non-zero `sin6_scope_id` or a short
address length is `EINVAL`. `bind`, `connect`, `sendto`, `recvfrom`,
`getsockname`, `getpeername`, `listen`, `accept`/`accept4`, `send`, `recv` and
`shutdown` work. `SO_DOMAIN` returns `AF_INET6`; `IPV6_V6ONLY` reports 1
(setting it to 1 succeeds, setting it to 0 returns `EOPNOTSUPP`). IPv4-mapped
destinations return `ENETUNREACH`; a non-local bind returns `EADDRNOTAVAIL`;
an unroutable destination with no source/router returns `ENETUNREACH`.

### What is not implemented

No DHCPv6, stateful assignment, prefix delegation, MLD, RDNSS/DNSSL
installation, AAAA resolver, fragmentation/reassembly, jumbograms, flow-label
policy, IPv4-mapped dual-stack, IPsec/mobility, ICMPv6 errors, redirects,
NAT64/464XLAT or IPv6-in-IPv4 tunnels. RDNSS options are parsed for
well-formedness and ignored. The only tested external path is QEMU user-net
(slirp) against a host with a global IPv6 address, with a labelled host-`::1`
fallback; this is not Internet-scale or physical-hardware IPv6.

Evidence: `kernel/src/net.rs` (`ipv6_init`, `ipv6_autoconf`, `handle_ndp`,
`handle_ipv6`, `ping6_echo`, `ipv6_selftest`), `kernel/src/linux.rs`
(`sys_socket`, `inet6_sockaddr`, `socket_bind_v6`), `tests/net/ipv6_test.py`,
`tests/net/ipv6_probe.c`.

## Server sockets

TCP listeners and bound UDP sockets are exposed through the Linux ABI. Native
`bind`/`listen`/`accept` are AF_UNIX only; native AF_INET is a client API.

| Property | Value |
|---|---|
| Sockets | 64 entries shared by TCP, UDP and netlink (`MAX_SOCKETS`) |
| Listen/accept | backlog 1..4 (backlog 0 admits one); blocking accept waits 60 s then `EAGAIN` |
| Half-open / close | SYN-ACK once per second up to four, 30 s expiry; orphan close retransmits for 15 s; no SYN cookies |
| Ephemeral ports | monotonic 49152..65535 scan, skipping used ports; wraps after the range |

A bare SYN creates a half-open child with a random ISS and SYN-ACK; the final
ACK moves it to ESTABLISHED and appends it to the listener queue. Exact
demultiplexing is by `(local_port, remote_ip, remote_port)`. Accepted children
have `parent = NO_PARENT`, so closing the listener leaves live connections
alone but resets still-queued half-open children. `SO_REUSEADDR` and
`SO_REUSEPORT` are stored and reported, but duplicate binds still return
`EADDRINUSE` and there is no REUSEPORT load balancing.

`make test-tcp-server` covers guest loopback (bind conflicts, UDP/TCP same
port, `SO_ACCEPTCONN`, reuse options, nonblocking accept, listener poll/select,
`accept4` flags, three concurrent connections, UDP echo, `shutdown(SHUT_WR)`,
listener-close reset) and host→guest HTTP through `hostfwd` (curl GET,
keep-alive, 404, three concurrent connections). `make test-net-sockets`
separately proves Linux poll/select readiness and `getaddrinfo`.

Evidence: `kernel/src/net.rs` (`socket_bind`, `socket_listen`,
`socket_accept_now`, `alloc_ephemeral_port`, `tcp_no_conn`),
`kernel/src/linux.rs` (`accept_common`), `tests/net/tcp_server_test.py`,
`tests/net/tcp_server_probe.c`, `tests/net/socket_poll_test.py`.

## NETLINK_ROUTE dumps

The Linux ABI exposes a bounded, read-only `NETLINK_ROUTE` socket. The native
ABI has no netlink syscall.

* `socket(AF_NETLINK, SOCK_RAW|SOCK_DGRAM, NETLINK_ROUTE)`; `SOCK_RAW`
  reports `SO_TYPE=SOCK_RAW`. `bind(sockaddr_nl)` accepts `nl_pid=0`
  (kernel-assigned `0x40000000 | (slot+1)`) and `nl_groups=0`; a non-zero
  group is `EINVAL`.
* `sendto`/`write` and `sendmsg` accept one request datagram up to 8 KiB and
  queue one reply up to 4 KiB. A request batch may contain up to eight
  messages; all replies go in one datagram. `recvmsg` copies the queued reply
  into the caller's iovecs, reports `nl_pid` 0 as the sender and returns
  `EINVAL` for an empty receive iovec. `msg_control` on a netlink send is
  rejected with `EINVAL`.
* Dumps are `RTM_GETLINK`, `RTM_GETADDR` and `RTM_GETROUTE` with `NLM_F_DUMP`,
  terminated by `NLMSG_DONE` and echoing sequence and PID. Non-dump requests
  return one result plus `NLMSG_ERROR` for `NLM_F_ACK`; malformed or
  unsupported requests return `-EINVAL`/`-EOPNOTSUPP`.
* Link indices are fixed: eth0 = 1 (`ARPHRD_ETHER`, MTU 1500, MAC, operstate)
  and lo = 2 (`ARPHRD_LOOPBACK`, MTU 65536). Addresses include IPv4
  `10.0.2.15/24`, the EUI-64 link-local, the committed SLAAC global and
  `127.0.0.1/8`/`::1/128` on lo; tentative or DAD-failed SLAAC addresses are
  not reported.
* Routes include IPv4 connected/default/loopback, IPv6 link-local, the SLAAC
  prefix and an IPv6 default only while the router lifetime is valid. There is
  no synthetic route for an unconfigured family.

Not implemented: `RTM_NEW*/DEL*/SET*` configuration, neighbour/rule/qdisc/stats
dumps, multicast groups, `NETLINK_KOBJECT_UEVENT`, `NETLINK_SOCK_DIAG`,
`NETLINK_NETFILTER`, generic netlink, and `MSG_PEEK`/`MSG_TRUNC`.

Evidence: `kernel/src/net.rs` (`netlink_open`, `netlink_bind`,
`netlink_send`, `nl_dump_links`, `nl_dump_addrs`, `nl_dump_routes`),
`kernel/src/linux.rs` `sys_socket`/`sys_bind`, `tests/net/netlink_probe.c`,
`tests/net/ipv6_test.py`.

## Socket ABI map

| Interface | Native ABI (`syscall` v2 / `int 0x80`) | Linux ABI (`syscall`) |
|---|---|---|
| Socket create | `SYS_SOCKET` 33: AF_UNIX or AF_INET TCP/UDP | `socket` 41: AF_UNIX, AF_INET, AF_INET6, AF_NETLINK/NETLINK_ROUTE |
| Connect | `SYS_CONNECT` 34 | `connect` 42 |
| Send / recv | `SYS_SEND` 35, `SYS_RECV` 36 | `send` 44, `recv` 45, `sendto` 44, `recvfrom` 45 |
| Resolve / interface info | `SYS_RESOLVE` 37, `SYS_NETINFO` 38 | glibc resolver over AF_INET sockets |
| Bind / listen / accept | 69/70/71, AF_UNIX only | 49/50/43, AF_INET and AF_INET6 |
| shutdown | 32 | 48 |
| poll / select / epoll | `SYS_POLL` 76 and pollset 80–82 | `poll`, `select`, `epoll_*` |
| Options | none | `setsockopt`/`getsockopt` for the bounded set below |

Linux socket options: `SO_REUSEADDR`/`SO_REUSEPORT` are stored;
`SO_SNDBUF`/`SO_RCVBUF` report 8192 for AF_INET; `SO_LINGER` and timeouts
report their structure size but do not change blocking behaviour. TCP and
common IP knobs (`TCP_NODELAY`, `TCP_MAXSEG`, `TCP_KEEP*`, `IP_TOS`, `IP_TTL`,
`IP_RECVERR`, `IP_MTU*`, `IP_FREEBIND`, `IP_PASSSEC`, `IP_TRANSPARENT`) are
accepted as no-ops; glibc's resolver needs `IP_RECVERR`. Unknown options return
`ENOPROTOOPT`. `sendmsg`/`recvmsg` are implemented for AF_UNIX, AF_INET,
AF_INET6 and AF_NETLINK; they gather/scatter up to 64 iovecs and return
`ENOTSOCK` for any other socket family.

Blocking `recv` and `accept` are bounded (60 s), not indefinite. There are no
socket wait queues: blocking paths poll the NIC every 2 ms, so wakeup latency
is roughly one timer tick plus the poll loop. All sockets share one `NET_LOCK`,
so one connection cannot use more than one CPU and all sockets share the poll
path.

Evidence: `kernel/src/syscall.rs` (`SYS_SOCKET`…`SYS_NETINFO`,
`sys_bind`/`sys_listen`/`sys_accept`), `kernel/src/linux.rs`
(`sys_socket`, `sys_sendto`, `sys_sendmsg`, `sys_setsockopt`,
`sys_getsockopt`), `kernel/src/net.rs`.

## Shell diagnostics

| Commands | Purpose |
|---|---|
| `net` / `ifconfig`, `net set`, `net dhcp [renew]`, `dhcp`, `net arp [flush]` | Actual driver name, link up/down and change counters, MAC/IPv4/DNS/lease/counters, static configuration, lease acquisition/renewal, ARP print/clear. |
| `pci` | Read-only PCI inventory: BDF, vendor:device, class, IRQ, memory/I/O BARs, capability IDs (MSI 0x05, MSI-X 0x11) and MSI-X vector count. |
| `ping`, `ping6`, `resolve`, `ntp`, `http` | Echo tests, DNS A lookup, SNTP/RTC sync, minimal HTTP/1.1 client (4 KiB response cap, 1024 body bytes shown). |
| `sockstat` | TCP rows: state, tuple, `ws`, scales, both windows, RX bytes, orphan flag, TIME_WAIT age. |
| `tcpselftest`, `ipv6selftest` | Loopback window-scale/TIME_WAIT self-test; IPv6 parser/checksum/NDP/socket self-test. |

The HTTP client is not a browser: only `http://`, `Connection: close`, no
redirect/chunked logic and no TLS. HTTPS belongs to the in-tree browser's
rustls transport, not this shell command.

Evidence: `kernel/src/shell.rs` (`net_cmd`, `sockstat_cmd`, `dhcp_cmd`,
`ping_cmd`, `ping6_cmd`, `resolve_cmd`, `http_cmd`), `kernel/src/net.rs`
(`http_get`).

## Limits and explicit gaps

| Item | Limit |
|---|---|
| Sockets | 64 total (TCP/UDP/netlink), each TCP socket 96 KiB RX + 24 KiB TX |
| Link | Ethernet MTU/frame 1500/1518; debounced driver-side link reporting only; no jumbo frames, VLAN, bonding/bridging, PPPoE, 802.1X or asynchronous link-state notifications to userspace |
| IPv4 | bounded UDP/ICMP fragmentation (8192-byte cap, 4 slots); no PMTUD/DF, raw sockets, multicast groups or ICMP errors; IP options validated but not preserved |
| TCP | no SACK, timestamps, delayed-ACK/keepalive timers, SYN cookies; cwnd capped at the 24 KiB queue |
| Bounds | 10 consecutive RTO events or 15 s orphan cap; TIME_WAIT 60 s with 16 holds; backlog 4; recv/accept 60 s, send 10 s |
| IPv6 | no DHCPv6, RDNSS, AAAA DNS, fragment reassembly, MLD, dual-stack, IPsec, mobility, NAT64 |
| Netlink | read-only link/address/route dumps; no configuration or event groups |
| Driver | one queue per NIC, polled `netd` (250 ms link sampling), no MSI/MSI-X, checksum/TSO offload, multi-queue or VLAN; e1000/e1000e, modern virtio-net and RTL8139 only; no WiFi |
| Namespaces | no network namespace (`CLONE_NEWNET`/`setns` are rejected) |

**Not claimed:** Linux TCP parity, hardware NIC validation, Internet-scale
routing, IPv6 certification or line-rate performance. All tests run under QEMU
TCG in this workspace (no `/dev/kvm`).

## Test gates

| Target | Evidence |
|---|---|
| `make test-net`, `test-net-e1000e` | BIOS e1000 (and QEMU 82574L/e1000e): actual driver label, boot `net`, DHCP + renew, static set, 3/3 ping, ARP inspect/flush, HTTP 200, native `nettest` socket path three times, DNS A (when the host resolver is available). |
| `make test-net-rtl8139` | BIOS+UEFI RTL8139 via explicit `-netdev user,id=net0 -device rtl8139,netdev=net0`: driver label, DHCP/ping/HTTP, native socket path, QEMU-monitor link down/up recovery and DHCP-on-link-up. |
| `make test-net-link` | BIOS+UEFI e1000e and virtio-net: QMP `set_link` down/up transcript, debounced `link down`/`link up`, TX failure while down, DHCP recovery and 3/3 ping after up. |
| `make test-settings` | BIOS e1000: one disposable image booted twice (defaults/GET/SET, hostname apply via `SYS_HOSTNAME`, bounded DHCP, static apply, invalid-argument exit statuses, store mode 0644/0755, reboot persistence and `netd` boot re-apply), a QMP carrier-down `ENETDOWN` check and a no-DHCP-server boot proving the `ETIMEDOUT` errno and fallback. |
| `make test-virtio-net` | BIOS+UEFI modern virtio-net: features, queues via QMP, DHCP, ICMP, HTTP, IPv6 loopback regression. |
| `make test-net-sockets`, `test-tcp-server`, `test-linux` | Linux poll/select and `getaddrinfo`; guest listener/UDP matrix and host→guest HTTP through `hostfwd`; broader Linux ABI socket regression. |
| `make test-tcp-m4` | Window scaling, 8 KiB scaled transfer, TIME_WAIT 2MSL expiry, duplicate FIN, reuse rules. |
| `make test-ipv6` | BIOS e1000/slirp: link-local, RS/RA SLAAC, DAD, `ping6 ::1`/`fe80::2`/`fec0::2`, `ipv6selftest`, AF_INET6 and netlink probes, external TCP against a host IPv6 server (or labelled fallback). |

Evidence: `tests/net/`, `tests/virtio/virtio_net_test.py`,
`tests/linux/socket_poll_probe.c`, `tests/linux/getaddrinfo_probe.c`,
`tests/net/ipv6_test.py`, `tests/net/ipv4_frag_test.py`, `user/programs/fragtest.rs`, `tests/net/netlink_probe.c`, `Makefile` recipes.
