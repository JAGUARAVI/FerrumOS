# FerrumOS networking: TCP windows, scaling, congestion and teardown

Status: **implemented and measured on QEMU TCG (e1000)**.  This document
describes the TCP/driver changes on top of the polled IPv4/IPv6 stack and the
limits that remain.  It is not a claim of Linux TCP parity.

## What changed

### TCP receive window

* The per-socket receive ring is **96 KiB** (`SOCK_RX = 96 * 1024`).  RFC 7323
  window scaling is offered in every SYN/SYN-ACK with shift 1, so the 16-bit
  header field carries 49,152 and the peer may keep **98,304 bytes** in flight.
  A peer that does not echo the window-scale option gets a **32 KiB logical
  window** that shrinks as receive data is buffered — the exact pre-M4
  behaviour, and the measured-fast path against QEMU slirp.  The stack never
  advertises more than the ring holds.
* Every ACK advertises the **actual free space** in the ring
  (`SOCK_RX - rx_count`), rounded down by the negotiated shift (at most one
  byte per 2-byte granule).  The old code advertised a constant 8192 even when
  the ring was full, which invited the peer to send data that had to be
  dropped.
* `recv(2)` sends a **window update** when the application drains the ring and
  the last advertised window was below two MSS.  Without this a single lost
  update would stall the stream until the peer's persist timer.
* In-order receive only: out-of-order segments are ACKed but not queued (no
  SACK, no reassembly queue).  A lost segment still costs a go-back-N
  retransmission.

### Window scaling (RFC 7323)

* The SYN and SYN-ACK carry the **window-scale option** (kind 3, shift 1,
  padded with a NOP), announced next to the MSS option.  The window field in
  those two segments is never scaled, so the initial advertised window is the
  unscaled 65,535; the first ordinary ACK carries the scaled 49,152 field
  (98,304 bytes).
* The peer's SYN/SYN-ACK option is parsed and its shift is stored per
  direction: `snd_scale` for the peer's advertised window and `rcv_scale` for
  ours.  The third ACK and every later segment are scaled.  If either side omits
  the option both shifts are forced to 0 and the connection stays at the
  16-bit limit; no direction is scaled on its own.
* The peer's shift is clamped to 14 (the RFC ceiling).  Option parsing is
  bounds-checked against the data offset, and malformed lengths stop the walk
  instead of reading past the header.  The peer's MSS option is also parsed and
  bounds our segment size (clamped to 64..1200); a missing MSS leaves the
  existing 1200-byte default.
* Zero-window probes and the send-window update gate use the **scaled** byte
  count, so a peer that shrinks or reopens its window behaves exactly as it did
  without scaling.  `sockstat` prints the negotiated scales and both window
  values for field diagnosis.

### TCP send queue and congestion control

* Each TCP socket has a bounded **24 KiB send queue** (`snd_buf`) with a
  24-entry segment record ring.  `send(2)` copies into the ring and reports a
  short write past the bound; it waits (bounded) for space instead of failing
  when the peer window is closed.
* Multiple segments may be in flight.  `snd_una`/`seq`/`snd_end` track
  cumulative acknowledgement, the next byte to transmit and the end of queued
  data; segment records carry the transmit time and a Karn flag.
* **Congestion control:** bounded initial window of 4 MSS, slow start up to
  `ssthresh` (64 KiB), Reno AIMD (`cwnd += MSS*MSS/cwnd` per ACK) above it,
  `cwnd` capped by the 24 KiB queue.  Loss events are
  * **RTO:** `ssthresh = max(inflight/2, 2*MSS)`, `cwnd = MSS`, rewind
    `seq = snd_una`, retransmit (the payload is already in the ring, so no
    retransmit copy buffer exists);
  * **3 duplicate ACKs:** the same threshold update plus an immediate
    retransmit of the oldest unacknowledged segment.
* **RTT/RTO:** RFC 6298 SRTT/RTTVAR from non-retransmitted segments (Karn),
  clamped to 200 ms .. 3 s, with exponential backoff capped at 5 doublings.
* **Bounded retransmission:** after `TCP_MAX_RTO_EVENTS` (10) consecutive
  timeout recoveries without an ACK advance the connection is reset and the
  socket reports EOF instead of retrying forever.  A closing socket without a
  descriptor also stays bounded by `TCP_ORPHAN_MS` (15 s).
* **Loopback is neutral:** traffic to 127.0.0.0/8 or `::1` bypasses `cwnd`
  (it still obeys the peer window and the queue bound), because a directly
  delivered packet has no queueing or loss to control.
* **FIN ordering:** a FIN is queued (`fin_pending`) and only emitted after
  every queued byte has been transmitted, so it never overtakes unsent data.

### Close state machine and TIME_WAIT

* The active closer tracks **FIN_WAIT_2**: after its FIN is acknowledged it
  keeps the slot (without a descriptor) waiting for the peer FIN, bounded by
  `TCP_FIN_WAIT2_MS` (60 s, Linux `tcp_fin_timeout`).  A simultaneous close
  records `fin_seen` and enters TIME_WAIT when the acknowledgement of our FIN
  arrives.
* When the peer FIN is received in FIN_WAIT the socket enters **TIME_WAIT**
  for `2 * TCP_MSL_MS` = **60 s** (MSL 30 s, matching Linux's
  `TCP_TIMEWAIT_LEN`).  The state is checked once per poll; no timer is armed
  per connection and there is no timer storm.
* A **duplicate FIN** in TIME_WAIT is acknowledged again and restarts the 2MSL
  timer; ACKs, data and RSTs are absorbed without disturbing the hold.
* A **new SYN for the same 4-tuple** releases the TIME_WAIT entry and is then
  handled by the normal listener/fresh-SYN path (RFC 1122 4.2.2.13).  On the
  client side a live incarnation is preferred over a TIME_WAIT holder when
  demultiplexing a SYN-ACK, so reconnecting from the same local port works.
* `bind()` to a port held only by TIME_WAIT fails with `EADDRINUSE` unless the
  new socket set `SO_REUSEADDR`, which is the Linux rule.  Closing a
  descriptor that is already in TIME_WAIT does not shorten the hold.
* TIME_WAIT is bounded by the socket table: at most **16** simultaneous holds
  (`TCP_TIME_WAIT_MAX`); the oldest is released when a new hold or a new
  socket allocation needs the slot.  RFC 793 permits shortening 2MSL under
  resource pressure, and Linux has the analogous `tcp_max_tw_buckets`.
* `sockstat` (shell) and the `net` summary expose every TCP state, including
  TIME_WAIT age, negotiated scales and both window values; the kernel
  `tcpselftest` command exercises the whole sequence over loopback.

### NIC RX batching and TX completion

* `poll()` now drains up to **4 frames per driver call and 32 frames per
  poll**, and the drivers return *every* completed frame in the batch.  The
  previous e1000 path drained all DD descriptors but copied only the first
  frame, silently discarding every other frame in the same ring pass; the
  captured baseline pcap shows exactly that (peer segments 1441:2881,
  4321:5761, ... dropped, peer RTOs of 1.5-12 s, MSS/window collapse).
* e1000 TX keeps up to 32 descriptors in flight and **reclaims completed
  descriptors lazily**; it only waits (2 ms bound) when the ring is completely
  full.  The old path spun up to 10 ms *per frame* for the DD bit while
  holding the global network lock.
* virtio-net TX tracks completion per descriptor (`tx_done`) because
  used-ring completions are not ordered, and waits (5 ms bound) only for the
  specific descriptor that is about to be reused.  The old path waited up to
  250 ms for every frame.
* **Copy reduction:** frames are built directly in the NIC DMA buffer from
  header/payload pieces (`transmit_parts`), so a TCP payload is copied
  app→send-ring and send-ring→DMA (two copies) instead of
  app→send-buffer→TCP-segment→frame→DMA (three on send in the old path).
  TCP checksums are accumulated across the header and payload pieces without
  assembling them.
* **The e1000 receive ring is 128 descriptors (256 KiB).**  A scaled peer may
  have 98 KiB in flight, which does not fit the old 32-descriptor (64 KiB)
  ring.  The first M4 revision also advertised a *constant* 65,535-byte
  unscaled window against the 96 KiB socket ring; that let the peer overrun
  (capture: 322 duplicate payload segments, 22.9 s for a 2 MiB download).
  The unscaled path now uses the original shrinking 32 KiB logical window, the
  ring covers the scaled window, and `net` reports the e1000
  `rx_missed`/`rx_no_buffers` counters so a hardware overrun is visible.
* RX still copies NIC DMA → kernel batch buffer → socket ring (two copies);
  a true zero-copy RX path would need the protocol handler to run directly on
  the driver's DMA buffer and is not implemented.

## Locking and remaining limits

`NET_LOCK` is still a single `IrqSpinLock` around the whole stack, and it is
still **not sleepable**: `poll()` holds it for one MMIO/DMA batch plus one
frame's protocol handling; `transmit_parts` holds it for one descriptor post
(and the bounded ring-full wait).  `send(2)` and `recv(2)` drop the lock
between poll/sleep iterations.  Consequences:

* One TCP connection cannot use more than one CPU, and all sockets share the
  poll path.
* There are no socket wait queues yet: blocking `send`/`recv` polls the NIC
  every 2 ms, which bounds wakeup latency to roughly one timer tick plus the
  poll loop.
* The e1000 driver is still polled (no MSI/MSI-X), one queue, 32 descriptors,
  no checksum/TSO offload, and TX completion is reclaimed by polling.

## Limits (explicit)

| Item | Value | Notes |
|---|---|---|
| Advertised receive window | 96 KiB (49,152 field << 1) | RFC 7323 scaling; unscaled peers get a shrinking 32 KiB logical window |
| Receive scaling | shift 1 | offered in every SYN/SYN-ACK; peer shift clamped to 14 |
| Send queue | 24 KiB | short write past the bound; blocking wait polls |
| MSS | 1200 | peer MSS option honored when smaller; slirp sends 1440 |
| Initial cwnd | 4 MSS | slow start to 64 KiB ssthresh, Reno AIMD |
| RTO | 200 ms - 3 s | SRTT/RTTVAR, 5-doubling backoff cap |
| Retransmission bound | 10 RTO events | then reset + EOF |
| TIME_WAIT | 60 s (2 x MSL 30 s) | oldest hold evicted past 16 simultaneous entries |
| FIN_WAIT_2 | 60 s | fd-less active closer waiting for the peer FIN |
| RX batch / poll budget | 4 frames / 32 frames | per driver call / per `poll()` |
| e1000 RX ring | 128 x 2048 B (256 KiB) | covers the full advertised window; 32 frames overflowed 64 KiB |
| TX ring | 32 descriptors | lazy completion, 2 ms full-ring bound |
| Sockets | 64 | fixed table; 96 KiB RX + 24 KiB TX per socket |

## Measurement

`tests/net/tcp_bench_test.py` (with `tests/net/tcp_bench_probe.c`) boots the
BIOS image on QEMU TCG, injects a static glibc probe and transfers N KiB
download + N KiB upload over one TCP connection to a host HTTP server behind
slirp.  It runs the kernel `http` client first as a connectivity check and
captures the guest's frames with QEMU `filter-dump`; rates are computed from
the host capture timestamps (`tcpdump`/pcap), because the guest
`CLOCK_MONOTONIC` loses ticks when TCG starves the vCPU (the probe's own
numbers are kept in the JSON for reference only).

Command (same worktree; `--artifacts` boots a saved build for A/B):

    python3 tests/net/tcp_bench_test.py --size-kib 2048 --label after
    python3 tests/net/tcp_bench_test.py --artifacts build/ab-before \
        --size-kib 2048 --label before

### TCP M4 gate: window scaling, TIME_WAIT and the e1000 ring

`make test-tcp-m4` (`tests/net/tcp_m4_test.py`) boots one BIOS image with an
e1000 NIC and runs four checks in the same session:

1. `tcpselftest` (kernel shell command): a real loopback handshake between two
   kernel sockets negotiates shift 1 in both directions, the client advertises
   98,304 bytes, the server sees that scaled peer window, 8 KiB crosses the
   scaled path, the accepted child becomes the active closer and enters
   TIME_WAIT, an injected duplicate FIN restarts the 2MSL timer, binding the
   port needs `SO_REUSEADDR`, and a new SYN with the same 4-tuple replaces the
   hold and completes a second connection.
2. `sockstat`: the TIME_WAIT row is visible with `ws=1 scales=1/1`, both
   window values and its age.
3. Host interop: `linux /disk/bin/tcpbench 10.0.2.2 <port> 2097152` transfers
   2 MiB each way while QEMU `filter-dump` captures the frames.  The test
   reads the guest SYN's option block from the capture (MSS 1200, window scale
   shift 1) and then checks the guest's scaled window if the peer echoed the
   option.  **QEMU slirp does not echo window scaling** (its SYN-ACK carries
   only MSS 1460), so on this bench the correct result is the unscaled
   65,535-byte fallback; the >65,535 negotiation is proven by the loopback
   self-test.  The capture is also checked for receive-drop retransmissions.
4. `sleep 65000` + `sockstat`: the 2MSL hold has expired and no TIME_WAIT row
   remains.

Measured on the final branch (BIOS, QEMU TCG, e1000, slirp; two consecutive
runs):

| Check | Result |
|---|---|
| `tcpselftest` | `failures=0`; WS shift 1/1, client advertises 98,304 B, server peer window 98,304 B, 8 KiB payload, TIME_WAIT entered, duplicate FIN refreshes 5,000 ms -> 1 ms, reuseaddr bind EADDRINUSE -> OK, new SYN completes |
| 2 MiB download | 63 ms (33,288 KiB/s), 1,459 payload segments, **0 duplicates**, pcap span 182-236 ms |
| 2 MiB upload | 123-140 ms (15,000-17,000 KiB/s) |
| guest SYN | MSS 1200 + window scale shift 1, window field 32,768 |
| host SYN-ACK | MSS 1460, no window-scale option (slirp); guest correctly stays unscaled |
| e1000 counters | `rx_missed=0 rx_no_buffers=0 rx_errors=0 tx_errors=0` |
| TIME_WAIT | visible in `sockstat` with `ws=1 scales=1/1` and age; gone after 65 s |

For comparison, the current main baseline (`cba46501`, M3 TCP) measured
66-70 ms download and 130-142 ms upload with the original
`tests/net/tcp_bench_test.py` on the same host, so the M4 branch is at parity
on the same 2 MiB workload; the `tcpselftest` and TIME_WAIT checks are new
work.  The earlier ledger figure of 804 ms was taken under different host load
and is not comparable to these numbers.  Both figures are TCG-only.

### QEMU TCG, e1000, slirp (not hardware)

| Workload | Before this change | After |
|---|---|---|
| 32 KiB download | 32,768 B in 124,576 ms (~0.26 KiB/s), 56 payload segments | 32,768 B in 2-4 ms (8,192-16,384 KiB/s), 23 segments |
| 32 KiB upload | 32,768 B in 11 ms (2,978 KiB/s) | 32,768 B in 3 ms (10,922 KiB/s) |
| 2 MiB download | **fails**: 53,190 B then peer reset (155 s) | 2,097,152 B in 804 ms (2,608 KiB/s) |
| 2 MiB upload | not reached (probe aborted) | 2,097,152 B in 1,350 ms (1,553 KiB/s) |

Run-to-run variation on the shared TCG host is up to ~2x (two 2 MiB runs
measured 1,545 and 3,231 KiB/s down, 1,553 and 2,008 KiB/s up); the table
uses one representative post-fix run.  The 32 KiB transfer fits in one
window burst, so its rate is dominated by a single scheduling slice.  The baseline failure is explained by the
captured frames: every pair of
back-to-back segments lost the second one (1441:2881, 4321:5761, ...), the
peer's congestion window collapsed (1440 -> 720 -> 360 byte segments) and its
RTO backed off to 12.7 s per retransmission until slirp reset the connection
at ~53 KiB.  The cause was the e1000 `poll()` draining all DD descriptors while
copying only the first frame; the batching fix removes that drop.

Absolute rates are TCG-only and must not be read as hardware performance.

