//! Adding many links at once.

use crate::model::NewDownload;
use std::path::Path;
use url::Url;

const MAX: usize = 10_000;

/// Expands `http://h/part[01-20].rar` and `[a-f]` into single addresses.
/// Leading zeros set the width. Without a pattern the text is returned as is.
pub fn expand(pattern: &str) -> Result<Vec<String>, String> {
    // Names in magnet links are full of brackets that mean nothing.
    if crate::torrent::is_magnet(pattern) {
        return Ok(vec![pattern.into()]);
    }
    let mut done = vec![String::new()];
    let mut rest = pattern;
    while let Some((before, after)) = rest.split_once('[') {
        let Some((inside, tail)) = after.split_once(']') else { break };
        let Some(values) = parse_range(inside)? else {
            // Not a pattern, for example an IPv6 address.
            done.iter_mut().for_each(|s| *s += &format!("{before}[{inside}]"));
            rest = tail;
            continue;
        };
        if done.len() * values.len() > MAX {
            return Err(format!("This would create more than {MAX} downloads"));
        }
        done = done
            .iter()
            .flat_map(|s| values.iter().map(move |v| format!("{s}{before}{v}")))
            .collect();
        rest = tail;
    }
    done.iter_mut().for_each(|s| *s += rest);
    Ok(done)
}

fn parse_range(text: &str) -> Result<Option<Vec<String>>, String> {
    let Some((a, b)) = text.split_once('-') else { return Ok(None) };
    if let (Ok(x), Ok(y)) = (a.parse::<u64>(), b.parse::<u64>()) {
        if x > y {
            return Err(format!("[{text}] counts backwards"));
        }
        if y - x >= MAX as u64 {
            return Err(format!("This would create more than {MAX} downloads"));
        }
        return Ok(Some((x..=y).map(|n| format!("{n:0w$}", w = a.len())).collect()));
    }
    let (mut ca, mut cb) = (a.chars(), b.chars());
    match (ca.next(), ca.next(), cb.next(), cb.next()) {
        (Some(x), None, Some(y), None) if x.is_ascii_alphabetic() && y.is_ascii_alphabetic() && x <= y => {
            Ok(Some((x..=y).map(String::from).collect()))
        }
        _ => Ok(None),
    }
}

/// Finds web addresses and magnet links in any text, such as the clipboard.
pub fn find_links(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || "<>\"'`".contains(c)) {
        let start = ["https://", "http://", "ftp://", "ftps://", "magnet:?"].iter().filter_map(|s| word.find(s)).min();
        let Some(start) = start else { continue };
        let mut link = &word[start..];
        while let Some(last) = link.chars().last() {
            let unmatched = last == ')' && link.matches(')').count() > link.matches('(').count();
            if ",.;!؛،".contains(last) || unmatched {
                link = &link[..link.len() - last.len_utf8()];
            } else {
                break;
            }
        }
        let valid = Url::parse(&link.replace(['[', ']'], "0")).is_ok_and(|u| u.has_host() || u.scheme() == "magnet");
        if valid && !found.iter().any(|f| f == link) {
            found.push(link.to_string());
        }
    }
    found
}

/// What a file on this computer or an address stands for: a torrent, all links
/// in a list, or one download.
pub fn read_items(text: &str) -> crate::Result<Vec<NewDownload>> {
    let path = Path::new(text);
    let is = |e: &str| path.extension().is_some_and(|x| x.eq_ignore_ascii_case(e));
    if !(is("txt") || is("ef2")) || !path.is_file() {
        return Ok(vec![NewDownload::from_text(text)?]);
    }
    if std::fs::metadata(path)?.len() > 16 << 20 {
        return Err(crate::Error::Other("This file is too large for a list of links".into()));
    }
    let items = read_list(&decode(&std::fs::read(path)?));
    if items.is_empty() {
        return Err(crate::Error::Other("There are no links in this file".into()));
    }
    Ok(items)
}

/// Text files come in several encodings. Links only need the common ones.
fn decode(bytes: &[u8]) -> String {
    match bytes {
        [0xff, 0xfe, rest @ ..] => String::from_utf16_lossy(&rest.as_chunks().0.iter().map(|c| u16::from_le_bytes(*c)).collect::<Vec<_>>()),
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Internet Download Manager exports each download between `<` and `>`: the
/// link, then lines such as `referer: …`. Anything else is a text with links.
fn read_list(text: &str) -> Vec<NewDownload> {
    let is_export = text.trim_start().starts_with('<') && text.lines().any(|l| l.trim() == ">");
    if !is_export {
        return find_links(text).into_iter().map(|url| NewDownload { url, ..Default::default() }).collect();
    }
    let mut items: Vec<NewDownload> = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(page) = line.get(..8).filter(|l| l.eq_ignore_ascii_case("referer:")).map(|_| line[8..].trim()) {
            if let Some(item) = items.last_mut().filter(|_| !page.is_empty()) {
                item.referrer = Some(page.to_string());
            }
        } else if let [url] = &find_links(line)[..]
            && line.starts_with(url.as_str())
        {
            items.push(NewDownload { url: url.clone(), ..Default::default() });
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert_eq!(expand("http://h/a[08-10].z").unwrap(), ["http://h/a08.z", "http://h/a09.z", "http://h/a10.z"]);
        assert_eq!(expand("http://h/[a-b][1-2]").unwrap().len(), 4);
        assert_eq!(expand("http://[::1]/x").unwrap(), ["http://[::1]/x"]);
        assert_eq!(expand("magnet:?dn=[a-f]").unwrap(), ["magnet:?dn=[a-f]"]);
        assert!(expand("http://h/[1-99999]").is_err());
        assert!(expand(&format!("http://h/[0-{}]", u64::MAX)).is_err());
        assert!(expand("http://h/[9-1]").is_err());
    }

    #[test]
    fn links_in_text() {
        let t = "See https://a.example/x.zip, and (http://b.example/y_(1).zip). Not this: foo.zip https://a.example/x.zip";
        assert_eq!(find_links(t), ["https://a.example/x.zip", "http://b.example/y_(1).zip"]);
        let m = "magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10&tr=http%3A%2F%2Ft";
        assert_eq!(find_links(&format!("get {m}.")), [m]);
    }

    #[test]
    fn reads_lists_and_exports_of_idm() {
        let export = "<\r\nhttps://a.example/x.zip\r\nreferer: https://a.example/page\r\nUser-Agent: Mozilla/5.0\r\n>\r\n<\r\nhttp://b.example/y%20z.mp4?k=1\r\n>\r\n";
        let items = read_list(export);
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].url.as_str(), items[0].referrer.as_deref()), ("https://a.example/x.zip", Some("https://a.example/page")));
        assert_eq!((items[1].url.as_str(), items[1].referrer.as_deref()), ("http://b.example/y%20z.mp4?k=1", None));

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("قائمة.txt");
        let text = "\u{feff}first: https://a.example/1.zip\nhttps://a.example/2.zip\n";
        std::fs::write(&file, text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>()).unwrap();
        assert_eq!(read_items(file.to_str().unwrap()).unwrap().len(), 2);
        std::fs::write(&file, "nothing").unwrap();
        assert!(read_items(file.to_str().unwrap()).is_err());
        assert_eq!(read_items("https://a.example/list.txt").unwrap().len(), 1);
    }
}
