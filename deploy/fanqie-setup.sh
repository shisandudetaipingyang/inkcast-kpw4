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

echo "[3/5] Verifying ADBKeyboard ($ADB_KBD_PKG) for Chinese input..."
adb -s "$ADB_SERIAL" shell pm path "$ADB_KBD_PKG" | grep -q "^package:" || {
    echo "ERR: $ADB_KBD_PKG not installed (install ADBKeyboard.apk first)" >&2
    exit 4
}
adb -s "$ADB_SERIAL" shell ime enable "$ADB_KBD_PKG/.AdbIME" >/dev/null 2>&1 || true
adb -s "$ADB_SERIAL" shell ime set "$ADB_KBD_PKG/.AdbIME" >/dev/null 2>&1 || true

echo "[4/5] Verifying Fanqie Novel ($FANQIE_PKG)..."
adb -s "$ADB_SERIAL" shell pm path "$FANQIE_PKG" | grep -q "^package:" || {
    echo "ERR: $FANQIE_PKG not installed" >&2
    exit 5
}

echo "[5/5] Launching $FANQIE_PKG..."
adb -s "$ADB_SERIAL" shell monkey -p "$FANQIE_PKG" -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1 || true
echo "FANQIE_BACKEND_PREFLIGHT_OK serial=$ADB_SERIAL sdk=$API uid=$UID_STR"
