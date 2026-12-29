// Drives the page of `muundo view` in a headless browser: on a small project,
// opens the page written with `--out`, goes down from units to files to
// entities and reads a section of evidence; then the same on the local server.
//
// Run it through `scripts/view_e2e.sh`, which kills it after 240 seconds.
// PLAYWRIGHT_CORE: the `playwright-core` package (default: as Node resolves it).
// CHROMIUM: a Chromium executable (default: the one playwright-core expects).
// MUUNDO: the binary (default: target/debug/muundo).
"use strict";

const assert = require("node:assert");
const { execFileSync, spawn } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const readline = require("node:readline");
const { pathToFileURL } = require("node:url");

const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright-core");
const muundo = path.resolve(process.env.MUUNDO || path.join(__dirname, "..", "target", "debug", "muundo"));
const env = { ...process.env, MUUNDO_NO_BROWSER: "1" };
const WAIT = 60_000;

const PROJECT = {
  "app/pyproject.toml": '[project]\nname = "app"\n',
  "app/main.py": "from lib.core import helper\n\n\ndef run():\n    helper()\n    return step()\n\n\ndef step():\n    return 2\n",
  "lib/pyproject.toml": '[project]\nname = "lib"\n',
  "lib/__init__.py": "",
  "lib/core.py": "def helper():\n    return 1\n",
};

function project() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "muundo-view-e2e-"));
  for (const [name, text] of Object.entries(PROJECT)) {
    const file = path.join(root, name);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, text);
  }
  return root;
}

async function serve(root) {
  const child = spawn(muundo, ["view", "--root", root], { env, stdio: ["ignore", "pipe", "inherit"] });
  const url = await new Promise((resolve, reject) => {
    readline.createInterface({ input: child.stdout }).once("line", resolve);
    child.once("exit", (code) => reject(new Error(`muundo view exited with ${code}`)));
  });
  return { child, url };
}

async function walk(browser, url) {
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  page.setDefaultTimeout(WAIT);
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  page.on("console", (message) => message.type() === "error" && errors.push(message.text()));

  const drawn = () => page.waitForFunction(() => /\d+ nodes, \d+ edges$/.test(document.querySelector(".status")?.textContent ?? ""));
  const trail = () => page.locator(".elili nav button").allTextContents();
  const panel = page.locator(".elili aside .details > div").first();
  // `shown` is what the result reads, when the query names a path.
  const select = async (query, shown = query) => {
    await page.fill(".elili input[type=search]", query);
    await page.locator(".elili .results button", { hasText: shown }).first().click();
    await panel.locator("dt").first().waitFor();
  };
  const goDown = async () => {
    await panel.getByRole("button", { name: "Open" }).click();
    await drawn();
  };

  await page.goto(url);
  await drawn();
  assert.deepStrictEqual(await trail(), ["Units"]);

  await select("app");
  assert.match(await panel.textContent(), /Contents/);
  await goDown();
  assert.deepStrictEqual(await trail(), ["Units", "app"]);

  await select("main.py");
  await goDown();
  assert.deepStrictEqual(await trail(), ["Units", "app", "main.py"]);

  await select("main.py::run", "run");
  const evidence = await panel.textContent();
  assert.match(evidence, /Calls/);
  assert.match(evidence, /app\/main\.py/);

  assert.deepStrictEqual(errors, []);
  await page.close();
}

(async () => {
  const root = project();
  // Software WebGL, so that the page draws on a machine without a GPU.
  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM || undefined,
    args: ["--use-gl=angle", "--use-angle=swiftshader", "--enable-unsafe-swiftshader"],
  });
  let server;
  try {
    const out = path.join(root, "view.html");
    execFileSync(muundo, ["view", "--root", root, "--out", out], { env, stdio: "inherit" });
    await walk(browser, pathToFileURL(out).href);
    console.log("ok: the written page");
    server = await serve(root);
    await walk(browser, server.url);
    console.log("ok: the local server");
  } finally {
    server?.child.kill("SIGINT");
    await browser.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
