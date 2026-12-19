#!/usr/bin/env bash
# Optimized Parallel + SHA-256 Cached Precompilation & Single-Binary Packager for InkCast.
#
# Precompiles & packages:
#   1. Android InkcastAgent 4-bit Y4 RLE DEX (embedded into single binary)
#   2. [PARALLEL] All-in-one native compiled software: dist/inkcast-server-app (~730 KB, zero crates.io)
#   3. [PARALLEL] Core server CLI/sim binaries (inkcast_server, kpw4_sim, gen_golden)
#   4. [PARALLEL] KPW4 ARMv7 NEON static client (IDIV=0, ABI 3.2.0, <= 1MB)
#   5. Android ART AOT + layout precompilation for com.dragon.read & com.android.adbkeyboard
#
# Usage:
#   bash tools/prebuild.sh                 # cached parallel build + speed-profile ART AOT
#   bash tools/prebuild.sh --full-aot      # full `speed` ART AOT (maximum runtime speed)
#   bash tools/prebuild.sh --force         # bypass SHA-256 cache & force full rebuild
#   bash tools/prebuild.sh --skip-android  # host/cross builds + packaging only (no ADB required)
set -euo pipefail

export PATH="$HOME/.cargo/bin:/root/.cargo/bin:$PATH"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIST_DIR="$ROOT/dist"
CACHE_DIR="$ROOT/.prebuild-cache"
ADB_SERIAL="127.0.0.1:5550"
AOT_MODE="speed-profile"
SKIP_ANDROID=0
FORCE=0

while [ $# -gt 0 ]; do
    case "$1" in
        --full-aot)     AOT_MODE="speed"; shift ;;
        --skip-android) SKIP_ANDROID=1; shift ;;
        --force)        FORCE=1; shift ;;
        --serial)       ADB_SERIAL="$2"; shift 2 ;;
        -h|--help)      sed -n '2,16p' "$0"; exit 0 ;;
        *)              echo "Unknown option: $1" >&2; exit 1 ;;
    esac
done

mkdir -p "$DIST_DIR" "$CACHE_DIR" "$HOME/.local/bin"
T0=$(date +%s%3N)

hash_tree() {
    find "$@" -type f \( -name '*.rs' -o -name '*.toml' -o -name '*.java' -o -name '*.c' -o -name '*.h' -o -name '*.S' -o -name '*.sh' -o -name '*.json' -o -name '*.xml' -o -name 'Makefile' \) 2>/dev/null \
        | sort | xargs -r sha256sum | sha256sum | awk '{print $1}'
}

cache_hit() {
    local key="$1" hash="$2" artifact="$3"
    [ "$FORCE" -eq 0 ] && [ -x "$artifact" -o -f "$artifact" ] && [ -f "$CACHE_DIR/$key.sha256" ] && [ "$(cat "$CACHE_DIR/$key.sha256")" = "$hash" ]
}

save_cache() {
    printf "%s\n" "$2" > "$CACHE_DIR/$1.sha256"
}

toolchain_fingerprint() {
    {
        rustc -Vv 2>/dev/null || true
        arm-linux-gnueabihf-gcc --version 2>/dev/null | head -n 1 || true
        dx --version 2>/dev/null || true
    } | sha256sum | awk '{print $1}'
}

TOOLCHAIN_HASH="$(toolchain_fingerprint)"

# --- Stage 1: Embedded Targets in Parallel (InkcastAgent DEX || KPW4 ARMv7 NEON Client) ---
AGENT_JAR="$ROOT/android-agent/build/inkcast-agent.jar"
KPW_BIN="$ROOT/client-kpw4/build/arm/inkcast-kpw4-arm"
H_AGENT="$(hash_tree "$ROOT/android-agent/InkcastAgent.java" "$ROOT/android-agent/build.sh")-${TOOLCHAIN_HASH}"
H_KPW="$(hash_tree "$ROOT/client-kpw4/Makefile" "$ROOT/client-kpw4/src" "$ROOT/client-kpw4/kual" "$ROOT/client-kpw4/tests" "$ROOT/proto")-${TOOLCHAIN_HASH}"

echo "=== [1/4] Precompiling Embedded Device Targets (Agent DEX || KPW4 ARMv7 NEON) ==="
S1_PIDS=()
S1_LOGS=()
if cache_hit "agent" "$H_AGENT" "$AGENT_JAR"; then
    echo "  [CACHED] InkcastAgent DEX ($(stat -c%s "$AGENT_JAR") B)"
else
    LOG_AG="$CACHE_DIR/build-agent.log"
    S1_LOGS+=("$LOG_AG")
    (
        bash "$ROOT/android-agent/build.sh" >"$LOG_AG" 2>&1
        save_cache "agent" "$H_AGENT"
        echo "  [BUILT]  InkcastAgent DEX ($(stat -c%s "$AGENT_JAR") B)"
    ) &
    S1_PIDS+=($!)
fi

if cache_hit "client-kpw4" "$H_KPW" "$KPW_BIN"; then
    echo "  [CACHED] inkcast-kpw4-arm ($(du -h "$KPW_BIN" | awk '{print $1}'))"
else
    LOG_KPW="$CACHE_DIR/build-kpw4.log"
    S1_LOGS+=("$LOG_KPW")
    (
        make -C "$ROOT/client-kpw4" all >"$LOG_KPW" 2>&1
        save_cache "client-kpw4" "$H_KPW"
        echo "  [BUILT]  inkcast-kpw4-arm ($(du -h "$KPW_BIN" | awk '{print $1}'))"
    ) &
    S1_PIDS+=($!)
fi

FAIL1=0
for pid in "${S1_PIDS[@]}"; do
    if ! wait "$pid"; then FAIL1=1; fi
done
if [ "$FAIL1" -ne 0 ]; then
    for lg in "${S1_LOGS[@]}"; do tail -n 30 "$lg" >&2 || true; done
    exit 1
fi

# --- Stage 2: Parallel Host Compilation (All-in-One App w/ embedded Agent+KPW4 || Core Server) ---
APP_BIN="$ROOT/server-app/target/release/inkcast-server-app"
SRV_BIN="$ROOT/server/target/release/inkcast_server"

H_APP="$(hash_tree "$ROOT/server-app/Cargo.toml" "$ROOT/server-app/Cargo.lock" "$ROOT/server-app/build.rs" "$ROOT/server-app/src" "$ROOT/server/Cargo.toml" "$ROOT/server/Cargo.lock" "$ROOT/server/src" "$ROOT/android-agent/InkcastAgent.java" "$ROOT/deploy/debloat-redroid.sh" "$ROOT/client-kpw4/src" "$ROOT/client-kpw4/kual" "$ROOT/proto")-${TOOLCHAIN_HASH}"
H_SRV="$(hash_tree "$ROOT/server/Cargo.toml" "$ROOT/server/Cargo.lock" "$ROOT/server/src")-${TOOLCHAIN_HASH}"

echo "=== [2/4] Parallel Precompilation (All-in-One App || Core Server) ==="
PIDS=()
LOGS=()

if cache_hit "server-app" "$H_APP" "$APP_BIN"; then
    echo "  [CACHED] inkcast-server-app ($(du -h "$APP_BIN" | awk '{print $1}'))"
else
    LOG_APP="$CACHE_DIR/build-app.log"
    LOGS+=("$LOG_APP")
    (
        cd "$ROOT/server-app"
        RUSTFLAGS="-D warnings" cargo build --release >"$LOG_APP" 2>&1
        save_cache "server-app" "$H_APP"
        echo "  [BUILT]  inkcast-server-app ($(du -h "$APP_BIN" | awk '{print $1}'))"
    ) &
    PIDS+=($!)
fi

if cache_hit "server" "$H_SRV" "$SRV_BIN"; then
    echo "  [CACHED] inkcast_server + kpw4_sim ($(du -h "$SRV_BIN" | awk '{print $1}'))"
else
    LOG_SRV="$CACHE_DIR/build-srv.log"
    LOGS+=("$LOG_SRV")
    (
        cd "$ROOT/server"
        RUSTFLAGS="-D warnings" cargo build --release --bins >"$LOG_SRV" 2>&1
        save_cache "server" "$H_SRV"
        echo "  [BUILT]  inkcast_server + kpw4_sim ($(du -h "$SRV_BIN" | awk '{print $1}'))"
    ) &
    PIDS+=($!)
fi

FAIL=0
for pid in "${PIDS[@]}"; do
    if ! wait "$pid"; then
        FAIL=1
    fi
done
if [ "$FAIL" -ne 0 ]; then
    for lg in "${LOGS[@]}"; do
        echo "--- FAIL LOG: $lg ---" >&2
        tail -n 30 "$lg" >&2 || true
    done
    exit 1
fi

# --- Stage 3: Package Standalone Single-Binary Software (Linux + Windows) ---
echo "=== [3/4] Packaging Standalone Software -> dist/inkcast-server-app (+ Windows .exe) ==="
cp -f "$APP_BIN" "$DIST_DIR/inkcast-server-app"
chmod +x "$DIST_DIR/inkcast-server-app"
ln -sf "$DIST_DIR/inkcast-server-app" "$HOME/.local/bin/inkcast-server"

WIN_LIB="$CACHE_DIR/win-sysroot/root/usr/x86_64-w64-mingw32/lib"
GCC_LIB="$CACHE_DIR/win-sysroot/root/usr/lib/gcc/x86_64-w64-mingw32/13-posix"
if [ -d "$WIN_LIB" ] && [ -d "$GCC_LIB" ] && rustup target list --installed 2>/dev/null | grep -qx "x86_64-pc-windows-gnu"; then
    WIN_BIN="$ROOT/server-app/target/x86_64-pc-windows-gnu/release/inkcast-server-app.exe"
    if [ "$FORCE" -eq 1 ] || [ ! -f "$WIN_BIN" ] || [ "$H_APP" != "$(cat "$CACHE_DIR/win-app.sha" 2>/dev/null || true)" ]; then
        (
            cd "$ROOT/server-app"
            RUSTFLAGS="-D warnings -C linker=clang -C link-arg=--target=x86_64-pc-windows-gnu -C link-arg=-fuse-ld=lld -C link-arg=-L${WIN_LIB} -C link-arg=-L${GCC_LIB}" \
                cargo build --release --target x86_64-pc-windows-gnu >"$CACHE_DIR/build-win.log" 2>&1
        )
        echo "$H_APP" > "$CACHE_DIR/win-app.sha"
        echo "  [BUILT]  inkcast-server-windows.exe ($(du -h "$WIN_BIN" | awk '{print $1}'))"
    else
        echo "  [CACHED] inkcast-server-windows.exe ($(du -h "$WIN_BIN" | awk '{print $1}'))"
    fi
    cp -f "$WIN_BIN" "$DIST_DIR/inkcast-server-windows.exe"
fi
ls -lh "$DIST_DIR/inkcast-server-app" "$DIST_DIR/inkcast-server-windows.exe" "$SRV_BIN" "$KPW_BIN" 2>/dev/null || ls -lh "$DIST_DIR/inkcast-server-app" "$SRV_BIN" "$KPW_BIN"

# --- Stage 4: Optimized Android ART AOT + Layout Precompilation ---
if [ "$SKIP_ANDROID" -eq 0 ]; then
    echo "=== [4/4] Android ART AOT Precompilation ($AOT_MODE) on $ADB_SERIAL ==="
    adb connect "$ADB_SERIAL" >/dev/null 2>&1 || true
    if [ "$(adb -s "$ADB_SERIAL" get-state 2>/dev/null || true)" = "device" ]; then
        CUR_STATUS="$(adb -s "$ADB_SERIAL" shell "dumpsys package com.dragon.read | grep -m 1 'status='" 2>/dev/null | tr -d '\r\n' || true)"
        if [ "$FORCE" -eq 0 ] && echo "$CUR_STATUS" | grep -q "status=${AOT_MODE}\]"; then
            echo "  [CACHED] com.dragon.read ART AOT already compiled: $CUR_STATUS"
        else
            for pkg in com.dragon.read com.android.adbkeyboard; do
                if adb -s "$ADB_SERIAL" shell pm path "$pkg" 2>/dev/null | grep -q "^package:"; then
                    echo "  Compiling $pkg (-m $AOT_MODE)..."
                    adb -s "$ADB_SERIAL" shell "cmd package compile -m $AOT_MODE -f $pkg" || true
                fi
            done
            if adb -s "$ADB_SERIAL" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:"; then
                adb -s "$ADB_SERIAL" shell "cmd package compile --compile-layouts com.dragon.read >/dev/null 2>&1 || true; touch /data/local/tmp/.fanqie_aot_done"
            fi
        fi
        adb -s "$ADB_SERIAL" shell 'dumpsys package com.dragon.read | grep -iE "Dexopt state:|status=" | head -n 4' || true
        adb -s "$ADB_SERIAL" shell 'ls -lh /data/app/*/com.dragon.read-*/oat/*/* 2>/dev/null || true'
    else
        echo "  SKIP: ADB device $ADB_SERIAL not online (standalone binary dist/inkcast-server-app is ready)."
    fi
fi

T1=$(date +%s%3N)
ELAPSED_MS=$((T1 - T0))
echo "INKCAST_PREBUILD_OK mode=$AOT_MODE binary=$DIST_DIR/inkcast-server-app elapsed_ms=$ELAPSED_MS"
