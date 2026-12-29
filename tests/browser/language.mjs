// The extension in Arabic: in an Arabic browser, and in an English one when
// Arabic is chosen in the app.
//
//   node tests/browser/language.mjs
//
// Needs only Chrome (or CHROME=path). SHOTS=folder saves pictures.
import assert from "node:assert/strict";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { openChrome, sleep, until } from "./chrome.mjs";

const read = (l) => JSON.parse(fs.readFileSync(path.join(import.meta.dirname, `../../extension/_locales/${l}/messages.json`), "utf8"));
const [ar, en] = [read("ar"), read("en")];
const film = Buffer.alloc(1 << 20);
const names = ["/A rather long English name of a film that does not fit in here at all.mp4", "/فيلم الرحلة.mp4"];
const html = `<!doctype html><meta charset=utf-8><title>رحلة إلى البحر</title><style>body{margin:0;background:#445}</style>
<video id=v style="position:absolute;left:100px;top:60px;width:800px;height:450px;background:#000"></video>
<script>fetch(${JSON.stringify(encodeURI(names[0]))}).then(() => fetch(${JSON.stringify(encodeURI(names[1]))}))</script>`;
const server = http.createServer((q, a) => {
  const isFilm = q.url.endsWith(".mp4");
  const body = isFilm ? film : Buffer.from(html);
  a.writeHead(200, { "content-type": isFilm ? "video/mp4" : "text/html", "content-length": body.length }).end(body);
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const site = `http://127.0.0.1:${server.address().port}/`;
const at = (r) => [r.x + r.width / 2, r.y + r.height / 2];
let failed = false;

async function check(name, options) {
  const chrome = await openChrome(options);
  const picture = (p, what) => process.env.SHOTS && p.shot(path.join(process.env.SHOTS, `${name}-${what}.png`));
  try {
    // Its menu is the last thing that a new extension makes.
    await until("the menu is there", () => chrome.background.evaluate("chrome.contextMenus.update('all', {}).then(() => true, () => false)"));
    const p = await chrome.newPage(site);
    const all = await until("the videos are known", () => chrome.background.evaluate("chrome.tabs.query({}).then((l) => Promise.all(l.map(listMedia))).then((l) => l.find((m) => m.length === 2))"));
    assert.ok(all);

    const popup = await chrome.newPage();
    const tab = await chrome.background.evaluate(`chrome.tabs.query({}).then((l) => l.find((t) => t.url === "${site}").id)`);
    await popup.call("Page.addScriptToEvaluateOnNewDocument", { source: `chrome.tabs.query = async () => [{ id: ${tab} }]; window.close = () => {};` });
    await popup.call("Emulation.setDeviceMetricsOverride", { width: 320, height: 330, deviceScaleFactor: 2, mobile: false });
    await popup.go(`chrome-extension://${chrome.id}/popup.html`);
    // With a choice in the app, the popup hears of it and loads once more.
    await until("the popup is in Arabic", () => popup.evaluate("document.dir === 'rtl' && document.querySelectorAll('#media button').length === 2").catch(() => false));
    await sleep(300);
    const seen = await popup.evaluate("document.body.innerText");
    for (const key of ["videos_here", "take_over", "button_on_videos", "all_links", "open_minzal"]) {
      assert.ok(seen.includes(ar[key].message), key);
      assert.ok(!seen.includes(en[key].message), key);
    }
    // The start of a long English name is what people know it by.
    const cut = await popup.evaluate("[...document.querySelectorAll('#media span')].map((e) => [getComputedStyle(e).direction, getComputedStyle(e).textAlign])");
    assert.deepEqual(cut, [["rtl", "right"], ["ltr", "right"]]);
    await picture(popup, "popup");
    await popup.close();

    await p.move(500, 300);
    const b = await until("the button shows", async () => (await p.button())?.on && p.button());
    assert.equal(b.label, ar.download.message);
    assert.equal(b.title, ar.download_video.message);
    await p.move(...at(b.icon));
    await sleep(300);
    const wide = await p.button();
    assert.ok(Math.abs(at(wide.icon)[0] - at(b.icon)[0]) < 2, "the arrow stays under the pointer");
    await p.click(...at(wide.away));
    const choices = await until("the choices", async () => (await p.button()).list.length === 3 && p.button());
    assert.equal(choices.direction, "rtl");
    assert.deepEqual(choices.list.map((l) => l.text), [ar.hide_once.message, ar.never_here.message, ar.never_anywhere.message]);
    await picture(p, "choices");
    await p.click(...at((await p.button()).icon));
    await until("the list", async () => (await p.button()).list.length === 2);
    await picture(p, "list");

    const problem = await chrome.background.evaluate("lookForVideo({ url: 'about:blank' }).catch((e) => e.message)");
    assert.equal(problem, ar.no_web_page.message);
    console.log(`ok - ${name}`);
  } catch (e) {
    failed = true;
    console.error(name, e);
  } finally {
    await chrome.close();
  }
}

await check("arabic-browser", { language: "ar" });
await check("chosen-in-app", { chosen: "ar" });
server.close();
process.exit(failed ? 1 : 0);
