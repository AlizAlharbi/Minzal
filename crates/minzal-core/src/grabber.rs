//! Collects files from a web site by following its links.

use minzal_engine::{Error, Net, RequestOptions, Result, Source, naming};
use std::collections::{HashSet, VecDeque};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

const PARALLEL: usize = 4;
const MAX_PAGE: usize = 8 * 1024 * 1024;
const PAGE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone)]
pub struct Options {
    /// 0 reads only the first page, 1 also the pages it links to, and so on.
    pub depth: u32,
    /// Do not follow pages on other hosts. Files may be anywhere.
    pub same_host: bool,
    /// Lower case, without dots. Empty means every file that is not a page.
    pub extensions: Vec<String>,
    pub max_pages: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub url: Url,
    pub name: String,
    /// The page that links to it, which some servers check.
    pub page: Url,
}

/// Reports files through `found` while it works, and returns the page count.
pub async fn crawl(
    net: &Net,
    start: Url,
    options: Options,
    cancel: CancellationToken,
    mut found: impl FnMut(Found, usize),
) -> Result<usize> {
    let mut queue = VecDeque::from([(start.clone(), 0u32)]);
    let mut seen = HashSet::from([without_fragment(&start)]);
    let mut jobs: JoinSet<(Url, u32, Result<String>)> = JoinSet::new();
    let mut pages = 0;
    loop {
        while jobs.len() < PARALLEL
            && pages + jobs.len() < options.max_pages
            && let Some((url, depth)) = queue.pop_front()
        {
            let net = net.clone();
            jobs.spawn(async move {
                let text = tokio::time::timeout(PAGE_TIMEOUT, read_page(&net, &url))
                    .await
                    .unwrap_or(Err(Error::Stalled));
                (url, depth, text)
            });
        }
        let done = tokio::select! {
            d = jobs.join_next() => d,
            _ = cancel.cancelled() => return Ok(pages),
        };
        let Some(done) = done else { return Ok(pages) };
        let Ok((page, depth, text)) = done else { continue };
        let text = match text {
            Ok(t) => t,
            // The first page must work. Broken links further on are normal.
            Err(e) if pages == 0 => return Err(e),
            Err(_) => continue,
        };
        pages += 1;
        for link in links(&text, &page) {
            if !seen.insert(without_fragment(&link)) {
                continue;
            }
            let ext = extension(&link);
            let wanted = match &ext {
                Some(e) if options.extensions.is_empty() => !is_page(e),
                Some(e) => options.extensions.contains(e),
                None => false,
            };
            if wanted {
                let name = naming::choose(None, &link, None);
                found(Found { url: link, name, page: page.clone() }, pages);
            } else if depth < options.depth
                && ext.as_deref().is_none_or(is_page)
                && (!options.same_host || link.host() == start.host())
            {
                queue.push_back((link, depth + 1));
            }
        }
    }
}

async fn read_page(net: &Net, url: &Url) -> Result<String> {
    let mut opened = Source::new(net, url, &RequestOptions::default())?.open(None).await?;
    if opened.meta.content_type.as_deref().is_some_and(|t| !t.contains("html")) {
        return Ok(String::new());
    }
    let mut data = Vec::new();
    while let Some(c) = opened.body.chunk().await? {
        data.extend_from_slice(&c);
        if data.len() > MAX_PAGE {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn without_fragment(u: &Url) -> String {
    let mut u = u.clone();
    u.set_fragment(None);
    u.into()
}

fn extension(u: &Url) -> Option<String> {
    let (stem, ext) = u.path_segments()?.next_back()?.rsplit_once('.')?;
    let ok = !stem.is_empty() && (1..=8).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric());
    ok.then(|| ext.to_ascii_lowercase())
}

fn is_page(ext: &str) -> bool {
    matches!(ext, "html" | "htm" | "xhtml" | "shtml" | "php" | "asp" | "aspx" | "jsp" | "cgi")
}

/// Every address in `href` and `src` attributes, in page order.
pub fn links(html: &str, page: &Url) -> Vec<Url> {
    let mut base = page.clone();
    let mut found = Vec::new();
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        if let Some(after) = rest.strip_prefix("!--") {
            rest = after.split_once("-->").map_or("", |(_, r)| r);
            continue;
        }
        let name_len = rest.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(rest.len());
        let tag = rest[..name_len].to_ascii_lowercase();
        rest = &rest[name_len..];
        if tag.is_empty() {
            continue;
        }
        // Attributes, up to the `>` that is not inside quotes.
        loop {
            rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
            if rest.is_empty() || rest.starts_with('>') {
                break;
            }
            let len = rest.find(|c: char| c.is_whitespace() || "=>/".contains(c)).unwrap_or(rest.len());
            let attribute = rest[..len].to_ascii_lowercase();
            rest = &rest[len.max(usize::from(len == 0))..];
            let Some(value) = rest.trim_start().strip_prefix('=') else { continue };
            let value = value.trim_start();
            let text;
            (text, rest) = match value.chars().next() {
                Some(q @ ('"' | '\'')) => value[1..].split_once(q).unwrap_or((&value[1..], "")),
                _ => value.split_at(value.find(|c: char| c.is_whitespace() || c == '>').unwrap_or(value.len())),
            };
            if attribute != "href" && attribute != "src" {
                continue;
            }
            let Ok(url) = base.join(text.trim().replace("&amp;", "&").as_str()) else { continue };
            if !matches!(url.scheme(), "http" | "https" | "ftp") {
                continue;
            }
            if tag == "base" {
                base = url;
            } else if tag != "link" && tag != "script" {
                found.push(url);
            }
        }
        // The content of a script is not markup.
        if tag == "script" || tag == "style" {
            rest = skip_to_end_tag(rest, &tag);
        }
    }
    found
}

fn skip_to_end_tag<'a>(html: &'a str, tag: &str) -> &'a str {
    let is_end = |i: usize| html.get(i + 2..i + 2 + tag.len()).is_some_and(|t| t.eq_ignore_ascii_case(tag));
    html.match_indices("</").map(|(i, _)| i).find(|&i| is_end(i)).map_or("", |i| &html[i..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_links_in_untidy_markup() {
        let html = r#"<base href="/files/"><a class=x href=a.zip>A</a><!-- <a href="no.zip"> -->
            <A HREF='b.zip?x=1&amp;y=2'>B</A><script>var s = '<a href="no2.zip">'</script>
            <a title="a > b" href="//cdn.example/c.pdf">C</a><img src=pic.jpg/><a href="javascript:x()">
            <a href="mailto:a@b.c"><a href = "d.zip"><a href="unclosed.zip"#;
        let page = "https://h.example/p/index.html".parse().unwrap();
        let got: Vec<String> = links(html, &page).iter().map(|u| u.to_string()).collect();
        assert_eq!(got, [
            "https://h.example/files/a.zip",
            "https://h.example/files/b.zip?x=1&y=2",
            "https://cdn.example/c.pdf",
            "https://h.example/files/pic.jpg/",
            "https://h.example/files/d.zip",
            "https://h.example/files/unclosed.zip",
        ]);
    }

    #[test]
    fn survives_nonsense() {
        let page: Url = "http://h/".parse().unwrap();
        for s in ["<", "<a", "<a href", "<a href=", "<a href='", "<!--", "< >", "<a =x>", "<ا href=م>", "<script"] {
            links(s, &page);
        }
    }
}
