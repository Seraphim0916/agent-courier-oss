//! OS calls that rustix does not wrap on every platform this crate supports.
//!
//! macOS `LOCAL_PEERPID` has no safe rustix binding. Linux peer credentials use
//! `rustix::net::sockopt::socket_peercred`. This module is the only place in
//! `courier-core` that uses `unsafe`.

#![allow(unsafe_code)]

#[cfg(target_os = "macos")]
pub fn unix_peer_pid(fd: std::os::unix::io::RawFd) -> Option<i32> {
    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERPID: libc::c_int = 0x002;
    let mut peer_pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `fd` is a live Unix socket; the kernel writes one pid_t into `peer_pid`.
    let rc = unsafe {
        libc::getsockopt(fd, SOL_LOCAL, LOCAL_PEERPID, (&mut peer_pid as *mut libc::pid_t).cast(), &mut len)
    };
    if rc != 0 || peer_pid <= 1 {
        None
    } else {
        Some(peer_pid)
    }
}

#[cfg(target_os = "linux")]
pub fn unix_peer_pid(fd: impl std::os::fd::AsFd) -> Option<i32> {
    let cred = rustix::net::sockopt::socket_peercred(fd).ok()?;
    let pid = cred.pid.as_raw_nonzero().get();
    if pid <= 1 {
        None
    } else {
        Some(pid)
    }
}
