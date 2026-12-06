// Read-only native smoke test. It launches only this project's built executable,
// opens and cancels a connection form, and never writes a saved connection.
const { chromium } = require("@playwright/test");
const { spawn } = require("node:child_process");
const { resolve, join, dirname, basename } = require("node:path");
const { tmpdir } = require("node:os");
const { access, mkdir, mkdtemp, writeFile, rm } = require("node:fs/promises");
const net = require("node:net");
const assert = require("node:assert/strict");

// CI job logs are private; GitHub annotations are not. Failures are reported
// as annotations so the cause is visible without signing in.
let stage = "start";
let appOutput = "";
function annotate(level, title, message) {
  if (!process.env.GITHUB_ACTIONS) return;
  const clean = String(message)
    .replace(/%/g, "%25")
    .replace(/\r/g, "")
    .replace(/\n/g, "%0A");
  console.log(`::${level} title=${title}::${clean}`);
}

/** Process, window and WebView2 log state, for failures on CI runners. */
async function webviewDiagnostics() {
  const { execFile } = require("node:child_process");
  const script = [
    "$ErrorActionPreference='SilentlyContinue'",
    "'--- shelldock ---'",
    "Get-Process shelldock | ForEach-Object { 'pid=' + $_.Id + ' window=' + $_.MainWindowHandle + ' title=' + $_.MainWindowTitle + ' responding=' + $_.Responding + ' session=' + $_.SessionId }",
    "'--- msedgewebview2 ---'",
    "$browsers = Get-CimInstance Win32_Process -Filter \"Name='msedgewebview2.exe'\" | Where-Object { $_.CommandLine -notmatch '--type=' }",
    "$browsers | ForEach-Object { 'browser pid=' + $_.ProcessId + ' args=' + ($_.CommandLine -replace '^.*?msedgewebview2.exe\"?\\s*', '') }",
    "'--- listening ---'",
    "$ids = @($browsers | ForEach-Object { $_.ProcessId }); Get-NetTCPConnection -State Listen | Where-Object { $ids -contains $_.OwningProcess } | ForEach-Object { $_.LocalAddress + ':' + $_.LocalPort + ' pid=' + $_.OwningProcess }",
    "'--- policies ---'",
    "foreach ($k in 'HKLM:/SOFTWARE/Policies/Microsoft/Edge', 'HKLM:/SOFTWARE/Policies/Microsoft/Edge/WebView2', 'HKCU:/SOFTWARE/Policies/Microsoft/Edge', 'HKCU:/SOFTWARE/Policies/Microsoft/Edge/WebView2') { if (Test-Path $k) { $k; (Get-ItemProperty $k | Out-String -Width 300).Trim() } }",
    "'--- env ---'",
    "Get-ChildItem env: | Where-Object { $_.Name -like 'WEBVIEW2*' } | ForEach-Object { $_.Name + '=' + $_.Value }",
    "'--- runtime ---'",
    "Get-ChildItem 'HKLM:/SOFTWARE/WOW6432Node/Microsoft/EdgeUpdate/Clients' | ForEach-Object { $p = Get-ItemProperty $_.PSPath; if ($p.name) { $p.name + ' ' + $p.pv } }",
    "'--- EBWebView ---'",
    "$d = Join-Path $env:LOCALAPPDATA 'com.harunbulbul.shelldock/EBWebView'; if (Test-Path $d) { Get-ChildItem $d | Select-Object -First 12 | ForEach-Object { $_.Name } } else { 'missing: ' + $d }",
    "$log = Get-ChildItem $d -Recurse -Filter '*debug.log' | Select-Object -First 1; if ($log) { Get-Content $log.FullName -Tail 25 }",
  ].join("; ");
  return new Promise((done) =>
    execFile(
      "powershell.exe",
      ["-NoProfile", "-Command", script],
      { timeout: 30_000, windowsHide: true },
      (_error, stdout, stderr) => done(`${stdout}${stderr}`.slice(0, 3500)),
    ),
  );
}

async function main() {
  if (process.platform !== "win32")
    throw new Error("This smoke test requires Windows and WebView2.");
  const executable = resolve(
    process.argv[2] || "src-tauri/target/release/shelldock.exe",
  );
  await access(executable);
  const localFixture = await mkdtemp(join(tmpdir(), "shelldock-native-local-"));
  await mkdir(join(localFixture, "folder"));
  await writeFile(
    join(localFixture, "merhaba.txt"),
    "Native local browser fixture",
  );
  // CI builds bake the debugging port into the app (scripts/smoke-config.cjs)
  // because WebView2 ignores the environment variable on hosted runners.
  const fixedPort = Number(process.env.SHELLDOCK_SMOKE_CDP_PORT) || 0;
  let port = fixedPort;
  if (!port) {
    const reservation = net.createServer();
    await new Promise((done) => reservation.listen(0, "127.0.0.1", done));
    port = reservation.address().port;
    await new Promise((done) => reservation.close(done));
  }
  stage = "launch";
  const child = spawn(executable, [], {
    windowsHide: true,
    env: {
      ...process.env,
      ...(fixedPort
        ? {}
        : {
            WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${port} --remote-debugging-address=127.0.0.1 --enable-logging --v=0`,
          }),
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
  const collect = (chunk) => {
    appOutput = (appOutput + chunk.toString()).slice(-4000);
  };
  child.stdout.on("data", collect);
  child.stderr.on("data", collect);
  let browser;
  let startupError;
  child.on("error", (error) => {
    startupError = error;
  });
  try {
    stage = "wait for WebView2 debugging endpoint";
    // A fresh CI runner creates the WebView2 profile on first start.
    const deadline = Date.now() + 120_000;
    while (true) {
      if (startupError) throw startupError;
      if (child.exitCode !== null)
        throw new Error(
          `Application exited during startup: ${child.exitCode}` +
            (child.exitCode === 0
              ? " (another ShellDock window is probably open; single-instance mode hands off to it — close it and retry)"
              : ""),
        );
      try {
        const response = await fetch(`http://127.0.0.1:${port}/json/version`);
        if (response.ok) break;
      } catch {}
      if (Date.now() > deadline)
        throw new Error(
          "WebView2 did not expose the test debugging endpoint within 120 seconds.\n" +
            (await webviewDiagnostics()),
        );
      await new Promise((done) => setTimeout(done, 250));
    }
    stage = "attach to WebView2";
    browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`);
    const context = browser.contexts()[0];
    let page;
    for (let attempt = 0; attempt < 300; attempt++) {
      page = context
        .pages()
        .find(
          (candidate) =>
            !candidate.url().startsWith("devtools:") &&
            candidate.url() !== "about:blank",
        );
      if (page) break;
      await new Promise((done) => setTimeout(done, 100));
    }
    if (!page) throw new Error("Application WebView page was not created.");
    const errors = [];
    page.on("pageerror", (error) => errors.push(error.message));
    stage = "render welcome screen";
    await page
      .getByRole("heading", { name: "Your Remote Workspace" })
      .waitFor({ timeout: 60_000 });
    assert.equal(await page.getByText("Browser preview ·").count(), 0);
    stage = "native IPC";
    const connections = await page.evaluate(() =>
      window.__TAURI_INTERNALS__.invoke("list_connections"),
    );
    assert.equal(
      await page.evaluate(() =>
        window.__TAURI_INTERNALS__.invoke("plugin:app|identifier"),
      ),
      "com.harunbulbul.shelldock",
      "Release must use the production application identifier.",
    );
    assert.ok(
      Array.isArray(connections),
      "Native IPC must return the saved connection list.",
    );
    stage = "local filesystem listing";
    const listing = await page.evaluate(
      (path) => window.__TAURI_INTERNALS__.invoke("list_local", { path }),
      localFixture,
    );
    assert.deepEqual(
      listing.entries.map((entry) => entry.name),
      ["folder", "merhaba.txt"],
    );
    assert.equal(listing.entries[0].directory, true);
    stage = "connection form";
    await page
      .getByRole("button", { name: "New Connection", exact: true })
      .click();
    await page.getByRole("dialog").waitFor();
    assert.equal(
      await page.getByRole("button", { name: "Save connection" }).isEnabled(),
      true,
    );
    await page.getByRole("button", { name: "Close", exact: true }).click();
    stage = "screenshot";
    await mkdir("docs/screenshots", { recursive: true });
    // Never write screenshots containing the user's saved server identities.
    // Full file-manager screenshots come from the isolated fixture profile.
    if (connections.length === 0)
      await page.screenshot({ path: "docs/screenshots/windows-native.png" });
    stage = "browser errors";
    assert.deepEqual(errors, []);
    console.log(
      "PASS: native WebView2 startup, Rust IPC/local filesystem listing, connection form, no browser errors.",
    );
  } finally {
    if (browser) await browser.close().catch(() => {});
    child.kill();
    await new Promise((done) => {
      if (!child.pid || child.exitCode !== null || child.signalCode !== null)
        done();
      else child.once("exit", done);
    });
    if (
      dirname(localFixture) === resolve(tmpdir()) &&
      basename(localFixture).startsWith("shelldock-native-local-")
    )
      await rm(localFixture, { recursive: true, force: true });
  }
}
main().catch((error) => {
  console.error(error);
  annotate(
    "error",
    `Desktop smoke failed at: ${stage}`,
    `${error?.message ?? error}${appOutput ? `\n--- app output ---\n${appOutput}` : ""}`,
  );
  process.exitCode = 1;
});
