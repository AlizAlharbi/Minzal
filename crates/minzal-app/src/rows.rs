//! Turns downloads into what the list shows. No window needed, so it is tested.

use crate::format;
use crate::lang::{self, tr};
use crate::ui::{Details, Piece, Row, RowState, SideEntry};
use chrono::{DateTime, Local};
use minzal_core::{Id, Kind, Queue, Settings, Status, View};
use std::cmp::Ordering;
use std::collections::BTreeSet;

/// Which downloads the list shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    All,
    Unfinished,
    Done,
    Failed,
    Category(String),
    Queue(Id),
}

impl Place {
    pub fn key(&self) -> String {
        match self {
            Place::All => "all".into(),
            Place::Unfinished => "unfinished".into(),
            Place::Done => "done".into(),
            Place::Failed => "failed".into(),
            Place::Category(c) => format!("category:{c}"),
            Place::Queue(q) => format!("queue:{q}"),
        }
    }

    pub fn from_key(key: &str) -> Self {
        match key.split_once(':') {
            Some(("category", c)) => Place::Category(c.into()),
            Some(("queue", q)) => q.parse().map_or(Place::All, Place::Queue),
            _ => match key {
                "unfinished" => Place::Unfinished,
                "done" => Place::Done,
                "failed" => Place::Failed,
                _ => Place::All,
            },
        }
    }

    pub fn contains(&self, v: &View) -> bool {
        let d = &v.download;
        match self {
            Place::All => true,
            Place::Unfinished => !matches!(d.status, Status::Done),
            Place::Done => d.status == Status::Done,
            Place::Failed => d.status == Status::Failed,
            Place::Category(c) => d.category == *c,
            // A queue is about what is still to come.
            Place::Queue(q) => d.queue == *q && d.status != Status::Done,
        }
    }
}

/// Whether every word of a lower-case search is in the name or the address.
pub fn matches(v: &View, search: &str) -> bool {
    if search.is_empty() {
        return true;
    }
    let text = format!("{} {}", v.download.title(), v.download.urls.first().map_or("", |u| u.as_str())).to_lowercase();
    search.split_whitespace().all(|word| text.contains(word))
}

/// The icon for a download.
pub fn icon(d: &minzal_core::Download) -> i32 {
    match d.kind {
        Kind::Video => 3,
        Kind::Site if d.category.is_empty() => 3,
        _ => category_kind(&d.category),
    }
}

fn category_kind(name: &str) -> i32 {
    match name {
        "Compressed" => 1,
        "Programs" => 2,
        "Video" => 3,
        "Music" => 4,
        "Documents" => 5,
        "Images" => 6,
        _ => 0,
    }
}

pub fn places(list: &[View]) -> Vec<SideEntry> {
    let entry = |title: &str, kind, place: Place| SideEntry {
        title: title.into(),
        kind,
        count: list.iter().filter(|v| place.contains(v)).count() as i32,
        key: place.key().into(),
        stopped: false,
    };
    vec![
        entry(&tr!("All downloads"), 10, Place::All),
        entry(&tr!("Unfinished"), 11, Place::Unfinished),
        entry(&tr!("Finished"), 12, Place::Done),
        entry(&tr!("Failed"), 13, Place::Failed),
    ]
}

pub fn categories(list: &[View], settings: &Settings) -> Vec<SideEntry> {
    settings
        .categories
        .iter()
        .map(|c| {
            let place = Place::Category(c.name.clone());
            SideEntry {
                title: lang::text(&c.name).into(),
                kind: category_kind(&c.name),
                count: list.iter().filter(|v| place.contains(v)).count() as i32,
                key: place.key().into(),
                stopped: false,
            }
        })
        .collect()
}

pub fn queues(list: &[View], queues: &[Queue]) -> Vec<SideEntry> {
    queues
        .iter()
        .map(|q| {
            let place = Place::Queue(q.id);
            SideEntry {
                title: lang::text(&q.name).into(),
                kind: 14,
                count: list.iter().filter(|v| place.contains(v)).count() as i32,
                key: place.key().into(),
                stopped: !q.running,
            }
        })
        .collect()
}

pub fn sort(list: &mut [View], column: i32, descending: bool) {
    list.sort_by(|a, b| {
        let (da, db) = (&a.download, &b.download);
        let order = match column {
            0 => da.title().to_lowercase().cmp(&db.title().to_lowercase()),
            1 => a.size().cmp(&b.size()),
            2 => (da.status as u8).cmp(&(db.status as u8)),
            3 => a.speed().partial_cmp(&b.speed()).unwrap_or(Ordering::Equal),
            4 => a.eta_secs().unwrap_or(u64::MAX).cmp(&b.eta_secs().unwrap_or(u64::MAX)),
            _ => da.added.cmp(&db.added).then(da.position.cmp(&db.position)),
        };
        // The id keeps equal rows from trading places.
        let order = order.then(da.id.cmp(&db.id));
        if descending { order.reverse() } else { order }
    });
}

fn state(v: &View) -> RowState {
    match v.download.status {
        Status::Queued => RowState::Queued,
        Status::Active => RowState::Active,
        Status::Paused => RowState::Paused,
        Status::Done => RowState::Done,
        Status::Failed => RowState::Failed,
    }
}

fn percent(v: &View) -> Option<f32> {
    let size = v.size().filter(|s| *s > 0)?;
    Some((v.done() as f64 / size as f64).min(1.0) as f32)
}

/// How far all running downloads are together, in per cent.
pub fn overall(list: &[View]) -> Option<u32> {
    let running = list.iter().filter(|v| v.download.status == Status::Active);
    let (done, size) = running.filter_map(|v| Some((v.done(), v.size()?))).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    (size > 0).then(|| (done.min(size) as u128 * 100 / size as u128) as u32)
}

pub fn row(v: &View, selected: &BTreeSet<Id>, now: DateTime<Local>) -> Row {
    let d = &v.download;
    let status = match d.status {
        // It lost the connection and tries again by itself.
        Status::Queued if d.error.is_some() => tr!("Reconnecting"),
        Status::Queued => tr!("Waiting"),
        Status::Active => match (&v.live, percent(v)) {
            (Some(l), _) if l.problem.is_some() && d.kind == Kind::Torrent => {
                let checking = l.problem.as_ref().is_some_and(|p| p.starts_with("Checking"));
                if checking { tr!("Checking") } else { tr!("Searching") }
            }
            (Some(l), _) if l.problem.is_some() => tr!("Reconnecting"),
            (_, Some(p)) if p >= 1.0 => tr!("Finishing"),
            (_, Some(p)) => format!("{:.1}%", (p * 1000.0).floor() / 10.0),
            (_, None) if v.done() > 0 => tr!("Downloading"),
            _ => tr!("Connecting"),
        },
        Status::Paused => percent(v).filter(|p| *p > 0.0).map_or_else(|| tr!("Paused"), |p| tr!("Paused {}%", (p * 100.0).floor())),
        Status::Done if v.is_sharing() => tr!("Sharing"),
        Status::Done => tr!("Done"),
        Status::Failed => tr!("Failed"),
    };
    let sent = v.live.as_ref().filter(|_| v.is_sharing()).map(|l| format::speed(l.sent_per_sec));
    Row {
        id: d.id as i32,
        name: d.title().into(),
        kind: icon(d),
        state: state(v),
        status: status.into(),
        size: match v.size() {
            Some(s) => format::size(s),
            None if v.done() > 0 => format::size(v.done()),
            None => String::new(),
        }
        .into(),
        speed: sent.unwrap_or_else(|| format::speed(v.speed())).into(),
        left: v.eta_secs().filter(|_| v.live.is_some()).map(format::duration).unwrap_or_default().into(),
        added: format::date(d.added, now).into(),
        progress: percent(v).unwrap_or(0.0),
        selected: selected.contains(&d.id),
    }
}

pub fn details(v: &View) -> Details {
    let d = &v.download;
    let problem = v.live.as_ref().and_then(|l| l.problem.clone());
    let message = d.error.clone().or(problem).or(v.held_by.clone()).map(|m| lang::message(&m)).unwrap_or_else(|| match d.status {
        Status::Queued => tr!("Waiting for its turn in the queue"),
        Status::Active => v.eta_secs().map_or(String::new(), |s| tr!("{} left", format::duration(s))),
        Status::Paused => tr!("Paused"),
        Status::Done if v.is_sharing() => tr!("Finished, and shared with others"),
        Status::Done => tr!("Done"),
        Status::Failed => tr!("Failed"),
    });
    let is_torrent = d.kind == Kind::Torrent;
    let sent = if is_torrent && v.sent() > 0 { tr!("{} sent", format::size(v.sent())) } else { String::new() };
    let connections = v.live.as_ref().map_or(0, |l| l.connections);
    Details {
        name: d.title().into(),
        address: d.urls.first().cloned().unwrap_or_default().into(),
        folder: d.dir.to_string_lossy().into_owned().into(),
        message: message.into(),
        failed: d.status == Status::Failed,
        connections: match connections {
            0 => String::new(),
            n if is_torrent => tr!(n => "{n} person", "{n} people"),
            n if d.speed_limit > 0 => {
                tr!(n => "{n} connection, limited to {}", "{n} connections, limited to {}", format::speed(d.speed_limit as f64))
            }
            n => tr!(n => "{n} connection", "{n} connections"),
        }
        .into(),
        amount: match v.size() {
            Some(s) if d.status != Status::Done => tr!("{} of {}", format::size(v.done()), format::size(s)),
            Some(s) => format::size(s),
            None if v.done() > 0 => format::size(v.done()),
            None => String::new(),
        }
        .into(),
        resumable: match (d.status, d.resumable, d.size) {
            _ if is_torrent => sent,
            (Status::Done, ..) | (_, _, None) => String::new(),
            (_, true, _) => tr!("Can be resumed"),
            (_, false, _) if d.kind == Kind::Video => tr!("Can be resumed"),
            _ => tr!("Cannot be resumed"),
        }
        .into(),
    }
}

/// Finished ranges and live connections, as fractions of the file.
pub fn pieces(v: &View) -> Vec<Piece> {
    let whole = |length| vec![Piece { start: 0.0, length, active: false }];
    if v.download.status == Status::Done {
        return whole(1.0);
    }
    let Some(size) = v.size().filter(|s| *s > 0) else { return Vec::new() };
    let piece = |a: u64, b: u64, active| Piece {
        start: (a as f64 / size as f64) as f32,
        length: (b.saturating_sub(a) as f64 / size as f64) as f32,
        active,
    };
    if v.segments_done.is_empty() && v.active_segments().is_empty() {
        return whole(percent(v).unwrap_or(0.0));
    }
    let done = v.segments_done.iter().map(|&(a, b)| piece(a, b, false));
    done.chain(v.active_segments().iter().map(|s| piece(s.start, s.pos, true))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_keys_round_trip() {
        for p in [Place::All, Place::Unfinished, Place::Done, Place::Failed, Place::Category("A: b".into()), Place::Queue(7)] {
            assert_eq!(Place::from_key(&p.key()), p);
        }
    }

    #[test]
    fn search_looks_at_names_and_addresses() {
        let download = minzal_core::Download {
            name: "Holiday Film.mp4".into(),
            urls: vec!["https://files.example/x".into()],
            ..Default::default()
        };
        let v = View { download, live: None, segments_done: vec![], held_by: None };
        assert!(matches(&v, "") && matches(&v, "film holiday") && matches(&v, "files.example"));
        assert!(!matches(&v, "holiday book"));
    }

    #[test]
    fn percentages_never_round_up_to_done() {
        let download = minzal_core::Download { status: Status::Active, size: Some(100_000), done: 99_999, ..Default::default() };
        let v = View { download, live: None, segments_done: vec![], held_by: None };
        assert_eq!(row(&v, &BTreeSet::new(), Local::now()).status, "99.9%");
    }
}
