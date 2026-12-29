//! HLS video (`.m3u8`): a playlist of short pieces that together are one video.
//!
//! Pieces are fetched in parallel into a folder and joined at the end, so an
//! interrupted video continues from the pieces it has.

use crate::error::{Error, Reaction, Result};
use crate::net::Net;
use crate::source::{RequestOptions, Source};
use crate::transfer::Control;
use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::task::JoinSet;
use url::Url;

const PARALLEL: usize = 12;
const RETRIES: u32 = 6;
const PIECE_TIMEOUT: Duration = Duration::from_secs(30);
const PLAYLIST_TIMEOUT: Duration = Duration::from_secs(60);
/// Playlists are text. Anything larger is not a playlist.
const MAX_PLAYLIST: usize = 16 * 1024 * 1024;

/// One quality level of a video.
#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub url: Url,
    pub bandwidth: u64,
    pub height: Option<u32>,
    /// Separate sound track, if the video has none of its own.
    pub audio: Option<Url>,
}

#[derive(Debug, Clone, PartialEq)]
struct Piece {
    url: Url,
    range: Option<Range<u64>>,
    key: Option<(Url, [u8; 16])>,
}

// There is only ever one of these.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
enum Playlist {
    Variants(Vec<Variant>),
    Pieces { init: Option<Piece>, pieces: Vec<Piece> },
}

/// The files that make up a finished video.
#[derive(Debug, Clone, PartialEq)]
pub struct Video {
    pub path: PathBuf,
    pub audio: Option<PathBuf>,
    /// `mp4` or `ts`, from the format of the pieces.
    pub extension: &'static str,
}

/// Lists the quality levels, best first. Empty if there is only one.
pub async fn variants(net: &Net, url: &Url, options: &RequestOptions) -> Result<Vec<Variant>> {
    match load(net, url, options).await? {
        Playlist::Variants(v) => Ok(v),
        Playlist::Pieces { .. } => Ok(Vec::new()),
    }
}

/// Downloads a video into `work_dir`. `max_height` limits the quality.
pub async fn run(
    net: &Net,
    url: &Url,
    options: &RequestOptions,
    max_height: Option<u32>,
    work_dir: &Path,
    control: &Control,
) -> Result<Video> {
    // Also while a server takes its time to answer.
    tokio::select! {
        r = save(net, url, options, max_height, work_dir, control) => r,
        _ = control.cancel.cancelled() => Err(Error::Cancelled),
    }
}

async fn save(
    net: &Net,
    url: &Url,
    options: &RequestOptions,
    max_height: Option<u32>,
    work_dir: &Path,
    control: &Control,
) -> Result<Video> {
    let (mut target, mut audio) = (url.clone(), None);
    let mut playlist = load(net, url, options).await?;
    if let Playlist::Variants(list) = &playlist {
        let fits = |v: &&Variant| max_height.is_none_or(|m| v.height.is_none_or(|h| h <= m));
        let pick = list.iter().find(fits).or(list.last()).ok_or_else(|| Error::Protocol("an empty playlist".into()))?;
        (target, audio) = (pick.url.clone(), pick.audio.clone());
        playlist = load(net, &target, options).await?;
    }
    let (path, extension) = track(net, playlist, options, &work_dir.join("video"), control).await?;
    let audio = match audio {
        Some(a) if a != target => {
            let playlist = load(net, &a, options).await?;
            Some(track(net, playlist, options, &work_dir.join("audio"), control).await?.0)
        }
        _ => None,
    };
    Ok(Video { path, audio, extension })
}

async fn load(net: &Net, url: &Url, options: &RequestOptions) -> Result<Playlist> {
    tokio::time::timeout(PLAYLIST_TIMEOUT, read(net, url, options)).await.unwrap_or(Err(Error::Stalled))
}

async fn read(net: &Net, url: &Url, options: &RequestOptions) -> Result<Playlist> {
    let source = Source::new(net, url, options)?;
    let mut opened = source.open(None).await?;
    let mut text = Vec::new();
    while let Some(c) = opened.body.chunk().await? {
        text.extend_from_slice(&c);
        if text.len() > MAX_PLAYLIST {
            return Err(Error::Protocol("a playlist that is far too large".into()));
        }
    }
    parse(&String::from_utf8_lossy(&text), &opened.meta.final_url)
}

async fn track(
    net: &Net,
    playlist: Playlist,
    options: &RequestOptions,
    dir: &Path,
    control: &Control,
) -> Result<(PathBuf, &'static str)> {
    let Playlist::Pieces { init, pieces } = playlist else {
        return Err(Error::Protocol("a playlist inside a playlist".into()));
    };
    let extension = if init.is_some() { "mp4" } else { "ts" };
    // It has this name only when complete. The sound may still be missing.
    let joined = dir.with_extension(extension);
    if let Ok(m) = std::fs::metadata(&joined) {
        let mut v = control.view.lock();
        (v.done, v.size) = (m.len(), Some(m.len()));
        return Ok((joined, extension));
    }
    tokio::fs::create_dir_all(dir).await.map_err(Error::disk)?;
    let all: Vec<Piece> = init.into_iter().chain(pieces).collect();
    let keys = load_keys(net, &all, options).await?;

    let clock = Instant::now();
    let mut last = control.received.load(Relaxed);
    let mut queue = all.iter().cloned().enumerate();
    let mut jobs: JoinSet<Result<u64>> = JoinSet::new();
    let (mut finished, mut bytes, count) = (0u64, 0u64, all.len() as u64);
    let mut ticks = tokio::time::interval(Duration::from_millis(100));
    loop {
        while jobs.len() < PARALLEL
            && let Some((i, piece)) = queue.next()
        {
            let path = dir.join(format!("{i:06}"));
            // A piece gets its name only when complete, so existing means done.
            if let Ok(m) = std::fs::metadata(&path) {
                finished += 1;
                bytes += m.len();
                continue;
            }
            let key = piece.key.as_ref().map(|(u, iv)| (keys[u], *iv));
            let source = Source::new(net, &piece.url, options)?;
            let (own, global) = (control.limiter.clone(), control.global.clone());
            jobs.spawn(async move { fetch(source, piece.range, key, &path, [own, global]).await });
        }
        {
            let mut v = control.view.lock();
            v.done = bytes;
            // The true size is unknown until the end, so estimate it.
            v.size = (finished > 0).then(|| (bytes / finished) * count);
            v.connections = jobs.len();
        }
        tokio::select! {
            r = jobs.join_next() => match r {
                None => break,
                Some(r) => {
                    let n = r.map_err(|e| Error::Protocol(e.to_string()))??;
                    control.received.fetch_add(n, Relaxed);
                    bytes += n;
                    finished += 1;
                }
            },
            _ = ticks.tick() => control.measure(&mut last, clock.elapsed().as_secs_f64()),
            _ = control.cancel.cancelled() => return Err(Error::Cancelled),
        }
    }

    let unfinished = dir.with_extension("joining");
    let mut out = tokio::fs::File::create(&unfinished).await.map_err(Error::disk)?;
    for i in 0..all.len() {
        let mut part = tokio::fs::File::open(dir.join(format!("{i:06}"))).await.map_err(Error::disk)?;
        tokio::io::copy(&mut part, &mut out).await.map_err(Error::disk)?;
    }
    out.sync_all().await.map_err(Error::disk)?;
    drop(out);
    tokio::fs::rename(&unfinished, &joined).await.map_err(Error::disk)?;
    tokio::fs::remove_dir_all(dir).await.map_err(Error::disk)?;
    control.view.lock().connections = 0;
    Ok((joined, extension))
}

async fn load_keys(net: &Net, pieces: &[Piece], options: &RequestOptions) -> Result<HashMap<Url, [u8; 16]>> {
    let mut keys = HashMap::new();
    for (url, _) in pieces.iter().filter_map(|p| p.key.as_ref()) {
        if keys.contains_key(url) {
            continue;
        }
        let data = fetch_bytes(&Source::new(net, url, options)?, None, &[]).await?;
        let key: [u8; 16] =
            data[..].try_into().map_err(|_| Error::Protocol("a video key of the wrong length".into()))?;
        keys.insert(url.clone(), key);
    }
    Ok(keys)
}

async fn fetch(
    source: Source,
    range: Option<Range<u64>>,
    key: Option<([u8; 16], [u8; 16])>,
    path: &Path,
    limits: [crate::Limiter; 2],
) -> Result<u64> {
    let mut failures = 0;
    let mut data = loop {
        match fetch_bytes(&source, range.clone(), &limits).await {
            Ok(d) => break d,
            Err(e) if e.reaction() == Reaction::GiveUp || failures >= RETRIES => return Err(e),
            Err(_) => {
                failures += 1;
                tokio::time::sleep(Duration::from_millis(300 << failures)).await;
            }
        }
    };
    let received = data.len() as u64;
    if let Some((key, iv)) = key {
        let plain = cbc::Decryptor::<aes::Aes128>::new(&key.into(), &iv.into())
            .decrypt_padded::<Pkcs7>(&mut data)
            .map_err(|_| Error::Protocol("a video piece that cannot be decrypted".into()))?
            .len();
        data.truncate(plain);
    }
    let temp = path.with_extension("tmp");
    let mut f = tokio::fs::File::create(&temp).await.map_err(Error::disk)?;
    f.write_all(&data).await.map_err(Error::disk)?;
    f.flush().await.map_err(Error::disk)?;
    drop(f);
    tokio::fs::rename(&temp, path).await.map_err(Error::disk)?;
    Ok(received)
}

async fn fetch_bytes(source: &Source, range: Option<Range<u64>>, limits: &[crate::Limiter]) -> Result<Vec<u8>> {
    let wait = |_| Error::Stalled;
    let mut opened = tokio::time::timeout(PIECE_TIMEOUT, source.open(range.clone())).await.map_err(wait)??;
    if range.is_some() && opened.range.is_none() {
        return Err(Error::NoRanges);
    }
    let expected = match &opened.range {
        Some(r) => Some(r.end - r.start),
        None => opened.meta.identity.size,
    };
    let mut data = Vec::with_capacity(expected.unwrap_or(0).min(1 << 26) as usize);
    while let Some(c) = tokio::time::timeout(PIECE_TIMEOUT, opened.body.chunk()).await.map_err(wait)?? {
        data.extend_from_slice(&c);
        for l in limits {
            l.take(c.len() as u64).await;
        }
    }
    if expected.is_some_and(|e| e != data.len() as u64) {
        return Err(Error::Network("the connection closed too early".into()));
    }
    Ok(data)
}

fn parse(text: &str, base: &Url) -> Result<Playlist> {
    let bad = |what: &str| Error::Protocol(format!("a video playlist with {what}"));
    let text = text.trim_start_matches('\u{FEFF}');
    if !text.trim_start().starts_with("#EXTM3U") {
        return Err(Error::Protocol("something that is not a video playlist".into()));
    }
    let join = |u: &str| base.join(u).map_err(|_| bad("an invalid address"));

    let mut audio: HashMap<String, Url> = HashMap::new();
    let mut variants: Vec<(Variant, Option<String>)> = Vec::new();
    let mut stream_info: Option<HashMap<String, String>> = None;
    let (mut pieces, mut init) = (Vec::new(), None);
    let mut key: Option<(Url, Option<[u8; 16]>)> = None;
    let mut sequence = 0u64;
    let mut range: Option<Range<u64>> = None;
    let mut range_end: HashMap<Url, u64> = HashMap::new();

    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(a) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            stream_info = Some(attributes(a));
        } else if let Some(a) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = attributes(a);
            if a.get("TYPE").is_some_and(|t| t == "AUDIO")
                && let (Some(group), Some(uri)) = (a.get("GROUP-ID"), a.get("URI"))
            {
                let url = join(uri)?;
                if a.get("DEFAULT").is_some_and(|d| d == "YES") {
                    audio.insert(group.clone(), url);
                } else {
                    audio.entry(group.clone()).or_insert(url);
                }
            }
        } else if let Some(a) = line.strip_prefix("#EXT-X-KEY:") {
            let a = attributes(a);
            key = match a.get("METHOD").map(String::as_str) {
                None | Some("NONE") => None,
                Some("AES-128") if a.get("KEYFORMAT").is_none_or(|f| f == "identity") => {
                    let url = join(a.get("URI").ok_or_else(|| bad("a key without an address"))?)?;
                    let iv = a.get("IV").map(|iv| parse_iv(iv).ok_or_else(|| bad("a bad key"))).transpose()?;
                    Some((url, iv))
                }
                Some(_) => return Err(Error::Protected),
            };
        } else if let Some(a) = line.strip_prefix("#EXT-X-MAP:") {
            let a = attributes(a);
            let url = join(a.get("URI").ok_or_else(|| bad("a header without an address"))?)?;
            let range = a.get("BYTERANGE").and_then(|r| parse_byte_range(r, 0));
            // An encrypted header always says with which numbers.
            let key = key.as_ref().and_then(|(u, iv)| Some((u.clone(), (*iv)?)));
            init = Some(Piece { url, range, key });
        } else if let Some(n) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            sequence = n.trim().parse().unwrap_or(0);
        } else if let Some(r) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            // Without an offset the range follows the previous one.
            range = Some(parse_byte_range(r, u64::MAX).ok_or_else(|| bad("a bad range"))?);
        } else if !line.starts_with('#') {
            let url = join(line)?;
            if let Some(info) = stream_info.take() {
                let height = info.get("RESOLUTION").and_then(|r| r.split_once('x')?.1.parse().ok());
                let bandwidth = info.get("BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0);
                variants.push((Variant { url, bandwidth, height, audio: None }, info.get("AUDIO").cloned()));
                continue;
            }
            let number = sequence + pieces.len() as u64;
            let key = key.as_ref().map(|(u, iv)| {
                (u.clone(), iv.unwrap_or_else(|| u128::from(number).to_be_bytes()))
            });
            let range = range.take().map(|r| {
                if r.start == u64::MAX {
                    let start = range_end.get(&url).copied().unwrap_or(0);
                    start..start.saturating_add(r.end)
                } else {
                    r
                }
            });
            if let Some(r) = &range {
                range_end.insert(url.clone(), r.end);
            }
            pieces.push(Piece { url, range, key });
        }
    }

    if !variants.is_empty() {
        let mut list: Vec<Variant> = variants
            .into_iter()
            .map(|(v, group)| Variant { audio: group.and_then(|g| audio.get(&g).cloned()), ..v })
            .collect();
        list.sort_by_key(|v| std::cmp::Reverse((v.height.unwrap_or(0), v.bandwidth)));
        return Ok(Playlist::Variants(list));
    }
    if pieces.is_empty() {
        return Err(bad("no content"));
    }
    if !text.contains("#EXT-X-ENDLIST") {
        return Err(Error::Protocol("a live stream, which has no end to download".into()));
    }
    Ok(Playlist::Pieces { init, pieces })
}

/// `1000@500` is bytes 500 to 1500. Without `@`, `start` is returned as is and
/// `end` holds the length.
fn parse_byte_range(text: &str, no_offset: u64) -> Option<Range<u64>> {
    match text.trim().split_once('@') {
        Some((len, start)) => {
            let start: u64 = start.parse().ok()?;
            Some(start..start.checked_add(len.parse().ok()?)?)
        }
        None => Some(no_offset..text.trim().parse().ok()?),
    }
}

fn parse_iv(text: &str) -> Option<[u8; 16]> {
    let hex = text.strip_prefix("0x").or(text.strip_prefix("0X"))?;
    Some(u128::from_str_radix(hex, 16).ok()?.to_be_bytes())
}

/// Splits `A=1,B="x,y"` into pairs.
fn attributes(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut rest = text;
    while let Some((name, after)) = rest.split_once('=') {
        let (value, next) = match after.strip_prefix('"') {
            Some(q) => {
                let (v, n) = q.split_once('"').unwrap_or((q, ""));
                (v, n.trim_start_matches(','))
            }
            None => after.split_once(',').unwrap_or((after, "")),
        };
        map.insert(name.trim().to_string(), value.to_string());
        rest = next;
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        "https://v.example/a/list.m3u8".parse().unwrap()
    }

    #[test]
    fn quality_levels_are_sorted_and_linked_to_sound() {
        let text = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"s\",NAME=\"en, main\",DEFAULT=YES,URI=\"s/en.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=800,RESOLUTION=640x360,AUDIO=\"s\"\nlow.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=5000,RESOLUTION=1920x1080,CODECS=\"avc1,mp4a\"\n/hi.m3u8\n";
        let Playlist::Variants(v) = parse(text, &base()).unwrap() else { panic!() };
        assert_eq!(v[0].height, Some(1080));
        assert_eq!(v[0].url.as_str(), "https://v.example/hi.m3u8");
        assert_eq!(v[1].audio.as_ref().unwrap().as_str(), "https://v.example/a/s/en.m3u8");
    }

    #[test]
    fn pieces_with_keys_and_ranges() {
        let text = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\"\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n\
            #EXTINF:4,\n#EXT-X-BYTERANGE:100@50\nf.mp4\n#EXTINF:4,\n#EXT-X-BYTERANGE:30\nf.mp4\n#EXT-X-ENDLIST\n";
        let Playlist::Pieces { init, pieces } = parse(text, &base()).unwrap() else { panic!() };
        assert!(init.is_some());
        assert_eq!(pieces[0].range, Some(50..150));
        assert_eq!(pieces[1].range, Some(150..180));
        assert_eq!(pieces[1].key.as_ref().unwrap().1[15], 8, "the key follows the piece number");
        assert_eq!(init.unwrap().key, None, "the key came later");

        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=0x05\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\na.m4s\n#EXT-X-ENDLIST\n";
        let Playlist::Pieces { init, .. } = parse(text, &base()).unwrap() else { panic!() };
        assert_eq!(init.unwrap().key.unwrap().1[15], 5);
    }

    #[test]
    fn protected_and_live_streams_are_refused() {
        let drm = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST";
        assert!(matches!(parse(drm, &base()), Err(Error::Protected)));
        assert!(parse("#EXTM3U\n#EXTINF:1,\na.ts\n", &base()).is_err());
        assert!(parse("<html>", &base()).is_err());
    }
}
