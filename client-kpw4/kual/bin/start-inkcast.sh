#!/bin/sh
# KUAL / Scriptlet launcher for InkCast on Kindle Paperwhite 4 (Linux 4.1.15-lab126).
# Guarantees 0 open handles on /mnt/us (copies binaries to /var/tmp and cd /),
# safe key=value config parsing (never sources untrusted FAT32 /mnt/us files),
# atomic single-instance locking, and reliable Kindle UI restoration on exit.
set -u
umask 077

RUN_DIR="/var/tmp/inkcast-run"
SNAP_DIR="/var/local/inkcast"
LOCK_DIR="$RUN_DIR/start.lock"
PID_FILE="$LOCK_DIR/pid"

if [ -L "$RUN_DIR" ]; then
    echo "inkcast: refusing symlink $RUN_DIR" >&2
    exit 1
fi
mkdir -p "$RUN_DIR"
chmod 700 "$RUN_DIR" 2>/dev/null || true

is_inkcast_pid_alive() {
    p="$1"
    [ -n "$p" ] || return 1
    case "$p" in *[!0-9]*) return 1 ;; esac
    kill -0 "$p" 2>/dev/null || return 1
    if [ -r "/proc/$p/cmdline" ]; then
        tr '\0' ' ' < "/proc/$p/cmdline" 2>/dev/null | grep -qE 'start-inkcast|inkcast-kpw4' && return 0
        return 1
    fi
    return 0
}

# Self-relocate off /mnt/us so even the parent /bin/sh holds ZERO open descriptors on /mnt/us
if [ "${INKCAST_REEXEC:-0}" != "1" ]; then
    # Quick duplicate-tap guard before copying onto running binary
    if [ "${1:-}" != "--probe" ]; then
        if [ -f "$PID_FILE" ]; then
            OLD_PID=$(cat "$PID_FILE" 2>/dev/null || true)
            if is_inkcast_pid_alive "$OLD_PID"; then
                exit 0
            fi
        fi
        if pidof inkcast-kpw4 >/dev/null 2>&1; then
            exit 0
        fi
    fi

    HERE=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
    export INKCAST_HERE="$HERE"
    export INKCAST_REEXEC=1
    if [ "${1:-}" = "--probe" ]; then
        cp -f "$HERE/bin/kpw4-probe-arm" "$RUN_DIR/kpw4-probe.tmp" && mv -f "$RUN_DIR/kpw4-probe.tmp" "$RUN_DIR/kpw4-probe"
        chmod 755 "$RUN_DIR/kpw4-probe"
    else
        cp -f "$HERE/bin/inkcast-kpw4-arm" "$RUN_DIR/inkcast-kpw4.tmp" && mv -f "$RUN_DIR/inkcast-kpw4.tmp" "$RUN_DIR/inkcast-kpw4"
        chmod 755 "$RUN_DIR/inkcast-kpw4"
    fi
    if [ -f "$HERE/inkcast.conf" ]; then
        cp -f "$HERE/inkcast.conf" "$RUN_DIR/inkcast.conf.tmp" && mv -f "$RUN_DIR/inkcast.conf.tmp" "$RUN_DIR/inkcast.conf"
        chmod 600 "$RUN_DIR/inkcast.conf"
    fi
    cp -f "$0" "$RUN_DIR/start-inkcast.sh.tmp" && mv -f "$RUN_DIR/start-inkcast.sh.tmp" "$RUN_DIR/start-inkcast.sh"
    chmod 755 "$RUN_DIR/start-inkcast.sh"
    cd / || exit 1
    exec /bin/sh "$RUN_DIR/start-inkcast.sh" "$@"
fi

HERE="${INKCAST_HERE:-/mnt/us/extensions/inkcast}"
CONF="$RUN_DIR/inkcast.conf"

# Safe line-by-line key=value parser (strips CR & quotes; NEVER executes shell code from FAT32 /mnt/us)
HOST=""
ALT_HOST=""
EXTRA_HOSTS=""
PORT="8766"
TOKEN_HEX=""
if [ -f "$CONF" ] && [ ! -L "$CONF" ]; then
    while IFS= read -r raw_line || [ -n "$raw_line" ]; do
        line=$(printf '%s' "$raw_line" | tr -d '\r')
        case "$line" in
            ''|'#'*) continue ;;
            *'='*)
                k="${line%%=*}"
                v="${line#*=}"
                # Strip surrounding single or double quotes
                case "$v" in
                    \"*\") v="${v#\"}"; v="${v%\"}" ;;
                    \'*\') v="${v#\'}"; v="${v%\'}" ;;
                esac
                case "$k" in
                    HOST)        case "$v" in ''|*[!0-9.]*) ;; *) HOST="$v" ;; esac ;;
                    ALT_HOST)    case "$v" in ''|*[!0-9.]*) ;; *) ALT_HOST="$v" ;; esac ;;
                    EXTRA_HOSTS) case "$v" in ''|*[!0-9.,]*) ;; *) EXTRA_HOSTS="$v" ;; esac ;;
                    PORT)        case "$v" in ''|*[!0-9]*) ;; *) PORT="$v" ;; esac ;;
                    TOKEN_HEX)   case "$v" in ''|*[!0-9a-fA-F]*) ;; *) TOKEN_HEX="$v" ;; esac ;;
                esac
                ;;
        esac
    done < "$CONF"
fi

mkdir -p "$SNAP_DIR" 2>/dev/null || SNAP_DIR="/var/tmp/inkcast-snap"
mkdir -p "$SNAP_DIR"
chmod 700 "$SNAP_DIR" 2>/dev/null || true

if [ "${1:-}" = "--probe" ]; then
    cd / || exit 1
    "$RUN_DIR/kpw4-probe" > "$SNAP_DIR/probe_report.json" 2> "$RUN_DIR/probe.log"
    rc=$?
    cp -f "$SNAP_DIR/probe_report.json" "$HERE/probe_report.json" 2>/dev/null || true
    exit $rc
fi

if [ "${#TOKEN_HEX}" -ne 64 ]; then
    echo "inkcast: valid 64-hex TOKEN_HEX missing in $CONF" >&2
    exit 2
fi

# Detach CWD from /mnt/us immediately so USB mass-storage export is never locked
cd / || exit 1

# Atomic single-instance lock BEFORE setting restore_kindle trap (prevents double-tap from killing active session)
LOCK_HELD=0
if mkdir "$LOCK_DIR" 2>/dev/null; then
    LOCK_HELD=1
else
    OLD_PID=$(cat "$PID_FILE" 2>/dev/null || true)
    if is_inkcast_pid_alive "$OLD_PID" || pidof inkcast-kpw4 >/dev/null 2>&1; then
        exit 0
    fi
    rm -rf "$LOCK_DIR" 2>/dev/null || true
    if mkdir "$LOCK_DIR" 2>/dev/null; then
        LOCK_HELD=1
    else
        exit 0
    fi
fi
printf "%s\n" "$$" > "$PID_FILE"

RESTORED=0
restore_kindle() {
    if [ "$RESTORED" -eq 0 ]; then
        RESTORED=1
        if [ "$LOCK_HELD" -eq 1 ]; then
            rm -rf "$LOCK_DIR" 2>/dev/null || true
        fi
        killall -CONT awesome cvm 2>/dev/null || true
        lipc-set-prop com.lab126.powerd preventScreenSaver 0 2>/dev/null || true
        sleep 0.3
        lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home 2>/dev/null || true
    fi
}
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
