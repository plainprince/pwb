//! The direct-egress latch. It is process-wide and one-way, so it has a test
//! binary to itself and a single test.

#[path = "support/socks_stub.rs"]
mod socks_stub;

use std::net::SocketAddr;
use std::time::Duration;

use pwb_core::crypto::Keypair;
use pwb_core::discovery::{DiscoveryConfig, DiscoveryService};
use pwb_core::net::egress::{direct_forbidden, forbid_direct};
use pwb_core::net::{
    resolve_bootstrap_peer, CellChannel, GatewayLimits, GatewaySpec, NodeConfig, NodeEngine,
    PrivateConfig,
};
use pwb_core::stun::discover_mapped_address;
use socks_stub::SocksStub;
use tokio::net::UdpSocket;

fn engine() -> NodeEngine {
    NodeEngine::new(NodeConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        keypair: Keypair::generate(),
        bootstrap_peers: Vec::new(),
        stun_server: None,
        max_peers: 8,
        heartbeat_interval: Duration::from_secs(30),
    })
}

#[tokio::test]
async fn after_the_latch_only_the_proxied_path_works() {
    // Set up what has to exist beforehand: a gateway and a STUN canary.
    let stub = SocksStub::start().await;
    let gateway = engine();
    gateway.start().await.unwrap();
    let bound = gateway
        .start_gateway("127.0.0.1:0".parse().unwrap(), GatewayLimits::default())
        .await
        .unwrap();
    stub.route("gateway.test.onion", 7930, bound);
    let canary = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let canary_addr = canary.local_addr().unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    assert!(!direct_forbidden());
    forbid_direct();
    assert!(direct_forbidden());

    assert!(engine().start().await.is_err(), "UDP bind");
    let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
    assert!(CellChannel::bind(local).await.is_err(), "cell channel");
    let discovery = DiscoveryConfig {
        listen_port: 1,
        bind_port: 0,
        beacon_interval: Duration::from_secs(1),
        max_age: Duration::from_secs(60),
    };
    assert!(
        DiscoveryService::bind(discovery, Keypair::generate())
            .await
            .is_err(),
        "discovery"
    );
    assert!(
        discover_mapped_address(&socket, canary_addr, Duration::from_millis(300))
            .await
            .is_none(),
        "STUN"
    );
    let mut buf = [0u8; 64];
    assert!(canary.try_recv_from(&mut buf).is_err(), "no STUN request");

    let key = Keypair::generate().public.to_hex();
    assert!(
        resolve_bootstrap_peer(&format!("localhost:7921/{key}"), None)
            .await
            .is_none(),
        "name lookup"
    );
    assert!(
        resolve_bootstrap_peer(&format!("127.0.0.1:7921/{key}"), None)
            .await
            .is_some(),
        "a literal needs no lookup"
    );

    let client = NodeEngine::new_private(
        Keypair::generate(),
        PrivateConfig {
            proxy: stub.addr,
            gateways: vec![GatewaySpec {
                host: "gateway.test.onion".to_string(),
                port: 7930,
                public_key: gateway.public_key(),
            }],
        },
    )
    .unwrap();
    client.start().await.unwrap();
    client
        .connect_gateways(Duration::from_secs(10))
        .await
        .expect("private mode needs no direct path");
}
