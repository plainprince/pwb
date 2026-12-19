//! Onion path selection for private browser/node operations.
//!
//! Paths are built only from *directly dialable* peers in the engine's peer
//! table, because every hop must be addressed individually. Selection is
//! randomized with a cryptographic RNG and rejects duplicate hops. A caller
//! that must reach a specific exit (for example the shard node responsible for
//! a search term) can pin the last hop; the entry and middle hops are still
//! random.
//!
//! This module deliberately does not implement guard nodes or a persisted guard
//! set yet. Random entry selection is weaker against a global passive adversary,
//! but it removes the old deterministic "first three peers by node id" choice,
//! which let any peer predict every circuit.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use pwb_core::crypto::{DhPublicKey, PublicKey};
use pwb_core::dht::NodeId;
use pwb_core::net::{BootstrapPeer, NodeEngine};
use rand::seq::SliceRandom;
use rand::Rng;
use tokio::task::JoinSet;

/// How a browser or node performs a remote lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyMode {
    /// Route requests through three-hop onion circuits. The default for the
    /// browser; never silently falls back to direct traffic.
    Onion,
    /// Use the ordinary authenticated transport. Faster, but peers see the
    /// requester's address.
    Direct,
    /// Private mode: every request goes through a gateway (normally over Tor)
    /// on a private engine. Use the direct code paths, not the onion ones: the
    /// gateway does the swarm lookup on this node's behalf and sees what is
    /// asked for, linked to the private key.
    Gateway,
}

/// Minimum hops accepted by the onion layer.
pub const MIN_ONION_HOPS: usize = 3;
/// Maximum hops accepted by the onion layer.
pub const MAX_ONION_HOPS: usize = 6;
/// How long a one-shot private lookup waits for enough direct peers.
pub const PRIVATE_PEER_WAIT: Duration = Duration::from_secs(5);
/// Timeout for one extra bootstrap dial while filling the peer table.
const PEER_DIAL_TIMEOUT: Duration = Duration::from_millis(1500);
/// How often the waiter re-reads the peer table.
const PEER_WAIT_POLL: Duration = Duration::from_millis(25);
/// Peer count at which an extra hop is affordable (distinct relays +).
const HOPS4_MIN_PEERS: usize = 10;
/// Peer count at which five hops become affordable.
const HOPS5_MIN_PEERS: usize = 20;
/// Mean RTT above which extra hops are skipped (latency already high).
const HOPS_EXTRA_MAX_RTT_MS: f64 = 400.0;
/// Failure rate above which extra hops are skipped (swarm already lossy).
const HOPS_EXTRA_MAX_FAIL: f64 = 0.25;

/// Why a private path could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivacyError {
    /// The requested hop count is outside the onion protocol's range.
    BadHopCount(usize),
    /// Fewer direct peers are available than the path needs.
    NotEnoughPeers { needed: usize, available: usize },
    /// A bounded wait for direct peers ended before the path could be built.
    NotEnoughPeersAfterWait {
        needed: usize,
        available: usize,
        waited: Duration,
    },
    /// A pinned exit is not a direct peer.
    ExitNotConnected(String),
    /// A peer key could not be converted into an onion key.
    InvalidRelayKey(String),
    /// Every circuit was built but no exit produced a usable answer.
    RequestFailed(String),
}

impl std::fmt::Display for PrivacyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrivacyError::BadHopCount(hops) => write!(
                f,
                "onion paths need {MIN_ONION_HOPS}..={MAX_ONION_HOPS} hops, got {hops}"
            ),
            PrivacyError::NotEnoughPeers { needed, available } => write!(
                f,
                "private routing needs {needed} direct peers, have {available}"
            ),
            PrivacyError::NotEnoughPeersAfterWait {
                needed,
                available,
                waited,
            } => write!(
                f,
                "private routing needs {needed} direct peers, have {available} after waiting {:.1}s",
                waited.as_secs_f64()
            ),
            PrivacyError::ExitNotConnected(key) => {
                write!(f, "requested onion exit {key} is not a direct peer")
            }
            PrivacyError::InvalidRelayKey(key) => {
                write!(f, "peer {key} does not have a valid onion key")
            }
            PrivacyError::RequestFailed(detail) => {
                write!(f, "private request failed: {detail}")
            }
        }
    }
}

impl std::error::Error for PrivacyError {}

/// Make sure the engine knows enough direct peers to build a private path.
///
/// [`NodeEngine::connect_bootstrap_verified`] joins through one seed on
/// purpose: a long-running node learns the rest of the swarm from
/// `PeerExchange` gossip. A one-shot `--private-search` process asks for a
/// circuit before that gossip round arrives, so when the table is short this
/// dials every configured bootstrap peer that is not known yet, in parallel,
/// then waits up to `wait` for [`recommended_hops`] direct peers. A failed
/// dial is removed from the table again, so `available` counts only peers that
/// answered a liveness probe. A peer learned from `PeerExchange` during the
/// wait also counts.
///
/// Returns the direct-peer count when the swarm is large enough, or
/// [`PrivacyError::NotEnoughPeersAfterWait`] with the count it reached and how
/// long it waited.
pub async fn ensure_direct_peers(
    engine: &NodeEngine,
    bootstrap: &[BootstrapPeer],
    wait: Duration,
) -> Result<usize, PrivacyError> {
    let needed = recommended_hops(engine);
    let mut available = direct_peers(engine).len();
    if available >= needed {
        return Ok(available);
    }

    let started = Instant::now();
    let local = engine.public_key();
    let known: HashSet<PublicKey> = engine
        .peer_table()
        .lock()
        .unwrap()
        .keys()
        .copied()
        .collect();
    let mut dials = JoinSet::new();
    for peer in bootstrap {
        if peer.public_key == local || known.contains(&peer.public_key) {
            continue;
        }
        let engine = engine.clone();
        let address = peer.address;
        let public_key = peer.public_key;
        dials.spawn(async move {
            let joined = engine
                .dial(address, public_key, PEER_DIAL_TIMEOUT)
                .await
                .is_ok();
            if !joined {
                engine.remove_peer(&public_key);
            }
            joined
        });
    }
    while dials.join_next().await.is_some() {}

    loop {
        available = direct_peers(engine).len();
        if available >= needed {
            return Ok(available);
        }
        let waited = started.elapsed();
        if waited >= wait {
            return Err(PrivacyError::NotEnoughPeersAfterWait {
                needed,
                available,
                waited,
            });
        }
        tokio::time::sleep(PEER_WAIT_POLL.min(wait - waited)).await;
    }
}

/// Every direct peer in the live peer table, excluding this node.
pub fn direct_peers(engine: &NodeEngine) -> Vec<PublicKey> {
    let local = engine.public_key();
    engine
        .peer_table()
        .lock()
        .unwrap()
        .keys()
        .copied()
        .filter(|key| *key != local)
        .collect()
}

/// Build a random circuit of `hops` distinct direct peers.
///
/// When `exit` is set it must be a direct peer and becomes the last hop; the
/// remaining hops are chosen randomly from the other peers. When it is `None`,
/// every hop (including the exit) is random.
pub fn select_path(
    engine: &NodeEngine,
    exit: Option<PublicKey>,
    hops: usize,
) -> Result<Vec<DhPublicKey>, PrivacyError> {
    if !(MIN_ONION_HOPS..=MAX_ONION_HOPS).contains(&hops) {
        return Err(PrivacyError::BadHopCount(hops));
    }

    let peers = direct_peers(engine);
    let mut rng = rand::thread_rng();
    select_path_with(engine, &peers, exit, hops, &mut rng)
}

/// Recommended circuit length for this swarm right now.
///
/// Static 3-hop circuits are the safe default (Tor's choice): every extra hop
/// adds latency, bandwidth (each hop forwards every cell), and failure
/// surface — a 5-hop circuit through a lossy swarm fails far more often than
/// a 3-hop one. So this only adds hops when the swarm can afford them: enough
/// distinct peers, low mean RTT, and low failure rate. Small, slow, or lossy
/// swarms stay at 3; healthy medium swarms use 4, large healthy swarms use 5.
/// Six is never automatic (reserved for a manual high-privacy request).
///
/// Yes, dynamic hops make sense — but only upward from 3 and only when
/// measured health allows it. The length is not randomized per request
/// (`randomize_path` is only used for cover traffic), and the exit can read it
/// from the return path.
pub fn recommended_hops(engine: &NodeEngine) -> usize {
    let direct = direct_peers(engine).len();
    if direct < HOPS4_MIN_PEERS {
        return MIN_ONION_HOPS;
    }
    let (_, avg_rtt_ms, fail_rate) = engine.reliability_summary();
    if avg_rtt_ms > HOPS_EXTRA_MAX_RTT_MS || fail_rate > HOPS_EXTRA_MAX_FAIL {
        return MIN_ONION_HOPS;
    }
    if direct >= HOPS5_MIN_PEERS && avg_rtt_ms < 150.0 && fail_rate < 0.1 {
        return 5;
    }
    4
}

/// Reliability-aware path with a dynamic hop count.
///
/// Like [`select_path`] with `hops = recommended_hops()`, but the entry and
/// middle relays prefer high-score peers (RTT / loss ranked, cooldown
/// avoided) while still shuffling within a top pool so circuits are not
/// predictable. A pinned `exit` stays last; the remaining hops are drawn
/// from the healthiest spares. Falls back to plain random selection when no
/// reliability data exists yet (fresh swarm ranks all peers equally).
pub fn select_path_dynamic(
    engine: &NodeEngine,
    exit: Option<PublicKey>,
) -> Result<Vec<DhPublicKey>, PrivacyError> {
    let hops = recommended_hops(engine);
    select_path_scored(engine, exit, hops)
}

/// Reliability-aware core: rank direct peers by health, keep a top pool of
/// `hops * 2` (so choice is not deterministic), shuffle the pool, then take
/// `hops` (with `exit` pinned last when set).
///
/// Peers in failure cooldown are ranked last rather than dropped when the
/// healthy set cannot fill the circuit or does not contain the pinned exit, so
/// a few slow circuits never make a connected swarm unreachable.
pub fn select_path_scored(
    engine: &NodeEngine,
    exit: Option<PublicKey>,
    hops: usize,
) -> Result<Vec<DhPublicKey>, PrivacyError> {
    if !(MIN_ONION_HOPS..=MAX_ONION_HOPS).contains(&hops) {
        return Err(PrivacyError::BadHopCount(hops));
    }
    let mut rng = rand::thread_rng();
    let ranked = engine.ranked_direct_keys();
    let exit_ranked = match exit {
        Some(exit) => ranked.contains(&exit),
        None => true,
    };
    // A cooldown is a routing preference, not a disconnection. It must not make
    // a connected swarm look too small for a circuit, and it must not hide the
    // exit a fetch already chose: a holder does not stop holding a bundle
    // because it recently missed an unrelated circuit. Fall back to the full
    // direct set, which ranks cooling-down peers last, in both cases.
    let ranked = if ranked.len() >= hops && exit_ranked {
        ranked
    } else {
        engine.ranked_direct_keys_including_avoided()
    };
    if ranked.len() < hops {
        return Err(PrivacyError::NotEnoughPeers {
            needed: hops,
            available: ranked.len(),
        });
    }
    select_path_scored_with(engine, &ranked, exit, hops, &mut rng)
}

/// Testable core of [`select_path_scored`]: `ranked` is best-first.
fn select_path_scored_with<R: Rng + ?Sized>(
    engine: &NodeEngine,
    ranked: &[PublicKey],
    exit: Option<PublicKey>,
    hops: usize,
    rng: &mut R,
) -> Result<Vec<DhPublicKey>, PrivacyError> {
    if !(MIN_ONION_HOPS..=MAX_ONION_HOPS).contains(&hops) {
        return Err(PrivacyError::BadHopCount(hops));
    }
    let mut candidates: Vec<PublicKey> = ranked.to_vec();
    let local = engine.public_key();
    candidates.retain(|key| *key != local);
    if candidates.len() < hops {
        return Err(PrivacyError::NotEnoughPeers {
            needed: hops,
            available: candidates.len(),
        });
    }
    // Top pool keeps the health preference while the shuffle keeps circuits
    // unpredictable: strictly taking the top N would let any peer predict
    // every circuit once scores converge.
    let pool_len = (hops * 2).min(candidates.len());
    let mut pool: Vec<PublicKey> = candidates.into_iter().take(pool_len).collect();
    // Pinned exit must survive even if it ranked outside the pool.
    if let Some(exit) = exit {
        if !pool.contains(&exit) {
            if !ranked.contains(&exit) {
                return Err(PrivacyError::ExitNotConnected(exit.to_hex()));
            }
            pool.push(exit);
        }
    }
    select_path_with(engine, &pool, exit, hops, rng)
}

/// Testable core of [`select_path`]. `peers` must already exclude this node.
fn select_path_with<R: Rng + ?Sized>(
    engine: &NodeEngine,
    peers: &[PublicKey],
    exit: Option<PublicKey>,
    hops: usize,
    rng: &mut R,
) -> Result<Vec<DhPublicKey>, PrivacyError> {
    if !(MIN_ONION_HOPS..=MAX_ONION_HOPS).contains(&hops) {
        return Err(PrivacyError::BadHopCount(hops));
    }
    let mut candidates: Vec<PublicKey> = peers.to_vec();
    candidates.sort_unstable_by_key(NodeId::from_public_key);
    candidates.dedup();
    let local = engine.public_key();
    candidates.retain(|key| *key != local);
    if candidates.len() < hops {
        return Err(PrivacyError::NotEnoughPeers {
            needed: hops,
            available: candidates.len(),
        });
    }

    let mut selected: Vec<PublicKey> = Vec::with_capacity(hops);
    if let Some(exit) = exit {
        if !candidates.contains(&exit) {
            return Err(PrivacyError::ExitNotConnected(exit.to_hex()));
        }
        candidates.retain(|key| *key != exit);
        candidates.shuffle(rng);
        selected.extend(candidates.into_iter().take(hops - 1));
        selected.push(exit);
    } else {
        candidates.shuffle(rng);
        selected.extend(candidates.into_iter().take(hops));
    }

    let mut seen = HashSet::with_capacity(selected.len());
    let mut path = Vec::with_capacity(selected.len());
    for key in selected {
        if !seen.insert(key) {
            continue;
        }
        let dh = DhPublicKey::from_ed25519(&key)
            .ok_or_else(|| PrivacyError::InvalidRelayKey(key.to_hex()))?;
        path.push(dh);
    }
    if path.len() != hops {
        return Err(PrivacyError::NotEnoughPeers {
            needed: hops,
            available: path.len(),
        });
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pwb_core::crypto::Keypair;
    use pwb_core::net::NodeConfig;
    use std::time::Duration;

    fn engine() -> NodeEngine {
        NodeEngine::new(NodeConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            keypair: Keypair::generate(),
            bootstrap_peers: Vec::new(),
            stun_server: None,
            max_peers: 100,
            heartbeat_interval: Duration::from_secs(30),
        })
    }

    #[test]
    fn selects_distinct_exit_pinned_hops_from_direct_peers() {
        let observer = engine();
        let peers: Vec<PublicKey> = (0..8).map(|_| Keypair::generate().public).collect();
        let exit = peers[4];
        let mut rng = rand::thread_rng();
        let path = select_path_with(&observer, &peers, Some(exit), 3, &mut rng)
            .expect("enough peers for a circuit");
        assert_eq!(path.len(), 3);
        assert_eq!(
            path.last(),
            Some(&DhPublicKey::from_ed25519(&exit).unwrap()),
            "the pinned exit is last"
        );
        let unique: HashSet<_> = path.iter().collect();
        assert_eq!(unique.len(), 3, "no relay is repeated");
    }

    #[test]
    fn rejects_too_few_peers_and_disconnected_exits() {
        let observer = engine();
        let peers: Vec<PublicKey> = (0..2).map(|_| Keypair::generate().public).collect();
        let mut rng = rand::thread_rng();
        assert_eq!(
            select_path_with(&observer, &peers, None, 3, &mut rng),
            Err(PrivacyError::NotEnoughPeers {
                needed: 3,
                available: 2
            })
        );

        let peers: Vec<PublicKey> = (0..4).map(|_| Keypair::generate().public).collect();
        let absent = Keypair::generate().public;
        assert!(matches!(
            select_path_with(&observer, &peers, Some(absent), 3, &mut rng),
            Err(PrivacyError::ExitNotConnected(_))
        ));
    }

    #[test]
    fn cooling_down_peers_are_still_routeable() {
        use pwb_core::crypto::DhPublicKey;
        use pwb_core::net::PeerInfo;
        use std::time::Instant;
        let observer = engine();
        let peers: Vec<PublicKey> = (0..4).map(|_| Keypair::generate().public).collect();
        for key in &peers {
            observer.add_peer(PeerInfo {
                public_key: *key,
                address: "127.0.0.1:9001".parse().unwrap(),
                last_seen: Instant::now(),
                reputation: 0,
            });
        }
        // Three failed circuits touch nearly every hop, exactly like the
        // end-to-end private-routing test on a slow runner.
        let path: Vec<DhPublicKey> = peers
            .iter()
            .take(3)
            .map(|key| DhPublicKey::from_ed25519(key).unwrap())
            .collect();
        for _ in 0..3 {
            observer.record_onion_failure(&path);
        }
        assert!(
            observer.ranked_direct_keys().len() < 3,
            "the healthy set cannot fill a circuit"
        );
        // The swarm still has four direct peers, so a path must be buildable.
        let path = select_path_scored(&observer, None, 3)
            .expect("cooldown must not make a connected swarm unreachable");
        assert_eq!(path.len(), 3);
    }

    #[test]
    fn a_cooling_down_exit_stays_selectable() {
        use pwb_core::crypto::DhPublicKey;
        use pwb_core::net::PeerInfo;
        use std::time::Instant;
        let observer = engine();
        let peers: Vec<PublicKey> = (0..5).map(|_| Keypair::generate().public).collect();
        for key in &peers {
            observer.add_peer(PeerInfo {
                public_key: *key,
                address: "127.0.0.1:9001".parse().unwrap(),
                last_seen: Instant::now(),
                reputation: 0,
            });
        }
        // The bundle's holder is in cooldown, but enough healthy peers remain
        // to build the entry and middle hops.
        let exit = peers[0];
        let exit_dh = DhPublicKey::from_ed25519(&exit).unwrap();
        for _ in 0..3 {
            observer.record_onion_failure(&[exit_dh]);
        }
        assert!(observer.ranked_direct_keys().len() >= 3);
        let path = select_path_scored(&observer, Some(exit), 3)
            .expect("a cooling-down holder is still a reachable exit");
        assert_eq!(path.len(), 3);
        assert_eq!(path[2], exit_dh, "the chosen holder stays the exit hop");
    }

    #[test]
    fn hop_count_is_bounded() {
        let observer = engine();
        let peers: Vec<PublicKey> = (0..8).map(|_| Keypair::generate().public).collect();
        let mut rng = rand::thread_rng();
        assert_eq!(
            select_path_with(&observer, &peers, None, 2, &mut rng),
            Err(PrivacyError::BadHopCount(2))
        );
        assert_eq!(
            select_path_with(&observer, &peers, None, 7, &mut rng),
            Err(PrivacyError::BadHopCount(7))
        );
    }

    #[test]
    fn small_swarms_stay_at_three_hops() {
        let observer = engine();
        // No peers: fresh swarm defaults to 3 (dynamic never goes below 3).
        assert_eq!(recommended_hops(&observer), 3);
    }

    #[test]
    fn scored_selection_prefers_healthy_pool_and_pins_exit() {
        use pwb_core::net::PeerInfo;
        use std::time::Instant;
        let observer = engine();
        let peers: Vec<PublicKey> = (0..10).map(|_| Keypair::generate().public).collect();
        // Register all peers so ranked_direct_keys sees them.
        for key in &peers {
            observer.add_peer(PeerInfo {
                public_key: *key,
                address: "127.0.0.1:9000".parse().unwrap(),
                last_seen: Instant::now(),
                reputation: 0,
            });
        }
        // Mark one peer as failing so it drops out of the top pool.
        for _ in 0..5 {
            observer
                .record_onion_failure(&[
                    pwb_core::crypto::DhPublicKey::from_ed25519(&peers[0]).unwrap()
                ]);
        }
        let mut rng = rand::thread_rng();
        let ranked = observer.ranked_direct_keys();
        // The failing peer is in avoid-cooldown, so it drops out of the
        // usable pool: failover routes around it.
        assert_eq!(ranked.len(), 9);
        assert!(!ranked.contains(&peers[0]));
        let exit = peers[5];
        let path = select_path_scored_with(&observer, &ranked, Some(exit), 3, &mut rng)
            .expect("enough peers");
        assert_eq!(path.len(), 3);
        assert_eq!(
            path.last(),
            Some(&DhPublicKey::from_ed25519(&exit).unwrap())
        );
    }
}
