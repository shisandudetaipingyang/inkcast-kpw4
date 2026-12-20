#!/usr/bin/env bash
# Redroid AOSP debloat (driven by deploy/config/redroid-debloat.txt) and fail-closed Fanqie tuning.

cmd_debloat() {
    local adb_serial="127.0.0.1:5550"
    local mode="debloat"
    while [ $# -gt 0 ]; do
        case "$1" in
            --restore)
                mode="--restore"
                shift
                ;;
            -h|--help)
                echo "Usage: bash deploy/debloat-redroid.sh [adb_serial] [--restore]"
                return 0
                ;;
            *)
                adb_serial="$1"
                shift
                ;;
        esac
    done

    local debloat_cfg="$ROOT/deploy/config/redroid-debloat.txt"
    mapfile -t debloat_pkgs < <(read_config_lines "$debloat_cfg")
    if [ "${#debloat_pkgs[@]}" -eq 0 ]; then
        echo "ERR: empty debloat list in $debloat_cfg" >&2
        exit 1
    fi

    adb connect "$adb_serial" >/dev/null 2>&1 || true
    adb -s "$adb_serial" get-state | grep -qx "device" || {
        echo "ERR: device $adb_serial offline" >&2
        exit 2
    }

    local script="" pkg
    if [ "$mode" = "--restore" ]; then
        echo "[debloat] Restoring all disabled AOSP packages on $adb_serial..."
        for pkg in "${debloat_pkgs[@]}"; do
            script+="pm enable --user 0 $pkg >/dev/null 2>&1 || true; "
        done
        adb -s "$adb_serial" shell "$script"
        adb -s "$adb_serial" shell settings delete global activity_manager_constants >/dev/null 2>&1 || true
        adb -s "$adb_serial" shell settings delete global cached_apps_freezer >/dev/null 2>&1 || true
        adb -s "$adb_serial" shell settings delete global app_standby_enabled >/dev/null 2>&1 || true
        adb -s "$adb_serial" shell settings delete global bluetooth_on >/dev/null 2>&1 || true
        adb -s "$adb_serial" shell settings delete global wifi_scan_always_enabled >/dev/null 2>&1 || true
        adb -s "$adb_serial" shell settings delete global location_mode >/dev/null 2>&1 || true
        adb -s "$adb_serial" shell settings delete global private_dns_mode >/dev/null 2>&1 || true
        echo "REDROID_RESTORE_OK"
        return 0
    fi

    echo "[debloat] Disabling ${#debloat_pkgs[@]} unrelated AOSP apps & services on $adb_serial..."
    script="ENABLED=\$(pm list packages -e); "
    for pkg in "${debloat_pkgs[@]}"; do
        script+="case \"\$ENABLED\" in *\"package:${pkg}\"*) pm disable-user --user 0 ${pkg} >/dev/null 2>&1 || true; am force-stop ${pkg} >/dev/null 2>&1 || true ;; esac; "
    done
    script+="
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
    adb -s "$adb_serial" shell "$script"

    if adb -s "$adb_serial" shell pm path com.dragon.read 2>/dev/null | grep -q "^package:"; then
        if ! adb -s "$adb_serial" shell '[ -f /data/local/tmp/.fanqie_aot_done ]' 2>/dev/null; then
            echo "[debloat] Scheduling one-time background ART speed-profile AOT compile for com.dragon.read..."
            adb -s "$adb_serial" shell 'nohup sh -c "cmd package compile -m speed-profile com.dragon.read >/dev/null 2>&1 && touch /data/local/tmp/.fanqie_aot_done" >/dev/null 2>&1 &' || true
        fi
    fi

    local remaining
    remaining=$(adb -s "$adb_serial" shell 'pm list packages -e | wc -l' | tr -d '\r ')
    echo "REDROID_DEBLOAT_OK enabled_packages=$remaining"
}

cmd_fanqie_setup() {
    local adb_serial="${1:-127.0.0.1:5550}"
    local fanqie_pkg="com.dragon.read"
    local adb_kbd_pkg="com.android.adbkeyboard"

    command -v adb >/dev/null 2>&1 || { echo "ERR: adb not found" >&2; exit 1; }
    adb connect "$adb_serial" >/dev/null 2>&1 || true
    adb -s "$adb_serial" get-state | grep -qx "device" || { echo "ERR: device $adb_serial offline" >&2; exit 2; }

    echo "[1/5] Checking Android version & identity..."
    local api uid_str
    api=$(adb -s "$adb_serial" shell getprop ro.build.version.sdk | tr -d '\r')
    uid_str=$(adb -s "$adb_serial" shell id -u | tr -d '\r')
    echo "  SDK=$api UID=$uid_str"
    if [ "$uid_str" != "0" ] && [ "$uid_str" != "2000" ]; then
        echo "ERR: unexpected ADB UID=$uid_str (need 0 or 2000 for INJECT_EVENTS/READ_FRAME_BUFFER)" >&2
        exit 3
    fi

    echo "[2/5] Applying KPW4 virtual display geometry & disabling animations..."
    adb -s "$adb_serial" shell wm size 1072x1448
    adb -s "$adb_serial" shell wm density 300
    adb -s "$adb_serial" shell settings put global window_animation_scale 0
    adb -s "$adb_serial" shell settings put global transition_animation_scale 0
    adb -s "$adb_serial" shell settings put global animator_duration_scale 0
    adb -s "$adb_serial" shell svc power stayon true
    adb -s "$adb_serial" shell cmd overlay enable-exclusive --category com.android.internal.systemui.navbar.gestural >/dev/null 2>&1 || true
    if ip link show tailscale0 >/dev/null 2>&1; then
        adb -s "$adb_serial" shell "ip link set eth0 mtu 1280" >/dev/null 2>&1 || true
    fi
    cmd_debloat "$adb_serial"

    echo "[3/5] Verifying ADBKeyboard ($adb_kbd_pkg) for Chinese input..."
    adb -s "$adb_serial" shell pm path "$adb_kbd_pkg" | grep -q "^package:" || {
        echo "ERR: $adb_kbd_pkg not installed (install ADBKeyboard.apk first)" >&2
        exit 4
    }
    adb -s "$adb_serial" shell ime enable "$adb_kbd_pkg/.AdbIME" >/dev/null 2>&1 || true
    if adb -s "$adb_serial" shell pm path com.android.inputmethod.latin 2>/dev/null | grep -q "^package:"; then
        adb -s "$adb_serial" shell ime enable com.android.inputmethod.latin/.LatinIME >/dev/null 2>&1 || true
        adb -s "$adb_serial" shell ime set com.android.inputmethod.latin/.LatinIME >/dev/null 2>&1 || true
        adb -s "$adb_serial" shell settings put secure show_ime_with_hard_keyboard 1 >/dev/null 2>&1 || true
    else
        adb -s "$adb_serial" shell ime set "$adb_kbd_pkg/.AdbIME" >/dev/null 2>&1 || true
    fi

    echo "[4/5] Verifying Fanqie Novel ($fanqie_pkg)..."
    adb -s "$adb_serial" shell pm path "$fanqie_pkg" | grep -q "^package:" || {
        echo "ERR: $fanqie_pkg not installed" >&2
        exit 5
    }

    echo "[5/5] Launching $fanqie_pkg..."
    local launch_act
    launch_act=$(adb -s "$adb_serial" shell cmd package resolve-activity --brief -c android.intent.category.LAUNCHER "$fanqie_pkg" 2>/dev/null | tail -n 1 | tr -d '\r')
    if [ -n "$launch_act" ] && [[ "$launch_act" == */* ]]; then
        adb -s "$adb_serial" shell am start -n "$launch_act" >/dev/null 2>&1 || true
    else
        adb -s "$adb_serial" shell monkey -p "$fanqie_pkg" -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1 || true
    fi
    echo "FANQIE_BACKEND_PREFLIGHT_OK serial=$adb_serial sdk=$api uid=$uid_str"
}

cmd_tune() {
    local arg
    for arg in "$@"; do
        if [ "$arg" = "--restore" ]; then
            cmd_debloat "$@"
            return $?
        fi
    done
    cmd_fanqie_setup "$@"
}
