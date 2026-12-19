//! One-time return keys.
//!
//! A reply travels back along a return path whose last hop names its
//! destination, and the exit reads that whole path. Naming the requester's
//! long-term onion key there would tell the exit who is asking, so every
//! request names a fresh X25519 key instead:
//!
//! 1. The requester generates a keypair and sends the public half to its entry
//!    relay in a sealed `ReturnKeyRegister`.
//! 2. The entry records `key -> requester address` ([`ReturnRegistry`]) and
//!    answers `ReturnKeyAck`.
//! 3. Reply cells reach the entry naming the one-time key; it forwards them to
//!    the requester, which peels them with the matching secret
//!    ([`ReturnKeys`]).
//!
//! Exit and middle relays see an ordinary return path and need no change.
//! Without an acknowledgement no request is sent.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::crypto::{DhKeypair, DhPublicKey, PublicKey};

use super::messages::NetworkMessage;
use super::onion_transport::OnionAssembly;

/// Longest a relay keeps a registration, whatever the requester asked for.
pub(crate) const MAX_RETURN_KEY_TTL: Duration = Duration::from_secs(60);
/// Registrations one peer may hold; its own oldest is dropped beyond this.
pub(crate) const MAX_RETURN_KEYS_PER_PEER: usize = 256;
/// Registrations one source (IPv4 address or IPv6 /64) may hold, however many
/// identities it uses; its own oldest is dropped beyond this.
pub(crate) const MAX_RETURN_KEYS_PER_SOURCE: usize = 256;
/// Registrations a relay holds in total. A full table gives up the oldest key
/// of the source holding the most, so new requesters are never locked out.
pub(crate) const MAX_RETURN_KEYS: usize = 4096;

struct Registration {
    owner: PublicKey,
    addr: SocketAddr,
    created: Instant,
    expires: Instant,
}

/// Relay side: where cells naming a registered one-time key are forwarded.
pub(crate) struct ReturnRegistry {
    entries: HashMap<[u8; 32], Registration>,
    per_peer: usize,
    per_source: usize,
    total: usize,
}

/// What registrations are counted against: the host, not the identity, since
/// identities are free. An IPv6 host usually holds a whole /64.
fn source_of(addr: SocketAddr) -> IpAddr {
    match addr.ip() {
        IpAddr::V6(ip) => {
            let mut octets = ip.octets();
            octets[8..].fill(0);
            IpAddr::V6(octets.into())
        }
        ip => ip,
    }
}

impl Default for ReturnRegistry {
    fn default() -> Self {
        Self::new(
            MAX_RETURN_KEYS_PER_PEER,
            MAX_RETURN_KEYS_PER_SOURCE,
            MAX_RETURN_KEYS,
        )
    }
}

impl ReturnRegistry {
    fn new(per_peer: usize, per_source: usize, total: usize) -> Self {
        Self {
            entries: HashMap::new(),
            per_peer,
            per_source,
            total,
        }
    }

    /// Record (or refresh) `key` for the authenticated peer `owner`, last seen
    /// at `addr`. Returns `false` when the registration is refused.
    pub(crate) fn register(
        &mut self,
        owner: PublicKey,
        addr: SocketAddr,
        key: [u8; 32],
        ttl: Duration,
        now: Instant,
    ) -> bool {
        self.entries.retain(|_, entry| entry.expires > now);
        match self.entries.get(&key) {
            // A key belongs to whoever registered it first.
            Some(entry) if entry.owner != owner => return false,
            Some(_) => {}
            None => {
                if self.entries.values().filter(|e| e.owner == owner).count() >= self.per_peer {
                    self.drop_oldest(|e| e.owner == owner);
                }
                let source = source_of(addr);
                let from_source = |e: &Registration| source_of(e.addr) == source;
                if self.entries.values().filter(|e| from_source(e)).count() >= self.per_source {
                    self.drop_oldest(from_source);
                }
                if self.entries.len() >= self.total {
                    let mut held: HashMap<IpAddr, usize> = HashMap::new();
                    for entry in self.entries.values() {
                        *held.entry(source_of(entry.addr)).or_default() += 1;
                    }
                    let most = held.values().copied().max().unwrap_or(0);
                    self.drop_oldest(|e| held.get(&source_of(e.addr)) == Some(&most));
                }
            }
        }
        self.entries.insert(
            key,
            Registration {
                owner,
                addr,
                created: now,
                expires: now + ttl.min(MAX_RETURN_KEY_TTL),
            },
        );
        true
    }

    fn drop_oldest(&mut self, matches: impl Fn(&Registration) -> bool) {
        let oldest = self
            .entries
            .iter()
            .filter(|(_, e)| matches(e))
            .min_by_key(|(_, e)| e.created)
            .map(|(key, _)| *key);
        if let Some(oldest) = oldest {
            self.entries.remove(&oldest);
        }
    }

    /// The address registered for `key`, unless the registration expired.
    pub(crate) fn lookup(&self, key: &DhPublicKey, now: Instant) -> Option<SocketAddr> {
        self.entries
            .get(&key.0)
            .filter(|entry| entry.expires > now)
            .map(|entry| entry.addr)
    }
}

/// How long a relay counts as a recent exit.
const EXIT_MEMORY: Duration = Duration::from_secs(60);
/// How long one entry relay keeps being reused.
const GUARD_LIFETIME: Duration = Duration::from_secs(600);

/// Requester side: which relay learns who is asking.
///
/// The entry relay is told this node's identity when a key is registered with
/// it. If the same relay is the exit of another request a moment later, it can
/// match the two by timing. So one entry is reused, and relays recently (or
/// about to be) used as exits are not entries while another relay is left.
#[derive(Default)]
pub(crate) struct EntryPolicy {
    exits: HashMap<DhPublicKey, Instant>,
    guard: Option<(DhPublicKey, Instant)>,
}

impl EntryPolicy {
    pub(crate) fn exit(&mut self, relay: DhPublicKey, now: Instant) {
        self.exits.retain(|_, until| *until > now);
        self.exits.insert(relay, now + EXIT_MEMORY);
    }

    pub(crate) fn is_exit(&self, relay: &DhPublicKey, now: Instant) -> bool {
        self.exits.get(relay).is_some_and(|until| *until > now)
    }

    pub(crate) fn failed(&mut self, relay: &DhPublicKey) {
        if self.guard.is_some_and(|(guard, _)| guard == *relay) {
            self.guard = None;
        }
    }

    /// `path` with the entry replaced. `relays` are the usable ones, best
    /// first. The exit stays where it is.
    pub(crate) fn apply(
        &mut self,
        path: &[DhPublicKey],
        relays: &[DhPublicKey],
        now: Instant,
    ) -> Vec<DhPublicKey> {
        let mut path = path.to_vec();
        let Some(exit) = path.last().copied() else {
            return path;
        };
        let usable = |relay: &DhPublicKey| *relay != exit && !self.is_exit(relay, now);
        let guard = self
            .guard
            .filter(|(relay, until)| *until > now && usable(relay) && relays.contains(relay))
            .map(|(relay, _)| relay);
        let entry = guard.or_else(|| {
            Some(path[0])
                .filter(usable)
                .or_else(|| relays.iter().copied().find(usable))
        });
        let Some(entry) = entry else {
            return path;
        };
        match path.iter().position(|hop| *hop == entry) {
            Some(index) => path.swap(0, index),
            None => path[0] = entry,
        }
        if guard.is_none() {
            self.guard = Some((entry, now + GUARD_LIFETIME));
        }
        path
    }
}

/// Requester side: one outstanding one-time key.
pub(crate) struct PendingReturn {
    pub(crate) keypair: DhKeypair,
    pub(crate) request_id: [u8; 16],
    /// The relay the key is registered with; replies must arrive from it.
    pub(crate) entry: PublicKey,
    /// Whether the request was signed with this node's identity, so the exit
    /// already knows who is asking and may seal its answer to that identity.
    pub(crate) identified: bool,
    /// Per key, so fragments sent to different keys never combine: otherwise
    /// an exit could test whether two requests share a requester.
    pub(crate) assembly: OnionAssembly,
    pub(crate) waiter: mpsc::Sender<NetworkMessage>,
}

/// Requester side: outstanding keys and registrations awaiting an ack.
#[derive(Default)]
pub(crate) struct ReturnKeys {
    pub(crate) pending: HashMap<[u8; 32], PendingReturn>,
    /// Keyed by `(entry relay, one-time key)`, so only that relay can answer.
    pub(crate) acks: HashMap<(PublicKey, [u8; 32]), mpsc::Sender<bool>>,
}

impl ReturnKeys {
    /// Drop every key and ack wait belonging to one request.
    pub(crate) fn forget(&mut self, request_id: &[u8; 16]) {
        let pending = &mut self.pending;
        self.acks.retain(|(_, key), _| {
            pending
                .get(key)
                .is_some_and(|entry| entry.request_id != *request_id)
        });
        pending.retain(|_, entry| entry.request_id != *request_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Keypair;

    fn addr() -> SocketAddr {
        "127.0.0.1:4001".parse().unwrap()
    }

    #[test]
    fn registrations_expire_and_the_requested_lifetime_is_capped() {
        let mut registry = ReturnRegistry::default();
        let owner = Keypair::generate().public;
        let now = Instant::now();
        assert!(registry.register(owner, addr(), [1; 32], Duration::from_secs(5), now));
        assert!(registry.register(owner, addr(), [2; 32], Duration::from_secs(9999), now));
        let key = DhPublicKey([1; 32]);
        assert_eq!(registry.lookup(&key, now), Some(addr()));
        assert_eq!(registry.lookup(&key, now + Duration::from_secs(5)), None);
        let long = DhPublicKey([2; 32]);
        assert_eq!(registry.lookup(&long, now + MAX_RETURN_KEY_TTL), None);
    }

    #[test]
    fn one_peer_only_evicts_its_own_keys_and_the_total_is_capped() {
        let mut registry = ReturnRegistry::new(2, 8, 3);
        let [greedy, other, late] = [1, 2, 3].map(|_| Keypair::generate().public);
        let now = Instant::now();
        let ttl = Duration::from_secs(30);
        assert!(registry.register(other, addr(), [9; 32], ttl, now));
        for key in 0..5u8 {
            let at = now + Duration::from_millis(u64::from(key));
            assert!(registry.register(greedy, addr(), [key; 32], ttl, at));
        }
        assert_eq!(registry.entries.len(), 3);
        assert_eq!(registry.lookup(&DhPublicKey([0; 32]), now), None);
        assert!(registry.lookup(&DhPublicKey([4; 32]), now).is_some());
        assert!(registry.lookup(&DhPublicKey([9; 32]), now).is_some());
        // A registered key cannot be taken over by another peer.
        assert!(!registry.register(late, addr(), [9; 32], ttl, now));
        // Refreshing a held key still works when full.
        assert!(registry.register(other, addr(), [9; 32], ttl, now));
    }

    #[test]
    fn many_identities_on_one_host_cannot_lock_others_out() {
        let mut registry = ReturnRegistry::new(2, 3, 4);
        let now = Instant::now();
        let ttl = Duration::from_secs(30);
        let flood: SocketAddr = "192.0.2.1:1".parse().unwrap();
        let quiet: SocketAddr = "192.0.2.2:1".parse().unwrap();
        let held = Keypair::generate().public;
        assert!(registry.register(held, quiet, [200; 32], ttl, now));
        for key in 0..20u8 {
            let at = now + Duration::from_millis(u64::from(key) + 1);
            let owner = Keypair::generate().public;
            assert!(registry.register(owner, flood, [key; 32], ttl, at));
        }
        assert_eq!(registry.entries.len(), 4, "one host holds only its share");
        // The table is full: a newcomer still gets in, at the expense of the
        // host holding the most.
        let third: SocketAddr = "192.0.2.3:1".parse().unwrap();
        let later = now + Duration::from_secs(1);
        assert!(registry.register(Keypair::generate().public, third, [201; 32], ttl, later));
        assert_eq!(registry.entries.len(), 4);
        assert!(registry.lookup(&DhPublicKey([200; 32]), later).is_some());
        assert!(registry.lookup(&DhPublicKey([201; 32]), later).is_some());
    }
}
