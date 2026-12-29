//! Where windows open: in the middle of the screen, or of the main window when
//! that is where the user is, and in front of the browser.

use crate::app::App;
use crate::platform;
use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, PhysicalPosition, PlatformError, Timer};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::Duration;
use winit::window::Window;

/// A part of the desktop, in real pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Area {
    pub fn middle(&self) -> (i32, i32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }

    /// Where a window of this size goes to be in the middle of `around`, and
    /// still completely on this screen. The title bar comes first if it does
    /// not fit.
    fn place(&self, around: &Area, (width, height): (i32, i32)) -> (i32, i32) {
        let (x, y) = around.middle();
        let fit = |at: i32, start: i32, room: i32, size: i32| at.min(start + room - size).max(start);
        (fit(x - width / 2, self.x, self.width, width), fit(y - height / 2, self.y, self.height, height))
    }
}

thread_local! {
    /// How large each kind of window was. With this it opens in its place, and
    /// does not have to jump there.
    static SIZES: RefCell<HashMap<&'static str, (i32, i32)>> = RefCell::default();
}

/// Shows a window for the first time. `focus` gives it the keyboard, which is
/// wrong if the user may be typing somewhere else.
pub fn show<C: ComponentHandle + 'static>(app: &App, window: &C, focus: bool) -> Result<(), PlatformError> {
    let main = app.window.window();
    // A minimized window is far outside of the screen, and one behind the
    // browser is not where the user looks.
    let in_use = main.is_visible() && !main.is_minimized() && main.with_winit_window(|w| w.has_focus()) == Some(true);
    let around = in_use.then(|| {
        let (at, size) = (main.position(), main.size());
        Area { x: at.x, y: at.y, width: size.width as i32, height: size.height as i32 }
    });
    let kind = std::any::type_name::<C>();
    let size = SIZES.with(|s| s.borrow().get(kind).copied()).unwrap_or_else(|| {
        // Close enough for the moment until the real size is known.
        let (width, height) = match kind {
            k if k.ends_with("TransferWindow") => (500.0, 324.0),
            k if k.ends_with("MainWindow") => (1080.0, 700.0),
            _ => (640.0, 354.0),
        };
        let scale = platform::scale();
        ((width * scale) as i32, (height * scale) as i32)
    });
    if let Some(screen) = platform::screen(around.map(|a| a.middle()), None) {
        move_to(window, screen.place(&around.unwrap_or(screen), size));
    }
    window.show()?;
    let weak = window.as_weak();
    // The real size is known, and the window can be moved to the front, only
    // once the system has made it.
    let _ = slint::spawn_local(async move {
        let Some(c) = weak.upgrade() else { return };
        let Ok(w) = c.window().winit_window().await else { return };
        let size = w.outer_size();
        let size = (size.width as i32, size.height as i32);
        SIZES.with(|s| s.borrow_mut().insert(kind, size));
        if let Some(screen) = platform::screen(around.map(|a| a.middle()), Some(&w)) {
            move_to(&c, screen.place(&around.unwrap_or(screen), size));
        }
        bring(&w, focus);
        settle(&c);
    });
    Ok(())
}

fn move_to<C: ComponentHandle>(window: &C, (x, y): (i32, i32)) {
    window.window().set_position(PhysicalPosition::new(x, y));
}

/// Keeps the middle of a window where it is when its height changes. `height` is
/// what it was the last time.
pub fn keep_middle<C: ComponentHandle + 'static>(window: &C, height: &'static std::thread::LocalKey<Cell<i32>>) {
    let weak = window.as_weak();
    // The new height comes with the next picture.
    Timer::single_shot(Duration::from_millis(40), move || {
        let Some(c) = weak.upgrade() else { return };
        let Some((at, size)) = c.window().with_winit_window(|w| (w.outer_position().ok(), w.outer_size())) else { return };
        let (Some(at), new) = (at, size.height as i32) else { return };
        let old = height.replace(new);
        if old == 0 || old == new || c.window().is_minimized() {
            return;
        }
        let area = Area { x: at.x, y: at.y, width: size.width as i32, height: old };
        let screen = c.window().with_winit_window(|w| platform::screen(Some(area.middle()), Some(w))).flatten();
        if let Some(screen) = screen {
            move_to(&c, screen.place(&area, (area.width, new)));
        }
    });
}

/// Puts an open window in front of all others.
pub fn front<C: ComponentHandle + 'static>(window: &C, focus: bool) {
    window.window().set_minimized(false);
    window.window().with_winit_window(|w| bring(w, focus));
    settle(window);
}

/// Windows lets a program in the background open windows only behind the one in
/// use. Being on top of everything for a moment is allowed.
fn bring(window: &Window, focus: bool) {
    platform::stay_on_top(window, true);
    if focus {
        window.focus_window();
    }
}

/// Ends that moment. The window stays in front until another one is used.
fn settle<C: ComponentHandle + 'static>(window: &C) {
    let weak = window.as_weak();
    Timer::single_shot(Duration::from_millis(400), move || {
        if let Some(c) = weak.upgrade() {
            c.window().with_winit_window(|w| platform::stay_on_top(w, false));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Area = Area { x: 1920, y: 0, width: 1920, height: 1040 };

    #[test]
    fn windows_open_in_the_middle() {
        assert_eq!(SCREEN.place(&SCREEN, (640, 440)), (2560, 300));
        let main = Area { x: 2000, y: 100, width: 1000, height: 700 };
        assert_eq!(SCREEN.place(&main, (400, 300)), (2300, 300));
    }

    #[test]
    fn windows_never_leave_the_screen() {
        let half_outside = Area { x: 3500, y: 800, width: 1000, height: 700 };
        assert_eq!(SCREEN.place(&half_outside, (640, 440)), (3200, 600));
        assert_eq!(SCREEN.place(&SCREEN, (3000, 2000)), (1920, 0));
    }
}
