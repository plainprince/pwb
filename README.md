[![plainprince/pwb repository activity](https://gitstock.org/plainprince/pwb/badge.webp)](https://gitstock.org/plainprince/pwb)

# pwb — PlainWeb

A serverless web with search built into the network and optional identifiability.

There are no central servers, no pools and no duplicate work. Indexing, ranking, verification and domain allocation are done by the network itself, sharded across nodes.

`.plain` holds the official built-in pages. Anyone can publish unofficial `.pwb` sites, with decentralized search and domain registration built in. It is written in Rust.

## How this is different from other P2P networks

Most existing projects do one job. I2P, Yggdrasil and DN42 move packets. Freenet stores content. BitTorrent and IPFS move files. Namecoin only hands out names. PlainWeb tries to be the whole path from a name to a page: a name registry, a content store, an index and a browser that talks to peers directly. That makes it broader, and also less proven than any single project below. There are notes on each of them further down.

## The network has a seed — extras are optional

PlainWeb ships no built-in bootstrap list. A stranger joins from anywhere on the public internet by fetching the signed join descriptor (`deploy/join.json`) and dialing a **seed**, which is a long-running `pwb-node` with a public address.

That descriptor is live now. It lists 1 seed and is signed by `137b303838f79e03eda3f26b4c62838d8c1cfca00ec6c113a0c89183f6add60a`, so `pwb-node` with no flags joins the public seed by itself. You do not have to run a seed to use the network.

**Want to help? Running an extra seed is optional.** One seed is enough to join. After that, peers gossip peer tables and the DHT takes over. An extra seed helps only when the single seed is overloaded or slow, or as a backup if it goes down.

Adding a seed now requires the release key, which the maintainers hold. If you run `publish-join.sh` yourself it signs with a different key, and clients that pin the current signer will reject it. So do not submit a re-signed `deploy/join.json` yourself. Do this instead:

1. Run a seed node: follow [docs/seed-node.md](docs/seed-node.md). Open UDP
   `7921` on a public VPS, install the systemd unit, and grab the printed
   connection link (`plain://nodes.plain?connect=host:7921/<hex_pubkey>`).
2. Open a PR (or issue) with just the seed link. A maintainer re-runs
   [deploy/publish-join.sh](deploy/publish-join.sh) with **all** seeds (existing
   + yours) using the existing release key, and commits the updated
   `deploy/join.json`.

Once that is merged, every new clone bootstraps from both seeds with no flags. The full procedure (rotation, withdrawal, emergency shutdown) is in [docs/runbooks/publish-a-seed.md](docs/runbooks/publish-a-seed.md).

## What it is

PlainWeb replaces legacy URLs and central search engines with peer-to-peer system protocols: `search.plain`, `register.plain`, `gossip.plain`, `nodes.plain`, `network.plain`, `chat.plain`, `blog.plain`, `help.plain`, `shortcuts.plain`, and `devtools.plain`. The `.plain` TLD is the **official** namespace. It holds the browser-shipped system pages plus the built-in content pages `welcome.plain` and `demo.plain`. The **unofficial** namespace (`.pwb`, `.non`, `.yep`, `.lam`, `.arch`, `.vio`, `.meh`, `.son`, `.isuearchbtw`, `.org`, `.net`, `.com` — [full list](docs/tlds.md)) holds user and network sites that participants claim with sparse credits.

## How PlainWeb compares to each network

These are my readings of each project's own docs. If something is wrong, open an issue.

I2P is a routing overlay. Routers build layered tunnels between key-based destinations, the netDb holds routing records, and names come from local address books. It carries other people's traffic and has years of hardening behind it. PlainWeb publishes and indexes pages instead, and its onion path is younger: no guard nodes, and cover traffic only when an operator turns it on.

Freenet is an encrypted datastore that keeps what people request, under mostly opaque hash keys. The old codebase is Hyphanet now; the newer Freenet project stores WebAssembly contracts. PlainWeb keeps bundles in the clear under their BLAKE3 hash and indexes their text, so search is part of the protocol and not an app on top. Freenet has darknet mode and twenty years of adversarial use. PlainWeb has neither.

DN42 is a VPN. Members tunnel to each other, run BGP, and share private address space and a private DNS root, so it carries any IP protocol. PlainWeb allocates no addresses and routes no IP. It resolves names through a gossip registry and fetches content by hash. DN42 is far more general and more mature. PlainWeb is easier to join, and it gives you only its own pages.

ZeroNet served sites from visitors' browsers over BitTorrent, signed with Bitcoin-style site keys and optionally named with Namecoin's `.bit`. Upstream stopped at 0.7.1 in 2019 and forks carry on. PlainWeb keeps the same idea, that whoever opens a page helps serve it, but uses its own UDP transport and DHT and adds a credit-priced name registry and keyword search. ZeroNet reached real users and had a working browser UI. PlainWeb is smaller and younger.

Reticulum is a cryptography-first stack that runs over almost any link, including LoRa at a few bits per second, with self-configuring paths and destination hashes as addresses. It moves packets; sites and store-and-forward come from layers above it, such as LXMF and NomadNet. PlainWeb assumes UDP and puts its effort into pages, an index and names. Reticulum is transport-agnostic and has a stable wire format. PlainWeb's format still changes.

Namecoin is a Bitcoin-derived chain of key/value records, used mostly for `.bit` names through a resolver. Values cap at 520 bytes, names expire, and the project calls itself experimental. For PlainWeb, names are one part of a stack, and claims cost earned credits rather than proof of work. Namecoin has a globally ordered chain behind it. PlainWeb's registry is gossip-merged with funding rules that are newer and less tested, and it can diverge across a partition.

Yggdrasil is a userspace IPv6 overlay. An address comes from the node's public key, peers connect over TCP, TLS, QUIC or WebSockets, and the network routes packets only. It calls itself an alpha research project. PlainWeb hands out no IP addresses; it maps names to content hashes and fetches bundles. Yggdrasil's routing is more mature and carries any IPv6 application. PlainWeb carries only its own pages.

BitTorrent and IPFS are the file-sharing case. A torrent is named by its infohash and IPFS content by a CID. Their DHTs store peer locations rather than the files, and neither has keyword search. IPFS keeps data only while someone pins it, and public gateways do the fetching for you. PlainWeb names whole pages, indexes their text, and lets a search find a page whose hash you never had. Both are far more widely used and tested, and they move large files far better.

## Security

Privacy here is precise. Read the [security model](docs/security.md) for what the onion design protects against, and what it does not. For an IP that PlainWeb peers cannot see, [private mode](docs/private-mode.md) sends all traffic through a gateway over Tor (opt-in, client-only; use the [Docker example](deploy/private-mode/README.md) to keep it isolated).

## Three layers

- **[pwb-web](pwb-web/README.md)** — author `.pml`, `.pss`, and `.pjs` sites and bundle them into `.pwb` artifacts.
- **[pwb-browser](pwb-browser/README.md)** — open `.pwb` bundles, build the DOM, run PlainJS, and render in a native window. To open sites it starts an **embedded node**: the node joins configured bootstrap peers, the published join descriptor, or LAN peers, and hosts and joins the network just enough to browse. Search, content fetch, and `.pwb` resolution go over onion circuits by default (`--direct` opts out).
- **[pwb-node](pwb-node/README.md)** — run a **full-fledged node**: host sites, index search, hold credits, claim domains, relay onion cells, verify peers' work, and run LAN discovery beacons. See [production readiness](docs/production-readiness.md) for the remaining operational gaps.

Shared primitives live in **[pwb-core](pwb-core/README.md)** (wire format, crypto, transport).

## Quick start

New here? [Join the network](docs/join-the-network.md) is the short version: start a node, connect to a peer, serve a site, query it, and check that it worked.

Building a page? Start with [Author a site](pwb-web/docs/quickstart.md) and the [PML/PSS reference](pwb-web/docs/language.md). Running a host? The [node operator quickstart](pwb-node/docs/hosting-quickstart.md) covers deployment, systemd, claims, updates, and monitoring.

```sh
# Layer 1 — compile a site folder into a .pwb bundle (demo_site is generated if absent)
cargo run -p pwb-web -- demo_site demo.pwb

# Layer 2 — browse a native system domain. Search, content fetch, and .pwb
# resolution run over onion circuits by default; --direct opts out (and
# reveals this machine's address to the peer it talks to).
cargo run -p pwb-browser -- "search.plain?q=untrackable"

# Layer 2 — browse the built-in welcome page
cargo run -p pwb-browser -- welcome.plain

# Layer 3 — run a serverless node. With no join flags it fetches the published
# join descriptor (deploy/join.json) and joins those seeds, so no hand-copied
# link is needed. --no-join stays on LAN discovery; --bootstrap /
# PWB_BOOTSTRAP pins a specific seed (a DNS name is fine). It prints its own
# connection link and a scan-to-pair QR.
cargo run -p pwb-node
```

To join a peer: run a node as above, copy the `plain://nodes.plain?connect=...` link it prints, and dial it from a second terminal (replace the sample link with the one your peer printed):

```sh
cargo run -p pwb-node -- --connect "plain://nodes.plain?connect=127.0.0.1:9000/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
```

Once you are paired, talk to that peer. Open `chat.plain` in the browser: sends are sealed, and they ride onion circuits when the browser runs in onion mode. Or reply from the daemon with an E2EE chat REPL over stdin. Transcripts persist under `<data>/chat.json`, and `--chat-via direct|onion|auto` picks how lines travel:

```sh
cargo run -p pwb-node -- --connect "<link>" --chat 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef --chat-via direct
```

Every sent line is acknowledged: the page marks it confirmed when the peer
answers within 8 seconds and unconfirmed when nothing does, and the REPL
prints the same outcome.

Rooms are the public side of the same page. `chat.plain` lists them, and every node joins `lobby` by default. A post is signed by its author and flooded to the whole network through whatever peers are around: members keep the history, bystanders relay it. So anyone can read along at `chat.plain?room=lobby`, or from the daemon:

```sh
cargo run -p pwb-node -- --connect "<link>" --room lobby
```

See the layer READMEs above for usage; each links into the protocol and design docs.

## Important Contributors

PlainWeb is built by the people on this list.
1. **[plainprince](https://plainprince.github.io)**
- project lead
2. **[developmental-suffering](https://github.com/developmental-suffering)**
- first contributor
3. **[askadityapandey](https://github.com/askadityapandey)**
- stylesheet source-order fix
4. **[shiwng](https://github.com/shiwng)**
- SymbolTable tests for pwb-core: interning, roundtrip, truncated decode
5. **[MadeBySaints](https://github.com/MadeBySaints)**
- Security patches

Want to be on it? Read [CONTRIBUTING.md](CONTRIBUTING.md) and open a PR — or
run a seed and publish its join descriptor, as described at the top of this
README. Every merged contribution earns a line here.

### IMPORTANT NOTICE
This repo is not a dumping ground for AI slop.

## Support me

XMR: 88EFNu1r7W8YEMv6Zh2b9CKqxkrToEQEFhG4iNUMLmEEbfvdkz1Duisi86GN8GYsYcFBFMtvzGfev4ZaX5muk5gD2NUdn2K

Use Freebuff: https://freebuff.com/?ref=ref-3563ea1e-5f87-4317-bb93-f41ed420bc90&via=rewards_link
