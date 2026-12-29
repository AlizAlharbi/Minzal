//! Torrents against a small world of our own: a tracker and several people.

#[path = "../../minzal-engine/tests/common/mod.rs"]
mod common;

use common::{Behavior, Server};
use minzal_core::torrent::Torrent;
use minzal_core::*;
use librqbit::limits::LimitsConfig;
use librqbit::{AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const MB: usize = 1024 * 1024;

/// Answers every question with the same list of people.
async fn tracker(peers: Arc<std::sync::Mutex<Vec<SocketAddr>>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let mut buf = [0; 4096];
            let _ = s.read(&mut buf).await;
            let mut body = b"d8:intervali2e5:peers".to_vec();
            let list = peers.lock().unwrap().clone();
            body.extend(format!("{}:", list.len() * 6).bytes());
            for p in list {
                let SocketAddr::V4(p) = p else { continue };
                body.extend(p.ip().octets());
                body.extend(p.port().to_be_bytes());
            }
            body.push(b'e');
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(&body).await;
        }
    });
    format!("http://{address}/announce")
}

fn noise(len: usize, mut seed: u64) -> Vec<u8> {
    let next = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as u8
    };
    std::iter::repeat_with(next).take(len).collect()
}

struct World {
    dir: tempfile::TempDir,
    torrent: Vec<u8>,
    peers: Arc<std::sync::Mutex<Vec<SocketAddr>>>,
    _people: Vec<Arc<Session>>,
}

/// `people` share these files, each at `rate` bytes per second.
async fn world(files: &[(&str, usize)], people: usize, rate: u32) -> World {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("origin").join("Show");
    for (i, (name, len)) in files.iter().enumerate() {
        let path = source.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, noise(*len, i as u64 + 1)).unwrap();
    }
    let peers = Arc::default();
    let tracker = tracker(Arc::clone(&peers)).await;
    let options = CreateTorrentOptions {
        piece_length: Some(256 * 1024),
        trackers: vec![tracker],
        ..Default::default()
    };
    let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
    let made = librqbit::create_torrent(&source, options, &spawner).await.unwrap();
    let torrent = made.as_bytes().unwrap().to_vec();
    let mut w = World { dir, torrent, peers, _people: Vec::new() };
    for _ in 0..people {
        let session = person(&w, &source, rate).await;
        w._people.push(session);
    }
    w
}

/// Someone who has all files already and shares them.
async fn person(w: &World, source: &Path, rate: u32) -> Arc<Session> {
    let options = SessionOptions {
        dht: None,
        disable_local_service_discovery: true,
        disable_trackers: true,
        listen: Some(ListenerOptions { listen_addr: (Ipv4Addr::LOCALHOST, 0).into(), ipv4_only: true, ..Default::default() }),
        ipv4_only: true,
        ratelimits: LimitsConfig { upload_bps: rate.try_into().ok(), download_bps: None },
        ..Default::default()
    };
    let session = Session::new_with_opts(source.into(), options).await.unwrap();
    let add = AddTorrentOptions {
        overwrite: true,
        output_folder: Some(source.to_str().unwrap().into()),
        ..Default::default()
    };
    let added = session.add_torrent(AddTorrent::from_bytes(w.torrent.clone()), Some(add)).await.unwrap();
    added.into_handle().unwrap().wait_until_completed().await.unwrap();
    w.peers.lock().unwrap().push(session.listen_addr().unwrap());
    session
}

impl World {
    fn open(&self) -> Manager {
        let m = Manager::open(&self.dir.path().join("data")).unwrap();
        let mut s = m.settings();
        s.download_dir = self.dir.path().join("files");
        s.proxy_mode = ProxyMode::None;
        s.torrents = Torrents { port: 0, open_port: false, discover: false, ..s.torrents };
        m.set_settings(s).unwrap();
        m
    }

    fn file(&self, path: &str) -> PathBuf {
        self.dir.path().join("files").join(path)
    }

    fn file_added(&self) -> NewDownload {
        NewDownload { torrent: self.torrent.clone(), ..Default::default() }
    }

    fn magnet(&self) -> String {
        Torrent::parse(self.torrent.clone()).unwrap().magnet()
    }
}

async fn wait(m: &Manager, what: &str, mut ready: impl FnMut(&Manager) -> bool) {
    for _ in 0..600 {
        if ready(m) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting: {what}. {:#?}", m.list());
}

fn status(m: &Manager, id: Id) -> Status {
    m.get(id).unwrap().download.status
}

/// Every file under a folder, with `/` between the parts.
fn tree(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(d).unwrap().map(|e| e.unwrap().path()) {
            if e.is_dir() {
                todo.push(e);
            } else {
                found.push(e.strip_prefix(dir).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    found.sort();
    found
}

const SHOW: &[(&str, usize)] = &[("one.mkv", 5 * MB + 123), ("sub/two.srt", 40_000), ("three.mkv", 3 * MB + 77)];

#[tokio::test(flavor = "multi_thread")]
async fn a_magnet_link_from_several_people() {
    let w = world(SHOW, 3, 0).await;
    let m = w.open();
    let id = m.add(&NewDownload { url: w.magnet(), ..Default::default() }).unwrap();
    assert!(m.add(&w.file_added()).is_err(), "the same torrent twice");
    wait(&m, "done", |m| status(m, id) == Status::Done).await;
    // The folder follows its largest file.
    assert_eq!(tree(&w.file("Video/Show")), ["one.mkv", "sub/two.srt", "three.mkv"]);
    for (i, (name, len)) in SHOW.iter().enumerate() {
        assert!(std::fs::read(w.file("Video/Show").join(name)).unwrap() == noise(*len, i as u64 + 1), "{name}");
    }
    let v = m.get(id).unwrap();
    assert_eq!(v.download.size, Some(SHOW.iter().map(|f| f.1 as u64).sum()));
    assert!(!v.is_sharing(), "sharing is off unless asked for");
    m.remove(&[id], true).await.unwrap();
    assert!(!w.file("Video/Show").exists());
    let left = tree(&w.dir.path().join("data/torrents"));
    assert!(!left.iter().any(|f| !f.contains("session")), "{left:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_chosen_files_are_saved() {
    let w = world(SHOW, 1, 0).await;
    let m = w.open();
    // The user's own folder of the same name stays as it is.
    std::fs::create_dir_all(w.file("Video/Show")).unwrap();
    let Found::Torrent(t) = m.probe(&w.file_added(), &CancellationToken::new()).await.unwrap() else { panic!() };
    let two = t.files.iter().position(|f| f.path.ends_with("two.srt")).unwrap();
    let three = t.files.iter().position(|f| f.path.ends_with("three.mkv")).unwrap();
    assert!(m.add(&NewDownload { only_files: Some(vec![]), ..w.file_added() }).is_err());
    let id = m.add(&NewDownload { only_files: Some(vec![two, three]), ..w.file_added() }).unwrap();
    wait(&m, "done", |m| status(m, id) == Status::Done).await;
    assert_eq!(tree(&w.file("Video/Show")), [""; 0]);
    let folder = w.file("Video/Show (1)");
    assert_eq!(tree(&folder), ["sub/two.srt", "three.mkv"]);
    let i = SHOW.iter().position(|f| f.0 == "three.mkv").unwrap();
    assert!(std::fs::read(folder.join("three.mkv")).unwrap() == noise(SHOW[i].1, i as u64 + 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn pausing_and_restarting_the_app_keeps_the_progress() {
    let w = world(&[("big.iso", 24 * MB)], 2, 3_000_000).await;
    let m = w.open();
    let id = m.add(&w.file_added()).unwrap();
    let megabytes = |m: &Manager| m.get(id).unwrap().done() / MB as u64;
    wait(&m, "some progress", |m| megabytes(m) >= 6).await;
    assert!(!m.get(id).unwrap().segments_done.is_empty());
    assert_eq!(tree(&w.file("Programs/Show")), ["big.iso.minzal-part"]);
    m.pause(&[id]).unwrap();
    wait(&m, "stopped", |m| m.get(id).unwrap().live.is_none()).await;
    let paused_at = megabytes(&m);
    assert!(paused_at >= 6);
    m.start(&[id]).unwrap();
    wait(&m, "more", |m| megabytes(m) >= paused_at + 4).await;
    m.shutdown().await;
    let stopped_at = megabytes(&m);

    let again = w.open();
    assert!(megabytes(&again) >= stopped_at - 1);
    let mut received = 0;
    wait(&again, "done", |m| {
        received = m.get(id).unwrap().live.map_or(received, |l| l.received);
        status(m, id) == Status::Done
    })
    .await;
    assert!(std::fs::read(w.file("Programs/Show/big.iso")).unwrap() == noise(24 * MB, 1));
    assert!(received < 16 * MB as u64, "{received} bytes came again after {stopped_at} MB were there");
}

#[tokio::test(flavor = "multi_thread")]
async fn damage_while_paused_is_found() {
    let w = world(&[("big.iso", 12 * MB)], 1, 4_000_000).await;
    let m = w.open();
    let id = m.add(&w.file_added()).unwrap();
    wait(&m, "some progress", |m| m.get(id).unwrap().done() >= 4 * MB as u64).await;
    m.pause(&[id]).unwrap();
    wait(&m, "stopped", |m| m.get(id).unwrap().live.is_none()).await;
    let part = w.file("Programs/Show/big.iso.minzal-part");
    let mut data = std::fs::read(&part).unwrap();
    data[..12 * MB].fill(0);
    std::fs::write(&part, data).unwrap();
    m.start(&[id]).unwrap();
    wait(&m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(w.file("Programs/Show/big.iso")).unwrap() == noise(12 * MB, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_apply_and_can_change() {
    let w = world(&[("big.iso", 12 * MB)], 2, 0).await;
    let m = w.open();
    let id = m.add(&NewDownload { speed_limit: 500_000, ..w.file_added() }).unwrap();
    wait(&m, "a start", |m| m.get(id).unwrap().done() > 0).await;
    let start = m.get(id).unwrap().done();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let moved = m.get(id).unwrap().done() - start;
    assert!((500_000..3_000_000).contains(&moved), "{moved} bytes in 3 s");
    m.set_speed_limit(id, 0).unwrap();
    let began = std::time::Instant::now();
    wait(&m, "done", |m| status(m, id) == Status::Done).await;
    assert!(began.elapsed() < Duration::from_secs(10));
    assert!(std::fs::read(w.file("Programs/Show/big.iso")).unwrap() == noise(12 * MB, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn sharing_ends_when_enough_was_given() {
    let w = world(&[("a.iso", 4 * MB)], 1, 0).await;
    let m = w.open();
    let mut s = m.settings();
    s.torrents.share_ratio = 0.5;
    s.torrents.port = 47_653;
    s.torrents.upload_limit = 0;
    m.set_settings(s).unwrap();
    let id = m.add(&w.file_added()).unwrap();
    wait(&m, "sharing", |m| m.get(id).unwrap().is_sharing()).await;

    // Someone new comes along who can only get it from us.
    let me = SocketAddr::from((Ipv4Addr::LOCALHOST, 47_653));
    let options = SessionOptions {
        dht: None,
        disable_local_service_discovery: true,
        disable_trackers: true,
        ..Default::default()
    };
    let target = w.dir.path().join("other");
    let other = Session::new_with_opts(target.clone(), options).await.unwrap();
    let add = AddTorrentOptions { initial_peers: Some(vec![me]), ..Default::default() };
    let handle = other.add_torrent(AddTorrent::from_bytes(w.torrent.clone()), Some(add)).await.unwrap();
    let handle = handle.into_handle().unwrap();
    wait(&m, "enough", |m| m.get(id).unwrap().download.torrent.unwrap().sharing == Sharing::Off).await;
    let sent = m.get(id).unwrap().sent();
    assert!(sent >= 2 * MB as u64, "{sent}");

    m.set_sharing(&[id], true).unwrap();
    tokio::time::timeout(Duration::from_secs(30), handle.wait_until_completed()).await.unwrap().unwrap();
    // The other one may have had everything already, before this even started.
    wait(&m, "sharing again", |m| m.get(id).unwrap().is_sharing()).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(m.get(id).unwrap().is_sharing(), "switched on by hand, it does not end by itself");
    m.pause(&[id]).unwrap();
    wait(&m, "stopped", |m| !m.get(id).unwrap().is_sharing()).await;
    let name = tree(&target);
    assert!(std::fs::read(target.join(&name[0])).unwrap() == noise(4 * MB, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_file_on_a_web_site() {
    let w = world(&[("a.iso", MB)], 1, 0).await;
    let server = Server::with_data(w.torrent.clone(), Behavior::default()).await;
    let url = server.url.as_str().replace("file.bin", "show.torrent");
    let m = w.open();
    let new = NewDownload { url, ..Default::default() };
    assert!(matches!(m.probe(&new, &CancellationToken::new()).await.unwrap(), Found::Torrent(_)));
    let id = m.add(&new).unwrap();
    wait(&m, "done", |m| status(m, id) == Status::Done).await;
    assert_eq!(tree(&w.file("Programs")), ["Show/a.iso"]);
    assert_eq!(m.get(id).unwrap().download.kind, Kind::Torrent);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_web_proxy_is_never_bypassed() {
    let w = world(&[("a.iso", MB)], 1, 0).await;
    let m = w.open();
    let mut s = m.settings();
    s.proxy_mode = ProxyMode::Custom;
    s.proxy_url = "http://127.0.0.1:1".into();
    m.set_settings(s).unwrap();
    assert!(m.add(&w.file_added()).unwrap_err().to_string().contains("socks5"));
}
