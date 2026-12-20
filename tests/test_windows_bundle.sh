#!/usr/bin/env bash
# Exercise the actual packaging script with tiny fixtures and no Docker/network.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -r -- "$tmp"' EXIT
cd "$tmp"
mkdir -p tools deploy/apks bin .prebuild-cache/win-bundle dist/InkCast-Windows-Offline opt/inkcast
cp "$root/tools/"{build-windows-bundle.sh,verify-windows-bundle.py} tools/
cp -r "$root/deploy/windows" deploy/
echo old >dist/InkCast-Windows-Offline/previous
echo keyboard >deploy/apks/ADBKeyboard.apk
printf '#!/bin/sh\nexit 1\n' >bin/docker
chmod +x bin/docker
export PATH="$tmp/bin:$PATH"
cache=.prebuild-cache/win-bundle
for name in adb.exe AdbWinApi.dll AdbWinUsbApi.dll bzImage-wsl2-binderfs; do echo fixture >"$cache/$name"; done
cat >tools/prebuild.sh <<'PREBUILD'
set -eu
[[ "$*" == "--skip-android --require-windows" ]]
[[ "$MISSING" = 0 ]] || exit 1
echo fresh >dist/inkcast-server-windows.exe
PREBUILD
echo stale >dist/inkcast-server-windows.exe
expect_preserved() {
    if bash tools/build-windows-bundle.sh >build.log 2>&1; then
        echo "FAIL: published invalid Windows bundle" >&2
        exit 1
    fi
    grep -qx old dist/InkCast-Windows-Offline/previous
}
export MISSING=1
expect_preserved
export MISSING=0
rootfs() {
    printf '{"config_version":%s}\n' "$1" >opt/inkcast/runtime-version.json
    tar -czf "$cache/inkcast-wsl-rootfs.tar.gz" ./opt/inkcast/runtime-version.json
}
# A pre-v2 cache can be a valid archive with no version file.
tar -czf "$cache/inkcast-wsl-rootfs.tar.gz" ./opt/inkcast
expect_preserved
rootfs 1
expect_preserved
rootfs 2
truncate -s -4 "$cache/inkcast-wsl-rootfs.tar.gz"
expect_preserved
rootfs 2
: >"$cache/adb.exe"
expect_preserved
echo adb >"$cache/adb.exe"
cp deploy/windows/uninstall.ps1 original
echo no-bom >deploy/windows/uninstall.ps1
expect_preserved
cp original deploy/windows/uninstall.ps1
bash tools/build-windows-bundle.sh >build.log
test ! -e dist/InkCast-Windows-Offline/previous
cmp dist/InkCast-Windows-Offline/InkCast-Windows.exe dist/inkcast-server-windows.exe
cmp dist/InkCast-Windows-Offline/runtime/uninstall-elevated.ps1 deploy/windows/uninstall-elevated.ps1
test -z "$(find dist -name '*.staging.*' -print -quit)"
echo WINDOWS_BUNDLE_ATOMIC_OK
