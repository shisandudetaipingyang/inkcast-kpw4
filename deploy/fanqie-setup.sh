#!/usr/bin/env bash
# Fail-closed backend preflight & Fanqie Novel (com.dragon.read) tuning script.
# Verifies ADB connectivity, exact 1072x1448 @ 300 DPI geometry, zero animations,
# pinned ADBKeyboard Chinese input package, and launches com.dragon.read.
set -euo pipefail

ADB_SERIAL="${1:-127.0.0.1:5550}"
FANQIE_PKG="com.dragon.read"
ADB_KBD_PKG="com.android.adbkeyboard"

command -v adb >/dev/null 2>&1 || { echo "ERR: adb not found" >&2; exit 1; }
adb connect "$ADB_SERIAL" >/dev/null 2>&1 || true
adb -s "$ADB_SERIAL" get-state | grep -qx "device" || { echo "ERR: device $ADB_SERIAL offline" >&2; exit 2; }

echo "[1/5] Checking Android version & identity..."
API=$(adb -s "$ADB_SERIAL" shell getprop ro.build.version.sdk | tr -d '\r')
UID_STR=$(adb -s "$ADB_SERIAL" shell id -u | tr -d '\r')
echo "  SDK=$API UID=$UID_STR"
if [ "$UID_STR" != "0" ] && [ "$UID_STR" != "2000" ]; then
    echo "ERR: unexpected ADB UID=$UID_STR (need 0 or 2000 for INJECT_EVENTS/READ_FRAME_BUFFER)" >&2
    exit 3
fi

echo "[2/5] Applying KPW4 virtual display geometry & disabling animations..."
adb -s "$ADB_SERIAL" shell wm size 1072x1448
adb -s "$ADB_SERIAL" shell wm density 300
adb -s "$ADB_SERIAL" shell settings put global window_animation_scale 0
adb -s "$ADB_SERIAL" shell settings put global transition_animation_scale 0
adb -s "$ADB_SERIAL" shell settings put global animator_duration_scale 0
adb -s "$ADB_SERIAL" shell svc power stayon true
adb -s "$ADB_SERIAL" shell cmd overlay enable-exclusive --category com.android.internal.systemui.navbar.gestural >/dev/null 2>&1 || true
# Clamp container eth0 MTU to 1280 when host uses WireGuard/Tailscale (MTU 1280) to prevent TLS PMTU blackholes.
if ip link show tailscale0 >/dev/null 2>&1; then
    adb -s "$ADB_SERIAL" shell "ip link set eth0 mtu 1280" >/dev/null 2>&1 || true
fi
# Strip all AOSP apps unrelated to Fanqie Novel & apply server runtime tuning
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
if [ -x "$SCRIPT_DIR/debloat-redroid.sh" ] || [ -f "$SCRIPT_DIR/debloat-redroid.sh" ]; then
    bash "$SCRIPT_DIR/debloat-redroid.sh" "$ADB_SERIAL"
fi

echo "[3/5] Verifying ADBKeyboard ($ADB_KBD_PKG) for Chinese input..."
adb -s "$ADB_SERIAL" shell pm path "$ADB_KBD_PKG" | grep -q "^package:" || {
    echo "ERR: $ADB_KBD_PKG not installed (install ADBKeyboard.apk first)" >&2
    exit 4
}
adb -s "$ADB_SERIAL" shell ime enable "$ADB_KBD_PKG/.AdbIME" >/dev/null 2>&1 || true
# Keep LatinIME active for on-screen Kindle touch typing; InkcastAgent briefly switches to AdbIME during PC text injection
if adb -s "$ADB_SERIAL" shell pm path com.android.inputmethod.latin 2>/dev/null | grep -q "^package:"; then
    adb -s "$ADB_SERIAL" shell ime enable com.android.inputmethod.latin/.LatinIME >/dev/null 2>&1 || true
    adb -s "$ADB_SERIAL" shell ime set com.android.inputmethod.latin/.LatinIME >/dev/null 2>&1 || true
    adb -s "$ADB_SERIAL" shell settings put secure show_ime_with_hard_keyboard 1 >/dev/null 2>&1 || true
else
    adb -s "$ADB_SERIAL" shell ime set "$ADB_KBD_PKG/.AdbIME" >/dev/null 2>&1 || true
fi

echo "[4/5] Verifying Fanqie Novel ($FANQIE_PKG)..."
adb -s "$ADB_SERIAL" shell pm path "$FANQIE_PKG" | grep -q "^package:" || {
    echo "ERR: $FANQIE_PKG not installed" >&2
    exit 5
}

echo "[5/5] Launching $FANQIE_PKG..."
LAUNCH_ACT=$(adb -s "$ADB_SERIAL" shell cmd package resolve-activity --brief -c android.intent.category.LAUNCHER "$FANQIE_PKG" 2>/dev/null | tail -n 1 | tr -d '\r')
if [ -n "$LAUNCH_ACT" ] && [[ "$LAUNCH_ACT" == */* ]]; then
    adb -s "$ADB_SERIAL" shell am start -n "$LAUNCH_ACT" >/dev/null 2>&1 || true
else
    adb -s "$ADB_SERIAL" shell monkey -p "$FANQIE_PKG" -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1 || true
fi
echo "FANQIE_BACKEND_PREFLIGHT_OK serial=$ADB_SERIAL sdk=$API uid=$UID_STR"
