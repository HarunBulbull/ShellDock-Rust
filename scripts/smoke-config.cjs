// Writes a Tauri `--config` overlay for native smoke builds.
//
// WebView2 ignores WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS on GitHub's Windows
// runners, so CI passes the remote debugging port as the app's own browser
// arguments instead. Only test builds use this overlay; released installers
// never enable remote debugging.
//
// Usage: node scripts/smoke-config.cjs <output.json> --port <n> [--identifier <id>]
const { readFileSync, writeFileSync, mkdirSync } = require("node:fs");
const { dirname, resolve } = require("node:path");

const [output, ...rest] = process.argv.slice(2);
const option = (name) => {
  const index = rest.indexOf(name);
  return index >= 0 ? rest[index + 1] : undefined;
};
const port = Number(option("--port"));
const identifier = option("--identifier");
if (!output || !Number.isInteger(port) || port < 1024 || port > 65535)
  throw Error(
    "Usage: smoke-config.cjs <output.json> --port <1024-65535> [--identifier id]",
  );
if (
  identifier !== undefined &&
  !/^com\.harunbulbul\.shelldock\.smoke\.[a-f0-9]+$/.test(identifier)
)
  throw Error(
    "Smoke identifiers must be com.harunbulbul.shelldock.smoke.<hex>.",
  );

const base = JSON.parse(
  readFileSync(resolve(__dirname, "../src-tauri/tauri.conf.json"), "utf8"),
);
// JSON merge patches replace arrays, so every window is copied in full.
// Keep wry's default flags, which an explicit value would otherwise drop.
const windows = base.app.windows.map((window) => ({
  ...window,
  additionalBrowserArgs: [
    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection",
    `--remote-debugging-port=${port}`,
    "--remote-debugging-address=127.0.0.1",
  ].join(" "),
}));
const overlay = { app: { windows } };
if (identifier) overlay.identifier = identifier;
mkdirSync(dirname(resolve(output)), { recursive: true });
writeFileSync(output, JSON.stringify(overlay, null, 2));
console.log(`Smoke config written to ${output} (debug port ${port}).`);
