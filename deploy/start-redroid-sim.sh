#!/usr/bin/env bash
set -euo pipefail
exec bash "$(cd "$(dirname "$0")" && pwd)/redroid.sh" up --compat-mode start-redroid-sim "$@"
