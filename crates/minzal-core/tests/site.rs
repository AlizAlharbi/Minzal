//! Videos from sites, with a stand-in for yt-dlp that gives prepared answers.
#![cfg(unix)]

#[path = "../../minzal-engine/tests/common/mod.rs"]
mod common;

use common::{Behavior, Server};
use minzal_core::*;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

const MB: usize = 1024 * 1024;
const PAGE: &str = "https://www.youtube.com/watch?v=abc";

struct Fixture {
    dir: tempfile::TempDir,
    m: Manager,
}

fn open(dir: &Path) -> Manager {
    let m = Manager::open(&dir.join("data")).unwrap();
    let mut s = m.settings();
    s.download_dir = dir.join("files");
    s.proxy_mode = ProxyMode::None;
    m.set_settings(s).unwrap();
    m
}

/// Each question gets the next answer, and the last one stays.
fn fixture(answers: &[Value]) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let tools = dir.path().join("data/tools");
    std::fs::create_dir_all(&tools).unwrap();
    for (i, a) in answers.iter().enumerate() {
        std::fs::write(tools.join(format!("answer{i}")), a.to_string()).unwrap();
    }
    let script = r#"#!/bin/sh
cd "$(dirname "$0")"
n=$(cat count 2>/dev/null || echo 0)
echo $((n + 1)) > count
echo "$@" > "args$n"
while [ ! -f "answer$n" ]; do n=$((n - 1)); done
case "$(cat "answer$n")" in
  '"'*) sed 's/"//g' "answer$n" >&2; exit 1;;
esac
cat "answer$n"
"#;
    for (name, text) in [("yt-dlp", script), ("deno", ""), ("yt-dlp.sha256", "")] {
        std::fs::write(tools.join(name), text).unwrap();
        std::fs::set_permissions(tools.join(name), PermissionsExt::from_mode(0o755)).unwrap();
    }
    let m = open(dir.path());
    Fixture { dir, m }
}

impl Fixture {
    fn file(&self, path: &str) -> PathBuf {
        self.dir.path().join("files").join(path)
    }

    fn asked(&self) -> usize {
        let count = std::fs::read_to_string(self.dir.path().join("data/tools/count"));
        count.map_or(0, |t| t.trim().parse().unwrap())
    }

    fn args(&self, n: usize) -> String {
        std::fs::read_to_string(self.dir.path().join(format!("data/tools/args{n}"))).unwrap()
    }
}

fn video(server: &Server) -> Value {
    json!({"id": "abc", "title": "A film", "formats": [{
        "format_id": "22", "url": server.url, "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a",
        "width": 1280, "height": 720, "downloader_options": {"http_chunk_size": MB}}]})
}

fn new(url: &str) -> NewDownload {
    NewDownload { url: url.into(), ..Default::default() }
}

async fn wait(m: &Manager, id: Id, what: &str, mut ready: impl FnMut(&View) -> bool) -> View {
    for _ in 0..600 {
        let v = m.get(id).unwrap();
        if ready(&v) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting: {what}. {:#?}", m.get(id));
}

async fn finished(m: &Manager, id: Id) -> View {
    let v = wait(m, id, "the end", |v| matches!(v.download.status, Status::Done | Status::Failed)).await;
    assert_eq!(v.download.error, None);
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn the_video_behind_a_page_is_saved_under_its_title() {
    let server = Server::start(5 * MB, Behavior::default()).await;
    let f = fixture(&[video(&server)]);
    let Ok(Found::Site(page)) = f.m.probe(&new(PAGE), &Default::default()).await else { panic!("not a page") };
    assert_eq!((page.title.as_str(), page.heights()), ("A film", vec![720]));
    let id = f.m.add(&new(PAGE)).unwrap();
    // It may be saved already, and then it has an ending.
    assert!(f.m.get(id).unwrap().download.title().starts_with("A film"));
    let v = finished(&f.m, id).await;
    assert_eq!((v.download.name.as_str(), v.download.category.as_str()), ("A film.mp4", "Video"));
    assert!(std::fs::read(f.file("Video/A film.mp4")).unwrap() == server.data);
    assert_eq!(std::fs::read_dir(f.file("Video")).unwrap().count(), 1, "no temporary files remain");
    assert_eq!(f.asked(), 1, "what was just looked up is used");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_address_is_replaced_on_the_way() {
    let slow = || Behavior { rate: MB as u64, ..Default::default() };
    let server = Server::start(24 * MB, slow()).await;
    let other = Server::with_data(server.data.clone(), Behavior::default()).await;
    let gone = Server::start(1, Behavior { cookie: Some("never"), ..Default::default() }).await;
    let f = fixture(&[video(&server), video(&other)]);
    let id = f.m.add(&new(PAGE)).unwrap();
    wait(&f.m, id, "some data", |v| v.done() > 6 * MB as u64).await;
    *server.behavior.redirect_to.lock() = Some(gone.url.to_string());
    finished(&f.m, id).await;
    assert!(std::fs::read(f.file("Video/A film.mp4")).unwrap() == server.data);
    assert_eq!(f.asked(), 2);
    let again = other.sent.load(SeqCst);
    assert!(again < 20 * MB as u64, "{again} bytes were downloaded twice");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_video_continues_after_a_restart() {
    let server = Server::start(16 * MB, Behavior { rate: MB as u64, ..Default::default() }).await;
    let f = fixture(&[video(&server)]);
    let id = f.m.add(&new(PAGE)).unwrap();
    wait(&f.m, id, "some data", |v| v.done() > 5 * MB as u64).await;
    f.m.shutdown().await;
    let dir = f.dir;
    drop(f.m);
    let m = open(dir.path());
    let before = m.get(id).unwrap().done();
    assert!(before > 4 * MB as u64, "only {before} bytes were kept");
    finished(&m, id).await;
    assert!(std::fs::read(dir.path().join("files/Video/A film.mp4")).unwrap() == server.data);
    let sent = server.sent.load(SeqCst);
    assert!(sent < 20 * MB as u64, "{sent} bytes were sent for 16 MB");
}

#[tokio::test(flavor = "multi_thread")]
async fn cookies_are_only_used_when_the_site_insists() {
    let server = Server::start(MB, Behavior::default()).await;
    let f = fixture(&[json!("ERROR: [Instagram] abc: login required"), video(&server)]);
    let from_browser = NewDownload { headers: vec![("Cookie".into(), "session=1".into())], ..new("https://www.instagram.com/p/abc/") };
    finished(&f.m, f.m.add(&from_browser).unwrap()).await;
    assert!(!f.args(0).contains("--cookies"));
    assert!(f.args(1).contains("--cookies"));
    let left = std::fs::read_dir(f.dir.path().join("data/tools")).unwrap();
    assert!(!left.flatten().any(|e| e.file_name().to_string_lossy().starts_with("session")), "the cookies were left on disk");
}

#[tokio::test(flavor = "multi_thread")]
async fn problems_of_the_site_are_shown() {
    let f = fixture(&[json!("ERROR: [youtube] abc: Video unavailable")]);
    let id = f.m.add(&new(PAGE)).unwrap();
    let v = wait(&f.m, id, "a failure", |v| v.download.status == Status::Failed).await;
    assert_eq!(v.download.error.as_deref(), Some("Video unavailable"));
}

/// Needs ffmpeg, both to make the files and to join them.
#[tokio::test(flavor = "multi_thread")]
async fn picture_and_sound_are_joined() {
    let made = tempfile::tempdir().unwrap();
    let make = |args: &str, name: &str| {
        let mut c = std::process::Command::new("ffmpeg");
        c.args(["-v", "error"]).args(args.split(' ')).arg(made.path().join(name));
        c.status().is_ok_and(|s| s.success())
    };
    if !make("-f lavfi -i testsrc=d=2:s=320x240 -c:v mpeg4", "v.mp4") || !make("-f lavfi -i sine=d=2 -c:a aac", "a.m4a") {
        eprintln!("skipped: no ffmpeg");
        return;
    }
    let picture = Server::with_data(std::fs::read(made.path().join("v.mp4")).unwrap(), Behavior::default()).await;
    let sound = Server::with_data(std::fs::read(made.path().join("a.m4a")).unwrap(), Behavior::default()).await;
    let f = fixture(&[json!({"id": "abc", "title": "Both", "formats": [
        {"format_id": "a", "url": sound.url, "protocol": "https", "ext": "m4a", "vcodec": "none", "acodec": "mp4a"},
        {"format_id": "v", "url": picture.url, "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 240},
    ]})]);
    let id = f.m.add(&new(PAGE)).unwrap();
    finished(&f.m, id).await;
    let out = std::process::Command::new("ffmpeg").arg("-i").arg(f.file("Video/Both.mp4")).output().unwrap();
    let about = String::from_utf8_lossy(&out.stderr);
    assert!(about.contains("Video:") && about.contains("Audio:"), "{about}");
    let id = f.m.add(&NewDownload { sound_only: true, ..new(PAGE) }).unwrap();
    assert_eq!(finished(&f.m, id).await.download.name, "Both.m4a");
    assert!(std::fs::read(f.file("Music/Both.m4a")).unwrap() == sound.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn subtitles_are_saved_next_to_the_video() {
    let server = Server::start(MB, Behavior::default()).await;
    let words = Server::with_data(b"1\n00:00:01,000 --> 00:00:02,000\n\xd9\x85".to_vec(), Behavior::default()).await;
    let mut page = video(&server);
    page["automatic_captions"] = json!({"ar": [{"ext": "srt", "url": words.url, "name": "Arabic"}]});
    let f = fixture(&[page.clone()]);
    finished(&f.m, f.m.add(&NewDownload { subtitles: Some("ar".into()), ..new(PAGE) }).unwrap()).await;
    assert_eq!(std::fs::read(f.file("Video/A film.ar.srt")).unwrap(), words.data);
    assert!(f.file("Video/A film.mp4").exists());

    // Without them the video is still worth having.
    let f = fixture(&[page]);
    let id = f.m.add(&NewDownload { subtitles: Some("fr".into()), ..new(PAGE) }).unwrap();
    let v = wait(&f.m, id, "the end", |v| v.download.status == Status::Done).await;
    assert!(v.download.error.unwrap().contains("subtitles"));
    assert!(f.file("Video/A film.mp4").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_line_is_waited_for() {
    let server = Server::start(MB, Behavior::default()).await;
    let lost = json!("ERROR: [youtube] abc: Unable to download API page: [Errno 11001] getaddrinfo failed (caused by TransportError)");
    let f = fixture(&[lost, video(&server)]);
    let id = f.m.add(&new(PAGE)).unwrap();
    let v = wait(&f.m, id, "a rest", |v| v.download.error.is_some()).await;
    assert_eq!(v.download.status, Status::Queued);
    assert!(v.download.error.unwrap().contains("Trying again"));
    wait(&f.m, id, "the end", |v| v.download.status == Status::Done).await;
    assert!(std::fs::read(f.file("Video/A film.mp4")).unwrap() == server.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_video_in_pieces_has_subtitles_too() {
    let piece = Server::start(MB, Behavior::default()).await;
    let list = format!("#EXTM3U\n#EXTINF:4,\n{}\n#EXTINF:4,\n{}\n#EXT-X-ENDLIST\n", piece.url, piece.url);
    let list = Server::with_data(list.into_bytes(), Behavior::default()).await;
    let words = Server::with_data(b"1\n00:00:01,000 --> 00:00:02,000\nHi".to_vec(), Behavior::default()).await;
    let page = json!({"id": "abc", "title": "Pieces", "formats": [{
        "format_id": "h", "url": list.url, "manifest_url": list.url, "protocol": "m3u8_native", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a",
        "height": 720}], "subtitles": {"en": [{"ext": "srt", "url": words.url, "name": "English"}]}});
    let f = fixture(&[page]);
    let id = f.m.add(&NewDownload { subtitles: Some("en".into()), ..new(PAGE) }).unwrap();
    let v = finished(&f.m, id).await;
    assert_eq!(std::fs::read(f.file("Video/Pieces.en.srt")).unwrap(), words.data);
    let size = std::fs::metadata(v.download.path()).unwrap().len();
    assert!(size > 0, "{}", v.download.name);
    assert_eq!(std::fs::read_dir(f.file("Video")).unwrap().count(), 2, "no temporary files remain");
}
