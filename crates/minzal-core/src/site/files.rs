//! Downloads the files a video is made of, side by side, into one folder.

use super::Part;
use minzal_engine::{Control, Error, Job, Meta, Net, Observer, Progress, ResumeState, Result, SegmentView};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// More connections make the sites suspicious, and few files need them: long
/// answers are what they slow down, and those are asked for in short pieces.
const MOST_CONNECTIONS: usize = 8;
const SHOW_EVERY: Duration = Duration::from_millis(200);

/// How far one file is. Kept next to it.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    format: String,
    state: Option<ResumeState>,
}

struct Keeper {
    data: PathBuf,
    notes: PathBuf,
    saved: Mutex<Saved>,
}

impl Keeper {
    fn new(work: &Path, number: usize, part: &Part) -> Self {
        let (data, notes) = (work.join(format!("{number}.data")), work.join(format!("{number}.json")));
        let old = std::fs::read(&notes).ok().and_then(|t| serde_json::from_slice::<Saved>(&t).ok());
        // What was begun in another format is of no use.
        let saved = old.filter(|s| s.format == part.format).unwrap_or_default();
        Self { data, notes, saved: Mutex::new(Saved { format: part.format.clone(), ..saved }) }
    }

    fn save(&self, state: Option<ResumeState>) {
        let mut saved = self.saved.lock();
        saved.state = state;
        let new = self.notes.with_extension("new");
        let written = serde_json::to_vec(&*saved).map_err(std::io::Error::from).and_then(|t| std::fs::write(&new, t));
        if let Err(e) = written.and_then(|()| std::fs::rename(&new, &self.notes)) {
            tracing::warn!("could not save progress: {e}");
        }
    }

    fn is_complete(&self) -> bool {
        let whole = |s: &ResumeState| s.done.len() == s.size && std::fs::metadata(&self.data).is_ok_and(|m| m.len() == s.size);
        self.saved.lock().state.as_ref().is_some_and(whole)
    }
}

impl Observer for Keeper {
    fn identified(&self, meta: &Meta) -> Result<PathBuf> {
        if meta.content_type.as_deref().is_some_and(|t| t.starts_with("text/")) {
            return Err(Error::Protocol("text instead of a video".into()));
        }
        self.save(None);
        Ok(self.data.clone())
    }

    fn checkpoint(&self, state: &ResumeState) {
        self.save(Some(state.clone()));
    }
}

/// What to show and keep about all files together, as if they were one.
pub struct Total {
    pub size: Option<u64>,
    pub done: Vec<(u64, u64)>,
}

/// Returns the finished files in the order of `parts`. `news` is called now and
/// then with what is safe on disk.
pub async fn download(
    net: &Net,
    parts: &[Part],
    work: &Path,
    connections: usize,
    control: &Arc<Control>,
    news: impl Fn(Total),
) -> Result<Vec<PathBuf>> {
    let keepers: Vec<Arc<Keeper>> = parts.iter().enumerate().map(|(i, p)| Arc::new(Keeper::new(work, i, p))).collect();
    let controls: Vec<Arc<Control>> = parts.iter().map(|_| control.part()).collect();
    let before = control.snapshot().received;

    let runs = parts.iter().zip(&keepers).zip(&controls).map(|((part, keeper), control)| async move {
        if keeper.is_complete() {
            return Ok(keeper.data.clone());
        }
        let job = Job {
            urls: vec![part.url.clone()],
            options: part.options.clone(),
            max_connections: connections.min(MOST_CONNECTIONS),
            max_retries: 8,
            max_request: part.max_request,
            skip: Default::default(),
            resume: keeper.saved.lock().state.clone(),
        };
        let done = match minzal_engine::run(net, job.clone(), keeper.clone(), control.clone()).await {
            // The same file from another of the site's computers. The saved
            // part cannot be trusted to fit.
            Err(Error::Changed) => minzal_engine::run(net, Job { resume: None, ..job }, keeper.clone(), control.clone()).await?,
            r => r?,
        };
        Ok(done.part_path)
    });
    let all = futures_util::future::try_join_all(runs);
    tokio::pin!(all);

    let mut ticks: u32 = 0;
    loop {
        let result = tokio::select! {
            r = &mut all => Some(r),
            _ = tokio::time::sleep(SHOW_EVERY) => None,
        };
        let (progress, total) = add_up(parts, &keepers, &controls, before);
        control.publish(progress);
        ticks += 1;
        if result.is_some() || ticks % 10 == 1 {
            news(total);
        }
        if let Some(r) = result {
            return r;
        }
    }
}

fn add_up(parts: &[Part], keepers: &[Arc<Keeper>], controls: &[Arc<Control>], before: u64) -> (Progress, Total) {
    let mut p = Progress { received: before, ..Default::default() };
    let (mut start, mut size, mut ranges) = (0, Some(0), Vec::new());
    for ((part, keeper), control) in parts.iter().zip(keepers).zip(controls) {
        let now = control.snapshot();
        let saved = keeper.saved.lock();
        let state = saved.state.as_ref();
        let known = now.size.or(state.map(|s| s.size));
        p.done += now.done.max(if now.size.is_none() { state.map_or(0, |s| s.done.len()) } else { 0 });
        p.received += now.received;
        p.connections += now.connections;
        p.problem = p.problem.or(now.problem);
        ranges.extend(state.iter().flat_map(|s| s.done.iter()).map(|r| (start + r.start, start + r.end)));
        let moved = |s: SegmentView| SegmentView { start: start + s.start, pos: start + s.pos, end: start + s.end, ..s };
        p.segments.extend(now.segments.into_iter().map(moved));
        let length = known.or(part.size);
        size = size.zip(length).map(|(a, b)| a + b);
        start += length.unwrap_or(0);
    }
    p.size = size;
    p.done_ranges = Some(ranges.clone());
    (p, Total { size, done: ranges })
}
