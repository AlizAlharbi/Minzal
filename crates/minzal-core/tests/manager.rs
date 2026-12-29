#[path = "../../minzal-engine/tests/common/mod.rs"]
mod common;

use common::{Behavior, Server};
use minzal_core::ipc::{Client, Request};
use minzal_core::*;
use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

const MB: usize = 1024 * 1024;

struct Fixture {
    dir: tempfile::TempDir,
    m: Manager,
}

fn open(dir: &std::path::Path) -> Manager {
    let m = Manager::open(&dir.join("data")).unwrap();
    let mut s = m.settings();
    s.download_dir = dir.join("files");
    s.proxy_mode = ProxyMode::None;
    m.set_settings(s).unwrap();
    m
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let m = open(dir.path());
    Fixture { dir, m }
}

fn new(server: &Server, name: &str) -> NewDownload {
    NewDownload { url: server.url.as_str().replace("file.bin", name), ..Default::default() }
}

async fn wait(m: &Manager, what: &str, mut ready: impl FnMut(&Manager) -> bool) {
    for _ in 0..600 {
        if ready(m) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting: {what}. {:#?}", m.list().iter().map(|v| (&v.download.status, &v.download.error)).collect::<Vec<_>>());
}

fn status(m: &Manager, id: Id) -> Status {
    m.get(id).unwrap().download.status
}

impl Fixture {
    fn file(&self, path: &str) -> PathBuf {
        self.dir.path().join("files").join(path)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_are_sorted_and_never_overwritten() {
    let server = Server::start(3 * MB, Behavior::default()).await;
    let f = fixture();
    let a = f.m.add(&new(&server, "thing.zip")).unwrap();
    let b = f.m.add(&new(&server, "thing.zip")).unwrap();
    wait(&f.m, "both done", |m| status(m, a) == Status::Done && status(m, b) == Status::Done).await;
    for name in ["Compressed/thing.zip", "Compressed/thing (1).zip"] {
        assert!(std::fs::read(f.file(name)).unwrap() == server.data, "{name}");
    }
    let left = std::fs::read_dir(f.file("Compressed")).unwrap().count();
    assert_eq!(left, 2, "no temporary files remain");
}

#[tokio::test(flavor = "multi_thread")]
async fn progress_survives_a_restart_of_the_app() {
    let server = Server::start(40 * MB, Behavior { rate: 1_000_000, ..Default::default() }).await;
    let f = fixture();
    let id = f.m.add(&new(&server, "big.iso")).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > 8 * MB as u64).await;
    f.m.shutdown().await;
    let sent = server.sent.load(SeqCst);

    let again = open(f.dir.path());
    assert!(again.get(id).unwrap().done() > 6 * MB as u64, "progress was forgotten");
    wait(&again, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(f.file("Programs/big.iso")).unwrap() == server.data);
    assert!(server.sent.load(SeqCst) - sent < 36 * MB as u64, "it started from zero");
}

#[tokio::test(flavor = "multi_thread")]
async fn queues_limit_how_much_runs_and_report_when_empty() {
    let server = Server::start(4 * MB, Behavior { rate: 3_000_000, ..Default::default() }).await;
    let f = fixture();
    let mut q = f.m.queues().remove(0);
    q.max_active = 1;
    q.after = AfterQueue::Sleep;
    f.m.save_queue(q.clone()).unwrap();
    let mut events = f.m.subscribe();
    let ids: Vec<Id> = (0..3).map(|i| f.m.add(&new(&server, &format!("{i}.zip"))).unwrap()).collect();
    let mut most = 0;
    wait(&f.m, "all done", |m| {
        most = most.max(m.list().iter().filter(|v| v.live.is_some()).count());
        ids.iter().all(|i| status(m, *i) == Status::Done)
    })
    .await;
    assert_eq!(most, 1);
    let mut reports = 0;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    while let Ok(e) = events.try_recv() {
        reports += usize::from(matches!(e, Event::QueueFinished(id, AfterQueue::Sleep) if id == q.id));
    }
    assert_eq!(reports, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_queue_waits_but_a_forced_start_does_not() {
    let server = Server::start(MB, Behavior::default()).await;
    let f = fixture();
    let q = f.m.queues()[0].id;
    f.m.set_queue_running(q, false).unwrap();
    let id = f.m.add(&new(&server, "a.zip")).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(status(&f.m, id), Status::Queued);
    f.m.start(&[id]).unwrap();
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rapid_pause_and_start_clicks_end_well() {
    let server = Server::start(20 * MB, Behavior { rate: 1_500_000, ..Default::default() }).await;
    let f = fixture();
    let id = f.m.add(&new(&server, "a.zip")).unwrap();
    for i in 0..30u64 {
        f.m.pause(&[id]).unwrap();
        tokio::time::sleep(Duration::from_millis(i * 7 % 40)).await;
        f.m.start(&[id]).unwrap();
        tokio::time::sleep(Duration::from_millis(i * 13 % 60)).await;
    }
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(f.file("Compressed/a.zip")).unwrap() == server.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_link_can_be_replaced() {
    let server = Server::start(20 * MB, Behavior { rate: 1_000_000, ..Default::default() }).await;
    let gone = Server::start(MB, Behavior { cookie: Some("never"), ..Default::default() }).await;
    let f = fixture();
    let id = f.m.add(&new(&server, "a.zip")).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > 4 * MB as u64).await;
    f.m.pause(&[id]).unwrap();
    wait(&f.m, "stopped", |m| m.get(id).unwrap().live.is_none()).await;
    f.m.set_link(id, gone.url.as_str()).unwrap();
    f.m.start(&[id]).unwrap();
    wait(&f.m, "failure", |m| status(m, id) == Status::Failed).await;
    assert!(f.m.get(id).unwrap().done() > 3 * MB as u64, "a failure must not lose progress");
    f.m.set_link(id, server.url.as_str()).unwrap();
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(f.file("Compressed/a.zip")).unwrap() == server.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_cleans_up() {
    let server = Server::start(20 * MB, Behavior { rate: 500_000, ..Default::default() }).await;
    let f = fixture();
    let id = f.m.add(&new(&server, "a.zip")).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > MB as u64).await;
    f.m.remove(&[id], false).await.unwrap();
    assert!(f.m.list().is_empty());
    assert_eq!(std::fs::read_dir(f.file("Compressed")).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_checksum_is_reported() {
    let server = Server::start(MB, Behavior::default()).await;
    let f = fixture();
    let id = f.m.add(&NewDownload { checksum: Some("0".repeat(64)), ..new(&server, "a.zip") }).unwrap();
    wait(&f.m, "failure", |m| status(m, id) == Status::Failed).await;
    assert!(!f.file("Compressed/a.zip").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_quota_stops_downloads() {
    let server = Server::start(30 * MB, Behavior { rate: 1_000_000, ..Default::default() }).await;
    let f = fixture();
    let mut s = f.m.settings();
    s.quota = Some(Quota { megabytes: 5, hours: 1 });
    f.m.set_settings(s).unwrap();
    let id = f.m.add(&new(&server, "a.zip")).unwrap();
    wait(&f.m, "the quota", |m| m.get(id).unwrap().done() > 5 * MB as u64 && m.get(id).unwrap().live.is_none()).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(status(&f.m, id), Status::Queued);
    assert!(f.m.get(id).unwrap().live.is_none());
    let why = f.m.get(id).unwrap().held_by.unwrap();
    assert!(why.starts_with("Your data limit is used up. Continues at ") || why.starts_with("Your data limit is used up. Continues on "), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_browser_and_terminal_can_talk_to_the_app() {
    let server = Server::start(MB, Behavior { cookie: Some("sid=1"), ..Default::default() }).await;
    let f = fixture();
    let data = f.dir.path().join("data");
    ipc::serve(f.m.clone(), &data).unwrap();
    let mut c = Client::connect(&data).await.unwrap();
    let mut item = new(&server, "a.zip");
    item.headers = vec![("Cookie".into(), "sid=1".into())];
    let r = c.call(&Request::Add { items: vec![item], confirm: true }).await.unwrap();
    assert!(r.ok && r.ids.len() == 1, "with no window to ask, it is added at once");
    wait(&f.m, "done", |m| status(m, r.ids[0]) == Status::Done).await;
    let r = c.call(&Request::List).await.unwrap();
    assert_eq!(r.list[0].title, "a.zip");
    let r = c.call(&Request::Add { items: vec![NewDownload { url: "file:///etc/passwd".into(), ..Default::default() }], confirm: false }).await.unwrap();
    assert!(!r.ok);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_page_is_not_saved_as_the_file() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/setup.zip", l.local_addr().unwrap());
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut s, _)) = l.accept().await {
            let _ = s.read(&mut [0; 2048]).await;
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 6\r\n\r\n<html>").await;
        }
    });
    let f = fixture();
    let id = f.m.add(&NewDownload { url, ..Default::default() }).unwrap();
    wait(&f.m, "failure", |m| status(m, id) == Status::Failed).await;
    assert!(f.m.get(id).unwrap().download.error.unwrap().contains("sign in"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_starts_before_the_user_has_answered() {
    let server = Server::start(6 * MB, Behavior::default()).await;
    let f = fixture();
    let mut events = f.m.subscribe();
    let id = f.m.start_early(&new(&server, "thing.zip")).unwrap();
    wait(&f.m, "everything there", |m| m.get(id).unwrap().done() == 6 * MB as u64).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(f.m.list().is_empty(), "it is not in the list before the answer");
    assert!(!f.file("Compressed/thing.zip").exists(), "it has no name before the answer");

    let answer = NewDownload { name: Some("other.zip".into()), start: Start::Now, ..new(&server, "thing.zip") };
    f.m.decide(id, &answer).await.unwrap();
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(f.file("Compressed/other.zip")).unwrap() == server.data);
    let finished = std::iter::from_fn(|| events.try_recv().ok()).filter(|e| matches!(e, Event::Finished(_))).count();
    assert_eq!(finished, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_downloaded_early_moves_to_the_chosen_folder() {
    moves_to(tempfile::tempdir().unwrap()).await;
}

/// Memory looks like another drive.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn what_was_downloaded_early_moves_to_another_drive() {
    moves_to(tempfile::tempdir_in("/dev/shm").unwrap()).await;
}

async fn moves_to(elsewhere: tempfile::TempDir) {
    let server = Server::start(20 * MB, Behavior { rate: 1_000_000, ..Default::default() }).await;
    let f = fixture();
    let id = f.m.start_early(&new(&server, "thing.zip")).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > 6 * MB as u64).await;
    let answer = NewDownload { dir: Some(elsewhere.path().into()), start: Start::Now, ..new(&server, "thing.zip") };
    f.m.decide(id, &answer).await.unwrap();
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(elsewhere.path().join("thing.zip")).unwrap() == server.data);
    assert_eq!(std::fs::read_dir(f.file("Compressed")).unwrap().count(), 0, "nothing stays behind");
    assert!(server.sent.load(SeqCst) < 24 * MB as u64, "it started from zero");
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_remains_of_a_download_the_user_did_not_want() {
    let server = Server::start(20 * MB, Behavior { rate: 1_000_000, ..Default::default() }).await;
    let f = fixture();
    let id = f.m.start_early(&new(&server, "thing.zip")).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > MB as u64).await;
    f.m.discard(id).await.unwrap();
    assert!(f.m.get(id).is_none());
    assert_eq!(std::fs::read_dir(f.file("Compressed")).unwrap().count(), 0);

    // Closing the app is a no as well.
    let id = f.m.start_early(&new(&server, "thing.zip")).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > MB as u64).await;
    f.m.shutdown().await;
    assert!(open(f.dir.path()).list().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_early_download_can_still_go_to_a_queue() {
    let server = Server::start(20 * MB, Behavior { rate: 1_000_000, ..Default::default() }).await;
    let f = fixture();
    let q = f.m.queues()[0].id;
    f.m.set_queue_running(q, false).unwrap();
    let id = f.m.start_early(&new(&server, "thing.zip")).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > MB as u64).await;
    f.m.decide(id, &NewDownload { start: Start::Queue, ..new(&server, "thing.zip") }).await.unwrap();
    wait(&f.m, "waiting", |m| status(m, id) == Status::Queued && m.get(id).unwrap().live.is_none()).await;
    f.m.set_queue_running(q, true).unwrap();
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(f.file("Compressed/thing.zip")).unwrap() == server.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_complete_early_download_moves_without_starting_over() {
    let server = Server::start(3 * MB, Behavior { rate: 10_000_000, ..Default::default() }).await;
    let f = fixture();
    let id = f.m.start_early(&new(&server, "thing.zip")).unwrap();
    wait(&f.m, "everything there", |m| m.get(id).unwrap().done() == 3 * MB as u64).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let elsewhere = f.dir.path().join("elsewhere");
    let answer = NewDownload { dir: Some(elsewhere.clone()), start: Start::Now, ..new(&server, "thing.zip") };
    f.m.decide(id, &answer).await.unwrap();
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(elsewhere.join("thing.zip")).unwrap() == server.data);
    assert!(server.sent.load(SeqCst) < 4 * MB as u64, "it started from zero");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_file_is_recognised_while_it_exists() {
    let server = Server::start(3 * MB, Behavior::default()).await;
    let f = fixture();
    let item = new(&server, "thing.zip");
    let id = f.m.add(&item).unwrap();
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    let found = |url: &str, name: &str, size| f.m.find_same(url, name, size).map(|v| v.download.id);
    assert_eq!(found(&item.url, "", None), Some(id));
    assert_eq!(found("http://elsewhere.example/x", "thing.zip", Some(3 * MB as u64)), Some(id));
    assert_eq!(found("http://elsewhere.example/x", "thing.zip", Some(5)), None);
    std::fs::remove_file(f.file("Compressed/thing.zip")).unwrap();
    assert_eq!(found(&item.url, "", None), None, "the file is gone");
}

/// An archive of three files that hardly get smaller.
fn archive() -> (Vec<u8>, Vec<Vec<u8>>) {
    use std::io::Write;
    let files: Vec<Vec<u8>> = (1..4).map(|i| common::pattern(i * 3 * MB + i)).collect();
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, data) in ["course/one.mp4", "course/two.mp4", "course/more/ثلاثة.pdf"].iter().zip(&files) {
        zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    (zip.finish().unwrap().into_inner(), files)
}

#[tokio::test(flavor = "multi_thread")]
async fn some_files_of_a_zip() {
    let (zip, files) = archive();
    let server = Server::with_data(zip, Behavior::default()).await;
    let f = fixture();
    let item = new(&server, "course.zip");
    let all = f.m.look_inside(&item, server.data.len() as u64).await.unwrap();
    assert_eq!(all.files.len(), 3);
    assert!(server.sent.load(SeqCst) < 200_000, "looking should cost little");

    // One file is that file, sorted by its own type.
    let one = NewDownload { inside: Some(all.choose(vec![0], "course.zip")), ..item.clone() };
    let one = f.m.add(&one).unwrap();
    wait(&f.m, "one", |m| status(m, one) == Status::Done).await;
    assert!(std::fs::read(f.file("Video/one.mp4")).unwrap() == files[0]);
    let v = f.m.get(one).unwrap();
    assert_eq!((v.download.size, v.done()), (Some(files[0].len() as u64), files[0].len() as u64));
    assert!(server.sent.load(SeqCst) < 5 * MB as u64);

    // Several get a folder.
    let two = f.m.add(&NewDownload { inside: Some(all.choose(vec![0, 2], "course.zip")), ..item.clone() }).unwrap();
    wait(&f.m, "two", |m| status(m, two) == Status::Done).await;
    let folder = f.file("Compressed/course");
    assert!(std::fs::read(folder.join("one.mp4")).unwrap() == files[0]);
    assert!(std::fs::read(folder.join("more/ثلاثة.pdf")).unwrap() == files[2]);
    assert_eq!(std::fs::read_dir(f.file("Compressed")).unwrap().count(), 1);
    assert!(f.m.find_same(&item.url, "course.zip", None).is_none(), "this is not the whole archive");

    // Only what was downloaded is deleted.
    std::fs::write(folder.join("mine.txt"), "mine").unwrap();
    f.m.remove(&[two], true).await.unwrap();
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn choosing_files_after_an_early_start_uses_what_is_there() {
    for complete in [false, true] {
        let (zip, files) = archive();
        let rate = if complete { 0 } else { 2_000_000 };
        let server = Server::with_data(zip, Behavior { rate, ..Default::default() }).await;
        let f = fixture();
        let item = new(&server, "course.zip");
        let id = f.m.start_early(&item).unwrap();
        let enough = if complete { server.data.len() } else { 2 * MB } as u64;
        wait(&f.m, "some progress", |m| m.get(id).unwrap().done() >= enough).await;
        f.m.pause(&[id]).unwrap();
        let all = f.m.look_inside(&item, server.data.len() as u64).await.unwrap();
        let answer = NewDownload { inside: Some(all.choose(vec![1], "course.zip")), name: Some("mine.zip".into()), start: Start::Now, ..item };
        let before = server.sent.load(SeqCst);
        f.m.decide(id, &answer).await.unwrap();
        wait(&f.m, "half", |m| m.get(id).unwrap().done() > 3 * MB as u64).await;
        let v = f.m.get(id).unwrap();
        assert!(v.size().unwrap() < 7 * MB as u64 && v.done() <= v.size().unwrap(), "{:?} of {:?}", v.done(), v.size());
        assert!(v.segments_done.iter().all(|s| s.1 <= v.size().unwrap()));
        wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
        assert!(std::fs::read(f.file("Video/mine.mp4")).unwrap() == files[1]);
        assert_eq!(std::fs::read_dir(f.file("Compressed")).unwrap().count(), 0, "nothing stays behind");
        assert!(!complete || server.sent.load(SeqCst) == before, "it was all there");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn some_files_of_a_zip_survive_a_restart_of_the_app() {
    let (zip, files) = archive();
    let server = Server::with_data(zip, Behavior { rate: 700_000, ..Default::default() }).await;
    let f = fixture();
    let item = new(&server, "course.zip");
    let all = f.m.look_inside(&item, server.data.len() as u64).await.unwrap();
    let id = f.m.add(&NewDownload { inside: Some(all.choose(vec![2], "course.zip")), ..item }).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > 2 * MB as u64).await;
    f.m.shutdown().await;
    let again = open(f.dir.path());
    let v = again.get(id).unwrap();
    assert!(v.done() > MB as u64 && v.done() < v.size().unwrap(), "{} of {:?}", v.done(), v.size());
    wait(&again, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(f.file("Documents/ثلاثة.pdf")).unwrap() == files[2]);
    assert!(server.sent.load(SeqCst) < 13 * MB as u64);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_download_can_come_back() {
    let server = Server::start(12 * MB, Behavior { rate: 700_000, ..Default::default() }).await;
    let f = fixture();
    let (a, b) = (f.m.add(&new(&server, "a.zip")).unwrap(), f.m.add(&new(&server, "b.zip")).unwrap());
    wait(&f.m, "some progress", |m| [a, b].iter().all(|i| m.get(*i).unwrap().done() > MB as u64)).await;
    let moment = Duration::from_millis(600);
    f.m.remove_later(&[a, b], true, moment).unwrap();
    assert!(f.m.list().is_empty());
    assert!(f.m.find_unfinished(&new(&server, "a.zip").url).is_none());
    tokio::time::sleep(Duration::from_millis(200)).await;
    f.m.bring_back(&[a]).unwrap();
    assert_eq!(f.m.list().len(), 1);
    wait(&f.m, "done", |m| status(m, a) == Status::Done).await;
    assert!(std::fs::read(f.file("Compressed/a.zip")).unwrap() == server.data);
    assert!(f.m.get(b).is_none());
    assert_eq!(std::fs::read_dir(f.file("Compressed")).unwrap().count(), 1, "the other one is really gone");

    f.m.remove_later(&[a], true, moment).unwrap();
    tokio::time::sleep(moment / 2).await;
    f.m.remove_later(&[a], true, moment).unwrap();
    tokio::time::sleep(moment * 3 / 4).await;
    f.m.bring_back(&[a]).unwrap();
    assert_eq!(status(&f.m, a), Status::Done, "the time began again");

    let c = f.m.add(&NewDownload { start: Start::Later, ..new(&server, "c.zip") }).unwrap();
    f.m.remove_later(&[c], true, Duration::from_secs(60)).unwrap();
    f.m.resume_all().unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(status(&f.m, c), Status::Paused, "what was removed does not start with the others");

    f.m.remove_later(&[a], true, Duration::from_secs(60)).unwrap();
    f.m.shutdown().await;
    assert!(!f.file("Compressed/a.zip").exists(), "closing the app does not wait");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_link_from_the_browser_goes_on_where_the_old_one_stopped() {
    let old = Server::start(20 * MB, Behavior { rate: 1_000_000, ..Default::default() }).await;
    let gone = Server::start(1, Behavior { cookie: Some("never"), ..Default::default() }).await;
    let fresh = Server::with_data(old.data.clone(), Behavior { cookie: Some("key=1"), ..Default::default() }).await;
    let f = fixture();
    let id = f.m.add(&new(&old, "a.zip")).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > 6 * MB as u64).await;
    f.m.pause(&[id]).unwrap();
    wait(&f.m, "paused", |m| m.get(id).unwrap().live.is_none()).await;
    *old.behavior.redirect_to.lock() = Some(gone.url.to_string());
    f.m.start(&[id]).unwrap();
    wait(&f.m, "the old link fails", |m| status(m, id) == Status::Failed).await;

    let item = NewDownload { headers: vec![("Cookie".into(), "key=1".into())], ..new(&fresh, "a.zip?token=2") };
    let same = f.m.find_same(&item.url, "a.zip", Some(20 * MB as u64)).expect("it is recognised");
    assert_eq!(same.download.id, id);
    f.m.renew(id, &item).unwrap();
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(f.file("Compressed/a.zip")).unwrap() == old.data);
    assert!(fresh.sent.load(SeqCst) < 16 * MB as u64, "it started from zero");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_server_does_not_block_the_queue_and_a_lost_line_is_waited_for() {
    let server = Server::start(30 * MB, Behavior { rate: 800_000, ..Default::default() }).await;
    let f = fixture();
    let mut q = f.m.queues().remove(0);
    q.max_active = 1;
    f.m.save_queue(q).unwrap();
    let dead = f.m.add(&NewDownload { url: "http://127.0.0.1:1/a.zip".into(), ..Default::default() }).unwrap();
    let id = f.m.add(&new(&server, "b.zip")).unwrap();
    wait(&f.m, "the second one gets its turn", |m| m.get(id).unwrap().done() > 3 * MB as u64).await;
    let v = f.m.get(dead).unwrap();
    assert_eq!(v.download.status, Status::Queued);
    assert!(v.download.error.unwrap().contains("cannot be reached"));
    f.m.pause(&[dead]).unwrap();
    assert_eq!(f.m.get(dead).unwrap().download.error, None);

    server.down.store(true, SeqCst);
    wait(&f.m, "it gives up for now", |m| m.get(id).unwrap().download.error.is_some()).await;
    assert_eq!(status(&f.m, id), Status::Queued);
    server.down.store(false, SeqCst);
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(f.file("Compressed/b.zip")).unwrap() == server.data);
    assert!(server.sent.load(SeqCst) < 40 * MB as u64, "it started from zero");
}

#[tokio::test(flavor = "multi_thread")]
async fn pausing_what_cannot_be_resumed_leaves_nothing_behind() {
    let server = Server::start(12 * MB, Behavior { ranges: false, rate: 4_000_000, ..Default::default() }).await;
    let f = fixture();
    let id = f.m.add(&new(&server, "a.zip")).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > MB as u64).await;
    f.m.pause(&[id]).unwrap();
    wait(&f.m, "paused", |m| m.get(id).unwrap().live.is_none()).await;
    f.m.start(&[id]).unwrap();
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(f.file("Compressed/a.zip")).unwrap() == server.data);
    assert_eq!(std::fs::read_dir(f.file("Compressed")).unwrap().count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn traffic_is_added_up_over_restarts() {
    let server = Server::start(3 * MB, Behavior::default()).await;
    let f = fixture();
    let id = f.m.add(&new(&server, "a.zip")).unwrap();
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    f.m.shutdown().await;
    let again = open(f.dir.path());
    assert_eq!(again.traffic(), (3 * MB as u64, 3 * MB as u64));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queue_only_ends_by_itself_and_when_nothing_else_downloads() {
    let server = Server::start(4 * MB, Behavior { rate: 3_000_000, ..Default::default() }).await;
    let f = fixture();
    let mut first = f.m.queues().remove(0);
    first.after = AfterQueue::ShutDown;
    f.m.save_queue(first.clone()).unwrap();
    let second = f.m.save_queue(Queue { id: 0, name: "Second".into(), ..first.clone() }).unwrap();
    f.m.save_queue(Queue { id: second, name: "Second".into(), after: AfterQueue::Nothing, ..first.clone() }).unwrap();
    let mut events = f.m.subscribe();
    let mut ended = move || {
        let mut n = 0;
        while let Ok(e) = events.try_recv() {
            n += usize::from(matches!(e, Event::QueueFinished(_, AfterQueue::ShutDown)));
        }
        n
    };

    // Stopped by the user, so the computer stays on.
    let id = f.m.add(&new(&server, "a.zip")).unwrap();
    wait(&f.m, "started", |m| m.get(id).unwrap().live.is_some()).await;
    f.m.pause(&[id]).unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(ended(), 0, "pausing ended the queue");

    // The other queue still has work.
    let small = Server::start(MB, Behavior::default()).await;
    let other = f.m.add(&NewDownload { queue: Some(second), ..new(&server, "b.zip") }).unwrap();
    let quick = f.m.add(&new(&small, "c.zip")).unwrap();
    wait(&f.m, "the quick one", |m| status(m, quick) == Status::Done).await;
    assert_ne!(status(&f.m, other), Status::Done);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(status(&f.m, other) == Status::Done || ended() == 0, "a queue ended the others");
    wait(&f.m, "the other one", |m| status(m, other) == Status::Done).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(ended(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_waits_says_why_and_folders_are_full_paths() {
    let server = Server::start(MB, Behavior::default()).await;
    let f = fixture();
    let q = f.m.queues()[0].id;
    f.m.set_queue_running(q, false).unwrap();
    let id = f.m.add(&new(&server, "a.zip")).unwrap();
    assert!(f.m.get(id).unwrap().held_by.unwrap().contains("is stopped"));
    assert!(!f.m.is_working());
    f.m.set_queue_running(q, true).unwrap();
    assert!(f.m.get(id).unwrap().held_by.is_none());
    assert!(f.m.add(&NewDownload { dir: Some("My files".into()), ..new(&server, "b.zip") }).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_can_be_renamed_and_moved() {
    let server = Server::start(8 * MB, Behavior { rate: 700_000, ..Default::default() }).await;
    let f = fixture();
    let id = f.m.add(&new(&server, "a.zip")).unwrap();
    wait(&f.m, "some progress", |m| m.get(id).unwrap().done() > 2 * MB as u64).await;
    let elsewhere = f.file("Elsewhere");
    f.m.relocate(id, Some("صور.zip"), Some(&elsewhere)).await.unwrap();
    assert!(f.m.get(id).unwrap().done() > MB as u64, "progress was forgotten");
    wait(&f.m, "done", |m| status(m, id) == Status::Done).await;
    assert!(std::fs::read(elsewhere.join("صور.zip")).unwrap() == server.data);

    std::fs::write(elsewhere.join("b.zip"), "another").unwrap();
    f.m.relocate(id, Some("b.zip"), None).await.unwrap();
    assert_eq!(f.m.get(id).unwrap().download.name, "b (1).zip");
    assert!(std::fs::read(elsewhere.join("b (1).zip")).unwrap() == server.data);
    assert_eq!(std::fs::read(elsewhere.join("b.zip")).unwrap(), b"another");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 2);
    assert!(f.m.relocate(id, None, Some("My files".as_ref())).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remembered_sign_in_is_used_for_its_site_only() {
    let f = fixture();
    let c = minzal_core::Credentials { user: "ali".into(), password: "secret".into() };
    f.m.remember_sign_in("https://files.example/a.zip", &c).unwrap();
    assert_eq!(f.m.sign_ins(), ["files.example"]);
    let asks = |m: &Manager, url: &str| m.sign_in_for(url).is_some();
    assert!(asks(&f.m, "https://FILES.example/other/b.zip"));
    for other in ["http://files.example/a.zip", "https://files.example:8443/a.zip", "https://example/a.zip", "https://files.example.evil/a.zip"] {
        assert!(!asks(&f.m, other), "{other}");
    }
    f.m.shutdown().await;
    let again = open(f.dir.path());
    assert!(asks(&again, "https://files.example/a.zip"), "forgotten after a restart");
    again.forget_sign_ins().unwrap();
    assert!(!asks(&again, "https://files.example/a.zip"));
}
