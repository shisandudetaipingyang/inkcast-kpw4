#!/usr/bin/env bash
# Ubuntu host prerequisite installer for Redroid Android 12 + InkcastAgent build.
# Run once with sudo: sudo bash deploy/setup-host.sh
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "Please run as root: sudo bash $0" >&2
    exit 1
fi

TARGET_USER="${SUDO_USER:-}"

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

if [ -n "$TARGET_USER" ] && id "$TARGET_USER" >/dev/null 2>&1; then
    echo "[4/4] Adding user '$TARGET_USER' to docker group..."
    usermod -aG docker "$TARGET_USER"
fi

echo "================================================================"
echo "  HOST_SETUP_OK"
echo "  Docker + ADB + JDK + binder_linux 已就绪！"
echo "  接下来请回到对话或运行: bash deploy/start-redroid-sim.sh"
echo "================================================================"
