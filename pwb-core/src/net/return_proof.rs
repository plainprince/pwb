//! Return routability: nothing is stored or sent in bulk for a UDP source
//! address until something sent there has come back.
//!
//! - An entry relay accepts a return key only from a peer that answered a
//!   `Ping` at that address.
//! - An exit delivers a request (and so can answer it) only once the hop that
//!   handed it over echoed a punch probe. Every engine with hole punching
//!   echoes probes, so older relays need no change. The echo proves a PlainWeb
//!   node listens there, not that it sent the request.
//!
//! Nonces are keyed hashes, so a flood that empties the waiting tables only
//! costs the honest sender a retry: the echo still verifies.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use rand::rngs::OsRng;
use rand::RngCore;

use crate::crypto::PublicKey;

use super::onion_transport::OnionRequest;

/// How long an address stays proven.
const PROVEN_TTL: Duration = Duration::from_secs(600);
/// How long work waits for its proof.
const WAIT_TTL: Duration = Duration::from_secs(5);
/// Least time between two challenges to one address.
const CHALLENGE_INTERVAL: Duration = Duration::from_millis(300);
const MAX_PROVEN: usize = 8192;
const MAX_WAITING: usize = 256;
const MAX_HELD_PER_ADDR: usize = 16;
/// Bytes of held work one address may pin, and in total. Requests can be up
/// to 48 KiB, so a count alone would let a flood of addresses pin hundreds of
/// megabytes.
const MAX_HELD_BYTES_PER_ADDR: usize = 512 * 1024;
const MAX_HELD_BYTES: usize = 8 * 1024 * 1024;
/// Foreign probe nonces echoed recently, so an older node cannot make two
/// engines echo one probe at each other forever.
const ECHO_TTL: Duration = Duration::from_secs(10);
const MAX_RECENT_ECHOES: usize = 1024;

struct Waiting<T> {
    items: Vec<(T, usize)>,
    bytes: usize,
    challenged: Instant,
}

/// Addresses proven reachable, and work waiting for that proof.
struct Gate<K, T> {
    proven: HashMap<K, Instant>,
    waiting: HashMap<K, Waiting<T>>,
}

impl<K: Eq + Hash + Copy, T> Gate<K, T> {
    fn new() -> Self {
        Self {
            proven: HashMap::new(),
            waiting: HashMap::new(),
        }
    }

    fn is_proven(&self, key: &K, now: Instant) -> bool {
        self.proven
            .get(key)
            .is_some_and(|at| now.saturating_duration_since(*at) < PROVEN_TTL)
    }

    /// Keep `item` until `key` is proven. Returns whether to challenge now.
    /// Work over the byte budget is dropped, never stored.
    fn hold(&mut self, key: K, item: T, size: usize, now: Instant) -> bool {
        self.waiting
            .retain(|_, w| now.saturating_duration_since(w.challenged) < WAIT_TTL);
        if self.waiting.len() >= MAX_WAITING && !self.waiting.contains_key(&key) {
            let oldest = self.waiting.iter().min_by_key(|(_, w)| w.challenged);
            if let Some(oldest) = oldest.map(|(key, _)| *key) {
                self.waiting.remove(&oldest);
            }
        }
        let total: usize = self.waiting.values().map(|w| w.bytes).sum();
        let mut challenge = false;
        let waiting = self.waiting.entry(key).or_insert_with(|| {
            challenge = true;
            Waiting {
                items: Vec::new(),
                bytes: 0,
                challenged: now,
            }
        });
        let fits = waiting.items.len() < MAX_HELD_PER_ADDR
            && waiting.bytes.saturating_add(size) <= MAX_HELD_BYTES_PER_ADDR
            && total.saturating_add(size) <= MAX_HELD_BYTES;
        if fits {
            waiting.items.push((item, size));
            waiting.bytes += size;
        }
        if now.saturating_duration_since(waiting.challenged) >= CHALLENGE_INTERVAL {
            waiting.challenged = now;
            challenge = true;
        }
        challenge
    }

    /// Mark `key` proven and release what was waiting for it.
    fn prove(&mut self, key: K, now: Instant) -> Vec<T> {
        if self.proven.len() >= MAX_PROVEN && !self.proven.contains_key(&key) {
            let oldest = self.proven.iter().min_by_key(|(_, at)| **at);
            if let Some(oldest) = oldest.map(|(key, _)| *key) {
                self.proven.remove(&oldest);
            }
        }
        self.proven.insert(key, now);
        self.waiting.remove(&key).map_or_else(Vec::new, |w| {
            w.items.into_iter().map(|(item, _)| item).collect()
        })
    }
}

/// This process's key for nonces, so it can recognise its own.
fn secret() -> &'static [u8; 32] {
    static SECRET: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    SECRET.get_or_init(|| {
        let mut secret = [0u8; 32];
        OsRng.fill_bytes(&mut secret);
        secret
    })
}

fn tag(domain: u8, data: &[u8]) -> u64 {
    let mut hasher = blake3::Hasher::new_keyed(secret());
    hasher.update(&[domain]);
    hasher.update(data);
    let mut out = [0u8; 8];
    out.copy_from_slice(&hasher.finalize().as_bytes()[..8]);
    u64::from_le_bytes(out)
}

/// A nonce only `local` recognises as its own.
fn own_nonce(local: &PublicKey, high: u32) -> u64 {
    let mut data = local.to_hex().into_bytes();
    data.extend_from_slice(&high.to_le_bytes());
    u64::from(high) << 32 | (tag(0, &data) & 0xffff_ffff)
}

/// A nonce for a punch probe this process originates.
pub(crate) fn punch_nonce(local: &PublicKey) -> u64 {
    own_nonce(local, rand::random())
}

/// Whether this process originated `nonce`. Such a probe is an echo and is
/// never answered: two engines would otherwise echo each other without end.
pub(crate) fn is_own_nonce(local: &PublicKey, nonce: u64) -> bool {
    own_nonce(local, (nonce >> 32) as u32) == nonce
}

/// The probe nonce that challenges `addr`.
pub(crate) fn reply_nonce(local: &PublicKey, addr: SocketAddr) -> u64 {
    own_nonce(local, tag(1, addr.to_string().as_bytes()) as u32)
}

/// The `Ping` nonce that challenges `peer` at `addr`.
fn peer_nonce(local: &PublicKey, peer: &PublicKey, addr: SocketAddr) -> u64 {
    let mut data = local.to_hex().into_bytes();
    data.extend_from_slice(peer.to_hex().as_bytes());
    data.extend_from_slice(addr.to_string().as_bytes());
    tag(2, &data)
}

/// A return key and its requested lifetime in seconds.
type HeldKey = ([u8; 32], u16);

/// A request held back until its previous hop is proven.
pub(crate) type HeldRequest = OnionRequest;

/// Both gates of one engine.
pub(crate) struct ReturnProofs {
    local: PublicKey,
    peers: Gate<(PublicKey, SocketAddr), HeldKey>,
    /// Last challenge `Ping` sent to an address, whatever the signer, so a
    /// rotation of free keys cannot remove the per-address spacing.
    peer_challenges: HashMap<SocketAddr, Instant>,
    hops: Gate<SocketAddr, HeldRequest>,
    /// Nonces echoed as another engine's challenge, with when.
    recent_echoes: Vec<(u64, Instant)>,
}

/// What to do with work from an address.
pub(crate) enum Proof<T> {
    Proven(T),
    /// Held; send a challenge carrying this nonce if it is `Some`.
    Held(Option<u64>),
}

impl ReturnProofs {
    pub(crate) fn new(local: PublicKey) -> Self {
        Self {
            local,
            peers: Gate::new(),
            peer_challenges: HashMap::new(),
            hops: Gate::new(),
            recent_echoes: Vec::new(),
        }
    }

    pub(crate) fn return_key(
        &mut self,
        peer: PublicKey,
        addr: SocketAddr,
        key: HeldKey,
        now: Instant,
    ) -> Proof<HeldKey> {
        if self.peers.is_proven(&(peer, addr), now) {
            return Proof::Proven(key);
        }
        let mut challenge = self
            .peers
            .hold((peer, addr), key, std::mem::size_of::<HeldKey>(), now);
        if challenge {
            let recent = self
                .peer_challenges
                .get(&addr)
                .is_some_and(|at| now.saturating_duration_since(*at) < CHALLENGE_INTERVAL);
            if recent {
                challenge = false;
            } else {
                self.peer_challenges.insert(addr, now);
            }
        }
        Proof::Held(challenge.then(|| peer_nonce(&self.local, &peer, addr)))
    }

    /// A `Pong`: the return keys it releases.
    pub(crate) fn pong(
        &mut self,
        peer: PublicKey,
        addr: SocketAddr,
        nonce: u64,
        now: Instant,
    ) -> Vec<HeldKey> {
        if nonce != peer_nonce(&self.local, &peer, addr) {
            return Vec::new();
        }
        self.peers.prove((peer, addr), now)
    }

    pub(crate) fn request(
        &mut self,
        from: SocketAddr,
        request: HeldRequest,
        now: Instant,
    ) -> Proof<HeldRequest> {
        if self.hops.is_proven(&from, now) {
            return Proof::Proven(request);
        }
        let size = serde_json::to_vec(&request.message).map_or(usize::MAX, |bytes| bytes.len());
        let challenge = self.hops.hold(from, request, size, now);
        Proof::Held(challenge.then(|| reply_nonce(&self.local, from)))
    }

    /// An echoed probe carrying [`reply_nonce`]: the requests it releases.
    pub(crate) fn echo(&mut self, from: SocketAddr, now: Instant) -> Vec<HeldRequest> {
        self.hops.prove(from, now)
    }

    /// Whether a probe from another engine with `nonce` should be echoed now.
    /// The same nonce from the same time is echoed once, so an older node that
    /// echoes it back cannot start an endless exchange.
    pub(crate) fn echo_foreign(&mut self, nonce: u64, now: Instant) -> bool {
        self.recent_echoes
            .retain(|(_, at)| now.saturating_duration_since(*at) < ECHO_TTL);
        if self.recent_echoes.iter().any(|(seen, _)| *seen == nonce) {
            return false;
        }
        if self.recent_echoes.len() >= MAX_RECENT_ECHOES {
            self.recent_echoes.remove(0);
        }
        self.recent_echoes.push((nonce, now));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Keypair;

    fn addr(last: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, last], 9000))
    }

    #[test]
    fn held_work_has_a_per_address_byte_budget() {
        let mut gate: Gate<SocketAddr, u32> = Gate::new();
        let now = Instant::now();
        let size = MAX_HELD_BYTES_PER_ADDR / 4;
        for item in 0..MAX_HELD_PER_ADDR as u32 {
            gate.hold(addr(1), item, size, now);
        }
        let waiting = &gate.waiting[&addr(1)];
        assert_eq!(waiting.items.len(), 4);
        assert_eq!(waiting.bytes, MAX_HELD_BYTES_PER_ADDR);
        // A single item larger than the per-address budget is not stored.
        gate.hold(addr(2), 0, MAX_HELD_BYTES_PER_ADDR + 1, now);
        assert!(gate.waiting[&addr(2)].items.is_empty());
    }

    #[test]
    fn held_work_has_a_total_byte_budget() {
        let mut gate: Gate<SocketAddr, u32> = Gate::new();
        let now = Instant::now();
        let size = MAX_HELD_BYTES_PER_ADDR / 4;
        for n in 0..80u8 {
            gate.hold(addr(n), 0, size, now);
        }
        let total: usize = gate.waiting.values().map(|w| w.bytes).sum();
        let stored: usize = gate.waiting.values().map(|w| w.items.len()).sum();
        assert!(total <= MAX_HELD_BYTES, "{total}");
        assert_eq!(stored, MAX_HELD_BYTES / size);
    }

    #[test]
    fn foreign_probe_nonces_are_echoed_once() {
        let mut proofs = ReturnProofs::new(Keypair::generate().public);
        let now = Instant::now();
        assert!(proofs.echo_foreign(42, now));
        assert!(!proofs.echo_foreign(42, now + Duration::from_secs(1)));
        assert!(proofs.echo_foreign(43, now + Duration::from_secs(1)));
        assert!(proofs.echo_foreign(42, now + ECHO_TTL + Duration::from_secs(1)));
    }

    #[test]
    fn a_second_signer_does_not_reset_the_ping_spacing() {
        let mut proofs = ReturnProofs::new(Keypair::generate().public);
        let now = Instant::now();
        let key = ([7u8; 32], 60);
        let first = proofs.return_key(Keypair::generate().public, addr(1), key, now);
        assert!(matches!(first, Proof::Held(Some(_))));
        let other = proofs.return_key(
            Keypair::generate().public,
            addr(1),
            ([8u8; 32], 60),
            now + Duration::from_millis(10),
        );
        assert!(matches!(other, Proof::Held(None)));
        let later = proofs.return_key(
            Keypair::generate().public,
            addr(2),
            key,
            now + Duration::from_millis(10),
        );
        assert!(matches!(later, Proof::Held(Some(_))));
    }
}
