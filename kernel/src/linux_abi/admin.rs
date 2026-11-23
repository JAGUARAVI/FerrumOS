//! Administrative Linux syscall wire formats and constants.
//!
//! This module is pure ABI knowledge: interval timers, `struct timex`,
//! quotas, reboot, I/O priorities, `syslog(2)` actions and the modern mount
//! inquiry API (`statmount`/`listmount`).  The stateful handlers live in
//! `kernel/src/linux.rs`; keeping the numbers here makes the encoding
//! reviewable and lets the host test check the decoders without a kernel.
//!
//! Every constant is taken from the x86_64 UAPI headers (Linux 6.8):
//! `asm-generic/errno.h`, `linux/quota.h`, `linux/reboot.h`,
//! `linux/ioprio.h`, `linux/syslog.h`, `linux/timex.h`, `linux/mount.h` and
//! `sys/time.h`.

use crate::linux_abi::errno::Errno;

// ---------------------------------------------------------------------------
// Interval timers (`getitimer`/`setitimer`/`alarm`)
// ---------------------------------------------------------------------------

pub const ITIMER_REAL: u64 = 0;
pub const ITIMER_VIRTUAL: u64 = 1;
pub const ITIMER_PROF: u64 = 2;
pub const ITIMER_COUNT: usize = 3;

/// `struct itimerval` is two `struct timeval`s (interval, value), 32 bytes.
pub const ITIMERVAL_BYTES: usize = 32;

/// `struct tms` is four `clock_t` (long on x86_64), 32 bytes.
pub const TMS_BYTES: usize = 32;

/// Linux `USER_HZ`; `times(2)` and interval timers are expressed in it while
/// the FerrumOS PIT runs at 1 kHz.
pub const USER_HZ: u64 = 100;

// ---------------------------------------------------------------------------
// `struct timex` / adjtimex(2)
// ---------------------------------------------------------------------------

/// x86_64 `struct __kernel_timex` size (`struct timex` in userspace).
pub const TIMEX_BYTES: usize = 208;

pub const TX_MODES: usize = 0;
pub const TX_OFFSET: usize = 8;
pub const TX_FREQ: usize = 16;
pub const TX_MAXERROR: usize = 24;
pub const TX_ESTERROR: usize = 32;
pub const TX_STATUS: usize = 40;
pub const TX_CONSTANT: usize = 48;
pub const TX_PRECISION: usize = 56;
pub const TX_TOLERANCE: usize = 64;
pub const TX_TIME_SEC: usize = 72;
pub const TX_TIME_USEC: usize = 80;
pub const TX_TICK: usize = 88;
pub const TX_TAI: usize = 160;

pub const ADJ_OFFSET: u32 = 0x0001;
pub const ADJ_FREQUENCY: u32 = 0x0002;
pub const ADJ_MAXERROR: u32 = 0x0004;
pub const ADJ_ESTERROR: u32 = 0x0008;
pub const ADJ_STATUS: u32 = 0x0010;
pub const ADJ_TIMECONST: u32 = 0x0020;
pub const ADJ_TAI: u32 = 0x0080;
pub const ADJ_SETOFFSET: u32 = 0x0100;
pub const ADJ_MICRO: u32 = 0x1000;
pub const ADJ_NANO: u32 = 0x2000;
pub const ADJ_TICK: u32 = 0x4000;
pub const ADJ_ADJTIME: u32 = 0x8000;
pub const ADJ_OFFSET_SINGLESHOT: u32 = 0x8001;
pub const ADJ_OFFSET_READONLY: u32 = 0xa001;

/// Modes this kernel implements.  PPS, leap-second and tick programming are
/// deliberately absent and are rejected instead of being accepted as no-ops.
pub const ADJ_SUPPORTED: u32 = ADJ_OFFSET
    | ADJ_FREQUENCY
    | ADJ_MAXERROR
    | ADJ_ESTERROR
    | ADJ_STATUS
    | ADJ_TIMECONST
    | ADJ_TAI
    | ADJ_SETOFFSET
    | ADJ_MICRO
    | ADJ_NANO
    | ADJ_ADJTIME
    | ADJ_OFFSET_SINGLESHOT
    | ADJ_OFFSET_READONLY;

pub const TIME_OK: i64 = 0;
pub const TIME_ERROR: i64 = 5;

pub const STA_PLL: u32 = 0x0001;
pub const STA_PPSFREQ: u32 = 0x0002;
pub const STA_PPSTIME: u32 = 0x0004;
pub const STA_FLL: u32 = 0x0008;
pub const STA_INS: u32 = 0x0010;
pub const STA_DEL: u32 = 0x0020;
pub const STA_UNSYNC: u32 = 0x0040;
pub const STA_FREQHOLD: u32 = 0x0080;
pub const STA_PPSSIGNAL: u32 = 0x0100;
pub const STA_PPSJITTER: u32 = 0x0200;
pub const STA_PPSWANDER: u32 = 0x0400;
pub const STA_PPSERROR: u32 = 0x0800;
pub const STA_CLOCKERR: u32 = 0x1000;
pub const STA_NANO: u32 = 0x2000;
pub const STA_MODE: u32 = 0x4000;
pub const STA_CLK: u32 = 0x8000;

/// Bits a caller may change.  PPS/leap/mode/clock-source bits have no
/// generator here; silently accepting them would claim hardware we do not
/// have.
pub const STA_WRITABLE: u32 = STA_PLL | STA_FLL | STA_UNSYNC | STA_FREQHOLD | STA_NANO;

/// Frequency range accepted by the software clock discipline, in scaled ppm
/// (65536 == 1 ppm), matching the NTP API's maxerror/tolerance intent without
/// claiming a hardware oscillator.
pub const MAX_FREQ_SCALED: i64 = 500 * 65_536;

/// Linux validates `tick` against 90%..110% of the 1 kHz USER_HZ tick.
pub const TICK_MIN: i64 = 9_000;
pub const TICK_MAX: i64 = 11_000;

// ---------------------------------------------------------------------------
// Quotas (`quotactl`, `quotactl_fd`)
// ---------------------------------------------------------------------------

pub const SUBCMDSHIFT: u32 = 8;
pub const SUBCMDMASK: u32 = 0x00ff;
pub const MAXQUOTAS: u32 = 3;

pub const USRQUOTA: u32 = 0;
pub const GRPQUOTA: u32 = 1;
pub const PRJQUOTA: u32 = 2;

pub const Q_SYNC: u32 = 0x800001;
pub const Q_QUOTAON: u32 = 0x800002;
pub const Q_QUOTAOFF: u32 = 0x800003;
pub const Q_GETFMT: u32 = 0x800004;
pub const Q_GETINFO: u32 = 0x800005;
pub const Q_SETINFO: u32 = 0x800006;
pub const Q_GETQUOTA: u32 = 0x800007;
pub const Q_SETQUOTA: u32 = 0x800008;
pub const Q_GETNEXTQUOTA: u32 = 0x800009;

/// Decode `QCMD(cmd, type)`.  Returns `(command, quota type)`.
#[inline]
pub const fn quota_cmd(cmd: u32) -> (u32, u32) {
    (cmd >> SUBCMDSHIFT, cmd & SUBCMDMASK)
}

/// Commands that need `CAP_SYS_ADMIN` on Linux, unless the caller queries its
/// own user/group quota.
pub const fn quota_requires_admin(cmd: u32) -> bool {
    !matches!(
        cmd,
        Q_SYNC | Q_GETFMT | Q_GETINFO | Q_GETQUOTA | Q_GETNEXTQUOTA
    )
}

/// Linux returns `ENOSYS` for a superblock whose `s_qcop` is NULL — exactly
/// the state of every FerrumOS mount today (FFS2 has no quota tree).
pub const QUOTA_NO_SYS: Errno = Errno::ENOSYS;

// ---------------------------------------------------------------------------
// reboot(2)
// ---------------------------------------------------------------------------

pub const LINUX_REBOOT_MAGIC1: u32 = 0xfee1_dead;
pub const LINUX_REBOOT_MAGIC2: u32 = 672_274_793;
pub const LINUX_REBOOT_MAGIC2A: u32 = 85_072_278;
pub const LINUX_REBOOT_MAGIC2B: u32 = 369_367_448;
pub const LINUX_REBOOT_MAGIC2C: u32 = 0x2812_1969;

pub const LINUX_REBOOT_CMD_RESTART: u32 = 0x0123_4567;
pub const LINUX_REBOOT_CMD_HALT: u32 = 0xcdef_0123;
pub const LINUX_REBOOT_CMD_CAD_ON: u32 = 0x89ab_cdef;
pub const LINUX_REBOOT_CMD_CAD_OFF: u32 = 0x0000_0000;
pub const LINUX_REBOOT_CMD_POWER_OFF: u32 = 0x4321_fedc;
pub const LINUX_REBOOT_CMD_RESTART2: u32 = 0xa1b2_c3d4;
pub const LINUX_REBOOT_CMD_SW_SUSPEND: u32 = 0xd000_fce2;
pub const LINUX_REBOOT_CMD_KEXEC: u32 = 0x4558_4543;

#[inline]
pub const fn reboot_magic2_ok(magic2: u32) -> bool {
    magic2 == LINUX_REBOOT_MAGIC2
        || magic2 == LINUX_REBOOT_MAGIC2A
        || magic2 == LINUX_REBOOT_MAGIC2B
        || magic2 == LINUX_REBOOT_MAGIC2C
}

// ---------------------------------------------------------------------------
// I/O priorities (ioprio_get/ioprio_set)
// ---------------------------------------------------------------------------

pub const IOPRIO_WHO_PROCESS: i32 = 1;
pub const IOPRIO_WHO_PGRP: i32 = 2;
pub const IOPRIO_WHO_USER: i32 = 3;

pub const IOPRIO_CLASS_SHIFT: u32 = 13;
pub const IOPRIO_PRIO_MASK: i32 = (1 << IOPRIO_CLASS_SHIFT) - 1;
pub const IOPRIO_CLASS_NONE: i32 = 0;
pub const IOPRIO_CLASS_RT: i32 = 1;
pub const IOPRIO_CLASS_BE: i32 = 2;
pub const IOPRIO_CLASS_IDLE: i32 = 3;
pub const IOPRIO_CLASS_INVALID: i32 = 7;
pub const IOPRIO_NR_LEVELS: i32 = 8;

#[inline]
pub const fn ioprio_class(prio: i32) -> i32 {
    (prio >> IOPRIO_CLASS_SHIFT) & 7
}

#[inline]
pub const fn ioprio_level(prio: i32) -> i32 {
    prio & IOPRIO_PRIO_MASK
}

#[inline]
pub const fn ioprio_value(class: i32, level: i32) -> i32 {
    (class << IOPRIO_CLASS_SHIFT) | (level & IOPRIO_PRIO_MASK)
}

/// Validate the class/level part of `ioprio_set`.  The CAP_SYS_ADMIN check
/// for `IOPRIO_CLASS_RT` is performed by the live handler (the pure module has
/// no credential state).
pub const fn ioprio_validate(prio: i32) -> Result<(), Errno> {
    let class = ioprio_class(prio);
    let level = ioprio_level(prio);
    match class {
        IOPRIO_CLASS_RT | IOPRIO_CLASS_BE => {
            if level >= IOPRIO_NR_LEVELS {
                return Err(Errno::EINVAL);
            }
        }
        IOPRIO_CLASS_IDLE => {}
        IOPRIO_CLASS_NONE => {
            if level != 0 {
                return Err(Errno::EINVAL);
            }
        }
        _ => return Err(Errno::EINVAL),
    }
    Ok(())
}

/// Effective class/level for a task that has no explicit I/O priority.
/// Linux derives it from the CPU nice value: `(nice + 20) / 5`.
pub fn ioprio_from_nice(nice: i8) -> i32 {
    let level = ((nice as i32 + 20) / 5).clamp(0, IOPRIO_NR_LEVELS - 1);
    ioprio_value(IOPRIO_CLASS_BE, level)
}

// ---------------------------------------------------------------------------
// syslog(2)
// ---------------------------------------------------------------------------

pub const SYSLOG_ACTION_CLOSE: i64 = 0;
pub const SYSLOG_ACTION_OPEN: i64 = 1;
pub const SYSLOG_ACTION_READ: i64 = 2;
pub const SYSLOG_ACTION_READ_ALL: i64 = 3;
pub const SYSLOG_ACTION_READ_CLEAR: i64 = 4;
pub const SYSLOG_ACTION_CLEAR: i64 = 5;
pub const SYSLOG_ACTION_CONSOLE_OFF: i64 = 6;
pub const SYSLOG_ACTION_CONSOLE_ON: i64 = 7;
pub const SYSLOG_ACTION_CONSOLE_LEVEL: i64 = 8;
pub const SYSLOG_ACTION_SIZE_UNREAD: i64 = 9;
pub const SYSLOG_ACTION_SIZE_BUFFER: i64 = 10;

/// Capacity of the kernel console's dmesg ring (`console::LOG_SIZE`).  Kept
/// here so `SYSLOG_ACTION_SIZE_BUFFER` reports the real capacity; if the
/// console ring grows this constant must follow.
pub const SYSLOG_RING_BYTES: i64 = 16 * 1024;

// ---------------------------------------------------------------------------
// statmount(2) / listmount(2)
// ---------------------------------------------------------------------------

/// `MNT_ID_REQ_SIZE_VER0`: `{ u32 size; u32 spare; u64 mnt_id; u64 param; }`.
pub const MNT_ID_REQ_SIZE: usize = 24;
/// Fixed part of `struct statmount` (`sizeof` in the 6.8 UAPI).
pub const STATMOUNT_SIZE: usize = 512;

pub const SM_SIZE: usize = 0;
pub const SM_SPARE1: usize = 4;
pub const SM_MASK: usize = 8;
pub const SM_SB_DEV_MAJOR: usize = 16;
pub const SM_SB_DEV_MINOR: usize = 20;
pub const SM_SB_MAGIC: usize = 24;
pub const SM_SB_FLAGS: usize = 32;
pub const SM_FS_TYPE: usize = 36;
pub const SM_MNT_ID: usize = 40;
pub const SM_MNT_PARENT_ID: usize = 48;
pub const SM_MNT_ID_OLD: usize = 56;
pub const SM_MNT_PARENT_ID_OLD: usize = 60;
pub const SM_MNT_ATTR: usize = 64;
pub const SM_MNT_PROPAGATION: usize = 72;
pub const SM_MNT_PEER_GROUP: usize = 80;
pub const SM_MNT_MASTER: usize = 88;
pub const SM_PROPAGATE_FROM: usize = 96;
pub const SM_MNT_ROOT: usize = 104;
pub const SM_MNT_POINT: usize = 108;

pub const STATMOUNT_SB_BASIC: u64 = 0x0000_0001;
pub const STATMOUNT_MNT_BASIC: u64 = 0x0000_0002;
pub const STATMOUNT_PROPAGATE_FROM: u64 = 0x0000_0004;
pub const STATMOUNT_MNT_ROOT: u64 = 0x0000_0008;
pub const STATMOUNT_MNT_POINT: u64 = 0x0000_0010;
pub const STATMOUNT_FS_TYPE: u64 = 0x0000_0020;

pub const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
pub const MS_SHARED: u64 = 1 << 20;
pub const MS_SLAVE: u64 = 1 << 19;
pub const MS_UNBINDABLE: u64 = 1 << 17;
pub const MS_PRIVATE: u64 = 1 << 18;

pub const LSMT_ROOT: u64 = 0xffff_ffff_ffff_ffff;

pub const OPEN_TREE_CLONE: u64 = 1;
pub const OPEN_TREE_CLOEXEC: u64 = 0o2000000;

// ---------------------------------------------------------------------------
// Small pure decoders (also covered by the host test)
// ---------------------------------------------------------------------------

/// True when `sec`/`nsec` describe a valid `clock_settime`/`settimeofday`
/// argument.  Setting a pre-epoch time is rejected exactly like
/// `timespec64_valid_settod`.
#[inline]
pub fn settime_valid(sec: i64, nsec: i64) -> bool {
    sec >= 0 && (0..1_000_000_000).contains(&nsec)
}

/// True when `sec`/`usec` describe a valid `settimeofday` argument.
#[inline]
pub fn settimeofday_valid(sec: i64, usec: i64) -> bool {
    sec >= 0 && (0..1_000_000).contains(&usec)
}

/// True when a `struct timeval` in an interval timer is well formed.  Linux
/// stores the interval as a timespec internally; a negative component is
/// `EINVAL`.
#[inline]
pub fn timeval_valid(sec: i64, usec: i64) -> bool {
    sec >= 0 && (0..1_000_000).contains(&usec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_command_round_trips() {
        let cmd = (Q_GETQUOTA << SUBCMDSHIFT) | USRQUOTA;
        assert_eq!(quota_cmd(cmd), (Q_GETQUOTA, USRQUOTA));
        let cmd = (Q_QUOTAON << SUBCMDSHIFT) | GRPQUOTA;
        assert_eq!(quota_cmd(cmd), (Q_QUOTAON, GRPQUOTA));
        assert!(quota_requires_admin(Q_QUOTAON));
        assert!(!quota_requires_admin(Q_GETQUOTA));
    }

    #[test]
    fn ioprio_classes_validate() {
        assert!(ioprio_validate(ioprio_value(IOPRIO_CLASS_NONE, 0)).is_ok());
        assert_eq!(
            ioprio_validate(ioprio_value(IOPRIO_CLASS_NONE, 1)),
            Err(Errno::EINVAL)
        );
        assert!(ioprio_validate(ioprio_value(IOPRIO_CLASS_BE, 7)).is_ok());
        assert_eq!(
            ioprio_validate(ioprio_value(IOPRIO_CLASS_RT, 8)),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            ioprio_validate(ioprio_value(4, 0)),
            Err(Errno::EINVAL)
        );
        assert_eq!(ioprio_from_nice(0), ioprio_value(IOPRIO_CLASS_BE, 4));
        assert_eq!(ioprio_from_nice(19), ioprio_value(IOPRIO_CLASS_BE, 7));
        assert_eq!(ioprio_from_nice(-20), ioprio_value(IOPRIO_CLASS_BE, 0));
    }

    #[test]
    fn reboot_magic_and_settime() {
        assert!(reboot_magic2_ok(LINUX_REBOOT_MAGIC2));
        assert!(reboot_magic2_ok(LINUX_REBOOT_MAGIC2C));
        assert!(!reboot_magic2_ok(123));
        assert!(settime_valid(0, 0));
        assert!(!settime_valid(-1, 0));
        assert!(!settimeofday_valid(1, 1_000_000));
        assert!(timeval_valid(0, 999_999));
        assert!(!timeval_valid(0, -1));
    }
}
