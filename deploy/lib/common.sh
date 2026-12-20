#!/usr/bin/env bash
# Shared helpers for InkCast Linux Redroid deployment modules.

if [ -z "${ROOT:-}" ]; then
    ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fi

read_config_lines() {
    local cfg_file="$1"
    [ -f "$cfg_file" ] || {
        echo "ERR: missing config manifest: $cfg_file" >&2
        return 1
    }
    awk '
        {
            sub(/\r$/, "")
            gsub(/^[[:space:]]+|[[:space:]]+$/, "")
            if ($0 != "" && substr($0, 1, 1) != "#") print $0
        }
    ' "$cfg_file"
}

run_docker() {
    if docker info >/dev/null 2>&1; then
        docker "$@"
    elif command -v sg >/dev/null 2>&1 && sg docker -c "docker info >/dev/null 2>&1" 2>/dev/null; then
        sg docker -c "$(printf '%q ' docker "$@")"
    else
        echo "ERR: cannot talk to Docker daemon. Run 'newgrp docker' or re-login after setup-host.sh." >&2
        exit 3
    fi
}

warn_if_ip_forward_disabled() {
    if [ "$(cat /proc/sys/net/ipv4/ip_forward 2>/dev/null || echo 0)" != "1" ]; then
        echo "WARN: host net.ipv4.ip_forward=0; Redroid bridge container will have no internet!" >&2
        echo "      Fix with: sudo sysctl -w net.ipv4.ip_forward=1" >&2
    fi
}
