#!/usr/bin/env bash
# Compile android-agent/InkcastAgent.java into DEX jar: android-agent/build/inkcast-agent.jar
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
OUT="$DIR/build"
CLASSES="$OUT/classes"
JAR_OUT="$OUT/inkcast-agent.jar"

command -v javac >/dev/null 2>&1 || { echo "ERR: javac not found (run: sudo bash deploy/setup-host.sh)" >&2; exit 1; }

ANDROID_JAR="${ANDROID_JAR:-}"
if [ -z "$ANDROID_JAR" ]; then
    for cand in \
        /usr/lib/android-sdk/platforms/android-*/android.jar \
        "${ANDROID_HOME:-/nonexistent}"/platforms/android-*/android.jar \
        "${ANDROID_SDK_ROOT:-/nonexistent}"/platforms/android-*/android.jar; do
        if [ -f "$cand" ]; then
            ANDROID_JAR="$cand"
        fi
    done
fi

if [ -z "$ANDROID_JAR" ] || [ ! -f "$ANDROID_JAR" ]; then
    echo "ERR: android.jar not found (install android-sdk-platform-23 or set ANDROID_JAR=...)" >&2
    exit 2
fi

rm -rf "$CLASSES" "$JAR_OUT"
mkdir -p "$CLASSES"

echo "[agent-build] Compiling InkcastAgent.java against $ANDROID_JAR..."
javac --release 8 -cp "$ANDROID_JAR" -d "$CLASSES" "$DIR/InkcastAgent.java"

DX_BIN=""
if command -v dx >/dev/null 2>&1; then
    DX_BIN="$(command -v dx)"
elif [ -x /usr/lib/android-sdk/build-tools/debian/dx ]; then
    DX_BIN="/usr/lib/android-sdk/build-tools/debian/dx"
fi

if command -v d8 >/dev/null 2>&1; then
    echo "[agent-build] Packaging DEX with d8..."
    d8 --lib "$ANDROID_JAR" --output "$JAR_OUT" "$CLASSES"/*.class
elif [ -n "$DX_BIN" ]; then
    echo "[agent-build] Packaging DEX with $DX_BIN..."
    "$DX_BIN" --dex --output="$JAR_OUT" "$CLASSES"
else
    echo "ERR: neither d8 nor dx found (install dalvik-exchange via sudo bash deploy/setup-host.sh)" >&2
    exit 3
fi

unzip -l "$JAR_OUT" | grep -q "classes.dex" || { echo "ERR: classes.dex missing in $JAR_OUT" >&2; exit 4; }
echo "INKCAST_AGENT_BUILD_OK jar=$JAR_OUT ($(stat -c%s "$JAR_OUT") bytes)"
