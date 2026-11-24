# AF_INET server sockets

Status: implemented for IPv4 TCP listeners and bound UDP sockets through the
native polled e1000 stack.  QEMU is the test bench; the same code paths run on
hardware with an e1000-compatible NIC.

NIC coverage: the shared driver matches the Intel 8254x family and the 82574L
(`8086:10D3`, QEMU `e1000e`).  `make test-net-e1000e` boots
`-nic user,model=e1000e` and proves DHCP, three ICMP replies, HTTP and DNS just
like the default `make test-net` e1000 gate.  This is a QEMU model result, not
physical 82574L validation; there is no MSI/MSI-X, advanced-descriptor,
checksum-offload, VLAN or physical link-training work.  This is not a full TCP implementation
and does not claim IPv6, raw sockets, TCP options negotiation, or
high-performance accept scaling.

## Linux ABI surface

`kernel/src/linux.rs` now maps AF_INET (`socket(AF_INET, ...)`) descriptors to
the native socket table for:

| Call | Behaviour |
| --- | --- |
| `bind` | `0.0.0.0`, the interface address (`10.0.2.15` by default), or `127.0.0.0/8`; port 0 requests an ephemeral port. A conflicting same-protocol port returns `EADDRINUSE`; a foreign address returns `EADDRNOTAVAIL`. |
| `listen` | TCP only. `backlog` is clamped to 1..4; `listen(fd, 0)` still admits one connection. UDP returns `EOPNOTSUPP`. |
| `accept` / `accept4` | Pops an established child. Blocking waits are bounded at 60 s and poll the NIC; `SOCK_NONBLOCK` returns `EAGAIN`. `accept4` applies `SOCK_CLOEXEC`/`SOCK_NONBLOCK` to the new descriptor; the child does not inherit the listener's nonblocking state. UDP returns `EOPNOTSUPP`, a non-listening TCP socket `EINVAL`. |
| `getsockname` / `getpeername` | Bound local address/port; wildcard stays `0.0.0.0` until a connection chooses a concrete address. Unconnected sockets return `ENOTCONN` from `getpeername`. |
| `poll` / `select` / `epoll` | A listener is readable when its accept queue is non-empty; accepted sockets report normal data/EOF/writable state. |
| `shutdown` | Basic `SHUT_RD`/`SHUT_WR`/`SHUT_RDWR`: write shutdown sends FIN and marks the socket, read shutdown makes `recv` return 0. No full half-close state machine. |
| `sendto` / `recvfrom` (UDP) | `sendto` on a bound-but-unconnected datagram socket keeps the local port and does not permanently connect it, so one server can answer many clients. `recvfrom` reports the actual datagram source. |
| `setsockopt` / `getsockopt` | `SO_REUSEADDR` and `SO_REUSEPORT` are stored and reported; both are accepted, but duplicate binds still return `EADDRINUSE` (there is no REUSEPORT load balancing). `SO_ACCEPTCONN`, `SO_TYPE`, `SO_ERROR`, buffer sizes, timeouts, linger and common `IPPROTO_IP`/`IPPROTO_TCP` knobs are answered or accepted as no-ops. Unknown option numbers return `ENOPROTOOPT`. |

AF_UNIX `bind`/`listen`/`accept`/`connect`/`shutdown`/socket-option behaviour
is unchanged.

## Native stack design

- `MAX_SOCKETS` is 16. A listening socket occupies one slot; half-open
  (`SYN_RCVD`) and established children each occupy a slot as well.
- `listen(fd, backlog)` sets a bounded `MAX_BACKLOG` (4) accept queue stored in
  the listener. A SYN that arrives when the queue is full is dropped so the
  peer retransmits; kernel memory cannot grow with connection count.
- A bare SYN for a listening port creates a half-open child with a random ISS,
  sends SYN-ACK, and leaves the listener untouched. The final ACK moves the
  child to `ESTABLISHED` and appends it to the listener queue.
- Exact connection demultiplexing is by `(local_port, remote_ip, remote_port)`.
  Multiple listeners on different ports and multiple accepted children sharing
  the listener's local port therefore coexist correctly.
- SYN-ACK is retransmitted once per second (up to four times) and half-open
  children expire after 30 s.
- Closing an accepted connection does not immediately free its slot when data
  or FIN may still be unacknowledged. The socket becomes an fd-less orphan and
  retransmits its last payload/FIN until the peer ACKs it, with a 15 s cap.
  This prevents a lost final HTTP response on a loaded slirp/TCG link from
  disappearing when the server calls `close()`.
- Guest-internal loopback: traffic to the interface address or `127.0.0.0/8`
  is dispatched directly back through the IPv4 receive path with the correct
  source address and checksums. It never needs ARP or the NIC, so a server and
  client in two guest processes work without QEMU hostfwd.
- UDP `bind` owns a local port; datagrams to that port are queued in the bound
  socket. Connected UDP sockets still filter by peer; unconnected sockets
  accept from any source and remember the last sender for `recvfrom`.
- Ephemeral allocation walks 49152..65535 and skips every port already
  reserved by a bound, listening, connected, or accepted socket.

### Listener/close rules

Accepted children set `parent = NO_PARENT`, so closing the listener leaves live
accepted connections alone. Closing a listener resets (RST) half-open and
queued-but-not-accepted children. A reset while a child is still queued is
noticed by `accept`, which releases the orphaned table slot. Retransmission and
FIN/RST processing always index an exact child, never the listener slot.

## Tests

`make test-tcp-server` (BIOS, q35, e1000, TCG) runs
`tests/net/tcp_server_test.py`, which builds and injects the static glibc probe
`tests/net/tcp_server_probe.c`:

1. Guest loopback (forked server/client processes):
   - two TCP listeners on different ports;
   - bind conflict/`EADDRINUSE`, UDP/TCP same port, duplicate UDP bind;
   - `SO_ACCEPTCONN`, `SO_REUSEADDR`/`SO_REUSEPORT`, unsupported option errors;
   - nonblocking accept `EAGAIN`;
   - listener `poll`/`select` readability before accept;
   - `accept4(SOCK_NONBLOCK|SOCK_CLOEXEC)` flags;
   - accepted-child poll readiness and ephemeral port skipping;
   - three concurrent connections on one listener plus a second listener;
   - UDP bind, sendto/recvfrom echo with source address check;
   - `shutdown(SHUT_WR)` EOF and listener-close reset of a queued child.
2. Host to guest through
   `-nic user,model=e1000,hostfwd=tcp:127.0.0.1:<host>-:8080`:
   - host `curl` GET `/` returns `FERRUM-TCP-OK`;
   - keep-alive: 200 then 404 on one connection;
   - `curl` GET `/missing` returns 404;
   - three concurrent host connections;
   - the guest server reports six connections / seven requests and exits 0.

Evidence is written to `build/tcp-server-test.log` and the probe's serial
markers (`TCP-PROBE-OK`, `TCP-GUEST-OK`, `TCPD-REQ`, `TCPD-DONE`).

## Explicit limits

- IPv4 only; no IPv6, raw sockets, IP options parsing, fragments.
- No `SO_REUSEPORT` listener groups or load balancing.
- No SYN cookies; half-open state is bounded by the socket table and timeout.
- RFC 7323 window scaling and a 60 s TIME_WAIT hold live in the shared TCP
  path and are documented in `docs/NETWORKING.md`; this probe does not
  exercise the TIME_WAIT reuse path itself.
- No SACK, delayed ACK, or general TCP option negotiation beyond MSS and
  window scale. In-order receive only; out-of-order data is ACKed at the last
  contiguous byte and left to peer retransmission.
- A 24 KiB send queue with Reno congestion control and RTO/fast retransmit;
  this is not a full modern loss-recovery implementation.
- Half-close handling is deliberately basic (see `shutdown` above).
- Polled single-queue NIC path; no MSI/interrupts, no accept scaling.
- `SO_REUSEADDR` allows rebinding a port whose previous connection is in
  TIME_WAIT, but not one with a live accepted child; close the accepted
  sockets first.
