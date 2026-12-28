// Run with Node and playwright-core installed. Uses the installed Chrome in a fresh profile.
// node scripts/test-dev-web.mjs <mir> <runtime> [--headed]
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { chromium } from "playwright-core";

const [, , mir, runtime, mode] = process.argv;
const headless = mode !== "--headed";
const root = mkdtempSync(join(tmpdir(), "mir-web-test-"));
const game = join(root, "game");
let browser, dev, log = "";
async function until(check) {
  for (let i = 0; i < 300; i++) {
    if (check()) return;
    await sleep(100);
  }
  throw Error("Timed out waiting for " + check + "\n" + log);
}

try {
  execFileSync(mir, ["new", game, "--name", "Original", "--template", "starter-2d"]);
  dev = spawn(mir, ["dev", game, "--web", "--runtime", runtime]);
  dev.stderr.on("data", chunk => { log += chunk; });
  await until(() => log.includes("web generation 1;"));
  const url = log.match(/http:\/\/127\.0\.0\.1:\d+\//)[0];
  browser = await chromium.launch({ channel: "chrome", headless, chromiumSandbox: true });
  console.log(browser.version(), { headless });
  const page = await browser.newPage();
  let loads = 0;
  page.on("framenavigated", () => loads++);
  // Observe the real worker without substituting a mock runtime.
  await page.addInitScript(() => {
    window.stats = { frames: 0, input: 0 };
    window.Worker = class extends Worker {
      constructor(...args) {
        super(...args);
        this.addEventListener("message", e => {
          if (e.data.type === "frame") window.stats.frames++;
        });
      }
      postMessage(data, ...args) {
        if (data.type === "toggle-debug") window.stats.input++;
        return super.postMessage(data, ...args);
      }
    };
  });
  async function check(generation, name) {
    await until(() => loads >= generation);
    await page.waitForFunction(n =>
      document.baseURI.endsWith("/" + n + "/") && window.stats.frames > 2, generation);
    await page.keyboard.press("F3");
    const result = await page.evaluate(async () => {
      const game = await (await fetch("./game.json")).json();
      return [window.stats.input, (game.project || game).name];
    });
    assert.deepEqual(result, [1, name]);
    assert.equal(loads, generation);
  }
  await page.goto(url);
  await check(1, "Original");
  const manifest = join(game, "mir.project.toml");
  const original = readFileSync(manifest, "utf8");
  writeFileSync(manifest, "[");
  await until(() => log.includes("retaining last successful game"));
  const frames = await page.evaluate(() => window.stats.frames);
  await sleep(900);
  assert.equal(loads, 1);
  assert(await page.evaluate(() => window.stats.frames) > frames);
  for (const [n, name] of [[2, "Second"], [3, "Third"]]) {
    writeFileSync(manifest, original.replace("Original", name));
    await check(n, name);
  }
  await sleep(900);
  assert.equal(loads, 3);
  console.log("PASS", loads, "page loads");
} finally {
  await browser?.close();
  if (dev && dev.exitCode === null) {
    const closed = new Promise(resolve => dev.once("close", resolve));
    if (dev.kill()) await closed;
  }
  rmSync(root, { recursive: true, force: true, maxRetries: 3 });
}
