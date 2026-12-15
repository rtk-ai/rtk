#!/usr/bin/env bash
# Exercise the shipped executable, not a scan for SIMD instructions: memchr and
# aho-corasick legitimately contain AVX2 kernels behind runtime feature checks.
set -euo pipefail
ulimit -c 0

if [[ $# != 1 ]]; then
  echo "Usage: $0 /path/to/rtk-or-rtk-proxy" >&2
  exit 2
fi
binary=$(realpath "$1")
qemu=${QEMU_X86_64:-qemu-x86_64}
command -v "$qemu" >/dev/null
[[ -x "$binary" ]]
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# Do not read or modify the runner's RTK configuration or send telemetry.
export HOME="$work/home" XDG_CONFIG_HOME="$work/config" XDG_DATA_HOME="$work/data"
export RTK_TELEMETRY_DISABLED=1
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME"
printf 'baseline CPU smoke test\n' > "$work/input.txt"
cd "$work"

# qemu64 has no AVX; IvyBridge has AVX but no AVX2. Both regressed in 1.2.0.
for cpu in qemu64 IvyBridge; do
  echo "Checking $(basename "$binary") on $cpu"
  timeout 60s "$qemu" -cpu "$cpu" "$binary" --version
  timeout 60s "$qemu" -cpu "$cpu" "$binary" --help > /dev/null
  if [[ $(basename "$binary") == rtk-proxy ]]; then
    # Start the daemon and hit its HTTP status/stop paths. This opens the
    # bundled SQLite usage store (including sqlite-vec dependencies) rather
    # than stopping at Clap argument parsing.
    bind="127.0.0.1:$((18080 + RANDOM % 10000))"
    db="$work/proxy.db"
    icm_db="$work/proxy-memory.db"
    RTK_PROXY_DB="$db" RTK_PROXY_ICM_DB="$icm_db" RTK_PROXY_CCR=false \
      timeout 60s "$qemu" -cpu "$cpu" "$binary" start --bind "$bind" --db "$db" --icm-db "$icm_db" --ccr false --cache-align false --normalize false >"$work/proxy.log" 2>&1 &
    proxy_pid=$!
    cleanup_proxy() {
      "$qemu" -cpu "$cpu" "$binary" stop --bind "$bind" >/dev/null 2>&1 || true
      wait "$proxy_pid" 2>/dev/null || true
    }
    ready=false
    for _ in $(seq 1 30); do
      if "$qemu" -cpu "$cpu" "$binary" status --bind "$bind" >/dev/null 2>&1; then
        ready=true
        break
      fi
      if ! kill -0 "$proxy_pid" 2>/dev/null; then
        cat "$work/proxy.log" >&2
        break
      fi
      sleep 1
    done
    if [[ "$ready" != true ]]; then
      cleanup_proxy
      echo "rtk-proxy failed to become ready on $cpu" >&2
      cat "$work/proxy.log" >&2
      exit 1
    fi
    cleanup_proxy
    [[ -s "$db" ]] || { echo "rtk-proxy did not create its SQLite usage DB" >&2; exit 1; }
    [[ -s "$icm_db" ]] || { echo "rtk-proxy did not create its ICM SQLite DB" >&2; exit 1; }
  else
    # Exercise allocation and the bundled SQLite path beyond early startup.
    timeout 60s "$qemu" -cpu "$cpu" "$binary" read "$work/input.txt" > "$work/output.txt"
    cmp "$work/input.txt" "$work/output.txt"
    timeout 60s "$qemu" -cpu "$cpu" "$binary" gain > /dev/null
  fi
done
