// Decisions that need no browser, so that they can be tested on their own.

/** Rules used until the app has told us the user's own. */
const DEFAULT_RULES = { enabled: true, min_kilobytes: 1024, always_extensions: [], ignored_extensions: [], ignored_sites: [] };

const hostOf = (url) => {
  try {
    return new URL(url).hostname.toLowerCase();
  } catch {
    return "";
  }
};

const extensionOf = (name) => {
  const last = (name || "").split(/[?#]/)[0].split(/[\\/]/).pop();
  const dot = last.lastIndexOf(".");
  return dot > 0 ? last.slice(dot + 1).toLowerCase() : "";
};

/** Whether Minzal should take this download over from the browser. */
function shouldTake({ url, page, name, size, method, isPrivate, byExtension }, rules) {
  if (!rules.enabled || isPrivate || byExtension) return false;
  if (!/^(https?|ftp):/i.test(url)) return false; // blob: and data: exist only inside the browser
  if (method && method !== "GET") return false; // the answer to a form can't be asked for again
  const type = extensionOf(name) || extensionOf(url);
  if (rules.ignored_extensions.includes(type)) return false;
  // A torrent file is small, but what it leads to is not.
  const always = [name, url].some((n) => extensionOf(n) === "torrent") || (rules.always_extensions || []).includes(type);
  if (size > 0 && size < rules.min_kilobytes * 1024 && !always) return false;
  const hosts = [hostOf(url), hostOf(page)];
  return !rules.ignored_sites.some((site) => hosts.some((h) => h === site || h.endsWith("." + site)));
}

const MIN_MEDIA = 512 * 1024;

/**
 * Recognises a video or sound file in a response. Returns "stream" for an HLS
 * playlist, "file" for a file, or null.
 */
function mediaKind(url, headers) {
  const get = (name) => (headers.find((h) => h.name.toLowerCase() === name) || {}).value || "";
  const type = get("content-type").split(";")[0].trim().toLowerCase();
  const ext = extensionOf(url);
  if (/mpegurl/.test(type) || ext === "m3u8") return "stream";
  // Pieces of a stream are useless one by one.
  if (["ts", "m4s", "aac", "vtt", "cmfv", "cmfa"].includes(ext) || type === "video/mp2t") return null;
  if (/(^|\.)googlevideo\.com$/.test(hostOf(url))) return null;
  if (!/^(video|audio)\//.test(type)) return null;
  const total = Number((get("content-range").match(/\/(\d+)$/) || [])[1] || get("content-length") || 0);
  return total === 0 || total >= MIN_MEDIA ? "file" : null;
}

/** Addresses of the qualities listed in a master playlist. */
function variantsOf(playlist, base) {
  const found = [];
  const add = (uri) => {
    try {
      found.push(new URL(uri, base).href);
    } catch {
      // Not an address; ignore the line.
    }
  };
  if (!playlist.includes("#EXT-X-STREAM-INF")) return found;
  for (const line of playlist.split(/\r?\n/)) {
    const text = line.trim();
    if (text && !text.startsWith("#")) add(text);
    const uri = text.startsWith("#EXT-X-MEDIA") && text.match(/URI="([^"]+)"/);
    if (uri) add(uri[1]);
  }
  return found;
}

/**
 * Whether an address is the page of a video that the app can look up itself.
 * The app decides in the end; this only decides what the button offers.
 */
function isVideoPage(url) {
  const host = hostOf(url).replace(/^(www|m)\./, "");
  if (!host || !/^https?:/.test(url)) return false;
  const { pathname, searchParams } = new URL(url);
  switch (host) {
    case "youtu.be":
      return pathname.length > 1;
    case "youtube.com":
    case "music.youtube.com":
      return (pathname === "/watch" && Boolean(searchParams.get("v"))) || /^\/(shorts|live|embed)\/[^/]/.test(pathname);
    case "tiktok.com":
      return /^\/[^/]+\/video\/\d/.test(pathname);
    case "instagram.com":
      return /^\/([^/]+\/)?(p|reels?|tv)\/[^/]/.test(pathname);
    case "x.com":
    case "twitter.com":
      return /^\/([^/]+|i\/web)\/status\/\d/.test(pathname);
    case "facebook.com":
      return (/^\/watch\/?$/.test(pathname) && Boolean(searchParams.get("v"))) || /^\/(reel|share\/[vr]|[^/]+\/videos)\/[^/]/.test(pathname);
    case "vimeo.com":
      return /^\/\d+(\/|$)/.test(pathname);
    case "dailymotion.com":
      return /^\/video\/[^/]/.test(pathname);
    case "reddit.com":
    case "old.reddit.com":
      return /^\/(r|user)\/[^/]+\/comments\/[^/]/.test(pathname);
    case "twitch.tv":
      return /^\/(videos|[^/]+\/clip)\/[^/]/.test(pathname);
    case "clips.twitch.tv":
    case "fb.watch":
    case "dai.ly":
    case "streamable.com":
      return /^\/[^/]+\/?$/.test(pathname);
    case "bilibili.com":
      return /^\/video\/[^/]/.test(pathname);
    case "ted.com":
      return /^\/talks\/[^/]/.test(pathname);
    case "snapchat.com":
      return /^\/spotlight\/[^/]/.test(pathname);
    case "pinterest.com":
      return /^\/pin\/[^/]/.test(pathname);
    case "bsky.app":
      return /^\/profile\/[^/]+\/post\/[^/]/.test(pathname);
    default:
      return false;
  }
}

/** Whether the user wants the button over videos on this page. */
function buttonAllowed(url, { off = false, sites = [] } = {}) {
  const host = hostOf(url);
  return !off && !sites.some((s) => host === s || host.endsWith("." + s));
}

/** Page title as a file name; the app removes what a file system forbids. */
const titleAsName = (title) => (title || "").replace(/^\(\d+\)\s*/, "").trim().slice(0, 150);

/** The last part of an address, readable. Some have a % that means nothing. */
function fileNameOf(url) {
  const last = new URL(url).pathname.split("/").pop() || "";
  try {
    return decodeURIComponent(last).slice(0, 80);
  } catch {
    return last.slice(0, 80);
  }
}

/** Compares versions such as 0.10.1. */
function isNewer(a, b) {
  const [x, y] = [a, b].map((v) => (v || "").split(".").map(Number));
  const i = x.findIndex((n, i) => n !== (y[i] || 0));
  return i >= 0 && x[i] > (y[i] || 0);
}

if (typeof module !== "undefined") {
  module.exports = { DEFAULT_RULES, buttonAllowed, extensionOf, fileNameOf, hostOf, isNewer, isVideoPage, mediaKind, shouldTake, titleAsName, variantsOf };
}
