#!/usr/bin/env bash
# Intel libhoudini staging and Redroid Docker container lifecycle.

cmd_houdini() {
    local base_dir="$ROOT/deploy/houdini-build"
    python3 - "$base_dir" <<'EOF'
import concurrent.futures
import hashlib
import json
import os
import subprocess
import sys
import time
import urllib.request

BASE_DIR = sys.argv[1]
ROOTFS_SYS = os.path.join(BASE_DIR, "rootfs", "system")
os.makedirs(ROOTFS_SYS, exist_ok=True)

REPOS = [
    ("rote66/vendor_intel_proprietary_houdini", "0c149b1e14d7bfd4b2af261afc6f2e80517dbd98", "prebuilts/"),
    ("rote66/redroid_libhoudini_hack", "a2194c5e294cbbfdfe87e51eb9eddb4c3621d8c3", "12.0.0/"),
]

tasks = []
for repo, sha, prefix in REPOS:
    url = f"https://api.github.com/repos/{repo}/git/trees/{sha}?recursive=1"
    req = urllib.request.Request(url, headers={"User-Agent": "inkcast-setup"})
    data = json.loads(urllib.request.urlopen(req, timeout=20).read().decode())
    assert not data.get("truncated"), f"Tree truncated for {repo}"
    for item in data["tree"]:
        if item["type"] == "blob" and item["path"].startswith(prefix):
            rel = item["path"][len(prefix):]
            dst = os.path.join(ROOTFS_SYS, rel)
            cdn_url = f"https://cdn.jsdelivr.net/gh/{repo}@{sha}/{item['path']}"
            tasks.append((cdn_url, dst, item["sha"], item["size"], rel))

def git_blob_sha1(path):
    size = os.path.getsize(path)
    h = hashlib.sha1()
    h.update(f"blob {size}\0".encode())
    with open(path, "rb") as f:
        while True:
            chunk = f.read(65536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()

remaining = []
for t in tasks:
    cdn_url, dst, expected_sha, expected_size, rel = t
    if os.path.isfile(dst) and os.path.getsize(dst) == expected_size and git_blob_sha1(dst) == expected_sha:
        continue
    remaining.append(t)

print(f"[stage-houdini] Cached: {len(tasks)-len(remaining)}/{len(tasks)}, to download: {len(remaining)}", flush=True)

def fetch_one(task):
    cdn_url, dst, expected_sha, expected_size, rel = task
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    tmp = dst + ".part"
    if os.path.exists(tmp):
        os.remove(tmp)
    for attempt in range(1, 6):
        cmd = [
            "curl", "-fL", "-sS", "--compressed",
            "--connect-timeout", "15",
            "--max-time", "120",
            "-o", tmp, cdn_url,
        ]
        r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if r.returncode == 0 and os.path.isfile(tmp) and os.path.getsize(tmp) == expected_size:
            if git_blob_sha1(tmp) == expected_sha:
                os.replace(tmp, dst)
                return rel
        if os.path.exists(tmp):
            os.remove(tmp)
        time.sleep(attempt)
    raise RuntimeError(f"Failed to download/verify {cdn_url}")

if remaining:
    with concurrent.futures.ThreadPoolExecutor(max_workers=10) as ex:
        futs = [ex.submit(fetch_one, t) for t in remaining]
        for fut in concurrent.futures.as_completed(futs):
            fut.result()

for root, dirs, files in os.walk(ROOTFS_SYS):
    for d in dirs:
        os.chmod(os.path.join(root, d), 0o755)
    for f in files:
        p = os.path.join(root, f)
        rel = os.path.relpath(p, ROOTFS_SYS)
        os.chmod(p, 0o644 if rel.startswith("etc/") else 0o755)

init_rc_component = """
on early-init
    mount binfmt_misc binfmt_misc /proc/sys/fs/binfmt_misc

on property:ro.enable.native.bridge.exec=1
    copy /system/etc/binfmt_misc/arm_exe /proc/sys/fs/binfmt_misc/register
    copy /system/etc/binfmt_misc/arm_dyn /proc/sys/fs/binfmt_misc/register

on property:ro.enable.native.bridge.exec64=1
    copy /system/etc/binfmt_misc/arm64_exe /proc/sys/fs/binfmt_misc/register
    copy /system/etc/binfmt_misc/arm64_dyn /proc/sys/fs/binfmt_misc/register

on property:sys.boot_completed=1
    exec -- /system/bin/sh -c "[ -e /proc/sys/fs/binfmt_misc/arm_exe ] || echo ':arm_exe:M::\\\\x7f\\\\x45\\\\x4c\\\\x46\\\\x01\\\\x01\\\\x01\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x02\\\\x00\\\\x28::/system/bin/houdini:P' >> /proc/sys/fs/binfmt_misc/register"
    exec -- /system/bin/sh -c "[ -e /proc/sys/fs/binfmt_misc/arm_dyn ] || echo ':arm_dyn:M::\\\\x7f\\\\x45\\\\x4c\\\\x46\\\\x01\\\\x01\\\\x01\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x03\\\\x00\\\\x28::/system/bin/houdini:P' >> /proc/sys/fs/binfmt_misc/register"
    exec -- /system/bin/sh -c "[ -e /proc/sys/fs/binfmt_misc/arm64_exe ] || echo ':arm64_exe:M::\\\\x7f\\\\x45\\\\x4c\\\\x46\\\\x02\\\\x01\\\\x01\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x02\\\\x00\\\\xb7::/system/bin/houdini64:P' >> /proc/sys/fs/binfmt_misc/register"
    exec -- /system/bin/sh -c "[ -e /proc/sys/fs/binfmt_misc/arm64_dyn ] || echo ':arm64_dyn:M::\\\\x7f\\\\x45\\\\x4c\\\\x46\\\\x02\\\\x01\\\\x01\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x00\\\\x03\\\\x00\\\\xb7::/system/bin/houdini64:P' >> /proc/sys/fs/binfmt_misc/register"
"""

houdini_rc = os.path.join(ROOTFS_SYS, "etc", "init", "houdini.rc")
os.makedirs(os.path.dirname(houdini_rc), exist_ok=True)
with open(houdini_rc, "w") as f:
    f.write(init_rc_component)
os.chmod(houdini_rc, 0o644)

hw_init_rc = os.path.join(ROOTFS_SYS, "etc", "init", "hw", "init.rc")
assert os.path.isfile(hw_init_rc), "Missing hw/init.rc"
os.chmod(hw_init_rc, 0o644)

inkcast_rc = os.path.join(ROOTFS_SYS, "etc", "init", "inkcast.rc")
with open(inkcast_rc, "w") as f:
    f.write("on early-init\n    setprop qemu.hw.mainkeys 1\n    setprop persist.logd.size 256K\n")
os.chmod(inkcast_rc, 0o644)

dockerfile = os.path.join(BASE_DIR, "Dockerfile")
with open(dockerfile, "w") as f:
    f.write("FROM redroid/redroid:12.0.0-latest\nCOPY rootfs/ /\n")

print("HOUDINI_STAGE_OK")
EOF
}

ensure_redroid_container() {
    local adb_serial="$1"
    echo "[3/7] Starting Redroid Android 12 container (1072x1448 @ 300DPI)..."
    if [ ! -f "$ROOT/deploy/houdini-build/Dockerfile" ]; then
        echo "  Houdini build context missing, staging pinned Android compatibility files first..."
        cmd_houdini
    fi
    local adb_host="${adb_serial%:*}"
    local adb_port="${adb_serial##*:}"
    if (exec 3<>"/dev/tcp/${adb_host}/${adb_port}") 2>/dev/null; then
        exec 3>&-
        echo "  Redroid port ${adb_serial} is already listening; skipping docker compose up."
    else
        run_docker compose -f "$ROOT/deploy/docker-compose.redroid.yml" up -d
    fi
}
