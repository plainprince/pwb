//! What the gateway listener refuses, spoken to it over raw TCP.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::envelope;
use super::stream::{read_frame, write_frame, PREAMBLE};
use super::{GatewayLimits, NetworkError, NetworkMessage, NodeConfig, NodeEngine, PeerInfo};
use crate::crypto::{DhPublicKey, Keypair, PublicKey};
use crate::discovery::unix_time;

const WAIT: Duration = Duration::from_secs(5);

async fn gateway(limits: GatewayLimits) -> (NodeEngine, SocketAddr) {
    gateway_as(Keypair::generate(), limits).await
}

async fn gateway_as(keypair: Keypair, limits: GatewayLimits) -> (NodeEngine, SocketAddr) {
    let engine = NodeEngine::new(NodeConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        keypair,
        bootstrap_peers: Vec::new(),
        stun_server: None,
        max_peers: 8,
        heartbeat_interval: Duration::from_secs(30),
    });
    engine.start().await.unwrap();
    let addr = engine
        .start_gateway("127.0.0.1:0".parse().unwrap(), limits)
        .await
        .unwrap();
    (engine, addr)
}

fn datagrams(from: &Keypair, to: PublicKey, seq: u64, message: &NetworkMessage) -> Vec<Vec<u8>> {
    envelope::encode_for(
        from,
        &DhPublicKey::from_ed25519(&to).unwrap(),
        seq,
        unix_time(),
        &serde_json::to_vec(message).unwrap(),
    )
    .unwrap()
}

fn ping(from: &Keypair, to: PublicKey, seq: u64) -> Vec<u8> {
    datagrams(from, to, seq, &NetworkMessage::Ping { nonce: seq }).remove(0)
}

/// Connect and exchange preambles.
async fn open(addr: SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(&PREAMBLE).await.unwrap();
    let mut answer = [0u8; 8];
    stream.read_exact(&mut answer).await.unwrap();
    assert_eq!(answer, PREAMBLE);
    stream
}

/// Open a session for `client`, proven by the Pong.
async fn session(addr: SocketAddr, client: &Keypair, gateway: PublicKey, seq: u64) -> TcpStream {
    let mut stream = open(addr).await;
    write_frame(&mut stream, &ping(client, gateway, seq), WAIT)
        .await
        .unwrap();
    read_frame(&mut stream, WAIT, WAIT).await.expect("pong");
    stream
}

/// Whether the gateway closes the connection (after whatever it had to say).
async fn closes(stream: &mut TcpStream) -> bool {
    tokio::time::timeout(WAIT, async {
        let mut buf = [0u8; 4096];
        while matches!(stream.read(&mut buf).await, Ok(1..)) {}
    })
    .await
    .is_ok()
}

async fn until(what: impl Fn() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !what() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition");
}

#[tokio::test]
async fn the_first_message_must_prove_an_unknown_identity() {
    let own = Keypair::generate();
    let (engine, addr) = gateway_as(own.clone(), GatewayLimits::default()).await;
    let key = engine.public_key();
    let client = Keypair::generate();

    let mut wrong = TcpStream::connect(addr).await.unwrap();
    wrong.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    assert!(closes(&mut wrong).await, "bad preamble");

    for first in [
        datagrams(&client, key, 1, &NetworkMessage::Pong { nonce: 1 }).remove(0),
        ping(&client, Keypair::generate().public, 2),
        ping(&own, key, 3),
        vec![0u8; 500],
    ] {
        let mut stream = open(addr).await;
        write_frame(&mut stream, &first, WAIT).await.unwrap();
        assert!(closes(&mut stream).await);
    }

    // A key that is already a network peer cannot also be a client.
    let peer = Keypair::generate();
    engine.add_peer(PeerInfo {
        public_key: peer.public,
        last_seen: Instant::now(),
        address: "127.0.0.1:9".parse().unwrap(),
        reputation: 0,
    });
    let mut stream = open(addr).await;
    write_frame(&mut stream, &ping(&peer, key, 4), WAIT)
        .await
        .unwrap();
    assert!(closes(&mut stream).await);

    // A replayed Ping cannot take over a session.
    let first = ping(&client, key, 5);
    let mut real = open(addr).await;
    write_frame(&mut real, &first, WAIT).await.unwrap();
    read_frame(&mut real, WAIT, WAIT).await.expect("pong");
    let mut replay = open(addr).await;
    write_frame(&mut replay, &first, WAIT).await.unwrap();
    assert!(closes(&mut replay).await);
    assert!(engine.is_gateway_client(&client.public));
    engine.stop().await;
    assert!(closes(&mut real).await, "stop drops sessions");
}

#[tokio::test]
async fn a_session_speaks_for_one_identity_in_small_messages() {
    let (engine, addr) = gateway(GatewayLimits::default()).await;
    let key = engine.public_key();

    let client = Keypair::generate();
    let mut stream = session(addr, &client, key, 1).await;
    write_frame(&mut stream, &ping(&Keypair::generate(), key, 2), WAIT)
        .await
        .unwrap();
    assert!(closes(&mut stream).await, "second identity");
    until(|| !engine.is_gateway_client(&client.public)).await;

    let client = Keypair::generate();
    let mut stream = session(addr, &client, key, 1).await;
    let big = NetworkMessage::SearchQuery {
        query: "x".repeat(200 * 1024),
        sender: client.public,
    };
    write_frame(&mut stream, &datagrams(&client, key, 2, &big)[0], WAIT)
        .await
        .unwrap();
    assert!(closes(&mut stream).await, "over 128 KiB");

    let mut stream = session(addr, &client, key, 3).await;
    stream.write_all(&[0xff, 0xff]).await.unwrap();
    assert!(closes(&mut stream).await, "bad frame length");
}

#[tokio::test]
async fn a_relayed_message_gets_the_session_address_as_its_origin() {
    let (engine, addr) = gateway(GatewayLimits::default()).await;
    let key = engine.public_key();
    let client = Keypair::generate();
    let target = Keypair::generate().public;
    let mut inbox = engine.subscribe();
    let mut stream = session(addr, &client, key, 1).await;

    let relay = |origin, target| NetworkMessage::RelayDeliver {
        origin,
        origin_addr: "203.0.113.5:53".parse().unwrap(),
        target,
        datagrams: Vec::new(),
    };
    // Speaking for someone else, or relaying to the gateway itself, is
    // dropped; an honest one has its address replaced.
    let messages = [
        relay(Keypair::generate().public, target),
        relay(client.public, key),
        relay(client.public, target),
    ];
    for (seq, message) in (2..).zip(&messages) {
        for datagram in datagrams(&client, key, seq, message) {
            write_frame(&mut stream, &datagram, WAIT).await.unwrap();
        }
    }
    let (from, message) = tokio::time::timeout(WAIT, inbox.recv())
        .await
        .unwrap()
        .unwrap();
    let NetworkMessage::RelayDeliver {
        origin,
        origin_addr,
        target: sent_to,
        ..
    } = message
    else {
        panic!("{message:?}");
    };
    assert_eq!((origin, sent_to), (client.public, target));
    assert!(super::is_stream_addr(&origin_addr));
    assert_eq!(origin_addr, from);
    assert_eq!(engine.metrics().snapshot().stream_messages_refused, 2);
}

#[tokio::test]
async fn connection_limits_and_timeouts_are_enforced() {
    let (engine, addr) = gateway(GatewayLimits {
        max_clients: 2,
        max_unbound: 1,
        // Loopback is exempt from the per-IP limit.
        max_per_ip: 1,
        hello_timeout: Duration::from_millis(500),
        idle_timeout: Duration::from_secs(1),
        ..GatewayLimits::default()
    })
    .await;
    let key = engine.public_key();

    // A connection that never identifies itself occupies the unbound slot
    // until the hello deadline.
    let mut silent = open(addr).await;
    let mut second = TcpStream::connect(addr).await.unwrap();
    let _ = second.write_all(&PREAMBLE).await;
    assert!(closes(&mut second).await, "unbound limit");
    let started = Instant::now();
    assert!(closes(&mut silent).await, "hello timeout");
    assert!(started.elapsed() < Duration::from_secs(4));

    let (a, b) = (Keypair::generate(), Keypair::generate());
    let mut first = session(addr, &a, key, 1).await;
    let _second = session(addr, &b, key, 1).await;
    let mut third = TcpStream::connect(addr).await.unwrap();
    let _ = third.write_all(&PREAMBLE).await;
    assert!(closes(&mut third).await, "client limit");

    assert!(closes(&mut first).await, "idle timeout");
    until(|| !engine.is_gateway_client(&a.public)).await;
}

#[tokio::test]
async fn a_reconnect_replaces_the_session_and_inbound_is_throttled_not_dropped() {
    let (engine, addr) = gateway(GatewayLimits {
        frames_per_sec: 20,
        ..GatewayLimits::default()
    })
    .await;
    let key = engine.public_key();
    let client = Keypair::generate();
    let mut old = session(addr, &client, key, 1).await;
    let mut new = session(addr, &client, key, 2).await;
    assert!(closes(&mut old).await);
    assert!(engine.is_gateway_client(&client.public));

    let mut inbox = engine.subscribe();
    let started = Instant::now();
    for seq in 3..43 {
        write_frame(&mut new, &ping(&client, key, seq), WAIT)
            .await
            .unwrap();
    }
    for _ in 0..40 {
        tokio::time::timeout(WAIT, inbox.recv())
            .await
            .unwrap()
            .unwrap();
    }
    assert!(started.elapsed() >= Duration::from_millis(800));
}

#[tokio::test]
async fn a_gateway_needs_a_started_public_engine() {
    let engine = NodeEngine::new(NodeConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        keypair: Keypair::generate(),
        bootstrap_peers: Vec::new(),
        stun_server: None,
        max_peers: 8,
        heartbeat_interval: Duration::from_secs(30),
    });
    let listen = "127.0.0.1:0".parse().unwrap();
    assert!(matches!(
        engine.start_gateway(listen, GatewayLimits::default()).await,
        Err(NetworkError::Io(_))
    ));
}
