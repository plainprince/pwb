# PlainWeb docs

Everything you need to understand how PlainWeb works, linked in one place.

## Start here

- [Join the network](join-the-network.md) — build once, start a node, connect to a peer, serve a site, query the swarm. A handful of commands, with real output and troubleshooting.
- [Author a site (pwb-web quickstart)](../pwb-web/docs/quickstart.md) — folder to `.pwb` to local preview, with troubleshooting for each compile error.
- [PML, PSS, and PlainJS reference](../pwb-web/docs/language.md) — supported tags, attributes, selectors, properties, components, and script bundling.
- [Host a site (pwb-node quickstart)](../pwb-node/docs/hosting-quickstart.md) — deploy a node, claim a name, update content, back up identity, and monitor it.

## Protocol

- [Protocol Reference](protocol.md) — pinned constants, network parameters, and the `.plain` security rule, across every layer.
- [TLDs](tlds.md) — the full list of namespaces: reserved `.plain` and every claimable unofficial TLD.

## Security

- [Security Model — Onion Routing](security.md) — what the onion design protects against and what it does not.
- [Private mode](private-mode.md) — opt-in client mode that reaches the network only through a gateway over Tor; how to run it, Docker, and its limits.

## Design

- [§1 Core Architecture](design/01-core-architecture.md) — `pwb-core` consolidation; the shared network engine used by both `pwb-browser` and `pwb-node`.
- [§2 Onion Routing & Encryption](design/02-onion-routing.md) — fixed-size Sphinx-style cells, path rules, and cover traffic.
- [§3 Decentralized Node Discovery](design/03-node-discovery.md) — LAN beacons, connection links, QR pairing, and the Kademlia DHT.
- [§4 Anti-Sybil Credit System](design/04-credit-system.md) — proof-of-time credit minting, peer-attested ledger, and blind vouchers.
- [§5 Pricing & Gossip Merging](design/05-pricing-and-merge.md) — rolling-average domain pricing and partition merge reconciliation.

## Operations

- [Running a public seed / rendezvous node](seed-node.md) — host, firewall, systemd, join link, and trust-anchor publication.
- [Runbook: publish a seed and its join descriptor](runbooks/publish-a-seed.md) — end-to-end host, signing-key, descriptor, verification, and rotation procedure.
- [Production readiness](production-readiness.md) — what is hardened, what remains open.

## Layer references

- [pwb-core](../pwb-core/README.md) — shared primitives (spec, wire, crypto, transport).
- [pwb-web](../pwb-web/README.md) — authoring & site compilation.
- [pwb-browser](../pwb-browser/README.md) — runtime & renderer.
- [pwb-node](../pwb-node/README.md) — hoster, miner, and system domains.
