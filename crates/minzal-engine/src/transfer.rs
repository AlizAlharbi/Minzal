//! Runs one download from start to finish.

use crate::error::{Error, Reaction, Result};
use crate::limiter::Limiter;
use crate::net::Net;
use crate::plan::{Ask, Claim, MIN_SPLIT, Plan, SegmentView, SpeedMeter};
use crate::ranges::RangeSet;
use crate::source::{EVERYTHING, Identity, Meta, Opened, RequestOptions, Source};
use crate::tuner::Tuner;
use crate::writer::Writer;
use bytes::{Buf, Bytes};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

/// Size of the first request. It is a real part of the download, so small files
/// need nothing else, and larger ones lose no time to a separate probe.
const OPENING: u64 = 2 * 1024 * 1024;
/// Connections opened at once, before measuring whether more would help.
const START_CONNECTIONS: usize = 32;
/// Fewer for small files: every connection should have at least this much to do.
const START_SHARE: u64 = 2 * 1024 * 1024;
/// Received data is handed to the disk in blocks of about this size.
const BLOCK: usize = 128 * 1024;
const BLOCK_MAX_AGE: Duration = Duration::from_millis(500);
/// Longest silence before a connection is dropped.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const CHECKPOINT_EVERY: Duration = Duration::from_secs(1);
/// A slow disk is asked less often, so that saving takes a tenth of its time.
const CHECKPOINT_REST: u32 = 10;
const CHECKPOINT_AT_LEAST: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_millis(50);

/// What to download and how.
#[derive(Debug, Clone)]
pub struct Job {
    /// The first is the main address. Others are mirrors of the same file.
    pub urls: Vec<Url>,
    pub options: RequestOptions,
    /// Most connections to use. The engine decides how many it really needs.
    pub max_connections: usize,
    /// Consecutive failures, with no data in between, before giving up.
    pub max_retries: u32,
    /// Most bytes to ask for in one request, for servers that slow down longer
    /// answers.
    pub max_request: Option<u64>,
    pub resume: Option<ResumeState>,
    /// Bytes that are not wanted. They count as done from the start, and stay
    /// zero in the file.
    pub skip: RangeSet,
}

/// Enough to continue later. Only ever describes bytes that are safely on disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumeState {
    pub part_path: PathBuf,
    pub size: u64,
    pub identity: Identity,
    pub done: RangeSet,
}

/// How the engine talks back to whoever started it.
pub trait Observer: Send + Sync + 'static {
    /// The server has described the file. Returns the path to write to.
    fn identified(&self, meta: &Meta) -> Result<PathBuf>;
    /// Progress that is safe on disk. Called every few seconds and at the end.
    fn checkpoint(&self, state: &ResumeState);
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub part_path: PathBuf,
    pub size: u64,
}

/// A handle to watch and steer a running download.
pub struct Control {
    pub cancel: CancellationToken,
    /// Limit for this download alone.
    pub limiter: Limiter,
    /// Limit shared by all downloads.
    pub global: Limiter,
    /// Bytes received from the network in this run.
    pub(crate) received: AtomicU64,
    pub(crate) view: Mutex<View>,
    began: Instant,
}

#[derive(Default)]
pub(crate) struct View {
    pub size: Option<u64>,
    pub done: u64,
    pub connections: usize,
    pub segments: Vec<SegmentView>,
    pub problem: Option<String>,
    pub speed: Option<SpeedMeter>,
    sent: u64,
    sending: Option<SpeedMeter>,
    done_ranges: Option<Vec<(u64, u64)>>,
}

/// News from a transfer that this crate does not run itself, such as a torrent.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub size: Option<u64>,
    pub done: u64,
    /// Totals for this run.
    pub received: u64,
    pub sent: u64,
    pub connections: usize,
    /// `None` leaves the last known ones in place.
    pub done_ranges: Option<Vec<(u64, u64)>>,
    pub segments: Vec<SegmentView>,
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub size: Option<u64>,
    pub done: u64,
    pub received: u64,
    pub bytes_per_sec: f64,
    pub connections: usize,
    pub segments: Vec<SegmentView>,
    /// Set while the download is having trouble but has not given up.
    pub problem: Option<String>,
    /// Bytes given to others in this run. Only torrents do that.
    pub sent: u64,
    pub sent_per_sec: f64,
    /// Finished parts, for transfers that do not go through `ResumeState`.
    pub done_ranges: Option<Vec<(u64, u64)>>,
}

impl Control {
    pub fn new(global: Limiter, own_limit: u64) -> Arc<Self> {
        Arc::new(Self {
            cancel: CancellationToken::new(),
            limiter: Limiter::new(own_limit),
            global,
            received: AtomicU64::new(0),
            view: Mutex::default(),
            began: Instant::now(),
        })
    }

    /// A handle for one of several files that make up this download. It shares
    /// the limits and ends with this one, and counts its own progress.
    pub fn part(&self) -> Arc<Self> {
        Arc::new(Self {
            cancel: self.cancel.child_token(),
            limiter: self.limiter.clone(),
            global: self.global.clone(),
            received: AtomicU64::new(0),
            view: Mutex::default(),
            began: Instant::now(),
        })
    }

    /// Shows the progress of a transfer that runs outside this crate.
    pub fn publish(&self, p: Progress) {
        let now = self.began.elapsed().as_secs_f64();
        let received = p.received.saturating_sub(self.received.swap(p.received, Relaxed));
        let mut v = self.view.lock();
        v.speed.get_or_insert_with(|| SpeedMeter::new(now)).add(received, now);
        let sent = p.sent.saturating_sub(v.sent);
        v.sending.get_or_insert_with(|| SpeedMeter::new(now)).add(sent, now);
        (v.size, v.done, v.sent, v.connections, v.problem) = (p.size, p.done, p.sent, p.connections, p.problem);
        v.segments = p.segments;
        if p.done_ranges.is_some() {
            v.done_ranges = p.done_ranges;
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let v = self.view.lock();
        Snapshot {
            size: v.size,
            done: v.done,
            received: self.received.load(Relaxed),
            bytes_per_sec: v.speed.as_ref().map_or(0.0, SpeedMeter::rate),
            connections: v.connections,
            segments: v.segments.clone(),
            problem: v.problem.clone(),
            sent: v.sent,
            sent_per_sec: v.sending.as_ref().map_or(0.0, SpeedMeter::rate),
            done_ranges: v.done_ranges.clone(),
        }
    }

    pub(crate) fn limited(&self) -> bool {
        self.limiter.rate() > 0 || self.global.rate() > 0
    }

    /// Waits for both speed limits. Returns early when cancelled.
    pub(crate) async fn throttle(&self, n: u64) {
        tokio::select! {
            _ = async { self.limiter.take(n).await; self.global.take(n).await } => {}
            _ = self.cancel.cancelled() => {}
        }
    }

    pub(crate) fn measure(&self, last: &mut u64, now: f64) {
        let received = self.received.load(Relaxed);
        let mut v = self.view.lock();
        v.speed.get_or_insert_with(|| SpeedMeter::new(now)).add(received - *last, now);
        *last = received;
    }
}

/// Asks the server about a file without downloading it.
pub async fn probe(net: &Net, url: &Url, options: &RequestOptions) -> Result<Meta> {
    let source = Source::new(net, url, options)?;
    // Dropping the response closes the connection before the body arrives.
    Ok(open_first(&source, 0..1).await?.meta)
}

/// Reads a small file into memory. Fails if it is larger than `max`.
pub async fn fetch(net: &Net, url: &Url, options: &RequestOptions, max: usize) -> Result<Vec<u8>> {
    let read = async {
        let mut opened = Source::new(net, url, options)?.open(None).await?;
        let mut data = Vec::new();
        while let Some(c) = opened.body.chunk().await? {
            data.extend_from_slice(&c);
            if data.len() > max {
                return Err(Error::Protocol(format!("more than {max} bytes")));
            }
        }
        Ok(data)
    };
    tokio::time::timeout(Duration::from_secs(60), read).await.unwrap_or(Err(Error::Stalled))
}

/// Reads a part of a file into memory.
pub async fn fetch_part(net: &Net, url: &Url, options: &RequestOptions, part: Range<u64>) -> Result<Vec<u8>> {
    let read = async {
        let mut opened = Source::new(net, url, options)?.open(Some(part.clone())).await?;
        if opened.range.as_ref() != Some(&part) {
            return Err(Error::NoRanges);
        }
        let mut data = Vec::with_capacity((part.end - part.start) as usize);
        while let Some(c) = opened.body.chunk().await? {
            data.extend_from_slice(&c);
        }
        if data.len() as u64 != part.end - part.start {
            return Err(Error::Network("the connection closed too early".into()));
        }
        Ok(data)
    };
    tokio::time::timeout(Duration::from_secs(60), read).await.unwrap_or(Err(Error::Stalled))
}

/// Asks for the start of the file, and for the whole file from servers that
/// reject partial requests.
async fn open_first(source: &Source, range: Range<u64>) -> Result<Opened> {
    let attempt = |range| async move {
        tokio::time::timeout(STALL_TIMEOUT, source.open(range)).await.unwrap_or(Err(Error::Stalled))
    };
    match attempt(Some(range)).await {
        Ok(o) if o.range.is_some() && o.meta.identity.size.is_none() => attempt(None).await,
        Err(e @ (Error::Status(400 | 403 | 405 | 406 | 412) | Error::Protocol(_) | Error::Changed)) => {
            // Report the first error if the second attempt fails too.
            attempt(None).await.map_err(|_| e)
        }
        r => r,
    }
}

pub async fn run(net: &Net, job: Job, observer: Arc<dyn Observer>, control: Arc<Control>) -> Result<Outcome> {
    let mut sources = Vec::new();
    for url in &job.urls {
        sources.push(Source::new(net, url, &job.options)?);
    }
    if sources.is_empty() {
        return Err(Error::BadUrl("no address given".into()));
    }

    if let Some(mut state) = job.resume.clone().filter(usable) {
        job.skip.iter().for_each(|r| state.done.insert(r));
        let t = Transfer::new(net, sources, state.clone(), &job, observer.clone(), control.clone())?;
        match t.clone().run(None).await {
            // The server no longer sends parts, so the only way is from zero.
            Err(Error::NoRanges) if !t.succeeded.load(Relaxed) => {}
            r => return r,
        }
        sources = Vec::new();
        for url in &job.urls {
            sources.push(Source::new(net, url, &job.options)?);
        }
    }

    // The first answer could go on to the end of the file. So there is always one
    // connection that can carry on, even if the server wants no more requests.
    let opening = match job.skip.complement(u64::MAX).iter().next() {
        Some(first) if job.max_request.is_some() => first.start..first.end.min(first.start + OPENING),
        first => first.unwrap_or(EVERYTHING),
    };
    let mut failures = 0;
    loop {
        let result = tokio::select! {
            r = open_first(&sources[0], opening.clone()) => r,
            _ = control.cancel.cancelled() => return Err(Error::Cancelled),
        };
        match result {
            Ok(opened) => {
                control.view.lock().problem = None;
                return begin(net, sources, opened, job, observer, control).await;
            }
            Err(e) if e.reaction() == Reaction::GiveUp => {
                // The main address is dead, but a mirror may not be.
                if sources.len() == 1 {
                    return Err(e);
                }
                sources.remove(0);
            }
            Err(e) => {
                failures += 1;
                if failures > job.max_retries {
                    return Err(e);
                }
                // Start each attempt at another mirror, if there is one.
                sources.rotate_left(1);
                pause(&control, &e, failures).await?;
            }
        }
    }
}

/// The part file must still be there and have the size it was given.
fn usable(state: &ResumeState) -> bool {
    state.size > 0
        && !state.done.is_empty()
        && std::fs::metadata(&state.part_path).is_ok_and(|m| m.len() == state.size)
}

async fn begin(
    net: &Net,
    sources: Vec<Source>,
    opened: Opened,
    job: Job,
    observer: Arc<dyn Observer>,
    control: Arc<Control>,
) -> Result<Outcome> {
    let part_path = observer.identified(&opened.meta)?;
    match (opened.meta.identity.size, &opened.range) {
        (Some(size), Some(_)) if size > 0 => {
            let state = ResumeState {
                part_path,
                size,
                identity: opened.meta.identity.clone(),
                done: job.skip.clone(),
            };
            observer.checkpoint(&state);
            Transfer::new(net, sources, state, &job, observer, control)?.run(Some(opened)).await
        }
        _ => stream(&sources[0], opened, part_path, &job, &control).await,
    }
}

/// Waits after a failure: longer each time, or as long as the server asked.
async fn pause(control: &Control, error: &Error, failures: u32) -> Result<()> {
    control.view.lock().problem = Some(format!("{error}. Trying again"));
    tokio::select! {
        _ = tokio::time::sleep(backoff(error, failures)) => Ok(()),
        _ = control.cancel.cancelled() => Err(Error::Cancelled),
    }
}

fn backoff(error: &Error, failures: u32) -> Duration {
    if let Error::Busy { retry_after: Some(d) } = error {
        return *d;
    }
    let secs = 0.3 * 2f64.powi(failures.saturating_sub(1).min(10) as i32);
    Duration::from_secs_f64(secs.min(20.0))
}

/// One connection, start to end, for servers that cannot send parts.
async fn stream(
    source: &Source,
    opened: Opened,
    part_path: PathBuf,
    job: &Job,
    control: &Control,
) -> Result<Outcome> {
    let mut size = opened.meta.identity.size;
    control.view.lock().size = size;
    let writer = Writer::open(&part_path, size, RangeSet::new())?;
    let clock = Instant::now();
    let mut next = Some(opened);
    let mut failures = 0;
    loop {
        let attempt = async {
            let mut opened = match next.take() {
                Some(o) => o,
                None => source.open(None).await?,
            };
            size = opened.meta.identity.size;
            writer.reset(size)?;
            control.view.lock().connections = 1;
            let (mut pos, mut last) = (0u64, control.received.load(Relaxed));
            loop {
                let chunk = tokio::select! {
                    biased;
                    _ = control.cancel.cancelled() => return Err(Error::Cancelled),
                    _ = writer.failed().cancelled() => return Err(writer.error()),
                    c = tokio::time::timeout(STALL_TIMEOUT, opened.body.chunk()) => c.map_err(|_| Error::Stalled)??,
                };
                let Some(chunk) = chunk else { break };
                let n = chunk.len() as u64;
                writer.write(pos, vec![chunk]).await?;
                pos += n;
                control.received.fetch_add(n, Relaxed);
                control.measure(&mut last, clock.elapsed().as_secs_f64());
                {
                    let mut v = control.view.lock();
                    v.done = pos;
                    v.problem = None;
                }
                if control.limited() {
                    control.throttle(n).await;
                }
            }
            if size.is_some_and(|s| s != pos) {
                return Err(Error::Network("the connection closed too early".into()));
            }
            writer.drain().await?;
            writer.truncate(pos)?;
            writer.sync().await?;
            Ok(pos)
        }
        .await;
        control.view.lock().connections = 0;
        match attempt {
            Ok(size) => return Ok(Outcome { part_path, size }),
            Err(e) if e.reaction() == Reaction::GiveUp => return Err(e),
            Err(e) => {
                failures += 1;
                if failures > job.max_retries {
                    return Err(e);
                }
                writer.drain().await?;
                pause(control, &e, failures).await?;
            }
        }
    }
}

/// A download split over several connections.
struct Transfer {
    net: Net,
    host: String,
    /// The server did not want as many connections as there were.
    refused: AtomicBool,
    sources: Vec<Origin>,
    state: ResumeState,
    plan: Mutex<Plan>,
    tuner: Mutex<Tuner>,
    writer: Writer,
    observer: Arc<dyn Observer>,
    control: Arc<Control>,
    clock: Instant,
    max_retries: u32,
    /// Failed rounds since the last byte arrived on any connection. Requests
    /// that were under way together count once: a server that turns away
    /// thirty connections in one moment has not failed thirty times.
    failures: AtomicU32,
    quiet: Mutex<Quiet>,
    /// When a round last failed. Requests begun before that belong to it.
    round_failed: Mutex<f64>,
    /// When everything last broke at once, which is the line and not the server.
    /// -1 if it never did.
    line_down: Mutex<f64>,
    /// Connections that are bringing data right now.
    delivering: AtomicUsize,
    /// At least one part was delivered as asked in this run.
    succeeded: AtomicBool,
    /// Smoothed time from request to first byte, in microseconds.
    setup_us: AtomicU64,
    next_source: AtomicUsize,
}

/// The server asked for no more requests for a while.
#[derive(Default)]
struct Quiet {
    since: f64,
    until: f64,
    /// It means every request, not only those of additional connections.
    strict: bool,
}

struct Origin {
    source: Source,
    /// What this address said about the file. Mirrors have their own dates and
    /// tags, so each is compared with itself, and with the others by size.
    identity: Mutex<Option<Identity>>,
    dead: AtomicBool,
}

struct Failure {
    origin: usize,
    error: Error,
    /// When the request was sent.
    began: f64,
    /// It ended before it brought anything.
    refused: bool,
}

/// Counts a connection from its first byte to its end.
struct Delivering<'a>(&'a AtomicUsize);

impl<'a> Delivering<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Relaxed);
        Self(count)
    }
}

impl Drop for Delivering<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

impl Transfer {
    fn new(
        net: &Net,
        sources: Vec<Source>,
        state: ResumeState,
        job: &Job,
        observer: Arc<dyn Observer>,
        control: Arc<Control>,
    ) -> Result<Arc<Self>> {
        {
            let mut v = control.view.lock();
            v.size = Some(state.size);
            v.done = state.done.len();
        }
        let sources: Vec<_> = sources
            .into_iter()
            .enumerate()
            .map(|(i, source)| Origin {
                source,
                identity: Mutex::new((i == 0).then(|| state.identity.clone())),
                dead: AtomicBool::new(false),
            })
            .collect();
        let missing = state.size - state.done.len();
        let start = START_CONNECTIONS.min((missing / START_SHARE) as usize).max(4);
        let mut tuner = Tuner::new(start, job.max_connections, 0.0);
        let host = job.urls[0].host_str().unwrap_or_default().to_string();
        if let Some(n) = net.accepts(&host).filter(|_| sources.len() == 1) {
            tuner.pushed_back(n, 0.0);
        }
        Ok(Arc::new(Self {
            net: net.clone(),
            host,
            refused: AtomicBool::new(false),
            sources,
            plan: Mutex::new(Plan::new(state.size, &state.done).with_largest(job.max_request)),
            tuner: Mutex::new(tuner),
            writer: Writer::open(&state.part_path, Some(state.size), state.done.clone())?,
            state,
            observer,
            control,
            clock: Instant::now(),
            max_retries: job.max_retries,
            failures: AtomicU32::new(0),
            quiet: Mutex::default(),
            round_failed: Mutex::new(-1.0),
            line_down: Mutex::new(-1.0),
            delivering: AtomicUsize::new(0),
            succeeded: AtomicBool::new(false),
            setup_us: AtomicU64::new(200_000),
            next_source: AtomicUsize::new(0),
        }))
    }

    fn now(&self) -> f64 {
        self.clock.elapsed().as_secs_f64()
    }

    fn setup(&self) -> f64 {
        self.setup_us.load(Relaxed) as f64 / 1e6
    }

    async fn run(self: Arc<Self>, opening: Option<Opened>) -> Result<Outcome> {
        let result = self.supervise(opening).await;
        if self.refused.load(Relaxed) && self.sources.len() == 1 && self.succeeded.load(Relaxed) {
            self.net.remember(&self.host, self.tuner.lock().target());
        }
        // Whatever happened, keep what was received.
        let drained = self.writer.drain().await;
        {
            let mut v = self.control.view.lock();
            v.connections = 0;
            v.segments.clear();
            v.done = self.writer.written_len();
        }
        if drained.is_ok() {
            self.save().await?;
        }
        result?;
        drained?;
        if self.writer.written_len() != self.state.size {
            return Err(Error::Protocol("bytes are missing at the end".into()));
        }
        Ok(Outcome { part_path: self.state.part_path.clone(), size: self.state.size })
    }

    async fn save(&self) -> Result<()> {
        let done = self.writer.sync().await?;
        self.observer.checkpoint(&ResumeState { done, ..self.state.clone() });
        Ok(())
    }

    async fn supervise(self: &Arc<Self>, opening: Option<Opened>) -> Result<()> {
        let mut workers: JoinSet<Result<(), Failure>> = JoinSet::new();
        if let Some(opened) = opening {
            let range = opened.range.clone().unwrap_or(0..0);
            // An equal share, and the others take the rest.
            let missing = self.state.size - self.state.done.len();
            let share = missing.div_ceil(self.tuner.lock().target() as u64);
            let len = (range.end - range.start).min(share.max(OPENING));
            let claim = self.plan.lock().claim_at(range.start, len, self.now());
            if let Some(claim) = claim {
                self.spawn(&mut workers, claim, Some(opened));
            }
        }

        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut wait_until = 0.0;
        let mut last_received = self.control.received.load(Relaxed);
        let mut saving: Option<tokio::task::JoinHandle<Result<()>>> = None;
        let mut next_save = Instant::now() + CHECKPOINT_EVERY;
        let mut save_began = Instant::now();

        let result = loop {
            if self.control.cancel.is_cancelled() {
                break Err(Error::Cancelled);
            }
            if self.writer.failed().is_cancelled() {
                break Err(self.writer.error());
            }
            if workers.is_empty() && self.plan.lock().is_complete() {
                break Ok(());
            }
            if self.now() >= wait_until {
                self.fill(&mut workers);
            }

            tokio::select! {
                Some(done) = workers.join_next() => {
                    let outcome = done.unwrap_or_else(|e| Err(Failure {
                        origin: 0,
                        error: Error::Protocol(format!("internal error: {e}")),
                        began: self.now(),
                        refused: false,
                    }));
                    if let Err(failure) = outcome {
                        match self.handle(failure) {
                            // One that broke off must not shorten the wait
                            // that the server asked another one for.
                            Ok(delay) => wait_until = self.now() + delay.as_secs_f64().max(self.quiet_for()),
                            Err(fatal) => break Err(fatal),
                        }
                    }
                }
                _ = ticks.tick() => {
                    let now = self.now();
                    self.control.measure(&mut last_received, now);
                    let can_grow = !self.control.limited() && !self.writer.is_behind();
                    let mut tuner = self.tuner.lock();
                    tuner.proven(self.delivering.load(Relaxed));
                    tuner.tick(last_received, self.setup(), can_grow, now);
                    drop(tuner);
                    self.publish(workers.len());
                }
                _ = self.control.cancel.cancelled() => {}
                _ = self.writer.failed().cancelled() => {}
            }

            if let Some(task) = saving.take_if(|t| t.is_finished()) {
                match task.await {
                    Ok(Err(e)) => break Err(e),
                    _ => {
                        let rest = (save_began.elapsed() * CHECKPOINT_REST).clamp(CHECKPOINT_EVERY, CHECKPOINT_AT_LEAST);
                        next_save = Instant::now() + rest;
                    }
                }
            }
            if saving.is_none() && Instant::now() >= next_save {
                let this = self.clone();
                save_began = Instant::now();
                saving = Some(tokio::spawn(async move { this.save().await }));
            }
        };

        // Workers notice this, pass on what they hold, and leave.
        if result.is_err() {
            self.plan.lock().close();
        }
        while workers.join_next().await.is_some() {}
        if let Some(task) = saving {
            let _ = task.await;
        }
        result
    }

    /// Starts connections until there are enough or nothing is left to do.
    fn fill(self: &Arc<Self>, workers: &mut JoinSet<Result<(), Failure>>) {
        let target = self.tuner.lock().target();
        while workers.len() < target {
            let claim = {
                let now = self.now();
                let mut plan = self.plan.lock();
                if !plan.has_work(self.setup(), now) {
                    return;
                }
                plan.claim(Ask { sharers: target - workers.len(), setup: self.setup(), rate: 0.0 }, now)
            };
            match claim {
                Some(c) => self.spawn(workers, c, None),
                None => return,
            }
        }
    }

    fn spawn(self: &Arc<Self>, workers: &mut JoinSet<Result<(), Failure>>, claim: Claim, opened: Option<Opened>) {
        let origin = if opened.is_some() { 0 } else { self.pick_origin() };
        let this = self.clone();
        workers.spawn(async move { this.work(origin, claim, opened).await });
    }

    fn pick_origin(&self) -> usize {
        let n = self.sources.len();
        let first = self.next_source.fetch_add(1, Relaxed);
        (0..n).map(|i| (first + i) % n).find(|&i| !self.sources[i].dead.load(Relaxed)).unwrap_or(0)
    }

    /// Decides what a failed connection means for the whole download: an error
    /// ends it, otherwise the wait before new connections are opened.
    fn handle(&self, failure: Failure) -> Result<Duration> {
        let Failure { origin, error, began, refused } = failure;
        let delivering = self.delivering.load(Relaxed);
        let failures = {
            let mut round = self.round_failed.lock();
            if delivering == 0 && began > *round {
                *round = self.now();
                self.failures.fetch_add(1, Relaxed);
            }
            self.failures.load(Relaxed)
        };
        tracing::debug!(origin, failures, delivering, refused, %error, "connection failed");

        if error.reaction() == Reaction::GiveUp {
            let others_alive = self.sources.iter().enumerate().any(|(i, s)| i != origin && !s.dead.load(Relaxed));
            let started = self.succeeded.load(Relaxed);
            let maybe_limit = matches!(error, Error::Status(400..=499) | Error::NoRanges | Error::AuthRequired);
            if others_alive {
                self.sources[origin].dead.store(true, Relaxed);
            } else if started && maybe_limit && failures <= 4 {
                // It worked a moment ago. Either there are too many
                // connections, or a redirect has expired.
                self.sources[origin].source.refresh();
            } else {
                return Err(error);
            }
        }
        // Servers show in many ways that they want fewer connections: with a
        // status, by refusing, or by hanging up. All look like this. Those
        // still on their way prove themselves later.
        let is_line = {
            let mut down = self.line_down.lock();
            if delivering == 0 && matches!(error, Error::Network(_) | Error::Stalled) {
                *down = self.now();
            }
            // Those that were on their way then say nothing about the server.
            began <= *down
        };
        if refused && !is_line {
            self.refused.store(true, Relaxed);
            self.tuner.lock().pushed_back(delivering, self.now());
        }
        if let Error::Busy { retry_after: Some(wait) } = &error {
            let (now, mut quiet) = (self.now(), self.quiet.lock());
            if now < quiet.until {
                quiet.strict |= began > quiet.since;
            } else {
                quiet.since = now;
            }
            quiet.until = now + wait.as_secs_f64();
        }
        if failures > self.max_retries {
            return Err(error);
        }
        if delivering == 0 {
            self.control.view.lock().problem = Some(format!("{error}. Trying again"));
        }
        Ok(backoff(&error, failures.max(1)))
    }

    fn publish(&self, connections: usize) {
        let (remaining, segments) = {
            let plan = self.plan.lock();
            (plan.remaining(), plan.segments())
        };
        let mut v = self.control.view.lock();
        v.done = self.state.size - remaining;
        v.connections = connections;
        v.segments = segments;
        if self.failures.load(Relaxed) == 0 {
            v.problem = None;
        }
    }

    /// Seconds until the server wants to hear from us again.
    fn quiet_for(&self) -> f64 {
        (self.quiet.lock().until - self.now()).max(0.0)
    }

    /// The life of one connection: fetch a segment, ask for the next.
    async fn work(&self, origin: usize, mut claim: Claim, mut opened: Option<Opened>) -> Result<(), Failure> {
        let mut rate = 0.0;
        loop {
            let (began, mut brought) = (self.now(), false);
            let result = self.fetch(origin, &mut claim, opened.take(), &mut rate, &mut brought).await;
            // Has no effect if the segment is complete or was taken over.
            self.plan.lock().release(claim.id);
            result.map_err(|error| Failure { origin, error, began, refused: !brought })?;

            // Another request would only prolong the wait. Whoever is still
            // receiving goes on with what is left.
            if self.quiet_for() > 0.0 && self.quiet.lock().strict && self.delivering.load(Relaxed) > 0 {
                return Ok(());
            }
            let target = self.tuner.lock().target();
            let mut plan = self.plan.lock();
            let active = plan.active_count();
            if active >= target {
                return Ok(());
            }
            let ask = Ask { sharers: target - active, setup: self.setup(), rate };
            match plan.claim(ask, self.now()) {
                Some(next) => claim = next,
                None => return Ok(()),
            }
        }
    }

    async fn fetch(&self, origin: usize, claim: &mut Claim, opened: Option<Opened>, rate: &mut f64, brought: &mut bool) -> Result<()> {
        let mut out = Outbox { writer: &self.writer, offset: claim.range.start, parts: Vec::new(), len: 0, since: Instant::now() };
        let result = self.receive(origin, claim, opened, rate, brought, &mut out).await;
        // Bytes counted as received must reach the disk even after an error.
        out.flush().await?;
        result
    }

    async fn receive(
        &self,
        origin: usize,
        claim: &mut Claim,
        opened: Option<Opened>,
        rate: &mut f64,
        brought: &mut bool,
        out: &mut Outbox<'_>,
    ) -> Result<()> {
        let source = &self.sources[origin];
        let asked = Instant::now();
        let mut opened = match opened {
            Some(o) => o,
            None => {
                let began = Instant::now();
                let o = tokio::select! {
                    biased;
                    _ = claim.cancel.cancelled() => return Ok(()),
                    r = tokio::time::timeout(STALL_TIMEOUT, source.source.open(Some(claim.range.clone()))) =>
                        r.map_err(|_| Error::Stalled)??,
                };
                let (old, new) = (self.setup_us.load(Relaxed), began.elapsed().as_micros() as u64);
                self.setup_us.store((old * 3 + new) / 4, Relaxed);
                o
            }
        };
        let Some(range) = opened.range.clone() else { return Err(Error::NoRanges) };
        self.check_identity(source, &opened.meta.identity)?;
        self.succeeded.store(true, Relaxed);

        let mut pos = range.start;
        let mut delivering = None;
        'answer: loop {
            let chunk = tokio::select! {
                biased;
                _ = claim.cancel.cancelled() => return Ok(()),
                c = tokio::time::timeout(STALL_TIMEOUT, opened.body.chunk()) => c.map_err(|_| Error::Stalled)??,
            };
            let Some(mut chunk) = chunk else {
                // Some servers cap the length of a part. That is fine as long
                // as every request brings something.
                return if pos == range.end && pos > range.start {
                    Ok(())
                } else {
                    Err(Error::Network("the connection closed too early".into()))
                };
            };
            let mut got = 0;
            // Usually once. More often if it goes on beyond its segment.
            loop {
                let known = (claim.range.start.saturating_sub(pos)).min(chunk.len() as u64);
                chunk.advance(known as usize);
                pos += known;
                if chunk.is_empty() {
                    continue 'answer;
                }
                let accepted = self.plan.lock().advance(claim.id, chunk.len() as u64, self.now());
                let n = accepted.take;
                pos += n;
                got += n;
                *rate = accepted.rate;
                self.control.received.fetch_add(n, Relaxed);
                if n > 0 {
                    self.failures.store(0, Relaxed);
                    *brought = true;
                    delivering.get_or_insert_with(|| Delivering::new(&self.delivering));
                }
                out.push(chunk.split_to(n as usize));
                if !accepted.finished {
                    break;
                }
                if self.control.limited() {
                    self.control.throttle(std::mem::take(&mut got)).await;
                }
                if pos == range.end {
                    // Reading the end marker lets the connection be reused.
                    let _ = tokio::time::timeout(Duration::from_millis(20), opened.body.chunk()).await;
                    return Ok(());
                }
                let wait = self.quiet_for();
                // The first share can be complete before its speed is measured.
                let speed = rate.max((pos - range.start) as f64 / asked.elapsed().as_secs_f64().max(0.001));
                let next = self.plan.lock().follow(pos, range.end, speed, wait, self.now());
                let Some(next) = next else { return Ok(()) };
                out.flush().await?;
                out.offset = next.range.start;
                *claim = next;
            }

            let throttled = self.control.limited();
            if throttled || (out.is_due() && self.writer.is_behind()) {
                // Not the server's fault, so it must not look like a stall.
                self.plan.lock().set_held(claim.id, true, self.now());
                if out.is_due() {
                    out.flush().await?;
                }
                if throttled {
                    self.control.throttle(got).await;
                }
                self.plan.lock().set_held(claim.id, false, self.now());
            } else if out.is_due() {
                out.flush().await?;
            }
        }
    }

    fn check_identity(&self, origin: &Origin, seen: &Identity) -> Result<()> {
        if seen.size.is_some_and(|s| s != self.state.size) {
            return Err(Error::Changed);
        }
        let mut known = origin.identity.lock();
        match &*known {
            Some(k) if !k.same_file(seen) => Err(Error::Changed),
            Some(_) => Ok(()),
            None => {
                *known = Some(seen.clone());
                Ok(())
            }
        }
    }
}

/// Gathers small network reads into blocks worth writing.
struct Outbox<'a> {
    writer: &'a Writer,
    offset: u64,
    parts: Vec<Bytes>,
    len: usize,
    since: Instant,
}

impl Outbox<'_> {
    fn push(&mut self, chunk: Bytes) {
        if !chunk.is_empty() {
            if self.parts.is_empty() {
                self.since = Instant::now();
            }
            self.len += chunk.len();
            self.parts.push(chunk);
        }
    }

    fn is_due(&self) -> bool {
        self.len >= BLOCK || (self.len > 0 && self.since.elapsed() >= BLOCK_MAX_AGE)
    }

    async fn flush(&mut self) -> Result<()> {
        let (offset, len) = (self.offset, self.len as u64);
        self.offset += len;
        self.len = 0;
        self.writer.write(offset, std::mem::take(&mut self.parts)).await
    }
}

const _: () = assert!(OPENING > MIN_SPLIT);
