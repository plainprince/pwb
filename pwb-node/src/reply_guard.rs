//! Rate limiting and small-response limits for direct UDP replies.
//!
//! The envelope signature proves who signed a request, not that the source IP
//! is reachable. A spoofed request can otherwise make the node send a large
//! response to a victim. Replies to an unproven source are therefore limited
//! to a small response and per-source rate.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::Instant;

use pwb_core::net::NodeEngine;

/// Largest reply sent to a source that is not a known verified peer.
pub const SMALL_REPLY_LIMIT: usize = 4096;
/// Replies per source IP per second.
const REPLY_RATE: f64 = 16.0;
/// Burst of replies per source IP.
const REPLY_BURST: f64 = 32.0;
/// Maximum tracked source IPs.
const MAX_TRACKED_SOURCES: usize = 4096;

/// Per-source token bucket for direct replies.
pub struct ReplyGuard {
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
}

impl ReplyGuard {
    /// A fresh guard with empty buckets.
    pub fn new() -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Consume one reply token for `from`. Returns `false` when over quota.
    pub fn allow(&self, from: SocketAddr, now: Instant) -> bool {
        let source = from.ip();
        let mut buckets = self.buckets.lock().unwrap();
        if !buckets.contains_key(&source) && buckets.len() >= MAX_TRACKED_SOURCES {
            if let Some(oldest) = buckets
                .iter()
                .min_by_key(|(_, (_, last))| *last)
                .map(|(ip, _)| *ip)
            {
                buckets.remove(&oldest);
            }
        }
        let entry = buckets.entry(source).or_insert((REPLY_BURST, now));
        let elapsed = now.saturating_duration_since(entry.1).as_secs_f64();
        entry.0 = (entry.0 + elapsed * REPLY_RATE).min(REPLY_BURST);
        entry.1 = now;
        if entry.0 < 1.0 {
            return false;
        }
        entry.0 -= 1.0;
        true
    }

    /// Whether `from` belongs to a verified peer in the peer table.
    pub fn proven(engine: &NodeEngine, from: SocketAddr) -> bool {
        engine
            .peer_table()
            .lock()
            .unwrap()
            .values()
            .any(|peer| peer.address == from)
    }

    /// A reply of `len` bytes may go to `from` only when it is small enough or
    /// the source is a known verified peer.
    pub fn small_or_proven(engine: &NodeEngine, from: SocketAddr, len: usize) -> bool {
        len <= SMALL_REPLY_LIMIT || Self::proven(engine, from)
    }
}

impl Default for ReplyGuard {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn source(last_octet: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, last_octet], 9000))
    }

    #[test]
    fn burst_is_allowed_then_quota_denies() {
        let guard = ReplyGuard::new();
        let now = Instant::now();
        let from = source(1);
        for i in 0..REPLY_BURST as usize {
            assert!(guard.allow(from, now), "reply {i} inside burst");
        }
        assert!(!guard.allow(from, now));
        // Another source has its own bucket.
        assert!(guard.allow(source(2), now));
    }

    #[test]
    fn tokens_refill_over_time_up_to_the_burst_cap() {
        let guard = ReplyGuard::new();
        let start = Instant::now();
        let from = source(1);
        for _ in 0..REPLY_BURST as usize {
            assert!(guard.allow(from, start));
        }
        assert!(!guard.allow(from, start));
        // One second at REPLY_RATE refills enough for several replies.
        let later = start + Duration::from_secs(1);
        for _ in 0..REPLY_RATE as usize {
            assert!(guard.allow(from, later));
        }
        assert!(!guard.allow(from, later));
        // A long idle period refills only up to REPLY_BURST.
        let much_later = later + Duration::from_secs(3600);
        for _ in 0..REPLY_BURST as usize {
            assert!(guard.allow(from, much_later));
        }
        assert!(!guard.allow(from, much_later));
    }

    #[test]
    fn tracked_source_table_stays_bounded() {
        let guard = ReplyGuard::new();
        let now = Instant::now();
        for i in 0..MAX_TRACKED_SOURCES {
            let octets = (i as u32).to_be_bytes();
            let from = SocketAddr::from(([10, octets[1], octets[2], octets[3]], 9000));
            assert!(guard.allow(from, now));
        }
        // A new source evicts an old one instead of growing the table.
        assert!(guard.allow(SocketAddr::from(([10, 255, 255, 255], 9000)), now));
        assert!(guard.buckets.lock().unwrap().len() <= MAX_TRACKED_SOURCES);
    }
}
