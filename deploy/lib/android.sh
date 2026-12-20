#!/usr/bin/env bash
# Android boot wait, APK installation, and full InkCast server + agent + simulator launch.

wait_redroid_boot() {
    local adb_serial="$1"
    echo "[4/7] Waiting for Android 12 ADB & boot completion ($adb_serial)..."
    local booted=0 bc _
    for _ in $(seq 1 90); do
        adb connect "$adb_serial" >/dev/null 2>&1 || true
        if [ "$(adb -s "$adb_serial" get-state 2>/dev/null || true)" = "device" ]; then
            bc="$(adb -s "$adb_serial" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r\n' || true)"
            if [ "$bc" = "1" ]; then
                booted=1
                break
            fi
        fi
        sleep 1
    done
    if [ "$booted" -ne 1 ]; then
        echo "ERR: Redroid failed to boot within 90s. Check: docker logs inkcast-redroid-main" >&2
        exit 4
    fi
    echo "  Android 12 booted!"
}

ensure_android_apks_and_tune() {
    local adb_serial="$1"
    local fanqie_apk="$2"
    local adb_kbd_apk="$ROOT/deploy/apks/ADBKeyboard.apk"

    echo "[5/7] Checking ADBKeyboard & Fanqie Novel (com.dragon.read)..."
    if ! adb -s "$adb_serial" shell pm path com.android.adbkeyboard 2>/dev/null | grep -q "^package:"; then
        if [ -f "$adb_kbd_apk" ]; then
            echo "  Installing ADBKeyboard.apk..."
            adb -s "$adb_serial" install -r "$adb_kbd_apk"
        else
            echo "  WARN: $adb_kbd_apk missing; Chinese Web Input requires ADBKeyboard.apk"
        fi
    fi

    if [ -z "$fanqie_apk" ]; then
        local cand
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
                fanqie_apk="$cand"
                break
            fi
        done
    fi

    if ! adb -s "$adb_serial" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:"; then
        if [ -n "$fanqie_apk" ] && [ -f "$fanqie_apk" ]; then
            echo "  Installing Fanqie Novel APK: $fanqie_apk ..."
            adb -s "$adb_serial" install -r "$fanqie_apk"
        else
            echo "  NOTE: com.dragon.read not yet installed (put APK at deploy/apks/fanqie.apk or pass --fanqie-apk)."
        fi
    fi

    if ! adb -s "$adb_serial" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:"; then
        if [ -n "$fanqie_apk" ] && [ ! -f "$fanqie_apk" ]; then
            echo "ERR: Fanqie APK not found: $fanqie_apk" >&2
            exit 5
        fi
        local downloaded_tmp=0
        if [ -z "$fanqie_apk" ]; then
            fanqie_apk="$(mktemp "${TMPDIR:-/tmp}/inkcast-fanqie.XXXXXX.apk")"
            rm -f "$fanqie_apk"
            downloaded_tmp=1
            echo "  Fanqie APK not found locally, downloading from the official site..."
            if ! cmd_download_fanqie "$fanqie_apk"; then
                rm -f "$fanqie_apk"
                echo "ERR: official Fanqie APK download failed. Pass --fanqie-apk to use a local verified APK." >&2
                exit 5
            fi
        fi
        echo "  Installing Fanqie Novel APK: $fanqie_apk ..."
        if ! adb -s "$adb_serial" install -r "$fanqie_apk"; then
            if [ "$downloaded_tmp" -eq 1 ]; then rm -f "$fanqie_apk"; fi
            echo "ERR: Fanqie APK installation failed" >&2
            exit 5
        fi
        if [ "$downloaded_tmp" -eq 1 ]; then rm -f "$fanqie_apk"; fi
        if ! adb -s "$adb_serial" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:"; then
            echo "ERR: installed APK is not com.dragon.read" >&2
            exit 5
        fi
    fi

    if adb -s "$adb_serial" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:" && \
       adb -s "$adb_serial" shell pm path com.android.adbkeyboard 2>/dev/null | grep -q "^package:"; then
        cmd_fanqie_setup "$adb_serial"
    else
        adb -s "$adb_serial" shell wm size 1072x1448
        adb -s "$adb_serial" shell wm density 300
        adb -s "$adb_serial" shell settings put global window_animation_scale 0
        adb -s "$adb_serial" shell settings put global transition_animation_scale 0
        adb -s "$adb_serial" shell settings put global animator_duration_scale 0
        adb -s "$adb_serial" shell svc power stayon true
        adb -s "$adb_serial" shell ime enable com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true
        adb -s "$adb_serial" shell ime set com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true
    fi
}

cmd_up() {
    export PATH="$HOME/.cargo/bin:/root/.cargo/bin:$PATH"

    local compat_mode="one-click"
    local skip_host_setup="${INKCAST_SKIP_HOST_SETUP:-0}"
    local adb_serial="127.0.0.1:5550"
    local tcp_port=8766
    local web_port=8765
    local agent_port=9766
    local ui_bind="127.0.0.1:8780"
    local token_file="${INKCAST_TOKEN_FILE:-${XDG_CONFIG_HOME:-$HOME/.config}/inkcast/token.hex}"
    local fanqie_apk=""

    while [ $# -gt 0 ]; do
        case "$1" in
            --compat-mode)      compat_mode="$2"; shift 2 ;;
            --skip-host-setup)  skip_host_setup=1; shift ;;
            --fanqie-apk)       fanqie_apk="$2"; shift 2 ;;
            --ui-bind)          ui_bind="$2"; shift 2 ;;
            --serial)           adb_serial="$2"; shift 2 ;;
            -h|--help)
                cat <<'USAGE'
Usage:
  bash deploy/redroid.sh up [--fanqie-apk /path/to/fanqie.apk] [--skip-host-setup] [--ui-bind 127.0.0.1:8780] [--serial 127.0.0.1:5550]
  bash deploy/one-click.sh [--fanqie-apk /path/to/fanqie.apk] [--skip-host-setup]
  bash deploy/start-redroid-sim.sh [--fanqie-apk /path/to/fanqie.apk] [--ui-bind 127.0.0.1:8780] [--serial 127.0.0.1:5550]
USAGE
                exit 0
                ;;
            *)
                echo "Unknown option: $1" >&2
                exit 1
                ;;
        esac
    done

    ensure_host_prereqs "$compat_mode" "$skip_host_setup"

    echo "[1/7] Building Rust release binaries (inkcast_server + kpw4_sim)..."
    local srv_bin="$ROOT/server/target/release/inkcast_server"
    local sim_bin="$ROOT/server/target/release/kpw4_sim"
    (cd "$ROOT/server" && RUSTFLAGS="-D warnings" cargo build --release --bin inkcast_server --bin kpw4_sim)

    echo "[2/7] Building Android InkcastAgent DEX jar..."
    local agent_jar="$ROOT/android-agent/build/inkcast-agent.jar"
    if [ ! -f "$agent_jar" ] || [ "$ROOT/android-agent/InkcastAgent.java" -nt "$agent_jar" ]; then
        bash "$ROOT/android-agent/build.sh"
    fi

    ensure_redroid_container "$adb_serial"
    wait_redroid_boot "$adb_serial"
    ensure_android_apks_and_tune "$adb_serial" "$fanqie_apk"

    echo "[6/7] Pushing InkcastAgent & preparing agent transport tcp:$agent_port..."
    adb -s "$adb_serial" push "$agent_jar" /data/local/tmp/inkcast-agent.jar >/dev/null
    adb -s "$adb_serial" reverse --remove "tcp:${agent_port}" >/dev/null 2>&1 || true
    adb -s "$adb_serial" reverse "tcp:${agent_port}" "tcp:${agent_port}" >/dev/null 2>&1 || true
    adb -s "$adb_serial" shell "pkill -f '[I]nkcastAgent' >/dev/null 2>&1 || true"

    local token_hex token_dir
    if [ -f "$token_file" ]; then
        token_hex="$(tr -d '[:space:]' < "$token_file")"
    else
        token_dir="$(dirname "$token_file")"
        mkdir -p "$token_dir"
        chmod 700 "$token_dir" 2>/dev/null || true
        token_hex="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
        umask 077
        printf "%s\n" "$token_hex" > "$token_file"
    fi
    if ! [[ "$token_hex" =~ ^[0-9a-fA-F]{64}$ ]]; then
        echo "ERR: invalid 64-hex token in $token_file" >&2
        exit 1
    fi

    SRV_PID=""
    AGENT_PID=""
    CLEANUP_ADB_SERIAL="$adb_serial"
    cleanup() {
        if [ -n "${AGENT_PID:-}" ]; then kill "$AGENT_PID" 2>/dev/null || true; fi
        if [ -n "${SRV_PID:-}" ]; then kill "$SRV_PID" 2>/dev/null || true; fi
        adb -s "$CLEANUP_ADB_SERIAL" shell "pkill -f '[I]nkcastAgent' >/dev/null 2>&1 || true" || true
    }
    trap cleanup EXIT INT TERM

    echo "[7/7] Launching production inkcast_server + InkcastAgent + KPW4 Simulator..."
    "$srv_bin" \
        --bind "127.0.0.1:${tcp_port}" \
        --web-bind "127.0.0.1:${web_port}" \
        --agent-listen "127.0.0.1:${agent_port}" \
        --adb-serial "$adb_serial" \
        --token-hex "$token_hex" &
    SRV_PID=$!
    sleep 0.4

    printf '%s\n' "$token_hex" | adb -s "$adb_serial" shell \
        "CLASSPATH=/data/local/tmp/inkcast-agent.jar app_process / InkcastAgent 127.0.0.1 ${agent_port} --token-stdin" &
    AGENT_PID=$!
    sleep 1.0

    echo "================================================================"
    echo "  InkCast 真实 Android 12 服务端与 KPW4 模拟器已启动:"
    echo "    服务端独立控制台: bash $ROOT/tools/inkcast-console"
    echo "    KPW4 模拟器:      http://${ui_bind}"
    echo "  ADB 设备: ${adb_serial}"
    echo "  按 Ctrl+C 停止"
    echo "================================================================"

    # Do NOT use `exec` here, otherwise bash exits immediately and `trap cleanup` never runs!
    "$sim_bin" \
        --host 127.0.0.1 \
        --port "$tcp_port" \
        --token-hex "$token_hex" \
        --ui-bind "$ui_bind"
}
