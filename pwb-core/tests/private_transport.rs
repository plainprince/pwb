//! Private mode end to end on loopback: private clients reach a gateway only
//! through a SOCKS5 stub.

#[path = "support/socks_stub.rs"]
mod socks_stub;

use std::net::SocketAddr;
use std::time::Duration;

use pwb_core::crypto::{ContentId, Keypair, PublicKey};
use pwb_core::net::{
    is_stream_addr, peer_exchange_loop, GatewayLimits, GatewaySpec, NetworkError, NetworkMessage,
    NodeConfig, NodeEngine, PrivateConfig, SendFlags, GOSSIP_FANOUT,
};
use socks_stub::SocksStub;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::timeout;

const HOST: &str = "gateway.test.onion";
const PORT: u16 = 7930;
const WAIT: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_millis(500);

type Inbox = mpsc::Receiver<(SocketAddr, NetworkMessage)>;

struct Public {
    engine: NodeEngine,
    key: PublicKey,
    udp: SocketAddr,
}

async fn public_node() -> Public {
    let keypair = Keypair::generate();
    let key = keypair.public;
    let engine = NodeEngine::new(NodeConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        keypair,
        bootstrap_peers: Vec::new(),
        stun_server: None,
        max_peers: 32,
        heartbeat_interval: Duration::from_secs(30),
    });
    engine.start().await.unwrap();
    let udp = engine.local_addr().unwrap().unwrap();
    Public { engine, key, udp }
}

/// A gateway reachable through the stub as `HOST:PORT`.
async fn gateway(stub: &SocksStub) -> Public {
    let node = public_node().await;
    let bound = node
        .engine
        .start_gateway("127.0.0.1:0".parse().unwrap(), GatewayLimits::default())
        .await
        .unwrap();
    stub.route(HOST, PORT, bound);
    node
}

fn config(stub: &SocksStub, host: &str, port: u16, key: PublicKey) -> PrivateConfig {
    PrivateConfig {
        proxy: stub.addr,
        gateways: vec![GatewaySpec {
            host: host.to_string(),
            port,
            public_key: key,
        }],
    }
}

async fn private_node(stub: &SocksStub, gateway: &Public) -> (NodeEngine, PublicKey) {
    let keypair = Keypair::generate();
    let key = keypair.public;
    let engine =
        NodeEngine::new_private(keypair, config(stub, HOST, PORT, gateway.key)).expect("config");
    engine.start().await.unwrap();
    engine.connect_gateways(WAIT).await.expect("gateway");
    (engine, key)
}

/// The next message matching `pick`, ignoring everything else.
async fn expect<T>(inbox: &mut Inbox, pick: impl Fn(&NetworkMessage) -> Option<T>) -> T {
    timeout(WAIT, async {
        loop {
            let (_, message) = inbox.recv().await.expect("engine alive");
            if let Some(found) = pick(&message) {
                return found;
            }
        }
    })
    .await
    .expect("message did not arrive")
}

async fn expect_from(
    inbox: &mut Inbox,
    pick: impl Fn(&NetworkMessage) -> bool,
) -> (SocketAddr, NetworkMessage) {
    timeout(WAIT, async {
        loop {
            let (from, message) = inbox.recv().await.expect("engine alive");
            if pick(&message) {
                return (from, message);
            }
        }
    })
    .await
    .expect("message did not arrive")
}

/// Everything that arrives within a short quiet period.
async fn drain(inbox: &mut Inbox) -> Vec<NetworkMessage> {
    let mut seen = Vec::new();
    while let Ok(Some((_, message))) = timeout(QUIET, inbox.recv()).await {
        seen.push(message);
    }
    seen
}

fn chat(sender: PublicKey, text: &str) -> NetworkMessage {
    NetworkMessage::Chat {
        sender,
        id: rand::random(),
        sent_at: 1,
        text: text.to_string(),
    }
}

fn chat_text(message: &NetworkMessage) -> Option<String> {
    match message {
        NetworkMessage::Chat { text, .. } => Some(text.clone()),
        _ => None,
    }
}

fn say(engine: &NodeEngine, to: PublicKey, text: &str) {
    engine
        .send_to_with(&to, chat(engine.public_key(), text), SendFlags::E2EE)
        .expect("send");
}

fn assert_never_recorded(node: &NodeEngine, clients: &[PublicKey]) {
    let table = node.peer_table();
    let table = table.lock().unwrap();
    for client in clients {
        assert!(!table.contains_key(client), "client in the peer table");
    }
    assert!(table.values().all(|p| !is_stream_addr(&p.address)));
    let routing = node.routing_table();
    let routing = routing.lock().unwrap();
    for contact in routing.iter() {
        assert!(!clients.contains(&contact.public_key), "client is routable");
        assert!(!is_stream_addr(&contact.address));
    }
}

#[tokio::test]
async fn a_private_engine_connects_only_through_the_proxy() {
    let stub = SocksStub::start().await;
    let gw = gateway(&stub).await;
    let (client, client_key) = private_node(&stub, &gw).await;

    assert!(client.is_private() && !gw.engine.is_private());
    assert!(client.local_addr().is_none(), "no UDP socket");
    assert!(client.advertised_addr().is_none());
    assert!(client.discovery_addr().is_none());

    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].atyp, 3, "the name goes to the proxy unresolved");
    assert_eq!((requests[0].host.as_str(), requests[0].port), (HOST, PORT));
    assert_eq!(requests[0].methods, [0, 2]);
    assert_eq!(requests[0].user.as_ref().unwrap().len(), 32);

    let table = client.peer_table();
    let peers: Vec<_> = table.lock().unwrap().values().cloned().collect();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].public_key, gw.key);
    assert!(is_stream_addr(&peers[0].address));

    assert!(gw.engine.is_gateway_client(&client_key));
    assert!(!client.is_gateway_client(&gw.key));
    assert!(gw.engine.gossip_targets(None, GOSSIP_FANOUT).is_empty());
    assert_eq!(
        gw.engine.flood_targets(None, GOSSIP_FANOUT),
        vec![client_key]
    );
    assert_never_recorded(&gw.engine, &[client_key]);

    // The client can be dialled (answered over the session), with the longer
    // private timeout.
    assert_eq!(client.timeout(Duration::from_secs(1)).as_secs(), 20);
    assert_eq!(gw.engine.timeout(Duration::from_secs(1)).as_secs(), 1);
    client
        .dial(peers[0].address, gw.key, WAIT)
        .await
        .expect("ping over the session");

    // Everything that would reach the network another way refuses.
    let other = Keypair::generate().public;
    let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let refused = |result: Result<(), NetworkError>| {
        assert!(
            matches!(result, Err(NetworkError::PrivateMode(_))),
            "{result:?}"
        );
    };
    refused(client.connect_to(addr, other).map(drop));
    refused(client.dial(addr, other, WAIT).await.map(drop));
    refused(client.dial_resilient(addr, other, WAIT).await.map(drop));
    refused(client.hole_punch(other, WAIT).await.map(drop));
    refused(
        client
            .connect_via_relay(gw.key, other, addr, WAIT)
            .await
            .map(drop),
    );
    let hop = client.onion_key();
    refused(client.send_onion_to(addr, &[hop; 3], &NetworkMessage::Ping { nonce: 1 }));
    refused(
        client
            .send_onion_request(&[hop; 3], &NetworkMessage::Ping { nonce: 1 }, WAIT)
            .await
            .map(drop),
    );
    refused(
        client
            .start_gateway("127.0.0.1:0".parse().unwrap(), GatewayLimits::default())
            .await
            .map(drop),
    );
    client.add_peer(pwb_core::net::PeerInfo {
        public_key: other,
        last_seen: std::time::Instant::now(),
        address: addr,
        reputation: 0,
    });
    assert!(client.get_peer(&other).is_none());
    assert_eq!(client.announce_peer_table_now(client_key), 0);
}

#[tokio::test]
async fn a_dead_proxy_fails_closed_and_recovers() {
    // The gateway is named by a literal address with live canaries on it: a
    // direct TCP connection or datagram would land there.
    let (tcp, udp, port) = canaries().await;

    let stub = SocksStub::start().await;
    let gw = gateway(&stub).await;
    let real = stub_target(&stub, &gw, "127.0.0.1", port).await;
    stub.stop().await;

    let client = NodeEngine::new_private(
        Keypair::generate(),
        config(&stub, "127.0.0.1", port, gw.key),
    )
    .unwrap();
    client.start().await.unwrap();
    assert!(matches!(
        client.connect_gateways(Duration::from_secs(2)).await,
        Err(NetworkError::Timeout)
    ));
    assert!(client
        .send_to(&gw.key, NetworkMessage::Ping { nonce: 1 })
        .is_err());
    assert_silent(&tcp, &udp).await;

    stub.restart().await;
    client.connect_gateways(WAIT).await.expect("recovers");
    let mut inbox = gw.engine.subscribe();
    say(&client, gw.key, "one");
    assert_eq!(expect(&mut inbox, chat_text).await, "one");

    // Losing the proxy mid-session loses the traffic and nothing else.
    stub.stop().await;
    tokio::time::sleep(QUIET).await;
    let _ = client.send_to(&gw.key, chat(client.public_key(), "lost"));
    let _ = client.send_to_addr(real, NetworkMessage::Ping { nonce: 2 });
    let _ = client.send_to(
        &Keypair::generate().public,
        NetworkMessage::Ping { nonce: 3 },
    );
    assert!(drain(&mut inbox)
        .await
        .iter()
        .all(|m| chat_text(m).is_none()));
    assert_silent(&tcp, &udp).await;

    stub.restart().await;
    timeout(WAIT, async {
        while client
            .send_to(&gw.key, chat(client.public_key(), "two"))
            .is_err()
            || timeout(QUIET, expect(&mut inbox, chat_text)).await.is_err()
        {
            tokio::time::sleep(QUIET).await;
        }
    })
    .await
    .expect("reconnects");
    assert_silent(&tcp, &udp).await;
}

/// A TCP listener and a UDP socket on one port number.
async fn canaries() -> (TcpListener, UdpSocket, u16) {
    loop {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        // Taken for UDP by someone else: draw another.
        if let Ok(udp) = UdpSocket::bind(("127.0.0.1", port)).await {
            return (tcp, udp, port);
        }
    }
}

/// Route a second name for the gateway and return its UDP address.
async fn stub_target(stub: &SocksStub, gw: &Public, host: &str, port: u16) -> SocketAddr {
    let bound = gw
        .engine
        .start_gateway("127.0.0.1:0".parse().unwrap(), GatewayLimits::default())
        .await
        .unwrap();
    stub.route(host, port, bound);
    gw.udp
}

async fn assert_silent(tcp: &TcpListener, udp: &UdpSocket) {
    assert!(
        timeout(QUIET, tcp.accept()).await.is_err(),
        "a direct TCP connection"
    );
    let mut buf = [0u8; 64];
    assert!(udp.try_recv_from(&mut buf).is_err(), "a direct datagram");
}

#[tokio::test]
async fn chat_reaches_nodes_and_clients_without_exposing_clients() {
    let stub = SocksStub::start().await;
    let gw = gateway(&stub).await;
    let third = public_node().await;
    third.engine.dial(gw.udp, gw.key, WAIT).await.unwrap();
    let (one, one_key) = private_node(&stub, &gw).await;
    let (two, two_key) = private_node(&stub, &gw).await;

    let mut third_inbox = third.engine.subscribe();
    let mut one_inbox = one.subscribe();
    let mut two_inbox = two.subscribe();

    // Client to a node it has never seen, and back.
    say(&one, third.key, "hello");
    assert_eq!(expect(&mut third_inbox, chat_text).await, "hello");
    say(&third.engine, one_key, "hi");
    assert_eq!(expect(&mut one_inbox, chat_text).await, "hi");
    assert!(
        one.get_peer(&third.key).is_none(),
        "only gateways are peers"
    );
    assert_eq!(
        one.relay_routes().lock().unwrap().get(&third.key),
        Some(&gw.key)
    );

    // Client to client.
    say(&one, two_key, "psst");
    assert_eq!(expect(&mut two_inbox, chat_text).await, "psst");
    say(&two, one_key, "yes");
    assert_eq!(expect(&mut one_inbox, chat_text).await, "yes");

    // Peer exchange between the public nodes never mentions a client.
    let gossip = [
        tokio::spawn(peer_exchange_loop(
            gw.engine.clone(),
            gw.key,
            Duration::from_millis(100),
        )),
        tokio::spawn(peer_exchange_loop(
            third.engine.clone(),
            third.key,
            Duration::from_millis(100),
        )),
    ];
    let exchanged = drain_for(&mut third_inbox, Duration::from_secs(1)).await;
    gossip.iter().for_each(|task| task.abort());
    let mut lists = 0;
    for message in exchanged {
        if let NetworkMessage::PeerExchange { peers, .. } = message {
            lists += 1;
            for (addr, key) in peers {
                assert!(key != one_key && key != two_key);
                assert!(!is_stream_addr(&addr));
            }
        }
    }
    assert!(lists > 0, "the exchange ran");
    assert_never_recorded(&gw.engine, &[one_key, two_key]);
    assert_never_recorded(&third.engine, &[one_key, two_key]);
    let ranked = gw.engine.ranked_direct_keys_including_avoided();
    assert_eq!(ranked, vec![third.key]);
}

async fn drain_for(inbox: &mut Inbox, period: Duration) -> Vec<NetworkMessage> {
    let mut seen = Vec::new();
    let _ = timeout(period, async {
        while let Some((_, message)) = inbox.recv().await {
            seen.push(message);
        }
    })
    .await;
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_are_answered_over_the_session_up_to_a_near_cap_artifact() {
    let stub = SocksStub::start().await;
    let gw = gateway(&stub).await;
    let (client, client_key) = private_node(&stub, &gw).await;
    let mut gw_inbox = gw.engine.subscribe();
    let mut client_inbox = client.subscribe();

    let bytes: Vec<u8> = (0..900 * 1024).map(|_| rand::random()).collect();
    let content_id = ContentId::compute(&bytes);
    client
        .send_to(&gw.key, NetworkMessage::FetchArtifact { content_id })
        .unwrap();
    let (from, _) = expect_from(&mut gw_inbox, |m| {
        matches!(m, NetworkMessage::FetchArtifact { .. })
    })
    .await;
    assert!(is_stream_addr(&from));
    assert_eq!(gw.engine.gateway_client_at(from), Some(client_key));
    gw.engine
        .send_to_addr(
            from,
            NetworkMessage::ArtifactResponse {
                content_id,
                bundle_bytes: bytes.clone(),
            },
        )
        .unwrap();
    // Thousands of signed datagrams: slow in an unoptimised build.
    let started = std::time::Instant::now();
    let received = timeout(Duration::from_secs(90), async {
        loop {
            if let Some((_, NetworkMessage::ArtifactResponse { bundle_bytes, .. })) =
                client_inbox.recv().await
            {
                return bundle_bytes;
            }
        }
    })
    .await
    .expect("artifact");
    eprintln!("artifact took {:?}", started.elapsed());
    assert_eq!(received, bytes);

    client
        .send_to(
            &gw.key,
            NetworkMessage::SearchQuery {
                query: "plain".to_string(),
                sender: client_key,
            },
        )
        .unwrap();
    let (from, _) = expect_from(&mut gw_inbox, |m| {
        matches!(m, NetworkMessage::SearchQuery { .. })
    })
    .await;
    gw.engine
        .send_to_addr(
            from,
            NetworkMessage::SearchResponse {
                query: "plain".to_string(),
                results: Vec::new(),
            },
        )
        .unwrap();
    expect(&mut client_inbox, |m| {
        matches!(m, NetworkMessage::SearchResponse { .. }).then_some(())
    })
    .await;
}

#[tokio::test]
async fn room_and_blog_floods_include_clients_and_claims_do_not() {
    let stub = SocksStub::start().await;
    let gw = gateway(&stub).await;
    let (client, client_key) = private_node(&stub, &gw).await;
    let mut inbox = client.subscribe();

    let subscribe = NetworkMessage::RoomSubscribe {
        sender: gw.key,
        room: "lobby".to_string(),
        subscribed: true,
    };
    let is_subscribe =
        |m: &NetworkMessage| matches!(m, NetworkMessage::RoomSubscribe { .. }).then_some(());
    gw.engine
        .broadcast_gossip(subscribe.clone(), GOSSIP_FANOUT)
        .unwrap();
    expect(&mut inbox, is_subscribe).await;
    gw.engine.broadcast(subscribe).unwrap();
    expect(&mut inbox, is_subscribe).await;

    gw.engine
        .broadcast(NetworkMessage::RegistrySyncRequest { sender: gw.key })
        .unwrap();
    assert!(drain(&mut inbox).await.is_empty());

    // The client's own flood goes to its gateway.
    let mut gw_inbox = gw.engine.subscribe();
    client
        .broadcast_gossip(
            NetworkMessage::BlogSubscribe {
                sender: client_key,
                subscribed: true,
            },
            GOSSIP_FANOUT,
        )
        .unwrap();
    expect(&mut gw_inbox, |m| {
        matches!(m, NetworkMessage::BlogSubscribe { .. }).then_some(())
    })
    .await;
}

#[tokio::test]
async fn both_sides_drop_what_the_other_may_not_send() {
    let stub = SocksStub::start().await;
    let gw = gateway(&stub).await;
    let (client, client_key) = private_node(&stub, &gw).await;
    let mut gw_inbox = gw.engine.subscribe();
    let mut client_inbox = client.subscribe();
    let canary = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let canary_addr = canary.local_addr().unwrap();
    let stranger = Keypair::generate().public;

    let poison = |sender| NetworkMessage::PeerExchange {
        peers: vec![(canary_addr, stranger)],
        sender_pubkey: sender,
    };
    let nodes = |sender| NetworkMessage::Nodes {
        target: [0; 32],
        peers: vec![(canary_addr, stranger)],
        sender,
    };

    // From the gateway: addresses and requests are dropped.
    for message in [
        poison(gw.key),
        nodes(gw.key),
        NetworkMessage::FindNode {
            target: [0; 32],
            sender: gw.key,
        },
        NetworkMessage::PunchSignal {
            from: stranger,
            from_addr: canary_addr,
        },
        NetworkMessage::FetchArtifact {
            content_id: ContentId::compute(b"x"),
        },
    ] {
        gw.engine.send_to(&client_key, message).unwrap();
    }
    say(&gw.engine, client_key, "marker");
    let seen = drain(&mut client_inbox).await;
    assert_eq!(
        seen.iter()
            .filter(|m| !matches!(m, NetworkMessage::Pong { .. }))
            .count(),
        1,
        "{seen:?}"
    );

    // From the client: nothing that could poison the gateway.
    for message in [
        poison(client_key),
        nodes(client_key),
        NetworkMessage::FindNode {
            target: [0; 32],
            sender: client_key,
        },
        NetworkMessage::ReturnKeyRegister {
            return_key: [7; 32],
            ttl_secs: 60,
        },
        NetworkMessage::PunchRequest { target: stranger },
    ] {
        client.send_to(&gw.key, message).unwrap();
    }
    say(&client, gw.key, "marker");
    let seen = drain(&mut gw_inbox).await;
    assert_eq!(seen.len(), 1, "{seen:?}");

    assert!(client.get_peer(&stranger).is_none());
    assert!(gw.engine.get_peer(&stranger).is_none());
    assert!(gw.engine.metrics().snapshot().stream_messages_refused >= 5);
    assert!(client.metrics().snapshot().stream_messages_refused >= 5);
    let mut buf = [0u8; 2048];
    assert!(canary.try_recv_from(&mut buf).is_err());
}

#[tokio::test]
async fn a_slow_link_still_connects_and_answers() {
    let stub = SocksStub::start().await;
    let gw = gateway(&stub).await;
    stub.set_delay(Duration::from_millis(1500));
    let client =
        NodeEngine::new_private(Keypair::generate(), config(&stub, HOST, PORT, gw.key)).unwrap();
    client.start().await.unwrap();
    let peers = client
        .connect_gateways(Duration::from_secs(30))
        .await
        .expect("connects over a 3 s round trip");
    let started = std::time::Instant::now();
    client
        .dial(
            peers[0].address,
            gw.key,
            client.timeout(Duration::from_secs(2)),
        )
        .await
        .expect("round trip within the private timeout");
    assert!(started.elapsed() >= Duration::from_secs(3));
    let mut inbox = client.subscribe();
    say(&gw.engine, client.public_key(), "late");
    assert_eq!(expect(&mut inbox, chat_text).await, "late");
}

#[tokio::test]
async fn a_wrong_gateway_key_never_becomes_a_session() {
    let stub = SocksStub::start().await;
    let gw = gateway(&stub).await;
    let client = NodeEngine::new_private(
        Keypair::generate(),
        config(&stub, HOST, PORT, Keypair::generate().public),
    )
    .unwrap();
    client.start().await.unwrap();
    assert!(client
        .connect_gateways(Duration::from_secs(2))
        .await
        .is_err());
    assert!(client.peer_table().lock().unwrap().is_empty());
    assert!(!gw.engine.is_gateway_client(&client.public_key()));
    client.stop().await;
}
