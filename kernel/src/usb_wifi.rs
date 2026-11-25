//! AR9271 / `ath9k_htc` USB WiFi M0 driver.
//!
//! M0 covers the parts that can be verified without RF: xHCI interface
//! claiming (in `usb.rs`), firmware download through the existing VFS,
//! the HTC target-ready handshake, the WMI control-service connection, and
//! the WMI firmware-version exchange.  It deliberately does **not** scan,
//! associate, install keys, transmit, or register a network interface.  A
//! `wifi` command reports exactly how far bring-up reached.
//!
//! Protocol constants and parsers live in `wifi.rs`; the xHCI transport is
//! implemented by the adapter in `usb.rs`.  This module has no Linux code and
//! no mac80211/cfg80211 dependency.

use crate::kprintln;
use crate::sync::IrqSpinLock;
use crate::vfs;
use crate::wifi;
use alloc::vec::Vec;

pub const PHASE_ABSENT: u8 = 0;
pub const PHASE_ENUMERATED: u8 = 1;
pub const PHASE_FIRMWARE: u8 = 2;
pub const PHASE_HTC_READY: u8 = 3;
pub const PHASE_WMI_READY: u8 = 4;
pub const PHASE_FAILED: u8 = 5;
pub const PHASE_UNPLUGGED: u8 = 6;

pub const FIRMWARE_PATHS: [&str; 4] = [
    "/disk/lib/firmware/ath9k_htc/htc_9271-1.4.0.fw",
    "/disk/lib/firmware/htc_9271.fw",
    "/lib/firmware/ath9k_htc/htc_9271-1.4.0.fw",
    "/lib/firmware/htc_9271.fw",
];

/// The `ath9k_htc` firmware version required by the Linux driver.  The M0
/// path refuses anything older instead of pretending the target is usable.
pub const FW_MAJOR_REQ: u16 = 1;
pub const FW_MINOR_REQ: u16 = 3;
/// The AR9271 uses 33 host credits for its bulk TX pipe.
pub const HTC_CREDITS_AR9271: u16 = 33;
pub const HTC_READY_TIMEOUT_MS: u64 = 1000;
pub const HTC_CONNECT_TIMEOUT_MS: u64 = 1000;
pub const HTC_CONTROL_TIMEOUT_MS: u64 = 1000;
pub const WMI_TIMEOUT_MS: u64 = 1000;
pub const FIRMWARE_CONTROL_TIMEOUT_MS: u64 = 2000;
pub const MAX_RX_FRAME: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiError {
    NoDevice,
    NoFirmware,
    NoMemory,
    FirmwareSize,
    Read,
    Timeout(&'static str),
    Protocol(&'static str),
    Usb(&'static str),
    UsbCode(u8),
    Htc(&'static str),
    Wmi(&'static str),
    Version,
}

impl WifiError {
    pub fn name(self) -> &'static str {
        match self {
            WifiError::NoDevice => "no AR9271 WiFi device",
            WifiError::NoFirmware => "firmware file not found",
            WifiError::NoMemory => "out of memory for firmware",
            WifiError::FirmwareSize => "firmware size outside the M0 bound",
            WifiError::Read => "firmware VFS read failed",
            WifiError::Timeout(what) => match what {
                "firmware" => "firmware transfer timed out",
                "ready" => "HTC target-ready timed out",
                "connect" => "HTC service connect timed out",
                "control" => "HTC control transfer timed out",
                "wmi" => "WMI firmware-version timed out",
                _ => "USB transfer timed out",
            },
            WifiError::Protocol(what) => match what {
                "ready" => "malformed HTC ready message",
                "connect" => "malformed HTC connect response",
                "wmi" => "malformed WMI response",
                "frame" => "malformed HTC frame",
                _ => "protocol error",
            },
            WifiError::Usb(why) => why,
            WifiError::UsbCode(_) => "USB transfer completion error",
            WifiError::Htc(_) => "HTC handshake failed",
            WifiError::Wmi(_) => "WMI handshake failed",
            WifiError::Version => "firmware version is older than 1.3",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Status {
    pub present: bool,
    pub phase: u8,
    pub index: u8,
    pub slot: u8,
    pub port: u8,
    pub route: u32,
    pub speed: u8,
    pub speed_label: &'static str,
    pub vid: u16,
    pub pid: u16,
    pub interface: u8,
    pub alternate: u8,
    pub config_value: u8,
    pub endpoint_count: u8,
    pub bulk_out_addr: u8,
    pub bulk_out_maxp: u16,
    pub bulk_in_addr: u8,
    pub bulk_in_maxp: u16,
    pub reg_in_addr: u8,
    pub reg_in_maxp: u16,
    pub reg_out_addr: u8,
    pub reg_out_maxp: u16,
    pub firmware_len: u32,
    pub firmware_written: u32,
    pub firmware_path: [u8; 128],
    pub firmware_path_len: u8,
    pub htc_ready: bool,
    pub htc_credits: u16,
    pub htc_credit_size: u16,
    pub htc_max_endpoints: u8,
    pub wmi_endpoint: u8,
    pub wmi_ready: bool,
    pub fw_major: u16,
    pub fw_minor: u16,
    pub errors: u32,
    pub last_stage: &'static str,
    pub last_error: &'static str,
}

impl Status {
    const fn empty() -> Self {
        Status {
            present: false,
            phase: PHASE_ABSENT,
            index: 0,
            slot: 0,
            port: 0,
            route: 0,
            speed: 0,
            speed_label: "unknown",
            vid: 0,
            pid: 0,
            interface: 0,
            alternate: 0,
            config_value: 0,
            endpoint_count: 0,
            bulk_out_addr: 0,
            bulk_out_maxp: 0,
            bulk_in_addr: 0,
            bulk_in_maxp: 0,
            reg_in_addr: 0,
            reg_in_maxp: 0,
            reg_out_addr: 0,
            reg_out_maxp: 0,
            firmware_len: 0,
            firmware_written: 0,
            firmware_path: [0; 128],
            firmware_path_len: 0,
            htc_ready: false,
            htc_credits: 0,
            htc_credit_size: 0,
            htc_max_endpoints: 0,
            wmi_endpoint: 0,
            wmi_ready: false,
            fw_major: 0,
            fw_minor: 0,
            errors: 0,
            last_stage: "none",
            last_error: "",
        }
    }
}

static STATUS_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut STATUS: Status = Status::empty();

fn update<F: FnOnce(&mut Status)>(f: F) {
    let _g = STATUS_LOCK.lock();
    unsafe {
        f(&mut STATUS);
    }
}

pub fn status() -> Status {
    let _g = STATUS_LOCK.lock();
    unsafe { STATUS }
}

fn set_path(s: &mut Status, path: &str) {
    let n = path.len().min(s.firmware_path.len() - 1);
    s.firmware_path[..n].copy_from_slice(&path.as_bytes()[..n]);
    s.firmware_path[n] = 0;
    s.firmware_path_len = n as u8;
}

fn path_str(s: &Status) -> &str {
    let n = (s.firmware_path_len as usize).min(s.firmware_path.len());
    core::str::from_utf8(&s.firmware_path[..n]).unwrap_or("?")
}

pub fn phase_name(phase: u8) -> &'static str {
    match phase {
        PHASE_ABSENT => "absent",
        PHASE_ENUMERATED => "enumerated",
        PHASE_FIRMWARE => "firmware loading",
        PHASE_HTC_READY => "HTC ready",
        PHASE_WMI_READY => "WMI ready",
        PHASE_FAILED => "failed",
        PHASE_UNPLUGGED => "unplugged",
        _ => "unknown",
    }
}

pub fn record_device(
    index: usize,
    slot: u8,
    port: u8,
    route: u32,
    speed: u8,
    speed_label: &'static str,
    vid: u16,
    pid: u16,
    cfg: &wifi::WifiConfig,
) {
    update(|s| {
        let errors = s.errors;
        *s = Status::empty();
        s.errors = errors;
        s.present = true;
        s.phase = PHASE_ENUMERATED;
        s.index = index.min(255) as u8;
        s.slot = slot;
        s.port = port;
        s.route = route;
        s.speed = speed;
        s.speed_label = speed_label;
        s.vid = vid;
        s.pid = pid;
        s.interface = cfg.interface;
        s.alternate = cfg.alternate;
        s.config_value = cfg.config_value;
        s.endpoint_count = cfg.endpoint_count;
        s.bulk_out_addr = cfg.bulk_out.addr;
        s.bulk_out_maxp = cfg.bulk_out.max_packet;
        s.bulk_in_addr = cfg.bulk_in.addr;
        s.bulk_in_maxp = cfg.bulk_in.max_packet;
        s.reg_in_addr = cfg.reg_in.addr;
        s.reg_in_maxp = cfg.reg_in.max_packet;
        s.reg_out_addr = cfg.reg_out.addr;
        s.reg_out_maxp = cfg.reg_out.max_packet;
        s.last_stage = "enumerated";
    });
}

pub fn record_firmware(path: &str, len: usize) {
    update(|s| {
        s.phase = PHASE_FIRMWARE;
        s.firmware_len = len.min(u32::MAX as usize) as u32;
        s.firmware_written = 0;
        set_path(s, path);
        s.last_stage = "firmware";
        s.last_error = "";
    });
}

pub fn record_unplugged() {
    update(|s| {
        s.present = false;
        s.phase = PHASE_UNPLUGGED;
        s.htc_ready = false;
        s.wmi_ready = false;
        s.last_stage = "unplugged";
    });
}

pub fn record_failure(stage: &'static str, e: WifiError) {
    update(|s| {
        s.phase = PHASE_FAILED;
        s.errors = s.errors.saturating_add(1);
        s.last_stage = stage;
        s.last_error = e.name();
    });
}

/// Firmware bytes plus the path they came from.  The VFS read is bounded and
/// never runs at boot: `/disk` is mounted after `usb::init`, so firmware is
/// loaded explicitly with `wifi load` once the shell is available.
pub struct Firmware {
    pub data: Vec<u8>,
    path: [u8; 128],
    path_len: u8,
}

impl Firmware {
    pub fn path(&self) -> &str {
        let n = (self.path_len as usize).min(self.path.len());
        core::str::from_utf8(&self.path[..n]).unwrap_or("?")
    }
}

fn read_firmware(path: &str) -> Result<Firmware, WifiError> {
    let Some(idx) = (unsafe { vfs::lookup(path) }) else {
        return Err(WifiError::NoFirmware);
    };
    if vfs::is_dir(idx) {
        return Err(WifiError::NoFirmware);
    }
    let size = vfs::size(idx);
    if size == 0 || size > wifi::FIRMWARE_MAX as u64 {
        return Err(WifiError::FirmwareSize);
    }
    if size < wifi::FIRMWARE_MIN as u64 {
        return Err(WifiError::FirmwareSize);
    }
    let size = size as usize;
    let mut data = Vec::new();
    if data.try_reserve_exact(size).is_err() {
        return Err(WifiError::NoMemory);
    }
    data.resize(size, 0);
    let mut got = 0usize;
    while got < size {
        match unsafe { vfs::read_at(idx, got as u64, &mut data[got..]) } {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return Err(WifiError::Read),
        }
    }
    if got != size {
        return Err(WifiError::Read);
    }
    let mut fw = Firmware {
        data,
        path: [0; 128],
        path_len: 0,
    };
    let n = path.len().min(fw.path.len() - 1);
    fw.path[..n].copy_from_slice(&path.as_bytes()[..n]);
    fw.path[n] = 0;
    fw.path_len = n as u8;
    Ok(fw)
}

pub fn load_firmware(explicit: Option<&str>) -> Result<Firmware, WifiError> {
    if let Some(path) = explicit {
        return read_firmware(path);
    }
    let mut last = WifiError::NoFirmware;
    for path in FIRMWARE_PATHS {
        match read_firmware(path) {
            Ok(fw) => return Ok(fw),
            Err(e) => last = e,
        }
    }
    Err(last)
}

// ---------------------------------------------------------------------------
// Transport interface implemented by the xHCI driver in usb.rs
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpKind {
    BulkOut,
    BulkIn,
    RegOut,
    RegIn,
}

pub trait Transport {
    /// Vendor request 0x40 (host-to-device, vendor, device recipient).
    fn control_out(&mut self, request: u8, value: u16, data: &[u8]) -> Result<(), WifiError>;
    /// One USB transfer on a HTC pipe.  Completion means the data left or
    /// entered the host buffer, not that the target parsed it.
    fn frame_out(&mut self, ep: EpKind, data: &[u8], timeout_ms: u64) -> Result<(), WifiError>;
    fn frame_in(&mut self, ep: EpKind, out: &mut [u8], timeout_ms: u64) -> Result<usize, WifiError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootOutcome {
    pub htc_credits: u16,
    pub htc_credit_size: u16,
    pub htc_max_endpoints: u8,
    pub wmi_endpoint: u8,
    pub fw_major: u16,
    pub fw_minor: u16,
}

fn send_htc<T: Transport>(
    t: &mut T,
    endpoint: u8,
    payload: &[u8],
    timeout_ms: u64,
    stage: &'static str,
) -> Result<(), WifiError> {
    if payload.len() > wifi::HTC_MAX_PAYLOAD {
        return Err(WifiError::Protocol("frame"));
    }
    let mut frame = [0u8; wifi::HTC_FRAME_HDR_LEN + 64];
    let total = wifi::encode_htc_frame(&mut frame, endpoint, 0, payload)
        .map_err(|_| WifiError::Protocol("frame"))?;
    t.frame_out(EpKind::RegOut, &frame[..total], timeout_ms)
        .map_err(|e| match e {
            WifiError::Timeout(_) => WifiError::Timeout(stage),
            other => other,
        })
}

fn parse_htc_ready(frame: &[u8]) -> Result<wifi::HtcReady, WifiError> {
    let f = wifi::parse_htc_frame(frame).map_err(|_| WifiError::Protocol("frame"))?;
    if f.header.endpoint != 0 {
        return Err(WifiError::Protocol("ready"));
    }
    wifi::parse_ready(f.payload).map_err(|_| WifiError::Protocol("ready"))
}

fn wait_connect_response<T: Transport>(
    t: &mut T,
    service_id: u16,
) -> Result<wifi::ConnectResponse, WifiError> {
    let mut buf = [0u8; MAX_RX_FRAME];
    for _ in 0..4 {
        let n = match t.frame_in(EpKind::RegIn, &mut buf, HTC_CONNECT_TIMEOUT_MS) {
            Ok(n) => n,
            Err(WifiError::Timeout(_)) => return Err(WifiError::Timeout("connect")),
            Err(e) => return Err(e),
        };
        let f = match wifi::parse_htc_frame(&buf[..n]) {
            Ok(f) => f,
            Err(_) => return Err(WifiError::Protocol("connect")),
        };
        if f.header.endpoint != 0 {
            continue;
        }
        let Some(msg) = f.payload.get(0..2) else {
            continue;
        };
        let msg = u16::from_be_bytes([msg[0], msg[1]]);
        if msg == wifi::HTC_MSG_READY {
            // A duplicate target-ready announcement is harmless; refresh the
            // reported credits but keep waiting for the connect response.
            if let Ok(r) = wifi::parse_ready(f.payload) {
                update(|s| {
                    s.htc_credits = r.credits;
                    s.htc_credit_size = r.credit_size;
                    s.htc_max_endpoints = r.max_endpoints;
                });
            }
            continue;
        }
        if msg != wifi::HTC_MSG_CONNECT_SERVICE_RESPONSE {
            continue;
        }
        let r = wifi::parse_connect_response(f.payload)
            .map_err(|_| WifiError::Protocol("connect"))?;
        if r.service_id != service_id {
            continue;
        }
        if r.status != wifi::HTC_SERVICE_SUCCESS {
            update(|s| {
                s.last_stage = "htc connect";
                s.last_error = "service connection refused";
            });
            return Err(WifiError::Htc("service connection refused"));
        }
        return Ok(r);
    }
    Err(WifiError::Timeout("connect"))
}

fn wait_fw_version<T: Transport>(
    t: &mut T,
    wmi_endpoint: u8,
    sequence: u16,
) -> Result<wifi::FwVersion, WifiError> {
    let mut buf = [0u8; MAX_RX_FRAME];
    for _ in 0..8 {
        let n = match t.frame_in(EpKind::RegIn, &mut buf, WMI_TIMEOUT_MS) {
            Ok(n) => n,
            Err(WifiError::Timeout(_)) => return Err(WifiError::Timeout("wmi")),
            Err(e) => return Err(e),
        };
        let f = match wifi::parse_htc_frame(&buf[..n]) {
            Ok(f) => f,
            Err(_) => return Err(WifiError::Protocol("wmi")),
        };
        if f.header.endpoint != wmi_endpoint {
            continue;
        }
        let hdr = wifi::parse_wmi_header(f.payload).map_err(|_| WifiError::Protocol("wmi"))?;
        if hdr.command_id & 0x1000 != 0 {
            // WMI event (TGT_RDY, SWBA, ...) rather than the command reply.
            if hdr.command_id == wifi::WMI_TGT_RDY_EVENT {
                update(|s| s.last_stage = "WMI target-ready event");
            }
            continue;
        }
        if hdr.command_id != wifi::WMI_GET_FW_VERSION_CMD || hdr.sequence != sequence {
            continue;
        }
        if f.payload.len() < 8 {
            return Err(WifiError::Protocol("wmi"));
        }
        return wifi::parse_fw_version(&f.payload[4..8]).map_err(|_| WifiError::Protocol("wmi"));
    }
    Err(WifiError::Timeout("wmi"))
}

/// Download firmware and perform the HTC/WMI boot sequence.  Every wait is
/// bounded; a failure is reported and the driver does not claim a usable
/// interface.
pub fn boot<T: Transport>(t: &mut T, fw: &[u8]) -> Result<BootOutcome, WifiError> {
    let result = boot_inner(t, fw);
    if let Err(e) = result {
        update(|s| {
            s.phase = PHASE_FAILED;
            s.errors = s.errors.saturating_add(1);
            s.last_error = e.name();
        });
    }
    result
}

fn boot_inner<T: Transport>(t: &mut T, fw: &[u8]) -> Result<BootOutcome, WifiError> {
    let chunks = wifi::FirmwareChunks::new(fw.len()).map_err(|_| WifiError::FirmwareSize)?;
    update(|s| {
        s.phase = PHASE_FIRMWARE;
        s.firmware_len = fw.len().min(u32::MAX as usize) as u32;
        s.firmware_written = 0;
        s.htc_ready = false;
        s.wmi_ready = false;
        s.last_stage = "firmware";
        s.last_error = "";
    });

    for chunk in chunks {
        let end = chunk.offset + chunk.length;
        let data = fw
            .get(chunk.offset..end)
            .ok_or(WifiError::FirmwareSize)?;
        t.control_out(
            wifi::FIRMWARE_DOWNLOAD_REQ,
            (chunk.address >> 8) as u16,
            data,
        )
        .map_err(|e| match e {
            WifiError::Timeout(_) => WifiError::Timeout("firmware"),
            other => other,
        })?;
        update(|s| {
            s.firmware_written = end.min(u32::MAX as usize) as u32;
        });
    }

    t.control_out(
        wifi::FIRMWARE_COMPLETE_REQ,
        wifi::firmware_complete_value(),
        &[],
    )
    .map_err(|e| match e {
        WifiError::Timeout(_) => WifiError::Timeout("firmware"),
        other => other,
    })?;

    update(|s| s.last_stage = "HTC ready");

    let mut buf = [0u8; MAX_RX_FRAME];
    let n = match t.frame_in(EpKind::RegIn, &mut buf, HTC_READY_TIMEOUT_MS) {
        Ok(n) => n,
        Err(WifiError::Timeout(_)) => return Err(WifiError::Timeout("ready")),
        Err(e) => return Err(e),
    };
    let ready = parse_htc_ready(&buf[..n])?;
    update(|s| {
        s.htc_ready = true;
        s.phase = PHASE_HTC_READY;
        s.htc_credits = ready.credits;
        s.htc_credit_size = ready.credit_size;
        s.htc_max_endpoints = ready.max_endpoints;
        s.last_stage = "HTC WMI connect";
    });

    // The WMI control service is the only service M0 needs.  Its HTC data
    // path is the interrupt pair: dl=EP3 (host receives), ul=EP4 (host sends).
    let req = wifi::build_connect_service(
        wifi::WMI_CONTROL_SVC,
        0,
        wifi::HTC_REG_IN_PIPE,
        wifi::HTC_REG_OUT_PIPE,
    );
    send_htc(t, 0, &req, HTC_CONTROL_TIMEOUT_MS, "connect")?;
    let resp = wait_connect_response(t, wifi::WMI_CONTROL_SVC)?;
    update(|s| {
        s.wmi_endpoint = resp.endpoint;
        s.last_stage = "HTC config-pipe";
    });

    let cp = wifi::build_config_pipe(wifi::HTC_BULK_OUT_PIPE, HTC_CREDITS_AR9271);
    send_htc(t, 0, &cp, HTC_CONTROL_TIMEOUT_MS, "control")?;
    let sc = wifi::build_setup_complete();
    send_htc(t, 0, &sc, HTC_CONTROL_TIMEOUT_MS, "control")?;

    update(|s| s.last_stage = "WMI firmware version");
    let mut wmi = [0u8; 8];
    let wrote = wifi::encode_wmi_header(&mut wmi, wifi::WMI_GET_FW_VERSION_CMD, 1)
        .map_err(|_| WifiError::Protocol("wmi"))?;
    let mut frame = [0u8; wifi::HTC_FRAME_HDR_LEN + 4];
    let total = wifi::encode_htc_frame(&mut frame, resp.endpoint, 0, &wmi[..wrote])
        .map_err(|_| WifiError::Protocol("frame"))?;
    t.frame_out(EpKind::RegOut, &frame[..total], HTC_CONTROL_TIMEOUT_MS)
        .map_err(|e| match e {
            WifiError::Timeout(_) => WifiError::Timeout("wmi"),
            other => other,
        })?;

    let version = wait_fw_version(t, resp.endpoint, 1)?;
    if version.major != FW_MAJOR_REQ || version.minor < FW_MINOR_REQ {
        return Err(WifiError::Version);
    }

    update(|s| {
        s.phase = PHASE_WMI_READY;
        s.wmi_ready = true;
        s.fw_major = version.major;
        s.fw_minor = version.minor;
        s.last_stage = "WMI ready";
        s.last_error = "";
    });
    kprintln!(
        "  wifi: AR9271 firmware {}.{} ready, HTC credits {} x {} B, WMI endpoint {}, max {} endpoints",
        version.major,
        version.minor,
        ready.credits,
        ready.credit_size,
        resp.endpoint,
        ready.max_endpoints
    );
    kprintln!(
        "  wifi: M0 stops before scan/association; no RF transmit and no network interface"
    );
    Ok(BootOutcome {
        htc_credits: ready.credits,
        htc_credit_size: ready.credit_size,
        htc_max_endpoints: ready.max_endpoints,
        wmi_endpoint: resp.endpoint,
        fw_major: version.major,
        fw_minor: version.minor,
    })
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

pub fn print_status() {
    let s = status();
    if !s.present {
        match s.phase {
            PHASE_UNPLUGGED => kprintln!("wifi: AR9271 removed; firmware/HTC state cleared"),
            PHASE_FAILED => kprintln!(
                "wifi: AR9271 not ready (last failure: {}: {})",
                s.last_stage,
                s.last_error
            ),
            _ => kprintln!(
                "wifi: no supported AR9271 USB device enumerated (QEMU has no AR9271 model)"
            ),
        }
        kprintln!(
            "wifi: M0 scaffold only: no scan, no association, no key, no RF transmit, no net interface"
        );
        kprintln!("wifi: use 'wifi selftest' for the hardware-independent protocol checks");
        return;
    }
    kprintln!(
        "wifi: AR9271 M0 idx {} slot {} port {} route {:#x} {} {:04x}:{:04x} iface {} config {} phase '{}'",
        s.index,
        s.slot,
        s.port,
        s.route,
        s.speed_label,
        s.vid,
        s.pid,
        s.interface,
        s.config_value,
        phase_name(s.phase)
    );
    kprintln!(
        "  endpoints: EP{:02x} bulk OUT {} B, EP{:02x} bulk IN {} B, EP{:02x} int IN {} B, EP{:02x} int OUT {} B ({} total)",
        s.bulk_out_addr,
        s.bulk_out_maxp,
        s.bulk_in_addr,
        s.bulk_in_maxp,
        s.reg_in_addr,
        s.reg_in_maxp,
        s.reg_out_addr,
        s.reg_out_maxp,
        s.endpoint_count
    );
    if s.firmware_len == 0 {
        kprintln!(
            "  firmware: not loaded (run 'wifi load [path]' after /disk is mounted; searched {} paths)",
            FIRMWARE_PATHS.len()
        );
    } else {
        kprintln!(
            "  firmware: {} of {} bytes from {}",
            s.firmware_written,
            s.firmware_len,
            path_str(&s)
        );
    }
    if s.htc_ready {
        kprintln!(
            "  HTC: target ready, credits {} x {} B, max endpoints {}",
            s.htc_credits,
            s.htc_credit_size,
            s.htc_max_endpoints
        );
    } else {
        kprintln!("  HTC: target not ready");
    }
    if s.wmi_ready {
        kprintln!(
            "  WMI: control endpoint {}, firmware {}.{}",
            s.wmi_endpoint,
            s.fw_major,
            s.fw_minor
        );
    } else {
        kprintln!("  WMI: not connected");
    }
    if s.phase == PHASE_FAILED {
        kprintln!("  last failure: {}: {}", s.last_stage, s.last_error);
    }
    kprintln!(
        "  state: no scan, no association, no key, no RF transmit, no net interface (M0)"
    );
}

/// Hardware-independent parser/framing checks.  The shell prints the
/// machine-checkable `WIFI-SELFTEST-RC failures=N` marker.
pub fn selftest() -> u32 {
    kprintln!("wifi: protocol self-test (no hardware)");
    let failures = wifi::selftest(&mut |name, ok| {
        kprintln!("  [{}] {}", if ok { "PASS" } else { "FAIL" }, name);
    });
    failures
}
