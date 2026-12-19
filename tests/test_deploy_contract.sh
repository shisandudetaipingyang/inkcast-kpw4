#!/usr/bin/env bash
# Static contract checks for the Redroid one-command deployment paths.
# These checks deliberately avoid Docker, ADB, and WSL so they run in CI.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
START="$ROOT/deploy/start-redroid-sim.sh"
ONE_CLICK="$ROOT/deploy/one-click.sh"
COMPOSE="$ROOT/deploy/docker-compose.redroid.yml"
HOST_SETUP="$ROOT/deploy/setup-host.sh"
WINDOWS_DEPLOY="$ROOT/server-app/src/win_deploy.rs"

require_file() {
    [ -f "$1" ] || {
        echo "FAIL: missing deployment file: $1" >&2
        exit 1
    }
}

require_text() {
    local file="$1" needle="$2"
    grep -Fq -- "$needle" "$file" || {
        echo "FAIL: '$needle' missing from $file" >&2
        exit 1
    }
}

for file in "$START" "$ONE_CLICK" "$COMPOSE" "$HOST_SETUP" "$WINDOWS_DEPLOY"; do
    require_file "$file"
done

# The Linux one-command path must provision and start Redroid itself.
require_text "$ONE_CLICK" 'setup-host.sh'
require_text "$ONE_CLICK" 'start-redroid-sim.sh'
require_text "$ONE_CLICK" '--skip-host-setup'
require_text "$START" 'stage-houdini.sh'
require_text "$START" 'docker compose -f "$ROOT/deploy/docker-compose.redroid.yml" up -d'
require_text "$START" 'adb connect "$ADB_SERIAL"'
require_text "$START" '--token-stdin'
require_text "$START" '--agent-listen "127.0.0.1:${AGENT_PORT}"'

# The compose file must define the Redroid service and persistent Android data.
require_text "$COMPOSE" 'redroid-fanqie:'
require_text "$COMPOSE" 'privileged: true'
require_text "$COMPOSE" 'redroid_data:/data'
require_text "$COMPOSE" '5550:5555'

# Host setup is the documented prerequisite for binder-backed Redroid.
require_text "$HOST_SETUP" 'docker-compose-v2'
require_text "$HOST_SETUP" 'adb'
require_text "$HOST_SETUP" 'binder_linux'
require_text "$HOST_SETUP" 'net.ipv4.ip_forward=1'

# The Windows desktop one-click path must import and boot its Redroid WSL distro.
require_text "$WINDOWS_DEPLOY" 'WSL_DISTRO_NAME: &str = "InkCast-Redroid"'
require_text "$WINDOWS_DEPLOY" 'inkcast-wsl-rootfs.tar.gz'
require_text "$WINDOWS_DEPLOY" 'ensure_wsl_redroid_awake(engine)'
require_text "$WINDOWS_DEPLOY" 'runtime_dir().join("fanqie.apk")'
require_text "$ROOT/tools/build-windows-bundle.sh" 'FANQIE_APK'
require_text "$ROOT/tools/build-windows-bundle.sh" 'fanqie.apk'

echo "REDROID_DEPLOY_CONTRACT_OK"
