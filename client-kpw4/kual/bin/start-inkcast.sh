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
    exit $?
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
        killall -CONT cvm awesome Xorg 2>/dev/null || true
        lipc-set-prop com.lab126.powerd preventScreenSaver 0 2>/dev/null || true
    fi
}
trap restore_kindle EXIT INT TERM HUP

lipc-set-prop com.lab126.powerd preventScreenSaver 1 2>/dev/null || true
killall -STOP cvm awesome Xorg 2>/dev/null || true

ARGS="--token-hex $TOKEN_HEX --port $PORT --snapshot $SNAP_DIR/last_frame.rle"
if [ -n "$HOST" ]; then
    ARGS="$ARGS --host $HOST"
fi
if [ "${1:-}" = "--discover" ] || [ -z "$HOST" ]; then
    ARGS="$ARGS --discover"
fi

# shellcheck disable=SC2086
"$RUN_DIR/inkcast-kpw4" $ARGS
rc=$?
restore_kindle
exit $rc
