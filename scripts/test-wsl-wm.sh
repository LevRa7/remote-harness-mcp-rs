#!/usr/bin/env bash
set -euo pipefail
export PATH="/root/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="/tmp/rhm-linux-target"
cd /mnt/d/MyProjects/remote-harness-mcp-rs

Xvfb :99 -screen 0 1280x720x24 -ac >/tmp/xvfb.log 2>&1 &
XVFB_PID=$!
OB_PID=""
XTERM_PID=""
cleanup() {
  [ -n "$XTERM_PID" ] && kill "$XTERM_PID" 2>/dev/null || true
  [ -n "$OB_PID" ] && kill "$OB_PID" 2>/dev/null || true
  kill "$XVFB_PID" 2>/dev/null || true
}
trap cleanup EXIT
sleep 1

export DISPLAY=:99
openbox >/tmp/openbox.log 2>&1 &
OB_PID=$!
sleep 1

xterm -title "RHM-WM-Test" -geometry 80x24+100+100 -e "sleep 120" >/tmp/xterm.log 2>&1 &
XTERM_PID=$!
sleep 1

echo "=== LINUX DESKTOP_INPUT TESTS UNDER XVFB + OPENBOX ==="
cargo test -p rhm-core desktop_input -- --nocapture
echo "=== LINUX MEDIA / SCREEN_CAPTURE TESTS UNDER XVFB + OPENBOX ==="
cargo test -p rhm-core media -- --nocapture
echo "=== FULL RHM-CORE TEST SUITE ON LINUX ==="
cargo test -p rhm-core
