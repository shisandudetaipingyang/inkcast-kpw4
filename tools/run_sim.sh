#!/usr/bin/env bash
# Launch the interactive KPW4 Desktop Simulator (browser-based 1072x1448 E-Ink terminal).
#
# Usage:
#   Mock Fanqie backend (one-command local demo):
#     bash tools/run_sim.sh
#
#   Connect to an existing / real Android (Redroid) inkcast_server:
#     bash tools/run_sim.sh --host 127.0.0.1 --port 8766 --token-file /tmp/inkcast_token.hex
#     bash tools/run_sim.sh --host 192.168.1.10 --port 8766 --token-hex <64-hex>
set -euo pipefail

export PATH="$HOME/.cargo/bin:/root/.cargo/bin:$PATH"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

HOST=""
PORT=8766
WEB_PORT=8765
UI_BIND="127.0.0.1:8780"
TOKEN_HEX=""
TOKEN_FILE="${INKCAST_TOKEN_FILE:-${XDG_CONFIG_HOME:-$HOME/.config}/inkcast/token.hex}"
EPDC_DELAY_MS=0

while [ $# -gt 0 ]; do
    case "$1" in
        --host)          HOST="$2"; shift 2 ;;
        --port)          PORT="$2"; shift 2 ;;
        --web-port)      WEB_PORT="$2"; shift 2 ;;
        --ui-bind)       UI_BIND="$2"; shift 2 ;;
        --token-hex)     TOKEN_HEX="$2"; shift 2 ;;
        --token-file)    TOKEN_FILE="$2"; shift 2 ;;
        --epdc-delay-ms) EPDC_DELAY_MS="$2"; shift 2 ;;
        -h|--help)
            sed -n '2,11p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

SRV_BIN="$ROOT/server/target/release/inkcast_server"
SIM_BIN="$ROOT/server/target/release/kpw4_sim"

if [ ! -x "$SRV_BIN" ] || [ ! -x "$SIM_BIN" ]; then
    echo "[run_sim] Building release binaries (inkcast_server + kpw4_sim)..."
    (cd "$ROOT/server" && RUSTFLAGS="-D warnings" cargo build --release --bin inkcast_server --bin kpw4_sim)
fi

SRV_PID=""
cleanup() {
    if [ -n "$SRV_PID" ]; then
        kill "$SRV_PID" 2>/dev/null || true
    fi
}
trap cleanup EXIT INT TERM

if [ -z "$HOST" ]; then
    HOST="127.0.0.1"
    if [ -z "$TOKEN_HEX" ]; then
        if [ -f "$TOKEN_FILE" ]; then
            TOKEN_HEX="$(tr -d '[:space:]' < "$TOKEN_FILE")"
        else
            TOKEN_DIR="$(dirname "$TOKEN_FILE")"
            mkdir -p "$TOKEN_DIR"
            chmod 700 "$TOKEN_DIR" 2>/dev/null || true
            TOKEN_HEX="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
            umask 077
            printf "%s\n" "$TOKEN_HEX" > "$TOKEN_FILE"
        fi
    fi
    echo "[run_sim] Starting inkcast_server (--unsafe-dev-mock) on ${HOST}:${PORT} (web ${HOST}:${WEB_PORT})..."
    "$SRV_BIN" \
        --bind "${HOST}:${PORT}" \
        --web-bind "${HOST}:${WEB_PORT}" \
        --token-hex "$TOKEN_HEX" \
        --unsafe-dev-mock &
    SRV_PID=$!
    sleep 0.3
fi

SIM_ARGS=(--host "$HOST" --port "$PORT" --ui-bind "$UI_BIND" --epdc-delay-ms "$EPDC_DELAY_MS")
if [ -n "$TOKEN_HEX" ]; then
    SIM_ARGS+=(--token-hex "$TOKEN_HEX")
else
    SIM_ARGS+=(--token-file "$TOKEN_FILE")
fi

echo "================================================================"
echo "  InkCast KPW4 桌面交互模拟器已启动:"
echo "    http://${UI_BIND}"
echo "  后端目标: ${HOST}:${PORT}"
echo "  按 Ctrl+C 停止"
echo "================================================================"

# Do NOT use `exec` here, otherwise `trap cleanup` never runs and `inkcast_server` is orphaned!
"$SIM_BIN" "${SIM_ARGS[@]}"
