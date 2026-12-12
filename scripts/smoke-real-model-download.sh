#!/usr/bin/env bash
# Download one small, pinned model from a real host through the desktop app.
#
# Then the same model is downloaded again from the product's pinned list into a
# model storage location chosen on the Models page, and checked there; the
# first copy must be left where it was. That is two transfers of ~100 MiB.
#
# The model is SmolLM2-135M-Instruct, Q4_K_M, from bartowski's GGUF repository
# on Hugging Face (Apache-2.0, base model HuggingFaceTB/SmolLM2-135M-Instruct),
# pinned to an exact repository commit and checked against the file's sha256 —
# the same digest the product's own pinned catalog records for this model. It is
# 105,454,432 bytes (~100.6 MiB).
#
# A host that cannot be reached, or answers with a rate limit or a server error,
# is reported as exactly that and the script exits non-zero: an unavailable
# download is never reported as a passing end-to-end run.
#
# Needs a display (`xvfb-run`), a host that allows Chromium's sandbox, and
# network access to huggingface.co. From a checkout:
#
#   npm ci --prefix frontend && npm ci --prefix apps/desktop && npm ci --prefix e2e
#   xvfb-run --auto-servernum scripts/smoke-real-model-download.sh
#
# Environment:
#   DESKTOP_PORT_BASE  the Gateway's port (default 18554)
#   OUT_DIR            screenshots, the app's log and real-host-report.json
#                      (default e2e/desktop-real-host)
set -euo pipefail
cd "$(dirname "$0")/.."

REPO="bartowski/SmolLM2-135M-Instruct-GGUF"
REVISION="09816acd5d99df7be770d85ea30822623dab342c"
FILE="SmolLM2-135M-Instruct-Q4_K_M.gguf"
export MODEL_SHA256="2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d"
export MODEL_BYTES=105454432
export MODEL_URL="https://huggingface.co/$REPO/resolve/$REVISION/$FILE"

GATEWAY_PORT="${DESKTOP_PORT_BASE:-18554}"
OUT_DIR="${OUT_DIR:-e2e/desktop-real-host}"
SUMMARY="${GITHUB_STEP_SUMMARY:-/dev/null}"

if ! command -v cargo >/dev/null 2>&1 && [ -f "${HOME:-}/.cargo/env" ]; then
  . "${HOME:-}/.cargo/env"
fi

WORK="$(mktemp -d)"
cleanup() {
  # The downloaded model lives only under $WORK; nothing else is written.
  du -sh "$WORK" 2>/dev/null | sed 's/^/== removing downloaded data: /' || true
  rm -rf "$WORK"
}
trap cleanup EXIT

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

echo "== is the host answering? =="
# A HEAD request, following the redirect to the file store. Retried with a
# pause on a rate limit, a server error or no answer at all; anything else is
# taken as the host's real answer.
status=""
for attempt in 1 2 3; do
  status="$(curl -sS -o /dev/null -I -L --max-time 60 -w '%{http_code}' "$MODEL_URL" 2>"$WORK/curl.err" || true)"
  case "$status" in
    200) break ;;
    000|429|5??) echo "  attempt $attempt: HTTP ${status:-none} $(tr -d '\n' < "$WORK/curl.err")"; sleep $((attempt * 30)) ;;
    *) break ;;
  esac
done
if [ "$status" != "200" ]; then
  msg="HOST UNAVAILABLE: $REPO@$REVISION answered HTTP ${status:-none} after retries. The real-host download did NOT run; this is a failure, not a pass."
  echo "$msg" >&2
  printf '## Real-host model download\n\n**%s**\n' "$msg" >> "$SUMMARY"
  printf '{"outcome":"host unavailable","http_status":"%s"}\n' "$status" > "$OUT_DIR/real-host-report.json"
  exit 1
fi

echo "== build =="
cargo build -p lightweight-cli --bin hermes
if [ ! -f frontend/dist/index.html ]; then
  ( cd frontend && npm run build )
fi
( cd apps/desktop && npm run compile )
node apps/desktop/node_modules/electron/install.js
ELECTRON_BIN="$(cd apps/desktop && node -e 'process.stdout.write(require("electron"))')"

export HERMES_GATEWAY_HOME="$WORK/home"
export HERMES_PORT="$GATEWAY_PORT"
export HERMES_ROUTER_PORT="$((GATEWAY_PORT + 1))"
export HERMES_BIN="$PWD/target/debug/hermes"
export HERMES_WEB_ROOT="$PWD/frontend/dist"
mkdir -p "$HERMES_GATEWAY_HOME"
# The model storage location the test chooses for the pinned download: outside
# the app's data directory, as a mounted drive would be, and under $WORK.
STORAGE_ROOT="$WORK/storage"
mkdir -p "$STORAGE_ROOT"

rc=0
ELECTRON_BIN="$ELECTRON_BIN" APP_DIR="$PWD/apps/desktop" GATEWAY_PORT="$GATEWAY_PORT" \
  OUT_DIR="$OUT_DIR" STORAGE_ROOT="$STORAGE_ROOT" node e2e/desktop-real-host.mjs || rc=$?

# The summary says what was observed, in the run's own words.
node -e '
  const r = require(process.argv[1]);
  const yes = (b) => (b ? "yes" : "**no**");
  const lines = [
    "## Real-host model download",
    "",
    `Model: \`${r.model.url.replace(/^https:\/\/huggingface.co\//, "")}\` (${r.model.bytes} bytes, sha256 \`${r.model.sha256}\`)`,
    "",
    `| | |`, `|---|---|`,
    `| Outcome | **${r.outcome}**${r.error ? ` — ${r.error.code ?? ""} ${r.error.message ?? ""}` : ""} |`,
    `| Time from Download to settled | ${r.seconds ?? "—"} s |`,
    `| Job stages observed (API) | ${r.api.stages.join(" → ") || "none"} |`,
    `| Distinct byte counts observed (API) | ${r.api.downloadedValues} |`,
    `| Intermediate progress observed in the API | ${yes(r.api.intermediate)} |`,
    `| Row phases observed in the Models table | ${r.ui.phases.join(" → ") || "none"} |`,
    `| Determinate percentages seen on the bar | ${r.ui.determinateValues.join(", ") || "none"} |`,
    `| Intermediate progress observed in the Models table | ${yes(r.ui.intermediate)} |`,
    `| Catalog entry | ${r.catalog ? `${r.catalog.id}, ${r.catalog.bytes} bytes, ${r.catalog.integrity}` : "none"} |`,
    `| Installed row in the Models table | ${yes(r.installedRow)} |`,
    `| Pinned download into a chosen storage location | **${r.pinned?.outcome ?? "not run"}**${r.pinned?.path ? ` — \`${r.pinned.path}\`` : ""} |`,
    `| Earlier file left in place after the location changed | ${r.pinned?.linkFileKept === null || r.pinned?.linkFileKept === undefined ? "—" : yes(r.pinned.linkFileKept)} |`,
    "",
    "An intermediate state that was not observed is reported as such, not as verified: a fast transfer can finish between two polls.",
  ];
  console.log(lines.join("\n"));
' "$PWD/$OUT_DIR/real-host-report.json" | tee -a "$SUMMARY" || true

exit "$rc"
