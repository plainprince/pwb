# PlainWeb Security Model — Onion Routing

What the `pwb-core::onion` design protects, and — just as important — what it
does **not**. This document scopes the onion layer only; see
[§2 Onion Routing & Encryption](design/02-onion-routing.md) for the design and
[Protocol Reference](protocol.md) for pinned constants.

> **Status (updated 2026-12-19): the onion layer is wired into `NodeEngine`.**
> Ordinary `NetworkMessage`s travel in signed, encrypted envelopes
> (`pwb-core/src/net/envelope.rs`): ephemeral X25519 + ChaCha20-Poly1305, an
> Ed25519 signature over the header and ciphertext, replay protection, and
> fragmentation to 1200-byte datagrams. A 512-byte onion cell is recognised
> ahead of envelope decoding and relayed hop-by-hop from the relay's own
> socket; its payload is chunked across cells, reassembled at the exit, and
> delivered with the originator's signature. Requests can attach a return path
> (the earlier relays in reverse, ending at a **one-time return key**), so an
> exit answers through the same circuit with [`NodeEngine::send_onion_reply`].
> The return path carries neither the requester's address nor its long-term
> onion key (an identity-signed request still names the requester as its
> signer); [what the exit can still learn](#1-the-exit-hop-sees-the-request) is
> listed below. The guarantees below apply to
> messages sent through [`NodeEngine::send_onion`] or
> [`NodeEngine::send_onion_request`]; an ordinary envelope still reveals the
> sender's real address to its directly-connected recipient, which is the point
> of the separate onion path.

The onion layer is a Sphinx-style fixed-size cell network: every request travels
as a **512-byte** [`OnionCell`] whose routing slots and payload are encrypted in
independent layers, one per relay. Each hop peels its layer, shifts the slot
stack, and re-emits an identically-sized cell. Transport re-originates every
datagram from the forwarding relay's own socket.

Constants referenced below: `CELL_SIZE=512`, `ONION_VERSION=1`, `MIN_HOPS=3`,
`MAX_LAYER_SLOTS=6`, `PAYLOAD_MAX=118` (`pwb-core/src/onion/constants.rs`).

---

## What it protects against

### 1. Confidentiality of payloads to relays and observers

Each hop's layer key and payload sub-key are derived (BLAKE3 `derive_key`, separate
contexts) from the ECDH shared secret between the cell's **fresh per-cell
ephemeral X25519 key** and that relay's long-term X25519 key. Only the sender and
hop `i` can compute `shared_i`, so:

- An on-path observer cannot read any slot or the payload.
- An intermediate relay cannot read the payload — it is sealed to the exit hop's
  payload sub-key only.
- The exit hop decrypts the payload, but no earlier hop can.

### 2. Wire metadata: payload length and packet type

Every cell is exactly `CELL_SIZE` bytes. The payload region is a **fixed-size**
plaintext (length prefix + payload + random padding) before sealing, so the
ciphertext length never reveals the plaintext size. `cell_kind` is framing only
and never encodes a query/packet type. Consequently an observer cannot learn the
query contents, its exact length, or the packet type from a cell. The number of
cells shows which of the two envelope classes (4 KiB or 48 KiB) a message is in,
and an exit reads the hop count from the return path.

### 3. Hook position and "final hop" indistinguishability

Directives carry **no position, no path length, and no final-hop flag** — only
`FORWARD <next relay>` or `DELIVER`. Unused trailing slots are sender-random
padding that shifts forward as the stack is peeled, so a relay cannot tell where
the last real hop sits. Two worlds where a relay's next hop is (or is not) the
final destination produce a byte-identical observable; only the downstream
behaviour diverges. This is pinned by
`test_intermediate_cannot_tell_if_next_hop_is_destination`.

### 4. Origin IP masking at every hop

`pwb-core::net::CellChannel` binds a UDP socket per node and **re-originates**
each datagram from its own socket toward the next relay's registered address. The
envelope is *exactly the cell bytes* — there is no source-address field to carry,
spoof, or strip. A receiving hop therefore observes only the previous relay's IP;
the originator's address stops at the entry hop. `recv_cell` accepts only
exactly-`CELL_SIZE` datagrams.

`pwb-browser` uses this for `search.plain` queries, `.pwb` registry resolution,
and content/artifact fetches by default. `--direct` switches those lookups to
the authenticated direct transport, where the peer sees this machine's address;
there is no silent direct fallback when a circuit cannot be built.

### 5. Hiding the requester's identity from the exit

A reply needs a return path, and the exit reads all of it. Its last hop is a
**one-time X25519 key**, generated for that request and registered with the
entry relay in a sealed `ReturnKeyRegister` message, which the entry
acknowledges. The entry forwards reply cells naming that key to the requester.
Consequences:

- The requester's long-term onion key (derivable from its identity) never
  appears in a request, and two requests never share a return key.
- A one-time key only accepts the reply to its own request. It never forwards a
  cell, and a reply addressed to the long-term key is ignored, so an exit cannot
  confirm a guess about who is asking by watching what gets accepted.
- Without an acknowledgement the request is **not sent**. Another entry is
  tried (never another exit), and there is no fallback to the long-term key.
- A relay accepts a registration only from an address that answered its `Ping`,
  and holds at most 256 per peer, 256 per source address (IPv6 /64) and 4096 in
  total, each for at most 60 seconds. A full table drops the oldest key of the
  heaviest source. An attacker with thousands of real addresses can still
  shorten other requesters' registrations.

Private search, content fetch, and `.pwb` resolution also sign each request with
a throwaway key and number it at random. Chat, and any caller of
`send_onion_request` or `send_onion`, signs with the node identity: there the
exit is meant to know who is asking.

#### Where the exit sends a reply

A reply can be many times larger than its request (a 4 KiB envelope in, up to
48 KiB out, about 535 cells), so the requester must not choose who receives it.
The exit discards the first-return-relay address written in the request and
answers the source address of the cell that completed the request. It does not
look the relay up in its peer table: gossip can file any address under any key,
and an exit need not know that relay. Limits:

- Cells carry no proof of their source, so an exit delivers a request only
  after the address it came from echoes a punch probe. A sender spoofing a UDP
  source gets two 113-byte probes sent there, not the reply. **Exception:** the
  spoofed address of a PlainWeb node echoes the probe and then receives the
  reply cells (which it discards).
- An exit running an older version still sends to the address in the request.
- Relays after the first return relay are resolved from each relay's own peer
  table (or its return-key registrations), one cell out per cell in. Those
  tables include gossiped, unverified addresses, so a relay can be made to send
  single cells to an address it has only heard about, without amplification.

### 6. Timing and traffic analysis (raised cost)

Cover traffic (`CoverTraffic` / `CoverDispatch`) emits decoy cells that are
byte-for-byte shaped like real requests: ordinary `cell_kind` 0 cells over
randomized paths with uniformly random payloads of random length. Dispatch is
scheduled at **exponentially distributed, clamped intervals** (memoryless,
re-sampled every firing) so there is no fixed period for an analyst to lock onto.
This makes a single relay's traffic harder to characterize, but see the
counterpart in "not protect against" §4. The engine dispatches cover cells
only when started with `--cover-traffic` (default schedule: exponential,
clamped to 5-120 s with a 30 s mean), so the protection is opt-in and costs
bandwidth.

### 7. Recorded-cell forward secrecy

The per-cell ephemeral X25519 secret is generated for one cell and discarded
after encapsulation; the derived layer/payload keys are single-use, which is why
the AEAD can safely run with an all-zero nonce. A relay's long-term key leaking
*later* does not decrypt previously captured cells: recomputing `shared_i`
requires the per-cell ephemeral secret, which no longer exists.

### 8. Directive integrity / tamper resistance

Slots and the payload are ChaCha20-Poly1305 AEAD blobs. A relay only acts on a
front slot that authenticates under its layer key; a corrupted or misaddressed
front slot makes `peel` return `Ok(None)` and the relay silently drops the cell.
Altering a directive to redirect a forward cannot survive authentication at the
next hop.

---

## What it does **not** protect against

### 1. The exit hop sees the request

The payload is sealed to the **exit hop** — by construction the last relay
decrypts it. Unless the application adds its own end-to-end encryption *above*
the onion layer, the exit learns the query/content. The destination service is
part of the path, so it necessarily knows it was the recipient. It also learns:

- every relay of the circuit, the entry included, and therefore the path
  length, plus the address of the first return relay (the hop that delivered
  the request) and whatever address the requester wrote for it;
- the signer of the request: a throwaway key for private lookups, the node
  identity for chat and other identity-signed requests;
- timing. Circuits are built only from the requester's **direct peers**, so the
  exit is normally a peer that already knows the requester's identity and IP
  address. Nothing in the request names them, but the exit can correlate its
  arrival with that peer's other traffic (pings, peer exchange, the peer table
  announced before a process's first private query, which is separated from the
  query only by a random 0.5 to 2 s). In a swarm of a few nodes there are very
  few possible requesters.
- the requester's identity, if it was recently its **entry**. A registration is
  signed with the node identity and precedes the throwaway-signed request by
  milliseconds. A requester therefore keeps one entry relay and keeps it out of
  its exits, but cannot when every usable relay is also an exit (small swarms,
  or a fan-out over all direct peers), after an entry fails, or across a
  restart. Return keys are not registered ahead of time.

### 2. The entry hop sees the originator, and cells are linkable

The entry relay is the originator's first peer: it observes the originator's
real source IP, its identity, the one-time return key it registers, and the
timing of its traffic. One entry relay is reused for 10 minutes; there are no
long-lived guard nodes.

A cell keeps the **same ephemeral key and payload ciphertext on every hop**.
Any two relays on a circuit, or an observer of two of its links, can match
cells byte for byte without timing analysis. So an entry that colludes with
**any** later relay, the exit included, links the originator to the request.

### 3. Endpoint compromise

Nothing here defends against malware or an observer on the originator's or
destination's device, or a compromised browser/node process. The onion layer
starts above the local endpoint.

### 4. Global passive adversary / timing correlation

A network-wide adversary that observes **both** ends of a link can correlate the
distinctive timing (and count/rate) of a cell entering one relay with a cell
leaving another, or simply match the unchanged cell bytes. Fixed cell sizes
hide content and cover traffic raises the cost of timing analysis, but neither
defeats an observer that sees enough links. Cover traffic also costs
bandwidth and only helps where it is actually running: pass `--cover-traffic`
to enable it.

### 5. Colluding relays and Sybil path capture

Anonymity depends on path *selection*. Request paths are **not** length
randomized: they are 3 to 5 relays chosen by swarm size and health
(`pwb-node::privacy`). `randomize_path` pads only cover-traffic paths. If an adversary controls a large fraction of
relays (Sybil) or holds the entry and exit positions (end-to-end collusion), it
can deanonymize. There are no long-lived **entry guards**: one entry relay is
reused for 10 minutes and kept out of exits, but the entry can change when it
is unusable or is also an exit. The predecessor and traffic-confirmation attacks
against random path selection remain in scope.

### 6. No sender authentication — open participation

Directives authenticate the *cell contents*, not the *originator*. Any node that
knows a relay's long-term public key can encapsulate a cell addressed to it, and
an entry relay cannot tell a legitimate participant from an arbitrary sender.
There is no access control at the onion layer.

### 7. Replay and denial of service

Cells carry **no circuit id or counter** (header bytes 2..8 are reserved zero,
"future: circuit id, cover epoch, flags"), but every relay keeps a bounded
cache of the exact cell ciphertext it recently accepted and drops duplicates
for five minutes. Re-injecting a captured cell therefore cannot repeat a peel
or a delivery; an attacker would need to re-encrypt it, which requires the
relay's key. The cache holds 65,536 digests with oldest-first eviction, and is
checked after the rate limits: a per-source-IP bucket (512 cells/s, 2048 burst)
and a global peel budget (4096/s, 8192 burst) still run before any
X25519/ChaCha work. Because a legitimate retransmission builds fresh cells,
rejecting identical bytes does not drop normal traffic. A malicious relay or
observer can still drop, delay, reorder, or selectively forward cells, and
there are no delivery guarantees.

### 8. Multi-cell correlation for bulk transfers

`PAYLOAD_MAX` is 118 bytes per cell. `NodeEngine` fragments one logical
message into `PON1` cells and reassembles them at the exit. Before
fragmentation the signed `PON4` envelope is padded to a fixed 4 KiB size, or
to the 48 KiB maximum when it does not fit, so every transfer in a size class
produces the same cell count and an observer cannot fingerprint a bulk
transfer by its exact length. The framing still does **not** hide that the
cells belong to one message: they share a fragment id, leave the originator at
the same time, and traverse the same path. An observer that sees both ends can
correlate timing (and distinguish the two envelope classes) even though
payloads and exact sizes stay hidden.

### 9. Non-onion metadata

Other PlainWeb subsystems intentionally expose identities out of band and are
outside onion protection:

- LAN `discovery` beacons are signed but announce a peer's public key and listen
  port to the local network.
- `plain://nodes.plain?connect=<ip:port>/<pubkey_hex>` connection links carry the
  address and key in the clear (they are meant to be shared out of band).
- QR pairing payloads encode the same connection link.

### 10. Cryptographic and implementation invariants

Security rests on X25519, ChaCha20-Poly1305, and BLAKE3 `derive_key`, and on two
hard invariants that must never be violated:

- **Path uniqueness** — `validate_path` rejects duplicate relays and
  `randomize_path` filters dummy candidates that duplicate the route. A relay
  appearing twice would derive one key used twice with the zero nonce, which is
  catastrophic AEAD nonce reuse. This is a correctness/security requirement, not
  a style rule.
- **Single-use keys** — every cell must use a fresh ephemeral keypair. Reusing an
  ephemeral key across cells would reuse derived keys.

Failures in RNG, key handling, or these invariants invalidate the guarantees
above. Weakened or misconfigured cover traffic (e.g. `mean_interval` set to zero)
reduces timing resistance.

### 11. NAT traversal reveals your public IP to the STUN server

PlainWeb uses STUN (RFC 5389 Binding Request) so a node behind a router can
advertise its public IP:port in connection links instead of an unreachable
private LAN address. The default STUN server is Google's public STUN service
(`stun.l.google.com:19302`); use `--stun-server` to point at another one or
`--no-stun` to disable the query entirely.

This means the STUN server learns this node's public IP address and the fact
that it is participating in PlainWeb. That is inherent to how STUN works: the
server sees the source IP:port of the Binding Request and echoes it back in the
`XOR-MAPPED-ADDRESS` attribute. There is no way to discover your public address
through NAT without telling *some* server what it is.

Trade-off: without STUN, connection links contain private (RFC 1918) addresses
and the node is only reachable on its LAN, defeating internet join. With STUN,
the node is dialable from the internet at the cost of disclosing its public IP
to the STUN operator. Operators who do not want this disclosure can run their
own STUN server (or none) and accept LAN-only reachability.


### 12. Hole punching discloses your address to the rendezvous' choice

A `PunchSignal` makes a node send signed probes to an address. It is honoured
only from a rendezvous the node asked for that target in the last 10 seconds, or
(for the target side, which asks nothing) a configured bootstrap peer or one the
application named with `trust_rendezvous`. Such a rendezvous is still trusted to
name the address, at a limited rate.

### 13. Out of scope

This document covers the onion transport only. Content authenticity and
verification of `.pwb` bundles, domain/credit Sybil resistance, search-ranking
integrity, and censorship resistance are handled (or not) by other layers and
their own design docs.

---

## Summary

| Threat | Protected? |
|--------|-----------|
| Relay/observer reading payload contents | Yes |
| Exact payload length and packet type on the wire | Yes (two envelope size classes remain visible) |
| Path length | No (the exit reads it from the return path; paths are not randomized) |
| Distinguishing the final hop from an intermediate hop | Yes |
| Origin IP revealed to downstream relays by a request | Yes (but relays are direct peers and already know it) |
| Requester's long-term key in the return path | Yes (one-time return key; fails closed) |
| Exit made to flood a third party with a reply | Yes, unless the spoofed third party is itself a PlainWeb node (upgraded exits) |
| Requester identified by the signer of the request | Private lookups: yes. Chat and identity-signed requests: no, by design |
| Cells linkable across hops by colluding relays | No |
| Correlating the cells of one multi-cell message | Partial (fixed envelope classes hide exact size; shared fragment id and timing remain) |
| Timing characterization of one relay | Mitigated (cover traffic when enabled) |
| Recorded cells decrypted after a relay key leaks | Yes (per-cell forward secrecy) |
| Tampered directives surviving to the next hop | Yes (AEAD) |
| Exit hop learning the request | No (add end-to-end encryption above) |
| Entry hop learning originator IP | No |
| Compromised originator/destination endpoint | No |
| Global passive timing correlation | No |
| Colluding/Sybil relays, no guard nodes | No |
| Sender authentication / access control | Yes for the originator (signed inner message); no access control |
| Replay protection | Partial (exact-cell cache; no circuit id for re-encrypted replays) |
| DoS / rate limiting | Partial (authenticated messages are per-peer token-bucketed; onion cells are per-source token-bucketed with a global peel budget, so spoofed sources cannot exceed a fixed peel rate) |
| Multi-cell bulk-transfer correlation | Partial (fixed 4 KiB/48 KiB envelopes; fragment id and timing remain) |
| LAN beacons & connection links | No (out-of-band by design) |
| Public IP disclosed to STUN server for NAT traversal | No (trade-off: dialable from internet) |

[`OnionCell`]: ../pwb-core/src/onion/cell.rs
