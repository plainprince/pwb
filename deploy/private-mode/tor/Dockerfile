# Tor from Debian, used for both the client SOCKS proxy and the gateway's
# onion service. The role is chosen by the command line in the compose files.
FROM debian:trixie-slim

# netcat is only used by the health check.
RUN apt-get update \
    && apt-get install -y --no-install-recommends tor netcat-openbsd ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o debian-tor -g debian-tor -m 0700 /var/lib/tor

COPY torrc /etc/tor/torrc

USER debian-tor
VOLUME ["/var/lib/tor"]

# Healthy once Tor has bootstrapped (asked over the loopback control port).
HEALTHCHECK --interval=5s --timeout=5s --start-period=180s --retries=3 \
    CMD c=$(od -An -v -tx1 /var/lib/tor/control_auth_cookie | tr -d ' \n'); printf 'AUTHENTICATE %s\r\nGETINFO status/bootstrap-phase\r\nQUIT\r\n' "$c" | nc -w 3 127.0.0.1 9051 | grep -q PROGRESS=100

ENTRYPOINT ["/usr/bin/tor", "-f", "/etc/tor/torrc"]
