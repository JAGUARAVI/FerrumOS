//! Pure USB/WiFi protocol helpers for the AR9271 `ath9k_htc` M0 driver.
//!
//! Nothing in this module touches hardware, the VFS or the scheduler, so the
//! parser and framing rules can be exercised by the host unit test in
//! `tests/wifi/` and by `wifi selftest` on a running kernel.  The xHCI
//! transport lives in `usb.rs`; the HTC/WMI boot sequence lives in
//! `usb_wifi.rs`.
//!
//! The protocol is a clean-room implementation from the interface described
//! by the Linux `ath9k_htc` driver and IEEE 802.11-2020.  No Linux source is
//! linked into the kernel.

// ---------------------------------------------------------------------------
// USB identity and endpoints
// ---------------------------------------------------------------------------

pub const AR9271_VID: u16 = 0x0cf3;
pub const AR9271_PID: u16 = 0x9271;

/// USB bulk OUT, 512-byte max packet on the high-speed AR9271.
pub const EP_BULK_OUT: u8 = 0x01;
/// USB bulk IN, 512-byte max packet.
pub const EP_BULK_IN: u8 = 0x82;
/// USB interrupt IN (HTC control/WMI responses), 64-byte max packet.
pub const EP_REG_IN: u8 = 0x83;
/// USB interrupt OUT (HTC control/WMI requests), 64-byte max packet.
pub const EP_REG_OUT: u8 = 0x04;

pub const USB_CLASS_VENDOR: u8 = 0xff;
pub const USB_DT_CONFIG: u8 = 2;
pub const USB_DT_INTERFACE: u8 = 4;
pub const USB_DT_ENDPOINT: u8 = 5;

pub const USB_XFER_BULK: u8 = 2;
pub const USB_XFER_INTERRUPT: u8 = 3;

/// Maximum configuration descriptor accepted by the AR9271 parser.
pub const MAX_CONFIG_LEN: usize = 512;
/// The AR9271 exposes 4 required endpoints plus EP5/EP6 on some boards.
pub const MAX_INTERFACE_ENDPOINTS: u8 = 6;
/// Highest HTC endpoint id accepted by the firmware interface.
pub const HTC_ENDPOINT_MAX: u8 = 22;

/// AR9271 family devices.  The `ath9k_htc` USB id table is the source of
/// truth; the AR7010 entries are deliberately classified separately because
/// M0 only speaks the AR9271 firmware download path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chip {
    Ar9271,
    Ar7010,
    Storage,
    Unknown,
}

pub fn classify_device(vid: u16, pid: u16) -> Chip {
    match (vid, pid) {
        (0x0cf3, 0x9271)
        | (0x0cf3, 0x1006)
        | (0x0846, 0x9030)
        | (0x07b8, 0x9271)
        | (0x07d1, 0x3a10)
        | (0x13d3, 0x3327)
        | (0x13d3, 0x3328)
        | (0x13d3, 0x3346)
        | (0x13d3, 0x3348)
        | (0x13d3, 0x3349)
        | (0x13d3, 0x3350)
        | (0x04ca, 0x4605)
        | (0x040d, 0x3801)
        | (0x0cf3, 0xb003)
        | (0x0cf3, 0xb002)
        | (0x057c, 0x8403)
        | (0x0471, 0x209e)
        | (0x1eda, 0x2315) => Chip::Ar9271,
        (0x0cf3, 0x7010)
        | (0x0cf3, 0x7015)
        | (0x0846, 0x9018)
        | (0x083a, 0xa704)
        | (0x0411, 0x017f)
        | (0x0411, 0x0197)
        | (0x04da, 0x3904)
        | (0x0930, 0x0a08) => Chip::Ar7010,
        // A dual-mode AR9271 that starts in mass-storage mode and must be
        // ejected before it re-enumerates as 0cf3:9271.
        (0x0cf3, 0x20ff) => Chip::Storage,
        _ => Chip::Unknown,
    }
}

// ---------------------------------------------------------------------------
// Configuration descriptor parser
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    Truncated,
    NotConfig,
    BadInterface,
    TooManyEndpoints,
    MissingBulkOut,
    MissingBulkIn,
    MissingRegIn,
    MissingRegOut,
    BadEndpoint(&'static str),
    BadFirmwareSize,
    BadHtcFrame,
    BadHtcMessage,
    BadWmi,
    BadIe,
    BadDot11,
    BadRsn,
    BadCcmp,
}

impl ParseError {
    pub fn name(self) -> &'static str {
        match self {
            ParseError::Truncated => "truncated descriptor/frame",
            ParseError::NotConfig => "not a configuration descriptor",
            ParseError::BadInterface => "no vendor-specific AR9271 interface",
            ParseError::TooManyEndpoints => "too many interface endpoints",
            ParseError::MissingBulkOut => "missing bulk OUT endpoint 1",
            ParseError::MissingBulkIn => "missing bulk IN endpoint 2",
            ParseError::MissingRegIn => "missing interrupt IN endpoint 3",
            ParseError::MissingRegOut => "missing interrupt OUT endpoint 4",
            ParseError::BadEndpoint(_) => "endpoint has the wrong type, size or address",
            ParseError::BadFirmwareSize => "firmware size outside the M0 bound",
            ParseError::BadHtcFrame => "malformed HTC frame",
            ParseError::BadHtcMessage => "malformed HTC message",
            ParseError::BadWmi => "malformed WMI message",
            ParseError::BadIe => "malformed 802.11 information element",
            ParseError::BadDot11 => "malformed 802.11 frame",
            ParseError::BadRsn => "malformed RSN information element",
            ParseError::BadCcmp => "malformed CCMP header",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub addr: u8,
    pub attributes: u8,
    pub max_packet: u16,
    pub interval: u8,
}

impl Endpoint {
    pub const EMPTY: Endpoint = Endpoint {
        addr: 0,
        attributes: 0,
        max_packet: 0,
        interval: 0,
    };

    pub fn is_bulk(&self) -> bool {
        self.attributes & 0x03 == USB_XFER_BULK
    }

    pub fn is_interrupt(&self) -> bool {
        self.attributes & 0x03 == USB_XFER_INTERRUPT
    }

    pub fn direction_in(&self) -> bool {
        self.addr & 0x80 != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiConfig {
    pub config_value: u8,
    pub interface: u8,
    pub alternate: u8,
    pub bulk_out: Endpoint,
    pub bulk_in: Endpoint,
    pub reg_in: Endpoint,
    pub reg_out: Endpoint,
    /// Endpoints present on the interface, including EP5/EP6 which the
    /// driver does not use.
    pub endpoint_count: u8,
}

/// Parse the first vendor-specific (class 0xff, subclass 0, protocol 0)
/// interface with the exact four AR9271 endpoints.
///
/// The real device exposes six endpoints: EP1 bulk OUT, EP2 bulk IN, EP3
/// interrupt IN, EP4 interrupt OUT, and two extra bulk OUT endpoints EP5/EP6.
/// `ath9k_htc` checks the first four by endpoint number and ignores the rest;
/// this parser does the same and rejects any malformed required endpoint.
pub fn parse_config(cfg: &[u8]) -> Result<WifiConfig, ParseError> {
    if cfg.len() < 9 || cfg[1] != USB_DT_CONFIG {
        return Err(ParseError::NotConfig);
    }
    let total = u16::from_le_bytes([cfg[2], cfg[3]]) as usize;
    if total < 9 || total > cfg.len() || total > MAX_CONFIG_LEN {
        return Err(ParseError::Truncated);
    }
    let len = total;
    let config_value = cfg[5];

    let mut i = 0usize;
    let mut active = false;
    let mut interface = 0u8;
    let mut alternate = 0u8;
    let mut endpoint_count = 0u8;
    let mut bulk_out = Endpoint::EMPTY;
    let mut bulk_in = Endpoint::EMPTY;
    let mut reg_in = Endpoint::EMPTY;
    let mut reg_out = Endpoint::EMPTY;

    while i + 2 <= len {
        let blen = cfg[i] as usize;
        let btype = cfg[i + 1];
        if blen < 2 || i + blen > len {
            return Err(ParseError::Truncated);
        }
        match btype {
            USB_DT_INTERFACE => {
                if active {
                    break;
                }
                if blen < 9 {
                    return Err(ParseError::Truncated);
                }
                let class = cfg[i + 5];
                let subclass = cfg[i + 6];
                let protocol = cfg[i + 7];
                if class == USB_CLASS_VENDOR && subclass == 0 && protocol == 0 {
                    active = true;
                    interface = cfg[i + 2];
                    alternate = cfg[i + 3];
                    endpoint_count = 0;
                }
            }
            USB_DT_ENDPOINT => {
                if !active {
                    i += blen;
                    continue;
                }
                if blen < 7 {
                    return Err(ParseError::Truncated);
                }
                endpoint_count = endpoint_count.saturating_add(1);
                if endpoint_count > MAX_INTERFACE_ENDPOINTS {
                    return Err(ParseError::TooManyEndpoints);
                }
                let ep = Endpoint {
                    addr: cfg[i + 2],
                    attributes: cfg[i + 3],
                    max_packet: u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]) & 0x07ff,
                    interval: cfg[i + 6],
                };
                let mut accepted = false;
                if ep.addr == EP_BULK_OUT {
                    if !ep.is_bulk() || ep.max_packet == 0 || ep.max_packet > 512 {
                        return Err(ParseError::BadEndpoint("EP1"));
                    }
                    if bulk_out.addr != 0 {
                        return Err(ParseError::BadEndpoint("EP1 duplicate"));
                    }
                    bulk_out = ep;
                    accepted = true;
                } else if ep.addr == EP_BULK_IN {
                    if !ep.is_bulk() || ep.max_packet == 0 || ep.max_packet > 512 {
                        return Err(ParseError::BadEndpoint("EP2"));
                    }
                    if bulk_in.addr != 0 {
                        return Err(ParseError::BadEndpoint("EP2 duplicate"));
                    }
                    bulk_in = ep;
                    accepted = true;
                } else if ep.addr == EP_REG_IN {
                    if !ep.is_interrupt() || ep.max_packet == 0 || ep.max_packet > 64 {
                        return Err(ParseError::BadEndpoint("EP3"));
                    }
                    if reg_in.addr != 0 {
                        return Err(ParseError::BadEndpoint("EP3 duplicate"));
                    }
                    reg_in = ep;
                    accepted = true;
                } else if ep.addr == EP_REG_OUT {
                    if !ep.is_interrupt() || ep.max_packet == 0 || ep.max_packet > 64 {
                        return Err(ParseError::BadEndpoint("EP4"));
                    }
                    if reg_out.addr != 0 {
                        return Err(ParseError::BadEndpoint("EP4 duplicate"));
                    }
                    reg_out = ep;
                    accepted = true;
                }
                let _ = accepted;
            }
            _ => {}
        }
        i += blen;
    }

    if !active {
        return Err(ParseError::BadInterface);
    }
    if bulk_out.addr == 0 {
        return Err(ParseError::MissingBulkOut);
    }
    if bulk_in.addr == 0 {
        return Err(ParseError::MissingBulkIn);
    }
    if reg_in.addr == 0 {
        return Err(ParseError::MissingRegIn);
    }
    if reg_out.addr == 0 {
        return Err(ParseError::MissingRegOut);
    }
    Ok(WifiConfig {
        config_value,
        interface,
        alternate,
        bulk_out,
        bulk_in,
        reg_in,
        reg_out,
        endpoint_count,
    })
}

// ---------------------------------------------------------------------------
// Firmware download
// ---------------------------------------------------------------------------

/// The AR9271 boot ROM accepts firmware at this address through vendor
/// request 0x30 (`FIRMWARE_DOWNLOAD`).
pub const FIRMWARE_BASE_ADDR: u32 = 0x0050_1000;
/// Request 0x31 (`FIRMWARE_DOWNLOAD_COMP`) is addressed with this value >> 8.
pub const FIRMWARE_TEXT_ADDR: u32 = 0x0090_3000;
pub const FIRMWARE_DOWNLOAD_REQ: u8 = 0x30;
pub const FIRMWARE_COMPLETE_REQ: u8 = 0x31;
/// Linux uses 4096-byte control transfers; keep the same transfer size.
pub const FIRMWARE_CHUNK: usize = 4096;
/// M0 refuses anything larger than this; the real AR9271 image is 51,008
/// bytes and the AR7010 image is 72,812 bytes.
pub const FIRMWARE_MAX: usize = 128 * 1024;
pub const FIRMWARE_MIN: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareChunk {
    pub offset: usize,
    pub address: u32,
    pub length: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareChunks {
    total: usize,
    offset: usize,
    address: u32,
}

impl FirmwareChunks {
    pub fn new(total: usize) -> Result<Self, ParseError> {
        if !(FIRMWARE_MIN..=FIRMWARE_MAX).contains(&total) {
            return Err(ParseError::BadFirmwareSize);
        }
        Ok(FirmwareChunks {
            total,
            offset: 0,
            address: FIRMWARE_BASE_ADDR,
        })
    }

    pub fn total(&self) -> usize {
        self.total
    }
}

impl Iterator for FirmwareChunks {
    type Item = FirmwareChunk;

    fn next(&mut self) -> Option<FirmwareChunk> {
        if self.offset >= self.total {
            return None;
        }
        let remaining = self.total - self.offset;
        let length = remaining.min(FIRMWARE_CHUNK);
        let chunk = FirmwareChunk {
            offset: self.offset,
            address: self.address,
            length,
        };
        self.offset += length;
        self.address = self.address.wrapping_add(length as u32);
        Some(chunk)
    }
}

/// wValue for the `FIRMWARE_DOWNLOAD_COMP` request: the firmware text base
/// address is sent in the high 16 bits.
pub fn firmware_complete_value() -> u16 {
    (FIRMWARE_TEXT_ADDR >> 8) as u16
}

// ---------------------------------------------------------------------------
// HTC framing and messages
// ---------------------------------------------------------------------------

pub const HTC_FRAME_HDR_LEN: usize = 8;
pub const HTC_MAX_PAYLOAD: usize = 2048;

/// HTC frame header flags.
pub const HTC_FLAG_RECV_TRAILER: u8 = 1 << 1;

/// HTC message ids (host <-> target control endpoint 0).
pub const HTC_MSG_READY: u16 = 1;
pub const HTC_MSG_CONNECT_SERVICE: u16 = 2;
pub const HTC_MSG_CONNECT_SERVICE_RESPONSE: u16 = 3;
pub const HTC_MSG_SETUP_COMPLETE: u16 = 4;
pub const HTC_MSG_CONFIG_PIPE: u16 = 5;
pub const HTC_MSG_CONFIG_PIPE_RESPONSE: u16 = 6;

/// HTC service group 1 is WMI; service id = (group << 8) | index.
pub const WMI_CONTROL_SVC: u16 = 0x0100;
pub const WMI_BEACON_SVC: u16 = 0x0101;
pub const WMI_CAB_SVC: u16 = 0x0102;
pub const WMI_UAPSD_SVC: u16 = 0x0103;
pub const WMI_MGMT_SVC: u16 = 0x0104;
pub const WMI_DATA_VO_SVC: u16 = 0x0105;
pub const WMI_DATA_VI_SVC: u16 = 0x0106;
pub const WMI_DATA_BE_SVC: u16 = 0x0107;
pub const WMI_DATA_BK_SVC: u16 = 0x0108;

/// USB pipe numbers (not endpoint addresses) reported to the target in the
/// HTC connect request.  This matches `ath9k_htc`'s service_to_ulpipe /
/// service_to_dlpipe tables.
pub const HTC_REG_OUT_PIPE: u8 = 4;
pub const HTC_REG_IN_PIPE: u8 = 3;
pub const HTC_BULK_OUT_PIPE: u8 = 1;
pub const HTC_BULK_IN_PIPE: u8 = 2;

pub const HTC_SERVICE_SUCCESS: u8 = 0;
pub const HTC_MAX_CONTROL_PAYLOAD: usize = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HtcHeader {
    pub endpoint: u8,
    pub flags: u8,
    pub payload_len: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct HtcFrame<'a> {
    pub header: HtcHeader,
    pub payload: &'a [u8],
}

pub fn encode_htc_header(
    out: &mut [u8],
    endpoint: u8,
    flags: u8,
    payload_len: u16,
) -> Result<usize, ParseError> {
    if out.len() < HTC_FRAME_HDR_LEN
        || endpoint >= HTC_ENDPOINT_MAX
        || payload_len as usize > HTC_MAX_PAYLOAD
    {
        return Err(ParseError::BadHtcFrame);
    }
    out[0] = endpoint;
    out[1] = flags;
    out[2..4].copy_from_slice(&payload_len.to_be_bytes());
    out[4..8].fill(0);
    Ok(HTC_FRAME_HDR_LEN)
}

/// Write one complete HTC frame (header + payload) into `out`.
pub fn encode_htc_frame(
    out: &mut [u8],
    endpoint: u8,
    flags: u8,
    payload: &[u8],
) -> Result<usize, ParseError> {
    if payload.len() > HTC_MAX_PAYLOAD {
        return Err(ParseError::BadHtcFrame);
    }
    let total = HTC_FRAME_HDR_LEN + payload.len();
    if out.len() < total {
        return Err(ParseError::BadHtcFrame);
    }
    encode_htc_header(out, endpoint, flags, payload.len() as u16)?;
    out[HTC_FRAME_HDR_LEN..total].copy_from_slice(payload);
    Ok(total)
}

pub fn parse_htc_frame(frame: &[u8]) -> Result<HtcFrame<'_>, ParseError> {
    if frame.len() < HTC_FRAME_HDR_LEN {
        return Err(ParseError::BadHtcFrame);
    }
    let endpoint = frame[0];
    let flags = frame[1];
    let payload_len = u16::from_be_bytes([frame[2], frame[3]]) as usize;
    if endpoint >= HTC_ENDPOINT_MAX
        || payload_len > HTC_MAX_PAYLOAD
        || HTC_FRAME_HDR_LEN + payload_len > frame.len()
    {
        return Err(ParseError::BadHtcFrame);
    }
    Ok(HtcFrame {
        header: HtcHeader {
            endpoint,
            flags,
            payload_len: payload_len as u16,
        },
        payload: &frame[HTC_FRAME_HDR_LEN..HTC_FRAME_HDR_LEN + payload_len],
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HtcReady {
    pub credits: u16,
    pub credit_size: u16,
    pub max_endpoints: u8,
}

/// Parse the payload of an HTC READY message (message id 1), which the
/// target sends on the interrupt IN pipe after the firmware starts:
///
/// ```text
/// u16 message_id (BE, 1) | u16 credits | u16 credit_size |
/// u8 max_endpoints | u8 pad
/// ```
pub fn parse_ready(payload: &[u8]) -> Result<HtcReady, ParseError> {
    if payload.len() < 8 {
        return Err(ParseError::Truncated);
    }
    let msg = u16::from_be_bytes([payload[0], payload[1]]);
    if msg != HTC_MSG_READY {
        return Err(ParseError::BadHtcMessage);
    }
    let credits = u16::from_be_bytes([payload[2], payload[3]]);
    let credit_size = u16::from_be_bytes([payload[4], payload[5]]);
    let max_endpoints = payload[6];
    if credits > 4096 || max_endpoints == 0 || max_endpoints > HTC_ENDPOINT_MAX {
        return Err(ParseError::BadHtcMessage);
    }
    Ok(HtcReady {
        credits,
        credit_size,
        max_endpoints,
    })
}

/// Encode an HTC CONNECT_SERVICE request payload.
pub fn build_connect_service(
    service_id: u16,
    con_flags: u16,
    dl_pipe: u8,
    ul_pipe: u8,
) -> [u8; 10] {
    let mut p = [0u8; 10];
    p[0..2].copy_from_slice(&HTC_MSG_CONNECT_SERVICE.to_be_bytes());
    p[2..4].copy_from_slice(&service_id.to_be_bytes());
    p[4..6].copy_from_slice(&con_flags.to_be_bytes());
    p[6] = dl_pipe;
    p[7] = ul_pipe;
    p[8] = 0; // svc_meta_len
    p[9] = 0; // pad
    p
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectResponse {
    pub service_id: u16,
    pub status: u8,
    pub endpoint: u8,
    pub max_msg_len: u16,
    pub meta_len: u8,
}

/// Parse an HTC CONNECT_SERVICE_RESPONSE payload.
pub fn parse_connect_response(payload: &[u8]) -> Result<ConnectResponse, ParseError> {
    if payload.len() < 10 {
        return Err(ParseError::Truncated);
    }
    let msg = u16::from_be_bytes([payload[0], payload[1]]);
    if msg != HTC_MSG_CONNECT_SERVICE_RESPONSE {
        return Err(ParseError::BadHtcMessage);
    }
    let service_id = u16::from_be_bytes([payload[2], payload[3]]);
    let status = payload[4];
    let endpoint = payload[5];
    let max_msg_len = u16::from_be_bytes([payload[6], payload[7]]);
    let meta_len = payload[8];
    if status == HTC_SERVICE_SUCCESS && (endpoint == 0 || endpoint >= HTC_ENDPOINT_MAX) {
        return Err(ParseError::BadHtcMessage);
    }
    if status > 4 {
        return Err(ParseError::BadHtcMessage);
    }
    Ok(ConnectResponse {
        service_id,
        status,
        endpoint,
        max_msg_len,
        meta_len,
    })
}

/// HTC CONFIG_PIPE payload: message id 4, pipe id, credit count.
pub fn build_config_pipe(pipe_id: u8, credits: u16) -> [u8; 4] {
    let mut p = [0u8; 4];
    p[0..2].copy_from_slice(&HTC_MSG_CONFIG_PIPE.to_be_bytes());
    p[2] = pipe_id;
    p[3] = credits.min(255) as u8;
    p
}

/// HTC SETUP_COMPLETE payload: message id 5.
pub fn build_setup_complete() -> [u8; 2] {
    HTC_MSG_SETUP_COMPLETE.to_be_bytes()
}

// ---------------------------------------------------------------------------
// WMI control messages
// ---------------------------------------------------------------------------

pub const WMI_GET_FW_VERSION_CMD: u16 = 0x0003;
pub const WMI_TGT_RDY_EVENT: u16 = 0x1001;
pub const WMI_SWBA_EVENT: u16 = 0x1002;
pub const WMI_FATAL_EVENT: u16 = 0x1003;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WmiHeader {
    pub command_id: u16,
    pub sequence: u16,
}

pub fn encode_wmi_header(out: &mut [u8], command_id: u16, sequence: u16) -> Result<usize, ParseError> {
    if out.len() < 4 {
        return Err(ParseError::BadWmi);
    }
    out[0..2].copy_from_slice(&command_id.to_be_bytes());
    out[2..4].copy_from_slice(&sequence.to_be_bytes());
    Ok(4)
}

pub fn parse_wmi_header(payload: &[u8]) -> Result<WmiHeader, ParseError> {
    if payload.len() < 4 {
        return Err(ParseError::Truncated);
    }
    Ok(WmiHeader {
        command_id: u16::from_be_bytes([payload[0], payload[1]]),
        sequence: u16::from_be_bytes([payload[2], payload[3]]),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FwVersion {
    pub major: u16,
    pub minor: u16,
}

/// Parse `struct wmi_fw_version`: two big-endian u16 values.
pub fn parse_fw_version(payload: &[u8]) -> Result<FwVersion, ParseError> {
    if payload.len() < 4 {
        return Err(ParseError::Truncated);
    }
    Ok(FwVersion {
        major: u16::from_be_bytes([payload[0], payload[1]]),
        minor: u16::from_be_bytes([payload[2], payload[3]]),
    })
}

// ---------------------------------------------------------------------------
// IEEE 802.11 headers, information elements and RSN/CCMP
// ---------------------------------------------------------------------------

pub const DOT11_HDR_LEN: usize = 24;
pub const DOT11_FCS_LEN: usize = 4;
pub const DOT11_MAX_MPDU: usize = 2304 + DOT11_HDR_LEN + DOT11_FCS_LEN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dot11Header {
    pub frame_control: u16,
    pub duration: u16,
    pub addr1: [u8; 6],
    pub addr2: [u8; 6],
    pub addr3: [u8; 6],
    pub sequence: u16,
    pub header_len: usize,
}

impl Dot11Header {
    pub fn version(&self) -> u8 {
        (self.frame_control & 0x3) as u8
    }

    pub fn frame_type(&self) -> u8 {
        ((self.frame_control >> 2) & 0x3) as u8
    }

    pub fn subtype(&self) -> u8 {
        ((self.frame_control >> 4) & 0xf) as u8
    }

    pub fn to_ds(&self) -> bool {
        self.frame_control & (1 << 8) != 0
    }

    pub fn from_ds(&self) -> bool {
        self.frame_control & (1 << 9) != 0
    }

    pub fn protected(&self) -> bool {
        self.frame_control & (1 << 14) != 0
    }

    pub fn order(&self) -> bool {
        self.frame_control & (1 << 15) != 0
    }

    pub fn is_management(&self) -> bool {
        self.frame_type() == 0
    }

    pub fn is_data(&self) -> bool {
        self.frame_type() == 2
    }

    pub fn is_qos_data(&self) -> bool {
        self.is_data() && (self.subtype() & 0x8) != 0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Dot11Frame<'a> {
    pub header: Dot11Header,
    pub body: &'a [u8],
    pub fcs: Option<[u8; 4]>,
}

/// Parse a raw 802.11 MPDU.  The AR9271 reports received frames with the FCS
/// included (`RX_INCLUDES_FCS`); transmitted frames are built without one and
/// the firmware appends it.  This parser can model both.
pub fn parse_dot11(frame: &[u8], includes_fcs: bool) -> Result<Dot11Frame<'_>, ParseError> {
    if frame.len() < DOT11_HDR_LEN {
        return Err(ParseError::BadDot11);
    }
    let frame_control = u16::from_le_bytes([frame[0], frame[1]]);
    if frame_control & 0x3 != 0 {
        return Err(ParseError::BadDot11);
    }
    let duration = u16::from_le_bytes([frame[2], frame[3]]);
    let mut addr1 = [0u8; 6];
    let mut addr2 = [0u8; 6];
    let mut addr3 = [0u8; 6];
    addr1.copy_from_slice(&frame[4..10]);
    addr2.copy_from_slice(&frame[10..16]);
    addr3.copy_from_slice(&frame[16..22]);
    let sequence = u16::from_le_bytes([frame[22], frame[23]]);
    let mut header_len = DOT11_HDR_LEN;
    let ftype = ((frame_control >> 2) & 0x3) as u8;
    let subtype = ((frame_control >> 4) & 0xf) as u8;
    if ftype == 1 {
        // Control frames have a 10-byte header (some have more); M0 does not
        // consume them, so reject instead of guessing.
        return Err(ParseError::BadDot11);
    }
    if ftype == 2 {
        let to_ds = frame_control & (1 << 8) != 0;
        let from_ds = frame_control & (1 << 9) != 0;
        if to_ds && from_ds {
            header_len += 6;
        }
        if subtype & 0x8 != 0 {
            header_len += 2; // QoS control
            if frame_control & (1 << 15) != 0 {
                header_len += 4; // HT control
            }
        }
    }
    let fcs = if includes_fcs {
        if frame.len() < header_len + DOT11_FCS_LEN {
            return Err(ParseError::BadDot11);
        }
        Some([
            frame[frame.len() - 4],
            frame[frame.len() - 3],
            frame[frame.len() - 2],
            frame[frame.len() - 1],
        ])
    } else {
        None
    };
    if frame.len() < header_len {
        return Err(ParseError::BadDot11);
    }
    let body_end = if includes_fcs {
        frame.len() - DOT11_FCS_LEN
    } else {
        frame.len()
    };
    if body_end < header_len {
        return Err(ParseError::BadDot11);
    }
    Ok(Dot11Frame {
        header: Dot11Header {
            frame_control,
            duration,
            addr1,
            addr2,
            addr3,
            sequence,
            header_len,
        },
        body: &frame[header_len..body_end],
        fcs,
    })
}

#[derive(Clone, Copy, Debug)]
pub struct Ie<'a> {
    pub id: u8,
    pub body: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub struct IeIter<'a> {
    buf: &'a [u8],
    offset: usize,
    malformed: bool,
}

impl<'a> IeIter<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        IeIter {
            buf,
            offset: 0,
            malformed: false,
        }
    }

    pub fn malformed(&self) -> bool {
        self.malformed
    }
}

impl<'a> Iterator for IeIter<'a> {
    type Item = Ie<'a>;

    fn next(&mut self) -> Option<Ie<'a>> {
        if self.offset + 2 > self.buf.len() {
            if self.offset != self.buf.len() {
                self.malformed = true;
            }
            return None;
        }
        let id = self.buf[self.offset];
        let len = self.buf[self.offset + 1] as usize;
        let start = self.offset + 2;
        let end = start + len;
        if end > self.buf.len() || len > 255 {
            self.malformed = true;
            return None;
        }
        self.offset = end;
        Some(Ie {
            id,
            body: &self.buf[start..end],
        })
    }
}

pub const IE_SSID: u8 = 0;
pub const IE_SUPPORTED_RATES: u8 = 1;
pub const IE_DS_PARAMS: u8 = 3;
pub const IE_RSN: u8 = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RsnInfo {
    pub version: u16,
    pub group_ccmp: bool,
    pub pairwise_ccmp: bool,
    pub akm_psk: bool,
    pub akm_psk_sha256: bool,
    pub akm_sae: bool,
    pub mfpc: bool,
    pub mfpr: bool,
}

fn rsn_suite_ccmp(suite: &[u8]) -> bool {
    suite.len() >= 4 && suite[0] == 0x00 && suite[1] == 0x0f && suite[2] == 0xac && suite[3] == 4
}

/// Parse an RSN information element body (WPA2/WPA3 selection).  Only the
/// fields needed to reason about WPA2-PSK/CCMP are decoded; unknown cipher
/// suites are tolerated.
pub fn parse_rsn(body: &[u8]) -> Result<RsnInfo, ParseError> {
    if body.len() < 2 {
        return Err(ParseError::BadRsn);
    }
    let version = u16::from_le_bytes([body[0], body[1]]);
    if version != 1 {
        return Err(ParseError::BadRsn);
    }
    let mut off = 2usize;
    if off + 4 > body.len() {
        return Err(ParseError::BadRsn);
    }
    let group_ccmp = rsn_suite_ccmp(&body[off..off + 4]);
    off += 4;
    if off + 2 > body.len() {
        return Err(ParseError::BadRsn);
    }
    let pairwise_count = u16::from_le_bytes([body[off], body[off + 1]]) as usize;
    off += 2;
    if pairwise_count > 32 || off + pairwise_count * 4 > body.len() {
        return Err(ParseError::BadRsn);
    }
    let mut pairwise_ccmp = false;
    for _ in 0..pairwise_count {
        pairwise_ccmp |= rsn_suite_ccmp(&body[off..off + 4]);
        off += 4;
    }
    if off + 2 > body.len() {
        return Err(ParseError::BadRsn);
    }
    let akm_count = u16::from_le_bytes([body[off], body[off + 1]]) as usize;
    off += 2;
    if akm_count > 32 || off + akm_count * 4 > body.len() {
        return Err(ParseError::BadRsn);
    }
    let mut akm_psk = false;
    let mut akm_psk_sha256 = false;
    let mut akm_sae = false;
    for _ in 0..akm_count {
        let s = &body[off..off + 4];
        if s[0] == 0x00 && s[1] == 0x0f && s[2] == 0xac {
            match s[3] {
                2 => akm_psk = true,
                6 => akm_psk_sha256 = true,
                8 => akm_sae = true,
                _ => {}
            }
        }
        off += 4;
    }
    let mut mfpc = false;
    let mut mfpr = false;
    if off + 2 <= body.len() {
        let caps = u16::from_le_bytes([body[off], body[off + 1]]);
        mfpc = caps & (1 << 7) != 0;
        mfpr = caps & (1 << 6) != 0;
    }
    Ok(RsnInfo {
        version,
        group_ccmp,
        pairwise_ccmp,
        akm_psk,
        akm_psk_sha256,
        akm_sae,
        mfpc,
        mfpr,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CcmpHeader {
    pub key_id: u8,
    pub pn: u64,
}

/// Parse the 8-byte CCMP header that follows the 802.11 header when the
/// Protected bit is set.  The 48-bit packet number is little-endian across
/// PN0..PN5, with the ExtIV bit (0x20) expected in byte 3.
pub fn parse_ccmp_header(hdr: &[u8]) -> Result<CcmpHeader, ParseError> {
    if hdr.len() < 8 || hdr[3] & 0x20 == 0 {
        return Err(ParseError::BadCcmp);
    }
    let key_id = (hdr[3] >> 6) & 0x3;
    let pn = (hdr[0] as u64)
        | ((hdr[1] as u64) << 8)
        | ((hdr[4] as u64) << 16)
        | ((hdr[5] as u64) << 24)
        | ((hdr[6] as u64) << 32)
        | ((hdr[7] as u64) << 40);
    Ok(CcmpHeader { key_id, pn })
}

// ---------------------------------------------------------------------------
// Self-test (no hardware, no allocations)
// ---------------------------------------------------------------------------

/// A synthetic AR9271 configuration descriptor matching the six-endpoint
/// device: EP1 bulk OUT, EP2 bulk IN, EP3 interrupt IN, EP4 interrupt OUT and
/// two unused bulk OUT endpoints.
pub const TEST_CONFIG: [u8; 60] = [
    0x09, 0x02, 0x3c, 0x00, 0x01, 0x01, 0x00, 0x80, 0x32, // configuration
    0x09, 0x04, 0x00, 0x00, 0x06, 0xff, 0x00, 0x00, 0x00, // interface
    0x07, 0x05, 0x01, 0x02, 0x00, 0x02, 0x00, // EP1 bulk OUT
    0x07, 0x05, 0x82, 0x02, 0x00, 0x02, 0x00, // EP2 bulk IN
    0x07, 0x05, 0x83, 0x03, 0x40, 0x00, 0x01, // EP3 interrupt IN
    0x07, 0x05, 0x04, 0x03, 0x40, 0x00, 0x01, // EP4 interrupt OUT
    0x07, 0x05, 0x05, 0x02, 0x00, 0x02, 0x00, // EP5 bulk OUT (unused)
    0x07, 0x05, 0x06, 0x02, 0x00, 0x02, 0x00, // EP6 bulk OUT (unused)
];

/// Run pure parser/framing checks.  `report(name, ok)` is called once per
/// check; the return value is the number of failures.
pub fn selftest<F: FnMut(&'static str, bool)>(report: &mut F) -> u32 {
    let mut failures = 0u32;
    let mut check = |name: &'static str, ok: bool, report: &mut F| {
        if !ok {
            failures += 1;
        }
        report(name, ok);
    };

    // --- USB descriptor parser ------------------------------------------
    let cfg = match parse_config(&TEST_CONFIG) {
        Ok(c) => c,
        Err(_) => {
            check("config descriptor parses", false, report);
            WifiConfig {
                config_value: 0,
                interface: 0,
                alternate: 0,
                bulk_out: Endpoint::EMPTY,
                bulk_in: Endpoint::EMPTY,
                reg_in: Endpoint::EMPTY,
                reg_out: Endpoint::EMPTY,
                endpoint_count: 0,
            }
        }
    };
    check(
        "config: 6 endpoints, interface 0, config 1",
        cfg.endpoint_count == 6 && cfg.interface == 0 && cfg.config_value == 1,
        report,
    );
    check(
        "config: bulk OUT EP1 512-byte bulk",
        cfg.bulk_out.addr == EP_BULK_OUT
            && cfg.bulk_out.max_packet == 512
            && cfg.bulk_out.is_bulk(),
        report,
    );
    check(
        "config: bulk IN EP2 512-byte bulk",
        cfg.bulk_in.addr == EP_BULK_IN
            && cfg.bulk_in.max_packet == 512
            && cfg.bulk_in.is_bulk(),
        report,
    );
    check(
        "config: interrupt IN EP3 64-byte",
        cfg.reg_in.addr == EP_REG_IN
            && cfg.reg_in.max_packet == 64
            && cfg.reg_in.is_interrupt(),
        report,
    );
    check(
        "config: interrupt OUT EP4 64-byte",
        cfg.reg_out.addr == EP_REG_OUT
            && cfg.reg_out.max_packet == 64
            && cfg.reg_out.is_interrupt(),
        report,
    );
    let mut short = TEST_CONFIG;
    short[2] = 0x30; // claim 48 bytes; required endpoints are then truncated
    check("config: declared length is bounded", parse_config(&short).is_err(), report);
    let mut missing = TEST_CONFIG;
    // Turn EP4 into EP7 so the required interrupt OUT is absent.
    missing[41] = 0x07;
    check("config: missing EP4 rejected", parse_config(&missing).is_err(), report);
    let mut wrong_type = TEST_CONFIG;
    wrong_type[21] = 0x00; // EP1 bulk -> control
    check("config: wrong EP1 type rejected", parse_config(&wrong_type).is_err(), report);
    let mut no_iface = TEST_CONFIG;
    no_iface[14] = 0x00; // interface class is no longer vendor-specific
    check("config: non-vendor interface rejected", parse_config(&no_iface).is_err(), report);
    check("config: truncated blob rejected", parse_config(&TEST_CONFIG[..8]).is_err(), report);

    // --- Firmware plan ---------------------------------------------------
    let chunks = FirmwareChunks::new(51_008).unwrap();
    let count = chunks.clone().count();
    let first = chunks.clone().next().unwrap();
    let last = chunks.clone().last().unwrap();
    check(
        "firmware: 51,008 bytes -> 13 x 4096-byte chunks",
        count == 13 && first.address == FIRMWARE_BASE_ADDR && first.length == 4096,
        report,
    );
    check(
        "firmware: final chunk offset/length/address",
        last.offset == 49_152 && last.length == 1_856 && last.address == 0x0050_d000,
        report,
    );
    check(
        "firmware: complete wValue is 0x9030",
        firmware_complete_value() == 0x9030,
        report,
    );
    check(
        "firmware: empty and >128 KiB rejected",
        FirmwareChunks::new(0).is_err() && FirmwareChunks::new(FIRMWARE_MAX + 1).is_err(),
        report,
    );

    // --- HTC -------------------------------------------------------------
    let mut hdr = [0u8; 8];
    let hdr_ok = encode_htc_header(&mut hdr, 0, 0, 10).is_ok()
        && hdr == [0, 0, 0, 10, 0, 0, 0, 0];
    check("htc: header encoding", hdr_ok, report);
    let connect = build_connect_service(WMI_CONTROL_SVC, 0, 3, 4);
    check(
        "htc: WMI connect request bytes",
        connect
            == [0x00, 0x02, 0x01, 0x00, 0x00, 0x00, 0x03, 0x04, 0x00, 0x00],
        report,
    );
    let mut frame = [0u8; 32];
    let frame_len = encode_htc_frame(&mut frame, 0, 0, &connect).unwrap();
    let parsed = parse_htc_frame(&frame[..frame_len]).unwrap();
    check(
        "htc: frame round-trip",
        parsed.header.endpoint == 0
            && parsed.header.payload_len == 10
            && parsed.payload == connect,
        report,
    );
    check(
        "htc: truncated frame rejected",
        parse_htc_frame(&frame[..7]).is_err() && parse_htc_frame(&frame[..12]).is_err(),
        report,
    );
    let ready = [0x00, 0x01, 0x00, 0x21, 0x00, 0x40, 0x16, 0x00];
    match parse_ready(&ready) {
        Ok(r) => check(
            "htc: ready credits/credit_size/max_endpoints",
            r.credits == 33 && r.credit_size == 64 && r.max_endpoints == 22,
            report,
        ),
        Err(_) => check("htc: ready message parses", false, report),
    }
    check(
        "htc: ready with bad id/endpoints rejected",
        parse_ready(&[0, 2, 0, 33, 0, 64, 22, 0]).is_err()
            && parse_ready(&[0, 1, 0, 33, 0, 64, 0, 0]).is_err(),
        report,
    );
    let resp = [0x00, 0x03, 0x01, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x00];
    match parse_connect_response(&resp) {
        Ok(r) => check(
            "htc: connect response endpoint/max_msg_len",
            r.service_id == WMI_CONTROL_SVC && r.endpoint == 1 && r.max_msg_len == 512,
            report,
        ),
        Err(_) => check("htc: connect response parses", false, report),
    }
    check(
        "htc: failed/truncated connect response rejected",
        parse_connect_response(&[0, 3, 1, 0, 5, 0, 2, 0, 0, 0]).is_err()
            && parse_connect_response(&resp[..9]).is_err(),
        report,
    );
    check(
        "htc: config-pipe and setup-complete bytes",
        build_config_pipe(1, 33) == [0x00, 0x05, 0x01, 0x21]
            && build_setup_complete() == [0x00, 0x04],
        report,
    );

    // --- WMI -------------------------------------------------------------
    let mut wh = [0u8; 8];
    let wrote = encode_wmi_header(&mut wh, WMI_GET_FW_VERSION_CMD, 1).unwrap();
    match parse_wmi_header(&wh[..wrote]) {
        Ok(h) => check(
            "wmi: get-fw-version header round-trip",
            h.command_id == WMI_GET_FW_VERSION_CMD && h.sequence == 1,
            report,
        ),
        Err(_) => check("wmi: header parses", false, report),
    }
    match parse_fw_version(&[0x00, 0x01, 0x00, 0x04]) {
        Ok(v) => check(
            "wmi: firmware version 1.4",
            v.major == 1 && v.minor == 4,
            report,
        ),
        Err(_) => check("wmi: firmware version parses", false, report),
    }
    check(
        "wmi: short header/version rejected",
        parse_wmi_header(&[0, 3, 0]).is_err() && parse_fw_version(&[0, 1]).is_err(),
        report,
    );

    // --- 802.11 ----------------------------------------------------------
    let mut beacon = [0u8; 24 + 12 + 6 + 3 + 22];
    beacon[0] = 0x80; // beacon
    beacon[1] = 0x00;
    beacon[4..10].copy_from_slice(&[0xff; 6]);
    beacon[10..16].copy_from_slice(&[0x02, 0, 0, 0, 0, 1]);
    beacon[16..22].copy_from_slice(&[0x02, 0, 0, 0, 0, 1]);
    beacon[22] = 0x10;
    beacon[23] = 0x00;
    let mut pos = 36usize;
    beacon[pos] = IE_SSID;
    beacon[pos + 1] = 4;
    beacon[pos + 2..pos + 6].copy_from_slice(b"test");
    pos += 6;
    beacon[pos] = IE_DS_PARAMS;
    beacon[pos + 1] = 1;
    beacon[pos + 2] = 6;
    pos += 3;
    beacon[pos] = IE_RSN;
    beacon[pos + 1] = 20;
    beacon[pos + 2..pos + 22].copy_from_slice(&[
        0x01, 0x00, 0x00, 0x0f, 0xac, 0x04, 0x01, 0x00, 0x00, 0x0f, 0xac, 0x04, 0x01, 0x00,
        0x00, 0x0f, 0xac, 0x02, 0x00, 0x00,
    ]);
    pos += 22;
    match parse_dot11(&beacon[..pos], false) {
        Ok(f) => {
            check(
                "802.11: beacon header/addresses",
                f.header.is_management() && f.header.subtype() == 8 && f.body.len() == 43,
                report,
            );
            let mut ies = IeIter::new(f.body.get(12..).unwrap_or(&[]));
            let ssid = ies.next();
            let ds = ies.next();
            let rsn = ies.next();
            check(
                "802.11: SSID/DS/RSN IEs",
                ssid.map(|i| i.id == IE_SSID && i.body == b"test").unwrap_or(false)
                    && ds.map(|i| i.id == IE_DS_PARAMS && i.body == [6]).unwrap_or(false)
                    && rsn.map(|i| i.id == IE_RSN && i.body.len() == 20).unwrap_or(false),
                report,
            );
            match parse_rsn(rsn.map(|i| i.body).unwrap_or(&[])) {
                Ok(r) => check(
                    "RSN: WPA2-PSK/CCMP",
                    r.group_ccmp && r.pairwise_ccmp && r.akm_psk && !r.akm_sae && !r.mfpc,
                    report,
                ),
                Err(_) => check("RSN: parses", false, report),
            }
        }
        Err(_) => check("802.11: beacon parses", false, report),
    }
    let mut qos = [0u8; 24 + 2 + 8];
    qos[0] = 0x88; // QoS data
    qos[1] = 0x01; // ToDS
    match parse_dot11(&qos, false) {
        Ok(f) => check(
            "802.11: QoS data header length",
            f.header.is_qos_data() && f.header.to_ds() && f.header.header_len == 26,
            report,
        ),
        Err(_) => check("802.11: QoS data parses", false, report),
    }
    check(
        "802.11: short frame and control frame rejected",
        parse_dot11(&[0x08, 0x01], false).is_err()
            && parse_dot11(&[0xc4, 0x00, 0, 0, 0, 0, 0, 0, 0, 0], false).is_err(),
        report,
    );
    let mut protected = [0u8; 24 + 8];
    protected[0] = 0x08;
    protected[1] = 0x40; // Protected
    match parse_dot11(&protected, false) {
        Ok(f) => check("802.11: protected bit", f.header.protected(), report),
        Err(_) => check("802.11: protected data parses", false, report),
    }
    match parse_ccmp_header(&[0x01, 0x00, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00]) {
        Ok(c) => check(
            "CCMP: header PN/key id",
            c.pn == 1 && c.key_id == 0,
            report,
        ),
        Err(_) => check("CCMP: header parses", false, report),
    }
    check(
        "CCMP: missing ExtIV rejected",
        parse_ccmp_header(&[0; 8]).is_err(),
        report,
    );
    check(
        "IE: truncated element is flagged",
        {
            let mut it = IeIter::new(&[0, 4, 1]);
            let _ = it.next();
            it.malformed()
        },
        report,
    );

    failures
}
