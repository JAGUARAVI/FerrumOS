//! FerrumOS network stack: Ethernet/ARP/IPv4/ICMP/UDP/DNS/TCP + sockets.
//!
//! The e1000 driver is polled (no PCI IRQ). Every blocking network operation
//! polls the NIC and sleeps between attempts, so the scheduler and timer keep
//! running for other tasks.
//!
//! Boot defaults to QEMU user-mode networking (guest 10.0.2.15/24, gateway
//! 10.0.2.2, DNS 10.0.2.3) so the test image works without extra setup.  The
//! `dhcp` shell command performs a real DHCP DISCOVER/OFFER/REQUEST/ACK cycle
//! and replaces those addresses at runtime; that is the path used on physical
//! hardware or any network with a DHCP server.
//!
//! Concurrency: a single `IrqSpinLock` protects the device and the socket
//! table. It is never held across a sleep; poll/transmit hold it only for the
//! duration of one MMIO/DMA operation.

use crate::e1000::{E1000, NetError, MAX_FRAME};
use crate::sync::IrqSpinLock;

pub const MAC_BCAST: [u8; 6] = [0xff; 6];
pub const ETH_ARP: u16 = 0x0806;
pub const ETH_IP: u16 = 0x0800;
pub const IP_ICMP: u8 = 1;
pub const IP_UDP: u8 = 17;
pub const IP_TCP: u8 = 6;

pub const SOCK_TCP: u8 = 1;
pub const SOCK_UDP: u8 = 2;

/// File-descriptor kind for a socket, stored in `sched::Fd::kind`; the socket
/// table index lives in `sched::Fd::pipe`.
pub const FD_SOCKET: u8 = 4;

const SOCK_RX: usize = 8192;
const MAX_SOCKETS: usize = 8;
pub const ARP_ENTRIES: usize = 8;
const ARP_TTL_MS: u32 = 60_000;
const TCP_MSS: usize = 1200;
const TCP_RETRANSMIT_MS: u32 = 1000;
const HTTP_BUF: usize = 4096;

// DHCP client (RFC 2131/2132): UDP 68 -> 67, BOOTP broadcast.
const DHCP_CLIENT_PORT: u16 = 68;
const DHCP_SERVER_PORT: u16 = 67;
const DHCP_BUF: usize = 576;
const DHCP_MIN_LEN: usize = 244;
const DHCP_MAGIC: [u8; 4] = [99, 130, 83, 99];
const DHCP_DISCOVER: u8 = 1;
const DHCP_OFFER: u8 = 2;
const DHCP_REQUEST: u8 = 3;
const DHCP_ACK: u8 = 5;
const DHCP_NAK: u8 = 6;

const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_PSH: u8 = 0x08;
const TCP_ACK: u8 = 0x10;

const SOCK_CLOSED: u8 = 0;
const SOCK_SYN_SENT: u8 = 1;
const SOCK_ESTABLISHED: u8 = 2;
const SOCK_FIN_WAIT: u8 = 3;
const SOCK_CLOSE_WAIT: u8 = 4;

#[derive(Clone, Copy)]
struct ArpEntry {
    valid: bool,
    ip: u32,
    mac: [u8; 6],
    stamp: u32,
}

impl ArpEntry {
    const fn empty() -> Self {
        ArpEntry {
            valid: false,
            ip: 0,
            mac: [0; 6],
            stamp: 0,
        }
    }
}

/// One socket. TCP is deliberately simple: in-order receive only, one
/// outstanding unacknowledged segment tracked for retransmission, no
/// congestion control and no TIME_WAIT.
struct Socket {
    used: bool,
    proto: u8,
    state: u8,
    local_port: u16,
    remote_port: u16,
    remote_ip: u32,
    seq: u32,
    ack: u32,
    rx_head: u16,
    rx_tail: u16,
    rx_count: u16,
    unacked_len: u16,
    unacked_valid: bool,
    unacked_flags: u8,
    unacked_seq: u32,
    unacked_time: u32,
    retransmits: u32,
    unacked: [u8; TCP_MSS],
    rx: [u8; SOCK_RX],
}

impl Socket {
    const fn empty() -> Self {
        Socket {
            used: false,
            proto: 0,
            state: SOCK_CLOSED,
            local_port: 0,
            remote_port: 0,
            remote_ip: 0,
            seq: 0,
            ack: 0,
            rx_head: 0,
            rx_tail: 0,
            rx_count: 0,
            unacked_len: 0,
            unacked_valid: false,
            unacked_flags: 0,
            unacked_seq: 0,
            unacked_time: 0,
            retransmits: 0,
            unacked: [0; TCP_MSS],
            rx: [0; SOCK_RX],
        }
    }
}

struct NetState {
    dev: E1000,
    present: bool,
    link: bool,
    mac: [u8; 6],
    ip: u32,
    mask: u32,
    gw: u32,
    dns: u32,
    next_port: u16,
    ip_id: u16,
    arp: [ArpEntry; ARP_ENTRIES],
    arp_next: usize,
    sockets: [Socket; MAX_SOCKETS],
    dns_port: u16,
    dns_id: u16,
    dns_rx_len: u16,
    dns_rx: [u8; 512],
    dhcp_rx_len: u16,
    dhcp_rx: [u8; DHCP_BUF],
    dhcp_lease: bool,
    lease_secs: u32,
    lease_start_ms: u32,
    dhcp_server: u32,
    icmp_replies: u64,
    icmp_seq: u16,
    icmp_last_ms: u32,
    rx_packets: u64,
    tx_packets: u64,
    rx_bytes: u64,
    tx_bytes: u64,
}

impl NetState {
    const fn empty() -> Self {
        NetState {
            dev: E1000::empty(),
            present: false,
            link: false,
            mac: [0; 6],
            ip: 0,
            mask: 0,
            gw: 0,
            dns: 0,
            next_port: 49152,
            ip_id: 1,
            arp: [ArpEntry::empty(); ARP_ENTRIES],
            arp_next: 0,
            sockets: [const { Socket::empty() }; MAX_SOCKETS],
            dns_port: 0,
            dns_id: 0,
            dns_rx_len: 0,
            dns_rx: [0; 512],
            dhcp_rx_len: 0,
            dhcp_rx: [0; DHCP_BUF],
            dhcp_lease: false,
            lease_secs: 0,
            lease_start_ms: 0,
            dhcp_server: 0,
            icmp_replies: 0,
            icmp_seq: 0,
            icmp_last_ms: 0,
            rx_packets: 0,
            tx_packets: 0,
            rx_bytes: 0,
            tx_bytes: 0,
        }
    }
}

static NET_LOCK: IrqSpinLock = IrqSpinLock::new();

/// Per-boot entropy for ephemeral ports, DNS IDs and TCP ISNs.  RDRAND is
/// preferred when the CPU implements it; TSC/PIT/event mixing is the
/// fallback.  This is not a cryptographic RNG and is not used for secrets.
static NET_ENTROPY: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

fn entropy64() -> u64 {
    use core::sync::atomic::Ordering;
    let mut x = NET_ENTROPY.load(Ordering::Relaxed);
    if x == 0 {
        x = crate::pit::tsc()
            ^ (crate::pit::ticks() << 32)
            ^ crate::pit::tsc().rotate_left(23)
            ^ 0x9e37_79b9_7f4a_7c15;
    }
    if let Some(r) = unsafe { crate::cpu::rdrand64() } {
        x ^= r;
    }
    x ^= crate::pit::tsc().rotate_left(17);
    x ^= (now_ms() as u64).wrapping_mul(0x2545_f491_4f6c_dd1d);
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    NET_ENTROPY.store(x.max(1), Ordering::Relaxed);
    x.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

fn entropy32() -> u32 {
    (entropy64() >> 16) as u32
}

fn entropy16_nonzero() -> u16 {
    let v = entropy32() as u16;
    if v == 0 { 1 } else { v }
}
static mut NET: NetState = NetState::empty();

fn with_net<R>(f: impl FnOnce(&mut NetState) -> R) -> R {
    let _g = NET_LOCK.lock();
    unsafe { f(&mut *core::ptr::addr_of_mut!(NET)) }
}

#[inline]
fn now_ms() -> u32 {
    crate::pit::uptime_ms() as u32
}

#[inline]
fn rd16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
#[inline]
fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
#[inline]
fn wr16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}
#[inline]
fn wr32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}
#[inline]
fn ipv4(a: u8, b: u8, c: u8, d: u8) -> u32 {
    u32::from_be_bytes([a, b, c, d])
}

fn checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn pseudo_checksum(src: u32, dst: u32, proto: u8, len: u16, payload: &[u8]) -> u16 {
    let mut sum = 0u32;
    for v in [src, dst] {
        sum += (v >> 16) as u32 + (v & 0xffff) as u32;
    }
    sum += proto as u32;
    sum += len as u32;
    let mut i = 0;
    while i + 1 < payload.len() {
        sum += u16::from_be_bytes([payload[i], payload[i + 1]]) as u32;
        i += 2;
    }
    if i < payload.len() {
        sum += (payload[i] as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

// ---------------------------------------------------------------------------
// Bring-up / diagnostics
// ---------------------------------------------------------------------------

/// Probe and initialise the NIC. Returns true when a device is present (the
/// link may still be down). Never panics; a missing NIC disables networking.
pub fn init() -> bool {
    let mut dev = E1000::empty();
    let res = unsafe { dev.init() };
    if let Err(e) = res {
        let reason = match e {
            NetError::NoDevice => "no e1000 PCI device",
            NetError::NoBuffers => "out of DMA memory",
            NetError::Timeout => "device reset timed out",
            _ => "device init failed",
        };
        with_net(|n| {
            n.present = false;
            n.link = false;
        });
        crate::kprintln!("  net: no usable e1000 NIC ({}) - networking disabled", reason);
        return false;
    }
    let mac = dev.mac_address();
    let link = dev.link_up();
    let pci = dev.pci();
    with_net(|n| {
        n.present = true;
        n.link = link;
        n.mac = mac;
        n.ip = ipv4(10, 0, 2, 15);
        n.mask = ipv4(255, 255, 255, 0);
        n.gw = ipv4(10, 0, 2, 2);
        n.dns = ipv4(10, 0, 2, 3);
        n.dev = dev;
    });
    crate::kprintln!(
        "  net: e1000 at PCI {:02x}:{:02x}.{} mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} link {}",
        pci.bus,
        pci.dev,
        pci.func,
        mac[0],
        mac[1],
        mac[2],
        mac[3],
        mac[4],
        mac[5],
        if link { "up" } else { "down" }
    );
    crate::kprintln!(
        "  net: static ip 10.0.2.15/24 gw 10.0.2.2 dns 10.0.2.3 (QEMU user-net)"
    );
    true
}

pub fn present() -> bool {
    with_net(|n| n.present)
}

/// A NIC exists and the link is up. Socket creation requires this.
pub fn ready() -> bool {
    with_net(|n| n.present && n.link)
}

pub fn link_up() -> bool {
    with_net(|n| {
        if n.present {
            n.link = n.dev.link_up();
        }
        n.present && n.link
    })
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NetInfo {
    pub mac: [u8; 6],
    pub link: u8,
    pub pad: u16,
    pub ip: u32,
    pub mask: u32,
    pub gw: u32,
    pub dns: u32,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

// Natural repr(C) alignment: mac 0, link 6, pad 8, ip 12, mask 16, gw 20,
// dns 24, rx_packets 32, tx_packets 40, rx_bytes 48, tx_bytes 56, size 64.
const _: () = assert!(core::mem::size_of::<NetInfo>() == 64);

impl NetInfo {
    pub const fn zeroed() -> Self {
        NetInfo {
            mac: [0; 6],
            link: 0,
            pad: 0,
            ip: 0,
            mask: 0,
            gw: 0,
            dns: 0,
            rx_packets: 0,
            tx_packets: 0,
            rx_bytes: 0,
            tx_bytes: 0,
        }
    }
}

pub fn netinfo() -> NetInfo {
    with_net(|n| {
        if n.present {
            n.link = n.dev.link_up();
        }
        NetInfo {
            mac: n.mac,
            link: (n.present && n.link) as u8,
            pad: 0,
            ip: if n.present { n.ip } else { 0 },
            mask: if n.present { n.mask } else { 0 },
            gw: if n.present { n.gw } else { 0 },
            dns: if n.present { n.dns } else { 0 },
            rx_packets: n.rx_packets,
            tx_packets: n.tx_packets,
            rx_bytes: n.rx_bytes,
            tx_bytes: n.tx_bytes,
        }
    })
}

// ---------------------------------------------------------------------------
// ARP
// ---------------------------------------------------------------------------

fn arp_lookup(n: &NetState, ip: u32) -> Option<[u8; 6]> {
    let now = now_ms();
    for a in n.arp.iter() {
        if a.valid && a.ip == ip && now.wrapping_sub(a.stamp) < ARP_TTL_MS {
            return Some(a.mac);
        }
    }
    None
}

fn arp_store(n: &mut NetState, ip: u32, mac: [u8; 6]) {
    if ip == 0 || ip == n.ip || mac == MAC_BCAST {
        return;
    }
    for a in n.arp.iter_mut() {
        if a.valid && a.ip == ip {
            a.mac = mac;
            a.stamp = now_ms();
            return;
        }
    }
    for a in n.arp.iter_mut() {
        if !a.valid {
            *a = ArpEntry {
                valid: true,
                ip,
                mac,
                stamp: now_ms(),
            };
            return;
        }
    }
    let slot = n.arp_next % ARP_ENTRIES;
    n.arp_next = (slot + 1) % ARP_ENTRIES;
    n.arp[slot] = ArpEntry {
        valid: true,
        ip,
        mac,
        stamp: now_ms(),
    };
}

fn arp_send(n: &mut NetState, target: u32) {
    let mut frame = [0u8; 42];
    frame[0..6].copy_from_slice(&MAC_BCAST);
    frame[6..12].copy_from_slice(&n.mac);
    wr16(&mut frame, 12, ETH_ARP);
    wr16(&mut frame, 14, 1); // Ethernet
    wr16(&mut frame, 16, ETH_IP);
    frame[18] = 6;
    frame[19] = 4;
    wr16(&mut frame, 20, 1); // request
    frame[22..28].copy_from_slice(&n.mac);
    wr32(&mut frame, 28, n.ip);
    frame[32..38].fill(0);
    wr32(&mut frame, 38, target);
    if n.dev.transmit(&frame).is_ok() {
        n.tx_packets += 1;
        n.tx_bytes += frame.len() as u64;
    }
}

fn handle_arp(n: &mut NetState, frame: &[u8]) {
    if frame.len() < 42 || rd16(frame, 16) != ETH_IP || frame[18] != 6 || frame[19] != 4 {
        return;
    }
    let op = rd16(frame, 20);
    let mut sender_mac = [0u8; 6];
    sender_mac.copy_from_slice(&frame[22..28]);
    let sender_ip = rd32(frame, 28);
    let target_ip = rd32(frame, 38);

    if op == 1 && target_ip == n.ip {
        let mut out = [0u8; 42];
        out[0..6].copy_from_slice(&sender_mac);
        out[6..12].copy_from_slice(&n.mac);
        wr16(&mut out, 12, ETH_ARP);
        wr16(&mut out, 14, 1);
        wr16(&mut out, 16, ETH_IP);
        out[18] = 6;
        out[19] = 4;
        wr16(&mut out, 20, 2); // reply
        out[22..28].copy_from_slice(&n.mac);
        wr32(&mut out, 28, n.ip);
        out[32..38].copy_from_slice(&sender_mac);
        wr32(&mut out, 38, sender_ip);
        if n.dev.transmit(&out).is_ok() {
            n.tx_packets += 1;
            n.tx_bytes += out.len() as u64;
        }
    }
    // Learn from both requests and replies.
    if op == 1 || op == 2 {
        arp_store(n, sender_ip, sender_mac);
    }
}

fn ensure_mac(ip: u32, timeout_ms: u32) -> Result<[u8; 6], NetError> {
    if !present() {
        return Err(NetError::NoDevice);
    }
    let start = now_ms();
    // Send the first request immediately, then retry every 200 ms so a lost
    // ARP packet cannot stall a ping/connect/resolve until its timeout.
    let mut last_arp = start.wrapping_sub(200);
    loop {
        let known = with_net(|n| arp_lookup(n, ip));
        if let Some(mac) = known {
            return Ok(mac);
        }
        let link = with_net(|n| n.present && n.link);
        if !link {
            return Err(NetError::LinkDown);
        }
        let now = now_ms();
        if now.wrapping_sub(last_arp) >= 200 {
            with_net(|n| arp_send(n, ip));
            last_arp = now;
        }
        poll();
        let known = with_net(|n| arp_lookup(n, ip));
        if let Some(mac) = known {
            return Ok(mac);
        }
        if now_ms().wrapping_sub(start) >= timeout_ms {
            return Err(NetError::Timeout);
        }
        crate::sched::sleep_ms(2);
    }
}

// ---------------------------------------------------------------------------
// IPv4 / ICMP
// ---------------------------------------------------------------------------

fn ip_header(n: &mut NetState, buf: &mut [u8], src: u32, dst: u32, proto: u8, payload_len: usize) -> usize {
    let total = 20 + payload_len;
    buf[0] = 0x45;
    buf[1] = 0;
    wr16(buf, 2, total as u16);
    wr16(buf, 4, n.ip_id);
    n.ip_id = n.ip_id.wrapping_add(1);
    wr16(buf, 6, 0x4000); // DF: the driver never fragments
    buf[8] = 64;
    buf[9] = proto;
    wr16(buf, 10, 0);
    wr32(buf, 12, src);
    wr32(buf, 16, dst);
    let c = checksum(&buf[..20]);
    wr16(buf, 10, c);
    20
}

fn send_ip(n: &mut NetState, dst: u32, proto: u8, payload: &[u8]) -> Result<(), NetError> {
    if payload.len() + 34 > MAX_FRAME {
        return Err(NetError::FrameTooLarge);
    }
    let next_hop = if (dst & n.mask) == (n.ip & n.mask) { dst } else { n.gw };
    let Some(dst_mac) = arp_lookup(n, next_hop) else {
        arp_send(n, next_hop);
        return Err(NetError::NoBuffers);
    };
    let mut frame = [0u8; MAX_FRAME];
    frame[0..6].copy_from_slice(&dst_mac);
    frame[6..12].copy_from_slice(&n.mac);
    wr16(&mut frame, 12, ETH_IP);
    let hlen = ip_header(n, &mut frame[14..], n.ip, dst, proto, payload.len());
    frame[14 + hlen..14 + hlen + payload.len()].copy_from_slice(payload);
    let total = 14 + hlen + payload.len();
    n.dev.transmit(&frame[..total])?;
    n.tx_packets += 1;
    n.tx_bytes += total as u64;
    Ok(())
}

/// Transmit an IPv4 packet with an explicit source address and next-hop MAC.
/// Used by DHCP before the interface owns an address (src 0.0.0.0, broadcast).
fn send_ip_raw(
    n: &mut NetState,
    dst_mac: [u8; 6],
    src: u32,
    dst: u32,
    proto: u8,
    payload: &[u8],
) -> Result<(), NetError> {
    if payload.len() + 34 > MAX_FRAME {
        return Err(NetError::FrameTooLarge);
    }
    let mut frame = [0u8; MAX_FRAME];
    frame[0..6].copy_from_slice(&dst_mac);
    frame[6..12].copy_from_slice(&n.mac);
    wr16(&mut frame, 12, ETH_IP);
    let hlen = ip_header(n, &mut frame[14..], src, dst, proto, payload.len());
    frame[14 + hlen..14 + hlen + payload.len()].copy_from_slice(payload);
    let total = 14 + hlen + payload.len();
    n.dev.transmit(&frame[..total])?;
    n.tx_packets += 1;
    n.tx_bytes += total as u64;
    Ok(())
}

// ---------------------------------------------------------------------------
// DHCP client (RFC 2131/2132)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct DhcpReply {
    msg_type: u8,
    yiaddr: u32,
    server: u32,
    mask: u32,
    gw: u32,
    dns: u32,
    lease: u32,
}

impl DhcpReply {
    const fn empty() -> Self {
        DhcpReply {
            msg_type: 0,
            yiaddr: 0,
            server: 0,
            mask: 0,
            gw: 0,
            dns: 0,
            lease: 0,
        }
    }
}

fn dhcp_send(xid: u32, msg_type: u8, requested: u32, server: u32) -> bool {
    with_net(|n| {
        if !n.present {
            return false;
        }
        let mut pkt = [0u8; 300];
        pkt[0] = 1; // BOOTREQUEST
        pkt[1] = 1; // Ethernet
        pkt[2] = 6; // hardware address length
        wr32(&mut pkt, 4, xid);
        wr16(&mut pkt, 10, 0x8000); // ask the server to broadcast the reply
        pkt[28..34].copy_from_slice(&n.mac);
        pkt[236..240].copy_from_slice(&DHCP_MAGIC);
        let mut o = 240;
        pkt[o] = 53; // message type
        pkt[o + 1] = 1;
        pkt[o + 2] = msg_type;
        o += 3;
        pkt[o] = 61; // client identifier: 01 + MAC
        pkt[o + 1] = 7;
        pkt[o + 2] = 1;
        pkt[o + 3..o + 9].copy_from_slice(&n.mac);
        o += 9;
        pkt[o] = 55; // parameter request list: mask, router, DNS
        pkt[o + 1] = 3;
        pkt[o + 2] = 1;
        pkt[o + 3] = 3;
        pkt[o + 4] = 6;
        o += 5;
        if msg_type == DHCP_REQUEST {
            pkt[o] = 50; // requested address
            pkt[o + 1] = 4;
            wr32(&mut pkt, o + 2, requested);
            o += 6;
            pkt[o] = 54; // selected server
            pkt[o + 1] = 4;
            wr32(&mut pkt, o + 2, server);
            o += 6;
        }
        pkt[o] = 255;
        o += 1;

        let mut udp = [0u8; 308];
        wr16(&mut udp, 0, DHCP_CLIENT_PORT);
        wr16(&mut udp, 2, DHCP_SERVER_PORT);
        wr16(&mut udp, 4, (8 + o) as u16);
        wr16(&mut udp, 6, 0);
        udp[8..8 + o].copy_from_slice(&pkt[..o]);
        let mut c = pseudo_checksum(0, 0xffff_ffff, IP_UDP, (8 + o) as u16, &udp[..8 + o]);
        if c == 0 {
            c = 0xffff; // UDP zero means "no checksum"; use all ones instead
        }
        wr16(&mut udp, 6, c);
        send_ip_raw(n, MAC_BCAST, 0, 0xffff_ffff, IP_UDP, &udp[..8 + o]).is_ok()
    })
}

fn dhcp_parse(pkt: &[u8], xid: u32, mac: &[u8; 6]) -> Option<DhcpReply> {
    if pkt.len() < DHCP_MIN_LEN || pkt[0] != 2 || rd32(pkt, 4) != xid {
        return None;
    }
    if pkt[28..34] != mac[..] || pkt[236..240] != DHCP_MAGIC {
        return None;
    }
    let mut r = DhcpReply {
        msg_type: 0,
        yiaddr: rd32(pkt, 16),
        server: 0,
        mask: 0,
        gw: 0,
        dns: 0,
        lease: 0,
    };
    let mut i = 240;
    while i < pkt.len() {
        let code = pkt[i];
        i += 1;
        if code == 0 {
            continue;
        }
        if code == 255 || i >= pkt.len() {
            break;
        }
        let len = pkt[i] as usize;
        i += 1;
        if len == 0 || i + len > pkt.len() {
            continue;
        }
        let v = &pkt[i..i + len];
        match code {
            53 if len >= 1 => r.msg_type = v[0],
            54 if len >= 4 => r.server = rd32(v, 0),
            1 if len >= 4 => r.mask = rd32(v, 0),
            3 if len >= 4 => r.gw = rd32(v, 0),
            6 if len >= 4 => r.dns = rd32(v, 0),
            51 if len >= 4 => r.lease = rd32(v, 0),
            _ => {}
        }
        i += len;
    }
    if r.msg_type == 0 {
        None
    } else {
        Some(r)
    }
}

fn dhcp_recv(out: &mut [u8]) -> Option<usize> {
    with_net(|n| {
        if n.dhcp_rx_len == 0 {
            return None;
        }
        let len = (n.dhcp_rx_len as usize).min(out.len());
        out[..len].copy_from_slice(&n.dhcp_rx[..len]);
        n.dhcp_rx_len = 0;
        Some(len)
    })
}

fn dhcp_wait(
    xid: u32,
    mac: [u8; 6],
    want: u8,
    timeout_ms: u32,
    reply: &mut DhcpReply,
) -> Result<(), &'static str> {
    let start = now_ms();
    let mut buf = [0u8; DHCP_BUF];
    loop {
        if let Some(len) = dhcp_recv(&mut buf) {
            if let Some(r) = dhcp_parse(&buf[..len], xid, &mac) {
                if r.msg_type == want {
                    *reply = r;
                    return Ok(());
                }
                if r.msg_type == DHCP_NAK {
                    return Err("DHCP server sent NAK");
                }
            }
        }
        if now_ms().wrapping_sub(start) >= timeout_ms {
            return Err("DHCP timeout");
        }
        poll();
        crate::sched::sleep_ms(5);
    }
}

/// Run a complete DHCP DISCOVER/OFFER/REQUEST/ACK exchange and apply the
/// lease. Returns `(ip, mask, gateway, dns)` as big-endian IPv4 words.
pub fn dhcp(timeout_ms: u32) -> Result<(u32, u32, u32, u32), &'static str> {
    if !present() {
        return Err("networking disabled (no e1000 NIC)");
    }
    if !link_up() {
        return Err("network link is down");
    }
    let mac = with_net(|n| n.mac);
    let xid = entropy32();
    let per_attempt = (timeout_ms / 3).max(300);
    let timeout = timeout_ms.max(1000);

    let mut offer = DhcpReply::empty();
    let mut got_offer = false;
    for _ in 0..3 {
        if !dhcp_send(xid, DHCP_DISCOVER, 0, 0) {
            return Err("could not transmit DHCP DISCOVER");
        }
        if dhcp_wait(xid, mac, DHCP_OFFER, per_attempt, &mut offer).is_ok() {
            got_offer = true;
            break;
        }
    }
    if !got_offer || offer.yiaddr == 0 {
        return Err("no DHCP offer (no server or broadcast blocked)");
    }

    if !dhcp_send(xid, DHCP_REQUEST, offer.yiaddr, offer.server) {
        return Err("could not transmit DHCP REQUEST");
    }
    let mut ack = DhcpReply::empty();
    dhcp_wait(xid, mac, DHCP_ACK, timeout, &mut ack)?;
    if ack.yiaddr == 0 {
        return Err("DHCP ACK carried no address");
    }

    let mask = if ack.mask != 0 {
        ack.mask
    } else if offer.mask != 0 {
        offer.mask
    } else {
        ipv4(255, 255, 255, 0)
    };
    let gw = if ack.gw != 0 { ack.gw } else { offer.gw };
    let dns = if ack.dns != 0 { ack.dns } else { offer.dns };
    with_net(|n| {
        n.ip = ack.yiaddr;
        n.mask = mask;
        n.gw = gw;
        n.dns = dns;
        n.dhcp_lease = true;
        n.lease_secs = ack.lease;
        n.lease_start_ms = now_ms();
        n.dhcp_server = if ack.server != 0 { ack.server } else { offer.server };
        n.dhcp_rx_len = 0;
        for a in n.arp.iter_mut() {
            a.valid = false;
        }
    });
    Ok((ack.yiaddr, mask, gw, dns))
}

/// True after a successful DHCP lease in this boot.
pub fn dhcp_leased() -> bool {
    with_net(|n| n.dhcp_lease)
}

/// Remaining lease seconds, selected server and original lease duration.
pub fn dhcp_lease_info() -> Option<(u32, u32, u32)> {
    with_net(|n| {
        if !n.dhcp_lease {
            return None;
        }
        let elapsed = now_ms().wrapping_sub(n.lease_start_ms) / 1000;
        Some((
            n.lease_secs.saturating_sub(elapsed),
            n.dhcp_server,
            n.lease_secs,
        ))
    })
}

/// Renew an existing lease with a DHCPREQUEST (no DISCOVER).  Falls back to a
/// full acquisition when there is no usable lease/server.
pub fn dhcp_renew(timeout_ms: u32) -> Result<(u32, u32, u32, u32), &'static str> {
    if !present() {
        return Err("networking disabled (no e1000 NIC)");
    }
    if !link_up() {
        return Err("network link is down");
    }
    let (ip, server, mac) = with_net(|n| (n.ip, n.dhcp_server, n.mac));
    if !with_net(|n| n.dhcp_lease) || ip == 0 || server == 0 {
        return dhcp(timeout_ms);
    }
    let xid = entropy32();
    if !dhcp_send(xid, DHCP_REQUEST, ip, server) {
        return Err("could not transmit DHCP renew REQUEST");
    }
    let mut ack = DhcpReply::empty();
    dhcp_wait(xid, mac, DHCP_ACK, timeout_ms.max(1000), &mut ack)?;
    if ack.yiaddr == 0 {
        return Err("DHCP renew ACK carried no address");
    }
    let (old_mask, old_gw, old_dns) = with_net(|n| (n.mask, n.gw, n.dns));
    let mask = if ack.mask != 0 { ack.mask } else { old_mask };
    let gw = if ack.gw != 0 { ack.gw } else { old_gw };
    let dns = if ack.dns != 0 { ack.dns } else { old_dns };
    with_net(|n| {
        n.ip = ack.yiaddr;
        n.mask = mask;
        n.gw = gw;
        n.dns = dns;
        n.dhcp_lease = true;
        n.lease_secs = ack.lease;
        n.lease_start_ms = now_ms();
        n.dhcp_server = if ack.server != 0 { ack.server } else { server };
        n.dhcp_rx_len = 0;
        for a in n.arp.iter_mut() {
            a.valid = false;
        }
    });
    Ok((ack.yiaddr, mask, gw, dns))
}

/// Apply a static IPv4 configuration and discard any DHCP lease/ARP state.
/// Returns false when no NIC is present.
pub fn set_static(ip: u32, mask: u32, gw: u32, dns: u32) -> bool {
    with_net(|n| {
        if !n.present {
            return false;
        }
        n.ip = ip;
        n.mask = mask;
        n.gw = gw;
        n.dns = dns;
        n.dhcp_lease = false;
        n.dhcp_rx_len = 0;
        for a in n.arp.iter_mut() {
            a.valid = false;
        }
        true
    })
}

/// Copy valid ARP entries into `out`; returns the number written.
pub fn arp_snapshot(out: &mut [(u32, [u8; 6]); ARP_ENTRIES]) -> usize {
    with_net(|n| {
        let mut k = 0;
        for a in n.arp.iter() {
            if a.valid && k < out.len() {
                out[k] = (a.ip, a.mac);
                k += 1;
            }
        }
        k
    })
}


/// Query an SNTP server and set the cached wall clock.  The server argument
/// is `host` or `host:port`; a dotted quad is used directly, otherwise DNS.
pub fn ntp_sync(server: &str, timeout_ms: u32) -> Result<u64, &'static str> {
    let (host, port) = match server.rsplit_once(':') {
        Some((h, p)) => {
            let port = p.parse::<u16>().map_err(|_| "invalid NTP port")?;
            (h, port)
        }
        None => (server, 123),
    };
    if host.is_empty() || port == 0 {
        return Err("invalid NTP server");
    }
    let ip = match parse_ipv4(host) {
        Some(ip) => ip,
        None => resolve(host)?,
    };
    let sid = socket_open(SOCK_UDP).ok_or("no free UDP socket")?;
    let result = (|| {
        if !socket_connect(sid, ip, port, timeout_ms.min(3000)) {
            return Err("NTP UDP connect/ARP failed");
        }
        let mut req = [0u8; 48];
        req[0] = 0x23; // LI=0, VN=4, mode=3 (client)
        if socket_send(sid, &req) == 0 {
            return Err("NTP send failed");
        }
        let mut resp = [0u8; 48];
        let n = socket_recv(sid, &mut resp, timeout_ms.max(1000));
        if n < 48 {
            return Err(if n == -2 { "NTP timeout" } else { "NTP short response" });
        }
        let mode = resp[0] & 7;
        let stratum = resp[1];
        if (mode != 4 && mode != 5) || stratum == 0 {
            return Err("NTP server is not synchronized");
        }
        let secs = u32::from_be_bytes([resp[40], resp[41], resp[42], resp[43]]) as u64;
        if secs < 2_208_988_800 {
            return Err("NTP timestamp is invalid");
        }
        let unix = secs - 2_208_988_800;
        crate::rtc::set_unix(unix);
        Ok(unix)
    })();
    socket_close(sid);
    result
}

pub fn arp_flush() {
    with_net(|n| {
        for a in n.arp.iter_mut() {
            a.valid = false;
        }
    });
}

fn handle_icmp(n: &mut NetState, src: u32, data: &[u8]) {
    if data.len() < 8 {
        return;
    }
    match data[0] {
        8 => {
            // Echo request -> echo reply.
            let mut out = [0u8; 576];
            let len = data.len().min(out.len());
            out[..len].copy_from_slice(&data[..len]);
            out[0] = 0;
            out[1] = 0;
            out[2] = 0;
            out[3] = 0;
            let c = checksum(&out[..len]);
            wr16(&mut out, 2, c);
            let _ = send_ip(n, src, IP_ICMP, &out[..len]);
        }
        0 => {
            // Echo reply. Sequence number lives at bytes 6..8.
            n.icmp_replies += 1;
            n.icmp_seq = rd16(data, 6);
            n.icmp_last_ms = now_ms();
        }
        _ => {}
    }
}

pub enum PingError {
    NotReady,
    LinkDown,
    ArpTimeout,
    Timeout,
}

impl PingError {
    pub fn as_str(&self) -> &'static str {
        match self {
            PingError::NotReady => "networking disabled (no e1000 NIC)",
            PingError::LinkDown => "network link is down",
            PingError::ArpTimeout => "no ARP reply from the destination",
            PingError::Timeout => "no ICMP echo reply",
        }
    }
}

/// Send one echo request and wait for its reply. Returns the round-trip time
/// in milliseconds. `seq` must be non-zero.
pub fn ping_echo(ip: u32, seq: u16, timeout_ms: u32) -> Result<u32, PingError> {
    if !present() {
        return Err(PingError::NotReady);
    }
    let link = with_net(|n| {
        n.link = n.dev.link_up();
        n.link
    });
    if !link {
        return Err(PingError::LinkDown);
    }
    if ensure_mac(ip, 1000).is_err() {
        return Err(PingError::ArpTimeout);
    }
    let mut pkt = [0u8; 32];
    pkt[0] = 8;
    wr16(&mut pkt, 4, 0x1234);
    wr16(&mut pkt, 6, seq);
    pkt[8..16].copy_from_slice(b"FerrumOS");
    let c = checksum(&pkt);
    wr16(&mut pkt, 2, c);

    with_net(|n| {
        n.icmp_seq = 0;
        let _ = send_ip(n, ip, IP_ICMP, &pkt);
    });
    let start = now_ms();
    loop {
        poll();
        let hit = with_net(|n| {
            if n.icmp_seq == seq {
                Some(n.icmp_last_ms)
            } else {
                None
            }
        });
        if let Some(t) = hit {
            return Ok(t.wrapping_sub(start));
        }
        if now_ms().wrapping_sub(start) >= timeout_ms {
            return Err(PingError::Timeout);
        }
        crate::sched::sleep_ms(2);
    }
}

/// Legacy helper used by older diagnostics: returns (sent, replies).
pub fn ping(ip: u32, count: u32) -> (u32, u32) {
    let mut sent = 0;
    let mut replies = 0;
    for seq in 1..=count.min(16) {
        sent += 1;
        if ping_echo(ip, seq as u16, 1000).is_ok() {
            replies += 1;
        }
    }
    (sent, replies)
}

// ---------------------------------------------------------------------------
// TCP / UDP helpers
// ---------------------------------------------------------------------------

fn socket_index_for_port(n: &NetState, port: u16, proto: u8) -> Option<usize> {
    for (i, s) in n.sockets.iter().enumerate() {
        if s.used && s.proto == proto && s.local_port == port {
            return Some(i);
        }
    }
    None
}

fn push_rx(s: &mut Socket, data: &[u8]) -> usize {
    let mut accepted = 0usize;
    for &b in data {
        if (s.rx_count as usize) < SOCK_RX {
            s.rx[s.rx_head as usize] = b;
            s.rx_head = ((s.rx_head as usize + 1) % SOCK_RX) as u16;
            s.rx_count += 1;
            accepted += 1;
        }
    }
    accepted
}

fn pop_rx(s: &mut Socket, out: &mut [u8]) -> usize {
    let mut n = 0;
    while n < out.len() && s.rx_count > 0 {
        out[n] = s.rx[s.rx_tail as usize];
        s.rx_tail = ((s.rx_tail as usize + 1) % SOCK_RX) as u16;
        s.rx_count -= 1;
        n += 1;
    }
    n
}

fn send_udp(
    n: &mut NetState,
    dst: u32,
    sport: u16,
    dport: u16,
    payload: &[u8],
) -> Result<(), NetError> {
    if payload.len() > 1400 {
        return Err(NetError::FrameTooLarge);
    }
    let mut udp = [0u8; 1420];
    wr16(&mut udp, 0, sport);
    wr16(&mut udp, 2, dport);
    wr16(&mut udp, 4, (8 + payload.len()) as u16);
    wr16(&mut udp, 6, 0); // checksum optional for IPv4
    udp[8..8 + payload.len()].copy_from_slice(payload);
    send_ip(n, dst, IP_UDP, &udp[..8 + payload.len()])
}

fn send_tcp_seg(
    n: &mut NetState,
    sock_idx: usize,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: &[u8],
) -> Result<(), NetError> {
    if sock_idx >= MAX_SOCKETS || !n.sockets[sock_idx].used {
        return Err(NetError::NotReady);
    }
    if payload.len() > TCP_MSS {
        return Err(NetError::FrameTooLarge);
    }
    let (local_port, remote_port, remote_ip) = {
        let s = &n.sockets[sock_idx];
        (s.local_port, s.remote_port, s.remote_ip)
    };
    let mut tcp = [0u8; 1500];
    let hlen = 20 + if flags & TCP_SYN != 0 { 4 } else { 0 };
    wr16(&mut tcp, 0, local_port);
    wr16(&mut tcp, 2, remote_port);
    wr32(&mut tcp, 4, seq);
    wr32(&mut tcp, 8, ack);
    tcp[12] = (hlen as u8 / 4) << 4;
    tcp[13] = flags;
    wr16(&mut tcp, 14, 8192); // receive window
    wr16(&mut tcp, 16, 0); // checksum
    wr16(&mut tcp, 18, 0); // urgent pointer
    if flags & TCP_SYN != 0 {
        // MSS option: kind 2, length 4, value.
        tcp[20] = 2;
        tcp[21] = 4;
        wr16(&mut tcp, 22, TCP_MSS as u16);
    }
    if !payload.is_empty() {
        tcp[hlen..hlen + payload.len()].copy_from_slice(payload);
    }
    let seg_len = hlen + payload.len();
    let c = pseudo_checksum(n.ip, remote_ip, IP_TCP, seg_len as u16, &tcp[..seg_len]);
    wr16(&mut tcp, 16, c);
    send_ip(n, remote_ip, IP_TCP, &tcp[..seg_len])
}

fn send_tcp_flags(
    n: &mut NetState,
    sock_idx: usize,
    flags: u8,
    payload: &[u8],
) -> Result<(), NetError> {
    if sock_idx >= MAX_SOCKETS {
        return Err(NetError::NotReady);
    }
    let (seq, ack) = {
        let s = &n.sockets[sock_idx];
        (s.seq, s.ack)
    };
    send_tcp_seg(n, sock_idx, seq, ack, flags, payload)
}

fn handle_udp(n: &mut NetState, src: u32, dst: u32, data: &[u8]) {
    if data.len() < 8 {
        return;
    }
    let sport = rd16(data, 0);
    let dport = rd16(data, 2);
    let len = rd16(data, 4) as usize;
    if len < 8 || len > data.len() {
        return;
    }
    if rd16(data, 6) != 0 {
        // The pseudo-header destination is the IP destination, which is not
        // always our unicast address: DHCP replies are broadcast.
        if pseudo_checksum(src, dst, IP_UDP, len as u16, &data[..len]) != 0 {
            return;
        }
    }
    let payload = &data[8..len];
    if dport == DHCP_CLIENT_PORT && sport == DHCP_SERVER_PORT {
        let take = payload.len().min(n.dhcp_rx.len());
        n.dhcp_rx[..take].copy_from_slice(&payload[..take]);
        n.dhcp_rx_len = take as u16;
    }
    if n.dns_port != 0
        && dport == n.dns_port
        && sport == 53
        && (src == n.dns || src == n.gw)
    {
        let take = payload.len().min(n.dns_rx.len());
        n.dns_rx[..take].copy_from_slice(&payload[..take]);
        n.dns_rx_len = take as u16;
    }
    if let Some(i) = socket_index_for_port(n, dport, SOCK_UDP) {
        let (remote_port, remote_ip) = {
            let s = &n.sockets[i];
            (s.remote_port, s.remote_ip)
        };
        if remote_port == 0 || (remote_port == sport && remote_ip == src) {
            push_rx(&mut n.sockets[i], payload);
        }
    }
}

fn handle_tcp(n: &mut NetState, src: u32, data: &[u8]) {
    if data.len() < 20 {
        return;
    }
    let sport = rd16(data, 0);
    let dport = rd16(data, 2);
    let seq = rd32(data, 4);
    let ackno = rd32(data, 8);
    let doff = ((data[12] >> 4) as usize) * 4;
    if doff < 20 || doff > data.len() {
        return;
    }
    let flags = data[13];
    if pseudo_checksum(src, n.ip, IP_TCP, data.len() as u16, data) != 0 {
        return;
    }
    let Some(i) = socket_index_for_port(n, dport, SOCK_TCP) else {
        return;
    };
    {
        let s = &n.sockets[i];
        if s.remote_port != sport || s.remote_ip != src {
            return;
        }
    }
    if flags & TCP_RST != 0 {
        // A forged RST from the right (ip, port) must not tear down a
        // connection.  SYN_SENT requires ACK of our SYN; established
        // connections require the RST sequence to match the next byte.
        let s = &n.sockets[i];
        let acceptable = if s.state == SOCK_SYN_SENT {
            flags & TCP_ACK != 0 && ackno == s.seq.wrapping_add(1)
        } else {
            let d = seq.wrapping_sub(s.ack);
            d < 1024
        };
        if acceptable {
            n.sockets[i].state = SOCK_CLOSED;
        }
        return;
    }
    if flags & (TCP_SYN | TCP_ACK) == (TCP_SYN | TCP_ACK)
        && n.sockets[i].state == SOCK_SYN_SENT
    {
        // The ACK must acknowledge the SYN we sent.  Previously any SYN|ACK
        // from the expected peer established the connection.
        if ackno != n.sockets[i].seq.wrapping_add(1) {
            return;
        }
        {
            let s = &mut n.sockets[i];
            s.ack = seq.wrapping_add(1);
            s.seq = s.seq.wrapping_add(1);
            s.state = SOCK_ESTABLISHED;
            s.unacked_valid = false;
        }
        let _ = send_tcp_flags(n, i, TCP_ACK, &[]);
        return;
    }
    let state = n.sockets[i].state;
    if state != SOCK_ESTABLISHED && state != SOCK_FIN_WAIT && state != SOCK_CLOSE_WAIT {
        return;
    }
    if flags & TCP_ACK != 0 {
        let s = &mut n.sockets[i];
        if s.unacked_valid
            && ackno.wrapping_sub(s.unacked_seq) >= s.unacked_len as u32
        {
            s.unacked_valid = false;
        }
    }
    let payload = &data[doff..];
    if !payload.is_empty() {
        let expected = n.sockets[i].ack;
        if seq == expected {
            let _accepted = {
                let s = &mut n.sockets[i];
                let n_accepted = push_rx(s, payload);
                // Only acknowledge bytes that actually entered the receive
                // buffer.  The old code ACKed the full payload even when
                // push_rx dropped it, permanently desynchronising the peer.
                s.ack = seq.wrapping_add(n_accepted as u32);
                n_accepted
            };
            let _ = send_tcp_flags(n, i, TCP_ACK, &[]);
        } else {
            // Duplicate or out-of-order data: ACK what we have so the peer
            // retransmits the missing bytes. This stack only accepts in-order.
            let _ = send_tcp_flags(n, i, TCP_ACK, &[]);
        }
    }
    if flags & TCP_FIN != 0 {
        let expected = n.sockets[i].ack;
        if seq.wrapping_add(payload.len() as u32) == expected {
            n.sockets[i].ack = expected.wrapping_add(1);
            let _ = send_tcp_flags(n, i, TCP_ACK, &[]);
            if n.sockets[i].state == SOCK_FIN_WAIT {
                n.sockets[i].state = SOCK_CLOSED;
            } else {
                n.sockets[i].state = SOCK_CLOSE_WAIT;
            }
        } else {
            let _ = send_tcp_flags(n, i, TCP_ACK, &[]);
        }
    }
}

// ---------------------------------------------------------------------------
// Frame dispatch / polling
// ---------------------------------------------------------------------------

fn handle_frame(n: &mut NetState, frame: &[u8]) {
    if frame.len() < 14 {
        return;
    }
    let ethertype = rd16(frame, 12);
    if ethertype == ETH_ARP {
        handle_arp(n, frame);
        return;
    }
    if ethertype != ETH_IP || frame.len() < 34 {
        return;
    }
    let ip = &frame[14..];
    if ip[0] >> 4 != 4 || (ip[0] & 0xf) != 5 {
        return;
    }
    if checksum(&ip[..20]) != 0 {
        return;
    }
    let total = rd16(ip, 2) as usize;
    if total < 20 || total > ip.len() {
        return;
    }
    if rd16(ip, 6) & 0x3fff != 0 {
        return; // fragmented packet: unsupported
    }
    let dst = rd32(ip, 16);
    // DHCP replies may be broadcast or unicast to the address being offered,
    // which is not `n.ip` yet; accept UDP port 68 in that case and let the
    // transaction ID / chaddr checks reject other clients' leases.
    let udp_dport = if ip[9] == IP_UDP && total >= 28 {
        rd16(ip, 22)
    } else {
        0
    };
    if dst != n.ip && dst != 0xffff_ffff && udp_dport != DHCP_CLIENT_PORT {
        return;
    }
    let src = rd32(ip, 12);
    match ip[9] {
        IP_ICMP => handle_icmp(n, src, &ip[20..total]),
        IP_UDP => handle_udp(n, src, dst, &ip[20..total]),
        IP_TCP => handle_tcp(n, src, &ip[20..total]),
        _ => {}
    }
}

fn maybe_retransmit(n: &mut NetState) {
    let now = now_ms();
    for i in 0..MAX_SOCKETS {
        let need = {
            let s = &n.sockets[i];
            s.used
                && s.proto == SOCK_TCP
                && s.unacked_valid
                && now.wrapping_sub(s.unacked_time) >= TCP_RETRANSMIT_MS
        };
        if !need {
            continue;
        }
        let (seq, ack, len) = {
            let s = &n.sockets[i];
            (s.unacked_seq, s.ack, s.unacked_len as usize)
        };
        if len == 0 || len > TCP_MSS {
            n.sockets[i].unacked_valid = false;
            continue;
        }
        let mut tmp = [0u8; TCP_MSS];
        tmp[..len].copy_from_slice(&n.sockets[i].unacked[..len]);
        if send_tcp_seg(n, i, seq, ack, TCP_ACK | TCP_PSH, &tmp[..len]).is_ok() {
            let s = &mut n.sockets[i];
            s.unacked_time = now;
            s.retransmits += 1;
        }
    }
}

/// Drain up to a bounded number of RX frames. Safe to call from anywhere;
/// never sleeps while holding the network lock.
pub fn poll() {
    let mut frames = 0;
    loop {
        let mut buf = [0u8; MAX_FRAME];
        let got = with_net(|n| {
            if !n.present {
                return None;
            }
            n.link = n.dev.link_up();
            let r = n.dev.poll(&mut buf);
            if let Some(len) = r {
                n.rx_packets += 1;
                n.rx_bytes += len as u64;
            }
            r
        });
        let Some(len) = got else { break };
        with_net(|n| handle_frame(n, &buf[..len]));
        frames += 1;
        if frames >= 32 {
            break;
        }
    }
    with_net(|n| {
        if n.present {
            n.link = n.dev.link_up();
            maybe_retransmit(n);
        }
    });
}

// ---------------------------------------------------------------------------
// DNS resolver
// ---------------------------------------------------------------------------

/// Resolve a dotted-quad or DNS name. The `Err` string is suitable for the
/// shell; on a machine without DNS connectivity it names the exact failure.
pub fn resolve(host: &str) -> Result<u32, &'static str> {
    if !present() {
        return Err("networking disabled (no e1000 NIC)");
    }
    if !ready() {
        return Err("network link is down");
    }
    if let Some(ip) = parse_ipv4(host) {
        return Ok(ip);
    }
    if host.is_empty() || host.len() > 200 {
        return Err("invalid hostname");
    }
    let dns = with_net(|n| n.dns);
    let port = with_net(|n| alloc_ephemeral_port(n))
        .ok_or("no free ephemeral port for DNS")?;
    if ensure_mac(dns, 1500).is_err() {
        return Err("no ARP reply from DNS server 10.0.2.3");
    }

    let id = with_net(|n| {
        let id = entropy16_nonzero();
        n.dns_id = id;
        id
    });
    let mut query = [0u8; 256];
    wr16(&mut query, 0, id);
    wr16(&mut query, 2, 0x0100); // recursion desired
    wr16(&mut query, 4, 1); // QDCOUNT
    wr16(&mut query, 6, 0);
    wr16(&mut query, 8, 0);
    wr16(&mut query, 10, 0);
    let mut pos = 12usize;
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 || pos + label.len() + 2 >= query.len() {
            return Err("invalid hostname");
        }
        query[pos] = label.len() as u8;
        pos += 1;
        query[pos..pos + label.len()].copy_from_slice(label.as_bytes());
        pos += label.len();
    }
    query[pos] = 0;
    pos += 1;
    wr16(&mut query, pos, 1); // QTYPE A
    pos += 2;
    wr16(&mut query, pos, 1); // QCLASS IN
    pos += 2;
    let qlen = pos;

    with_net(|n| {
        n.dns_port = port;
        n.dns_rx_len = 0;
    });
    let mut result = Err("DNS timeout querying 10.0.2.3");
    'attempts: for attempt in 0..3 {
        with_net(|n| n.dns_rx_len = 0);
        let sent = with_net(|n| send_udp(n, dns, port, 53, &query[..qlen]).is_ok());
        if sent {
            let start = now_ms();
            loop {
                poll();
                let resp = with_net(|n| {
                    if n.dns_rx_len >= 12 && rd16(&n.dns_rx, 0) == id {
                        let len = n.dns_rx_len as usize;
                        let flags = n.dns_rx[2];
                        let is_response = flags & 0x80 != 0;
                        let opcode = (flags >> 3) & 0x0f;
                        let qdcount = rd16(&n.dns_rx, 4);
                        if !is_response || opcode != 0 || qdcount == 0 {
                            // Wrong packet for this query: keep waiting
                            // instead of accepting a spoofed/odd response.
                            return None;
                        }
                        if !dns_question_matches(&n.dns_rx[..len], host) {
                            return None;
                        }
                        if n.dns_rx[3] & 0x0f != 0 {
                            Some(Err("DNS server returned an error (host DNS unavailable)"))
                        } else if let Some(ip) = parse_dns_a(&n.dns_rx[..len]) {
                            Some(Ok(ip))
                        } else {
                            Some(Err("DNS response has no A record"))
                        }
                    } else {
                        None
                    }
                });
                if let Some(r) = resp {
                    result = r;
                    break 'attempts;
                }
                if now_ms().wrapping_sub(start) >= 1000 {
                    break;
                }
                crate::sched::sleep_ms(2);
            }
        }
        if attempt < 2 {
            crate::sched::sleep_ms(100);
        }
    }
    with_net(|n| {
        n.dns_port = 0;
        n.dns_rx_len = 0;
    });
    result
}

fn dns_question_matches(pkt: &[u8], host: &str) -> bool {
    if pkt.len() < 12 {
        return false;
    }
    let mut pos = 12usize;
    for label in host.split('.') {
        if label.is_empty() || pos >= pkt.len() {
            return false;
        }
        let n = pkt[pos] as usize;
        if n != label.len() || pos + 1 + n > pkt.len() {
            return false;
        }
        for (a, b) in pkt[pos + 1..pos + 1 + n].iter().zip(label.as_bytes()) {
            if a.to_ascii_lowercase() != b.to_ascii_lowercase() {
                return false;
            }
        }
        pos += 1 + n;
    }
    if pos >= pkt.len() || pkt[pos] != 0 {
        return false;
    }
    // QTYPE + QCLASS follow the terminating root label.
    pos + 5 <= pkt.len()
}

fn skip_dns_name(pkt: &[u8], pos: &mut usize) -> bool {
    loop {
        if *pos >= pkt.len() {
            return false;
        }
        let l = pkt[*pos];
        if l & 0xc0 == 0xc0 {
            *pos += 2;
            return *pos <= pkt.len();
        }
        if l & 0xc0 != 0 {
            return false;
        }
        *pos += 1;
        if l == 0 {
            return true;
        }
        *pos += l as usize;
        if *pos > pkt.len() {
            return false;
        }
    }
}

fn parse_dns_a(pkt: &[u8]) -> Option<u32> {
    if pkt.len() < 12 {
        return None;
    }
    let qd = rd16(pkt, 4) as usize;
    let an = rd16(pkt, 6) as usize;
    let mut pos = 12usize;
    for _ in 0..qd {
        if !skip_dns_name(pkt, &mut pos) {
            return None;
        }
        pos += 4; // QTYPE + QCLASS
        if pos > pkt.len() {
            return None;
        }
    }
    for _ in 0..an {
        if !skip_dns_name(pkt, &mut pos) {
            return None;
        }
        if pos + 10 > pkt.len() {
            return None;
        }
        let typ = rd16(pkt, pos);
        let class = rd16(pkt, pos + 2);
        let rdlen = rd16(pkt, pos + 8) as usize;
        pos += 10;
        if typ == 1 && class == 1 && rdlen == 4 && pos + 4 <= pkt.len() {
            return Some(rd32(pkt, pos));
        }
        pos += rdlen;
        if pos > pkt.len() {
            return None;
        }
    }
    None
}

pub fn parse_ipv4(s: &str) -> Option<u32> {
    let mut parts = s.split('.');
    let a = parts.next()?.parse::<u8>().ok()?;
    let b = parts.next()?.parse::<u8>().ok()?;
    let c = parts.next()?.parse::<u8>().ok()?;
    let d = parts.next()?.parse::<u8>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(ipv4(a, b, c, d))
}

/// Format a network-order IPv4 address into `out`; returns the byte count.
pub fn ip_to_string(ip: u32, out: &mut [u8]) -> usize {
    let b = ip.to_be_bytes();
    let mut pos = 0;
    for (i, v) in b.iter().enumerate() {
        if i != 0 && pos < out.len() {
            out[pos] = b'.';
            pos += 1;
        }
        let mut tmp = [0u8; 3];
        let mut n = 0;
        let mut x = *v;
        if x == 0 {
            tmp[0] = b'0';
            n = 1;
        } else {
            while x > 0 {
                tmp[n] = b'0' + (x % 10);
                x /= 10;
                n += 1;
            }
        }
        while n > 0 && pos < out.len() {
            n -= 1;
            out[pos] = tmp[n];
            pos += 1;
        }
    }
    pos
}

// ---------------------------------------------------------------------------
// Sockets
// ---------------------------------------------------------------------------

fn local_port_in_use(n: &NetState, port: u16) -> bool {
    if port == 0 || n.dns_port == port {
        return true;
    }
    n.sockets
        .iter()
        .any(|s| s.used && s.local_port == port)
}

/// Pick an unused ephemeral port.  The old code just incremented a counter,
/// so two sockets could share a port and the (proto, local_port) dispatcher
/// delivered packets to the wrong one.
const EPHEMERAL_START: u16 = 49152;
const EPHEMERAL_COUNT: u32 = 65536 - EPHEMERAL_START as u32;

/// Allocate the next ephemeral port.  A monotonic scan is deliberate: the old
/// random probe returned 49152 for almost every socket, so a closed connection
/// and the next one reused the same 4-tuple and the peer dropped the SYN while
/// the old connection sat in TIME_WAIT.  Walk the whole 49152..65535 range
/// instead, wrapping only after all ports have been used.
fn alloc_ephemeral_port(n: &mut NetState) -> Option<u16> {
    let mut p = if n.next_port < EPHEMERAL_START {
        EPHEMERAL_START
    } else {
        n.next_port
    };
    for _ in 0..EPHEMERAL_COUNT {
        if !local_port_in_use(n, p) {
            n.next_port = if p == u16::MAX {
                EPHEMERAL_START
            } else {
                p + 1
            };
            return Some(p);
        }
        p = if p == u16::MAX {
            EPHEMERAL_START
        } else {
            p + 1
        };
    }
    None
}

fn alloc_socket(n: &mut NetState, proto: u8) -> Option<usize> {
    for i in 0..MAX_SOCKETS {
        if !n.sockets[i].used {
            let port = alloc_ephemeral_port(n)?;
            n.sockets[i] = Socket::empty();
            n.sockets[i].used = true;
            n.sockets[i].proto = proto;
            n.sockets[i].local_port = port;
            return Some(i);
        }
    }
    None
}

pub fn socket_open(proto: u8) -> Option<u8> {
    if !ready() || (proto != SOCK_TCP && proto != SOCK_UDP) {
        return None;
    }
    with_net(|n| alloc_socket(n, proto).map(|i| i as u8))
}

pub fn socket_close(id: u8) {
    if (id as usize) >= MAX_SOCKETS {
        return;
    }
    with_net(|n| {
        let (used, proto, state) = {
            let s = &n.sockets[id as usize];
            (s.used, s.proto, s.state)
        };
        if used
            && proto == SOCK_TCP
            && (state == SOCK_ESTABLISHED || state == SOCK_CLOSE_WAIT)
        {
            // Best-effort FIN; the socket is torn down immediately afterwards.
            let _ = send_tcp_flags(n, id as usize, TCP_FIN | TCP_ACK, &[]);
            let s = &mut n.sockets[id as usize];
            s.seq = s.seq.wrapping_add(1);
            s.state = SOCK_FIN_WAIT;
        }
        let s = &mut n.sockets[id as usize];
        s.used = false;
        s.state = SOCK_CLOSED;
        s.rx_count = 0;
        s.unacked_valid = false;
    });
}

pub fn socket_connect(id: u8, ip: u32, port: u16, timeout_ms: u32) -> bool {
    if !ready() || (id as usize) >= MAX_SOCKETS || ip == 0 || port == 0 {
        return false;
    }
    if !with_net(|n| n.sockets[id as usize].used) {
        return false;
    }
    let proto = with_net(|n| n.sockets[id as usize].proto);
    if proto == SOCK_UDP {
        if ensure_mac(ip, timeout_ms.min(2000)).is_err() {
            return false;
        }
        return with_net(|n| {
            let s = &mut n.sockets[id as usize];
            if !s.used {
                return false;
            }
            s.remote_ip = ip;
            s.remote_port = port;
            s.state = SOCK_ESTABLISHED;
            true
        });
    }

    let started = with_net(|n| {
        let s = &mut n.sockets[id as usize];
        if !s.used {
            return false;
        }
        s.remote_ip = ip;
        s.remote_port = port;
        s.seq = entropy32();
        s.ack = 0;
        s.state = SOCK_SYN_SENT;
        s.unacked_valid = false;
        true
    });
    if !started {
        return false;
    }
    if ensure_mac(ip, timeout_ms.min(1500)).is_err() {
        with_net(|n| n.sockets[id as usize].state = SOCK_CLOSED);
        return false;
    }
    let start = now_ms();
    let mut syn_at = start.wrapping_sub(500);
    loop {
        let now = now_ms();
        if now.wrapping_sub(start) >= timeout_ms {
            with_net(|n| n.sockets[id as usize].state = SOCK_CLOSED);
            return false;
        }
        if now.wrapping_sub(syn_at) >= 500 {
            let _ = with_net(|n| send_tcp_flags(n, id as usize, TCP_SYN, &[]));
            syn_at = now;
        }
        poll();
        let state = with_net(|n| n.sockets[id as usize].state);
        if state == SOCK_ESTABLISHED {
            return true;
        }
        if state == SOCK_CLOSED {
            return false;
        }
        crate::sched::sleep_ms(2);
    }
}

/// Send bytes. Returns the number accepted (0 if the socket is not ready or
/// the link/ARP failed). UDP datagrams are split at 1400-byte boundaries.
pub fn socket_send(id: u8, data: &[u8]) -> usize {
    if !present() || (id as usize) >= MAX_SOCKETS || data.is_empty() {
        return 0;
    }
    if !with_net(|n| n.sockets[id as usize].used) {
        return 0;
    }
    let (proto, remote_ip) = with_net(|n| {
        let s = &n.sockets[id as usize];
        (s.proto, s.remote_ip)
    });
    if proto == SOCK_UDP {
        if ensure_mac(remote_ip, 1000).is_err() {
            return 0;
        }
        let (local_port, remote_port) = with_net(|n| {
            let s = &n.sockets[id as usize];
            (s.local_port, s.remote_port)
        });
        let mut sent = 0;
        while sent < data.len() {
            let n = (data.len() - sent).min(1400);
            let ok = with_net(|net| {
                send_udp(net, remote_ip, local_port, remote_port, &data[sent..sent + n]).is_ok()
            });
            if !ok {
                break;
            }
            sent += n;
        }
        return sent;
    }

    let state = with_net(|n| n.sockets[id as usize].state);
    if state != SOCK_ESTABLISHED && state != SOCK_CLOSE_WAIT {
        return 0;
    }
    let mut sent = 0;
    while sent < data.len() {
        let n = (data.len() - sent).min(TCP_MSS);
        let (seq, ack) = with_net(|net| {
            let s = &net.sockets[id as usize];
            (s.seq, s.ack)
        });
        let ok = with_net(|net| {
            send_tcp_seg(net, id as usize, seq, ack, TCP_ACK | TCP_PSH, &data[sent..sent + n])
                .is_ok()
        });
        if !ok {
            break;
        }
        with_net(|net| {
            let s = &mut net.sockets[id as usize];
            s.seq = seq.wrapping_add(n as u32);
            s.unacked_seq = seq;
            s.unacked_len = n as u16;
            s.unacked_flags = TCP_ACK | TCP_PSH;
            s.unacked_time = now_ms();
            s.unacked[..n].copy_from_slice(&data[sent..sent + n]);
            s.unacked_valid = true;
        });
        sent += n;
    }
    sent
}

/// Receive bytes. Returns >0 on data, 0 at EOF, -1 on a bad socket and -2 on
/// timeout. The caller normally uses a generous timeout for blocking reads.
pub fn socket_recv(id: u8, out: &mut [u8], timeout_ms: u32) -> i64 {
    if !present() || (id as usize) >= MAX_SOCKETS || out.is_empty() {
        return -1;
    }
    let start = now_ms();
    loop {
        poll();
        let r = with_net(|n| {
            let s = &mut n.sockets[id as usize];
            if !s.used {
                return Some(-1);
            }
            if s.rx_count > 0 {
                Some(pop_rx(s, out) as i64)
            } else if s.state == SOCK_CLOSE_WAIT || s.state == SOCK_CLOSED {
                Some(0)
            } else {
                None
            }
        });
        if let Some(v) = r {
            return v;
        }
        if now_ms().wrapping_sub(start) >= timeout_ms {
            return -2;
        }
        crate::sched::sleep_ms(2);
    }
}

/// Readiness for poll/select/epoll.  Returns `(readable, writable, hup)`.
pub fn socket_poll(id: u8) -> Option<(bool, bool, bool)> {
    // Linux poll/select do not otherwise drive the polled NIC; drain RX (and
    // service retransmits) before inspecting the socket state.
    poll();
    if id as usize >= MAX_SOCKETS {
        return None;
    }
    with_net(|n| {
        let s = &n.sockets[id as usize];
        if !s.used {
            return None;
        }
        match s.proto {
            SOCK_TCP => {
                let readable = s.rx_count > 0
                    || s.state == SOCK_CLOSE_WAIT
                    || s.state == SOCK_CLOSED;
                let writable = s.state == SOCK_ESTABLISHED || s.state == SOCK_CLOSE_WAIT;
                let hup = s.state == SOCK_CLOSED
                    || (s.state == SOCK_CLOSE_WAIT && s.rx_count == 0);
                Some((readable, writable, hup))
            }
            SOCK_UDP => Some((s.rx_count > 0, true, false)),
            _ => None,
        }
    })
}

/// Protocol of an allocated socket: `SOCK_TCP` or `SOCK_UDP`.
pub fn socket_proto(id: u8) -> Option<u8> {
    if id as usize >= MAX_SOCKETS {
        return None;
    }
    with_net(|n| {
        let s = &n.sockets[id as usize];
        if s.used { Some(s.proto) } else { None }
    })
}

/// `(local_ip, local_port, remote_ip, remote_port)` for getsockname/getpeername.
pub fn socket_names(id: u8) -> Option<(u32, u16, u32, u16)> {
    if id as usize >= MAX_SOCKETS {
        return None;
    }
    with_net(|n| {
        let s = &n.sockets[id as usize];
        if !s.used {
            return None;
        }
        Some((n.ip, s.local_port, s.remote_ip, s.remote_port))
    })
}

pub fn socket_is_eof(id: u8) -> bool {
    with_net(|n| {
        (id as usize) < MAX_SOCKETS
            && n.sockets[id as usize].used
            && (n.sockets[id as usize].state == SOCK_CLOSE_WAIT
                || n.sockets[id as usize].state == SOCK_CLOSED)
            && n.sockets[id as usize].rx_count == 0
    })
}

// ---------------------------------------------------------------------------
// Kernel-side HTTP helper (shell test / diagnostics)
// ---------------------------------------------------------------------------

pub struct HttpResponse {
    pub len: usize,
    pub data: [u8; HTTP_BUF],
}

impl HttpResponse {
    const fn new() -> Self {
        HttpResponse {
            len: 0,
            data: [0; HTTP_BUF],
        }
    }
}

/// Perform a minimal HTTP/1.1 GET and read up to 4096 bytes of the response.
pub fn http_get(url: &str) -> Result<HttpResponse, &'static str> {
    let rest = url
        .strip_prefix("http://")
        .ok_or("only http:// URLs are supported")?;
    if rest.is_empty() {
        return Err("invalid URL");
    }
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.find(':') {
        Some(i) => {
            let p: u16 = hostport[i + 1..]
                .parse()
                .map_err(|_| "invalid port in URL")?;
            (&hostport[..i], p)
        }
        None => (hostport, 80),
    };
    if host.is_empty() {
        return Err("invalid URL");
    }
    let ip = if let Some(ip) = parse_ipv4(host) {
        ip
    } else {
        resolve(host)?
    };
    let sid = socket_open(SOCK_TCP).ok_or("no free socket")?;
    if !socket_connect(sid, ip, port, 5000) {
        socket_close(sid);
        return Err("TCP connect failed (no reply from host)");
    }
    let mut req = [0u8; 512];
    let mut p = 0usize;
    for part in ["GET ", path, " HTTP/1.1\r\nHost: ", hostport] {
        let b = part.as_bytes();
        if p + b.len() >= req.len() {
            socket_close(sid);
            return Err("request too large");
        }
        req[p..p + b.len()].copy_from_slice(b);
        p += b.len();
    }
    for part in ["\r\nConnection: close\r\nUser-Agent: FerrumOS/0.2\r\n\r\n"] {
        let b = part.as_bytes();
        if p + b.len() >= req.len() {
            socket_close(sid);
            return Err("request too large");
        }
        req[p..p + b.len()].copy_from_slice(b);
        p += b.len();
    }
    if socket_send(sid, &req[..p]) == 0 {
        socket_close(sid);
        return Err("TCP send failed");
    }
    let mut resp = HttpResponse::new();
    loop {
        let n = socket_recv(sid, &mut resp.data[resp.len..], 5000);
        if n <= 0 {
            break;
        }
        resp.len += n as usize;
        if resp.len >= HTTP_BUF {
            break;
        }
    }
    socket_close(sid);
    if resp.len == 0 {
        Err("empty HTTP response")
    } else {
        Ok(resp)
    }
}
