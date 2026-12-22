//! Federated, DHT-sharded decentralized search (`pwb-node::federation`).
//!
//! This is the PlainWeb answer to a central search index. There is no server:
//!
//! 1. **Sharded inverted index.** Every term maps to a 256-bit shard id
//!    ([`search::shard_id`]) and its postings list lives on the
//!    [`SHARD_REPLICATION`] DHT nodes XOR-closest to that id. When a node
//!    indexes a bundle, [`DistributedSearch::index_and_publish`] writes each
//!    term's postings to the responsible shards via
//!    [`NetworkMessage::StorePosting`].
//! 2. **Shard-routed queries.** A query is tokenized and each term is sent as a
//!    [`NetworkMessage::ShardQuery`] to that term's responsible nodes, which
//!    answer with their local postings in a
//!    [`NetworkMessage::ShardResponse`]. The requester merges every shard's
//!    postings ([`search::aggregate`]) and ranks locally.
//! 3. **Proof of service.** A term-responsible node signs a
//!    [`crate::credit::QueryReceipt`] over the results it served, bound to the
//!    requester's challenge nonce, so serving a query mints credits under the
//!    node's [`CreditMinter`] (challenge/response round-trip, claim-once).
//!
//! The service is transport-agnostic: it drives a [`NodeEngine`] and only needs
//! `subscribe()` + `send_to_addr()`. Both the browser's embedded node and the
//! full `pwb-node` instantiate it.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use pwb_core::crypto::{ContentId, Keypair, PublicKey};
use pwb_core::dht::NodeId;
use pwb_core::net::{
    decode_artifact_chunk, encode_artifact_chunk, index_proof_sign_message, posting_sign_message,
    postings_sign_message, postings_snippet_sign_message, shard_query_sign_message,
    shard_response_sign_message, shard_snippets_sign_message, IndexProofWire, NetworkMessage,
    NodeEngine, PostingWire, QueryReceiptWire, SnippetWire, MAX_ARTIFACT_CHUNK, POSTINGS_BATCH_MAX,
};
use pwb_core::wire::Bundle;
use rand::seq::SliceRandom;
use rand::RngCore;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;

use crate::credit::{CreditLedger, CreditMinter, IndexReceipt, QueryReceipt};
use crate::host::ArtifactHost;
use crate::privacy::{self, PrivacyError};
use crate::reply_guard::ReplyGuard;
use crate::search::{self, SearchEngine, SearchResult};

/// Maximum postings one publisher may add to this shard.
const MAX_POSTINGS_PER_PEER: usize = 10_000;
/// Upper bound on tracked publishers in the per-peer posting quota.
const MAX_POSTING_PUBLISHERS: usize = 4096;

/// Replication factor: a term's postings are written to this many XOR-closest
/// nodes (self included when it is responsible).
pub const SHARD_REPLICATION: usize = 3;

/// How long a query waits for shard responses before ranking what arrived.
pub const QUERY_TIMEOUT: Duration = Duration::from_millis(400);

/// When the first attempt has not been answered, re-send the same signed
/// query once to the silent shards. The retry stays inside [`QUERY_TIMEOUT`]
/// and is safe against double-minting because the serving node keeps a
/// claimed challenge closed for its full TTL.
const QUERY_RETRY_DELAY: Duration = Duration::from_millis(150);

/// How long an artifact fetch waits for any peer to answer.
pub const FETCH_TIMEOUT: Duration = Duration::from_millis(600);

/// How long a private (onion-routed) shard query waits for one exit.
pub const PRIVATE_QUERY_TIMEOUT: Duration = Duration::from_secs(4);

/// How long a private artifact fetch waits for one exit. Each request and
/// reply is a short 4 KiB-class onion message, but both legs cross three relays,
/// so this is deliberately longer than a direct fetch.
pub const PRIVATE_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// How many peers a private fetch tries in parallel. Each attempt is an
/// independent circuit, so one unhelpful exit cannot block the others.
pub const MAX_PRIVATE_FETCH_PEERS: usize = 8;

/// Chunk requests kept in flight while fetching one large artifact. Four
/// circuits balance latency against the entry relays' per-source cell budget.
pub const MAX_PRIVATE_CHUNKS_IN_FLIGHT: usize = 4;

/// Bytes requested per private (onion) chunk request.
///
/// An onion message is padded to one of two envelope classes, 4 KiB or 48 KiB,
/// and each class is carried as a burst of 512-byte cells (about 45 or 535
/// fragments). A reply that lands in the 48 KiB class is a multi-hundred-cell
/// burst, and the onion transport has no per-fragment repair: one fragment
/// dropped by a busy or slow relay destroys the whole reply and with it the
/// chunk. Base64 inflates a payload by 4/3, so 2 KiB of artifact plus framing
/// stays inside the 4 KiB class, where a reply is a handful of cells that any
/// receiver can buffer. That is why this is deliberately *not*
/// [`MAX_ARTIFACT_CHUNK`]: a direct fetch can move 16 KiB per reply because TCP
/// repairs loss, an onion fetch cannot.
pub const PRIVATE_CHUNK_LEN: usize = 2 * 1024;

/// Largest artifact accepted over private chunked fetch. Larger content needs
/// a streaming protocol; refusing is safer than assembling unbounded memory.
pub const MAX_PRIVATE_BUNDLE: usize = 2 * 1024 * 1024;

/// On-behalf lookups a gateway runs at once for one private client.
pub const ON_BEHALF_PER_CLIENT: usize = 4;
/// On-behalf lookups a gateway runs at once for all its clients together.
pub const ON_BEHALF_TOTAL: usize = 32;
/// How long a gateway remembers that the swarm had nothing.
const NEGATIVE_TTL: Duration = Duration::from_secs(30);
/// Most "nothing there" answers remembered.
const NEGATIVE_MAX: usize = 1024;
/// How long a gateway searches the swarm for an artifact a client asked for.
/// Well inside the client's own wait, so "not found" still reaches it.
const ON_BEHALF_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// What a swarm lookup came back empty for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Missing {
    Term(String),
    Artifact(ContentId),
    Domain(String),
}

/// The limits and negative cache of a gateway's lookups for its clients,
/// shared by every service on one engine identity.
#[derive(Default)]
pub(crate) struct OnBehalf {
    active: Mutex<HashMap<PublicKey, usize>>,
    missing: Mutex<HashMap<Missing, Instant>>,
}

/// One running lookup; its slot is returned on drop.
pub(crate) struct OnBehalfSlot {
    owner: Arc<OnBehalf>,
    client: PublicKey,
}

impl OnBehalf {
    /// The instance shared by the services of the gateway `key`.
    pub(crate) fn shared(key: PublicKey) -> Arc<Self> {
        static ALL: Mutex<Vec<(PublicKey, Weak<OnBehalf>)>> = Mutex::new(Vec::new());
        let mut all = ALL.lock().unwrap();
        all.retain(|(_, entry)| entry.strong_count() > 0);
        if let Some(found) = all
            .iter()
            .find(|(owner, _)| *owner == key)
            .and_then(|(_, entry)| entry.upgrade())
        {
            return found;
        }
        let created = Arc::new(Self::default());
        all.push((key, Arc::downgrade(&created)));
        created
    }

    /// Reserve a slot for `client`, or `None` when either cap is reached.
    pub(crate) fn admit(self: &Arc<Self>, client: PublicKey) -> Option<OnBehalfSlot> {
        let mut active = self.active.lock().unwrap();
        let total: usize = active.values().sum();
        let own = active.get(&client).copied().unwrap_or(0);
        if total >= ON_BEHALF_TOTAL || own >= ON_BEHALF_PER_CLIENT {
            return None;
        }
        active.insert(client, own + 1);
        drop(active);
        Some(OnBehalfSlot {
            owner: Arc::clone(self),
            client,
        })
    }

    pub(crate) fn is_missing(&self, what: &Missing) -> bool {
        self.missing
            .lock()
            .unwrap()
            .get(what)
            .is_some_and(|since| since.elapsed() < NEGATIVE_TTL)
    }

    pub(crate) fn remember_missing(&self, what: Missing) {
        let mut missing = self.missing.lock().unwrap();
        if missing.len() >= NEGATIVE_MAX {
            missing.retain(|_, since| since.elapsed() < NEGATIVE_TTL);
            if missing.len() >= NEGATIVE_MAX {
                missing.clear();
            }
        }
        missing.insert(what, Instant::now());
    }
}

impl Drop for OnBehalfSlot {
    fn drop(&mut self) {
        let mut active = self.owner.active.lock().unwrap();
        if let Some(count) = active.get_mut(&self.client) {
            *count -= 1;
            if *count == 0 {
                active.remove(&self.client);
            }
        }
    }
}

/// One artifact being fetched, however many callers wait for it.
struct PendingFetch {
    done: broadcast::Sender<Option<Vec<u8>>>,
    /// Peers asked, and those that said they do not have it.
    asked: usize,
    missed: HashSet<SocketAddr>,
}

/// Verify a wire receipt against the query it claims to answer: same term,
/// same requester challenge, same result set, same responder.
fn receipt_valid(
    receipt: &QueryReceiptWire,
    term: &str,
    challenge: &[u8; 32],
    responder: &PublicKey,
    postings: &[PostingWire],
) -> bool {
    if receipt.server != *responder || receipt.query != term || receipt.challenge != *challenge {
        return false;
    }
    let expected: Vec<ContentId> = postings.iter().map(|posting| posting.content_id).collect();
    if receipt.results != expected {
        return false;
    }
    QueryReceipt {
        server: receipt.server,
        query: receipt.query.clone(),
        results: receipt.results.clone(),
        challenge: receipt.challenge,
        signature: receipt.signature,
    }
    .verify()
}

impl From<&QueryReceipt> for QueryReceiptWire {
    fn from(receipt: &QueryReceipt) -> Self {
        QueryReceiptWire {
            server: receipt.server,
            query: receipt.query.clone(),
            results: receipt.results.clone(),
            challenge: receipt.challenge,
            signature: receipt.signature,
        }
    }
}

/// One query's merged results plus how much of the shard set answered. A
/// partial report is still usable; callers should show the gap instead of
/// presenting a timed-out response as complete.
#[derive(Debug, Clone, Default)]
pub struct SearchReport {
    pub results: Vec<SearchResult>,
    pub receipts: Vec<QueryReceiptWire>,
    /// Remote term shards this query asked (local postings are not counted).
    pub shards_expected: usize,
    /// Remote shards that returned a valid signed response.
    pub shards_answered: usize,
}

impl SearchReport {
    /// Whether some requested shards never answered with a valid response.
    pub fn partial(&self) -> bool {
        self.shards_answered < self.shards_expected
    }
}

/// Internal per-term result, including the shard counts used by
/// [`SearchReport`].
#[derive(Default)]
struct TermOutcome {
    postings: Vec<PostingWire>,
    receipts: Vec<QueryReceiptWire>,
    expected: usize,
    answered: usize,
}

/// A node's federated search service: local index + shard routing + service
/// receipts, driven over a [`NodeEngine`].
pub struct DistributedSearch {
    engine: NodeEngine,
    index: Arc<SearchEngine>,
    host: Arc<ArtifactHost>,
    keypair: Keypair,
    minter: Mutex<CreditMinter>,
    /// Signed credit history: serving work is appended here (shared with the
    /// domain service so query earnings can pay for domain claims).
    ledger: Arc<CreditLedger>,
    pending_queries: Mutex<HashMap<u64, mpsc::UnboundedSender<NetworkMessage>>>,
    pending_fetches: Mutex<HashMap<ContentId, PendingFetch>>,
    /// Postings accepted per publisher for this shard.
    peer_postings: Mutex<HashMap<PublicKey, usize>>,
    /// Rate and size guard for direct UDP replies.
    reply_guard: ReplyGuard,
    on_behalf: Arc<OnBehalf>,
    next_query_id: AtomicU64,
    /// Whether the peer table was announced ahead of a private query.
    announced_for_private: AtomicBool,
    /// Fetch artifacts announced by peers automatically. Disabled for a
    /// privacy-mode browser: a peer could otherwise announce a unique content
    /// id and observe which browser fetches it, tying that interest to the
    /// browser's address.
    auto_fetch: bool,
    /// Answer direct (non-onion) artifact requests from the local cache. A
    /// privacy-mode browser disables this so a peer cannot probe for a unique
    /// content id and learn which browser holds it.
    serve_direct_artifacts: bool,
    /// Answer direct shard queries. Disabled in privacy mode so a peer cannot
    /// probe the browser's local index for terms it browsed or searched.
    serve_direct_queries: bool,
}

impl DistributedSearch {
    pub fn new(
        engine: NodeEngine,
        index: Arc<SearchEngine>,
        host: Arc<ArtifactHost>,
        keypair: Keypair,
    ) -> Self {
        let minter = CreditMinter::with_default_policy(keypair.public);
        let ledger = Arc::new(CreditLedger::new(keypair.clone(), None, 0));
        let on_behalf = OnBehalf::shared(engine.public_key());
        Self {
            on_behalf,
            engine,
            index,
            host,
            keypair,
            minter: Mutex::new(minter),
            ledger,
            pending_queries: Mutex::new(HashMap::new()),
            pending_fetches: Mutex::new(HashMap::new()),
            peer_postings: Mutex::new(HashMap::new()),
            reply_guard: ReplyGuard::new(),
            next_query_id: AtomicU64::new(1),
            announced_for_private: AtomicBool::new(false),
            auto_fetch: true,
            serve_direct_artifacts: true,
            serve_direct_queries: true,
        }
    }

    /// Disable automatic artifact fetch on [`NetworkMessage::GossipAnnounce`].
    /// The browser enables this in onion mode so passive gossip cannot probe
    /// which pages it is interested in.
    pub fn with_private_mode(mut self, private: bool) -> Self {
        self.auto_fetch = !private;
        self.serve_direct_artifacts = !private;
        self.serve_direct_queries = !private;
        self
    }

    /// Use a persistent/shared [`CreditLedger`] instead of the default
    /// in-memory one (the node wires this to the domain service's ledger).
    pub fn with_ledger(mut self, ledger: Arc<CreditLedger>) -> Self {
        self.ledger = ledger;
        self
    }

    /// The signed credit ledger backing [`Self::credits_earned`].
    pub fn ledger(&self) -> &Arc<CreditLedger> {
        &self.ledger
    }

    /// The shared local index (postings this node keeps / is responsible for).
    pub fn index(&self) -> &Arc<SearchEngine> {
        &self.index
    }

    /// The shared local artifact store (content-addressed bundles).
    pub fn host(&self) -> &Arc<ArtifactHost> {
        &self.host
    }

    /// Credits this node has minted by serving queries / indexing bundles,
    /// derived from the signed ledger.
    pub fn credits_earned(&self) -> u64 {
        self.ledger.earned()
    }

    /// Store, index, and publish a bundle to the network: the local index keeps
    /// every posting, and each term is replicated to its responsible shards.
    /// Also mints index credits (content-addressed indexing work).
    pub fn index_and_publish(&self, bytes: &[u8]) -> Option<ContentId> {
        let bundle = Bundle::deserialize(bytes).ok()?;
        let content_id = self.host.store(bytes.to_vec()).ok()?;
        self.index.record_title(content_id, bundle.title.clone());
        let postings = self.index.index_bundle(content_id, &bundle);
        // A private node publishes nothing and earns nothing.
        if self.engine.is_private() {
            for posting in &postings {
                self.index.record_posting(posting);
            }
            return Some(content_id);
        }
        let snippet = self.index.snippet(&content_id).unwrap_or_default();
        self.publish_postings(&postings, &snippet);

        // `gossip.plain`: announce the new artifact so peers that do not
        // happen to be responsible for its terms can still learn about it and
        // fetch the bytes. The envelope authenticates the publisher; the
        // announcement also carries a signature over the announced tuple.
        let _ = self.engine.broadcast_gossip(
            NetworkMessage::gossip_announce(&self.keypair, content_id, bundle.title.clone()),
            pwb_core::net::GOSSIP_FANOUT,
        );

        // Indexing is content-addressed useful work: meter the bytes actually
        // parsed and mint against a receipt that re-derives their hash.
        let now = Instant::now();
        let mut minter = self.minter.lock().unwrap();
        minter.record_traffic(bytes.len() as u64);
        if let Some(receipt) = IndexReceipt::sign(&self.keypair, bytes) {
            // Only ask peers to attest work this node's own mint policy
            // accepted. Broadcasting a proof for a rate-limited (too-small)
            // bundle would let verifiers credit 10 credits for work the local
            // anti-ASIC floor rejected, inflating attested supply.
            if let Ok(amount) = minter.mint_index(&receipt, bytes, now) {
                self.ledger
                    .record_earned("index", amount, &format!("indexed {}", content_id));

                // Every verifier re-hashes the bundle and records the same
                // earning in its attestor ledger, so the subject's balance
                // becomes peer-attested rather than self-declared.
                let proof = IndexProofWire {
                    miner: receipt.indexer,
                    content_id: receipt.content_id,
                    term_hash: receipt.term_hash,
                    signature: self.keypair.sign(&index_proof_sign_message(
                        &receipt.content_id,
                        &receipt.term_hash,
                    )),
                };
                let _ = self.engine.broadcast_gossip(
                    NetworkMessage::CheckIndexProof {
                        query_id: rand::random(),
                        proof,
                        bundle_bytes: bytes.to_vec(),
                    },
                    pwb_core::net::GOSSIP_FANOUT,
                );
            }
        }
        drop(minter);

        Some(content_id)
    }

    /// Write a document's postings to the responsible shards (and keep them
    /// locally so this node can always serve its own documents).
    ///
    /// Postings for one recipient are grouped and sent in signed batches, so a
    /// bundle with hundreds of terms costs a handful of messages instead of
    /// hundreds. Before batching, each term was its own message and any
    /// document larger than the receiver's per-peer burst bucket lost the tail
    /// of its index (and the follow-up `CheckIndexProof`) to the rate limiter.
    fn publish_postings(&self, postings: &[PostingWire], snippet: &str) {
        for posting in postings {
            self.index.record_posting(posting);
        }

        let mut batches: HashMap<(PublicKey, SocketAddr), Vec<PostingWire>> = HashMap::new();
        for posting in postings {
            let target = search::shard_id(&posting.term);
            for (public_key, address) in self.responsible_nodes(&target) {
                if public_key == self.keypair.public {
                    continue;
                }
                batches
                    .entry((public_key, address))
                    .or_default()
                    .push(posting.clone());
            }
        }

        let publisher = self.keypair.public;
        for ((_, address), batch) in batches {
            for chunk in batch.chunks(POSTINGS_BATCH_MAX) {
                let signature = self.keypair.sign(&postings_sign_message(chunk, &publisher));
                let snippet_signature = (!snippet.is_empty()).then(|| {
                    self.keypair
                        .sign(&postings_snippet_sign_message(chunk, snippet, &publisher))
                });
                let _ = self.engine.send_to_addr(
                    address,
                    NetworkMessage::StorePostings {
                        postings: chunk.to_vec(),
                        snippet: snippet.to_string(),
                        snippet_signature,
                        publisher,
                        signature,
                    },
                );
            }
        }
    }

    /// Whether this node is one of the [`SHARD_REPLICATION`] responsible nodes
    /// for `term`'s shard. Unresponsible shard writes are refused so a peer
    /// cannot grow every node's index with arbitrary terms.
    fn is_responsible_for(&self, term: &str) -> bool {
        let target = search::shard_id(term);
        self.responsible_nodes(&target)
            .iter()
            .any(|(key, _)| *key == self.keypair.public)
    }

    /// Consume `count` postings from `publisher`'s per-peer quota.
    fn within_postings_quota(&self, publisher: &PublicKey, count: usize) -> bool {
        let mut quotas = self.peer_postings.lock().unwrap();
        if !quotas.contains_key(publisher) && quotas.len() >= MAX_POSTING_PUBLISHERS {
            return false;
        }
        let used = quotas.entry(*publisher).or_insert(0);
        if used.saturating_add(count) > MAX_POSTINGS_PER_PEER {
            return false;
        }
        *used += count;
        true
    }

    /// The [`SHARD_REPLICATION`] nodes (self + live DHT contacts) XOR-closest
    /// to `target`.
    ///
    /// This reads the Kademlia routing table populated from authenticated
    /// peers and `FindNode`/`PeerExchange` traffic, not a flat peer list, so a
    /// node that is not directly connected but learned through the DHT is
    /// still eligible to hold the shard. The flat peer table is only a fallback
    /// for engines that have not populated routing yet (e.g. before start).
    fn responsible_nodes(&self, target: &NodeId) -> Vec<(PublicKey, SocketAddr)> {
        let mut nodes: Vec<(PublicKey, SocketAddr)> = Vec::new();
        if let Some(Ok(local)) = self.engine.local_addr() {
            nodes.push((self.keypair.public, local));
        }
        let target_id = *target;
        for contact in self
            .engine
            .closest_contacts(&target_id, SHARD_REPLICATION * 4)
        {
            nodes.push((contact.public_key, contact.address));
        }
        if nodes.len() <= 1 {
            let peers = self.engine.peer_table();
            let peers = peers.lock().unwrap();
            nodes.extend(peers.iter().map(|(key, info)| (*key, info.address)));
        }
        nodes.sort_by_key(|(public_key, _)| NodeId::from_public_key(public_key).xor(&target_id));
        nodes.dedup_by_key(|(public_key, _)| *public_key);
        nodes.truncate(SHARD_REPLICATION);
        nodes
    }

    /// Every peer address currently known to the engine.
    fn peer_addresses(&self) -> Vec<SocketAddr> {
        self.engine
            .peer_table()
            .lock()
            .unwrap()
            .values()
            .map(|info| info.address)
            .collect()
    }

    /// Run the inbound-message loop until the engine stops. Consumes messages
    /// the engine forwards through [`NodeEngine::subscribe`].
    pub async fn run(self: Arc<Self>) {
        let mut rx = self.engine.subscribe();
        while let Some((from, message)) = rx.recv().await {
            // Responses are routed to the awaiting caller by correlation id.
            if let NetworkMessage::ShardResponse { query_id, .. } = &message {
                let sender = self.pending_queries.lock().unwrap().get(query_id).cloned();
                if let Some(sender) = sender {
                    let _ = sender.send(message.clone());
                    continue;
                }
            }
            self.handle_message(from, message).await;
        }
    }

    async fn handle_message(self: &Arc<Self>, from: SocketAddr, message: NetworkMessage) {
        match message {
            // Shard write: only keep postings whose publisher signature is
            // valid; otherwise any peer could inject arbitrary search results.
            NetworkMessage::StorePosting {
                posting,
                publisher,
                signature,
            } => {
                if signature.verify(&publisher, &posting_sign_message(&posting, &publisher))
                    && self.is_responsible_for(&posting.term)
                    && self.within_postings_quota(&publisher, 1)
                {
                    self.index.record_posting(&posting);
                }
            }

            // Batched shard write: the receiver loop has already checked the
            // batch signature against the envelope signer, but verify here too
            // so this service never trusts an unverified batch.
            NetworkMessage::StorePostings {
                postings,
                snippet,
                snippet_signature,
                publisher,
                signature,
            } => {
                // The receiver loop already verified both signatures. Check
                // the base signature again so this service never trusts an
                // unverified batch, and only store the excerpt when it was
                // actually signed by the publisher.
                if postings.len() > POSTINGS_BATCH_MAX {
                    return;
                }
                if signature.verify(&publisher, &postings_sign_message(&postings, &publisher)) {
                    let snippet_ok = !snippet.is_empty()
                        && snippet_signature.is_some_and(|snippet_signature| {
                            snippet_signature.verify(
                                &publisher,
                                &postings_snippet_sign_message(&postings, &snippet, &publisher),
                            )
                        });
                    let mut accepted = Vec::new();
                    for posting in &postings {
                        if self.is_responsible_for(&posting.term)
                            && self.within_postings_quota(&publisher, 1)
                        {
                            self.index.record_posting(posting);
                            accepted.push(posting.clone());
                        }
                    }
                    if snippet_ok && !accepted.is_empty() {
                        self.index.record_snippets(
                            accepted
                                .iter()
                                .map(|posting| (posting.content_id, snippet.as_str())),
                        );
                    }
                }
            }

            // Shard read: answer from the local postings store and sign a
            // query receipt so serving the query can mint credits.
            NetworkMessage::ShardQuery {
                term,
                query_id,
                sender,
                challenge,
                sender_signature,
            } if self.serve_direct_queries => {
                let client = self.engine.gateway_client_at(from);
                if client.is_none() && !self.reply_guard.allow(from, Instant::now()) {
                    return;
                }
                // Only a request whose challenge was chosen and signed by a
                // peer can back a credit mint. Without this check the serving
                // node could record a nonce it invented for itself.
                if sender_signature.verify(
                    &sender,
                    &shard_query_sign_message(&term, query_id, &sender, &challenge),
                ) {
                    match self.engine.gateway_client_at(from) {
                        Some(client) => {
                            self.query_for_client(from, client, term, query_id, challenge)
                        }
                        None => {
                            self.handle_shard_query(from, term, query_id, challenge)
                                .await
                        }
                    }
                }
            }

            // Artifact announcement: fetch bytes we do not hold yet. The
            // receiver loop has already verified the publisher signature, so
            // the source address is an authenticated peer.
            NetworkMessage::GossipAnnounce { content_id, .. } => {
                if self.auto_fetch && !self.host.contains(&content_id) {
                    let first = {
                        let mut pending = self.pending_fetches.lock().unwrap();
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            pending.entry(content_id)
                        {
                            let (done, _) = broadcast::channel(1);
                            entry.insert(PendingFetch {
                                done,
                                asked: 1,
                                missed: HashSet::new(),
                            });
                            true
                        } else {
                            false
                        }
                    };
                    if first {
                        let _ = self
                            .engine
                            .send_to_addr(from, NetworkMessage::FetchArtifact { content_id });
                        let service = Arc::clone(self);
                        tokio::spawn(async move {
                            tokio::time::sleep(service.engine.timeout(ON_BEHALF_FETCH_TIMEOUT))
                                .await;
                            if let Some(fetch) =
                                service.pending_fetches.lock().unwrap().remove(&content_id)
                            {
                                let _ = fetch.done.send(None);
                            }
                        });
                    }
                }
            }

            // Artifact serving: return the bytes we hold, if any. A
            // privacy-mode browser serves only onion chunk requests, so a
            // direct probe cannot confirm what it has cached.
            NetworkMessage::FetchArtifact { content_id } if self.serve_direct_artifacts => {
                let client = self.engine.gateway_client_at(from);
                if client.is_none() && !self.reply_guard.allow(from, Instant::now()) {
                    return;
                }
                if let Some(bytes) = self.host.get(&content_id) {
                    // An unproven source gets only a small response, so a
                    // spoofed request cannot bounce a large artifact at a
                    // victim. A connected gateway client is not spoofable.
                    if client.is_none()
                        && !ReplyGuard::small_or_proven(&self.engine, from, bytes.len())
                    {
                        return;
                    }
                    // Meter the bytes actually sent; they back future mints.
                    // Serving a private client earns nothing.
                    if client.is_none() {
                        self.minter
                            .lock()
                            .unwrap()
                            .record_traffic(bytes.len() as u64);
                    }
                    self.send_artifact(from, content_id, bytes);
                } else if let Some(client) = client {
                    self.fetch_for_client(from, client, content_id);
                }
            }

            // Artifact bytes arrived: enforce content addressing, then cache
            // and index them and wake any waiter. Without the hash check a
            // peer could serve arbitrary bytes for any requested CID.
            // A gateway says it found nothing with an empty body.
            NetworkMessage::ArtifactResponse {
                content_id,
                bundle_bytes,
            } if bundle_bytes.is_empty() && self.engine.is_private() => {
                let mut pending = self.pending_fetches.lock().unwrap();
                let Some(fetch) = pending.get_mut(&content_id) else {
                    return;
                };
                fetch.missed.insert(from);
                if fetch.missed.len() >= fetch.asked {
                    if let Some(fetch) = pending.remove(&content_id) {
                        let _ = fetch.done.send(None);
                    }
                }
            }

            NetworkMessage::ArtifactResponse {
                content_id,
                bundle_bytes,
            } if !bundle_bytes.is_empty() => {
                // Only answer an in-flight fetch. An unsolicited response could
                // otherwise fill the artifact store and index without quota.
                if !self
                    .pending_fetches
                    .lock()
                    .unwrap()
                    .contains_key(&content_id)
                {
                    return;
                }
                if ContentId::compute(&bundle_bytes) != content_id {
                    return;
                }
                if let Ok(bundle) = Bundle::deserialize(&bundle_bytes) {
                    let _ = self.host.store(bundle_bytes.clone());
                    self.index.record_title(content_id, bundle.title.clone());
                    self.index.index_bundle(content_id, &bundle);
                }
                if let Some(fetch) = self.pending_fetches.lock().unwrap().remove(&content_id) {
                    let _ = fetch.done.send(Some(bundle_bytes));
                }
            }

            _ => {}
        }
    }

    /// Answer one verified shard query and settle its credit: the challenge is
    /// the requester's (recorded claim-once), the traffic is the exact size of
    /// the serialized response, and the minted amount lands in the signed
    /// ledger.
    async fn handle_shard_query(
        &self,
        from: SocketAddr,
        term: String,
        query_id: u64,
        challenge: [u8; 32],
    ) {
        let response = self.build_shard_response(term, query_id, challenge);
        let len = serde_json::to_vec(&response)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        if !ReplyGuard::small_or_proven(&self.engine, from, len) {
            return;
        }
        let _ = self.engine.send_to_addr(from, response);
    }

    /// Send artifact bytes, or "not found" when they are too large to send.
    fn send_artifact(&self, to: SocketAddr, content_id: ContentId, bundle_bytes: Vec<u8>) {
        let response = NetworkMessage::ArtifactResponse {
            content_id,
            bundle_bytes,
        };
        if self.engine.send_to_addr(to, response).is_err() {
            self.send_not_found(to, content_id);
        }
    }

    fn send_not_found(&self, to: SocketAddr, content_id: ContentId) {
        let _ = self.engine.send_to_addr(
            to,
            NetworkMessage::ArtifactResponse {
                content_id,
                bundle_bytes: Vec::new(),
            },
        );
    }

    /// Search the swarm for a private client and answer in this node's name.
    /// Spawned: the shard answers arrive through the loop that called this.
    /// No receipt, so the client's query mints nothing.
    fn query_for_client(
        self: &Arc<Self>,
        from: SocketAddr,
        client: PublicKey,
        term: String,
        query_id: u64,
        challenge: [u8; 32],
    ) {
        let missing = Missing::Term(term.clone());
        // Postings stored here since the term was found missing still count.
        if self.on_behalf.is_missing(&missing) && self.index.postings_wire(&term).is_empty() {
            let response = self.sign_shard_response(term, query_id, challenge, Vec::new(), None);
            let _ = self.engine.send_to_addr(from, response);
            return;
        }
        // Over the limit the query is dropped: the client reports it as
        // unanswered rather than as having no results.
        let Some(slot) = self.on_behalf.admit(client) else {
            return;
        };
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let _slot = slot;
            let outcome = service.query_term(&term).await;
            // Replicas repeat each other: one posting per document.
            let mut postings: Vec<PostingWire> = Vec::new();
            let mut seen: HashMap<ContentId, usize> = HashMap::new();
            for posting in outcome.postings {
                match seen.get(&posting.content_id) {
                    Some(&at) => {
                        let kept = &mut postings[at];
                        kept.term_frequency = kept.term_frequency.max(posting.term_frequency);
                    }
                    None => {
                        seen.insert(posting.content_id, postings.len());
                        postings.push(posting);
                    }
                }
            }
            if postings.is_empty() && outcome.answered == outcome.expected {
                service.on_behalf.remember_missing(missing);
            }
            let response = service.sign_shard_response(term, query_id, challenge, postings, None);
            let _ = service.engine.send_to_addr(from, response);
        });
    }

    /// Fetch an artifact from the swarm for a private client. Callers asking
    /// for one content id share a single fetch.
    fn fetch_for_client(
        self: &Arc<Self>,
        from: SocketAddr,
        client: PublicKey,
        content_id: ContentId,
    ) {
        let missing = Missing::Artifact(content_id);
        if self.on_behalf.is_missing(&missing) {
            self.send_not_found(from, content_id);
            return;
        }
        let Some(slot) = self.on_behalf.admit(client) else {
            return;
        };
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let _slot = slot;
            match service
                .fetch_within(&content_id, ON_BEHALF_FETCH_TIMEOUT)
                .await
            {
                Some(bytes) => service.send_artifact(from, content_id, bytes),
                None => {
                    service.on_behalf.remember_missing(missing);
                    service.send_not_found(from, content_id);
                }
            }
        });
    }

    /// Build (and meter) a signed shard response. Shared by the direct and
    /// onion-delivered paths so a private query mints the same proof of service
    /// as a direct one.
    fn build_shard_response(
        &self,
        term: String,
        query_id: u64,
        challenge: [u8; 32],
    ) -> NetworkMessage {
        let postings = self.index.postings_wire(&term);
        let receipt = if postings.is_empty() {
            None
        } else {
            let results: Vec<ContentId> = postings.iter().map(|p| p.content_id).collect();
            Some(QueryReceipt::sign(&self.keypair, &term, results, challenge))
        };
        self.sign_shard_response(term, query_id, challenge, postings, receipt)
    }

    /// Sign `postings` as this node's answer; a `receipt` is metered and
    /// minted.
    fn sign_shard_response(
        &self,
        term: String,
        query_id: u64,
        challenge: [u8; 32],
        postings: Vec<PostingWire>,
        receipt: Option<QueryReceipt>,
    ) -> NetworkMessage {
        // One excerpt per distinct document, not per term. Shards that only
        // learned postings (or old peers) simply contribute no snippet and the
        // requester falls back to the title.
        let mut seen = std::collections::HashSet::new();
        let snippets: Vec<SnippetWire> = postings
            .iter()
            .filter(|posting| seen.insert(posting.content_id))
            .filter_map(|posting| {
                self.index
                    .snippet(&posting.content_id)
                    .map(|snippet| SnippetWire {
                        content_id: posting.content_id,
                        snippet,
                    })
            })
            .collect();
        let responder = self.keypair.public;
        let signature = self.keypair.sign(&shard_response_sign_message(
            query_id, &term, &postings, &challenge, &responder,
        ));
        let snippets_signature = (!snippets.is_empty()).then(|| {
            self.keypair.sign(&shard_snippets_sign_message(
                query_id, &term, &postings, &snippets, &responder,
            ))
        });
        let response = NetworkMessage::ShardResponse {
            query_id,
            term,
            postings,
            snippets,
            snippets_signature,
            responder,
            signature,
            receipt: receipt.as_ref().map(QueryReceiptWire::from),
        };

        if let Some(receipt) = &receipt {
            // The response on the wire is the work: meter its real size
            // (fragmentation and envelopes only add bytes, never remove
            // them). JSON is the transport encoding, so this is the payload
            // the peer actually receives.
            let served_bytes = serde_json::to_vec(&response)
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(0);
            let now = Instant::now();
            let mut minter = self.minter.lock().unwrap();
            minter.record_challenge(challenge, now);
            minter.record_traffic(served_bytes);
            if let Ok(amount) = minter.mint_query(receipt, now) {
                self.ledger.record_earned(
                    "query",
                    amount,
                    &format!("served term '{}'", receipt.query),
                );
            }
        }

        response
    }

    /// Validate and answer an onion-delivered shard query. `originator` is
    /// authenticated by the onion layer; a message that claims a different
    /// `sender` is refused, and the requester signature over the challenge must
    /// verify before the query can mint credit.
    pub fn answer_private_shard_query(
        &self,
        message: &NetworkMessage,
        originator: PublicKey,
    ) -> Option<NetworkMessage> {
        let NetworkMessage::ShardQuery {
            term,
            query_id,
            sender,
            challenge,
            sender_signature,
        } = message
        else {
            return None;
        };
        if *sender != originator
            || !sender_signature.verify(
                &originator,
                &shard_query_sign_message(term, *query_id, &originator, challenge),
            )
        {
            return None;
        }
        Some(self.build_shard_response(term.clone(), *query_id, *challenge))
    }

    /// Answer one base64-encoded artifact chunk from the local host. A missing
    /// content id or an offset past the end yields an empty slice; the
    /// requester reassembles and verifies the whole bundle by content id.
    ///
    /// The reply is sized by the request's `len`, which private fetches keep
    /// inside the small onion envelope class (see [`PRIVATE_CHUNK_LEN`]).
    pub fn answer_private_fetch_chunk(&self, message: &NetworkMessage) -> Option<NetworkMessage> {
        let NetworkMessage::FetchArtifactChunk {
            content_id,
            offset,
            len,
        } = message
        else {
            return None;
        };
        let bytes = self.host.get(content_id)?;
        let total = bytes.len();
        if total > u32::MAX as usize {
            return None;
        }
        let start = (*offset as usize).min(total);
        let requested = (*len as usize).min(MAX_ARTIFACT_CHUNK);
        let end = start.saturating_add(requested).min(total);
        Some(NetworkMessage::ArtifactChunkResponse {
            content_id: *content_id,
            offset: start as u32,
            total_len: total as u32,
            data: encode_artifact_chunk(&bytes[start..end]),
        })
    }

    /// Federated search: tokenize the query, consult every term's shard, and
    /// merge the postings into a ranked result list.
    pub async fn query(&self, query: &str) -> Vec<SearchResult> {
        self.query_report(query).await.results
    }

    /// Like [`Self::query`], but also reports how many shards answered and the
    /// signed [`QueryReceiptWire`]s the answering shard nodes sent, so a caller
    /// can show a partial-result warning and audit peers' claimed work.
    pub async fn query_with_receipts(
        &self,
        query: &str,
    ) -> (Vec<SearchResult>, Vec<QueryReceiptWire>) {
        let report = self.query_report(query).await;
        (report.results, report.receipts)
    }

    /// Run a federated query and return both the ranked results and shard
    /// coverage. Shards that stay silent are retried once inside the query
    /// deadline; a response that never arrives leaves `partial()` true instead
    /// of being silently presented as a complete result.
    pub async fn query_report(&self, query: &str) -> SearchReport {
        let terms = search::tokenize(query);
        let mut postings = Vec::new();
        let mut receipts = Vec::new();
        let mut shards_expected = 0;
        let mut shards_answered = 0;
        for term in &terms {
            let outcome = self.query_term(term).await;
            postings.extend(outcome.postings);
            receipts.extend(outcome.receipts);
            shards_expected += outcome.expected;
            shards_answered += outcome.answered;
        }
        let snippets = self.index.snippets_snapshot();
        SearchReport {
            results: search::aggregate(postings, &snippets),
            receipts,
            shards_expected,
            shards_answered,
        }
    }

    /// Gather a single term's postings (and service receipts) from the local
    /// index and its responsible shards. Silent shards get one retry at
    /// [`QUERY_RETRY_DELAY`]; duplicates are ignored by responder key.
    async fn query_term(&self, term: &str) -> TermOutcome {
        let mut outcome = TermOutcome {
            postings: self.index.postings_wire(term),
            ..TermOutcome::default()
        };
        let target = search::shard_id(term);
        let responsible = self.responsible_nodes(&target);
        let peers: Vec<(PublicKey, SocketAddr)> = responsible
            .into_iter()
            .filter(|(public_key, _)| *public_key != self.keypair.public)
            .collect();
        outcome.expected = peers.len();
        if peers.is_empty() {
            return outcome;
        }
        let peer_keys: HashSet<PublicKey> = peers.iter().map(|(key, _)| *key).collect();

        let query_id = self.next_query_id.fetch_add(1, Ordering::Relaxed);
        let mut challenge = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut challenge);

        let (tx, mut rx) = mpsc::unbounded_channel();
        self.pending_queries.lock().unwrap().insert(query_id, tx);
        // Sign the challenge we chose so the serving node records proof of a
        // real requester round-trip rather than a nonce it invented.
        let sender = self.keypair.public;
        let sender_signature = self.keypair.sign(&shard_query_sign_message(
            term, query_id, &sender, &challenge,
        ));
        let send_query = |address: SocketAddr| {
            let _ = self.engine.send_to_addr(
                address,
                NetworkMessage::ShardQuery {
                    term: term.to_string(),
                    query_id,
                    sender,
                    challenge,
                    sender_signature,
                },
            );
        };
        for (_, address) in &peers {
            send_query(*address);
        }

        let deadline = tokio::time::Instant::now() + self.engine.timeout(QUERY_TIMEOUT);
        let retry_at = tokio::time::Instant::now() + QUERY_RETRY_DELAY;
        let mut heard: HashSet<PublicKey> = HashSet::new();
        let mut answered: HashSet<PublicKey> = HashSet::new();
        // A private node's stream to its gateway loses nothing to retry.
        let mut retried = self.engine.is_private();
        loop {
            if heard.len() == outcome.expected || answered.len() == outcome.expected {
                break;
            }
            let now = tokio::time::Instant::now();
            if !retried && now >= retry_at {
                retried = true;
                for (key, address) in &peers {
                    if !heard.contains(key) {
                        send_query(*address);
                    }
                }
            }
            if now >= deadline {
                break;
            }
            let wake = if retried { deadline } else { retry_at };
            match tokio::time::timeout_at(wake, rx.recv()).await {
                Ok(Some(NetworkMessage::ShardResponse {
                    query_id: response_id,
                    term: response_term,
                    postings: remote,
                    snippets,
                    snippets_signature,
                    responder,
                    signature,
                    receipt,
                })) => {
                    // A shard response is only usable if it is bound to this
                    // query, comes from a node responsible for the term, and
                    // its receipt (when present) matches the results.
                    if response_id != query_id
                        || response_term.to_lowercase() != *term
                        || !peer_keys.contains(&responder)
                    {
                        continue;
                    }
                    // A response from a responsible peer means a retry to it
                    // is pointless even when the response is invalid.
                    heard.insert(responder);
                    if answered.contains(&responder) {
                        continue;
                    }
                    let message = shard_response_sign_message(
                        query_id, term, &remote, &challenge, &responder,
                    );
                    if !signature.verify(&responder, &message) {
                        continue;
                    }
                    if remote
                        .iter()
                        .any(|posting| posting.term.to_lowercase() != *term)
                    {
                        continue;
                    }
                    // Snippets are informational, but they still enter the
                    // local index. Accept only excerpts that the responder
                    // signed and that belong to a document in this response;
                    // an unsigned or foreign excerpt is ignored without
                    // discarding the postings.
                    let named: HashSet<ContentId> =
                        remote.iter().map(|posting| posting.content_id).collect();
                    let snippets_ok = if snippets.is_empty() {
                        true
                    } else {
                        snippets_signature.is_some_and(|snippets_signature| {
                            snippets_signature.verify(
                                &responder,
                                &shard_snippets_sign_message(
                                    query_id, term, &remote, &snippets, &responder,
                                ),
                            )
                        }) && snippets.len() <= named.len()
                            && snippets
                                .iter()
                                .all(|snippet| named.contains(&snippet.content_id))
                    };
                    if let Some(receipt) = &receipt {
                        if !receipt_valid(receipt, term, &challenge, &responder, &remote) {
                            continue;
                        }
                        outcome.receipts.push(receipt.clone());
                    }
                    if snippets_ok {
                        self.index.record_snippets(
                            snippets
                                .iter()
                                .map(|snippet| (snippet.content_id, snippet.snippet.as_str())),
                        );
                    }
                    answered.insert(responder);
                    outcome.postings.extend(remote);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    // The retry is sent at the top of the next iteration; a
                    // deadline timeout with no retry left ends the wait.
                    if retried {
                        break;
                    }
                }
            }
        }
        outcome.answered = answered.len();
        self.pending_queries.lock().unwrap().remove(&query_id);
        outcome
    }

    /// Federated search over onion circuits: the local index contributes its
    /// own postings, and every remote shard answer is requested through a
    /// three-hop circuit ending at that shard's responsible node. Shard nodes
    /// learn the term and the circuit's relays; the request names neither the
    /// requester's address nor its identity (see `docs/security.md`).
    ///
    /// Returns an error instead of silently falling back to direct traffic when
    /// the swarm is too small to build a circuit. A partial result is returned
    /// when at least one remote shard answered; missing shards simply contribute
    /// nothing.
    pub async fn query_private(&self, query: &str) -> Result<Vec<SearchResult>, PrivacyError> {
        self.query_private_report(query)
            .await
            .map(|report| report.results)
    }

    /// Like [`Self::query_private`], plus shard coverage for a partial-result
    /// warning.
    pub async fn query_private_report(&self, query: &str) -> Result<SearchReport, PrivacyError> {
        // Private mode has no circuits: the gateway does the lookup.
        if self.engine.is_private() {
            return Ok(self.query_report(query).await);
        }
        // A young swarm has not gossiped yet, so a relay may not know the
        // next hop of the circuit it is asked to forward. Hand every direct
        // peer the table first (the same message the periodic loop sends),
        // so relays can resolve each other before the first cell arrives.
        // Only once: this goes out under our identity to every direct peer,
        // exits included, so repeating it before each query would let an exit
        // pair the two by timing. The periodic exchange covers later joiners.
        if !self.announced_for_private.swap(true, Ordering::Relaxed) {
            self.engine.announce_peer_table_now(self.keypair.public);
            // The announcement is signed by this node: do not let the first
            // query follow it at once.
            let pause = 500 + rand::random::<u64>() % 1500;
            tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
        }
        let terms = search::tokenize(query);
        let mut postings = Vec::new();
        let mut receipts = Vec::new();
        let mut shards_expected = 0;
        let mut shards_answered = 0;
        for term in &terms {
            let shard = self.responsible_nodes(&search::shard_id(term));
            let exits: Vec<PublicKey> = shard.into_iter().map(|(key, _)| key).collect();
            self.engine.reserve_onion_exits(&exits);
        }
        for term in &terms {
            let outcome = self.query_term_private(term).await?;
            postings.extend(outcome.postings);
            receipts.extend(outcome.receipts);
            shards_expected += outcome.expected;
            shards_answered += outcome.answered;
        }
        let snippets = self.index.snippets_snapshot();
        Ok(SearchReport {
            results: search::aggregate(postings, &snippets),
            receipts,
            shards_expected,
            shards_answered,
        })
    }

    async fn query_term_private(&self, term: &str) -> Result<TermOutcome, PrivacyError> {
        let mut outcome = TermOutcome {
            postings: self.index.postings_wire(term),
            ..TermOutcome::default()
        };
        let target = search::shard_id(term);
        let direct: std::collections::HashSet<PublicKey> =
            privacy::direct_peers(&self.engine).into_iter().collect();
        let responders: Vec<PublicKey> = self
            .responsible_nodes(&target)
            .into_iter()
            .map(|(key, _)| key)
            .filter(|key| *key != self.keypair.public && direct.contains(key))
            .collect();
        outcome.expected = responders.len();
        if responders.is_empty() {
            return Ok(outcome);
        }

        let mut tasks = JoinSet::new();
        let mut path_error: Option<PrivacyError> = None;
        for responder in &responders {
            // Random per exit: the node-wide counter also numbers
            // identity-signed queries, which would link the two.
            let query_id: u64 = rand::random();
            let path = match privacy::select_path_dynamic(&self.engine, Some(*responder)) {
                Ok(path) => path,
                Err(error) => {
                    path_error = Some(error);
                    continue;
                }
            };
            let mut challenge = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut challenge);
            // A per-request circuit key keeps the shard node from linking this
            // query to the browser's long-term identity, and the signed
            // challenge still proves a real requester round-trip.
            let circuit_key = Keypair::generate();
            let sender = circuit_key.public;
            let sender_signature = circuit_key.sign(&shard_query_sign_message(
                term, query_id, &sender, &challenge,
            ));
            let message = NetworkMessage::ShardQuery {
                term: term.to_string(),
                query_id,
                sender,
                challenge,
                sender_signature,
            };
            let engine = self.engine.clone();
            let expected = *responder;
            let term_owned = term.to_string();
            tasks.spawn(async move {
                let reply = engine
                    .send_onion_request_as(&circuit_key, &path, &message, PRIVATE_QUERY_TIMEOUT)
                    .await
                    .ok()?;
                let NetworkMessage::ShardResponse {
                    query_id: response_id,
                    term: response_term,
                    postings: remote,
                    snippets,
                    snippets_signature,
                    responder,
                    signature,
                    receipt,
                } = reply
                else {
                    return None;
                };
                if response_id != query_id
                    || responder != expected
                    || response_term.to_lowercase() != term_owned
                {
                    return None;
                }
                let signed = shard_response_sign_message(
                    query_id,
                    &term_owned,
                    &remote,
                    &challenge,
                    &responder,
                );
                if !signature.verify(&responder, &signed)
                    || remote
                        .iter()
                        .any(|posting| posting.term.to_lowercase() != term_owned)
                {
                    return None;
                }
                let named: std::collections::HashSet<ContentId> =
                    remote.iter().map(|posting| posting.content_id).collect();
                let snippets = if snippets.is_empty() {
                    Vec::new()
                } else if snippets_signature.is_some_and(|snippets_signature| {
                    snippets_signature.verify(
                        &responder,
                        &shard_snippets_sign_message(
                            query_id,
                            &term_owned,
                            &remote,
                            &snippets,
                            &responder,
                        ),
                    )
                }) && snippets.len() <= named.len()
                    && snippets
                        .iter()
                        .all(|snippet| named.contains(&snippet.content_id))
                {
                    snippets
                } else {
                    Vec::new()
                };
                if let Some(receipt) = &receipt {
                    if !receipt_valid(receipt, &term_owned, &challenge, &responder, &remote) {
                        return None;
                    }
                }
                Some((remote, snippets, receipt))
            });
        }

        let mut answered = 0usize;
        while let Some(joined) = tasks.join_next().await {
            let Ok(Some((remote, snippets, receipt))) = joined else {
                continue;
            };
            answered += 1;
            self.index.record_snippets(
                snippets
                    .iter()
                    .map(|snippet| (snippet.content_id, snippet.snippet.as_str())),
            );
            outcome.postings.extend(remote);
            if let Some(receipt) = receipt {
                outcome.receipts.push(receipt);
            }
        }
        outcome.answered = answered;
        if answered == 0 && !responders.is_empty() {
            return Err(path_error.unwrap_or_else(|| {
                PrivacyError::RequestFailed(format!(
                    "no shard node answered '{}' through an onion circuit",
                    term
                ))
            }));
        }
        Ok(outcome)
    }

    /// Retrieve a bundle by content id through independent onion circuits. Each
    /// candidate exit is asked in its own circuit, so no peer sees both the
    /// requester and the content id. The first content-addressed answer wins.
    ///
    /// Artifacts larger than [`PRIVATE_CHUNK_LEN`] are pulled chunk by chunk
    /// from the same holder over fresh circuits and verified against the
    /// requested content id, so the bytes never travel in the clear. Anything
    /// over [`MAX_PRIVATE_BUNDLE`] is refused rather than assembled unbounded.
    pub async fn fetch_private(&self, content_id: &ContentId) -> Result<Vec<u8>, PrivacyError> {
        if let Some(bytes) = self.host.get(content_id) {
            return Ok(bytes);
        }
        // Private mode has no circuits: the gateway sends the whole artifact.
        if self.engine.is_private() {
            return self.fetch(content_id).await.ok_or_else(|| {
                PrivacyError::RequestFailed(format!("the gateway could not supply {content_id}"))
            });
        }
        let mut peers = privacy::direct_peers(&self.engine);
        if peers.len() < 3 {
            return Err(PrivacyError::NotEnoughPeers {
                needed: 3,
                available: peers.len(),
            });
        }
        peers.shuffle(&mut rand::thread_rng());
        peers.truncate(MAX_PRIVATE_FETCH_PEERS);
        self.engine.reserve_onion_exits(&peers);
        let requested = *content_id;

        // Phase 0: ask every candidate for a zero-length range. The reply is a
        // tiny 4 KiB onion message that only reports the total length, so
        // probing eight peers does not flood the return path with eight 48 KiB
        // chunk replies.
        let mut tasks = JoinSet::new();
        for exit in peers {
            // One unusable candidate must not abort the fetch: every peer is
            // asked in its own circuit, and the first answer wins.
            let Ok(path) = privacy::select_path_dynamic(&self.engine, Some(exit)) else {
                continue;
            };
            let engine = self.engine.clone();
            tasks.spawn(async move {
                let circuit_key = Keypair::generate();
                let message = NetworkMessage::FetchArtifactChunk {
                    content_id: requested,
                    offset: 0,
                    len: 0,
                };
                // A silent or unreachable exit is just a candidate that did
                // not answer; the other probes still race.
                let reply = engine
                    .send_onion_request_as(&circuit_key, &path, &message, PRIVATE_FETCH_TIMEOUT)
                    .await
                    .ok()?;
                let NetworkMessage::ArtifactChunkResponse {
                    content_id,
                    offset,
                    total_len,
                    data,
                } = reply
                else {
                    return None;
                };
                if content_id != requested || offset != 0 || !data.is_empty() {
                    return None;
                }
                let total = total_len as usize;
                if total == 0 || total > MAX_PRIVATE_BUNDLE {
                    return None;
                }
                Some((exit, total))
            });
        }

        let (exit, total) = {
            let mut holder = None;
            while let Some(joined) = tasks.join_next().await {
                if let Ok(Some(found)) = joined {
                    holder = Some(found);
                    break;
                }
            }
            holder.ok_or_else(|| {
                PrivacyError::RequestFailed(
                    "no peer answered the private artifact probe".to_string(),
                )
            })?
        };

        // Phase 1: fetch the first chunk from the chosen holder, with one
        // retry on a fresh circuit.
        let mut assembled = None;
        for _ in 0..2 {
            let path = privacy::select_path_dynamic(&self.engine, Some(exit))?;
            let circuit_key = Keypair::generate();
            let message = NetworkMessage::FetchArtifactChunk {
                content_id: requested,
                offset: 0,
                len: PRIVATE_CHUNK_LEN as u32,
            };
            let Ok(NetworkMessage::ArtifactChunkResponse {
                content_id,
                offset,
                total_len,
                data,
            }) = self
                .engine
                .send_onion_request_as(&circuit_key, &path, &message, PRIVATE_FETCH_TIMEOUT)
                .await
            else {
                continue;
            };
            if content_id != requested || offset != 0 || total_len as usize != total {
                continue;
            }
            let Some(bytes) = decode_artifact_chunk(&data) else {
                continue;
            };
            if bytes.len() != total.min(PRIVATE_CHUNK_LEN) {
                continue;
            }
            assembled = Some(bytes);
            break;
        }
        let mut assembled = assembled.ok_or_else(|| {
            PrivacyError::RequestFailed(
                "the private artifact holder did not serve its first chunk".to_string(),
            )
        })?;

        // Phase 2: pull the remaining chunks from the same holder, four
        // circuits at a time. Each chunk uses a fresh circuit key; all exits
        // are the same peer, so the bytes stay content-addressed.
        let mut offset = assembled.len();
        while offset < total {
            let mut batch = JoinSet::new();
            let mut expected: Vec<(usize, usize)> = Vec::new();
            for _ in 0..MAX_PRIVATE_CHUNKS_IN_FLIGHT {
                if offset >= total {
                    break;
                }
                let chunk_offset = offset;
                let chunk_len = (total - chunk_offset).min(PRIVATE_CHUNK_LEN);
                offset += chunk_len;
                expected.push((chunk_offset, chunk_len));
                let path = privacy::select_path_dynamic(&self.engine, Some(exit))?;
                let engine = self.engine.clone();
                batch.spawn(async move {
                    for _ in 0..2 {
                        let circuit_key = Keypair::generate();
                        let message = NetworkMessage::FetchArtifactChunk {
                            content_id: requested,
                            offset: chunk_offset as u32,
                            len: chunk_len as u32,
                        };
                        let reply = match engine
                            .send_onion_request_as(
                                &circuit_key,
                                &path,
                                &message,
                                PRIVATE_FETCH_TIMEOUT,
                            )
                            .await
                        {
                            Ok(reply) => reply,
                            Err(_) => continue,
                        };
                        let NetworkMessage::ArtifactChunkResponse {
                            content_id,
                            offset: response_offset,
                            total_len,
                            data,
                        } = reply
                        else {
                            continue;
                        };
                        if content_id != requested
                            || response_offset as usize != chunk_offset
                            || total_len as usize != total
                        {
                            continue;
                        }
                        if let Some(bytes) = decode_artifact_chunk(&data) {
                            if bytes.len() == chunk_len {
                                return Some((chunk_offset, bytes));
                            }
                        }
                    }
                    None
                });
            }

            let mut received = Vec::new();
            while let Some(joined) = batch.join_next().await {
                if let Ok(Some(chunk)) = joined {
                    received.push(chunk);
                }
            }
            if received.len() != expected.len() {
                return Err(PrivacyError::RequestFailed(format!(
                    "artifact {content_id} was incomplete over onion circuits"
                )));
            }
            received.sort_by_key(|(chunk_offset, _)| *chunk_offset);
            for (index, (expected_offset, expected_len)) in expected.iter().enumerate() {
                let (chunk_offset, bytes) = &received[index];
                if chunk_offset != expected_offset || bytes.len() != *expected_len {
                    return Err(PrivacyError::RequestFailed(format!(
                        "artifact {content_id} had a mismatched onion chunk"
                    )));
                }
                assembled.extend_from_slice(bytes);
            }
        }

        if assembled.len() != total || ContentId::compute(&assembled) != requested {
            return Err(PrivacyError::RequestFailed(format!(
                "artifact {content_id} did not verify after onion fetch"
            )));
        }
        if let Ok(bundle) = Bundle::deserialize(&assembled) {
            let _ = self.host.store(assembled.clone());
            self.index.record_title(requested, bundle.title.clone());
            self.index.index_bundle(requested, &bundle);
        }
        Ok(assembled)
    }

    /// Retrieve a bundle by content id: from the local host if present,
    /// otherwise from any peer. Fetched bundles are cached and indexed.
    pub async fn fetch(&self, content_id: &ContentId) -> Option<Vec<u8>> {
        self.fetch_within(content_id, self.engine.timeout(FETCH_TIMEOUT))
            .await
    }

    async fn fetch_within(&self, content_id: &ContentId, wait: Duration) -> Option<Vec<u8>> {
        if let Some(bytes) = self.host.get(content_id) {
            return Some(bytes);
        }
        let peers = self.peer_addresses();
        if peers.is_empty() {
            return None;
        }
        // The first caller asks the peers; later ones wait for its answer.
        let (mut rx, first) = {
            let mut pending = self.pending_fetches.lock().unwrap();
            match pending.get(content_id) {
                Some(fetch) => (fetch.done.subscribe(), false),
                None => {
                    let (done, rx) = broadcast::channel(1);
                    pending.insert(
                        *content_id,
                        PendingFetch {
                            done,
                            asked: peers.len(),
                            missed: HashSet::new(),
                        },
                    );
                    (rx, true)
                }
            }
        };
        if first {
            for address in &peers {
                let _ = self.engine.send_to_addr(
                    *address,
                    NetworkMessage::FetchArtifact {
                        content_id: *content_id,
                    },
                );
            }
        }
        let result = match tokio::time::timeout(wait, rx.recv()).await {
            Ok(Ok(bytes)) => bytes,
            _ => None,
        };
        drop(rx);
        let mut pending = self.pending_fetches.lock().unwrap();
        if pending
            .get(content_id)
            .is_some_and(|fetch| fetch.done.receiver_count() == 0)
        {
            pending.remove(content_id);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pwb_core::spec::{PlainNode, Tag};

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
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        )
        .serialize()
    }

    #[test]
    fn test_responsible_nodes_include_self_and_cap_at_replication() {
        let engine = NodeEngine::new(pwb_core::net::NodeConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            keypair: Keypair::generate(),
            bootstrap_peers: Vec::new(),
            stun_server: None,
            max_peers: 100,
            heartbeat_interval: Duration::from_secs(30),
        });
        let service = DistributedSearch::new(
            engine,
            Arc::new(SearchEngine::new()),
            Arc::new(ArtifactHost::new()),
            Keypair::generate(),
        );
        // Before start(), local_addr is None, so only peers would appear; with
        // no peers the responsible set is empty but must not panic.
        assert!(service.responsible_nodes(&search::shard_id("x")).len() <= SHARD_REPLICATION);
    }

    #[test]
    fn on_behalf_lookups_are_capped_and_misses_remembered() {
        let key = Keypair::generate().public;
        let limits = OnBehalf::shared(key);
        assert!(Arc::ptr_eq(&limits, &OnBehalf::shared(key)));

        let client = Keypair::generate().public;
        let mut slots: Vec<_> = (0..ON_BEHALF_PER_CLIENT)
            .map(|_| limits.admit(client).expect("under the client cap"))
            .collect();
        assert!(limits.admit(client).is_none(), "per-client cap");
        while slots.len() < ON_BEHALF_TOTAL {
            let other = Keypair::generate().public;
            slots.push(limits.admit(other).expect("under the total cap"));
        }
        assert!(limits.admit(Keypair::generate().public).is_none());
        slots.clear();
        assert!(limits.admit(client).is_some(), "slots are returned");

        let missing = Missing::Term("x".to_string());
        assert!(!limits.is_missing(&missing));
        limits.remember_missing(missing.clone());
        assert!(limits.is_missing(&missing));
    }

    #[test]
    fn test_index_and_publish_populates_local_index() {
        let engine = NodeEngine::new(pwb_core::net::NodeConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            keypair: Keypair::generate(),
            bootstrap_peers: Vec::new(),
            stun_server: None,
            max_peers: 100,
            heartbeat_interval: Duration::from_secs(30),
        });
        let service = DistributedSearch::new(
            engine,
            Arc::new(SearchEngine::new()),
            Arc::new(ArtifactHost::new()),
            Keypair::generate(),
        );
        let bytes = bundle_bytes("Plain Web Demo", "decentralized search engine");
        let cid = service.index_and_publish(&bytes).expect("indexed");
        assert!(service.index().title(&cid).is_some());
        assert!(!service.index().postings_wire("decentralized").is_empty());
    }
}
