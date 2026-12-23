#!/bin/bash
# Tests the Linux daemon on a real (headless) Wayland desktop in Docker, on
# any machine with Docker, a Mac included: the crate's unit tests, and
# tests/live.rs, which plays the Windows PC. Nothing leaves the container,
# and the clipboard it uses is its own. The first run takes a few minutes.
# `run.sh live` skips the unit tests.
set -euo pipefail
daemon="$(cd "$(dirname "$0")/../.." && pwd)"
docker build -q -t mwb-bridge-live-test "$daemon/linux/live-test" >/dev/null
docker run --rm -v "$daemon:/src:ro" -v mwb-bridge-live-test:/build -w /src mwb-bridge-live-test bash -c '
    set -e
    cargo test --locked -p mwb_omarchy_bridge -p mwb_protocol --no-run
    if [ "$1" != live ]; then cargo test --locked -q -p mwb_omarchy_bridge -p mwb_protocol; fi &
    unit=$!
    printf "output HEADLESS-1 resolution 1280x720\nfor_window [app_id=wev] fullscreen enable\n" > /tmp/sway.conf
    sway -c /tmp/sway.conf >/tmp/sway.log 2>&1 || cat /tmp/sway.log &
    for _ in $(seq 100); do ls "$XDG_RUNTIME_DIR"/wayland-? >/dev/null 2>&1 && break; sleep 0.1; done
    export WAYLAND_DISPLAY="$(basename "$(ls "$XDG_RUNTIME_DIR"/wayland-? | head -1)")"
    live=0
    timeout 120 cargo test --locked -p mwb_omarchy_bridge --test live -- --ignored --nocapture --test-threads=1 || live=$?
    wait $unit
    exit $live
' run "${1:-all}"
