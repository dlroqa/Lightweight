#!/usr/bin/env bash
# Download progress in the real desktop app, light and dark, headless.
#
# Builds what a checkout's app needs, then runs `e2e/desktop-downloads.mjs`:
# the Electron app starts its own Gateway, and the shared download scenario
# runs in its main window. Kept apart from scripts/render-desktop.sh, which is
# the release gate's script, so this check can change without touching it.
#
# Needs a display (`xvfb-run` on a headless machine) and a host that allows
# Chromium's sandbox. From a checkout:
#
#   npm ci --prefix frontend && npm ci --prefix apps/desktop && npm ci --prefix e2e
#   xvfb-run --auto-servernum scripts/render-desktop-downloads.sh
#
# Environment:
#   DESKTOP_PORT_BASE  the Gateway's port (default 18534)
#   OUT_DIR            where screenshots and the app's log land
#                      (default e2e/desktop-downloads)
set -euo pipefail
cd "$(dirname "$0")/.."

GATEWAY_PORT="${DESKTOP_PORT_BASE:-18534}"
OUT_DIR="${OUT_DIR:-e2e/desktop-downloads}"

if ! command -v cargo >/dev/null 2>&1 && [ -f "${HOME:-}/.cargo/env" ]; then
  . "${HOME:-}/.cargo/env"
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "== build =="
cargo build -p lightweight-cli --bin hermes
if [ ! -f frontend/dist/index.html ]; then
  ( cd frontend && npm run build )
fi
# Compiled, not `npm run build`: that also runs the shell's own test suite,
# which check.sh already runs on every platform.
( cd apps/desktop && npm run compile )
node apps/desktop/node_modules/electron/install.js
ELECTRON_BIN="$(cd apps/desktop && node -e 'process.stdout.write(require("electron"))')"

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

# The app's environment, as a person would launch it from a checkout: its own
# throwaway data directory and port, and the binary and panel to use.
export HERMES_GATEWAY_HOME="$WORK/home"
export HERMES_PORT="$GATEWAY_PORT"
export HERMES_ROUTER_PORT="$((GATEWAY_PORT + 1))"
export HERMES_BIN="$PWD/target/debug/hermes"
export HERMES_WEB_ROOT="$PWD/frontend/dist"
mkdir -p "$HERMES_GATEWAY_HOME"

ELECTRON_BIN="$ELECTRON_BIN" APP_DIR="$PWD/apps/desktop" GATEWAY_PORT="$GATEWAY_PORT" \
  OUT_DIR="$OUT_DIR" node e2e/desktop-downloads.mjs
