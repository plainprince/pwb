//! Envelope datagrams over TCP: the transport between a private client and a
//! gateway.
//!
//! Both sides open with [`PREAMBLE`]; after that the stream is a sequence of
//! frames, each a `u16` big-endian length followed by one unchanged envelope
//! datagram. Anything else closes the connection.
//!
//! A live connection is known to the rest of the engine by a synthetic address
//! in the discard prefix `100::/64` with port 0. Port 0 keeps older nodes from
//! re-gossiping it, and [`is_stream_addr`] keeps it out of everything that
//! would treat it as a real endpoint. [`StreamHub`] maps those addresses to
//! the bounded output queue of each connection; it is the only place a gateway
//! client is known, deliberately separate from the peer and routing tables.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rand::rngs::OsRng;
use rand::RngCore;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

use crate::crypto::PublicKey;

use super::envelope::MAX_DATAGRAM_SIZE;
use super::messages::NetworkMessage;

/// Sent by both ends before the first frame.
pub(super) const PREAMBLE: [u8; 8] = *b"PWBGW01\n";
/// Frames queued from all connections towards the receiver loop.
pub(super) const INBOUND_FRAMES: usize = 1024;
/// Default bytes queued towards one connection.
pub(super) const QUEUE_PER_CONN: usize = 16 * 1024 * 1024;
/// Default bytes queued towards all connections together.
pub(super) const QUEUE_TOTAL: usize = 256 * 1024 * 1024;

/// A datagram read from a session, on its way to the receiver loop.
pub(super) struct StreamFrame {
    pub(super) from: SocketAddr,
    /// The identity the session is bound to; nothing else is accepted on it.
    pub(super) key: PublicKey,
    pub(super) datagram: Vec<u8>,
}

/// A fresh synthetic address for one stream endpoint.
pub(super) fn synthetic_addr() -> SocketAddr {
    let id = OsRng.next_u64().to_be_bytes();
    let mut octets = [0u8; 16];
    octets[0] = 0x01;
    octets[8..].copy_from_slice(&id);
    SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), 0)
}

/// Whether `addr` names a stream connection rather than a network endpoint.
pub fn is_stream_addr(addr: &SocketAddr) -> bool {
    matches!(addr.ip(), IpAddr::V6(ip) if ip.segments()[..4] == [0x0100, 0, 0, 0])
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

fn timed_out(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, what.to_string())
}

/// Read one frame. The first byte may take `idle`; once a frame has started,
/// the rest of it must arrive within `partial`.
pub(super) async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    idle: Duration,
    partial: Duration,
) -> io::Result<Vec<u8>> {
    let mut header = [0u8; 2];
    tokio::time::timeout(idle, reader.read_exact(&mut header[..1]))
        .await
        .map_err(|_| timed_out("stream idle"))??;
    tokio::time::timeout(partial, async {
        reader.read_exact(&mut header[1..]).await?;
        let len = usize::from(u16::from_be_bytes(header));
        if len == 0 || len > MAX_DATAGRAM_SIZE {
            return Err(invalid("bad frame length"));
        }
        let mut frame = vec![0u8; len];
        reader.read_exact(&mut frame).await?;
        Ok(frame)
    })
    .await
    .map_err(|_| timed_out("partial frame"))?
}

/// Write one datagram as a frame, giving up after `stall`.
pub(super) async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    datagram: &[u8],
    stall: Duration,
) -> io::Result<()> {
    let len = u16::try_from(datagram.len())
        .ok()
        .filter(|len| *len > 0 && usize::from(*len) <= MAX_DATAGRAM_SIZE)
        .ok_or_else(|| invalid("bad frame length"))?;
    let mut frame = Vec::with_capacity(datagram.len() + 2);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(datagram);
    tokio::time::timeout(stall, writer.write_all(&frame))
        .await
        .map_err(|_| timed_out("write stalled"))?
}

struct Session {
    id: u64,
    key: PublicKey,
    queue: mpsc::UnboundedSender<Vec<u8>>,
    queued: usize,
    limit: usize,
}

#[derive(Default)]
struct HubState {
    sessions: HashMap<SocketAddr, Session>,
    by_key: HashMap<PublicKey, SocketAddr>,
    queued: usize,
    next_id: u64,
}

impl HubState {
    fn remove(&mut self, addr: &SocketAddr) {
        if let Some(session) = self.sessions.remove(addr) {
            self.queued -= session.queued;
            if self.by_key.get(&session.key) == Some(addr) {
                self.by_key.remove(&session.key);
            }
        }
    }
}

/// The writer's end of one session.
pub(super) struct OutQueue {
    pub(super) addr: SocketAddr,
    pub(super) id: u64,
    datagrams: mpsc::UnboundedReceiver<Vec<u8>>,
}

/// Every live stream session, by synthetic address and by identity.
pub(super) struct StreamHub {
    state: Mutex<HubState>,
    total_limit: Mutex<usize>,
    live: watch::Sender<usize>,
}

impl Default for StreamHub {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            total_limit: Mutex::new(QUEUE_TOTAL),
            live: watch::Sender::new(0),
        }
    }
}

impl StreamHub {
    pub(super) fn set_total_limit(&self, bytes: usize) {
        *self.total_limit.lock().unwrap() = bytes;
    }

    /// Register a session for `key` at `addr`, replacing any older session of
    /// the same identity (a reconnect) or address.
    pub(super) fn open(&self, addr: SocketAddr, key: PublicKey, limit: usize) -> OutQueue {
        let (queue, datagrams) = mpsc::unbounded_channel();
        let mut state = self.state.lock().unwrap();
        if let Some(old) = state.by_key.get(&key).copied() {
            state.remove(&old);
        }
        state.remove(&addr);
        state.next_id += 1;
        let id = state.next_id;
        state.by_key.insert(key, addr);
        state.sessions.insert(
            addr,
            Session {
                id,
                key,
                queue,
                queued: 0,
                limit,
            },
        );
        self.live.send_replace(state.sessions.len());
        OutQueue {
            addr,
            id,
            datagrams,
        }
    }

    /// Drop the session opened as `id`, unless a newer one took its place.
    pub(super) fn close(&self, addr: &SocketAddr, id: u64) {
        let mut state = self.state.lock().unwrap();
        if state.sessions.get(addr).is_some_and(|s| s.id == id) {
            state.remove(addr);
            self.live.send_replace(state.sessions.len());
        }
    }

    pub(super) fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        state.sessions.clear();
        state.by_key.clear();
        state.queued = 0;
        self.live.send_replace(0);
    }

    /// Queue a datagram for the session at `addr`. `false` when there is none
    /// or its queue budget is spent; the datagram is then lost, as on UDP.
    pub(super) fn send(&self, addr: &SocketAddr, datagram: Vec<u8>) -> bool {
        let total = *self.total_limit.lock().unwrap();
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let Some(session) = state.sessions.get_mut(addr) else {
            return false;
        };
        let len = datagram.len();
        if session.queued + len > session.limit || state.queued + len > total {
            return false;
        }
        if session.queue.send(datagram).is_err() {
            return false;
        }
        session.queued += len;
        state.queued += len;
        true
    }

    fn written(&self, addr: &SocketAddr, id: u64, len: usize) {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        if let Some(session) = state.sessions.get_mut(addr).filter(|s| s.id == id) {
            session.queued -= len;
            state.queued -= len;
        }
    }

    pub(super) fn addr_of(&self, key: &PublicKey) -> Option<SocketAddr> {
        self.state.lock().unwrap().by_key.get(key).copied()
    }

    pub(super) fn key_at(&self, addr: &SocketAddr) -> Option<PublicKey> {
        self.state.lock().unwrap().sessions.get(addr).map(|s| s.key)
    }

    pub(super) fn keys(&self) -> Vec<PublicKey> {
        self.state.lock().unwrap().by_key.keys().copied().collect()
    }

    /// Watch the number of live sessions.
    pub(super) fn live(&self) -> watch::Receiver<usize> {
        self.live.subscribe()
    }
}

/// Send what is queued until the session is closed or the peer stalls.
pub(super) async fn write_loop<W: AsyncWrite + Unpin>(
    writer: &mut W,
    hub: &StreamHub,
    mut queue: OutQueue,
    stall: Duration,
) -> io::Result<()> {
    while let Some(datagram) = queue.datagrams.recv().await {
        write_frame(writer, &datagram, stall).await?;
        hub.written(&queue.addr, queue.id, datagram.len());
    }
    Ok(())
}

/// A token bucket that delays instead of dropping: spending may go into debt,
/// and the caller waits the debt out before doing more.
pub(super) struct Throttle {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl Throttle {
    pub(super) fn new(rate: f64, burst: f64) -> Self {
        let rate = rate.max(1.0);
        let burst = burst.max(1.0);
        Self {
            rate,
            burst,
            tokens: burst,
            last: Instant::now(),
        }
    }

    pub(super) fn take(&mut self, amount: f64, now: Instant) -> Duration {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst) - amount;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.rate)
        }
    }
}

/// What a gateway accepts from a private client. Exhaustive on purpose: a new
/// message variant does not compile until someone decides about it.
pub(super) fn gateway_accepts(message: &NetworkMessage) -> bool {
    use NetworkMessage as M;
    match message {
        M::Ping { .. }
        | M::Pong { .. }
        | M::Ack { .. }
        | M::ShardQuery { .. }
        | M::SearchQuery { .. }
        | M::FetchArtifact { .. }
        | M::DomainQuery { .. }
        | M::RegistrySyncRequest { .. }
        | M::Chat { .. }
        | M::ChatAck { .. }
        | M::RelayDeliver { .. }
        | M::RoomSubscribe { .. }
        | M::RoomSync { .. }
        | M::RoomPost(_)
        | M::BlogSubscribe { .. }
        | M::BlogSync { .. }
        | M::BlogEntry(_) => true,
        M::SearchResponse { .. }
        | M::StorePosting { .. }
        | M::StorePostings { .. }
        | M::ShardResponse { .. }
        | M::GossipAnnounce { .. }
        | M::PeerDiscovery { .. }
        | M::PricingEpoch { .. }
        | M::ArtifactResponse { .. }
        | M::FetchArtifactChunk { .. }
        | M::ArtifactChunkResponse { .. }
        | M::SubmitIndexWork { .. }
        | M::VerifyProof { .. }
        | M::ClaimDomain { .. }
        | M::RegistrySyncResponse { .. }
        | M::DomainResponse { .. }
        | M::PeerExchange { .. }
        | M::CheckIndexProof { .. }
        | M::ProofVerdict { .. }
        | M::AttestBalance { .. }
        | M::BalanceAttest { .. }
        | M::WithdrawCommit { .. }
        | M::WithdrawNonces { .. }
        | M::WithdrawSign { .. }
        | M::WithdrawSignatures { .. }
        | M::ClaimDomainAttested { .. }
        | M::ClaimDomainBlind { .. }
        | M::FindNode { .. }
        | M::Nodes { .. }
        | M::PunchRequest { .. }
        | M::PunchSignal { .. }
        | M::ReturnKeyRegister { .. }
        | M::ReturnKeyAck { .. }
        | M::RoomHistory { .. }
        | M::BlogHistory { .. }
        | M::Sealed { .. } => false,
    }
}

/// What a private client accepts from its gateway: answers and messages
/// addressed to it, never a request it would have to serve, and nothing that
/// names an address it could be made to contact.
pub(super) fn client_accepts(message: &NetworkMessage) -> bool {
    use NetworkMessage as M;
    match message {
        M::Ping { .. }
        | M::Pong { .. }
        | M::Ack { .. }
        | M::SearchResponse { .. }
        | M::ShardResponse { .. }
        | M::ArtifactResponse { .. }
        | M::DomainResponse { .. }
        | M::RegistrySyncResponse { .. }
        | M::Chat { .. }
        | M::ChatAck { .. }
        | M::RelayDeliver { .. }
        | M::RoomPost(_)
        | M::RoomSubscribe { .. }
        | M::RoomHistory { .. }
        | M::BlogEntry(_)
        | M::BlogHistory { .. }
        | M::ClaimDomain { .. }
        | M::ClaimDomainAttested { .. }
        | M::ClaimDomainBlind { .. }
        | M::PricingEpoch { .. } => true,
        M::SearchQuery { .. }
        | M::StorePosting { .. }
        | M::StorePostings { .. }
        | M::ShardQuery { .. }
        | M::GossipAnnounce { .. }
        | M::PeerDiscovery { .. }
        | M::FetchArtifact { .. }
        | M::FetchArtifactChunk { .. }
        | M::ArtifactChunkResponse { .. }
        | M::SubmitIndexWork { .. }
        | M::VerifyProof { .. }
        | M::RegistrySyncRequest { .. }
        | M::DomainQuery { .. }
        | M::PeerExchange { .. }
        | M::CheckIndexProof { .. }
        | M::ProofVerdict { .. }
        | M::AttestBalance { .. }
        | M::BalanceAttest { .. }
        | M::WithdrawCommit { .. }
        | M::WithdrawNonces { .. }
        | M::WithdrawSign { .. }
        | M::WithdrawSignatures { .. }
        | M::FindNode { .. }
        | M::Nodes { .. }
        | M::PunchRequest { .. }
        | M::PunchSignal { .. }
        | M::ReturnKeyRegister { .. }
        | M::ReturnKeyAck { .. }
        | M::RoomSync { .. }
        | M::BlogSubscribe { .. }
        | M::BlogSync { .. }
        | M::Sealed { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Keypair;

    const SHORT: Duration = Duration::from_millis(100);

    async fn read(bytes: &[u8]) -> io::Result<Vec<u8>> {
        read_frame(&mut &bytes[..], SHORT, SHORT).await
    }

    #[tokio::test]
    async fn frames_roundtrip_and_reject_bad_lengths() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &[7; 1200], SHORT).await.unwrap();
        assert_eq!(read(&wire).await.unwrap(), vec![7; 1200]);
        assert!(write_frame(&mut wire, &[0; 1201], SHORT).await.is_err());
        assert!(write_frame(&mut wire, &[], SHORT).await.is_err());
        assert!(read(&[0, 0]).await.is_err());
        assert!(read(&[0x04, 0xb1]).await.is_err());
        assert!(read(&[0, 5, 1, 2]).await.is_err());
    }

    #[tokio::test]
    async fn a_silent_or_half_sent_frame_times_out() {
        let (mut client, mut server) = tokio::io::duplex(64);
        let idle = read_frame(&mut server, SHORT, SHORT).await.unwrap_err();
        assert_eq!(idle.kind(), io::ErrorKind::TimedOut);
        client.write_all(&[0, 9, 1]).await.unwrap();
        let partial = read_frame(&mut server, Duration::from_secs(5), SHORT)
            .await
            .unwrap_err();
        assert_eq!(partial.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn synthetic_addresses_are_recognised_and_unroutable() {
        let a = synthetic_addr();
        assert!(is_stream_addr(&a) && a.port() == 0);
        assert_ne!(a, synthetic_addr());
        assert!(!is_stream_addr(&"[::1]:0".parse().unwrap()));
        assert!(!is_stream_addr(&"127.0.0.1:0".parse().unwrap()));
    }

    #[test]
    fn queues_are_bounded_and_a_reconnect_replaces_the_session() {
        let hub = StreamHub::default();
        hub.set_total_limit(25);
        let key = Keypair::generate().public;
        let (a, b) = (synthetic_addr(), synthetic_addr());
        let first = hub.open(a, key, 10);
        assert!(hub.send(&a, vec![0; 10]));
        assert!(!hub.send(&a, vec![0; 1]), "per-connection budget");
        let other = hub.open(synthetic_addr(), Keypair::generate().public, 100);
        assert!(!hub.send(&other.addr, vec![0; 16]), "total budget");
        hub.written(&a, first.id, 10);
        assert!(hub.send(&other.addr, vec![0; 16]));

        let second = hub.open(b, key, 10);
        assert_eq!(hub.addr_of(&key), Some(b));
        assert!(!hub.send(&a, vec![0; 1]));
        hub.close(&a, first.id);
        assert_eq!(hub.key_at(&b), Some(key));
        hub.close(&b, second.id);
        assert_eq!(hub.addr_of(&key), None);
        assert!(!hub.send(&b, vec![0; 1]));
    }

    #[test]
    fn the_throttle_delays_instead_of_dropping() {
        let mut throttle = Throttle::new(10.0, 2.0);
        let now = throttle.last;
        assert_eq!(throttle.take(2.0, now), Duration::ZERO);
        assert_eq!(throttle.take(5.0, now), Duration::from_millis(500));
        assert_eq!(
            throttle.take(0.0, now + Duration::from_millis(500)),
            Duration::ZERO
        );
    }
}
