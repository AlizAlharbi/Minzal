// The button over videos: it is there when it is wanted, and never in the way.
//
//   node tests/browser/button.mjs
//
// Needs only Chrome (or CHROME=path). SHOTS=folder saves pictures.
import assert from "node:assert/strict";
import http from "node:http";
import path from "node:path";
import { openChrome, sleep, until } from "./chrome.mjs";

const film = Buffer.alloc(1 << 20);
const page = `<!doctype html><title>My film</title>
<style>body{margin:0;background:#445;height:2000px} #box{position:absolute;left:100px;top:60px;width:800px;height:450px;background:#000} video{width:100%;height:100%;display:block}
 #skip{position:absolute;right:8px;top:8px;width:90px;height:40px;display:none} #decor{position:absolute;left:950px;top:60px;width:300px;height:200px}</style>
<div id=box><video id=v></video><button id=skip>Skip</button></div><video id=decor loop muted autoplay></video>
<script>
  const c = document.createElement("canvas"); c.width = 640; c.height = 360; const g = c.getContext("2d");
  setInterval(() => { g.fillStyle = "hsl(" + (Date.now() / 40) % 360 + " 60% 70%)"; g.fillRect(0, 0, 640, 360); }, 40);
  v.muted = true; v.srcObject = c.captureStream(25); decor.srcObject = v.srcObject;
  window.keys = 0; addEventListener("keydown", () => keys++); window.clicks = 0; box.addEventListener("click", () => clicks++);
  v.tabIndex = 0; v.focus();
  fetch("/film.mp4").then(() => location.search.includes("two") && fetch("/other.mp4"));
</script>`;
const server = http.createServer((q, a) => {
  const isFilm = q.url.endsWith(".mp4");
  a.writeHead(200, { "content-type": isFilm ? "video/mp4" : "text/html", "content-length": Buffer.byteLength(isFilm ? film : page) });
  a.end(isFilm ? film : page);
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const site = `http://127.0.0.1:${server.address().port}/`;
const middle = [500, 300];
const corner = [860, 90];

const chrome = await openChrome();
let failed = false;
const step = async (name, run) => {
  await run();
  console.log(`ok - ${name}`);
};
const shows = (p) => until("the button shows", async () => (await p.button())?.on && p.button());
const isGone = async (p) => !(await p.button())?.on;
const goes = (p) => until("the button goes", () => isGone(p), 6);
const setting = () => chrome.background.evaluate("chrome.storage.local.get({ button: {} }).then((s) => s.button)");
const sent = () => chrome.background.evaluate("chrome.storage.session.get({ sent: [] }).then((s) => s.sent)");
const picture = (p, name) => process.env.SHOTS && p.shot(path.join(process.env.SHOTS, `${name}.png`));
const at = (r) => [r.x + r.width / 2, r.y + r.height / 2];
const fresh = async (query = "") => {
  const p = await chrome.newPage(site + query);
  await until("the video is known", () => chrome.background.evaluate(`chrome.tabs.query({}).then((all) => Promise.all(all.map(listMedia))).then((l) => l.some((m) => m.length === ${query ? 2 : 1}))`));
  await sleep(200);
  return p;
};
const play = (p) => p.evaluate("v.play()");

try {
  let p = await fresh();
  await step("is small, and opens under the pointer", async () => {
    await p.move(...middle);
    const b = await shows(p);
    assert.ok(b.bar.width <= 40 && b.bar.height <= 40, JSON.stringify(b.bar));
    await sleep(250);
    await picture(p, "small");
    await p.move(...at(b.icon));
    await sleep(300);
    const wide = await p.button();
    assert.ok(wide.bar.width > 100, "the text shows");
    assert.ok(Math.abs(at(wide.icon)[0] - at(b.icon)[0]) < 2, "the arrow stays under the pointer");
    await picture(p, "open");
  });
  await step("sends the video, and leaves clicks and the keyboard to the player", async () => {
    await p.click(...at((await p.button()).icon));
    await until("it is sent", async () => (await sent()).length === 1);
    assert.equal((await p.button()).label, "Sent to Minzal");
    assert.equal(await p.evaluate("clicks"), 0);
    assert.equal(await p.evaluate("document.activeElement.id"), "v");
    await goes(p);
  });
  await step("goes away while the pointer rests, over the video and over the button", async () => {
    await play(p);
    await p.go(site);
    await play(p);
    await sleep(500);
    await p.move(...middle);
    await shows(p);
    const start = Date.now();
    await goes(p);
    assert.ok(Date.now() - start < 2600, `${Date.now() - start} ms`);
    await p.move(...corner);
    const b = await shows(p);
    await p.move(...at(b.icon));
    await goes(p);
    await sleep(800);
    assert.ok(await isGone(p), "it does not come back on its own");
  });
  await step("stays away from who watches, except near its corner", async () => {
    for (let i = 0; i < 10; i++) {
      await p.move(300 + i * 10, 400);
      await sleep(60);
      assert.ok(await isGone(p));
    }
    await p.move(...corner);
    await shows(p);
    await goes(p);
    await p.evaluate("v.pause()");
    await p.move(...middle);
    await shows(p);
  });
  await step("does the same in full screen", async () => {
    await play(p);
    await p.evaluate("box.requestFullscreen()");
    await sleep(500);
    await p.move(300, 500);
    await sleep(300);
    assert.ok(await isGone(p));
    await p.move((await p.evaluate("innerWidth")) - 80, 60);
    await shows(p);
    await sleep(250);
    await picture(p, "full");
    await p.evaluate("document.exitFullscreen()");
    await goes(p);
  });
  await step("does not cover a button of the player", async () => {
    await p.evaluate("skip.style.display = 'block'");
    await sleep(100);
    await p.move(...corner);
    const b = await shows(p);
    assert.ok(b.left, "it takes the other corner");
    await p.move(at(b.icon)[0] + 3, at(b.icon)[1]);
    await sleep(300);
    await picture(p, "left");
    const wide = await p.button();
    assert.ok(Math.abs(at(wide.icon)[0] - at(b.icon)[0]) < 2, "the arrow stays under the pointer");
    await p.evaluate("skip.style.display = ''");
    await p.move(700, 700);
    await goes(p);
  });
  await step("stays behind a window of the page", async () => {
    await p.evaluate("v.pause(); window.front = document.createElement('div'); front.setAttribute('role', 'dialog'); front.style.cssText = 'position:fixed;inset:0;background:#0008'; document.body.append(front); 0");
    await p.move(...corner);
    await sleep(400);
    assert.ok(await isGone(p));
    await p.evaluate("front.remove()");
    await p.move(corner[0] - 5, corner[1]);
    await shows(p);
    await play(p);
    await p.move(700, 700);
    await goes(p);
  });
  await step("leaves moving decoration alone", async () => {
    await p.move(1100, 150);
    await sleep(500);
    assert.ok(await isGone(p));
  });
  const openChoices = async () => {
    await p.evaluate("v.pause()");
    await p.move(...middle);
    await sleep(50);
    await p.move(middle[0] + 5, middle[1]);
    await p.move(...at((await shows(p)).icon));
    await sleep(300);
    await p.click(...at((await p.button()).away));
    const { list } = await until("the choices", async () => (await p.button()).list.length === 3 && p.button());
    return list;
  };
  await step("can be sent away for one video", async () => {
    const list = await openChoices();
    await sleep(200);
    await picture(p, "choices");
    await p.click(...at(list[0]));
    await goes(p);
    await p.move(400, 200);
    await sleep(400);
    assert.ok(await isGone(p));
    await p.go(site);
    await sleep(500);
    await p.move(...middle);
    await shows(p);
  });
  await step("can be sent away for a site, and comes back in the popup", async () => {
    await p.click(...at((await openChoices())[1]));
    await until("it is remembered", async () => (await setting()).sites?.[0] === "127.0.0.1");
    await p.go(site);
    await sleep(600);
    await p.move(...middle);
    await sleep(400);
    assert.ok(await isGone(p));

    const popup = await chrome.newPage();
    const tab = await chrome.background.evaluate(`chrome.tabs.query({}).then((all) => all.find((t) => t.url === "${site}").id)`);
    await popup.call("Page.addScriptToEvaluateOnNewDocument", { source: `chrome.tabs.query = async () => [{ id: ${tab} }]; window.close = () => {};` });
    await popup.call("Emulation.setDeviceMetricsOverride", { width: 320, height: 300, deviceScaleFactor: 2, mobile: false });
    await popup.go(`chrome-extension://${chrome.id}/popup.html`);
    await until("the popup knows", () => popup.evaluate("document.getElementById('hidden-here').textContent.includes('127.0.0.1')"));
    await picture(popup, "popup");
    await popup.evaluate("document.getElementById('button').click()");
    await until("it is allowed again", async () => (await setting()).sites?.length === 0);
    await popup.close();
    // The open page hears of it a moment later.
    await sleep(300);
    await p.move(middle[0] + 20, middle[1]);
    await shows(p);
  });
  await step("can be switched off everywhere", async () => {
    await p.click(...at((await openChoices())[2]));
    await until("it is remembered", async () => (await setting()).off === true);
    await p.move(300, 300);
    await sleep(400);
    assert.ok(await isGone(p));
    await chrome.background.evaluate("chrome.storage.local.set({ button: {} })");
  });
  await p.close();
  p = await fresh("?two");
  await step("lets the user choose between several videos", async () => {
    await p.move(...middle);
    await p.click(...at((await shows(p)).icon));
    const { list } = await until("the list", async () => (await p.button()).list.length === 2 && p.button());
    assert.deepEqual(list.map((l) => l.text).sort(), ["film.mp4", "other.mp4"]);
    await picture(p, "list");
    const before = (await sent()).length;
    await p.click(...at(list[0]));
    await until("it is sent", async () => (await sent()).length === before + 1);
  });
} catch (e) {
  failed = true;
  console.error(e);
} finally {
  await chrome.close();
  server.close();
}
process.exit(failed ? 1 : 0);
