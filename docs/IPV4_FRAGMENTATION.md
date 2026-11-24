# IPv4 fragmentation and reassembly (M1)

FerrumOS now fragments large outbound IPv4 UDP and ICMP datagrams and
reassembles inbound IPv4 fragments.  IPv6 fragmentation is still rejected by
`handle_ipv6`; that behaviour is unchanged and intentionally out of scope.

## Outbound

`send_ip_parts_from` is the single transmit entry point for UDP, ICMP and TCP.
For a destination on the wire it uses a 1500-byte IP MTU:

- UDP and ICMP payloads up to `IPV4_MAX_PAYLOAD` (8192 bytes including the
  protocol header) are split into 1480-byte fragments.  1480 is 8-byte
  aligned, so the 13-bit fragment-offset field is exact.
- Every fragment of one datagram shares `n.ip_id`; the ID advances once per
  datagram, preserving the historical one-increment-per-send behaviour.
- Non-final fragments set MF (`0x2000`), all fragments carry the byte offset
  divided by eight, DF is clear on fragments, and each fragment gets a fresh
  IPv4 header checksum.
- TCP is not fragmented here.  The TCP layer advertises and obeys its MSS
  (`TCP_MSS = 1200`); a TCP segment that does not fit the link is refused
  rather than silently fragmented.  This keeps the DF/MSS contract intact.
- `ping <ip> [bytes]` accepts 8..=8192 payload bytes and verifies the echo
  reply length and an FNV-1a payload tag, so a short or truncated reply cannot
  count as success.
- Native/Linux UDP writes are one datagram per `send`/`sendto`.  The syscall
  layer no longer splits a 4000-byte UDP write into 2048-byte pieces; IP
  fragmentation preserves the application-visible datagram boundary.

## Inbound reassembly

`handle_frame` validates version, IHL, total length, reserved flag and the
IPv4 header checksum, then sends any non-atomic fragment to
`handle_ipv4_fragment`.

- The key is `(src, dst, protocol, IP ID)`.  First, middle and last fragments
  may arrive in any order; completion requires exact byte coverage.
- Only UDP and ICMP fragments are reassembled.  TCP fragments are dropped with
  `drop_proto` instead of being passed to TCP as a partial segment.
- Fragments for non-local destinations are dropped unless they are the first
  fragment of a DHCP reply (port 68), which may target the address being
  offered before it is configured.
- The policy is strict fail-closed: any overlapping byte, even an identical
  duplicate, drops the entire datagram.  A conflicting total length, a
  non-final fragment whose payload is not a multiple of 8, an offset beyond
  the cap, an oversized datagram and a zero-length fragment are all dropped.
- Bounds: four concurrent datagrams, 32 KiB of fixed reassembly buffers
  (`4 x 8192`), an 8192-byte datagram cap and a 30-second expiry.  Entries are
  expired on every fragment and from the network poll loop; slot pressure
  drops the new datagram instead of growing memory.
- On completion the contiguous payload is delivered through the existing
  `handle_udp`/`handle_icmp` functions with the original source, destination
  and protocol.  UDP and ICMP checksums are validated over the reassembled
  bytes; a bad checksum is dropped, not truncated.

## Diagnostics

`net` prints two lines beginning `ipv4 frag ...` with transmit datagram and
fragment counts, receive fragments, successful reassemblies, active entries,
successfully reassembled bytes, and every drop counter.  The buffer bound is
structural: four static slots of 8192 bytes each.  `ipv4fragselftest` drives
synthetic fragment lists through the real `handle_frame` path and reports
`IPV4-FRAG-SELFTEST-OK|FAIL` plus a final `IPV4-FRAG-SELFTEST-DONE
failures=N`.

## Evidence

`make test-ipv4-frag` runs `tests/net/ipv4_frag_test.py`:

1. `ipv4fragselftest` proves out-of-order UDP reassembly (with checksum), a
   fragmented ICMP echo request/reply with the full payload, overlap/duplicate,
   bad header checksum, unaligned MF fragment, offset/cap rejection,
   conflicting total length, four-slot pressure, expiry, TCP/foreign fragment
   rejection and reassembled-UDP-checksum rejection.
2. `ping 10.0.2.2 4000` sends three 4000-byte ICMP requests through the real
   e1000.  QEMU slirp reassembles the guest's three fragments and returns
   fragmented 4000-byte replies, which the guest reassembles and verifies.
3. A native `/bin/fragtest 10.0.2.2 <port> 4000` sends one 4000-byte UDP
   datagram to a host UDP echo server.  The host must see exactly one
   4000-byte datagram, and the guest must reassemble the echoed 4000-byte
   reply.
4. `net` proves `tx_datagrams/tx_fragments/rx_fragments/reasm_ok` moved and
   that no active reassembly entry leaked.

## Honest gaps

- No PMTUD/ICMP "fragmentation needed" handling and no DF probing.
- No IPv6 fragmentation/reassembly; IPv6 fragment headers remain rejected.
- Inbound IP options are validated for length/checksum but not preserved in
  the reassembled payload handed to UDP/ICMP (options are not meaningful to
  those handlers at this layer).
- The 8192-byte cap is deliberately smaller than the 65,535-byte IPv4 maximum.
- No hardware validation; QEMU TCG is the test machine.
