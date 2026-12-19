# Private mode with Docker

**The pwb-node flags used here (`--private`, `--proxy`, `--gateway`,
`--gateway-listen`, `--gateway-max-per-ip`) are not implemented yet.** Current
images silently ignore unknown flags and run as an ordinary public node. Do not
rely on these files for privacy until your image has private mode. The Tor image
and the network isolation work now.

Needs Docker Engine 28 or newer. Run the commands from this directory.

## Gateway

```sh
docker compose -f compose.gateway.yaml up -d --build
docker compose -f compose.gateway.yaml logs gateway | grep "Identity Public Key"
docker compose -f compose.gateway.yaml exec tor cat /var/lib/tor/onion/hostname
```

The gateway spec for clients is `<hostname>:7930/<public key>`. Back up the
`gateway-data` and `onion-state` volumes: they hold the node key and the onion
key.

## Private client

```sh
echo 'PWB_GATEWAY=<hostname>.onion:7930/<public key>' > .env
docker compose up -d --build
docker compose logs -f
```

One-off commands (the private flags are always added):

```sh
docker compose run --rm pwb --status
docker compose run --rm pwb --search "term"
docker compose run --rm pwb --room lobby
docker compose run --rm pwb --chat <peer public key>
```

Do not use `--entrypoint`: it drops the private flags.

## Check the isolation

This must fail:

```sh
docker compose run --rm --no-deps --entrypoint curl pwb -sS -m 10 http://1.1.1.1
```

## Stop

```sh
docker compose down
docker compose -f compose.gateway.yaml down
```

Adding `-v` also deletes the identities and the onion address.

## What this does not hide

The gateway sees your queries, the IDs you fetch and your chat recipients,
linked to your private key. Public posts stay public. Timing correlation, a
compromised host, and reusing the private identity in public mode are not
covered. A client reaches only the gateway you name, so choose one you trust.
The networks use 172.31.213.0/24 and 172.31.214.0/24; if either is taken on your
host, change it in the compose file, including the addresses in the commands.
