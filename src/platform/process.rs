//! Safe wrappers around Unix process, process-group, signal, and flock calls.
//!
//! Keeping raw `libc` calls here enforces invariants (such as refusing `pgid <= 1`
//! before calling `kill(-pgid, sig)`) in one audited module.

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;

/// Validated Unix process group ID (`pgid > 1`).
///
/// Rejects `0` (caller's process group), `-1` (every process the user can
/// signal), and `1` (init/launchd) so negative-PID `kill(-pgid, sig)` calls
/// cannot accidentally broadcast a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessGroupId(i32);

impl ProcessGroupId {
    /// Wrap a raw process group ID if it is strictly greater than `1`.
    pub fn new(raw: i32) -> Option<Self> {
        (raw > 1).then_some(Self(raw))
    }

    /// Raw numeric process group ID.
    pub fn get(self) -> i32 {
        self.0
    }
}

/// True when `pid` refers to a live process (`kill(pid, 0)` succeeds or fails
/// with `EPERM`). Returns `false` for non-positive PIDs.
pub fn pid_exists(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: Signal 0 only probes existence and `pid > 0` targets a single process.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// True when any process in `pgid` may still exist (fail-closed: treats any
/// error other than `ESRCH` as alive).
pub fn process_group_exists(pgid: ProcessGroupId) -> bool {
    // SAFETY: Signal 0 only probes existence and `pgid > 1` targets one group.
    let rc = unsafe { libc::kill(-(pgid.get() as libc::pid_t), 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Send `signal` to a single positive PID.
pub fn signal_pid(pid: i32, signal: i32) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to signal non-positive pid {pid}"),
        ));
    }
    // SAFETY: `pid > 0` targets a single process.
    let rc = unsafe { libc::kill(pid as libc::pid_t, signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Send `signal` to every process in `pgid`.
pub fn signal_group(pgid: ProcessGroupId, signal: i32) -> io::Result<()> {
    // SAFETY: `ProcessGroupId` guarantees `pgid > 1`, so `-pgid` targets one group.
    let rc = unsafe { libc::kill(-(pgid.get() as libc::pid_t), signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Query the process group ID of `pid`.
pub fn pgid_of(pid: i32) -> Option<ProcessGroupId> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: `getpgid` has no memory-safety preconditions.
    let raw = unsafe { libc::getpgid(pid as libc::pid_t) };
    ProcessGroupId::new(raw)
}

/// Query the calling process's process group ID.
pub fn current_pgid() -> Option<ProcessGroupId> {
    // SAFETY: `getpgrp` has no preconditions and always succeeds.
    let raw = unsafe { libc::getpgrp() };
    ProcessGroupId::new(raw)
}

/// Real UID of the calling process.
pub fn current_uid() -> u32 {
    // SAFETY: `getuid` has no preconditions and always succeeds.
    unsafe { libc::getuid() }
}

/// Attempt a non-blocking exclusive `flock` on `file`.
///
/// Returns `Ok(true)` if the lock was acquired, `Ok(false)` if another holder
/// owns it (`EWOULDBLOCK`), and `Err` on other I/O errors.
pub fn try_flock_exclusive(file: &File) -> io::Result<bool> {
    // SAFETY: `file.as_raw_fd()` is valid for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Ok(false);
    }
    Err(err)
}

/// Detach the calling process into a new session (`setsid`).
///
/// Intended for use inside `CommandExt::pre_exec` (async-signal-safe).
pub fn detach_session() -> io::Result<()> {
    // SAFETY: `setsid` is async-signal-safe and takes no pointers.
    if unsafe { libc::setsid() } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_group_id_rejects_unsafe_values() {
        assert_eq!(ProcessGroupId::new(-1), None);
        assert_eq!(ProcessGroupId::new(0), None);
        assert_eq!(ProcessGroupId::new(1), None);
        assert_eq!(ProcessGroupId::new(2).map(ProcessGroupId::get), Some(2));
    }

    #[test]
    fn pid_exists_and_current_pgid_work_for_self() {
        let pid = std::process::id() as i32;
        assert!(pid_exists(pid));
        assert!(!pid_exists(0));
        assert!(!pid_exists(-1));
        assert_eq!(current_pgid(), pgid_of(pid));
    }

    #[test]
    fn signal_pid_rejects_non_positive() {
        assert_eq!(
            signal_pid(0, libc::SIGTERM).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            signal_pid(-42, libc::SIGTERM).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn try_flock_exclusive_detects_contention() {
        let file = tempfile::tempfile().unwrap();
        let other = file.try_clone().unwrap();
        assert!(try_flock_exclusive(&file).unwrap());
        // Duplicate fd referring to the same open file description shares the lock;
        // open a separate file description via a named path to test real contention.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.lock");
        let a = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let b = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(try_flock_exclusive(&a).unwrap());
        assert!(!try_flock_exclusive(&b).unwrap());
        drop(other);
        drop(a);
        assert!(try_flock_exclusive(&b).unwrap());
    }
}
