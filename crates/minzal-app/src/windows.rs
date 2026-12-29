//! What only Windows does: notifications, dragging files out, and knowing when
//! not to disturb.

use crate::platform::{Accent, Answer};
use crate::place::Area;
use minzal_core::Theme;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{OnceLock, mpsc};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastActivatedEventArgs, ToastNotification, ToastNotificationManager, ToastNotifier};
use windows::UI::ViewManagement::{UIColorType, UISettings};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, POINTL, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, IDataObject,
    TYMED_HGLOBAL,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock, HeapOptimizeResources, HeapSetInformation};
use windows::Win32::System::Ole::{
    CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropSource, IDropTarget,
    IDropTarget_Impl, OleInitialize, RegisterDragDrop, ReleaseStgMedium,
};
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::System::SystemServices::{MODIFIERKEYS_FLAGS, HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::Shell::{
    BHID_DataObject, Common::ITEMIDLIST, DragAcceptFiles, DragQueryFileW, HDROP, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHCreateShellItemArrayFromIDLists,
    ITaskbarList3, SHDoDragDrop, SHParseDisplayName, SHQueryUserNotificationState, TBPF_NOPROGRESS, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GWL_EXSTYLE, GetClassNameW, GetCursorPos, GetWindowLongPtrW, HCBT_CREATEWND, HWND_NOTOPMOST, HWND_TOPMOST,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowLongPtrW, SetWindowPos, SetWindowsHookExW, WH_CBT, WS_EX_ACCEPTFILES, WS_EX_LAYOUTRTL,
};
use windows::core::{HSTRING, IInspectable, Interface, PCSTR, Ref, Result, implement, w};

/// Windows shows the name registered for this above our notifications.
pub const NOTIFICATION_ID: &str = "Minzal.DownloadManager";
/// Older notifications no longer answer to a click. Each one costs memory.
const KEPT: usize = 8;

pub struct Toast {
    pub title: String,
    pub body: String,
    /// Name and label of each button.
    pub buttons: Vec<(&'static str, String)>,
    pub answer: Answer,
}

/// Shows a notification. One thread does this for all of them, because every
/// thread and every connection to the notification service holds on to
/// resources that Windows does not give back.
pub fn notify(toast: Toast) {
    static QUEUE: OnceLock<mpsc::Sender<Toast>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || show_all(&rx));
        tx
    });
    let _ = queue.send(toast);
}

fn show_all(queue: &mpsc::Receiver<Toast>) {
    // SAFETY: called once on this thread, which never leaves the apartment.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut service = None;
    let mut shown = VecDeque::new();
    for toast in queue {
        match show(&mut service, toast) {
            Ok(t) => shown.push_back(t),
            Err(e) => {
                tracing::warn!("no notification: {e}");
                service = None;
            }
        }
        // Without taking the listener away first, each one leaves three handles.
        if shown.len() > KEPT
            && let Some((old, listener)) = shown.pop_front()
        {
            let _ = old.RemoveActivated(listener);
        }
    }
}

fn show(service: &mut Option<ToastNotifier>, toast: Toast) -> Result<(ToastNotification, i64)> {
    let service = match service {
        Some(s) => s,
        None => service.insert(ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(NOTIFICATION_ID))?),
    };
    let button = |(name, label): &(&str, String)| format!("<action arguments=\"{name}\" content=\"{label}\"/>");
    let xml = XmlDocument::new()?;
    xml.LoadXml(&HSTRING::from(format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual><actions>{}</actions></toast>",
        escape(&toast.title),
        escape(&toast.body),
        toast.buttons.iter().map(button).collect::<String>(),
    )))?;
    let shown = ToastNotification::CreateToastNotification(&xml)?;
    let answer = toast.answer;
    let listener = shown.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, event| {
        let arguments = event.as_ref().and_then(|e| e.cast::<ToastActivatedEventArgs>().ok()?.Arguments().ok());
        answer(&arguments.map(|a| a.to_string()).unwrap_or_default());
        Ok(())
    }))?;
    service.Show(&shown)?;
    Ok((shown, listener))
}

/// File names come from servers and may contain anything.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out += "&amp;",
            '<' => out += "&lt;",
            '>' => out += "&gt;",
            '"' => out += "&quot;",
            c if c.is_control() && c != '\n' => {}
            c => out.push(c),
        }
    }
    out
}

/// Makes the heaps give back what they keep in reserve.
pub fn release_memory() {
    let request = HEAP_OPTIMIZE_RESOURCES_INFORMATION { Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, Flags: 0 };
    // SAFETY: the structure outlives the call and its size is right. No handle
    // means all heaps.
    let _ = unsafe { HeapSetInformation(None, HeapOptimizeResources, Some((&raw const request).cast()), size_of_val(&request)) };
}

/// Sets the colours of all menus, also the one of the tray icon. Windows has
/// no documented way to do this. Programs use these two functions of its theme
/// library, which only have numbers. If they are missing, menus stay light.
pub fn theme_menus(theme: Theme) {
    // SAFETY: the numbers have meant these functions since Windows 10 1903, and
    // the library stays loaded.
    unsafe {
        let Ok(library) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else { return };
        let (Some(set_mode), Some(refresh)) =
            (GetProcAddress(library, PCSTR(135 as _)), GetProcAddress(library, PCSTR(136 as _)))
        else {
            return;
        };
        let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(set_mode);
        let refresh: unsafe extern "system" fn() = std::mem::transmute(refresh);
        set_mode(match theme {
            Theme::System => 1,
            Theme::Dark => 2,
            Theme::Light => 3,
        });
        refresh();
    }
}

/// Turns menus from right to left when the app is in such a language. Windows
/// makes a window of its own for each menu, which can be told when it is made.
pub fn mirror_menus() {
    unsafe extern "system" fn before(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
        if code == HCBT_CREATEWND as i32 && crate::lang::is_arabic() {
            let window = HWND(w.0 as _);
            let mut class = [0; 16];
            // SAFETY: the window exists, and nothing has been drawn in it yet.
            unsafe {
                let len = GetClassNameW(window, &mut class) as usize;
                if class[..len] == *w!("#32768").as_wide() {
                    let style = GetWindowLongPtrW(window, GWL_EXSTYLE);
                    SetWindowLongPtrW(window, GWL_EXSTYLE, style | WS_EX_LAYOUTRTL.0 as isize);
                }
            }
        }
        // SAFETY: passes on what Windows gave.
        unsafe { CallNextHookEx(None, code, w, l) }
    }
    // SAFETY: only for this thread, which has all windows, and until it ends.
    if let Err(e) = unsafe { SetWindowsHookExW(WH_CBT, Some(before), None, GetCurrentThreadId()) } {
        tracing::warn!("menus stay from left to right: {e}");
    }
}

/// Reports the accent colour, now and when it changes.
pub fn follow_accent(changed: impl Fn(Accent) + Send + 'static) -> Result<()> {
    thread_local!(static SETTINGS: RefCell<Option<UISettings>> = const { RefCell::new(None) });
    let settings = UISettings::new()?;
    let tell = move |s: &UISettings| -> Result<()> {
        let color = |kind| s.GetColorValue(kind).map(|c| (c.R, c.G, c.B));
        changed(Accent {
            // The shades that Windows takes for its own buttons.
            on_light: color(UIColorType::AccentDark1)?,
            on_dark: color(UIColorType::AccentLight2)?,
            system_is_dark: color(UIColorType::Background)? == (0, 0, 0),
        });
        Ok(())
    };
    tell(&settings)?;
    settings.ColorValuesChanged(&TypedEventHandler::new(move |s: Ref<UISettings>, _| s.as_ref().map_or(Ok(()), &tell)))?;
    // Nothing is reported any more once this is gone.
    SETTINGS.set(Some(settings));
    Ok(())
}

/// Shows progress in per cent on a window's button in the taskbar.
pub fn taskbar(window: isize, progress: Option<u32>) {
    thread_local! {
        static TASKBAR: Option<ITaskbarList3> = {
            // SAFETY: the window's thread has COM ready, because dragging needs it.
            unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER).ok() }
        };
    }
    TASKBAR.with(|t| {
        let Some(t) = t else { return };
        let window = HWND(window as _);
        // SAFETY: both calls only take numbers. An old window is an error.
        unsafe {
            let _ = match progress {
                Some(p) => t.SetProgressValue(window, p.into(), 100),
                None => t.SetProgressState(window, TBPF_NOPROGRESS),
            };
        }
    });
}

/// Puts a window above all others, or ends that. Unlike winit's way it never
/// takes the keyboard from the program in use.
pub fn stay_on_top(window: isize, on: bool) {
    let place = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
    // SAFETY: only takes numbers. An old window is an error.
    let _ = unsafe { SetWindowPos(HWND(window as _), Some(place), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
}

/// How much larger than at 96 dots per inch everything is.
pub fn scale() -> f32 {
    // SAFETY: takes nothing and returns a number.
    unsafe { GetDpiForSystem() as f32 / 96.0 }
}

/// The screen at this place, or the one with the mouse, without the taskbar.
pub fn screen(at: Option<(i32, i32)>) -> Option<Area> {
    let mut point = POINT::default();
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: all structures outlive the calls and know their size.
    let found = unsafe {
        match at {
            Some((x, y)) => point = POINT { x, y },
            // Fails while the screen is locked. The first screen will do then.
            None => drop(GetCursorPos(&mut point)),
        }
        GetMonitorInfoW(MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST), &mut info)
    };
    let r = info.rcWork;
    found.as_bool().then(|| Area { x: r.left, y: r.top, width: r.right - r.left, height: r.bottom - r.top })
}

/// Whether a game, a film or a presentation fills the screen.
pub fn is_busy() -> bool {
    // SAFETY: takes nothing and returns a number.
    let state = unsafe { SHQueryUserNotificationState() };
    state.is_ok_and(|s| [QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN].contains(&s))
}

/// Lets the user drop files into another program, as if they came from
/// Explorer. Returns when the mouse button is released.
pub fn drag(window: isize, files: &[&Path]) -> Result<()> {
    let mut items = Items(Vec::new());
    for f in files {
        let mut item = std::ptr::null_mut();
        // SAFETY: the text outlives the call, and `Items` frees the result.
        unsafe { SHParseDisplayName(&HSTRING::from(f.as_os_str()), None, &mut item, 0, None)? };
        items.0.push(item.cast_const());
    }
    // SAFETY: this is the window's own thread, all pointers stay valid during
    // the calls, and everything else is counted by COM.
    unsafe {
        let _ = OleInitialize(None);
        let data: IDataObject = SHCreateShellItemArrayFromIDLists(&items.0)?.BindToHandler(None, &BHID_DataObject)?;
        let _ = ReleaseCapture();
        let allowed = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
        SHDoDragDrop(Some(HWND(window as _)), &data, None::<&IDropSource>, allowed)?;
    }
    Ok(())
}

struct Items(Vec<*const ITEMIDLIST>);

impl Drop for Items {
    fn drop(&mut self) {
        for item in &self.0 {
            // SAFETY: allocated by SHParseDisplayName and used nowhere else.
            unsafe { CoTaskMemFree(Some(item.cast())) };
        }
    }
}

/// Keeps the computer awake until this is called again. The screen may turn off.
/// This belongs to the thread, so it always has to be the same one.
pub fn keep_awake(on: bool) {
    let state = if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
    // SAFETY: takes and returns a number.
    unsafe { SetThreadExecutionState(state) };
}

/// Lets links and torrent files be dropped on this window.
pub fn accept_drops(window: isize) {
    // SAFETY: this is the window's own thread. Windows counts the target and
    // lets go of it together with the window.
    let result = unsafe {
        let _ = OleInitialize(None);
        RegisterDragDrop(HWND(window as _), &IDropTarget::from(Target::default()))
    };
    if let Err(e) = result {
        tracing::warn!("nothing can be dropped on the window: {e}");
    }
}

/// winit gives every window the style for the old way of dropping files, again
/// at each change of the window. With it, Windows promises a copy for files that
/// our target refuses.
pub fn refuse_other_files(window: isize) {
    let window = HWND(window as _);
    // SAFETY: only takes numbers. An old window is an error.
    unsafe {
        if GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & WS_EX_ACCEPTFILES.0 != 0 {
            DragAcceptFiles(window, false);
        }
    }
}

#[implement(IDropTarget)]
#[derive(Default)]
struct Target {
    is_wanted: Cell<bool>,
}

impl Target {
    /// Tells the source what will happen, out of what it allows.
    fn answer(&self, effect: *mut DROPEFFECT) {
        // SAFETY: Windows passes a valid pointer for the call.
        unsafe {
            let allowed = *effect;
            *effect = match self.is_wanted.get() {
                true if allowed.contains(DROPEFFECT_COPY) => DROPEFFECT_COPY,
                true if allowed.contains(DROPEFFECT_LINK) => DROPEFFECT_LINK,
                _ => DROPEFFECT_NONE,
            };
        }
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        self.is_wanted.set(data.as_ref().is_some_and(|d| !wanted(d).is_empty()));
        self.answer(effect);
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        self.answer(effect);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        Ok(())
    }

    fn Drop(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let texts = data.as_ref().map(wanted).unwrap_or_default();
        self.answer(effect);
        if !texts.is_empty() {
            // Later, so that the other program does not wait for the window.
            crate::app::on_window(move |a| a.dropped(&texts));
        }
        Ok(())
    }
}

/// The torrents and lists of links, or else the links in what is being dragged.
fn wanted(data: &IDataObject) -> Vec<String> {
    let get = |format: u16| {
        let format = FORMATETC {
            cfFormat: format,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        // SAFETY: the format outlives the call.
        unsafe { data.GetData(&format).ok() }
    };
    if let Some(mut medium) = get(CF_HDROP.0) {
        // SAFETY: the medium is a list of files, and is released once, at the end.
        let files: Vec<String> = unsafe {
            let list = HDROP(medium.u.hGlobal.0);
            let count = DragQueryFileW(list, u32::MAX, None);
            let name = |i| {
                let mut text = vec![0; DragQueryFileW(list, i, None) as usize + 1];
                let length = DragQueryFileW(list, i, Some(&mut text)) as usize;
                String::from_utf16_lossy(&text[..length])
            };
            let files = (0..count).map(name).collect();
            ReleaseStgMedium(&mut medium);
            files
        };
        let is_wanted = |f: &String| [".torrent", ".txt", ".ef2"].iter().any(|e| f.to_lowercase().ends_with(e));
        return files.into_iter().filter(is_wanted).collect();
    }
    let Some(mut medium) = get(CF_UNICODETEXT.0) else { return Vec::new() };
    // SAFETY: the block is locked while it is read, and only as far as it goes.
    let text = unsafe {
        let block = medium.u.hGlobal;
        let start = GlobalLock(block).cast::<u16>();
        let mut text = String::new();
        if !start.is_null() {
            let all = std::slice::from_raw_parts(start, GlobalSize(block) / 2);
            text = String::from_utf16_lossy(all.split(|c| *c == 0).next().unwrap_or_default());
            let _ = GlobalUnlock(block);
        }
        ReleaseStgMedium(&mut medium);
        text
    };
    minzal_core::batch::find_links(&text)
}
