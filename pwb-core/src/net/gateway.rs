//! The gateway listener: a public node serving private clients over TCP.
//!
//! A connection gets nothing until its first frame proves an identity: an
//! unfragmented, signed Ping. That key is then the only one the connection may
//! speak for. The session lives in the stream hub alone, so a client is never
//! in the peer table, the routing table or any gossip.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::crypto::{DhKeypair, DhPublicKey, Keypair, PublicKey};
use crate::discovery::unix_time;
use crate::telemetry::Metrics;

use super::engine::PeerInfo;
use super::envelope::{self, ReplayGuard};
use super::messages::NetworkMessage;
use super::socks5::proxy_ip_allowed;
use super::stream::{
    self, read_frame, synthetic_addr, write_loop, StreamFrame, StreamHub, Throttle, PREAMBLE,
};

/// Largest message a client may send; everything it has to say is small.
const MAX_CLIENT_MESSAGE: usize = 128 * 1024;

/// Resource limits of a gateway listener.
#[derive(Debug, Clone)]
pub struct GatewayLimits {
    /// Concurrent connections.
    pub max_clients: usize,
    /// Concurrent connections per source IP. Loopback and private-range
    /// sources are exempt: behind an onion service or a container proxy every
    /// client arrives from the same local address.
    pub max_per_ip: usize,
    /// Connections that have not yet identified themselves.
    pub max_unbound: usize,
    /// Time from accept to the identifying Ping.
    pub hello_timeout: Duration,
    /// New connections accepted per second.
    pub accepts_per_sec: u32,
    /// Time to finish a frame once it has started.
    pub partial_frame_timeout: Duration,
    /// Time without any frame before the connection is closed.
    pub idle_timeout: Duration,
    /// Time one write may block.
    pub write_stall_timeout: Duration,
    /// Sustained inbound bytes per second and connection.
    pub bytes_per_sec: u64,
    /// Inbound byte burst per connection.
    pub byte_burst: u64,
    /// Inbound frames per second and connection.
    pub frames_per_sec: u32,
    /// Inbound frames per second over all connections.
    pub total_frames_per_sec: u32,
    /// Bytes queued towards one connection.
    pub queue_per_conn: usize,
    /// Bytes queued towards all connections.
    pub queue_total: usize,
}

impl Default for GatewayLimits {
    fn default() -> Self {
        Self {
            max_clients: 256,
            max_per_ip: 4,
            max_unbound: 32,
            hello_timeout: Duration::from_secs(10),
            accepts_per_sec: 20,
            partial_frame_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(120),
            write_stall_timeout: Duration::from_secs(60),
            bytes_per_sec: 1024 * 1024,
            byte_burst: 4 * 1024 * 1024,
            frames_per_sec: 1024,
            total_frames_per_sec: 4096,
            queue_per_conn: stream::QUEUE_PER_CONN,
            queue_total: stream::QUEUE_TOTAL,
        }
    }
}

/// What the listener shares with the engine.
pub(super) struct GatewayContext {
    pub(super) keypair: Keypair,
    pub(super) dh: DhKeypair,
    pub(super) peer_table: Arc<Mutex<HashMap<PublicKey, PeerInfo>>>,
    pub(super) replay: Arc<Mutex<ReplayGuard>>,
    pub(super) seq: Arc<AtomicU64>,
    pub(super) hub: Arc<StreamHub>,
    pub(super) inbound: mpsc::Sender<StreamFrame>,
    pub(super) metrics: Arc<Metrics>,
}

struct Shared {
    context: GatewayContext,
    limits: GatewayLimits,
    counts: Mutex<Counts>,
    frames: Mutex<Throttle>,
}

#[derive(Default)]
struct Counts {
    total: usize,
    unbound: usize,
    per_ip: HashMap<IpAddr, usize>,
}

/// One admitted connection's share of the limits, returned on drop.
struct Permit {
    shared: Arc<Shared>,
    ip: IpAddr,
    bound: bool,
}

impl Permit {
    fn admit(shared: &Arc<Shared>, ip: IpAddr) -> Option<Self> {
        let limits = &shared.limits;
        let mut counts = shared.counts.lock().unwrap();
        let from_ip = counts.per_ip.get(&ip).copied().unwrap_or(0);
        if counts.total >= limits.max_clients
            || counts.unbound >= limits.max_unbound
            || (!proxy_ip_allowed(ip) && from_ip >= limits.max_per_ip)
        {
            return None;
        }
        counts.total += 1;
        counts.unbound += 1;
        counts.per_ip.insert(ip, from_ip + 1);
        drop(counts);
        Some(Self {
            shared: Arc::clone(shared),
            ip,
            bound: false,
        })
    }

    fn bind(&mut self) {
        self.bound = true;
        self.shared.counts.lock().unwrap().unbound -= 1;
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut counts = self.shared.counts.lock().unwrap();
        counts.total -= 1;
        if !self.bound {
            counts.unbound -= 1;
        }
        if let Some(from_ip) = counts.per_ip.get_mut(&self.ip) {
            *from_ip -= 1;
            if *from_ip == 0 {
                counts.per_ip.remove(&self.ip);
            }
        }
    }
}

/// Accept clients until the task is aborted, which drops every connection.
pub(super) async fn listen(listener: TcpListener, context: GatewayContext, limits: GatewayLimits) {
    context.hub.set_total_limit(limits.queue_total);
    let rate = f64::from(limits.accepts_per_sec);
    let mut accepts = Throttle::new(rate, rate);
    let total = f64::from(limits.total_frames_per_sec);
    let shared = Arc::new(Shared {
        context,
        counts: Mutex::default(),
        frames: Mutex::new(Throttle::new(total, total)),
        limits,
    });
    let mut connections = JoinSet::new();
    loop {
        tokio::time::sleep(accepts.take(1.0, Instant::now())).await;
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            Some(_) = connections.join_next() => continue,
        };
        let Ok((socket, peer)) = accepted else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Some(permit) = Permit::admit(&shared, peer.ip().to_canonical()) else {
            shared.context.metrics.record_gateway_refused();
            continue;
        };
        let shared = Arc::clone(&shared);
        connections.spawn(async move {
            let _ = serve(socket, shared, permit).await;
        });
    }
}

fn refused(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, what.to_string())
}

/// Check the identifying frame and return the identity and Ping nonce.
fn identify(context: &GatewayContext, frame: &[u8]) -> io::Result<(PublicKey, u64)> {
    let envelope = envelope::decode_for(frame, &context.dh, unix_time())
        .map_err(|_| refused("invalid envelope"))?;
    if envelope.fragment.is_some() {
        return Err(refused("the first message must not be fragmented"));
    }
    let Ok(NetworkMessage::Ping { nonce }) = serde_json::from_slice(&envelope.payload) else {
        return Err(refused("the first message must be a Ping"));
    };
    let key = envelope.sender;
    if key == context.keypair.public || context.peer_table.lock().unwrap().contains_key(&key) {
        return Err(refused("this identity is already a network peer"));
    }
    if !context
        .replay
        .lock()
        .unwrap()
        .accept(&key, envelope.seq, Instant::now())
    {
        return Err(refused("replayed Ping"));
    }
    Ok((key, nonce))
}

/// The Pong that tells a client its session is up.
fn pong(context: &GatewayContext, key: &PublicKey, nonce: u64) -> io::Result<Vec<Vec<u8>>> {
    let recipient = DhPublicKey::from_ed25519(key).ok_or_else(|| refused("invalid key"))?;
    let bytes = serde_json::to_vec(&NetworkMessage::Pong { nonce })?;
    envelope::encode_for(
        &context.keypair,
        &recipient,
        context.seq.fetch_add(1, Ordering::Relaxed),
        unix_time(),
        &bytes,
    )
    .map_err(|_| refused("could not encode"))
}

async fn serve(mut socket: TcpStream, shared: Arc<Shared>, mut permit: Permit) -> io::Result<()> {
    let _ = socket.set_nodelay(true);
    let limits = &shared.limits;
    let context = &shared.context;
    let (key, nonce) = tokio::time::timeout(limits.hello_timeout, async {
        let mut preamble = [0u8; PREAMBLE.len()];
        socket.read_exact(&mut preamble).await?;
        if preamble != PREAMBLE {
            return Err(refused("bad preamble"));
        }
        socket.write_all(&PREAMBLE).await?;
        let frame = read_frame(&mut socket, limits.hello_timeout, limits.hello_timeout).await?;
        identify(context, &frame)
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    permit.bind();

    let addr = synthetic_addr();
    let queue = context.hub.open(addr, key, limits.queue_per_conn);
    let id = queue.id;
    for datagram in pong(context, &key, nonce)? {
        context.hub.send(&addr, datagram);
    }
    context.metrics.record_gateway_session();

    let (mut reader, mut writer) = socket.split();
    let read = async {
        let mut bytes = Throttle::new(limits.bytes_per_sec as f64, limits.byte_burst as f64);
        let per_sec = f64::from(limits.frames_per_sec);
        let mut frames = Throttle::new(per_sec, per_sec);
        loop {
            let datagram = read_frame(
                &mut reader,
                limits.idle_timeout,
                limits.partial_frame_timeout,
            )
            .await?;
            let Some((sender, total_len)) = envelope::peek(&datagram) else {
                return Err::<(), _>(refused("not an envelope"));
            };
            if sender != key {
                return Err(refused("a second identity on one connection"));
            }
            if total_len > MAX_CLIENT_MESSAGE {
                return Err(refused("message too large"));
            }
            // Delay, never drop: an unread socket pushes back on the sender.
            let now = Instant::now();
            let wait = bytes
                .take(datagram.len() as f64, now)
                .max(frames.take(1.0, now))
                .max(shared.frames.lock().unwrap().take(1.0, now));
            tokio::time::sleep(wait).await;
            let frame = StreamFrame {
                from: addr,
                key,
                datagram,
            };
            if context.inbound.send(frame).await.is_err() {
                return Ok(());
            }
        }
    };
    let outcome = tokio::select! {
        outcome = read => outcome,
        outcome = write_loop(&mut writer, &context.hub, queue, limits.write_stall_timeout) => outcome,
    };
    context.hub.close(&addr, id);
    outcome
}
