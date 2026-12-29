// Drives a real browser with the extension, the link and the app together.
//
//   cargo build && node tests/browser/capture.mjs
//
// Needs Playwright's Chromium and, on Linux, a display (Xvfb is enough).
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { createRequire } from "node:module";

const { chromium } = createRequire(import.meta.url)(process.env.PLAYWRIGHT || "playwright");
const root = path.resolve(import.meta.dirname, "../..");
const bin = process.env.MINZAL_BIN || path.join(root, "target/debug");
const work = fs.mkdtempSync(path.join(os.tmpdir(), "minzal-browser-"));
const data = path.join(work, "data");
const saved = path.join(work, "saved");
const env = { ...process.env, MINZAL_DATA_DIR: data, MINZAL_REGISTER: "1" };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// A stand-in for yt-dlp: this test is about how the link gets there.
fs.mkdirSync(path.join(data, "tools"), { recursive: true });
for (const [name, text] of [["yt-dlp", "#!/bin/sh\necho 'ERROR: [youtube] abc: Video unavailable' >&2; exit 1\n"], ["deno", ""], ["yt-dlp.sha256", ""]]) {
  fs.writeFileSync(path.join(data, "tools", name), text, { mode: 0o755 });
}
const cli = (...args) => execFileSync(path.join(bin, "minzal-cli"), args, { env, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] });

async function until(what, check, seconds = 15) {
  for (let i = 0; i < seconds * 10; i++) {
    const value = await check();
    if (value) return value;
    await sleep(100);
  }
  throw new Error(`timed out waiting: ${what}`);
}

// ---- A web site ----

const file = randomBytes(3 << 20);
const small = randomBytes(20 << 10);
const seen = [];
const html = (title, body) => `<!doctype html><title>${title}</title>${body}`;
const server = http.createServer((q, a) => {
  const url = new URL(q.url, "http://x");
  seen.push({ method: q.method, path: url.pathname, headers: q.headers });
  const send = (type, body, extra = {}) => {
    const m = /^bytes=(\d+)-(\d*)$/.exec(q.headers.range || "");
    if (m) {
      const [from, to] = [Number(m[1]), m[2] ? Math.min(Number(m[2]), body.length - 1) : body.length - 1];
      a.writeHead(206, { "content-type": type, "content-range": `bytes ${from}-${to}/${body.length}`, "content-length": to - from + 1, ...extra });
      return a.end(body.subarray(from, to + 1));
    }
    a.writeHead(200, { "content-type": type, "accept-ranges": "bytes", "content-length": body.length, ...extra });
    a.end(q.method === "HEAD" ? undefined : body);
  };
  const attach = (name) => ({ "content-disposition": `attachment; filename="${name}"` });
  const p = url.pathname;
  if (p === "/") {
    const page = `<a id=big href=/get?id=7>big</a> <a id=small href=/small>small</a> <a id=page-data href=/page-data>data</a> <a id=moved href=/moved>moved</a>
      <a href=/one.zip>one</a> <a href=/two.zip>two</a>
      <form method=post action=/form><button id=form>form</button></form>
      <button id=blob onclick="const a=document.createElement('a');a.href=window.URL.createObjectURL(new Blob([new Uint8Array(3e6)]));a.download='blob.bin';a.click()">blob</button>`;
    a.writeHead(200, { "content-type": "text/html", "set-cookie": ["session=secret; Path=/; HttpOnly"] });
    return a.end(html("Files", page));
  }
  if (p === "/get") {
    // As on many sites: only for the signed-in user who comes from the page.
    if (q.headers.cookie !== "session=secret" || !q.headers.referer) return a.writeHead(403).end();
    return send("application/octet-stream", file, attach("report 2026.zip"));
  }
  if (p === "/moved") return a.writeHead(302, { location: "/get?id=8" }).end();
  if (p === "/form") return send("application/octet-stream", file, attach("form.zip"));
  if (p === "/page-data") return send("application/octet-stream", small, attach("settings.dat"));
  if (p === "/small") return send("application/octet-stream", small, attach("small.zip"));
  if (/^\/(one|two)\.zip$/.test(p)) return send("application/zip", file);
  if (p === "/watch") {
    a.writeHead(200, { "content-type": "text/html" });
    return a.end(html("(2) My film", `<video id=v src=/clip.mp4 width=480 height=270 controls muted></video><script>fetch("/live/master.m3u8").then(()=>fetch("/live/low.m3u8"))</script>`));
  }
  if (p === "/clip.mp4") return send("video/mp4", file);
  if (p === "/live/master.m3u8") return send("application/vnd.apple.mpegurl", Buffer.from("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100000\nlow.m3u8\n"));
  if (p === "/live/low.m3u8") return send("application/vnd.apple.mpegurl", Buffer.from("#EXTM3U\n#EXTINF:4,\ns0.ts\n#EXT-X-ENDLIST\n"));
  a.writeHead(404).end();
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const site = `http://127.0.0.1:${server.address().port}`;

// ---- The app, without questions ----

let app;
function startApp() {
  app = spawn(path.join(bin, "minzal"), ["--hidden"], { env, stdio: "ignore" });
}
const running = () => {
  try {
    cli("list");
    return true;
  } catch {
    return false;
  }
};
const list = () => {
  const db = new DatabaseSync(path.join(data, "minzal.db"), { readOnly: true });
  try {
    return db.prepare("select data from downloads order by id").all().map((r) => JSON.parse(r.data));
  } finally {
    db.close();
  }
};

let context;
let failed = false;
try {
  startApp();
  await until("the app starts", running);
  cli("quit");
  await until("the app stops", () => app.exitCode !== null);
  const db = new DatabaseSync(path.join(data, "minzal.db"));
  const settings = JSON.stringify({ download_dir: saved, confirm: false, notify: false });
  db.prepare("insert or replace into store values ('settings', ?)").run(settings);
  db.close();

  const profile = path.join(work, "profile");
  const hosts = path.join(profile, "NativeMessagingHosts");
  fs.mkdirSync(hosts, { recursive: true });
  const id = "jbfgimecpiamkhppclogbnidnjopdbfl";
  fs.writeFileSync(
    path.join(hosts, "app.minzal.link.json"),
    JSON.stringify({ name: "app.minzal.link", description: "test", type: "stdio", path: path.join(bin, "minzal-host"), allowed_origins: [`chrome-extension://${id}/`] }),
  );
  const kept = path.join(work, "kept");
  fs.mkdirSync(path.join(profile, "Default"));
  fs.writeFileSync(path.join(profile, "Default/Preferences"), JSON.stringify({
    download: { default_directory: kept },
    // As for everyone who loads the extension from a folder.
    extensions: { ui: { developer_mode: true } },
    // No question about several downloads in a row.
    profile: { default_content_setting_values: { automatic_downloads: 1 } },
  }));
  // An old version, as if the app was updated and the browser did not notice yet.
  const extension = path.join(work, "extension");
  fs.cpSync(path.join(root, "extension"), extension, { recursive: true });
  const manifest = JSON.parse(fs.readFileSync(path.join(extension, "manifest.json"), "utf8"));
  const writeVersion = (version) => fs.writeFileSync(path.join(extension, "manifest.json"), JSON.stringify({ ...manifest, version }));
  writeVersion("0.0.1");
  context = await chromium.launchPersistentContext(profile, {
    channel: "chromium",
    headless: false,
    env: { ...env, LANGUAGE: "en-US" },
    ignoreDefaultArgs: ["--disable-extensions"],
    args: ["--lang=en-US", `--disable-extensions-except=${extension}`, `--load-extension=${extension}`],
  });
  const worker = context.serviceWorkers()[0] || (await context.waitForEvent("serviceworker"));
  assert.equal(new URL(worker.url()).host, id, "the extension has the id that the app expects");
  await worker.evaluate((v) => chrome.storage.local.set({ triedVersion: v }), manifest.version);

  const page = await context.newPage();
  // Playwright normally handles downloads itself, before extensions see them.
  const cdp = await context.newCDPSession(page);
  await cdp.send("Browser.setDownloadBehavior", { behavior: "default" });

  const inBrowser = () => worker.evaluate(() => chrome.downloads.search({}));
  const browserKeeps = async (selector, options) => {
    const [before, taken] = [(await inBrowser()).length, list().length];
    await page.click(selector, options);
    await until(`${selector} finishes in the browser`, async () => {
      const all = await inBrowser();
      return all.length === before + 1 && all.every((d) => d.state === "complete");
    });
    assert.equal(list().length, taken, `${selector} is not taken`);
  };
  const appTakes = async (act, count = 1) => {
    const before = list().length;
    await act();
    const all = await until("the app finishes", () => {
      const l = list();
      return l.length === before + count && l.every((d) => d.status === "done" || d.status === "failed") && l;
    });
    return all.slice(before);
  };
  const step = async (name, run) => {
    await run();
    console.log(`ok - ${name}`);
  };

  await page.goto(site);
  await step("starts the app and takes over a download with its cookie and page", async () => {
    assert.ok(!running());
    const [d] = await appTakes(() => page.click("#big"));
    assert.equal(d.status, "done", d.error);
    assert.equal(d.name, "report 2026.zip");
    const got = fs.readFileSync(path.join(d.dir, d.name));
    assert.equal(createHash("sha256").update(got).digest("hex"), createHash("sha256").update(file).digest("hex"));
    assert.ok(!JSON.stringify(list()).includes("secret"), "cookies are not stored in the open");
    assert.equal((await inBrowser()).length, 0, "nothing is left in the browser's list");
  });
  await step("takes over after a redirect", async () => {
    const [d] = await appTakes(() => page.click("#moved"));
    assert.equal(d.status, "done", d.error);
    assert.match(d.name, /^report 2026/);
  });
  await step("takes a small file of a kind people download", async () => {
    const [d] = await appTakes(() => page.click("#small"));
    assert.equal([d.status, d.name].join(), "done,small.zip", d.error);
  });
  await step("leaves other small files", () => browserKeeps("#page-data"));
  await step("leaves answers to forms", () => browserKeeps("#form"));
  await step("leaves files made inside the page", () => browserKeeps("#blob"));
  await step("leaves everything when switched off", async () => {
    await worker.evaluate(() => chrome.storage.local.set({ enabled: false }));
    await browserKeeps("#big");
    await worker.evaluate(() => chrome.storage.local.set({ enabled: true }));
  });

  const popupFor = async (target) => {
    const tabId = await worker.evaluate(async (url) => (await chrome.tabs.query({})).find((t) => t.url === url).id, target.url());
    const popup = await context.newPage();
    // Opened as a page, so the popup has to be told which tab it is about.
    await popup.addInitScript((id) => {
      chrome.tabs.query = async () => [{ id }];
      window.close = () => {};
    }, tabId);
    await popup.setViewportSize({ width: 320, height: 420 });
    await popup.goto(`chrome-extension://${id}/popup.html`);
    return popup;
  };
  await step("takes all links of a page", async () => {
    const popup = await popupFor(page);
    const all = await appTakes(() => popup.click("#links"), 6);
    assert.deepEqual(all.map((d) => d.urls[0].replace(site, "")).sort(), ["/get?id=7", "/moved", "/one.zip", "/page-data", "/small", "/two.zip"]);
    await popup.close();
  });

  await page.goto(`${site}/watch`);
  await step("finds the videos of a page, without the qualities of a stream", async () => {
    await sleep(1000);
    const popup = await popupFor(page);
    await until("two videos", async () => (await popup.locator("#media button").count()) === 2);
    if (process.env.SHOTS) await popup.screenshot({ path: path.join(process.env.SHOTS, "popup.png") });
    assert.deepEqual((await popup.locator("#media span").allTextContents()).sort(), ["My film", "clip.mp4"]);
    const [d] = await appTakes(() => popup.getByText("clip.mp4").click());
    assert.equal(d.name, "My film.mp4");
    assert.equal(d.referrer, `${site}/watch`);
    await popup.close();
  });
  await step("shows a button over a video", async () => {
    await page.bringToFront();
    await page.hover("#v");
    await sleep(300);
    const box = await page.locator("#v").boundingBox();
    await page.mouse.click(box.x + box.width - 30, box.y + 30);
    await sleep(500);
    if (process.env.SHOTS) await page.screenshot({ path: path.join(process.env.SHOTS, "overlay.png") });
    const [d] = await appTakes(() => page.mouse.click(box.x + box.width - 80, box.y + 72));
    assert.equal(d.referrer, `${site}/watch`);
  });
  await step("forgets the videos of the previous page", async () => {
    await page.goto(site);
    await sleep(500);
    const popup = await popupFor(page);
    await sleep(500);
    assert.equal(await popup.locator("#media button").count(), 0);
    await popup.close();
  });
  await step("offers the video of a page on a video site", async () => {
    const address = "https://www.youtube.com/watch?v=abc";
    await context.route("https://www.youtube.com/**", (r) => r.fulfill({ contentType: "text/html", body: html("A clip", "<video></video>") }));
    await page.goto(address);
    const popup = await popupFor(page);
    await until("the video", async () => (await popup.locator("#media button").count()) === 1);
    const [d] = await appTakes(() => popup.getByText("A clip").click());
    assert.deepEqual([d.kind, d.urls[0], d.error], ["site", address, "Video unavailable"]);
  });
  await step("starts again with its new files after an update of the app", async () => {
    assert.equal(await worker.evaluate(() => chrome.runtime.getManifest().version), "0.0.1");
    writeVersion(manifest.version);
    await worker.evaluate(() => chrome.storage.local.remove("triedVersion"));
    await page.goto(site);
    await appTakes(() => page.click("#big"));
    await until("the new version", async () => {
      // Its pages close when an extension starts again.
      const popup = await context.newPage();
      const found = await popup.goto(`chrome-extension://${id}/popup.html`).then(() => popup.evaluate(() => chrome.runtime.getManifest().version)).catch(() => null);
      await popup.close().catch(() => {});
      return found === manifest.version;
    });
    await page.goto(site);
    await appTakes(() => page.click("#moved"));
  });
} catch (e) {
  failed = true;
  console.error(e);
  const worker = context?.serviceWorkers()[0];
  console.error("extension says:", await worker?.evaluate(() => chrome.storage.session.get()).catch(String));
  console.error("browser has:", await worker?.evaluate(async () => (await chrome.downloads.search({})).map((d) => [d.url, d.state, d.error, d.bytesReceived])).catch(String));
  console.error(list().map((d) => [d.urls[0], d.name, d.status, d.error]));
} finally {
  await context?.close().catch(() => {});
  try {
    cli("quit");
  } catch {
    // It never started.
  }
  server.close();
  await sleep(500);
  fs.rmSync(work, { recursive: true, force: true });
}
process.exit(failed ? 1 : 0);
