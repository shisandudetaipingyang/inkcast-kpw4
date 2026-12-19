#!/usr/bin/env bash
# InkCast End-to-End Automated Verification & Security Gate Suite (WSL2)
set -euo pipefail

export PATH="$HOME/.cargo/bin:/root/.cargo/bin:$PATH"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TOK="0123456789abcdef1032547698badcfefedcba9876543210efcdab8967452301"
BAD_TOK="ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
TCP_PORT=18766
WEB_PORT=18765
SNAP="/tmp/inkcast_e2e_snap.rle"

echo "=== [1/5] Rust Server Tests & Zero-Warning Release Build ==="
cd "$ROOT/server"
RUSTFLAGS="-D warnings" cargo test --release
RUSTFLAGS="-D warnings" cargo build --release --bin inkcast_server --bin gen_golden
./target/release/gen_golden

echo "=== [2/5] KPW4 C/NEON Build, ARMv7 IDIV=0, ABI=3.2.0, Size<=1MB, Golden Parity ==="
cd "$ROOT/client-kpw4"
make clean && make all

echo "=== [3/5] KUAL & Deploy Shell Syntax Audit ==="
sh -n "$ROOT/client-kpw4/kual/bin/start-inkcast.sh"
bash -n "$ROOT/deploy/fanqie-setup.sh"
bash -n "$ROOT/deploy/start-redroid-sim.sh"
bash -n "$ROOT/deploy/setup-host.sh"
bash -n "$ROOT/deploy/stage-houdini.sh"
bash "$ROOT/tests/test_deploy_contract.sh"
echo "SHELL_SYNTAX_OK"

echo "=== [4/5] Live E2E: Rust Server <-> qemu-arm inkcast-kpw4-arm (Auth + 25 Turns + Web Input + Negative Security) ==="
rm -f "$SNAP" "$SNAP.tmp"
"$ROOT/server/target/release/inkcast_server" \
    --bind "127.0.0.1:$TCP_PORT" \
    --web-bind "127.0.0.1:$WEB_PORT" \
    --token-hex "$TOK" \
    --unsafe-dev-mock \
    >/tmp/inkcast_e2e_srv.log 2>&1 &
SRV_PID=$!
trap 'kill "$SRV_PID" 2>/dev/null || true; rm -f "$SNAP" "$SNAP.tmp"' EXIT
sleep 0.5

# 4a. Negative: wrong token MUST fail auth cleanly
if qemu-arm "$ROOT/client-kpw4/build/arm/inkcast-kpw4-arm" \
    --host 127.0.0.1 --port "$TCP_PORT" --token-hex "$BAD_TOK" --dry-run --sim-turns 1 >/dev/null 2>&1; then
    echo "FAIL: bad token was accepted!" >&2
    exit 1
fi
echo "NEG_BAD_TOKEN_REJECTED_OK"

# 4b. Negative & Positive HTTP Web Input security checks (401 unauth, 403 CSRF Origin, 200 authed Chinese)
python3 - "$WEB_PORT" "$TOK" <<'PY'
import sys, urllib.request, urllib.error

port, tok = int(sys.argv[1]), sys.argv[2]
base = f"http://127.0.0.1:{port}"

# Unauthenticated /health -> 401
try:
    urllib.request.urlopen(f"{base}/health")
    raise SystemExit("FAIL: unauth /health allowed")
except urllib.error.HTTPError as e:
    assert e.code == 401, f"expected 401 got {e.code}"

# Unauthenticated POST /api/text -> 401
req = urllib.request.Request(f"{base}/api/text", data="你好".encode(), method="POST")
try:
    urllib.request.urlopen(req)
    raise SystemExit("FAIL: unauth /api/text allowed")
except urllib.error.HTTPError as e:
    assert e.code == 401, f"expected 401 got {e.code}"

# CSRF Origin mismatch -> 403
req_csrf = urllib.request.Request(
    f"{base}/api/text",
    data="恶意注入".encode(),
    method="POST",
    headers={"Authorization": f"Bearer {tok}", "Origin": "http://evil.example"}
)
try:
    urllib.request.urlopen(req_csrf)
    raise SystemExit("FAIL: CSRF origin allowed")
except urllib.error.HTTPError as e:
    assert e.code == 403, f"expected 403 got {e.code}"

# Authenticated Chinese text injection -> 200
req_ok = urllib.request.Request(
    f"{base}/api/text",
    data="你好番茄小说测试".encode("utf-8"),
    method="POST",
    headers={"Authorization": f"Bearer {tok}", "Origin": f"http://127.0.0.1:{port}"}
)
with urllib.request.urlopen(req_ok) as r:
    assert r.status == 200, f"expected 200 got {r.status}"
    assert b'"ok":true' in r.read()

print("WEB_SECURITY_AND_ZH_INPUT_OK")
PY

# 4c. Positive: 25 authenticated page turns on real static ARMv7 NEON client under qemu-arm + snapshot save!
/usr/bin/time -v qemu-arm "$ROOT/client-kpw4/build/arm/inkcast-kpw4-arm" \
    --host 127.0.0.1 --port "$TCP_PORT" --token-hex "$TOK" \
    --dry-run --snapshot "$SNAP" --sim-turns 25 2>/tmp/inkcast_arm_time.log

# Verify atomic snapshot saved with 0600 permissions and loads cleanly on next run
PERM=$(stat -c "%a" "$SNAP")
SZ=$(stat -c "%s" "$SNAP")
echo "SNAPSHOT_SAVED perm=$PERM bytes=$SZ"
test "$PERM" = "600"
test "$SZ" -gt 24

# Second run verifies instant-resume snapshot load + 5 more turns
qemu-arm "$ROOT/client-kpw4/build/arm/inkcast-kpw4-arm" \
    --host 127.0.0.1 --port "$TCP_PORT" --token-hex "$TOK" \
    --dry-run --snapshot "$SNAP" --sim-turns 5

# Measure native host client Peak RSS (VmHWM <= 12MB gate)
RSS_KB=$(/usr/bin/time -f "%M" "$ROOT/client-kpw4/build/host/inkcast-kpw4" \
    --host 127.0.0.1 --port "$TCP_PORT" --token-hex "$TOK" \
    --dry-run --snapshot "$SNAP" --sim-turns 10 2>&1 >/dev/null | tail -n 1)
echo "CLIENT_PEAK_RSS_KB=$RSS_KB (gate <= 12288 KB)"
test "$RSS_KB" -le 12288

echo "=== [5/5] ALL INKCAST AUTOMATED GATES PASSED ==="
