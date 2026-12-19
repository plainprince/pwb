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

use super::messages::NetworkMessage;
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

struct Waiting<T> {
    items: Vec<T>,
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
    fn hold(&mut self, key: K, item: T, now: Instant) -> bool {
        self.waiting
            .retain(|_, w| now.saturating_duration_since(w.challenged) < WAIT_TTL);
        if self.waiting.len() >= MAX_WAITING && !self.waiting.contains_key(&key) {
            let oldest = self.waiting.iter().min_by_key(|(_, w)| w.challenged);
            if let Some(oldest) = oldest.map(|(key, _)| *key) {
                self.waiting.remove(&oldest);
            }
        }
        let mut challenge = false;
        let waiting = self.waiting.entry(key).or_insert_with(|| {
            challenge = true;
            Waiting {
                items: Vec::new(),
                challenged: now,
            }
        });
        if waiting.items.len() < MAX_HELD_PER_ADDR {
            waiting.items.push(item);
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
        self.waiting.remove(&key).map_or_else(Vec::new, |w| w.items)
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
pub(crate) type HeldRequest = (OnionRequest, NetworkMessage);

/// Both gates of one engine.
pub(crate) struct ReturnProofs {
    local: PublicKey,
    peers: Gate<(PublicKey, SocketAddr), HeldKey>,
    hops: Gate<SocketAddr, HeldRequest>,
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
            hops: Gate::new(),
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
        let challenge = self.peers.hold((peer, addr), key, now);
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
        let challenge = self.hops.hold(from, request, now);
        Proof::Held(challenge.then(|| reply_nonce(&self.local, from)))
    }

    /// An echoed probe carrying [`reply_nonce`]: the requests it releases.
    pub(crate) fn echo(&mut self, from: SocketAddr, now: Instant) -> Vec<HeldRequest> {
        self.hops.prove(from, now)
    }
}
