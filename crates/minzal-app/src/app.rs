//! The main window: shows the list and passes on what the user asks for.

use crate::history::History;
use crate::lang::{self, tr};
use crate::rows::{self, Place};
use crate::ui::{MainWindow, Palette, Row, TitleBar, Tray};
use crate::{add, dialogs, format, place, platform, transfers};
use minzal_core::{AfterQueue, Event, Id, Kind, Manager, NewDownload, Settings, Sharing, Status, Theme, View};
use slint::winit_030::WinitWindowAccessor;
use slint::{CloseRequestResponse, ComponentHandle, Global, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::broadcast::{Receiver, error::RecvError};

pub struct App {
    pub manager: Manager,
    pub runtime: Handle,
    pub window: MainWindow,
    tray: Option<Tray>,
    accent: Cell<Option<platform::Accent>>,
    rows: Rc<VecModel<Row>>,
    /// The ids in the order shown.
    order: RefCell<Vec<Id>>,
    selected: RefCell<BTreeSet<Id>>,
    /// Where a selection with Shift begins.
    anchor: Cell<Option<Id>>,
    /// The row that the keyboard moves from.
    cursor: Cell<Option<Id>>,
    place: RefCell<Place>,
    /// Open dialogs. Dropping one closes it.
    pub open: RefCell<Vec<(u64, Box<dyn std::any::Any>)>>,
    next_dialog: Cell<u64>,
    /// Finished while something filled the screen. Shown afterwards.
    pub waiting: RefCell<Vec<Id>>,
    /// How many looks at the downloads ago something last moved.
    quiet: Cell<u32>,
    /// Whether Windows was asked not to sleep.
    is_awake: Cell<bool>,
    /// The window that links can be dropped on.
    drop_target: Cell<isize>,
    /// What the button in the taskbar shows.
    shown_progress: Cell<Option<u32>>,
    /// How fast the downloads in the small window were.
    pub histories: RefCell<HashMap<Id, History>>,
    /// Archives that are being unpacked, or why that failed.
    pub unpacking: RefCell<HashMap<Id, Option<String>>>,
    /// Removed a moment ago. Can still come back.
    removed: RefCell<Vec<Id>>,
    /// Hides the offer to bring them back.
    removed_timer: Timer,
    /// Waits for a new link from the page that was opened for it.
    awaited: Cell<Option<(Id, Instant)>>,
}

/// How long something removed can come back.
const SECOND_THOUGHTS: Duration = Duration::from_secs(12);
/// How long a link from the browser may take to be the new one.
const NEW_LINK: Duration = Duration::from_secs(15 * 60);

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Runs `f` on the window's thread, from any thread.
pub fn on_window(f: impl FnOnce(&Rc<App>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_app(f));
}

fn with_app(f: impl FnOnce(&Rc<App>)) {
    // The clone ends the borrow, so `f` may come back here.
    if let Some(app) = APP.with(|a| a.borrow().clone()) {
        f(&app);
    }
}

pub fn run(
    manager: Manager,
    events: Receiver<Event>,
    runtime: Handle,
    hidden: bool,
    links: Vec<NewDownload>,
) -> Result<(), Box<dyn std::error::Error>> {
    platform::prepare_windows()?;
    let window = MainWindow::new()?;
    lang::choose(manager.settings().language);
    let tray = Tray::new().map_err(|e| tracing::warn!("no tray icon: {e}")).ok();
    let rows = Rc::new(VecModel::default());
    window.set_rows(ModelRc::from(rows.clone()));
    let app = Rc::new(App {
        manager,
        runtime,
        window,
        tray,
        accent: Cell::default(),
        rows,
        order: RefCell::default(),
        selected: RefCell::default(),
        anchor: Cell::new(None),
        cursor: Cell::new(None),
        is_awake: Cell::new(false),
        drop_target: Cell::new(0),
        place: RefCell::new(Place::All),
        open: RefCell::default(),
        next_dialog: Cell::new(0),
        waiting: RefCell::default(),
        quiet: Cell::new(0),
        shown_progress: Cell::new(None),
        histories: RefCell::default(),
        unpacking: RefCell::default(),
        removed: RefCell::default(),
        removed_timer: Timer::default(),
        awaited: Cell::new(None),
    });
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    app.connect();
    app.listen(events);
    app.dress(&app.window);
    platform::mirror_menus();
    platform::follow_accent(|accent| {
        on_window(move |a| {
            a.accent.set(Some(accent));
            a.apply_accent();
        })
    });
    platform::register(app.manager.settings().start_with_system);

    app.refresh();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(250), || with_app(|a| a.tick()));

    // Without a tray icon a hidden app could never be reached again.
    if !hidden || app.tray.is_none() {
        place::show(&app, &app.window, true)?;
    }
    if !links.is_empty() {
        // Once the main window is there, or it would cover this one.
        Timer::single_shot(Duration::from_millis(100), || with_app(|a| add::open(a, links)));
    }
    slint::run_event_loop_until_quit()?;
    drop(timer);
    APP.with(|a| a.borrow_mut().take());
    Ok(())
}

impl App {
    fn connect(self: &Rc<Self>) {
        let w = &self.window;
        w.on_add(|| with_app(|a| add::open(a, Vec::new())));
        w.on_start_selected(|| with_app(|a| a.report(a.manager.start(&a.chosen()))));
        w.on_pause_selected(|| with_app(|a| a.pause(a.chosen())));
        w.on_start_or_pause(|| {
            with_app(|a| {
                let ids = a.chosen();
                let running = ids.iter().filter_map(|i| a.manager.get(*i)).any(|v| matches!(v.download.status, Status::Active | Status::Queued));
                if running {
                    a.pause(ids);
                } else {
                    a.report(a.manager.start(&ids));
                }
            })
        });
        w.on_remove(|files| with_app(|a| a.remove(files)));
        w.on_start_all(|| with_app(App::start_all));
        w.on_pause_all(|| with_app(App::pause_all));
        w.on_toggle_limit(|| with_app(|a| a.change(|s| s.limit_speed = !s.limit_speed)));
        w.on_open_settings(|| with_app(dialogs::settings));
        w.on_open_grabber(|| with_app(dialogs::grabber));
        w.on_open_queue(|key| {
            with_app(|a| {
                let id = match Place::from_key(&key) {
                    Place::Queue(id) => Some(id),
                    _ => None,
                };
                dialogs::queue(a, id);
            })
        });
        w.on_toggle_queue(|key| {
            with_app(|a| {
                if let Place::Queue(id) = Place::from_key(&key) {
                    let running = a.manager.queues().iter().any(|q| q.id == id && q.running);
                    a.report(a.manager.set_queue_running(id, !running));
                }
            })
        });
        w.on_search_changed(|| {
            with_app(|a| {
                // Nothing may stay selected out of sight.
                a.selected.borrow_mut().clear();
                a.refresh();
            })
        });
        w.on_choose_place(|key| {
            with_app(|a| {
                *a.place.borrow_mut() = Place::from_key(&key);
                a.window.set_place(key);
                a.selected.borrow_mut().clear();
                a.refresh();
            })
        });
        w.on_row_clicked(|id, ctrl, shift| with_app(|a| a.click(id.into(), ctrl, shift)));
        w.on_row_menu(|id| {
            with_app(|a| {
                if !a.selected.borrow().contains(&id.into()) {
                    a.click(id.into(), false, false);
                }
            })
        });
        w.on_select_all(|| {
            with_app(|a| {
                *a.selected.borrow_mut() = a.order.borrow().iter().copied().collect();
                a.refresh();
            })
        });
        w.on_move_selection(|step, extend| with_app(|a| a.step(step, extend)));
        w.on_open_file(|| {
            with_app(|a| {
                let (done, others): (Vec<View>, _) = a.chosen_views().into_iter().partition(|v| v.download.status == Status::Done);
                done.iter().for_each(|v| a.open_file(&v.download));
                if done.is_empty() {
                    transfers::follow(a, &others.iter().map(|v| v.download.id).collect::<Vec<_>>());
                }
            })
        });
        w.on_unpack(|| {
            with_app(|a| {
                for v in a.chosen_views().iter().filter(|v| transfers::is_archive(v)) {
                    transfers::unpack(a, v.download.id);
                }
            })
        });
        w.on_drag_files(|| {
            with_app(|a| {
                let done = a.chosen_views().into_iter().filter(|v| v.download.status == Status::Done);
                let files: Vec<_> = done.map(|v| v.download.path()).collect();
                platform::drag(&a.window, &files);
            })
        });
        w.on_open_folder(|| {
            with_app(|a| {
                if let Some(v) = a.chosen_views().first() {
                    platform::reveal(&v.download.path());
                }
            })
        });
        w.on_copy_link(|| {
            with_app(|a| {
                let links: Vec<_> = a.chosen_views().iter().filter_map(|v| v.download.urls.first().cloned()).collect();
                if !links.is_empty() {
                    platform::copy(&links.join("\n"));
                }
            })
        });
        w.on_rename(|| with_app(App::rename));
        w.on_move_files(|| with_app(App::move_files));
        w.on_remove_finished(|| {
            with_app(|a| {
                let done = |v: &View| v.download.status == Status::Done && !v.is_sharing();
                a.remove_these(a.manager.list().into_iter().filter(done).collect(), false);
            })
        });
        w.on_limit_selected(|limit| with_app(|a| a.limit(limit)));
        w.on_change_link(|| {
            with_app(|a| {
                let Some(v) = a.chosen_views().into_iter().next() else { return };
                let (id, old) = (v.download.id, v.download.urls[0].clone());
                dialogs::prompt(
                    a,
                    dialogs::Prompt {
                        heading: tr!("Replace link"),
                        message: tr!("Use this when a link has expired. What is already downloaded is kept."),
                        input: Some(old),
                        yes: tr!("Replace"),
                        countdown: None,
                    },
                    move |a, text| a.report(a.manager.set_link(id, &text)),
                );
            })
        });
        w.on_restart(|| {
            with_app(|a| a.chosen().iter().for_each(|id| a.report(a.manager.restart(*id))))
        });
        w.on_share(|on| with_app(|a| a.report(a.manager.set_sharing(&a.chosen(), on))));
        w.on_shift(|earlier| {
            with_app(|a| {
                if let [id] = a.chosen()[..] {
                    a.report(a.manager.shift(id, earlier));
                }
            })
        });
        w.on_move_to_queue(|key| {
            with_app(|a| {
                if let Place::Queue(q) = Place::from_key(&key) {
                    a.report(a.manager.set_queue(&a.chosen(), q));
                }
            })
        });
        w.on_sort(|column| {
            with_app(|a| {
                let same = a.window.get_sort_column() == column;
                a.window.set_sort_descending(if same { !a.window.get_sort_descending() } else { column == 5 });
                a.window.set_sort_column(column);
                a.refresh();
            })
        });
        w.on_dismiss_notice(|| with_app(|a| a.tell("", false)));
        w.on_undo(|| {
            with_app(|a| {
                let ids = a.removed.take();
                a.tell("", false);
                *a.selected.borrow_mut() = ids.iter().copied().collect();
                a.report(a.manager.bring_back(&ids));
            })
        });
        w.on_open_page(|| with_app(|a| a.chosen().first().iter().for_each(|id| a.open_page(**id))));

        w.window().on_close_requested(|| {
            with_app(|a| {
                let settings = a.manager.settings();
                if a.tray.is_none() || !settings.close_to_tray {
                    return a.quit();
                }
                if !settings.tray_explained {
                    a.change(|s| s.tray_explained = true);
                    platform::notify(&tr!("Minzal is still running"), &tr!("Downloads go on. Quit from the icon next to the clock."), None);
                }
            });
            CloseRequestResponse::HideWindow
        });

        if let Some(t) = &self.tray {
            t.on_show_window(|| with_app(|a| a.show()));
            t.on_add(|| with_app(|a| add::open(a, Vec::new())));
            t.on_start_all(|| with_app(App::start_all));
            t.on_pause_all(|| with_app(App::pause_all));
            t.on_toggle_limit(|| with_app(|a| a.change(|s| s.limit_speed = !s.limit_speed)));
            t.on_toggle_notify(|| with_app(|a| a.change(|s| s.notify = !s.notify)));
            t.on_open_settings(|| with_app(dialogs::settings));
            t.on_quit(|| with_app(|a| a.quit()));
        }
    }

    /// Brings news from the core to this thread.
    fn listen(&self, mut events: Receiver<Event>) {
        self.runtime.spawn(async move {
            loop {
                match events.recv().await {
                    Ok(e) => on_window(move |a| a.handle(e)),
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                }
            }
        });
    }

    fn handle(self: &Rc<Self>, event: Event) {
        self.quiet.set(0);
        match event {
            // The timer picks these up within a quarter of a second.
            Event::Changed => {}
            Event::Finished(id) => {
                self.announce(id, &tr!("Download finished"));
                transfers::finished(self, id);
            }
            Event::Failed(id) => {
                self.announce(id, &tr!("Download failed"));
                transfers::failed(self, id);
            }
            Event::Confirm(items) => {
                if !self.is_new_link(&items) {
                    add::open(self, items);
                }
            }
            Event::Started(ids) => transfers::started(self, &ids, false),
            Event::ShowWindow => self.show(),
            Event::Quit => self.quit(),
            Event::QueueFinished(_, AfterQueue::Nothing) => {}
            Event::QueueFinished(_, AfterQueue::Exit) => self.quit(),
            Event::QueueFinished(_, action) => {
                dialogs::prompt(
                    self,
                    dialogs::Prompt {
                        heading: if action == AfterQueue::Sleep { tr!("The computer will sleep") } else { tr!("The computer will shut down") },
                        message: tr!("All downloads in the queue have finished."),
                        input: None,
                        yes: tr!("Do it now"),
                        countdown: Some(60),
                    },
                    move |a, _| {
                        let m = a.manager.clone();
                        a.runtime.spawn(async move {
                            if action == AfterQueue::ShutDown {
                                m.shutdown().await;
                            }
                            if let Err(e) = minzal_core::power::perform(action) {
                                tracing::error!("could not sleep or shut down: {e}");
                            }
                        });
                    },
                );
            }
        }
    }

    fn announce(&self, id: Id, title: &str) {
        // Who looks at the list sees it there.
        let settings = self.manager.settings();
        let window = self.window.window();
        let in_view = window.is_visible() && !window.is_minimized();
        if let Some(v) = self.manager.get(id).filter(|_| settings.notify && !self.has_keyboard()) {
            let d = &v.download;
            // A finished one also gets a window of its own.
            if in_view && settings.show_finished && d.status == Status::Done {
                return;
            }
            let body = d.error.clone().map_or(d.title(), |e| format!("{}\n{}", d.title(), lang::message(&e)));
            platform::notify(title, &body, (d.status == Status::Done).then(|| d.path()));
        }
    }

    /// Whether the main window is the one in use.
    fn has_keyboard(&self) -> bool {
        self.window.window().with_winit_window(|w| w.has_focus()).unwrap_or(false)
    }

    pub fn change(self: &Rc<Self>, f: impl FnOnce(&mut Settings)) {
        let mut s = self.manager.settings();
        f(&mut s);
        self.report(self.manager.set_settings(s));
    }

    /// Shows an error above the list.
    pub fn report<T, E: std::fmt::Display>(self: &Rc<Self>, result: Result<T, E>) {
        if let Err(e) = result {
            self.tell(&lang::message(&e.to_string()), false);
        }
        self.refresh();
    }

    /// Shows a message above the list, or takes it away.
    fn tell(&self, text: &str, can_undo: bool) {
        self.removed_timer.stop();
        self.window.set_notice(text.into());
        self.window.set_can_undo(can_undo);
    }

    /// Opens the page with the link of a download. If the user clicks the link
    /// there, the download goes on with it.
    pub fn open_page(self: &Rc<Self>, id: Id) {
        let Some(page) = self.manager.get(id).and_then(|v| v.download.referrer) else { return };
        self.awaited.set(Some((id, Instant::now())));
        platform::open_web(&page);
        self.tell(&tr!("Click the download on that page again. Minzal goes on where it stopped"), false);
    }

    /// Goes on with the download whose page was opened, if this is its new link.
    fn is_new_link(self: &Rc<Self>, items: &[NewDownload]) -> bool {
        let ([item], Some((id, since))) = (items, self.awaited.get()) else { return false };
        let Some(v) = self.manager.get(id).filter(|v| v.download.status != Status::Done) else { return false };
        let d = &v.download;
        let size = d.inside.as_ref().map_or(d.size, |w| Some(w.size));
        let is_same = match (item.size, size) {
            (Some(a), Some(b)) => a == b,
            _ => item.name.as_ref() == Some(&d.name),
        };
        if since.elapsed() > NEW_LINK || !is_same {
            return false;
        }
        self.awaited.set(None);
        self.tell("", false);
        self.report(self.manager.renew(id, item));
        transfers::started(self, &[id], true);
        true
    }

    fn start_all(self: &Rc<Self>) {
        self.report(self.manager.resume_all());
        for q in self.manager.queues().iter().filter(|q| !q.running) {
            self.report(self.manager.set_queue_running(q.id, true));
        }
    }

    fn pause_all(self: &Rc<Self>) {
        self.pause(self.manager.list().iter().map(|v| v.download.id).collect());
    }

    /// Asks first if that would lose something.
    pub fn pause(self: &Rc<Self>, ids: Vec<Id>) {
        const WORTH_ASKING: u64 = 5 * 1024 * 1024;
        let views = ids.iter().filter_map(|id| self.manager.get(*id));
        let losing: Vec<View> = views
            .filter(|v| v.live.is_some() && v.download.kind == Kind::File && !v.download.resumable)
            .filter(|v| v.download.status == Status::Active && v.done() > WORTH_ASKING)
            .collect();
        let act = move |a: &Rc<App>, _: String| a.report(a.manager.pause(&ids));
        let Some(first) = losing.first() else { return act(self, String::new()) };
        let lost = format::size(losing.iter().map(View::done).sum());
        let heading = match losing.len() {
            1 => tr!("Pause {}?", first.download.title()),
            n => tr!(n => "Pause {n} download that cannot be resumed?", "Pause {n} downloads that cannot be resumed?"),
        };
        let message = tr!("The server cannot resume, so it would start from zero later. {} would be lost.", lost);
        dialogs::prompt(self, dialogs::Prompt { heading, message, input: None, yes: tr!("Pause"), countdown: None }, act);
    }

    /// Opens a finished file, or says that it is gone.
    pub fn open_file(self: &Rc<Self>, d: &minzal_core::Download) {
        if d.path().exists() {
            platform::open(&d.path());
        } else {
            self.tell(&tr!("{} is no longer in {}", d.name, d.dir.display()), false);
        }
    }

    pub fn show(self: &Rc<Self>) {
        if self.window.window().is_visible() {
            place::front(&self.window, true);
        } else {
            self.report(place::show(self, &self.window, true));
        }
        self.refresh();
    }

    /// Brings an open dialog of this kind to the front, if there is one.
    pub fn raise_open<C: ComponentHandle + 'static>(&self) -> bool {
        let open = self.open.borrow();
        let found = open.iter().find_map(|(_, d)| d.downcast_ref::<C>());
        found.inspect(|d| place::front(*d, true)).is_some()
    }

    fn quit(&self) {
        // Progress is saved after the event loop ends.
        let _ = self.window.hide();
        self.open.borrow_mut().clear();
        let _ = slint::quit_event_loop();
    }

    fn remove(self: &Rc<Self>, delete_files: bool) {
        self.remove_these(self.chosen_views(), delete_files);
    }

    fn remove_these(self: &Rc<Self>, views: Vec<View>, delete_files: bool) {
        if views.is_empty() {
            return;
        }
        let new: Vec<Id> = views.iter().map(|v| v.download.id).collect();
        let what = if new.len() == 1 { views[0].download.title() } else { tr!(new.len() => "{n} download", "{n} downloads") };
        let heading = tr!("Remove {}?", what);
        let act = move |a: &Rc<App>, _: String| {
            let mut ids = new.clone();
            // One undo brings back all that were removed shortly after another.
            if a.window.get_can_undo() {
                ids.extend(a.removed.borrow().iter().filter(|id| !new.contains(id)));
            }
            let what = if ids.len() == new.len() { what.clone() } else { tr!(ids.len() => "{n} download", "{n} downloads") };
            let result = {
                let _in_runtime = a.runtime.enter();
                a.manager.remove_later(&ids, delete_files, SECOND_THOUGHTS)
            };
            if result.is_ok() {
                a.tell(&tr!("Removed {}", what), true);
                *a.removed.borrow_mut() = ids;
                a.removed_timer.start(TimerMode::SingleShot, SECOND_THOUGHTS, || with_app(|a| a.tell("", false)));
            }
            a.report(result);
        };
        if !delete_files {
            return act(self, String::new());
        }
        let message = match cfg!(windows) {
            true => tr!("The downloaded files go to the Recycle Bin."),
            false => tr!("The downloaded files will be deleted from the disk."),
        };
        dialogs::prompt(
            self,
            dialogs::Prompt { heading, message, input: None, yes: tr!("Remove"), countdown: None },
            act,
        );
    }

    fn rename(self: &Rc<Self>) {
        let Some(v) = self.chosen_views().into_iter().next() else { return };
        let id = v.download.id;
        dialogs::prompt(
            self,
            dialogs::Prompt {
                heading: tr!("Rename"),
                message: String::new(),
                input: Some(v.download.name.clone()),
                yes: tr!("Rename"),
                countdown: None,
            },
            move |a, name| a.relocate(vec![id], Some(name), None),
        );
    }

    fn move_files(self: &Rc<Self>) {
        let ids = self.chosen();
        if !ids.is_empty() {
            dialogs::pick_folder(move |dir| with_app(|a| a.relocate(ids, None, Some(dir.into()))));
        }
    }

    /// Another drive can take a while, so this happens in the background.
    fn relocate(self: &Rc<Self>, ids: Vec<Id>, name: Option<String>, dir: Option<std::path::PathBuf>) {
        let m = self.manager.clone();
        self.runtime.spawn(async move {
            for id in ids {
                let result = m.relocate(id, name.as_deref(), dir.as_deref()).await;
                on_window(move |a| a.report(result));
            }
        });
    }

    /// Limits the speed of the chosen downloads, in kB per second.
    fn limit(self: &Rc<Self>, limit: i32) {
        let ids = self.chosen();
        let set = move |a: &Rc<App>, limit: u64| {
            for id in &ids {
                a.report(a.manager.set_speed_limit(*id, limit * 1024));
            }
        };
        if let Ok(limit) = u64::try_from(limit) {
            return set(self, limit);
        }
        dialogs::prompt(
            self,
            dialogs::Prompt {
                heading: tr!("Limit its speed"),
                message: tr!("In KB per second. 1024 is 1 MB per second, and 0 is no limit."),
                input: Some("2048".into()),
                yes: tr!("Limit"),
                countdown: None,
            },
            move |a, text| match text.trim().parse::<u32>() {
                Ok(limit) => set(a, limit.into()),
                Err(_) => a.report(Err::<(), _>("That is not a number, so the limit stays as it was")),
            },
        );
    }

    /// Asks about links and torrent files that were dropped on the window.
    #[cfg(windows)]
    pub fn dropped(self: &Rc<Self>, texts: &[String]) {
        match texts.iter().map(|t| minzal_core::batch::read_items(t)).collect::<Result<Vec<_>, _>>() {
            Ok(items) => add::open(self, items.concat()),
            Err(e) => self.report(Err::<(), _>(e)),
        }
    }

    // ---- Selection ----

    fn chosen(&self) -> Vec<Id> {
        let selected = self.selected.borrow();
        self.order.borrow().iter().copied().filter(|id| selected.contains(id)).collect()
    }

    fn chosen_views(&self) -> Vec<View> {
        self.chosen().iter().filter_map(|id| self.manager.get(*id)).collect()
    }

    fn click(self: &Rc<Self>, id: Id, ctrl: bool, shift: bool) {
        self.cursor.set(Some(id));
        {
            let mut sel = self.selected.borrow_mut();
            let order = self.order.borrow();
            let at = |id: Id| order.iter().position(|o| *o == id);
            match (shift, self.anchor.get().and_then(at), at(id)) {
                (true, Some(a), Some(b)) => {
                    sel.clear();
                    sel.extend(&order[a.min(b)..=a.max(b)]);
                }
                _ if ctrl => {
                    if !sel.remove(&id) {
                        sel.insert(id);
                    }
                    self.anchor.set(Some(id));
                }
                _ => {
                    *sel = BTreeSet::from([id]);
                    self.anchor.set(Some(id));
                }
            }
        }
        self.refresh();
    }

    fn step(self: &Rc<Self>, by: i32, extend: bool) {
        let target = {
            let order = self.order.borrow();
            let selected = self.selected.borrow();
            let at = order.iter().position(|id| self.cursor.get() == Some(*id) && selected.contains(id));
            let at = at.or_else(|| order.iter().position(|id| selected.contains(id))).map_or(-1, |i| i as i32);
            let next = (at + by).min(order.len() as i32 - 1).max(0);
            order.get(next as usize).map(|id| (*id, next))
        };
        if let Some((id, row)) = target {
            self.click(id, false, extend);
            self.window.set_current_row(row);
        }
    }

    // ---- Drawing ----

    /// Four times a second. Does next to nothing while nothing happens.
    fn tick(self: &Rc<Self>) {
        self.watch_clipboard();
        let quiet = self.quiet.get() + 1;
        self.quiet.set(quiet);
        if quiet < 4 || quiet.is_multiple_of(40) || !self.waiting.borrow().is_empty() {
            self.refresh();
        }
        if quiet == 20 {
            platform::release_memory();
        }
    }

    /// Asks about a link as soon as it is copied, if the user wants that.
    fn watch_clipboard(self: &Rc<Self>) {
        // What was copied before the start or by Minzal itself is not news.
        let is_new = platform::clipboard_changed();
        if !is_new || !self.manager.settings().watch_clipboard || self.has_keyboard() {
            return;
        }
        let text = platform::clipboard();
        if let Some(link) = add::link_of_file(&text, &self.manager.settings()) {
            add::open(self, vec![NewDownload { url: link, ..Default::default() }]);
        }
    }

    pub fn refresh(self: &Rc<Self>) {
        transfers::show_waiting(self);
        let mut list = self.manager.list();
        transfers::refresh(self, &list);
        if list.iter().any(|v| v.live.is_some()) {
            self.quiet.set(0);
        }
        let speed: f64 = list.iter().map(View::speed).sum();
        let sent: f64 = list.iter().filter_map(|v| v.live.as_ref()).map(|l| l.sent_per_sec).sum();
        let sharing = list.iter().filter(|v| v.is_sharing()).count();
        let active = list.iter().filter(|v| v.live.is_some()).count() - sharing;
        let settings = self.manager.settings();
        if let Some(t) = &self.tray {
            t.set_notify(settings.notify);
            t.set_limit_on(settings.limit_speed);
            t.set_tip(if active > 0 { tr!("{} active, {}", active, format::speed(speed)) } else { tr!("Minzal") }.into());
        }
        let is_awake = settings.keep_awake && self.manager.is_working();
        if self.is_awake.replace(is_awake) != is_awake {
            platform::keep_awake(is_awake);
        }
        if !self.window.window().is_visible() {
            self.shown_progress.set(None);
            return;
        }
        self.drop_target.set(platform::accept_drops(self.window.window(), self.drop_target.get()));
        let progress = rows::overall(&list);
        if self.shown_progress.replace(progress) != progress {
            platform::taskbar(self.window.window(), progress);
        }
        let w = &self.window;
        update(&w.get_places(), rows::places(&list), |m| w.set_places(m));
        update(&w.get_categories(), rows::categories(&list, &settings), |m| w.set_categories(m));
        update(&w.get_queues(), rows::queues(&list, &self.manager.queues()), |m| w.set_queues(m));

        let waiting = list.iter().filter(|v| v.download.status == Status::Queued).count();
        let mut summary = tr!("{} downloading, {} waiting", active, waiting);
        if sharing > 0 {
            summary = tr!("{}, {} sharing", summary, sharing);
        }
        w.set_summary(summary.into());
        let (today, month) = self.manager.traffic();
        w.set_traffic(if month > 0 { tr!("{} today, {} in 30 days", format::size(today), format::size(month)) } else { String::new() }.into());
        let speeds = [format::speed(speed), format::speed(sent)];
        w.set_total_speed(
            match &speeds {
                [down, up] if up.is_empty() => down.clone(),
                [down, up] if down.is_empty() => tr!("{} sent", up),
                [down, up] => tr!("{}, {} sent", down, up),
            }
            .into(),
        );
        w.set_limit_on(settings.limit_speed);
        w.set_limit_text(tr!("{} at most", format::speed(settings.speed_limit as f64)).into());

        let place = self.place.borrow().clone();
        let search = w.get_search().trim().to_lowercase();
        w.set_filtered(place != Place::All || !search.is_empty());
        list.retain(|v| place.contains(v) && rows::matches(v, &search));
        rows::sort(&mut list, w.get_sort_column(), w.get_sort_descending());
        *self.order.borrow_mut() = list.iter().map(|v| v.download.id).collect();
        self.selected.borrow_mut().retain(|id| list.iter().any(|v| v.download.id == *id));

        let selected = self.selected.borrow();
        let now = chrono::Local::now();
        fill(&self.rows, list.iter().map(|v| rows::row(v, &selected, now)).collect());
        w.set_selected_count(selected.len() as i32);

        let finished = list.iter().filter(|v| selected.contains(&v.download.id) && v.download.status == Status::Done);
        let states: Vec<Sharing> = finished.filter_map(|v| v.download.torrent.as_ref()).map(|t| t.sharing).collect();
        w.set_sharing(match states.iter().any(|s| *s != Sharing::Off) {
            true => 2,
            false => i32::from(!states.is_empty()),
        });

        let single = list.iter().find(|v| selected.len() == 1 && selected.contains(&v.download.id));
        w.set_has_details(single.is_some());
        w.set_has_page(single.is_some_and(|v| v.download.referrer.is_some()));
        w.set_can_unpack(list.iter().any(|v| selected.contains(&v.download.id) && transfers::is_archive(v)));
        if let Some(v) = single {
            w.set_details(rows::details(v));
            update(&w.get_pieces(), rows::pieces(v), |m| w.set_pieces(m));
        }
    }

    /// What every window needs before it is shown: the colours chosen in the
    /// settings, and the system's menu on its title bar.
    pub fn dress<C: ComponentHandle + 'static>(&self, window: &C)
    where
        for<'a> Palette<'a>: Global<'a, C>,
        for<'a> TitleBar<'a>: Global<'a, C>,
    {
        self.apply_theme(window);
        translate_shortcuts(window.window());
        let weak = window.as_weak();
        TitleBar::get(window).on_menu(move |x, y| {
            use slint::winit_030::winit::dpi::LogicalPosition;
            if let Some(w) = weak.upgrade() {
                w.window().with_winit_window(|w| w.show_window_menu(LogicalPosition::new(x, y)));
            }
        });
    }

    /// Buttons and selections have the colour that the user chose in Windows.
    /// Each theme takes the brightness that can be read on it.
    fn apply_accent(&self) {
        let Some(accent) = self.accent.get() else { return };
        let dark = match self.manager.settings().theme {
            Theme::System => accent.system_is_dark,
            theme => theme == Theme::Dark,
        };
        let (red, green, blue) = if dark { accent.on_dark } else { accent.on_light };
        let context = i_slint_core::window::WindowInner::from_pub(self.window.window()).context();
        context.set_accent_color(slint::Color::from_rgb_u8(red, green, blue));
    }

    pub fn apply_theme<C>(&self, component: &C)
    where
        for<'a> Palette<'a>: Global<'a, C>,
    {
        use slint::language::ColorScheme;
        platform::theme_menus(self.manager.settings().theme);
        self.apply_accent();
        Palette::get(component).set_color_scheme(match self.manager.settings().theme {
            Theme::System => ColorScheme::Unknown,
            Theme::Light => ColorScheme::Light,
            Theme::Dark => ColorScheme::Dark,
        });
    }

    /// Keeps a dialog alive. Returns its key for `close`.
    pub fn keep(&self, dialog: impl std::any::Any) -> u64 {
        let key = self.next_dialog.get();
        self.next_dialog.set(key + 1);
        self.open.borrow_mut().push((key, Box::new(dialog)));
        key
    }

    /// Forgets a dialog, once its own callback has returned.
    pub fn close(&self, key: u64) {
        Timer::single_shot(Duration::ZERO, move || {
            with_app(|a| {
                let gone = {
                    let mut open = a.open.borrow_mut();
                    open.iter().position(|(k, _)| *k == key).map(|i| open.swap_remove(i))
                };
                drop(gone);
            })
        });
    }
}

/// Ctrl+C is Ctrl+ؤ on an Arabic keyboard, and different again on others. The
/// shortcuts go by the Latin letter on the same key, as in other programs.
fn translate_shortcuts(window: &slint::Window) {
    use slint::platform::WindowEvent as Out;
    use slint::winit_030::{EventResult, winit};
    use winit::event::{ElementState, WindowEvent as In};
    use winit::keyboard::{Key, PhysicalKey};
    let control = Cell::new(false);
    window.on_winit_window_event(move |window, event| {
        match event {
            In::ModifiersChanged(m) => control.set(m.state().control_key() && !m.state().alt_key()),
            In::KeyboardInput { event: e, is_synthetic: false, .. } if control.get() => {
                let (Key::Character(typed), PhysicalKey::Code(code)) = (&e.logical_key, e.physical_key) else {
                    return EventResult::Propagate;
                };
                // Their names are KeyA to KeyZ.
                let name = format!("{code:?}");
                let Some(letter) = name.strip_prefix("Key").filter(|_| !typed.is_ascii()) else { return EventResult::Propagate };
                let text = SharedString::from(letter.to_lowercase());
                let _ = window.dispatch_event_with_result(match e.state {
                    ElementState::Pressed if e.repeat => Out::KeyPressRepeated { text },
                    ElementState::Pressed => Out::KeyPressed { text },
                    ElementState::Released => Out::KeyReleased { text },
                });
                return EventResult::PreventDefault;
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

/// Replaces only the rows that changed, so that the list keeps its scroll
/// position and the window has little to redraw.
fn fill<T: Clone + PartialEq + 'static>(model: &VecModel<T>, new: Vec<T>) {
    while model.row_count() > new.len() {
        model.remove(model.row_count() - 1);
    }
    for (i, item) in new.into_iter().enumerate() {
        match model.row_data(i) {
            Some(old) if old == item => {}
            Some(_) => model.set_row_data(i, item),
            None => model.push(item),
        }
    }
}

pub fn update<T: Clone + PartialEq + 'static>(model: &ModelRc<T>, new: Vec<T>, set: impl FnOnce(ModelRc<T>)) {
    match model.as_any().downcast_ref::<VecModel<T>>() {
        Some(m) => fill(m, new),
        None => set(ModelRc::new(VecModel::from(new))),
    }
}

pub fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

pub fn strings(items: impl IntoIterator<Item = impl Into<SharedString>>) -> ModelRc<SharedString> {
    model(items.into_iter().map(Into::into).collect())
}
