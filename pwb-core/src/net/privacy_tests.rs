//! Requester anonymity on onion circuits, and the punch-signal gate.

use super::*;
use crate::crypto::{DhKeypair, DhPublicKey, Keypair};
use crate::onion::{OnionCell, CELL_SIZE, ONION_VERSION};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

fn engine(keypair: Keypair) -> NodeEngine {
    NodeEngine::new(NodeConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        keypair,
        bootstrap_peers: Vec::new(),
        stun_server: None,
        max_peers: 32,
        heartbeat_interval: Duration::from_secs(30),
    })
}

struct Node {
    key: Keypair,
    engine: NodeEngine,
    addr: SocketAddr,
}

impl Node {
    async fn start() -> Self {
        let key = Keypair::generate();
        let engine = engine(key.clone());
        engine.start().await.expect("node starts");
        let addr = engine.local_addr().unwrap().unwrap();
        Self { key, engine, addr }
    }

    fn dh(&self) -> DhPublicKey {
        DhPublicKey::from_ed25519(&self.key.public).unwrap()
    }

    fn knows(&self, other: &Node) {
        self.engine
            .connect_to(other.addr, other.key.public)
            .unwrap();
    }
}

/// A requester and three relays, everyone knowing everyone.
async fn mesh() -> (Node, [Node; 3]) {
    let origin = Node::start().await;
    let relays = [
        Node::start().await,
        Node::start().await,
        Node::start().await,
    ];
    for relay in &relays {
        origin.knows(relay);
        for other in &relays {
            if other.key.public != relay.key.public {
                relay.knows(other);
            }
        }
    }
    (origin, relays)
}

fn query(sender: &Keypair) -> NetworkMessage {
    NetworkMessage::SearchQuery {
        query: "private".to_string(),
        sender: sender.public,
    }
}

fn answer() -> NetworkMessage {
    NetworkMessage::SearchResponse {
        query: "private".to_string(),
        results: Vec::new(),
    }
}

/// Start a request signed by a throwaway key and hand back what the exit got.
async fn request(
    origin: &Node,
    path: Vec<DhPublicKey>,
    exit: &mut mpsc::Receiver<OnionRequest>,
) -> (
    OnionRequest,
    Keypair,
    tokio::task::JoinHandle<Result<NetworkMessage, NetworkError>>,
) {
    let circuit = Keypair::generate();
    let engine = origin.engine.clone();
    let signer = circuit.clone();
    let waiter = tokio::spawn(async move {
        engine
            .send_onion_request_as(&signer, &path, &query(&signer), Duration::from_secs(4))
            .await
    });
    let request = tokio::time::timeout(Duration::from_secs(3), exit.recv())
        .await
        .expect("the exit receives the request")
        .unwrap();
    (request, circuit, waiter)
}

#[tokio::test]
async fn the_exit_never_receives_the_requester_identity() {
    let (origin, [a, b, c]) = mesh().await;
    let mut exit = c.engine.subscribe_onion_requests();
    let path = vec![a.dh(), b.dh(), c.dh()];
    let (first, circuit, waiter) = request(&origin, path.clone(), &mut exit).await;

    let identity = origin.engine.onion_key();
    assert_eq!(first.sender, circuit.public);
    let return_path = first.return_path.as_ref().expect("a return path");
    assert!(
        !return_path.path.contains(&identity),
        "the return path names the requester's long-term key"
    );
    assert_ne!(return_path.first_hop, origin.addr);
    c.engine.send_onion_reply(&first, &answer()).unwrap();
    assert_eq!(waiter.await.unwrap().unwrap(), answer());

    // A second request must not reuse the first one's return key.
    let (second, _, waiter) = request(&origin, path, &mut exit).await;
    assert_ne!(
        first.return_path.unwrap().path.last(),
        second.return_path.as_ref().unwrap().path.last(),
        "two requests share a return key, so an exit can link them"
    );
    c.engine.send_onion_reply(&second, &answer()).unwrap();
    assert_eq!(waiter.await.unwrap().unwrap(), answer());
}

/// An exit that guesses who is asking must not be able to confirm the guess by
/// seeing whether a reply addressed to that identity is accepted.
#[tokio::test]
async fn replies_addressed_to_the_identity_are_ignored() {
    let (origin, [a, b, c]) = mesh().await;
    let mut exit = c.engine.subscribe_onion_requests();
    let (request, _, waiter) = request(&origin, vec![a.dh(), b.dh(), c.dh()], &mut exit).await;

    // Through the return key, but sealed to the guessed identity.
    let sealed = c.engine.seal_message(&origin.key.public, answer()).unwrap();
    c.engine.send_onion_reply(&request, &sealed).unwrap();

    // Addressed to the guessed identity's onion key.
    let mut probe = request.clone();
    let hops = &mut probe.return_path.as_mut().unwrap().path;
    *hops.last_mut().unwrap() = origin.engine.onion_key();
    c.engine.send_onion_reply(&probe, &answer()).unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !waiter.is_finished(),
        "a guess at the identity was confirmed"
    );

    c.engine.send_onion_reply(&request, &answer()).unwrap();
    assert_eq!(waiter.await.unwrap().unwrap(), answer());
}

/// The exit chooses the reply path, so the requester must never forward a cell
/// addressed to its one-time key: that would send traffic from its own address
/// to a node of the exit's choosing.
#[tokio::test]
async fn the_requester_never_forwards_from_its_return_key() {
    let (origin, [a, b, c]) = mesh().await;
    let trap = Node::start().await;
    origin.knows(&trap);
    let mut relayed = origin.engine.subscribe_relay();
    let mut exit = c.engine.subscribe_onion_requests();
    let (request, _, waiter) = request(&origin, vec![a.dh(), b.dh(), c.dh()], &mut exit).await;

    let mut probe = request.clone();
    probe.return_path.as_mut().unwrap().path.push(trap.dh());
    c.engine.send_onion_reply(&probe, &answer()).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        relayed.try_recv().is_err(),
        "the requester relayed the probe"
    );

    c.engine.send_onion_reply(&request, &answer()).unwrap();
    assert_eq!(waiter.await.unwrap().unwrap(), answer());
}

/// Count onion cells arriving at a socket that never answers: what a node that
/// predates return-key registration looks like to the requester.
fn silent_node() -> (Keypair, SocketAddr, mpsc::UnboundedReceiver<()>) {
    let key = Keypair::generate();
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let socket = UdpSocket::from_std(socket).unwrap();
    let addr = socket.local_addr().unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((len, _)) = socket.recv_from(&mut buf).await {
            if len == CELL_SIZE && buf[0] == ONION_VERSION && tx.send(()).is_err() {
                break;
            }
        }
    });
    (key, addr, rx)
}

#[tokio::test]
async fn an_unacknowledged_registration_fails_closed() {
    let origin = Node::start().await;
    let mut path = Vec::new();
    let mut cells = Vec::new();
    for _ in 0..3 {
        let (key, addr, rx) = silent_node();
        origin.engine.connect_to(addr, key.public).unwrap();
        path.push(DhPublicKey::from_ed25519(&key.public).unwrap());
        cells.push(rx);
    }
    let circuit = Keypair::generate();
    let result = origin
        .engine
        .send_onion_request_as(&circuit, &path, &query(&circuit), Duration::from_secs(3))
        .await;
    assert!(result.is_err());
    for mut rx in cells {
        assert!(
            rx.try_recv().is_err(),
            "a request left without an acknowledged return key"
        );
    }
}

/// An old entry relay is routed around, keeping the exit the caller chose.
#[tokio::test]
async fn an_old_entry_is_replaced_without_changing_the_exit() {
    let (origin, [a, b, c]) = mesh().await;
    let (old_key, old_addr, mut old_cells) = silent_node();
    origin.engine.connect_to(old_addr, old_key.public).unwrap();
    let old = DhPublicKey::from_ed25519(&old_key.public).unwrap();
    let mut exit = c.engine.subscribe_onion_requests();

    let (request, _, waiter) = request(&origin, vec![old, b.dh(), c.dh()], &mut exit).await;
    c.engine.send_onion_reply(&request, &answer()).unwrap();
    assert_eq!(waiter.await.unwrap().unwrap(), answer());
    assert!(old_cells.try_recv().is_err());
    drop(a);
}

/// Deliver a `PunchSignal` from `rendezvous` and report whether `node` probed
/// the address it named.
async fn probes(rendezvous: &Node, node: &Node, from: &Keypair) -> bool {
    let victim = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    rendezvous
        .engine
        .send_to(
            &node.key.public,
            NetworkMessage::PunchSignal {
                from: from.public,
                from_addr: victim.local_addr().unwrap(),
            },
        )
        .unwrap();
    let mut buf = [0u8; 256];
    tokio::time::timeout(Duration::from_millis(600), victim.recv_from(&mut buf))
        .await
        .is_ok()
}

#[tokio::test]
async fn punch_signals_are_only_taken_from_a_rendezvous_this_node_asked() {
    let node = Node::start().await;
    let stranger = Node::start().await;
    let seed = Node::start().await;
    let peer = Node::start().await;
    node.knows(&peer);
    // The stranger knows the node, but the node never chose to contact it.
    stranger.knows(&node);
    assert!(
        !probes(&stranger, &node, &peer.key).await,
        "an arbitrary peer made this node probe an address"
    );

    node.engine
        .dial(seed.addr, seed.key.public, Duration::from_secs(2))
        .await
        .expect("seed answers");
    assert!(
        probes(&seed, &node, &peer.key).await,
        "a dialled rendezvous must still be able to start a punch"
    );
}

#[tokio::test]
async fn hole_punching_through_a_rendezvous_still_works() {
    let seed = Node::start().await;
    let requester = Node::start().await;
    let target = Node::start().await;
    for node in [&requester, &target] {
        node.engine
            .dial(seed.addr, seed.key.public, Duration::from_secs(2))
            .await
            .expect("joins through the seed");
    }
    // Only already-known peers are probed.
    target.knows(&requester);
    requester
        .engine
        .hole_punch_via(seed.key.public, target.key.public, Duration::from_secs(3))
        .await
        .expect("punch succeeds");
}

/// Count the onion cells that reach `socket` until it stays quiet.
async fn cells_at(socket: &UdpSocket) -> usize {
    let mut buf = [0u8; 2048];
    let mut count = 0;
    while let Ok(Ok((len, _))) =
        tokio::time::timeout(Duration::from_millis(500), socket.recv_from(&mut buf)).await
    {
        if len == CELL_SIZE && buf[0] == ONION_VERSION {
            count += 1;
        }
    }
    count
}

/// F14: a requester names any address it likes as the first return relay. The
/// exit must answer the hop that delivered the request instead, even when its
/// peer table (which gossip can fill) holds the named address for the named key.
#[tokio::test]
async fn the_exit_never_replies_to_an_address_the_requester_chose() {
    let exit = Node::start().await;
    let mut requests = exit.engine.subscribe_onion_requests();
    let previous_hop = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let victim = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let victim_addr = victim.local_addr().unwrap();

    // Unknown to the exit first, then planted in its table at the victim.
    for planted in [false, true] {
        let named = Keypair::generate();
        if planted {
            exit.engine.connect_to(victim_addr, named.public).unwrap();
        }
        let hop = |key: &Keypair| DhPublicKey::from_ed25519(&key.public).unwrap();
        let return_path = OnionReturnPath {
            first_hop: victim_addr,
            path: vec![
                hop(&named),
                hop(&Keypair::generate()),
                hop(&Keypair::generate()),
            ],
        };
        let requester = Keypair::generate();
        let message = serde_json::to_vec(&query(&requester)).unwrap();
        let chunks = onion_transport::encode_message_with(
            &requester,
            OnionKind::Request,
            [u8::from(planted); 16],
            Some(&return_path),
            &message,
        )
        .unwrap();
        // Peel as the two earlier relays would, so this socket is the hop
        // that hands the cells to the exit.
        let relays = [DhKeypair::generate(), DhKeypair::generate()];
        let outbound = [relays[0].public, relays[1].public, exit.dh()];
        for chunk in chunks {
            let mut cell = OnionCell::encapsulate(&chunk, &outbound).unwrap();
            for relay in &relays {
                cell = cell.peel(relay).unwrap().unwrap().forward.unwrap();
            }
            previous_hop
                .send_to(&cell.to_bytes(), exit.addr)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let request = tokio::time::timeout(Duration::from_secs(3), requests.recv())
            .await
            .expect("the exit receives the request")
            .unwrap();
        exit.engine.send_onion_reply(&request, &answer()).unwrap();

        let (answered, reflected) = tokio::join!(cells_at(&previous_hop), cells_at(&victim));
        assert_eq!(reflected, 0, "reply cells reached a third party");
        assert!(answered > 0, "the previous hop got no reply");
    }
}

/// The requester's idea of a relay's address can differ from the one the exit
/// can reach it at (NAT, several interfaces). The exit's observation wins.
#[tokio::test]
async fn a_reply_does_not_depend_on_the_requesters_view_of_the_return_relay() {
    let (origin, [a, b, c]) = mesh().await;
    let dead = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    // The origin only uses `b`'s address to fill in the return path.
    origin
        .engine
        .connect_to(dead.local_addr().unwrap(), b.key.public)
        .unwrap();
    let mut exit = c.engine.subscribe_onion_requests();
    let (request, _, waiter) = request(&origin, vec![a.dh(), b.dh(), c.dh()], &mut exit).await;
    c.engine.send_onion_reply(&request, &answer()).unwrap();
    assert_eq!(waiter.await.unwrap().unwrap(), answer());
}
