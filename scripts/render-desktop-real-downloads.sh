#!/usr/bin/env bash
# Real model downloads in the real desktop app, from a controlled HTTPS host.
#
# Builds what a checkout's app needs, writes a small valid GGUF, makes a
# throwaway certificate authority for this run, and runs
# `e2e/desktop-real-downloads.mjs`: the Electron app starts its own Gateway,
# downloads are started from the Models page, and the Gateway's real downloader
# fetches the GGUF over HTTPS from a host the test controls. Each theme pass
# also chooses a model storage location with the Models page's own control and
# follows a download into it, and the app is relaunched to prove the setting
# persists.
#
# TLS verification is not relaxed anywhere. The Gateway is pointed at this
# run's CA with SSL_CERT_FILE, which its TLS stack (rustls-native-certs) reads
# in place of the system store, for the Gateway process only; a second host,
# signed by a CA the Gateway is *not* given, must be refused.
#
# Kept apart from scripts/render-desktop.sh (the release gate's script) and
# scripts/render-desktop-downloads.sh (the scripted-jobs render), which are
# unchanged.
#
# Needs a display (`xvfb-run` on a headless machine), a host that allows
# Chromium's sandbox, and openssl. From a checkout:
#
#   npm ci --prefix frontend && npm ci --prefix apps/desktop && npm ci --prefix e2e
#   xvfb-run --auto-servernum scripts/render-desktop-real-downloads.sh
#
# Environment:
#   DESKTOP_PORT_BASE  the Gateway's port (default 18544)
#   OUT_DIR            where screenshots, the app's log and observed.json land
#                      (default e2e/desktop-real-downloads)
set -euo pipefail
cd "$(dirname "$0")/.."

GATEWAY_PORT="${DESKTOP_PORT_BASE:-18544}"
OUT_DIR="${OUT_DIR:-e2e/desktop-real-downloads}"

if ! command -v cargo >/dev/null 2>&1 && [ -f "${HOME:-}/.cargo/env" ]; then
  . "${HOME:-}/.cargo/env"
fi

WORK="$(mktemp -d)"
# Everything the run downloads lives under $WORK, so this is the cleanup. A
# disk-full volume mounted below (CI only) is unmounted first.
FULL_MOUNT=""
cleanup() {
  if [ -n "$FULL_MOUNT" ]; then sudo -n umount "$FULL_MOUNT" || true; fi
  rm -rf "$WORK"
}
trap cleanup EXIT

echo "== build =="
cargo build -p lightweight-cli --bin hermes
# The fixture writer is the unit tests' own GGUF builder (lightweight-gguf's
# `fixtures` feature), so the file is one the catalog accepts as a model.
cargo run -q -p lightweight-gguf --features fixtures --example write_fixture -- "$WORK/fixture.gguf" 6
if [ ! -f frontend/dist/index.html ]; then
  ( cd frontend && npm run build )
fi
# Compiled, not `npm run build`: that also runs the shell's own test suite,
# which check.sh already runs on every platform.
( cd apps/desktop && npm run compile )
node apps/desktop/node_modules/electron/install.js
ELECTRON_BIN="$(cd apps/desktop && node -e 'process.stdout.write(require("electron"))')"

echo "== certificates for this run =="
CERT_DIR="$WORK/certs"
mkdir -p "$CERT_DIR"
# Two CAs: one the Gateway trusts, one it does not. Each signs a server
# certificate for 127.0.0.1, so the only difference between the two hosts is
# who vouches for them.
make_ca() { # name, common name
  cat > "$CERT_DIR/$1.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = v3_ca
prompt = no
[dn]
CN = $2
[v3_ca]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
EOF
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -config "$CERT_DIR/$1.cnf" \
    -keyout "$CERT_DIR/$1.key" -out "$CERT_DIR/$1.pem" 2>/dev/null
}
make_leaf() { # name, signing CA
  openssl req -newkey rsa:2048 -nodes -subj "/CN=127.0.0.1" \
    -keyout "$CERT_DIR/$1.key" -out "$CERT_DIR/$1.csr" 2>/dev/null
  cat > "$CERT_DIR/$1.ext" <<EOF
basicConstraints = CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = IP:127.0.0.1, DNS:localhost
authorityKeyIdentifier = keyid
EOF
  openssl x509 -req -in "$CERT_DIR/$1.csr" -CA "$CERT_DIR/$2.pem" -CAkey "$CERT_DIR/$2.key" \
    -CAcreateserial -days 2 -extfile "$CERT_DIR/$1.ext" -out "$CERT_DIR/$1.pem" 2>/dev/null
}
make_ca ca "Lightweight e2e test CA (throwaway)"
make_ca other-ca "Lightweight e2e untrusted CA (throwaway)"
make_leaf host ca
make_leaf untrusted other-ca
openssl verify -CAfile "$CERT_DIR/ca.pem" "$CERT_DIR/host.pem"
if openssl verify -CAfile "$CERT_DIR/ca.pem" "$CERT_DIR/untrusted.pem" >/dev/null 2>&1; then
  echo "the untrusted host's certificate verifies against the test CA; refusing to run" >&2
  exit 1
fi

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

# The app's environment, as a person would launch it from a checkout, plus the
# one test-specific setting: the CA bundle the Gateway's TLS stack trusts.
export HERMES_GATEWAY_HOME="$WORK/home"
export HERMES_PORT="$GATEWAY_PORT"
export HERMES_ROUTER_PORT="$((GATEWAY_PORT + 1))"
export HERMES_BIN="$PWD/target/debug/hermes"
export HERMES_WEB_ROOT="$PWD/frontend/dist"
export SSL_CERT_FILE="$CERT_DIR/ca.pem"
mkdir -p "$HERMES_GATEWAY_HOME"
# The model storage locations the test chooses: outside the app's data
# directory, as a mounted drive would be, and under $WORK so they are cleaned up.
STORAGE_ROOT="$WORK/storage"
mkdir -p "$STORAGE_ROOT"

# A really full disk, on request (REAL_DISK_FULL=1, as CI sets it): a 1 MiB
# tmpfs owned by this user, so a download into it meets a real ENOSPC. Needs
# passwordless sudo for the mount only; without it the step is skipped and the
# test says so.
DISKFULL_DIR=""
if [ "${REAL_DISK_FULL:-0}" = "1" ]; then
  if sudo -n true 2>/dev/null; then
    FULL_MOUNT="$WORK/full"
    mkdir -p "$FULL_MOUNT"
    sudo -n mount -t tmpfs -o "size=1m,mode=0755,uid=$(id -u),gid=$(id -g)" lw-disk-full "$FULL_MOUNT"
    DISKFULL_DIR="$FULL_MOUNT"
    df -B1 "$FULL_MOUNT"
  else
    echo "REAL_DISK_FULL=1 but sudo needs a password: the disk-full step will not run" >&2
  fi
fi

ELECTRON_BIN="$ELECTRON_BIN" APP_DIR="$PWD/apps/desktop" GATEWAY_PORT="$GATEWAY_PORT" \
  OUT_DIR="$OUT_DIR" CERT_DIR="$CERT_DIR" FIXTURE="$WORK/fixture.gguf" \
  STORAGE_ROOT="$STORAGE_ROOT" DISKFULL_DIR="$DISKFULL_DIR" node e2e/desktop-real-downloads.mjs
