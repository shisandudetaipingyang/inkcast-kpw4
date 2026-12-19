#!/usr/bin/env bash
# One-command launcher: Redroid Android 12 + Fanqie Novel + InkcastAgent + inkcast_server + KPW4 Desktop Simulator.
#
# Usage:
#   bash deploy/start-redroid-sim.sh
#   bash deploy/start-redroid-sim.sh --fanqie-apk /path/to/fanqie.apk
set -euo pipefail

export PATH="$HOME/.cargo/bin:/root/.cargo/bin:$PATH"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

ADB_SERIAL="127.0.0.1:5550"
TCP_PORT=8766
WEB_PORT=8765
AGENT_PORT=9766
UI_BIND="127.0.0.1:8780"
TOKEN_FILE="${INKCAST_TOKEN_FILE:-${XDG_CONFIG_HOME:-$HOME/.config}/inkcast/token.hex}"
FANQIE_APK=""
ADB_KBD_APK="$ROOT/deploy/apks/ADBKeyboard.apk"

while [ $# -gt 0 ]; do
    case "$1" in
        --fanqie-apk) FANQIE_APK="$2"; shift 2 ;;
        --ui-bind)    UI_BIND="$2"; shift 2 ;;
        --serial)     ADB_SERIAL="$2"; shift 2 ;;
        -h|--help)
            sed -n '2,7p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

host_setup_needed=0
host_setup_reasons=()
SKIP_HOST_SETUP="${INKCAST_SKIP_HOST_SETUP:-0}"
for cmd in docker adb javac; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        host_setup_needed=1
        host_setup_reasons+=("$cmd")
    fi
done
if ! command -v d8 >/dev/null 2>&1 && ! command -v dx >/dev/null 2>&1 && \
   [ ! -x /usr/lib/android-sdk/build-tools/debian/dx ]; then
    host_setup_needed=1
    host_setup_reasons+=("dalvik-exchange")
fi
ANDROID_JAR_OK=0
if [ -n "${ANDROID_JAR:-}" ] && [ -f "$ANDROID_JAR" ]; then
    ANDROID_JAR_OK=1
elif find /usr/lib/android-sdk/platforms -maxdepth 2 -name android.jar -type f -print -quit 2>/dev/null | grep -q .; then
    ANDROID_JAR_OK=1
fi
if [ "$ANDROID_JAR_OK" -eq 0 ]; then
    host_setup_needed=1
    host_setup_reasons+=("android.jar")
fi
if ! grep -qw binder /proc/filesystems && [ ! -e /dev/binder ] && [ ! -d /dev/binderfs ]; then
    host_setup_needed=1
    host_setup_reasons+=("binderfs")
fi

if [ "$host_setup_needed" -eq 1 ]; then
    if [ "$SKIP_HOST_SETUP" = "1" ]; then
        echo "ERR: Redroid host prerequisites are missing (${host_setup_reasons[*]})." >&2
        echo "     Run: sudo bash $ROOT/deploy/setup-host.sh" >&2
        exit 1
    fi
    echo "[0/7] Installing missing Redroid host prerequisites: ${host_setup_reasons[*]}"
    if [ "$(id -u)" -eq 0 ]; then
        bash "$ROOT/deploy/setup-host.sh"
    elif command -v sudo >/dev/null 2>&1; then
        sudo -E bash "$ROOT/deploy/setup-host.sh"
    else
        echo "ERR: Redroid host prerequisites are missing (${host_setup_reasons[*]}), and sudo is unavailable." >&2
        echo "     Run: sudo bash deploy/setup-host.sh" >&2
        exit 1
    fi
fi

for cmd in docker adb javac; do
    command -v "$cmd" >/dev/null 2>&1 || {
        echo "ERR: '$cmd' not found after host setup" >&2
        exit 1
    }
done

if ! grep -qw binder /proc/filesystems && [ ! -e /dev/binder ] && [ ! -d /dev/binderfs ]; then
    echo "ERR: binderfs / /dev/binder not available. Run: sudo modprobe binder_linux devices=\"binder,hwbinder,vndbinder\"" >&2
    exit 2
fi

if [ "$(cat /proc/sys/net/ipv4/ip_forward 2>/dev/null || echo 0)" != "1" ]; then
    echo "WARN: host net.ipv4.ip_forward=0; Redroid bridge container will have no internet!" >&2
    echo "      Fix with: sudo sysctl -w net.ipv4.ip_forward=1" >&2
fi

# Helper to invoke docker (handles fresh group membership without requiring re-login)
run_docker() {
    if docker info >/dev/null 2>&1; then
        docker "$@"
    elif sg docker -c "docker info >/dev/null 2>&1" 2>/dev/null; then
        sg docker -c "$(printf '%q ' docker "$@")"
    else
        echo "ERR: cannot talk to Docker daemon. Run 'newgrp docker' or re-login after setup-host.sh." >&2
        exit 3
    fi
}

echo "[1/7] Building Rust release binaries (inkcast_server + kpw4_sim)..."
SRV_BIN="$ROOT/server/target/release/inkcast_server"
SIM_BIN="$ROOT/server/target/release/kpw4_sim"
NEED_RUST_BUILD=0
if [ ! -x "$SRV_BIN" ] || [ ! -x "$SIM_BIN" ]; then
    NEED_RUST_BUILD=1
elif [ -n "$(find "$ROOT/server/src" -name '*.rs' -newer "$SRV_BIN" -o -name '*.rs' -newer "$SIM_BIN" 2>/dev/null)" ]; then
    NEED_RUST_BUILD=1
fi
if [ "$NEED_RUST_BUILD" -eq 1 ]; then
    (cd "$ROOT/server" && RUSTFLAGS="-D warnings" cargo build --release --bin inkcast_server --bin kpw4_sim)
fi

echo "[2/7] Building Android InkcastAgent DEX jar..."
AGENT_JAR="$ROOT/android-agent/build/inkcast-agent.jar"
if [ ! -f "$AGENT_JAR" ] || [ "$ROOT/android-agent/InkcastAgent.java" -nt "$AGENT_JAR" ]; then
    bash "$ROOT/android-agent/build.sh"
fi

echo "[3/7] Starting Redroid Android 12 container (1072x1448 @ 300DPI)..."
if [ ! -f "$ROOT/deploy/houdini-build/Dockerfile" ]; then
    echo "  Houdini build context missing, staging pinned Android compatibility files first..."
    bash "$ROOT/deploy/stage-houdini.sh"
fi
ADB_HOST="${ADB_SERIAL%:*}"
ADB_PORT="${ADB_SERIAL##*:}"
if (exec 3<>"/dev/tcp/${ADB_HOST}/${ADB_PORT}") 2>/dev/null; then
    exec 3>&-
    echo "  Redroid port ${ADB_SERIAL} is already listening; skipping docker compose up."
else
    run_docker compose -f "$ROOT/deploy/docker-compose.redroid.yml" up -d
fi

echo "[4/7] Waiting for Android 12 ADB & boot completion ($ADB_SERIAL)..."
BOOTED=0
for _ in $(seq 1 90); do
    adb connect "$ADB_SERIAL" >/dev/null 2>&1 || true
    if [ "$(adb -s "$ADB_SERIAL" get-state 2>/dev/null || true)" = "device" ]; then
        BC="$(adb -s "$ADB_SERIAL" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r\n' || true)"
        if [ "$BC" = "1" ]; then
            BOOTED=1
            break
        fi
    fi
    sleep 1
done
if [ "$BOOTED" -ne 1 ]; then
    echo "ERR: Redroid failed to boot within 90s. Check: docker logs inkcast-redroid-main" >&2
    exit 4
fi
echo "  Android 12 booted!"

echo "[5/7] Checking ADBKeyboard & Fanqie Novel (com.dragon.read)..."
if ! adb -s "$ADB_SERIAL" shell pm path com.android.adbkeyboard 2>/dev/null | grep -q "^package:"; then
    if [ -f "$ADB_KBD_APK" ]; then
        echo "  Installing ADBKeyboard.apk..."
        adb -s "$ADB_SERIAL" install -r "$ADB_KBD_APK"
    else
        echo "  WARN: $ADB_KBD_APK missing; Chinese Web Input requires ADBKeyboard.apk"
    fi
fi

# Auto-discover Fanqie APK if not explicitly passed
if [ -z "$FANQIE_APK" ]; then
    for cand in \
        "$ROOT/deploy/apks/fanqie.apk" \
        "$ROOT/deploy/apks/"*dragon*.apk \
        "$ROOT/deploy/apks/"*fanqie*.apk \
        "$ROOT/deploy/apks/"*番茄*.apk \
        "$HOME/Downloads/"*fanqie*.apk \
        "$HOME/Downloads/"*dragon*.apk \
        "$HOME/Downloads/"*番茄*.apk \
        "$HOME/下载/"*fanqie*.apk \
        "$HOME/下载/"*dragon*.apk \
        "$HOME/下载/"*番茄*.apk; do
        if [ -f "$cand" ]; then
            FANQIE_APK="$cand"
            break
        fi
    done
fi

if ! adb -s "$ADB_SERIAL" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:"; then
    if [ -n "$FANQIE_APK" ] && [ -f "$FANQIE_APK" ]; then
        echo "  Installing Fanqie Novel APK: $FANQIE_APK ..."
        adb -s "$ADB_SERIAL" install -r "$FANQIE_APK"
    else
        echo "  NOTE: com.dragon.read not yet installed (put APK at deploy/apks/fanqie.apk or pass --fanqie-apk)."
    fi
fi

if ! adb -s "$ADB_SERIAL" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:"; then
    if [ -n "$FANQIE_APK" ] && [ ! -f "$FANQIE_APK" ]; then
        echo "ERR: Fanqie APK not found: $FANQIE_APK" >&2
        exit 5
    fi
    if [ -z "$FANQIE_APK" ]; then
        FANQIE_APK="$(mktemp "${TMPDIR:-/tmp}/inkcast-fanqie.XXXXXX.apk")"
        rm -f "$FANQIE_APK"
        echo "  Fanqie APK not found locally, downloading from the official site..."
        if ! bash "$ROOT/deploy/download-fanqie.sh" "$FANQIE_APK"; then
            rm -f "$FANQIE_APK"
            echo "ERR: official Fanqie APK download failed. Pass --fanqie-apk to use a local verified APK." >&2
            exit 5
        fi
    fi
    echo "  Installing Fanqie Novel APK: $FANQIE_APK ..."
    if ! adb -s "$ADB_SERIAL" install -r "$FANQIE_APK"; then
        case "$FANQIE_APK" in
            "${TMPDIR:-/tmp}"/inkcast-fanqie.*.apk) rm -f "$FANQIE_APK" ;;
        esac
        echo "ERR: Fanqie APK installation failed" >&2
        exit 5
    fi
    case "$FANQIE_APK" in
        "${TMPDIR:-/tmp}"/inkcast-fanqie.*.apk) rm -f "$FANQIE_APK" ;;
    esac
    if ! adb -s "$ADB_SERIAL" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:"; then
        echo "ERR: installed APK is not com.dragon.read" >&2
        exit 5
    fi
fi

if adb -s "$ADB_SERIAL" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:" && \
   adb -s "$ADB_SERIAL" shell pm path com.android.adbkeyboard 2>/dev/null | grep -q "^package:"; then
    bash "$ROOT/deploy/fanqie-setup.sh" "$ADB_SERIAL"
else
    adb -s "$ADB_SERIAL" shell wm size 1072x1448
    adb -s "$ADB_SERIAL" shell wm density 300
    adb -s "$ADB_SERIAL" shell settings put global window_animation_scale 0
    adb -s "$ADB_SERIAL" shell settings put global transition_animation_scale 0
    adb -s "$ADB_SERIAL" shell settings put global animator_duration_scale 0
    adb -s "$ADB_SERIAL" shell svc power stayon true
    adb -s "$ADB_SERIAL" shell ime enable com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true
    adb -s "$ADB_SERIAL" shell ime set com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true
fi

echo "[6/7] Pushing InkcastAgent & preparing agent transport tcp:$AGENT_PORT..."
adb -s "$ADB_SERIAL" push "$AGENT_JAR" /data/local/tmp/inkcast-agent.jar >/dev/null
adb -s "$ADB_SERIAL" reverse --remove "tcp:${AGENT_PORT}" >/dev/null 2>&1 || true
adb -s "$ADB_SERIAL" reverse "tcp:${AGENT_PORT}" "tcp:${AGENT_PORT}" >/dev/null 2>&1 || true
adb -s "$ADB_SERIAL" shell "pkill -f '[I]nkcastAgent' >/dev/null 2>&1 || true"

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
if ! [[ "$TOKEN_HEX" =~ ^[0-9a-fA-F]{64}$ ]]; then
    echo "ERR: invalid 64-hex token in $TOKEN_FILE" >&2
    exit 1
fi

SRV_PID=""
AGENT_PID=""
cleanup() {
    if [ -n "$AGENT_PID" ]; then kill "$AGENT_PID" 2>/dev/null || true; fi
    if [ -n "$SRV_PID" ]; then kill "$SRV_PID" 2>/dev/null || true; fi
    adb -s "$ADB_SERIAL" shell "pkill -f '[I]nkcastAgent' >/dev/null 2>&1 || true" || true
}
trap cleanup EXIT INT TERM

echo "[7/7] Launching production inkcast_server + InkcastAgent + KPW4 Simulator..."
"$SRV_BIN" \
    --bind "127.0.0.1:${TCP_PORT}" \
    --web-bind "127.0.0.1:${WEB_PORT}" \
    --agent-listen "127.0.0.1:${AGENT_PORT}" \
    --adb-serial "$ADB_SERIAL" \
    --token-hex "$TOKEN_HEX" &
SRV_PID=$!
sleep 0.4

printf '%s\n' "$TOKEN_HEX" | adb -s "$ADB_SERIAL" shell \
    "CLASSPATH=/data/local/tmp/inkcast-agent.jar app_process / InkcastAgent 127.0.0.1 ${AGENT_PORT} --token-stdin" &
AGENT_PID=$!
sleep 1.0

echo "================================================================"
echo "  InkCast 真实 Android 12 服务端与 KPW4 模拟器已启动:"
echo "    服务端独立控制台: bash $ROOT/tools/inkcast-console"
echo "    KPW4 模拟器:      http://${UI_BIND}"
echo "  ADB 设备: ${ADB_SERIAL}"
echo "  按 Ctrl+C 停止"
echo "================================================================"

# Do NOT use `exec` here, otherwise bash exits immediately and `trap cleanup` never runs!
"$SIM_BIN" \
    --host 127.0.0.1 \
    --port "$TCP_PORT" \
    --token-hex "$TOKEN_HEX" \
    --ui-bind "$UI_BIND"
