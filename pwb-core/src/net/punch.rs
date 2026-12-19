//! Who may ask this node to send hole-punch probes.
//!
//! A `PunchSignal` makes the receiver send signed datagrams to an address the
//! sender chose, so it is only honoured from a rendezvous this node chose:
//!
//! - the peer it just sent a `PunchRequest` to, for the target it named,
//!   within [`PUNCH_WINDOW`]; or
//! - a configured bootstrap peer, or one the application named with
//!   `NodeEngine::trust_rendezvous`. The *target* of a punch never asks
//!   anything, so only these can reach it; having dialled a peer is not enough.
//!
//! Even a trusted rendezvous gets a limited number of probes.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use crate::crypto::PublicKey;

/// How long an answer to our own `PunchRequest` is accepted.
pub(crate) const PUNCH_WINDOW: Duration = Duration::from_secs(10);
/// Signals acted on within one [`PUNCH_WINDOW`]: toward one host, and in all.
const SIGNALS_PER_HOST: usize = 4;
const SIGNALS_TOTAL: usize = 32;

#[derive(Default)]
pub(crate) struct PunchTrust {
    /// `(rendezvous, target)` -> when the request stops being honoured.
    asked: HashMap<(PublicKey, PublicKey), Instant>,
    /// Rendezvous peers the application named.
    chosen: HashSet<PublicKey>,
    /// Recently honoured signals: where and when.
    probed: Vec<(IpAddr, Instant)>,
}

impl PunchTrust {
    pub(crate) fn asked(&mut self, rendezvous: PublicKey, target: PublicKey, now: Instant) {
        self.asked.retain(|_, until| *until > now);
        self.asked.insert((rendezvous, target), now + PUNCH_WINDOW);
    }

    pub(crate) fn choose(&mut self, peer: PublicKey) {
        self.chosen.insert(peer);
    }

    pub(crate) fn is_chosen(&self, peer: &PublicKey) -> bool {
        self.chosen.contains(peer)
    }

    pub(crate) fn allow_probe(&mut self, host: IpAddr, now: Instant) -> bool {
        self.probed
            .retain(|(_, at)| now.saturating_duration_since(*at) < PUNCH_WINDOW);
        let to_host = self.probed.iter().filter(|(ip, _)| *ip == host).count();
        if to_host >= SIGNALS_PER_HOST || self.probed.len() >= SIGNALS_TOTAL {
            return false;
        }
        self.probed.push((host, now));
        true
    }

    pub(crate) fn accepts(&self, sender: &PublicKey, from: &PublicKey, now: Instant) -> bool {
        self.chosen.contains(sender)
            || self
                .asked
                .get(&(*sender, *from))
                .is_some_and(|until| *until > now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Keypair;

    #[test]
    fn a_request_is_honoured_for_its_target_and_only_inside_the_window() {
        let [rendezvous, target, other] = [1, 2, 3].map(|_| Keypair::generate().public);
        let mut trust = PunchTrust::default();
        let now = Instant::now();
        assert!(!trust.accepts(&rendezvous, &target, now));
        trust.asked(rendezvous, target, now);
        assert!(trust.accepts(&rendezvous, &target, now));
        assert!(!trust.accepts(&rendezvous, &other, now));
        assert!(!trust.accepts(&other, &target, now));
        assert!(!trust.accepts(&rendezvous, &target, now + PUNCH_WINDOW));
    }

    #[test]
    fn probes_are_limited_per_host_and_in_total() {
        let mut trust = PunchTrust::default();
        let now = Instant::now();
        let host = |n: u8| IpAddr::from([192, 0, 2, n]);
        for _ in 0..SIGNALS_PER_HOST {
            assert!(trust.allow_probe(host(1), now));
        }
        assert!(!trust.allow_probe(host(1), now));
        for n in 0..(SIGNALS_TOTAL - SIGNALS_PER_HOST) as u8 {
            assert!(trust.allow_probe(host(n + 2), now));
        }
        assert!(!trust.allow_probe(host(200), now));
        assert!(trust.allow_probe(host(200), now + PUNCH_WINDOW));
    }
}
