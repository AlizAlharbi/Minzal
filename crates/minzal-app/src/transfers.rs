//! The window that follows downloads from the first byte to the finished file.
//! There is only ever one: what starts or finishes while it is open is added.

use crate::app::{App, on_window};
use crate::history::History;
use crate::lang::{self, tr};
use crate::ui::{RowState, Transfer, TransferWindow};
use crate::{dialogs, format, place, platform, rows};
use minzal_core::{Id, Kind, Status, View, unpack::is_archive as is_archive_name};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

/// Older entries make room, or a long night would make a long list.
const MOST: usize = 50;

thread_local! {
    /// The height of the window. 0 while there is none.
    static HEIGHT: Cell<i32> = const { Cell::new(0) };
}

/// Follows downloads that the user has just started.
pub fn started(app: &Rc<App>, ids: &[Id], focus: bool) {
    if app.manager.settings().show_progress {
        put(app, ids, focus);
    }
}

/// Brings back the window with the progress of these.
pub fn follow(app: &Rc<App>, ids: &[Id]) {
    put(app, ids, true);
}

pub fn finished(app: &Rc<App>, id: Id) {
    if app.manager.settings().show_finished {
        app.waiting.borrow_mut().push(id);
        show_waiting(app);
    } else if let Some(w) = current(app) {
        let list = w.get_items();
        if let Some(i) = list.iter().position(|t| Id::from(t.id) == id) {
            items(&list).remove(i);
        }
    }
}

/// Something that failed belongs next to what finished, if that is shown.
pub fn failed(app: &Rc<App>, id: Id) {
    if current(app).is_some() {
        put(app, &[id], false);
    }
}

/// Shows what has finished, unless that would cover a game or a film.
pub fn show_waiting(app: &Rc<App>) {
    if app.waiting.borrow().is_empty() || platform::is_busy() {
        return;
    }
    let new = app.waiting.take();
    // The user may be typing somewhere, and Enter would open the file.
    put(app, &new, false);
}

fn current(app: &App) -> Option<TransferWindow> {
    app.open.borrow().iter().find_map(|(_, d)| d.downcast_ref::<TransferWindow>().map(|w| w.clone_strong()))
}

fn items(list: &ModelRc<Transfer>) -> &VecModel<Transfer> {
    list.as_any().downcast_ref().expect("made in open")
}

fn put(app: &Rc<App>, ids: &[Id], focus: bool) {
    let new: Vec<Transfer> = ids.iter().filter_map(|id| app.manager.get(*id)).map(|v| describe(app, &v)).collect();
    if new.is_empty() {
        return;
    }
    let Some(w) = current(app) else { return open(app, new, focus) };
    let list = w.get_items();
    for t in new {
        match list.iter().position(|old| old.id == t.id) {
            Some(i) => list.set_row_data(i, t),
            None => items(&list).insert(0, t),
        }
    }
    while list.row_count() > MOST {
        items(&list).remove(list.row_count() - 1);
    }
    refresh(app, &app.manager.list());
    place::front(&w, focus);
}

/// Brings the window up to date.
pub fn refresh(app: &App, all: &[View]) {
    let Some(w) = current(app) else { return };
    let list = w.get_items();
    for i in (0..list.row_count()).rev() {
        let old = list.row_data(i).expect("in range");
        match all.iter().find(|v| v.download.id == Id::from(old.id)).map(|v| describe(app, v)) {
            Some(new) if new == old => {}
            Some(new) => list.set_row_data(i, new),
            None => drop(items(&list).remove(i)),
        }
    }
    if list.row_count() == 0 {
        return w.invoke_cancel();
    }
    count(&w);
    place::keep_middle(&w, &HEIGHT);
    note_speeds(app, all, &w);
    let mine: Vec<View> = all.iter().filter(|v| list.iter().any(|t| Id::from(t.id) == v.download.id)).cloned().collect();
    platform::taskbar(w.window(), rows::overall(&mine));
    let only = all.iter().find(|v| list.row_count() == 1 && list.row_data(0).is_some_and(|t| Id::from(t.id) == v.download.id));
    if let Some(v) = only {
        crate::app::update(&w.get_pieces(), rows::pieces(v), |m| w.set_pieces(m));
        if let Some(h) = app.histories.borrow().get(&v.download.id) {
            crate::app::update(&w.get_speeds(), h.heights(), |m| w.set_speeds(m));
            w.set_speed_caption(h.caption().into());
        }
    }
}

pub fn note_speed(history: &mut History, v: &View) {
    thread_local!(static CLOCK: Instant = Instant::now());
    // Before the first byte there is nothing to be slow at.
    let running = v.download.status == Status::Active && v.done() > 0;
    history.note(CLOCK.with(|c| c.elapsed().as_secs_f64()), v.done(), v.size(), running);
}

fn note_speeds(app: &App, all: &[View], w: &TransferWindow) {
    let mut histories = app.histories.borrow_mut();
    let shown: Vec<Id> = w.get_items().iter().map(|t| t.id.into()).collect();
    histories.retain(|id, _| shown.contains(id));
    for v in all.iter().filter(|v| shown.contains(&v.download.id)) {
        note_speed(histories.entry(v.download.id).or_default(), v);
    }
}

pub fn is_archive(v: &View) -> bool {
    let d = &v.download;
    d.status == Status::Done && d.kind != Kind::Torrent && is_archive_name(&d.name)
}

/// Unpacks a finished archive next to it and shows the result.
pub fn unpack(app: &Rc<App>, id: Id) {
    let Some(path) = path(app, id as i32) else { return };
    if app.unpacking.borrow_mut().insert(id, None) == Some(None) {
        return;
    }
    app.refresh();
    app.runtime.spawn_blocking(move || {
        let result = minzal_core::unpack::unpack(&path);
        on_window(move |app| {
            app.unpacking.borrow_mut().remove(&id);
            let window = current(app).filter(|w| w.get_items().iter().any(|t| Id::from(t.id) == id));
            match (result, window) {
                (Ok(dir), w) => {
                    platform::open(&dir);
                    if let Some(w) = w.filter(|w| w.get_items().row_count() == 1) {
                        w.invoke_cancel();
                    }
                }
                (Err(e), Some(_)) => {
                    app.unpacking.borrow_mut().insert(id, Some(e.to_string()));
                }
                (Err(e), None) => app.report::<(), _>(Err(e)),
            }
            app.refresh();
        });
    });
}

fn count(w: &TransferWindow) {
    let of = |state| w.get_items().iter().filter(|t| t.state == state).count() as i32;
    w.set_done_count(of(RowState::Done));
    w.set_failed_count(of(RowState::Failed));
}

fn describe(app: &App, v: &View) -> Transfer {
    let d = &v.download;
    let unpacking = app.unpacking.borrow().get(&d.id).cloned();
    let host = d.urls.first().and_then(|u| url::Url::parse(u).ok()).and_then(|u| u.host_str().map(str::to_string));
    let host = host.map(|h| h.trim_start_matches("www.").to_string());
    let size = v.size().map(format::size);
    let is_done = d.status == Status::Done;
    let details = rows::details(v);
    let row = rows::row(v, &Default::default(), chrono::Local::now());
    let speed = format::speed(v.speed());
    Transfer {
        id: d.id as i32,
        name: d.title().into(),
        kind: rows::icon(d),
        state: row.state,
        detail: match (size, host) {
            (Some(s), Some(h)) => tr!("{} from {}", s, h),
            (None, Some(h)) => tr!("From {}", h),
            (s, None) => s.unwrap_or_default(),
        }
        .into(),
        folder: details.folder,
        progress: if is_done { 1.0 } else { row.progress },
        status: row.status,
        amount: details.amount,
        connections: details.connections,
        speed: if is_done { Default::default() } else { speed.into() },
        left: row.left,
        archive: is_archive(v),
        unpacking: unpacking == Some(None),
        page: d.status == Status::Failed && d.kind == Kind::File && d.referrer.is_some(),
        problem: unpacking.flatten().or_else(|| d.error.clone()).or_else(|| v.live.as_ref()?.problem.clone()).map(|p| lang::message(&p)).unwrap_or_default().into(),
    }
}

fn open(app: &Rc<App>, list: Vec<Transfer>, focus: bool) {
    let Ok(w) = TransferWindow::new() else { return };
    HEIGHT.set(0);
    app.dress(&w);
    let settings = app.manager.settings();
    w.set_items(ModelRc::new(VecModel::from(list)));
    w.set_show_progress(settings.show_progress);
    w.set_show_finished(settings.show_finished);
    count(&w);

    let weak = w.as_weak();
    let (a, w2) = (Rc::downgrade(app), weak.clone());
    let remember = move || {
        if let (Some(a), Some(w)) = (a.upgrade(), w2.upgrade()) {
            let (progress, finished) = (w.get_show_progress(), w.get_show_finished());
            let s = a.manager.settings();
            if (s.show_progress, s.show_finished) != (progress, finished) {
                a.change(|s| (s.show_progress, s.show_finished) = (progress, finished));
            }
        }
    };
    let close = dialogs::present(app, w, focus, remember.clone());
    let w = weak.upgrade().expect("just shown");
    let close = move || {
        remember();
        close();
    };
    w.on_cancel(close.clone());
    let a = app.clone();
    let done = close.clone();
    let weak2 = weak.clone();
    w.on_open(move |id| {
        match path(&a, id) {
            Some(p) if !p.exists() => {
                a.unpacking.borrow_mut().insert(id.into(), Some(tr!("The file is no longer in its folder")));
                a.refresh();
            }
            p => {
                p.iter().for_each(|p| platform::open(p));
                close_if_single(&weak2, &done);
            }
        }
    });
    let (a, done, weak2) = (app.clone(), close, weak.clone());
    w.on_reveal(move |id| {
        path(&a, id).iter().for_each(|p| platform::reveal(p));
        close_if_single(&weak2, &done);
    });
    let a = app.clone();
    w.on_pause(move |id| {
        a.pause(vec![id.into()]);
    });
    let a = app.clone();
    w.on_resume(move |id| {
        a.report(a.manager.start(&[id.into()]));
        a.refresh();
    });
    let a = app.clone();
    w.on_unpack(move |id| unpack(&a, id.into()));
    let a = app.clone();
    w.on_open_page(move |id| a.open_page(id.into()));
    let (a, weak2) = (app.clone(), weak.clone());
    w.on_drag(move |id| drag(&weak2, path(&a, id).into_iter().collect()));
    let a = app.clone();
    w.set_can_drag(cfg!(windows));
    w.on_drag_all(move || {
        let Some(w) = weak.upgrade() else { return };
        let done = w.get_items().iter().filter(|t| t.state == RowState::Done).filter_map(|t| path(&a, t.id)).collect();
        drag(&weak, done);
    });
    app.refresh();
}

fn path(app: &App, id: i32) -> Option<PathBuf> {
    app.manager.get(id.into()).map(|v| v.download.path())
}

/// With one file, there is nothing left to do here.
fn close_if_single(window: &slint::Weak<TransferWindow>, close: &impl Fn()) {
    if window.upgrade().is_some_and(|w| w.get_items().row_count() == 1) {
        close();
    }
}

fn drag(window: &slint::Weak<TransferWindow>, files: Vec<PathBuf>) {
    if let Some(w) = window.upgrade() {
        platform::drag(&w, &files);
    }
}
