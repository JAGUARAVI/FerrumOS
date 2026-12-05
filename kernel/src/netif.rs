//! Bounded multi-interface and 802.1Q VLAN model.
//!
//! This module is the interface table behind `net.rs`.  It is deliberately
//! small: at most [`MAX_NICS`] physical Ethernet NICs and [`MAX_VLANS`] VLAN
//! interfaces, no bridges, bonding, router mode or switching.  Every logical
//! interface owns its MAC, IPv4 configuration, DHCP lease, ARP and NDP
//! neighbour caches and packet counters; a VLAN interface shares the parent
//! NIC's receive/transmit queue but has its own tag and protocol state.
//!
//! The table is static and `NET_LOCK`-protected.  This module has no locks and
//! performs no I/O; `net.rs` supplies the packet path.

/// Physical NIC slots.  Two independent NICs are the M1 target (for example
/// two QEMU `e1000` devices on separate user-net subnets).
pub const MAX_NICS: usize = 2;
/// VLAN interfaces over any NIC.  VLAN IDs are bounded to the usable 802.1Q
/// range 1..=4094 (0 is priority-tag-only, 4095 is reserved).
pub const MAX_VLANS: usize = 8;
pub const MAX_IFACES: usize = MAX_NICS + MAX_VLANS;
/// `lo` is virtual: it owns 127.0.0.1/8 and has no slot in the NIC/VLAN
/// table.  `net.rs` special-cases 127/8 in bind/connect/routing (the same
/// place it already special-cased loopback), and the interface snapshot
/// synthesizes the `lo` row so `ifconfig`/`net ifaces` show it.
pub const LOOPBACK_IPV4: u32 = 0x7f00_0001;
/// Mask for the whole 127/8 loopback block.
pub const LOOPBACK_MASK: u32 = 0xff00_0000;

pub const VLAN_MIN: u16 = 1;
pub const VLAN_MAX: u16 = 4094;

/// Ethernet type for a single 802.1Q tag.  QinQ (0x88a8) is not implemented.
pub const ETH_VLAN: u16 = 0x8100;

/// ARP cache entries per logical interface.
pub const ARP_ENTRIES: usize = 8;
/// NDP neighbour entries per logical interface.
pub const NDP_ENTRIES: usize = 8;

/// Longest interface name (`eth0.4094` is 10 bytes).
pub const NAME_MAX: usize = 12;

/// One IPv4 ARP cache entry.  Entries are keyed by interface, so a neighbour
/// learned on `eth0` can never satisfy a lookup on `eth1` or a VLAN.
#[derive(Clone, Copy)]
pub struct ArpEntry {
    pub valid: bool,
    pub ip: u32,
    pub mac: [u8; 6],
    pub stamp: u32,
}

impl ArpEntry {
    pub const fn empty() -> Self {
        ArpEntry {
            valid: false,
            ip: 0,
            mac: [0; 6],
            stamp: 0,
        }
    }
}

/// One IPv6 neighbour-cache entry.  `router` records the NDP Router flag so a
/// default route can be invalidated when a router stops advertising.
#[derive(Clone, Copy)]
pub struct NdpEntry {
    pub valid: bool,
    pub ip: [u8; 16],
    pub mac: [u8; 6],
    pub router: bool,
    pub stamp: u32,
}

impl NdpEntry {
    pub const fn empty() -> Self {
        NdpEntry {
            valid: false,
            ip: [0; 16],
            mac: [0; 6],
            router: false,
            stamp: 0,
        }
    }
}

/// A logical interface: an untagged physical NIC (`vlan == 0`) or one 802.1Q
/// VLAN over it.  `parent` always names a physical NIC slot.
#[derive(Clone, Copy)]
pub struct Iface {
    pub present: bool,
    pub parent: u8,
    /// 802.1Q VLAN ID, or 0 for the untagged parent interface.
    pub vlan: u16,
    pub name: [u8; NAME_MAX],
    pub name_len: u8,
    pub mac: [u8; 6],
    /// Debounced carrier state of the parent NIC, copied here so a VLAN
    /// interface reports link up/down with its parent.
    pub link: bool,
    pub ip: u32,
    pub mask: u32,
    pub gw: u32,
    pub dns: u32,
    /// Per-interface IPv4 identification field.  Different source addresses
    /// may share an IP ID space safely, but keeping one per interface avoids
    /// reusing IDs on independent links.
    pub ip_id: u16,
    pub arp: [ArpEntry; ARP_ENTRIES],
    pub arp_next: usize,
    pub dhcp_lease: bool,
    pub lease_secs: u32,
    pub lease_start_ms: u32,
    pub dhcp_server: u32,
    /// IPv6 addresses and SLAAC state.  M1 only autoconfigures the primary
    /// untagged interface, but every interface owns the state so an NDP cache
    /// can never leak between links.
    pub ipv6_ll: [u8; 16],
    pub ipv6_ll_valid: bool,
    pub ipv6_global: [u8; 16],
    pub ipv6_global_valid: bool,
    pub ipv6_tentative: [u8; 16],
    pub ipv6_tentative_valid: bool,
    pub ipv6_prefix: [u8; 16],
    pub ipv6_prefix_len: u8,
    pub ipv6_prefix_valid: bool,
    pub ipv6_prefix_valid_lt: u32,
    pub ipv6_prefix_pref_lt: u32,
    pub ipv6_router: [u8; 16],
    pub ipv6_router_valid: bool,
    pub ipv6_router_lifetime: u16,
    pub ipv6_ra_ms: u32,
    pub ipv6_dad_active: bool,
    pub ipv6_dad_conflict: bool,
    /// DHCPv6 stateful address lease (RFC 8415): DUID, server, IA_NA address,
    /// preferred/valid lifetimes and the T1/T2 renewal timers.  Zero
    /// `dhcp6_server` means no lease.
    /// The server identifier is an opaque DUID, not an address.
    pub dhcp6_server: [u8; 16],
    pub dhcp6_server_len: u8,
    pub dhcp6_addr: [u8; 16],
    pub dhcp6_preferred_lt: u32,
    pub dhcp6_valid_lt: u32,
    pub dhcp6_t1: u32,
    pub dhcp6_t2: u32,
    pub dhcp6_lease_start_ms: u32,
    /// RDNSS server installed from an RA/RDNSS option (RFC 8106); `::` means
    /// none.  This is the resolver an AAAA lookup uses when it is set.
    pub ipv6_dns: [u8; 16],
    pub ndp: [NdpEntry; NDP_ENTRIES],
    pub ndp_next: usize,
    /// Logical packet counters.  A VLAN frame is counted on the VLAN
    /// interface; the physical NIC keeps its own counters separately.
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// Frames dropped because a tag did not match this interface (or because
    /// an untagged frame arrived on a VLAN-only identity).  These are the
    /// isolation counters used by the VLAN tests.
    pub rx_tagged_drops: u64,
    pub tx_errors: u64,
}

impl Iface {
    pub const fn empty() -> Self {
        Iface {
            present: false,
            parent: 0,
            vlan: 0,
            name: [0; NAME_MAX],
            name_len: 0,
            mac: [0; 6],
            link: false,
            ip: 0,
            mask: 0,
            gw: 0,
            dns: 0,
            ip_id: 1,
            arp: [ArpEntry::empty(); ARP_ENTRIES],
            arp_next: 0,
            dhcp_lease: false,
            lease_secs: 0,
            lease_start_ms: 0,
            dhcp_server: 0,
            ipv6_ll: [0; 16],
            ipv6_ll_valid: false,
            ipv6_global: [0; 16],
            ipv6_global_valid: false,
            ipv6_tentative: [0; 16],
            ipv6_tentative_valid: false,
            ipv6_prefix: [0; 16],
            ipv6_prefix_len: 0,
            ipv6_prefix_valid: false,
            ipv6_prefix_valid_lt: 0,
            ipv6_prefix_pref_lt: 0,
            ipv6_router: [0; 16],
            ipv6_router_valid: false,
            ipv6_router_lifetime: 0,
            ipv6_ra_ms: 0,
            ipv6_dad_active: false,
            ipv6_dad_conflict: false,
            dhcp6_server: [0; 16],
            dhcp6_server_len: 0,
            dhcp6_addr: [0; 16],
            dhcp6_preferred_lt: 0,
            dhcp6_valid_lt: 0,
            dhcp6_t1: 0,
            dhcp6_t2: 0,
            dhcp6_lease_start_ms: 0,
            ipv6_dns: [0; 16],
            ndp: [NdpEntry::empty(); NDP_ENTRIES],
            ndp_next: 0,
            rx_packets: 0,
            tx_packets: 0,
            rx_bytes: 0,
            tx_bytes: 0,
            rx_tagged_drops: 0,
            tx_errors: 0,
        }
    }

    #[inline]
    pub fn is_vlan(&self) -> bool {
        self.vlan != 0
    }

    #[inline]
    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len as usize]).unwrap_or("?")
    }

    /// Layer-3 MTU advertised for this interface.  A VLAN tag consumes four
    /// bytes of the 1518-byte (FCS-excluded) Ethernet frame but is not part of
    /// the IP MTU; the tag fit is checked when the frame is built, so an
    /// oversized tagged frame is refused rather than truncated.
    #[inline]
    pub fn mtu(&self) -> usize {
        1500
    }

    #[inline]
    pub fn has_v4(&self) -> bool {
        self.present && self.ip != 0
    }

    /// True when this interface's IPv4 prefix contains `dst`.
    #[inline]
    pub fn on_link(&self, dst: u32) -> bool {
        self.has_v4() && (dst & self.mask) == (self.ip & self.mask)
    }

    #[inline]
    pub fn dhcp_remaining_secs(&self, now_ms: u32) -> u32 {
        let elapsed = now_ms.wrapping_sub(self.lease_start_ms) / 1000;
        self.lease_secs.saturating_sub(elapsed)
    }

    pub fn clear_arp(&mut self) {
        for a in self.arp.iter_mut() {
            a.valid = false;
        }
    }

    pub fn clear_ndp(&mut self) {
        for e in self.ndp.iter_mut() {
            *e = NdpEntry::empty();
        }
        self.ndp_next = 0;
    }
}

/// Fill an interface name.  Untagged NICs are `eth0`, `eth1`, ...; VLANs are
/// `eth<parent>.<vid>`.  Returns the byte length.
pub fn format_iface_name(parent: usize, vlan: u16, out: &mut [u8; NAME_MAX]) -> u8 {
    let mut n = 0usize;
    out[n] = b'e';
    n += 1;
    out[n] = b't';
    n += 1;
    out[n] = b'h';
    n += 1;
    if parent > 9 {
        out[n] = b'1';
        n += 1;
        out[n] = b'0' + (parent % 10) as u8;
        n += 1;
    } else {
        out[n] = b'0' + parent as u8;
        n += 1;
    }
    if vlan != 0 {
        out[n] = b'.';
        n += 1;
        if vlan >= 1000 {
            out[n] = b'0' + (vlan / 1000) as u8;
            n += 1;
        }
        if vlan >= 100 {
            out[n] = b'0' + ((vlan / 100) % 10) as u8;
            n += 1;
        }
        if vlan >= 10 {
            out[n] = b'0' + ((vlan / 10) % 10) as u8;
            n += 1;
        }
        out[n] = b'0' + (vlan % 10) as u8;
        n += 1;
    }
    n as u8
}

/// Find a logical interface by its printed name.
pub fn iface_by_name(ifaces: &[Iface; MAX_IFACES], name: &str) -> Option<usize> {
    ifaces
        .iter()
        .position(|f| f.present && f.name_str() == name)
}

/// Select the egress interface for an IPv4 destination.
///
/// On-link prefixes win over the default gateway.  Ties are resolved by table
/// order (physical NICs first, then VLANs, then boot order), which keeps the
/// historical single-NIC choice and makes a duplicate prefix deterministic.
/// `0xffff_ffff` is only used by the DHCP client, which transmits through a
/// caller-selected interface and never calls this function.
pub fn route_v4(ifaces: &[Iface; MAX_IFACES], dst: u32) -> Option<usize> {
    if dst == 0 || dst == 0xffff_ffff {
        return None;
    }
    let mut gateway = None;
    for (i, f) in ifaces.iter().enumerate() {
        if !f.present || !f.link || f.ip == 0 {
            continue;
        }
        if f.on_link(dst) {
            return Some(i);
        }
        if f.gw != 0 && gateway.is_none() {
            gateway = Some(i);
        }
    }
    gateway
}

/// Source address selected for an IPv4 destination on the default route.
pub fn source_v4(ifaces: &[Iface; MAX_IFACES], dst: u32) -> Option<u32> {
    if dst == 0x7f00_0001 || (dst >> 24) == 127 {
        return Some(0x7f00_0001);
    }
    route_v4(ifaces, dst).map(|i| ifaces[i].ip)
}

/// True when `dst` is one of the node's IPv4 addresses.
pub fn is_local_v4(ifaces: &[Iface; MAX_IFACES], dst: u32) -> bool {
    if (dst >> 24) == 127 {
        return true;
    }
    ifaces.iter().any(|f| f.present && f.ip == dst)
}

/// Find the VLAN interface `(parent, vlan)` if it exists.
pub fn find_vlan(ifaces: &[Iface; MAX_IFACES], parent: usize, vlan: u16) -> Option<usize> {
    ifaces
        .iter()
        .position(|f| f.present && f.vlan == vlan && f.parent as usize == parent)
}

/// Find the untagged interface of a physical NIC.
pub fn find_untagged(ifaces: &[Iface; MAX_IFACES], parent: usize) -> Option<usize> {
    ifaces
        .iter()
        .position(|f| f.present && f.vlan == 0 && f.parent as usize == parent)
}

/// Index of the first VLAN interface on `parent` that is not the untagged one.
pub fn first_vlan(ifaces: &[Iface; MAX_IFACES], parent: usize) -> Option<usize> {
    ifaces
        .iter()
        .position(|f| f.present && f.vlan != 0 && f.parent as usize == parent)
}

/// Validate a VLAN ID for the bounded 802.1Q range.
pub fn valid_vlan(id: u16) -> bool {
    (VLAN_MIN..=VLAN_MAX).contains(&id)
}
