# Running a public seed / rendezvous node

PlainWeb has no central server, but an internet join still needs one reachable
UDP address to start from. A **seed** is just a long-running `pwb-node` that
accepts those first connections, answers liveness probes, and gossips its peer
table through `PeerExchange`; it has no special authority over search, content,
or domain names.

The project already publishes one seed in `deploy/join.json`, so you do not
need to run a seed to use the network — flagless `pwb-node` joins
automatically. This page and
[`deploy/pwb-seed.service`](../deploy/pwb-seed.service) are the deployment
assets for running an *additional* seed. An extra seed is optional: one seed
is enough to join (peer exchange and the DHT take over after first contact),
and a second seed only reduces strain when the first is overloaded or slow,
or keeps joins working if it goes down.

## 1. Host and identity

Use a host with a public IPv4 **or IPv6** address (or a stable port-forward)
and open UDP 7921. An IPv6-only host works unchanged: pass
`--listen [::]:7921` and the node resolves seeds and STUN to IPv6 too. Reserve
UDP 7922 only if you also want LAN discovery on that host.

```sh
sudo groupadd --system pwb 2>/dev/null || true
sudo useradd --system --gid pwb --home /var/lib/pwb \
  --shell /usr/sbin/nologin pwb 2>/dev/null || true
sudo install -d -o pwb -g pwb -m 0750 /var/lib/pwb
sudo install -m 0755 target/release/pwb-node /usr/local/bin/pwb-node
```

The node creates its Ed25519 identity on first start. Run it once in the
foreground (or start the unit and read the log) to capture the public key:

```sh
sudo -u pwb /usr/local/bin/pwb-node \
  --listen 0.0.0.0:7921 --no-stun --data /var/lib/pwb
```

The startup banner prints `Node Identity Public Key` and the connection link:

```text
plain://nodes.plain?connect=seed.example.com:7921/<hex_pubkey>
```

That link is safe to publish: it contains only the address and public key.
Never copy the identity file (`identity.json`) off the host.

## 2. Run it under systemd

Copy [`pwb-seed.service`](../deploy/pwb-seed.service) to
`/etc/systemd/system/pwb-seed.service`, adjust `ExecStart` if the binary or
data path differs, then:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now pwb-seed
systemctl status pwb-seed
curl -s http://127.0.0.1:7711/health
curl -s http://127.0.0.1:7711/metrics | grep pwb_peers_connected
```

Keep `--health-addr` on loopback. The endpoint is read-only, but it still
reveals operational state and should not be exposed publicly.

The unit binds `--listen 0.0.0.0:7921`, which serves IPv4 peers only. On a
dual-stack or IPv6-only host change it to `[::]:7921`: one socket then serves
both families, and whatever seeds or STUN server the node resolves follow the
family it can dial. `ss -lunp | grep 7921` should show the address you
expect: `0.0.0.0:7921` for the default, `[::]:7921` for a dual-stack bind.

## 2b. Run it in Docker

A [`Dockerfile`](../Dockerfile) at the repo root builds a slim image with a
non-root user and a data volume at `/var/lib/pwb` (identity and state).

```sh
docker build -t pwb-seed .
docker run -d --name pwb-seed \
  -p 7921:7921/udp \
  -v pwb-seed-data:/var/lib/pwb \
  --restart unless-stopped \
  pwb-seed
docker logs pwb-seed   # prints the identity public key and connection link
```

The default flags are the same as the systemd unit (`--listen 0.0.0.0:7921`,
`--no-stun`, `--data /var/lib/pwb`, loopback health on `127.0.0.1:7711`).
Append flags after the image name to override them, for example
`--listen [::]:7921` for dual-stack. The health endpoint stays on loopback
inside the container unless you pass `--health-addr 0.0.0.0:7711
--health-public` and publish TCP 7711. Back up the volume (not `identity.json`
in clear text) if you want to keep the seed key across host rebuilds.

## 2c. Run it with the helper script

From the repo root, one command builds the image (if needed), starts the
container with the flags above and prints the identity key, connection link
and health status:

```sh
./run-seed.sh
```

The script first checks that `docker` and `curl` are installed and that the
Docker daemon is reachable. If `ufw` is installed and active, it allows UDP
7921 (and the health port only when `HEALTH_PORT` is set) with the comment
`pwb seed node`, without adding duplicate rules. If `ufw` is missing or
inactive, it says so and skips the firewall. It never installs or enables
ufw.

Use environment variables to change defaults, for example
`HEALTH_PORT=7711 ./run-seed.sh` to also publish the health endpoint, or
`CONTAINER=my-seed SEED_PORT=7922 ./run-seed.sh`. Run `./run-seed.sh stop` to stop
the container; the container and volume are kept.

## 3. Publish the join information

The default descriptor (`deploy/join.json`) is signed with the project's
release key, which lives outside the repository on the maintainer's machine
(`~/.pwb/join-release-identity.json`, `0600`). A descriptor you sign yourself
with `pwb-node --write-join` has a different signer, so clients pinning the
current signer (`137b303838f79e03eda3f26b4c62838d8c1cfca00ec6c113a0c89183f6add60a`)
would reject it. **Do not submit a re-signed `deploy/join.json` yourself.**

Instead, after your seed is reachable, open a PR (or issue) with just the
seed's connection link:

```text
plain://nodes.plain?connect=seed.example.com:7921/<seed_hex_pubkey>
```

A maintainer then re-runs [`deploy/publish-join.sh`](../deploy/publish-join.sh)
with **all** seeds (the existing ones from `deploy/join.json` plus yours) using
the existing release key, verifies with `pwb-node --verify-join`, and commits
the result. The full maintainer procedure — including rotation and emergency
withdrawal — is in the [publish-a-seed runbook](runbooks/publish-a-seed.md).

If you run your own separate network (not the default URL), you can publish
the descriptor yourself. This never starts the engine, so it is safe to run on
the seed host or on an operator machine:

```sh
pwb-node --write-join my-join.json \
  --join-seed 'seed.example.com:7921/<seed_hex_pubkey>' \
  --join-expires 1800000000 \
  --trust-anchor <attestor_hex_pubkey> --trust-anchor <attestor_hex_pubkey>
```

It prints `[Join] Signer public key: <hex>` and exits. Host the file at any
stable HTTPS URL and hand clients `--join <url>`. An explicit
`--bootstrap` / `PWB_BOOTSTRAP` still works and suppresses the default fetch;
either way the seed key is pinned, so a changed DNS answer cannot substitute a
different identity.

For a custom network, descriptors written by `--write-join` are signed with
the node identity, or with `--write-join-key <identity file>` when you want a
dedicated release key. Publish that signer key next to the descriptor and have
clients pass `--join-signer <hex>` (optionally with `--require-join-signature`).
The first signer a client sees is also remembered under `--data`, so a
compromised mirror cannot silently swap the seed list later.

For the default URL, [`deploy/publish-join.sh`](../deploy/publish-join.sh) is
maintainer-only: it reuses the existing release key
(`~/.pwb/join-release-identity.json`) — it only creates one on first use —
validates the seed links, writes the descriptor atomically, verifies it with
`--verify-join`, and prints the public signer key. It must be run with all
seeds every time, or omitted seeds are dropped. The full procedure — including
rotation and an emergency withdrawal — is in the
[publish-a-seed runbook](runbooks/publish-a-seed.md).

Check a descriptor (local or published) the way a client will, without
starting a node or creating an identity:

```sh
pwb-node --verify-join deploy/join.json \
  --join-signer <signer_hex> --require-join-signature
```

`--trust-anchor` is the independent funding authority; without it a node falls
back to the deterministic neighborhood of its live peers, which is exactly the
bootstrap-trust caveat described in
[production readiness](production-readiness.md). Publish anchor keys through a
channel that is not the seed's connection string (a signed release note, a
project website, or an operator config bundle), or the pin adds no independence.
Clients pick anchors out of the descriptor only when they were not pinned by
`--trust-anchor` themselves.

## 4. What the seed can and cannot do

- It can see the source addresses and timing of peers that connect to it, and
  it can drop or withhold traffic. It is an availability dependency.
- It **cannot** read onion payloads; onion cells are peeled per hop and the seed
  is only one hop unless a client chooses it as the exit.
- With pinned anchors it **cannot** invent funded domain claims: attestations
  must come from the pinned keys. Without pins it is only as trustworthy as the
  live peer neighborhood it supplies.
- It does not index the network by itself. Search and content still come from
  the peers that hold the shards and artifacts.

The seed **earns credits** for the rendezvous work it actually performs: every
newcomer it admits and every peer-table byte it hands out in a `PeerExchange` is
folded into a signed `RendezvousReceipt` and minted into the same signed ledger
as query, index, and relay work, under the same traffic floor (64 verified bytes
per credit), per-service cooldown, and epoch cap. Idle reachability mints
nothing, and because issuance is byte-bounded an operator cannot farm credits by
running a seed that serves no traffic. `pwb-node --status` shows the balance and
its `rendezvous` ledger entries.

Rotate or move a seed by publishing the new `host:port/<hex>`; the key stays
stable only if you carry the identity file to the new host. If the key changes,
clients must update their `--bootstrap` entry.
