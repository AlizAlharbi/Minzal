//! Videos on sites that show a page instead of linking to a file.
//!
//! The sites change often. The free program yt-dlp follows them, so it is asked
//! where the video is, and Minzal downloads that itself. yt-dlp and what it needs
//! are fetched from their makers the first time a video is wanted.

pub(crate) mod files;
mod page;
mod tools;

pub use page::{Choice, Entry, Page, Part, Picked, Subtitles};
pub(crate) use tools::Tools;

use crate::{Error, Result};
use minzal_engine::{Net, Proxy};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use url::Url;

/// The addresses in an answer stop working after some hours. An answer is only
/// used again shortly after, when the user confirms what was just looked up.
const FRESH: Duration = Duration::from_secs(600);
const LONGEST_LOOKUP: Duration = Duration::from_secs(120);

/// Whether this address is a page with a video on a site known to work.
pub fn is_video_page(url: &Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    let parts: Vec<&str> = url.path_segments().into_iter().flatten().filter(|p| !p.is_empty()).collect();
    let has = |name: &str| url.query_pairs().any(|(k, v)| k == name && !v.is_empty());
    match (host, &parts[..]) {
        ("youtu.be", [_, ..]) => true,
        ("youtube.com" | "music.youtube.com", ["watch"]) => has("v"),
        ("youtube.com" | "music.youtube.com", ["playlist"]) => has("list"),
        ("youtube.com", ["shorts" | "live" | "embed", _, ..]) => true,
        ("tiktok.com", [_, "video", _, ..] | ["t", _, ..]) => true,
        ("vm.tiktok.com" | "vt.tiktok.com", [_, ..]) => true,
        ("instagram.com", ["p" | "reel" | "reels" | "tv" | "share", _, ..]) => true,
        ("instagram.com", ["stories", _, _, ..]) => true,
        ("instagram.com", [_, "p" | "reel", _, ..]) => true,
        ("x.com" | "twitter.com" | "mobile.twitter.com", [_, "status", _, ..]) => true,
        ("x.com" | "twitter.com" | "mobile.twitter.com", ["i", "web", "status", _, ..]) => true,
        ("facebook.com", ["watch"]) => has("v"),
        ("facebook.com", ["reel", _, ..] | ["share", "v" | "r", _, ..] | [_, "videos", _, ..]) => true,
        ("fb.watch", [_, ..]) => true,
        ("vimeo.com", [id, ..]) => id.bytes().all(|b| b.is_ascii_digit()),
        ("dailymotion.com", ["video", _, ..]) | ("dai.ly", [_, ..]) => true,
        ("reddit.com" | "old.reddit.com", ["r" | "user", _, "comments", _, ..]) => true,
        ("twitch.tv", ["videos", _, ..] | [_, "clip", _, ..]) | ("clips.twitch.tv", [_, ..]) => true,
        ("streamable.com", [_]) => true,
        ("bilibili.com", ["video", _, ..]) => true,
        ("ted.com", ["talks", _, ..]) => true,
        ("snapchat.com", ["spotlight", _, ..]) => true,
        ("pinterest.com", ["pin", _, ..]) => true,
        ("bsky.app", ["profile", _, "post", _, ..]) => true,
        _ => false,
    }
}

/// How to reach a site.
pub struct Access {
    pub net: Net,
    pub proxy: Proxy,
    /// What the browser would send, if the page came from there. Only used
    /// when the site shows nothing without it.
    pub cookies: Option<String>,
}

pub struct Sites {
    pub(crate) tools: Tools,
    recent: Mutex<Vec<(String, Instant, Arc<Page>)>>,
}

impl Sites {
    pub fn new(dir: PathBuf) -> Self {
        Self { tools: Tools::new(dir), recent: Mutex::default() }
    }

    /// False if something has to be fetched before the first video.
    pub fn ready(&self) -> bool {
        self.tools.ready()
    }

    /// Finds the videos on a page. `item` is the number of one of several,
    /// counted from 1. With `again`, an answer from before is not good enough.
    pub async fn look_up(
        &self,
        access: &Access,
        url: &Url,
        item: Option<u32>,
        again: bool,
        cancel: &CancellationToken,
    ) -> Result<Arc<Page>> {
        let key = key(url, item);
        {
            let mut recent = self.recent.lock();
            recent.retain(|(k, at, _)| at.elapsed() < FRESH && !(again && *k == key));
            if let Some((_, _, page)) = recent.iter().find(|(k, ..)| *k == key) {
                return Ok(page.clone());
            }
        }
        let work = async {
            self.tools.prepare(&access.net).await?;
            let page = match self.try_look_up(access, url, item).await {
                // The site may have changed since this version was made.
                Err(e) if matches!(e, Trouble::Other(_)) && self.tools.update(&access.net).await? => {
                    self.try_look_up(access, url, item).await.or(Err(e))
                }
                r => r,
            };
            page.map_err(|e| e.explain(url))
        };
        let page = tokio::select! {
            r = tokio::time::timeout(LONGEST_LOOKUP, work) => {
                r.unwrap_or_else(|_| Err(minzal_engine::Error::Network("the site took too long to answer".into()).into()))?
            }
            _ = cancel.cancelled() => return Err(minzal_engine::Error::Cancelled.into()),
        };
        let page = Arc::new(page);
        let mut recent = self.recent.lock();
        if recent.len() >= 4 {
            recent.remove(0);
        }
        recent.push((key, Instant::now(), page.clone()));
        Ok(page)
    }

    /// What was found out about an address just before, if anything.
    pub fn known(&self, url: &Url, item: Option<u32>) -> Option<Arc<Page>> {
        let key = key(url, item);
        self.recent.lock().iter().find(|(k, at, _)| *k == key && at.elapsed() < FRESH).map(|(.., page)| page.clone())
    }

    async fn try_look_up(&self, access: &Access, url: &Url, item: Option<u32>) -> Result<Page, Trouble> {
        match self.ask(access, url, item, None).await {
            Err(Trouble::SignIn) if access.cookies.is_some() => {
                self.ask(access, url, item, access.cookies.as_deref()).await
            }
            r => r,
        }
    }

    async fn ask(&self, access: &Access, url: &Url, item: Option<u32>, cookies: Option<&str>) -> Result<Page, Trouble> {
        let mut c = tokio::process::Command::new(self.tools.yt_dlp());
        c.args(["--dump-single-json", "--flat-playlist", "--no-playlist", "--ignore-config", "--no-warnings"]);
        c.args(["--no-progress", "--socket-timeout", "20", "--extractor-retries", "2"]);
        c.arg("--cache-dir").arg(self.tools.dir().join("cache"));
        let mut runtime = std::ffi::OsString::from("deno:");
        runtime.push(self.tools.deno());
        c.arg("--js-runtimes").arg(runtime);
        match item {
            Some(n) => c.args(["--playlist-items", &n.to_string()]),
            None => c.args(["--playlist-items", &format!("1:{}", page::MAX_ENTRIES)]),
        };
        match &access.proxy {
            Proxy::System => {}
            Proxy::Direct => drop(c.args(["--proxy", ""])),
            Proxy::Url(u) => drop(c.arg("--proxy").arg(u)),
        }
        // Deleted when it goes out of scope.
        let file = cookies.map(|text| CookieFile::new(self.tools.dir(), url, text)).transpose()?;
        if let Some(f) = &file {
            c.arg("--cookies").arg(&f.0);
        }
        // An address never starts an option, whatever it looks like.
        c.arg("--").arg(url.as_str());
        c.stdin(std::process::Stdio::null()).kill_on_drop(true);
        crate::process::hide_window(c.as_std_mut());
        let out = c.output().await.map_err(|e| Trouble::Other(format!("yt-dlp could not be started: {e}")))?;
        if !out.status.success() {
            return Err(Trouble::from_output(&String::from_utf8_lossy(&out.stderr)));
        }
        Page::parse(&out.stdout)
    }
}

fn key(url: &Url, item: Option<u32>) -> String {
    format!("{url} {}", item.unwrap_or(0))
}

/// Why a page gave no video.
#[derive(Debug)]
pub(crate) enum Trouble {
    SignIn,
    /// The site was not reached. Trying again later can help.
    Line,
    Other(String),
}

impl From<std::io::Error> for Trouble {
    fn from(e: std::io::Error) -> Self {
        Trouble::Other(e.to_string())
    }
}

impl Trouble {
    /// Makes sense of the last error yt-dlp printed.
    fn from_output(text: &str) -> Self {
        let line = text.lines().rev().find_map(|l| l.trim().strip_prefix("ERROR: "));
        let Some(mut line) = line else { return Trouble::Other("The site gave no answer".into()) };
        let lower = line.to_lowercase();
        let wants_account = ["--cookies", "log in", "login required", "sign in", "logged-in", "authentication"];
        if wants_account.iter().any(|w| lower.contains(w)) {
            return Trouble::SignIn;
        }
        // Python's own words, and numbers, because Windows says the rest in
        // the language of the user.
        let lost_line = [
            "transporterror", "getaddrinfo", "failed to resolve", "name resolution", "urlopen error", "timed out", "remote end closed",
            "connection refused", "connection reset", "connection aborted", "unreachable", "[winerror 100", "http error 50",
        ];
        if lost_line.iter().any(|w| lower.contains(w)) {
            return Trouble::Line;
        }
        // "[youtube] dQw4w9WgXcQ: Video unavailable" says it best at the end.
        if line.starts_with('[')
            && let Some((_, rest)) = line.split_once(": ")
        {
            line = rest;
        }
        for advice in ["; please report this", ". Please report", " (caused by"] {
            line = line.split(advice).next().unwrap_or(line);
        }
        Trouble::Other(line.trim().to_string())
    }

    fn explain(self, url: &Url) -> Error {
        let site = url.host_str().unwrap_or("The site").trim_start_matches("www.");
        match self {
            Trouble::SignIn => Error::Other(format!(
                "{site} only shows this to people who are signed in. Sign in with your browser, open the page there and use the Minzal button"
            )),
            // A download waits and tries again after one of these.
            Trouble::Line => minzal_engine::Error::Network(format!("{site} cannot be reached, or there is no internet")).into(),
            Trouble::Other(e) => Error::Other(e),
        }
    }
}

/// Cookies in the form yt-dlp reads, in a file only this user can open.
struct CookieFile(PathBuf);

impl CookieFile {
    fn new(dir: &std::path::Path, url: &Url, header: &str) -> std::io::Result<Self> {
        use std::io::Write;
        let host = url.host_str().unwrap_or_default();
        // "www.x.com" and "x.com" belong together.
        let parts: Vec<&str> = host.rsplitn(3, '.').collect();
        let domain = if parts.len() > 1 { format!(".{}.{}", parts[1], parts[0]) } else { host.to_string() };
        let mut text = String::from("# Netscape HTTP Cookie File\n");
        for (name, value) in header.split(';').filter_map(|c| c.trim().split_once('=')) {
            if ![name, value].iter().any(|t| t.contains(['\t', '\n', '\r'])) {
                text += &format!("{domain}\tTRUE\t/\tTRUE\t0\t{name}\t{value}\n");
            }
        }
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("session-{}-{n}.txt", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = Self(path);
        options.open(&file.0)?.write_all(text.as_bytes())?;
        Ok(file)
    }
}

impl Drop for CookieFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_pages_are_recognised() {
        let is = |u: &str| is_video_page(&u.parse().unwrap());
        for yes in [
            "https://www.youtube.com/watch?v=abc&t=3",
            "https://youtu.be/abc?si=x",
            "https://m.youtube.com/shorts/abc",
            "https://www.youtube.com/playlist?list=PL1",
            "https://www.tiktok.com/@someone/video/123",
            "https://vm.tiktok.com/ZM123/",
            "https://www.instagram.com/reel/abc/",
            "https://www.instagram.com/someone/p/abc/",
            "https://x.com/someone/status/123?s=20",
            "https://twitter.com/i/web/status/123",
            "https://www.facebook.com/watch/?v=123",
            "https://www.facebook.com/someone/videos/123/",
            "https://fb.watch/abc/",
            "https://vimeo.com/123",
            "https://www.dailymotion.com/video/x8",
            "https://www.reddit.com/r/videos/comments/abc/a_title/",
            "https://www.twitch.tv/videos/123",
            "https://bsky.app/profile/a.bsky.social/post/3l",
        ] {
            assert!(is(yes), "{yes}");
        }
        for no in [
            "https://www.youtube.com/",
            "https://www.youtube.com/watch",
            "https://x.com/someone",
            "https://www.facebook.com/someone",
            "https://vimeo.com/features",
            "https://www.reddit.com/r/videos/",
            "https://www.twitch.tv/someone",
            "https://www.instagram.com/someone/",
            "https://example.com/watch?v=abc",
            "https://notyoutu.be/abc",
            "https://youtube.com.example.com/watch?v=abc",
        ] {
            assert!(!is(no), "{no}");
        }
    }

    #[test]
    fn errors_are_put_plainly() {
        let explain = |t: &str| Trouble::from_output(t).explain(&"https://www.instagram.com/p/x".parse().unwrap());
        let say = |t: &str| explain(t).to_string();
        assert_eq!(say("WARNING: a\nERROR: [youtube] abc: Video unavailable\n"), "Video unavailable");
        assert!(say("ERROR: [Instagram] x: Requested content is not available, use --cookies for this").starts_with("instagram.com only"));
        assert_eq!(say("Traceback"), "The site gave no answer");
        // Without a line, a download has to wait and not to fail.
        for lost in [
            "ERROR: [youtube] abc: Unable to download API page: [Errno 11001] getaddrinfo failed (caused by TransportError('[Errno 11001] getaddrinfo failed'))",
            "ERROR: [youtube] abc: Unable to download webpage: ('Connection aborted.', ConnectionResetError(10054, 'x', None, 10054, None)) (caused by TransportError(\"x\"))",
            "ERROR: [generic] Unable to download webpage: The read operation timed out",
            "ERROR: [generic] Unable to download webpage: HTTP Error 503: Service Unavailable (caused by <HTTPError 503: Service Unavailable>)",
        ] {
            assert!(matches!(explain(lost), Error::Engine(minzal_engine::Error::Network(_))), "{lost}");
        }
        let gone = "ERROR: [youtube] abc: Unable to download webpage: HTTP Error 404: Not Found (caused by <HTTPError 404: Not Found>)";
        assert!(matches!(explain(gone), Error::Other(_)));
    }

    #[test]
    fn cookies_go_to_the_site_and_the_file_is_gone_after() {
        let dir = tempfile::tempdir().unwrap();
        let f = CookieFile::new(dir.path(), &"https://www.x.com/a".parse().unwrap(), "a=1; b=x=y").unwrap();
        let text = std::fs::read_to_string(&f.0).unwrap();
        assert!(text.contains(".x.com\tTRUE\t/\tTRUE\t0\tb\tx=y\n"));
        let path = f.0.clone();
        drop(f);
        assert!(!path.exists());
    }
}
