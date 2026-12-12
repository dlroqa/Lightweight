// The Models table's download progress, driven through a real panel.
//
// Shared by the browser render (`e2e/render.mjs`, the panel served by a real
// gateway) and the desktop render (`e2e/desktop-downloads.mjs`, the panel in
// the real Electron app's main window). The panel, its polling and its cancel
// request are the product's own; only the gateway's answers about jobs are
// scripted here, because the real downloader fetches over https only and CI
// has no model host to point it at. Each scripted job is shaped exactly as
// `GET /api/v1/jobs` serializes one (`crates/lightweight-gateway/src/jobs.rs`),
// and the catalog listing is the real gateway's, with the finished model added
// to it once its job has succeeded.
//
// Note on concurrency: the gateway runs one install at a time and refuses a
// second as `model_operation_in_progress`. The scenario shows one transfer
// with a known size and one without, plus a refused third, to prove the table
// renders any number of rows; it is the table that is under test here.

const GIB = 1024 ** 3;
const MIB = 1024 ** 2;

const PINNED = "qwen2.5-coder-1.5b-instruct-q4_k_m";
const LINK_FILE = "Phi-3.5-mini-instruct-Q4_K_M.gguf";
const FINISHED_MODEL = "qwen2.5-coder-1.5b-instruct-q4_k_m";
const SIZE = 1.04 * GIB;

/** A model row as `GET /api/v1/models` serializes one. */
function installedRow(base) {
  return {
    id: FINISHED_MODEL,
    alias: "Coder",
    name: "Qwen2.5 Coder 1.5B Instruct",
    path: `${base}/models/${FINISHED_MODEL}.gguf`,
    bytes: Math.round(SIZE),
    sha256: "0".repeat(64),
    architecture: "qwen2",
    supported: true,
    param_count: 1_540_000_000,
    quantization: "Q4_K_M",
    context_length: 32768,
    added_at: Math.floor(Date.now() / 1000),
    state: "available",
    verified: true,
    integrity_label: "verified",
  };
}

const running = (stage) => ({ state: "running", stage });
const downloading = (downloaded, total) =>
  running({ of: "install", stage: "downloading", downloaded, total });

/**
 * Script the gateway's job answers on `page`. Returns a controller whose state
 * the scenario moves forward; every poll after a move sees the new state.
 */
async function script(page) {
  const started = Math.floor(Date.now() / 1000) - 30;
  const state = {
    jobs: [
      {
        id: 101,
        kind: "download",
        started_at: started,
        subject: { source: "pinned", name: PINNED, alias: "Coder" },
        status: downloading(Math.round(SIZE * 0.37), Math.round(SIZE)),
      },
      {
        id: 102,
        kind: "download",
        started_at: started + 5,
        subject: { source: "link", name: LINK_FILE },
        status: downloading(412 * MIB, null),
      },
      {
        id: 103,
        kind: "download",
        started_at: started + 9,
        subject: { source: "pinned", name: "smollm2-360m-instruct-q8_0" },
        status: running({ of: "queued" }),
      },
    ],
    installed: false,
    cancels: [],
  };
  const find = (id) => state.jobs.find((job) => job.id === id);

  await page.route(/\/api\/v1\/jobs$/, (route) =>
    route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ object: "list", data: state.jobs }) }),
  );
  await page.route(/\/api\/v1\/jobs\/(\d+)\/cancel$/, (route) => {
    const id = Number(/\/jobs\/(\d+)\/cancel$/.exec(route.request().url())[1]);
    state.cancels.push({ id, method: route.request().method() });
    const job = find(id);
    return route.fulfill({ status: 202, contentType: "application/json", body: JSON.stringify(job ?? {}) });
  });
  // The real listing, plus the finished model once the scenario has installed it.
  await page.route(/\/api\/v1\/models$/, async (route) => {
    const response = await route.fetch();
    const body = await response.json();
    if (state.installed) body.data = [installedRow("/scripted"), ...(body.data ?? [])];
    return route.fulfill({ response, body: JSON.stringify(body) });
  });

  return {
    state,
    set(id, status) {
      find(id).status = status;
    },
  };
}

/**
 * Run the scenario on `page` (already on the panel's origin). `check(ok, msg)`
 * records a result; `shoot(name)` writes a screenshot. Light and dark are the
 * caller's: it sets the page's colour scheme before calling.
 */
export async function runDownloadScenario(page, { base, check, shoot, timeout = 15000 }) {
  const control = await script(page);
  const row = (id) => page.locator(`tr.pending-row[data-job="${id}"]`);
  const bar = (id) => row(id).getByRole("progressbar");
  const waitFor = async (what, probe) => {
    const deadline = Date.now() + timeout;
    let last;
    while (Date.now() < deadline) {
      last = await probe().catch((error) => `error: ${error}`);
      if (last === true) return true;
      await page.waitForTimeout(150);
    }
    check(false, `${what} (last: ${JSON.stringify(last)})`);
    return false;
  };

  // A clean start each run: a hash-only goto would keep the last run's React
  // state and its dismissed rows, so session storage is cleared and the page
  // reloaded.
  await page.goto(`${base}/#/models`, { waitUntil: "domcontentloaded" });
  await page.evaluate(() => window.sessionStorage.clear());
  await page.reload({ waitUntil: "domcontentloaded" });
  await page.getByText("Models", { exact: true }).first().waitFor({ timeout });

  // --- several downloads at once, each with its own bar ----------------------
  await row(101).waitFor({ timeout });
  check((await page.locator("tr.pending-row").count()) === 3, "three pending rows sit in the Models table");
  check((await row(101).innerText()).includes("Coder"), "a pinned download is named by its alias");
  check((await bar(101).getAttribute("aria-valuenow")) === "37", "a known size gives a determinate bar at 37%");
  const caption101 = await row(101).locator(".progress-caption").innerText();
  check(/MB of 1\.04 GB · 37%/.test(caption101), `real bytes and a percentage are shown (“${caption101}”)`);
  check((await bar(102).getAttribute("aria-valuenow")) === null, "an unknown size gives an indeterminate bar");
  const caption102 = await row(102).locator(".progress-caption").innerText();
  check(/412 MB downloaded · size unknown/.test(caption102), `an unknown size is said, not guessed (“${caption102}”)`);
  check((await row(102).innerText()).includes(LINK_FILE), "a link is named by its file name only");
  check((await row(101).getByText("Downloading", { exact: true }).count()) === 1, "the status column says Downloading");
  check((await row(103).getByText("Queued", { exact: true }).count()) === 1, "a job not started yet says Queued");
  await shoot("models-downloads");

  // --- the bar follows the job in real time ----------------------------------
  control.set(101, downloading(Math.round(SIZE * 0.81), Math.round(SIZE)));
  check(
    await waitFor("the bar follows the job to 81%", async () => (await bar(101).getAttribute("aria-valuenow")) === "81"),
    "the bar follows the job as it advances (37% → 81%)",
  );

  // --- cancelling --------------------------------------------------------------
  await row(102).getByRole("button", { name: `Cancel the download of ${LINK_FILE}` }).click();
  check(
    await waitFor("the cancel request reaches the gateway", async () => control.state.cancels.some((c) => c.id === 102)),
    "Cancel sends POST /api/v1/jobs/102/cancel",
  );
  check(control.state.cancels.every((c) => c.method === "POST"), "the cancel request is a POST");
  check(
    await waitFor("the row shows Cancelling", async () => (await row(102).getByText("Cancelling", { exact: true }).count()) === 1),
    "the row says Cancelling until the job settles",
  );
  control.set(102, { state: "cancelled" });

  // --- a refused download ------------------------------------------------------
  control.set(103, {
    state: "failed",
    error: {
      message: "Another model operation is already running.",
      code: "model_operation_in_progress",
      remedies: [{ label: "Wait for the current model operation to finish", action: "retry_after" }],
    },
  });
  check(
    await waitFor("the cancelled row settles", async () => (await row(102).getByText("Cancelled", { exact: true }).count()) === 1),
    "a cancelled download says Cancelled",
  );
  check((await row(102).innerText()).includes("partial download is kept"), "and that its partial download is kept");
  check(
    await waitFor("the failed row settles", async () => (await row(103).getByText("Failed", { exact: true }).count()) === 1),
    "a refused download says Failed",
  );
  const failedText = await row(103).innerText();
  check(failedText.includes("Another model operation is already running."), "with the gateway's own message");
  check(failedText.includes("Wait for the current model operation to finish"), "and its remedy");

  // --- success, reconciled with the catalog -----------------------------------
  control.set(101, running({ of: "install", stage: "hashing", done: Math.round(SIZE * 0.5), total: Math.round(SIZE) }));
  control.set(101, { state: "succeeded", model: FINISHED_MODEL });
  check(
    await waitFor("the finished row waits for the catalog", async () => (await row(101).getByText("Adding", { exact: true }).count()) === 1),
    "a finished download stays as Adding until the catalog lists it",
  );
  control.state.installed = true;
  check(
    await waitFor("the finished row gives way to the installed model", async () => (await row(101).count()) === 0),
    "the pending row gives way once the catalog holds the model",
  );
  const installedText = await page.locator("tbody tr:not(.pending-row)", { hasText: FINISHED_MODEL }).first().innerText().catch(() => "");
  check(installedText.includes("Coder") && installedText.includes("Available"), "the model is listed as installed, under its alias");
  await shoot("models-downloads-settled");

  // --- putting an outcome away -------------------------------------------------
  await row(103).getByRole("button", { name: /^Dismiss / }).click();
  check(await waitFor("the dismissed row goes", async () => (await row(103).count()) === 0), "Dismiss removes a failed row");

  await page.unrouteAll({ behavior: "ignoreErrors" });
}
