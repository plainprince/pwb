//! Who may ask this node to send hole-punch probes.
//!
//! A `PunchSignal` makes the receiver send signed datagrams to an address the
//! sender chose, so it is only honoured from a rendezvous this node chose:
//!
//! - the peer it just sent a `PunchRequest` to, for the target it named,
//!   within [`PUNCH_WINDOW`]; or
//! - a peer this node itself dialled (or a configured bootstrap peer). The
//!   *target* of a punch never asks anything, so it can only rely on having
//!   contacted the rendezvous on its own initiative.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::crypto::PublicKey;

/// How long an answer to our own `PunchRequest` is accepted.
pub(crate) const PUNCH_WINDOW: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct PunchTrust {
    /// `(rendezvous, target)` -> when the request stops being honoured.
    asked: HashMap<(PublicKey, PublicKey), Instant>,
    /// Peers this node dialled and that answered.
    dialled: HashSet<PublicKey>,
}

impl PunchTrust {
    pub(crate) fn asked(&mut self, rendezvous: PublicKey, target: PublicKey, now: Instant) {
        self.asked.retain(|_, until| *until > now);
        self.asked.insert((rendezvous, target), now + PUNCH_WINDOW);
    }

    pub(crate) fn dialled(&mut self, peer: PublicKey) {
        self.dialled.insert(peer);
    }

    pub(crate) fn has_dialled(&self, peer: &PublicKey) -> bool {
        self.dialled.contains(peer)
    }

    pub(crate) fn accepts(&self, sender: &PublicKey, from: &PublicKey, now: Instant) -> bool {
        self.dialled.contains(sender)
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
}
