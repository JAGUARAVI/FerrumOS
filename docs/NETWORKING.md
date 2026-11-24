# FerrumOS networking: TCP receive window, send queue and RX/TX batching

Status: **implemented and measured on QEMU TCG (e1000)**.  This document
describes the TCP/driver changes on top of the polled IPv4/IPv6 stack and the
limits that remain.  It is not a claim of Linux TCP parity.

## What changed

### TCP receive window

* The per-socket receive ring and the advertised window are now **32 KiB**
  (`SOCK_RX = 32 * 1024`) instead of 8 KiB.  No window scaling is negotiated,
  so 32 KiB is the honest maximum the 16-bit header field can advertise; the
  stack does not pretend to 64 KiB+ without the scale option.
* Every ACK now advertises the **actual free space** in the ring
  (`SOCK_RX - rx_count`).  The old code advertised a constant 8192 even when
  the ring was full, which invited the peer to send data that had to be
  dropped.
* `recv(2)` sends a **window update** when the application drains the ring and
  the last advertised window was below two MSS.  Without this a single lost
  update would stall the stream until the peer's persist timer.
* In-order receive only: out-of-order segments are ACKed but not queued (no
  SACK, no reassembly queue).  A lost segment still costs a go-back-N
  retransmission.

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
| Advertised receive window | 32 KiB | no window scaling, no SACK, in-order only |
| Send queue | 24 KiB | short write past the bound; blocking wait polls |
| MSS | 1200 | peer may send larger segments (slirp sends 1440) |
| Initial cwnd | 4 MSS | slow start to 64 KiB ssthresh, Reno AIMD |
| RTO | 200 ms - 3 s | SRTT/RTTVAR, 5-doubling backoff cap |
| Retransmission bound | 10 RTO events | then reset + EOF |
| RX batch / poll budget | 4 frames / 32 frames | per driver call / per `poll()` |
| TX ring | 32 descriptors | lazy completion, 2 ms full-ring bound |
| Sockets | 64 | fixed table |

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

