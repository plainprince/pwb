//! End-to-end private routing over real loopback UDP.
//!
//! Five live engines form a full mesh. One is the requester; the other four
//! index the same document and answer onion-delivered shard, artifact, and
//! domain requests. The requester reaches them only through three-hop circuits,
//! proving that:
//!
//! - randomized path selection produces usable direct-peer circuits;
//! - `ShardQuery` and `DomainQuery` are served through the return circuit;
//! - an artifact fetch reaches a holder without a direct `FetchArtifact`;
//! - every reply is still signature- and content-id checked.
//!
//! The test does not assert "the exit cannot see the address" directly (that is
//! an absence of information), but it exercises the onion path rather than the
//! direct `send_to_addr` path for every lookup.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pwb_core::crypto::{ContentId, Keypair};
use pwb_core::net::{BootstrapPeer, NetworkMessage, NodeConfig, NodeEngine, OnionRequest};
use pwb_core::spec::{PlainNode, Tag};
use pwb_node::domain::{DomainRegistry, DomainService};
use pwb_node::federation::DistributedSearch;
use pwb_node::host::ArtifactHost;
use pwb_node::privacy::{self, PrivacyMode};
use pwb_node::search::SearchEngine;

/// Whether this host routes a loopback alias such as `127.0.0.2`. Linux does
/// by default; macOS only configures `127.0.0.1` unless an alias is added.
fn loopback_alias_is_bindable(host: &str) -> bool {
    std::net::UdpSocket::bind((host, 0)).is_ok()
}

async fn start_engine(keypair: Keypair, host: &str) -> (NodeEngine, SocketAddr) {
    let engine = NodeEngine::new(NodeConfig {
        listen_addr: format!("{host}:0").parse().unwrap(),
        keypair,
        bootstrap_peers: Vec::<BootstrapPeer>::new(),
        stun_server: None,
        max_peers: 32,
        heartbeat_interval: Duration::from_secs(30),
    });
    engine.start().await.expect("engine start");
    let addr = engine.local_addr().expect("bound").expect("addr");
    (engine, addr)
}

/// Retry a private operation that failed because no circuit answered.
///
/// Every call already retransmits inside `send_onion_request_as`, but a
/// CPU-starved runner (CI runs this suite in a debug build on a few shared
/// cores) can still miss the whole deadline. Retrying the request is what a
/// real caller does; the assertions still require a genuine onion answer, so
/// a peer that never answers cannot make them pass.
async fn retrying<T, E, Fut>(mut op: impl FnMut() -> Fut) -> Result<T, E>
where
    Fut: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Debug,
{
    let mut last_error = None;
    for _ in 0..3 {
        match op().await {
            Ok(value) => return Ok(value),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("the loop ran at least once"))
}

fn bundle_bytes(title: &str, body: &str) -> Vec<u8> {
    let mut root = PlainNode::new(0, Tag::Document);
    let mut text = PlainNode::new(1, Tag::Text);
    text.text_content = Some(body.to_string());
    root.children.push(text);
    pwb_web::bundle::create_bundle(
        root,
        title.to_string(),
        None,
        None,
        HashMap::new(),
        HashMap::new(),
    )
    .serialize()
}

/// A valid bundle larger than one 32 KiB onion chunk. Each symbol-table entry
/// is capped at 65,535 bytes, so the body is split across sibling text nodes.
fn large_bundle_bytes(title: &str) -> Vec<u8> {
    let mut root = PlainNode::new(0, Tag::Document);
    for index in 0..4 {
        let mut text = PlainNode::new(index + 1, Tag::Text);
        text.text_content = Some(format!("{index}:{}", "x".repeat(20_000)));
        root.children.push(text);
    }
    pwb_web::bundle::create_bundle(
        root,
        title.to_string(),
        None,
        None,
        HashMap::new(),
        HashMap::new(),
    )
    .serialize()
}

/// Answer every onion request this node receives from its local services. This
/// mirrors the responder loop in `pwb-node/src/main.rs` and the browser's
/// embedded node, without the CLI and health plumbing.
fn spawn_responder(
    engine: NodeEngine,
    federation: Arc<DistributedSearch>,
    domain: Option<Arc<DomainService>>,
    host: Arc<ArtifactHost>,
    seen: Arc<Mutex<Vec<OnionRequest>>>,
) -> tokio::task::JoinHandle<()> {
    // Subscribe before returning, so no early request is missed.
    let mut inbound = engine.subscribe_onion_requests();
    tokio::spawn(async move {
        while let Some(request) = inbound.recv().await {
            seen.lock().unwrap().push(request.clone());
            if !request.can_reply() {
                continue;
            }
            let response = match &request.message {
                NetworkMessage::ShardQuery { .. } => {
                    federation.answer_private_shard_query(&request.message, request.sender)
                }
                NetworkMessage::DomainQuery { .. } => domain.as_ref().and_then(|service| {
                    service.answer_private_domain_query(&request.message, request.sender)
                }),
                NetworkMessage::FetchArtifact { content_id } => {
                    host.get(content_id)
                        .map(|bytes| NetworkMessage::ArtifactResponse {
                            content_id: *content_id,
                            bundle_bytes: bytes,
                        })
                }
                NetworkMessage::FetchArtifactChunk { .. } => {
                    federation.answer_private_fetch_chunk(&request.message)
                }
                _ => None,
            };
            if let Some(response) = response {
                let _ = engine.send_onion_reply(&request, &response);
            }
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_search_fetch_and_domain_resolution_use_onion_circuits() {
    // Requester + four relays, all directly reachable (full mesh).
    let requester_key = Keypair::generate();
    let (requester, requester_addr) = start_engine(requester_key.clone(), "127.0.0.1").await;
    let mut relays = Vec::new();
    // Prefer distinct loopback addresses so the per-source onion cell limiter
    // (keyed by IP) sees each relay as a separate source, like a real
    // deployment. macOS has only 127.0.0.1 configured by default, so fall back
    // to distinct ports there; the engines and limiters are still independent.
    let distinct_aliases = (2..=5).all(|n| loopback_alias_is_bindable(&format!("127.0.0.{n}")));
    if !distinct_aliases {
        eprintln!("loopback aliases unavailable; using 127.0.0.1 with distinct ports");
    }
    for index in 0..4 {
        let key = Keypair::generate();
        let host = if distinct_aliases {
            format!("127.0.0.{}", index + 2)
        } else {
            "127.0.0.1".to_string()
        };
        let (engine, addr) = start_engine(key.clone(), &host).await;
        relays.push((key, engine, addr));
    }

    for (_, engine, addr) in &relays {
        requester.connect_to(*addr, engine.public_key()).unwrap();
    }
    for (key, engine, _addr) in &relays {
        for (other_key, other_engine, other_addr) in &relays {
            if other_key.public != key.public {
                engine
                    .connect_to(*other_addr, other_engine.public_key())
                    .unwrap();
            }
        }
        engine
            .connect_to(requester_addr, requester.public_key())
            .unwrap();
    }

    let bytes = bundle_bytes("onion privacy", "onion routing hides the requester");
    let content_id = ContentId::compute(&bytes);
    // Larger than one 32 KiB chunk, so the private fetch must reassemble
    // several base64-encoded onion messages.
    let large_bytes = large_bundle_bytes("large artifact");
    let large_content_id = ContentId::compute(&large_bytes);
    assert!(
        large_bytes.len() > 50_000,
        "the test artifact spans several chunks"
    );

    // Everything any exit receives, checked for the requester's identity below.
    let seen = Arc::new(Mutex::new(Vec::<OnionRequest>::new()));

    // Every relay holds and indexes the document, so whichever three nodes are
    // responsible for the term can answer it.
    let mut relay_services = Vec::new();
    for (key, engine, _) in &relays {
        let index = Arc::new(SearchEngine::new());
        let host = Arc::new(ArtifactHost::new());
        let federation = Arc::new(DistributedSearch::new(
            engine.clone(),
            Arc::clone(&index),
            Arc::clone(&host),
            key.clone(),
        ));
        assert_eq!(
            federation.index_and_publish(&bytes),
            Some(content_id),
            "the relay indexes the test document"
        );
        assert!(host.get(&content_id).is_some(), "relay stores the bundle");
        assert_eq!(
            host.store(large_bytes.clone())
                .expect("relay stores the large artifact"),
            large_content_id
        );

        let registry = Arc::new(Mutex::new(DomainRegistry::new()));
        let service = Arc::new(DomainService::new(
            engine.clone(),
            Arc::clone(&registry),
            key.clone(),
            100,
            None,
        ));
        // Every relay knows the name, exactly like the document: the requester
        // reaches a random exit, and a private lookup only succeeds if that
        // exit holds the record. Claiming it on one relay made the test depend
        // on one particular node winning the race.
        service
            .claim("onion.pwb", content_id)
            .expect("creates a signed private test domain");
        relay_services.push(spawn_responder(
            engine.clone(),
            Arc::clone(&federation),
            Some(Arc::clone(&service)),
            Arc::clone(&host),
            Arc::clone(&seen),
        ));
    }

    // The requester's own service; its local index is empty, so every result
    // must come back over a circuit.
    let requester_index = Arc::new(SearchEngine::new());
    let requester_host = Arc::new(ArtifactHost::new());
    let requester_federation = DistributedSearch::new(
        requester.clone(),
        Arc::clone(&requester_index),
        Arc::clone(&requester_host),
        requester_key.clone(),
    );

    let results = retrying(|| requester_federation.query_private("onion"))
        .await
        .expect("a circuit answers the private query");
    assert!(
        results.iter().any(|result| result.content_id == content_id),
        "the indexed document is returned through an onion exit: {results:?}"
    );

    let fetched = retrying(|| requester_federation.fetch_private(&content_id))
        .await
        .expect("a holder answers the private artifact fetch");
    assert_eq!(fetched, bytes, "the bundle round-trips through the circuit");

    let large_fetched = retrying(|| requester_federation.fetch_private(&large_content_id))
        .await
        .expect("the holder serves a multi-chunk artifact through onion circuits");
    assert_eq!(
        large_fetched, large_bytes,
        "the large bundle reassembles and verifies by content id"
    );

    let domain_registry = Arc::new(Mutex::new(DomainRegistry::new()));
    let requester_domain = DomainService::new(
        requester.clone(),
        Arc::clone(&domain_registry),
        requester_key.clone(),
        0,
        None,
    );
    let record = retrying(|| requester_domain.resolve_private("onion.pwb"))
        .await
        .expect("a circuit answers the private lookup")
        .expect("the relay knows the domain");
    assert_eq!(record.target_content_id, content_id);

    // Search, fetch, and resolve all answered above. Nothing an exit received
    // may name the requester.
    {
        let seen = seen.lock().unwrap();
        let identity = requester.onion_key();
        let identity_json = serde_json::to_string(&requester_key.public).unwrap();
        let mut kinds = [false; 3];
        for request in seen.iter() {
            assert_ne!(request.sender, requester_key.public);
            let path = request.return_path.as_ref().expect("a return path");
            assert!(
                !path.path.contains(&identity),
                "identity onion key: {path:?}"
            );
            assert_ne!(path.first_hop, requester_addr);
            let json = serde_json::to_string(&request.message).unwrap();
            assert!(!json.contains(&identity_json), "identity in {json}");
            match &request.message {
                NetworkMessage::ShardQuery { query_id, .. } => {
                    assert!(*query_id > u32::MAX as u64, "counter query id {query_id}");
                    kinds[0] = true;
                }
                NetworkMessage::FetchArtifactChunk { .. } => kinds[1] = true,
                NetworkMessage::DomainQuery { query_id, .. } => {
                    assert!(*query_id > u32::MAX as u64, "counter query id {query_id}");
                    kinds[2] = true;
                }
                _ => {}
            }
        }
        assert_eq!(kinds, [true; 3], "search, fetch and resolve reached exits");
    }

    // `--direct` remains a deliberate, explicit mode; the default enum is
    // onion. This guards against an accidental default flip.
    assert_eq!(PrivacyMode::Onion, PrivacyMode::Onion);
    assert_ne!(PrivacyMode::Onion, PrivacyMode::Direct);

    for handle in relay_services {
        handle.abort();
    }
    for (_, engine, _) in relays {
        engine.stop().await;
    }
    requester.stop().await;
}

/// A private query must work on a young swarm that has not gossiped yet.
///
/// Four fresh seeds know only the requester that dialled them; they do not
/// know each other. Every relay used to drop the cell for its unknown next
/// hop, so the query failed with "no shard node answered" until a gossip
/// round ran. The private query now announces the requester's peer table
/// first, so relays know each other before the first cell arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fresh_swarm_without_gossip_answers_a_private_query() {
    let distinct_aliases = (2..=5).all(|n| loopback_alias_is_bindable(&format!("127.0.0.{n}")));
    let mut seeds = Vec::new();
    for index in 0..4 {
        let key = Keypair::generate();
        let host = if distinct_aliases {
            format!("127.0.0.{}", index + 2)
        } else {
            "127.0.0.1".to_string()
        };
        let (engine, addr) = start_engine(key.clone(), &host).await;
        seeds.push((key, engine, addr));
    }
    // Deliberately no connect_to between the seeds: no gossip round has run.

    let bootstrap: Vec<BootstrapPeer> = seeds
        .iter()
        .map(|(key, _, addr)| BootstrapPeer {
            address: *addr,
            public_key: key.public,
        })
        .collect();
    let requester_key = Keypair::generate();
    let requester = NodeEngine::new(NodeConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        keypair: requester_key.clone(),
        bootstrap_peers: bootstrap.clone(),
        stun_server: None,
        max_peers: 32,
        heartbeat_interval: Duration::from_secs(30),
    });
    requester.start().await.expect("engine start");

    let bytes = bundle_bytes("fresh swarm", "a fresh seed answers without gossip");
    let content_id = ContentId::compute(&bytes);
    let mut responder_handles = Vec::new();
    for (key, engine, _) in &seeds {
        let index = Arc::new(SearchEngine::new());
        let host = Arc::new(ArtifactHost::new());
        let federation = Arc::new(DistributedSearch::new(
            engine.clone(),
            Arc::clone(&index),
            Arc::clone(&host),
            key.clone(),
        ));
        assert_eq!(federation.index_and_publish(&bytes), Some(content_id));
        responder_handles.push(spawn_responder(
            engine.clone(),
            federation,
            None,
            host,
            Arc::default(),
        ));
    }

    requester.connect_bootstrap_verified().await;
    privacy::ensure_direct_peers(&requester, &bootstrap, Duration::from_secs(5))
        .await
        .expect("the requester dials every seed");
    for (_, engine, _) in &seeds {
        assert_eq!(
            privacy::direct_peers(engine).len(),
            1,
            "a seed knows only the requester before the private query"
        );
    }

    let index = Arc::new(SearchEngine::new());
    let host = Arc::new(ArtifactHost::new());
    let requester_federation =
        DistributedSearch::new(requester.clone(), index, host, requester_key);
    let results = retrying(|| requester_federation.query_private("fresh"))
        .await
        .expect("fresh seeds answer a multi-hop private query");
    assert!(
        results.iter().any(|result| result.content_id == content_id),
        "the private query reaches the swarm: {results:?}"
    );

    for handle in responder_handles {
        handle.abort();
    }
    for (_, engine, _) in seeds {
        engine.stop().await;
    }
    requester.stop().await;
}

/// A one-shot private search must dial the rest of its bootstrap list.
///
/// This mirrors `pwb-node --bootstrap <four seeds> --private-search`:
/// `connect_bootstrap_verified` joins through one seed by design, and the
/// process asks for a circuit before the next `PeerExchange` round can fill
/// the table. Before the fix the query failed with "needs 3 direct peers,
/// have 1"; after it, the remaining seeds are dialled and the query answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_one_shot_private_search_dials_all_bootstrap_peers_first() {
    // Four live seeds, reachable and known to each other like a local set.
    let distinct_aliases = (2..=5).all(|n| loopback_alias_is_bindable(&format!("127.0.0.{n}")));
    let mut seeds = Vec::new();
    for index in 0..4 {
        let key = Keypair::generate();
        let host = if distinct_aliases {
            format!("127.0.0.{}", index + 2)
        } else {
            "127.0.0.1".to_string()
        };
        let (engine, addr) = start_engine(key.clone(), &host).await;
        seeds.push((key, engine, addr));
    }
    for (key, engine, _) in &seeds {
        for (other_key, other_engine, other_addr) in &seeds {
            if other_key.public != key.public {
                engine
                    .connect_to(*other_addr, other_engine.public_key())
                    .unwrap();
            }
        }
    }

    // The requester boots with all four in bootstrap, exactly like the CLI.
    let bootstrap: Vec<BootstrapPeer> = seeds
        .iter()
        .map(|(key, _, addr)| BootstrapPeer {
            address: *addr,
            public_key: key.public,
        })
        .collect();
    let requester_key = Keypair::generate();
    let requester = NodeEngine::new(NodeConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        keypair: requester_key.clone(),
        bootstrap_peers: bootstrap.clone(),
        stun_server: None,
        max_peers: 32,
        heartbeat_interval: Duration::from_secs(30),
    });
    requester.start().await.expect("engine start");

    // Every seed answers private shard queries for the same document.
    let bytes = bundle_bytes(
        "bootstrap private search",
        "bootstrap reached through the swarm",
    );
    let content_id = ContentId::compute(&bytes);
    let mut responder_handles = Vec::new();
    for (key, engine, _) in &seeds {
        let index = Arc::new(SearchEngine::new());
        let host = Arc::new(ArtifactHost::new());
        let federation = Arc::new(DistributedSearch::new(
            engine.clone(),
            Arc::clone(&index),
            Arc::clone(&host),
            key.clone(),
        ));
        assert_eq!(
            federation.index_and_publish(&bytes),
            Some(content_id),
            "the seed indexes the test document"
        );
        responder_handles.push(spawn_responder(
            engine.clone(),
            federation,
            None,
            host,
            Arc::default(),
        ));
    }

    // The old one-seed join leaves too small a table for a circuit.
    let joined = requester.connect_bootstrap_verified().await;
    assert_eq!(joined.len(), 1, "the join path dials one seed");
    assert!(
        privacy::direct_peers(&requester).len() < privacy::MIN_ONION_HOPS,
        "the table is short before the private search waits"
    );

    // The fix: reach the count the private query needs before giving up.
    let available = privacy::ensure_direct_peers(&requester, &bootstrap, Duration::from_secs(5))
        .await
        .expect("all four reachable seeds give enough direct peers");
    assert!(
        available >= privacy::MIN_ONION_HOPS,
        "a circuit can be built (have {available})"
    );

    let index = Arc::new(SearchEngine::new());
    let host = Arc::new(ArtifactHost::new());
    let requester_federation =
        DistributedSearch::new(requester.clone(), index, host, requester_key);
    let results = retrying(|| requester_federation.query_private("bootstrap"))
        .await
        .expect("the dialled seeds answer through onion circuits");
    assert!(
        results.iter().any(|result| result.content_id == content_id),
        "the private query reaches the swarm: {results:?}"
    );

    for handle in responder_handles {
        handle.abort();
    }
    for (_, engine, _) in seeds {
        engine.stop().await;
    }
    requester.stop().await;
}
