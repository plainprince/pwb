#!/bin/sh
# PlainWeb seed node helper.
#
# Builds the seed node image (if needed) and starts the container with the
# same ports, volume and restart policy as docs/seed-node.md. It uses plain
# `docker build` / `docker run`; one container does not need a compose file.
#
# Usage:
#   ./run-seed.sh          build (if needed) and start the seed node
#   ./run-seed.sh stop     stop the container (container and volume are kept)
#   ./run-seed.sh --help   show this help
#
# Environment overrides:
#   IMAGE=pwb-seed         image name to build and run
#   CONTAINER=pwb-seed     container name
#   SEED_PORT=7921         public UDP port (maps to 7921/udp in the container)
#   HEALTH_PORT=           if set, publish the health endpoint on this TCP port
#                          (maps to 7711/tcp and passes --health-public);
#                          it is not published by default
#   VOLUME=pwb-seed-data   Docker volume for /var/lib/pwb (identity and state)
#
# Firewall: if ufw is installed and active, the script allows SEED_PORT/udp (and
# HEALTH_PORT/tcp when set) with the comment "pwb seed node". It never
# installs or enables ufw, and it never adds duplicate rules.

set -eu

IMAGE=${IMAGE:-pwb-seed}
CONTAINER=${CONTAINER:-pwb-seed}
SEED_PORT=${SEED_PORT:-7921}
HEALTH_PORT=${HEALTH_PORT:-}
VOLUME=${VOLUME:-pwb-seed-data}
RESTART_POLICY=${RESTART_POLICY:-unless-stopped}

ACTION=run
case "${1:-}" in
    "")
        ;;
    stop|--stop)
        ACTION=stop
        ;;
    -h|--help)
        usage_line=0
        while IFS= read -r line; do
            usage_line=$((usage_line + 1))
            [ "$usage_line" -eq 1 ] && continue
            case "$line" in
                '#'*)
                    usage_text=${line#\#}
                    printf '%s\n' "${usage_text# }"
                    ;;
                *) break ;;
            esac
        done < "$0"
        exit 0
        ;;
    *)
        echo "ERROR: unknown argument '$1'. Try --help." >&2
        exit 1
        ;;
esac

install_hint() {
    case "$1" in
        docker)
            echo "  Debian/Ubuntu: sudo apt-get update && sudo apt-get install docker.io"
            echo "  Fedora:        sudo dnf install docker"
            echo "  Arch:          sudo pacman -S docker"
            echo "  macOS:         install Docker Desktop from https://www.docker.com/products/docker-desktop/"
            ;;
        curl)
            echo "  Debian/Ubuntu: sudo apt-get update && sudo apt-get install curl"
            echo "  Fedora:        sudo dnf install curl"
            echo "  Arch:          sudo pacman -S curl"
            echo "  macOS:         brew install curl"
            ;;
    esac
}

# ---- check dependencies before touching the firewall or building anything ----
missing=0

if ! command -v docker >/dev/null 2>&1; then
    echo "ERROR: 'docker' is not installed or not in PATH." >&2
    install_hint docker
    missing=1
fi

if [ "$ACTION" = run ] && ! command -v curl >/dev/null 2>&1; then
    echo "ERROR: 'curl' is not installed or not in PATH (needed for the health check)." >&2
    install_hint curl
    missing=1
fi

if [ "$missing" -ne 0 ]; then
    echo "Install the missing tool(s) and run this script again." >&2
    exit 1
fi

if ! docker info >/dev/null 2>&1; then
    echo "ERROR: Docker is installed, but the Docker daemon is not reachable." >&2
    echo "  - Start Docker:        sudo systemctl enable --now docker" >&2
    echo "  - Permission denied?:  add your user to the docker group:" >&2
    echo "                         sudo usermod -aG docker \"\$USER\"" >&2
    echo "                         then log out and log in again." >&2
    echo "  - Rootless Docker?:    export DOCKER_HOST=unix:///run/user/\$(id -u)/docker.sock" >&2
    exit 1
fi

if [ "$ACTION" = stop ]; then
    if ! docker container inspect "$CONTAINER" >/dev/null 2>&1; then
        echo "Container '$CONTAINER' does not exist; nothing to stop."
        exit 0
    fi
    echo "Stopping container '$CONTAINER'..."
    docker stop "$CONTAINER" >/dev/null
    echo "Stopped. The container and its data volume are kept; run this script again to restart it."
    exit 0
fi

# ---- validate settings ----
case "$0" in
    */*) script_dir=${0%/*} ;;
    *) script_dir=. ;;
esac
SCRIPT_DIR=$(CDPATH='' cd -- "$script_dir" && pwd)

validate_port() {
    case "$2" in
        ''|*[!0-9]*)
            echo "ERROR: $1 must be a number between 1 and 65535 (got '$2')." >&2
            exit 1
            ;;
    esac
    if [ "$2" -lt 1 ] || [ "$2" -gt 65535 ]; then
        echo "ERROR: $1 must be a number between 1 and 65535 (got '$2')." >&2
        exit 1
    fi
}

validate_port SEED_PORT "$SEED_PORT"
if [ -n "$HEALTH_PORT" ]; then
    validate_port HEALTH_PORT "$HEALTH_PORT"
fi

# ---- ufw firewall (only if installed and active; never install or enable it) ----
USE_SUDO=0

run_ufw() {
    if [ "$USE_SUDO" -eq 1 ]; then
        sudo ufw "$@"
    else
        ufw "$@"
    fi
}

setup_ufw() {
    if ! command -v ufw >/dev/null 2>&1; then
        echo "[ufw] ufw is not installed; skipping firewall rules."
        return 0
    fi

    if [ "$(id -u)" -ne 0 ]; then
        if command -v sudo >/dev/null 2>&1; then
            USE_SUDO=1
        else
            echo "[ufw] ufw is installed, but changing rules needs root and sudo is not available." >&2
            echo "[ufw] Skipping firewall rules. Allow UDP $SEED_PORT manually if this host uses ufw." >&2
            return 0
        fi
    fi

    ufw_status=$(run_ufw status 2>/dev/null || true)
    if ! printf '%s\n' "$ufw_status" | grep -q '^Status: active'; then
        echo "[ufw] ufw is installed but not active; skipping firewall rules."
        return 0
    fi

    ufw_allow_once() {
        port_proto=$1
        if printf '%s\n' "$ufw_status" | grep -qE "^${port_proto}[[:space:]]+(ALLOW|LIMIT)"; then
            echo "[ufw] rule for $port_proto already exists; skipping."
        else
            echo "[ufw] allowing $port_proto (comment: pwb seed node)"
            if ! run_ufw allow "$port_proto" comment 'pwb seed node'; then
                echo "ERROR: could not add ufw rule for $port_proto." >&2
                echo "Run 'sudo ufw allow $port_proto comment \"pwb seed node\"' manually." >&2
                exit 1
            fi
        fi
    }

    ufw_allow_once "${SEED_PORT}/udp"
    if [ -n "$HEALTH_PORT" ]; then
        ufw_allow_once "${HEALTH_PORT}/tcp"
    else
        echo "[ufw] health port not published; TCP 7711 stays closed."
    fi
}

# ---- start or reuse the container ----
if docker container inspect "$CONTAINER" >/dev/null 2>&1; then
    container_state=$(docker container inspect --format '{{.State.Status}}' "$CONTAINER")
    if [ "$container_state" = running ]; then
        echo "Container '$CONTAINER' is already running; reusing it."
        echo "(Remove it with 'docker rm -f $CONTAINER' to recreate it with new settings or a new image.)"
    else
        echo "Container '$CONTAINER' exists but is $container_state; replacing it (volume '$VOLUME' is kept)."
        docker rm -f "$CONTAINER" >/dev/null
        container_state=
    fi
fi

if ! docker container inspect "$CONTAINER" >/dev/null 2>&1; then
    echo "Building image '$IMAGE' from $SCRIPT_DIR ..."
    docker build -t "$IMAGE" "$SCRIPT_DIR"

    echo "Starting container '$CONTAINER' ..."
    set -- -d --name "$CONTAINER" \
        -p "${SEED_PORT}:7921/udp" \
        -v "${VOLUME}:/var/lib/pwb" \
        --restart "$RESTART_POLICY"
    if [ -n "$HEALTH_PORT" ]; then
        set -- "$@" -p "${HEALTH_PORT}:7711/tcp"
        health_flags="--health-addr 0.0.0.0:7711 --health-public"
    else
        health_flags="--health-addr 127.0.0.1:7711"
    fi
    # shellcheck disable=SC2086
    docker run "$@" "$IMAGE" \
        --listen 0.0.0.0:7921 --no-stun \
        --data /var/lib/pwb --identity /var/lib/pwb/identity.json \
        $health_flags >/dev/null
fi

# ---- firewall rules ----
setup_ufw

# ---- wait for startup and check health ----
echo "Waiting for the seed node to become healthy ..."
tries=0
key=
link=
health=
while [ "$tries" -lt 40 ]; do
    logs=$(docker logs "$CONTAINER" 2>&1 || true)
    key=$(printf '%s\n' "$logs" | sed -n 's/^[[:space:]]*Node Identity Public Key[[:space:]]*:[[:space:]]*\([0-9a-fA-F]\{64\}\).*/\1/p' | tail -n 1)
    link=$(printf '%s\n' "$logs" | sed -n 's/^[[:space:]]*\(plain:\/\/nodes\.plain?connect=[^[:space:]]*\).*/\1/p' | tail -n 1)
    if [ -n "$key" ]; then
        if [ -n "$HEALTH_PORT" ]; then
            health=$(curl -fsS "http://127.0.0.1:${HEALTH_PORT}/health" 2>/dev/null || true)
        else
            health=$(docker exec "$CONTAINER" curl -fsS http://127.0.0.1:7711/health 2>/dev/null || true)
        fi
        if [ -n "$health" ] && [ -n "$link" ]; then
            break
        fi
    fi
    sleep 1
    tries=$((tries + 1))
done

if [ -z "$key" ] || [ -z "$health" ]; then
    echo "ERROR: the seed node did not become healthy in time." >&2
    echo "--- recent logs ---" >&2
    docker logs "$CONTAINER" 2>&1 | tail -n 30 >&2 || true
    exit 1
fi

echo
echo "Seed node is running."
echo "  Container : $CONTAINER"
echo "  Image     : $IMAGE"
echo "  Identity  : $key"
if [ -n "$link" ]; then
    echo "  Link      : $link"
else
    echo "  Link      : not printed yet (check: docker logs $CONTAINER)"
fi
    echo "  Health    : $health"
echo
echo "The logged link uses the container address. Replace the host part with this"
echo "server's public address before publishing it."
if [ -z "$HEALTH_PORT" ]; then
    echo "Health is not published to the host. Set HEALTH_PORT=7711 to publish it."
fi
echo "Stop with: $0 stop"
