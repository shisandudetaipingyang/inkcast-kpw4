#!/bin/sh
# KUAL launcher for InkCast on Kindle Paperwhite 4 (Linux 4.1.15-lab126).
# Guarantees 0 open handles on /mnt/us (copies binaries to /var/tmp and cd /),
# preserves power button & USB export, and restores Kindle UI reliably on any exit.
set -u

RUN_DIR="/var/tmp/inkcast-run"
SNAP_DIR="/var/local/inkcast"
PID_FILE="$RUN_DIR/start-inkcast.pid"

mkdir -p "$RUN_DIR"

# Prevent duplicate concurrent InkCast instances (double-tap in KUAL/Scriptlets)
if [ "${1:-}" != "--probe" ] && [ "${INKCAST_REEXEC:-0}" != "1" ]; then
    if [ -f "$PID_FILE" ]; then
        OLD_PID=$(cat "$PID_FILE" 2>/dev/null || true)
        if [ -n "$OLD_PID" ] && kill -0 "$OLD_PID" 2>/dev/null; then
            exit 0
        fi
    fi
    if pidof inkcast-kpw4 >/dev/null 2>&1; then
        exit 0
    fi
fi

# Self-relocate off /mnt/us so even the parent /bin/sh holds ZERO open descriptors on /mnt/us
if [ "${INKCAST_REEXEC:-0}" != "1" ]; then
    HERE=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
    export INKCAST_HERE="$HERE"
    export INKCAST_REEXEC=1
    if [ "${1:-}" = "--probe" ]; then
        cp -f "$HERE/bin/kpw4-probe-arm" "$RUN_DIR/kpw4-probe"
        chmod 755 "$RUN_DIR/kpw4-probe"
    else
        cp -f "$HERE/bin/inkcast-kpw4-arm" "$RUN_DIR/inkcast-kpw4"
        chmod 755 "$RUN_DIR/inkcast-kpw4"
    fi
    if [ -f "$HERE/inkcast.conf" ]; then
        cp -f "$HERE/inkcast.conf" "$RUN_DIR/inkcast.conf"
        chmod 600 "$RUN_DIR/inkcast.conf"
    fi
    cp -f "$0" "$RUN_DIR/start-inkcast.sh"
    chmod 755 "$RUN_DIR/start-inkcast.sh"
    cd / || exit 1
    exec /bin/sh "$RUN_DIR/start-inkcast.sh" "$@"
fi

HERE="${INKCAST_HERE:-/mnt/us/extensions/inkcast}"
CONF="$RUN_DIR/inkcast.conf"

HOST=""
ALT_HOST=""
EXTRA_HOSTS=""
PORT="8766"
TOKEN_HEX=""
if [ -f "$CONF" ]; then
    # shellcheck disable=SC1090
    . "$CONF"
fi

mkdir -p "$SNAP_DIR" 2>/dev/null || SNAP_DIR="/var/tmp/inkcast-snap"
mkdir -p "$SNAP_DIR"

if [ "${1:-}" = "--probe" ]; then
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

# Detach CWD from /mnt/us immediately so USB mass-storage export is never locked
cd / || exit 1

RESTORED=0
restore_kindle() {
    if [ "$RESTORED" -eq 0 ]; then
        RESTORED=1
        rm -f "$PID_FILE" 2>/dev/null || true
        killall -CONT awesome cvm 2>/dev/null || true
        lipc-set-prop com.lab126.powerd preventScreenSaver 0 2>/dev/null || true
        sleep 0.3
        lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home 2>/dev/null || true
    fi
}
if [ -f "$PID_FILE" ]; then
    OLD_PID=$(cat "$PID_FILE" 2>/dev/null || true)
    if [ -n "$OLD_PID" ] && [ "$OLD_PID" != "$$" ] && kill -0 "$OLD_PID" 2>/dev/null; then
        exit 0
    fi
fi
printf "%s\n" "$$" > "$PID_FILE"
trap restore_kindle EXIT INT TERM HUP

sleep 1
# Ensure Kindle Wi-Fi (or USBNet usb0) is awake and has an IPv4 address (especially after sleep)
lipc-set-prop com.lab126.cmd wirelessEnable 1 2>/dev/null || true
lipc-set-prop com.lab126.powerd preventScreenSaver 1 2>/dev/null || true
for _w in 1 2 3 4 5 6 7 8 9 10; do
    if ip -4 addr show wlan0 2>/dev/null | grep -q 'inet ' || ip -4 addr show usb0 2>/dev/null | grep -q 'inet '; then
        break
    fi
    if [ "$_w" -eq 4 ]; then
        lipc-set-prop com.lab126.wifid cmConnect 1 2>/dev/null || true
    fi
    sleep 0.5
done
killall -STOP awesome cvm 2>/dev/null || true

DISCOVER_FLAG=""
if [ "${1:-}" = "--discover" ] || [ -z "$HOST" ]; then
    DISCOVER_FLAG="--discover"
fi

set -- --token-hex "$TOKEN_HEX" --port "$PORT" --snapshot "$SNAP_DIR/last_frame.rle"
if [ -n "$HOST" ]; then
    set -- "$@" --host "$HOST"
fi
if [ -n "$ALT_HOST" ]; then
    set -- "$@" --alt-host "$ALT_HOST"
fi
if [ -n "$EXTRA_HOSTS" ]; then
    set -- "$@" --extra-hosts "$EXTRA_HOSTS"
fi
if [ -n "$DISCOVER_FLAG" ]; then
    set -- "$@" "$DISCOVER_FLAG"
fi

"$RUN_DIR/inkcast-kpw4" "$@" > "$RUN_DIR/inkcast.log" 2>&1
rc=$?
restore_kindle
cp -f "$RUN_DIR/inkcast.log" "$HERE/last_run.log" 2>/dev/null || true
exit $rc
