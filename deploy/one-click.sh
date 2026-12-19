#!/usr/bin/env bash
# Install host prerequisites when needed, then start the complete InkCast Redroid stack.
#
# Usage:
#   bash deploy/one-click.sh
#   bash deploy/one-click.sh --fanqie-apk /path/to/fanqie.apk
#   bash deploy/one-click.sh --skip-host-setup
#
# Set INKCAST_SKIP_HOST_SETUP=1 to fail with a clear prerequisite message instead of
# invoking deploy/setup-host.sh automatically.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SETUP_SCRIPT="$ROOT/deploy/setup-host.sh"
START_SCRIPT="$ROOT/deploy/start-redroid-sim.sh"
SKIP_HOST_SETUP="${INKCAST_SKIP_HOST_SETUP:-0}"
FORWARD_ARGS=()

while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-host-setup)
            SKIP_HOST_SETUP=1
            shift
            ;;
        -h|--help)
            sed -n '2,9p' "$0"
            exec bash "$START_SCRIPT" --help
            ;;
        *)
            FORWARD_ARGS+=("$1")
            shift
            ;;
    esac
done

host_needs_setup=0
for command_name in docker adb; do
    if ! command -v "$command_name" >/dev/null 2>&1; then
        host_needs_setup=1
    fi
done

if [ "$host_needs_setup" -eq 0 ]; then
    if ! docker info >/dev/null 2>&1; then
        if command -v sg >/dev/null 2>&1 && sg docker -c 'docker info >/dev/null 2>&1' 2>/dev/null; then
            :
        else
            host_needs_setup=1
        fi
    fi
fi

if [ "$host_needs_setup" -eq 0 ] && \
   ! grep -qw binder /proc/filesystems 2>/dev/null && \
   [ ! -e /dev/binder ] && [ ! -d /dev/binderfs ]; then
    host_needs_setup=1
fi

if [ "$host_needs_setup" -eq 1 ]; then
    if [ "$SKIP_HOST_SETUP" = "1" ]; then
        echo "ERR: Redroid host prerequisites are missing. Run: sudo bash $SETUP_SCRIPT" >&2
        exit 2
    fi
    echo "[0/7] Installing or repairing Redroid host prerequisites..."
    if [ "$(id -u)" -eq 0 ]; then
        bash "$SETUP_SCRIPT"
    elif command -v sudo >/dev/null 2>&1; then
        sudo bash "$SETUP_SCRIPT"
    else
        echo "ERR: sudo is required for the first Redroid deployment. Run: sudo bash $SETUP_SCRIPT" >&2
        exit 2
    fi
fi

if [ "$SKIP_HOST_SETUP" = "1" ]; then
    export INKCAST_SKIP_HOST_SETUP=1
fi

exec bash "$START_SCRIPT" "${FORWARD_ARGS[@]}"
