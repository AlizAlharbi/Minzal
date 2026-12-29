//! The few things that differ between systems.

use crate::lang::tr;
use crate::place::Area;
use slint::winit_030::winit::window::Window;
use std::path::{Path, PathBuf};

/// Shows an error when there is no window to show it in.
pub fn fatal(message: &str) {
    eprintln!("{message}");
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(minzal_core::APP_NAME)
        .set_description(message)
        .show();
}

/// Goes before the first window. The windows draw their own title bars, and
/// Windows gives such windows no shadow unless it is asked to.
pub fn prepare_windows() -> Result<(), slint::PlatformError> {
    #[cfg(windows)]
    {
        use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
        slint::BackendSelector::new()
            .backend_name("winit".into())
            // Without `drag_and_drop`, winit does not take what is dropped. It
            // only knows files, and links are wanted too.
            // Without `active`, opening does not take the keyboard. Windows that
            // should have it ask for it.
            .with_winit_window_attributes_hook(|a| a.with_undecorated_shadow(true).with_active(false).with_drag_and_drop(false))
            .select()?;
    }
    #[cfg(target_os = "linux")]
    {
        slint::BackendSelector::new().backend_name("winit".into()).select()?;
        // The desktop finds the name and icon of the windows by this.
        slint::set_xdg_app_id("minzal")?;
    }
    Ok(())
}

fn beside_app(name: &str) -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.with_file_name(name))
}

/// The folder with the browser extension that came with the app.
pub fn extension_dir() -> PathBuf {
    beside_app("extension").unwrap_or_default()
}

/// Connects the browsers and applies the start-up choice.
pub fn register(autostart: bool) {
    // With a data folder of its own this is a second copy, for a test. The
    // browser and Windows belong to the first one.
    let is_set = |name: &str| std::env::var_os(name).is_some();
    if is_set("MINZAL_DATA_DIR") && !is_set("MINZAL_REGISTER") {
        return;
    }
    std::thread::spawn(move || {
        let host = beside_app(&format!("minzal-host{}", std::env::consts::EXE_SUFFIX)).filter(|h| h.exists());
        if let Some(host) = host
            && let Err(e) = minzal_core::browser::register(&host, &minzal_core::data_dir())
        {
            tracing::warn!("could not connect the browsers: {e}");
        }
        if let Ok(app) = std::env::current_exe()
            && let Err(e) = minzal_core::browser::set_autostart(&app, autostart)
        {
            tracing::warn!("could not set the start-up choice: {e}");
        }
        #[cfg(windows)]
        {
            name_notifications();
            if let Err(e) = offer_for_torrents() {
                tracing::warn!("could not offer to open torrents: {e}");
            }
            if let Ok(app) = std::env::current_exe() {
                minzal_core::haul::leave_windows(&app);
            }
        }
    });
}

/// Tells Windows that this app can open magnet links and torrent files. Nothing
/// is taken away from another app: it only becomes one of the choices.
#[cfg(windows)]
fn offer_for_torrents() -> std::io::Result<()> {
    use minzal_core::APP_NAME;
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let app = std::env::current_exe()?;
    let user = RegKey::predef(HKEY_CURRENT_USER);
    let set = |path: &str, name: &str, value: &str| user.create_subkey(path)?.0.set_value(name, &value);
    let classes = "Software\\Classes";
    for (id, what) in [("Minzal.Magnet", "URL:Magnet link"), ("Minzal.Torrent", "Torrent file")] {
        set(&format!("{classes}\\{id}"), "", what)?;
        set(&format!("{classes}\\{id}\\DefaultIcon"), "", &format!("\"{}\",0", app.display()))?;
        set(&format!("{classes}\\{id}\\shell\\open\\command"), "", &format!("\"{}\" \"%1\"", app.display()))?;
    }
    set(&format!("{classes}\\Minzal.Magnet"), "URL Protocol", "")?;
    set(&format!("{classes}\\.torrent\\OpenWithProgids"), "Minzal.Torrent", "")?;
    // Without this key Windows does not look for apps that open magnet links.
    set(&format!("{classes}\\magnet"), "URL Protocol", "")?;
    let about = "Software\\Minzal\\Capabilities";
    set(about, "ApplicationName", APP_NAME)?;
    set(about, "ApplicationDescription", "Download manager")?;
    set(&format!("{about}\\UrlAssociations"), "magnet", "Minzal.Magnet")?;
    set(&format!("{about}\\FileAssociations"), ".torrent", "Minzal.Torrent")?;
    set("Software\\RegisteredApplications", APP_NAME, about)
}

/// Only the user may choose the app for a kind of link, in Windows' own window.
pub fn choose_as_default() {
    open(Path::new("ms-settings:defaultapps?registeredAppUser=Minzal"));
}

/// Windows shows this name and picture above our notifications.
#[cfg(windows)]
fn name_notifications() {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let path = format!("Software\\Classes\\AppUserModelId\\{}", crate::windows::NOTIFICATION_ID);
    if let Ok((key, _)) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(path) {
        let _ = key.set_value("DisplayName", &minzal_core::APP_NAME);
        // Windows wants a picture in a file, and the extension brings one.
        let icon = extension_dir().join("icons").join("48.png");
        let _ = key.set_value("IconUri", &icon.as_os_str());
    }
}

/// Hears which button of a notification was clicked, or an empty text for a
/// click elsewhere on it.
pub type Answer = Box<dyn Fn(&str) + Send>;

/// Shows a notification. For a finished download it offers to open `file`;
/// a click anywhere else on it brings up the window.
pub fn notify(title: &str, body: &str, file: Option<PathBuf>) {
    let buttons = if file.is_some() { vec![("open", tr!("Open")), ("folder", tr!("Show in folder"))] } else { Vec::new() };
    let answer: Answer = Box::new(move |button| match (button, &file) {
        ("open", Some(f)) => open(f),
        ("folder", Some(f)) => reveal(f),
        _ => crate::app::on_window(|a| a.show()),
    });
    let (title, body) = (title.to_string(), body.to_string());
    #[cfg(windows)]
    crate::windows::notify(crate::windows::Toast { title, body, buttons, answer });
    #[cfg(not(windows))]
    std::thread::spawn(move || {
        use notify_rust::NotificationResponse::{Action, Default};
        let mut n = notify_rust::Notification::new();
        n.appname(minzal_core::APP_NAME).summary(&title).body(&body).action("default", &tr!("Open Minzal"));
        for (name, label) in &buttons {
            n.action(name, label);
        }
        let heard = move |r: &notify_rust::NotificationResponse| match r {
            Action(name) => answer(name),
            Default => answer(""),
            _ => {}
        };
        // This waits until the notification is gone.
        if let Err(e) = n.show().and_then(|shown| shown.wait_for_response(heard)) {
            tracing::debug!("no notification: {e}");
        }
    });
}

/// Returns memory that fast downloads needed for a moment. It would otherwise
/// stay reserved for the next one.
pub fn release_memory() {
    #[cfg(windows)]
    crate::windows::release_memory();
    #[cfg(target_env = "gnu")]
    #[cfg(target_os = "linux")]
    // SAFETY: only gives unused pages back.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Windows draws the menus. They are light unless it is told otherwise.
pub fn theme_menus(_theme: minzal_core::Theme) {
    #[cfg(windows)]
    crate::windows::theme_menus(_theme);
}

pub fn mirror_menus() {
    #[cfg(windows)]
    crate::windows::mirror_menus();
}

/// The colour for buttons and selections that the user chose in Windows.
#[derive(Clone, Copy)]
pub struct Accent {
    pub on_light: (u8, u8, u8),
    pub on_dark: (u8, u8, u8),
    pub system_is_dark: bool,
}

/// Reports the accent colour of Windows, now and when it changes.
pub fn follow_accent(_changed: impl Fn(Accent) + Send + 'static) {
    #[cfg(windows)]
    if let Err(e) = crate::windows::follow_accent(_changed) {
        tracing::warn!("the accent colour is unknown: {e}");
    }
}

/// The part of a screen that windows may cover: the screen at this place, or
/// the one with the mouse. `window` helps where the system does not tell.
pub fn screen(_at: Option<(i32, i32)>, _window: Option<&Window>) -> Option<Area> {
    #[cfg(windows)]
    return crate::windows::screen(_at);
    #[cfg(not(windows))]
    {
        let w = _window?;
        let m = w.current_monitor().or_else(|| w.primary_monitor()).or_else(|| w.available_monitors().next())?;
        let (at, size) = (m.position(), m.size());
        Some(Area { x: at.x, y: at.y, width: size.width as i32, height: size.height as i32 })
    }
}

/// Whether something fills the screen that should not be covered.
pub fn is_busy() -> bool {
    #[cfg(windows)]
    return crate::windows::is_busy();
    #[cfg(not(windows))]
    false
}

#[cfg(windows)]
fn handle_of(window: &slint::Window) -> Option<isize> {
    use slint::winit_030::WinitWindowAccessor;
    window.with_winit_window(handle_in).flatten()
}

#[cfg(windows)]
fn handle_in(window: &Window) -> Option<isize> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// Puts a window above all others, or ends that.
pub fn stay_on_top(window: &Window, on: bool) {
    #[cfg(windows)]
    if let Some(handle) = handle_in(window) {
        crate::windows::stay_on_top(handle, on);
    }
    #[cfg(not(windows))]
    {
        use slint::winit_030::winit::window::WindowLevel;
        window.set_window_level(if on { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal });
    }
}

/// How large a point is on the main screen, before there is a window to ask.
pub fn scale() -> f32 {
    #[cfg(windows)]
    return crate::windows::scale();
    #[cfg(not(windows))]
    1.0
}

/// Keeps the computer from going to sleep by itself, or allows it again. The
/// screen may still turn off.
pub fn keep_awake(_on: bool) {
    #[cfg(windows)]
    crate::windows::keep_awake(_on);
    #[cfg(target_os = "linux")]
    {
        use std::process::{Child, Command, Stdio};
        static HOLDER: std::sync::Mutex<Option<Child>> = std::sync::Mutex::new(None);
        let mut holder = HOLDER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut child) = holder.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if _on {
            // `tail` ends with this app, so that a crash does not keep the
            // computer awake for ever.
            let app = std::process::id().to_string();
            *holder = Command::new("systemd-inhibit")
                .args(["--what=idle", "--who=Minzal", "--why=Downloading", "tail", "-f", "/dev/null", "--pid", &app])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .inspect_err(|e| tracing::info!("the computer may go to sleep: {e}"))
                .ok();
        }
    }
}

/// Lets links and torrent files be dropped on a window. `_old` is the window
/// that this returned before.
pub fn accept_drops(_window: &slint::Window, _old: isize) -> isize {
    #[cfg(windows)]
    if let Some(handle) = handle_of(_window) {
        if handle != _old {
            crate::windows::accept_drops(handle);
        }
        crate::windows::refuse_other_files(handle);
        return handle;
    }
    _old
}

/// Shows progress in per cent on the button in the taskbar, or takes it away.
pub fn taskbar(_window: &slint::Window, _progress: Option<u32>) {
    #[cfg(windows)]
    if let Some(handle) = handle_of(_window) {
        crate::windows::taskbar(handle, _progress);
    }
}

/// Lets the user drag files out of a window into another program. Returns when
/// they are dropped.
pub fn drag<C: slint::ComponentHandle + 'static>(_from: &C, files: &[PathBuf]) {
    let there: Vec<&Path> = files.iter().map(PathBuf::as_path).filter(|f| f.exists()).collect();
    if there.is_empty() {
        return;
    }
    #[cfg(windows)]
    {
        if let Some(handle) = handle_of(_from.window())
            && let Err(e) = crate::windows::drag(handle, &there)
        {
            tracing::warn!("could not drag: {e}");
        }
        // The other program got the end of the click, so the window has to be
        // told that the button is up. Not right now: it is still handling the
        // movement that began this, and would forget it again.
        let from = _from.as_weak();
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            if let Some(c) = from.upgrade() {
                let _ = c.window().dispatch_event_with_result(slint::platform::WindowEvent::PointerExited);
            }
        });
    }
    #[cfg(not(windows))]
    tracing::info!("dragging files out works on Windows only: {there:?}");
}

pub fn open(path: &Path) {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        if let Err(e) = opener::open(&path) {
            tracing::warn!("could not open {}: {e}", path.display());
        }
    });
}

/// Opens a page in the browser.
pub fn open_web(address: &str) {
    // The address came from outside, and other kinds would start programs.
    if address.starts_with("https://") || address.starts_with("http://") {
        open(Path::new(address));
    }
}

pub fn reveal(path: &Path) {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let shown = path.exists() && opener::reveal(&path).is_ok();
        if !shown && let Some(dir) = path.parent() {
            let _ = opener::open(dir);
        }
    });
}

pub fn copy(text: &str) {
    if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
        tracing::warn!("could not copy: {e}");
    }
    clipboard_changed();
}

/// Whether something was copied since the last time this was asked. The first
/// answer is no.
#[cfg(windows)]
pub fn clipboard_changed() -> bool {
    thread_local!(static LAST: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) });
    // Only a number, so asking often costs nothing.
    // SAFETY: takes nothing and returns a number.
    let now = unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() };
    LAST.replace(Some(now)).is_some_and(|last| last != now)
}

/// Elsewhere there is no such number, so the text is compared, once a second.
#[cfg(not(windows))]
pub fn clipboard_changed() -> bool {
    use std::cell::{Cell, RefCell};
    thread_local!(static LAST: RefCell<Option<String>> = const { RefCell::new(None) });
    thread_local!(static COUNT: Cell<u32> = const { Cell::new(0) });
    if !COUNT.replace(COUNT.get() + 1).is_multiple_of(4) {
        return false;
    }
    let now = clipboard();
    let changed = LAST.with_borrow(|last| last.as_ref().is_some_and(|l| *l != now));
    LAST.set(Some(now));
    changed
}

pub fn clipboard() -> String {
    arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default()
}
