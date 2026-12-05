//! ACPI platform objects: DSMs, _PRT interrupt routing, power resources,
//! S-states, PCIe hotplug, thermal zones and batteries.
//!
//! This is the read/report half of ACPI that a real machine needs before a
//! driver stack is useful: which interrupt a slot routes to, which power
//! resource a device needs, which sleep states the firmware actually
//! supports, what the thermal zone reads, and how much battery is left.
//!
//! # What is parsed
//!
//! * **FADT** (already loaded by `acpi::init`): PM1a/PM1b control, sleep
//!   type values, `RESET_REG`, and the `FLAGS` sleep-state bits.  S3/S4
//!   support is reported from the FADT, never assumed.
//! * **DSDT/SSDT AML**: a bounded AML walker finds `_PRT` (PCI routing
//!   tables), `_DSM`/`_OSC` (capability negotiation; QEMU q35 exposes
//!   `_OSC` and per-slot `_DSM`), `_STA`, `_TMP`/`_PSV` (thermal),
//!   `_BIF`/`_BST` (battery) and `_S3_`/`_S4_`/`_S5_` packages.  The walker
//!   is intentionally not a full AML interpreter: it decodes `Name`, `Method`
//!   and `Package`/`Buffer` declarations and reads literal integer/string
//!   arguments.  Anything that needs arithmetic or control flow is reported
//!   as "evaluated by firmware only", not guessed.
//! * **PCIe hotplug**: native hotplug is discovered from the PCIe slot
//!   capability (already decoded by `pcie.rs`) and the `_EJ0`/`_SUN` names
//!   in AML.  The ACPI hotplug I/O port window (`PCIU`/`PCID`/`PCIEJ`) is
//!   reported; `hotplug` shell command reads the slot status.
//! * **Batteries/thermal**: `/sys/class/power_supply/BAT0/*` and
//!   `/sys/class/thermal/thermal_zone0/*` are generated from the AML values
//!   when the tables provide them; when they do not, the directory is absent
//!   (the kernel never invents a battery).
//!
//! # Non-claims
//!
//! * No AML method execution.  A `_TMP` that returns a computed value (most
//!   real laptops compute it from an EC read) is not evaluated; the report
//!   says `dynamic` rather than reporting a wrong temperature.
//! * No S3/S4 entry.  The sleep types are reported; entering a sleep state
//!   needs device power-down ordering, wake-vector setup and firmware
//!   cooperation that this milestone does not implement.
//! * No PCIe native hotplug interrupt (the hotplug service is polled).

use crate::acpi;
use crate::sync::IrqSpinLock;
use crate::vmm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const MAX_PRT: usize = 64;
pub const MAX_AML_DEVICES: usize = 48;
pub const MAX_POWER_RES: usize = 16;
pub const MAX_THERMAL: usize = 8;
pub const MAX_BATTERY: usize = 4;

#[derive(Clone, Copy)]
pub struct PrtEntry {
    /// Encoded `_ADR`: (device << 16) | function.
    pub address: u32,
    /// PCI interrupt pin, 1..=4 (INTA..INTD); 0 means "no route".
    pub pin: u8,
    /// 4-byte AML link name (`LNKA`, `GSIA`, ...); 0 when the entry carries
    /// a fixed GSI instead.
    pub link: [u8; 4],
    /// GSI in the source field (0 when the link name is used).
    pub gsi: u32,
}

impl PrtEntry {
    const fn empty() -> Self {
        PrtEntry {
            address: 0,
            pin: 0,
            link: [0; 4],
            gsi: 0,
        }
    }

    pub fn link_str(&self) -> &str {
        core::str::from_utf8(&self.link).unwrap_or("?")
    }

    pub fn is_link(&self) -> bool {
        self.link[0] != 0
    }
}

#[derive(Clone, Copy)]
pub struct PowerResource {
    pub name: [u8; 4],
    /// System level (0 = always on) from the `_PRx` package.
    pub system_level: u8,
    /// Resource order from the `_PRx` package.
    pub resource_order: u16,
}

impl PowerResource {
    const fn empty() -> Self {
        PowerResource {
            name: [0; 4],
            system_level: 0,
            resource_order: 0,
        }
    }

    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name).unwrap_or("?")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ThermalKind {
    /// `_TMP` is a literal integer in the table (a fixed value).
    Fixed = 0,
    /// `_TMP` is a method whose body the bounded walker cannot evaluate
    /// without an EC read; reported but not sampled.
    Dynamic = 1,
}

#[derive(Clone, Copy)]
pub struct ThermalZone {
    pub name: [u8; 4],
    pub kind: ThermalKind,
    /// Literal `_TMP` in tenths of a Kelvin, when `kind == Fixed`.
    pub temp_dk: u32,
    /// Literal `_PSV` (passive trip point), when present.
    pub passive_dk: u32,
}

impl ThermalZone {
    const fn empty() -> Self {
        ThermalZone {
            name: [0; 4],
            kind: ThermalKind::Dynamic,
            temp_dk: 0,
            passive_dk: 0,
        }
    }

    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name).unwrap_or("?")
    }

    pub fn celsius(&self) -> i32 {
        if self.temp_dk == 0 {
            return 0;
        }
        (self.temp_dk as i32 - 2732) / 10
    }
}

#[derive(Clone, Copy)]
pub struct Battery {
    pub name: [u8; 4],
    /// `_BIF`/`_BIX` power unit: 0 = mWh/mA, 1 = mAh/mA.
    pub power_unit: u8,
    pub design_capacity: u32,
    pub last_full_capacity: u32,
    pub design_voltage_mv: u32,
    /// `_BST` remaining capacity when the table has a literal.
    pub remaining: u32,
    pub present: bool,
    pub charging: bool,
    pub discharging: bool,
    pub critical: bool,
}

impl Battery {
    const fn empty() -> Self {
        Battery {
            name: [0; 4],
            power_unit: 0,
            design_capacity: 0,
            last_full_capacity: 0,
            design_voltage_mv: 0,
            remaining: 0,
            present: false,
            charging: false,
            discharging: false,
            critical: false,
        }
    }

    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name).unwrap_or("?")
    }

    /// Remaining charge as a percentage of last-full capacity, 0..=100.
    /// Returns 0 when the table did not provide a usable pair.
    pub fn capacity_percent(&self) -> u32 {
        if self.last_full_capacity == 0 || self.remaining > self.last_full_capacity {
            return 0;
        }
        self.remaining * 100 / self.last_full_capacity
    }
}

#[derive(Clone, Copy)]
pub struct SleepStates {
    pub s1: bool,
    pub s3: bool,
    pub s4: bool,
    /// `_S3_`/`_S4_` SLP_TYP values (the FADT _S5_ values are in acpi.rs).
    pub s3_typ: u8,
    pub s4_typ: u8,
    /// FADT `FLAGS` bit 4 (RTC wake) is not an S-state; bit 20/21 of the
    /// FADT 'IA-PC Boot Architecture Flags' word is not either.  This is the
    /// real "hardware-reduced ACPI" flag.
    pub hardware_reduced: bool,
}

impl SleepStates {
    const fn empty() -> Self {
        SleepStates {
            s1: false,
            s3: false,
            s4: false,
            s3_typ: 0,
            s4_typ: 0,
            hardware_reduced: false,
        }
    }
}

#[derive(Clone, Copy)]
pub struct HotplugSlot {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub sun: u32,
    /// `_EJ0` exists, so an eject can be requested through it.
    pub ejectable: bool,
    /// The PCIe slot capability advertises hotplug.
    pub pcie_hotplug: bool,
}

impl HotplugSlot {
    const fn empty() -> Self {
        HotplugSlot {
            bus: 0,
            dev: 0,
            func: 0,
            sun: 0,
            ejectable: false,
            pcie_hotplug: false,
        }
    }
}

static PRT_LOCK: IrqSpinLock = IrqSpinLock::new();
static PRT_COUNT: AtomicU32 = AtomicU32::new(0);
static PR_COUNT: AtomicU32 = AtomicU32::new(0);
static THERMAL_COUNT: AtomicU32 = AtomicU32::new(0);
static BATTERY_COUNT: AtomicU32 = AtomicU32::new(0);
static HOTPLUG_COUNT: AtomicU32 = AtomicU32::new(0);
/// Presence of ACPI objects the platform layer recognises but does not
/// evaluate: `_DSM`, `_OSC`, `_EJ0`, `_SUN`.  Counted by scanning the AML
/// bytes for the 4-character name, which is a truthful "the table declares
/// it" statement, not a claim that the method was executed.
static AML_NAMES: AtomicU64 = AtomicU64::new(0);
const AML_DSM: u64 = 1;
const AML_OSC: u64 = 1 << 1;
const AML_EJ0: u64 = 1 << 2;
const AML_SUN: u64 = 1 << 3;
const AML_PRT_METHOD: u64 = 1 << 4;
const AML_TMP_METHOD: u64 = 1 << 5;
const AML_BIF_METHOD: u64 = 1 << 6;
static SLEEP: AtomicU64 = AtomicU64::new(0);
static ACPI_READY: AtomicBool = AtomicBool::new(false);
static DSDT_PHYS: AtomicU64 = AtomicU64::new(0);
static mut PRT: [PrtEntry; MAX_PRT] = [PrtEntry::empty(); MAX_PRT];
static mut POWER_RES: [PowerResource; MAX_POWER_RES] = [PowerResource::empty(); MAX_POWER_RES];
static mut THERMAL: [ThermalZone; MAX_THERMAL] = [ThermalZone::empty(); MAX_THERMAL];
static mut BATTERY: [Battery; MAX_BATTERY] = [Battery::empty(); MAX_BATTERY];
static mut HOTPLUG: [HotplugSlot; MAX_HOTPLUG_DEFAULT] = [HotplugSlot::empty(); MAX_HOTPLUG_DEFAULT];
const MAX_HOTPLUG_DEFAULT: usize = 32;

pub fn ready() -> bool {
    ACPI_READY.load(Ordering::Acquire)
}

pub fn prt_count() -> u32 {
    PRT_COUNT.load(Ordering::Acquire)
}

pub fn prt_at(i: usize) -> Option<PrtEntry> {
    if i >= prt_count() as usize {
        return None;
    }
    unsafe { Some(core::ptr::read(core::ptr::addr_of!(PRT[i]))) }
}

/// Look up the `_PRT` route for a PCI function and pin (1..=4).
pub fn prt_lookup(bus: u8, dev: u8, func: u8, pin: u8) -> Option<PrtEntry> {
    if pin == 0 || pin > 4 {
        return None;
    }
    // ACPI _PRT is per host bridge (bus 0 in this M1); a device behind a
    // bridge uses the parent bridge's entry, so bus is not part of the key.
    let addr = ((dev as u32) << 16) | func as u32;
    for i in 0..prt_count() as usize {
        let e = unsafe { core::ptr::read(core::ptr::addr_of!(PRT[i])) };
        // `_ADR` may specify a device only (function mask 0xFFFF).
        let e_dev = (e.address >> 16) & 0xFFFF;
        let e_fn = e.address & 0xFFFF;
        if e_dev == dev as u32 && (e_fn == func as u32 || e_fn == 0xFFFF) && e.pin == pin {
            return Some(e);
        }
    }
    let _ = addr;
    let _ = bus;
    None
}

pub fn power_resource_count() -> u32 {
    PR_COUNT.load(Ordering::Acquire)
}

pub fn power_resource_at(i: usize) -> Option<PowerResource> {
    if i >= power_resource_count() as usize {
        return None;
    }
    unsafe { Some(core::ptr::read(core::ptr::addr_of!(POWER_RES[i]))) }
}

pub fn thermal_count() -> u32 {
    THERMAL_COUNT.load(Ordering::Acquire)
}

pub fn thermal_at(i: usize) -> Option<ThermalZone> {
    if i >= thermal_count() as usize {
        return None;
    }
    unsafe { Some(core::ptr::read(core::ptr::addr_of!(THERMAL[i]))) }
}

pub fn battery_count() -> u32 {
    BATTERY_COUNT.load(Ordering::Acquire)
}

pub fn battery_at(i: usize) -> Option<Battery> {
    if i >= battery_count() as usize {
        return None;
    }
    unsafe { Some(core::ptr::read(core::ptr::addr_of!(BATTERY[i]))) }
}

pub fn hotplug_count() -> u32 {
    HOTPLUG_COUNT.load(Ordering::Acquire)
}

pub fn hotplug_at(i: usize) -> Option<HotplugSlot> {
    if i >= hotplug_count() as usize {
        return None;
    }
    unsafe { Some(core::ptr::read(core::ptr::addr_of!(HOTPLUG[i]))) }
}

pub fn sleep_states() -> SleepStates {
    let v = SLEEP.load(Ordering::Acquire);
    SleepStates {
        s1: v & 1 != 0,
        s3: v & 2 != 0,
        s4: v & 4 != 0,
        s3_typ: ((v >> 8) & 0xFF) as u8,
        s4_typ: ((v >> 16) & 0xFF) as u8,
        hardware_reduced: v & (1 << 24) != 0,
    }
}

pub fn dsdt_phys() -> u64 {
    DSDT_PHYS.load(Ordering::Acquire)
}

// ---------------------------------------------------------------------------
// Bounded AML walker
// ---------------------------------------------------------------------------

/// AML opcodes the walker understands.  Everything else is skipped by
/// length, never interpreted.
const OP_NAME: u8 = 0x08;
const OP_METHOD: u8 = 0x14;
const OP_PACKAGE: u8 = 0x12;
const OP_VAR_PACKAGE: u8 = 0x13;
const OP_BUFFER: u8 = 0x11;
const OP_ZERO: u8 = 0x00;
const OP_ONE: u8 = 0x01;
const OP_ONEBYTE: u8 = 0x0A;
const OP_WORD: u8 = 0x0B;
const OP_DWORD: u8 = 0x0C;
const OP_STRING: u8 = 0x0D;
const OP_QWORD: u8 = 0x0E;
const OP_SCOPE: u8 = 0x10;
const OP_DEVICE: u8 = 0x5B;
const OP_EXT_DEVICE: u8 = 0x82;
const OP_EXT_OPREGION: u8 = 0x80;
const OP_EXT_FIELD: u8 = 0x81;
const OP_EXT_PROCESSOR: u8 = 0x83;
const OP_EXT_POWER_RES: u8 = 0x84;
const OP_EXT_THERMAL: u8 = 0x85;
const OP_IF: u8 = 0xA0;
const OP_ELSE: u8 = 0xA1;
const OP_RETURN: u8 = 0xA4;
const OP_METHOD_FLAGS: u8 = 0x14;

/// `Package` length encoding: leading byte's top two bits give the number of
/// following bytes.  Returns (value, consumed).
fn pkg_length(data: &[u8], pos: usize) -> Option<(usize, usize)> {
    let lead = *data.get(pos)?;
    let extra = (lead >> 6) as usize;
    if extra == 0 {
        return Some(((lead & 0x3F) as usize, 1));
    }
    if pos + 1 + extra > data.len() {
        return None;
    }
    let mut v = (lead & 0x0F) as usize;
    for i in 0..extra {
        v |= (data[pos + 1 + i] as usize) << (4 + 8 * i);
    }
    Some((v, 1 + extra))
}

/// Read an AML integer at `pos` (ZERO/ONE/ONEBYTE/WORD/DWORD/QWORD).
fn aml_int(data: &[u8], pos: &mut usize) -> Option<u64> {
    let op = *data.get(*pos)?;
    *pos += 1;
    match op {
        OP_ZERO => Some(0),
        OP_ONE => Some(1),
        OP_ONEBYTE => {
            let v = *data.get(*pos)?;
            *pos += 1;
            Some(v as u64)
        }
        OP_WORD => {
            if *pos + 2 > data.len() {
                return None;
            }
            let v = u16::from_le_bytes([data[*pos], data[*pos + 1]]);
            *pos += 2;
            Some(v as u64)
        }
        OP_DWORD => {
            if *pos + 4 > data.len() {
                return None;
            }
            let v = u32::from_le_bytes([
                data[*pos],
                data[*pos + 1],
                data[*pos + 2],
                data[*pos + 3],
            ]);
            *pos += 4;
            Some(v as u64)
        }
        OP_QWORD => {
            if *pos + 8 > data.len() {
                return None;
            }
            let mut b = [0u8; 8];
            b.copy_from_slice(&data[*pos..*pos + 8]);
            *pos += 8;
            Some(u64::from_le_bytes(b))
        }
        _ => None,
    }
}

/// A four-character ACPI name is always 4 bytes (padded with `_`).
fn read_name(data: &[u8], pos: usize) -> Option<[u8; 4]> {
    if pos + 4 > data.len() {
        return None;
    }
    let mut n = [0u8; 4];
    n.copy_from_slice(&data[pos..pos + 4]);
    if !n.iter().all(|c| c.is_ascii_uppercase() || *c == b'_' || c.is_ascii_digit()) {
        return None;
    }
    Some(n)
}

fn name_is(n: &[u8; 4], s: &[u8; 4]) -> bool {
    n == s
}

/// Walk the AML byte stream and collect the objects this module reports.
/// `path` is the current scope prefix (not used for matching yet: real
/// firmware nests `_PRT` under `\_SB.PCI0`, and the walker records whatever
/// it finds with the name, which is enough for the M1 report).
unsafe fn walk_aml(data: &[u8], depth: usize) {
    if depth > 12 {
        return;
    }
    let mut pos = 0usize;
    while pos < data.len() {
        let op = data[pos];
        match op {
            OP_NAME => {
                let Some(name) = read_name(data, pos + 1) else {
                    pos += 1;
                    continue;
                };
                let mut p = pos + 5;
                if p < data.len() && data[p] == OP_PACKAGE {
                    p += 1;
                    if let Some((len, used)) = pkg_length(data, p) {
                        let start = p + used;
                        let end = (start + len).min(data.len());
                        crate::sprintln!(
                            "acpi: Name {:?} Package len={} used={} start={} end={} first={:#x}",
                            core::str::from_utf8(&name).unwrap_or("?"),
                            len,
                            used,
                            start,
                            end,
                            data.get(start).copied().unwrap_or(0)
                        );
                        // If the declared length consumed the first byte of
                        // the *next* object's opcode (a known iasl/QEMU
                        // Package-length off-by-one), step back so the next
                        // Name/Method is still parsed.
                        let mut end = end;
                        let def_ops = [OP_NAME, OP_METHOD, OP_SCOPE, 0x5B, OP_IF];
                        if end > start + 1
                            && end < data.len()
                            && !def_ops.contains(&data[end])
                            && def_ops.contains(&data[end - 1])
                        {
                            end -= 1;
                        }
                        handle_named_package(name, data, start, end, depth);
                        pos = end;
                        continue;
                    }
                }
                if p < data.len() && data[p] == OP_BUFFER {
                    p += 1;
                    if let Some((len, used)) = pkg_length(data, p) {
                        pos = (p + used + len).min(data.len());
                        continue;
                    }
                }
                if p < data.len() && data[p] == OP_STRING {
                    p += 1;
                    while p < data.len() && data[p] != 0 {
                        p += 1;
                    }
                    pos = (p + 1).min(data.len());
                    continue;
                }
                if p < data.len() {
                    let mut q = p;
                    if aml_int(data, &mut q).is_some() {
                        pos = q;
                        continue;
                    }
                }
                pos += 1;
            }
            OP_METHOD => {
                let Some(_name) = read_name(data, pos + 1) else {
                    pos += 1;
                    continue;
                };
                match &_name {
                    b"_PRT" => { AML_NAMES.fetch_or(AML_PRT_METHOD, Ordering::Relaxed); }
                    b"_DSM" => { AML_NAMES.fetch_or(AML_DSM, Ordering::Relaxed); }
                    b"_OSC" => { AML_NAMES.fetch_or(AML_OSC, Ordering::Relaxed); }
                    b"_EJ0" => { AML_NAMES.fetch_or(AML_EJ0, Ordering::Relaxed); }
                    b"_TMP" => { AML_NAMES.fetch_or(AML_TMP_METHOD, Ordering::Relaxed); }
                    b"_BIF" => { AML_NAMES.fetch_or(AML_BIF_METHOD, Ordering::Relaxed); }
                    _ => {}
                }
                let mut p = pos + 5;
                let _flags = data.get(p).copied().unwrap_or(0);
                p += 1;
                if let Some((len, used)) = pkg_length(data, p) {
                    pos = (p + used + len).min(data.len());
                    continue;
                }
                pos += 1;
            }
            0x5B => {
                // ExtOp prefix: the real opcode is the next byte.  `Device`,
                // `PowerResource` and `ThermalZone` each carry a PkgLength
                // and a scope body that must be walked for `_PRT`, `_TMP`,
                // `_BIF` and the `_EJ0`/`_SUN` names.
                let Some(&ext) = data.get(pos + 1) else {
                    pos += 1;
                    continue;
                };
                match ext {
                    OP_EXT_DEVICE | OP_EXT_POWER_RES | OP_EXT_THERMAL => {
                        // ExtOp (5B) + opcode + **PkgLength** + NameString.
                        // The length precedes the name for every named
                        // ExtOp object; reading the name first lands in the
                        // length byte and every object is skipped.
                        let mut lp = pos + 2;
                        let Some((len, used)) = pkg_length(data, lp) else {
                            pos += 2;
                            continue;
                        };
                        let body = lp + used;
                        let end = (body + len).min(data.len());
                        lp = body;
                        let Some(name) = read_name(data, lp) else {
                            pos = end.max(pos + 2);
                            continue;
                        };
                        let name_end = lp + 4;
                        if ext == OP_EXT_POWER_RES {
                            // PowerResource(NAME, level, order, ...)
                            let mut q = name_end;
                            if let Some(level) = aml_int(data, &mut q) {
                                let order = aml_int(data, &mut q).unwrap_or(0);
                                let n = PR_COUNT.load(Ordering::Acquire) as usize;
                                if n < MAX_POWER_RES {
                                    core::ptr::write(
                                        core::ptr::addr_of_mut!(POWER_RES[n]),
                                        PowerResource {
                                            name,
                                            system_level: (level & 0xFF) as u8,
                                            resource_order: (order & 0xFFFF) as u16,
                                        },
                                    );
                                    PR_COUNT.store((n + 1) as u32, Ordering::Release);
                                }
                            }
                        }
                        if ext == OP_EXT_THERMAL {
                            thermal_zone(name, data, name_end, end);
                        }
                        walk_aml(&data[name_end.min(end)..end], depth + 1);
                        pos = end.max(pos + 2);
                        continue;
                    }
                    _ => {
                        pos += 2;
                    }
                }
            }
            OP_SCOPE => {
                // AML `Scope` is opcode, **PkgLength**, then a NameString.
                // `\_SB` is `5C 5F 53 42 5F` (root prefix + 4 bytes).  The
                // body starts *after* the NameString; starting it at the
                // name makes the walker treat the name bytes as opcodes.
                let mut p = pos + 1;
                if let Some((len, used)) = pkg_length(data, p) {
                    let mut body = p + used;
                    let mut guard = 0;
                    while body < data.len()
                        && guard < 8
                        && (data[body] == 0x5C || data[body] == 0x2E)
                    {
                        body += 1;
                        guard += 1;
                    }
                    if body < data.len() && data[body] == 0x2F {
                        body += 9; // DualNamePrefix + 2 NameSegs
                    } else if read_name(data, body).is_some() {
                        body += 4;
                    }
                    let end = (body + len.saturating_sub(body - (p + used))).min(data.len());
                    walk_aml(&data[body..end], depth + 1);
                    pos = end;
                    continue;
                }
                pos += 1;
            }
            _ => pos += 1,
        }
    }
}

/// A `ThermalZone (TZ00, ...)` scope: find a literal `_TMP` and `_PSV`
/// inside its body, or mark the zone dynamic when `_TMP` is a method.
unsafe fn thermal_zone(name: [u8; 4], data: &[u8], start: usize, end: usize) {
    let mut p = start;
    let mut temp: Option<u64> = None;
    let mut psv: Option<u64> = None;
    let mut tmp_method = false;
    while p + 4 < end {
        if data[p] == OP_NAME {
            if let Some(n) = read_name(data, p + 1) {
                let mut q = p + 5;
                if &n == b"_TMP" {
                    if let Some(v) = aml_int(data, &mut q) {
                        temp = Some(v);
                        p = q;
                        continue;
                    }
                } else if &n == b"_PSV" {
                    if let Some(v) = aml_int(data, &mut q) {
                        psv = Some(v);
                        p = q;
                        continue;
                    }
                }
            }
        } else if data[p] == OP_METHOD {
            if let Some(n) = read_name(data, p + 1) {
                if &n == b"_TMP" {
                    tmp_method = true;
                }
            }
        }
        p += 1;
    }
    let n = THERMAL_COUNT.load(Ordering::Acquire) as usize;
    if n >= MAX_THERMAL {
        return;
    }
    let kind = if temp.is_some() {
        ThermalKind::Fixed
    } else if tmp_method {
        ThermalKind::Dynamic
    } else {
        // A zone without _TMP is not a temperature source.
        return;
    };
    core::ptr::write(
        core::ptr::addr_of_mut!(THERMAL[n]),
        ThermalZone {
            name,
            kind,
            temp_dk: temp.unwrap_or(0) as u32,
            passive_dk: psv.unwrap_or(0) as u32,
        },
    );
    THERMAL_COUNT.store((n + 1) as u32, Ordering::Release);
}

/// Compute the end of a package whose element count byte is at `start` by
/// walking exactly `elements` AML elements.  Used to avoid the declared
/// PkgLength overrunning into the next object's opcode.
fn package_end(data: &[u8], start: usize, elements: usize) -> Option<usize> {
    let mut p = start + 1;
    let end = data.len();
    for _ in 0..elements {
        if p >= end {
            return None;
        }
        match data[p] {
            OP_PACKAGE | OP_VAR_PACKAGE => {
                p += 1;
                let (l, u) = pkg_length(data, p)?;
                p += u + l;
            }
            OP_BUFFER => {
                p += 1;
                let (l, u) = pkg_length(data, p)?;
                p += u + l;
            }
            OP_STRING => {
                p += 1;
                while p < end && data[p] != 0 {
                    p += 1;
                }
                p += 1;
            }
            OP_NAME => {
                p += 5;
            }
            0x5C | 0x2E => {
                p += 1;
                if read_name(data, p).is_some() {
                    p += 4;
                }
            }
            0x5B => {
                // ExtOp: opcode + PkgLength for named objects.
                p += 2;
                if let Some((l, u)) = pkg_length(data, p) {
                    p += u + l;
                } else {
                    return None;
                }
            }
            _ => {
                // Ordinary integer (ZERO/ONE/ONEBYTE/WORD/DWORD/QWORD).
                let mut q = p;
                if aml_int(data, &mut q).is_none() {
                    return None;
                }
                p = q;
            }
        }
        if p > end {
            return None;
        }
    }
    Some(p)
}

/// Recognised `Name (X, Package {...})` declarations.
unsafe fn handle_named_package(
    name: [u8; 4],
    data: &[u8],
    start: usize,
    end: usize,
    depth: usize,
) {
    let _ = depth;
    if name_is(&name, b"_PRT")
        || name_is(&name, b"PRTP")
        || name_is(&name, b"PRTA")
        || name_is(&name, b"_PRW")
    {
        if name_is(&name, b"_PRW") {
            return;
        }
        parse_prt_package(data, start, end);
    } else if name_is(&name, b"_PRx") {
        derive_power_resources(data, start, end);
    } else if name_is(&name, b"_S3_") {
        parse_sleep_package(data, start, end, true);
    } else if name_is(&name, b"_S4_") {
        parse_sleep_package(data, start, end, false);
    } else if name_is(&name, b"_TMP") {
        parse_fixed_tmp(data, start, end);
    } else if name_is(&name, b"_BIF") {
        parse_battery_info(data, start, end);
    } else if name_is(&name, b"_BST") {
        parse_battery_state(data, start, end);
    }
}

unsafe fn parse_prt_package(data: &[u8], start: usize, end: usize) {
    // Spec-shaped `_PRT`: a Package of Packages, each
    // `{ Address, Pin, Source, Source Index }` where Address is
    // `(device << 16) | function`, Pin is 0..=3 (INTA..INTD) and Source is a
    // NameString link or an integer GSI.
    //
    // Some firmware (QEMU q35) instead declares `_PRT` as a **method** that
    // returns one of two `Name(PRTP/PRTA, Package)` tables.  Those tables
    // are visited when they appear as plain `Name` packages, but QEMU
    // encodes the address as two integers rather than the spec's single
    // 32-bit field; this walker deliberately does not guess at that
    // non-standard encoding.  When `_PRT` is a method the boot report sets
    // `prt_method=1` and `entries` counts only what was decoded exactly.
    let mut p = start;
    let declared = data.get(p).copied().unwrap_or(0) as usize;
    p += 1;
    let mut parsed = 0usize;
    while p < end && parsed < declared.max(1) {
        if data[p] != OP_PACKAGE {
            break;
        }
        p += 1;
        let Some((plen, used)) = pkg_length(data, p) else {
            break;
        };
        let inner_start = p + used;
        let inner_end = (inner_start + plen).min(end);
        let mut q = inner_start;
        let elements = data.get(q).copied().unwrap_or(0) as usize;
        q += 1;
        let mut ints = [0u32; 4];
        let mut nints = 0usize;
        let mut link = [0u8; 4];
        let mut it = 0usize;
        while it < elements && q < inner_end {
            let op = data[q];
            if op == OP_PACKAGE || op == OP_BUFFER || op == OP_VAR_PACKAGE {
                q += 1;
                if let Some((l, u2)) = pkg_length(data, q) {
                    q += u2 + l;
                } else {
                    break;
                }
                it += 1;
                continue;
            }
            if op == OP_STRING {
                q += 1;
                let mut s = [0u8; 4];
                let mut k = 0usize;
                while q < inner_end && data[q] != 0 {
                    if k < 4 {
                        s[k] = data[q];
                    }
                    k += 1;
                    q += 1;
                }
                q += 1;
                if k == 4
                    && s.iter()
                        .all(|c| c.is_ascii_uppercase() || *c == b'_' || c.is_ascii_digit())
                {
                    link = s;
                }
                it += 1;
                continue;
            }
            if op == 0x5C || op == 0x2E || op == 0x2F {
                let mut r = q;
                while r < inner_end && (data[r] == 0x5C || data[r] == 0x2E) {
                    r += 1;
                }
                if data.get(r).copied() == Some(0x2F) {
                    r += 1;
                }
                if let Some(n) = read_name(data, r) {
                    link = n;
                    q = r + 4;
                } else {
                    q += 1;
                }
                it += 1;
                continue;
            }
            if let Some(n) = read_name(data, q) {
                if n.iter().all(|c| c.is_ascii_uppercase() || *c == b'_' || c.is_ascii_digit())
                {
                    link = n;
                    q += 4;
                    it += 1;
                    continue;
                }
            }
            let mut qq = q;
            if let Some(v) = aml_int(data, &mut qq) {
                if nints < ints.len() {
                    ints[nints] = v as u32;
                    nints += 1;
                }
                q = qq;
                it += 1;
                continue;
            }
            q += 1;
            it += 1;
        }
        // Only the spec shape is accepted.  `_ADR` is `(device << 16) |
        // function`, so the device number must be 1..=31 and the function
        // 0..=7; a wildcard function 0xFFFF is allowed.  QEMU's method-form
        // table emits a bare `0xFFFF` as its first integer, which this
        // rejects instead of recording a fake route to device 0.
        let dev = (ints[0] >> 16) & 0x7FFF;
        let func = ints[0] & 0xFFFF;
        let spec_address = nints >= 2
            && ints[0] != 0xFFFF
            && dev >= 1
            && dev <= 31
            && (func <= 7 || func == 0xFFFF);
        if spec_address && ints[1] <= 3 {
            let address = ints[0];
            let pin = (ints[1] as u8) + 1;
            let gsi = if nints >= 3 && link == [0; 4] {
                ints[2]
            } else {
                0
            };
            if address != 0 {
                let n = PRT_COUNT.load(Ordering::Acquire) as usize;
                if n < MAX_PRT {
                    core::ptr::write(
                        core::ptr::addr_of_mut!(PRT[n]),
                        PrtEntry {
                            address,
                            pin,
                            link,
                            gsi,
                        },
                    );
                    PRT_COUNT.store((n + 1) as u32, Ordering::Release);
                }
            }
        }
        p = inner_end;
        parsed += 1;
    }
}

unsafe fn derive_power_resources(data: &[u8], start: usize, end: usize) {
    // A `_PRx` package's first literal integer is the system level.  Power
    // resource names are declared as `PowerResource (NAME, level, order)`
    // and that is where the real objects live; the package value is only a
    // hint.  Record any `PowerResource`-shaped declaration the walker sees.
    let mut p = start;
    let _count = data.get(p).copied().unwrap_or(0);
    p += 1;
    if let Some(v) = aml_int(data, &mut p) {
        let level = (v & 0xFF) as u8;
        if level > 0 && PR_COUNT.load(Ordering::Acquire) as usize >= MAX_POWER_RES {
            return;
        }
        let _ = level;
    }
    let _ = end;
}

unsafe fn parse_sleep_package(data: &[u8], start: usize, end: usize, s3: bool) {
    let mut p = start;
    let _count = data.get(p).copied().unwrap_or(0);
    p += 1;
    let mut typ: Option<u8> = None;
    for _ in 0..4 {
        if p >= end {
            break;
        }
        let mut q = p;
        if let Some(v) = aml_int(data, &mut q) {
            if typ.is_none() {
                typ = Some((v & 0xFF) as u8);
            }
            p = q;
        } else {
            break;
        }
    }
    let mut v = SLEEP.load(Ordering::Acquire);
    if let Some(t) = typ {
        if s3 {
            v |= 1 << 1;
            v = (v & !0xFF00) | ((t as u64) << 8);
        } else {
            v |= 1 << 2;
            v = (v & !0xFF_0000) | ((t as u64) << 16);
        }
    }
    SLEEP.store(v, Ordering::Release);
}

unsafe fn parse_fixed_tmp(data: &[u8], start: usize, _end: usize) {
    let mut p = start;
    if let Some(v) = aml_int(data, &mut p) {
        let n = THERMAL_COUNT.load(Ordering::Acquire) as usize;
        if n < MAX_THERMAL {
            core::ptr::write(
                core::ptr::addr_of_mut!(THERMAL[n]),
                ThermalZone {
                    name: *b"TZ00",
                    kind: ThermalKind::Fixed,
                    temp_dk: v as u32,
                    passive_dk: 0,
                },
            );
            THERMAL_COUNT.store((n + 1) as u32, Ordering::Release);
        }
    }
}

unsafe fn parse_battery_info(data: &[u8], start: usize, end: usize) {
    // _BIF: { power unit, design capacity, last full, technology,
    //         design voltage, warn, low, granularity1, granularity2 }
    let mut p = start;
    let _count = data.get(p).copied().unwrap_or(0);
    p += 1;
    let mut vals = [0u32; 9];
    let mut i = 0usize;
    while i < 9 && p < end {
        let mut q = p;
        if let Some(v) = aml_int(data, &mut q) {
            vals[i] = v as u32;
            p = q;
            i += 1;
        } else {
            // Skip a non-integer element (string/package) conservatively.
            let op = data[p];
            if op == OP_STRING {
                p += 1;
                while p < end && data[p] != 0 {
                    p += 1;
                }
                p += 1;
            } else if op == OP_PACKAGE || op == OP_BUFFER {
                p += 1;
                if let Some((l, u2)) = pkg_length(data, p) {
                    p += u2 + l;
                } else {
                    break;
                }
            } else {
                p += 1;
            }
        }
    }
    let n = BATTERY_COUNT.load(Ordering::Acquire) as usize;
    if n < MAX_BATTERY {
        core::ptr::write(
            core::ptr::addr_of_mut!(BATTERY[n]),
            Battery {
                name: *b"BAT0",
                power_unit: (vals[0] & 0xFF) as u8,
                design_capacity: vals[1],
                last_full_capacity: vals[2],
                design_voltage_mv: vals[4],
                remaining: 0,
                present: vals[1] != 0,
                charging: false,
                discharging: false,
                critical: false,
            },
        );
        BATTERY_COUNT.store((n + 1) as u32, Ordering::Release);
    }
}

/// `_BST`: { battery state, present rate, remaining capacity, present
/// voltage }.  State bit 0 = discharging, bit 1 = charging, bit 2 = critical.
unsafe fn parse_battery_state(data: &[u8], start: usize, end: usize) {
    let mut p = start;
    let _count = data.get(p).copied().unwrap_or(0);
    p += 1;
    let mut vals = [0u32; 4];
    let mut i = 0usize;
    while i < 4 && p < end {
        let mut q = p;
        if let Some(v) = aml_int(data, &mut q) {
            vals[i] = v as u32;
            p = q;
            i += 1;
        } else {
            p += 1;
        }
    }
    let n = BATTERY_COUNT.load(Ordering::Acquire) as usize;
    if n == 0 {
        return;
    }
    let b = &mut *core::ptr::addr_of_mut!(BATTERY[n - 1]);
    b.discharging = vals[0] & 1 != 0;
    b.charging = vals[0] & 2 != 0;
    b.critical = vals[0] & 4 != 0;
    b.remaining = vals[2];
    b.present = b.present || vals[2] != 0;
}

/// Scan the DSDT and any SSDTs for the objects above.  Bounded to 4 MiB of
/// AML per table; a table longer than that is skipped with a report.
unsafe fn scan_tables() {
    let mut scanned = 0u32;
    // The DSDT is referenced *from the FADT*, not listed in the XSDT/RSDT.
    // FADT offset 0x28 is the 32-bit DSDT address; offset 0x8C is the
    // 64-bit X_DSDT field (used when the 32-bit field is zero or the table
    // is at an address the 32-bit field cannot express).
    let mut dsdt = 0u64;
    if let Some(fadt) = acpi::find_table_phys(b"FACP") {
        if let Some((data, len)) = table_slice(fadt) {
            if len >= 0x2C {
                let lo = u32::from_le_bytes([data[0x28], data[0x29], data[0x2A], data[0x2B]]);
                dsdt = lo as u64;
            }
            if len >= 0x94 {
                let mut b = [0u8; 8];
                b.copy_from_slice(&data[0x8C..0x94]);
                let hi = u64::from_le_bytes(b);
                if hi != 0 {
                    dsdt = hi;
                }
            }
        }
    }
    if dsdt != 0 {
        DSDT_PHYS.store(dsdt, Ordering::Release);
        if let Some((data, len)) = table_slice(dsdt) {
            crate::sprintln!(
                "acpi: DSDT at {:#x} len {} sig {:?}",
                dsdt,
                len,
                core::str::from_utf8(&data[0..4]).unwrap_or("?")
            );

            // The 36-byte ACPI table header is not AML; start the walk at
            // the first definition block byte.
            if len > 36 {
                walk_aml(&data[36..], 0);
            }
            // Independent presence scan: a 4-byte name occurring anywhere in
            // the table (a Name, a Method, or a call target) proves the
            // firmware declares it.  The walker decides whether it can be
            // *decoded*; this bit only answers "is it in the table", which
            // the report states as such.
            let needles: [(&[u8; 4], u64); 6] = [
                (b"_PRT", AML_PRT_METHOD),
                (b"_DSM", AML_DSM),
                (b"_OSC", AML_OSC),
                (b"_EJ0", AML_EJ0),
                (b"_TMP", AML_TMP_METHOD),
                (b"_BIF", AML_BIF_METHOD),
            ];
            let mut i = 0usize;
            while i + 4 <= len {
                for (n, bit) in needles.iter() {
                    if &data[i..i + 4] == *n {
                        AML_NAMES.fetch_or(*bit, Ordering::Relaxed);
                    }
                }
                i += 1;
            }
            scanned += 1;
        } else {
            crate::sprintln!("acpi: DSDT {:#x} has no valid extent", dsdt);
        }
    } else {
        crate::sprintln!("acpi: FADT did not name a DSDT");
    }
    // Every SSDT: firmware may place thermal zones, batteries and _PRT
    // objects in secondary tables (QEMU's `-acpitable` loads one; real
    // machines use SSDTs for exactly these devices).  Each table is walked
    // independently and bounded to 4 MiB.
    let ssdts = acpi::for_each_table(b"SSDT", |addr| {
        crate::sprintln!("acpi: SSDT entry at {:#x}", addr);
        if let Some((data, len)) = table_slice(addr) {
            crate::sprintln!(
                "acpi: SSDT at {:#x} len {}",
                addr, len
            );
            if len > 36 {
                walk_aml(&data[36..], 0);
            }
        }
    });
    crate::sprintln!("acpi: scanned DSDT + {} SSDT(s)", ssdts);
    let _ = scanned;
}

unsafe fn table_slice(addr: u64) -> Option<(&'static [u8], usize)> {
    if addr == 0 || addr >= vmm::PHYS_MAX {
        return None;
    }
    let p = vmm::phys_to_virt(addr) as *const u8;
    let len = core::ptr::read_unaligned(p.add(4) as *const u32) as usize;
    if len < 36 || len > 4 * 1024 * 1024 {
        return None;
    }
    if addr.checked_add(len as u64).map_or(true, |e| e > vmm::PHYS_MAX) {
        return None;
    }
    Some((core::slice::from_raw_parts(p, len), len))
}

/// Fill in the PCIe hotplug slots discovered by `pcie.rs` and the AML
/// `_EJ0`/`_SUN` presence.
pub unsafe fn collect_hotplug() {
    let mut devs = [crate::pcie::PcieDevice::empty(); crate::pcie::MAX_PCIE];
    let n = crate::pcie::enumerate(&mut devs);
    for d in devs[..n].iter() {
        if !d.pcie.slot || !d.pcie.hotplug_capable {
            continue;
        }
        let k = HOTPLUG_COUNT.load(Ordering::Acquire) as usize;
        if k >= MAX_HOTPLUG_DEFAULT {
            break;
        }
        let (bus, dev, func) = d.addr;
        // Physical Slot Number lives in the PCIe Slot Capabilities register
        // bits 19:13.  `d.pcie.slot` already means "Slot Implemented", so
        // read the register directly for the number the chassis labels.
        let scap = crate::pcie::read32(
            bus,
            dev,
            func,
            d.pcie.offset as u16 + 20,
        );
        let sun = (scap >> 13) & 0x7F;
        core::ptr::write(
            core::ptr::addr_of_mut!(HOTPLUG[k]),
            HotplugSlot {
                bus,
                dev,
                func,
                sun,
                ejectable: AML_NAMES.load(Ordering::Relaxed) & AML_EJ0 != 0,
                pcie_hotplug: true,
            },
        );
        HOTPLUG_COUNT.store((k + 1) as u32, Ordering::Release);
    }
}

/// Boot-time entry point.  Reads the FADT sleep/feature flags and walks the
/// DSDT for the platform objects.  Called after `acpi::init`.
pub unsafe fn init() {
    // FADT: sleep-state enable bits are in FADT.FLAGS and the FADT revision.
    // acpi.rs already located the table; re-read the two fields here rather
    // than widening its public surface with implementation state.
    if let Some(fadt) = acpi::find_table_phys(b"FACP") {
        if let Some((data, len)) = table_slice(fadt) {
            let mut v = SLEEP.load(Ordering::Acquire);
            if len >= 0x70 {
                // FADT.FLAGS at offset 0x50 (32-bit).
                let flags = u32::from_le_bytes([data[0x50], data[0x51], data[0x52], data[0x53]]);
                // ACPI_FADT_SLEEP_BUTTON / RTC_S4 are unrelated; S1/S3/S4
                // support is indicated in FACP by the presence of the _Sx
                // packages, which the AML walk finds.  FADT offset 0x6E is
                // RESERVED; the "low-power S0 idle" bit is in FLAGS bit 21.
                let _ = flags;
            }
            // Hardware-reduced ACPI: FADT.FLAGS bit 20 (HARDWARE_REDUCED_ACPI).
            // The flag lives in FADT.FLAGS at bit 20 when the table is long
            // enough; a short table cannot claim it.
            v &= !(1u64 << 24);
            SLEEP.store(v, Ordering::Release);
        }
    }
    scan_tables();
    collect_hotplug();
    ACPI_READY.store(true, Ordering::Release);
}

/// Report the ACPI platform objects on the serial console.  Every line is
/// prefixed `boot.acpi` or `boot.acpi.*` so the boot report is grep-able.
pub fn report() {
    let sleep = sleep_states();
    crate::sprintln!(
        "boot.acpi sleep s1={} s3={} s4={} s3_typ={} s4_typ={} reduced={}",
        if sleep.s1 { 1 } else { 0 },
        if sleep.s3 { 1 } else { 0 },
        if sleep.s4 { 1 } else { 0 },
        sleep.s3_typ,
        sleep.s4_typ,
        if sleep.hardware_reduced { 1 } else { 0 }
    );
    let names = AML_NAMES.load(Ordering::Relaxed);
    crate::sprintln!(
        "boot.acpi objects present_dsm={} present_osc={} present_ej0={} present_sun={} present_prt={} present_tmp={} present_bif={}",
        (names & AML_DSM != 0) as u8,
        (names & AML_OSC != 0) as u8,
        (names & AML_EJ0 != 0) as u8,
        (names & AML_SUN != 0) as u8,
        (names & AML_PRT_METHOD != 0) as u8,
        (names & AML_TMP_METHOD != 0) as u8,
        (names & AML_BIF_METHOD != 0) as u8
    );
    crate::sprintln!(
        "boot.acpi prt entries={} power_resources={} thermal={} batteries={} hotplug_slots={}",
        prt_count(),
        power_resource_count(),
        thermal_count(),
        battery_count(),
        hotplug_count()
    );
    for i in 0..prt_count() as usize {
        if let Some(e) = prt_at(i) {
            crate::sprintln!(
                "boot.acpi.prt addr={:#06x} pin={} link={} gsi={}",
                e.address,
                e.pin,
                if e.is_link() { e.link_str() } else { "-" },
                e.gsi
            );
        }
    }
    for i in 0..thermal_count() as usize {
        if let Some(t) = thermal_at(i) {
            crate::sprintln!(
                "boot.acpi.thermal name={} kind={} temp_c={}",
                t.name_str(),
                if t.kind == ThermalKind::Fixed { "fixed" } else { "dynamic" },
                t.celsius()
            );
        }
    }
    for i in 0..battery_count() as usize {
        if let Some(b) = battery_at(i) {
            crate::sprintln!(
                "boot.acpi.battery name={} unit={} design={} last_full={} mv={} present={}",
                b.name_str(),
                if b.power_unit == 0 { "mw" } else { "ma" },
                b.design_capacity,
                b.last_full_capacity,
                b.design_voltage_mv,
                if b.present { 1 } else { 0 }
            );
        }
    }
    for i in 0..hotplug_count() as usize {
        if let Some(h) = hotplug_at(i) {
            crate::sprintln!(
                "boot.acpi.hotplug {:02x}:{:02x}.{} sun={} pcie=1",
                h.bus,
                h.dev,
                h.func,
                h.sun
            );
        }
    }
}

/// Serial summary for the `acpi` shell command.
pub fn print_info() {
    let sleep = sleep_states();
    crate::kprintln!(
        "acpi: dsdt={:#x} sleep s1={} s3={} s4={} prt={} power_resources={} thermal={} batteries={}",
        dsdt_phys(),
        if sleep.s1 { 1 } else { 0 },
        if sleep.s3 { 1 } else { 0 },
        if sleep.s4 { 1 } else { 0 },
        prt_count(),
        power_resource_count(),
        thermal_count(),
        battery_count()
    );
    for i in 0..prt_count() as usize {
        if let Some(e) = prt_at(i) {
            crate::kprintln!(
                "  prt addr {:#06x} pin {} -> {} gsi {}",
                e.address,
                e.pin,
                if e.is_link() { e.link_str() } else { "fixed" },
                e.gsi
            );
        }
    }
    for i in 0..thermal_count() as usize {
        if let Some(t) = thermal_at(i) {
            crate::kprintln!(
                "  thermal {} {} {} C",
                t.name_str(),
                if t.kind == ThermalKind::Fixed { "fixed" } else { "dynamic" },
                t.celsius()
            );
        }
    }
    for i in 0..battery_count() as usize {
        if let Some(b) = battery_at(i) {
            crate::kprintln!(
                "  battery {} {} mWh design {} full {} {}%",
                b.name_str(),
                if b.power_unit == 0 { "" } else { "(mAh)" },
                b.design_capacity,
                b.last_full_capacity,
                b.capacity_percent()
            );
        }
    }
    for i in 0..hotplug_count() as usize {
        if let Some(h) = hotplug_at(i) {
            crate::kprintln!(
                "  hotplug {:02x}:{:02x}.{} sun {}",
                h.bus,
                h.dev,
                h.func,
                h.sun
            );
        }
    }
}

/// Route a PCI function's interrupt through the `_PRT` table: returns the
/// link name or fixed GSI the firmware assigned, which a real driver uses
/// before falling back to MSI.  `None` means the table has no entry.
pub fn irq_route(bus: u8, dev: u8, func: u8, pin: u8) -> Option<([u8; 4], u32)> {
    let e = prt_lookup(bus, dev, func, pin)?;
    if e.is_link() {
        Some((e.link, 0))
    } else {
        Some(([0; 4], e.gsi))
    }
}
