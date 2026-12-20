#!/usr/bin/env bash
# Official Fanqie Novel HTTPS downloader backed by deploy/config/fanqie-domains.txt.

cmd_download_fanqie() {
    local out="${1:-}"
    if [ -z "$out" ]; then
        echo "Usage: bash deploy/download-fanqie.sh /path/to/fanqie.apk" >&2
        exit 2
    fi
    command -v python3 >/dev/null 2>&1 || {
        echo "ERR: python3 is required to download the official Fanqie APK" >&2
        exit 1
    }
    local domains_file="$ROOT/deploy/config/fanqie-domains.txt"
    [ -f "$domains_file" ] || {
        echo "ERR: missing domain allowlist: $domains_file" >&2
        exit 1
    }

    python3 - "$out" "$domains_file" <<'PY'
import os
import re
import sys
import tempfile
from urllib.parse import urljoin, urlparse
from urllib.request import Request, urlopen

out = os.path.abspath(sys.argv[1])
domains_file = sys.argv[2]
home = "https://www.changdunovel.com/"

allowed = set()
with open(domains_file, "r", encoding="utf-8") as fh:
    for raw in fh:
        line = raw.strip().lower()
        if line and not line.startswith("#"):
            allowed.add(line)
if not allowed:
    raise RuntimeError("Fanqie domain allowlist is empty")

def allowed_host(host):
    host = (host or "").lower().rstrip(".")
    return any(host == domain or host.endswith("." + domain) for domain in allowed)

req = Request(home, headers={"User-Agent": "InkCast/1.0"})
with urlopen(req, timeout=30) as response:
    final_home = urlparse(response.geturl())
    if final_home.scheme != "https" or not allowed_host(final_home.hostname):
        raise RuntimeError("official Fanqie homepage redirected outside the HTTPS domain allowlist")
    html = response.read(4 * 1024 * 1024).decode("utf-8", "ignore")

matches = re.findall(r"https?://[^\"'<>\s]+?\.apk(?:\?[^\"'<>\s]*)?", html, re.I)
if not matches:
    matches = [urljoin(home, x) for x in re.findall(r"[^\"'<>\s]+?\.apk(?:\?[^\"'<>\s]*)?", html, re.I)]
# The official landing page currently exposes the Android download through this
# short redirect instead of an .apk URL in the initial HTML.
if not matches:
    matches = ["https://fqnovel.ugurl.cn/ncX3"]

apk_url = None
for candidate in matches:
    parsed = urlparse(candidate)
    if parsed.scheme == "https" and allowed_host(parsed.hostname) and (
        parsed.path.lower().endswith(".apk") or candidate == "https://fqnovel.ugurl.cn/ncX3"
    ):
        apk_url = candidate
        break
if not apk_url:
    raise RuntimeError("official Fanqie APK URL was not found or failed the HTTPS domain allowlist")

parent = os.path.dirname(out) or "."
os.makedirs(parent, mode=0o700, exist_ok=True)
fd, tmp = tempfile.mkstemp(prefix=".fanqie-", suffix=".apk", dir=parent)
os.fchmod(fd, 0o600)
try:
    with os.fdopen(fd, "wb") as dst:
        request = Request(apk_url, headers={"User-Agent": "InkCast/1.0"})
        with urlopen(request, timeout=180) as src:
            final_apk = urlparse(src.geturl())
            if final_apk.scheme != "https" or not allowed_host(final_apk.hostname) or not final_apk.path.lower().endswith(".apk"):
                raise RuntimeError("official Fanqie APK redirected outside the HTTPS domain allowlist")
            total = 0
            while True:
                chunk = src.read(1024 * 1024)
                if not chunk:
                    break
                total += len(chunk)
                if total > 512 * 1024 * 1024:
                    raise RuntimeError("official Fanqie APK exceeds the 512 MiB safety limit")
                dst.write(chunk)
    if os.path.getsize(tmp) == 0:
        raise RuntimeError("official Fanqie APK download was empty")
    os.replace(tmp, out)
    os.chmod(out, 0o600)
except Exception:
    try:
        os.unlink(tmp)
    except FileNotFoundError:
        pass
    raise
print(out)
PY
}
