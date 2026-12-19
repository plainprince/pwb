//! One-way, process-wide latch that forbids every direct network path.
//!
//! A private-mode binary calls [`forbid_direct`] before it opens anything.
//! From then on UDP binds, LAN discovery, STUN, the local-address probe, DNS
//! resolution and direct page or descriptor fetches refuse, so a code path
//! that was forgotten fails closed instead of revealing the node's address.
//!
//! Only binaries set the latch: a library that set it would disable direct
//! networking for every other engine in the process.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

static FORBIDDEN: AtomicBool = AtomicBool::new(false);

/// Forbid direct networking for the rest of this process. There is no undo.
pub fn forbid_direct() {
    FORBIDDEN.store(true, Ordering::SeqCst);
}

/// Whether [`forbid_direct`] has been called.
pub fn direct_forbidden() -> bool {
    FORBIDDEN.load(Ordering::SeqCst)
}

/// `Err(PermissionDenied)` naming `what` once direct networking is forbidden.
pub fn ensure_direct(what: &str) -> io::Result<()> {
    if direct_forbidden() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{what} is not allowed in private mode"),
        ));
    }
    Ok(())
}
