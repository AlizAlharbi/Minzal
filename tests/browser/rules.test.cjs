// Run with: node --test tests/browser/rules.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { DEFAULT_RULES, buttonAllowed, fileNameOf, isNewer, isVideoPage, mediaKind, shouldTake, titleAsName, variantsOf } = require("../../extension/rules.js");

const big = { url: "https://a.example/file.zip", size: 5e6, method: "GET" };
const take = (item, rules) => shouldTake({ ...big, ...item }, { ...DEFAULT_RULES, ...rules });

test("takes ordinary large files, and files of unknown size", () => {
  assert.ok(take({}));
  assert.ok(take({ size: 0 }));
  assert.ok(take({ size: -1, method: undefined }));
  assert.ok(take({ url: "ftp://a.example/file.zip" }));
});

test("leaves what Minzal could not download again", () => {
  assert.ok(!take({ url: "blob:https://a.example/1234" }));
  assert.ok(!take({ url: "data:text/plain,hi" }));
  assert.ok(!take({ method: "POST" }));
  assert.ok(!take({ isPrivate: true }));
  assert.ok(!take({ byExtension: "abc" }));
});

test("follows the user's rules", () => {
  assert.ok(!take({}, { enabled: false }));
  assert.ok(!take({ size: 1000, name: "a.xyz" }));
  assert.ok(take({ size: 1000, name: "a.xyz" }, { always_extensions: ["xyz"] }));
  assert.ok(take({ size: 1000, name: "a.xyz" }, { min_kilobytes: 0 }));
  assert.ok(take({ size: 1000, name: "a.torrent" }));
  assert.ok(!take({ size: 1000, name: "a.torrent" }, { ignored_extensions: ["torrent"] }));
  assert.ok(!take({ name: "Report.PDF" }, { ignored_extensions: ["pdf"] }));
  assert.ok(!take({}, { ignored_sites: ["example"] }));
  assert.ok(!take({}, { ignored_sites: ["a.example"] }));
  assert.ok(take({ url: "https://nota.example/x" }, { ignored_sites: ["a.example"] }));
  assert.ok(!take({ page: "https://sub.bank.test/p" }, { ignored_sites: ["bank.test"] }));
});

test("has every text in every language", () => {
  const folder = path.join(__dirname, "../../extension");
  const read = (file) => fs.readFileSync(path.join(folder, file), "utf8");
  const texts = (language) => JSON.parse(read(`_locales/${language}/messages.json`));
  const [en, ar] = [texts("en"), texts("ar")];
  assert.deepEqual(Object.keys(ar), Object.keys(en));
  const values = (text) => (text.match(/\{\d\}/g) || []).sort();
  for (const key of Object.keys(en)) {
    assert.deepEqual(values(ar[key].message), values(en[key].message), key);
    if (key !== "language") assert.match(ar[key].message, /[\u0600-\u06ff]/, key);
  }
  const code = ["popup.html", "popup.js", "background.js", "content.js", "texts.js", "manifest.json"].map(read).join("\n");
  for (const key of Object.keys(en)) assert.ok(code.includes(`"${key}"`) || code.includes(`__MSG_${key}__`), `${key} is used`);
  for (const [, key] of code.matchAll(/\bt\("(\w+)"/g)) assert.ok(en[key], key);
  for (const [, key] of code.matchAll(/data-text="(\w+)"/g)) assert.ok(en[key], key);
});

test("notices a newer version", () => {
  assert.ok(isNewer("0.10.0", "0.9.3") && isNewer("1.0", "0.9.9") && isNewer("0.4.1", "0.4"));
  assert.ok(!isNewer("0.4.0", "0.4.0") && !isNewer("0.3.9", "0.4.0") && !isNewer(undefined, "0.4.0"));
});

test("recognises videos but not their pieces", () => {
  const h = (type, length) => [{ name: "Content-Type", value: type }, { name: "content-length", value: String(length) }];
  assert.equal(mediaKind("https://a.example/v.mp4", h("video/mp4", 9e6)), "file");
  assert.equal(mediaKind("https://a.example/v", h("application/vnd.apple.mpegurl; charset=utf-8", 300)), "stream");
  assert.equal(mediaKind("https://a.example/v.m3u8?t=1", h("text/plain", 300)), "stream");
  assert.equal(mediaKind("https://a.example/s1.ts", h("video/mp2t", 9e6)), null);
  assert.equal(mediaKind("https://a.example/s1.m4s", h("video/mp4", 9e6)), null);
  assert.equal(mediaKind("https://a.example/click.mp3", h("audio/mpeg", 9000)), null);
  assert.equal(mediaKind("https://a.example/page", h("text/html", 9e6)), null);
  const ranged = [...h("video/mp4", 1000), { name: "Content-Range", value: "bytes 0-999/9000000" }];
  assert.equal(mediaKind("https://a.example/v.mp4", ranged), "file");
});

test("knows the pages of videos", () => {
  const yes = ["https://www.youtube.com/watch?v=a", "https://m.youtube.com/shorts/a", "https://youtu.be/a", "https://www.tiktok.com/@a/video/12",
    "https://www.instagram.com/reel/a/", "https://www.instagram.com/someone/p/a/", "https://x.com/a/status/12/video/1",
    "https://www.facebook.com/watch/?v=1", "https://www.facebook.com/a/videos/1/", "https://fb.watch/a/", "https://vimeo.com/1", "https://www.reddit.com/r/a/comments/b/c/",
    "https://www.twitch.tv/a/clip/b"];
  const no = ["https://www.youtube.com/", "https://www.facebook.com/a", "https://vimeo.com/features", "https://www.reddit.com/r/a/", "https://www.twitch.tv/a", "https://x.com/a", "https://www.instagram.com/a/", "https://example.com/watch?v=a", "chrome://newtab", ""];
  yes.forEach((u) => assert.ok(isVideoPage(u), u));
  no.forEach((u) => assert.ok(!isVideoPage(u), u));
});

test("lists the qualities of a stream", () => {
  const master = '#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI="a/en.m3u8"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow.m3u8\n';
  assert.deepEqual(variantsOf(master, "https://a.example/v/master.m3u8"), [
    "https://a.example/v/a/en.m3u8",
    "https://a.example/v/low.m3u8",
  ]);
  assert.deepEqual(variantsOf("#EXTM3U\n#EXTINF:4,\ns0.ts\n", "https://a.example/x.m3u8"), []);
});

test("reads file names, also with a % that means nothing", () => {
  assert.equal(fileNameOf("https://a.example/v/my%20film.mp4?x=1"), "my film.mp4");
  assert.equal(fileNameOf("https://a.example/100%.mp4"), "100%.mp4");
});

test("makes a name of a page title", () => assert.equal(titleAsName("(3) My film "), "My film"));

test("shows the button over videos unless the user said no", () => {
  assert.ok(buttonAllowed("https://www.a.example/x", undefined));
  assert.ok(buttonAllowed("https://nota.example/x", { sites: ["a.example"] }));
  assert.ok(!buttonAllowed("https://www.a.example/x", { sites: ["a.example"] }));
  assert.ok(!buttonAllowed("https://b.example/", { off: true }));
});
