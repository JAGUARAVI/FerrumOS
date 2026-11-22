// nativeabi: proves the native (int 0x80 / `syscall`, abi=0) IPC and device
// ABI added by docs/NATIVE_IPC.md:
//
//   * AF_UNIX socketpair, bind/connect/listen/accept, poll readiness;
//   * SCM_RIGHTS descriptor passing (memfd), used in the receiver;
//   * memfd_create + ftruncate + fstat + MAP_SHARED mmap through two mappings,
//     and munmap that keeps the shared pages alive;
//   * /dev/input/event0 open + EVIOCGNAME/EVIOCGID/EVIOCGBIT + poll/read;
//   * /dev/dri/card0 open + DRM_IOCTL_VERSION/GET_CAP + non-blocking poll;
//   * /dev/ptmx -> /dev/pts/N open/ioctl/write/poll/read.
//
// No Linux ABI, no libc, no dynamic linker.  Only user/userlib.rs wrappers.
#![no_std]
#![no_main]

include!("../userlib.rs");

const EVDEV_IOCTL_GNAME: usize = 0x8040_4506; // _IOC(READ, 'E', 0x06, 64)
const EVDEV_IOCTL_GID: usize = 0x8008_4502; // _IOC(READ, 'E', 0x02, 8)
const EVDEV_IOCTL_GBIT0: usize = 0x8008_4520; // EVIOCGBIT(0, 8)
const DRM_IOCTL_VERSION: usize = 0xC040_6400; // _IOWR('d', 0x00, 64)
const DRM_IOCTL_GET_CAP: usize = 0xC010_640C; // _IOWR('d', 0x0c, 16)
const DRM_CAP_DUMB_BUFFER: u64 = 0x1;

#[repr(C)]
struct DrmVersion {
    major: i32,
    minor: i32,
    patchlevel: i32,
    name_len: usize,
    name: *mut u8,
    date_len: usize,
    date: *mut u8,
    desc_len: usize,
    desc: *mut u8,
}

const _: () = assert!(core::mem::size_of::<DrmVersion>() == 64);

#[repr(C)]
struct DrmGetCap {
    capability: u64,
    value: u64,
}

fn fail(step: &str, r: isize) -> i32 {
    println!("NATIVEABI-FAIL {} ({})", step, Dec(r as i64));
    1
}

fn eq(step: &str, got: isize, want: isize) -> bool {
    if got != want {
        println!("NATIVEABI-FAIL {} got={} want={}", step, Dec(got as i64), Dec(want as i64));
        return false;
    }
    true
}

fn cmsg_roundup(n: usize) -> usize {
    (n + 7) & !7
}

fn send_fd_msg(sock: usize, fd: usize, payload: &[u8], ctrl: &mut [u8], hdr: &mut MsgHdr) -> isize {
    let mut iov = IoVec {
        base: payload.as_ptr() as usize,
        len: payload.len(),
    };
    let clen = 16 + 4;
    for b in ctrl.iter_mut() {
        *b = 0;
    }
    ctrl[0..8].copy_from_slice(&(clen as u64).to_le_bytes());
    ctrl[8..12].copy_from_slice(&SOL_SOCKET.to_le_bytes());
    ctrl[12..16].copy_from_slice(&SCM_RIGHTS.to_le_bytes());
    ctrl[16..20].copy_from_slice(&(fd as i32).to_le_bytes());
    *hdr = MsgHdr::zeroed();
    hdr.iov = &mut iov as *mut IoVec as usize;
    hdr.iovlen = 1;
    hdr.control = ctrl.as_mut_ptr() as usize;
    hdr.controllen = cmsg_roundup(clen);
    sendmsg(sock, hdr, 0)
}

fn recv_fd_msg(sock: usize, buf: &mut [u8], ctrl: &mut [u8], hdr: &mut MsgHdr) -> isize {
    let mut iov = IoVec {
        base: buf.as_mut_ptr() as usize,
        len: buf.len(),
    };
    for b in ctrl.iter_mut() {
        *b = 0;
    }
    *hdr = MsgHdr::zeroed();
    hdr.iov = &mut iov as *mut IoVec as usize;
    hdr.iovlen = 1;
    hdr.control = ctrl.as_mut_ptr() as usize;
    hdr.controllen = ctrl.len();
    recvmsg(sock, hdr, 0)
}

fn at(addr: isize) -> *mut u8 {
    addr as *mut u8
}

fn eq_bytes(step: &str, got: &[u8], want: &[u8]) -> bool {
    if got != want {
        println!(
            "NATIVEABI-FAIL {} got_len={} want_len={}",
            step,
            Dec(got.len() as i64),
            Dec(want.len() as i64)
        );
        return false;
    }
    true
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    // Keep every borrowed buffer alive in this frame: the syscalls copy
    // through the validated page tables, and the kernel may yield.
    let mut ctrl = [0u8; 64];
    let mut ctrl2 = [0u8; 64];
    let mut msg = [0u8; 64];
    let mut hdr = MsgHdr::zeroed();
    let mut hdr2 = MsgHdr::zeroed();

    // The legacy `int 0x80` entry must reach the same 68+ dispatch table as
    // the native `syscall` entry.  Exercise one four-argument call there.
    let mut ipair = [0i32; 2];
    let r = unsafe {
        syscall4_int80(
            SYS_SOCKETPAIR,
            AF_UNIX as usize,
            SOCK_STREAM,
            0,
            ipair.as_mut_ptr() as usize,
        )
    };
    if !eq("int80 socketpair", r, 0) {
        return 1;
    }
    let mut ipf = [PollFd::new(ipair[0], POLLOUT)];
    let r = unsafe {
        syscall3_int80(
            SYS_POLL,
            ipf.as_mut_ptr() as usize,
            ipf.len(),
            1000,
        )
    };
    if r != 1 || ipf[0].revents & POLLOUT == 0 {
        return fail("int80 poll", r);
    }
    let _ = close(ipair[0] as usize);
    let _ = close(ipair[1] as usize);
    println!("NATIVEABI-OK INT80");

    // --- AF_UNIX socketpair + SCM_RIGHTS ---------------------------------
    let mut pair = [0i32; 2];
    let r = socketpair(AF_UNIX, SOCK_STREAM, 0, &mut pair);
    if !eq("socketpair", r, 0) {
        return 1;
    }
    let (sa, sb) = (pair[0] as usize, pair[1] as usize);

    let mfd = memfd_create(b"nativeabi-pass", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if mfd < 0 {
        return fail("memfd_create", mfd);
    }
    let mfd = mfd as usize;
    if !eq("ftruncate pass", ftruncate(mfd, 4096), 0) {
        return 1;
    }
    let secret = b"SCM-RIGHTS-DATA";
    if !eq("write pass", write(mfd, secret), secret.len() as isize) {
        return 1;
    }
    if !eq("lseek pass", lseek(mfd, 0, SEEK_SET), 0) {
        return 1;
    }
    let r = send_fd_msg(sa, mfd, b"FDPASS", &mut ctrl, &mut hdr);
    if !eq("sendmsg SCM_RIGHTS", r, 6) {
        return 1;
    }
    let mut pf = [PollFd::new(sb as i32, POLLIN)];
    let r = poll(&mut pf, 1000);
    if r != 1 || pf[0].revents & POLLIN == 0 {
        return fail("poll socketpair", r);
    }
    let r = recv_fd_msg(sb, &mut msg, &mut ctrl2, &mut hdr2);
    if !eq("recvmsg", r, 6) {
        return 1;
    }
    if !eq_bytes("SCM payload", &msg[..6], b"FDPASS") {
        return 1;
    }
    let clen = u64::from_le_bytes(ctrl2[0..8].try_into().unwrap()) as usize;
    let level = i32::from_le_bytes(ctrl2[8..12].try_into().unwrap());
    let typ = i32::from_le_bytes(ctrl2[12..16].try_into().unwrap());
    if clen != 20 || level != SOL_SOCKET || typ != SCM_RIGHTS || hdr2.controllen != 20 {
        return fail("SCM cmsg header", clen as isize);
    }
    let recvf = i32::from_le_bytes(ctrl2[16..20].try_into().unwrap());
    if recvf < 0 {
        return fail("SCM fd", recvf as isize);
    }
    let recvf = recvf as usize;
    let r = mmap_fd(recvf, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, 0);
    if r < 0 {
        return fail("mmap received memfd", r);
    }
    let shared = r;
    let got = unsafe { core::slice::from_raw_parts(at(shared), secret.len()) };
    if !eq_bytes("received fd data", got, secret) {
        return 1;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(b"SCM-MUTATED".as_ptr(), at(shared), 11);
    }
    if !eq("lseek original", lseek(mfd, 0, SEEK_SET), 0) {
        return 1;
    }
    let mut back = [0u8; 11];
    if !eq("read original", read(mfd, &mut back), 11) {
        return 1;
    }
    if !eq_bytes("SCM shared page", &back, b"SCM-MUTATED") {
        return 1;
    }
    if !eq("munmap received", munmap(shared as usize, 4096), 0) {
        return 1;
    }
    if !eq("close received", close(recvf), 0) {
        return 1;
    }
    if !eq("close a", close(sa), 0) || !eq("close b", close(sb), 0) {
        return 1;
    }
    println!("NATIVEABI-OK AFUNIX SCM-RIGHTS");

    // --- bind/connect/listen/accept --------------------------------------
    let srv = socket(AF_UNIX, SOCK_STREAM, 0);
    if srv < 0 {
        return fail("socket listen", srv);
    }
    let srv = srv as usize;
    let addr = SockAddrUn::abstract_name(b"nativeabi-listen");
    if !eq("bind", bind(srv, addr.as_bytes()), 0) {
        return 1;
    }
    if !eq("listen", listen(srv, 4), 0) {
        return 1;
    }
    let cli = socket(AF_UNIX, SOCK_STREAM, 0);
    if cli < 0 {
        return fail("socket client", cli);
    }
    let cli = cli as usize;
    if !eq("connect", connect_unix(cli, addr.as_bytes()), 0) {
        return 1;
    }
    let mut pf = [PollFd::new(srv as i32, POLLIN)];
    if !eq("poll listener", poll(&mut pf, 1000), 1) {
        return 1;
    }
    let acc = accept(srv, 0, 0);
    if acc < 0 {
        return fail("accept", acc);
    }
    let acc = acc as usize;
    if !eq("write client", write(cli, b"HELLO-ACCEPT"), 12) {
        return 1;
    }
    let mut hb = [0u8; 12];
    if !eq("read accepted", read(acc, &mut hb), 12) {
        return 1;
    }
    if !eq_bytes("accept payload", &hb, b"HELLO-ACCEPT") {
        return 1;
    }
    if !eq("write accepted", write(acc, b"REPLY"), 5) {
        return 1;
    }
    let mut rb = [0u8; 5];
    if !eq("read client", read(cli, &mut rb), 5) {
        return 1;
    }
    if !eq_bytes("accept reply", &rb, b"REPLY") {
        return 1;
    }
    let _ = close(acc);
    let _ = close(cli);
    let _ = close(srv);
    println!("NATIVEABI-OK ACCEPT");

    // --- memfd: truncate, stat, two shared mappings, munmap --------------
    let mm = memfd_create(b"nativeabi-mmap", MFD_ALLOW_SEALING);
    if mm < 0 {
        return fail("memfd mmap", mm);
    }
    let mm = mm as usize;
    if !eq("ftruncate memfd", ftruncate(mm, 8192), 0) {
        return 1;
    }
    let mut st = FsStat {
        size: 0,
        kind: 99,
        _pad: 0,
    };
    if !eq("fstat memfd", fstat(mm, &mut st), 0) {
        return 1;
    }
    if st.size != 8192 || st.kind != 0 {
        return fail("fstat memfd size/kind", st.size as isize);
    }
    let a = mmap_fd(mm, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, 0);
    if a < 0 {
        return fail("mmap A", a);
    }
    let b = mmap_fd(mm, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, 0);
    if b < 0 {
        return fail("mmap B", b);
    }
    let pattern = b"MAPPING-A-TO-B";
    unsafe {
        core::ptr::copy_nonoverlapping(pattern.as_ptr(), at(a), pattern.len());
    }
    let seen = unsafe { core::slice::from_raw_parts(at(b), pattern.len()) };
    if !eq_bytes("mapping B sees A", seen, pattern) {
        return 1;
    }
    if !eq("munmap A", munmap(a as usize, 8192), 0) {
        return 1;
    }
    let still = unsafe { core::slice::from_raw_parts(at(b), pattern.len()) };
    if !eq_bytes("munmap keeps shared data", still, pattern) {
        return 1;
    }
    // The fd itself also observes the mapping's writes.
    if !eq("lseek memfd", lseek(mm, 0, SEEK_SET), 0) {
        return 1;
    }
    let mut viafd = [0u8; 14];
    if !eq("read memfd", read(mm, &mut viafd), 14) {
        return 1;
    }
    if !eq_bytes("fd sees mapping", &viafd, pattern) {
        return 1;
    }
    if !eq("munmap B", munmap(b as usize, 8192), 0) {
        return 1;
    }
    // Closing the descriptor after both unmaps must not double-free: the
    // address-space teardown walker skips SHARED leaves and drops the memfd
    // mapping references once.
    if !eq("close memfd", close(mm), 0) {
        return 1;
    }
    println!("NATIVEABI-OK MEMFD MMAP-SHARED MUNMAP");

    // --- pipe poll --------------------------------------------------------
    let mut pfd2 = [0i32; 2];
    if !eq("pipe", pipe(&mut pfd2), 0) {
        return 1;
    }
    if !eq("pipe write", write(pfd2[1] as usize, b"P"), 1) {
        return 1;
    }
    let mut pp = [PollFd::new(pfd2[0], POLLIN), PollFd::new(pfd2[1], POLLOUT)];
    if !eq("poll pipe", poll(&mut pp, 1000), 2) {
        return 1;
    }
    if pp[0].revents & POLLIN == 0 || pp[1].revents & POLLOUT == 0 {
        return fail("poll pipe revents", pp[0].revents as isize);
    }
    let mut pb = [0u8; 1];
    if !eq("pipe read", read(pfd2[0] as usize, &mut pb), 1) || pb[0] != b'P' {
        return 1;
    }
    // A timed poll on an empty pipe must return 0 without hanging the BSP.
    let r = poll(&mut pp[..1], 20);
    if !eq("poll timeout", r, 0) {
        return 1;
    }
    let _ = close(pfd2[0] as usize);
    let _ = close(pfd2[1] as usize);
    println!("NATIVEABI-OK POLL");

    // --- evdev ------------------------------------------------------------
    let ev = open(b"/dev/input/event0", O_RDONLY);
    if ev < 0 {
        return fail("open event0", ev);
    }
    let ev = ev as usize;
    let mut name = [0u8; 64];
    let r = ioctl(ev, EVDEV_IOCTL_GNAME, name.as_mut_ptr() as usize);
    if r <= 0 || name[0] == 0 {
        return fail("EVIOCGNAME", r);
    }
    let mut ids = [0u8; 8];
    if !eq("EVIOCGID", ioctl(ev, EVDEV_IOCTL_GID, ids.as_mut_ptr() as usize), 0) {
        return 1;
    }
    let bustype = u16::from_le_bytes([ids[0], ids[1]]);
    if bustype == 0 {
        return fail("EVIOCGID bustype", 0);
    }
    let mut bits = [0u8; 8];
    if !eq(
        "EVIOCGBIT(0)",
        ioctl(ev, EVDEV_IOCTL_GBIT0, bits.as_mut_ptr() as usize),
        0,
    ) {
        return 1;
    }
    let evmask = u64::from_le_bytes(bits);
    if evmask & (1 << 1) == 0 {
        return fail("EVIOCGBIT EV_KEY", evmask as isize);
    }
    println!("NATIVEABI-WAIT-KEY");
    let mut ep = [PollFd::new(ev as i32, POLLIN)];
    let r = poll(&mut ep, 20000);
    if r <= 0 {
        return fail("poll evdev", r);
    }
    let mut records = [0u8; 24 * 4];
    let r = read(ev, &mut records);
    if r < 24 || r % 24 != 0 {
        return fail("read evdev", r);
    }
    let mut saw_key = false;
    let mut off = 0usize;
    while off + 24 <= r as usize {
        let typ = u16::from_le_bytes([records[off + 16], records[off + 17]]);
        if typ == 1 {
            saw_key = true;
        }
        off += 24;
    }
    if !saw_key {
        return fail("evdev EV_KEY record", 0);
    }
    let _ = close(ev);
    println!("NATIVEABI-OK EVDEV");

    // --- DRM --------------------------------------------------------------
    let drm = open(b"/dev/dri/card0", O_RDWR);
    if drm < 0 {
        return fail("open card0", drm);
    }
    let drm = drm as usize;
    let mut dname = [0u8; 32];
    let mut ddate = [0u8; 16];
    let mut ddesc = [0u8; 48];
    let mut ver = DrmVersion {
        major: 0,
        minor: 0,
        patchlevel: 0,
        name_len: dname.len(),
        name: dname.as_mut_ptr(),
        date_len: ddate.len(),
        date: ddate.as_mut_ptr(),
        desc_len: ddesc.len(),
        desc: ddesc.as_mut_ptr(),
    };
    let r = ioctl(drm, DRM_IOCTL_VERSION, &mut ver as *mut DrmVersion as usize);
    if !eq("DRM_IOCTL_VERSION", r, 0) {
        return 1;
    }
    if ver.major < 1 || dname[0] != b'f' {
        return fail("DRM version payload", ver.major as isize);
    }
    let mut cap = DrmGetCap {
        capability: DRM_CAP_DUMB_BUFFER,
        value: 0,
    };
    let r = ioctl(drm, DRM_IOCTL_GET_CAP, &mut cap as *mut DrmGetCap as usize);
    if !eq("DRM_IOCTL_GET_CAP", r, 0) {
        return 1;
    }
    if cap.value != 1 {
        return fail("DRM dumb capability", cap.value as isize);
    }
    let mut dp = [PollFd::new(drm as i32, POLLIN)];
    if !eq("poll DRM timeout", poll(&mut dp, 0), 0) {
        return 1;
    }
    let _ = close(drm);
    println!("NATIVEABI-OK DRM");

    // --- PTY --------------------------------------------------------------
    let master = open(b"/dev/ptmx", O_RDWR);
    if master < 0 {
        return fail("open ptmx", master);
    }
    let master = master as usize;
    let mut ptyno = [0u32; 1];
    let r = ioctl(master, TIOCGPTN, ptyno.as_mut_ptr() as usize);
    if !eq("TIOCGPTN", r, 0) {
        return 1;
    }
    let n = ptyno[0];
    if n >= 10 {
        return fail("pty number", n as isize);
    }
    // A freshly allocated PTY starts locked; Linux userspace unlocks it with
    // TIOCSPTLCK before opening /dev/pts/N.
    let unlock = [0i32; 1];
    let r = ioctl(master, TIOCSPTLCK, unlock.as_ptr() as usize);
    if !eq("TIOCSPTLCK", r, 0) {
        return 1;
    }
    let mut path = [0u8; 11];
    path[..9].copy_from_slice(b"/dev/pts/");
    path[9] = b'0' + (n as u8);
    let slave = open(&path[..10], O_RDWR);
    if slave < 0 {
        return fail("open pts", slave);
    }
    let slave = slave as usize;
    if !eq("write pty master", write(master, b"PTYOK\n"), 6) {
        return 1;
    }
    let mut tp = [PollFd::new(slave as i32, POLLIN)];
    if !eq("poll pty slave", poll(&mut tp, 2000), 1) {
        return 1;
    }
    let mut tb = [0u8; 16];
    let r = read(slave, &mut tb);
    if r < 5 || &tb[..5] != b"PTYOK" {
        return fail("read pty slave", r);
    }
    let _ = close(slave);
    let _ = close(master);
    println!("NATIVEABI-OK PTY");

    println!("NATIVEABI-RESULT PASS");
    0
}
