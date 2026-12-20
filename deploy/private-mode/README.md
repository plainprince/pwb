# Private mode with Docker

**Build the image from a version with private mode (`--build` below).** Older
images silently ignore `--private` and `--gateway-listen` and run as an ordinary
public node. If you set `PWB_IMAGE`, check that the startup log says
`PlainWeb node in private mode`.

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

A one-off command uses the same identity and data volume as the running client,
so stop that one first (`docker compose stop pwb`) before any one-off command.

`--search`, `--chat`, `--room` and `--status` are what a private node does.
Options that need a direct connection (`--connect`, `--bootstrap`, `--listen`,
`--host`, `--claim`, `--health-addr` and so on) are refused, as is any unknown
option. The notices that `PWB_DATA` and `PWB_IDENTITY` are ignored are expected:
the image sets them for public nodes, and the private profile is
`/var/lib/pwb/.pwb/private`.

If no gateway answers within about 95 seconds the node exits with an error, and
`restart: unless-stopped` tries again.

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
