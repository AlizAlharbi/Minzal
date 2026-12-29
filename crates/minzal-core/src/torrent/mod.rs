//! BitTorrent. `librqbit` speaks the protocol. This module decides when it
//! runs, where files go, and what survives a restart.
//!
//! Nothing here runs, listens or sends anything until the first torrent starts,
//! and it all stops again soon after the last one.

mod meta;
mod store;

pub use meta::{Magnet, Torrent, TorrentFile, is_magnet, read};
pub(crate) use meta::MAX_FILE;
pub(crate) use store::Files;

use crate::{Error, Result};
use minzal_engine::{Control, Error as EngineError, Progress};
use librqbit::dht::DhtPersistenceConfig;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, Api, ConnectionOptions, DhtSessionConfig, ListenerOptions,
    ManagedTorrent, ManagedTorrentState, Session, SessionOptions, SessionPersistenceConfig,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The session ends this long after its last torrent.
const LINGER: Duration = Duration::from_secs(30);
const REFRESH: Duration = Duration::from_millis(250);

/// How to reach other people. A change needs a new session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Options {
    pub port: u16,
    /// Ask the router to let others in.
    pub open_port: bool,
    /// Find people without a tracker, on the internet and in the local network.
    pub discover: bool,
    /// Address of a SOCKS5 proxy. Everything that could go around it is off.
    pub proxy: Option<String>,
}

/// One torrent to be downloaded or shared.
pub(crate) struct Job<'a> {
    pub torrent: &'a Torrent,
    pub only: Option<Vec<usize>>,
    pub files: Box<dyn Fn() -> Files + Send + Sync + 'a>,
    pub peers: Vec<SocketAddr>,
    /// Shown until the files have been looked at.
    pub done: u64,
    /// Ends the job. Gets whether everything is there and how much was sent.
    pub until: Box<dyn Fn(bool, u64) -> bool + Send + Sync + 'a>,
}

/// All torrents together. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Swarm(Arc<Inner>);

struct Inner {
    dir: PathBuf,
    options: Mutex<Options>,
    /// Bytes per second, 0 for no limit.
    download_limit: AtomicU64,
    upload_limit: AtomicU64,
    live: tokio::sync::Mutex<Option<Live>>,
    users: AtomicUsize,
    idle_since: Mutex<Instant>,
    /// People met while a magnet link was looked up, by torrent.
    met: Mutex<HashMap<String, Vec<SocketAddr>>>,
}

struct Live {
    session: Arc<Session>,
    options: Options,
}

/// Keeps the session alive.
struct Visit {
    swarm: Arc<Inner>,
    session: Arc<Session>,
}

impl Drop for Visit {
    fn drop(&mut self) {
        *self.swarm.idle_since.lock() = Instant::now();
        self.swarm.users.fetch_sub(1, SeqCst);
    }
}

/// Which pieces are there, saved when a torrent stops in an orderly way. After
/// a crash it is missing, and then every piece is checked again.
#[derive(Serialize, Deserialize)]
struct Kept {
    #[serde(with = "crate::model::base64")]
    have: Vec<u8>,
    stamps: Vec<Option<store::Stamp>>,
}

enum End {
    Finished,
    /// The speed limit of this torrent changed, which only a new start applies.
    Again,
}

impl Swarm {
    pub fn new(dir: PathBuf) -> Self {
        Self(Arc::new(Inner {
            dir,
            options: Mutex::default(),
            download_limit: AtomicU64::new(0),
            upload_limit: AtomicU64::new(0),
            live: tokio::sync::Mutex::new(None),
            users: AtomicUsize::new(0),
            idle_since: Mutex::new(Instant::now()),
            met: Mutex::default(),
        }))
    }

    /// Returns true if running torrents have to start again for this.
    pub fn set_options(&self, options: Options) -> bool {
        let mut now = self.0.options.lock();
        let changed = *now != options;
        *now = options;
        changed
    }

    pub fn set_limits(&self, download: u64, upload: u64) {
        let before = (self.0.download_limit.swap(download, SeqCst), self.0.upload_limit.swap(upload, SeqCst));
        if before != (download, upload)
            && let Ok(live) = self.0.live.try_lock()
            && let Some(l) = &*live
        {
            l.session.ratelimits.set_download_bps(limit(download));
            l.session.ratelimits.set_upload_bps(limit(upload));
        }
    }

    // ---- Files that are kept between runs ----

    fn kept(&self, hash: &str, what: &str) -> PathBuf {
        self.0.dir.join(format!("{hash}.{what}"))
    }

    pub fn edges(&self, hash: &str) -> PathBuf {
        self.kept(hash, "edges")
    }

    pub fn save(&self, t: &Torrent) -> Result<()> {
        std::fs::create_dir_all(&self.0.dir)?;
        let path = self.kept(&t.hash, "torrent");
        std::fs::write(path.with_extension("new"), &t.bytes)?;
        Ok(std::fs::rename(path.with_extension("new"), path)?)
    }

    pub fn load(&self, hash: &str) -> Option<Torrent> {
        Torrent::parse(std::fs::read(self.kept(hash, "torrent")).ok()?).ok()
    }

    /// The next start checks every piece.
    pub fn distrust(&self, hash: &str) {
        let _ = std::fs::remove_file(self.kept(hash, "have"));
    }

    pub fn forget(&self, hash: &str) {
        self.distrust(hash);
        let _ = std::fs::remove_file(self.kept(hash, "torrent"));
        let _ = std::fs::remove_dir_all(self.edges(hash));
    }

    /// Accepts files that this app itself just renamed.
    pub fn restamp(&self, hash: &str, files: &Files) {
        let path = self.kept(hash, "have");
        let kept = std::fs::read(&path).ok().and_then(|t| serde_json::from_slice::<Kept>(&t).ok());
        if let Some(mut k) = kept {
            k.stamps = files.stamps();
            let _ = std::fs::write(path, serde_json::to_vec(&k).expect("plain data"));
        }
    }

    // ---- The session ----

    async fn enter(&self) -> Result<Visit> {
        let mut live = self.0.live.lock().await;
        let wanted = self.0.options.lock().clone();
        if live.as_ref().is_some_and(|l| l.options != wanted) {
            // The others were told to stop when the options changed.
            while self.0.users.load(SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if let Some(l) = live.take() {
                l.session.stop().await;
            }
        }
        if live.is_none() {
            let session = self.start(&wanted).await?;
            *live = Some(Live { session, options: wanted });
            tokio::spawn(rest(self.clone()));
        }
        self.0.users.fetch_add(1, SeqCst);
        let session = live.as_ref().expect("just made sure").session.clone();
        Ok(Visit { swarm: self.0.clone(), session })
    }

    async fn start(&self, o: &Options) -> Result<Arc<Session>> {
        let work = self.0.dir.join("session");
        // librqbit would start everything it finds here by itself.
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work)?;
        let direct = o.proxy.is_none();
        let mut problem = String::new();
        // The port may be taken, and some computers have no IPv6.
        for (port, v4) in [(o.port, false), (0, false), (0, true)] {
            let any = if v4 { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
            let options = SessionOptions {
                dht: (direct && o.discover).then(|| DhtSessionConfig {
                    persistence: Some(DhtPersistenceConfig {
                        config_filename: Some(self.0.dir.join("dht.json")),
                        dump_interval: None,
                    }),
                    ..Default::default()
                }),
                disable_local_service_discovery: !(direct && o.discover),
                persistence: Some(SessionPersistenceConfig::Json { folder: Some(work.clone()) }),
                fastresume: true,
                listen: direct.then(|| ListenerOptions {
                    listen_addr: SocketAddr::new(any, port),
                    enable_upnp_port_forwarding: o.open_port,
                    ipv4_only: v4,
                    ..Default::default()
                }),
                ipv4_only: v4,
                connect: Some(ConnectionOptions { proxy_url: o.proxy.clone(), ..Default::default() }),
                ratelimits: LimitsConfig {
                    download_bps: limit(self.0.download_limit.load(SeqCst)),
                    upload_bps: limit(self.0.upload_limit.load(SeqCst)),
                },
                ..Default::default()
            };
            match Session::new_with_opts(work.clone(), options).await {
                Ok(s) => return Ok(s),
                Err(e) => problem = format!("{e:#}"),
            }
            tracing::warn!("torrent session with port {port}: {problem}");
        }
        Err(Error::Other(format!("Torrents could not be started: {problem}")))
    }

    /// Asks other people what a magnet link stands for.
    pub async fn look_up(&self, link: &Magnet, cancel: &CancellationToken) -> Result<Torrent> {
        let work = async {
            let visit = self.enter().await?;
            let proxied = self.0.options.lock().proxy.is_some();
            let options = AddTorrentOptions {
                list_only: true,
                initial_peers: Some(link.peers.clone()),
                ..Default::default()
            };
            let add = visit.session.add_torrent(AddTorrent::from_url(link.link(proxied)), Some(options)).await;
            match add {
                Ok(AddTorrentResponse::ListOnly(l)) => {
                    let peers = l.seen_peers.into_iter().chain(link.peers.iter().copied()).collect();
                    self.0.met.lock().insert(link.hash.clone(), peers);
                    Torrent::parse(l.torrent_bytes.to_vec())
                }
                // It is running already, so its details are known.
                Ok(AddTorrentResponse::AlreadyManaged(_, t)) => t
                    .with_metadata(|m| m.torrent_bytes.to_vec())
                    .map_err(|e| Error::Other(e.to_string()))
                    .and_then(Torrent::parse),
                Ok(AddTorrentResponse::Added(..)) => unreachable!("only listed"),
                Err(e) => {
                    tracing::info!("magnet link: {e:#}");
                    Err(Error::Other("Nobody could be found who shares this torrent".into()))
                }
            }
        };
        tokio::select! {
            r = work => r,
            _ = cancel.cancelled() => Err(EngineError::Cancelled.into()),
        }
    }

    /// Runs a torrent until `job.until` says so, or it is cancelled.
    pub async fn run(&self, job: &Job<'_>, control: &Control) -> Result<()> {
        let mut totals = (0, 0);
        loop {
            match self.run_once(job, control, &mut totals).await? {
                End::Finished => return Ok(()),
                End::Again => {}
            }
        }
    }

    async fn run_once(&self, job: &Job<'_>, control: &Control, totals: &mut (u64, u64)) -> Result<End> {
        let hash = &job.torrent.hash;
        let visit = tokio::select! {
            v = self.enter() => v?,
            _ = control.cancel.cancelled() => return Err(EngineError::Cancelled.into()),
        };
        let own_limit = control.limiter.rate();
        let files = Arc::new((job.files)());
        let known = self.recall(hash, &files).await;
        let mut peers = self.0.met.lock().remove(hash).unwrap_or_default();
        peers.extend(&job.peers);
        let proxied = self.0.options.lock().proxy.is_some();
        let bytes = if proxied { job.torrent.for_proxy() } else { job.torrent.bytes.clone() };
        let options = AddTorrentOptions {
            only_files: job.only.clone(),
            overwrite: true,
            output_folder: Some(String::from("unused")),
            ratelimits: LimitsConfig { download_bps: limit(own_limit), upload_bps: None },
            initial_peers: Some(peers),
            storage_factory: Some(store::Factory::boxed_storage(&files)),
            ..Default::default()
        };
        let added = visit.session.add_torrent(AddTorrent::from_bytes(bytes), Some(options)).await;
        let (id, handle) = match added {
            Ok(AddTorrentResponse::Added(id, handle)) => (id, handle),
            Ok(_) => return Err(Error::Other("This torrent is already running".into())),
            Err(e) => return Err(Error::Other(format!("The torrent could not be started: {e:#}"))),
        };
        let end = watch(job, control, &visit, id, &handle, own_limit, totals).await;

        // Stop first, then ask which pieces are there, then close the files.
        let _ = visit.session.pause(&handle).await;
        let have = Api::new(visit.session.clone(), None).api_dump_haves(id.into()).ok();
        let have = have.map(|(bits, _)| bits.as_raw_slice().to_vec()).or(known);
        files.close();
        drop(handle);
        if let Err(e) = visit.session.delete(id.into(), false).await {
            tracing::warn!("could not leave a torrent: {e:#}");
        }
        // After a disk error nothing is certain any more.
        let trusted = match &end {
            Ok(_) => true,
            Err(Error::Engine(EngineError::Cancelled)) => true,
            Err(_) => false,
        };
        if let Some(have) = have.filter(|_| trusted) {
            let path = self.kept(hash, "have");
            let saved = tokio::task::spawn_blocking(move || {
                files.sync()?;
                let kept = Kept { have, stamps: files.stamps() };
                std::fs::write(path, serde_json::to_vec(&kept)?)
            });
            if let Ok(Err(e)) = saved.await {
                tracing::warn!("could not save the progress of a torrent: {e}");
            }
        }
        end
    }

    /// Tells librqbit which pieces are there, if nothing touched the files.
    async fn recall(&self, hash: &str, files: &Files) -> Option<Vec<u8>> {
        let path = self.kept(hash, "have");
        let text = std::fs::read(&path).ok()?;
        // A crash from here on must lead to a full check.
        let _ = std::fs::remove_file(&path);
        let kept: Kept = serde_json::from_slice(&text).ok()?;
        if kept.stamps != files.stamps() {
            return None;
        }
        let target = self.0.dir.join("session").join(format!("{hash}.bitv"));
        for _ in 0..20 {
            // Windows may need a moment to let go of an earlier file.
            if std::fs::write(&target, &kept.have).is_ok() {
                return Some(kept.have);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }
}

/// Ends the session when nobody has used it for a while.
async fn rest(swarm: Swarm) {
    loop {
        tokio::time::sleep(LINGER / 6).await;
        let mut live = swarm.0.live.lock().await;
        if live.is_none() {
            return;
        }
        if swarm.0.users.load(SeqCst) == 0 && swarm.0.idle_since.lock().elapsed() > LINGER {
            if let Some(l) = live.take() {
                l.session.stop().await;
            }
            return;
        }
    }
}

/// Reports progress until the job ends.
async fn watch(
    job: &Job<'_>,
    control: &Control,
    visit: &Visit,
    id: usize,
    handle: &Arc<ManagedTorrent>,
    own_limit: u64,
    totals: &mut (u64, u64),
) -> Result<End> {
    let api = Api::new(visit.session.clone(), None);
    let selection = job.torrent.select(job.only.as_deref());
    let before = *totals;
    let mut drawn: Option<Instant> = None;
    loop {
        let failure = handle.with_state(|s| match s {
            ManagedTorrentState::Error(e) => Some(e.root_cause().to_string()),
            _ => None,
        });
        if let Some(e) = failure {
            return Err(EngineError::Disk(e).into());
        }
        let stats = handle.stats();
        let live = stats.live.as_ref().map(|l| &l.snapshot);
        let received = live.map_or(totals.0, |l| before.0 + l.fetched_bytes).max(totals.0);
        let sent = live.map_or(totals.1, |l| before.1 + l.uploaded_bytes).max(totals.1);
        // Web downloads share the speed limit with torrents.
        control.global.charge(received - totals.0);
        *totals = (received, sent);
        let people = live.map_or(0, |l| l.peer_stats.live as usize);
        let problem = match live {
            Some(_) if people == 0 && !stats.finished => Some("Looking for people who share this".into()),
            Some(_) => None,
            None => {
                let percent = (stats.progress_bytes * 100).checked_div(job.torrent.size()).unwrap_or(0);
                Some(format!("Checking what is already here, {percent}%"))
            }
        };
        let mut done_ranges = None;
        if live.is_some() && drawn.is_none_or(|d| d.elapsed() > Duration::from_secs(1)) {
            drawn = Some(Instant::now());
            done_ranges = api.api_dump_haves(id.into()).ok().map(|(bits, _)| selection.done(bits.as_raw_slice()));
        }
        control.publish(Progress {
            segments: Vec::new(),
            size: Some(selection.size),
            done: if live.is_some() { stats.progress_bytes.min(selection.size) } else { job.done },
            received,
            sent,
            connections: people,
            done_ranges,
            problem,
        });
        if live.is_some() && (job.until)(stats.finished, sent) {
            return Ok(End::Finished);
        }
        if control.limiter.rate() != own_limit {
            return Ok(End::Again);
        }
        tokio::select! {
            _ = tokio::time::sleep(REFRESH) => {}
            _ = control.cancel.cancelled() => return Err(EngineError::Cancelled.into()),
        }
    }
}

/// librqbit cannot go below one block of 16 KB per second.
fn limit(bytes_per_sec: u64) -> Option<NonZeroU32> {
    NonZeroU32::new(bytes_per_sec.min(u32::MAX.into()) as u32).map(|n| n.max(NonZeroU32::new(16 * 1024).expect("not 0")))
}

/// The folder for everything above.
pub(crate) fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("torrents")
}
