// The Models table's row actions menu and the delete-model confirmation, end to
// end in the real desktop app.
//
// The Electron app starts its own Gateway. Models are put in its catalog the
// real way — downloaded by the Gateway's own downloader over HTTPS from
// `controlled-host.mjs`, or imported from a file on this machine — and every
// removal goes through the panel's own menu and dialog to the real
// `DELETE /api/v1/models/{id}`. What the panel says is checked against the
// catalog (`GET /api/v1/models`) and against the files on disk.
//
// Per theme (light, then dark):
//
//   - the menu: its button's accessible name and state, its three items
//     (Model settings, Remove from list…, Delete model…), an opaque surface
//     with readable text, on screen at 1440×900 and at the app's smallest
//     window (960×640), and driven by keyboard (Enter/Space/arrows, Home/End,
//     Escape and Tab back to the button);
//   - Model settings: opens the model's detail card with its alias editor and
//     load controls, and moves focus there;
//   - Delete model, cancelled (button, Escape): nothing changes;
//   - a running download: the dialog says to wait, its confirm is disabled,
//     and the Gateway itself refuses the removal; cancelling the download
//     enables it;
//   - a loaded model (SIMULATED: the listing is answered with that model's
//     state set to `loaded`, because this runner has no inference engine to
//     load the fixture with — the Gateway's own refusal of a loaded model is
//     tested in crates/lightweight-gateway/tests/removal_surface.rs and
//     alias_surface.rs): the dialog says to unload first, offers Model
//     settings, and never unloads;
//   - a real failure: the models directory made read-only, so deleting the
//     file fails; the dialog shows the Gateway's error, the model and its
//     file are still there, and a retry after the fix succeeds;
//   - deleting an imported model: the dialog warns that this is the user's
//     own original file, never copied, and that it will be deleted from disk;
//     after confirming, that file in IMPORT_ROOT is gone and the files beside
//     it are untouched;
//   - Remove from list: the entry goes, the file stays byte for byte, and the
//     panel says so;
//   - a symbolic link substituted at a model's path: the deletion is refused,
//     the dialog says why, and the link's target is intact;
//   - a downloaded model: removed and its file deleted;
//   - the delete dialogs (downloaded and imported) at 1440×900 and at
//     960×640, with both buttons fully inside the window;
//   - and through all of it, nothing else changes: the other models, their
//     files, unrelated files beside them, the models directory and the
//     download staging directory.
//
// Screenshots (OUT_DIR): menu-<theme>[-960x640].png, settings-<theme>.png,
// dialog-<theme>.png and dialog-960x640-<theme>.png (deleting a downloaded
// model), dialog-imported-<theme>.png and dialog-imported-960x640-<theme>.png
// (deleting an imported original), dialog-busy-<theme>.png,
// dialog-loaded-<theme>.png, dialog-error-<theme>.png,
// dialog-list-only-<theme>.png, dialog-symlink-<theme>.png, deleted-<theme>.png.
//
// Environment: ELECTRON_BIN, APP_DIR, GATEWAY_PORT, OUT_DIR, CERT_DIR (ca.pem,
// host.key, host.pem), FIXTURE_DIR (f1.gguf … f12.gguf, each a different size),
// IMPORT_ROOT (where imported files are placed), and the app's own environment
// (HERMES_GATEWAY_HOME, HERMES_PORT, HERMES_BIN, HERMES_WEB_ROOT,
// SSL_CERT_FILE) passed through.

import { createHash } from "node:crypto";
import { createWriteStream } from "node:fs";
import { chmod, lstat, mkdir, mkdtemp, readFile, rename, stat, symlink, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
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
const OUT_DIR = process.env.OUT_DIR ?? "desktop-model-actions";
const CERT_DIR = required("CERT_DIR");
const FIXTURE_DIR = required("FIXTURE_DIR");
const IMPORT_ROOT = required("IMPORT_ROOT");
required("HERMES_GATEWAY_HOME");
required("SSL_CERT_FILE");
const TIMEOUT = Number(process.env.RENDER_SETTLE_MS ?? 30000);

const PAINTED = { light: "#0f172a", dark: "#f1f5f9" };
/** Distinct fixtures each theme's pass needs: four downloads, two imports. */
const PER_THEME = 6;
/** The row menu's items, in order. */
const ITEMS = ["Model settings", "Remove from list…", "Delete model…"];
const painted = (page) =>
  page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue("--text").trim().toLowerCase());

const failures = [];
function check(condition, message) {
  if (!condition) failures.push(message);
  console.log(`  [${condition ? "ok" : "FAIL"}] ${message}`);
  return condition;
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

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
const post = (path, body) =>
  api(path, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
const job = async (id) => (await api(`/api/v1/jobs/${id}`)).json;
const models = async () => (await api("/api/v1/models")).json.data ?? [];
const byAlias = async (alias) => (await models()).find((model) => model.alias === alias) ?? null;

const sha = async (path) => createHash("sha256").update(await readFile(path)).digest("hex");
const exists = (path) => stat(path).then(() => true, () => false);
/** Whether `path` itself is a symbolic link (not what it points at). */
const isLink = (path) => lstat(path).then((info) => info.isSymbolicLink(), () => false);

/** WCAG contrast of two `rgb(...)`/`rgba(...)` colours (alpha ignored). */
function contrast(a, b) {
  const lum = (css) => {
    const [r, g, bl] = css.match(/[\d.]+/g).slice(0, 3).map(Number).map((v) => {
      const c = v / 255;
      return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * bl;
  };
  const [hi, lo] = [lum(a), lum(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}
const alphaOf = (css) => {
  const parts = css.match(/[\d.]+/g) ?? [];
  return parts.length === 4 ? Number(parts[3]) : 1;
};

async function main() {
  await mkdir(OUT_DIR, { recursive: true });
  const host = new ControlledHost({
    key: await readFile(join(CERT_DIR, "host.key"), "utf8"),
    cert: await readFile(join(CERT_DIR, "host.pem"), "utf8"),
  });
  const hostPort = await host.listen();
  const at = (path) => `https://127.0.0.1:${hostPort}${path}`;
  console.log(`== controlled host on :${hostPort} ==`);

  const log = createWriteStream(join(OUT_DIR, "desktop-model-actions.log"));
  const env = { ...process.env };
  delete env.ELECTRON_RUN_AS_NODE;
  for (const own of ["ELECTRON_BIN", "APP_DIR", "GATEWAY_PORT", "OUT_DIR", "CERT_DIR", "FIXTURE_DIR", "IMPORT_ROOT"]) delete env[own];

  console.log("== desktop: model row actions and delete ==");
  const app = await electron.launch({ executablePath: ELECTRON_BIN, args: [APP_DIR], env, timeout: TIMEOUT * 2 });
  app.process().stdout?.pipe(log);
  app.process().stderr?.pipe(log);

  let page;
  try {
    page = await app.firstWindow({ timeout: TIMEOUT * 2 });
    const errors = [];
    page.on("pageerror", (err) => errors.push(String(err)));
    await page.waitForURL(`${GATEWAY}/**`, { timeout: TIMEOUT });
    await page.getByText("Dashboard", { exact: true }).first().waitFor({ timeout: TIMEOUT });
    await resizeMain(app, 1440, 900);

    const fixtures = [];
    for (let n = 1; n <= PER_THEME * 2; n += 1) fixtures.push(await readFile(join(FIXTURE_DIR, `f${n}.gguf`)));

    let index = 0;
    for (const theme of ["light", "dark"]) {
      await page.goto(`${GATEWAY}/#/models`, { waitUntil: "domcontentloaded" });
      await page.getByText("Models", { exact: true }).first().waitFor({ timeout: TIMEOUT });
      await setTheme(app, page, theme);
      console.log(`  -- model actions (${theme}) --`);
      await scenario({ app, page, host, at, theme, fixtures: fixtures.slice(index, index + PER_THEME) });
      index += PER_THEME;
      const colour = await painted(page);
      check(colour === PAINTED[theme], `${theme}: the panel painted the ${theme} theme (--text ${colour})`);
    }
    check(errors.length === 0, `no uncaught page error${errors.length ? ` (${errors[0]})` : ""}`);
  } catch (err) {
    failures.push(err instanceof Error ? (err.stack ?? err.message) : String(err));
    console.log(`  [FAIL] ${err}`);
    await page?.screenshot({ path: join(OUT_DIR, "failure.png") }).catch(() => {});
  } finally {
    await app.close().catch(() => {});
    await host.close();
    log.end();
  }

  if (failures.length) {
    console.error(`\n${failures.length} model-action check(s) failed:`);
    for (const f of failures) console.error(`  - ${f}`);
    process.exit(1);
  }
  console.log("All model-action checks passed.");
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

async function scenario({ app, page, host, at, theme, fixtures }) {
  const T = (message) => `${theme}: ${message}`;
  const shoot = (name) => page.screenshot({ path: join(OUT_DIR, `${name}-${theme}.png`) });
  const [sparkBytes, keeperBytes, mineBytes, stuckBytes, listedBytes, linkedBytes] = fixtures;

  // --- the models, put in the catalog the real way ---------------------------
  async function download(file, bytes, alias) {
    host.route(`/m/${file}`, bytes);
    const digest = createHash("sha256").update(bytes).digest("hex");
    const started = await post("/api/v1/models/download", { url: at(`/m/${file}`), sha256: digest, alias });
    check(started.status === 202 || started.status === 200, T(`the download of ${file} starts (${started.status} ${started.text.slice(0, 160)})`));
    const id = started.json?.job;
    if (id === undefined) return null;
    await waitFor(T(`${file} downloads`), async () => {
      const state = (await job(id)).status?.state;
      return state === "succeeded" ? true : JSON.stringify((await job(id)).status);
    }, TIMEOUT * 3);
    return byAlias(alias);
  }

  // File names never equal an alias: the Gateway refuses an alias that is
  // another model's id, and an id is derived from the file name.
  const spark = await download(`dl-spark-${theme}.gguf`, sparkBytes, "Spark");
  const keeper = await download(`dl-keeper-${theme}.gguf`, keeperBytes, `Keeper-${theme}`);
  const stuck = await download(`dl-stuck-${theme}.gguf`, stuckBytes, "Stuck");
  const linked = await download(`dl-linked-${theme}.gguf`, linkedBytes, `Linked-${theme}`);
  const importDir = await mkdtemp(join(IMPORT_ROOT, `lw-import-${theme}-`));
  async function importFile(name, bytes, alias) {
    const path = join(importDir, name);
    await writeFile(path, bytes);
    const started = await post("/api/v1/models/import", { path, alias });
    await waitFor(T(`the import of ${name} finishes`), async () => {
      const state = (await job(started.json?.job)).status?.state;
      return state === "succeeded" ? true : JSON.stringify((await job(started.json?.job)).status);
    });
    return [path, await byAlias(alias)];
  }
  const [minePath, mine] = await importFile(`mine-${theme}.gguf`, mineBytes, "Mine");
  const [listedPath, listed] = await importFile(`listed-${theme}.gguf`, listedBytes, `Listing-${theme}`);
  if (!check(spark && keeper && stuck && linked && mine && listed, T("six models are installed: four downloaded, two imported"))) return;
  check(spark.source?.kind === "link" && mine.source?.kind === "import", T(`the catalog records where each came from (${spark.source?.kind}, ${mine.source?.kind})`));

  // Files nobody asked to touch: beside the downloads, in the staging
  // directory, and the other models. Fingerprinted now, checked at the end.
  const modelsDir = dirname(spark.path);
  // The Gateway's own download staging directory, as it reports it.
  const stagingDir = (await api("/api/v1/gateway/storage")).json?.staging;
  if (!check(typeof stagingDir === "string" && stagingDir !== "", T(`the Gateway reports its staging directory (${stagingDir})`))) return;
  await mkdir(stagingDir, { recursive: true });
  const sentinels = [
    join(modelsDir, `unrelated-${theme}.gguf`),
    join(modelsDir, `notes-${theme}.txt`),
    join(importDir, `neighbour-${theme}.gguf`),
    join(stagingDir, `staged-${theme}.part`),
  ];
  for (const path of sentinels) await writeFile(path, `sentinel ${path}\n`);
  const fingerprints = new Map();
  for (const path of [...sentinels, keeper.path, listedPath]) fingerprints.set(path, await sha(path));
  const before = new Set((await models()).map((model) => model.id));

  await page.getByRole("button", { name: "Refresh the model list" }).click();
  const trigger = (alias) => page.getByRole("button", { name: `Actions for ${alias}`, exact: true });
  await trigger("Spark").waitFor({ timeout: TIMEOUT });
  const menu = page.getByRole("menu");
  const dialog = page.getByRole("alertdialog");
  const focused = () => page.evaluate(() => document.activeElement?.getAttribute("aria-label") ?? document.activeElement?.textContent?.trim() ?? "");

  async function openMenu(alias) {
    // Centred, as a person scrolls to it: Playwright's own scrolling stops at
    // the edge, where the sticky top bar covers the row.
    await trigger(alias).evaluate((el) => el.scrollIntoView({ block: "center" }));
    await trigger(alias).click();
    await menu.waitFor({ timeout: TIMEOUT });
  }
  /** Open the dialog for `alias`: "Delete model…" or "Remove from list…". */
  async function openDialog(alias, item = "Delete model…") {
    await openMenu(alias);
    await menu.getByRole("menuitem", { name: item, exact: true }).click();
    await dialog.waitFor({ timeout: TIMEOUT });
  }
  const insideWindow = (locator) =>
    locator.evaluate((el) => {
      const r = el.getBoundingClientRect();
      return r.width > 0 && r.left >= 0 && r.top >= 0 && r.right <= window.innerWidth && r.bottom <= window.innerHeight
        ? true
        : `box ${Math.round(r.left)},${Math.round(r.top)}–${Math.round(r.right)},${Math.round(r.bottom)} in ${window.innerWidth}×${window.innerHeight}`;
    });
  /** Both of the dialog's buttons are wholly inside the window, as a person sees them. */
  async function buttonsOnScreen(where, confirm) {
    for (const name of ["Cancel", confirm]) {
      const button = dialog.getByRole("button", { name, exact: true });
      check(await waitFor(T(`${where}: “${name}” is inside the window`), () => insideWindow(button)), T(`${where}: the “${name}” button is fully on screen`));
    }
  }
  /** The destructive button's text reads on its own fill. */
  async function confirmReads(where, confirm) {
    const look = await dialog
      .getByRole("button", { name: confirm, exact: true })
      .evaluate((el) => ({ fill: getComputedStyle(el).backgroundColor, text: getComputedStyle(el).color }));
    const ratio = contrast(look.text, look.fill);
    check(alphaOf(look.fill) === 1 && ratio >= 4.5, T(`${where}: “${confirm}” is a solid button whose text reads at ${ratio.toFixed(2)}:1 (${look.text} on ${look.fill})`));
  }

  // --- 1. the menu ------------------------------------------------------------
  check((await trigger("Spark").getAttribute("aria-haspopup")) === "menu", T("the ⋮ button is named “Actions for Spark” and announces a menu"));
  check((await trigger("Spark").getAttribute("aria-expanded")) === "false", T("the ⋮ button says the menu is closed"));
  await openMenu("Spark");
  check((await trigger("Spark").getAttribute("aria-expanded")) === "true", T("the ⋮ button says the menu is open"));
  const items = await menu.getByRole("menuitem").allInnerTexts();
  check(JSON.stringify(items.map((s) => s.trim())) === JSON.stringify(ITEMS), T(`the menu offers ${ITEMS.join(", ")} (${items.join(", ")})`));
  const dangerous = await menu.locator(".row-menu__item--danger").allInnerTexts();
  check(JSON.stringify(dangerous.map((s) => s.trim())) === JSON.stringify(["Delete model…"]), T(`only “Delete model…” is drawn as destructive (${dangerous.join(", ")})`));
  const look = await menu.evaluate((el) => {
    const surface = getComputedStyle(el).backgroundColor;
    return {
      surface,
      items: [...el.querySelectorAll('[role="menuitem"]')].map((item) => getComputedStyle(item).color),
    };
  });
  check(alphaOf(look.surface) === 1, T(`the menu's surface is opaque (${look.surface})`));
  for (const colour of look.items) {
    const ratio = contrast(colour, look.surface);
    check(ratio >= 4.5, T(`menu text ${colour} on ${look.surface} reads at ${ratio.toFixed(2)}:1 (≥ 4.5)`));
  }
  check(await waitFor(T("the menu is inside the window at 1440×900"), () => insideWindow(menu)), T("the menu is fully on screen at 1440×900"));
  const placed = await Promise.all([trigger("Spark").boundingBox(), menu.boundingBox()]);
  check(placed[1].y >= placed[0].y + placed[0].height && Math.abs(placed[1].x + placed[1].width - (placed[0].x + placed[0].width)) < 2, T("the menu opens below the ⋮ button, right-aligned to it"));
  await shoot("menu");
  await page.keyboard.press("Escape");
  await menu.waitFor({ state: "detached", timeout: TIMEOUT });
  check((await focused()) === "Actions for Spark", T("Escape closes the menu and gives focus back to its button"));

  // Keyboard only.
  await trigger("Spark").focus();
  await page.keyboard.press("Enter");
  await menu.waitFor({ timeout: TIMEOUT });
  check(await waitFor(T("Enter opens on the first item"), async () => (await focused()) === "Model settings" || await focused()), T("Enter opens the menu with focus on Model settings"));
  await page.keyboard.press("ArrowDown");
  check((await focused()) === "Remove from list…", T("ArrowDown moves to Remove from list…"));
  await page.keyboard.press("ArrowDown");
  check((await focused()) === "Delete model…", T("ArrowDown moves to Delete model…"));
  await page.keyboard.press("ArrowDown");
  check((await focused()) === "Model settings", T("ArrowDown wraps to the first item"));
  await page.keyboard.press("End");
  check((await focused()) === "Delete model…", T("End moves to the last item"));
  await page.keyboard.press("Home");
  check((await focused()) === "Model settings", T("Home moves to the first item"));
  await page.keyboard.press("Tab");
  await menu.waitFor({ state: "detached", timeout: TIMEOUT });
  check((await focused()) === "Actions for Spark", T("Tab closes the menu and gives focus back to its button"));
  await page.keyboard.press("ArrowUp");
  await menu.waitFor({ timeout: TIMEOUT });
  check(await waitFor(T("ArrowUp opens on the last item"), async () => (await focused()) === "Delete model…" || await focused()), T("ArrowUp opens the menu with focus on Delete model…"));
  await page.keyboard.press("Escape");
  await menu.waitFor({ state: "detached", timeout: TIMEOUT });
  await trigger("Spark").focus();
  await page.keyboard.press(" ");
  await menu.waitFor({ timeout: TIMEOUT });
  check(true, T("Space opens the menu"));
  await page.keyboard.press("Escape");
  await menu.waitFor({ state: "detached", timeout: TIMEOUT });

  // A click outside closes it, and the row does not take the click as its own.
  await openMenu("Spark");
  await page.getByRole("heading", { name: "Models", exact: true }).click();
  await menu.waitFor({ state: "detached", timeout: TIMEOUT });
  check(true, T("a click outside closes the menu"));

  // --- 2. Model settings ------------------------------------------------------
  await openMenu("Spark");
  await menu.getByRole("menuitem", { name: "Model settings" }).click();
  const details = page.locator("section.model-details");
  await details.waitFor({ timeout: TIMEOUT });
  await page.locator("#alias-edit").waitFor({ timeout: TIMEOUT });
  check((await page.locator("#alias-edit").inputValue()) === "Spark", T("Model settings opens the detail card with the model's alias in its editor"));
  check((await details.getByRole("button", { name: "Clear" }).count()) === 1, T("the alias can still be cleared there"));
  check((await details.getByRole("button", { name: /Load model|Working/ }).count()) === 1, T("the load controls are still there"));
  check(await details.evaluate((el) => document.activeElement === el), T("focus moves to the detail card"));
  await shoot("settings");
  // The alias can still be edited from there, and is put back.
  await page.locator("#alias-edit").fill("Spark-renamed");
  await details.getByRole("button", { name: "Save" }).click();
  await waitFor(T("the alias rename is saved"), async () => (await byAlias("Spark-renamed"))?.id === spark.id || "not yet");
  // The panel's own answer, before typing again: it resets the field to the
  // saved name when the response arrives.
  await page.getByText("Saved. Clients now see this model as “Spark-renamed”.").waitFor({ timeout: TIMEOUT });
  await page.locator("#alias-edit").fill("Spark");
  await details.getByRole("button", { name: "Save" }).click();
  await waitFor(T("the alias is put back"), async () => (await byAlias("Spark"))?.id === spark.id || "not yet");
  // As desktop-real-downloads does after its rename: reload rather than leave
  // the detail open, which scrolls the table under the sticky top bar.
  await page.reload({ waitUntil: "domcontentloaded" });
  await trigger("Spark").waitFor({ timeout: TIMEOUT });

  // --- 3. Delete model, cancelled ---------------------------------------------
  await openDialog("Spark");
  check((await dialog.getAttribute("aria-modal")) === "true", T("the confirmation is a modal dialog"));
  const title = (await dialog.getByRole("heading").innerText()).trim();
  check(title === "Delete “Spark”?", T(`the dialog names the model (“${title}”)`));
  const text = (await dialog.innerText()).replace(/\s+/g, " ");
  check(/permanently deleted from disk/.test(text), T("the dialog says the model file will be permanently deleted from disk"));
  check(text.includes(spark.path), T("the dialog shows the file's path"));
  check((await dialog.locator(".dialog__path").innerText()).trim() === spark.path, T("the path is on its own line"));
  check((await dialog.locator(".dialog__warning").count()) === 0, T("a downloaded model carries no imported-original warning"));
  check((await dialog.getByRole("button", { name: "Delete model and file" }).isEnabled()), T("the confirm button reads “Delete model and file” and is usable"));
  check((await focused()) === "Cancel", T("focus starts on Cancel"));
  const dialogLook = await dialog.evaluate((el) => ({ surface: getComputedStyle(el).backgroundColor, text: getComputedStyle(el).color }));
  check(alphaOf(dialogLook.surface) === 1, T(`the dialog's surface is opaque (${dialogLook.surface})`));
  check(contrast(dialogLook.text, dialogLook.surface) >= 4.5, T(`dialog text reads at ${contrast(dialogLook.text, dialogLook.surface).toFixed(2)}:1`));
  check(await waitFor(T("the dialog is inside the window"), () => insideWindow(dialog)), T("the dialog is fully on screen at 1440×900"));
  await confirmReads("1440×900", "Delete model and file");
  await buttonsOnScreen("downloaded, 1440×900", "Delete model and file");
  await page.keyboard.press("Tab");
  check((await focused()) === "Delete model and file", T("Tab moves to the confirm button"));
  await page.keyboard.press("Tab");
  check((await focused()) === "Cancel", T("Tab stays inside the dialog"));
  await page.keyboard.press("Shift+Tab");
  check((await focused()) === "Delete model and file", T("Shift+Tab stays inside the dialog"));
  await shoot("dialog");
  await page.keyboard.press("Escape");
  await dialog.waitFor({ state: "detached", timeout: TIMEOUT });
  check((await focused()) === "Actions for Spark", T("Escape cancels and gives focus back to the ⋮ button"));
  await openDialog("Spark");
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await dialog.waitFor({ state: "detached", timeout: TIMEOUT });
  check((await byAlias("Spark"))?.id === spark.id && (await exists(spark.path)), T("cancelling leaves the model and its file in place"));

  // --- 4. the smallest window ---------------------------------------------------
  await resizeMain(app, 960, 640);
  await waitFor(T("the window shrinks to its minimum"), async () => (await page.evaluate(() => window.innerWidth)) <= 960 || "still wide");
  await trigger("Spark").scrollIntoViewIfNeeded();
  await openMenu("Spark");
  check(await waitFor(T("the menu is inside the window at 960×640"), () => insideWindow(menu)), T("the menu is fully on screen at 960×640"));
  await shoot("menu-960x640");
  await menu.getByRole("menuitem", { name: "Delete model…", exact: true }).click();
  await dialog.waitFor({ timeout: TIMEOUT });
  check(await waitFor(T("the dialog is inside the window at 960×640"), () => insideWindow(dialog)), T("the dialog is fully on screen at 960×640"));
  await buttonsOnScreen("downloaded, 960×640", "Delete model and file");
  await shoot("dialog-960x640");
  await page.keyboard.press("Escape");
  await dialog.waitFor({ state: "detached", timeout: TIMEOUT });
  await resizeMain(app, 1440, 900);
  await waitFor(T("the window grows back"), async () => (await page.evaluate(() => window.innerWidth)) > 960 || "still small");

  // --- 5. a running download ----------------------------------------------------
  const busyPath = `/m/busy-${theme}.gguf`;
  host.route(busyPath, keeperBytes, { allowed: 64 * 1024 });
  const busy = await post("/api/v1/models/download", { url: at(busyPath) });
  const busyJob = busy.json?.job;
  await waitFor(T("a download is running"), async () => (await job(busyJob)).status?.state === "running" || "not running");
  await openDialog(`Keeper-${theme}`);
  const confirmKeeper = dialog.getByRole("button", { name: "Delete model and file" });
  await waitFor(T("the dialog says to wait for the download"), async () => /downloading\. Wait for it to finish/.test(await dialog.innerText()) || "no wait notice");
  check(!(await confirmKeeper.isEnabled()), T("while a download runs, the confirm button is disabled"));
  await shoot("dialog-busy");
  const refused = await api(`/api/v1/models/${encodeURIComponent(keeper.id)}?delete_file=true`, { method: "DELETE" });
  check(refused.json?.error?.code === "model_operation_in_progress", T(`the Gateway itself refuses a removal during a download (${refused.status} ${refused.json?.error?.code})`));
  check(await exists(keeper.path), T("the refused removal left the file in place"));
  await post(`/api/v1/jobs/${busyJob}/cancel`, {});
  await waitFor(T("the download is cancelled"), async () => (await job(busyJob)).status?.state === "cancelled" || JSON.stringify((await job(busyJob)).status));
  check(await waitFor(T("the confirm button is enabled once nothing runs"), async () => (await confirmKeeper.isEnabled()) || "still disabled"), T("once the download stops, the confirm button is usable again"));
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await dialog.waitFor({ state: "detached", timeout: TIMEOUT });

  // --- 6. a loaded model (simulated) ---------------------------------------------
  await page.route(`${GATEWAY}/api/v1/models`, async (route) => {
    const response = await route.fetch();
    const body = await response.json();
    for (const row of body.data ?? []) if (row.id === keeper.id) row.state = "loaded";
    await route.fulfill({ response, json: body });
  });
  await page.getByRole("button", { name: "Refresh the model list" }).click();
  await waitFor(T("the table shows the model as loaded"), async () => (await page.locator("tbody tr", { hasText: `Keeper-${theme}` }).innerText()).includes("Loaded") || "not loaded");
  await openDialog(`Keeper-${theme}`);
  const loadedText = (await dialog.innerText()).replace(/\s+/g, " ");
  check(/is loaded\. Unload it in Model settings first/.test(loadedText), T("SIMULATED loaded: the dialog says to unload the model first"));
  check(!(await dialog.getByRole("button", { name: "Delete model and file" }).isEnabled()), T("SIMULATED loaded: the confirm button is disabled"));
  await shoot("dialog-loaded");
  await dialog.getByRole("button", { name: "Open model settings" }).click();
  await dialog.waitFor({ state: "detached", timeout: TIMEOUT });
  await waitFor(T("Open model settings shows that model's details"), async () => (await page.locator("#alias-edit").inputValue().catch(() => "")) === `Keeper-${theme}` || "not shown");
  await page.unroute(`${GATEWAY}/api/v1/models`);
  await page.reload({ waitUntil: "domcontentloaded" });
  await trigger("Stuck").waitFor({ timeout: TIMEOUT });
  check((await byAlias(`Keeper-${theme}`))?.state === "available", T("nothing was unloaded or removed from the dialog"));

  // --- 7. a removal that fails ----------------------------------------------------
  if (process.getuid?.() === 0) {
    console.log(`  ${theme}: running as root, so a read-only directory is writable; the failure step is skipped`);
  } else {
    await chmod(modelsDir, 0o555);
    try {
      await openDialog("Stuck");
      await dialog.getByRole("button", { name: "Delete model and file", exact: true }).click();
      const alert = dialog.getByRole("alert");
      await alert.waitFor({ timeout: TIMEOUT });
      const said = (await alert.innerText()).replace(/\s+/g, " ");
      check(/Nothing was removed\./.test(said) && /could not be deleted/.test(said), T(`the dialog shows the Gateway's error (“${said.slice(0, 140)}…”)`));
      check(/still installed/.test(said), T("the error says the model is still installed"));
      check(await dialog.isVisible(), T("the dialog stays open on a failure"));
      check(await alert.evaluate((el) => document.activeElement === el), T("focus moves to the error, so it is read out"));
      await shoot("dialog-error");
      check((await byAlias("Stuck"))?.id === stuck.id, T("after the failure the model is still in the catalog"));
      check(await exists(stuck.path), T("after the failure its file is still there"));
      check((await page.locator("tbody tr", { hasText: "Stuck" }).count()) >= 1, T("after the failure the table still lists it"));
    } finally {
      await chmod(modelsDir, 0o755);
    }
    // Fixed; the same dialog's retry succeeds.
    await dialog.getByRole("button", { name: "Delete model and file" }).click();
    await dialog.waitFor({ state: "detached", timeout: TIMEOUT });
    check(!(await byAlias("Stuck")) && !(await exists(stuck.path)), T("a retry after the fix removes the model and its file"));
  }

  // --- 8. deleting an imported model: the user's own original -----------------------
  await openDialog("Mine");
  const importedTitle = (await dialog.getByRole("heading").innerText()).trim();
  check(importedTitle === "Delete “Mine”?", T(`the dialog names the imported model (“${importedTitle}”)`));
  const warning = dialog.locator(".dialog__warning");
  check((await warning.count()) === 1 && (await warning.isVisible()), T("the dialog leads with a separate warning about the original file"));
  const warned = (await warning.innerText().catch(() => "")).replace(/\s+/g, " ");
  check(
    /Your original file will be deleted\./.test(warned) && /your own original file/.test(warned) && /did not make a copy/.test(warned) && /from disk/.test(warned),
    T(`the warning says it is the user's own original, never copied, and will be deleted from disk (“${warned.slice(0, 160)}…”)`),
  );
  const importedText = (await dialog.innerText()).replace(/\s+/g, " ");
  check(/permanently deleted from disk/.test(importedText), T("the dialog says the file will be permanently deleted from disk"));
  check((await dialog.locator(".dialog__path").innerText()).trim() === mine.path, T("the dialog shows the original file's path on its own line"));
  check((await focused()) === "Cancel", T("focus starts on Cancel"));
  await confirmReads("imported, 1440×900", "Delete model and original file");
  await buttonsOnScreen("imported, 1440×900", "Delete model and original file");
  await shoot("dialog-imported");
  // The same dialog at the smallest window: everything on screen, buttons whole.
  await resizeMain(app, 960, 640);
  await waitFor(T("the window shrinks to its minimum"), async () => (await page.evaluate(() => window.innerWidth)) <= 960 || "still wide");
  check(await waitFor(T("the imported dialog is inside the window at 960×640"), () => insideWindow(dialog)), T("the imported dialog is fully on screen at 960×640"));
  await buttonsOnScreen("imported, 960×640", "Delete model and original file");
  await shoot("dialog-imported-960x640");
  await resizeMain(app, 1440, 900);
  await waitFor(T("the window grows back"), async () => (await page.evaluate(() => window.innerWidth)) > 960 || "still small");
  await dialog.getByRole("button", { name: "Delete model and original file", exact: true }).click();
  await dialog.waitFor({ state: "detached", timeout: TIMEOUT });
  const keptNotice = page.locator(".removed-notice");
  await keptNotice.waitFor({ timeout: TIMEOUT });
  const deletedSaid = await keptNotice.innerText();
  check(deletedSaid.includes(`Deleted “Mine” and your original file at ${mine.path}.`), T(`the panel says the original file was deleted (“${deletedSaid.trim()}”)`));
  check(!(await byAlias("Mine")), T("the imported model is gone from the catalog"));
  check(!(await exists(minePath)), T("the original file in IMPORT_ROOT is deleted"));
  check(await exists(join(importDir, `neighbour-${theme}.gguf`)), T("the file beside it is still there"));
  check((await sha(listedPath)) === fingerprints.get(listedPath), T("another imported file beside it is untouched"));

  // --- 8b. Remove from list: the file stays -------------------------------------------
  const listedAlias = `Listing-${theme}`;
  await openDialog(listedAlias, "Remove from list…");
  const listTitle = (await dialog.getByRole("heading").innerText()).trim();
  check(listTitle === `Remove “${listedAlias}” from the list?`, T(`the list-only dialog says what it does (“${listTitle}”)`));
  const listText = (await dialog.innerText()).replace(/\s+/g, " ");
  check(/stays where it is/.test(listText) && /Nothing is deleted from disk/.test(listText), T("the dialog says the file stays and nothing is deleted from disk"));
  check((await dialog.locator(".dialog__path").innerText()).trim() === listed.path, T("the dialog shows where the file stays"));
  check((await warning.count()) === 0, T("the list-only dialog carries no deletion warning"));
  check((await dialog.getByRole("button", { name: /delete/i }).count()) === 0, T("nothing in the list-only dialog offers to delete a file"));
  await buttonsOnScreen("list-only, 1440×900", "Remove from list");
  await shoot("dialog-list-only");
  await dialog.getByRole("button", { name: "Remove from list", exact: true }).click();
  await dialog.waitFor({ state: "detached", timeout: TIMEOUT });
  await waitFor(T("the panel says the file was kept"), async () => (await keptNotice.innerText().catch(() => "")).includes(`Its file was kept at ${listed.path}; nothing was deleted from disk.`) || (await keptNotice.innerText().catch(() => "")));
  check(!(await byAlias(listedAlias)), T("the list-only model is gone from the catalog"));
  check((await sha(listedPath)) === fingerprints.get(listedPath), T("its file is untouched, byte for byte"));

  // --- 8c. a symbolic link substituted at a model's path --------------------------------
  // Same bytes, same size, so the only thing wrong is that the path is now a
  // link. Deleting it would remove the link and report a deletion while the
  // bytes stayed where it points; the Gateway refuses, and nothing changes.
  const linkTarget = join(modelsDir, `linked-target-${theme}.bin`);
  await rename(linked.path, linkTarget);
  await symlink(linkTarget, linked.path);
  fingerprints.set(linkTarget, await sha(linkTarget));
  await openDialog(`Linked-${theme}`);
  await dialog.getByRole("button", { name: "Delete model and file", exact: true }).click();
  const linkAlert = dialog.getByRole("alert");
  await linkAlert.waitFor({ timeout: TIMEOUT });
  const linkSaid = (await linkAlert.innerText()).replace(/\s+/g, " ");
  check(/Nothing was removed\./.test(linkSaid) && /symbolic link/.test(linkSaid), T(`the dialog shows why the link was refused (“${linkSaid.slice(0, 160)}…”)`));
  await shoot("dialog-symlink");
  check(await isLink(linked.path), T("the link is still there"));
  check((await sha(linkTarget)) === fingerprints.get(linkTarget), T("the link's target is intact, byte for byte"));
  check((await byAlias(`Linked-${theme}`))?.id === linked.id, T("the model is still in the catalog"));
  await dialog.getByRole("button", { name: "Cancel", exact: true }).click();
  await dialog.waitFor({ state: "detached", timeout: TIMEOUT });

  // --- 9. a downloaded model ------------------------------------------------------
  await openDialog("Spark");
  await dialog.getByRole("button", { name: "Delete model and file" }).click();
  await dialog.waitFor({ state: "detached", timeout: TIMEOUT });
  await waitFor(T("the panel says the model and its file were deleted"), async () => (await keptNotice.innerText().catch(() => "")).includes("Deleted “Spark” and its downloaded file.") || "not yet");
  check(await keptNotice.evaluate((el) => document.activeElement === el), T("focus moves to the outcome, so it is read out"));
  await waitFor(T("the row goes from the table"), async () => (await trigger("Spark").count()) === 0 || "still listed");
  check(!(await byAlias("Spark")), T("the downloaded model is gone from the catalog"));
  check(!(await exists(spark.path)), T("its downloaded file is deleted"));
  await shoot("deleted");

  // A removed model's finished job must not bring it back as a pending row
  // ("Adding to your models"), now or after a reload.
  const phantom = page.locator("tr.pending-row", { hasText: "Adding to your models" });
  check(await waitFor(T("no removed model is shown as arriving"), async () => (await phantom.count()) === 0 || `${await phantom.count()} phantom row(s)`), T("no deleted model comes back as “Adding to your models”"));
  await page.reload({ waitUntil: "domcontentloaded" });
  await trigger(`Keeper-${theme}`).waitFor({ timeout: TIMEOUT });
  check(await waitFor(T("none after a reload either"), async () => (await phantom.count()) === 0 || `${await phantom.count()} phantom row(s)`), T("nor after reloading the page"));

  // --- 10. nothing else changed ----------------------------------------------------
  for (const [path, digest] of fingerprints) {
    if (path === minePath) continue;
    check((await exists(path)) && (await sha(path)) === digest, T(`untouched: ${path.slice(path.lastIndexOf("/") + 1)}`));
  }
  check(await exists(modelsDir), T("the models directory is still there"));
  check(await exists(stagingDir), T("the staging directory is still there"));
  check(await exists(importDir), T("the imported file's directory is still there"));
  const after = new Set((await models()).map((model) => model.id));
  const gone = [...before].filter((id) => !after.has(id)).sort();
  const want = [spark.id, mine.id, listed.id, ...(process.getuid?.() === 0 ? [] : [stuck.id])].sort();
  check(JSON.stringify(gone) === JSON.stringify(want), T(`exactly the removed models left the catalog (${gone.join(", ")})`));
  if (process.getuid?.() === 0) {
    // Leave the next pass a free "Stuck" alias.
    await api(`/api/v1/models/${encodeURIComponent(stuck.id)}?delete_file=true`, { method: "DELETE" });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
