// Render the panel against a live gateway and assert the control-panel screens
// render real control data. Every route is screenshotted so a person can eyeball
// the panel on a pull request.
//
// It asserts *properties*, not pixels: a screen must render its own positive
// heading, its control API requests must be successful JSON responses, and it
// must not throw an uncaught exception. A pixel diff would be a flake the moment
// a runner's font rendering differs from a contributor's.

import { mkdir } from "node:fs/promises";
import { chromium } from "playwright";

import { runDownloadScenario } from "./download-scenario.mjs";

const BASE = (process.env.PANEL_BASE ?? "http://127.0.0.1:11434").replace(/\/+$/, "");
const OUT_DIR = process.env.OUT_DIR ?? "screens";
const SETTLE_MS = Number(process.env.RENDER_SETTLE_MS ?? 15000);

const ROUTES = [
  { name: "dashboard", hash: "#/", mustContain: "Dashboard", api: true },
  { name: "chat", hash: "#/chat", mustContain: "Chat", api: true },
  { name: "models", hash: "#/models", mustContain: "Models", api: true },
  { name: "inference", hash: "#/inference", mustContain: "Inference", api: false },
  { name: "performance", hash: "#/performance", mustContain: "Performance", api: true },
  { name: "gateway", hash: "#/gateway", mustContain: "API Gateway", api: true },
  { name: "access", hash: "#/access", mustContain: "Access & Keys", api: true },
  { name: "settings", hash: "#/settings", mustContain: "Settings", api: true },
  { name: "logs", hash: "#/logs", mustContain: "Logs", api: true },
];

function isControlApi(url) {
  // Dashboard and Gateway subscribe to this SSE stream. It is deliberately not
  // JSON; every other `/api/v1/*` request made by this render suite is control
  // data and must be a successful JSON response.
  return url.startsWith(`${BASE}/api/v1/`) && !url.startsWith(`${BASE}/api/v1/events`);
}

/** Wait for a screen's own positive proof rather than merely React mounting. */
async function settle(page, route) {
  await page.waitForLoadState("networkidle").catch(() => {});
  await page.getByText(route.mustContain, { exact: true }).first().waitFor({ timeout: SETTLE_MS });
  // Give startup fetches a short chance to complete after the visible heading
  // mounts, then let response assertions below prove their content type/status.
  await page.waitForTimeout(250);
  return page.evaluate(() => document.body.innerText);
}

async function checkInvalidJsonRecovery(context) {
  const page = await context.newPage();
  try {
    await page.route("**/api/v1/models", (route) =>
      route.fulfill({
        status: 200,
        contentType: "text/html",
        body: "<!doctype html><title>Panel fallback</title>",
      }),
    );
    await page.goto(`${BASE}/#/models`, { waitUntil: "domcontentloaded" });
    await page
      .getByText("The gateway returned invalid JSON for /api/v1/models.", { exact: true })
      .waitFor({ timeout: SETTLE_MS });
    const text = await page.evaluate(() => document.body.innerText);
    if (text.includes("<!doctype") || text.includes("Panel fallback")) {
      throw new Error("Models exposed an HTML fallback instead of a clean API error");
    }
  } finally {
    await page.close();
  }
  console.log("  [ok] HTML API fallback is rejected and shown as a clean error");
}

async function main() {
  await mkdir(OUT_DIR, { recursive: true });
  const browser = await chromium.launch();
  const context = await browser.newContext({
    viewport: { width: 1440, height: 900 },
    colorScheme: "dark",
    deviceScaleFactor: 2,
  });

  const failures = [];
  for (const route of ROUTES) {
    const page = await context.newPage();
    const errors = [];
    const apiResponses = [];
    page.on("pageerror", (err) => errors.push(String(err)));
    page.on("response", (response) => {
      if (isControlApi(response.url())) {
        apiResponses.push({
          url: response.url(),
          status: response.status(),
          contentType: response.headers()["content-type"] ?? "",
        });
      }
    });

    try {
      await page.goto(`${BASE}/${route.hash}`, { waitUntil: "domcontentloaded" });
      const text = await settle(page, route);
      await page.screenshot({ path: `${OUT_DIR}/${route.name}.png`, fullPage: true });

      if (!text.includes(route.mustContain)) {
        failures.push(`${route.name}: expected “${route.mustContain}” never appeared`);
      }
      if (route.api && apiResponses.length === 0) {
        failures.push(`${route.name}: made no /api/v1 control API request`);
      }
      for (const response of apiResponses) {
        if (response.status < 200 || response.status >= 300) {
          failures.push(`${route.name}: ${response.url} returned HTTP ${response.status}`);
        }
        if (!response.contentType.toLowerCase().includes("application/json")) {
          failures.push(
            `${route.name}: ${response.url} returned non-JSON content-type ${response.contentType || "(missing)"}`,
          );
        }
      }
      if (errors.length) failures.push(`${route.name}: uncaught page error — ${errors[0]}`);
      const mark = failures.some((f) => f.startsWith(`${route.name}:`)) ? "FAIL" : "ok";
      console.log(`  [${mark}] ${route.name.padEnd(12)} ${route.hash}`);
    } catch (err) {
      failures.push(`${route.name}: ${err instanceof Error ? err.message : String(err)}`);
      console.log(`  [FAIL] ${route.name.padEnd(12)} ${route.hash} — ${err}`);
    } finally {
      await page.close();
    }
  }

  try {
    await checkInvalidJsonRecovery(context);
  } catch (err) {
    failures.push(`invalid JSON recovery: ${err instanceof Error ? err.message : String(err)}`);
  }

  await context.close();

  // Download progress in the Models table, in both themes. A fresh context per
  // theme, so each one paints from first load as a user with that OS theme sees it.
  for (const theme of ["light", "dark"]) {
    const themed = await browser.newContext({
      viewport: { width: 1440, height: 900 },
      colorScheme: theme,
      deviceScaleFactor: 2,
    });
    const page = await themed.newPage();
    const errors = [];
    page.on("pageerror", (err) => errors.push(String(err)));
    console.log(`  -- download progress (${theme}) --`);
    try {
      await runDownloadScenario(page, {
        base: BASE,
        check: (ok, message) => {
          console.log(`  [${ok ? "ok" : "FAIL"}] ${message}`);
          if (!ok) failures.push(`downloads (${theme}): ${message}`);
        },
        shoot: (name) => page.screenshot({ path: `${OUT_DIR}/${name}-${theme}.png`, fullPage: true }),
        timeout: SETTLE_MS,
      });
    } catch (err) {
      failures.push(`downloads (${theme}): ${err instanceof Error ? err.message : String(err)}`);
      console.log(`  [FAIL] download progress (${theme}) — ${err}`);
      await page.screenshot({ path: `${OUT_DIR}/models-downloads-failure-${theme}.png`, fullPage: true }).catch(() => {});
    }
    if (errors.length) failures.push(`downloads (${theme}): uncaught page error — ${errors[0]}`);

    // The model storage location, as a plain browser sees it: there is no
    // desktop shell to prove it shares the gateway's machine, so Browse is not
    // offered and the path is described as the gateway's.
    console.log(`  -- model storage location (${theme}) --`);
    const storagePage = await themed.newPage();
    const storageErrors = [];
    storagePage.on("pageerror", (err) => storageErrors.push(String(err)));
    const fail = (message) => {
      console.log(`  [FAIL] ${message}`);
      failures.push(`storage (${theme}): ${message}`);
    };
    try {
      const report = storagePage.waitForResponse((r) => r.url() === `${BASE}/api/v1/gateway/storage`, { timeout: SETTLE_MS });
      await storagePage.goto(`${BASE}/#/models`, { waitUntil: "domcontentloaded" });
      await storagePage.getByRole("button", { name: "Add model" }).click();
      const response = await report;
      if (response.status() !== 200) fail(`GET /api/v1/gateway/storage returned HTTP ${response.status()}`);
      const body = await response.json();
      const section = storagePage.locator("section.storage-location");
      await section.waitFor({ timeout: SETTLE_MS });
      await storagePage.locator("#storage-path").waitFor({ timeout: SETTLE_MS });
      await storagePage.waitForFunction(() => document.querySelector("#storage-path")?.value !== "", null, { timeout: SETTLE_MS }).catch(() => {});
      const shown = await storagePage.locator("#storage-path").inputValue();
      if (shown !== (body.custom ?? body.effective)) fail(`the field shows “${shown}”, the gateway reports “${body.custom ?? body.effective}”`);
      if ((await storagePage.getByText("Model storage location", { exact: true }).count()) !== 1) fail("no “Model storage location” label");
      if ((await storagePage.getByText("Future downloads are saved here. Existing models stay in place.", { exact: true }).count()) !== 1) fail("the helper text is missing");
      if ((await storagePage.getByRole("button", { name: "Browse" }).count()) !== 0) fail("a plain browser is offered Browse");
      if ((await storagePage.getByRole("button", { name: "Save location" }).count()) !== 1) fail("no Save location button");
      if ((await storagePage.locator("#storage-path").getAttribute("placeholder")) !== "/mnt/model-storage") fail("the placeholder is not /mnt/model-storage");
      // Add a model, laid out as in the mockup: the link and the import at the
      // top, the storage location below them; no pinned list.
      const card = storagePage.locator("section.add-model");
      for (const name of ["Pinned models", "SmolLM2 135M Instruct", "LFM2 1.2B", "Qwen3 1.7B", "Gemma 3 1B Instruct"]) {
        if ((await card.getByText(name, { exact: false }).count()) !== 0) fail(`Add a model still shows “${name}”`);
      }
      const order = await storagePage.evaluate(() => {
        const top = (selector) => document.querySelector(selector)?.getBoundingClientRect().top ?? NaN;
        return { heading: top("section.add-model .card__title"), alias: top("#model-alias"), link: top("#model-url"), path: top("#model-path"), storage: top("#storage-path") };
      });
      if (!(order.heading < order.alias && order.alias < order.link)) fail(`the heading and the shared alias are not above the link and import (${JSON.stringify(order)})`);
      if (!(Math.abs(order.link - order.path) < 2 && order.storage > order.path)) fail(`the link and import are not side by side above the storage location (${JSON.stringify(order)})`);
      if ((await card.locator(".card__title").innerText()).trim() !== "Add a model") fail("the card is not headed “Add a model”");
      if ((await storagePage.locator("#model-alias").getAttribute("placeholder")) !== "e.g. Coder") fail("the alias placeholder is not “e.g. Coder”");
      const aliasHelp = (await storagePage.locator("#model-alias-help").innerText()).replace(/\s+/g, " ").trim();
      if (aliasHelp !== "The short model name exposed to Lightagent and API clients. Applies to whichever model you add next; you can set or change it later.") fail(`the alias help text changed (“${aliasHelp}”)`);
      const note = await storagePage.locator("#model-path-help").innerText();
      if (!/Enter the full path of a \.gguf file on this machine\./.test(note)) fail(`the import note does not say where the path is (“${note}”)`);
      if (!/registered where it lies and hashed in place; it is not\s+copied/.test(note)) fail("the import note no longer says the file is not copied");
      for (const [width, height, suffix] of [[1440, 900, ""], [960, 640, "-960x640"]]) {
        await storagePage.setViewportSize({ width, height });
        await section.scrollIntoViewIfNeeded();
        const fit = await section.evaluate((el) => {
          const box = el.getBoundingClientRect();
          const clipped = [...el.querySelectorAll("input, button")].some((c) => {
            const r = c.getBoundingClientRect();
            return r.width === 0 || r.right > box.right + 1 || r.left < box.left - 1;
          });
          return { clipped, overflow: el.scrollWidth > el.clientWidth + 1 };
        });
        if (fit.clipped || fit.overflow) fail(`at ${width}×${height} a control is clipped (${JSON.stringify(fit)})`);
        await section.screenshot({ path: `${OUT_DIR}/models-storage-${theme}${suffix}.png` });
        const cardFit = await card.evaluate((el) => {
          const box = el.getBoundingClientRect();
          const clipped = [...el.querySelectorAll("input, button")].some((c) => {
            const r = c.getBoundingClientRect();
            return r.width === 0 || r.right > box.right + 1 || r.left < box.left - 1;
          });
          return { clipped, overflow: el.scrollWidth > el.clientWidth + 1 };
        });
        if (cardFit.clipped || cardFit.overflow) fail(`at ${width}×${height} an Add a model control is clipped (${JSON.stringify(cardFit)})`);
        await card.scrollIntoViewIfNeeded();
        await card.screenshot({ path: `${OUT_DIR}/models-add-${theme}${suffix}.png` });
      }
      console.log(`  [${failures.some((f) => f.startsWith(`storage (${theme})`)) ? "FAIL" : "ok"}] model storage location (${theme})`);
    } catch (err) {
      fail(err instanceof Error ? err.message : String(err));
      await storagePage.screenshot({ path: `${OUT_DIR}/models-storage-failure-${theme}.png`, fullPage: true }).catch(() => {});
    }
    if (storageErrors.length) fail(`uncaught page error — ${storageErrors[0]}`);
    await themed.close();
  }

  await renderKeySetup(browser, failures);

  await browser.close();

  console.log(`\nScreenshots written to ${OUT_DIR}/`);
  if (failures.length) {
    console.error(`\n${failures.length} render check(s) failed:`);
    for (const f of failures) console.error(`  - ${f}`);
    process.exit(1);
  }
  console.log("All render checks passed.");
}

/**
 * The API keys setup flow on a fresh installation, through the panel's own UI.
 *
 * Runs last, against the same fresh gateway the screens above rendered: there
 * are no keys yet, so the card shows the first-run chooser that explains the
 * two kinds. Then, in each theme: an inference-only key and an administrative
 * key are created with the form (screenshots of the scope choice and of the
 * shown-once panel), a key in the v0.9.0 format (no scope) is written beside
 * them, and the list is captured with its inference, admin and legacy badges.
 *
 * The gateway is loopback-only and started without keys, so the keys created
 * here are never enforced by it before a restart; they are revoked at the end
 * all the same, so nothing after this sees them.
 */
async function renderKeySetup(browser, failures) {
  const fail = (message) => {
    failures.push(message);
    console.error(`  [FAIL] ${message}`);
  };
  const { readFile, writeFile, readdir } = await import("node:fs/promises");
  const { join } = await import("node:path");
  const home = process.env.HERMES_GATEWAY_HOME;
  const created = [];

  async function findKeysFile(dir, depth = 0) {
    if (!dir || depth > 4) return null;
    for (const entry of await readdir(dir, { withFileTypes: true }).catch(() => [])) {
      const path = join(dir, entry.name);
      if (entry.isFile() && entry.name === "api-keys.json") return path;
      if (entry.isDirectory()) {
        const found = await findKeysFile(path, depth + 1);
        if (found) return found;
      }
    }
    return null;
  }

  const contexts = {};
  for (const theme of ["light", "dark"]) {
    contexts[theme] = await browser.newContext({ viewport: { width: 1440, height: 2200 }, colorScheme: theme, deviceScaleFactor: 1 });
  }
  const card = (page) => page.locator(".card", { has: page.locator(".card__title", { hasText: "API keys" }) });
  async function open(theme) {
    const page = await contexts[theme].newPage();
    await page.goto(`${BASE}/#/access`, { waitUntil: "domcontentloaded" });
    await card(page).waitFor({ timeout: SETTLE_MS });
    await card(page).scrollIntoViewIfNeeded();
    await page.waitForTimeout(250);
    return page;
  }

  try {
    // 1. A fresh installation: no keys, both kinds explained.
    for (const theme of ["light", "dark"]) {
      const page = await open(theme);
      const text = await card(page).innerText();
      for (const words of ["Create an inference key", "Create an administrative key", "Inference only", "Administrative"]) {
        if (!text.includes(words)) fail(`keys (${theme}): the first-run card does not offer “${words}”`);
      }
      await card(page).screenshot({ path: `${OUT_DIR}/keys-first-run-${theme}.png` });
      await page.close();
    }

    // 2. Create one key of each kind through the form, in each theme.
    for (const theme of ["light", "dark"]) {
      for (const scope of ["inference", "admin"]) {
        const page = await open(theme);
        await card(page).locator(`input[name="key-scope"][value="${scope}"]`).check();
        await card(page).getByPlaceholder("e.g. research-agent").fill(`${scope}-${theme}`);
        await card(page).screenshot({ path: `${OUT_DIR}/keys-create-${scope}-${theme}.png` });
        const response = page.waitForResponse((r) => r.url().endsWith("/api/v1/gateway/keys") && r.request().method() === "POST");
        await card(page)
          .getByRole("button", { name: scope === "admin" ? "Create administrative key" : "Create inference-only key" })
          .click();
        const body = await (await response).json().catch(() => ({}));
        if (body.id) created.push(body.id);
        if (body.scope !== scope) fail(`keys (${theme}): a key created as ${scope} came back as ${body.scope}`);
        await card(page).getByText(body.key ?? "sk-lw-", { exact: false }).first().waitFor({ timeout: SETTLE_MS });
        await card(page).screenshot({ path: `${OUT_DIR}/keys-created-${scope}-${theme}.png` });
        await page.close();
      }
    }

    // 3. A key from v0.9.0 (no scope), as an upgraded installation has.
    const keysFile = await findKeysFile(home);
    if (!keysFile) {
      fail("keys: api-keys.json was not found under HERMES_GATEWAY_HOME");
    } else {
      const file = JSON.parse(await readFile(keysFile, "utf8"));
      file.keys.push({
        id: "0123456789abcdef",
        name: "harness-from-v0.9.0",
        prefix: "sk-lw-0a1b2c3d",
        hash: "0".repeat(64),
        created_at: 1700000000,
        limit: { per_minute: null, per_day: null },
      });
      created.push("0123456789abcdef");
      await writeFile(keysFile, JSON.stringify(file, null, 2) + "\n");
    }
    for (const theme of ["light", "dark"]) {
      const page = await open(theme);
      const text = await card(page).innerText();
      if (!/created before permissions/i.test(text)) fail(`keys (${theme}): the legacy key is not flagged`);
      await card(page).screenshot({ path: `${OUT_DIR}/keys-list-${theme}.png` });
      await page.close();
    }
    console.log(`  [${failures.some((f) => f.startsWith("keys")) ? "FAIL" : "ok"}] API key setup flow (light, dark)`);
  } catch (err) {
    fail(`keys: ${err instanceof Error ? err.message : String(err)}`);
  } finally {
    for (const id of created) {
      await fetch(`${BASE}/api/v1/gateway/keys/${id}`, { method: "DELETE" }).catch(() => {});
    }
    for (const context of Object.values(contexts)) await context.close();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
