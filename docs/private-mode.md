# Private mode

Private mode is an opt-in client mode. It hides your IP address from PlainWeb
peers by sending everything through a **gateway** over a TCP connection that is
tunnelled through a SOCKS5 proxy (normally Tor). It uses a separate identity
and a separate data directory. If the proxy is down or no gateway answers, the
node exits: it never falls back to a direct connection.

Private mode is not a promise of anonymity. Read [What it does not hide](#what-it-does-not-hide)
before you rely on it.

## Why an alias is not enough

An onion path or a name alias cannot hide your IP address: every UDP packet
carries the source address. PlainWeb's own onion layer hides the requester's
key from the exit, but the entry relay is still one of your direct peers, and
it sees your address. Private mode avoids that by not sending UDP at all: no
listening socket, no STUN, no LAN discovery, no hole punching, no relaying and
no hosting.

## How it works

- The client opens TCP connections to one to three **gateways** through the
  SOCKS5 proxy. The proxy resolves gateway host names (for example `.onion`
  names), so the client never makes a DNS lookup for them.
- Each connection carries the normal signed and encrypted PlainWeb envelopes,
  length-framed, after a `PWBGW01` preamble. The first message must be a signed
  `Ping`; its signer is the client's session identity.
- The gateway does swarm lookups on the client's behalf (search, fetch, resolve,
  chat, rooms, blog). It keeps clients in a separate session table, never in
  its peer table, so clients are not gossiped, indexed, used as relays or
  persisted by the gateway.
- The client only accepts a fixed allowlist of messages from a gateway. It
  never serves requests.

See [Protocol Reference](protocol.md) and `pwb-core/src/net/{private,gateway,stream,socks5}.rs`.

## Run a private node

```sh
pwb-node --private \
  --proxy 127.0.0.1:9050 \
  --gateway <host.onion>:7930/<gateway public key, 64 hex> \
  --search "term"
```

`--gateway` can be repeated (1 to 3, the first is preferred; or set
`PWB_GATEWAY`). `--proxy` defaults to `127.0.0.1:9050`. The proxy must be a
loopback or private-range IP literal, never a name or a public address.
`--private` can also be set with `PWB_PRIVATE=1`.

What a private node can do:

| Action | Options |
|---|---|
| Search the swarm and fetch the top hit | `--search <query>` |
| Chat with a peer the gateway knows | `--chat <peer key>` (direct route only) |
| Join a room and post | `--room <name>` |
| Print identity and connected gateways, then exit | `--status` |
| Run as a daemon (room REPL, chat REPL) | no `--search` and no `--status` |

`--chat-via direct`, `--no-stun`, `--no-join` and `--no-health` are accepted
and have no effect. Everything else is refused, including options that need a
direct path (`--connect`, `--bootstrap`, `--join`, `--stun-server`, `--listen`,
`--host`, `--claim`, `--trust-anchor`, `--health-addr`, `--gateway-listen` and
every unknown option). Refusals happen before any file or socket is opened.
`PWB_BOOTSTRAP`, `PWB_JOIN`, `PWB_IDENTITY`, `PWB_DATA` and `PWB_DOMAIN_FILE`
are ignored with a notice (the browser also ignores `PWB_STORAGE_DIR`); the
profile is `~/.pwb/private/{identity.json,data}`.

If no gateway answers within about 95 seconds the node exits with an error.

## Run a private browser

```sh
pwb-browser --private \
  --proxy 127.0.0.1:9050 \
  --gateway <host.onion>:7930/<gateway public key> \
  "search.plain?q=term"
```

The browser's private mode can browse, search, fetch and resolve pages, open
rooms and the blog feed, and chat. Page `fetch` and WebSocket are refused.
Claims, hosting, publishing, relaying, earning and onion chat/search are not
available. The network page shows the mode and gateway keys without addresses.
Typed UNC and device paths (`\\host\share`, `\\?\...`, `\\.\...`) are refused
in private mode because Windows would open them outside Tor.

## Run a gateway

A gateway is an ordinary public `pwb-node` that also listens for private
clients over TCP. Put a Tor onion service (or another TCP proxy) in front of
that port.

```sh
pwb-node --gateway-listen 127.0.0.1:7930
```

Options:

- `--gateway-max-clients <n>`: concurrent clients (default 256).
- `--gateway-max-per-ip <n>`: concurrent clients per public source address
  (default 4). Loopback and private-range sources are exempt, because onion
  clients all arrive from the proxy's address.

Other limits are fixed: 32 connections not yet bound to an identity, 10 s to
send the first `Ping`, 20 accepts/s, 120 s idle, per-client and global frame
rates and memory caps. On-behalf lookups are capped per client and in total.

The gateway prints `[Gateway] Serving private clients on <addr>; gateway key <hex>`.
That key is the key clients pin in the gateway spec.

### Docker

The repository ships an opt-in Compose example in [`deploy/private-mode/`](../deploy/private-mode/README.md).
It has two files:

- `compose.yaml`: `pwb-node` private client and a Tor SOCKS proxy. `pwb-node` is
  only on an `internal: true` network with an isolated gateway, so it has no route
  to the internet or the host. Even if the code had a bug, it could not leak.
- `compose.gateway.yaml`: a public gateway node behind a Tor onion service. The
  gateway TCP port is not published.

Both need Docker Engine 28 or newer. Always pass `--build`: older images ignore
`--private` and `--gateway-listen` and run as ordinary public nodes. Check that
the log says `PlainWeb node in private mode`.

## Old nodes and compatibility

Private mode itself adds no change to the public wire format except the new TCP
gateway listener. An older public node cannot be a gateway until it is upgraded
and its operator runs `--gateway-listen`. Older binaries ignore `--private` and
`--gateway-listen` and connect publicly: **check the startup log before you
trust an old binary.**

Existing onion features that changed with the security fixes:

- An upgraded originator needs an upgraded **entry** relay for private lookups
  and onion chat. Middle and exit relays need no change. Until a reachable relay
  upgrades (for example the public seed), those requests fail with
  `ReturnKeyUnacknowledged`.
- Chat's `Auto` route falls back to direct only when no circuit can be selected,
  not when the selected circuit's entry does not acknowledge a key.
- An upgraded exit needs a previous hop that echoes punch probes. Every release
  with hole punching does.
- A rendezvous must be a configured bootstrap peer or one the application named
  with `NodeEngine::trust_rendezvous`. Dialling a peer is no longer enough to
  make it a rendezvous.

## What it does not hide

- **The gateway sees your requests.** It knows your private key, your search
  terms, the content IDs you fetch, and your chat recipients. A client reaches
  only the gateways you name, so choose one you trust.
- **The proxy sees what it carries.** Non-Tor proxies and Tor bridges can log.
  A compromised host or browser is outside this design.
- **Timing correlation and a global observer** can still link traffic to other
  traffic.
- **Public posts stay public.** Rooms and the blog feed are signed by your
  private identity; do not reuse a private identity in public mode.
- **Hosting, publishing, relaying and earning** are not possible in private
  mode.
- **Direct traffic from a public node** is still direct. Private mode is
  opt-in and client-only.
