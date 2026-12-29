const $ = (id) => document.getElementById(id);

function complain(text) {
  $("problem").textContent = text;
  $("problem").hidden = false;
}

/** Sends a message to the background script; closes the popup if asked to. */
async function act(message, close = true) {
  const answer = await chrome.runtime.sendMessage(message);
  if (answer?.error) return complain(answer.error);
  if (close) window.close();
  return answer?.value;
}

(async () => {
  await readTexts();
  document.documentElement.lang = t("language");
  document.documentElement.dir = textDirection();
  for (const e of document.querySelectorAll("[data-text]")) e.textContent = t(e.dataset.text);
  // Another language was chosen in the app.
  chrome.storage.onChanged.addListener((changes, area) => area === "local" && changes.texts && location.reload());

  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });

  const list = (await act({ type: "media", tabId: tab.id }, false)) || [];
  $("none").hidden = list.length > 0;
  $("media").replaceChildren(
    ...list.map((m) => {
      const [li, button, name, detail] = ["li", "button", "span", "small"].map((t) => document.createElement(t));
      name.dir = "auto";
      name.textContent = m.name || m.url;
      detail.textContent = t("item_from", t({ stream: "stream", page: "video" }[m.kind] || "file"), new URL(m.url).hostname);
      button.title = m.url;
      button.append(name, detail);
      button.addEventListener("click", () => act({ type: "take", tabId: tab.id, url: m.url }));
      li.append(button);
      return li;
    }),
  );

  const { enabled } = await chrome.storage.local.get({ enabled: true });
  $("enabled").checked = enabled;
  $("enabled").addEventListener("change", (e) => chrome.storage.local.set({ enabled: e.target.checked }));

  // Switching it on also ends "Never on this site" for this one.
  const { url = "" } = await chrome.tabs.get(tab.id);
  const { button } = await chrome.storage.local.get({ button: {} });
  const others = (button.sites || []).filter((s) => buttonAllowed(url, { sites: [s] }));
  $("button").checked = buttonAllowed(url, button);
  if (!button.off && !$("button").checked) $("hidden-here").textContent = t("hidden_on", hostOf(url).replace(/^www\./, ""));
  $("button").addEventListener("change", (e) => {
    $("hidden-here").textContent = "";
    chrome.storage.local.set({ button: { off: !e.target.checked, sites: e.target.checked ? others : button.sites || [] } });
  });

  $("look").addEventListener("click", () => act({ type: "look", tabId: tab.id }));
  $("links").addEventListener("click", () => act({ type: "links", tabId: tab.id }));
  $("show").addEventListener("click", () => act({ type: "show" }));

  // Say what went wrong last time, once.
  const { problem } = await chrome.storage.session.get("problem");
  if (problem) complain(problem);
  await chrome.storage.session.remove("problem");
  // Also shows whether the app can be reached.
  await act({ type: "rules" }, false);
})();
