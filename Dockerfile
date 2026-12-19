# syntax=docker/dockerfile:1
#
# PlainWeb seed / rendezvous node (pwb-node)
#
# Build:
#   docker build -t pwb-seed .
#
# Run (UDP 7921 must be reachable from the internet; state stays in pwb-seed-data):
#   docker run -d --name pwb-seed \
#     -p 7921:7921/udp \
#     -v pwb-seed-data:/var/lib/pwb \
#     --restart unless-stopped \
#     pwb-seed
#
# The node prints its identity public key and connection link on startup:
#   docker logs pwb-seed
# Keep identity.json in the volume: it is the seed's private key. Back it up
# encrypted instead of copying it off the host in clear text.
#
# Override the default flags by appending them after the image name, for
# example a dual-stack listen address:
#   docker run ... pwb-seed --listen '[::]:7921' --no-stun \
#     --data /var/lib/pwb --identity /var/lib/pwb/identity.json \
#     --health-addr 127.0.0.1:7711
#
# The health/metrics endpoint (TCP 7711) binds to loopback inside the
# container by default, because /status reveals operational state. To reach
# it from the host, override the flags and opt in explicitly:
#   -p 127.0.0.1:7711:7711/tcp ... pwb-seed --listen 0.0.0.0:7921 --no-stun \
#     --data /var/lib/pwb --identity /var/lib/pwb/identity.json \
#     --health-addr 0.0.0.0:7711 --health-public

# ---- builder ---------------------------------------------------------------
FROM rust:1-bookworm AS builder

WORKDIR /src

# Build only the node; the browser crate's GUI dependencies are not needed.
COPY Cargo.toml Cargo.lock ./
COPY pwb-core ./pwb-core
COPY pwb-web ./pwb-web
COPY pwb-browser ./pwb-browser
COPY pwb-node ./pwb-node

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p pwb-node \
    && cp target/release/pwb-node /usr/local/bin/pwb-node \
    && strip /usr/local/bin/pwb-node

# ---- runtime ---------------------------------------------------------------
FROM debian:bookworm-slim

# ca-certificates is needed for the HTTPS fetch of the signed join descriptor
# (deploy/join.json); curl is used by the HEALTHCHECK.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd --system --gid 10001 pwb \
    && useradd --system --uid 10001 --gid pwb --home-dir /var/lib/pwb \
       --shell /usr/sbin/nologin pwb \
    && install -d -o pwb -g pwb -m 0750 /var/lib/pwb

COPY --from=builder /usr/local/bin/pwb-node /usr/local/bin/pwb-node

# Keep both persisted state and the Ed25519 identity inside the volume.
ENV PWB_DATA=/var/lib/pwb \
    PWB_IDENTITY=/var/lib/pwb/identity.json

USER pwb
WORKDIR /var/lib/pwb

# 7921/udp is the public peer port. 7711/tcp is the loopback health/metrics
# endpoint (publish it only together with --health-public, see above).
EXPOSE 7921/udp 7711/tcp

VOLUME ["/var/lib/pwb"]

HEALTHCHECK --interval=30s --timeout=3s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:7711/health -o /dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/pwb-node"]
CMD ["--listen", "0.0.0.0:7921", \
     "--no-stun", \
     "--data", "/var/lib/pwb", \
     "--identity", "/var/lib/pwb/identity.json", \
     "--health-addr", "127.0.0.1:7711"]
