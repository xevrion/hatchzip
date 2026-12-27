#!/usr/bin/env bash
set -euo pipefail
[[ $EUID -eq 0 ]] || { echo 'Run as root in WSL.' >&2; exit 2; }
here=$(cd -- "$(dirname -- "$0")" && pwd)
exec python3 "$here/powercut.py" "$@"
