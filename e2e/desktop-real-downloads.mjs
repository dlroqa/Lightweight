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
// Environment: ELECTRON_BIN, APP_DIR, GATEWAY_PORT, OUT_DIR, CERT_DIR (ca.pem,
// host.key, host.pem, untrusted.key, untrusted.pem), FIXTURE (a GGUF), and the
// app's own environment (HERMES_GATEWAY_HOME, HERMES_PORT, HERMES_BIN,
// HERMES_WEB_ROOT, SSL_CERT_FILE) passed through.

import { createHash } from "node:crypto";
import { createWriteStream } from "node:fs";
import { mkdir, readFile, readdir, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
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
  for (const own of ["ELECTRON_BIN", "APP_DIR", "GATEWAY_PORT", "OUT_DIR", "CERT_DIR", "FIXTURE"]) delete env[own];

  console.log("== desktop: real downloads from a controlled https host ==");
  const app = await electron.launch({ executablePath: ELECTRON_BIN, args: [APP_DIR], env, timeout: TIMEOUT * 2 });
  app.process().stdout?.pipe(log);
  app.process().stderr?.pipe(log);

  let sampling = true;
  let page;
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

  check((await page.locator("tr.pending-row").count()) === 0, T("every outcome is settled and put away"));
  await shoot("final");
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
