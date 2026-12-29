// Opens an invisible Chrome with a copy of the extension and an empty profile,
// without other packages. The copy talks to nobody: what it would send to the
// app is kept in `sent`, so a Minzal that is installed here never notices.
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const places = [
  process.env.CHROME,
  "/opt/pw-browsers/chromium",
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
  "C:/Program Files/Google/Chrome/Application/chrome.exe",
  "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
];

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function until(what, check, seconds = 8) {
  for (let i = 0; i < seconds * 10; i++) {
    const value = await check();
    if (value) return value;
    await sleep(100);
  }
  throw new Error(`timed out waiting: ${what}`);
}

/** `language` is that of the browser, `chosen` the one chosen in the app. */
export async function openChrome({ width = 1280, height = 800, args = [], language = "en-US", chosen = "" } = {}) {
  const program = places.find((p) => p && fs.existsSync(p));
  if (!program) throw new Error("no Chrome found; set CHROME to its path");
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "minzal-button-"));
  const extension = path.join(work, "extension");
  fs.cpSync(path.resolve(import.meta.dirname, "../../extension"), extension, { recursive: true });
  const script = path.join(extension, "background.js");
  const quiet = `
    ask = async (request) => {
      if (request.cmd !== "add") return { ok: true, capture: DEFAULT_RULES, version: "", language: "${chosen}" };
      const { sent = [] } = await chrome.storage.session.get("sent");
      await chrome.storage.session.set({ sent: [...sent, ...request.items.map((i) => i.url)] });
      return { ok: true };
    };`;
  fs.writeFileSync(script, fs.readFileSync(script, "utf8").replace('"app.minzal.link"', '"app.minzal.test"') + quiet);

  const chrome = spawn(program, [
    "--headless=new", "--remote-debugging-pipe", "--enable-unsafe-extension-debugging", `--user-data-dir=${path.join(work, "profile")}`,
    "--no-first-run", "--no-default-browser-check", "--mute-audio", "--autoplay-policy=no-user-gesture-required", `--window-size=${width},${height}`,
    ...(process.platform === "linux" ? ["--no-sandbox"] : []), `--lang=${language}`, ...args,
  ], { env: { ...process.env, LANGUAGE: language }, stdio: ["ignore", "ignore", "ignore", "pipe", "pipe"] });

  // Messages are JSON texts that end with a zero byte.
  let next = 0;
  let rest = "";
  const open = new Map();
  chrome.stdio[4].setEncoding("utf8").on("data", (text) => {
    const parts = (rest + text).split("\0");
    rest = parts.pop();
    for (const m of parts.map((p) => JSON.parse(p))) {
      const wait = open.get(m.id);
      open.delete(m.id);
      if (m.error) wait?.no(new Error(m.error.message));
      else wait?.yes(m.result);
    }
  });
  const send = (method, params = {}, sessionId) =>
    new Promise((yes, no) => {
      open.set(++next, { yes, no });
      chrome.stdio[3].write(JSON.stringify({ id: next, method, params, sessionId }) + "\0");
    });

  async function attach(targetId) {
    const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
    const call = (method, params) => send(method, params, sessionId);
    const evaluate = async (code, options = {}) => {
      const r = await call("Runtime.evaluate", { expression: code, awaitPromise: true, returnByValue: true, userGesture: true, ...options });
      if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || r.exceptionDetails.text);
      return r.result.value;
    };
    return { call, evaluate };
  }

  const { id } = await send("Extensions.loadUnpacked", { path: extension });
  const worker = await until("the extension starts", async () => {
    const { targetInfos } = await send("Target.getTargets");
    return targetInfos.find((t) => t.type === "service_worker" && t.url.includes(id));
  });
  const background = await attach(worker.targetId);

  async function newPage(url) {
    const { targetId } = await send("Target.createTarget", { url: "about:blank", newWindow: true, width, height });
    const page = await attach(targetId);
    await page.call("Page.enable");
    const mouse = (type, x, y, more = {}) => page.call("Input.dispatchMouseEvent", { type, x, y, ...more });
    const go = async (address) => {
      await page.call("Page.navigate", { url: address });
      await until(`${address} loads`, () => page.evaluate("document.readyState === 'complete'").catch(() => false), 25);
    };
    /** What the button looks like now, or null. Its insides are closed to pages, not to this. */
    const button = async () => {
      const { root } = await page.call("DOM.getDocument", { depth: -1, pierce: true });
      const search = (n) => {
        const names = n.attributes || [];
        // Names and values take turns.
        const isBox = names.some((name, i) => i % 2 === 0 && name === "class" && names[i + 1].split(" ")[0] === "box");
        if (isBox && JSON.stringify(n.children || []).includes('"main"')) return n;
        for (const c of [...(n.shadowRoots || []), ...(n.children || []), ...(n.contentDocument ? [n.contentDocument] : [])]) {
          const found = search(c);
          if (found) return found;
        }
        return null;
      };
      const node = search(root);
      if (!node) return null;
      const { object } = await page.call("DOM.resolveNode", { nodeId: node.nodeId });
      const { result } = await page.call("Runtime.callFunctionOn", {
        objectId: object.objectId,
        returnByValue: true,
        functionDeclaration: `function () {
          const rect = (e) => { const r = e.getBoundingClientRect(); return { x: r.x, y: r.y, width: r.width, height: r.height }; };
          return { on: this.classList.contains("on"), left: this.classList.contains("left"), bar: rect(this.querySelector(".bar")), icon: rect(this.querySelector(".main svg")),
            away: rect(this.querySelector(".away")), label: this.querySelector(".label").textContent, title: this.querySelector(".main").title, direction: getComputedStyle(this.querySelector(".list")).direction,
            list: [...this.querySelector(".list").children].map((e) => ({ text: e.textContent, ...rect(e) })) };
        }`,
      });
      return result.value;
    };
    const shot = async (file) => fs.writeFileSync(file, Buffer.from((await page.call("Page.captureScreenshot", { format: "png" })).data, "base64"));
    const move = (x, y) => mouse("mouseMoved", x, y);
    const click = async (x, y) => {
      await move(x, y);
      await mouse("mousePressed", x, y, { button: "left", buttons: 1, clickCount: 1 });
      await mouse("mouseReleased", x, y, { button: "left", clickCount: 1 });
    };
    if (url) await go(url);
    return { ...page, go, button, shot, move, click, close: () => send("Target.closeTarget", { targetId }) };
  }

  async function close() {
    const over = new Promise((r) => chrome.once("exit", r));
    await Promise.race([send("Browser.close").catch(() => {}), sleep(2000)]);
    await Promise.race([over, sleep(5000)]);
    if (chrome.exitCode === null) chrome.kill();
    // Windows lets go of the files a moment later.
    fs.rmSync(work, { recursive: true, force: true, maxRetries: 20, retryDelay: 200 });
  }

  return { id, background, newPage, close };
}
