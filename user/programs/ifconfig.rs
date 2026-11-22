// ifconfig: report the native e1000/network state from SYS_NETINFO.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn octets(v: &[u8; 4]) {
    print!("{}.{}.{}.{}", Dec(v[0] as i64), Dec(v[1] as i64),
           Dec(v[2] as i64), Dec(v[3] as i64));
}

fn hex2(v: u8) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let b = [DIGITS[(v >> 4) as usize], DIGITS[(v & 0xf) as usize]];
    write_all(1, &b);
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut ni = NetInfo::zeroed();
    let r = netinfo(&mut ni);
    if r < 0 {
        println!("ifconfig: netinfo failed ({})", Dec(r as i64));
        return 1;
    }
    print!("eth0: flags=");
    write_all(1, if ni.link != 0 { b"UP" } else { b"DOWN" });
    write_all(1, b"  mtu 1500\n        ether ");
    hex2(ni.mac[0]); write_all(1, b":");
    hex2(ni.mac[1]); write_all(1, b":");
    hex2(ni.mac[2]); write_all(1, b":");
    hex2(ni.mac[3]); write_all(1, b":");
    hex2(ni.mac[4]); write_all(1, b":");
    hex2(ni.mac[5]); write_all(1, b"\n");
    write_all(1, b"        inet ");
    octets(&ni.ip_octets());
    write_all(1, b"  netmask ");
    octets(&ni.mask_octets());
    write_all(1, b"\n        gateway ");
    octets(&ni.gw_octets());
    write_all(1, b"  dns ");
    octets(&ni.dns_octets());
    println!("\n        RX packets {} bytes {}  TX packets {} bytes {}",
             Dec(ni.rx_packets as i64), Dec(ni.rx_bytes as i64),
             Dec(ni.tx_packets as i64), Dec(ni.tx_bytes as i64));
    0
}
