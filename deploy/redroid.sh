#!/usr/bin/env bash
# Unified Linux Redroid deployment & maintenance CLI.
#
# Subcommands:
#   up              One-command host check, Redroid startup, Fanqie install, server & simulator launch
#   host-setup      Install Ubuntu host prerequisites (Docker, Compose, ADB, JDK, dx, binder_linux)
#   houdini         Stage pinned Intel libhoudini compatibility files (SHA-1 verified)
#   download-fanqie Download Fanqie Novel APK from official HTTPS allowlist (deploy/config/fanqie-domains.txt)
#   debloat         Disable unrelated AOSP packages (deploy/config/redroid-debloat.txt) or --restore
#   fanqie-setup    Fail-closed Redroid preflight, 1072x1448@300DPI tuning, debloat, IME & launch
#   tune            Alias for fanqie-setup (or debloat --restore when --restore is passed)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LIB_DIR="$ROOT/deploy/lib"

# shellcheck source=lib/common.sh
source "$LIB_DIR/common.sh"
# shellcheck source=lib/host.sh
source "$LIB_DIR/host.sh"
# shellcheck source=lib/container.sh
source "$LIB_DIR/container.sh"
# shellcheck source=lib/download.sh
source "$LIB_DIR/download.sh"
# shellcheck source=lib/tune.sh
source "$LIB_DIR/tune.sh"
# shellcheck source=lib/android.sh
source "$LIB_DIR/android.sh"

usage() {
    sed -n '2,12p' "${BASH_SOURCE[0]}"
}

SUBCMD="${1:-up}"
if [ $# -gt 0 ]; then
    shift
fi

case "$SUBCMD" in
    up)              cmd_up "$@" ;;
    host-setup)      cmd_host_setup "$@" ;;
    houdini)         cmd_houdini "$@" ;;
    download-fanqie) cmd_download_fanqie "$@" ;;
    debloat)         cmd_debloat "$@" ;;
    fanqie-setup)    cmd_fanqie_setup "$@" ;;
    tune)            cmd_tune "$@" ;;
    -h|--help|help)  usage ;;
    *)
        echo "ERR: unknown subcommand '$SUBCMD'" >&2
        usage >&2
        exit 2
        ;;
esac
