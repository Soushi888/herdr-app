//! Tells a webview page when it has the keyboard. `gpui-webview` hosts the page in a GTK window laid on a child of the app
//! window that the X focus never names, so GTK never hears of focus: keys reached the page, but `document.hasFocus()` stayed
//! false and no field drew a caret. The page is told with the focus event GTK is missing, exactly while X sends it the keys.
//! Where the keys go is unchanged.
//!
//! X is asked rather than GPUI: the keys go to the window under the pointer when it is inside the focused window, and to the
//! focused window otherwise. Crossing events ask again at once; the app's poll (`Webviews::refresh_focus`) catches a focus
//! that moved with the pointer still.

use std::cell::Cell;
use std::rc::Rc;

use gtk::gdk;
use gtk::glib::translate::{ToGlibPtr as _, ToGlibPtrMut as _};
use gtk::glib::{Cast as _, Propagation};
use gtk::prelude::*;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// `PointerRoot`: the focus follows the pointer anywhere.
const POINTER_ROOT: u32 = 1;

pub struct Focus {
    page: gtk::Widget,
    told: Cell<bool>,
}

/// Whether the keys reach `page`. `focus` is the X focus, `under` the deepest window under the pointer and its ancestors,
/// innermost first, `focused` the focus and its ancestors, the same way.
fn has_keyboard(page: u32, focus: u32, under: &[u32], focused: &[u32]) -> bool {
    let target = if focus == POINTER_ROOT || under.contains(&focus) { under } else { focused };
    target.contains(&page)
}

impl Focus {
    pub fn watch(page: gtk::Widget) -> Rc<Self> {
        let focus = Rc::new(Self { page: page.clone(), told: Cell::new(false) });
        page.add_events(gdk::EventMask::ENTER_NOTIFY_MASK | gdk::EventMask::LEAVE_NOTIFY_MASK);
        let entered = focus.clone();
        page.connect_enter_notify_event(move |_, _| {
            entered.refresh();
            Propagation::Proceed
        });
        let left = focus.clone();
        page.connect_leave_notify_event(move |_, _| {
            left.refresh();
            Propagation::Proceed
        });
        focus
    }

    pub fn refresh(&self) {
        // A menu of the page holds a grab and takes the keys for it: taking the focus from the page would close it.
        if gtk::grab_get_current().is_some() {
            return;
        }
        if let Some(on) = ask(&self.page) {
            self.tell(on);
        }
    }

    /// The page stepped aside, so it has no key to hear.
    pub fn hidden(&self) {
        self.tell(false);
    }

    fn tell(&self, on: bool) {
        if self.told.get() != on && send(&self.page, on) {
            self.told.set(on);
        }
    }
}

/// `None` when X cannot say (the window is not made yet, or just went).
fn ask(page: &gtk::Widget) -> Option<bool> {
    thread_local!(static X: Option<(RustConnection, usize)> = x11rb::connect(None).ok());
    let id = page.window()?.toplevel().downcast::<gdkx11::X11Window>().ok()?.xid() as u32;
    X.with(|x| {
        let (x, screen) = x.as_ref()?;
        let root = x11rb::connection::Connection::setup(x).roots.get(*screen)?.root;
        let focus = x.get_input_focus().ok()?.reply().ok()?.focus;
        let mut under = root;
        loop {
            let child = x.query_pointer(under).ok()?.reply().ok()?.child;
            if child == x11rb::NONE {
                break;
            }
            under = child;
        }
        let up = |mut window: u32| {
            let mut chain = Vec::new();
            while window > POINTER_ROOT && chain.len() < 32 {
                chain.push(window);
                window = x.query_tree(window).ok().and_then(|c| c.reply().ok()).map_or(0, |tree| tree.parent);
            }
            chain
        };
        Some(has_keyboard(id, focus, &up(under), &up(focus)))
    })
}

/// The focus event GTK never gets from X, to the page's GTK window, which passes it on to the page.
fn send(page: &gtk::Widget, on: bool) -> bool {
    let Some(top) = page.toplevel() else { return false };
    let Some(window) = top.window() else { return false };
    let mut event = gdk::Event::new(gdk::EventType::FocusChange);
    // SAFETY: a FocusChange event is a GdkEventFocus; it takes its own reference to the window and drops it when freed.
    unsafe {
        let raw: *mut gdk::ffi::GdkEvent = event.to_glib_none_mut().0;
        (*raw).focus_change.in_ = i16::from(on);
        (*raw).focus_change.window = window.to_glib_full();
    }
    event.set_device(page.display().default_seat().and_then(|seat| seat.keyboard()).as_ref());
    top.send_focus_change(&event);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    // root 10 > app 20 > { container 30 > page 31, another app 40 beside the app }
    const APP: &[u32] = &[20, 10];
    const PAGE: &[u32] = &[31, 30, 20, 10];
    const OTHER: &[u32] = &[40, 10];

    #[test]
    fn the_keys_reach_the_page_under_the_pointer_only_while_its_app_window_has_the_focus() {
        assert!(has_keyboard(31, 20, PAGE, APP));
        assert!(has_keyboard(31, POINTER_ROOT, PAGE, &[]));
        // the pointer is over a terminal
        assert!(!has_keyboard(31, 20, APP, APP));
        // another app has the focus, or lies over the pane
        assert!(!has_keyboard(31, 40, PAGE, OTHER));
        assert!(!has_keyboard(31, 20, OTHER, APP));
    }

    #[test]
    fn a_page_given_the_focus_itself_keeps_it_wherever_the_pointer_is() {
        assert!(has_keyboard(31, 31, APP, PAGE));
    }
}
