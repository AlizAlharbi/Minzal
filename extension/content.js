// Runs in every page: notices Alt+click, and puts a small button over videos.
(() => {
  /** Without an answer, the extension was updated or removed since the page was opened. */
  const send = async (message) => {
    try {
      return await chrome.runtime.sendMessage(message);
    } catch {
      return undefined;
    }
  };

  if (window === top) send({ type: "page" });

  // Alt+click leaves a download to the browser.
  addEventListener("click", (e) => e.isTrusted && e.altKey && send({ type: "bypass" }), true);

  // ---- When the button shows ----
  //
  // It must not be in the way of who watches. So it is small, takes a corner
  // where the player has nothing, and goes away soon after the pointer rests.
  // Once it was seen over a playing video, and always in full screen, it only
  // comes back when the pointer is near its corner.

  /** Milliseconds without movement until it goes: over the video, and over the button. */
  const REST = 1800;
  const REST_ON_BUTTON = 4000;
  /** How near the corner is, in pixels from it. */
  const NEAR = { x: 260, y: 150 };
  const MARGIN = 12;
  const SIZE = 36;
  /** Where it may be, best place first. */
  const CORNERS = [
    { right: true, down: 0 },
    { right: false, down: 0 },
    { right: true, down: 48 },
    { right: false, down: 48 },
  ];

  /** How many videos there are to offer. Not known until somebody tells. */
  let count = null;
  let asked = false;
  /** On a video site even a silent video that repeats is the thing itself. */
  let site = false;
  let host = null;
  let box = null;
  let main = null;
  let label = null;
  let away = null;
  let menu = null;
  /** Read beforehand: after an update of the extension this page cannot ask. */
  let retry = "";
  let video = null;
  let corner = CORNERS[0];
  let timer = 0;
  let last = { x: -1, y: -1 };
  /** Videos over which it was seen, and those where it was sent away. Players
   * use one element for many videos, so each comes with its address. */
  const seen = new WeakMap();
  const dismissed = new WeakMap();
  const isIn = (map, v) => map.has(v) && map.get(v) === v.currentSrc;

  function learn(news) {
    count = news.count;
    site = Boolean(news.site);
    if (count) readTexts();
    else hide();
  }
  chrome.runtime.onMessage.addListener((m) => {
    if (m?.type === "media") learn(m);
  });

  /** The news can be older than this page, or than a frame in it. */
  async function askOnce() {
    if (asked) return;
    asked = true;
    const { value } = (await send({ type: "button" })) || {};
    if (count === null && value) learn(value);
  }

  const isOver = (r, x, y) => x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;

  /** Moving pictures that only decorate a page. */
  const isDecoration = (v) => !site && v.loop && v.muted && v.autoplay && !v.controls;

  /** Whether a window of the page itself, such as a request to sign in, is in front. */
  function isCovered(v, x, y) {
    const front = document.elementFromPoint(x, y)?.closest("dialog, [role=dialog], [aria-modal=true]");
    return Boolean(front) && !front.contains(v);
  }

  function videoAt(x, y) {
    return [...document.getElementsByTagName("video")].find((v) => {
      const r = v.getBoundingClientRect();
      return r.width >= 200 && r.height >= 110 && isOver(r, x, y) && !isDecoration(v) && !isCovered(v, x, y);
    });
  }

  function wants(v, x, y) {
    const full = document.fullscreenElement;
    // Nothing can be put over a video that fills the screen by itself.
    if (full === v || isIn(dismissed, v)) return false;
    if (!full && (v.paused || !isIn(seen, v))) return true;
    const r = v.getBoundingClientRect();
    const across = corner.right ? r.right - x : x - r.left;
    return across <= NEAR.x && y - Math.max(0, r.top) <= NEAR.y + corner.down;
  }

  const CONTROLS = "button, a, input, select, [role=button], [role=link], [role=slider], [role=menuitem]";

  /** Whether nothing that can be clicked is in this corner. What is as large
   * as the video, such as a link around it, is only its background. */
  function isFree(c, r) {
    const { x, y } = spot(c, r);
    const left = c.right ? x - SIZE : x;
    return [[4, 4], [SIZE - 4, 4], [SIZE / 2, SIZE / 2], [4, SIZE - 4], [SIZE - 4, SIZE - 4]].every(([dx, dy]) => {
      for (const e of document.elementsFromPoint(left + dx, y + dy)) {
        if (e === video) return true;
        const control = e !== host && e.closest(CONTROLS);
        if (!control) continue;
        const b = control.getBoundingClientRect();
        if (b.width < r.width * 0.6 || b.height < r.height * 0.6) return false;
      }
      return true;
    });
  }

  /** The outer upper point of the button in a corner. */
  function spot(c, r) {
    return {
      x: c.right ? Math.min(innerWidth, r.right) - MARGIN : Math.max(0, r.left) + MARGIN,
      y: Math.max(0, r.top) + MARGIN + c.down,
    };
  }

  function chooseCorner() {
    const r = video.getBoundingClientRect();
    corner = CORNERS.find((c) => isFree(c, r)) || CORNERS[0];
  }

  addEventListener(
    "pointermove",
    (e) => {
      // Browsers also report a move when something under a resting pointer
      // changes, such as this button when it goes.
      if (count === 0 || (e.clientX === last.x && e.clientY === last.y)) return;
      last = { x: e.clientX, y: e.clientY };
      if (host?.isConnected && e.composedPath().includes(host)) return rest(REST_ON_BUTTON);
      const under = videoAt(e.clientX, e.clientY);
      if (count === null) return under && askOnce();
      if (under && (wants(under, e.clientX, e.clientY) || (under === video && isMenuOpen()))) show(under);
      else if (!under && !isMenuOpen()) hide();
    },
    { capture: true, passive: true },
  );
  document.addEventListener("fullscreenchange", hide);
  for (const type of ["scroll", "resize"]) addEventListener(type, () => video && place(), { capture: true, passive: true });
  // A click elsewhere, or Escape, closes the list.
  addEventListener("pointerdown", (e) => isMenuOpen() && !e.composedPath().includes(host) && hide(), true);
  addEventListener("keydown", (e) => e.key === "Escape" && isMenuOpen() && hide(), true);

  const isMenuOpen = () => Boolean(menu?.childElementCount);

  /** Goes away after this long, unless the pointer moves or a list is open. */
  function rest(ms) {
    clearTimeout(timer);
    timer = setTimeout(() => (isMenuOpen() ? rest(ms) : hide()), ms);
  }

  function hide() {
    clearTimeout(timer);
    video = null;
    if (!host?.isConnected) return;
    box.classList.remove("on");
    menu.replaceChildren();
    timer = setTimeout(() => host.remove(), 200);
  }

  function place() {
    const r = video.getBoundingClientRect();
    if (r.bottom < 60 || r.top > innerHeight - 60) return hide();
    const { x, y } = spot(corner, r);
    host.style.setProperty("left", `${x}px`, "important");
    host.style.setProperty("top", `${y}px`, "important");
    box.classList.toggle("left", !corner.right);
  }

  function show(over) {
    if (!host) build();
    if (video !== over) {
      menu.replaceChildren();
      name();
    }
    video = over;
    seen.set(over, over.currentSrc);
    const parent = document.fullscreenElement || document.documentElement;
    if (host.parentNode !== parent) parent.append(host);
    if (!box.classList.contains("on")) {
      chooseCorner();
      // The player's own buttons come with the same movement, a little later.
      setTimeout(() => {
        if (video !== over || isMenuOpen() || host.matches(":hover")) return;
        chooseCorner();
        place();
      }, 300);
      // Read the layout once, so that it fades in instead of jumping.
      void box.offsetWidth;
      box.classList.add("on");
    }
    place();
    rest(REST);
  }

  // ---- What it looks like ----

  function icon(path) {
    const make = (name, attributes) => {
      const e = document.createElementNS("http://www.w3.org/2000/svg", name);
      for (const [k, v] of Object.entries(attributes)) e.setAttribute(k, v);
      return e;
    };
    const svg = make("svg", { viewBox: "0 0 16 16", width: 16, height: 16, "aria-hidden": "true" });
    svg.append(make("path", { d: path, fill: "none", stroke: "currentColor", "stroke-width": 1.6, "stroke-linecap": "round", "stroke-linejoin": "round" }));
    return svg;
  }

  function button(className, text) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = className;
    if (text) b.textContent = text;
    return b;
  }

  /** Puts the texts on it, in the language of now. */
  function name() {
    try {
      retry = t("reload_page");
      label.textContent = t("download");
      for (const [b, key] of [[main, "download_video"], [away, "hide_button"]]) {
        b.title = t(key);
        b.setAttribute("aria-label", b.title);
      }
      menu.dir = label.dir = textDirection();
    } catch {
      // The extension was updated: the texts stay as they are.
    }
  }

  function build() {
    host = document.createElement("div");
    host.style.cssText = "all:initial!important;direction:ltr!important;position:fixed!important;z-index:2147483647!important;width:0!important;height:0!important;";
    const root = host.attachShadow({ mode: "closed" });
    const style = document.createElement("style");
    style.textContent = `
      .box { position: absolute; top: 0; right: 0; font: 13px/1.3 system-ui, sans-serif; opacity: 0; transition: opacity .16s; pointer-events: none; }
      .box.on { opacity: 1; pointer-events: auto; }
      .bar { display: flex; align-items: center; height: 36px; border-radius: 18px; overflow: hidden; background: rgb(18 22 26 / .55); color: #fff; box-shadow: 0 0 0 1px rgb(255 255 255 / .16); transition: background .16s; }
      .bar:hover, .bar:focus-within, .open .bar { background: rgb(18 22 26 / .92); }
      button { font: inherit; border: 0; margin: 0; background: none; color: inherit; cursor: pointer; }
      svg { display: block; flex: none; }
      .main { display: flex; align-items: center; height: 36px; padding: 0 10px; }
      .label { max-width: 0; opacity: 0; overflow: hidden; white-space: nowrap; transition: max-width .16s, opacity .16s, margin .16s; }
      .away { width: 0; height: 36px; padding: 0; opacity: 0; overflow: hidden; display: grid; place-items: center; transition: width .16s, opacity .16s; }
      .bar:hover .label, .bar:focus-within .label, .open .label { max-width: 140px; margin-right: 8px; opacity: 1; }
      .bar:hover .away, .bar:focus-within .away, .open .away { width: 34px; opacity: .75; border-right: 1px solid rgb(255 255 255 / .18); }
      .left, .left .list { right: auto; left: 0; }
      .left .bar, .left .main { flex-direction: row-reverse; }
      .left .bar:hover .label, .left .bar:focus-within .label, .left.open .label { margin: 0 0 0 8px; }
      .left .bar:hover .away, .left .bar:focus-within .away, .left.open .away { border-right: 0; border-left: 1px solid rgb(255 255 255 / .18); }
      .away:hover { opacity: 1 !important; background: rgb(255 255 255 / .12); }
      .main:hover { background: rgb(255 255 255 / .12); }
      .list { position: absolute; right: 0; top: 42px; width: 280px; max-height: 260px; overflow: auto; border-radius: 10px; background: #1b2024; color: #f2f4f6; box-shadow: 0 0 0 1px rgb(255 255 255 / .14), 0 6px 22px rgb(0 0 0 / .45); }
      .list:empty { display: none; }
      .list button, .list p { display: block; box-sizing: border-box; width: 100%; margin: 0; padding: 9px 13px; text-align: start; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
      .list p { white-space: normal; }
      /* A name keeps its own direction, so that its end is what gets cut off. */
      .list[dir=rtl] button { text-align: right; }
      .list button:hover { background: rgb(255 255 255 / .1); }
      :focus-visible { outline: 2px solid #8ec5ff; outline-offset: -3px; }
      @media (prefers-reduced-motion: reduce) { * { transition: none !important; } }`;
    box = document.createElement("div");
    box.className = "box";
    const bar = document.createElement("div");
    bar.className = "bar";

    // The arrow stays where it was when the bar grows, so that the pointer is
    // never suddenly over the button that hides it.
    away = button("away");
    away.append(icon("M4 4l8 8M12 4l-8 8"));
    main = button("main");
    label = document.createElement("span");
    label.className = "label";
    main.append(label, icon("M8 2.5v8M4.5 7.5L8 11l3.5-3.5M3 13.5h10"));
    bar.append(away, main);
    menu = document.createElement("div");
    menu.className = "list";
    box.append(bar, menu);
    root.append(style, box);
    name();
    new MutationObserver(() => box.classList.toggle("open", isMenuOpen())).observe(menu, { childList: true });

    // Clicks and keys must not reach the page's player.
    for (const type of ["click", "dblclick", "pointerdown", "pointerup", "mousedown", "mouseup", "keydown", "keyup"]) {
      host.addEventListener(type, (e) => e.stopPropagation());
    }
    // Who moves on wants to go on watching.
    host.addEventListener("pointerleave", () => video && rest(REST));
    // The player keeps the keyboard, so that the space bar still pauses it.
    root.addEventListener("mousedown", (e) => e.preventDefault());
    away.addEventListener("click", (e) => e.isTrusted && offerToHide());
    main.addEventListener("click", (e) => e.isTrusted && choose());
  }

  function fill(entries) {
    menu.replaceChildren(
      ...entries.map(({ text, title, act }) => {
        const b = button("", text);
        b.dir = "auto";
        if (title) b.title = title;
        b.addEventListener("click", (e) => e.isTrusted && act());
        return b;
      }),
    );
  }

  /** Shows a list, or closes it if it is this one. */
  let shown = "";
  function toggle(name, entries) {
    if (isMenuOpen() && shown === name) return menu.replaceChildren();
    shown = name;
    fill(entries);
  }

  function offerToHide() {
    const from = video;
    toggle("hide", [
      { text: t("hide_once"), act: () => { if (from) dismissed.set(from, from.currentSrc); hide(); } },
      { text: t("never_here"), act: () => { send({ type: "hideButton", everywhere: false }); hide(); } },
      { text: t("never_anywhere"), act: () => { send({ type: "hideButton", everywhere: true }); hide(); } },
    ]);
  }

  async function choose() {
    if (isMenuOpen() && shown === "videos") return menu.replaceChildren();
    const answer = await send({ type: "media" });
    if (!answer) return say(retry);
    const list = answer.value || [];
    if (list.length === 1) return take(list[0].url);
    if (!list.length) return say(t("play_first"));
    toggle("videos", list.map((m) => ({ text: m.kind === "stream" ? `${m.name} (${t("is_stream")})` : m.name, title: m.url, act: () => take(m.url) })));
  }

  async function take(url) {
    const answer = await send({ type: "take", url });
    if (answer?.error || !answer) return say(answer?.error || retry);
    menu.replaceChildren();
    label.textContent = t("sent");
    rest(1200);
  }

  function say(text) {
    const p = document.createElement("p");
    p.textContent = text;
    shown = "message";
    menu.replaceChildren(p);
  }
})();
