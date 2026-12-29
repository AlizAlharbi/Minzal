// Chrome runs this as a service worker, Firefox as a background script that is
// loaded together with the other two.
if (typeof importScripts === "function") importScripts("rules.js", "texts.js");

const HOST = "app.minzal.link";
const MAX_MEDIA = 20;
/** What the link to the app says when it cannot reach the app. */
const HOST_PROBLEMS = { "Minzal does not answer": "no_answer", "Minzal is not running and could not be started": "not_started" };

// ---- Talking to the app ----

/** Sends a request to the app, which is started if needed. */
async function ask(request) {
  const answer = await chrome.runtime.sendNativeMessage(HOST, request).catch((e) => {
    console.warn("Minzal:", e);
    throw new Error(t(/native (messaging host|application)/i.test(e.message) ? "not_installed" : "no_answer"));
  });
  if (!answer?.ok) throw new Error(HOST_PROBLEMS[answer?.error] ? t(HOST_PROBLEMS[answer.error]) : answer?.error || t("no_answer"));
  return answer;
}

/** The rules from the last time the app was asked. */
async function knownRules() {
  const { rules, enabled } = await chrome.storage.local.get({ rules: DEFAULT_RULES, enabled: true });
  return { ...rules, enabled: rules.enabled && enabled };
}

async function refreshRules() {
  const { capture, version, language } = await ask({ cmd: "capture_rules" });
  await chrome.storage.local.set({ rules: capture });
  await followLanguage(language);
  await noticeUpdate(version);
  return knownRules();
}

/** Keeps the texts of the language chosen in the app where all parts find them.
 * Without a choice, everything is in the language of the browser. */
async function followLanguage(language) {
  const { version } = chrome.runtime.getManifest();
  const { texts } = await chrome.storage.local.get({ texts: null });
  if (!/^[a-z]{2}$/.test(language || "")) return texts && chrome.storage.local.remove("texts");
  // An update can bring other texts.
  if (texts?.language === language && texts.version === version) return;
  const messages = await fetch(chrome.runtime.getURL(`_locales/${language}/messages.json`)).then((a) => a.json()).catch(() => null);
  if (messages) await chrome.storage.local.set({ texts: { language, version, messages } });
}

/**
 * An update of the app replaces the files of this extension, but the browser
 * goes on with the old ones until it is told to read them again. Tried once for
 * each version, because the files may come from somewhere else.
 */
async function noticeUpdate(version) {
  const { triedVersion } = await chrome.storage.local.get({ triedVersion: "" });
  if (!isNewer(version, chrome.runtime.getManifest().version) || triedVersion === version) return;
  await chrome.storage.local.set({ triedVersion: version });
  // The download that led here comes first.
  setTimeout(() => chrome.runtime.reload(), 3000);
}

/** Describes a download so that the app can ask for it as this browser would. */
async function describe(url, { page, name, size, video, site, storeId, origin } = {}) {
  const headers = [];
  const cookies = await chrome.cookies.getAll({ url, ...(storeId ? { storeId } : {}) }).catch(() => []);
  if (cookies.length) headers.push(["Cookie", cookies.map((c) => `${c.name}=${c.value}`).join("; ")]);
  if (origin) headers.push(["Origin", origin]);
  const item = { url, headers, user_agent: navigator.userAgent };
  if (/^https?:/.test(page || "")) item.referrer = page.split("#")[0];
  if (name) item.name = name;
  if (size > 0) item.size = size;
  if (video) item.video = true;
  if (site) item.site = true;
  return item;
}

const add = (items) => ask({ cmd: "add", items, confirm: true });

async function complain(error) {
  console.warn("Minzal:", error);
  await chrome.action.setBadgeBackgroundColor({ color: "#b3301f" });
  await chrome.action.setBadgeText({ text: "!" });
  await chrome.storage.session.set({ problem: String(error.message || error) });
  setTimeout(() => chrome.action.setBadgeText({ text: "" }), 5000);
}

// ---- Taking over downloads ----

/** How pages were asked for, to recognise downloads that answer a form. */
const methods = new Map();
chrome.webRequest.onBeforeRequest.addListener(
  ({ url, method }) => {
    methods.delete(url);
    methods.set(url, method);
    if (methods.size > 200) methods.delete(methods.keys().next().value);
  },
  { urls: ["<all_urls>"], types: ["main_frame", "sub_frame"] },
);

/** Until when downloads stay in the browser, because Alt was held. */
let bypassUntil = 0;

/** Hands a download to the app. Returns whether the app took it. */
async function handOver(item, name) {
  const url = item.finalUrl || item.url;
  const facts = {
    url,
    page: item.referrer,
    name,
    size: Math.max(item.fileSize || 0, item.totalBytes || 0),
    method: methods.get(url) || methods.get(item.url),
    isPrivate: item.incognito,
    byExtension: item.byExtensionId,
  };
  if (Date.now() < bypassUntil || !shouldTake(facts, await knownRules())) return false;
  try {
    // The user may have changed the rules since.
    if (!shouldTake(facts, await refreshRules())) return false;
    await add([await describe(url, { ...facts, storeId: item.cookieStoreId })]);
    return true;
  } catch (e) {
    // Without the app the browser simply carries on.
    await complain(e);
    return false;
  }
}

if (chrome.downloads.onDeterminingFilename) {
  // Chrome asks before it shows its own "Save as" window.
  chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {
    handOver(item, item.filename)
      .then(async (taken) => {
        if (taken) await chrome.downloads.cancel(item.id);
        suggest();
        if (taken) await chrome.downloads.erase({ id: item.id });
      })
      .catch((e) => {
        complain(e);
        suggest();
      });
    return true;
  });
} else {
  chrome.downloads.onCreated.addListener(async (item) => {
    if (item.state && item.state !== "in_progress") return;
    if (!(await handOver(item, item.filename?.split(/[\\/]/).pop()))) return;
    await chrome.downloads.cancel(item.id).catch(() => {});
    await chrome.downloads.removeFile(item.id).catch(() => {});
    await chrome.downloads.erase({ id: item.id }).catch(() => {});
  });
}

// ---- Finding videos ----

/** Changes to the stored list run one after another. */
let queue = Promise.resolve();
const inTurn = (work) => (queue = queue.then(work, work));

const keyOf = (tabId) => `media:${tabId}`;

async function mediaOf(tabId) {
  const key = keyOf(tabId);
  return (await chrome.storage.session.get({ [key]: { list: [], variants: [] } }))[key];
}

async function showCount(tabId) {
  const tab = await chrome.tabs.get(tabId).catch(() => null);
  if (!tab) return;
  const count = (await listMedia(tab)).length;
  await chrome.action.setBadgeBackgroundColor({ color: "#005fb8", tabId }).catch(() => {});
  await chrome.action.setBadgeText({ text: count ? String(count) : "", tabId }).catch(() => {});
  chrome.tabs.sendMessage(tabId, { type: "media", ...(await buttonFor(tab)) }).catch(() => {});
}

/** What the button over a video has to know: how much there is to offer, or
 * nothing if the user does not want it here. */
async function buttonFor(tab) {
  const { button } = await chrome.storage.local.get({ button: {} });
  const site = isVideoPage(tab.url || "");
  return { count: buttonAllowed(tab.url || "", button) ? (await listMedia(tab)).length : 0, site };
}

/** The user does not want the button on the site of this tab, or anywhere. */
async function hideButton(tab, everywhere) {
  const { button } = await chrome.storage.local.get({ button: {} });
  const host = hostOf(tab.url || "").replace(/^www\./, "");
  const sites = new Set(button.sites);
  if (!everywhere && host) sites.add(host);
  await chrome.storage.local.set({ button: { off: everywhere || Boolean(button.off), sites: [...sites] } });
}

// Pages that are open already follow a changed choice.
chrome.storage.onChanged.addListener(async (changes, area) => {
  if (area !== "local" || !changes.button) return;
  for (const tab of await chrome.tabs.query({})) {
    chrome.tabs.sendMessage(tab.id, { type: "media", ...(await buttonFor(tab)) }).catch(() => {});
  }
});

/** Leaves out the qualities of a stream that is itself in the list. */
const visible = ({ list, variants }) => list.filter((m) => !variants.includes(m.url));

chrome.webRequest.onHeadersReceived.addListener(
  (r) => {
    if (r.tabId < 0 || r.statusCode >= 300) return;
    const kind = mediaKind(r.url, r.responseHeaders || []);
    if (!kind) return;
    inTurn(async () => {
      const media = await mediaOf(r.tabId);
      if (media.list.some((m) => m.url === r.url)) return;
      const page = r.documentUrl || r.initiator || "";
      const origin = r.initiator || r.originUrl || page;
      const crossOrigin = r.type === "xmlhttprequest" && /^https?:/.test(origin) && new URL(origin).origin !== new URL(r.url).origin;
      media.list.push({ url: r.url, kind, page, origin: crossOrigin ? new URL(origin).origin : undefined });
      media.list = media.list.slice(-MAX_MEDIA);
      if (kind === "stream") {
        // Everything else waits for this, and some answers never end.
        const text = await fetch(r.url, { credentials: "include", signal: AbortSignal.timeout(10000) }).then((a) => a.text()).catch(() => "");
        media.variants = [...media.variants, ...variantsOf(text, r.url)].slice(-200);
      }
      await chrome.storage.session.set({ [keyOf(r.tabId)]: media });
      await showCount(r.tabId);
    });
  },
  { urls: ["<all_urls>"], types: ["xmlhttprequest", "media", "other"] },
  ["responseHeaders"],
);

// Video sites change the page without loading a new one.
chrome.tabs.onUpdated.addListener((tabId, { url }) => {
  if (url && isVideoPage(url)) inTurn(() => showCount(tabId));
});

const forget = (tabId) => inTurn(() => chrome.storage.session.remove(keyOf(tabId)));
chrome.tabs.onRemoved.addListener(forget);

/** What the popup and the button over a video show. */
async function listMedia(tab) {
  const name = titleAsName(tab.title);
  // What these sites send to their own player is of no use to anyone else.
  if (isVideoPage(tab.url || "")) return [{ url: tab.url, kind: "page", name }];
  const list = visible(await mediaOf(tab.id));
  return list.reverse().map((m) => {
    const file = fileNameOf(m.url);
    return { url: m.url, kind: m.kind, name: m.kind === "stream" ? name || file : file || name };
  });
}

async function takeMedia(tab, url) {
  if (isVideoPage(url)) return add([await describe(url, { storeId: tab.cookieStoreId })]);
  const m = (await mediaOf(tab.id)).list.find((m) => m.url === url);
  if (!m) throw new Error(t("video_gone"));
  const name = titleAsName(tab.title);
  const page = m.page.length > (tab.url || "").length || !tab.url ? m.page : tab.url;
  const ext = extensionOf(m.url);
  await add([
    await describe(m.url, {
      page,
      origin: m.origin,
      storeId: tab.cookieStoreId,
      video: m.kind === "stream",
      name: name && (m.kind === "stream" ? name : ext && `${name}.${ext}`),
    }),
  ]);
}

/** Lets the app search the page itself, for a video that was not noticed. */
async function lookForVideo(tab) {
  if (!/^https?:/.test(tab.url || "")) throw new Error(t("no_web_page"));
  await add([await describe(tab.url, { site: true, storeId: tab.cookieStoreId })]);
}

// ---- Links on a page ----

/** Runs inside the page. */
function collectLinks(onlySelected) {
  const selection = onlySelected && getSelection();
  const links = [...document.links].filter((a) => /^(https?|ftp|magnet):/.test(a.href) && (!selection || selection.containsNode(a, true)));
  return [...new Set(links.map((a) => a.href.split("#")[0]))].filter((u) => u !== location.href.split("#")[0]);
}

async function takeLinks(tab, onlySelected) {
  const results = await chrome.scripting.executeScript({
    target: { tabId: tab.id, allFrames: true },
    func: collectLinks,
    args: [onlySelected],
  });
  const links = [...new Set(results.flatMap((r) => r.result || []))].slice(0, 5000);
  if (!links.length) throw new Error(t("no_links"));
  await add(await Promise.all(links.map((url) => describe(url, { page: tab.url, storeId: tab.cookieStoreId }))));
}

// ---- Menus and messages ----

readTexts();

/** The browser keeps the menu, so it is only made when its texts can differ. */
const makeMenu = () =>
  inTurn(async () => {
    await readTexts();
    await new Promise((done) => chrome.contextMenus.removeAll(done));
    const add = (id, title, contexts) => chrome.contextMenus.create({ id, title, contexts });
    add("link", t("menu_download"), ["link"]);
    add("media", t("menu_download"), ["image", "video", "audio"]);
    add("selected", t("menu_selected"), ["selection"]);
    add("all", t("menu_all"), ["page"]);
  });
chrome.runtime.onInstalled.addListener(async () => {
  const { texts } = await chrome.storage.local.get({ texts: null });
  await followLanguage(texts?.language);
  makeMenu();
});
chrome.runtime.onStartup.addListener(makeMenu);
chrome.storage.onChanged.addListener((changes, area) => area === "local" && changes.texts && makeMenu());

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  await readTexts();
  try {
    const about = { page: info.frameUrl || info.pageUrl, storeId: tab?.cookieStoreId };
    if (info.menuItemId === "link") await add([await describe(info.linkUrl, about)]);
    else if (info.menuItemId === "media") {
      if (!/^https?:/.test(info.srcUrl || "")) throw new Error(t("see_videos"));
      await add([await describe(info.srcUrl, about)]);
    } else await takeLinks(tab, info.menuItemId === "selected");
  } catch (e) {
    await complain(e);
  }
});

/** Only our own popup may name a tab; a page is always about its own. */
const tabOf = (message, sender) =>
  sender.url?.startsWith(chrome.runtime.getURL("")) ? chrome.tabs.get(message.tabId) : Promise.resolve(sender.tab);

const actions = {
  /** A page began to load: what was found on the previous one is gone. */
  async page(_, sender) {
    if (sender.frameId === 0) await forget(sender.tab.id);
  },
  async bypass() {
    bypassUntil = Date.now() + 5000;
  },
  button: async (m, sender) => buttonFor(await tabOf(m, sender)),
  hideButton: async (m, sender) => hideButton(await tabOf(m, sender), Boolean(m.everywhere)),
  media: async (m, sender) => listMedia(await tabOf(m, sender)),
  take: async (m, sender) => takeMedia(await tabOf(m, sender), m.url),
  look: async (m, sender) => lookForVideo(await tabOf(m, sender)),
  links: async (m, sender) => takeLinks(await tabOf(m, sender), false),
  rules: () => refreshRules(),
  show: () => ask({ cmd: "show" }),
};

chrome.runtime.onMessage.addListener((message, sender, reply) => {
  const act = Object.hasOwn(actions, message?.type) && actions[message.type];
  if (!act) return false;
  readTexts().then(() => act(message, sender)).then(
    (value) => reply({ value: value ?? null }),
    (e) => reply({ error: String(e.message || e) }),
  );
  return true;
});
