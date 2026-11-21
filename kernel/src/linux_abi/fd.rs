//! File-descriptor table model for Linux tasks.
//!
//! FerrumOS currently stores eight fixed `Fd` slots inside `Task`
//! (`kernel/src/sched.rs`), with no `dup`, no `fork`, and no close-on-exec.
//! Linux needs a process-wide table with:
//!
//! * lowest-free-fd allocation (`open`, `pipe2`, `accept4`, ...);
//! * `dup`/`dup2`/`dup3` and `F_DUPFD`/`F_DUPFD_CLOEXEC`;
//! * shared file descriptions, so two fds can share an offset and a pipe end;
//! * `FD_CLOEXEC`, honoured by `execve`;
//! * object types beyond regular files: pipes, sockets, epoll, eventfd,
//!   timerfd, signalfd, inotify and directories.
//!
//! This module is a pure table model with no object storage.  `object` is an
//! opaque id into a separate refcounted file table; `close` returns the
//! removed entry so the caller can drop the reference.  That split keeps the
//! lifetime rule explicit: an `FdEntry` never owns memory, it references an
//! object.

use crate::linux_abi::abi;
use crate::linux_abi::errno::Errno;

pub const MAX_FDS: usize = 256;
pub const FD_CLOEXEC_BIT: u32 = 1;

pub const KIND_NONE: u8 = 0;
pub const KIND_CONSOLE_IN: u8 = 1;
pub const KIND_CONSOLE_OUT: u8 = 2;
pub const KIND_FILE: u8 = 3;
pub const KIND_DIR: u8 = 4;
pub const KIND_PIPE_READ: u8 = 5;
pub const KIND_PIPE_WRITE: u8 = 6;
pub const KIND_EVENTFD: u8 = 7;
pub const KIND_EPOLL: u8 = 8;
pub const KIND_TIMERFD: u8 = 9;
pub const KIND_SIGNALFD: u8 = 10;
pub const KIND_INOTIFY: u8 = 11;
pub const KIND_SOCKET: u8 = 12;
pub const KIND_MEMFD: u8 = 13;

#[inline]
pub const fn is_readable(kind: u8) -> bool {
    matches!(
        kind,
        KIND_CONSOLE_IN
            | KIND_FILE
            | KIND_DIR
            | KIND_PIPE_READ
            | KIND_EVENTFD
            | KIND_TIMERFD
            | KIND_SIGNALFD
            | KIND_INOTIFY
            | KIND_SOCKET
            | KIND_MEMFD
    )
}

#[inline]
pub const fn is_writable(kind: u8) -> bool {
    matches!(
        kind,
        KIND_CONSOLE_OUT
            | KIND_FILE
            | KIND_PIPE_WRITE
            | KIND_EVENTFD
            | KIND_SOCKET
            | KIND_MEMFD
    )
}

#[inline]
pub const fn is_seekable(kind: u8) -> bool {
    matches!(kind, KIND_FILE | KIND_DIR | KIND_MEMFD)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FdEntry {
    pub used: bool,
    pub kind: u8,
    pub fd_flags: u32,
    /// Index into the process's open-file-description table.
    pub object: u32,
    /// Per-description offset (shared by dup'ed fds).
    pub offset: u64,
}

impl FdEntry {
    pub const fn empty() -> Self {
        FdEntry {
            used: false,
            kind: KIND_NONE,
            fd_flags: 0,
            object: 0,
            offset: 0,
        }
    }

    pub const fn new(kind: u8, object: u32, fd_flags: u32) -> Self {
        FdEntry {
            used: true,
            kind,
            fd_flags,
            object,
            offset: 0,
        }
    }

    pub const fn close_on_exec(&self) -> bool {
        self.fd_flags & FD_CLOEXEC_BIT != 0
    }
}

/// A fixed-capacity table.  `MAX_FDS` is deliberately larger than glibc's
/// usual 1024 soft limit would suggest only for the model; the real kernel
/// should size this from `RLIMIT_NOFILE` and support at least 1024.
#[derive(Clone)]
pub struct FdTable {
    entries: [FdEntry; MAX_FDS],
    /// Lowest fd worth checking first; Linux allocates lowest-free, and a
    /// hint avoids a full scan in the common case.
    hint: u32,
}

impl FdTable {
    pub const fn new() -> Self {
        FdTable {
            entries: [FdEntry::empty(); MAX_FDS],
            hint: 0,
        }
    }

    pub fn entries(&self) -> &[FdEntry; MAX_FDS] {
        &self.entries
    }

    fn check_fd(fd: i32) -> Result<usize, Errno> {
        if fd < 0 || fd as usize >= MAX_FDS {
            return Err(Errno::EBADF);
        }
        Ok(fd as usize)
    }

    pub fn get(&self, fd: i32) -> Result<&FdEntry, Errno> {
        let i = Self::check_fd(fd)?;
        let e = &self.entries[i];
        if !e.used {
            return Err(Errno::EBADF);
        }
        Ok(e)
    }

    pub fn get_mut(&mut self, fd: i32) -> Result<&mut FdEntry, Errno> {
        let i = Self::check_fd(fd)?;
        let e = &mut self.entries[i];
        if !e.used {
            return Err(Errno::EBADF);
        }
        Ok(e)
    }

    /// Find the lowest free descriptor, starting at `min`.
    pub fn lowest_free_from(&self, min: i32) -> Result<i32, Errno> {
        if min < 0 {
            return Err(Errno::EINVAL);
        }
        let start = min as usize;
        if start >= MAX_FDS {
            return Err(Errno::EMFILE);
        }
        for i in start..MAX_FDS {
            if !self.entries[i].used {
                return Ok(i as i32);
            }
        }
        Err(Errno::EMFILE)
    }

    pub fn lowest_free(&self) -> Result<i32, Errno> {
        for i in self.hint as usize..MAX_FDS {
            if !self.entries[i].used {
                return Ok(i as i32);
            }
        }
        for i in 0..self.hint as usize {
            if !self.entries[i].used {
                return Ok(i as i32);
            }
        }
        Err(Errno::EMFILE)
    }

    /// Install at a specific descriptor, replacing it.  The replaced entry is
    /// returned so the caller can drop its object reference.
    pub fn install_at(&mut self, fd: i32, entry: FdEntry) -> Result<Option<FdEntry>, Errno> {
        let i = Self::check_fd(fd)?;
        let old = self.entries[i];
        self.entries[i] = entry;
        if entry.used && i as u32 == self.hint {
            self.advance_hint();
        }
        Ok(if old.used { Some(old) } else { None })
    }

    /// Allocate the lowest free fd and install `entry`.
    pub fn install(&mut self, entry: FdEntry) -> Result<i32, Errno> {
        let fd = self.lowest_free()?;
        self.entries[fd as usize] = entry;
        self.advance_hint();
        Ok(fd)
    }

    fn advance_hint(&mut self) {
        let mut i = self.hint as usize;
        while i < MAX_FDS && self.entries[i].used {
            i += 1;
        }
        self.hint = if i >= MAX_FDS { 0 } else { i as u32 };
    }

    /// Close one descriptor, returning it so the object reference can be
    /// released.  Closing an unused descriptor is `-EBADF` (Linux does *not*
    /// silently succeed for a normal close).
    pub fn close(&mut self, fd: i32) -> Result<FdEntry, Errno> {
        let i = Self::check_fd(fd)?;
        let old = self.entries[i];
        if !old.used {
            return Err(Errno::EBADF);
        }
        self.entries[i] = FdEntry::empty();
        if (i as u32) < self.hint {
            self.hint = i as u32;
        }
        Ok(old)
    }

    /// `dup2`/`dup3`: duplicate `oldfd` onto `newfd`, replacing `newfd`.
    /// `newfd == oldfd` is a no-op success (as in Linux), and an unused
    /// `oldfd` is `-EBADF`.
    pub fn dup2(&mut self, oldfd: i32, newfd: i32, cloexec: bool) -> Result<Option<FdEntry>, Errno> {
        let old = *self.get(oldfd)?;
        let i = Self::check_fd(newfd)?;
        if oldfd == newfd {
            if cloexec {
                // dup3(old, old, ...) is EINVAL, not success.
                return Err(Errno::EINVAL);
            }
            return Ok(None);
        }
        let old_entry = self.entries[i];
        let mut new = old;
        if cloexec {
            new.fd_flags |= FD_CLOEXEC_BIT;
        } else {
            new.fd_flags &= !FD_CLOEXEC_BIT;
        }
        self.entries[i] = new;
        self.advance_hint();
        Ok(if old_entry.used {
            Some(old_entry)
        } else {
            None
        })
    }

    /// `dup`/`F_DUPFD`: duplicate onto the lowest free fd at or above `min`.
    pub fn dup_from(&mut self, oldfd: i32, min: i32, cloexec: bool) -> Result<i32, Errno> {
        let old = *self.get(oldfd)?;
        let newfd = self.lowest_free_from(min)?;
        let mut new = old;
        if cloexec {
            new.fd_flags |= FD_CLOEXEC_BIT;
        } else {
            new.fd_flags &= !FD_CLOEXEC_BIT;
        }
        self.entries[newfd as usize] = new;
        self.advance_hint();
        Ok(newfd)
    }

    /// Apply `FD_CLOEXEC` at `execve`: return the entries that were closed so
    /// the executor can release their object references.
    pub fn exec_close(&mut self) -> [(u32, FdEntry); MAX_FDS] {
        let mut out = [(0u32, FdEntry::empty()); MAX_FDS];
        for i in 0..MAX_FDS {
            if self.entries[i].used && self.entries[i].close_on_exec() {
                out[i] = (i as u32, self.entries[i]);
                self.entries[i] = FdEntry::empty();
            }
        }
        self.hint = 0;
        out
    }

    /// `close_range(first, last, flags)`; only `CLOSE_RANGE_UNSHARE` (2) and
    /// `CLOSE_RANGE_CLOEXEC` (4) exist, and this model implements the latter.
    pub fn close_range(&mut self, first: u32, last: u32, flags: u32) -> Result<(), Errno> {
        if first > last || last as usize >= MAX_FDS {
            return Err(Errno::EINVAL);
        }
        if flags & !(1 | 2 | 4) != 0 {
            return Err(Errno::EINVAL);
        }
        for i in first as usize..=last as usize {
            if flags & 4 != 0 {
                if self.entries[i].used {
                    self.entries[i].fd_flags |= FD_CLOEXEC_BIT;
                }
            } else {
                self.entries[i] = FdEntry::empty();
            }
        }
        self.hint = 0;
        Ok(())
    }

    pub fn count_used(&self) -> usize {
        self.entries.iter().filter(|e| e.used).count()
    }

    pub fn get_cloexec(&self, fd: i32) -> Result<bool, Errno> {
        Ok(self.get(fd)?.close_on_exec())
    }

    pub fn set_cloexec(&mut self, fd: i32, on: bool) -> Result<(), Errno> {
        let e = self.get_mut(fd)?;
        if on {
            e.fd_flags |= FD_CLOEXEC_BIT;
        } else {
            e.fd_flags &= !FD_CLOEXEC_BIT;
        }
        Ok(())
    }
}

/// `RLIMIT_NOFILE` is 1024 by default, but the model's 256 slots are enough
/// to prove the mechanics.  The integration should make `MAX_FDS` at least
/// 1024 or allocate the table dynamically.
pub const MODEL_NOFILE_LIMIT: u64 = MAX_FDS as u64;

/// A default table for a new Linux task: stdin/out/err are console objects.
pub fn standard_table() -> FdTable {
    let mut t = FdTable::new();
    t.entries[0] = FdEntry::new(KIND_CONSOLE_IN, 0, 0);
    t.entries[1] = FdEntry::new(KIND_CONSOLE_OUT, 1, 0);
    t.entries[2] = FdEntry::new(KIND_CONSOLE_OUT, 2, 0);
    t.hint = 3;
    t
}

/// Validate the `open` access mode.  Returns `(readable, writable)`.
pub fn open_access(flags: u32) -> Result<(bool, bool), Errno> {
    match flags & abi::O_ACCMODE {
        abi::O_RDONLY => Ok((true, false)),
        abi::O_WRONLY => Ok((false, true)),
        abi::O_RDWR => Ok((true, true)),
        _ => Err(Errno::EINVAL),
    }
}
