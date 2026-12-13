// A real model, from a real host, through the real desktop app.
//
// The Electron app starts its own Gateway; the download is started from the
// Models page's Add model form with a revision-pinned Hugging Face link and the
// file's published sha256; the Gateway's downloader fetches it with production
// TLS (the system trust store, nothing added). The run then checks the job, the
// catalog and the Models table, light and dark.
//
// What it *observed* is recorded separately from what it *checked*. A ~100 MB
// file on a CI runner can arrive in a few seconds, between two polls of the
// panel, so an intermediate bar may never be on screen while the test looks.
// That is reported as "not observed", never as a pass or a failure of the bar.
// The bar itself is proven by the controlled test (desktop-real-downloads.mjs),
// which holds a transfer still while it checks it.
//
// Environment: ELECTRON_BIN, APP_DIR, GATEWAY_PORT, OUT_DIR, MODEL_URL,
// MODEL_SHA256, MODEL_BYTES, and the app's own environment passed through.

import { createHash } from "node:crypto";
import { createReadStream, createWriteStream } from "node:fs";
import { mkdir, mkdtemp, realpath, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, sep } from "node:path";
import { _electron as electron } from "playwright";

const required = (name) => {
  const value = process.env[name];
  if (!value) throw new Error(`${name} is required`);
  return value;
};

const ELECTRON_BIN = required("ELECTRON_BIN");
const APP_DIR = required("APP_DIR");
const GATEWAY = `http://127.0.0.1:${Number(required("GATEWAY_PORT"))}`;
const OUT_DIR = process.env.OUT_DIR ?? "desktop-real-host";
const MODEL_URL = required("MODEL_URL");
const MODEL_SHA256 = required("MODEL_SHA256");
const MODEL_BYTES = Number(required("MODEL_BYTES"));
const FILE = new URL(MODEL_URL).pathname.split("/").pop();
const ALIAS = "smoke-real-host";
const TIMEOUT = Number(process.env.RENDER_SETTLE_MS ?? 30000);
const DOWNLOAD_TIMEOUT = Number(process.env.DOWNLOAD_TIMEOUT_MS ?? 20 * 60 * 1000);
// Where the chosen model storage directory is made: outside the app's data
// directory, as a mounted drive would be.
const STORAGE_ROOT = process.env.STORAGE_ROOT ?? tmpdir();
// The same file is in the product's pinned list under this id.
const PINNED_ID = "smollm2-135m-instruct-q4_k_m";
const PINNED_NAME = "SmolLM2 135M Instruct";

const PAINTED = { light: "#0f172a", dark: "#f1f5f9" };
const painted = (page) =>
  page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue("--text").trim().toLowerCase());

const failures = [];
function check(condition, message) {
  if (!condition) failures.push(message);
  console.log(`  [${condition ? "ok" : "FAIL"}] ${message}`);
  return condition;
}
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function api(path, init) {
  const response = await fetch(`${GATEWAY}${path}`, init);
  return response.json();
}
const exists = (path) => stat(path).then(() => true, () => false);
function sha256Of(path) {
  return new Promise((resolve, reject) => {
    const hash = createHash("sha256");
    createReadStream(path)
      .on("data", (chunk) => hash.update(chunk))
      .on("end", () => resolve(hash.digest("hex")))
      .on("error", reject);
  });
}
async function inside(path, dir) {
  const real = await realpath(dir).catch(() => dir);
  return [dir, real].some((root) => path.startsWith(`${root}${sep}`));
}

const report = {
  model: { url: MODEL_URL, sha256: MODEL_SHA256, bytes: MODEL_BYTES },
  outcome: "not started",
  error: null,
  seconds: null,
  // Distinct stages and byte counts the job API returned while running.
  api: { stages: [], downloadedValues: 0, intermediate: false },
  // What the Models table showed for the job's row.
  ui: { phases: [], determinateValues: [], intermediate: false, screenshot: null },
  catalog: null,
  installedRow: false,
  pinned: { outcome: "not started", storage: null, path: null, sha256: null, linkFileKept: null, error: null },
};

async function setTheme(app, page, theme) {
  await app.evaluate(({ nativeTheme }, source) => {
    nativeTheme.themeSource = source;
  }, theme);
  if ((await painted(page)) !== PAINTED[theme]) {
    const toggle = page.getByRole("button", { name: `Switch to ${theme} theme` });
    if (await toggle.count()) await toggle.first().click();
    await page
      .waitForFunction(
        (want) => getComputedStyle(document.documentElement).getPropertyValue("--text").trim().toLowerCase() === want,
        PAINTED[theme],
        { timeout: TIMEOUT },
      )
      .catch(() => {});
  }
  check((await painted(page)) === PAINTED[theme], `the panel painted the ${theme} theme`);
}

async function main() {
  await mkdir(OUT_DIR, { recursive: true });
  const log = createWriteStream(join(OUT_DIR, "desktop-real-host.log"));
  const env = { ...process.env };
  delete env.ELECTRON_RUN_AS_NODE;
  for (const own of ["ELECTRON_BIN", "APP_DIR", "GATEWAY_PORT", "OUT_DIR", "STORAGE_ROOT"]) delete env[own];

  console.log(`== desktop: real-host download of ${FILE} ==`);
  const app = await electron.launch({ executablePath: ELECTRON_BIN, args: [APP_DIR], env, timeout: TIMEOUT * 2 });
  app.process().stdout?.pipe(log);
  app.process().stderr?.pipe(log);
  let page;
  try {
    page = await app.firstWindow({ timeout: TIMEOUT * 2 });
    await page.waitForURL(`${GATEWAY}/**`, { timeout: TIMEOUT });
    await page.getByText("Dashboard", { exact: true }).first().waitFor({ timeout: TIMEOUT });
    await page.goto(`${GATEWAY}/#/models`, { waitUntil: "domcontentloaded" });
    await page.getByText("Models", { exact: true }).first().waitFor({ timeout: TIMEOUT });
    await setTheme(app, page, "light");

    // Start it as a person would.
    await page.getByRole("button", { name: "Add model" }).click();
    await page.locator("#model-alias").fill(ALIAS);
    await page.locator("#model-url").fill(MODEL_URL);
    await page.locator("#model-sha").fill(MODEL_SHA256);
    const started = Date.now();
    await page.getByRole("button", { name: "Download from link" }).click();
    await page.locator("#model-url").waitFor({ state: "detached", timeout: TIMEOUT });
    report.outcome = "running";

    let id = null;
    const deadline = Date.now() + DOWNLOAD_TIMEOUT;
    const seenDownloaded = new Set();
    let status = null;
    // Poll the API and the row together, as fast as is reasonable, until the
    // job settles. Each sample is recorded; none is assumed.
    while (Date.now() < deadline) {
      const list = (await api("/api/v1/jobs")).data ?? [];
      const entry = list.find((j) => j.kind === "download" && j.subject?.name === FILE);
      if (entry) {
        id = entry.id;
        status = entry.status;
        const stage = status.stage;
        const name = status.state !== "running" ? status.state : stage?.stage ?? stage?.of ?? "running";
        if (report.api.stages[report.api.stages.length - 1] !== name) report.api.stages.push(name);
        if (stage?.stage === "downloading") {
          seenDownloaded.add(stage.downloaded);
          if (stage.downloaded > 0 && stage.downloaded < MODEL_BYTES) report.api.intermediate = true;
        }
        const row = page.locator(`tr.pending-row[data-job="${id}"]`);
        if (await row.count()) {
          const phase = await row.getAttribute("class").then((c) => /pending-row--(\w+)/.exec(c ?? "")?.[1]).catch(() => null);
          if (phase && report.ui.phases[report.ui.phases.length - 1] !== phase) report.ui.phases.push(phase);
          const now = await row.getByRole("progressbar").getAttribute("aria-valuenow").catch(() => null);
          if (phase === "downloading" && now !== null) {
            const value = Number(now);
            if (!report.ui.determinateValues.includes(value)) report.ui.determinateValues.push(value);
            if (value > 0 && value < 100 && !report.ui.intermediate) {
              report.ui.intermediate = true;
              report.ui.screenshot = "real-host-downloading-light.png";
              await page.screenshot({ path: join(OUT_DIR, report.ui.screenshot) });
            }
          }
        }
        if (status.state !== "running") break;
      }
      await sleep(100);
    }
    report.seconds = Math.round((Date.now() - started) / 100) / 10;
    report.api.downloadedValues = seenDownloaded.size;

    if (!status || status.state === "running") {
      report.outcome = "timed out";
      check(false, `the download did not finish within ${DOWNLOAD_TIMEOUT / 1000}s`);
    } else if (status.state !== "succeeded") {
      report.outcome = status.state;
      report.error = status.error ?? null;
      check(false, `the download ${status.state}: ${status.error?.code ?? ""} ${status.error?.message ?? ""}`);
      await page.screenshot({ path: join(OUT_DIR, "real-host-failed-light.png") }).catch(() => {});
    } else {
      report.outcome = "succeeded";
      const model = (await api("/api/v1/models")).data.find((m) => m.id === status.model);
      report.catalog = model
        ? { id: model.id, alias: model.alias, bytes: model.bytes, sha256: model.sha256, verified: model.verified, integrity: model.integrity_label, architecture: model.architecture }
        : null;
      check(!!model, `the catalog lists ${status.model}`);
      check(model?.sha256 === MODEL_SHA256, `its sha256 is the pinned one (${model?.sha256})`);
      check(model?.bytes === MODEL_BYTES, `its size is the pinned one (${model?.bytes})`);
      check(model?.verified === true, `it is recorded as verified (${model?.integrity_label})`);
      check(model?.alias === ALIAS, `it carries the alias from the form (${model?.alias})`);
      const row = page.locator("tbody tr:not(.pending-row)", { hasText: ALIAS }).first();
      const listed = await row.waitFor({ timeout: TIMEOUT }).then(() => true, () => false);
      report.installedRow = listed && (await row.innerText()).includes("Available");
      check(report.installedRow, "the Models table lists it as Available");
      // Polled, not read once: the panel asks for jobs once a second, so for up
      // to a second after the catalog lists the model its last-seen job can
      // still be "downloading" (seen on a real run).
      const pending = page.locator(`tr.pending-row[data-job="${id}"]`);
      const gone = await pending.waitFor({ state: "detached", timeout: TIMEOUT }).then(() => true, () => false);
      check(gone, "its download row has given way");
      await page.screenshot({ path: join(OUT_DIR, "real-host-installed-light.png") });
      await setTheme(app, page, "dark");
      await page.screenshot({ path: join(OUT_DIR, "real-host-installed-dark.png") });
      if (model) await pinnedIntoCustomStorage(page, model);
    }
  } catch (err) {
    report.outcome = report.outcome === "running" ? "error" : report.outcome;
    report.error = { message: String(err) };
    failures.push(String(err));
    console.log(`  [FAIL] ${err}`);
    await page?.screenshot({ path: join(OUT_DIR, "real-host-error.png") }).catch(() => {});
  } finally {
    await app.close().catch(() => {});
    log.end();
  }

  await writeFile(join(OUT_DIR, "real-host-report.json"), JSON.stringify(report, null, 2));
  console.log(JSON.stringify(report, null, 2));
  if (failures.length) {
    console.error(`\n${failures.length} real-host check(s) failed:`);
    for (const f of failures) console.error(`  - ${f}`);
    process.exit(1);
  }
  console.log("Real-host download verified.");
}

/**
 * The pinned model, downloaded by its pinned id (the API, as the CLI does) into
 * a model storage location chosen with the Models page's own control.
 *
 * The link download above put the same file in the default location under the
 * same id, so its catalog record is removed first — the file itself is kept,
 * and must still be there at the end: changing the storage location never
 * moves or deletes a model that is already on disk.
 */
async function pinnedIntoCustomStorage(page, linked) {
  console.log(`== pinned ${PINNED_ID} into a chosen storage location ==`);
  const pinned = report.pinned;
  try {
    const removed = await api(`/api/v1/models/${encodeURIComponent(linked.id)}`, { method: "DELETE" });
    check(removed.file_deleted === false, `the link download's record is removed and its file kept (${JSON.stringify(removed)})`);

    const dir = await mkdtemp(join(STORAGE_ROOT, "lw-real-host-storage-"));
    pinned.storage = dir;
    await page.getByRole("button", { name: "Add model" }).click();
    await page.locator("#storage-path").waitFor({ timeout: TIMEOUT });
    await page.locator("#storage-path").fill(dir);
    await page.getByRole("button", { name: "Save location" }).click();
    await page.locator("section.storage-location .notice--info").waitFor({ timeout: TIMEOUT });
    const storage = await api("/api/v1/gateway/storage");
    check(storage.effective === dir && storage.custom === dir, `the Gateway saves downloads in the chosen directory (${storage.effective})`);
    await page.locator("section.storage-location").scrollIntoViewIfNeeded();
    await page.screenshot({ path: join(OUT_DIR, "real-host-storage-dark.png") });

    // The Models page no longer lists the pinned models; the pinned catalog
    // and its download are still the Gateway's, so the download is started
    // through the API by id, exactly as the CLI does, and followed in the page.
    const catalog = await api("/api/v1/catalog");
    const entry = (catalog.data ?? []).find((m) => m.id === PINNED_ID);
    check(entry?.name === PINNED_NAME, `the pinned catalog still offers ${PINNED_NAME} (${entry?.name})`);
    check((await page.locator("section.add-model").getByText(PINNED_NAME).count()) === 0, "the Models page does not list it");
    const started = await api("/api/v1/models/download", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ id: PINNED_ID }),
    });
    check(typeof started.job === "number", `the pinned download is accepted (${JSON.stringify(started)})`);
    await page.getByRole("button", { name: "Add model" }).click();
    await page.locator("#model-url").waitFor({ state: "detached", timeout: TIMEOUT });
    pinned.outcome = "running";

    const deadline = Date.now() + DOWNLOAD_TIMEOUT;
    let status = null;
    let shot = false;
    while (Date.now() < deadline) {
      const entry = ((await api("/api/v1/jobs")).data ?? []).find((j) => j.kind === "download" && j.subject?.name === PINNED_ID);
      if (entry) {
        status = entry.status;
        if (!shot && status.stage?.stage === "downloading" && status.stage.downloaded > 0) {
          shot = true;
          await page.screenshot({ path: join(OUT_DIR, "real-host-pinned-downloading-dark.png") }).catch(() => {});
        }
        if (status.state !== "running") break;
      }
      await sleep(200);
    }
    if (status?.state !== "succeeded") {
      pinned.outcome = status?.state ?? "timed out";
      pinned.error = status?.error ?? null;
      check(false, `the pinned download into the chosen directory ${pinned.outcome}: ${status?.error?.code ?? ""} ${status?.error?.message ?? ""}`);
      return;
    }
    pinned.outcome = "succeeded";
    const record = (await api("/api/v1/models")).data.find((m) => m.id === status.model);
    pinned.path = record?.path ?? null;
    check(!!record && (await inside(record.path, dir)), `the catalog records the pinned model in the chosen directory (${record?.path})`);
    check(record?.verified === true && record?.sha256 === MODEL_SHA256, `it is verified against the pinned digest (${record?.integrity_label})`);
    const landed = join(dir, FILE);
    pinned.sha256 = (await exists(landed)) ? await sha256Of(landed) : null;
    check(pinned.sha256 === MODEL_SHA256, `the file in the chosen directory has the pinned sha256 (${pinned.sha256})`);
    check(!(await exists(join(dir, ".lightweight-partial", `${FILE}.part`))), "no partial file is left behind");
    pinned.linkFileKept = await exists(linked.path);
    check(pinned.linkFileKept, `the earlier file is still where it was (${linked.path})`);
    await page.screenshot({ path: join(OUT_DIR, "real-host-pinned-installed-dark.png") });
  } catch (err) {
    pinned.outcome = pinned.outcome === "running" ? "error" : pinned.outcome;
    pinned.error = { message: String(err) };
    check(false, `the pinned download into a chosen directory: ${err}`);
    await page.screenshot({ path: join(OUT_DIR, "real-host-pinned-error.png") }).catch(() => {});
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
