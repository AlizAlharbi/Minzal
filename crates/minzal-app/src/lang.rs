//! The language of the app: English, or Arabic from the file in `lang`.
//!
//! The core and its messages stay in English. They are translated here, where
//! somebody reads them, so also those that were saved long ago.

use minzal_core::Language;
use std::collections::HashMap;
use std::fmt::Display;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

static ARABIC: AtomicBool = AtomicBool::new(false);
static WORDS: LazyLock<Words> = LazyLock::new(|| Words::read(include_str!(concat!(env!("OUT_DIR"), "/lang/ar/LC_MESSAGES/minzal-app.po"))));

/// Translates a text of the app, with values for each `{}`. With a number and
/// two texts it chooses the right form: `tr!(n => "{n} file", "{n} files")`.
macro_rules! tr {
    ($text:expr) => { $crate::lang::text($text) };
    ($n:expr => $one:literal, $many:literal $(, $value:expr)*) => { $crate::lang::count($n, $one, $many, &[$(&$value),*]) };
    ($text:literal, $($value:expr),+) => { $crate::lang::fill($crate::lang::text($text), &[$(&$value),+]) };
}
pub(crate) use tr;

pub fn is_arabic() -> bool {
    ARABIC.load(Relaxed)
}

/// Switches everything that is translated from now on, and all windows. Needs
/// one window to exist.
pub fn choose(wanted: Language) {
    let arabic = wanted.is_arabic();
    ARABIC.store(arabic, Relaxed);
    i_slint_core::mirror::set(arabic);
    if let Err(e) = slint::select_bundled_translation(if arabic { "ar" } else { "en" }) {
        tracing::warn!("the language cannot be changed: {e}");
    }
}

pub fn text(english: &str) -> String {
    let found = is_arabic().then(|| WORDS.texts.get(english)).flatten();
    found.map_or(english, |forms| &forms[0]).to_string()
}

pub fn fill(text: String, values: &[&dyn Display]) -> String {
    let mut out = String::new();
    let mut rest = text.as_str();
    let mut next = 0;
    while let Some((before, after)) = rest.split_once('{') {
        let Some((which, after)) = after.split_once('}') else { break };
        out += before;
        let at = which.parse().unwrap_or(next);
        next += 1;
        if let Some(v) = values.get(at) {
            out += &v.to_string();
        }
        rest = after;
    }
    out + rest
}

pub fn count(n: usize, one: &str, many: &str, values: &[&dyn Display]) -> String {
    let english = if n == 1 { one } else { many };
    let found = is_arabic().then(|| WORDS.texts.get(one)).flatten();
    let form = found.and_then(|forms| forms.get(plural(n))).map_or(english, |f| f);
    fill(form.replace("{n}", &n.to_string()), values)
}

/// Arabic has words for none, one, two, a few, many and other numbers. This is
/// the rule that is written at the top of the translations.
fn plural(n: usize) -> usize {
    match (n, n % 100) {
        (0..=2, _) => n,
        (_, 3..=10) => 3,
        (_, 11..) => 4,
        _ => 5,
    }
}

/// Translates a message of the core, which has its values inside already.
pub fn message(english: &str) -> String {
    if !is_arabic() {
        return english.to_string();
    }
    WORDS.message(english)
}

struct Words {
    /// By their English text, or the one for a single thing.
    texts: HashMap<String, Vec<String>>,
    /// Messages of the core with values in them, the most exact first.
    patterns: Vec<String>,
}

impl Words {
    fn read(file: &str) -> Words {
        let mut words = Words { texts: HashMap::new(), patterns: Vec::new() };
        for entry in file.replace("\r\n", "\n").split("\n\n") {
            let (mut id, mut forms, mut of_core) = (String::new(), Vec::new(), false);
            for line in entry.lines() {
                let Some((key, value)) = line.split_once(' ') else { continue };
                let value = || value.trim_matches('"').replace("\\\"", "\"").replace("\\\\", "\\");
                match key {
                    "#." => of_core |= line.ends_with("core"),
                    "msgid" => id = value(),
                    _ if key.starts_with("msgstr") => forms.push(value()),
                    _ => {}
                }
            }
            if id.is_empty() || forms.is_empty() {
                continue;
            }
            if of_core && id.contains("{}") {
                words.patterns.push(id.clone());
            }
            words.texts.insert(id, forms);
        }
        words.patterns.sort_by_key(|p| std::cmp::Reverse(p.replace("{}", "").len()));
        words
    }

    fn message(&self, english: &str) -> String {
        if let Some(forms) = self.texts.get(english) {
            return forms[0].clone();
        }
        if let Some(size) = crate::format::unit(english) {
            return size;
        }
        let found = self.patterns.iter().find_map(|p| Some((p, values(p, english)?)));
        let Some((pattern, values)) = found else { return english.to_string() };
        let values: Vec<String> = values.into_iter().map(|v| self.message(v)).collect();
        let values: Vec<&dyn Display> = values.iter().map(|v| v as _).collect();
        fill(self.texts[pattern][0].clone(), &values)
    }
}

/// What stands for each `{}` of the pattern in a text, if it fits.
fn values<'a>(pattern: &str, text: &'a str) -> Option<Vec<&'a str>> {
    let mut parts = pattern.split("{}");
    let mut rest = text.strip_prefix(parts.next()?)?;
    let mut found = Vec::new();
    let mut parts = parts.peekable();
    while let Some(part) = parts.next() {
        let (value, after) = match parts.peek() {
            None => (rest.strip_suffix(part)?, ""),
            Some(_) => rest.split_once(part)?,
        };
        if value.is_empty() {
            return None;
        }
        found.push(value);
        rest = after;
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without the marks that keep the directions apart.
    fn plain(text: &str) -> String {
        text.chars().filter(|c| !('\u{2066}'..='\u{2069}').contains(c) && *c != '\u{200f}').collect()
    }

    #[test]
    fn messages_of_the_core_are_translated_with_their_values() {
        let say = |t: &str| plain(&WORDS.message(t));
        assert_eq!(say("The server is busy and refused another connection"), "الخادم مشغول ورفض اتصالًا آخر");
        assert_eq!(
            say("Connection problem: the server cannot be reached. Trying again every minute"),
            "مشكلة في الاتصال: تعذر الوصول إلى الخادم. ستُعاد المحاولة كل دقيقة"
        );
        assert_eq!(say("The queue Main is stopped"), "قائمة الانتظار الرئيسية متوقفة");
        assert_eq!(say("Not enough room: 1.50 GB are needed"), "لا توجد مساحة كافية: يلزم 1.50 غ.ب");
        assert_eq!(say("Your data limit is used up. Continues on 5 December at 02:00"), "نفد حد البيانات. يستأنف التنزيل في 5 ديسمبر الساعة 02:00");
        assert_eq!(say("something that nobody translated"), "something that nobody translated");
    }

    #[test]
    fn the_right_form_for_each_number() {
        let forms = [0, 1, 2, 3, 10, 11, 99, 100, 102, 103, 111, 1000].map(plural);
        assert_eq!(forms, [0, 1, 2, 3, 3, 4, 4, 5, 5, 3, 4, 5]);
    }

    /// Every text of the windows and the program, and nothing else.
    #[test]
    fn everything_is_translated() {
        let mut missing = Vec::new();
        let mut used = std::collections::HashSet::new();
        for folder in ["ui", "src"] {
            for file in std::fs::read_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(folder)).unwrap() {
                let path = file.unwrap().path();
                if path.is_dir() || path.ends_with("lang.rs") {
                    continue;
                }
                let code = std::fs::read_to_string(&path).unwrap();
                for part in code.split("tr!(").skip(1).chain(code.split("@tr(").skip(1)) {
                    // The first text. The second one of a pair is the same entry.
                    let start = part.find('"').filter(|i| !part[..*i].contains([')', ';', ',']));
                    let Some(start) = start else { continue };
                    let mut end = start + 1;
                    while &part[end..end + 1] != "\"" {
                        end += part[end..].chars().next().map_or(1, char::len_utf8) + usize::from(&part[end..end + 1] == "\\");
                    }
                    let text = part[start + 1..end].replace("\\\"", "\"").replace("\\\\", "\\");
                    if !WORDS.texts.contains_key(&text) {
                        missing.push(format!("{}: {text}", path.display()));
                    }
                    used.insert(text);
                }
            }
        }
        assert!(missing.is_empty(), "{missing:#?}");
        for (id, forms) in &WORDS.texts {
            let holes = |t: &str| t.matches('{').count();
            assert!([1, 6].contains(&forms.len()) && forms.iter().all(|f| !f.is_empty()), "{id}");
            assert!(forms.len() == 6 || holes(id) == holes(&forms[0]), "{id}");
        }
    }
}
