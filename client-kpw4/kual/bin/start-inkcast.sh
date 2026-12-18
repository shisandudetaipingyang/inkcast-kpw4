#!/bin/sh
# KUAL launcher for InkCast on Kindle Paperwhite 4 (Linux 4.1.15-lab126).
# Guarantees 0 open handles on /mnt/us (copies binaries to /var/tmp and cd /),
# preserves power button & USB export, and restores Kindle UI reliably on any exit.
set -u

HERE=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
CONF="$HERE/inkcast.conf"
RUN_DIR="/var/tmp/inkcast-run"
SNAP_DIR="/var/local/inkcast"

HOST=""
ALT_HOST=""
PORT="8766"
TOKEN_HEX=""
if [ -f "$CONF" ]; then
    # shellcheck disable=SC1090
    . "$CONF"
fi

mkdir -p "$RUN_DIR"
mkdir -p "$SNAP_DIR" 2>/dev/null || SNAP_DIR="/var/tmp/inkcast-snap"
mkdir -p "$SNAP_DIR"

if [ "${1:-}" = "--probe" ]; then
    cp -f "$HERE/bin/kpw4-probe-arm" "$RUN_DIR/kpw4-probe"
    chmod 755 "$RUN_DIR/kpw4-probe"
    cd / || exit 1
    "$RUN_DIR/kpw4-probe" > "$SNAP_DIR/probe_report.json" 2>&1
    rc=$?
    cp -f "$SNAP_DIR/probe_report.json" "$HERE/probe_report.json" 2>/dev/null || true
    exit $rc
fi

if [ -z "$TOKEN_HEX" ]; then
    echo "inkcast: TOKEN_HEX missing in $CONF" >&2
    exit 2
fi

cp -f "$HERE/bin/inkcast-kpw4-arm" "$RUN_DIR/inkcast-kpw4"
chmod 755 "$RUN_DIR/inkcast-kpw4"

# Detach CWD from /mnt/us immediately so USB mass-storage export is never locked
cd / || exit 1

RESTORED=0
restore_kindle() {
    if [ "$RESTORED" -eq 0 ]; then
        RESTORED=1
        killall -CONT awesome cvm 2>/dev/null || true
        lipc-set-prop com.lab126.powerd preventScreenSaver 0 2>/dev/null || true
        sleep 0.3
        lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home 2>/dev/null || true
    fi
}
trap restore_kindle EXIT INT TERM HUP

sleep 1
# Ensure Kindle Wi-Fi is awake and has an IPv4 address (especially after wake from sleep)
lipc-set-prop com.lab126.cmd wirelessEnable 1 2>/dev/null || true
lipc-set-prop com.lab126.powerd preventScreenSaver 1 2>/dev/null || true
for _w in 1 2 3 4 5 6; do
    if ip -4 addr show wlan0 2>/dev/null | grep -q 'inet '; then
        break
    fi
    sleep 0.5
done
killall -STOP awesome cvm 2>/dev/null || true

ARGS="--token-hex $TOKEN_HEX --port $PORT --snapshot $SNAP_DIR/last_frame.rle"
if [ -n "$HOST" ]; then
    ARGS="$ARGS --host $HOST"
fi
if [ -n "$ALT_HOST" ]; then
    ARGS="$ARGS --alt-host $ALT_HOST"
fi
if [ "${1:-}" = "--discover" ] || [ -z "$HOST" ]; then
    ARGS="$ARGS --discover"
fi

# shellcheck disable=SC2086
"$RUN_DIR/inkcast-kpw4" $ARGS > "$RUN_DIR/inkcast.log" 2>&1
rc=$?
restore_kindle
cp -f "$RUN_DIR/inkcast.log" "$HERE/last_run.log" 2>/dev/null || true
exit $rc
