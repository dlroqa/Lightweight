#!/usr/bin/env bash
# The Models table's row actions menu and delete confirmation, in the real
# desktop app.
#
# Builds what a checkout's app needs, writes twelve small valid GGUF files
# (each a different size, so the catalog sees twelve different models: six per
# theme, four downloaded and two imported), makes a
# throwaway certificate authority for this run, and runs
# `e2e/desktop-model-actions.mjs`: the Electron app starts its own Gateway,
# models are downloaded by that Gateway from a host the test controls (and two
# are imported), and each is then removed through the panel's own menu and
# dialog — deleted, removed from the list only, or refused. See the test's
# header for what is checked.
#
# TLS verification is not relaxed: the Gateway is pointed at this run's CA with
# SSL_CERT_FILE, for the Gateway process only.
#
# Kept apart from the other desktop scripts, which are unchanged. Needs a
# display (`xvfb-run` on a headless machine), a host that allows Chromium's
# sandbox, and openssl. From a checkout:
#
#   npm ci --prefix frontend && npm ci --prefix apps/desktop && npm ci --prefix e2e
#   xvfb-run --auto-servernum scripts/render-desktop-model-actions.sh
#
# Environment:
#   DESKTOP_PORT_BASE  the Gateway's port (default 18564)
#   OUT_DIR            where screenshots and the app's log land
#                      (default e2e/desktop-model-actions)
set -euo pipefail
cd "$(dirname "$0")/.."

GATEWAY_PORT="${DESKTOP_PORT_BASE:-18564}"
OUT_DIR="${OUT_DIR:-e2e/desktop-model-actions}"

if ! command -v cargo >/dev/null 2>&1 && [ -f "${HOME:-}/.cargo/env" ]; then
  . "${HOME:-}/.cargo/env"
fi

WORK="$(mktemp -d)"
cleanup() {
  # The test makes the models directory read-only for one step and restores
  # it; should it stop in between, this still lets the cleanup through.
  chmod -R u+w "$WORK" 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT

echo "== build =="
cargo build -p lightweight-cli --bin hermes
FIXTURE_DIR="$WORK/fixtures"
mkdir -p "$FIXTURE_DIR"
for n in $(seq 1 12); do
  cargo run -q -p lightweight-gguf --features fixtures --example write_fixture -- "$FIXTURE_DIR/f$n.gguf" "$n"
done
if [ ! -f frontend/dist/index.html ]; then
  ( cd frontend && npm run build )
fi
( cd apps/desktop && npm run compile )
node apps/desktop/node_modules/electron/install.js
ELECTRON_BIN="$(cd apps/desktop && node -e 'process.stdout.write(require("electron"))')"

echo "== certificates for this run =="
CERT_DIR="$WORK/certs"
mkdir -p "$CERT_DIR"
cat > "$CERT_DIR/ca.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = v3_ca
prompt = no
[dn]
CN = Lightweight e2e test CA (throwaway)
[v3_ca]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
EOF
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -config "$CERT_DIR/ca.cnf" \
  -keyout "$CERT_DIR/ca.key" -out "$CERT_DIR/ca.pem" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj "/CN=127.0.0.1" \
  -keyout "$CERT_DIR/host.key" -out "$CERT_DIR/host.csr" 2>/dev/null
cat > "$CERT_DIR/host.ext" <<EOF
basicConstraints = CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = IP:127.0.0.1, DNS:localhost
authorityKeyIdentifier = keyid
EOF
openssl x509 -req -in "$CERT_DIR/host.csr" -CA "$CERT_DIR/ca.pem" -CAkey "$CERT_DIR/ca.key" \
  -CAcreateserial -days 2 -extfile "$CERT_DIR/host.ext" -out "$CERT_DIR/host.pem" 2>/dev/null
openssl verify -CAfile "$CERT_DIR/ca.pem" "$CERT_DIR/host.pem"

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

export HERMES_GATEWAY_HOME="$WORK/home"
export HERMES_PORT="$GATEWAY_PORT"
export HERMES_ROUTER_PORT="$((GATEWAY_PORT + 1))"
export HERMES_BIN="$PWD/target/debug/hermes"
export HERMES_WEB_ROOT="$PWD/frontend/dist"
export SSL_CERT_FILE="$CERT_DIR/ca.pem"
mkdir -p "$HERMES_GATEWAY_HOME"
# Imported files live outside the app's data directory, as a user's own would.
IMPORT_ROOT="$WORK/imports"
mkdir -p "$IMPORT_ROOT"

ELECTRON_BIN="$ELECTRON_BIN" APP_DIR="$PWD/apps/desktop" GATEWAY_PORT="$GATEWAY_PORT" \
  OUT_DIR="$OUT_DIR" CERT_DIR="$CERT_DIR" FIXTURE_DIR="$FIXTURE_DIR" \
  IMPORT_ROOT="$IMPORT_ROOT" node e2e/desktop-model-actions.mjs
