//! Owns the download list and decides what runs when.
//!
//! `Download::status` is what the user wants. `State::running` is what is
//! really happening. A transfer that is told to stop needs a moment to save its
//! progress, and keeping the two apart makes quick pause and resume clicks safe.

use crate::db::Db;
use crate::files;
use crate::inside::{self, Contents, Wanted};
use crate::model::*;
use crate::settings::{ProxyMode, Settings};
use crate::torrent::{self, Files, Magnet, Swarm, Torrent};
use crate::site::{self, Access, Choice, Page, Picked, Sites};
use crate::{Error, Result, process, unpack};
use minzal_engine::{
    Control, Credentials, Error as EngineError, Job, Limiter, Meta, Net, Observer, Progress, Proxy, RequestOptions,
    ResumeState, SegmentView, Snapshot, checksum, hls,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
use url::Url;

/// Something the window may want to react to.
#[derive(Debug, Clone)]
pub enum Event {
    /// The list, a queue or the settings changed. Progress does not count.
    Changed,
    Finished(Id),
    Failed(Id),
    /// Ask the user before adding these.
    Confirm(Vec<NewDownload>),
    /// The browser added these, and the user was not asked.
    Started(Vec<Id>),
    QueueFinished(Id, AfterQueue),
    ShowWindow,
    Quit,
}

/// What is behind an address.
pub enum Found {
    File(Box<Meta>),
    Torrent(Arc<Torrent>),
    /// A page with one or more videos.
    Site(Arc<Page>),
}

/// How a file from the web ended up.
enum Ended {
    Saved(String),
    /// It was a `.torrent` file, and its contents are wanted instead.
    Torrent(Box<Torrent>),
}

/// A download together with its live state.
#[derive(Debug, Clone)]
pub struct View {
    pub download: Download,
    /// Set while bytes are moving or the connection is being made.
    pub live: Option<Snapshot>,
    pub segments_done: Vec<(u64, u64)>,
    /// Why it does not start, if it is not just waiting for its turn.
    pub held_by: Option<String>,
}

impl View {
    pub fn done(&self) -> u64 {
        if self.download.status == Status::Done {
            return self.download.done;
        }
        self.live.as_ref().map_or(self.download.done, |l| l.done.max(if l.size.is_none() { self.download.done } else { 0 }))
    }

    pub fn size(&self) -> Option<u64> {
        let live = self.live.as_ref().filter(|_| self.download.status != Status::Done);
        live.and_then(|l| l.size).or(self.download.size)
    }

    /// The meter only sinks slowly when nothing arrives any more, so it is not
    /// asked then.
    pub fn speed(&self) -> f64 {
        self.live.as_ref().filter(|l| l.problem.is_none() || l.connections > 1).map_or(0.0, |l| l.bytes_per_sec)
    }

    /// Finished, and given to others at the moment.
    pub fn is_sharing(&self) -> bool {
        self.download.status == Status::Done && self.live.is_some()
    }

    /// Bytes given to others, in all runs together.
    pub fn sent(&self) -> u64 {
        self.download.torrent.as_ref().map_or(0, |t| t.sent) + self.live.as_ref().map_or(0, |l| l.sent)
    }

    pub fn eta_secs(&self) -> Option<u64> {
        let left = self.size()?.checked_sub(self.done())?;
        (self.speed() > 1.0).then(|| (left as f64 / self.speed()).ceil() as u64)
    }

    pub fn active_segments(&self) -> &[SegmentView] {
        self.live.as_ref().map_or(&[], |l| &l.segments)
    }
}

/// How many events may wait for a listener.
const NEWS: usize = 4096;

#[derive(Clone)]
pub struct Manager(Arc<Inner>);

struct Inner {
    state: Mutex<State>,
    net: Mutex<Net>,
    limiter: Limiter,
    swarm: Swarm,
    pub(crate) sites: Sites,
    events: broadcast::Sender<Event>,
    wake: Notify,
}

struct State {
    db: Db,
    settings: Settings,
    downloads: BTreeMap<Id, Download>,
    resume: HashMap<Id, ResumeState>,
    queues: BTreeMap<Id, Queue>,
    running: HashMap<Id, Arc<Control>>,
    /// Finished torrents that are given to others. They take no place in a queue.
    sharing: HashMap<Id, Arc<Control>>,
    /// Started by hand, so queue limits do not apply.
    forced: HashSet<Id>,
    /// Last known answer of each queue's schedule. Only a change acts, so that
    /// the user can still start or stop a queue by hand in between.
    was_open: HashMap<Id, bool>,
    /// Queues that did something since they were last empty.
    worked: HashSet<Id>,
    quota: QuotaUse,
    /// By scheme, host and port, so that a password never goes elsewhere.
    sign_ins: BTreeMap<String, Credentials>,
    /// What the database knows of it.
    saved_quota: Option<QuotaUse>,
    /// Received and sent by each download, as far as it is counted.
    counted: HashMap<Id, (u64, u64)>,
    traffic: Traffic,
    /// Already downloading while the user is still asked about them. They get
    /// their real name only after the answer.
    early: HashMap<Id, Early>,
    /// Removed from the list, with a moment left to change one's mind.
    leaving: HashMap<Id, Leaving>,
    /// Will be tried again by themselves. They keep no place in the queue.
    resting: HashMap<Id, Resting>,
    closing: bool,
}

/// A download that lost its connection.
struct Resting {
    until: Instant,
    tries: usize,
}

/// Waits between these tries, in seconds. The last one goes on for hours, in
/// case the line comes back at night.
const RESTS: [u64; 5] = [5, 10, 20, 30, 60];
const MOST_TRIES: usize = 600;
/// For links that never brought anything.
const TRIES_AT_FIRST: usize = 3;

/// What an entry was doing before it was removed.
struct Leaving {
    delete_files: bool,
    status: Status,
    forced: bool,
    sharing: Option<Sharing>,
    until: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Early {
    /// Not in the list yet.
    Asked,
    /// The answer is being carried out.
    Answered,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
struct QuotaUse {
    since: i64,
    bytes: u64,
}

/// Bytes downloaded on each of the last days, by the number of the day.
struct Traffic {
    days: BTreeMap<i32, u64>,
    saved: Instant,
}

const DAYS: i32 = 30;

fn today() -> i32 {
    use chrono::Datelike;
    chrono::Local::now().num_days_from_ce()
}

impl Manager {
    /// Loads the list and starts working. Needs a running Tokio runtime.
    pub fn open(data_dir: &Path) -> Result<Self> {
        const DATABASE: &str = "minzal.db";
        crate::haul::rename_database(data_dir, DATABASE)?;
        let db = Db::open(&data_dir.join(DATABASE))?;
        let settings = db.load_settings()?;
        let mut queues: BTreeMap<Id, Queue> = db.load_queues()?.into_iter().map(|q| (q.id, q)).collect();
        if queues.is_empty() {
            let mut q = Queue::default();
            q.id = db.insert_queue(&q)?;
            queues.insert(q.id, q);
        }
        let first_queue = *queues.keys().next().expect("just made sure");
        let (mut downloads, mut resume) = (BTreeMap::new(), HashMap::new());
        for (mut d, progress) in db.load_downloads()? {
            if d.status == Status::Active {
                // The app ended while this was running.
                d.status = Status::Queued;
            }
            if !queues.contains_key(&d.queue) {
                d.queue = first_queue;
            }
            if let Some(p) = progress {
                d.done = d.count(&p.done);
                resume.insert(d.id, p);
            }
            downloads.insert(d.id, d);
        }
        let quota = db.get("quota")?.unwrap_or_default();
        let sign_ins = db.get::<Vec<u8>>("sign-ins")?.and_then(|sealed| crate::secret::unprotect(&sealed));
        let sign_ins = sign_ins.and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default();
        let traffic = Traffic { days: db.get("traffic")?.unwrap_or_default(), saved: Instant::now() };
        let net = Net::new(proxy_of(&settings)).or_else(|_| Net::new(Proxy::System))?;
        let swarm = Swarm::new(torrent::dir(data_dir));
        swarm.set_options(swarm_options(&settings));
        swarm.set_limits(settings.effective_limit(), settings.torrents.upload_limit);
        let manager = Self(Arc::new(Inner {
            swarm,
            sites: Sites::new(data_dir.join("tools")),
            limiter: Limiter::new(settings.effective_limit()),
            state: Mutex::new(State {
                db,
                settings,
                downloads,
                resume,
                queues,
                running: HashMap::new(),
                sharing: HashMap::new(),
                forced: HashSet::new(),
                was_open: HashMap::new(),
                worked: HashSet::new(),
                quota,
                saved_quota: None,
                early: HashMap::new(),
                leaving: HashMap::new(),
                resting: HashMap::new(),
                counted: HashMap::new(),
                sign_ins,
                traffic,
                closing: false,
            }),
            net: Mutex::new(net),
            events: broadcast::channel(NEWS).0,
            wake: Notify::new(),
        }));
        let m = manager.clone();
        tokio::spawn(async move {
            loop {
                if !m.tick() {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    _ = m.0.wake.notified() => {}
                }
            }
        });
        Ok(manager)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.0.events.subscribe()
    }

    pub fn send(&self, event: Event) {
        let _ = self.0.events.send(event);
    }

    /// True if a window is listening.
    pub fn has_listener(&self) -> bool {
        self.0.events.receiver_count() > 0
    }

    fn changed(&self) {
        // Whoever falls behind loses the oldest news, and a question to the user
        // must not be lost to many of these.
        if self.0.events.len() < NEWS / 2 {
            self.send(Event::Changed);
        }
        self.0.wake.notify_one();
    }

    // ---- Reading ----

    pub fn list(&self) -> Vec<View> {
        let s = self.0.state.lock();
        s.downloads.values().filter(|d| s.is_listed(d.id)).map(|d| s.view(d)).collect()
    }

    /// The newest download of the same thing: from the same address, or with this
    /// name and size. Files that are gone do not count.
    pub fn find_same(&self, url: &str, name: &str, size: Option<u64>) -> Option<View> {
        let s = self.0.state.lock();
        let is_same = |d: &Download| {
            let is_done = d.status == Status::Done;
            // Some files out of it are not the archive.
            if (is_done && d.inside.is_some()) || !s.is_listed(d.id) {
                return false;
            }
            // Links that expire bring the same file under another address.
            let total = d.inside.as_ref().map_or(d.size, |w| Some(w.size));
            let same_file = size.is_some_and(|n| n > 0) && total == size && (d.name == name || !is_done && d.inside.is_some());
            (same_file || d.urls.iter().any(|u| u == url)) && !s.early.contains_key(&d.id) && (!is_done || d.path().exists())
        };
        let found = s.downloads.values().filter(|d| is_same(d)).max_by_key(|d| (d.status == Status::Done, d.added, d.id));
        found.map(|d| s.view(d))
    }

    pub fn get(&self, id: Id) -> Option<View> {
        let s = self.0.state.lock();
        s.downloads.get(&id).map(|d| s.view(d))
    }

    /// Uses this sign-in for everything from the same site from now on.
    pub fn remember_sign_in(&self, url: &str, credentials: &Credentials) -> Result<()> {
        let Some(site) = site_of(url) else { return Ok(()) };
        let mut s = self.0.state.lock();
        s.sign_ins.insert(site, credentials.clone());
        s.save_sign_ins()
    }

    pub fn sign_in_for(&self, url: &str) -> Option<Credentials> {
        self.0.state.lock().sign_ins.get(&site_of(url)?).cloned()
    }

    pub fn forget_sign_ins(&self) -> Result<()> {
        let mut s = self.0.state.lock();
        s.sign_ins.clear();
        s.save_sign_ins()
    }

    /// The sites with a remembered sign-in.
    pub fn sign_ins(&self) -> Vec<String> {
        self.0.state.lock().sign_ins.keys().filter_map(|s| Some(s.split_once("://")?.1.to_string())).collect()
    }

    /// Whether the computer has to stay awake.
    pub fn is_working(&self) -> bool {
        let s = self.0.state.lock();
        s.quota_ends().is_none() && s.is_working()
    }

    /// Bytes downloaded today, and in the last 30 days.
    pub fn traffic(&self) -> (u64, u64) {
        let (s, now) = (self.0.state.lock(), today());
        let sum = |from: i32| s.traffic.days.range(from..=now).map(|(_, n)| n).sum();
        (sum(now), sum(now - DAYS + 1))
    }

    pub fn settings(&self) -> Settings {
        self.0.state.lock().settings.clone()
    }

    pub fn queues(&self) -> Vec<Queue> {
        self.0.state.lock().queues.values().cloned().collect()
    }

    /// An unfinished entry for the same address, if there is one.
    pub fn find_unfinished(&self, url: &str) -> Option<Id> {
        let s = self.0.state.lock();
        if let Ok(m) = Magnet::parse(url) {
            return s.in_use(&m.hash);
        }
        s.downloads
            .values()
            .find(|d| d.status != Status::Done && s.is_listed(d.id) && d.urls.first().is_some_and(|u| u == url))
            .map(|d| d.id)
    }

    /// Finds out what an address leads to, without adding anything.
    pub async fn probe(&self, new: &NewDownload, cancel: &CancellationToken) -> Result<Found> {
        if !new.torrent.is_empty() {
            return Ok(Found::Torrent(Arc::new(Torrent::parse(new.torrent.clone())?)));
        }
        if torrent::is_magnet(&new.url) {
            self.torrents_allowed()?;
            let found = self.0.swarm.look_up(&Magnet::parse(&new.url)?, cancel).await?;
            return Ok(Found::Torrent(Arc::new(found)));
        }
        let url = parse_url(&new.url)?;
        if new.site || site::is_video_page(&url) {
            let access = self.access(&new.headers);
            return Ok(Found::Site(self.0.sites.look_up(&access, &url, new.item, false, cancel).await?));
        }
        let options = {
            let s = self.0.state.lock();
            s.options(&s.build(new, url.clone()))
        };
        let net = self.net();
        let ask = async {
            let meta = minzal_engine::probe(&net, &url, &options).await?;
            if is_torrent_file(&meta) {
                let bytes = minzal_engine::fetch(&net, &url, &options, torrent::MAX_FILE).await?;
                return Ok(Found::Torrent(Arc::new(Torrent::parse(bytes)?)));
            }
            Ok(Found::File(Box::new(meta)))
        };
        tokio::select! {
            r = ask => r,
            _ = cancel.cancelled() => Err(EngineError::Cancelled.into()),
        }
    }

    /// Lists the files in a ZIP without downloading it.
    pub async fn look_inside(&self, new: &NewDownload, size: u64) -> Result<Contents> {
        let url = parse_url(&new.url)?;
        let options = {
            let s = self.0.state.lock();
            s.options(&s.build(new, url.clone()))
        };
        Contents::ask(&self.net(), &url, &options, size).await
    }

    /// False if programs have to be fetched before the first video from a site.
    pub fn ready_for_sites(&self) -> bool {
        self.0.sites.ready()
    }

    fn access(&self, headers: &[(String, String)]) -> Access {
        let cookies = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("cookie"));
        Access { net: self.net(), proxy: proxy_of(&self.settings()), cookies: cookies.map(|(_, v)| v.clone()) }
    }

    /// The contents of a torrent in the list, once they are known.
    pub fn contents(&self, id: Id) -> Option<Torrent> {
        let hash = self.0.state.lock().downloads.get(&id)?.torrent.as_ref()?.hash.clone();
        self.0.swarm.load(&hash)
    }

    fn torrents_allowed(&self) -> Result<()> {
        let s = self.settings();
        if s.proxy_mode == ProxyMode::Custom && swarm_options(&s).proxy.is_none() {
            // Going around the proxy would tell strangers the user's address.
            return Err(Error::Other("Torrents need a socks5 proxy, or none. The one in Settings is of another kind".into()));
        }
        Ok(())
    }

    pub fn net(&self) -> Net {
        self.0.net.lock().clone()
    }

    // ---- Changing the list ----

    pub fn add(&self, new: &NewDownload) -> Result<Id> {
        if !new.torrent.is_empty() || torrent::is_magnet(&new.url) {
            check_folder(new)?;
            return self.add_torrent(new);
        }
        let url = parse_url(&new.url)?;
        for m in &new.mirrors {
            parse_url(m)?;
        }
        if let Some(c) = &new.checksum
            && checksum::normalize(c).is_none()
        {
            return Err(Error::Other("The checksum should be MD5, SHA-1, SHA-256 or SHA-512 in hex".into()));
        }
        check_folder(new)?;
        let id = {
            let page = self.0.sites.known(&url, new.item);
            let mut s = self.0.state.lock();
            let mut d = s.build(new, url);
            if let Some(p) = page.filter(|_| d.name.is_empty()) {
                d.name = p.title.clone();
            }
            s.insert(d, new.start)?
        };
        self.changed();
        Ok(id)
    }

    // ---- Starting before the user has answered ----

    /// Starts a download that the user is still being asked about. It ends with
    /// `decide` or `discard`, and is in no list until then.
    pub fn start_early(&self, new: &NewDownload) -> Result<Id> {
        let url = parse_url(&new.url)?;
        let id = {
            let mut s = self.0.state.lock();
            let d = s.build(&NewDownload { start: Start::Now, ..new.clone() }, url);
            let id = s.insert(d, Start::Now)?;
            s.early.insert(id, Early::Asked);
            id
        };
        self.changed();
        Ok(id)
    }

    /// The user wants it. It is in the list from now on; `decide` does the rest.
    pub fn keep(&self, id: Id) {
        if let Some(e) = self.0.state.lock().early.get_mut(&id) {
            *e = Early::Answered;
        }
    }

    /// Carries out what the user chose: name, folder, queue, limit and checksum.
    /// Files of a ZIP can be chosen as well. The rest of `new` has to be the same
    /// as before.
    pub async fn decide(&self, id: Id, new: &NewDownload) -> Result<()> {
        self.keep(id);
        let stops = {
            let s = self.0.state.lock();
            let Some(d) = s.downloads.get(&id) else { return Ok(()) };
            new.dir.as_ref().is_some_and(|dir| *dir != d.dir) || new.inside.is_some()
        };
        if stops {
            // Pausing keeps the scheduler from starting it again meanwhile.
            // The part has to be next to the finished file.
            self.pause(&[id])?;
            while self.0.state.lock().is_busy(id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let mut part = None;
        self.edit(&[id], |s, id| {
            let wanted = new.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(minzal_engine::naming::sanitize);
            let d = s.downloads.get_mut(&id).expect("checked");
            if let Some(q) = new.queue.filter(|q| s.queues.contains_key(q)) {
                d.queue = q;
            }
            d.checksum = new.checksum.as_deref().and_then(checksum::normalize);
            d.speed_limit = new.speed_limit;
            d.name_is_chosen |= wanted.is_some();
            if let Some(dir) = &new.dir {
                d.dir = dir.clone();
                d.dir_is_chosen = true;
            }
            // Without a name, the server has not answered yet.
            let mut name = wanted.unwrap_or_else(|| d.name.clone());
            let mut kind = name.clone();
            if let Some(w) = &new.inside {
                (name, kind) = w.names(new.name.as_ref().map(|_| name.as_str()));
                d.inside = Some(w.clone());
                d.size = Some(w.amount());
                // The parts that nobody needs do not count.
                if let Some(r) = s.resume.get(&id) {
                    d.done = d.count(&r.done);
                }
            }
            if !name.is_empty() && (stops || s.downloads[&id].name != name) {
                let old = s.resume.get(&id).map(|r| r.part_path.clone());
                match s.place_as(id, &name, &kind) {
                    Ok((dir, name)) if stops => part = old.zip(Some(files::part_path(&dir, &name))),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("could not use the chosen folder: {e}"),
                }
            }
            if let Some(c) = s.running.get(&id) {
                c.limiter.set_rate(new.speed_limit);
            }
        })?;
        if let Some((old, new)) = part {
            self.move_part(id, old, new).await;
        }
        let result = self.edit(&[id], |s, id| {
            let d = s.downloads.get_mut(&id).expect("checked");
            // Also if it was paused while the user chose files.
            if matches!(d.status, Status::Failed | Status::Paused) {
                d.status = Status::Queued;
                d.error = None;
                s.forced.insert(id);
            }
            if new.start != Start::Now {
                s.forced.remove(&id);
                s.stop(id);
            }
            s.early.remove(&id);
        });
        self.changed();
        result
    }

    /// Gives a download another name, or puts it in another folder. Files that
    /// are there already are never replaced.
    pub async fn relocate(&self, id: Id, name: Option<&str>, dir: Option<&Path>) -> Result<()> {
        let Some(d) = self.0.state.lock().downloads.get(&id).cloned() else { return Ok(()) };
        if d.kind == Kind::Torrent || d.inside.is_some() {
            return Err(Error::Other("This works for single files, not for torrents and files out of a ZIP".into()));
        }
        if dir.is_some_and(|d| !d.is_absolute()) {
            return Err(Error::Other(FULL_PATH.into()));
        }
        let name = name.map(str::trim).filter(|n| !n.is_empty()).map(minzal_engine::naming::sanitize);
        let new_dir = dir.unwrap_or(&d.dir).to_path_buf();
        let new_name = name.clone().unwrap_or_else(|| d.name.clone());
        if new_dir == d.dir && new_name == d.name {
            return Ok(());
        }
        if d.status == Status::Done {
            let old = d.path();
            if !old.exists() {
                return Err(Error::Other(format!("{} is not there any more", old.display())));
            }
            let to = new_dir.clone();
            let moved = tokio::task::spawn_blocking(move || {
                std::fs::create_dir_all(&to)?;
                let name = files::fit(&to, &new_name);
                // Only large letters became small ones, or the other way round.
                if old.parent() == Some(&to) && old.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase() == name.to_lowercase()) {
                    return std::fs::rename(&old, to.join(&name)).map(|()| name);
                }
                files::finish(&old, &to, &name)
            });
            let given = moved.await.map_err(|e| Error::Other(e.to_string()))??;
            return self.edit(&[id], |s, id| {
                let d = s.downloads.get_mut(&id).expect("checked");
                (d.dir, d.name) = (new_dir.clone(), given.clone());
            });
        }
        let was_forced = self.0.state.lock().forced.contains(&id);
        self.pause(&[id])?;
        while self.0.state.lock().is_busy(id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut part = None;
        self.edit(&[id], |s, id| {
            let old = s.resume.get(&id).map(|r| r.part_path.clone());
            let d = s.downloads.get_mut(&id).expect("checked");
            d.name_is_chosen |= name.is_some();
            d.dir_is_chosen |= dir.is_some();
            d.dir = new_dir.clone();
            if new_name.is_empty() {
                return;
            }
            match s.place_as(id, &new_name, &new_name) {
                Ok((dir, name)) => part = old.map(|old| (old, files::part_path(&dir, &name))),
                Err(e) => tracing::warn!("could not use the chosen folder: {e}"),
            }
        })?;
        if let Some((old, new)) = part {
            self.move_part(id, old, new).await;
        }
        self.edit(&[id], |s, id| {
            let goes_on = d.is_waiting_or_active();
            let now = s.downloads.get_mut(&id).expect("checked");
            if now.status == Status::Paused {
                now.status = if goes_on { Status::Queued } else { d.status };
                now.error = d.error.clone().filter(|_| !goes_on);
                if goes_on && (was_forced || d.status == Status::Active) {
                    s.forced.insert(id);
                }
            }
        })
    }

    /// Takes what is already downloaded along to another folder. That can take
    /// a while if it is on another drive.
    async fn move_part(&self, id: Id, old: PathBuf, new: PathBuf) {
        let Some(state) = self.0.state.lock().resume.get(&id).cloned() else { return };
        let to = new.clone();
        let moved = tokio::task::spawn_blocking(move || files::move_part(&old, &to, state.size, &state.done)).await;
        let mut s = self.0.state.lock();
        if moved.unwrap_or(false) {
            if let Some(r) = s.resume.get_mut(&id) {
                r.part_path = new;
            }
        } else {
            s.resume.remove(&id);
            if let Some(d) = s.downloads.get_mut(&id) {
                d.done = 0;
            }
        }
        let _ = s.db.save_progress(id, s.resume.get(&id));
    }

    /// The user does not want it.
    pub async fn discard(&self, id: Id) -> Result<()> {
        let result = self.remove(&[id], true).await;
        self.0.state.lock().early.remove(&id);
        result
    }

    fn add_torrent(&self, new: &NewDownload) -> Result<Id> {
        self.torrents_allowed()?;
        let known = (!new.torrent.is_empty()).then(|| Torrent::parse(new.torrent.clone())).transpose()?;
        let (hash, link, name) = match &known {
            Some(t) => (t.hash.clone(), t.magnet(), t.name.clone()),
            None => {
                let m = Magnet::parse(&new.url)?;
                let name = m.name.clone().unwrap_or_default();
                (m.hash, new.url.trim().to_string(), name)
            }
        };
        let only = new.only_files.clone();
        if let Some(t) = &known
            && t.wanted(only.as_deref()).next().is_none()
        {
            return Err(Error::Other("Choose at least one file".into()));
        }
        let id = {
            let mut s = self.0.state.lock();
            if s.in_use(&hash).is_some() {
                return Err(Error::Other("This torrent is already in the list".into()));
            }
            if let Some(t) = &known {
                self.0.swarm.save(t)?;
            }
            let mut d = s.build(new, Url::parse(&link).map_err(|e| Error::Other(e.to_string()))?);
            d.urls = vec![link];
            d.kind = Kind::Torrent;
            if !d.name_is_chosen {
                d.name = name;
            }
            d.size = known.as_ref().map(|t| t.size_of(only.as_deref()));
            d.resumable = true;
            d.torrent = Some(TorrentState { hash, only, ..Default::default() });
            s.insert(d, new.start)?
        };
        self.changed();
        Ok(id)
    }

    /// Gives finished torrents to others, or stops doing so.
    pub fn set_sharing(&self, ids: &[Id], on: bool) -> Result<()> {
        self.edit(ids, |s, id| {
            let d = s.downloads.get_mut(&id).expect("checked");
            if let Some(t) = d.torrent.as_mut().filter(|_| d.status == Status::Done) {
                t.sharing = if on { Sharing::Always } else { Sharing::Off };
                if !on {
                    s.stop(id);
                }
            }
        })
    }

    /// Starts downloads now, whatever their queue is doing.
    pub fn start(&self, ids: &[Id]) -> Result<()> {
        self.edit(ids, |s, id| {
            let d = s.downloads.get_mut(&id).expect("checked");
            if d.status != Status::Done {
                d.status = Status::Queued;
                d.error = None;
                s.forced.insert(id);
                s.resting.remove(&id);
            }
        })
    }

    pub fn pause(&self, ids: &[Id]) -> Result<()> {
        self.0.state.lock().take_from_queues(ids);
        self.edit(ids, |s, id| {
            let d = s.downloads.get_mut(&id).expect("checked");
            if matches!(d.status, Status::Queued | Status::Active) {
                d.status = Status::Paused;
                d.error = None;
                s.resting.remove(&id);
                s.forced.remove(&id);
                s.stop(id);
            } else if let Some(t) = d.torrent.as_mut() {
                t.sharing = Sharing::Off;
                s.stop(id);
            }
        })
    }

    pub fn pause_all(&self) -> Result<()> {
        let ids: Vec<Id> = self.0.state.lock().downloads.keys().copied().collect();
        self.pause(&ids)
    }

    /// Puts everything that is paused or failed back in its queue.
    pub fn resume_all(&self) -> Result<()> {
        let ids: Vec<Id> = {
            let s = self.0.state.lock();
            // What was just removed only waits for an undo.
            s.downloads.keys().filter(|id| !s.leaving.contains_key(id)).copied().collect()
        };
        self.edit(&ids, |s, id| {
            let d = s.downloads.get_mut(&id).expect("checked");
            if matches!(d.status, Status::Paused | Status::Failed) || s.resting.contains_key(&id) {
                d.status = Status::Queued;
                d.error = None;
                s.resting.remove(&id);
            }
        })
    }

    /// Downloads again from zero. For torrents this checks every piece, and only
    /// what is damaged or missing is downloaded.
    pub fn restart(&self, id: Id) -> Result<()> {
        if self.0.state.lock().is_busy(id) {
            return Err(Error::Other("Pause the download first".into()));
        }
        self.edit(&[id], |s, id| {
            if let Some(r) = s.resume.remove(&id) {
                files::remove_part(&r.part_path);
            }
            let _ = s.db.save_progress(id, None);
            let d = s.downloads.get_mut(&id).expect("checked");
            d.status = Status::Queued;
            d.done = 0;
            d.error = None;
            d.finished = None;
            if let Some(t) = &mut d.torrent {
                t.sharing = Sharing::Off;
                self.0.swarm.distrust(&t.hash);
            }
            s.forced.insert(id);
        })
    }

    /// Replaces an expired address and keeps what is already downloaded.
    pub fn set_link(&self, id: Id, url: &str) -> Result<()> {
        let url = parse_url(url)?;
        let was_page = self.0.state.lock().downloads.get(&id).is_some_and(|d| d.kind == Kind::Site);
        if !was_page && site::is_video_page(&url) {
            return Err(Error::Other("This link leads to something else. Add it as a new download".into()));
        }
        self.edit(&[id], |s, id| {
            let d = s.downloads.get_mut(&id).expect("checked");
            if d.kind == Kind::Torrent {
                return;
            }
            d.urls[0] = url.to_string();
            if d.status == Status::Failed {
                d.status = Status::Queued;
                d.error = None;
                s.forced.insert(id);
            }
        })
    }

    /// Goes on with a download from the address in `new`, asking the way `new`
    /// says. That is for links that expire.
    pub fn renew(&self, id: Id, new: &NewDownload) -> Result<()> {
        let url = parse_url(&new.url)?;
        self.edit(&[id], |s, id| {
            let d = s.downloads.get_mut(&id).expect("checked");
            if d.kind == Kind::File && d.status != Status::Done && d.urls[0] != url.as_str() {
                d.urls[0] = url.to_string();
                d.referrer = new.referrer.clone().or(d.referrer.take());
                d.user_agent = new.user_agent.clone().or(d.user_agent.take());
                if !new.headers.is_empty() {
                    d.secrets.headers = new.headers.clone();
                }
                // The connections that are open use the old one.
                s.stop(id);
            }
        })?;
        self.start(&[id])
    }

    pub fn set_speed_limit(&self, id: Id, bytes_per_sec: u64) -> Result<()> {
        self.edit(&[id], |s, id| {
            s.downloads.get_mut(&id).expect("checked").speed_limit = bytes_per_sec;
            if let Some(c) = s.running.get(&id).or(s.sharing.get(&id)) {
                c.limiter.set_rate(bytes_per_sec);
            }
        })
    }

    pub fn set_queue(&self, ids: &[Id], queue: Id) -> Result<()> {
        if !self.0.state.lock().queues.contains_key(&queue) {
            return Err(Error::Other("That queue no longer exists".into()));
        }
        self.0.state.lock().take_from_queues(ids);
        self.edit(ids, |s, id| s.downloads.get_mut(&id).expect("checked").queue = queue)
    }

    /// Moves a download one place earlier or later in its queue.
    pub fn shift(&self, id: Id, earlier: bool) -> Result<()> {
        {
            let mut s = self.0.state.lock();
            let Some(d) = s.downloads.get(&id) else { return Ok(()) };
            let (queue, position) = (d.queue, d.position);
            let others = s.downloads.values().filter(|o| o.queue == queue && o.status != Status::Done);
            let neighbor = if earlier {
                others.filter(|o| o.position < position).max_by_key(|o| o.position)
            } else {
                others.filter(|o| o.position > position).min_by_key(|o| o.position)
            };
            let Some((other, theirs)) = neighbor.map(|o| (o.id, o.position)) else { return Ok(()) };
            for (id, p) in [(id, theirs), (other, position)] {
                s.downloads.get_mut(&id).expect("exists").position = p;
                s.db.update(&s.downloads[&id])?;
            }
        }
        self.changed();
        Ok(())
    }

    /// Takes entries out of the list now, and removes them after a while. Until
    /// then `bring_back` undoes it. If the app crashes meanwhile, they are paused.
    /// For those that are leaving already, the time begins again.
    pub fn remove_later(&self, ids: &[Id], delete_files: bool, after: Duration) -> Result<()> {
        let until = Instant::now() + after;
        {
            let mut s = self.0.state.lock();
            for id in ids {
                let Some(d) = s.downloads.get(id) else { continue };
                let (status, sharing) = (d.status, d.torrent.as_ref().map(|t| t.sharing));
                let forced = s.forced.contains(id) || status == Status::Active;
                s.leaving.entry(*id).or_insert(Leaving { delete_files, status, forced, sharing, until }).until = until;
            }
        }
        self.pause(ids)?;
        let (m, ids) = (self.clone(), ids.to_vec());
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            m.finish_leaving(Some(&ids)).await;
        });
        Ok(())
    }

    pub fn bring_back(&self, ids: &[Id]) -> Result<()> {
        self.edit(ids, |s, id| {
            let Some(was) = s.leaving.remove(&id) else { return };
            let d = s.downloads.get_mut(&id).expect("checked");
            d.status = if was.status == Status::Active { Status::Queued } else { was.status };
            if let (Some(t), Some(sharing)) = (&mut d.torrent, was.sharing) {
                t.sharing = sharing;
            }
            if was.forced && d.status == Status::Queued {
                s.forced.insert(id);
            }
        })
    }

    /// Really removes what is still leaving: these, or all.
    async fn finish_leaving(&self, ids: Option<&[Id]>) {
        let gone: Vec<(Id, bool)> = {
            let s = self.0.state.lock();
            let is_over = |id: &Id, l: &Leaving| ids.is_none_or(|ids| ids.contains(id) && l.until <= Instant::now());
            s.leaving.iter().filter(|(id, l)| is_over(id, l)).map(|(id, l)| (*id, l.delete_files)).collect()
        };
        for (id, delete_files) in gone {
            if let Err(e) = self.remove(&[id], delete_files).await {
                tracing::warn!("could not remove a download: {e}");
            }
            self.0.state.lock().leaving.remove(&id);
        }
    }

    /// Removes entries. A finished file only goes to the bin if asked. The part of
    /// an unfinished one is always deleted, because nothing else can use it.
    pub async fn remove(&self, ids: &[Id], delete_files: bool) -> Result<()> {
        // Pausing first keeps the scheduler from starting them again.
        self.pause(ids)?;
        // Wait until the files are closed.
        while ids.iter().any(|id| self.0.state.lock().is_busy(*id)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut unwanted = Vec::new();
        let mut leftovers: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
        {
            let mut s = self.0.state.lock();
            for id in ids {
                let Some(d) = s.downloads.remove(id) else { continue };
                if let Some(r) = s.resume.remove(id) {
                    files::remove_part(&r.part_path);
                }
                if let Some(t) = &d.torrent {
                    let files = self.0.swarm.load(&t.hash).map(|c| self.files_of(&d, t, &c));
                    match files.filter(|_| t.placed) {
                        Some(f) if d.status != Status::Done => f.remove_all(),
                        Some(f) if delete_files => {
                            unwanted.extend(f.finished());
                            leftovers.push(Box::new(move || f.remove_all()));
                        }
                        _ => {}
                    }
                    if !s.downloads.values().any(|o| o.torrent.as_ref().is_some_and(|o| o.hash == t.hash)) {
                        self.0.swarm.forget(&t.hash);
                    }
                } else if d.status == Status::Done && delete_files && !d.name.is_empty() {
                    match &d.inside {
                        Some(w) if !w.saved.is_empty() => {
                            let (dir, names) = (d.path(), w.saved.clone());
                            unwanted.extend(names.iter().map(|name| dir.join(name)));
                            leftovers.push(Box::new(move || files::remove_from_folder(&dir, &names)));
                        }
                        _ => unwanted.push(d.path()),
                    }
                }
                s.forced.remove(id);
                s.resting.remove(id);
                s.counted.remove(id);
                s.db.delete(*id)?;
            }
        }
        if !unwanted.is_empty() {
            let throw_away = move || {
                files::throw_away(&unwanted);
                leftovers.into_iter().for_each(|remove| remove());
            };
            let _ = tokio::task::spawn_blocking(throw_away).await;
        }
        self.changed();
        Ok(())
    }

    fn edit(&self, ids: &[Id], mut change: impl FnMut(&mut State, Id)) -> Result<()> {
        {
            let mut s = self.0.state.lock();
            for &id in ids {
                if s.downloads.contains_key(&id) {
                    change(&mut s, id);
                    s.db.update(&s.downloads[&id])?;
                }
            }
        }
        self.changed();
        Ok(())
    }

    // ---- Queues and settings ----

    /// Adds a queue, or changes one if its id exists.
    pub fn save_queue(&self, mut queue: Queue) -> Result<Id> {
        queue.max_active = queue.max_active.max(1);
        let id = {
            let mut s = self.0.state.lock();
            if s.queues.contains_key(&queue.id) {
                s.db.update_queue(&queue)?;
            } else {
                queue.id = s.db.insert_queue(&queue)?;
            }
            // Judge a new schedule afresh.
            s.was_open.remove(&queue.id);
            let id = queue.id;
            s.queues.insert(id, queue);
            id
        };
        self.changed();
        Ok(id)
    }

    /// Removes a queue. Its downloads move to the first one.
    pub fn delete_queue(&self, id: Id) -> Result<()> {
        {
            let mut s = self.0.state.lock();
            if s.queues.len() < 2 || !s.queues.contains_key(&id) {
                return Err(Error::Other("At least one queue is needed".into()));
            }
            s.queues.remove(&id);
            s.db.delete_queue(id)?;
            let first = *s.queues.keys().next().expect("one is left");
            let moved: Vec<Id> = s.downloads.values().filter(|d| d.queue == id).map(|d| d.id).collect();
            for d in moved {
                s.downloads.get_mut(&d).expect("exists").queue = first;
                s.db.update(&s.downloads[&d])?;
            }
        }
        self.changed();
        Ok(())
    }

    /// Starts or stops a queue. Stopped downloads wait and keep their progress.
    pub fn set_queue_running(&self, id: Id, running: bool) -> Result<()> {
        {
            let mut s = self.0.state.lock();
            s.set_running(id, running)?;
        }
        self.changed();
        Ok(())
    }

    pub fn set_settings(&self, new: Settings) -> Result<()> {
        // A bad proxy address must not replace a working one.
        let net = (proxy_of(&new) != proxy_of(&self.settings())).then(|| Net::new(proxy_of(&new))).transpose()?;
        if let Some(n) = net {
            *self.0.net.lock() = n;
        }
        self.0.limiter.set_rate(new.effective_limit());
        let restart_torrents = self.0.swarm.set_options(swarm_options(&new));
        {
            let mut s = self.0.state.lock();
            s.db.set("settings", &new)?;
            s.settings = new;
            if restart_torrents {
                // They wait for a moment and continue with the new options.
                for id in s.torrents_running() {
                    s.stop(id);
                }
            }
        }
        self.changed();
        Ok(())
    }

    /// Stops everything and waits until progress is saved. Active downloads
    /// continue at the next start.
    pub async fn shutdown(&self) {
        let asked: Vec<Id> = {
            let s = self.0.state.lock();
            s.early.iter().filter(|(_, e)| **e == Early::Asked).map(|(id, _)| *id).collect()
        };
        for id in asked {
            let _ = self.discard(id).await;
        }
        self.finish_leaving(None).await;
        {
            let mut s = self.0.state.lock();
            s.closing = true;
            let ids: Vec<Id> = s.running.keys().chain(s.sharing.keys()).copied().collect();
            ids.into_iter().for_each(|id| s.stop(id));
        }
        self.0.wake.notify_one();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let busy = || {
            let s = self.0.state.lock();
            !(s.running.is_empty() && s.sharing.is_empty())
        };
        while busy() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // ---- Running ----

    /// Starts what may start. Returns false when the app is closing.
    fn tick(&self) -> bool {
        let mut to_start = Vec::new();
        let mut to_share = Vec::new();
        let mut events = Vec::new();
        {
            let mut s = self.0.state.lock();
            if s.closing {
                return false;
            }
            if let Err(e) = s.apply_schedules(chrono::Local::now().naive_local()) {
                tracing::warn!("could not save a queue: {e}");
            }
            let blocked = s.over_quota(chrono::Utc::now().timestamp());

            let mut waiting: Vec<(i64, Id, Id)> = s
                .downloads
                .values()
                .filter(|d| d.status == Status::Queued && !s.running.contains_key(&d.id))
                .filter(|d| s.resting.get(&d.id).is_none_or(|r| r.until <= Instant::now()))
                .map(|d| (d.position, d.id, d.queue))
                .collect();
            waiting.sort_unstable();
            for (_, id, queue) in waiting {
                let forced = s.forced.contains(&id);
                let room = s.queues.get(&queue).is_some_and(|q| {
                    let active = s.running.keys().filter(|r| s.downloads.get(r).is_some_and(|d| d.queue == queue)).count();
                    q.running && active < q.max_active
                });
                if blocked || !(forced || room) {
                    continue;
                }
                let d = s.downloads.get_mut(&id).expect("listed");
                d.status = Status::Active;
                d.error = None;
                let control = Control::new(self.0.limiter.clone(), d.speed_limit);
                let _ = s.db.update(&s.downloads[&id]);
                s.running.insert(id, control.clone());
                to_start.push((id, control));
            }

            if !blocked {
                let new: Vec<(Id, u64)> = s
                    .downloads
                    .values()
                    .filter(|d| d.status == Status::Done && !s.is_busy(d.id))
                    .filter(|d| d.torrent.as_ref().is_some_and(|t| t.sharing != Sharing::Off))
                    .map(|d| (d.id, d.speed_limit))
                    .collect();
                for (id, limit) in new {
                    let control = Control::new(self.0.limiter.clone(), limit);
                    s.sharing.insert(id, control.clone());
                    to_share.push((id, control));
                }
            }
            // Torrents have a limit of their own inside, so they get their share
            // of the common one by number.
            let (torrents, all) = (s.torrents_running().len() as u64, s.running.len() as u64);
            let limit = s.settings.effective_limit();
            let share = if limit == 0 { 0 } else { (limit * torrents.max(1) / all.max(1)).clamp(1, limit) };
            self.0.swarm.set_limits(share, s.settings.torrents.upload_limit);

            let empty: Vec<Id> = s
                .worked
                .iter()
                .copied()
                .filter(|q| !s.downloads.values().any(|d| d.queue == *q && (d.is_waiting_or_active() || s.early.contains_key(&d.id))))
                .collect();
            let is_idle = !s.is_working();
            for q in empty {
                let after = s.queues.get(&q).map_or(AfterQueue::Nothing, |q| q.after);
                // What would end the other downloads has to wait for them.
                if after == AfterQueue::Nothing || is_idle {
                    s.worked.remove(&q);
                    events.push(Event::QueueFinished(q, after));
                }
            }
        }
        let started = !to_start.is_empty();
        for (id, control) in to_start {
            let m = self.clone();
            tokio::spawn(async move { m.run(id, control).await });
        }
        for (id, control) in to_share {
            let m = self.clone();
            tokio::spawn(async move { m.share(id, control).await });
        }
        events.into_iter().for_each(|e| self.send(e));
        if started {
            self.send(Event::Changed);
        }
        true
    }

    async fn run(&self, id: Id, control: Arc<Control>) {
        let result = match self.0.state.lock().downloads.get(&id).cloned() {
            None => Err(EngineError::Cancelled.into()),
            Some(d) => Ok(d),
        };
        let result = match result {
            Ok(d) if d.kind == Kind::Video => self.run_video(&d, &control).await.map_err(Error::from),
            Ok(d) if d.kind == Kind::Site => self.run_site(&d, &control).await,
            Ok(d) if d.kind == Kind::Torrent => self.run_torrent(&d, &control).await,
            Ok(d) => match self.run_file(&d, control).await {
                Ok(Ended::Saved(name)) => Ok(name),
                Ok(Ended::Torrent(t)) => self.become_torrent(id, &t),
                Err(e) => Err(e.into()),
            },
            Err(e) => Err(e),
        };
        self.settle(id, result);
    }

    async fn run_file(&self, d: &Download, control: Arc<Control>) -> minzal_engine::Result<Ended> {
        let net = self.net();
        let job = {
            let s = self.0.state.lock();
            let fits = |r: &&ResumeState| d.inside.as_ref().is_none_or(|w| w.size == r.size);
            Job {
                urls: d.urls.iter().map(|u| engine_url(u)).collect::<Result<_, _>>()?,
                options: s.options(d),
                max_connections: d.max_connections.unwrap_or(s.settings.max_connections).clamp(1, 64),
                // About ten seconds. After that it rests and tries again.
                max_retries: 6,
                max_request: None,
                resume: s.resume.get(&d.id).filter(fits).cloned(),
                skip: d.inside.as_ref().map(|w| w.skip.clone()).unwrap_or_default(),
            }
        };
        let observer = Arc::new(Watcher { inner: self.0.clone(), id: d.id });
        let done = minzal_engine::run(&net, job, observer, control.clone()).await?;
        // Its name and folder may still be a question.
        while self.0.state.lock().early.contains_key(&d.id) {
            if control.cancel.is_cancelled() {
                return Err(EngineError::Cancelled);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let now = self.0.state.lock().downloads.get(&d.id).cloned().ok_or(EngineError::Cancelled)?;
        let m = self.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(w) = &now.inside {
                let (name, saved, size) =
                    unpack::take_out(&done.part_path, w, &now.dir, &now.name).map_err(|e| EngineError::Disk(e.to_string()))?;
                if let Some(d) = m.0.state.lock().downloads.get_mut(&now.id) {
                    d.inside = Some(Wanted { saved, ..w.clone() });
                    d.size = Some(size);
                }
                return Ok(Ended::Saved(name));
            }
            if let Some(sum) = &now.checksum {
                checksum::verify(&done.part_path, sum)?;
            }
            let is_torrent = Path::new(&now.name).extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
            if is_torrent && let Ok(t) = torrent::read(&done.part_path).and_then(Torrent::parse) {
                files::remove_part(&done.part_path);
                return Ok(Ended::Torrent(Box::new(t)));
            }
            files::finish(&done.part_path, &now.dir, &now.name)
                .map(Ended::Saved)
                .map_err(|e| EngineError::Disk(e.to_string()))
        })
        .await
        .map_err(|e| EngineError::Disk(e.to_string()))?
    }

    async fn run_video(&self, d: &Download, control: &Control) -> minzal_engine::Result<String> {
        let url = engine_url(&d.urls[0])?;
        let options = self.0.state.lock().options(d);
        let guess = if d.name.is_empty() { video_name(&url) } else { d.name.clone() };
        self.run_stream(d, &guess, &url, &options, control).await
    }

    /// The folder for the pieces of a video. It is remembered as the part, so
    /// that they survive a pause.
    fn work_folder(&self, id: Id, name: &str, extension: &str) -> minzal_engine::Result<PathBuf> {
        let mut s = self.0.state.lock();
        let work = match s.resume.get(&id) {
            Some(r) => r.part_path.clone(),
            None => {
                let d = s.downloads.get(&id).ok_or(EngineError::Cancelled)?;
                let wanted = if d.name_is_chosen { &d.name } else { name };
                let wanted = format!("{}.{extension}", strip_video_extension(wanted));
                let (dir, name) = s.place_as(id, &wanted, &wanted)?;
                let part = files::part_path(&dir, &name);
                let state = ResumeState {
                    part_path: part.clone(),
                    size: 0,
                    identity: Default::default(),
                    done: Default::default(),
                };
                let _ = s.db.save_progress(id, Some(&state));
                s.resume.insert(id, state);
                part
            }
        };
        drop(s);
        std::fs::create_dir_all(&work).map_err(|e| EngineError::Disk(e.to_string()))?;
        self.send(Event::Changed);
        Ok(work)
    }

    async fn run_stream(
        &self,
        d: &Download,
        name: &str,
        url: &Url,
        options: &RequestOptions,
        control: &Control,
    ) -> minzal_engine::Result<String> {
        let work = self.work_folder(d.id, name, "mp4")?;
        let video = hls::run(&self.net(), url, options, d.max_height, &work, control).await?;
        // For sites the other programs are fetched too, so this one may be.
        if video.audio.is_some() && d.kind == Kind::Site {
            self.say(d, control, "Joining picture and sound".into());
            let got = or_cancel(control, self.0.sites.tools.prepare_ffmpeg(&self.net())).await?;
            if let Err(e) = got {
                tracing::warn!("the sound stays apart: {e}");
            }
        }
        let now = self.0.state.lock().downloads.get(&d.id).cloned().ok_or(EngineError::Cancelled)?;
        let ffmpeg = self.0.sites.tools.ffmpeg();
        tokio::task::spawn_blocking(move || {
            let disk = |e: std::io::Error| EngineError::Disk(e.to_string());
            let stem = strip_video_extension(&now.name).to_string();
            let mut file = video.path.clone();
            let mut extension = video.extension;
            // With ffmpeg installed the result is one ordinary MP4. Without it
            // the video still plays, and separate sound is saved next to it.
            let merged = work.join("merged.mp4");
            let tracks: Vec<&Path> = std::iter::once(&video.path).chain(&video.audio).map(|p| p.as_path()).collect();
            if (video.audio.is_some() || extension == "ts") && process::join(&ffmpeg, &tracks, &merged) {
                (file, extension) = (merged, "mp4");
            } else if let Some(audio) = &video.audio {
                files::finish(audio, &now.dir, &format!("{stem}.sound.m4a")).map_err(disk)?;
            }
            let name = files::finish(&file, &now.dir, &format!("{stem}.{extension}")).map_err(disk)?;
            files::remove_part(&work);
            Ok(name)
        })
        .await
        .map_err(|e| EngineError::Disk(e.to_string()))?
    }

    /// Downloads a video from the page it is shown on.
    async fn run_site(&self, d: &Download, control: &Arc<Control>) -> Result<String> {
        let sites = &self.0.sites;
        let url = parse_url(&d.urls[0])?;
        let choice = Choice { height: d.max_height, sound_only: d.sound_only };
        let say = |text: String| self.say(d, control, text);
        let mut tries = 0;
        let (work, extension, tracks, page) = loop {
            say(match sites.ready() {
                true => format!("Asking {} where the video is", url.host_str().unwrap_or("the site")),
                false => "Getting yt-dlp, the program that finds the video. Only the first time".into(),
            });
            let page = sites.look_up(&self.access(&d.secrets.headers), &url, d.item, tries > 0, &control.cancel).await?;
            if !page.entries.is_empty() {
                return Err(Error::Other(format!("This page has {} videos. Add it in the window to choose", page.entries.len())));
            }
            let picked = page.pick(choice).ok_or_else(|| Error::Other("There is no video on this page".into()))?;
            let (parts, extension) = match picked {
                Picked::Files { parts, extension } => (parts, extension),
                Picked::Stream { url, options } => {
                    let name = self.run_stream(d, &page.title, &url, &options, control).await?;
                    if let Some((ending, text)) = self.subtitles(d, &page, control).await? {
                        let dir = self.0.state.lock().downloads.get(&d.id).ok_or(EngineError::Cancelled)?.dir.clone();
                        let full = format!("{}.{ending}", strip_video_extension(&name));
                        let part = files::part_path(&dir, &full);
                        std::fs::write(&part, text)?;
                        files::finish(&part, &dir, &full)?;
                    }
                    return Ok(name);
                }
            };
            let work = self.work_folder(d.id, &page.title, extension)?;
            // Joining needs room for the parts and the result at once.
            let needed = parts.iter().filter_map(|p| p.size).sum::<u64>() * if parts.len() > 1 { 2 } else { 1 };
            if let Some(free) = minzal_engine::free_space(&work)
                && free.saturating_add(d.done) < needed
            {
                return Err(EngineError::DiskFull { needed, free }.into());
            }
            let connections = d.max_connections.unwrap_or(self.settings().max_connections);
            let news = |total| self.keep_total(d.id, &work, total);
            match site::files::download(&self.net(), &parts, &work, connections, control, news).await {
                Ok(tracks) => break (work, extension, tracks, page),
                // The addresses are only good for a while. New ones continue
                // where the old ones stopped.
                Err(EngineError::Status(401 | 403 | 404 | 410) | EngineError::AuthRequired) if tries < 2 => tries += 1,
                Err(e) => return Err(e.into()),
            }
        };
        if tracks.len() > 1 {
            say("Joining picture and sound".into());
            or_cancel(control, sites.tools.prepare_ffmpeg(&self.net())).await??;
        }
        let subtitles = self.subtitles(d, &page, control).await?;
        let now = self.0.state.lock().downloads.get(&d.id).cloned().ok_or(EngineError::Cancelled)?;
        let ffmpeg = sites.tools.ffmpeg();
        let save = move || {
            let file = match &tracks[..] {
                [only] => only.clone(),
                _ => {
                    let joined = work.join(format!("joined.{extension}"));
                    let tracks: Vec<&Path> = tracks.iter().map(PathBuf::as_path).collect();
                    if !process::join(&ffmpeg, &tracks, &joined) {
                        return Err(Error::Other("Picture and sound could not be joined".into()));
                    }
                    joined
                }
            };
            let name = files::finish(&file, &now.dir, &format!("{}.{extension}", strip_video_extension(&now.name)))?;
            if let Some((ending, text)) = subtitles {
                // Players find them by the name of the video.
                let part = work.join("subtitles");
                std::fs::write(&part, text)?;
                files::finish(&part, &now.dir, &format!("{}.{ending}", strip_video_extension(&name)))?;
            }
            files::remove_part(&work);
            Ok(name)
        };
        tokio::task::spawn_blocking(save).await.map_err(|e| Error::Other(e.to_string()))?
    }

    /// Tells what is being done where the problem would be.
    fn say(&self, d: &Download, control: &Control, text: String) {
        let now = control.snapshot();
        control.publish(Progress {
            size: now.size.or(d.size),
            done: now.done.max(d.done),
            received: now.received,
            problem: Some(text),
            ..Default::default()
        });
    }

    /// The end of the file name and the text of the chosen subtitles. Without
    /// them the video is still worth having.
    async fn subtitles(&self, d: &Download, page: &site::Page, control: &Control) -> Result<Option<(String, Vec<u8>)>> {
        let Some(key) = &d.subtitles else { return Ok(None) };
        self.say(d, control, "Getting the subtitles".into());
        let got = or_cancel(control, page.fetch_subtitles(&self.net(), key)).await?;
        if let Err(e) = &got {
            tracing::warn!("no subtitles: {e}");
            if let Some(d) = self.0.state.lock().downloads.get_mut(&d.id) {
                d.error = Some(match e {
                    // YouTube did this with a translation by machine.
                    EngineError::Busy { .. } => "The video is saved, but the site refuses to give out these subtitles. Another language may work".into(),
                    e => format!("The video is saved, but its subtitles could not be downloaded: {e}"),
                });
            }
        }
        Ok(got.ok())
    }

    /// Notes how far the files of a video are, for the list and the next start.
    fn keep_total(&self, id: Id, work: &Path, total: site::files::Total) {
        let mut s = self.0.state.lock();
        let mut done = minzal_engine::RangeSet::new();
        total.done.iter().for_each(|(start, end)| done.insert(*start..*end));
        if let Some(d) = s.downloads.get_mut(&id) {
            d.done = done.len();
            d.size = total.size.or(d.size);
            d.resumable = true;
            let _ = s.db.update(&s.downloads[&id]);
            let state = ResumeState { part_path: work.into(), size: total.size.unwrap_or(0), identity: Default::default(), done };
            let _ = s.db.save_progress(id, Some(&state));
            s.resume.insert(id, state);
        }
    }

    /// Turns the download of a `.torrent` file into one of its contents.
    fn become_torrent(&self, id: Id, t: &Torrent) -> Result<String> {
        self.torrents_allowed()?;
        let mut s = self.0.state.lock();
        if s.in_use(&t.hash).is_some() {
            return Err(Error::Other("This torrent is already in the list".into()));
        }
        self.0.swarm.save(t)?;
        s.resume.remove(&id);
        let _ = s.db.save_progress(id, None);
        let d = s.downloads.get_mut(&id).ok_or(EngineError::Cancelled)?;
        d.kind = Kind::Torrent;
        d.urls = vec![t.magnet()];
        d.name = t.name.clone();
        d.name_is_chosen = false;
        d.size = Some(t.size());
        d.done = 0;
        d.torrent = Some(TorrentState { hash: t.hash.clone(), ..Default::default() });
        // Goes back to its queue and starts again as a torrent.
        Err(EngineError::Cancelled.into())
    }

    fn files_of(&self, d: &Download, t: &TorrentState, contents: &Torrent) -> Files {
        Files::new(contents, t.only.as_deref(), &d.path(), self.0.swarm.edges(&t.hash))
    }

    async fn run_torrent(&self, d: &Download, control: &Control) -> Result<String> {
        self.torrents_allowed()?;
        let mut state = d.torrent.clone().unwrap_or_default();
        let link = Magnet::parse(&d.urls[0])?;
        let contents = match self.0.swarm.load(&state.hash) {
            Some(t) => t,
            None => {
                control.publish(Progress {
                    problem: Some("Looking for people who know what is in this torrent".into()),
                    ..Default::default()
                });
                let t = self.0.swarm.look_up(&link, &control.cancel).await?;
                self.0.swarm.save(&t)?;
                t
            }
        };
        if !state.placed {
            self.place_torrent(d.id, &contents)?;
            state.placed = true;
        }
        let d = self.0.state.lock().downloads.get(&d.id).cloned().ok_or(EngineError::Cancelled)?;
        self.send(Event::Changed);
        let missing = d.size.unwrap_or(0).saturating_sub(d.done);
        if let Some(free) = minzal_engine::free_space(&d.dir)
            && free < missing
        {
            return Err(EngineError::DiskFull { needed: missing, free }.into());
        }
        let job = torrent::Job {
            torrent: &contents,
            only: state.only.clone(),
            files: Box::new(|| self.files_of(&d, &state, &contents)),
            peers: link.peers,
            done: d.done,
            until: Box::new(|finished, _| finished),
        };
        self.0.swarm.run(&job, control).await?;
        let files = self.files_of(&d, &state, &contents);
        let name = tokio::task::spawn_blocking(move || files.finish())
            .await
            .map_err(|e| EngineError::Disk(e.to_string()))?
            .map_err(|e| EngineError::Disk(e.to_string()))?;
        let now = Download { name: name.clone(), ..d.clone() };
        self.0.swarm.restamp(&state.hash, &self.files_of(&now, &state, &contents));
        Ok(name)
    }

    /// Settles name, category and folder of a torrent and claims the place.
    fn place_torrent(&self, id: Id, contents: &Torrent) -> Result<()> {
        let mut s = self.0.state.lock();
        let d = s.downloads.get_mut(&id).ok_or(EngineError::Cancelled)?;
        let state = d.torrent.as_mut().ok_or(EngineError::Cancelled)?;
        let size = contents.size_of(state.only.as_deref());
        // The largest file says best what a whole folder is about.
        let largest = contents.wanted(state.only.as_deref()).max_by_key(|(_, f)| f.size);
        let kind = largest.map(|(_, f)| f.path.to_string_lossy().into_owned()).unwrap_or_default();
        state.placed = true;
        d.size = Some(size);
        let wanted = if d.name_is_chosen { d.name.clone() } else { contents.name.clone() };
        let (dir, name) = s.place_as(id, &wanted, &kind)?;
        let claimed = if contents.single {
            std::fs::File::create_new(files::part_path(&dir, &name)).map(drop)
        } else {
            std::fs::create_dir(dir.join(&name))
        };
        Ok(claimed.map_err(|e| EngineError::Disk(e.to_string()))?)
    }

    /// Gives a finished torrent to others until enough was sent.
    async fn share(&self, id: Id, control: Arc<Control>) {
        let work = async {
            self.torrents_allowed()?;
            let d = self.0.state.lock().downloads.get(&id).cloned().ok_or(EngineError::Cancelled)?;
            let state = d.torrent.clone().unwrap_or_default();
            let gone = || Error::Other("The torrent's details are gone".into());
            let contents = self.0.swarm.load(&state.hash).ok_or_else(gone)?;
            let size = contents.size_of(state.only.as_deref());
            if !d.path().exists() {
                return Err(Error::Other("The files are gone".into()));
            }
            let enough = |finished: bool, sent: u64| {
                let ratio = self.0.state.lock().settings.torrents.share_ratio;
                let reached = (state.sent + sent) as f64 >= ratio * size as f64;
                // Files that were changed since cannot be shared, and must not
                // be downloaded again without being asked.
                !finished || (state.sharing == Sharing::Share && reached)
            };
            let job = torrent::Job {
                torrent: &contents,
                only: state.only.clone(),
                files: Box::new(|| self.files_of(&d, &state, &contents)),
                peers: Magnet::parse(&d.urls[0]).map(|m| m.peers).unwrap_or_default(),
                done: size,
                until: Box::new(enough),
            };
            self.0.swarm.run(&job, &control).await
        };
        let result = work.await;
        {
            let mut s = self.0.state.lock();
            s.sharing.remove(&id);
            let sent = control.snapshot().sent;
            s.count_bytes(id, 0, sent);
            s.counted.remove(&id);
            if let Some(t) = s.downloads.get_mut(&id).and_then(|d| d.torrent.as_mut()) {
                t.sent += sent;
                match result {
                    // Whoever cancelled it already decided what comes next.
                    Err(Error::Engine(EngineError::Cancelled)) => {}
                    Ok(()) => t.sharing = Sharing::Off,
                    Err(e) => {
                        tracing::info!(id, "sharing ended: {e}");
                        t.sharing = Sharing::Off;
                    }
                }
                let _ = s.db.update(&s.downloads[&id]);
            }
        }
        self.changed();
    }

    /// Records how a transfer ended.
    fn settle(&self, id: Id, result: Result<String>) {
        let mut event = None;
        let mut command = None;
        {
            let mut s = self.0.state.lock();
            let snapshot = s.running.remove(&id).map(|c| c.snapshot()).unwrap_or_default();
            s.count_bytes(id, snapshot.received, snapshot.sent);
            s.save_traffic();
            s.counted.remove(&id);
            let closing = s.closing;
            let ratio = s.settings.torrents.share_ratio;
            let result = match result {
                Err(e) if s.rest(id, &e, snapshot.received > 0) => Err(EngineError::Cancelled.into()),
                r => r,
            };
            if let Some(d) = s.downloads.get_mut(&id) {
                match result {
                    Ok(name) => {
                        d.name = name;
                        d.status = Status::Done;
                        d.finished = Some(chrono::Utc::now().timestamp());
                        if let Some(t) = &mut d.torrent {
                            t.sharing = if ratio > 0.0 { Sharing::Share } else { Sharing::Off };
                        } else if d.inside.is_none() {
                            d.size = std::fs::metadata(d.path()).ok().map(|m| m.len()).or(d.size);
                        }
                        d.done = d.size.unwrap_or(0);
                        d.secrets = Default::default();
                        command = Some(d.path());
                        event = Some(Event::Finished(id));
                        s.resume.remove(&id);
                        let _ = s.db.save_progress(id, None);
                        let _ = s.db.forget_secrets(id);
                    }
                    Err(Error::Engine(EngineError::Cancelled)) => {
                        // `status` already says what the user wants.
                        if d.status == Status::Active && !closing {
                            d.status = Status::Queued;
                        }
                    }
                    Err(e) => {
                        tracing::info!(id, "failed: {e}");
                        d.status = Status::Failed;
                        d.error = Some(e.to_string());
                        event = Some(Event::Failed(id));
                    }
                }
            }
            if let Some(d) = s.downloads.get_mut(&id)
                && let Some(t) = &mut d.torrent
            {
                t.sent += snapshot.sent;
                if d.status != Status::Done && snapshot.size.is_some() {
                    d.done = snapshot.done;
                }
            }
            if event.is_some() {
                let queue = s.downloads.get(&id).map(|d| d.queue);
                s.worked.extend(queue);
                s.forced.remove(&id);
                s.resting.remove(&id);
            }
            if let Some(d) = s.downloads.get(&id) {
                let _ = s.db.update(d);
            }
            // The answer starts it again, so there is nothing to report.
            if s.early.contains_key(&id) {
                event = None;
            }
            let line = s.settings.finished_command.clone();
            command = command.filter(|_| !line.trim().is_empty());
            if let Some(path) = &command {
                run_command(&line, path);
            }
        }
        if let Some(e) = event {
            self.send(e);
        }
        self.changed();
    }
}

impl State {
    fn view(&self, d: &Download) -> View {
        let mut live = self.running.get(&d.id).or(self.sharing.get(&d.id)).map(|c| c.snapshot());
        let saved = || self.resume.get(&d.id).map(|r| r.done.iter().map(|r| (r.start, r.end)).collect());
        let mut segments_done = live.as_ref().and_then(|l| l.done_ranges.clone()).or_else(saved).unwrap_or_default();
        if let Some(w) = &d.inside {
            // As if the parts that are left out did not exist.
            let shift = |at: u64| at - w.skip.len_before(at);
            segments_done = segments_done.into_iter().map(|(a, b)| (shift(a), shift(b))).filter(|(a, b)| a < b).collect();
            if let Some(l) = live.as_mut().filter(|l| l.size == Some(w.size)) {
                l.size = Some(w.amount());
                l.done = l.done.saturating_sub(w.skip.len());
                for s in &mut l.segments {
                    (s.start, s.pos, s.end) = (shift(s.start), shift(s.pos), shift(s.end));
                }
            }
        }
        View { segments_done, live, held_by: self.held_by(d), download: d.clone() }
    }

    fn insert(&mut self, mut d: Download, start: Start) -> Result<Id> {
        d.position = self.downloads.values().map(|d| d.position).max().unwrap_or(0) + 1;
        d.id = self.db.insert(&d)?;
        if start == Start::Now {
            self.forced.insert(d.id);
        }
        let id = d.id;
        self.downloads.insert(id, d);
        Ok(id)
    }

    /// Lets a download that lost its connection wait for the next try. Returns
    /// false if there is no point in another one.
    fn rest(&mut self, id: Id, error: &Error, moved: bool) -> bool {
        let Error::Engine(cause) = error else { return false };
        let is_line = matches!(cause, EngineError::Network(_) | EngineError::Stalled | EngineError::Busy { .. } | EngineError::Status(500..=599));
        let Some(d) = self.downloads.get_mut(&id).filter(|d| is_line && d.status == Status::Active) else { return false };
        let tries = self.resting.get(&id).filter(|_| !moved).map_or(0, |r| r.tries);
        if tries >= if d.done > 0 { MOST_TRIES } else { TRIES_AT_FIRST } {
            return false;
        }
        let wait = RESTS[tries.min(RESTS.len() - 1)];
        d.error = Some(format!("{cause}. Trying again every {}", if wait < 60 { "few seconds" } else { "minute" }));
        self.resting.insert(id, Resting { until: Instant::now() + Duration::from_secs(wait), tries: tries + 1 });
        true
    }

    /// Whether something is downloading, or is going to without any help.
    fn is_working(&self) -> bool {
        let starts = |d: &Download| {
            d.status == Status::Queued && (self.forced.contains(&d.id) || self.queues.get(&d.queue).is_some_and(|q| q.running))
        };
        !self.running.is_empty() || self.downloads.values().any(|d| starts(d) || self.early.contains_key(&d.id))
    }

    /// Goes before the user stops these or puts them elsewhere. A queue that is
    /// empty because of that is not finished, so the computer must stay on.
    fn take_from_queues(&mut self, ids: &[Id]) {
        let (taken, others): (Vec<&Download>, Vec<&Download>) =
            self.downloads.values().filter(|d| d.is_waiting_or_active()).partition(|d| ids.contains(&d.id));
        if taken.is_empty() {
            return;
        }
        if others.is_empty() {
            self.worked.clear();
        }
        for d in taken {
            self.worked.remove(&d.queue);
        }
    }

    /// When downloading goes on, if the allowance is used up.
    fn quota_ends(&self) -> Option<i64> {
        let q = self.settings.quota.as_ref()?;
        let is_used = self.quota.bytes >= q.megabytes.saturating_mul(1 << 20);
        is_used.then(|| self.quota.since + i64::from(q.hours) * 3600)
    }

    fn held_by(&self, d: &Download) -> Option<String> {
        if d.status != Status::Queued {
            return None;
        }
        if let Some(at) = self.quota_ends() {
            let at = chrono::DateTime::from_timestamp(at, 0)?.with_timezone(&chrono::Local);
            let is_today = at.date_naive() == chrono::Local::now().date_naive();
            return Some(format!("Your data limit is used up. Continues {}", at.format(if is_today { "at %H:%M" } else { "on %-d %B at %H:%M" })));
        }
        let q = self.queues.get(&d.queue).filter(|q| !q.running && !self.forced.contains(&d.id))?;
        Some(match q.schedule {
            Some(_) => format!("The queue {} is closed now and opens by its schedule", q.name),
            None => format!("The queue {} is stopped", q.name),
        })
    }

    fn is_busy(&self, id: Id) -> bool {
        self.running.contains_key(&id) || self.sharing.contains_key(&id)
    }

    /// False while the user is asked about it, or has removed it.
    fn is_listed(&self, id: Id) -> bool {
        self.early.get(&id) != Some(&Early::Asked) && !self.leaving.contains_key(&id)
    }

    /// The entry that is downloading or sharing this torrent, or is going to.
    fn in_use(&self, hash: &str) -> Option<Id> {
        let uses = |d: &&Download| {
            d.torrent.as_ref().is_some_and(|t| t.hash == hash && (d.status != Status::Done || t.sharing != Sharing::Off))
        };
        self.downloads.values().filter(|d| !self.leaving.contains_key(&d.id)).find(uses).map(|d| d.id)
    }

    fn torrents_running(&self) -> Vec<Id> {
        let is_torrent = |id: &&Id| self.downloads.get(id).is_some_and(|d| d.kind == Kind::Torrent);
        self.running.keys().chain(self.sharing.keys()).filter(is_torrent).copied().collect()
    }

    fn stop(&self, id: Id) {
        for c in [&self.running, &self.sharing].into_iter().filter_map(|m| m.get(&id)) {
            c.cancel.cancel();
        }
    }

    fn set_running(&mut self, id: Id, running: bool) -> Result<()> {
        let Some(q) = self.queues.get_mut(&id) else { return Ok(()) };
        q.running = running;
        self.db.update_queue(q)?;
        if !running {
            for d in self.downloads.values().filter(|d| d.queue == id && !self.forced.contains(&d.id)) {
                self.stop(d.id);
            }
        }
        Ok(())
    }

    fn apply_schedules(&mut self, now: chrono::NaiveDateTime) -> Result<()> {
        let changes: Vec<(Id, bool)> = self
            .queues
            .values()
            .filter_map(|q| Some((q.id, q.schedule.as_ref()?.is_open(now))))
            .filter(|(id, open)| self.was_open.get(id) != Some(open))
            .collect();
        for (id, open) in changes {
            self.was_open.insert(id, open);
            self.set_running(id, open)?;
        }
        Ok(())
    }

    /// Counts new traffic, and stops everything once the allowance is used up.
    fn over_quota(&mut self, now: i64) -> bool {
        let moved = |(id, c): (&Id, &Arc<Control>)| {
            let s = c.snapshot();
            (*id, s.received, s.sent)
        };
        let live: Vec<(Id, u64, u64)> = self.running.iter().chain(&self.sharing).map(moved).collect();
        for (id, received, sent) in live {
            self.count_bytes(id, received, sent);
        }
        if self.traffic.saved.elapsed() > Duration::from_secs(60) {
            self.save_traffic();
        }
        let Some(quota) = self.settings.quota else { return false };
        // A clock that was set back must not make this last for longer.
        if !(0..i64::from(quota.hours) * 3600).contains(&(now - self.quota.since)) {
            self.quota = QuotaUse { since: now, bytes: 0 };
        }
        // This runs every second, also while nothing is downloading.
        if self.saved_quota != Some(self.quota) && self.db.set("quota", &self.quota).is_ok() {
            self.saved_quota = Some(self.quota);
        }
        let over = self.quota_ends().is_some();
        if over {
            self.running.values().chain(self.sharing.values()).for_each(|c| c.cancel.cancel());
        }
        over
    }

    fn count_bytes(&mut self, id: Id, received: u64, sent: u64) {
        let before = self.counted.insert(id, (received, sent)).unwrap_or_default();
        let new = received.saturating_sub(before.0);
        self.quota.bytes += new + sent.saturating_sub(before.1);
        if new > 0 {
            *self.traffic.days.entry(today()).or_default() += new;
        }
    }

    fn save_sign_ins(&self) -> Result<()> {
        let text = serde_json::to_vec(&self.sign_ins)?;
        let sealed = crate::secret::protect(&text).ok_or_else(|| Error::Other("Windows could not encrypt the sign-in, so it is not saved".into()))?;
        self.db.set("sign-ins", &sealed)
    }

    fn save_traffic(&mut self) {
        self.traffic.saved = Instant::now();
        let oldest = today() - DAYS;
        self.traffic.days.retain(|day, _| *day > oldest);
        if let Err(e) = self.db.set("traffic", &self.traffic.days) {
            tracing::warn!("could not save the amount of traffic: {e}");
        }
    }

    fn build(&self, new: &NewDownload, url: Url) -> Download {
        let queue = new.queue.filter(|q| self.queues.contains_key(q));
        let name = new.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
        let is_playlist = url.path().to_ascii_lowercase().ends_with(".m3u8");
        let kind = match () {
            _ if new.site || site::is_video_page(&url) => Kind::Site,
            _ if new.video || is_playlist => Kind::Video,
            _ => Kind::File,
        };
        Download {
            urls: std::iter::once(url.to_string()).chain(new.mirrors.iter().cloned()).collect(),
            kind,
            name: name.map(minzal_engine::naming::sanitize).unwrap_or_default(),
            name_is_chosen: name.is_some(),
            dir: new.dir.clone().unwrap_or_default(),
            dir_is_chosen: new.dir.is_some(),
            status: if new.start == Start::Later { Status::Paused } else { Status::Queued },
            queue: queue.unwrap_or_else(|| *self.queues.keys().next().expect("never empty")),
            size: new.inside.as_ref().map(Wanted::amount).or(new.size),
            added: chrono::Utc::now().timestamp(),
            referrer: new.referrer.clone(),
            user_agent: new.user_agent.clone(),
            speed_limit: new.speed_limit,
            max_connections: new.max_connections,
            checksum: new.checksum.as_deref().and_then(checksum::normalize),
            max_height: new.max_height,
            sound_only: new.sound_only,
            item: new.item,
            inside: new.inside.clone(),
            subtitles: new.subtitles.clone(),
            secrets: Secrets { headers: new.headers.clone(), credentials: new.credentials.clone() },
            ..Default::default()
        }
    }

    fn options(&self, d: &Download) -> RequestOptions {
        let default_agent = Some(self.settings.user_agent.clone()).filter(|a| !a.is_empty());
        RequestOptions {
            headers: d.secrets.headers.clone(),
            user_agent: d.user_agent.clone().or(default_agent),
            referrer: d.referrer.clone(),
            credentials: d.secrets.credentials.clone().or_else(|| self.sign_ins.get(&site_of(d.urls.first()?)?).cloned()),
        }
    }

    /// Settles name, category and folder, now that the name is known.
    fn place(&mut self, id: Id, suggested: &str) -> minzal_engine::Result<(PathBuf, String)> {
        let d = self.downloads.get(&id).ok_or(EngineError::Cancelled)?;
        if let Some(w) = &d.inside {
            let (name, kind) = w.names(d.name_is_chosen.then_some(d.name.as_str()));
            return self.place_as(id, &name, &kind);
        }
        let wanted = if d.name_is_chosen { d.name.clone() } else { suggested.to_string() };
        self.place_as(id, &wanted, &wanted)
    }

    /// `kind` is a file name whose extension decides the category.
    fn place_as(&mut self, id: Id, wanted: &str, kind: &str) -> minzal_engine::Result<(PathBuf, String)> {
        let (category, dir) = self.settings.categorize(kind);
        let d = self.downloads.get_mut(&id).ok_or(EngineError::Cancelled)?;
        d.category = category;
        if !d.dir_is_chosen {
            d.dir = dir;
        }
        std::fs::create_dir_all(&d.dir).map_err(|e| EngineError::Disk(e.to_string()))?;
        d.name = files::free_name(&d.dir, &files::fit(&d.dir, wanted));
        let placed = (d.dir.clone(), d.name.clone());
        let _ = self.db.update(&self.downloads[&id]);
        Ok(placed)
    }
}

/// Receives news from the engine about one download.
struct Watcher {
    inner: Arc<Inner>,
    id: Id,
}

impl Observer for Watcher {
    fn identified(&self, meta: &Meta) -> minzal_engine::Result<PathBuf> {
        let part = {
            let mut s = self.inner.state.lock();
            let d = s.downloads.get_mut(&self.id).ok_or(EngineError::Cancelled)?;
            let expected = if d.name_is_chosen {
                d.name.clone()
            } else {
                engine_url(&d.urls[0]).ok().and_then(|u| minzal_engine::naming::from_url(&u)).unwrap_or_default()
            };
            d.size = meta.identity.size;
            d.resumable = meta.resumable;
            if let Some(w) = &d.inside {
                if d.size != Some(w.size) {
                    return Err(EngineError::Changed);
                }
                d.size = Some(w.amount());
            }
            let is_page = meta.content_type.as_deref().is_some_and(|t| t.starts_with("text/html"));
            if is_page && !s.settings.categorize(&expected).0.is_empty() {
                return Err(EngineError::Protocol(
                    "a web page instead of the file. The link may have expired, or the site wants you to sign in".into(),
                ));
            }
            if let Some(old) = s.resume.remove(&self.id) {
                files::remove_part(&old.part_path);
            }
            let (dir, name) = s.place(self.id, &meta.filename)?;
            let part = files::part_path(&dir, &name);
            // Claims the name before another download can take it.
            std::fs::File::create_new(&part).map_err(|e| EngineError::Disk(e.to_string()))?;
            // Nothing to go on from yet, but the part has to be found again if
            // this ends early.
            let state = ResumeState { part_path: part.clone(), size: 0, identity: Default::default(), done: Default::default() };
            let _ = s.db.save_progress(self.id, Some(&state));
            s.resume.insert(self.id, state);
            part
        };
        let _ = self.inner.events.send(Event::Changed);
        Ok(part)
    }

    fn checkpoint(&self, state: &ResumeState) {
        let mut s = self.inner.state.lock();
        if let Some(d) = s.downloads.get_mut(&self.id) {
            d.done = d.count(&state.done);
            if let Err(e) = s.db.save_progress(self.id, Some(state)) {
                tracing::warn!("could not save progress: {e}");
            }
            s.resume.insert(self.id, state.clone());
        }
    }
}

/// Another folder would depend on where the app was started.
fn check_folder(new: &NewDownload) -> Result<()> {
    match &new.dir {
        Some(d) if !d.is_absolute() => Err(Error::Other(FULL_PATH.into())),
        _ => Ok(()),
    }
}

const FULL_PATH: &str = "The folder has to be a full path, such as C:\\Downloads";

/// Scheme, host and port, for sites where one can sign in with a password.
fn site_of(url: &str) -> Option<String> {
    let url: Url = url.parse().ok()?;
    let is_known = matches!(url.scheme(), "http" | "https" | "ftp" | "ftps");
    is_known.then_some(())?;
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    Some(format!("{}://{}{port}", url.scheme(), url.host_str()?.to_lowercase()))
}

fn parse_url(text: &str) -> Result<Url> {
    let url = Url::parse(text.trim()).map_err(|_| Error::Other(format!("This is not a web address: {text}")))?;
    if !matches!(url.scheme(), "http" | "https" | "ftp" | "ftps") || !url.has_host() {
        return Err(Error::Other("Only http, https, ftp, ftps and magnet links can be downloaded".into()));
    }
    Ok(url)
}

/// Whether the files in it can be listed before it is downloaded.
pub fn can_look_inside(meta: &Meta) -> bool {
    let is_zip = inside::is_zip(&meta.filename) || meta.content_type.as_deref() == Some("application/zip");
    is_zip && meta.resumable && meta.identity.size.is_some_and(|s| s > 0)
}

fn is_torrent_file(meta: &Meta) -> bool {
    meta.content_type.as_deref().is_some_and(|t| t.starts_with("application/x-bittorrent"))
        || meta.filename.to_ascii_lowercase().ends_with(".torrent")
}

fn swarm_options(s: &Settings) -> torrent::Options {
    let url = s.proxy_url.trim();
    let socks = s.proxy_mode == ProxyMode::Custom && (url.starts_with("socks5://") || url.starts_with("socks5h://"));
    torrent::Options {
        port: s.torrents.port,
        open_port: s.torrents.open_port,
        discover: s.torrents.discover,
        proxy: socks.then(|| url.to_string()),
    }
}

fn engine_url(text: &str) -> minzal_engine::Result<Url> {
    Url::parse(text).map_err(|e| EngineError::BadUrl(e.to_string()))
}

fn proxy_of(s: &Settings) -> Proxy {
    match s.proxy_mode {
        ProxyMode::System => Proxy::System,
        ProxyMode::None => Proxy::Direct,
        ProxyMode::Custom => Proxy::Url(s.proxy_url.trim().to_string()),
    }
}

/// `https://v/films/desert/master.m3u8` is better called "desert" than "master".
fn video_name(url: &Url) -> String {
    let parts: Vec<_> = url.path_segments().into_iter().flatten().filter(|s| !s.is_empty()).collect();
    let dull = |s: &str| {
        let s = strip_video_extension(s).to_ascii_lowercase();
        ["master", "index", "playlist", "video", "manifest", "main", "prog_index"].contains(&s.as_str())
    };
    let pick = parts.iter().rev().find(|s| !dull(s)).copied().unwrap_or("video");
    minzal_engine::naming::sanitize(&percent_encoding::percent_decode_str(pick).decode_utf8_lossy())
}

/// Gives up on some work as soon as the download is stopped.
async fn or_cancel<T>(control: &Control, work: impl Future<Output = T>) -> minzal_engine::Result<T> {
    tokio::select! {
        r = work => Ok(r),
        _ = control.cancel.cancelled() => Err(EngineError::Cancelled),
    }
}

fn strip_video_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, ext)) if ["m3u8", "mp4", "ts", "mkv", "webm", "m4a", "mka", "mp3"].contains(&ext.to_ascii_lowercase().as_str()) => stem,
        _ => name,
    }
}

fn run_command(line: &str, file: &Path) {
    let mut words = split_command(line).into_iter();
    let Some(program) = words.next() else { return };
    let mut c = std::process::Command::new(program);
    // The name comes from a server, so it is passed as one argument and never
    // through a shell.
    for w in words {
        match w.split_once("{file}") {
            Some((before, after)) => {
                let mut arg = std::ffi::OsString::from(before);
                arg.push(file);
                arg.push(after);
                c.arg(arg);
            }
            None => {
                c.arg(w);
            }
        }
    }
    process::hide_window(&mut c);
    if let Err(e) = c.stdin(std::process::Stdio::null()).spawn() {
        tracing::warn!("could not run the finished command: {e}");
    }
}

/// Splits at spaces, except inside double quotes.
fn split_command(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let (mut word, mut quoted, mut any) = (String::new(), false, false);
    for c in line.chars() {
        match c {
            '"' => (quoted, any) = (!quoted, true),
            ' ' if !quoted => {
                if any {
                    words.push(std::mem::take(&mut word));
                    any = false;
                }
            }
            _ => {
                word.push(c);
                any = true;
            }
        }
    }
    if any {
        words.push(word);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_split_like_people_expect() {
        assert_eq!(split_command(r#""C:\Program Files\x.exe" -f "{file}"  -q"#), [r"C:\Program Files\x.exe", "-f", "{file}", "-q"]);
        assert!(split_command("  ").is_empty());
    }

    #[test]
    fn video_names() {
        let n = |u: &str| video_name(&u.parse().unwrap());
        assert_eq!(n("https://v/films/desert%20sun/master.m3u8"), "desert sun");
        assert_eq!(n("https://v/index.m3u8"), "video");
    }
}
