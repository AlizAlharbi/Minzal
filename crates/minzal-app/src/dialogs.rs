//! The smaller windows: settings, queues, site grabber and questions.

use crate::app::{App, model, on_window};
use crate::lang::{self, tr};
use crate::{place, platform};
use crate::ui::{CategoryRow, GrabberWindow, Pick, PromptWindow, QueueWindow, SettingsWindow};
use chrono::NaiveTime;
use minzal_core::{AfterQueue, Category, Id, Language, NewDownload, ProxyMode, Queue, Quota, Schedule, Theme, grabber};
use slint::{CloseRequestResponse, ComponentHandle, Model, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A torrent or a list of links.
pub fn pick_file(done: impl FnOnce(std::path::PathBuf) + 'static) {
    let _ = slint::spawn_local(async move {
        let dialog = rfd::AsyncFileDialog::new().add_filter(tr!("Torrents and lists of links"), &["torrent", "txt", "ef2"]);
        if let Some(f) = dialog.pick_file().await {
            done(f.path().to_path_buf());
        }
    });
}

pub fn pick_folder(done: impl FnOnce(String) + 'static) {
    let _ = slint::spawn_local(async move {
        if let Some(f) = rfd::AsyncFileDialog::new().pick_folder().await {
            done(f.path().to_string_lossy().into_owned());
        }
    });
}

/// Shows a window, keeps it until it is closed, and returns a way to close it.
pub fn present<C: ComponentHandle + 'static>(
    app: &Rc<App>,
    window: C,
    focus: bool,
    on_close: impl Fn() + 'static,
) -> impl Fn() + Clone + 'static {
    let key = Rc::new(Cell::new(None));
    let (weak, app2, k) = (window.as_weak(), Rc::downgrade(app), key.clone());
    let close = move || {
        if let Some(w) = weak.upgrade() {
            let _ = w.hide();
        }
        if let (Some(a), Some(k)) = (app2.upgrade(), k.get()) {
            a.close(k);
        }
    };
    let c = close.clone();
    window.window().on_close_requested(move || {
        on_close();
        c();
        CloseRequestResponse::HideWindow
    });
    app.report(place::show(app, &window, focus));
    key.set(Some(app.keep(window)));
    close
}

pub struct Prompt {
    pub heading: String,
    pub message: String,
    /// Shows a text field with this content.
    pub input: Option<String>,
    pub yes: String,
    /// Says yes by itself after this many seconds.
    pub countdown: Option<u32>,
}

pub fn prompt(app: &Rc<App>, p: Prompt, accept: impl Fn(&Rc<App>, String) + 'static) {
    let Ok(w) = PromptWindow::new() else { return };
    app.dress(&w);
    w.set_question(p.heading.into());
    w.set_message(p.message.clone().into());
    w.set_has_input(p.input.is_some());
    let input = p.input.unwrap_or_default();
    // Who renames a file usually keeps its ending.
    let ending = std::path::Path::new(&input).extension().filter(|_| !input.contains("://")).map_or(0, |e| e.len() + 1);
    w.set_marked((input.len() - ending) as i32);
    w.set_input(input.into());
    w.set_yes(p.yes.into());
    let weak = w.as_weak();
    let timer = Rc::new(Timer::default());
    let t = timer.clone();
    let close = present(app, w, true, move || t.stop());

    let w = weak.upgrade().expect("just shown");
    w.set_is_ready(true);
    let (c, t) = (close.clone(), timer.clone());
    w.on_cancel(move || {
        t.stop();
        c();
    });
    let (a, t) = (app.clone(), timer.clone());
    let submit = Rc::new(move || {
        t.stop();
        if let Some(w) = weak.upgrade() {
            let text = w.get_input().to_string();
            close();
            accept(&a, text);
        }
    });
    if let Some(seconds) = p.countdown {
        let left = Cell::new(seconds);
        let (weak, submit, message) = (w.as_weak(), submit.clone(), p.message);
        let tick = move || {
            if left.get() == 0 {
                return submit();
            }
            if let Some(w) = weak.upgrade() {
                w.set_message(format!("{message} {}", tr!(left.get() as usize => "{n} second left.", "{n} seconds left.")).into());
            }
            left.set(left.get() - 1);
        };
        tick();
        timer.start(TimerMode::Repeated, Duration::from_secs(1), tick);
    }
    w.on_submit(move || submit());
}

/// How often its own size a finished torrent is sent, by position in the list.
const SHARE_CHOICES: [f64; 4] = [0.0, 0.5, 1.0, 2.0];

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(|w| w.trim_start_matches(['*', '.']).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

pub fn settings(app: &Rc<App>) {
    if app.raise_open::<SettingsWindow>() {
        return;
    }
    let Ok(w) = SettingsWindow::new() else { return };
    app.dress(&w);
    let s = app.manager.settings();
    w.set_folder(s.download_dir.to_string_lossy().into_owned().into());
    w.set_sort_files(s.sort_into_folders);
    w.set_theme(s.theme as i32);
    w.set_language(s.language as i32);
    w.set_confirm(s.confirm);
    w.set_notify(s.notify);
    w.set_keep_awake(s.keep_awake);
    w.set_sign_ins(app.manager.sign_ins().join(", ").into());
    w.set_watch_clipboard(s.watch_clipboard);
    w.set_start_early(s.start_early);
    w.set_show_progress(s.show_progress);
    w.set_show_finished(s.show_finished);
    w.set_autostart(s.start_with_system);
    w.set_close_to_tray(s.close_to_tray);
    w.set_command(s.finished_command.as_str().into());
    w.set_connections(s.max_connections as i32);
    w.set_limit((s.speed_limit / 1024) as i32);
    w.set_quota_on(s.quota.is_some());
    let quota = s.quota.unwrap_or(Quota { megabytes: 10_000, hours: 24 });
    w.set_quota_mb(quota.megabytes as i32);
    w.set_quota_hours(quota.hours as i32);
    w.set_proxy_mode(s.proxy_mode as i32);
    w.set_proxy_url(s.proxy_url.as_str().into());
    w.set_user_agent(s.user_agent.as_str().into());
    w.set_capture(s.capture.enabled);
    w.set_capture_kb(s.capture.min_kilobytes as i32);
    w.set_always_types(s.capture.always_extensions.join(" ").into());
    w.set_ignored_types(s.capture.ignored_extensions.join(" ").into());
    w.set_ignored_sites(s.capture.ignored_sites.join(" ").into());
    // Empty rows at the end are for new categories.
    let rows = s.categories.iter().map(|c| CategoryRow {
        name: lang::text(&c.name).into(),
        extensions: c.extensions.join(" ").into(),
        folder: c.dir.to_string_lossy().into_owned().into(),
    });
    w.set_categories(model(rows.chain(std::iter::repeat_n(CategoryRow::default(), 4)).collect()));
    w.set_upload_limit((s.torrents.upload_limit / 1024) as i32);
    let share = SHARE_CHOICES.iter().rposition(|c| *c <= s.torrents.share_ratio).unwrap_or(0) as i32;
    w.set_share(share);
    w.set_port(s.torrents.port.into());
    w.set_open_port(s.torrents.open_port);
    w.set_discover(s.torrents.discover);
    w.set_can_associate(cfg!(windows));
    w.on_associate(platform::choose_as_default);
    w.set_extension_folder(platform::extension_dir().to_string_lossy().into_owned().into());
    w.set_version(env!("CARGO_PKG_VERSION").into());

    let weak = w.as_weak();
    w.on_browse(move || {
        let weak = weak.clone();
        pick_folder(move |p| {
            if let Some(w) = weak.upgrade() {
                w.set_folder(p.into());
            }
        });
    });
    let (a, weak) = (app.clone(), w.as_weak());
    w.on_forget_sign_ins(move || {
        a.report(a.manager.forget_sign_ins());
        weak.upgrade().iter().for_each(|w| w.set_sign_ins(Default::default()));
    });
    w.on_show_extension(|| platform::open(&platform::extension_dir()));
    let weak = w.as_weak();
    let close = present(app, w, true, || {});
    let w = weak.upgrade().expect("just shown");
    w.on_cancel(close.clone());
    let app = app.clone();
    w.on_save(move || {
        let Some(w) = weak.upgrade() else { return };
        let mut s = app.manager.settings();
        s.download_dir = w.get_folder().trim().into();
        if !s.download_dir.is_absolute() {
            return w.set_error(tr!("Choose a complete folder path for saving files").into());
        }
        s.sort_into_folders = w.get_sort_files();
        s.theme = [Theme::System, Theme::Light, Theme::Dark][w.get_theme().clamp(0, 2) as usize];
        s.language = [Language::System, Language::English, Language::Arabic][w.get_language().clamp(0, 2) as usize];
        s.confirm = w.get_confirm();
        s.notify = w.get_notify();
        s.keep_awake = w.get_keep_awake();
        s.watch_clipboard = w.get_watch_clipboard();
        s.start_early = w.get_start_early();
        s.show_progress = w.get_show_progress();
        s.show_finished = w.get_show_finished();
        s.start_with_system = w.get_autostart();
        s.close_to_tray = w.get_close_to_tray();
        s.finished_command = w.get_command().trim().into();
        s.max_connections = w.get_connections().clamp(1, 64) as usize;
        s.speed_limit = w.get_limit().max(1) as u64 * 1024;
        s.quota = w.get_quota_on().then(|| Quota {
            megabytes: w.get_quota_mb().max(1) as u64,
            hours: w.get_quota_hours().max(1) as u32,
        });
        s.proxy_mode = [ProxyMode::System, ProxyMode::None, ProxyMode::Custom][w.get_proxy_mode().clamp(0, 2) as usize];
        s.proxy_url = w.get_proxy_url().trim().into();
        s.user_agent = w.get_user_agent().trim().into();
        s.torrents.upload_limit = w.get_upload_limit().max(0) as u64 * 1024;
        // A value from elsewhere stays unless the choice was changed.
        if w.get_share() != share {
            s.torrents.share_ratio = SHARE_CHOICES[w.get_share().clamp(0, 3) as usize];
        }
        s.torrents.port = w.get_port().clamp(1024, 65_535) as u16;
        s.torrents.open_port = w.get_open_port();
        s.torrents.discover = w.get_discover();
        s.capture.enabled = w.get_capture();
        s.capture.min_kilobytes = w.get_capture_kb().max(0) as u64;
        s.capture.always_extensions = words(&w.get_always_types());
        s.capture.ignored_extensions = words(&w.get_ignored_types());
        s.capture.ignored_sites = words(&w.get_ignored_sites());
        let names: Vec<String> = s.categories.iter().map(|c| c.name.clone()).collect();
        s.categories = w
            .get_categories()
            .iter()
            .filter(|c| !c.name.trim().is_empty())
            .map(|c| Category {
                name: original(c.name.trim(), &names),
                extensions: words(&c.extensions),
                dir: if c.folder.trim().is_empty() { original(c.name.trim(), &names).into() } else { c.folder.trim().into() },
            })
            .collect();
        let autostart = s.start_with_system;
        if let Err(e) = app.manager.set_settings(s) {
            return w.set_error(lang::message(&e.to_string()).into());
        }
        platform::register(autostart);
        lang::choose(app.manager.settings().language);
        app.apply_theme(&app.window);
        app.refresh();
        close();
    });
}

/// The name behind a translated one. The names that Minzal brings are saved in
/// English, so that they follow the language.
fn original(shown: &str, names: &[String]) -> String {
    names.iter().find(|n| lang::text(n) == shown).map_or(shown, |n| n).to_string()
}

fn parse_time(text: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(text.trim(), "%H:%M").ok()
}

pub fn queue(app: &Rc<App>, id: Option<Id>) {
    if app.raise_open::<QueueWindow>() {
        return;
    }
    let Ok(w) = QueueWindow::new() else { return };
    app.dress(&w);
    let all = app.manager.queues();
    let known = id.and_then(|id| all.iter().find(|q| q.id == id).cloned());
    w.set_is_new(known.is_none());
    w.set_can_delete(known.is_some() && all.len() > 1);
    let q = known.unwrap_or_else(|| Queue { name: String::new(), ..Default::default() });
    w.set_name(lang::text(&q.name).into());
    w.set_max_active(q.max_active as i32);
    w.set_after(q.after as i32);
    w.set_scheduled(q.schedule.is_some());
    let mut days = [true; 7];
    if let Some(s) = &q.schedule {
        w.set_from_time(s.start.format("%H:%M").to_string().into());
        w.set_to_time(s.stop.map(|t| t.format("%H:%M").to_string()).unwrap_or_default().into());
        days = s.days;
    }
    w.set_days(model(days.to_vec()));

    let weak = w.as_weak();
    let close = present(app, w, true, || {});
    let w = weak.upgrade().expect("just shown");
    w.on_cancel(close.clone());
    let (a, c) = (app.clone(), close.clone());
    w.on_delete(move || {
        a.report(a.manager.delete_queue(q.id));
        c();
    });
    let app = app.clone();
    let (id, running, old_name) = (q.id, q.running, q.name);
    w.on_save(move || {
        let Some(w) = weak.upgrade() else { return };
        let name = original(w.get_name().trim(), std::slice::from_ref(&old_name));
        if name.is_empty() {
            return w.set_error(tr!("Give the queue a name").into());
        }
        let schedule = if w.get_scheduled() {
            let Some(start) = parse_time(&w.get_from_time()) else {
                return w.set_error(tr!("Write the start time like 02:00").into());
            };
            let stop = w.get_to_time();
            let stop = match stop.trim() {
                "" => None,
                t => match parse_time(t) {
                    Some(t) => Some(t),
                    None => return w.set_error(tr!("Write the end time like 07:30, or leave it empty").into()),
                },
            };
            let mut days = [false; 7];
            w.get_days().iter().zip(&mut days).for_each(|(on, d)| *d = on);
            if days == [false; 7] {
                return w.set_error(tr!("Choose at least one day").into());
            }
            Some(Schedule { start, stop, days })
        } else {
            None
        };
        let after = [AfterQueue::Nothing, AfterQueue::Exit, AfterQueue::Sleep, AfterQueue::ShutDown]
            [w.get_after().clamp(0, 3) as usize];
        let max_active = w.get_max_active().max(1) as usize;
        app.report(app.manager.save_queue(Queue { id, name, running, max_active, schedule, after }));
        close();
    });
}

thread_local! {
    /// Results of the open grabber window.
    static GRABBED: RefCell<Option<(slint::Weak<GrabberWindow>, Vec<grabber::Found>)>> = const { RefCell::new(None) };
}

pub fn grabber(app: &Rc<App>) {
    if app.raise_open::<GrabberWindow>() {
        return;
    }
    let Ok(w) = GrabberWindow::new() else { return };
    app.dress(&w);
    w.set_found(model(Vec::new()));
    GRABBED.with(|g| *g.borrow_mut() = Some((w.as_weak(), Vec::new())));
    let cancel = Rc::new(RefCell::new(CancellationToken::new()));

    let c = cancel.clone();
    w.on_stop(move || c.borrow().cancel());
    let (weak, a, c) = (w.as_weak(), app.clone(), cancel.clone());
    w.on_go(move || {
        let Some(w) = weak.upgrade() else { return };
        let mut address = w.get_address().trim().to_string();
        if !address.contains("://") {
            address.insert_str(0, "https://");
        }
        let Ok(start) = address.parse::<url::Url>() else {
            return w.set_status(tr!("This is not a web address").into());
        };
        let options = grabber::Options {
            depth: w.get_depth().max(0) as u32,
            same_host: w.get_same_host(),
            extensions: words(&w.get_types()),
            max_pages: 500,
        };
        let token = CancellationToken::new();
        *c.borrow_mut() = token.clone();
        GRABBED.with(|g| g.borrow_mut().iter_mut().for_each(|(_, f)| f.clear()));
        w.set_found(model(Vec::new()));
        w.set_busy(true);
        w.set_status(tr!("Searching").into());
        let net = a.manager.net();
        a.runtime.spawn(async move {
            let result = grabber::crawl(&net, start, options, token, |found, pages| {
                on_window(move |_| show_found(found, pages));
            })
            .await;
            on_window(move |_| {
                let Some(w) = GRABBED.with(|g| g.borrow().as_ref().and_then(|(w, _)| w.upgrade())) else { return };
                w.set_busy(false);
                w.set_status(match result {
                    Ok(pages) => tr!(w.get_found().row_count() => "{n} file, pages searched: {}", "{n} files, pages searched: {}", pages).into(),
                    Err(e) => lang::message(&e.to_string()).into(),
                });
            });
        });
    });
    let weak = w.as_weak();
    w.on_select_all(move |on| {
        let Some(w) = weak.upgrade() else { return };
        let found = w.get_found();
        for i in 0..found.row_count() {
            if let Some(p) = found.row_data(i) {
                found.set_row_data(i, Pick { checked: on, ..p });
            }
        }
    });
    let weak = w.as_weak();
    let c = cancel.clone();
    let close = present(app, w, true, move || c.borrow().cancel());
    let app = app.clone();
    let w = weak.upgrade().expect("just shown");
    let (c, shut) = (cancel.clone(), close.clone());
    w.on_cancel(move || {
        c.borrow().cancel();
        shut();
    });
    w.on_add(move || {
        let Some(w) = weak.upgrade() else { return };
        cancel.borrow().cancel();
        let found = GRABBED.with(|g| g.borrow_mut().take()).map(|(_, f)| f).unwrap_or_default();
        for (f, p) in found.iter().zip(w.get_found().iter()).filter(|(_, p)| p.checked) {
            let new = NewDownload { url: f.url.to_string(), referrer: Some(f.page.to_string()), ..Default::default() };
            let _ = p;
            app.report(app.manager.add(&new));
        }
        close();
    });
}

fn show_found(found: grabber::Found, pages: usize) {
    GRABBED.with(|g| {
        let mut g = g.borrow_mut();
        let Some((w, all)) = g.as_mut() else { return };
        let Some(w) = w.upgrade() else { return };
        let pick = Pick { name: found.name.as_str().into(), detail: found.url.as_str().into(), checked: true };
        if let Some(m) = w.get_found().as_any().downcast_ref::<VecModel<Pick>>() {
            m.push(pick);
        }
        all.push(found);
        w.set_status(SharedString::from(tr!(all.len() => "{n} file so far, pages searched: {}", "{n} files so far, pages searched: {}", pages)));
    });
}
