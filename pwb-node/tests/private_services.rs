//! The node services in private mode, end to end on loopback: two private
//! clients reach two public nodes only through a gateway behind a SOCKS5 stub.

#[path = "../../pwb-core/tests/support/socks_stub.rs"]
mod socks_stub;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pwb_core::crypto::{ContentId, Keypair, PublicKey};
use pwb_core::net::{GatewayLimits, GatewaySpec, NodeConfig, NodeEngine, PrivateConfig};
use pwb_core::spec::{PlainNode, Tag};
use pwb_core::wire::{Bundle, CURRENT_VERSION};
use pwb_node::blog::BlogService;
use pwb_node::chat::{ChatRoute, ChatService, PRIVATE_ROUTE_NOTE};
use pwb_node::domain::{ClaimError, DomainRegistry, DomainService};
use pwb_node::federation::DistributedSearch;
use pwb_node::host::ArtifactHost;
use pwb_node::room::RoomService;
use pwb_node::search::SearchEngine;
use socks_stub::SocksStub;

const HOST: &str = "gateway.test.onion";
const PORT: u16 = 7930;
/// Longer than a private request may take, so only a hang fails.
const WAIT: Duration = Duration::from_secs(30);

struct Node {
    engine: NodeEngine,
    key: PublicKey,
    search: Arc<DistributedSearch>,
    domains: Arc<DomainService>,
    chat: Arc<ChatService>,
    rooms: Arc<RoomService>,
    blog: Arc<BlogService>,
}

/// Start every service on a started engine.
fn services(engine: NodeEngine, keypair: Keypair) -> Node {
    let search = Arc::new(DistributedSearch::new(
        engine.clone(),
        Arc::new(SearchEngine::new()),
        Arc::new(ArtifactHost::new()),
        keypair.clone(),
    ));
    let domains = Arc::new(DomainService::new(
        engine.clone(),
        Arc::new(Mutex::new(DomainRegistry::new())),
        keypair.clone(),
        1_000_000,
        None,
    ));
    let chat = ChatService::new(engine.clone());
    let rooms = RoomService::new(engine.clone(), keypair.clone());
    let blog = BlogService::new(engine.clone(), keypair.clone());
    tokio::spawn(Arc::clone(&search).run());
    tokio::spawn(Arc::clone(&domains).run());
    tokio::spawn(Arc::clone(&chat).run());
    tokio::spawn(Arc::clone(&rooms).run());
    tokio::spawn(Arc::clone(&blog).run());
    Node {
        engine,
        key: keypair.public,
        search,
        domains,
        chat,
        rooms,
        blog,
    }
}

async fn public_node() -> Node {
    let keypair = Keypair::generate();
    let engine = NodeEngine::new(NodeConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        keypair: keypair.clone(),
        bootstrap_peers: Vec::new(),
        stun_server: None,
        max_peers: 32,
        heartbeat_interval: Duration::from_secs(30),
    });
    engine.start().await.unwrap();
    services(engine, keypair)
}

async fn private_node(stub: &SocksStub, gateway: PublicKey) -> Node {
    let keypair = Keypair::generate();
    let engine = NodeEngine::new_private(
        keypair.clone(),
        PrivateConfig {
            proxy: stub.addr,
            gateways: vec![GatewaySpec {
                host: HOST.to_string(),
                port: PORT,
                public_key: gateway,
            }],
        },
    )
    .expect("config");
    engine.start().await.unwrap();
    engine.connect_gateways(WAIT).await.expect("gateway");
    services(engine, keypair)
}

fn address(node: &Node) -> SocketAddr {
    node.engine.local_addr().unwrap().unwrap()
}

async fn connect(from: &Node, to: &Node) {
    from.engine
        .dial(address(to), to.key, WAIT)
        .await
        .expect("dial");
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn bundle(title: &str, body: &str) -> Vec<u8> {
    let mut root = PlainNode::new(0, Tag::Document);
    let mut text = PlainNode::new(1, Tag::Text);
    text.text_content = Some(body.to_string());
    root.children.push(text);
    Bundle {
        version: CURRENT_VERSION,
        title: title.to_string(),
        author_pubkey: None,
        author_signature: None,
        root_node: root,
        script_payload: None,
        components: HashMap::new(),
        modules: HashMap::new(),
    }
    .serialize()
}

fn confirmed(node: &Node, peer: &PublicKey, text: &str) -> bool {
    node.chat
        .snapshot()
        .transcript(peer)
        .iter()
        .any(|entry| entry.outbound && entry.text == text && entry.ack == Some(true))
}

fn received(node: &Node, peer: &PublicKey, text: &str) -> bool {
    node.chat
        .snapshot()
        .transcript(peer)
        .iter()
        .any(|entry| !entry.outbound && entry.text == text)
}

fn in_lobby(node: &Node, text: &str) -> bool {
    node.rooms
        .snapshot()
        .state("lobby")
        .is_some_and(|state| state.posts.iter().any(|post| post.text == text))
}

fn in_blog(node: &Node, title: &str) -> bool {
    node.blog
        .snapshot()
        .entries
        .iter()
        .any(|entry| entry.title == title)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_clients_use_every_service_through_a_gateway() {
    let stub = SocksStub::start().await;
    let gateway = public_node().await;
    let bound = gateway
        .engine
        .start_gateway("127.0.0.1:0".parse().unwrap(), GatewayLimits::default())
        .await
        .unwrap();
    stub.route(HOST, PORT, bound);
    let author = public_node().await;
    let other = public_node().await;

    // Content the gateway does not hold: made before the author knows anyone.
    let bytes = bundle("Zebra page", &"zebra stripes ".repeat(4000));
    let content_id = author.search.index_and_publish(&bytes).expect("indexed");
    author
        .domains
        .claim("zebra.pwb", content_id)
        .expect("claim");
    author.blog.subscribe().unwrap();
    author.blog.post("Old news", "from before").unwrap();

    for (from, to) in [(&author, &gateway), (&other, &gateway), (&author, &other)] {
        connect(from, to).await;
    }
    gateway.rooms.join("lobby").unwrap();
    author.rooms.join("lobby").unwrap();
    author.rooms.post("lobby", "before the clients").unwrap();
    until("gateway history", || {
        in_lobby(&gateway, "before the clients")
    })
    .await;

    let alice = private_node(&stub, gateway.key).await;
    let bob = private_node(&stub, gateway.key).await;

    // Search: the gateway asks the swarm, and nobody mints anything for it.
    let report = alice.search.query_report("zebra").await;
    assert_eq!(report.results.len(), 1, "{report:?}");
    assert_eq!(report.results[0].content_id, content_id);
    assert!(!report.partial() && report.receipts.is_empty());
    let report = alice
        .search
        .query_private_report("nothingness")
        .await
        .unwrap();
    assert!(report.results.is_empty() && !report.partial());

    // Fetch: both clients at once share one swarm fetch.
    let (a, b) = tokio::join!(
        alice.search.fetch(&content_id),
        bob.search.fetch_private(&content_id)
    );
    assert_eq!(a.as_deref(), Some(bytes.as_slice()));
    assert_eq!(b.expect("bob"), bytes);
    assert_eq!(gateway.search.credits_earned(), 0);
    let absent = ContentId::compute(b"nowhere");
    let started = Instant::now();
    assert_eq!(alice.search.fetch(&absent).await, None);
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the gateway says it has nothing: {:?}",
        started.elapsed()
    );

    // Resolve, past a node that does not know the name.
    let record = alice.domains.resolve("zebra.pwb").await.expect("resolved");
    assert_eq!(record.target_content_id, content_id);
    let record = bob.domains.resolve_private("zebra.pwb").await.unwrap();
    assert_eq!(record.expect("resolved").owner, author.key);
    let started = Instant::now();
    assert!(alice.domains.resolve("unknown.pwb").await.is_none());
    assert!(started.elapsed() < Duration::from_secs(15));

    // Claims are refused.
    assert_eq!(
        alice.domains.claim("mine.pwb", content_id).unwrap_err(),
        ClaimError::PrivateMode
    );

    // Chat, both ways and between the two clients.
    alice
        .chat
        .send_via(&author.key, "hello", ChatRoute::Onion)
        .unwrap();
    assert_eq!(
        alice.chat.snapshot().error.as_deref(),
        Some(PRIVATE_ROUTE_NOTE)
    );
    until("author got the chat", || {
        received(&author, &alice.key, "hello")
    })
    .await;
    until("alice got the receipt", || {
        confirmed(&alice, &author.key, "hello")
    })
    .await;
    author.chat.send(&alice.key, "hi back").unwrap();
    until("alice got the answer", || {
        received(&alice, &author.key, "hi back")
    })
    .await;
    until("author got the receipt", || {
        confirmed(&author, &alice.key, "hi back")
    })
    .await;
    alice.chat.send(&bob.key, "psst").unwrap();
    until("bob got the chat", || received(&bob, &alice.key, "psst")).await;
    until("alice got bob's receipt", || {
        confirmed(&alice, &bob.key, "psst")
    })
    .await;

    // Room: history from the gateway, then posts in every direction.
    alice.rooms.join("lobby").unwrap();
    bob.rooms.join("lobby").unwrap();
    until("alice history", || in_lobby(&alice, "before the clients")).await;
    author.rooms.post("lobby", "from the author").unwrap();
    until("flood reaches clients", || {
        in_lobby(&alice, "from the author") && in_lobby(&bob, "from the author")
    })
    .await;
    alice.rooms.post("lobby", "from alice").unwrap();
    until("client post spreads", || {
        in_lobby(&author, "from alice") && in_lobby(&bob, "from alice")
    })
    .await;

    // Blog: the gateway subscribes for its client and passes history on.
    assert!(!gateway.blog.is_subscribed());
    alice.blog.subscribe().unwrap();
    until("gateway subscribed", || gateway.blog.is_subscribed()).await;
    until("old entry reaches alice", || in_blog(&alice, "Old news")).await;
    author.blog.post("Fresh", "live").unwrap();
    until("live entry reaches alice", || in_blog(&alice, "Fresh")).await;
    alice.blog.post("Mine", "private words").unwrap();
    until("client entry spreads", || in_blog(&author, "Mine")).await;

    // The clients were never recorded as peers.
    for node in [&gateway, &author, &other] {
        let table = node.engine.peer_table();
        let table = table.lock().unwrap();
        assert!(!table.contains_key(&alice.key) && !table.contains_key(&bob.key));
    }
}
