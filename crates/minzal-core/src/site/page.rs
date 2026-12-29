//! What yt-dlp says about a page, and which of the offered files to take.

use super::Trouble;
use minzal_engine::{Error, Net, Reaction, RequestOptions};
use serde::Deserialize;
use std::time::Duration;
use std::collections::{BTreeMap, HashMap};
use url::Url;

/// A list may have thousands of videos. More than this is no longer a choice.
pub(super) const MAX_ENTRIES: usize = 500;

/// A page with one video, or with a list of them.
#[derive(Debug, Clone, Default)]
pub struct Page {
    pub title: String,
    pub seconds: Option<u64>,
    /// Filled if there are several videos. The other fields are about one.
    pub entries: Vec<Entry>,
    pub subtitles: Vec<Subtitles>,
    formats: Vec<Format>,
}

/// Subtitles in one language.
#[derive(Debug, Clone, PartialEq)]
pub struct Subtitles {
    /// The language, such as `en`. A `~` in front says that a machine wrote them.
    pub key: String,
    pub title: String,
    ending: String,
    url: String,
}

/// Written by a machine, and in these languages. The site would translate into
/// a hundred others.
const AUTOMATIC: [&str; 2] = ["ar", "en"];
const LARGEST_SUBTITLES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub title: String,
    pub seconds: Option<u64>,
    /// The page of this video, if it has its own.
    pub url: Option<String>,
    /// Its number on the page, counted from 1.
    pub item: u32,
}

/// What the user wants.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Choice {
    pub height: Option<u32>,
    pub sound_only: bool,
}

/// One file to download.
#[derive(Debug, Clone)]
pub struct Part {
    /// yt-dlp's name for the format. The same name means the same file.
    pub format: String,
    pub url: Url,
    pub options: RequestOptions,
    pub size: Option<u64>,
    pub max_request: Option<u64>,
}

#[derive(Debug, Clone)]
pub enum Picked {
    /// One file, or picture and sound apart, to be joined in a file of this type.
    Files { parts: Vec<Part>, extension: &'static str },
    /// Only offered in pieces.
    Stream { url: Url, options: RequestOptions },
}

#[derive(Debug, Deserialize)]
struct Info {
    #[serde(rename = "_type")]
    kind: Option<String>,
    id: Option<String>,
    title: Option<String>,
    duration: Option<f64>,
    url: Option<String>,
    live_status: Option<String>,
    is_live: Option<bool>,
    formats: Option<Vec<Format>>,
    entries: Option<Vec<Option<Info>>>,
    subtitles: Option<BTreeMap<String, Vec<Track>>>,
    automatic_captions: Option<BTreeMap<String, Vec<Track>>>,
}

#[derive(Debug, Deserialize)]
struct Track {
    ext: Option<String>,
    url: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Format {
    format_id: String,
    url: Option<String>,
    manifest_url: Option<String>,
    ext: Option<String>,
    protocol: Option<String>,
    vcodec: Option<String>,
    acodec: Option<String>,
    width: Option<f64>,
    height: Option<f64>,
    fps: Option<f64>,
    tbr: Option<f64>,
    filesize: Option<f64>,
    filesize_approx: Option<f64>,
    preference: Option<f64>,
    language_preference: Option<f64>,
    dynamic_range: Option<String>,
    has_drm: Option<serde_json::Value>,
    http_headers: HashMap<String, String>,
    cookies: Option<String>,
    downloader_options: Option<DownloaderOptions>,
}

#[derive(Debug, Clone, Deserialize)]
struct DownloaderOptions {
    http_chunk_size: Option<u64>,
}

impl Page {
    pub(super) fn parse(json: &[u8]) -> Result<Self, Trouble> {
        let nothing = || Trouble::Other("There is no video on this page".into());
        let info: Option<Info> = serde_json::from_slice(json).map_err(|e| Trouble::Other(format!("yt-dlp's answer was not understood: {e}")))?;
        let mut info = info.ok_or_else(nothing)?;
        if let Some(entries) = info.entries.take() {
            let mut found: Vec<(u32, Info)> = (1..).zip(entries).filter_map(|(n, e)| Some((n, e?))).collect();
            if found.len() != 1 {
                return Self::list(info, found).ok_or_else(nothing);
            }
            let (_, mut only) = found.remove(0);
            only.title = only.title.or(info.title);
            if only.formats.is_none() {
                return Self::list(Info { title: only.title.clone(), ..only_info(&only) }, vec![(1, only)]).ok_or_else(nothing);
            }
            info = only;
        }
        if info.is_live == Some(true) || info.live_status.as_deref() == Some("is_upcoming") {
            return Err(Trouble::Other("Live videos can be downloaded once they have ended".into()));
        }
        let formats = info.formats.take().unwrap_or_default();
        let protected = !formats.is_empty() && formats.iter().all(Format::is_protected);
        let formats: Vec<Format> = formats.into_iter().filter(Format::is_possible).collect();
        if protected {
            return Err(Trouble::Other(minzal_engine::Error::Protected.to_string()));
        }
        if formats.is_empty() {
            return Err(nothing());
        }
        Ok(Self { title: name(&info), seconds: seconds(&info), entries: Vec::new(), subtitles: subtitles(&mut info), formats })
    }

    fn list(info: Info, found: Vec<(u32, Info)>) -> Option<Self> {
        let entry = |(item, e): (u32, Info)| Entry {
            title: name(&e),
            seconds: seconds(&e),
            url: e.url.clone().filter(|_| e.kind.as_deref().is_some_and(|k| k.starts_with("url"))),
            item,
        };
        let entries: Vec<Entry> = found.into_iter().map(entry).collect();
        (!entries.is_empty()).then(|| Self { title: name(&info), entries, ..Default::default() })
    }

    /// The qualities on offer, best first.
    pub fn heights(&self) -> Vec<u32> {
        let mut all: Vec<u32> = self.usable().filter(|f| f.has_picture()).filter_map(Format::level).collect();
        all.sort_unstable_by(|a, b| b.cmp(a));
        all.dedup();
        all
    }

    /// The subtitles for a language, written by a person if possible.
    fn find_subtitles(&self, key: &str) -> Option<&Subtitles> {
        let language = key.trim_start_matches('~');
        let exact = self.subtitles.iter().find(|s| s.key == key);
        // "en" is also there as "en-GB" or "en-orig".
        let near = |s: &&Subtitles| s.key.trim_start_matches('~').split('-').next() == Some(language);
        exact.or_else(|| self.subtitles.iter().find(near))
    }

    /// Returns the end of the file name, such as `en.srt`, and the text.
    pub(crate) async fn fetch_subtitles(&self, net: &Net, key: &str) -> minzal_engine::Result<(String, Vec<u8>)> {
        let found = self.find_subtitles(key).ok_or_else(|| Error::Protocol("there are none in this language".into()))?;
        let url = found.url.parse().map_err(|_| Error::BadUrl(found.url.clone()))?;
        let options = self.formats.first().map(Format::options).unwrap_or_default();
        let options = RequestOptions { headers: Vec::new(), ..options };
        let mut tries = 0;
        let text = loop {
            match minzal_engine::fetch(net, &url, &options, LARGEST_SUBTITLES).await {
                Err(e) if tries < 3 && e.reaction() != Reaction::GiveUp => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_secs(2 * tries)).await;
                }
                r => break r?,
            }
        };
        if text.is_empty() {
            return Err(Error::Protocol("the site sent an empty file".into()));
        }
        let language = found.key.trim_start_matches('~').trim_end_matches("-orig");
        Ok((format!("{}.{}", minzal_engine::naming::sanitize(language), found.ending), text))
    }

    pub fn has_sound(&self) -> bool {
        self.usable().any(|f| f.has_sound() && !f.has_picture())
    }

    /// Size of what `pick` would download, if the site says.
    pub fn size(&self, choice: Choice) -> Option<u64> {
        match self.pick(choice)? {
            Picked::Files { parts, .. } => parts.iter().map(|p| p.size).sum(),
            Picked::Stream { .. } => None,
        }
    }

    /// Whole files are faster than pieces and can be resumed, so pieces are
    /// only used if there is nothing else.
    fn usable(&self) -> impl Iterator<Item = &Format> {
        let whole = self.formats.iter().any(Format::is_whole);
        self.formats.iter().filter(move |f| f.is_whole() || !whole)
    }

    pub fn pick(&self, choice: Choice) -> Option<Picked> {
        let fits = |f: &&Format| choice.height.is_none_or(|h| f.level().is_none_or(|l| l <= h));
        let pictures = || self.usable().filter(|f| f.has_picture());
        let sounds = || self.usable().filter(|f| f.has_sound() && !f.has_picture());
        let best = |list: Vec<&Format>| list.into_iter().max_by(|a, b| a.rank().partial_cmp(&b.rank()).expect("no NaN")).cloned();

        let picture = if choice.sound_only && sounds().next().is_some() {
            None
        } else {
            // With nothing small enough, the smallest is closest to the wish.
            let small: Vec<_> = pictures().filter(fits).collect();
            let picked = if small.is_empty() { pictures().min_by_key(|f| f.level()).cloned() } else { best(small) };
            Some(picked?)
        };
        if let Some(p) = &picture
            && !p.is_whole()
        {
            let url = p.manifest_url.as_deref().or(p.url.as_deref())?.parse().ok()?;
            return Some(Picked::Stream { url, options: p.options() });
        }
        let is_mp4 = |f: &Format| matches!(f.ext.as_deref(), Some("mp4" | "m4a" | "m4v" | "mov"));
        let sound = match &picture {
            Some(p) if p.has_sound() => None,
            _ => {
                // Sound that fits in the same kind of file, if there is any.
                let same = |f: &&Format| picture.as_ref().is_none_or(is_mp4) == is_mp4(f);
                let matching: Vec<_> = sounds().filter(same).collect();
                best(if matching.is_empty() { sounds().collect() } else { matching })
            }
        };
        let extension = match (&picture, &sound) {
            (Some(p), None) if is_mp4(p) => "mp4",
            (Some(p), Some(s)) if is_mp4(p) && is_mp4(s) => "mp4",
            (None, Some(s)) if is_mp4(s) => "m4a",
            (None, Some(s)) if s.ext.as_deref() == Some("mp3") => "mp3",
            (p, s) if [p, s].into_iter().flatten().all(|f| f.ext.as_deref() == Some("webm")) => "webm",
            (None, _) => "mka",
            _ => "mkv",
        };
        let parts: Vec<Part> = [picture, sound].iter().flatten().filter_map(Format::part).collect();
        (!parts.is_empty()).then_some(Picked::Files { parts, extension })
    }
}

fn only_info(i: &Info) -> Info {
    Info { kind: None, id: i.id.clone(), title: None, duration: None, url: None, live_status: None, is_live: None, formats: None, entries: None, subtitles: None, automatic_captions: None }
}

/// Those written by people first.
fn subtitles(info: &mut Info) -> Vec<Subtitles> {
    // Files that players can read.
    let pick = |code: &str, tracks: Vec<Track>, automatic: bool| {
        let rank = |t: &Track| ["srt", "vtt"].iter().position(|e| t.ext.as_deref() == Some(*e));
        let best = tracks.into_iter().filter(|t| rank(t).is_some() && t.url.is_some()).min_by_key(rank)?;
        let title = best.name.unwrap_or_else(|| code.to_string());
        Some(Subtitles {
            key: format!("{}{code}", if automatic { "~" } else { "" }),
            title: if automatic { format!("{} (automatic)", title.trim_end_matches(" (Original)")) } else { title },
            ending: best.ext?,
            url: best.url?,
        })
    };
    let written = info.subtitles.take().unwrap_or_default();
    let automatic = info.automatic_captions.take().unwrap_or_default();
    let originals: Vec<String> = automatic.keys().filter_map(|c| c.strip_suffix("-orig")).map(str::to_string).collect();
    let is_wanted = |code: &str| code.ends_with("-orig") || (AUTOMATIC.contains(&code) && !originals.iter().any(|o| o == code));
    // A chat is not something to read along.
    let written = written.into_iter().filter(|(code, _)| code != "live_chat").filter_map(|(code, t)| pick(&code, t, false));
    let automatic = automatic.into_iter().filter(|(code, _)| is_wanted(code)).filter_map(|(code, t)| pick(&code, t, true));
    written.chain(automatic).collect()
}

fn seconds(i: &Info) -> Option<u64> {
    i.duration.filter(|d| *d > 0.0).map(|d| d.round() as u64)
}

/// The title as a file name without an extension. On some sites the title is
/// the whole text of a post.
fn name(i: &Info) -> String {
    const LONGEST: usize = 100;
    let title = i.title.as_deref().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
    let mut short: String = title.chars().take(LONGEST).collect();
    if short.len() < title.len()
        && let Some((whole_words, _)) = short.rsplit_once(' ')
    {
        short = whole_words.to_string();
    }
    let text = if short.is_empty() { format!("video {}", i.id.as_deref().unwrap_or_default()) } else { short };
    minzal_engine::naming::sanitize(text.trim())
}

impl Format {
    fn is_whole(&self) -> bool {
        matches!(self.protocol.as_deref(), Some("https" | "http")) && self.url.is_some()
    }

    fn is_protected(&self) -> bool {
        // yt-dlp also says "maybe" here.
        self.has_drm.as_ref().is_some_and(|d| *d != serde_json::Value::Bool(false) && !d.is_null())
    }

    /// Whether Minzal can download it. Preview pictures are no video.
    fn is_possible(&self) -> bool {
        let known = self.is_whole() || self.protocol.as_deref().is_some_and(|p| p.starts_with("m3u8"));
        known && !self.is_protected() && self.ext.as_deref() != Some("mhtml") && (self.has_picture() || self.has_sound())
    }

    /// Codecs that yt-dlp could not tell are missing, and "none" is certain.
    fn has_picture(&self) -> bool {
        self.vcodec.as_deref() != Some("none")
    }

    fn has_sound(&self) -> bool {
        self.acodec.as_deref() != Some("none")
    }

    /// "1080p" means the short side, also for upright videos.
    fn level(&self) -> Option<u32> {
        match (self.width, self.height) {
            (Some(w), Some(h)) => Some(w.min(h) as u32),
            (_, h) => h.map(|h| h as u32),
        }
        .filter(|l| *l > 0)
    }

    /// Larger is better. Compared from left to right.
    fn rank(&self) -> [f64; 8] {
        // The original language, not a dubbed one. Silent pictures have none, so
        // for pictures the quality comes first.
        let language = self.language_preference.unwrap_or(0.0);
        let picture = self.has_picture();
        let codec = |c: &str| match c {
            // Plays everywhere.
            c if c.starts_with("avc") || c.starts_with("h264") || c.starts_with("mp4a") => 3.0,
            c if c.starts_with("av01") => 2.0,
            c if c.starts_with("vp") => 1.0,
            _ => 0.0,
        };
        [
            // Copies with a watermark have a negative preference.
            self.preference.unwrap_or(0.0).min(0.0),
            if picture { 0.0 } else { language },
            self.level().unwrap_or(0).into(),
            language,
            f64::from(self.dynamic_range.as_deref().is_none_or(|r| r == "SDR")),
            self.fps.unwrap_or(0.0).round(),
            codec(if picture { self.vcodec.as_deref() } else { self.acodec.as_deref() }.unwrap_or("avc")),
            self.tbr.unwrap_or(0.0),
        ]
    }

    fn options(&self) -> RequestOptions {
        let mut o = RequestOptions::default();
        for (name, value) in &self.http_headers {
            match name.to_ascii_lowercase().as_str() {
                "user-agent" => o.user_agent = Some(value.clone()),
                "referer" => o.referrer = Some(value.clone()),
                "cookie" | "accept-encoding" => {}
                _ => o.headers.push((name.clone(), value.clone())),
            }
        }
        if let Some(c) = self.cookies.as_deref().map(cookie_header).filter(|c| !c.is_empty()) {
            o.headers.push(("Cookie".into(), c));
        }
        o
    }

    fn part(&self) -> Option<Part> {
        Some(Part {
            format: self.format_id.clone(),
            url: self.url.as_deref()?.parse().ok()?,
            options: self.options(),
            size: self.filesize.or(self.filesize_approx).map(|s| s as u64),
            max_request: self.downloader_options.as_ref().and_then(|d| d.http_chunk_size),
        })
    }
}

/// yt-dlp writes `a=1; Domain=.x.com; Path=/; Secure; b="2="; Domain=...`. The
/// quotes are its own: TikTok refuses a cookie that is sent with them.
fn cookie_header(text: &str) -> String {
    let attributes = ["domain", "path", "expires", "secure", "httponly", "max-age", "samesite", "version", "comment"];
    text.split(';')
        .map(str::trim)
        .filter(|c| {
            let name = c.split('=').next().unwrap_or_default().to_ascii_lowercase();
            c.contains('=') && !attributes.contains(&name.as_str())
        })
        .map(|c| match c.split_once('=') {
            Some((name, value)) => format!("{name}={}", value.trim_matches('"')),
            None => c.to_string(),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn page(formats: serde_json::Value) -> Page {
        Page::parse(json!({"id": "x", "title": "A  title\nof two lines", "duration": 61.6, "formats": formats}).to_string().as_bytes()).unwrap()
    }

    fn names(p: &Page, choice: Choice) -> (Vec<String>, &'static str) {
        match p.pick(choice).unwrap() {
            Picked::Files { parts, extension } => (parts.into_iter().map(|p| p.format).collect(), extension),
            Picked::Stream { url, .. } => (vec![url.to_string()], "stream"),
        }
    }

    fn like_youtube() -> Page {
        let f = |id: &str, ext: &str, v: &str, a: &str, h: Option<u32>| {
            json!({"format_id": id, "url": format!("https://v/{id}"), "protocol": "https", "ext": ext,
                   "vcodec": v, "acodec": a, "height": h, "width": h.map(|h| h * 16 / 9), "filesize": 1000,
                   "downloader_options": {"http_chunk_size": 10485760}})
        };
        let mut dubbed = f("140-1", "m4a", "none", "mp4a.40.2", None);
        dubbed["language_preference"] = json!(-10);
        dubbed["tbr"] = json!(999);
        page(json!([
            {"format_id": "sb0", "url": "https://v/sb0", "protocol": "mhtml", "ext": "mhtml", "vcodec": "none", "acodec": "none"},
            {"format_id": "hls", "url": "https://v/hls", "protocol": "m3u8_native", "ext": "mp4", "height": 4320, "vcodec": "avc1"},
            dubbed,
            f("140", "m4a", "none", "mp4a.40.2", None),
            f("251", "webm", "none", "opus", None),
            f("18", "mp4", "avc1", "mp4a", Some(360)),
            f("248", "webm", "vp9", "none", Some(1080)),
            f("137", "mp4", "avc1", "none", Some(1080)),
            f("313", "webm", "vp9", "none", Some(2160)),
        ]))
    }

    #[test]
    fn picture_and_sound_that_belong_together_are_picked() {
        let p = like_youtube();
        assert_eq!((p.title.as_str(), p.seconds), ("A title of two lines", Some(62)));
        assert_eq!(p.heights(), [2160, 1080, 360]);
        let at = |h| Choice { height: h, sound_only: false };
        assert_eq!(names(&p, at(None)), (vec!["313".into(), "251".into()], "webm"));
        assert_eq!(names(&p, at(Some(1080))), (vec!["137".into(), "140".into()], "mp4"));
        assert_eq!(names(&p, at(Some(720))), (vec!["18".into()], "mp4"));
        assert_eq!(names(&p, at(Some(100))), (vec!["18".into()], "mp4"));
        assert_eq!(names(&p, Choice { sound_only: true, ..at(None) }).0, ["140"]);
        assert_eq!(p.size(at(Some(1080))), Some(2000));
    }

    #[test]
    fn subtitles_that_players_can_read() {
        let track = |lang: &str, name: Option<&str>| {
            let t = |ext: &str| json!({"ext": ext, "url": format!("https://s/{lang}.{ext}"), "name": name});
            json!([t("json3"), t("vtt"), t("srt")])
        };
        let info = json!({"id": "x", "title": "x",
            "formats": [{"format_id": "a", "url": "https://v/a", "protocol": "https", "ext": "mp4"}],
            "subtitles": {"en-GB": track("en-GB", Some("English (United Kingdom)")), "live_chat": [{"ext": "json"}], "fr": [{"ext": "json3", "url": "https://s"}]},
            "automatic_captions": {"en-orig": track("eno", Some("English (Original)")), "en": track("ena", Some("English")), "ar": track("ara", Some("Arabic")), "zu": track("zu", None)}});
        let p = Page::parse(info.to_string().as_bytes()).unwrap();
        let found: Vec<_> = p.subtitles.iter().map(|s| (s.key.as_str(), s.title.as_str())).collect();
        assert_eq!(found, [("en-GB", "English (United Kingdom)"), ("~ar", "Arabic (automatic)"), ("~en-orig", "English (automatic)")]);
        assert_eq!(p.find_subtitles("en").unwrap().url, "https://s/en-GB.srt");
        assert_eq!(p.find_subtitles("ar").unwrap().key, "~ar");
        assert_eq!(p.find_subtitles("~en-orig").unwrap().url, "https://s/eno.srt");
        assert!(p.find_subtitles("fr").is_none());
    }

    #[test]
    fn upright_videos_and_watermarks() {
        let p = page(json!([
            {"format_id": "download", "url": "https://v/1", "protocol": "https", "ext": "mp4", "vcodec": "h264", "acodec": "aac",
             "width": 1080, "height": 1920, "preference": -2},
            {"format_id": "h264", "url": "https://v/2", "protocol": "https", "ext": "mp4", "vcodec": "h264", "acodec": "aac",
             "width": 720, "height": 1280, "cookies": "tt=1; Domain=.tiktok.com; Path=/; Secure; b=\"2/x==\"; Expires=1", "http_headers": {"Referer": "https://t/"}},
        ]));
        assert_eq!(names(&p, Choice::default()).0, ["h264"]);
        let Some(Picked::Files { parts, .. }) = p.pick(Choice::default()) else { panic!() };
        assert_eq!(parts[0].options.headers, [("Cookie".to_string(), "tt=1; b=2/x==".to_string())]);
        assert_eq!(parts[0].options.referrer.as_deref(), Some("https://t/"));
    }

    #[test]
    fn pieces_are_the_last_resort() {
        let p = page(json!([{"format_id": "h", "url": "https://v/low.m3u8", "manifest_url": "https://v/all.m3u8", "protocol": "m3u8_native", "ext": "mp4", "height": 720}]));
        assert_eq!(names(&p, Choice::default()), (vec!["https://v/all.m3u8".into()], "stream"));
    }

    #[test]
    fn lists() {
        let list = json!({"_type": "playlist", "title": "My list", "entries": [
            {"_type": "url", "url": "https://www.youtube.com/watch?v=a", "title": "One", "duration": 5},
            null,
            {"_type": "video", "id": "c", "title": "Three", "formats": []},
        ]});
        let p = Page::parse(list.to_string().as_bytes()).unwrap();
        assert_eq!(p.title, "My list");
        assert_eq!(p.entries[0].url.as_deref(), Some("https://www.youtube.com/watch?v=a"));
        assert_eq!((p.entries[1].item, p.entries[1].url.clone()), (3, None));
        // A post with one video is that video.
        let one = json!({"_type": "playlist", "title": "Post", "entries": [
            {"id": "c", "formats": [{"format_id": "a", "url": "https://v/a", "protocol": "https", "ext": "mp4"}]}]});
        let p = Page::parse(one.to_string().as_bytes()).unwrap();
        assert!(p.entries.is_empty() && p.title == "Post");
    }

    #[test]
    fn nothing_to_download() {
        let why = |j: serde_json::Value| match Page::parse(j.to_string().as_bytes()) {
            Err(Trouble::Other(e)) => e,
            _ => panic!(),
        };
        assert!(why(json!(null)).contains("no video"));
        assert!(why(json!({"title": "x", "is_live": true, "formats": []})).contains("Live"));
        let drm = json!({"title": "x", "formats": [{"format_id": "a", "url": "https://v/a", "protocol": "https", "has_drm": true}]});
        assert!(why(drm).contains("copy-protected"));
    }
}
