// Download progress in the real desktop app's main window, light and dark.
//
// Launches the Electron app from a checkout, as `e2e/desktop-router.mjs` does,
// lets it start its own Gateway, and runs the shared download scenario
// (`e2e/download-scenario.mjs`) in the Gateway window. The theme is Electron's
// own `nativeTheme`, which is what the panel's "system" theme follows on a
// user's machine. Under xvfb that does not reach the page's
// `prefers-color-scheme`, so the dark pass also uses the panel's own theme
// button, as a user would; either way the check is on the colours the panel
// actually paints, not on what was asked for.
//
// Environment: ELECTRON_BIN, APP_DIR, GATEWAY_PORT, OUT_DIR, and the app's own
// environment (HERMES_GATEWAY_HOME, HERMES_PORT, HERMES_BIN, HERMES_WEB_ROOT)
// passed through.

import { createWriteStream } from "node:fs";
import { mkdir } from "node:fs/promises";
import { join } from "node:path";
import { _electron as electron } from "playwright";

import { runDownloadScenario } from "./download-scenario.mjs";

const required = (name) => {
  const value = process.env[name];
  if (!value) throw new Error(`${name} is required`);
  return value;
};

const ELECTRON_BIN = required("ELECTRON_BIN");
const APP_DIR = required("APP_DIR");
const GATEWAY = `http://127.0.0.1:${Number(required("GATEWAY_PORT"))}`;
const OUT_DIR = process.env.OUT_DIR ?? "desktop-screens";
const TIMEOUT = Number(process.env.RENDER_SETTLE_MS ?? 30000);

/** The panel's own text colour token: what the page actually paints. */
const PAINTED = { light: "#0f172a", dark: "#f1f5f9" };
const painted = (page) =>
  page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue("--text").trim().toLowerCase());

const failures = [];
function check(condition, message) {
  if (!condition) failures.push(message);
  console.log(`  [${condition ? "ok" : "FAIL"}] ${message}`);
}

async function main() {
  await mkdir(OUT_DIR, { recursive: true });
  const log = createWriteStream(join(OUT_DIR, "desktop-downloads.log"));
  const env = { ...process.env };
  delete env.ELECTRON_RUN_AS_NODE;
  for (const own of ["ELECTRON_BIN", "APP_DIR", "GATEWAY_PORT", "OUT_DIR"]) delete env[own];

  console.log("== desktop: download progress ==");
  const app = await electron.launch({ executablePath: ELECTRON_BIN, args: [APP_DIR], env, timeout: TIMEOUT * 2 });
  app.process().stdout?.pipe(log);
  app.process().stderr?.pipe(log);
  try {
    const page = await app.firstWindow({ timeout: TIMEOUT * 2 });
    const errors = [];
    page.on("pageerror", (err) => errors.push(String(err)));
    await page.waitForURL(`${GATEWAY}/**`, { timeout: TIMEOUT });
    check(page.url().startsWith(`${GATEWAY}/`), `the main window is the Gateway's panel (${page.url()})`);
    await page.getByText("Dashboard", { exact: true }).first().waitFor({ timeout: TIMEOUT });

    for (const theme of ["light", "dark"]) {
      await app.evaluate(({ nativeTheme }, source) => {
        nativeTheme.themeSource = source;
      }, theme);
      const dark = await app.evaluate(({ nativeTheme }) => nativeTheme.shouldUseDarkColors);
      check(dark === (theme === "dark"), `Electron's own theme is ${theme}`);
      if ((await painted(page)) !== PAINTED[theme]) {
        const toggle = page.getByRole("button", { name: `Switch to ${theme} theme` });
        if (await toggle.count()) await toggle.first().click();
        await page.waitForFunction(
          (want) => getComputedStyle(document.documentElement).getPropertyValue("--text").trim().toLowerCase() === want,
          PAINTED[theme],
          { timeout: TIMEOUT },
        ).catch(() => {});
      }
      console.log(`  -- download progress (${theme}) --`);
      await runDownloadScenario(page, {
        base: GATEWAY,
        check: (ok, message) => check(ok, `${theme}: ${message}`),
        shoot: (name) => page.screenshot({ path: join(OUT_DIR, `desktop-${name}-${theme}.png`) }),
        timeout: TIMEOUT,
      });
      const colour = await painted(page);
      check(colour === PAINTED[theme], `the panel painted the ${theme} theme (--text ${colour})`);
    }
    check(errors.length === 0, `no uncaught page error${errors.length ? ` (${errors[0]})` : ""}`);
  } catch (err) {
    failures.push(err instanceof Error ? err.message : String(err));
    console.log(`  [FAIL] ${err}`);
    const [window] = app.windows();
    await window?.screenshot({ path: join(OUT_DIR, "desktop-downloads-failure.png") }).catch(() => {});
  } finally {
    await app.close().catch(() => {});
    log.end();
  }

  if (failures.length) {
    console.error(`\n${failures.length} desktop download check(s) failed:`);
    for (const f of failures) console.error(`  - ${f}`);
    process.exit(1);
  }
  console.log("All desktop download checks passed.");
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
