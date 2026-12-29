// What people read. In the language chosen in the app, or else in that of the
// browser. The texts are in _locales; {1} stands for a value.

/** The texts of the language chosen in the app, if one is. */
let chosenTexts = null;
let textsReady = null;

/** Finds out what is chosen, and notices when that changes. */
function readTexts() {
  textsReady ??= chrome.storage.local.get({ texts: null }).then(({ texts }) => {
    chosenTexts = texts;
    chrome.storage.onChanged.addListener((changes, area) => {
      if (area === "local" && changes.texts) chosenTexts = changes.texts.newValue || null;
    });
  });
  return textsReady;
}

/** Values are kept apart from the text around them, which may run the other way. */
function t(key, ...values) {
  const text = chosenTexts?.messages[key]?.message || chrome.i18n.getMessage(key);
  return text.replace(/\{(\d)\}/g, (_, n) => `\u2068${values[n - 1]}\u2069`);
}

const textDirection = () => (t("language") === "ar" ? "rtl" : "ltr");
