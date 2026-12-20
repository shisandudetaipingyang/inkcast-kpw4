#!/usr/bin/env bash
# Assemble the 100% self-contained Windows zero-config offline bundle ready for cloud drive upload:
#   dist/InkCast-Windows-Offline/
#     InkCast-Windows.exe
#     卸载并还原环境.bat
#     使用说明.txt
#     runtime/
#       adb.exe, AdbWinApi.dll, AdbWinUsbApi.dll
#       ADBKeyboard.apk
#       fanqie.apk (optional, otherwise downloaded from the official site on first deployment)
#       bzImage-wsl2-binderfs
#       inkcast-wsl-rootfs.tar.gz   (Alpine + static runc + pre-baked Redroid 12 + libhoudini OCI bundle)
#       setup-elevated.ps1, uninstall-elevated.ps1, uninstall.ps1
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CACHE="$ROOT/.prebuild-cache/win-bundle"
FINAL="$ROOT/dist/InkCast-Windows-Offline"
REDROID_IMAGE="${REDROID_IMAGE:-inkcast-redroid:12.0.0-houdini}"
RUNTIME_CONFIG_VERSION=2
SKIP_KERNEL=0

for arg in "$@"; do
    case "$arg" in
        --skip-kernel) SKIP_KERNEL=1 ;;
    esac
done

mkdir -p "$CACHE" "$ROOT/dist"
exec 9>"$CACHE/bundle.lock"
flock -n 9 || { echo "ERR: another Windows bundle build is running" >&2; exit 1; }
OUT="$(mktemp -d "$ROOT/dist/.InkCast-Windows-Offline.staging.XXXXXXXX")"
RT="$OUT/runtime"
CID=""
cleanup_inkcast_bundle() {
    if [ -n "$CID" ]; then
        docker rm -f "$CID" >/dev/null 2>&1 || true
    fi
    # After publication this path holds the previous bundle.
    if [ -d "$OUT" ]; then
        rm -r -- "$OUT" || echo "WARN: leftover staging directory $OUT" >&2
    fi
}
trap cleanup_inkcast_bundle EXIT
mkdir "$RT"

if [ ! -f "$ROOT/deploy/apks/ADBKeyboard.apk" ]; then
    echo "ERR: missing deploy/apks/ADBKeyboard.apk" >&2
    echo "     Provide the verified APK and record its SHA-256 before building the bundle." >&2
    exit 1
fi
FANQIE_APK="${FANQIE_APK:-$ROOT/deploy/apks/fanqie.apk}"
if [ -s "$FANQIE_APK" ]; then
    echo "  Bundling Fanqie APK from $FANQIE_APK"
else
    echo "  Fanqie APK not bundled; the target will download it from the official site during first deployment."
    FANQIE_APK=""
fi

echo "=== [1/5] Ensuring Fresh Linux + Windows Binaries ==="
bash "$ROOT/tools/prebuild.sh" --skip-android --require-windows
cp -f "$ROOT/dist/inkcast-server-windows.exe" "$OUT/InkCast-Windows.exe"
cp -f "$ROOT/deploy/windows/setup-elevated.ps1" "$RT/setup-elevated.ps1"
cp -f "$ROOT/deploy/windows/uninstall-elevated.ps1" "$RT/uninstall-elevated.ps1"
cp -f "$ROOT/deploy/windows/uninstall.ps1" "$RT/uninstall.ps1"
cp -f "$ROOT/deploy/windows/卸载并还原环境.bat" "$OUT/卸载并还原环境.bat"
cp -f "$ROOT/deploy/windows/使用说明.txt" "$OUT/使用说明.txt"
cp -f "$ROOT/deploy/apks/ADBKeyboard.apk" "$RT/ADBKeyboard.apk"
if [ -n "$FANQIE_APK" ]; then
    cp -f "$FANQIE_APK" "$RT/fanqie.apk"
else
    rm -f "$RT/fanqie.apk"
fi

echo "=== [2/5] Staging Windows ADB Platform-Tools ==="
if [ ! -f "$CACHE/adb.exe" ] || [ ! -f "$CACHE/AdbWinApi.dll" ] || [ ! -f "$CACHE/AdbWinUsbApi.dll" ]; then
    PT_ZIP="$CACHE/platform-tools-windows.zip"
    if [ ! -s "$PT_ZIP" ]; then
        echo "  Downloading official Google Android Platform-Tools for Windows..."
        curl -fL --retry 3 --connect-timeout 20 \
            -o "$PT_ZIP" \
            "https://dl.google.com/android/repository/platform-tools-latest-windows.zip"
    fi
    unzip -oj "$PT_ZIP" \
        "platform-tools/adb.exe" \
        "platform-tools/AdbWinApi.dll" \
        "platform-tools/AdbWinUsbApi.dll" \
        -d "$CACHE" >/dev/null
fi
cp -f "$CACHE/adb.exe" "$CACHE/AdbWinApi.dll" "$CACHE/AdbWinUsbApi.dll" "$RT/"
ls -lh "$RT/adb.exe" "$RT/AdbWinApi.dll" "$RT/AdbWinUsbApi.dll"

echo "=== [3/5] Building Minimal Alpine WSL2 + Static runc + Redroid 12 OCI Rootfs ==="
ROOTFS_TAR="$CACHE/inkcast-wsl-rootfs.tar.gz"
ROOTFS_FP_FILE="$CACHE/inkcast-wsl-rootfs.sha256"
IMAGE_ID="$(docker image inspect --format '{{.Id}}' "$REDROID_IMAGE" 2>/dev/null || true)"
SCRIPT_HASH="$(sha256sum "${BASH_SOURCE[0]}" | awk '{print $1}')"
ROOTFS_FP="$(printf '%s|%s|v%s\n' "${IMAGE_ID:-missing}" "$SCRIPT_HASH" "$RUNTIME_CONFIG_VERSION" | sha256sum | awk '{print $1}')"
NEED_ROOTFS_BUILD=0
if [ ! -s "$ROOTFS_TAR" ]; then
    NEED_ROOTFS_BUILD=1
elif [ -n "$IMAGE_ID" ] && [ "$(cat "$ROOTFS_FP_FILE" 2>/dev/null || true)" != "$ROOTFS_FP" ]; then
    echo "  Rootfs cache fingerprint changed (image/script/config_version); rebuilding inkcast-wsl-rootfs.tar.gz..."
    NEED_ROOTFS_BUILD=1
fi
if [ "$NEED_ROOTFS_BUILD" -eq 1 ]; then
    if [ -z "$IMAGE_ID" ]; then
        echo "ERR: Docker image $REDROID_IMAGE not found locally" >&2
        exit 1
    fi

    STAGE="$CACHE/wsl-stage"
    rm -rf "$STAGE"
    mkdir -p "$STAGE"

    echo "  Building minimal Alpine + runc + socat + Redroid OCI bundle inside clean Docker container..."
    # Use Alpine 3.20 container so runc + socat + busybox are 100% native musl (zero glibc mismatch!)
    docker run --rm \
        -v "$CACHE:/out" \
        alpine:3.20 /bin/sh -euxc '
            apk add --no-cache runc socat tar gzip ca-certificates >/dev/null
            mkdir -p /wslroot/opt/inkcast/bundle/rootfs /wslroot/opt/inkcast/data /wslroot/etc /wslroot/run /wslroot/dev /wslroot/proc /wslroot/sys /wslroot/tmp /wslroot/usr/local/bin
            # Copy Alpine base OS (including musl-native runc & socat) into /wslroot (~18MB)
            for d in bin etc lib sbin usr; do
                cp -a "/$d" "/wslroot/$d"
            done
            mkdir -p /wslroot/var/log /wslroot/root

            cat > /wslroot/etc/wsl.conf << "EOF"
[user]
default=root
[boot]
systemd=false
[interop]
enabled=true
appendWindowsPath=false
EOF

            cat > /wslroot/opt/inkcast/bundle/config.json << "EOF"
{
  "ociVersion": "1.0.2-dev",
  "process": {
    "terminal": false,
    "user": { "uid": 0, "gid": 0 },
    "args": [
      "/init",
      "qemu=1",
      "androidboot.hardware=redroid",
      "androidboot.redroid_width=1072",
      "androidboot.redroid_height=1448",
      "androidboot.redroid_dpi=300",
      "androidboot.redroid_fps=12",
      "androidboot.redroid_gpu_mode=guest",
      "androidboot.redroid_net_ndns=2",
      "androidboot.redroid_net_dns1=223.5.5.5",
      "androidboot.redroid_net_dns2=119.29.29.29",
      "persist.sys.timezone=Asia/Shanghai",
      "persist.logd.size=128K",
      "dalvik.vm.heapstartsize=16m",
      "dalvik.vm.heapgrowthlimit=192m",
      "dalvik.vm.heapsize=384m",
      "dalvik.vm.heaptargetutilization=0.75",
      "ro.surface_flinger.max_frame_buffer_acquired_buffers=2",
      "ro.product.cpu.abilist=x86_64,arm64-v8a,x86,armeabi-v7a,armeabi",
      "ro.product.cpu.abilist64=x86_64,arm64-v8a",
      "ro.product.cpu.abilist32=x86,armeabi-v7a,armeabi",
      "ro.dalvik.vm.isa.arm=x86",
      "ro.dalvik.vm.isa.arm64=x86_64",
      "ro.enable.native.bridge.exec=1",
      "ro.enable.native.bridge.exec64=1",
      "ro.dalvik.vm.native.bridge=libhoudini.so"
    ],
    "env": [
      "PATH=/product/bin:/apex/com.android.runtime/bin:/apex/com.android.art/bin:/system_ext/bin:/system/bin:/system/xbin:/odm/bin:/vendor/bin:/vendor/xbin"
    ],
    "cwd": "/",
    "capabilities": {
      "bounding": [
        "CAP_CHOWN","CAP_DAC_OVERRIDE","CAP_DAC_READ_SEARCH","CAP_FOWNER","CAP_FSETID",
        "CAP_KILL","CAP_SETGID","CAP_SETUID","CAP_SETPCAP","CAP_LINUX_IMMUTABLE",
        "CAP_NET_BIND_SERVICE","CAP_NET_BROADCAST","CAP_NET_ADMIN","CAP_NET_RAW",
        "CAP_IPC_LOCK","CAP_IPC_OWNER","CAP_SYS_MODULE","CAP_SYS_RAWIO","CAP_SYS_CHROOT",
        "CAP_SYS_PTRACE","CAP_SYS_PACCT","CAP_SYS_ADMIN","CAP_SYS_BOOT","CAP_SYS_NICE",
        "CAP_SYS_RESOURCE","CAP_SYS_TIME","CAP_SYS_TTY_CONFIG","CAP_MKNOD","CAP_LEASE",
        "CAP_AUDIT_WRITE","CAP_AUDIT_CONTROL","CAP_SETFCAP","CAP_MAC_OVERRIDE",
        "CAP_MAC_ADMIN","CAP_SYSLOG","CAP_WAKE_ALARM","CAP_BLOCK_SUSPEND","CAP_AUDIT_READ"
      ],
      "effective": [
        "CAP_CHOWN","CAP_DAC_OVERRIDE","CAP_DAC_READ_SEARCH","CAP_FOWNER","CAP_FSETID",
        "CAP_KILL","CAP_SETGID","CAP_SETUID","CAP_SETPCAP","CAP_LINUX_IMMUTABLE",
        "CAP_NET_BIND_SERVICE","CAP_NET_BROADCAST","CAP_NET_ADMIN","CAP_NET_RAW",
        "CAP_IPC_LOCK","CAP_IPC_OWNER","CAP_SYS_MODULE","CAP_SYS_RAWIO","CAP_SYS_CHROOT",
        "CAP_SYS_PTRACE","CAP_SYS_PACCT","CAP_SYS_ADMIN","CAP_SYS_BOOT","CAP_SYS_NICE",
        "CAP_SYS_RESOURCE","CAP_SYS_TIME","CAP_SYS_TTY_CONFIG","CAP_MKNOD","CAP_LEASE",
        "CAP_AUDIT_WRITE","CAP_AUDIT_CONTROL","CAP_SETFCAP","CAP_MAC_OVERRIDE",
        "CAP_MAC_ADMIN","CAP_SYSLOG","CAP_WAKE_ALARM","CAP_BLOCK_SUSPEND","CAP_AUDIT_READ"
      ],
      "inheritable": [
        "CAP_CHOWN","CAP_DAC_OVERRIDE","CAP_DAC_READ_SEARCH","CAP_FOWNER","CAP_FSETID",
        "CAP_KILL","CAP_SETGID","CAP_SETUID","CAP_SETPCAP","CAP_LINUX_IMMUTABLE",
        "CAP_NET_BIND_SERVICE","CAP_NET_BROADCAST","CAP_NET_ADMIN","CAP_NET_RAW",
        "CAP_IPC_LOCK","CAP_IPC_OWNER","CAP_SYS_MODULE","CAP_SYS_RAWIO","CAP_SYS_CHROOT",
        "CAP_SYS_PTRACE","CAP_SYS_PACCT","CAP_SYS_ADMIN","CAP_SYS_BOOT","CAP_SYS_NICE",
        "CAP_SYS_RESOURCE","CAP_SYS_TIME","CAP_SYS_TTY_CONFIG","CAP_MKNOD","CAP_LEASE",
        "CAP_AUDIT_WRITE","CAP_AUDIT_CONTROL","CAP_SETFCAP","CAP_MAC_OVERRIDE",
        "CAP_MAC_ADMIN","CAP_SYSLOG","CAP_WAKE_ALARM","CAP_BLOCK_SUSPEND","CAP_AUDIT_READ"
      ],
      "permitted": [
        "CAP_CHOWN","CAP_DAC_OVERRIDE","CAP_DAC_READ_SEARCH","CAP_FOWNER","CAP_FSETID",
        "CAP_KILL","CAP_SETGID","CAP_SETUID","CAP_SETPCAP","CAP_LINUX_IMMUTABLE",
        "CAP_NET_BIND_SERVICE","CAP_NET_BROADCAST","CAP_NET_ADMIN","CAP_NET_RAW",
        "CAP_IPC_LOCK","CAP_IPC_OWNER","CAP_SYS_MODULE","CAP_SYS_RAWIO","CAP_SYS_CHROOT",
        "CAP_SYS_PTRACE","CAP_SYS_PACCT","CAP_SYS_ADMIN","CAP_SYS_BOOT","CAP_SYS_NICE",
        "CAP_SYS_RESOURCE","CAP_SYS_TIME","CAP_SYS_TTY_CONFIG","CAP_MKNOD","CAP_LEASE",
        "CAP_AUDIT_WRITE","CAP_AUDIT_CONTROL","CAP_SETFCAP","CAP_MAC_OVERRIDE",
        "CAP_MAC_ADMIN","CAP_SYSLOG","CAP_WAKE_ALARM","CAP_BLOCK_SUSPEND","CAP_AUDIT_READ"
      ]
    },
    "rlimits": [{ "type": "RLIMIT_NOFILE", "hard": 65536, "soft": 65536 }],
    "noNewPrivileges": false
  },
  "root": { "path": "rootfs", "readonly": false },
  "hostname": "inkcast-redroid",
  "mounts": [
    { "destination": "/proc", "type": "proc", "source": "proc" },
    { "destination": "/dev", "type": "tmpfs", "source": "tmpfs", "options": ["nosuid","strictatime","mode=755","size=65536k"] },
    { "destination": "/dev/pts", "type": "devpts", "source": "devpts", "options": ["nosuid","noexec","newinstance","ptmxmode=0666","mode=0620"] },
    { "destination": "/dev/shm", "type": "tmpfs", "source": "shm", "options": ["nosuid","noexec","nodev","mode=1777","size=131072k"] },
    { "destination": "/sys", "type": "sysfs", "source": "sysfs", "options": ["nosuid","noexec","nodev","rw"] },
    { "destination": "/dev/binderfs", "type": "bind", "source": "/dev/binderfs", "options": ["rbind","rw"] },
    { "destination": "/data", "type": "bind", "source": "/opt/inkcast/data", "options": ["rbind","rw"] }
  ],
  "linux": {
    "resources": {
      "devices": [{ "allow": true, "access": "rwm" }]
    },
    "namespaces": [
      { "type": "pid" },
      { "type": "ipc" },
      { "type": "uts" },
      { "type": "mount" }
    ]
  }
}
EOF

            cat > /wslroot/opt/inkcast/start-redroid.sh << "EOF"
#!/bin/sh
set -eu
mkdir -p /dev/binderfs /opt/inkcast/data /run
if ! mountpoint -q /dev/binderfs 2>/dev/null; then
    mount -t binder binder /dev/binderfs
fi
# Ensure binder nodes exist for Redroid Android 12
for dev in binder hwbinder vndbinder; do
    if [ -e "/dev/binderfs/$dev" ] && [ ! -e "/dev/$dev" ]; then
        ln -sf "/dev/binderfs/$dev" "/dev/$dev" || true
    fi
done

if runc state inkcast-redroid 2>/dev/null | grep -q "\"status\": *\"running\""; then
    :
else
    runc delete -f inkcast-redroid >/dev/null 2>&1 || true
    cd /opt/inkcast/bundle
    runc run -d --pid-file /run/redroid.pid inkcast-redroid >/var/log/redroid-start.log 2>&1
fi

# Forward 127.0.0.1:5550 -> 127.0.0.1:5555 so Windows ADB works on both 5550 and 5555
if ! pgrep -f "socat.*TCP-LISTEN:5550" >/dev/null 2>&1; then
    nohup socat TCP-LISTEN:5550,bind=127.0.0.1,fork,reuseaddr TCP:127.0.0.1:5555 >/dev/null 2>&1 </dev/null &
fi
echo "INKCAST_WSL_REDROID_RUNNING"
EOF
            chmod 0755 /wslroot/opt/inkcast/start-redroid.sh

            cat > /wslroot/opt/inkcast/stop-redroid.sh << "EOF"
#!/bin/sh
pkill -f "socat.*TCP-LISTEN:5550" >/dev/null 2>&1 || true
runc kill inkcast-redroid SIGTERM >/dev/null 2>&1 || true
sleep 1
runc delete -f inkcast-redroid >/dev/null 2>&1 || true
EOF
            chmod 0755 /wslroot/opt/inkcast/stop-redroid.sh

            cat > /wslroot/opt/inkcast/runtime-version.json << "EOF"
{"config_version":2}
EOF
            chmod 0644 /wslroot/opt/inkcast/runtime-version.json

            tar -C /wslroot -cf /out/wsl-base.tar .
        '

    echo "  Exporting Redroid 12 + libhoudini rootfs from local Docker image ($REDROID_IMAGE)..."
    CID="$(docker create "$REDROID_IMAGE" /init)"
    docker export "$CID" -o "$CACHE/redroid-fs.tar"
    docker rm -f "$CID" >/dev/null 2>&1 || true
    CID=""

    echo "  Merging Alpine WSL2 base + Redroid OCI bundle into compressed inkcast-wsl-rootfs.tar.gz..."
    docker run --rm -v "$CACHE:/out" alpine:3.20 /bin/sh -euxc '
        apk add --no-cache tar pigz >/dev/null
        mkdir -p /merge
        tar -C /merge -xf /out/wsl-base.tar
        mkdir -p /merge/opt/inkcast/bundle/rootfs
        tar -C /merge/opt/inkcast/bundle/rootfs -xf /out/redroid-fs.tar
        # Ensure persistent /data mount point exists empty inside rootfs
        mkdir -p /merge/opt/inkcast/bundle/rootfs/data /merge/opt/inkcast/bundle/rootfs/dev/binderfs
        tar -C /merge -cf - . | pigz -1 > /out/inkcast-wsl-rootfs.tar.gz.tmp
        mv -f /out/inkcast-wsl-rootfs.tar.gz.tmp /out/inkcast-wsl-rootfs.tar.gz
        rm -f /out/wsl-base.tar /out/redroid-fs.tar
    '
    printf "%s\n" "$ROOTFS_FP" > "$ROOTFS_FP_FILE"
fi
cp -f "$ROOTFS_TAR" "$RT/inkcast-wsl-rootfs.tar.gz"
ls -lh "$RT/inkcast-wsl-rootfs.tar.gz"

echo "=== [4/5] Building WSL2 BinderFS Kernel (bzImage-wsl2-binderfs) ==="
KERNEL_BIN="$CACHE/bzImage-wsl2-binderfs"
if [ "$SKIP_KERNEL" -eq 0 ] && [ ! -s "$KERNEL_BIN" ]; then
    WSLCFG="$CACHE/config-wsl-6.6"
    if [ ! -s "$WSLCFG" ]; then
        curl -fLs --retry 3 --max-time 20 \
            "https://raw.githubusercontent.com/microsoft/WSL2-Linux-Kernel/linux-msft-wsl-6.6.y/arch/x86/configs/config-wsl" \
            -o "$WSLCFG"
    fi
    echo "  Fetching Linux 6.8 kernel source via cn.archive.ubuntu.com and compiling bzImage on $(nproc) cores..."
    docker run --rm \
        -v "$CACHE:/out" \
        ubuntu:24.04 /bin/bash -euxc '
            export DEBIAN_FRONTEND=noninteractive
            sed -i "s|http://archive.ubuntu.com/ubuntu|http://cn.archive.ubuntu.com/ubuntu|g; s|http://security.ubuntu.com/ubuntu|http://cn.archive.ubuntu.com/ubuntu|g" /etc/apt/sources.list.d/ubuntu.sources 2>/dev/null || true
            apt-get update -qq
            apt-get install -y -qq --no-install-recommends \
                build-essential flex bison libssl-dev libelf-dev bc cpio kmod python3 linux-source-6.8.0 >/dev/null
            mkdir -p /work && cd /work
            tar -xjf /usr/src/linux-source-6.8.0.tar.bz2
            cd linux-source-6.8.0
            cp /out/config-wsl-6.6 .config
            # Enable built-in Android BinderFS + Hyper-V/9P/VirtIO WSL2 essentials
            scripts/config --enable ANDROID_BINDER_IPC
            scripts/config --enable ANDROID_BINDERFS
            scripts/config --set-str ANDROID_BINDER_DEVICES "binder,hwbinder,vndbinder"
            scripts/config --enable HYPERV
            scripts/config --enable HYPERV_STORAGE
            scripts/config --enable HYPERV_NET
            scripts/config --enable HYPERV_UTILS
            scripts/config --enable HYPERV_VSOCKETS
            scripts/config --enable VSOCKETS
            scripts/config --enable NET_9P
            scripts/config --enable NET_9P_FD
            scripts/config --enable NET_9P_VIRTIO
            scripts/config --enable 9P_FS
            scripts/config --enable VIRTIO_FS
            scripts/config --enable EXT4_FS
            scripts/config --enable OVERLAY_FS
            scripts/config --enable MEMFD_CREATE
            scripts/config --disable DEBUG_INFO_BTF
            scripts/config --disable SYSTEM_TRUSTED_KEYS
            scripts/config --disable SYSTEM_REVOCATION_KEYS
            scripts/config --set-str SYSTEM_TRUSTED_KEYS ""
            scripts/config --set-str SYSTEM_REVOCATION_KEYS ""
            scripts/config --disable WERROR
            yes "" | make oldconfig >/dev/null
            make -j"$(nproc)" KCFLAGS="-Wno-error" bzImage
            cp -f arch/x86/boot/bzImage /out/bzImage-wsl2-binderfs
        '
fi
if [ -s "$KERNEL_BIN" ]; then
    cp -f "$KERNEL_BIN" "$RT/bzImage-wsl2-binderfs"
    ls -lh "$RT/bzImage-wsl2-binderfs"
else
    echo "  WARN: bzImage-wsl2-binderfs skipped (--skip-kernel)"
fi

echo "=== [5/5] Verify and publish the Windows bundle ==="
python3 "$ROOT/tools/verify-windows-bundle.py" "$OUT" "$FINAL" "$SKIP_KERNEL"
echo "INKCAST_WINDOWS_BUNDLE_OK dir=$FINAL"
