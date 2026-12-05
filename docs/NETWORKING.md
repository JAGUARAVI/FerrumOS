# Networking

FerrumOS has a native, in-kernel TCP/IP stack: polled Ethernet, ARP, IPv4,
ICMP, UDP, TCP, DNS A, DHCP, SNTP and a bounded IPv6 path with NDP and SLAAC.
The stack serves the kernel shell, native programs (native ABI `syscall` v2 or
legacy `int 0x80`) and Linux-ABI programs.

Status: **Implemented and tested under QEMU TCG** with emulated e1000, e1000e,
modern virtio-net or RTL8139. No physical NIC or Internet-scale validation is
recorded in this tree. The stack is bounded: at most two physical Ethernet
NICs, eight software 802.1Q VLAN interfaces, no usable WiFi interface (the
AR9271 M0 driver stops after firmware/HTC/WMI bring-up), no raw IP, IPsec,
SACK, TCP timestamps, bridging/bonding, QinQ, or general routing/firewall
subsystem.

NET-M1a adds a bounded driver model, a low-priority polled `netd` task,
two-sample carrier debounce and truthful down/up reporting.  NET-M1b adds a
bounded boot DHCP attempt with a safe fallback, native `SYS_NETCTL` (102) /
`SYS_HOSTNAME` (103) control, and the `/bin/settings` store/CLI.  NET-M2 adds
one shared MSI-X notification vector for the 82574L/e1000e and IPv4 TCP/UDP
checksum offload on e1000/e1000e.  NET-M1 multi-NIC adds a real interface table
and software 802.1Q TX tag insertion/RX tag stripping.  There is still no
multi-queue or per-queue vectors, TSO/LRO/RSS, hardware VLAN/QinQ offload,
bridging/bonding, IOMMU or physical-NIC validation; AR9271 USB WiFi is a
hardware-blocked M0 scaffold, not a usable interface.

## Driver layer

### e1000 (preferred)

`kernel/src/e1000.rs` drives Intel 8254x-family and 82574L/I21x controllers.
`pci::find_e1000` matches vendor `0x8086`; the exact device IDs are in
`kernel/src/pci.rs` (`0x100E`/`0x100F`/`0x1004`/`0x1010`–`0x1018`, `0x10D3`,
`0x10D5`, `0x10D6`, `0x150C`, `0x153A`/`0x153B`, `0x15A0`–`0x15A3`, `0x15B8`,
`0x15D8`, `0x15E3`).

* Packets are always polled by `netd` and blocking stack callers.  Boot state
  is polled (`IMC=0xFFFFFFFF`).  On an e1000e with an MSI-X capability,
  `irq on` allocates **one** vector, programs table entry 0, points IVAR's
  RXQ0/TXQ0/OTHER nibbles at that entry and installs an ISR that only reads
  ICR (acknowledge), records causes/link events and returns; the IDT dispatch
  performs the LAPIC EOI.  `irq off` masks IMS and disables MSI-X, and the
  unchanged polled path keeps working.  The 82540EM/e1000 has no MSI-X
  capability in this driver and reports `no MSI-X capability (polled)`.
  This is not a per-queue or multi-vector claim.
* RX ring is 128 × 2048-byte buffers (256 KiB); the TX ring has 64 descriptor
  slots.  An offloaded frame consumes one context plus one data descriptor, so
  the effective in-flight depth stays 32 whole frames.  TX completion is
  reclaimed lazily and a nearly full ring waits at most 2 ms.
* IPv4 TCP/UDP checksum offload uses advanced TX descriptors: the driver
  bounds-checks an unfragmented IPv4 TCP/UDP frame (version/IHL, total length,
  TCP data offset, UDP length) and seeds the L4 checksum field with the folded
  pseudo-header sum.  The NIC folds the L4 header/payload and inserts the
  result.  Fragments, non-IPv4 frames, malformed headers and an `offload off`
  setting keep the software TCP/ICMP checksum built by `net.rs` and advance
  `tx_fallback`; IPv4 UDP currently carries a zero checksum on these paths
  (NET-A1 gap). Successful inserts advance `tx_offload`.  RX enables
  `RXCSUM.TUOFL`; a whole unfragmented IPv4 TCP/UDP frame with a device-
  validated L4 checksum skips the stack's software check, a reported TCPE bit
  drops it and advances `rx_bad`, and every other shape stays `rx_unknown` and
  is checked in software.  An 802.1Q-tagged frame always forces `rx_unknown`
  because no VLAN RX offload is negotiated, so its inner TCP/UDP checksum is
  validated by software even on an e1000e.  QEMU's 82540EM model leaves the L4
  status bits clear, so its RX traffic advances `rx_unknown` and remains
  software-checked.  There is no TSO/LRO/RSS/multi-queue offload.
* `net` exposes RX/TX packet and byte counters plus `rx_errors`, `tx_errors`,
  `rx_missed` and `rx_no_buffers` (the last two are hardware RX overruns), the
  five checksum counters (`rx_good/rx_bad/rx_unknown`, `tx_offload/fallback`),
  the MSI-X vector/count/EOI line and the current `tx_insert`/`rx_hw` mode.
  `net offload on|off|status|selftest` toggles/validates TX insertion and the
  bounded parser; `net irq on|off|status` and `irq on|off` control the vector.
  The boot log names the NIC, PCI address and link state.
* `make test-net-e1000e` repeats the network gate on QEMU's 82574L model
  (`0x10D3`); `make test-net-msix` adds `irq on/off`, captured-wire checksum
  verification and raw-socket RX good/bad injection.  These are model results,
  not physical 82574L validation.

### virtio-net (modern PCI, fallback)

`kernel/src/virtio_net.rs` implements a virtio 1.0 modern PCI function with
queue 0 RX and queue 1 TX, 64 descriptors each and 2048-byte buffers. It
negotiates only `VIRTIO_NET_F_MAC` and `VIRTIO_NET_F_STATUS`; mergeable RX
buffers, checksum/TSO offloads, hardware VLAN filters/offload, control
virtqueues, multi-queue and packed rings are deliberately not negotiated. Completion is polled from the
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
not implement C+ descriptor mode, MSI/MSI-X, offloads, hardware VLAN
filtering, jumbo frames or multiple queues.

### Driver model and `netd`

`kernel/src/netdev.rs` owns the `Nic` dispatcher, the bounded `NetDevice`
trait, `LinkState` (up/speed/duplex; speed is reported unknown until M1b) and
`LinkTracker`. `kernel/src/netif.rs` owns the bounded logical-interface table.
`LinkTracker` requires two consecutive samples before a carrier edge becomes
visible. `net::init()` enumerates PCI once and claims, in fixed preference
order, every e1000/e1000e function, then modern virtio-net, then RTL8139, up to
two NICs. This keeps the historical single-NIC choice and makes two identical
NICs deterministic (PCI order). Each driver has an `init_dev(PciDevice)`
entry so `find_*` cannot return the same function twice.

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
run in IRQ context: the optional e1000e MSI-X handler is limited to ICR
acknowledge, atomic counters and link-event bookkeeping. `net`/`ifconfig`
print the actual driver name and link-change counters; `pci` lists
vendor/device/class/BARs and capability IDs including MSI (0x05) and MSI-X
(0x11) vector counts.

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

## Interface table, multi-NIC and VLAN

The primary untagged NIC keeps the historical QEMU-user-net fallback
configuration: `10.0.2.15/24`, gateway `10.0.2.2`, DNS `10.0.2.3`, plus an IPv6
link-local derived from the MAC with a modified EUI-64 IID. `netd` applies
`/disk/etc/ferrum/settings.conf` and then runs one bounded boot DHCP exchange
(3000 ms) when carrier is up; on a real LAN this replaces the fallback, and on
QEMU user-net it leases the same address. A failure keeps the fallback and is
reported. `dhcp`, `dhcp renew`, `net set`/`net dhcp` and `/bin/settings net ...`
replace it at runtime. A post-boot primary down/up edge is debounced by two
samples and runs the link-up DHCP hook (renew, else full acquisition). Every
NIC's link edges are tracked, but the automatic hook remains primary-only.

`kernel/src/netif.rs` defines the bounded model: `MAX_NICS = 2`,
`MAX_VLANS = 8`, at most ten logical interfaces (`eth0`, `eth1`,
`eth0.<1..4094>`), one untagged interface per physical NIC. Every logical
interface has its own MAC, debounced link state, IPv4 address/mask/gateway/DNS,
DHCP lease, 8-entry ARP cache, 8-entry NDP cache, IPv6 address/SLAAC state and
RX/TX packet/byte/drop counters. A VLAN inherits its parent NIC's MAC and link
state but keeps independent protocol state and counters. Frames are counted on
the VLAN interface, not the parent; physical-NIC counters are separate.

Ingress demultiplexing happens before ARP/IP: an untagged frame can only be
delivered to the parent's untagged interface, and an `0x8100` frame only to a
VLAN interface with the matching `(parent, VID)`. The tag is checked for
minimum length, stripped, and the inner EtherType dispatched through the normal
path. VID 0, VID 4095 and a VID with no configured interface are dropped and
counted on the parent (`tagdrops`); tagged traffic never falls back to the
untagged interface. Egress inserts one tag between the source MAC and the
EtherType. Tagged frame length is checked against the 1518-byte FCS-excluded
`MAX_FRAME` bound; a frame that would exceed it is refused (`FrameTooLarge`),
not truncated.

IPv4 route selection is on-link first, then the first configured default
gateway. Ties are deterministic by table order (NICs before VLANs). The source
address is the selected interface's address unless a socket is bound to a
specific local address. ICMP errors are mapped onto the quoting connection:
destination/port unreachable and time exceeded set `SO_ERROR`, a connected
UDP socket fails its next send, and "fragmentation needed" lowers the
connection PMTU. `net route <ip>` exposes the exact lookup. A packet
addressed to another local interface is not delivered on the ingress link
(strict host model), so a VLAN address cannot be reached through the parent and
vice versa. ARP/NDP caches are per interface; a neighbour learned on `eth0`
never satisfies a lookup on `eth1` or a VLAN. ARP is a fixed 8-entry cache per
interface with a 60-second TTL.

Shell syntax:

```
net                          primary state + all interfaces
net ifaces                   interface table
net show <ifname>            one interface's state and counters
net route <ip>               selected egress, source and next hop
net dhcp [ifname]            DHCP on the primary or named interface
net dhcp [ifname] renew      renew that interface's lease
net set [ifname] <ip> <mask> <gw> [dns]
net arp [ifname] [flush]
net irq on|off|status        e1000e one-vector MSI-X notification
net offload on|off|status|selftest  IPv4 TCP/UDP checksum offload
vlan add <parent> <1..4094>  create eth<parent>.<vid>
vlan del <ifname>            delete a VLAN interface
vlan list                    configured VLANs
```

There is no netlink carrier-event group, Linux netlink VLAN configuration,
bridge, bonding, VLAN-aware switching, QinQ (0x88a8), VXLAN, router/firewall,
hardware VLAN filter/offload or promiscuous-mode control. IPv6 SLAAC/NDP
remains primary-interface only; secondary interfaces and VLANs have per-link
NDP caches but no DHCPv6/SLAAC bring-up in this milestone. The native
`NetInfo`/`SYS_NETCTL` blocks keep their primary-interface layout; the extended
table is a kernel shell/test view, not a new user ABI.

Guest-internal IPv4 loopback is real packet processing: traffic to
`127.0.0.0/8` or the interface address is fed back through the IPv4 receive
path with correct source address and checksums, so two guest processes can run
a TCP server and client without QEMU `hostfwd`.

Evidence: `kernel/src/netif.rs` (interface table, route/source selection),
`kernel/src/net.rs` (`handle_frame` VLAN demultiplex, `tx_frame`/`tx_l3` tag
insertion, ARP/DHCP per interface, `route_lookup`),
`kernel/src/shell.rs` (`net_cmd`, `vlan_cmd`).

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
clients; `recvfrom` reports the actual source. A connected socket filters
datagrams to its exact peer, reports the peer's address from `getpeername`,
and consumes an ICMP-derived error through `SO_ERROR`/the next `recv` (the
next `send` also fails). `SO_REUSEPORT` accepts a second bind of the same
port: an exact connected match wins, otherwise a deterministic flow hash
picks one group member so one peer sticks to one socket. IPv4 TCP and ICMP checksums are
built in software. IPv4 UDP transmit currently writes checksum 0; on
e1000/e1000e an eligible unfragmented IPv4 TCP/UDP frame may additionally use
TX insertion and RX `RXCSUM.TUOFL` validation as described in the driver
section. Fragmented/offload-off UDP frames carry a zero checksum, and
RTL8139/virtio-net have no checksum offload; a software IPv4 UDP checksum is
the NET-A1 fix.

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
address without a new DISCOVER. `net dhcp <ifname>` and `net dhcp <ifname>
renew` run the same bounded exchange on a named NIC or VLAN; the receive path
accepts a reply only for the interface whose exchange is in progress.
`net set [ifname] <ip> <mask> <gw> [dns]` applies a static configuration to
the primary or named interface, clears that lease and flushes its ARP; omitting
DNS sets `0.0.0.0`. `net` reports the primary lease; `net show <ifname>` reports
any interface's lease.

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
bytes and labels to 63. This kernel `resolve` (`SYS_RESOLVE` 37) is A-only and
collapses "name does not exist", a server error and a timeout into one
`ENOENT`; that is why `/bin/ping` does its own lookup in userland (below)
instead of calling it.

`/bin/ping` has a userland resolver in `user/userlib.rs` built on the native
socket ABI (`SYS_SOCKET`/`CONNECT`/`SEND`/`RECV`/`POLL`), so no new syscall was
added. Order: a numeric IPv4/IPv6 literal is used as-is with no lookup; a name
is looked up in `/etc/hosts` (so `localhost` answers with no network at all);
otherwise one A (or AAAA for `-6`/`ping6`) question goes to the live server
reported by `SYS_NETINFO` (`netinfo().dns`, reflecting the DHCP lease or
`net set`), with `/etc/resolv.conf` only as a fallback. The wait is bounded:
`DNS_ATTEMPTS = 2` transmissions with `DNS_ATTEMPT_TIMEOUT_MS = 1200` ms of
`poll` each, so a dead server cannot hang the tool. Replies are validated for
response bit, opcode 0, QDCOUNT >= 1, matching question name and first
A/AAAA of class IN; the result distinguishes `NxDomain` (rcode 3),
`NoRecord` (rcode 0 with no answer of that type), `Rcode(n)`, `Truncated`,
`Timeout`, `Unreachable` and `BadResponse`. A v4 request that gets `NoRecord`
asks AAAA once more, so an AAAA-only name is reported as such
(`no IPv4 address (AAAA-only: <addr>)`) rather than as a generic failure.
Tests: `make test-ping` (see the test matrix).

`ntp <server[:port]>` is a 48-byte SNTP client (mode 3, default port 123). It
requires mode 4 or 5 and non-zero stratum, rejects timestamps before 1970, and
writes the wall clock into the RTC cache so `date` and `CLOCK_REALTIME` move.
`tests/net/ntp_test.py` checks this against a mock server but is not a `make`
target. glibc `getaddrinfo` works through Linux AF_INET sockets for
`/etc/hosts` and DNS A; `make test-net-sockets` requires both `localhost` and
`example.com` to resolve.

Outbound Internet use from a guest is exercised end to end by
`make test-browser-external`: BIOS + `-nic user,model=e1000` (slirp), a native
browser load of `https://example.com/` through the configured resolver
(`10.0.2.3`), TCP, TLS 1.3 and ALPN h2, then a QMP pixel check of the painted
page.  The same guest boot also loaded `https://www.google.com/` and
`https://en.wikipedia.org/wiki/Main_Page` (both TLS 1.3 + h2 + 200).  The gate
skips, naming the failing layer, when the *host* has no outbound DNS/TCP;
slirp forwards guest connections through the host, so a host network policy is
reported rather than mislabelled as a browser failure.

Evidence: `kernel/src/net.rs` (`resolve`, `parse_dns_a`, `ntp_sync`),
`kernel/src/linux.rs` socket paths, `tests/net/socket_poll_test.py`,
`tests/linux/getaddrinfo_probe.c`, `tests/net/ntp_test.py`.

## TCP

TCP is a single shared implementation for IPv4 and IPv6, clients and servers.
The receive and send paths are bounded and do not allocate per connection.

### Receive window and scaling

* Per-socket receive ring: **96 KiB** (`SOCK_RX`).
* The receive and send rings are lazily allocated on the heap with
  `vec![0u8; N]` + `Box<[u8; N]>`, never `Box::new([0u8; N])`: the latter
  builds the array as a stack temporary and a 96 KiB temporary overruns the
  64 KiB kernel task stack (`vmm::KSTACK_SLOT`) on the first socket operation.
  `tests/linux/sysfs_probe.c` exercises a real loopback TCP round trip, and
  `make test-linux` therefore covers the allocation path.
* Every SYN/SYN-ACK offers RFC 7323 window scaling with shift **1**: the
  16-bit field carries `98,304 >> 1 = 49,152`, so a scaling peer may have
  **98,304 bytes** in flight. A peer that does not echo the option gets a
  32 KiB logical window that shrinks as data is buffered, never a constant
  65,535 (which overran the ring against QEMU slirp).
* Every ACK advertises actual free ring space, rounded down by the negotiated
  shift; `recv` sends a window update after draining if the last advertised
  window was below two MSS. The peer's shift is clamped to 14 and option
  parsing is bounds-checked. There is no delayed-ACK timer.
* **Out-of-order receive queue:** up to 8 segments (one MSS each, inline, so
  `TCP_OOO_SLOTS * TCP_MSS` bytes per connection) are held ahead of the
  contiguous point. When the hole is filled the whole queued run is appended
  and `ack` advances, so a reordered segment is delivered instead of
  retransmitted. A segment beyond the bound is not held and the peer's
  retransmit recovers it.
* **SACK generation:** the ACK sent after a gap carries RFC 2018 SACK blocks
  describing the held ranges (up to four, merged and bounds-checked), so the
  peer can retransmit only the hole. Together with honouring the peer's
  blocks (above), SACK is now both generated and consumed for IPv4; the IPv6
  path still sends a plain ACK for a gap.
* **Urgent data:** a segment with URG records the urgent pointer and the
  sequence it marks; the byte stays in the normal stream (BSD default) and
  `net::socket_take_urgent`/`ioctl(SIOCATMARK)` report the pending mark. No
  `SO_OOBINLINE` toggle, `MSG_OOB` recv, or urgent-pointer forwarding is
  implemented, and the stack never sends URG.
* **SACK (RFC 2018) receive side of the negotiation:** every SYN/SYN-ACK
  carries `SACK_PERMITTED`. The peer's SACK blocks are parsed, bounds-checked
  against `[snd_una, snd_end]`, merged and kept in a 4-entry table; an RTO
  retransmits from the first hole instead of resending the whole flight, with
  a one-segment bounded hop so a stale block cannot skip unsent data. This is
  *honouring* the peer's blocks; we do not yet *generate* blocks for the
  peer's out-of-order data (no selective-hold queue).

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
* **Nagle is the default** (RFC 896): a sub-MSS tail is held while an earlier
  segment is unacknowledged. `TCP_NODELAY` disables it per socket.
  `TCP_CORK` holds sub-MSS writes until the cork is released or an MSS fills,
  then flushes on `setsockopt(TCP_CORK, 0)`.
* **Keepalive:** `SO_KEEPALIVE` plus `TCP_KEEPIDLE`/`TCP_KEEPINTVL`/
  `TCP_KEEPCNT` (Linux defaults 7200 s / 75 s / 9). A probe is a zero-length
  ACK at `snd_una - 1`; any advancing ACK resets the idle timer, and
  `TCP_KEEPCNT` unanswered probes reset the connection.
* **Path MTU:** the peer MSS seeds the connection PMTU. An ICMPv4
  "fragmentation needed" lowers it (never raises it back) and the next
  segment is sized to the smaller path; `TCP_MAXSEG` sets it explicitly and
  `getsockopt(IP_MTU)` reports the learned value.
* Transmit reads payload directly out of the send ring: `tcp_emit` is handed
  the two ring slices (wrapped case included) and checksums/frames from them,
  so a segment is copied into the TX descriptor once instead of once into a
  stack buffer and again into the descriptor.
* **Retransmit budget:** 10 consecutive RTO recoveries without an ACK advance,
  6 FIN retries and the 15 s orphan cap bound a dead peer. `netem` runs prove
  a 512 KiB upload completes byte-exact through 20% loss / 5% duplication /
  15% reordering.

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
  most 15 s (`TCP_ORPHAN_MS`). `SO_LINGER {1, 0}` is an abortive close: queued
  data is discarded and RST is sent immediately. `SO_LINGER {1, N}` extends
  the orphan window to `min(N s, 60 s)` so the final data can drain.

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

`netselftest` adds the maturity matrix inside the same loopback path: SACK
negotiated at both ends, `TCP_NODELAY`/`TCP_CORK` state and cork flush, the
keepalive idle/interval/count values, the full socket-option round trip
(including the ENOPROTOOPT protocol gate), a connected UDP socket reporting
`ECONNREFUSED` from a synthetic ICMP port-unreachable, an ICMP need-frag
lowering the PMTU to 536, and the deterministic loss/reorder injector ratios.

`make test-net-maturity` runs `netselftest`, then a real 512 KiB guest->host
upload with `netem on 20 5 15 4`, checks the delivered byte count and the
injector's dropped/reordered counters, repeats it with `netem off`, and runs
the Linux-ABI socket-option and UDP-ICMP probes. `make test-net-ab` measures
small-request latency and 2 MiB throughput against a host server for a
before/after table.

### Measured before/after (QEMU TCG, e1000, slirp; 2026-12-05)

`tests/net/net_ab_bench.py` boots the pre-change artifact tree
(`build/ab-before/`, copied from a main build) and this kernel against the
same host server and guest probe (`tests/net/netab_probe.c`): 200 sequential
256-byte request/response round trips, then a 2 MiB download and upload.  One
boot per measurement; the after row is the median of three.

**These numbers do not support a throughput claim.**  TCG timing on this
shared host is dominated by load: two full A/B runs an hour apart disagree,
and within one run the three after boots ranged 5,652-11,848 KiB/s upload and
5,652-8,774 KiB/s download.  Raw runs are committed in
`tests/perf/results/net-ab-net-full-3.json` and
`.../net-ab-net-full-final.json`.

| Metric | Run 1 before | Run 1 after | Run 2 before | Run 2 after |
|---|---|---|---|---|
| small mean latency (200 req) | 13 ms | 8 ms | 17 ms | 17 ms |
| small p95 latency | 26 ms | 13 ms | 53 ms | 48 ms |
| 2 MiB download | 4,946 KiB/s | 6,721 KiB/s | 6,990 KiB/s | 6,765 KiB/s |
| 2 MiB upload | 1,736 KiB/s | 6,472 KiB/s | 9,489 KiB/s | 9,404 KiB/s |

What is **proven** by construction and by the gates, independent of these
numbers: the per-segment 1.2 KiB stack copy was removed (the payload now goes
to the NIC straight from the send ring), Nagle is no longer forced off, and
`test-net-maturity` proves a 512 KiB upload survives 20% loss / 5%
duplication / 15% reordering byte-exact.  What is **not** claimed: a
measurable throughput or latency win over the previous kernel on this bench.
A hardware or KVM measurement is the smallest next step to settle it.

### Gate results on this milestone (2026-12-05, BIOS+UEFI, TCG)

Every gate below was run from this worktree with `QEMU_SLOTS=1` and a fresh
disk copy per run.  Exit codes are the shell's; the log is named.

| Gate | Result |
|---|---|
| `make test-net` | exit 0 |
| `make test-net-msix` | exit 0 (BIOS+UEFI) |
| `make test-net-vlan` | exit 0 (BIOS+UEFI) |
| `make test-ipv6` | exit 0 (updated V6ONLY/mapped assertions) |
| `make test-ipv4-frag` | exit 0 |
| `make test-net-sockets` | exit 0 |
| `make test-tcp-server` | exit 0 (SO_REUSEPORT second bind) |
| `make test-tcp-m4` | exit 0 after raising the post-2MSL serial bound |
| `make test-net-e1000e` | exit 0 |
| `make test-ping` | exit 0 after raising the per-command serial bound |
| `make test-settings` | exit 0 |
| `make test-wifi` | exit 0 (parser/firmware only; no hardware) |
| `make test-net-maturity` | exit 0 |
| `make test-dhcp6` | exit 0 |

Two gates needed a larger harness timeout, not a kernel change: on a loaded
TCG host the 22-line `net` transcript and the post-`sleep 65` `sockstat`
transcript can take longer than 60-90 s to drain even though the guest has
finished.  The baseline tree fails identically at the old timeout and passes
at the new one, so it is harness pacing.

### Zero-copy status

The TX path no longer copies TCP payload twice: `tcp_emit` checksums and
frames directly from the two send-ring slices (wrapped case included) and the
driver copies the frame once into a TX descriptor.  RX still copies the frame
from the driver ring into a per-batch buffer and again into the socket ring;
a true RX zero-copy path would need the socket to hold descriptors or the
NIC to DMA into per-socket pages, which needs an IOMMU-free buffer-ownership
scheme this stack does not have.  e1000/e1000e are the only NICs with checksum
offload; virtio-net negotiates no offloads.  No receive zero-copy or
scatter-gather socket buffer is claimed.

Evidence: `kernel/src/net.rs` (`SOCK_RX`, `TCP_RCV_SCALE`,
`TCP_UNSCALED_WINDOW`, `TCP_SNDBUF`, `TCP_MSS`, congestion and TIME_WAIT
constants, `tcp_emit`, `tcp_input_ack`, `tcp_receive`, `tcp_selftest`,
`net_maturity_selftest`, `NetemState`),
`tests/net/tcp_m4_test.py`, `tests/net/tcp_bench_test.py`,
`tests/net/tcp_loss_test.py`, `tests/net/sock_probe.c`,
`tests/net/net_ab_bench.py`.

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

### DHCPv6, MLD, RDNSS and dual-stack (M2)

* **DHCPv6 (RFC 8415) stateful address client:** `dhcp6` sends Solicit to
  `ff02::1:2` from UDP 546 with a DUID-LL, an elapsed-time option, an ORO for
  DNS (23) and an IA_NA with an IAADDR; it accepts Advertise and replies with
  Request, parsing IA_NA/IAADDR, lifetimes, T1/T2, status and the DNS option.
  The leased address runs DAD, gets an unsolicited NA and is committed like a
  SLAAC address. `netd` renews at T1/T2 (`dhcp6_service`). No prefix
  delegation, rapid commit, reconfigure, relay or Solicit-without-IA_NA.
* **MLDv2 (RFC 3810 subset):** joins are reported for `ff02::1` (all nodes)
  and each solicited-node group (link-local and the committed global), with
  hop limit 1; a general/group-specific query is answered for the joined
  groups. No MLDv1 host compatibility, source-specific joins, or MLD snooping
  proxy.
* **RDNSS (RFC 8106):** the first server in an RA's RDNSS option is installed
  as the AAAA resolver; a zero lifetime removes it. DNSSL and multiple
  servers are not installed.
* **AAAA resolver:** `resolve_v6` / the `resolve6` shell command send an
  AAAA/IN question through the same validated core as `resolve` (ID, response
  bit, opcode, question name, NXDOMAIN, no-record reporting); the answer is a
  16-byte address. No TCP fallback, EDNS, search domains or cache.
* **Dual-stack:** `IPV6_V6ONLY` defaults to 0. An AF_INET6 socket with it
  clear may connect to an IPv4-mapped destination; the wire traffic is real
  IPv4 from the mapped address and `getpeername` reports the mapped form.
  `IPV6_V6ONLY=1` restores the previous v6-only behaviour.
* **Path MTU for IPv6** is bounded by the 1500-byte Ethernet MTU and the
  RFC 8200 minimum link MTU (1280); ICMPv6 Packet Too Big handling is not
  implemented, so a v6 path with a smaller MTU is not discovered.

`make test-net-maturity` parses `ipv6status` (`IPV6STATUS ...`) for the MLD
report count, RDNSS install count and DHCPv6 attempt/lease counters, so a
missing feature is a visible zero rather than a prose claim.

### What is not implemented

No DHCPv6 prefix delegation/rapid commit/relay, MLDv1 host compatibility,
DNSSL, AAAA TCP fallback, IPv6 fragmentation/reassembly, jumbograms,
flow-label policy, IPsec/mobility, ICMPv6 Packet Too Big, redirects,
NAT64/464XLAT or IPv6-in-IPv4 tunnels. The only tested external path is QEMU
user-net (slirp) against a host with a global IPv6 address, with a labelled
host-`::1` fallback; this is not Internet-scale or physical-hardware IPv6.
DHCPv6 is exercised by the in-kernel parser/protocol self-test and the
`netselftest` state checks on the slirp bench, which has no DHCPv6 server: a
real server exchange requires the host-provided test peer and is called out
as untested in that configuration.

Evidence: `kernel/src/net.rs` (`ipv6_init`, `ipv6_autoconf`, `handle_ndp`,
`handle_ipv6`, `ping6_echo`, `ipv6_selftest`), `kernel/src/linux.rs`
(`sys_socket`, `inet6_sockaddr`, `socket_bind_v6`), `tests/net/ipv6_test.py`,
`tests/net/ipv6_probe.c`.

## Server sockets

TCP listeners and bound UDP sockets are exposed through the Linux ABI. Native
`bind`/`listen`/`accept` are AF_UNIX only; native AF_INET is a client API.

| Property | Value |
|---|---|
| Sockets | 1024 entries shared by TCP, UDP and netlink (`MAX_SOCKETS`); the per-socket 96 KiB RX and 24 KiB TX rings are boxed on first use, so idle slots cost only their descriptor |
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
| `net` / `ifconfig`, `net set`, `net dhcp [renew]`, `dhcp`, `net arp [flush]` | Actual driver name, link up/down and change counters, MAC/IPv4/DNS/lease/counters, checksum counters, MSI-X vector/count/EOI, static configuration, lease acquisition/renewal, ARP print/clear. |
| `net irq on\|off\|status`, `irq on\|off` | One-vector e1000e MSI-X enable/mask and truthful vector/count/EOI/masked state. |
| `net offload on\|off\|status\|selftest` | TX checksum insertion toggle, capability/counters and a bounded parser/classifier self-test (no hardware claim). |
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

## Native network tools

`/bin/ping` is the first ring-3 networking tool. It is **not** a raw-ICMP
client: ring-3 cannot open one (native `socket()` accepts only TCP/UDP, and
the native table has no `sendto`/`recvfrom`), so it issues one `SYS_PING`
(109) per probe and the kernel answers through its own tested
`ping_echo_sized`/`ping6_echo` client. `PING_REQ`/`PING_RESP` are 48/28-byte
versioned structures; see [SYSCALL_ABI.md](SYSCALL_ABI.md#kernel-mediated-ping-probe-109).

```
ping [-c count] [-s size] [-W timeout_ms] [-i interval_ms] [-4|-6] HOST
```

Defaults: 4 probes, 32 data bytes, 1000 ms timeout, 1000 ms interval. HOST
is a numeric IPv4/IPv6 literal or a hostname. A numeric literal is used as-is
and never looks anything up; a name goes through the userland resolver above
(`/etc/hosts`, then one bounded DNS A/AAAA question). A lookup failure prints
`ping: cannot resolve '<host>': <reason>` plus one line saying no probe was
sent, and exits 2 -- it is never reported as packet loss and the statistics
line is not printed. `NXDOMAIN` is named explicitly; an AAAA-only name under a
v4 request prints `no IPv4 address (AAAA-only: <addr>)`. Exit status is 0 if
at least one reply arrived, 1 if none did, and 2 for usage/ABI/resolution
errors. A kernel `EINVAL` on a request this binary built itself is treated as
an ABI mismatch (exit 2), not as packet loss.

The first line mirrors Linux's `PING host (addr) data(icmp) bytes of data.`
form and states the ICMP message size: 8 header bytes + payload for v4, and
the 48-byte ICMPv6 envelope for v6. For a name the parenthesis holds the
resolved address (`PING example.com (93.184.216.34) 32(60) ...`); for a
numeric literal it repeats the literal, as before.

Honest limits, and what the output does about each:

| Limit | Output |
|---|---|
| The stack does not record the received IPv4 TTL / IPv6 hop limit (`handle_icmp`/`handle_icmp6` keep only seq/len/tag; transmit hardcodes 64). | The reply line prints `ttl=?` / `hlim=?`. The kernel shell's `ttl=64` is a literal, not a measurement. |
| RTT is `pit::uptime_ms()` and the PIT runs at `HZ = 1000`. | Whole milliseconds only: a fast reply prints `time=0 ms`, and `rtt min/avg/max` is whole ms. No decimal digit is ever printed. |
| Reply acceptance is `(seq, payload_len, FNV-1a payload tag)`; the ICMP identifier (bytes 4..6) and the reply source address are not checked. | Not spoof-resistant. Stated in `ping --help`; see the follow-up below. |
| No `-I` source pinning beyond what the route selects, no arbitrary payload, no `-f` flood, no broadcast/multicast (the stack refuses multicast transmit). | Stated in `ping --help`. |
| IPv6 echo has no size parameter; its payload is fixed at 32 bytes. | `-6 -s N` with `N != 32` is a usage error, not a silently ignored size. |
| The accepted reply is one global slot (`NetState::icmp_*`), shared with the kernel shell's `ping`; one probe at a time. | Not observable today (native tasks and the shell are BSP-pinned and the probe blocks inside the syscall), but it is a limit, not a guarantee. |
| The userland resolver has no TCP fallback, search domains, cache, retry backoff or IPv6 nameserver; a truncated (TC) reply is reported, not retried over TCP. | `Truncated` is named in the diagnostic; `/etc/resolv.conf` is only read when `SYS_NETINFO` has no server. |

`-s` up to 8192 rides the same IPv4 fragmentation path `make test-ipv4-frag`
proves, so `ping -c 1 -s 4000 10.0.2.2` fragments the request and reassembles
the reply.

**Follow-up (not done here):** spoof resistance needs `handle_icmp` to record
the reply source (`net.rs:4090-4097`) and `ping_echo_sized` to require that
source *and* the echo identifier, not only `(seq, len, tag)`. Recording the
received TTL/hop limit is the same five-line change in the receive path.

## USB WiFi: AR9271 / ath9k_htc M0

Status: **M0 scaffold; hardware-blocked.** The driver claims the AR9271 USB
interface, can download a firmware image from the VFS, and performs the HTC
target-ready, WMI-control service-connect and WMI firmware-version exchanges.
It has **no scan, no association, no WPA2 supplicant, no key installation, no
RF transmit and no netd interface**. QEMU has no AR9271 USB device model and
this build host has no WiFi adapter, so none of the hardware path below is
claimed as end-to-end tested. The only executed evidence is the build, the
pure parser/framing tests (`tests/wifi/`, `wifi selftest`) and the existing
xHCI regressions.

### Device identity and USB transport

The Linux `ath9k_htc` id table (`drivers/net/wireless/ath/ath9k/hif_usb.c`)
is the source of truth for the AR9271 family. FerrumOS implements the same
`0cf3:9271`-class ids (plus the Netgear/AzureWave/D-Link/Ubiquiti/AVM/Philips/
AirTies variants) and rejects the AR7010 ids (`0cf3:7010`, `0cf3:7015`,
`0846:9018`, ...) because the AR7010 uses a different firmware text address.
`0cf3:20ff` is the AR9271 storage-mode personality and is not claimed as
WiFi.

The common AR9271 configuration is USB 2.0 high-speed with a
vendor-specific interface (`bInterfaceClass 0xff`, subclass 0, protocol 0)
and six endpoints; some boards expose only the required four.  `ath9k_htc`
requires the first four by endpoint number and ignores EP5/EP6:

| Endpoint | Direction | Type | Max packet | HTC pipe number | Use |
|---|---|---|---|---|---|
| `0x01` | OUT | bulk | 512 | 1 | 802.11 TX (`tx_frame_hdr`) |
| `0x82` | IN | bulk | 512 | 2 | 802.11 RX (`ath_htc_rx_status`) |
| `0x83` | IN | interrupt | 64 | 3 | HTC control / WMI responses |
| `0x04` | OUT | interrupt | 64 | 4 | HTC control / WMI requests |

Sources: `hif_usb.c` endpoint validation and pipe constants in
`hif_usb.h`; an `lsusb -v` dump of a `0cf3:9271` device confirms the six
endpoints (`EP5`/`EP6` are bulk OUT and unused by the driver).

FerrumOS parses the configuration with bounded descriptor lengths, accepts
only the four required addresses/types/sizes, and rejects a malformed or
truncated interface instead of leaving a half-claimed slot.  The xHCI
endpoint contexts carry the bulk/interrupt types, max packet sizes and the
high-speed interrupt interval; EP5/EP6 are deliberately left unconfigured.
A second AR9271 is reported and ignored (M0 drives one device).

### Firmware download

`ath9k_htc` downloads the firmware image through vendor control request
`0x30` (`FIRMWARE_DOWNLOAD`) in up to 4096-byte transfers, with
`wValue = address >> 8`.  The AR9271 image loads at `0x00501000`; after the
last chunk, request `0x31` (`FIRMWARE_DOWNLOAD_COMP`) uses
`wValue = 0x00903000 >> 8 = 0x9030` and no data.  The transfer timeout is
1000 ms in Linux; FerrumOS uses 2000 ms per chunk and bounds the whole image
to 1 KiB..128 KiB.

M0 does **not** use `include_bytes!` and does not load firmware at boot:
`usb::init` runs before `vfs::init` and before `/disk` is mounted.  The shell
command `wifi load [path]` reads the image through the existing VFS from, in
order:

1. `/disk/lib/firmware/ath9k_htc/htc_9271-1.4.0.fw` (Linux 1.4.0 path)
2. `/disk/lib/firmware/htc_9271.fw` (legacy 1.3 filename)
3. `/lib/firmware/ath9k_htc/htc_9271-1.4.0.fw`
4. `/lib/firmware/htc_9271.fw`

The source image is vendored at
`system/firmware/ath9k_htc/htc_9271-1.4.0.fw` (51,008 bytes, SHA-256
`78f7d592a95b419a02fde7440f30c606fc31a871cf0ce150ced40d4857173eb0`) with
`LICENCE.open-ath9k-htc-firmware` and `SHA256SUMS`.  The license is the
ClearBSD/BSD-3-Clause-Clear Qualcomm Atheros text plus the upstream
`NOTICE.txt` (including the eCos GPLv2 linking exception and Tensilica MIT
notice); binary redistribution is permitted with those notices.  Provenance
is `linux-firmware` `ath9k_htc/htc_9271-1.4.0.fw`, commit
`3de1c437e75320c0d2f23dc990fac741f0bcc3ca`, upstream
<https://github.com/qca/open-ath9k-htc-firmware> 1.4.0.  The default image
builder does not stage firmware; `system/firmware/ath9k_htc/README.md`
documents the `hostfs --put` command for a writable FFS2 image.

### HTC framing and target-ready handshake

HTC frames use an 8-byte big-endian header:

```text
u8 endpoint_id | u8 flags | __be16 payload_len | u8 control[4]
```

Endpoint 0 is the control endpoint.  Message ids are 1 `READY`, 2
`CONNECT_SERVICE`, 3 `CONNECT_SERVICE_RESPONSE`, 4 `SETUP_COMPLETE`, 5
`CONFIG_PIPE` (6 is the unused config-pipe response).  The HTC service id is
`(group << 8) | index`; group 1 is WMI, so `WMI_CONTROL_SVC` is `0x0100` and
the data/beacon/mgmt services are `0x0101`..`0x0108`.

After firmware download the target sends HTC `READY` on the interrupt IN
pipe.  Its 8-byte payload is:

```text
__be16 message_id (1) | __be16 credits | __be16 credit_size |
u8 max_endpoints | u8 pad
```

FerrumOS waits at most 1 s for it, validates the endpoint, message id, credit
range and endpoint count, and records the values.  It then sends
`CONNECT_SERVICE` for `WMI_CONTROL_SVC` (10-byte payload: message id, service
id, flags, dl pipe 3, ul pipe 4, metadata length 0), waits at most 1 s for
`CONNECT_SERVICE_RESPONSE`, and requires `status == 0` and an endpoint id in
`1..21`.  Finally it sends `CONFIG_PIPE` with the bulk TX pipe (1) and 33
credits for the AR9271, sends `SETUP_COMPLETE`, and issues
`WMI_GET_FW_VERSION` (`0x0003`) on the WMI endpoint.

WMI responses share the HTC payload with a 4-byte header
(`__be16 command_id | __be16 sequence`).  Event ids have bit 0x1000 set;
`WMI_TGT_RDY_EVENT` is `0x1001`.  The firmware-version reply is two big-endian
u16s and must be at least 1.3; M0 records major/minor and stops.  Every wait
is bounded (1 s per control exchange, 2 s per firmware chunk) and the
completion path never reports success early.

The Linux references are `htc_hst.h`/`htc_hst.c` (frame/message structs,
service ids, pipe mapping), `htc.h` (TX headers and RX header size) and
`wmi.h`/`wmi.c` (WMI ids, sequence matching, firmware version).

### Sources

The implementation follows these public interface definitions; no Linux
source is linked into FerrumOS.

* Linux `ath9k_htc` USB transport, device ids, endpoints and firmware
  download: <https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/net/wireless/ath/ath9k/hif_usb.c>
  and <https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/net/wireless/ath/ath9k/hif_usb.h>.
* HTC framing, target-ready, service connect and pipe mapping:
  <https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/net/wireless/ath/ath9k/htc_hst.h>
  and <https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/net/wireless/ath/ath9k/htc_hst.c>.
* TX headers, WMI ids/sequence handling and RX status layout:
  <https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/net/wireless/ath/ath9k/htc.h>,
  <https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/net/wireless/ath/ath9k/wmi.h>,
  <https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/net/wireless/ath/ath9k/wmi.c>
  and <https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/net/wireless/ath/ath9k/mac.h>.
* Scan/channel behavior (no WMI scan command; software scan via channel
  changes and probe requests): `ath9k/htc_drv_main.c`
  (`ath9k_htc_config`, `ath9k_htc_sw_scan_start`), plus `ath9k/htc_drv_txrx.c`.
* IEEE 802.11-2020 MAC frame formats, information elements, RSN and CCMP;
  IEEE 802.11i-2004 for the 4-way handshake.
* Firmware: `linux-firmware` `ath9k_htc/htc_9271-1.4.0.fw` and
  `LICENSES/LICENCE.open-ath9k-htc-firmware`; upstream
  <https://github.com/qca/open-ath9k-htc-firmware>.
* USB descriptor evidence: `lsusb -v` reports six endpoints for a
  `0cf3:9271` AR9271 adapter (EP1 bulk OUT, EP2 bulk IN, EP3 interrupt IN,
  EP4 interrupt OUT, EP5/EP6 bulk OUT).

### What M0 reports

| Command | Truthful state |
|---|---|
| `wifi` / `wifi status` | Device (slot, port, route, speed, VID:PID), interface, all four endpoints, phase, firmware bytes/path, HTC credits, WMI endpoint and firmware version |
| `wifi load [path]` | Loads the image through the VFS, downloads it, runs HTC/WMI bring-up, prints the exact failing stage on error; a retry is allowed |
| `wifi selftest` | Pure USB-config/HTC/WMI/802.11/RSN/CCMP parser and bounds matrix; prints `WIFI-SELFTEST-RC failures=N` |
| `usb` | Includes the claimed AR9271 in the device table |

No command prints a fake BSS list, association, link-up, MAC address or
traffic counter.  `net`/`ifconfig` never gains a WiFi interface in M0.

### 802.11 framing and the next data path

Data and management frames follow IEEE 802.11-2020.  The 24-byte MAC header
is frame control (2), duration (2), address 1/2/3 (6 each) and sequence
control (2).  A fourth address adds 6 bytes for WDS; QoS data adds a 2-byte
QoS control field, and an order bit adds 4 bytes of HT control.  Data payloads
use the 8-byte LLC/SNAP header (`aa aa 03 00 00 00` + EtherType).  The AR9271
reports RX frames with the 4-byte FCS included (`RX_INCLUDES_FCS`), so the
host must strip it; TX frames are supplied without an FCS and the firmware
appends it.

TX wraps the MPDU in an HTC service frame and a driver header:
`tx_frame_hdr` (12 bytes: data type, node/vif/tid, flags, key type/index,
cookie) for data/beacon queues, or `tx_mgmt_hdr` (8 bytes) for management.
RX payloads begin with the 40-byte `ath_htc_rx_status` (timestamp, length,
status/phy error, RSSI, rate, antenna, aggregation flags, EVM) followed by the
MPDU.  The Linux `wmi.h` has no high-level scan command: `ath9k_htc` scans in
software by changing the channel through register writes and sending probe
requests through the management endpoint, then filtering received beacons
and probe responses.

M0's parser accepts management and data frames, QoS/4-address lengths, FCS
inclusion, information elements and the RSN element, but it does not enqueue
or transmit anything.

### WPA2-PSK/CCMP and regulatory requirements (not implemented)

WPA2-PSK requires the RSN information element (group and pairwise cipher
suites, AKM PSK, capabilities), the 4-way EAPOL-Key handshake, and CCMP
(AES-128, 8-byte CCMP header, 48-bit PN, 8-byte MIC, replay-window checks).
The AR9271 decrypts and encrypts in its key cache; `ath9k_htc` installs keys
through register operations (which travel as `WMI_REG_WRITE`) and marks
`IEEE80211_KEY_FLAG_GENERATE_IV` for CCMP.  FerrumOS has no EAPOL supplicant,
no key-cache programming and no PN replay logic, so it must not associate or
claim encryption.  TKIP/WEP are out of scope.

RF transmission also requires the AR9271's internal EEPROM/OTP calibration
and regulatory data (MAC address, channel list, power limits, crystal/RF
calibration).  Linux reads that data and programs the regulatory domain
before enabling the radio.  M0 never enables the radio, never derives a MAC
address from EEPROM, and makes no regulatory-domain claim.  This is a
2.4 GHz 1x1 802.11b/g/n part on USB 2.0 high-speed, bus-powered (500 mA);
there is no 5 GHz, MIMO, Bluetooth coexistence or hardware-assisted scan
claim.

### Hardware status on this host (measured 2026-12-05)

`lsusb` has no USB bus at all (the workspace has no `/dev/bus/usb` and no
hot-pluggable controller), so there is no AR9271 and no USB device to claim.
QEMU has no AR9271 model either. The M0 path therefore remains
**hardware-blocked**: nothing past the parser/framing self-test can be
executed here, and this milestone makes no scan/association/WPA2/RF claim.

Manual test (the smallest next step) on a host with a real AR9271:

1. `make` and write `build/ferrum-bios.img` to a USB stick or boot it under a
   QEMU build with `-device usb-ehci` plus a USB host-controller passthrough
   that exposes the AR9271 (QEMU cannot emulate the radio itself).
2. `hostfs --image ffs2.img --put system/firmware/ath9k_htc/htc_9271-1.4.0.fw
   /lib/firmware/ath9k_htc/htc_9271-1.4.0.fw`
3. In the guest: `usb` (expect the `0cf3:9271` row and four endpoints),
   `wifi load` (expect `WMI-ready` and the firmware version), then
   `wifi selftest` (`WIFI-SELFTEST-RC failures=0`).
   Anything past `WMI-ready` is unimplemented, not hardware-blocked; the RF
   path needs the EEPROM/OTP calibration and regulatory programming listed
   under "Next milestones".

### Next milestones

1. **HTC/WMI scan:** read EEPROM/OTP calibration and the MAC address, program
   the regulatory domain, connect `WMI_MGMT_SVC` and the four data services,
   set a channel through register writes, send a probe request, receive
   beacons/probe responses, strip FCS, parse IEs, deduplicate BSS entries and
   expose only observed results.
2. **802.11 RX/TX:** `tx_frame_hdr` queueing (BE/BK/VI/VO), 40-byte RX status
   handling, sequence numbers, retry/aggregation policy, and only then a
   `netd` interface with real Ethernet-encapsulated data.
3. **WPA2-PSK/CCMP:** a user-space supplicant (EAPOL-Key 4-way), key-cache
   programming through `WMI_REG_WRITE`, CCMP PN/MIC/replay, group-key
   handling and deauthentication.
4. **Native control surface:** a cfg80211-*like* native API and shell
   commands (`wifi scan`, `wifi connect`, events), designed as a FerrumOS
   interface, not a Linux cfg80211/mac80211 import.  A network interface is
   registered only after the data path works.
5. **Alternative user-space driver domain:** an IOMMU-backed device domain
   that owns the xHCI function and DMA mappings, with the kernel providing
   only message passing and interrupt delivery.  This is the containment path
   for a large, firmware-driven WiFi stack; it is not implemented (the tree
   has no IOMMU today).

**Explicitly rejected:** importing the Linux mac80211/cfg80211 stack, GPL
wireless drivers or Linux module ABI into the kernel.  The AR9271 code here is
a clean-room implementation of the documented USB/HTC/WMI/802.11 interfaces;
no Linux source is linked.  A future port must keep the same boundary or move
the driver into the IOMMU-backed user-space domain.

Evidence: `kernel/src/wifi.rs` (pure parsers/framing/selftest),
`kernel/src/usb_wifi.rs` (firmware/VFS policy, HTC/WMI state machine,
diagnostics), `kernel/src/usb.rs` (xHCI claim, endpoints, transport),
`kernel/src/shell.rs` (`wifi` command), `tests/wifi/` (host unit tests,
firmware provenance) and `tests/wifi/wifi_boot_cases.txt` (serial selftest).

## Limits and explicit gaps

| Item | Limit |
|---|---|
| Sockets | 1024 table entries (TCP/UDP/netlink; diagnostics report 64 rows), each live TCP socket 96 KiB RX + up to 24 KiB TX, allocated lazily |
| Link | Ethernet MTU/frame 1500/1518; two NICs and eight software 802.1Q VLANs; debounced driver-side link reporting; no jumbo frames, QinQ, hardware VLAN offload, bonding/bridging, PPPoE, 802.1X or asynchronous link-state notifications to userspace |
| IPv4 | bounded UDP/ICMP fragmentation (8192-byte cap, 4 slots); ICMP destination-unreachable/time-exceeded mapped to the quoting socket and "fragmentation needed" lowers the PMTU; no DF egress bit, raw sockets, multicast groups or IP-option preservation |
| TCP | SACK-permitted and peer-block honouring (no own selective-hold queue); no timestamps, delayed-ACK timer or SYN cookies; keepalive exists; cwnd capped at the 24 KiB queue |
| Bounds | 10 consecutive RTO events or 15 s orphan cap; TIME_WAIT 60 s with 16 holds; backlog 4; recv/accept 60 s, send 10 s |
| IPv6 | DHCPv6 stateful address + T1/T2 renewal, MLDv2 host reports, RDNSS, AAAA resolver, v4-mapped dual-stack; no PD/relay, fragment reassembly, ICMPv6 Packet Too Big, IPsec, mobility, NAT64 |
| Options | SO_RCVBUF/SO_SNDBUF, SO_LINGER, SO_KEEPALIVE(+TCP_KEEP*), TCP_NODELAY, TCP_CORK, TCP_MAXSEG, SO_REUSEPORT groups, IP_MTU_DISCOVER, IP_PKTINFO/IPV6_PKTINFO cmsg, IPV6_V6ONLY; a protocol-mismatched option is ENOPROTOOPT |
| Faults | in-kernel deterministic loss/dup/reorder injector (`netem`), not a QEMU device; it models egress only |
| DNS | kernel `resolve` is A-only; the `/bin/ping` userland resolver adds A/AAAA with `NXDOMAIN`/`NoRecord`/rcode/timeout reporting, but has no TCP fallback (TC is reported, not retried), no search domains, no cache and no IPv6 nameserver |
| Netlink | read-only link/address/route dumps; no configuration or event groups |
| Driver | one queue per NIC (two NICs total), polled `netd` (250 ms link sampling); e1000e may use one shared MSI-X vector for notification only; IPv4 TCP/UDP checksum offload on e1000/e1000e; no per-queue vectors, TSO/LRO, RSS, multi-queue or hardware VLAN filtering; e1000/e1000e, modern virtio-net and RTL8139 only; AR9271 USB WiFi is an M0 scaffold with no scan, association, key installation, RF TX or netdev registration |
| Namespaces | no network namespace (`CLONE_NEWNET`/`setns` are rejected) |

**Not claimed:** Linux TCP parity, hardware NIC validation, Internet-scale
routing, IPv6 certification or line-rate performance. All tests run under QEMU
TCG in this workspace (no `/dev/kvm`).

## Test gates

| Target | Evidence |
|---|---|
| `make test-net`, `test-net-e1000e` | BIOS e1000 (and QEMU 82574L/e1000e): actual driver label, boot `net`, DHCP + renew, static set, 3/3 ping, ARP inspect/flush, HTTP 200, native `nettest` socket path three times, DNS A (when the host resolver is available). |
| `make test-net-msix` | BIOS+UEFI e1000e: `irq on` one-vector MSI-X with nonzero cause/EOI counts, polled `irq off` comparison, TX offload/fallback and RX good counters, host pcap checksum verification, raw-socket valid/corrupt RX injection and malformed-frame bounds; plus a truthful no-MSI-X e1000 boot. |
| `make test-net-rtl8139` | BIOS+UEFI RTL8139 via explicit `-netdev user,id=net0 -device rtl8139,netdev=net0`: driver label, DHCP/ping/HTTP, native socket path, QEMU-monitor link down/up recovery and DHCP-on-link-up. |
| `make test-net-link` | BIOS+UEFI e1000e and virtio-net: QMP `set_link` down/up transcript, debounced `link down`/`link up`, TX failure while down, DHCP recovery and 3/3 ping after up. |
| `make test-settings` | BIOS e1000: one disposable image booted twice (defaults/GET/SET, hostname apply via `SYS_HOSTNAME`, bounded DHCP, static apply, invalid-argument exit statuses, store mode 0644/0755, reboot persistence and `netd` boot re-apply), a QMP carrier-down `ENETDOWN` check and a no-DHCP-server boot proving the `ETIMEDOUT` errno and fallback. |
| `make test-ping` | BIOS e1000: `/bin/ping` reply/no-fabricated-TTL, 4000-byte fragmentation, bounded loss, `/etc/hosts` name resolution for `localhost` with no DNS, a real A lookup for `google.com` (or the specific lookup error when the sandbox has no host DNS), `NXDOMAIN` for a `.invalid` name with exit 2 and no statistics line, `::1` ICMPv6, and the numeric/`-6` usage paths. |
| `make test-net-vlan` | BIOS+UEFI two e1000/e1000e NICs on separate user-net subnets: per-interface DHCP/ARP/ICMP/TCP/HTTP, `net route` on-link/default-gateway selection and n0-down failover, per-NIC filter-dump proof of zero cross-interface ARP. Second boot with one NIC on a QEMU socket netdev and a bounded Python L2 peer (DHCP/ARP/ICMP, untagged 10.0.9.0/24 + VID 100 10.0.100.0/24): tag insertion/stripping, per-VLAN DHCP/ARP/ping, 1480-byte tagged frame, 2 tagged-frame drops, 8-VLAN bound, and no reply to untagged-to-VLAN, tagged-to-untagged, VID 200 or VID 4095 probes. |
| `make test-virtio-net` | BIOS+UEFI modern virtio-net: features, queues via QMP, DHCP, ICMP, HTTP, IPv6 loopback regression. |
| `make test-net-sockets`, `test-tcp-server`, `test-linux` | Linux poll/select and `getaddrinfo`; guest listener/UDP matrix, a successful second `SO_REUSEPORT` bind, and host→guest HTTP through `hostfwd`; broader Linux ABI socket regression. |
| `make test-tcp-m4` | Window scaling, 8 KiB scaled transfer, TIME_WAIT 2MSL expiry, duplicate FIN, reuse rules. |
| `make test-net-maturity` | `netselftest` (SACK negotiation, Nagle/cork, keepalive values, option matrix, UDP ICMP error, PMTU need-frag, netem ratios), a 512 KiB upload through 20% loss/5% dup/15% reorder, `netem off` repeat, Linux-ABI option round-trip and UDP ECONNREFUSED probe, `ipv6status` counters. |
| `make test-net-ab` | Small-request mean/p95 latency and 2 MiB download/upload throughput against a host server, before/after table. |
| `make test-ipv6` | BIOS e1000/slirp: link-local, RS/RA SLAAC, DAD, `ping6 ::1`/`fe80::2`/`fec0::2`, `ipv6selftest`, AF_INET6 and netlink probes, external TCP against a host IPv6 server (or labelled fallback), and the updated Linux V6ONLY (default 0, both setsockopt values, mapped-loopback ECONNREFUSED) assertions. |
| `tests/wifi/run.sh` | Host-only AR9271 parser/framing tests and vendored-firmware SHA-256/license check; no hardware. |
| `wifi selftest` | In-kernel pure USB-config/HTC/WMI/802.11/RSN/CCMP bounds matrix; no device or RF. |

Evidence: `tests/net/`, `tests/virtio/virtio_net_test.py`,
`tests/linux/socket_poll_probe.c`, `tests/linux/getaddrinfo_probe.c`,
`tests/net/ipv6_test.py`, `tests/net/ipv4_frag_test.py`,
`tests/net/msix_offload_test.py`, `user/programs/fragtest.rs`, `tests/net/netlink_probe.c`, `Makefile` recipes.
