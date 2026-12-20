#!/usr/bin/env bash
# Static & behavioral contract checks for the InkCast Redroid deployment paths.
# These checks deliberately avoid real Docker, ADB devices, and WSL so they run offline in CI.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REDROID_CLI="$ROOT/deploy/redroid.sh"
LIB_COMMON="$ROOT/deploy/lib/common.sh"
LIB_HOST="$ROOT/deploy/lib/host.sh"
LIB_CONTAINER="$ROOT/deploy/lib/container.sh"
LIB_DOWNLOAD="$ROOT/deploy/lib/download.sh"
LIB_TUNE="$ROOT/deploy/lib/tune.sh"
LIB_ANDROID="$ROOT/deploy/lib/android.sh"
START="$ROOT/deploy/start-redroid-sim.sh"
DOWNLOAD="$ROOT/deploy/download-fanqie.sh"
ONE_CLICK="$ROOT/deploy/one-click.sh"
COMPOSE="$ROOT/deploy/docker-compose.redroid.yml"
HOST_SETUP="$ROOT/deploy/setup-host.sh"
STAGE_HOUDINI="$ROOT/deploy/stage-houdini.sh"
DEBLOAT="$ROOT/deploy/debloat-redroid.sh"
FANQIE_SETUP="$ROOT/deploy/fanqie-setup.sh"
WIN="$ROOT/server-app/src/win_deploy"
CORE="$ROOT/server-app/src/deploy_core"
WINDOWS_DEPLOY="$WIN/mod.rs"

require_file() {
    [ -f "$1" ] || {
        echo "FAIL: missing deployment file: $1" >&2
        exit 1
    }
}

require_exec() {
    [ -x "$1" ] || {
        echo "FAIL: deployment script not executable: $1" >&2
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

# 1. Per-file Shell syntax check across all deploy/tools/tests scripts
for script in "$ROOT"/deploy/*.sh "$ROOT"/deploy/lib/*.sh "$ROOT"/tools/*.sh "$ROOT"/tests/*.sh; do
    bash -n "$script"
done

for file in \
    "$REDROID_CLI" "$LIB_COMMON" "$LIB_HOST" "$LIB_CONTAINER" \
    "$LIB_DOWNLOAD" "$LIB_TUNE" "$LIB_ANDROID" \
    "$START" "$DOWNLOAD" "$ONE_CLICK" "$COMPOSE" "$HOST_SETUP" \
    "$STAGE_HOUDINI" "$DEBLOAT" "$FANQIE_SETUP" "$WINDOWS_DEPLOY"; do
    require_file "$file"
done

for wrapper in "$REDROID_CLI" "$ONE_CLICK" "$START" "$HOST_SETUP" "$STAGE_HOUDINI" "$DOWNLOAD" "$DEBLOAT" "$FANQIE_SETUP"; do
    require_exec "$wrapper"
done

# 2. Legacy 7 entry points must forward cleanly to unified deploy/redroid.sh
require_text "$ONE_CLICK" 'redroid.sh" up --compat-mode one-click'
require_text "$START" 'redroid.sh" up --compat-mode start-redroid-sim'
require_text "$HOST_SETUP" 'redroid.sh" host-setup'
require_text "$STAGE_HOUDINI" 'redroid.sh" houdini'
require_text "$DOWNLOAD" 'redroid.sh" download-fanqie'
require_text "$DEBLOAT" 'redroid.sh" debloat'
require_text "$FANQIE_SETUP" 'redroid.sh" fanqie-setup'

# 3. Modular Linux Redroid implementation contracts
require_text "$LIB_ANDROID" '--skip-host-setup'
require_text "$LIB_ANDROID" '--token-stdin'
require_text "$LIB_ANDROID" '--agent-listen "127.0.0.1:${agent_port}"'
require_text "$LIB_ANDROID" 'adb connect "$adb_serial"'
require_text "$LIB_ANDROID" 'cmd_download_fanqie'
require_text "$LIB_ANDROID" 'official site'
require_text "$LIB_CONTAINER" 'cmd_houdini'
require_text "$LIB_CONTAINER" 'docker-compose.redroid.yml" up -d'
require_text "$LIB_DOWNLOAD" 'deploy/config/fanqie-domains.txt'
require_text "$LIB_DOWNLOAD" 'https://www.changdunovel.com/'
require_text "$LIB_DOWNLOAD" 'fqnovel.ugurl.cn/ncX3'
require_text "$LIB_DOWNLOAD" 'allowed_host'
require_text "$LIB_DOWNLOAD" 'os.replace(tmp, out)'
require_text "$LIB_HOST" 'docker-compose-v2'
require_text "$LIB_HOST" 'adb'
require_text "$LIB_HOST" 'binder_linux'
require_text "$LIB_HOST" 'net.ipv4.ip_forward=1'
require_text "$LIB_TUNE" 'deploy/config/redroid-debloat.txt'
require_text "$LIB_TUNE" 'cached_apps_freezer enabled'

# 4. Compose file contracts
require_text "$COMPOSE" 'redroid-fanqie:'
require_text "$COMPOSE" 'privileged: true'
require_text "$COMPOSE" 'redroid_data:/data'
require_text "$COMPOSE" '5550:5555'
require_text "$COMPOSE" 'androidboot.redroid_fps=12'
require_text "$COMPOSE" 'dalvik.vm.heapsize=384m'

# 5. Behavioral compatibility tests for legacy Linux entry points (no real Docker/ADB needed)
bash "$REDROID_CLI" --help >/dev/null
bash "$ONE_CLICK" --help >/dev/null
bash "$START" --help >/dev/null
bash "$DEBLOAT" --help >/dev/null

TMP_TEST_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_TEST_DIR"' EXIT

# 5a. download-fanqie.sh with missing argument exits 2
set +e
bash "$DOWNLOAD" >/dev/null 2>&1
RC_DL_USAGE=$?
set -e
test "$RC_DL_USAGE" -eq 2 || {
    echo "FAIL: download-fanqie.sh without args expected exit 2, got $RC_DL_USAGE" >&2
    exit 1
}

# 5b. Missing base prerequisites (docker/adb) under INKCAST_SKIP_HOST_SETUP=1:
#     one-click.sh -> exit 2; start-redroid-sim.sh -> exit 1
BIN_BASE_MISSING="$TMP_TEST_DIR/bin-no-base"
mkdir -p "$BIN_BASE_MISSING"
for util in bash grep tr awk find dirname cat sed mktemp rm chmod head tail sort wc; do
    p="$(command -v "$util" 2>/dev/null || true)"
    [ -n "$p" ] && ln -sf "$p" "$BIN_BASE_MISSING/$util"
done

set +e
PATH="$BIN_BASE_MISSING" INKCAST_SKIP_HOST_SETUP=1 bash "$ONE_CLICK" >/dev/null 2>&1
RC_OC_BASE=$?
PATH="$BIN_BASE_MISSING" INKCAST_SKIP_HOST_SETUP=1 bash "$START" >/dev/null 2>&1
RC_ST_BASE=$?
set -e
test "$RC_OC_BASE" -eq 2 || {
    echo "FAIL: one-click.sh missing docker/adb expected exit 2, got $RC_OC_BASE" >&2
    exit 1
}
test "$RC_ST_BASE" -eq 1 || {
    echo "FAIL: start-redroid-sim.sh missing docker/adb expected exit 1, got $RC_ST_BASE" >&2
    exit 1
}

# 5c. Only missing javac (docker + adb + binder available) under INKCAST_SKIP_HOST_SETUP=1:
#     BOTH one-click.sh and start-redroid-sim.sh -> exit 1
if grep -qw binder /proc/filesystems 2>/dev/null || [ -e /dev/binder ] || [ -d /dev/binderfs ]; then
    BIN_NO_JAVAC="$TMP_TEST_DIR/bin-no-javac"
    mkdir -p "$BIN_NO_JAVAC"
    for util in bash grep tr awk find dirname cat sed mktemp rm chmod head tail sort wc; do
        p="$(command -v "$util" 2>/dev/null || true)"
        [ -n "$p" ] && ln -sf "$p" "$BIN_NO_JAVAC/$util"
    done
    cat >"$BIN_NO_JAVAC/docker" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
    cat >"$BIN_NO_JAVAC/adb" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
    chmod +x "$BIN_NO_JAVAC/docker" "$BIN_NO_JAVAC/adb"
    set +e
    PATH="$BIN_NO_JAVAC" INKCAST_SKIP_HOST_SETUP=1 ANDROID_JAR="/nonexistent/android.jar" bash "$ONE_CLICK" >/dev/null 2>&1
    RC_OC_JAVAC=$?
    PATH="$BIN_NO_JAVAC" INKCAST_SKIP_HOST_SETUP=1 ANDROID_JAR="/nonexistent/android.jar" bash "$START" >/dev/null 2>&1
    RC_ST_JAVAC=$?
    set -e
    test "$RC_OC_JAVAC" -eq 1 || {
        echo "FAIL: one-click.sh missing only javac expected exit 1, got $RC_OC_JAVAC" >&2
        exit 1
    }
    test "$RC_ST_JAVAC" -eq 1 || {
        echo "FAIL: start-redroid-sim.sh missing only javac expected exit 1, got $RC_ST_JAVAC" >&2
        exit 1
    }
fi

# 5d. debloat-redroid.sh supports both `[serial] --restore` and `--restore [serial]`,
#     and fanqie-setup.sh fails closed on unexpected ADB UID (exit 3)
BIN_MOCK_ADB="$TMP_TEST_DIR/bin-mock-adb"
mkdir -p "$BIN_MOCK_ADB"
ADB_LOG="$TMP_TEST_DIR/adb.log"
cat >"$BIN_MOCK_ADB/adb" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$ADB_LOG"
case "\$*" in
    *"get-state"*) echo "device" ;;
    *"getprop ro.build.version.sdk"*) echo "31" ;;
    *"id -u"*) echo "\${MOCK_ADB_UID:-0}" ;;
    *) exit 0 ;;
esac
EOF
chmod +x "$BIN_MOCK_ADB/adb"

OUT_R1="$(PATH="$BIN_MOCK_ADB:$PATH" bash "$DEBLOAT" 127.0.0.1:5550 --restore)"
echo "$OUT_R1" | grep -Fq "REDROID_RESTORE_OK" || { echo "FAIL: debloat [serial] --restore failed" >&2; exit 1; }
OUT_R2="$(PATH="$BIN_MOCK_ADB:$PATH" bash "$DEBLOAT" --restore 127.0.0.1:5555)"
echo "$OUT_R2" | grep -Fq "REDROID_RESTORE_OK" || { echo "FAIL: debloat --restore [serial] failed" >&2; exit 1; }
grep -Fq -- "-s 127.0.0.1:5555" "$ADB_LOG" || { echo "FAIL: debloat --restore did not preserve serial" >&2; exit 1; }
grep -Fq -- "pm enable --user 0 com.android.bluetooth" "$ADB_LOG" || { echo "FAIL: debloat did not read deploy/config/redroid-debloat.txt" >&2; exit 1; }

set +e
PATH="$BIN_MOCK_ADB:$PATH" MOCK_ADB_UID=10000 bash "$FANQIE_SETUP" 127.0.0.1:5550 >/dev/null 2>&1
RC_UID_FAIL=$?
set -e
test "$RC_UID_FAIL" -eq 3 || {
    echo "FAIL: fanqie-setup.sh unexpected UID expected exit 3, got $RC_UID_FAIL" >&2
    exit 1
}

# 6. Shared config single source of truth & build-time embedding contracts
DEBLOAT_CFG="$ROOT/deploy/config/redroid-debloat.txt"
DOMAIN_CFG="$ROOT/deploy/config/fanqie-domains.txt"
UNINSTALL_ELEV="$ROOT/deploy/windows/uninstall-elevated.ps1"
for file in "$DEBLOAT_CFG" "$DOMAIN_CFG" "$UNINSTALL_ELEV"; do
    require_file "$file"
done
require_text "$DEBLOAT_CFG" 'com.android.bluetooth'
require_text "$DEBLOAT_CFG" 'com.android.documentsui'
require_text "$DEBLOAT_CFG" 'com.android.providers.downloads.ui'
require_text "$DOMAIN_CFG" 'changdunovel.com'
require_text "$DOMAIN_CFG" 'fanqienovel.com'
require_text "$DOMAIN_CFG" 'ugurl.cn'
require_text "$DOMAIN_CFG" 'ugapk.cn'
require_text "$ROOT/server-app/build.rs" 'deploy/config/redroid-debloat.txt'
require_text "$ROOT/server-app/build.rs" 'deploy/config/fanqie-domains.txt'
require_text "$ROOT/server-app/build.rs" 'deploy/windows/uninstall-elevated.ps1'
require_text "$ROOT/server-app/src/engine.rs" 'EMBEDDED_DEBLOAT_PKGS'
require_text "$ROOT/server-app/src/engine.rs" 'EMBEDDED_FANQIE_DOMAINS'
require_text "$WIN/apk.rs" 'fanqie_allowed_domain_regex'

# 7. PowerShell scripts must carry UTF-8 BOM for Windows PowerShell 5.1 compatibility
python3 - "$ROOT" <<'PY'
import os, sys
root = sys.argv[1]
for rel in [
    "deploy/windows/setup-elevated.ps1",
    "deploy/windows/uninstall.ps1",
    "deploy/windows/uninstall-elevated.ps1",
]:
    path = os.path.join(root, rel)
    head = open(path, "rb").read(3)
    assert head == b"\xef\xbb\xbf", f"FAIL: missing UTF-8 BOM in {rel}: {head!r}"
PY

# 8. Prebuild & Windows bundle release fail-closed contracts
require_text "$ROOT/tools/prebuild.sh" '--require-windows'
require_text "$ROOT/tools/prebuild.sh" 'Windows cross-toolchain missing'
if grep -Fq 'H_APP=' "$ROOT/tools/prebuild.sh"; then
    echo "FAIL: tools/prebuild.sh must not bypass Cargo with manual H_APP cache" >&2
    exit 1
fi
require_text "$ROOT/tools/build-windows-bundle.sh" '--require-windows'
require_text "$ROOT/tools/build-windows-bundle.sh" 'inkcast-wsl-rootfs.sha256'
require_text "$ROOT/tools/build-windows-bundle.sh" 'runtime-version.json'
require_text "$ROOT/tools/build-windows-bundle.sh" 'uninstall-elevated.ps1'

require_text "$ROOT/server-app/src/engine.rs" 'start_blocking_for_deploy'
require_text "$ROOT/server-app/src/deploy_core/state.rs" 'DeploymentStatus'
require_text "$ROOT/server-app/src/deploy_core/ownership.rs" 'matches_device'

# 9. The Windows desktop one-click path contracts
require_text "$WINDOWS_DEPLOY" 'WSL_DISTRO_NAME: &str = "InkCast-Redroid"'
require_text "$WINDOWS_DEPLOY" 'inkcast-wsl-rootfs.tar.gz'
require_text "$WINDOWS_DEPLOY" 'ensure_wsl_redroid_awake(engine)'
require_text "$WINDOWS_DEPLOY" 'start_blocking_for_deploy'
require_text "$WIN/apk.rs" 'runtime_dir().join("fanqie.apk")'
require_text "$WINDOWS_DEPLOY" 'InkCast-Windows-Offline.zip'
require_text "$WIN/runtime.rs" 'recover_interrupted_runtime_txn'
require_text "$WIN/runtime.rs" 'AdbWinUsbApi.dll'
require_text "$WIN/download.rs" 'download_meta::digest'
require_text "$WIN/transfer.ps1" 'SecurityProtocolType]::Tls12'
require_text "$WIN/fanqie.ps1" 'https://www.changdunovel.com/'
require_text "$WIN/fanqie.ps1" 'fqnovel.ugurl.cn/ncX3'
require_text "$WIN/wsl.rs" 'ownership::matches_device'
require_text "$CORE/txn.rs" 'Phase::Committed'
require_text "$CORE/lock.rs" 'try_lock()'
require_text "$ROOT/server-app/src/win32_ui.rs" 'pending_here()'
if grep -Eiq 'HKCU|RunOnce|\.wslconfig|wsl\.exe' "$ROOT/deploy/windows/setup-elevated.ps1"; then
    echo "FAIL: setup must not write user state or run WSL" >&2
    exit 1
fi
require_text "$ROOT/tools/build-windows-bundle.sh" 'FANQIE_APK'
require_text "$ROOT/tools/build-windows-bundle.sh" 'fanqie.apk'
require_text "$ROOT/tools/build-windows-bundle.sh" 'AdbWinUsbApi.dll'
require_text "$ROOT/deploy/windows/setup-elevated.ps1" 'Windows 10 2004'
require_text "$ROOT/deploy/windows/setup-elevated.ps1" 'machine-op.lock'
require_text "$ROOT/deploy/windows/setup-elevated.ps1" 'registered_sids'
require_text "$ROOT/deploy/windows/setup-elevated.ps1" 'LocalSubnet'

# 10. Kindle USB synchronization must carry the current server-embedded client bundle.
require_text "$ROOT/server-app/src/kindle_usb.rs" 'embedded_bundle_version'
require_text "$ROOT/server-app/src/kindle_usb.rs" 'ext.join("VERSION")'
require_text "$ROOT/server-app/src/engine.rs" 'usb_sync_inflight'

# 11. All uninstallation paths share user-side ownership checks.
require_text "$WIN/uninstall.rs" "wsl::verify_owned"
require_text "$WIN/uninstall.rs" "Decision::Purge"
require_text "$UNINSTALL_ELEV" "machine-op.lock"
require_text "$UNINSTALL_ELEV" "needs_repair"
require_text "$ROOT/deploy/windows/卸载并还原环境.bat" "--uninstall"
for flag in --uninstall --purge-data --wait-pid; do
    require_text "$CORE/uninstall.rs" "$flag"
done
if grep -Eiq "wsl(\.exe)? +--(terminate|unregister)|-Verb +RunAs" "$ROOT/deploy/windows/uninstall.ps1" "$UNINSTALL_ELEV"; then
    echo "FAIL: only the verified Rust user process may terminate the distro" >&2
    exit 1
fi
if [[ "$(uname -s)" == Linux ]] && command -v pwsh >/dev/null 2>&1; then
    pwsh -NoProfile -NonInteractive -File "$ROOT/tests/test_machine_state.ps1"
fi
bash "$ROOT/tests/test_windows_bundle.sh"

# 12. Shared cross-platform UI model & Windows uninstall UI wiring
require_file "$ROOT/server-app/src/ui_model.rs"
require_text "$ROOT/server-app/src/ui_model.rs" 'format_download_progress'
require_text "$ROOT/server-app/src/ui_model.rs" 'compute_primary_view'
require_text "$ROOT/server-app/src/main.rs" 'ui_model::compute_primary_view'
require_text "$ROOT/server-app/src/win32_ui.rs" 'compute_primary_view'
require_text "$ROOT/server-app/src/win32_ui.rs" 'ID_BTN_UNINSTALL'
require_text "$ROOT/server-app/src/win32_ui.rs" 'spawn_gui_uninstall'
require_text "$ROOT/server-app/src/win32_ui.rs" 'install_fanqie_auto_with_fallback_async'

echo "REDROID_DEPLOY_CONTRACT_OK"
