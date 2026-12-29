//! File names. Everything here treats its input as hostile.

use percent_encoding::percent_decode_str;
use url::Url;

const MAX_BYTES: usize = 200;

/// Picks a file name from a `Content-Disposition` header, else from the URL.
pub fn choose(disposition: Option<&str>, url: &Url, content_type: Option<&str>) -> String {
    let named = disposition.and_then(from_disposition).or_else(|| from_url(url));
    let mut name = sanitize(&named.unwrap_or_else(|| "download".into()));
    if !name.contains('.')
        && let Some(ext) = content_type.and_then(extension_for)
    {
        name = format!("{name}.{ext}");
    }
    name
}

/// Parses `attachment; filename="a.zip"; filename*=UTF-8''a%20b.zip`.
/// The starred form wins, as RFC 6266 asks.
pub fn from_disposition(value: &str) -> Option<String> {
    let mut plain = None;
    for part in split_params(value) {
        let Some((key, val)) = part.split_once('=') else { continue };
        let val = unquote(val.trim());
        match key.trim().to_ascii_lowercase().as_str() {
            "filename*" => {
                let mut it = val.splitn(3, '\'');
                let (charset, _lang, text) = (it.next()?, it.next(), it.next());
                if let Some(text) = text {
                    let bytes: Vec<u8> = percent_decode_str(text).collect();
                    let name = if charset.eq_ignore_ascii_case("iso-8859-1") {
                        bytes.iter().map(|&b| b as char).collect()
                    } else {
                        String::from_utf8_lossy(&bytes).into_owned()
                    };
                    if !name.trim().is_empty() {
                        return Some(name);
                    }
                }
            }
            "filename" => {
                // Not standard, but common enough: percent-encoded UTF-8.
                let decoded = percent_decode_str(&val).decode_utf8().map(|s| s.into_owned());
                plain = Some(decoded.unwrap_or(val)).filter(|s| !s.trim().is_empty());
            }
            _ => {}
        }
    }
    plain
}

fn split_params(value: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let (mut quoted, mut escaped) = (false, false);
    for c in value.chars() {
        match c {
            ';' if !quoted => {
                parts.push(String::new());
                continue;
            }
            '"' if !escaped => quoted = !quoted,
            _ => {}
        }
        escaped = c == '\\' && !escaped;
        parts.last_mut().expect("never empty").push(c);
    }
    parts
}

fn unquote(s: &str) -> String {
    match s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Some(inner) => inner.replace("\\\"", "\"").replace("\\\\", "\\"),
        None => s.to_string(),
    }
}

pub fn from_url(url: &Url) -> Option<String> {
    let last = url.path_segments()?.rfind(|s| !s.is_empty()).map(decode);
    let looks_like_file = |s: &str| {
        s.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && (1..=8).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric())
        })
    };
    let script = |s: &str| {
        let s = s.to_ascii_lowercase();
        [".php", ".asp", ".aspx", ".jsp", ".cgi"].iter().any(|e| s.ends_with(e))
    };
    if let Some(name) = &last
        && looks_like_file(name)
        && !script(name)
    {
        return last;
    }
    // download.php?file=thing.zip
    let from_query = url
        .query_pairs()
        .map(|(_, v)| v.rsplit(['/', '\\']).next().unwrap_or_default().to_string())
        .find(|v| looks_like_file(v) && !v.contains(['=', '&', '?']));
    from_query.or(last)
}

fn decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

/// Makes a name safe on every system: one path component, no reserved names.
pub fn sanitize(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !is_invisible(*c))
        .map(|c| if r#"<>:"|?*"#.contains(c) { '_' } else { c })
        .collect();
    let mut s = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if s.is_empty() {
        s = "download".into();
    }
    let stem = s.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = |p: &str| {
        stem.strip_prefix(p).is_some_and(|d| {
            d.chars().count() == 1 && d.chars().all(|c| c.is_ascii_digit() || "¹²³".contains(c))
        })
    };
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || numbered("COM")
        || numbered("LPT")
    {
        s.insert(0, '_');
    }
    shorten(&s, MAX_BYTES)
}

/// Characters that can disguise a name, such as the right-to-left override that
/// makes `exe.gpj` look like `jpg.exe`. Ordinary Arabic and Hebrew letters do
/// not need them.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200B}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

/// Shortens the stem and keeps the extension.
fn shorten(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if e.len() <= 16 => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let mut cut = max - ext.len();
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{ext}", stem[..cut].trim_end())
}

fn extension_for(content_type: &str) -> Option<&'static str> {
    let kind = content_type.split(';').next()?.trim().to_ascii_lowercase();
    Some(match kind.as_str() {
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/pdf" => "pdf",
        "application/x-7z-compressed" => "7z",
        "application/vnd.rar" | "application/x-rar-compressed" => "rar",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/json" => "json",
        "application/x-msdownload" | "application/vnd.microsoft.portable-executable" => "exe",
        "application/x-iso9660-image" => "iso",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/ogg" => "ogg",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "text/html" => "html",
        "text/plain" => "txt",
        "text/csv" => "csv",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn disposition_forms() {
        let f = |s: &str| from_disposition(s).unwrap();
        assert_eq!(f("attachment; filename=\"a b.zip\""), "a b.zip");
        assert_eq!(f("attachment; filename=plain.zip"), "plain.zip");
        assert_eq!(f("attachment; filename=\"x.zip\"; filename*=UTF-8''%D9%85%D9%84%D9%81.zip"), "ملف.zip");
        assert_eq!(f("attachment; filename=\"semi;colon.txt\""), "semi;colon.txt");
        assert_eq!(f(r#"attachment; filename="q\"q.txt""#), "q\"q.txt");
        assert!(from_disposition("inline").is_none());
    }

    #[test]
    fn url_forms() {
        let f = |s: &str| choose(None, &url(s), None);
        assert_eq!(f("https://h/a/b%20c.zip?token=1"), "b c.zip");
        assert_eq!(f("https://h/get.php?file=dir/x.iso"), "x.iso");
        assert_eq!(f("https://h/"), "download");
        assert_eq!(choose(None, &url("https://h/report"), Some("application/pdf")), "report.pdf");
    }

    #[test]
    fn hostile_names_are_defused() {
        assert_eq!(sanitize("../../etc/passwd"), "passwd");
        assert_eq!(sanitize(r"..\..\Windows\evil.dll"), "evil.dll");
        assert_eq!(sanitize("CON.txt"), "_CON.txt");
        assert_eq!(sanitize("com1"), "_com1");
        assert_eq!(sanitize("common.txt"), "common.txt");
        assert_eq!(sanitize("a:b?.txt. . "), "a_b_.txt");
        assert_eq!(sanitize(".."), "download");
        assert_eq!(sanitize("photo\u{202E}gpj.exe"), "photogpj.exe");
        assert_eq!(sanitize("a\0b\n.txt"), "ab.txt");
    }

    #[test]
    fn long_names_keep_their_extension() {
        let s = sanitize(&format!("{}.tar", "م".repeat(300)));
        assert!(s.len() <= MAX_BYTES && s.ends_with(".tar"));
    }
}
