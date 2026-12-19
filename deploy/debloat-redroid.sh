#!/usr/bin/env bash
# Strip all AOSP apps & background daemons unrelated to Fanqie Novel (com.dragon.read)
# inside Redroid Android 12, and apply low-overhead server runtime tuning.
#
# Usage:
#   bash deploy/debloat-redroid.sh [adb_serial]
#   bash deploy/debloat-redroid.sh [adb_serial] --restore
set -euo pipefail

ADB_SERIAL="${1:-127.0.0.1:5550}"
MODE="${2:-debloat}"

# Audited list of AOSP apps & background services completely unrelated to Fanqie Novel.
# This is a compatibility-balanced reader profile. It removes telephony,
# Bluetooth, printing, backup, launcher and diagnostics, while keeping the
# WebView, DocumentsUI, DownloadManager, media providers, codecs, fonts,
# package installer, permissions, input methods and network stack required by
# arbitrary reading and manga APKs.
#
# Strictly excluded from this list (kept enabled):
#   com.dragon.read, com.android.adbkeyboard, com.android.webview, android,
#   android.ext.services, android.ext.shared, com.android.systemui,
#   com.android.networkstack*, com.android.connectivity.resources, com.android.wifi.resources,
#   com.android.providers.settings, com.android.settings, com.android.packageinstaller,
#   com.android.permissioncontroller, com.android.shell, com.android.keychain,
#   com.android.certinstaller, com.android.se, com.android.modulemetadata,
#   com.android.inputdevices, com.android.providers.media*, com.android.providers.downloads,
#   com.android.externalstorage, com.android.theme.font.notoserifsource,
#   com.android.inputmethod.latin, com.android.phone, com.android.server.telecom, com.android.providers.telephony,
#   com.android.documentsui, com.android.providers.downloads.ui, com.android.htmlviewer,
#   com.android.providers.userdictionary, com.google.android.webview
DEBLOAT_PKGS=(
    com.android.bluetooth
    com.android.bluetoothmidiservice
    com.android.companiondevicemanager
    com.android.mtp
    com.android.smspush
    com.android.mms.service
    com.android.simappdialog
    com.android.contacts
    com.android.providers.contacts
    com.android.providers.blockednumber
    com.android.calendar
    com.android.providers.calendar
    com.android.camera2
    com.android.cameraextensions
    com.android.music
    com.android.musicfx
    com.android.soundpicker
    com.android.deskclock
    com.android.quicksearchbox
    com.android.launcher3
    org.chromium.webview_shell
    com.android.bips
    com.android.printspooler
    com.android.printservice.recommendation
    com.android.dreams.basic
    com.android.dreams.phototable
    com.android.wallpaper.livepicker
    com.android.wallpapercropper
    com.android.wallpaperbackup
    com.android.backupconfirm
    com.android.localtransport
    com.android.sharedstoragebackup
    com.android.bookmarkprovider
    com.android.dynsystem
    com.android.egg
    com.android.hotspot2.osulogin
    com.android.captiveportallogin
    com.android.managedprovisioning
    com.android.onetimeinitializer
    com.android.provision
    com.android.settings.intelligence
    com.android.statementservice
    com.android.storagemanager
    com.android.traceur
    com.android.vpndialogs
    com.android.emergency
    com.android.stk
    com.android.cellbroadcastreceiver
    com.android.cellbroadcastservice
    com.android.carrierconfig
    com.android.carrierdefaultapp
    com.android.ons
    com.android.cts.ctsshim
    com.android.cts.priv.ctsshim
)

adb connect "$ADB_SERIAL" >/dev/null 2>&1 || true
adb -s "$ADB_SERIAL" get-state | grep -qx "device" || {
    echo "ERR: device $ADB_SERIAL offline" >&2
    exit 2
}

if [ "$MODE" = "--restore" ]; then
    echo "[debloat] Restoring all disabled AOSP packages on $ADB_SERIAL..."
    SCRIPT=""
    for pkg in "${DEBLOAT_PKGS[@]}"; do
        SCRIPT+="pm enable --user 0 $pkg >/dev/null 2>&1 || true; "
    done
    adb -s "$ADB_SERIAL" shell "$SCRIPT"
    adb -s "$ADB_SERIAL" shell settings delete global activity_manager_constants >/dev/null 2>&1 || true
    adb -s "$ADB_SERIAL" shell settings delete global cached_apps_freezer >/dev/null 2>&1 || true
    adb -s "$ADB_SERIAL" shell settings delete global app_standby_enabled >/dev/null 2>&1 || true
    adb -s "$ADB_SERIAL" shell settings delete global bluetooth_on >/dev/null 2>&1 || true
    adb -s "$ADB_SERIAL" shell settings delete global wifi_scan_always_enabled >/dev/null 2>&1 || true
    adb -s "$ADB_SERIAL" shell settings delete global location_mode >/dev/null 2>&1 || true
    adb -s "$ADB_SERIAL" shell settings delete global private_dns_mode >/dev/null 2>&1 || true
    echo "REDROID_RESTORE_OK"
    exit 0
fi

echo "[debloat] Disabling ${#DEBLOAT_PKGS[@]} unrelated AOSP apps & services on $ADB_SERIAL..."
# Run in a single adb shell call for speed (~1s instead of 50 round-trips)
SCRIPT="ENABLED=\$(pm list packages -e); "
for pkg in "${DEBLOAT_PKGS[@]}"; do
    SCRIPT+="case \"\$ENABLED\" in *\"package:${pkg}\"*) pm disable-user --user 0 ${pkg} >/dev/null 2>&1 || true; am force-stop ${pkg} >/dev/null 2>&1 || true ;; esac; "
done
# Apply server runtime tuning (cap cached bg processes, disable BT/location/Wi-Fi scan,
# fast DNS without DoT stalls, visual keyboard on Kindle, China timezone, keep Fanqie alive)
SCRIPT+="
pm enable --user 0 com.android.inputmethod.latin >/dev/null 2>&1 || true
ime enable com.android.inputmethod.latin/.LatinIME >/dev/null 2>&1 || true
ime enable com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true
ime set com.android.inputmethod.latin/.LatinIME >/dev/null 2>&1 || true
settings put secure show_ime_with_hard_keyboard 1 >/dev/null 2>&1 || true
settings put global private_dns_mode off >/dev/null 2>&1 || true
setprop persist.sys.timezone Asia/Shanghai >/dev/null 2>&1 || true
cmd deviceidle whitelist +com.dragon.read >/dev/null 2>&1 || true
settings put global activity_manager_constants max_cached_processes=4 >/dev/null 2>&1 || true
settings put global cached_apps_freezer enabled >/dev/null 2>&1 || true
settings put global app_standby_enabled 1 >/dev/null 2>&1 || true
settings put global bluetooth_on 0 >/dev/null 2>&1 || true
settings put global wifi_scan_always_enabled 0 >/dev/null 2>&1 || true
settings put global location_mode 0 >/dev/null 2>&1 || true
setprop persist.logd.size 128K >/dev/null 2>&1 || true
"
adb -s "$ADB_SERIAL" shell "$SCRIPT"

# ART speed-profile AOT compile Fanqie Novel once in the background (non-blocking)
if adb -s "$ADB_SERIAL" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:"; then
    if ! adb -s "$ADB_SERIAL" shell '[ -f /data/local/tmp/.fanqie_aot_done ]' 2>/dev/null; then
        echo "[debloat] Scheduling one-time background ART speed-profile AOT compile for com.dragon.read..."
        adb -s "$ADB_SERIAL" shell 'nohup sh -c "cmd package compile -m speed-profile com.dragon.read >/dev/null 2>&1 && touch /data/local/tmp/.fanqie_aot_done" >/dev/null 2>&1 &' || true
    fi
fi

REMAINING=$(adb -s "$ADB_SERIAL" shell 'pm list packages -e | wc -l' | tr -d '\r ')
echo "REDROID_DEBLOAT_OK enabled_packages=$REMAINING"
