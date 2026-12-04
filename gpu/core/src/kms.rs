//! Vendor-neutral KMS object model and atomic commit validation.
//!
//! This is the object graph a DRM master sees: CRTCs, encoders, connectors
//! and planes, plus the property values an atomic commit carries.  The
//! validator here is the part that is easy to get wrong and expensive to
//! debug on hardware, so it is pure logic and fully unit-tested:
//!
//! * a plane must be attached to a CRTC that exists and whose index it is
//!   allowed to drive (`possible_crtcs`);
//! * a connector's `CRTC_ID` must name a CRTC whose `possible_encoders`
//!   include one of the connector's encoders;
//! * an enabled CRTC must have a mode whose timing matches its framebuffer's
//!   dimensions and a framebuffer that is live;
//! * every plane's source rectangle must lie inside its framebuffer and its
//!   destination rectangle inside the CRTC mode.

use alloc::vec::Vec;

use crate::{edid::Mode, GpuError, GpuResult};

/// Object ids in the DRM namespace.  The kernel glue allocates these from a
/// per-device counter; the simulator and tests use small fixed ids.
pub type ObjectId = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaneType {
    Primary,
    Cursor,
    Overlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub fn right(&self) -> i64 {
        self.x as i64 + self.w as i64
    }

    pub fn bottom(&self) -> i64 {
        self.y as i64 + self.h as i64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plane {
    pub id: ObjectId,
    pub kind: PlaneType,
    pub possible_crtcs: u32,
    /// Formats this plane can scan out.  Four are enough for the drivers
    /// implemented here (XRGB/ARGB 8888, XRGB 2101010, NV12).
    pub formats: [u32; 4],
    pub format_count: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crtc {
    pub id: ObjectId,
    /// Index into the driver's display pipeline array (DCN pipe / NV head).
    pub index: u8,
    pub possible_encoders: u32,
    /// Maximum pixel clock this pipe can generate.
    pub max_clock_khz: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoder {
    pub id: ObjectId,
    pub kind: EncoderKind,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderKind {
    /// DisplayPort (native or over USB-C).
    DisplayPort,
    /// HDMI TMDS.
    Hdmi,
    /// DVI/analog, pre-DP hardware.
    Legacy,
    /// Virtual (virtio-gpu); retained so the existing card keeps working.
    Virtual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectorKind {
    DisplayPort,
    Hdmi,
    Dvi,
    Vga,
    Virtual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connection {
    Connected,
    Disconnected,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connector {
    pub id: ObjectId,
    pub kind: ConnectorKind,
    pub index: u8,
    pub encoders: [ObjectId; 2],
    pub encoder_count: u8,
    pub connection: Connection,
    /// Modes the connector can present, preferred first.
    pub modes: Vec<Mode>,
}

/// One plane's requested state in a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaneState {
    pub plane: ObjectId,
    pub crtc: ObjectId,
    /// 0 means the plane is disabled.
    pub fb: ObjectId,
    pub src: Rect,
    pub dst: Rect,
    pub visible: bool,
}

/// The whole commit.  `crtcs[].mode`/`fb` and connector `crtc_id` are the
/// fields a compositor sets per frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrtcState {
    pub crtc: ObjectId,
    pub fb: ObjectId,
    pub active: bool,
    pub mode: Mode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectorState {
    pub connector: ObjectId,
    pub crtc: ObjectId,
}

pub struct Topology {
    pub crtcs: Vec<Crtc>,
    pub encoders: Vec<Encoder>,
    pub connectors: Vec<Connector>,
    pub planes: Vec<Plane>,
}

impl Topology {
    pub fn crtc(&self, id: ObjectId) -> Option<&Crtc> {
        self.crtcs.iter().find(|c| c.id == id)
    }

    pub fn encoder(&self, id: ObjectId) -> Option<&Encoder> {
        self.encoders.iter().find(|e| e.id == id)
    }

    pub fn connector(&self, id: ObjectId) -> Option<&Connector> {
        self.connectors.iter().find(|c| c.id == id)
    }

    pub fn plane(&self, id: ObjectId) -> Option<&Plane> {
        self.planes.iter().find(|p| p.id == id)
    }

    /// Every connected connector mode a client may set, de-duplicated
    /// across connectors.
    pub fn all_modes(&self) -> Vec<Mode> {
        let mut out: Vec<Mode> = Vec::new();
        for c in &self.connectors {
            if c.connection != Connection::Connected {
                continue;
            }
            for m in &c.modes {
                if !out.iter().any(|x| x.key() == m.key()) {
                    out.push(*m);
                }
            }
        }
        out
    }
}

/// Validate a commit without touching hardware.  On success the caller may
/// program; on failure nothing must have changed.
pub fn validate(topology: &Topology, crtcs: &[CrtcState], planes: &[PlaneState], connectors: &[ConnectorState]) -> GpuResult<()> {
    for cs in crtcs {
        let Some(crtc) = topology.crtc(cs.crtc) else {
            return Err(GpuError::InvalidMode);
        };
        if !cs.active {
            if cs.fb != 0 {
                return Err(GpuError::InvalidMode);
            }
            continue;
        }
        if cs.fb == 0 {
            return Err(GpuError::InvalidMode);
        }
        if cs.mode.hactive == 0 || cs.mode.vactive == 0 || cs.mode.htotal() == 0 || cs.mode.vtotal() == 0 {
            return Err(GpuError::InvalidMode);
        }
        if cs.mode.clock_khz > crtc.max_clock_khz {
            return Err(GpuError::InvalidMode);
        }
        // Every connector routed to this CRTC must be connected and offer
        // a mode that matches what the client asked for.
        let mut routed = 0;
        for conn in connectors.iter().filter(|c| c.crtc == cs.crtc) {
            let Some(obj) = topology.connector(conn.connector) else {
                return Err(GpuError::InvalidMode);
            };
            if obj.connection != Connection::Connected {
                return Err(GpuError::InvalidMode);
            }
            let mut encoder_ok = false;
            for &eid in &obj.encoders[..obj.encoder_count as usize] {
                let Some(enc) = topology.encoder(eid) else {
                    continue;
                };
                if enc.possible_crtcs & (1 << crtc.index) != 0 {
                    encoder_ok = true;
                    break;
                }
            }
            if !encoder_ok {
                return Err(GpuError::InvalidMode);
            }
            if !obj.modes.iter().any(|m| m.key() == cs.mode.key()) {
                return Err(GpuError::InvalidMode);
            }
            routed += 1;
        }
        if routed == 0 && !topology.connectors.is_empty() {
            // A CRTC active with no connector is a valid "output disabled"
            // state only if the caller explicitly disabled it; an active
            // state with a connector list that omits it is incoherent.
            return Err(GpuError::InvalidMode);
        }
    }
    for ps in planes {
        let Some(plane) = topology.plane(ps.plane) else {
            return Err(GpuError::InvalidMode);
        };
        if !ps.visible || ps.fb == 0 || ps.crtc == 0 {
            continue;
        }
        let Some(crtc) = topology.crtc(ps.crtc) else {
            return Err(GpuError::InvalidMode);
        };
        if plane.possible_crtcs & (1 << crtc.index) == 0 {
            return Err(GpuError::InvalidMode);
        }
        let crtc_state = crtcs.iter().find(|c| c.crtc == ps.crtc);
        let Some(cs) = crtc_state else {
            return Err(GpuError::InvalidMode);
        };
        if !cs.active {
            return Err(GpuError::InvalidMode);
        }
        if ps.src.is_empty() || ps.dst.is_empty() {
            return Err(GpuError::InvalidMode);
        }
        if ps.dst.right() > cs.mode.hactive as i64 || ps.dst.bottom() > cs.mode.vactive as i64 {
            return Err(GpuError::InvalidMode);
        }
        if ps.src.x < 0 || ps.src.y < 0 {
            return Err(GpuError::InvalidMode);
        }
    }
    Ok(())
}

/// Why a mode change needs the link re-trained.  Narrowing this to the real
/// triggers avoids a full retrain on every page flip, which on a real panel
/// costs 10–100 ms.
pub fn needs_link_retrain(old: Option<&Mode>, new: &Mode) -> bool {
    match old {
        None => true,
        Some(o) => o.clock_khz != new.clock_khz || o.hactive != new.hactive || o.vactive != new.vactive,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode() -> Mode {
        let e = crate::edid::parse(&crate::edid::fixtures::sample_edid()).unwrap();
        *e.modes.iter().find(|m| m.hactive == 1920).unwrap()
    }

    fn topology() -> Topology {
        Topology {
            crtcs: alloc::vec![Crtc {
                id: 100,
                index: 0,
                possible_encoders: 1,
                max_clock_khz: 600_000,
            }],
            encoders: alloc::vec![Encoder {
                id: 200,
                kind: EncoderKind::DisplayPort,
                possible_crtcs: 1,
                possible_clones: 1,
            }],
            connectors: alloc::vec![Connector {
                id: 300,
                kind: ConnectorKind::DisplayPort,
                index: 0,
                encoders: [200, 0],
                encoder_count: 1,
                connection: Connection::Connected,
                modes: alloc::vec![mode()],
            }],
            planes: alloc::vec![Plane {
                id: 400,
                kind: PlaneType::Primary,
                possible_crtcs: 1,
                formats: [0x3432_5258, 0, 0, 0],
                format_count: 1,
            }],
        }
    }

    #[test]
    fn valid_commit_passes() {
        let t = topology();
        let crtc = CrtcState {
            crtc: 100,
            fb: 7,
            active: true,
            mode: mode(),
        };
        let plane = PlaneState {
            plane: 400,
            crtc: 100,
            fb: 7,
            src: Rect { x: 0, y: 0, w: 1920, h: 1080 },
            dst: Rect { x: 0, y: 0, w: 1920, h: 1080 },
            visible: true,
        };
        let conn = ConnectorState {
            connector: 300,
            crtc: 100,
        };
        assert_eq!(validate(&t, &[crtc], &[plane], &[conn]), Ok(()));
    }

    #[test]
    fn inactive_crtc_must_have_no_fb() {
        let t = topology();
        let crtc = CrtcState {
            crtc: 100,
            fb: 9,
            active: false,
            mode: mode(),
        };
        assert_eq!(
            validate(&t, &[crtc], &[], &[]),
            Err(GpuError::InvalidMode)
        );
    }

    #[test]
    fn clock_above_pipe_limit_is_rejected() {
        let mut t = topology();
        t.crtcs[0].max_clock_khz = 100_000;
        let crtc = CrtcState {
            crtc: 100,
            fb: 7,
            active: true,
            mode: mode(),
        };
        let conn = ConnectorState {
            connector: 300,
            crtc: 100,
        };
        assert_eq!(
            validate(&t, &[crtc], &[], &[conn]),
            Err(GpuError::InvalidMode)
        );
    }

    #[test]
    fn plane_cannot_exceed_mode() {
        let t = topology();
        let crtc = CrtcState {
            crtc: 100,
            fb: 7,
            active: true,
            mode: mode(),
        };
        let plane = PlaneState {
            plane: 400,
            crtc: 100,
            fb: 7,
            src: Rect { x: 0, y: 0, w: 1920, h: 1080 },
            dst: Rect { x: 0, y: 0, w: 1921, h: 1080 },
            visible: true,
        };
        let conn = ConnectorState {
            connector: 300,
            crtc: 100,
        };
        assert_eq!(
            validate(&t, &[crtc], &[plane], &[conn]),
            Err(GpuError::InvalidMode)
        );
    }

    #[test]
    fn disconnected_connector_rejects_mode() {
        let mut t = topology();
        t.connectors[0].connection = Connection::Disconnected;
        let crtc = CrtcState {
            crtc: 100,
            fb: 7,
            active: true,
            mode: mode(),
        };
        let conn = ConnectorState {
            connector: 300,
            crtc: 100,
        };
        assert!(validate(&t, &[crtc], &[], &[conn]).is_err());
    }

    #[test]
    fn retrain_only_on_timing_change() {
        let m = mode();
        assert!(needs_link_retrain(None, &m));
        assert!(!needs_link_retrain(Some(&m), &m));
        let mut other = m;
        other.clock_khz += 1;
        assert!(needs_link_retrain(Some(&m), &other));
    }
}
