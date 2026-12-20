#!/usr/bin/env bash
# Host prerequisite detection and Ubuntu Redroid setup.

cmd_host_setup() {
    if [ "$(id -u)" -ne 0 ]; then
        echo "Please run as root: sudo bash $ROOT/deploy/setup-host.sh" >&2
        exit 1
    fi

    local target_user="${SUDO_USER:-}"

    echo "[1/4] Installing docker, compose, adb, JDK 21, android.jar, and dx..."
    apt-get update
    DEBIAN_FRONTEND=noninteractive apt-get install -y \
        docker.io \
        docker-compose-v2 \
        adb \
        python3 \
        openjdk-21-jdk-headless \
        android-sdk-platform-23 \
        dalvik-exchange

    echo "[2/4] Loading Android binder / binderfs & veth kernel modules + sysctl..."
    modprobe binder_linux devices="binder,hwbinder,vndbinder"
    modprobe ashmem_linux 2>/dev/null || true
    modprobe veth 2>/dev/null || true
    sysctl -w kernel.modprobe=/sbin/modprobe >/dev/null 2>&1 || true
    sysctl -w net.ipv4.ip_forward=1 >/dev/null 2>&1 || true

    cat >/etc/modprobe.d/redroid.conf <<'EOF'
options binder_linux devices="binder,hwbinder,vndbinder"
EOF
    cat >/etc/modules-load.d/redroid.conf <<'EOF'
binder_linux
veth
EOF
    cat >/etc/sysctl.d/99-inkcast-redroid.conf <<'EOF'
net.ipv4.ip_forward = 1
kernel.modprobe = /sbin/modprobe
EOF

    if grep -qw binder /proc/filesystems; then
        echo "  binderfs registered in /proc/filesystems (OK)"
    elif [ -e /dev/binder ]; then
        ls -l /dev/binder /dev/hwbinder /dev/vndbinder
    else
        echo "ERR: neither binderfs nor /dev/binder is available after modprobe binder_linux" >&2
        exit 2
    fi

    echo "[3/4] Enabling Docker daemon..."
    systemctl enable --now docker

    if [ -n "$target_user" ] && id "$target_user" >/dev/null 2>&1; then
        echo "[4/4] Adding user '$target_user' to docker group..."
        usermod -aG docker "$target_user"
    fi

    echo "================================================================"
    echo "  HOST_SETUP_OK"
    echo "  Docker + ADB + JDK + binder_linux 已就绪！"
    echo "  接下来请回到对话或运行: bash deploy/redroid.sh up"
    echo "================================================================"
}

_invoke_host_setup() {
    local reasons="$1"
    local missing_sudo_rc="$2"
    echo "[0/7] Installing missing Redroid host prerequisites: ${reasons}"
    if [ "$(id -u)" -eq 0 ]; then
        bash "$ROOT/deploy/setup-host.sh"
    elif command -v sudo >/dev/null 2>&1; then
        sudo -E bash "$ROOT/deploy/setup-host.sh"
    else
        echo "ERR: Redroid host prerequisites are missing (${reasons}), and sudo is unavailable." >&2
        echo "     Run: sudo bash $ROOT/deploy/setup-host.sh" >&2
        exit "$missing_sudo_rc"
    fi
}

_check_base_prereqs() {
    local -n out_reasons=$1
    local check_daemon="$2"
    local cmd
    for cmd in docker adb; do
        if ! command -v "$cmd" >/dev/null 2>&1; then
            out_reasons+=("$cmd")
        fi
    done
    if [ "$check_daemon" -eq 1 ] && [ "${#out_reasons[@]}" -eq 0 ]; then
        if ! docker info >/dev/null 2>&1; then
            if command -v sg >/dev/null 2>&1 && sg docker -c 'docker info >/dev/null 2>&1' 2>/dev/null; then
                :
            else
                out_reasons+=("docker-daemon")
            fi
        fi
    fi
    if ! grep -qw binder /proc/filesystems 2>/dev/null && \
       [ ! -e /dev/binder ] && [ ! -d /dev/binderfs ]; then
        out_reasons+=("binderfs")
    fi
}

_check_android_build_prereqs() {
    local -n out_reasons=$1
    if ! command -v javac >/dev/null 2>&1; then
        out_reasons+=("javac")
    fi
    if ! command -v d8 >/dev/null 2>&1 && ! command -v dx >/dev/null 2>&1 && \
       [ ! -x /usr/lib/android-sdk/build-tools/debian/dx ]; then
        out_reasons+=("dalvik-exchange")
    fi
    local jar_ok=0
    if [ -n "${ANDROID_JAR:-}" ] && [ -f "$ANDROID_JAR" ]; then
        jar_ok=1
    elif find /usr/lib/android-sdk/platforms -maxdepth 2 -name android.jar -type f -print -quit 2>/dev/null | grep -q .; then
        jar_ok=1
    fi
    if [ "$jar_ok" -eq 0 ]; then
        out_reasons+=("android.jar")
    fi
}

# Preserve exact legacy exit-code contracts under INKCAST_SKIP_HOST_SETUP=1:
#   one-click:       missing docker/adb/docker-daemon/binder -> exit 2;
#                    only missing javac/dx/android.jar       -> exit 1.
#   start-redroid-sim: missing any prerequisite              -> exit 1.
ensure_host_prereqs() {
    local compat_mode="${1:-one-click}"
    local skip_host_setup="${2:-0}"

    local base_missing=()
    local build_missing=()
    if [ "$compat_mode" = "one-click" ]; then
        _check_base_prereqs base_missing 1
    else
        _check_base_prereqs base_missing 0
    fi
    _check_android_build_prereqs build_missing

    if [ "${#base_missing[@]}" -gt 0 ] || [ "${#build_missing[@]}" -gt 0 ]; then
        local all_missing=("${base_missing[@]}" "${build_missing[@]}")
        if [ "$skip_host_setup" = "1" ]; then
            if [ "$compat_mode" = "one-click" ] && [ "${#base_missing[@]}" -gt 0 ]; then
                echo "ERR: Redroid host prerequisites are missing (${base_missing[*]}). Run: sudo bash $ROOT/deploy/setup-host.sh" >&2
                exit 2
            fi
            echo "ERR: Redroid host prerequisites are missing (${all_missing[*]})." >&2
            echo "     Run: sudo bash $ROOT/deploy/setup-host.sh" >&2
            exit 1
        fi
        local no_sudo_rc=1
        if [ "$compat_mode" = "one-click" ] && [ "${#base_missing[@]}" -gt 0 ]; then
            no_sudo_rc=2
        fi
        _invoke_host_setup "${all_missing[*]}" "$no_sudo_rc"
    fi

    local cmd
    for cmd in docker adb javac; do
        command -v "$cmd" >/dev/null 2>&1 || {
            echo "ERR: '$cmd' not found after host setup" >&2
            exit 1
        }
    done

    if ! grep -qw binder /proc/filesystems 2>/dev/null && \
       [ ! -e /dev/binder ] && [ ! -d /dev/binderfs ]; then
        echo "ERR: binderfs / /dev/binder not available. Run: sudo modprobe binder_linux devices=\"binder,hwbinder,vndbinder\"" >&2
        exit 2
    fi

    warn_if_ip_forward_disabled
}
