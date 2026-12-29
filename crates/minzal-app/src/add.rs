//! The window for adding downloads.

use crate::app::{App, model, on_window, strings};
use crate::history::History;
use crate::lang::{self, tr};
use crate::ui::{AddWindow, Pick};
use crate::{format, place, platform, transfers};
use minzal_core::engine::{Error as EngineError, Meta, RequestOptions, checksum, hls};
use minzal_core::torrent::{self, Torrent};
use minzal_core::site::{self, Page};
use minzal_core::inside::Contents;
use minzal_core::{Credentials, Found, Id, Kind, NewDownload, Settings, Start, Status, View, batch, can_look_inside};
use slint::winit_030::WinitWindowAccessor;
use slint::{CloseRequestResponse, ComponentHandle, Model, SharedString, Timer, TimerMode};
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

type Act = Box<dyn FnOnce(&Rc<Dialog>) + Send>;
const GETTING_TOOLS: &str = "Getting yt-dlp, the program that finds the video. Only the first time";
/// Longest text from the clipboard that is searched for links.
const MAX_CLIPBOARD: usize = 1 << 20;

/// What can be chosen for a video.
#[derive(Clone, Copy, PartialEq)]
enum Quality {
    UpTo(Option<u32>),
    Sound,
}

impl Quality {
    fn name(self) -> String {
        match self {
            Quality::UpTo(None) => tr!("Best"),
            Quality::UpTo(Some(h)) => format!("{h}p"),
            Quality::Sound => tr!("Only the sound"),
        }
    }
}

struct Dialog {
    app: Rc<App>,
    window: slint::Weak<AddWindow>,
    key: Cell<u64>,
    /// Details from the browser, such as cookies, by address.
    given: RefCell<Vec<NewDownload>>,
    items: RefCell<Vec<NewDownload>>,
    /// Name found by asking the server. If the user keeps it, the server may
    /// still correct it later.
    detected: RefCell<String>,
    qualities: RefCell<Vec<Quality>>,
    torrent: RefCell<Option<Arc<Torrent>>>,
    page: RefCell<Option<Arc<Page>>>,
    zip: RefCell<Option<Contents>>,
    /// Size of the ZIP that could be looked into.
    zip_size: Cell<u64>,
    /// All that can be chosen. The window has those that match the filter.
    picks: RefCell<Vec<Pick>>,
    pick_sizes: RefCell<Vec<u64>>,
    /// Which of them the window shows.
    shown: RefCell<Vec<usize>>,
    /// `Subtitles::key` for each choice after the first, which is none.
    subtitles: RefCell<Vec<String>>,
    /// How fast the early download was.
    history: RefCell<History>,
    /// The same thing in the list.
    known: Cell<Option<Id>>,
    /// Already downloading, in case the answer is yes.
    early: RefCell<Option<Id>>,
    queues: Vec<minzal_core::Id>,
    /// Counts questions to the server, so that late answers are ignored.
    question: Cell<u64>,
    /// Ends the last question.
    asking: RefCell<CancellationToken>,
    delay: Timer,
    /// Shows how far the early download is.
    beat: Timer,
}

pub fn open(app: &Rc<App>, mut given: Vec<NewDownload>) {
    // A torrent file from this computer has no address, so it gets one.
    for g in given.iter_mut().filter(|g| g.url.is_empty()) {
        match Torrent::parse(g.torrent.clone()) {
            Ok(t) => g.url = t.magnet(),
            Err(e) => return app.report::<(), _>(Err(e)),
        }
    }
    let window = match AddWindow::new() {
        Ok(w) => w,
        Err(e) => return app.report::<(), _>(Err(e)),
    };
    app.dress(&window);
    let queues = app.manager.queues();
    window.set_queues(strings(queues.iter().map(|q| lang::text(&q.name))));
    window.set_connections(app.manager.settings().max_connections as i32);

    let is_given = given.len() == 1;
    let links: Vec<String> = if given.is_empty() {
        let text = platform::clipboard();
        if text.len() <= MAX_CLIPBOARD { batch::find_links(&text) } else { Vec::new() }
    } else {
        given.iter().map(|g| g.url.clone()).collect()
    };
    if let [one] = &given[..] {
        window.set_name(one.name.clone().unwrap_or_default().into());
        window.set_referrer(one.referrer.clone().unwrap_or_default().into());
    }
    window.set_links(links.join("\n").into());

    let dialog = Rc::new(Dialog {
        app: app.clone(),
        window: window.as_weak(),
        key: Cell::new(0),
        given: RefCell::new(given),
        items: RefCell::default(),
        detected: RefCell::default(),
        qualities: RefCell::default(),
        torrent: RefCell::default(),
        page: RefCell::default(),
        zip: RefCell::default(),
        zip_size: Cell::new(0),
        picks: RefCell::default(),
        pick_sizes: RefCell::default(),
        shown: RefCell::default(),
        subtitles: RefCell::default(),
        early: RefCell::default(),
        known: Cell::new(None),
        history: RefCell::default(),
        queues: queues.iter().map(|q| q.id).collect(),
        question: Cell::new(0),
        asking: RefCell::default(),
        delay: Timer::default(),
        beat: Timer::default(),
    });

    let d = dialog.clone();
    window.on_links_edited(move || {
        let later = Rc::downgrade(&d);
        d.delay.start(TimerMode::SingleShot, Duration::from_millis(400), move || {
            if let Some(d) = later.upgrade() {
                d.read_links();
            }
        });
    });
    let d = Rc::downgrade(&dialog);
    window.on_open_file(move || {
        let d = d.clone();
        crate::dialogs::pick_file(move |path| {
            if let Some(d) = d.upgrade() {
                d.open_file(&path);
            }
        });
    });
    let d = dialog.clone();
    window.on_pick_all(move |on| {
        if let Some(w) = d.window.upgrade() {
            let picks = w.get_picks();
            for (i, p) in picks.iter().enumerate() {
                picks.set_row_data(i, Pick { checked: on, ..p });
            }
            d.tell_chosen(&w);
        }
    });
    let d = dialog.clone();
    window.on_picked(move || d.window.upgrade().iter().for_each(|w| d.tell_chosen(w)));
    let d = dialog.clone();
    window.on_filter_changed(move || d.window.upgrade().iter().for_each(|w| d.filter(w)));
    let d = dialog.clone();
    window.on_look_inside(move || d.look_inside());
    let d = dialog.clone();
    window.on_name_changed(move || d.window.upgrade().iter().for_each(|w| d.show_category(w)));
    let d = dialog.clone();
    window.on_find_video(move || d.find_video());
    let d = dialog.clone();
    window.on_submit(move |now| d.submit(now));
    let d = dialog.clone();
    window.on_open_known(move || d.use_known(|_, v| platform::open(&v.download.path())));
    let d = dialog.clone();
    window.on_reveal_known(move || d.use_known(|_, v| platform::reveal(&v.download.path())));
    let d = dialog.clone();
    window.on_go_on_known(move || {
        let new = d.items.borrow().first().cloned();
        d.use_known(|app, v| {
            app.report(match &new {
                // The new link may be the one that works.
                Some(n) if v.download.kind == Kind::File => app.manager.renew(v.download.id, n),
                _ => app.manager.start(&[v.download.id]),
            });
            transfers::started(app, &[v.download.id], true);
        })
    });
    let d = dialog.clone();
    window.on_cancel(move || d.close());
    let d = Rc::downgrade(&dialog);
    window.window().on_close_requested(move || {
        if let Some(d) = d.upgrade() {
            d.close();
        }
        CloseRequestResponse::HideWindow
    });
    let weak = window.as_weak();
    window.on_browse(move || {
        let weak = weak.clone();
        crate::dialogs::pick_folder(move |path| {
            if let Some(w) = weak.upgrade() {
                w.set_folder(path.into());
            }
        });
    });

    dialog.read_links();
    if let Err(e) = place::show(app, &window, true) {
        return app.report::<(), _>(Err(e));
    }
    window.set_choose_name(is_given);
    dialog.key.set(app.keep(window));
}

impl Dialog {
    fn close(&self) {
        self.asking.borrow().cancel();
        self.drop_early();
        if let Some(w) = self.window.upgrade() {
            let _ = w.hide();
        }
        self.app.close(self.key.get());
    }

    fn open_file(self: &Rc<Self>, path: &Path) {
        let Some(w) = self.window.upgrade() else { return };
        if path.extension().is_none_or(|e| !e.eq_ignore_ascii_case("torrent")) {
            match batch::read_items(&path.to_string_lossy()) {
                Ok(items) => {
                    w.set_links(items.iter().map(|i| i.url.as_str()).collect::<Vec<_>>().join("\n").into());
                    self.given.borrow_mut().extend(items);
                    self.read_links();
                }
                Err(e) => w.set_error(e.to_string().into()),
            }
            return;
        }
        let read = torrent::read(path).and_then(Torrent::parse);
        match read {
            Ok(t) => {
                let url = t.magnet();
                w.set_links(url.as_str().into());
                self.given.borrow_mut().push(NewDownload { url, torrent: t.bytes, ..Default::default() });
                self.read_links();
            }
            Err(e) => w.set_error(e.to_string().into()),
        }
    }

    /// Works out what the text means: one file, several, or a pattern.
    fn read_links(self: &Rc<Self>) {
        let Some(w) = self.window.upgrade() else { return };
        self.question.set(self.question.get() + 1);
        w.set_error(SharedString::new());
        w.set_checking(false);
        self.offer(&w, Vec::new());
        w.set_known(SharedString::new());
        w.set_torrent(false);
        w.set_videos(false);
        w.set_zip(false);
        w.set_can_look_inside(false);
        w.set_is_page(false);
        self.show_category(&w);
        self.zip.take();
        self.offer_subtitles(&w, Vec::new());
        self.torrent.take();
        self.page.take();
        self.asking.replace(CancellationToken::new()).cancel();
        self.drop_early();

        let mut items = Vec::new();
        for link in batch::find_links(&w.get_links()) {
            match batch::expand(&link) {
                Ok(urls) => items.extend(urls.into_iter().map(|u| self.describe(u))),
                Err(e) => {
                    w.set_answer(e.into());
                    w.set_answer_is_bad(true);
                    return;
                }
            }
        }
        w.set_many(items.len() > 1);
        let picks = items.iter().filter(|_| items.len() > 1).map(|i| Pick {
            name: i.name.clone().or_else(|| name_in(&i.url)).unwrap_or_else(|| i.url.clone()).into(),
            detail: i.url.as_str().into(),
            checked: true,
        });
        self.put_picks(&w, picks.collect(), Vec::new());
        w.set_answer_is_bad(false);
        w.set_answer(
            match items.len() {
                0 if w.get_links().trim().is_empty() => String::new(),
                0 => tr!("This does not contain a link that can be downloaded"),
                1 if !items[0].torrent.is_empty() => String::new(),
                1 if torrent::is_magnet(&items[0].url) => tr!("Asking other people what is in this torrent"),
                1 if is_video_page(&items[0].url) && !self.app.manager.ready_for_sites() => {
                    tr!(GETTING_TOOLS)
                }
                1 => tr!("Asking the server"),
                n => tr!(n => "{n} link", "{n} links"),
            }
            .into(),
        );
        if let [one] = &items[..] {
            self.ask(&w, one.clone());
        }
        *self.items.borrow_mut() = items;
    }

    fn offer(&self, w: &AddWindow, qualities: Vec<Quality>) {
        w.set_qualities(strings(qualities.iter().map(|q| q.name())));
        w.set_quality(0);
        *self.qualities.borrow_mut() = qualities;
    }

    /// `sizes` may be empty if they are not known.
    fn put_picks(&self, w: &AddWindow, picks: Vec<Pick>, sizes: Vec<u64>) {
        w.set_filter(SharedString::new());
        w.set_pick_count(picks.len() as i32);
        w.set_picks(model(picks.clone()));
        *self.shown.borrow_mut() = (0..picks.len()).collect();
        *self.picks.borrow_mut() = picks;
        *self.pick_sizes.borrow_mut() = sizes;
        self.tell_chosen(w);
    }

    /// Takes over what the user changed in the window.
    fn all_picks(&self, w: &AddWindow) -> Vec<Pick> {
        let mut all = self.picks.borrow_mut();
        for (i, p) in self.shown.borrow().iter().zip(w.get_picks().iter()) {
            all[*i] = p;
        }
        all.clone()
    }

    fn filter(&self, w: &AddWindow) {
        let all = self.all_picks(w);
        let words = w.get_filter().to_lowercase();
        let fits = |p: &Pick| {
            let name = p.name.to_lowercase();
            words.split_whitespace().all(|word| name.contains(word))
        };
        let shown: Vec<usize> = (0..all.len()).filter(|i| fits(&all[*i])).collect();
        w.set_picks(model(shown.iter().map(|i| all[*i].clone()).collect()));
        *self.shown.borrow_mut() = shown;
    }

    fn tell_chosen(&self, w: &AddWindow) {
        let all = self.all_picks(w);
        let sizes = self.pick_sizes.borrow();
        let chosen = all.iter().filter(|p| p.checked).count();
        let size = all.iter().zip(&*sizes).filter(|(p, _)| p.checked).map(|(_, s)| s).sum();
        w.set_chosen(
            match (chosen, w.get_zip()) {
                _ if sizes.is_empty() || all.len() < 2 && !w.get_zip() => String::new(),
                (0, true) => tr!("Choose files to get only those. Otherwise you get the whole ZIP, {}", format::size(self.zip_size.get())),
                (n, true) => tr!("{} of {} files, {}, and they will be unpacked", n, all.len(), format::size(size)),
                (n, false) => tr!("{} of {} files, {}", n, all.len(), format::size(size)),
            }
            .into(),
        );
    }

    /// Asks yt-dlp, which knows many sites and can also search unknown pages.
    fn find_video(self: &Rc<Self>) {
        let Some(w) = self.window.upgrade() else { return };
        let item = {
            let mut items = self.items.borrow_mut();
            let Some(item) = items.first_mut() else { return };
            item.site = true;
            item.name = None;
            item.clone()
        };
        w.set_is_page(false);
        w.set_known(SharedString::new());
        w.set_name(SharedString::new());
        w.set_answer(
            match self.app.manager.ready_for_sites() {
                true => tr!("Looking for a video"),
                false => tr!(GETTING_TOOLS),
            }
            .into(),
        );
        self.ask(&w, item);
    }

    /// Shows what is in the ZIP on the server.
    fn look_inside(self: &Rc<Self>) {
        let (Some(w), Some(item)) = (self.window.upgrade(), self.items.borrow().first().cloned()) else { return };
        // Most of it may turn out to be unwanted.
        if let Some(id) = *self.early.borrow() {
            self.beat.stop();
            self.app.report(self.app.manager.pause(&[id]));
        }
        w.set_checking(true);
        w.set_answer(tr!("Reading the list of files").into());
        let (m, size, answer) = (self.app.manager.clone(), self.zip_size.get(), self.later());
        self.app.runtime.spawn(async move {
            let found = m.look_inside(&item, size).await.map_err(|e| e.to_string());
            answer(Box::new(move |d| d.looked_inside(found)));
        });
    }

    fn looked_inside(self: &Rc<Self>, found: Result<Contents, String>) {
        let Some(w) = self.window.upgrade() else { return };
        w.set_checking(false);
        w.set_answer_is_bad(found.is_err());
        match found {
            Ok(c) => {
                self.will_grow(&w);
                w.set_answer(tr!(c.files.len() => "ZIP with {n} file", "ZIP with {n} files").into());
                w.set_zip(true);
                let pick = |f: &minzal_core::inside::Entry| Pick {
                    name: f.name.as_str().into(),
                    detail: format::size(f.size).into(),
                    checked: false,
                };
                self.put_picks(&w, c.files.iter().map(pick).collect(), c.files.iter().map(|f| f.size).collect());
                *self.zip.borrow_mut() = Some(c);
            }
            Err(e) => {
                w.set_answer(lang::message(&e).into());
                w.set_can_look_inside(false);
                if let Some(id) = *self.early.borrow() {
                    self.app.report(self.app.manager.start(&[id]));
                }
            }
        }
    }

    /// Call before something new appears, so that the window stays in the middle.
    fn will_grow(&self, w: &AddWindow) {
        // It has the old height until then.
        thread_local!(static HEIGHT: Cell<i32> = const { Cell::new(0) });
        HEIGHT.set(w.window().with_winit_window(|w| w.outer_size().height as i32).unwrap_or(0));
        place::keep_middle(w, &HEIGHT);
    }

    fn offer_subtitles(&self, w: &AddWindow, found: Vec<(String, String)>) {
        let (keys, titles): (Vec<_>, Vec<_>) = found.into_iter().unzip();
        let last = self.app.manager.settings().subtitles;
        w.set_subtitles(strings(std::iter::once(tr!("None")).chain(titles.iter().map(|t| lang::message(t)))));
        w.set_subtitle(keys.iter().position(|k| *k == last).map_or(0, |i| i as i32 + 1));
        *self.subtitles.borrow_mut() = keys;
    }

    fn describe(&self, url: String) -> NewDownload {
        let given = self.given.borrow();
        let known = given.iter().find(|g| g.url == url).cloned();
        known.unwrap_or(NewDownload { url, ..Default::default() })
    }

    fn ask(self: &Rc<Self>, w: &AddWindow, item: NewDownload) {
        w.set_checking(true);
        let manager = self.app.manager.clone();
        let cancel = self.asking.borrow().clone();
        let later = self.later();
        self.app.runtime.spawn(async move {
            let is_video = item.video || item.url.split(['?', '#']).next().is_some_and(|u| u.to_lowercase().ends_with(".m3u8"));
            let answer = if is_video {
                let options = RequestOptions {
                    headers: item.headers.clone(),
                    user_agent: item.user_agent.clone(),
                    referrer: item.referrer.clone(),
                    credentials: None,
                };
                match item.url.parse() {
                    Ok(url) => hls::variants(&manager.net(), &url, &options)
                        .await
                        .map(Answer::Video)
                        .map_err(|e| e.to_string()),
                    Err(_) => Err("This is not a web address".into()),
                }
            } else {
                manager.probe(&item, &cancel).await.map(Answer::from).map_err(|e| e.to_string())
            };
            later(Box::new(move |d| d.answered(answer)));
        });
    }

    /// For work on another thread: brings an answer back to this window, unless
    /// the question has changed.
    fn later(self: &Rc<Self>) -> impl FnOnce(Act) + Send + use<> {
        let question = self.question.get();
        // The dialog itself has to stay on the window's thread. It is found again
        // through this slot.
        let slot = WAITING.with(|s| {
            let mut s = s.borrow_mut();
            s.retain(|(_, w)| w.strong_count() > 0);
            // Never the same again: an answer for a closed window can come late.
            let id = NEXT.fetch_add(1, Relaxed);
            s.push((id, Rc::downgrade(self)));
            id
        });
        move |act| {
            on_window(move |_| {
                let dialog = WAITING.with(|s| {
                    s.borrow().iter().find(|(id, _)| *id == slot).and_then(|(_, d)| d.upgrade())
                });
                if let Some(d) = dialog.filter(|d| d.question.get() == question) {
                    act(&d);
                }
            });
        }
    }

    /// Begins with a file while the user is still looking at the question.
    fn begin(self: &Rc<Self>, meta: &Meta, answer: &str) {
        let items = self.items.borrow();
        let [one] = &items[..] else { return };
        if is_page(meta) || !self.app.manager.settings().start_early {
            return;
        }
        match self.app.manager.start_early(one) {
            Ok(id) => {
                *self.early.borrow_mut() = Some(id);
                let (me, answer) = (Rc::downgrade(self), answer.to_string());
                self.beat.start(TimerMode::Repeated, Duration::from_millis(500), move || {
                    if let Some(d) = me.upgrade() {
                        d.show_early(&answer);
                    }
                });
            }
            Err(e) => tracing::info!("not started early: {e}"),
        }
    }

    /// Tells the user if this is in the list already.
    fn recognise(&self, w: &AddWindow, meta: &Meta) -> bool {
        let url = self.items.borrow().first().map(|i| i.url.clone()).unwrap_or_default();
        let Some(v) = self.app.manager.find_same(&url, &meta.filename, meta.identity.size) else { return false };
        let d = &v.download;
        let is_done = d.status == Status::Done;
        let now = chrono::Local::now();
        w.set_known(
            match (is_done, v.size().filter(|s| *s > 0)) {
                (true, _) => tr!("You have this file since {}", format::date(d.finished.unwrap_or(d.added), now)),
                (false, Some(size)) => tr!("This is in the list already, {}% done", v.done().min(size) * 100 / size),
                (false, None) => tr!("This is in the list already"),
            }
            .into(),
        );
        w.set_known_done(is_done);
        self.known.set(Some(d.id));
        true
    }

    fn use_known(&self, act: impl FnOnce(&Rc<App>, &View)) {
        if let Some(v) = self.known.get().and_then(|id| self.app.manager.get(id)) {
            act(&self.app, &v);
        }
        self.close();
    }

    /// Tells how much is there already.
    fn show_early(&self, answer: &str) {
        let view = self.early.borrow().and_then(|id| self.app.manager.get(id));
        let (Some(w), Some(v)) = (self.window.upgrade(), view) else { return };
        transfers::note_speed(&mut self.history.borrow_mut(), &v);
        if let Some(size) = v.size().filter(|s| *s > 0 && v.done() > 0) {
            w.set_answer(tr!("{}, {}% already downloaded", answer, v.done().min(size) * 100 / size).into());
        }
    }

    fn drop_early(&self) {
        self.beat.stop();
        self.history.take();
        if let Some(id) = self.early.take() {
            let m = self.app.manager.clone();
            self.app.runtime.spawn(async move { m.discard(id).await });
        }
    }

    /// Goes on with the early download if the chosen options allow that.
    fn use_early(&self, new: &NewDownload) -> Option<Id> {
        let same = new.credentials.is_none()
            && new.mirrors.is_empty()
            && new.max_connections.is_none()
            && self.items.borrow().first().is_some_and(|i| i.referrer == new.referrer && i.url == new.url);
        let id = self.early.borrow_mut().take_if(|_| same)?;
        let (m, new) = (self.app.manager.clone(), new.clone());
        m.keep(id);
        let history = self.history.take();
        // The speed so far was that of the whole ZIP.
        self.app.histories.borrow_mut().insert(id, if new.inside.is_some() { History::default() } else { history });
        self.app.runtime.spawn(async move { m.decide(id, &new).await });
        Some(id)
    }

    fn answered(self: &Rc<Self>, answer: Result<Answer, String>) {
        let Some(w) = self.window.upgrade() else { return };
        w.set_checking(false);
        w.set_answer_is_bad(answer.is_err());
        self.will_grow(&w);
        let text = match answer {
            Ok(Answer::File(m)) => {
                self.suggest(&w, &m.filename);
                let size = m.identity.size.map_or_else(|| tr!("size unknown"), format::size);
                let text = if m.resumable { tr!("{}, can be resumed", size) } else { tr!("{}, cannot be resumed", size) };
                w.set_can_look_inside(can_look_inside(&m));
                w.set_is_page(is_page(&m));
                self.zip_size.set(m.identity.size.unwrap_or(0));
                if !self.recognise(&w, &m) {
                    self.begin(&m, &text);
                }
                text
            }
            Ok(Answer::Torrent(t)) => {
                self.suggest(&w, &t.name);
                let picks = t.wanted(None).map(|(_, f)| Pick {
                    name: f.path.to_string_lossy().into_owned().into(),
                    detail: format::size(f.size).into(),
                    checked: true,
                });
                let picks: Vec<Pick> = picks.collect();
                let text = match picks.len() {
                    1 => tr!("Torrent, {}", format::size(t.size_of(None))),
                    n => tr!(n => "Torrent with {n} file, {}", "Torrent with {n} files, {}", format::size(t.size_of(None))),
                };
                self.put_picks(&w, picks, t.wanted(None).map(|(_, f)| f.size).collect());
                w.set_torrent(true);
                *self.torrent.borrow_mut() = Some(t);
                text
            }
            Ok(Answer::Video(levels)) => {
                let mut qualities: Vec<Quality> = levels.iter().map(|v| Quality::UpTo(v.height)).collect();
                qualities.dedup();
                self.offer(&w, qualities);
                tr!("Video")
            }
            Ok(Answer::Page(page)) => self.show_page(&w, page),
            Err(e) => {
                // There is the place for it.
                if e == EngineError::AuthRequired.to_string() {
                    w.set_more(true);
                }
                lang::message(&e)
            }
        };
        w.set_answer(text.into());
    }

    fn show_page(&self, w: &AddWindow, page: Arc<Page>) -> String {
        let text = if page.entries.is_empty() {
            self.suggest(w, &page.title);
            let mut qualities: Vec<Quality> = page.heights().into_iter().map(|h| Quality::UpTo(Some(h))).collect();
            if qualities.is_empty() {
                qualities.push(Quality::UpTo(None));
            }
            if page.has_sound() {
                qualities.push(Quality::Sound);
            }
            self.offer(w, qualities);
            self.offer_subtitles(w, page.subtitles.iter().map(|s| (s.key.clone(), s.title.clone())).collect());
            page.seconds.map_or_else(|| tr!("Video"), |s| tr!("Video, {}", format::length(s)))
        } else {
            // Each has its own qualities, which are not known yet.
            let usual = [2160, 1080, 720, 480].map(|h| Quality::UpTo(Some(h)));
            self.offer(w, [Quality::UpTo(None)].into_iter().chain(usual).chain([Quality::Sound]).collect());
            let picks = page.entries.iter().map(|e| Pick {
                name: e.title.as_str().into(),
                detail: e.seconds.map(format::length).unwrap_or_default().into(),
                checked: true,
            });
            self.put_picks(w, picks.collect(), Vec::new());
            self.offer_subtitles(w, [("ar", "Arabic"), ("en", "English")].map(|(k, t)| (k.into(), t.into())).into());
            w.set_videos(true);
            tr!(page.entries.len() => "{n} video in {}", "{n} videos in {}", page.title)
        };
        *self.page.borrow_mut() = Some(page);
        text
    }

    /// Fills in a name, unless the user already chose one.
    fn suggest(&self, w: &AddWindow, name: &str) {
        if w.get_name().is_empty() || w.get_name() == self.detected.borrow().as_str() {
            w.set_name(name.into());
            *self.detected.borrow_mut() = name.into();
        }
        self.show_category(w);
    }

    /// Offers to keep a chosen folder for this kind of file.
    fn show_category(&self, w: &AddWindow) {
        let settings = self.app.manager.settings();
        let category = if settings.sort_into_folders { settings.categorize(&w.get_name()).0 } else { String::new() };
        w.set_category(lang::text(&category).into());
    }

    fn submit(self: &Rc<Self>, now: bool) {
        // Enter can be faster than the pause after typing.
        if self.delay.running() {
            self.delay.stop();
            self.read_links();
        }
        let Some(w) = self.window.upgrade() else { return };
        let text = |s: SharedString| Some(s.trim().to_string()).filter(|s| !s.is_empty());
        let many = w.get_many();
        let sum = text(w.get_checksum()).filter(|_| !many);
        if sum.as_deref().is_some_and(|c| checksum::normalize(c).is_none()) {
            return w.set_error(tr!("The checksum should be MD5, SHA-1, SHA-256 or SHA-512 in hex").into());
        }
        if text(w.get_folder()).is_some_and(|f| !std::path::Path::new(&f).is_absolute()) {
            return w.set_error(tr!("The folder has to be a full path, such as C:\\Downloads").into());
        }
        let picks = self.all_picks(&w);
        let subtitles = self.subtitles.borrow().get((w.get_subtitle() - 1) as usize).cloned();
        let torrent = self.torrent.borrow().clone();
        let mut chosen: Vec<NewDownload> = self
            .items
            .borrow()
            .iter()
            .enumerate()
            .filter(|(i, _)| !many || picks.get(*i).is_some_and(|p| p.checked))
            .map(|(_, item)| {
                let mut n = item.clone();
                n.start = if now { Start::Now } else { Start::Queue };
                // Many at once would overload both sides, so the queue decides.
                if many {
                    n.start = Start::Queue;
                }
                n.dir = text(w.get_folder()).map(Into::into);
                n.queue = self.queues.get(w.get_queue() as usize).copied();
                n.referrer = text(w.get_referrer()).or(n.referrer);
                n.max_connections = Some(w.get_connections() as usize)
                    .filter(|c| *c != self.app.manager.settings().max_connections);
                n.speed_limit = w.get_limit().max(0) as u64 * 1024;
                if let Some(user) = text(w.get_user()) {
                    n.credentials = Some(Credentials { user, password: w.get_password().into() });
                }
                if !many {
                    n.name = text(w.get_name()).filter(|t| *t != *self.detected.borrow());
                    n.checksum = sum.clone();
                    n.mirrors = batch::find_links(&w.get_mirrors());
                    match self.qualities.borrow().get(w.get_quality() as usize) {
                        Some(Quality::UpTo(h)) => n.max_height = *h,
                        Some(Quality::Sound) => n.sound_only = true,
                        None => {}
                    }
                    n.subtitles = subtitles.clone();
                    if let Some(zip) = &*self.zip.borrow() {
                        let files: Vec<usize> = (0..picks.len()).filter(|i| picks[*i].checked).collect();
                        n.inside = (!files.is_empty()).then(|| zip.choose(files, &self.detected.borrow()));
                    }
                    if let Some(t) = &torrent {
                        let files = t.wanted(None).zip(picks.iter());
                        let checked: Vec<usize> = files.filter(|(_, p)| p.checked).map(|((i, _), _)| i).collect();
                        n.only_files = (checked.len() < picks.len()).then_some(checked);
                        n.torrent = t.bytes.clone();
                    }
                }
                n
            })
            .collect();
        if chosen.is_empty() {
            let nothing_checked = many && !picks.is_empty();
            return w.set_error(if nothing_checked { tr!("Choose at least one link") } else { tr!("Paste a link that starts with http, https, ftp or magnet") }.into());
        }
        let page = self.page.borrow().clone().filter(|p| !p.entries.is_empty());
        if let Some(page) = page {
            let checked = page.entries.iter().zip(picks.iter()).filter(|(_, p)| p.checked).map(|(e, _)| e);
            chosen = checked
                .map(|e| NewDownload {
                    url: e.url.clone().unwrap_or_else(|| chosen[0].url.clone()),
                    item: e.url.is_none().then_some(e.item),
                    name: Some(e.title.clone()),
                    // Many at once would overload both sides here too.
                    start: if page.entries.len() > 4 { Start::Queue } else { chosen[0].start },
                    ..chosen[0].clone()
                })
                .collect();
            if chosen.is_empty() {
                return w.set_error(tr!("Choose at least one video").into());
            }
        }
        if !self.subtitles.borrow().is_empty() {
            let wanted = subtitles.unwrap_or_default();
            if self.app.manager.settings().subtitles != wanted {
                self.app.change(|s| s.subtitles = wanted);
            }
        }
        let folder = text(w.get_folder()).map(std::path::PathBuf::from).filter(|f| f.is_absolute());
        if let Some(folder) = folder.filter(|_| w.get_keep_folder() && !many) {
            let name = w.get_category();
            self.app.change(|s| {
                if let Some(c) = s.categories.iter_mut().find(|c| c.name == name.as_str()) {
                    c.dir = folder;
                }
            });
        }
        if w.get_remember() {
            for n in &chosen {
                if let Some(c) = &n.credentials {
                    self.app.report(self.app.manager.remember_sign_in(&n.url, c));
                }
            }
        }
        let mut started = Vec::new();
        for n in &chosen {
            let added = self.use_early(n).map_or_else(|| self.app.manager.add(n), Ok);
            match added {
                Ok(id) if n.start == Start::Now => started.push(id),
                Ok(_) => {}
                Err(e) => return w.set_error(e.to_string().into()),
            }
        }
        self.app.refresh();
        self.close();
        transfers::started(&self.app, &started, true);
    }
}

enum Answer {
    File(Box<Meta>),
    Video(Vec<hls::Variant>),
    Torrent(Arc<Torrent>),
    Page(Arc<Page>),
}

impl From<Found> for Answer {
    fn from(f: Found) -> Self {
        match f {
            Found::File(m) => Answer::File(m),
            Found::Torrent(t) => Answer::Torrent(t),
            Found::Site(p) => Answer::Page(p),
        }
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);
thread_local! {
    static WAITING: RefCell<Vec<(u64, std::rc::Weak<Dialog>)>> = const { RefCell::new(Vec::new()) };
}

fn is_page(meta: &Meta) -> bool {
    meta.content_type.as_deref().is_some_and(|t| t.starts_with("text/html"))
}

/// The copied text, if it is nothing but one link to a file, a torrent or a
/// video.
pub fn link_of_file(text: &str, settings: &Settings) -> Option<String> {
    let text = text.trim();
    if text.len() > 4096 || text.contains(char::is_whitespace) {
        return None;
    }
    if torrent::is_magnet(text) || is_video_page(text) {
        return Some(text.to_string());
    }
    let url: url::Url = text.parse().ok().filter(|u: &url::Url| matches!(u.scheme(), "http" | "https" | "ftp" | "ftps"))?;
    let name = url.path_segments()?.next_back()?.to_lowercase();
    let is_image = |e: &str| settings.categories.iter().any(|c| c.name == "Images" && c.extensions.iter().any(|x| x == e));
    let ending = name.rsplit_once('.').map(|(_, e)| e).filter(|e| !is_image(e))?;
    let known = ending == "torrent" || settings.categories.iter().any(|c| c.extensions.iter().any(|x| x == ending));
    known.then(|| text.to_string())
}

fn is_video_page(url: &str) -> bool {
    url.parse().is_ok_and(|u| site::is_video_page(&u))
}

fn name_in(url: &str) -> Option<String> {
    if let Ok(m) = torrent::Magnet::parse(url) {
        return m.name;
    }
    minzal_core::engine::naming::from_url(&url.parse().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_text_that_is_worth_a_question() {
        let s = Settings::default();
        let ask = |t: &str| link_of_file(t, &s).is_some();
        assert!(ask(" https://a.example/x/File.ZIP?key=1\n") && ask("https://youtu.be/abc"));
        assert!(ask("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"));
        assert!(!ask("https://a.example/page.html") && !ask("https://a.example/") && !ask("https://a.example/cat.jpg"));
        assert!(!ask("see https://a.example/x.zip") && !ask("x.zip") && !ask("") && !ask("file:///c:/x.zip"));
    }
}
