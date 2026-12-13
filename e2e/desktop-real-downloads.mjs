// Real downloads, end to end, in the real desktop app.
//
// Unlike `desktop-downloads.mjs`, nothing here is scripted. The Electron app
// starts its own Gateway; downloads are started from the Models page's own
// "Add model" form; the Gateway's real downloader fetches a real GGUF over real
// HTTPS from `controlled-host.mjs`, running in this process; and every check
// compares what the Models table shows with what `GET /api/v1/jobs` reports at
// that moment. The test never tells the panel what to show.
//
// The host is trusted through `SSL_CERT_FILE` (a CA made for this run), which
// the Gateway's TLS stack reads in place of the system store. Verification
// stays on, and one step proves it: a second host whose certificate that CA did
// not sign is refused.
//
// Timing is controlled, not guessed. The host only sends bytes up to an
// allowance the test sets, so an "intermediate" state is held still while it
// is checked, and every wait is a bounded poll.
//
// The scenario runs once per theme, each pass with its own file names, so each
// theme gets a screenshot of every state.
//
// Each pass ends by choosing a model storage location with the Models page's
// own control (Browse, with the native dialog answered by the test, then Save
// location) in a fresh temporary directory, and following a real download into
// it: the partial file there, cancel and resume, the setting changed back while
// the job runs (the job keeps its destination), the catalog's path, and the
// earlier model left where it was. Invalid and unwritable locations are refused
// on screen. Then a file is imported with the import path's own Browse (the
// native dialog answered by the test), by typing, and refused when it is not
// GGUF; a gateway the shell cannot prove is local gets no picker. Finally the app is relaunched on the same data directory to prove
// the setting persists. Screenshots: storage-<theme>[-min].png and
// storage-error-*.png (with -section crops), storage-after-restart.png.
//
// Environment: ELECTRON_BIN, APP_DIR, GATEWAY_PORT, OUT_DIR, CERT_DIR (ca.pem,
// host.key, host.pem, untrusted.key, untrusted.pem), FIXTURE (a GGUF),
// STORAGE_ROOT (where the chosen storage directories are made; default the
// system temporary directory, never under the app's data directory), and the
// app's own environment (HERMES_GATEWAY_HOME, HERMES_PORT, HERMES_BIN,
// HERMES_WEB_ROOT, SSL_CERT_FILE) passed through.

import { createHash, randomBytes } from "node:crypto";
import { createWriteStream } from "node:fs";
import { chmod, mkdir, mkdtemp, readFile, readdir, realpath, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, sep } from "node:path";
import { _electron as electron } from "playwright";

import { ControlledHost } from "./controlled-host.mjs";

const required = (name) => {
  const value = process.env[name];
  if (!value) throw new Error(`${name} is required`);
  return value;
};

const ELECTRON_BIN = required("ELECTRON_BIN");
const APP_DIR = required("APP_DIR");
const GATEWAY = `http://127.0.0.1:${Number(required("GATEWAY_PORT"))}`;
const OUT_DIR = process.env.OUT_DIR ?? "desktop-real-downloads";
const CERT_DIR = required("CERT_DIR");
const FIXTURE = required("FIXTURE");
const HOME = required("HERMES_GATEWAY_HOME");
required("SSL_CERT_FILE");
const TIMEOUT = Number(process.env.RENDER_SETTLE_MS ?? 30000);
// Where the chosen storage directories are made: outside the app's data
// directory, as a mounted drive would be.
const STORAGE_ROOT = process.env.STORAGE_ROOT ?? tmpdir();
// A directory on a small, really full-able filesystem (a 1 MiB tmpfs the CI
// script mounts). Unset: the disk-full step is skipped and says so.
const DISKFULL_DIR = process.env.DISKFULL_DIR ?? "";

// A stand-in for a token in a link's query string. It must never reach the
// job list, the catalog, the panel or a log.
const SECRET = "e2e-secret-token-5f1c";

/** The panel's own text colour token: what the page actually paints. */
const PAINTED = { light: "#0f172a", dark: "#f1f5f9" };
const painted = (page) =>
  page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue("--text").trim().toLowerCase());

const failures = [];
function check(condition, message) {
  if (!condition) failures.push(message);
  console.log(`  [${condition ? "ok" : "FAIL"}] ${message}`);
  return condition;
}

/** `frontend/src/api/format.ts`'s `bytes`, so a caption can be checked exactly. */
function bytes(value) {
  if (value === null || value === undefined) return "—";
  if (value < 1024) return `${value} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let size = value / 1024;
  let unit = 0;
  while (size >= 1024 && unit < units.length - 1) {
    size /= 1024;
    unit += 1;
  }
  return `${size < 10 ? size.toFixed(2) : size.toFixed(size < 100 ? 1 : 0)} ${units[unit]}`;
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Poll `probe` until it returns true; record a failure with its last answer if it never does. */
async function waitFor(what, probe, timeout = TIMEOUT) {
  const deadline = Date.now() + timeout;
  let last;
  while (Date.now() < deadline) {
    last = await probe().catch((error) => `error: ${error}`);
    if (last === true) return true;
    await sleep(150);
  }
  check(false, `${what} (last: ${typeof last === "string" ? last : JSON.stringify(last)})`);
  return false;
}

async function api(path, init) {
  const response = await fetch(`${GATEWAY}${path}`, init);
  const text = await response.text();
  return { status: response.status, text, json: text ? JSON.parse(text) : null };
}
const jobs = async () => (await api("/api/v1/jobs")).json.data;
const job = async (id) => (await api(`/api/v1/jobs/${id}`)).json;
const models = async () => (await api("/api/v1/models")).json.data ?? [];

/** Every file under `dir`, recursively. */
async function walk(dir) {
  const out = [];
  for (const entry of await readdir(dir, { withFileTypes: true }).catch(() => [])) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) out.push(...(await walk(path)));
    else out.push(path);
  }
  return out;
}
const partialOf = async (file) => (await walk(HOME)).find((path) => path.endsWith(`/${file}.part`)) ?? null;

/**
 * What was seen, by the test's own samplers, for the report: every distinct
 * stage the job API returned and every distinct phase the table showed, per
 * job. Used to say honestly which transient states were observed, never to
 * pass a check.
 */
const observed = { api: {}, ui: {} };
function note(bucket, id, value) {
  const list = (observed[bucket][id] ??= []);
  if (list[list.length - 1] !== value) list.push(value);
}
function stageOf(status) {
  if (status.state !== "running") return status.state;
  const stage = status.stage ?? {};
  if (stage.of !== "install") return stage.of ?? "running";
  if (stage.stage === "downloading") return `downloading ${stage.downloaded}/${stage.total ?? "?"}`;
  return stage.stage;
}

async function main() {
  await mkdir(OUT_DIR, { recursive: true });
  const fixture = await readFile(FIXTURE);
  const digest = createHash("sha256").update(fixture).digest("hex");
  const size = fixture.length;
  console.log(`== fixture: ${size} bytes, sha256 ${digest} ==`);

  const host = new ControlledHost({
    key: await readFile(join(CERT_DIR, "host.key"), "utf8"),
    cert: await readFile(join(CERT_DIR, "host.pem"), "utf8"),
  });
  const untrusted = new ControlledHost({
    key: await readFile(join(CERT_DIR, "untrusted.key"), "utf8"),
    cert: await readFile(join(CERT_DIR, "untrusted.pem"), "utf8"),
  });
  const hostPort = await host.listen();
  const untrustedPort = await untrusted.listen();
  const at = (port, path, secret = true) => `https://127.0.0.1:${port}${path}${secret ? `?token=${SECRET}` : ""}`;
  console.log(`== controlled host on :${hostPort}, untrusted host on :${untrustedPort} ==`);

  const log = createWriteStream(join(OUT_DIR, "desktop-real-downloads.log"));
  const env = { ...process.env };
  delete env.ELECTRON_RUN_AS_NODE;
  for (const own of ["ELECTRON_BIN", "APP_DIR", "GATEWAY_PORT", "OUT_DIR", "CERT_DIR", "FIXTURE", "STORAGE_ROOT", "DISKFULL_DIR"]) delete env[own];

  console.log("== desktop: real downloads from a controlled https host ==");
  const app = await electron.launch({ executablePath: ELECTRON_BIN, args: [APP_DIR], env, timeout: TIMEOUT * 2 });
  app.process().stdout?.pipe(log);
  app.process().stderr?.pipe(log);

  let sampling = true;
  let page;
  let persistDir = null;
  const samplers = [];
  try {
    page = await app.firstWindow({ timeout: TIMEOUT * 2 });
    const errors = [];
    page.on("pageerror", (err) => errors.push(String(err)));
    await page.waitForURL(`${GATEWAY}/**`, { timeout: TIMEOUT });
    check(page.url().startsWith(`${GATEWAY}/`), `the main window is the Gateway's panel (${page.url()})`);
    await page.getByText("Dashboard", { exact: true }).first().waitFor({ timeout: TIMEOUT });

    // The samplers: the job API and the table, a few times a second, for the
    // report of what was actually observed.
    samplers.push(
      (async () => {
        while (sampling) {
          for (const entry of (await jobs().catch(() => [])) ?? []) {
            if (entry.kind === "download") note("api", entry.id, stageOf(entry.status));
          }
          await sleep(100);
        }
      })(),
      (async () => {
        while (sampling) {
          const rows = await page
            .evaluate(() =>
              [...document.querySelectorAll("tr.pending-row")].map((row) => ({
                job: row.getAttribute("data-job"),
                phase: [...row.classList].find((c) => c.startsWith("pending-row--"))?.slice(13),
              })),
            )
            .catch(() => []);
          for (const row of rows) note("ui", row.job, row.phase);
          await sleep(120);
        }
      })(),
    );

    await page.goto(`${GATEWAY}/#/models`, { waitUntil: "domcontentloaded" });
    await page.getByText("Models", { exact: true }).first().waitFor({ timeout: TIMEOUT });

    for (const theme of ["light", "dark"]) {
      await setTheme(app, page, theme);
      console.log(`  -- real downloads (${theme}) --`);
      await scenario({ app, page, host, untrusted, at, hostPort, untrustedPort, fixture, digest, size, theme });
      const colour = await painted(page);
      check(colour === PAINTED[theme], `${theme}: the panel painted the ${theme} theme (--text ${colour})`);
    }

    // A location saved now must still be the setting after a restart.
    persistDir = await mkdtemp(join(STORAGE_ROOT, "lw-storage-persist-"));
    const saved = await putStorage(persistDir);
    check(saved.status === 200 && saved.json?.custom === persistDir, `a location saved before a restart is accepted (${saved.status})`);

    // Nothing anywhere repeats the link's token: not the jobs, the catalog,
    // the panel's text, the app's log or any file the Gateway wrote.
    const exposed = [
      ["the job list", (await api("/api/v1/jobs")).text],
      ["the catalog listing", (await api("/api/v1/models")).text],
      ["the Models page", await page.locator("body").innerText()],
    ];
    for (const path of await walk(HOME)) {
      if (/\.(gguf|part)$/.test(path)) continue;
      const info = await stat(path);
      if (info.size > 32 * 1024 * 1024) continue;
      exposed.push([path.slice(HOME.length + 1), await readFile(path, "utf8").catch(() => "")]);
    }
    for (const [where, text] of exposed) {
      if (text.includes(SECRET)) check(false, `the link's token leaked into ${where}`);
    }
    check(exposed.every(([, text]) => !text.includes(SECRET)), `the link's token appears in none of ${exposed.length} places checked`);
    check(errors.length === 0, `no uncaught page error${errors.length ? ` (${errors[0]})` : ""}`);
  } catch (err) {
    failures.push(err instanceof Error ? err.stack ?? err.message : String(err));
    console.log(`  [FAIL] ${err}`);
    await page?.screenshot({ path: join(OUT_DIR, "real-failure.png") }).catch(() => {});
  } finally {
    sampling = false;
    await Promise.allSettled(samplers);
    await app.close().catch(() => {});
    await host.close();
    await untrusted.close();
    log.end();
  }

  if (persistDir) await persistence(env, persistDir);

  // The app's log is checked after it has closed, so it is complete.
  const appLog = await readFile(join(OUT_DIR, "desktop-real-downloads.log"), "utf8").catch(() => "");
  check(!appLog.includes(SECRET), "the app's own log never repeats the link's token");

  await writeFile(
    join(OUT_DIR, "observed.json"),
    JSON.stringify({ fixture: { bytes: size, sha256: digest }, requests: host.requests, observed }, null, 2),
  );
  if (failures.length) {
    console.error(`\n${failures.length} real-download check(s) failed:`);
    for (const f of failures) console.error(`  - ${f}`);
    process.exit(1);
  }
  console.log("All real-download checks passed.");
}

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
}

async function scenario({ app, page, host, untrusted, at, hostPort, untrustedPort, digest, size, theme, fixture }) {
  const T = (message) => `${theme}: ${message}`;
  const shoot = (name) => page.screenshot({ path: join(OUT_DIR, `real-${name}-${theme}.png`) });
  const row = (id) => page.locator(`tr.pending-row[data-job="${id}"]`);
  const pill = (id, label) => row(id).getByText(label, { exact: true });
  const known = new Set((await jobs()).map((entry) => entry.id));

  /** Start a download the way a person does: the Models page's Add model form. */
  async function startFromPanel({ url, sha256, alias }) {
    await page.getByRole("button", { name: "Add model" }).click();
    await page.locator("#model-url").waitFor({ timeout: TIMEOUT });
    await page.locator("#model-alias").fill(alias ?? "");
    await page.locator("#model-url").fill(url);
    await page.locator("#model-sha").fill(sha256 ?? "");
    await page.getByRole("button", { name: "Download from link" }).click();
    // The form closes once the Gateway has accepted the job.
    await page.locator("#model-url").waitFor({ state: "detached", timeout: TIMEOUT });
  }

  /** The id of the job a start just created, found by the file name it names. */
  async function newJob(file) {
    let id = null;
    await waitFor(T(`the Gateway lists a job for ${file}`), async () => {
      const found = (await jobs()).find((entry) => !known.has(entry.id) && entry.subject?.name === file);
      if (found) id = found.id;
      return found ? true : "no job yet";
    });
    if (id !== null) known.add(id);
    return id;
  }

  /** The job's current downloading numbers, when it is downloading. */
  const downloading = async (id) => {
    const stage = (await job(id)).status?.stage;
    return stage?.of === "install" && stage.stage === "downloading" ? stage : null;
  };

  /**
   * Whether the row shows exactly what the job reports right now: the Downloading
   * status, the percentage on the bar, and the caption's bytes. Read from a
   * fresh job each time, and only passes when the two agree.
   */
  async function rowShowsJob(id) {
    const stage = await downloading(id);
    if (!stage) return `not downloading: ${JSON.stringify((await job(id)).status)}`;
    if ((await pill(id, "Downloading").count()) !== 1) return "no Downloading status in the row";
    const bar = row(id).getByRole("progressbar");
    const now = await bar.getAttribute("aria-valuenow");
    const caption = (await row(id).locator(".progress-caption").innerText()).trim();
    if (stage.total === null) {
      const want = `${bytes(stage.downloaded)} downloaded · size unknown`;
      if (now !== null) return `an unknown size has a determinate bar (${now})`;
      return caption === want ? true : `caption “${caption}”, job says “${want}”`;
    }
    const percent = Math.floor((stage.downloaded * 100) / stage.total);
    const want = `${bytes(stage.downloaded)} of ${bytes(stage.total)} · ${percent}%`;
    if (now !== String(percent)) return `bar at ${now}, job at ${percent}%`;
    return caption === want ? true : `caption “${caption}”, job says “${want}”`;
  }

  const settledAs = (id, state) => async () => {
    const status = (await job(id)).status;
    return status.state === state ? true : JSON.stringify(status);
  };

  async function dismiss(id) {
    await row(id).getByRole("button", { name: /^Dismiss / }).click();
    await waitFor(T(`the dismissed row ${id} goes`), async () => (await row(id).count()) === 0);
  }

  async function installedRow(alias) {
    return page.locator("tbody tr:not(.pending-row)", { hasText: alias }).first();
  }

  // --- 1. a known size: progress, one-at-a-time, window sizes, completion ----
  const knownPath = `/m/known-${theme}.gguf`;
  const knownFile = `known-${theme}.gguf`;
  const knownAlias = `e2e-known-${theme}`;
  const quarter = Math.floor(size * 0.25);
  host.route(knownPath, fixture, { allowed: quarter });
  await startFromPanel({ url: at(hostPort, knownPath), sha256: digest, alias: knownAlias });
  const knownId = await newJob(knownFile);
  await host.until("the first quarter to be sent", () => host.requestsFor(knownPath)[0]?.sent === quarter, TIMEOUT);
  await waitFor(T("the job reports downloaded bytes"), async () => ((await downloading(knownId))?.downloaded ?? 0) > 0 || "none yet");
  check(await waitFor(T("the row shows the job's progress"), () => rowShowsJob(knownId)), T("the row shows Downloading, the bar and the bytes the job reports"));
  const first = await downloading(knownId);
  check(first.total === size, T(`the job knows the total from the response (${first.total} of ${size})`));
  check(first.downloaded > 0 && first.downloaded <= quarter, T(`the job reports ${first.downloaded} bytes, no more than the host sent (${quarter})`));
  await row(knownId).getByRole("button", { name: /^Cancel the download of / }).waitFor({ timeout: TIMEOUT });
  check(await row(knownId).getByRole("button", { name: /^Cancel the download of / }).isEnabled(), T("a running download offers a usable Cancel"));
  await shoot("downloading");

  // The one-install-at-a-time rule, through the panel: a second download is
  // refused by the Gateway and never reaches the host.
  const busyPath = `/m/busy-${theme}.gguf`;
  host.route(busyPath, fixture);
  await startFromPanel({ url: at(hostPort, busyPath, false) });
  const busyId = await newJob(`busy-${theme}.gguf`);
  await waitFor(T("the second download is refused"), settledAs(busyId, "failed"));
  const busy = (await job(busyId)).status;
  check(busy.error?.code === "model_operation_in_progress", T(`the refusal is model_operation_in_progress (${busy.error?.code})`));
  await waitFor(T("the refused row says Failed"), async () => (await pill(busyId, "Failed").count()) === 1);
  const busyText = await row(busyId).innerText();
  check(busyText.includes(busy.error.message), T(`the row shows the Gateway's own message (“${busy.error.message}”)`));
  check(host.requestsFor(busyPath).length === 0, T("the refused download never contacted the host"));
  check(((await downloading(knownId))?.downloaded ?? 0) >= first.downloaded, T("the first download is unaffected by the refusal"));
  await shoot("one-at-a-time");
  await dismiss(busyId);

  // Further, and the bar follows.
  const most = Math.floor(size * 0.6);
  host.allow(knownPath, most);
  await host.until("60% to be sent", () => host.requestsFor(knownPath)[0]?.sent === most, TIMEOUT);
  await waitFor(T("the job reports more bytes"), async () => ((await downloading(knownId))?.downloaded ?? 0) > first.downloaded || "not yet");
  check(await waitFor(T("the row follows the job"), () => rowShowsJob(knownId)), T("the row follows the job as it advances"));
  const second = await downloading(knownId);
  check(second.downloaded > first.downloaded, T(`downloaded bytes increase (${first.downloaded} → ${second.downloaded})`));

  // The smallest window the app allows, and back.
  await resizeMain(app, 960, 640);
  await waitFor(T("the window shrinks to its minimum"), async () => (await page.evaluate(() => window.innerWidth)) <= 960 || "still wide");
  const fit = await row(knownId).evaluate((tr) => {
    const caption = tr.querySelector(".progress-caption");
    const bar = tr.querySelector('[role="progressbar"]');
    const box = bar.getBoundingClientRect();
    // "Visible" means inside the part of the table its scroll box shows, not
    // merely rendered: a cell scrolled out of view is in the DOM all the same.
    const scroller = tr.closest(".scroll-x");
    const view = scroller.getBoundingClientRect();
    const inView = (el) => {
      if (!el) return false;
      const r = el.getBoundingClientRect();
      return r.width > 0 && r.left >= view.left - 1 && r.right <= view.right + 1;
    };
    const status = [...tr.querySelectorAll("td")].find((td) => td.textContent.trim() === "Downloading");
    return {
      captionClipped: caption.scrollWidth > caption.clientWidth + 1,
      barWidth: box.width,
      statusVisible: inView(status?.firstElementChild ?? status),
      cancelVisible: inView(tr.querySelector("button[aria-label^='Cancel the download']")),
      // For the record: how wide the table wants to be against what it has.
      table: { scrollWidth: scroller.scrollWidth, clientWidth: scroller.clientWidth },
      columns: [...tr.closest("table").querySelectorAll("thead th")].map((th) => Math.round(th.getBoundingClientRect().width)),
    };
  });
  console.log(`  ${theme}: at 960×640 the table needs ${fit.table.scrollWidth}px of ${fit.table.clientWidth}px; columns ${fit.columns.join(", ")}`);
  check(!fit.captionClipped, T("at 960×640 the caption is not clipped"));
  check(fit.barWidth >= 60, T(`at 960×640 the bar keeps a readable width (${Math.round(fit.barWidth)}px)`));
  check(fit.statusVisible, T("at 960×640 the Downloading status is on screen, not scrolled out of view"));
  check(fit.cancelVisible, T("at 960×640 Cancel is on screen, not scrolled out of view"));
  await shoot("downloading-960x640");
  await resizeMain(app, 1440, 900);

  // To the end: success, and the installed row in its place.
  host.allow(knownPath);
  await waitFor(T("the download succeeds"), settledAs(knownId, "succeeded"), TIMEOUT * 2);
  const knownModel = (await job(knownId)).status.model;
  check(!!knownModel, T(`the job names the model it produced (${knownModel})`));
  await waitFor(T("the pending row gives way"), async () => (await row(knownId).count()) === 0);
  const installed = await installedRow(knownAlias);
  await waitFor(T("the installed row appears"), async () => (await installed.count()) === 1);
  check((await installed.innerText()).includes("Available"), T("the installed row says Available"));
  const record = (await models()).find((model) => model.id === knownModel);
  check(record?.sha256 === digest, T("the catalog holds the exact bytes served (sha256 matches)"));
  check(record?.verified === true && /digest you supplied/.test(record?.integrity_label ?? ""), T(`the catalog records it as verified (${record?.integrity_label})`));
  check(record?.alias === knownAlias, T(`the catalog has the alias given in the form (${record?.alias})`));
  check(record?.bytes === size, T(`the catalog records ${record?.bytes} bytes`));
  await shoot("completed");

  // --- 2. a host that has not answered yet: Preparing, then cancelled -------
  const holdPath = `/m/hold-${theme}.gguf`;
  host.route(holdPath, fixture, { holdHeaders: true });
  await startFromPanel({ url: at(hostPort, holdPath) });
  const holdId = await newJob(`hold-${theme}.gguf`);
  await host.until("the held request to arrive", () => host.requestsFor(holdPath).length === 1, TIMEOUT);
  await waitFor(T("the job is resolving while the host has not answered"), async () => stageOf((await job(holdId)).status) === "resolving" || stageOf((await job(holdId)).status));
  check(await waitFor(T("the row says Preparing"), async () => (await pill(holdId, "Preparing").count()) === 1), T("a job the host has not answered yet says Preparing"));
  await shoot("preparing");
  await row(holdId).getByRole("button", { name: /^Cancel the download of / }).click();
  check(await waitFor(T("a download stalled before its first byte is cancelled"), settledAs(holdId, "cancelled")), T("Cancel stops a download whose host has not answered"));
  check(await waitFor(T("the stalled row says Cancelled"), async () => (await pill(holdId, "Cancelled").count()) === 1), T("the row says Cancelled"));
  await host.until("the held connection to close", () => host.requestsFor(holdPath)[0]?.closedEarly === true, TIMEOUT);
  check(true, T("the Gateway closed the held connection"));
  await dismiss(holdId);

  // --- 3. cancelled mid-transfer, then resumed from the partial file --------
  const resumePath = `/m/resume-${theme}.gguf`;
  const resumeFile = `resume-${theme}.gguf`;
  const part = Math.floor(size * 0.4);
  host.route(resumePath, fixture, { allowed: part });
  await startFromPanel({ url: at(hostPort, resumePath), sha256: digest });
  const cancelId = await newJob(resumeFile);
  await host.until("40% to be sent", () => host.requestsFor(resumePath)[0]?.sent === part, TIMEOUT);
  check(await waitFor(T("the row shows the job's progress before cancelling"), () => rowShowsJob(cancelId)), T("the row matches the job before Cancel"));
  // Held at 40%: no more bytes will come, so this is a stalled transfer.
  await row(cancelId).getByRole("button", { name: /^Cancel the download of / }).click();
  check(await waitFor(T("the held transfer is cancelled"), settledAs(cancelId, "cancelled")), T("Cancel stops a transfer the host has stalled"));
  check(await waitFor(T("the row says Cancelled"), async () => (await pill(cancelId, "Cancelled").count()) === 1), T("the row says Cancelled"));
  check((await row(cancelId).innerText()).includes("partial download is kept"), T("and that the partial download is kept"));
  await shoot("cancelled");
  const partial = await partialOf(resumeFile);
  const kept = partial ? (await stat(partial)).size : 0;
  check(kept > 0 && kept <= part, T(`the partial file is kept on disk (${kept} bytes)`));

  host.allow(resumePath, Math.floor(size * 0.8));
  await startFromPanel({ url: at(hostPort, resumePath), sha256: digest });
  const resumeId = await newJob(resumeFile);
  await host.until("the resumed request", () => host.requestsFor(resumePath).length === 2, TIMEOUT);
  const again = host.requestsFor(resumePath)[1];
  check(again.range === `bytes=${kept}-`, T(`the retry asks for the rest (${again.range}, partial ${kept})`));
  check(again.status === 206, T(`the host answers 206 Partial Content (${again.status})`));
  await waitFor(T("the resumed job reports progress"), async () => ((await downloading(resumeId))?.downloaded ?? 0) > kept || "not yet");
  check(await waitFor(T("the resumed row shows the job's progress"), () => rowShowsJob(resumeId)), T("the resumed row matches the job"));
  host.allow(resumePath);
  check(await waitFor(T("the resumed download succeeds"), settledAs(resumeId, "succeeded"), TIMEOUT * 2), T("the resumed download completes"));
  check(again.sent === size - kept, T(`only the missing ${size - kept} bytes were fetched again (${again.sent})`));
  const resumedModel = (await job(resumeId)).status.model;
  const resumed = (await models()).find((model) => model.id === resumedModel);
  check(resumed?.sha256 === digest && resumed?.verified === true, T("the resumed file passes the digest check"));
  // The alias given to the first download is not carried into later ones.
  check(resumed && (resumed.alias ?? null) === null, T(`a download started with no alias gets none (${resumed?.alias})`));
  const reports = (observed.api[resumeId] ?? []).filter((s) => s.startsWith("downloading "));
  const lowest = Math.min(...reports.map((s) => Number(s.split(" ")[1].split("/")[0])));
  check(reports.length === 0 || lowest >= kept, T(`the resumed job never reported fewer bytes than were kept (lowest ${lowest})`));
  await dismiss(cancelId);

  // --- 4. no Content-Length: an indeterminate bar ---------------------------
  const unknownPath = `/m/unknown-${theme}.gguf`;
  const unknownAlias = `e2e-unknown-${theme}`;
  const some = 2 * 1024 * 1024;
  host.route(unknownPath, fixture, { chunked: true, allowed: some });
  await startFromPanel({ url: at(hostPort, unknownPath), alias: unknownAlias });
  const unknownId = await newJob(`unknown-${theme}.gguf`);
  await host.until("2 MiB to be sent", () => host.requestsFor(unknownPath)[0]?.sent === some, TIMEOUT);
  check(await waitFor(T("the row shows an unknown size as such"), () => rowShowsJob(unknownId)), T("an unknown size shows an indeterminate bar and the bytes downloaded"));
  check((await downloading(unknownId))?.total === null, T("the job reports no total"));
  await shoot("unknown-size");
  host.allow(unknownPath);
  check(await waitFor(T("the unknown-size download succeeds"), settledAs(unknownId, "succeeded"), TIMEOUT * 2), T("the unknown-size download completes"));
  const unknownModel = (await job(unknownId)).status.model;
  const unknownRecord = (await models()).find((model) => model.id === unknownModel);
  check(unknownRecord?.sha256 === digest, T("the unknown-size file arrived whole (sha256 matches)"));
  check(unknownRecord?.verified === false && /not verified/.test(unknownRecord?.integrity_label ?? ""), T(`with no digest given it is recorded, not called verified (${unknownRecord?.integrity_label})`));
  await waitFor(T("the unknown-size model is listed"), async () => (await (await installedRow(unknownAlias)).count()) === 1);

  // --- 5. the connection is cut: Failed, then resumed -----------------------
  const dropPath = `/m/drop-${theme}.gguf`;
  const dropFile = `drop-${theme}.gguf`;
  const cutAt = Math.floor(size * 0.45);
  const dropRoute = host.route(dropPath, fixture, { dropAt: cutAt });
  await startFromPanel({ url: at(hostPort, dropPath), sha256: digest });
  const dropId = await newJob(dropFile);
  check(await waitFor(T("an interrupted transfer fails"), settledAs(dropId, "failed")), T("a transfer cut mid-way fails"));
  const dropStatus = (await job(dropId)).status;
  check(dropStatus.error?.code === "download_failed", T(`as download_failed (${dropStatus.error?.code})`));
  check(host.requestsFor(dropPath)[0]?.cut === true, T("the host really cut the connection"));
  await waitFor(T("the interrupted row says Failed"), async () => (await pill(dropId, "Failed").count()) === 1);
  check((await row(dropId).innerText()).includes(dropStatus.error.message), T(`the row shows the Gateway's message (“${dropStatus.error.message}”)`));
  await shoot("interrupted");
  const dropPartial = await partialOf(dropFile);
  const dropKept = dropPartial ? (await stat(dropPartial)).size : 0;
  check(dropKept > 0 && dropKept <= cutAt, T(`the bytes before the cut are kept (${dropKept})`));
  dropRoute.dropAt = null;
  await startFromPanel({ url: at(hostPort, dropPath), sha256: digest });
  const dropRetry = await newJob(dropFile);
  check(await waitFor(T("the retried download succeeds"), settledAs(dropRetry, "succeeded"), TIMEOUT * 2), T("downloading it again completes"));
  const retryRequest = host.requestsFor(dropPath)[1];
  check(retryRequest?.range === `bytes=${dropKept}-` && retryRequest?.status === 206, T(`and resumes from the cut (${retryRequest?.range})`));
  const dropModel = (await job(dropRetry)).status.model;
  const dropRecord = (await models()).find((model) => model.id === dropModel);
  check(dropRecord?.sha256 === digest, T("the resumed file passes the digest check"));
  await dismiss(dropId);

  // --- 6. a host the CA did not sign: refused -------------------------------
  const badPath = `/m/untrusted-${theme}.gguf`;
  untrusted.route(badPath, fixture);
  const tlsBefore = untrusted.tlsErrors;
  await startFromPanel({ url: at(untrustedPort, badPath) });
  const badId = await newJob(`untrusted-${theme}.gguf`);
  check(await waitFor(T("a download from an untrusted host fails"), settledAs(badId, "failed")), T("a host whose certificate is not trusted is refused"));
  check(untrusted.requests.length === 0, T("no request ever reached the untrusted host"));
  check(untrusted.tlsErrors > tlsBefore, T("the refusal happened in the TLS handshake"));
  await waitFor(T("the untrusted row says Failed"), async () => (await pill(badId, "Failed").count()) === 1);
  await shoot("untrusted");
  await dismiss(badId);

  // --- 7. bytes that do not match the digest: refused and removed -----------
  const corruptPath = `/m/corrupt-${theme}.gguf`;
  const corruptFile = `corrupt-${theme}.gguf`;
  host.route(corruptPath, fixture);
  await startFromPanel({ url: at(hostPort, corruptPath), sha256: "0".repeat(64) });
  const corruptId = await newJob(corruptFile);
  check(await waitFor(T("a digest mismatch fails"), settledAs(corruptId, "failed"), TIMEOUT * 2), T("bytes that do not match the digest are refused"));
  check((await job(corruptId)).status.error?.code === "download_corrupt", T(`as download_corrupt (${(await job(corruptId)).status.error?.code})`));
  check((await partialOf(corruptFile)) === null, T("and no partial is left for a resume to inherit"));
  check(!(await walk(HOME)).some((path) => path.endsWith(`/${corruptFile}`)), T("and nothing is put in the models directory"));
  await waitFor(T("the corrupt row says Failed"), async () => (await pill(corruptId, "Failed").count()) === 1);
  await shoot("corrupt");
  await dismiss(corruptId);

  // --- 8. a custom model storage location ----------------------------------
  await storageScenario({ app, page, host, at, hostPort, fixture, digest, size, theme, T, shoot, row, pill, startFromPanel, newJob, downloading, rowShowsJob, settledAs, dismiss });

  // --- 9. importing a file already on this machine ---------------------------
  await importScenario({ app, page, fixture, theme, T, row, pill, newJob, settledAs, dismiss });

  // --- 10. a really full disk (CI only: a tiny tmpfs the script mounts) -----
  if (DISKFULL_DIR && theme === "light") {
    await diskFullScenario({ page, host, at, hostPort, T, row, pill, startFromPanel, newJob, settledAs, dismiss });
  } else if (theme === "light") {
    console.log("  NOT RUN: the real disk-full step (DISKFULL_DIR is not set; the CI script mounts a tmpfs for it)");
  }

  check((await page.locator("tr.pending-row").count()) === 0, T("every outcome is settled and put away"));
  await shoot("final");
}

/** `GET /api/v1/gateway/storage`. */
const storage = async () => (await api("/api/v1/gateway/storage")).json;
/** `PUT /api/v1/gateway/storage` from this process, which is on the gateway's loopback. */
const putStorage = (path) =>
  api("/api/v1/gateway/storage", {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ path }),
  });
const sha256Of = async (path) => createHash("sha256").update(await readFile(path)).digest("hex");
const exists = (path) => stat(path).then(() => true, () => false);
/** Whether `path` is inside `dir`, comparing the real paths of both. */
async function inside(path, dir) {
  const real = await realpath(dir).catch(() => dir);
  return [dir, real].some((root) => path === root || path.startsWith(`${root}${sep}`));
}

/** Open the Add model form if it is closed; close it if asked. */
async function addForm(page, open) {
  const isOpen = (await page.locator("#model-url").count()) > 0;
  if (isOpen !== open) await page.getByRole("button", { name: "Add model" }).click();
  if (open) await page.locator("#storage-path").waitFor({ timeout: TIMEOUT });
  else await page.locator("#model-url").waitFor({ state: "detached", timeout: TIMEOUT });
}

/**
 * Choose a directory with the real Save location control, and watch a real
 * download land there: its partial file, cancel and resume, a setting changed
 * mid-transfer, the catalog's path, and the models that were already installed.
 * Ends with the default restored, so the next pass starts where this one did.
 */
async function storageScenario(ctx) {
  const { app, page, host, at, hostPort, fixture, digest, size, theme, T, row, startFromPanel, newJob, downloading, rowShowsJob, settledAs, dismiss } = ctx;
  const section = page.locator("section.storage-location");
  const shot = async (name) => {
    await section.scrollIntoViewIfNeeded();
    await page.screenshot({ path: join(OUT_DIR, `${name}.png`) });
    await section.screenshot({ path: join(OUT_DIR, `${name}-section.png`) });
  };
  const danger = section.locator(".notice--danger");
  const info = section.locator(".notice--info");

  const custom = await mkdtemp(join(STORAGE_ROOT, `lw-storage-${theme}-`));
  const before = await storage();
  check(before?.custom === null, T(`the storage location starts at the default (${before?.effective})`));
  check(typeof before?.effective === "string" && (await inside(before.effective, HOME)), T("the default location is under the app's own data directory"));
  const earlier = (await models()).find((model) => model.alias === `e2e-known-${theme}`);
  check(!!earlier && (await inside(earlier.path, HOME)), T(`a model downloaded earlier sits in the default location (${earlier?.path})`));

  await addForm(page, true);
  await waitFor(T("the field shows the effective location"), async () => (await page.locator("#storage-path").inputValue()) === before.effective || (await page.locator("#storage-path").inputValue()));
  check((await page.locator("#storage-path").getAttribute("placeholder")) === "/mnt/model-storage", T("the placeholder is only an example"));
  check((await section.getByText("Future downloads are saved here. Existing models stay in place.", { exact: true }).count()) === 1, T("the helper text says what the setting does"));

  // A relative path: refused, in words, and nothing is saved.
  await page.locator("#storage-path").fill("relative/models");
  await page.getByRole("button", { name: "Save location" }).click();
  check(await waitFor(T("a relative path is refused on screen"), async () => (await danger.count()) > 0 || "no error shown"), T("a relative path is refused with a visible error"));
  const relative = await putStorage("relative/models");
  check(relative.status === 400 && relative.json?.error?.code === "storage_path_not_absolute", T(`the gateway refuses it as storage_path_not_absolute (${relative.status} ${relative.json?.error?.code})`));
  check((await storage()).custom === null, T("a refused path is not saved"));
  await shot(`storage-error-relative-${theme}`);

  // A directory the gateway cannot write to.
  if (process.getuid?.() === 0) {
    console.log(`  ${theme}: running as root, so a read-only directory is writable; the unwritable check is skipped`);
  } else {
    const locked = await mkdtemp(join(STORAGE_ROOT, `lw-locked-${theme}-`));
    await chmod(locked, 0o555);
    await page.locator("#storage-path").fill(locked);
    await page.getByRole("button", { name: "Save location" }).click();
    check(await waitFor(T("an unwritable directory is refused on screen"), async () => /writ/i.test((await danger.allInnerTexts()).join(" ")) || (await danger.allInnerTexts()).join(" | ")), T("an unwritable directory is refused with a visible error"));
    const refused = await putStorage(locked);
    check(refused.status === 400 && refused.json?.error?.code === "storage_path_not_writable", T(`the gateway refuses it as storage_path_not_writable (${refused.status} ${refused.json?.error?.code})`));
    check((await storage()).custom === null, T("an unwritable path is not saved"));
    await shot(`storage-error-unwritable-${theme}`);
    await chmod(locked, 0o755);
    await rm(locked, { recursive: true, force: true });
  }

  // Browse: the app started its own Gateway, so the shell can prove it shares
  // the Gateway's machine and offers the picker. The native dialog is replaced
  // with one that answers the test's directory; everything after is real.
  await app.evaluate(({ dialog }, dir) => {
    dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [dir] });
  }, custom);
  const browse = section.getByRole("button", { name: "Browse" });
  check(await waitFor(T("Browse is offered for a Gateway on this machine"), async () => (await browse.count()) === 1 || "no Browse button"), T("Browse is offered when the Gateway runs on this machine"));
  await browse.click();
  await waitFor(T("the picked directory fills the field"), async () => (await page.locator("#storage-path").inputValue()) === custom || (await page.locator("#storage-path").inputValue()));
  await page.getByRole("button", { name: "Save location" }).click();
  check(await waitFor(T("the save is confirmed"), async () => (await info.count()) === 1 || (await danger.allInnerTexts()).join(" | ") || "nothing yet"), T("Save location confirms the new location"));
  const chosen = await storage();
  check(chosen?.custom === custom && chosen?.effective === custom, T(`the Gateway now saves downloads in the chosen directory (${chosen?.effective})`));
  check(chosen?.state === "ok", T(`the chosen directory is usable (${chosen?.state})`));
  check(chosen?.staging === join(custom, ".lightweight-partial"), T(`partial downloads are kept inside it (${chosen?.staging})`));
  await shot(`storage-${theme}`);

  // The smallest window the app allows: nothing in the control is clipped.
  await resizeMain(app, 960, 640);
  await waitFor(T("the window shrinks to its minimum"), async () => (await page.evaluate(() => window.innerWidth)) <= 960 || "still wide");
  await section.scrollIntoViewIfNeeded();
  const fit = await section.evaluate((el) => {
    const box = el.getBoundingClientRect();
    const controls = [...el.querySelectorAll("input, button")].map((c) => c.getBoundingClientRect());
    return {
      clipped: controls.some((r) => r.width === 0 || r.right > box.right + 1 || r.left < box.left - 1),
      overflow: el.scrollWidth > el.clientWidth + 1,
      input: Math.round(el.querySelector("#storage-path").getBoundingClientRect().width),
    };
  });
  check(!fit.clipped && !fit.overflow, T(`at 960×640 no storage control is clipped (${JSON.stringify(fit)})`));
  check(fit.input >= 200, T(`at 960×640 the path field keeps a usable width (${fit.input}px)`));
  await shot(`storage-${theme}-min`);
  await resizeMain(app, 1440, 900);
  await addForm(page, false);

  // A real download into it, held part-way.
  const path = `/m/custom-${theme}.gguf`;
  const file = `custom-${theme}.gguf`;
  const alias = `e2e-custom-${theme}`;
  const part = Math.floor(size * 0.3);
  const staged = join(custom, ".lightweight-partial", `${file}.part`);
  host.route(path, fixture, { allowed: part });
  await startFromPanel({ url: at(hostPort, path), sha256: digest, alias });
  const firstId = await newJob(file);
  await host.until("30% to be sent", () => host.requestsFor(path)[0]?.sent === part, TIMEOUT);
  check(await waitFor(T("the row shows the job's progress for the custom location"), () => rowShowsJob(firstId)), T("the progress row works for a download into the chosen directory"));
  check(await waitFor(T("the partial file is in the chosen directory"), async () => (await exists(staged)) || "not there"), T(`the partial download is kept in the chosen directory (${staged})`));
  check((await partialOf(file)) === null, T("and not in the default location"));
  await page.screenshot({ path: join(OUT_DIR, `storage-downloading-${theme}.png`) });

  // Cancel: the partial stays where it is.
  await row(firstId).getByRole("button", { name: /^Cancel the download of / }).click();
  check(await waitFor(T("the custom-location download is cancelled"), settledAs(firstId, "cancelled")), T("Cancel stops a download into the chosen directory"));
  const kept = (await stat(staged).catch(() => ({ size: 0 }))).size;
  check(kept > 0 && kept <= part, T(`the partial file stays in the chosen directory after Cancel (${kept} bytes)`));
  await dismiss(firstId);

  // Resume, and change the setting while it runs: the job keeps its destination.
  const most = Math.floor(size * 0.7);
  host.allow(path, most);
  await startFromPanel({ url: at(hostPort, path), sha256: digest, alias });
  const resumeId = await newJob(file);
  await host.until("the resumed request", () => host.requestsFor(path).length === 2, TIMEOUT);
  const again = host.requestsFor(path)[1];
  check(again.range === `bytes=${kept}-` && again.status === 206, T(`the retry resumes from the partial in the chosen directory (${again.range}, ${again.status})`));
  await host.until("70% to be sent", () => host.requestsFor(path)[1]?.sent === most - kept, TIMEOUT);
  await waitFor(T("the resumed job reports progress"), async () => ((await downloading(resumeId))?.downloaded ?? 0) > kept || "not yet");
  const reset = await putStorage(null);
  check(reset.status === 200 && reset.json?.custom === null, T(`the setting returns to the default while the download runs (${reset.status})`));
  host.allow(path);
  check(await waitFor(T("the resumed download succeeds"), settledAs(resumeId, "succeeded"), TIMEOUT * 2), T("the resumed download completes"));

  const landed = join(custom, file);
  check(await exists(landed), T(`the finished file is in the directory chosen when the job started (${landed})`));
  check((await exists(landed)) && (await sha256Of(landed)) === digest, T("the file there is the exact bytes served (sha256 matches)"));
  check(!(await exists(staged)), T("the partial file is gone once the model is in place"));
  check(!(await walk(HOME)).some((p) => p.endsWith(`${sep}${file}`)), T("nothing was written to the default location, though the setting changed mid-transfer"));
  const model = (await job(resumeId)).status.model;
  const record = (await models()).find((entry) => entry.id === model);
  check(!!record && (await inside(record.path, custom)), T(`the catalog records the file in the chosen directory (${record?.path})`));
  check(record?.sha256 === digest && record?.verified === true, T("and records it as verified"));
  const still = (await models()).find((entry) => entry.id === earlier?.id);
  check(!!still && still.path === earlier?.path && still.state !== "missing", T(`the model installed earlier is untouched at its old path (${still?.path})`));
  check((await storage()).custom === null, T("the default location applies to the next download"));
  await waitFor(T("the finished custom-location row gives way"), async () => (await row(resumeId).count()) === 0);
  await page.screenshot({ path: join(OUT_DIR, `storage-completed-${theme}.png`) });
  return custom;
}

/**
 * Relaunch the app on the same data directory: the Gateway it starts must
 * still save downloads where the operator chose, the panel must show it, and
 * the catalog must still list the models in that directory.
 */
async function persistence(env, dir) {
  console.log("== desktop: the storage location survives a restart ==");
  // The first app stopped the Gateway it started; the new one must start its
  // own rather than attach to a survivor.
  await waitFor("the first Gateway has stopped", () => fetch(`${GATEWAY}/health`).then(() => "still answering", () => true));
  const log = createWriteStream(join(OUT_DIR, "desktop-real-downloads-restart.log"));
  const app = await electron.launch({ executablePath: ELECTRON_BIN, args: [APP_DIR], env, timeout: TIMEOUT * 2 });
  app.process().stdout?.pipe(log);
  app.process().stderr?.pipe(log);
  let page;
  try {
    page = await app.firstWindow({ timeout: TIMEOUT * 2 });
    await page.waitForURL(`${GATEWAY}/**`, { timeout: TIMEOUT });
    await page.getByText("Dashboard", { exact: true }).first().waitFor({ timeout: TIMEOUT });
    const after = await storage();
    check(after?.custom === dir && after?.effective === dir, `after a restart the Gateway still saves downloads in the chosen directory (${after?.effective})`);
    await page.goto(`${GATEWAY}/#/models`, { waitUntil: "domcontentloaded" });
    await page.getByText("Models", { exact: true }).first().waitFor({ timeout: TIMEOUT });
    await addForm(page, true);
    check(
      await waitFor("the field shows the saved location after a restart", async () => (await page.locator("#storage-path").inputValue()) === dir || (await page.locator("#storage-path").inputValue())),
      "after a restart the panel shows the saved location",
    );
    const placed = (await models()).filter((model) => model.alias?.startsWith("e2e-custom-"));
    check(placed.length === 2, `the catalog still lists both models downloaded into a chosen directory (${placed.length})`);
    for (const model of placed) {
      check(model.state !== "missing" && (await exists(model.path)), `${model.alias} is still at ${model.path}`);
    }
    await page.locator("section.storage-location").scrollIntoViewIfNeeded();
    await page.screenshot({ path: join(OUT_DIR, "storage-after-restart.png") });
    const reset = await putStorage(null);
    check(reset.status === 200 && reset.json?.custom === null, "the default location can be restored");
  } catch (err) {
    failures.push(err instanceof Error ? err.stack ?? err.message : String(err));
    console.log(`  [FAIL] ${err}`);
    await page?.screenshot({ path: join(OUT_DIR, "restart-failure.png") }).catch(() => {});
  } finally {
    await app.close().catch(() => {});
    log.end();
  }
}

/**
 * Replace the native open dialog in the main process with one that answers
 * `answer` (or throws when `answer` is "throw"), and records the options each
 * call was given. The dialog itself is the one thing substituted: the IPC,
 * the preload bridge, the panel and the Gateway's import are all real.
 */
async function answerDialog(app, answer) {
  await app.evaluate(({ dialog }, answer) => {
    globalThis.__lwDialogCalls = globalThis.__lwDialogCalls ?? [];
    dialog.showOpenDialog = async (...args) => {
      globalThis.__lwDialogCalls.push(args.length > 1 ? args[1] : args[0]);
      if (answer === "throw") throw new Error("the picker could not open");
      return answer;
    };
  }, answer);
}
const dialogCalls = (app) => app.evaluate(() => (globalThis.__lwDialogCalls ?? []).splice(0));

/**
 * The import path's Browse, in the real desktop app: the picker is offered for
 * the Gateway it started, filters for .gguf, fills the field with the chosen
 * absolute path, and leaves the field alone when cancelled or when it fails.
 * A typed path still works, the Gateway still refuses a file that is not GGUF,
 * and an import registers the file where it lies (nothing is copied into the
 * storage location). A gateway the shell cannot prove is on this machine gets
 * no picker and a note that the path is the gateway's.
 */
async function importScenario({ app, page, fixture, theme, T, row, pill, newJob, settledAs, dismiss }) {
  const form = page.locator("section.add-model");
  const pathField = page.locator("#model-path");
  const browse = form.getByRole("button", { name: "Browse for a .gguf file on this machine" });
  const shot = async (name) => {
    await form.scrollIntoViewIfNeeded();
    await page.screenshot({ path: join(OUT_DIR, `${name}.png`) });
    await form.screenshot({ path: join(OUT_DIR, `${name}-card.png`) });
  };

  // Two GGUF files outside every model directory, each with its own digest
  // (the same bytes twice would be the model already installed), and a file
  // that is not GGUF at all.
  const dir = await mkdtemp(join(STORAGE_ROOT, `lw-import-${theme}-`));
  const picked = join(dir, `picked-${theme}.gguf`);
  const typed = join(dir, `typed-${theme}.gguf`);
  const notGguf = join(dir, `notes-${theme}.gguf`);
  await writeFile(picked, Buffer.concat([fixture, randomBytes(64)]));
  await writeFile(typed, Buffer.concat([fixture, randomBytes(64)]));
  await writeFile(notGguf, "this is not a model\n");
  const storageBefore = (await storage())?.effective;

  await addForm(page, true);
  check((await form.getByText("Pinned models", { exact: false }).count()) === 0, T("the pinned list is not in Add a model"));
  for (const name of ["SmolLM2 135M Instruct", "LFM2 1.2B", "Qwen3 1.7B", "Gemma 3 1B Instruct"]) {
    check((await form.getByText(name, { exact: false }).count()) === 0, T(`${name} is not offered in Add a model`));
  }
  const pinnedApi = await api("/api/v1/catalog");
  check(pinnedApi.status === 200 && Array.isArray(pinnedApi.json?.data ?? pinnedApi.json), T(`the pinned catalog is still served by the API (${pinnedApi.status})`));
  check(await waitFor(T("Browse is offered beside the import path"), async () => (await browse.count()) === 1 || "no Browse"), T("Browse is offered beside the import path for a Gateway on this machine"));
  const placement = await page.evaluate(() => {
    const field = document.querySelector("#model-path").getBoundingClientRect();
    const button = [...document.querySelectorAll("section.add-model button")].find((b) => b.getAttribute("aria-label")?.startsWith("Browse for a .gguf"))?.getBoundingClientRect();
    const importButton = [...document.querySelectorAll("section.add-model button")].find((b) => b.textContent.trim() === "Import")?.getBoundingClientRect();
    return { right: button && button.left >= field.right - 1 && Math.abs(button.top + button.height / 2 - (field.top + field.height / 2)) < 4, below: importButton && importButton.top >= field.bottom - 1 };
  });
  check(placement.right === true, T(`Browse sits to the right of the import field (${JSON.stringify(placement)})`));
  check(placement.below === true, T("Import stays below the field"));
  const stack = await page.evaluate(() => {
    const top = (selector) => document.querySelector(selector)?.getBoundingClientRect().top ?? NaN;
    return { heading: top("section.add-model .card__title"), alias: top("#model-alias"), link: top("#model-url"), path: top("#model-path"), storage: top("#storage-path") };
  });
  check(stack.heading < stack.alias && stack.alias < stack.link && Math.abs(stack.link - stack.path) < 2 && stack.path < stack.storage, T(`heading, alias, then link and import side by side, then storage (${JSON.stringify(stack)})`));

  // Cancel: the field keeps what was typed.
  await pathField.fill("/keep/this/model.gguf");
  await answerDialog(app, { canceled: true, filePaths: [] });
  await browse.click();
  await sleep(300);
  check((await pathField.inputValue()) === "/keep/this/model.gguf", T("cancelling the picker leaves the field unchanged"));
  const [cancelCall] = await dialogCalls(app);
  check(JSON.stringify(cancelCall?.filters) === JSON.stringify([{ name: "GGUF models", extensions: ["gguf"] }]), T(`the picker filters for .gguf (${JSON.stringify(cancelCall?.filters)})`));
  check(cancelCall?.properties?.includes("openFile") && !cancelCall?.properties?.includes("openDirectory"), T(`the picker chooses one file (${JSON.stringify(cancelCall?.properties)})`));
  check(cancelCall?.defaultPath === "/keep/this/model.gguf", T(`the picker starts from the typed path (${cancelCall?.defaultPath})`));

  // A failing picker: nothing changes and nothing breaks.
  await answerDialog(app, "throw");
  await browse.click();
  await sleep(300);
  check((await pathField.inputValue()) === "/keep/this/model.gguf", T("a picker that fails leaves the field unchanged"));
  check((await form.locator(".notice--danger").count()) === 0, T("a picker that fails shows no error of its own"));
  await dialogCalls(app);

  // Select: the absolute path fills the field, then a real import.
  await answerDialog(app, { canceled: false, filePaths: [picked] });
  await browse.click();
  await waitFor(T("the picked file fills the field"), async () => (await pathField.inputValue()) === picked || (await pathField.inputValue()));
  await dialogCalls(app);
  await shot(`import-picked-${theme}`);

  // The smallest window: nothing in the card is clipped or scrolls sideways.
  await resizeMain(app, 960, 640);
  await waitFor(T("the window shrinks to its minimum"), async () => (await page.evaluate(() => window.innerWidth)) <= 960 || "still wide");
  const fit = await form.evaluate((el) => {
    const box = el.getBoundingClientRect();
    const controls = [...el.querySelectorAll("input, button")].map((c) => c.getBoundingClientRect());
    return {
      clipped: controls.some((r) => r.width === 0 || r.right > box.right + 1 || r.left < box.left - 1),
      overflow: el.scrollWidth > el.clientWidth + 1,
      path: Math.round(el.querySelector("#model-path").getBoundingClientRect().width),
      link: Math.round(el.querySelector("#model-url").getBoundingClientRect().width),
    };
  });
  check(!fit.clipped && !fit.overflow, T(`at 960×640 no Add a model control is clipped (${JSON.stringify(fit)})`));
  check(fit.path >= 180 && fit.link >= 180, T(`at 960×640 the link and import fields keep a usable width (${fit.path}px, ${fit.link}px)`));
  await shot(`import-picked-${theme}-min`);
  await resizeMain(app, 1440, 900);

  await page.locator("#model-alias").fill(`e2e-import-${theme}`);
  await form.getByRole("button", { name: "Import", exact: true }).click();
  await page.locator("#model-url").waitFor({ state: "detached", timeout: TIMEOUT });
  const pickedId = await newJob(`picked-${theme}.gguf`);
  check(await waitFor(T("the picked import finishes"), settledAs(pickedId, "succeeded")), T("the picked file is imported"));
  const pickedModel = await waitFor(T("the catalog lists the picked file"), async () => (await models()).some((m) => m.alias === `e2e-import-${theme}`) || "not listed")
    ? (await models()).find((m) => m.alias === `e2e-import-${theme}`)
    : null;
  const pickedReal = await realpath(picked);
  check(pickedModel?.path === pickedReal, T(`it is registered where it lies (${pickedModel?.path})`));
  check(pickedModel?.sha256 === (await sha256Of(picked)), T("it is hashed in place"));
  check(await exists(picked), T("the original file is still there"));
  check(!(await walk(storageBefore ?? HOME).catch(() => [])).some((p) => p.endsWith(`picked-${theme}.gguf`)), T("nothing is copied into the storage location"));
  check(pickedModel?.alias === `e2e-import-${theme}`, T(`an import started with an alias carries it (${pickedModel?.alias})`));
  if (pickedId !== null && (await row(pickedId).count())) await dismiss(pickedId).catch(() => {});

  // Typed by hand: the same import, no picker involved, and no alias. The
  // form opens empty, so the alias just used cannot ride along.
  await addForm(page, true);
  check((await page.locator("#model-alias").inputValue()) === "", T("the alias field is empty for the next model"));
  await pathField.fill(typed);
  await form.getByRole("button", { name: "Import", exact: true }).click();
  await page.locator("#model-url").waitFor({ state: "detached", timeout: TIMEOUT });
  const typedId = await newJob(`typed-${theme}.gguf`);
  check(await waitFor(T("the typed import finishes"), settledAs(typedId, "succeeded")), T("a typed path is imported"));
  const typedReal = await realpath(typed);
  const typedModel = (await models()).find((m) => m.path === typedReal);
  check(!!typedModel, T("the typed file is registered where it lies"));
  check(typedModel && (typedModel.alias ?? null) === null, T(`an import started with no alias gets none (${typedModel?.alias})`));
  check((await dialogCalls(app)).length === 0, T("a typed import never opens the picker"));
  if (typedId !== null && (await row(typedId).count())) await dismiss(typedId).catch(() => {});

  // An alias that is already taken is refused before any job starts, in the
  // form, and the form keeps what was typed so it can be corrected.
  const jobsBefore = (await jobs()).length;
  await addForm(page, true);
  await page.locator("#model-alias").fill(`e2e-import-${theme}`);
  await pathField.fill(notGguf);
  await form.getByRole("button", { name: "Import", exact: true }).click();
  check(await waitFor(T("a taken alias is refused in the form"), async () => (await form.locator(".notice--danger").count()) === 1 || "no error"), T("an alias already in use is refused before the import starts"));
  check((await jobs()).length === jobsBefore, T("and no job is started"));
  check((await page.locator("#model-alias").inputValue()) === `e2e-import-${theme}`, T("the form keeps the alias so it can be corrected"));
  await addForm(page, false);

  // Set or change it later: the model's own alias editor renames it.
  const renamed = `e2e-renamed-${theme}`;
  await page.locator("tbody tr:not(.pending-row)", { hasText: `e2e-import-${theme}` }).first().click();
  await page.locator("#alias-edit").waitFor({ timeout: TIMEOUT });
  await page.locator("#alias-edit").fill(renamed);
  await page.locator("#alias-edit").press("Enter");
  check(await waitFor(T("the alias is renamed later"), async () => (await models()).some((m) => m.path === pickedReal && m.alias === renamed) || "not yet"), T("an alias can be changed after the model is added"));
  // Close the detail the way a fresh visit would: reload the page. (Its card
  // lengthens the page, and a row then scrolled under the sticky top bar
  // cannot be clicked.) Dismissed rows are kept in session storage.
  await page.reload({ waitUntil: "domcontentloaded" });
  await page.getByText("Models", { exact: true }).first().waitFor({ timeout: TIMEOUT });
  check(await waitFor(T("the renamed alias is shown after a reload"), async () => (await page.locator("tbody tr:not(.pending-row)", { hasText: renamed }).count()) === 1 || "not shown"), T("the Models table shows the new alias"));

  // A file named .gguf that is not GGUF: still refused by the Gateway.
  const countBefore = (await models()).length;
  await addForm(page, true);
  await pathField.fill(notGguf);
  await form.getByRole("button", { name: "Import", exact: true }).click();
  await page.locator("#model-url").waitFor({ state: "detached", timeout: TIMEOUT });
  const badId = await newJob(`notes-${theme}.gguf`);
  check(await waitFor(T("a non-GGUF import fails"), settledAs(badId, "failed")), T("the Gateway refuses a file that is not GGUF, whatever its name"));
  check((await models()).length === countBefore, T("and nothing is added to the catalog"));
  await waitFor(T("the failed import row says Failed"), async () => (await pill(badId, "Failed").count()) === 1);
  await page.screenshot({ path: join(OUT_DIR, `import-refused-${theme}.png`) });
  await dismiss(badId);

  // A gateway the shell cannot prove is on this machine (a tunnel, say): its
  // instance marker does not match, so there is no picker, typing still
  // works, and the note says whose path it is.
  await page.route("**/api/v1/gateway/storage", async (route) => {
    if (route.request().method() !== "GET") return route.continue();
    const response = await route.fetch();
    const body = await response.json();
    if (body.instance) body.instance = { ...body.instance, id: "0".repeat(32) };
    await route.fulfill({ response, json: body });
  });
  await addForm(page, true);
  await sleep(500);
  check((await browse.count()) === 0, T("no import Browse for a gateway not proved to be on this machine"));
  check((await page.locator("section.storage-location").getByRole("button", { name: "Browse" }).count()) === 0, T("nor a storage Browse"));
  const note = await page.locator("#model-path-help").innerText();
  check(/gateway's machine \(127\.0\.0\.1:\d+\), not this computer/.test(note), T(`the import note says the path is on the gateway's machine (${note})`));
  await pathField.fill("/srv/models/remote.gguf");
  check(await form.getByRole("button", { name: "Import", exact: true }).isEnabled(), T("a path can still be typed and imported"));
  await shot(`import-remote-${theme}`);
  await page.unroute("**/api/v1/gateway/storage");
  await addForm(page, false);
  // The imported files stay: the catalog now records them where they lie.
}

/**
 * Downloads into a directory on a filesystem that really fills up: a 1 MiB
 * tmpfs, and a 4 MiB file. Nothing about the disk is simulated: the Gateway
 * reads the real free space and the kernel returns a real ENOSPC.
 *
 * - Size known from Content-Length: refused before a byte is written, by name,
 *   with what is free and what is needed.
 * - Size unknown (chunked): the transfer runs until the disk is full, the job
 *   fails (storage_insufficient_space) saying the disk filled up, the partial
 *   file is kept for a resume, and
 *   nothing is written anywhere else (no silent fallback to the default).
 */
async function diskFullScenario({ page, host, at, hostPort, T, row, pill, startFromPanel, newJob, settledAs, dismiss }) {
  console.log("  -- a really full disk --");
  const payload = randomBytes(4 * 1024 * 1024);
  const saved = await putStorage(DISKFULL_DIR);
  check(saved.status === 200 && saved.json?.effective === DISKFULL_DIR, T(`the small volume is accepted as the storage location (${saved.status})`));
  const free = saved.json?.available_bytes;
  check(typeof free === "number" && free < payload.length, T(`it has less free space than the download needs (${free} < ${payload.length})`));
  const before = (await walk(HOME)).length;

  // Known size: refused before writing.
  host.route("/m/full-known.gguf", payload);
  await startFromPanel({ url: at(hostPort, "/m/full-known.gguf") });
  const knownId = await newJob("full-known.gguf");
  check(await waitFor(T("the known-size download fails"), settledAs(knownId, "failed")), T("a download larger than the free space fails"));
  const knownError = (await job(knownId)).status?.error;
  check(knownError?.code === "storage_insufficient_space", T(`as storage_insufficient_space (${knownError?.code}: ${knownError?.message})`));
  check(String(knownError?.message ?? "").includes(DISKFULL_DIR), T("naming the directory"));
  const knownPartial = join(DISKFULL_DIR, ".lightweight-partial", "full-known.gguf.part");
  const knownBytes = (await stat(knownPartial).catch(() => null))?.size ?? 0;
  check(knownBytes === 0, T(`no byte of it was written (${knownBytes})`));
  await waitFor(T("its row says Failed"), async () => (await pill(knownId, "Failed").count()) === 1);
  await row(knownId).scrollIntoViewIfNeeded();
  await page.screenshot({ path: join(OUT_DIR, "storage-full-known-light.png") });
  await dismiss(knownId);

  // Unknown size: the disk really fills.
  host.route("/m/full-unknown.gguf", payload, { chunked: true });
  await startFromPanel({ url: at(hostPort, "/m/full-unknown.gguf") });
  const unknownId = await newJob("full-unknown.gguf");
  check(await waitFor(T("the unknown-size download fails"), settledAs(unknownId, "failed"), TIMEOUT * 2), T("a download that fills the disk fails"));
  const unknownError = (await job(unknownId)).status?.error;
  // The documented code for both space problems; the message tells them apart.
  check(unknownError?.code === "storage_insufficient_space", T(`as storage_insufficient_space (${unknownError?.code})`));
  const said = String(unknownError?.message ?? "");
  check(said.includes("filled up during the download") && said.includes("partial file was kept"), T(`saying the disk filled up and the partial is kept (${said})`));
  check(!said.includes("nothing was downloaded"), T("and not that nothing was downloaded"));
  const partial = join(DISKFULL_DIR, ".lightweight-partial", "full-unknown.gguf.part");
  const kept = (await stat(partial).catch(() => null))?.size ?? 0;
  check(kept > 0 && kept < payload.length, T(`the partial file is kept on the full volume for a resume (${kept} bytes)`));
  check((await walk(HOME)).filter((p) => p.includes("full-")).length === 0, T("nothing fell back to the default location"));
  check((await walk(HOME)).length >= before, T("the default location is untouched"));
  await waitFor(T("its row says Failed"), async () => (await pill(unknownId, "Failed").count()) === 1);
  await row(unknownId).scrollIntoViewIfNeeded();
  await page.screenshot({ path: join(OUT_DIR, "storage-full-unknown-light.png") });
  await dismiss(unknownId);

  await rm(join(DISKFULL_DIR, ".lightweight-partial"), { recursive: true, force: true });
  const reset = await putStorage(null);
  check(reset.status === 200 && reset.json?.custom === null, T("the default location is restored"));
}

/** Resize the Gateway's own window (the main window). */
async function resizeMain(app, width, height) {
  await app.evaluate(
    ({ BrowserWindow }, { width, height, gateway }) => {
      const main = BrowserWindow.getAllWindows().find((w) => w.webContents.getURL().startsWith(gateway));
      main?.unmaximize();
      main?.setSize(width, height);
    },
    { width, height, gateway: GATEWAY },
  );
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
