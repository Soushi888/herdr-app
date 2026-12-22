//! Which window the keys go to when a page is on screen: the page's while its pane has the app's focus, the app's
//! otherwise, as a click decides in a browser. Left to itself X follows the pointer: the page is a window inside the app's,
//! so typing in a page was lost as soon as the pointer left it, and typing in a terminal went to a page it rested on.
//!
//! GTK never hears of the X focus of a window laid in another program's, so the page is also told, with the focus event it
//! is missing: without it `document.hasFocus()` stays false and no field draws a caret.

use std::cell::Cell;

use gpui::FocusHandle;
use gtk::gdk;
use gtk::glib::Cast as _;
use gtk::glib::translate::{ToGlibPtr as _, ToGlibPtrMut as _};
use gtk::prelude::*;
use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};
use x11rb::rust_connection::RustConnection;

pub struct Focus {
    page: gtk::Widget,
    /// The pane's focus in the app, which a click on the page takes.
    pub handle: FocusHandle,
    held: Cell<Option<bool>>,
}

impl Focus {
    pub fn new(page: gtk::Widget, handle: FocusHandle) -> Self {
        Self { page, handle, held: Cell::new(None) }
    }

    /// Gives the page the keys, or takes them back. `app_active`: another program's focus is never touched. `now` is the
    /// window X sends the keys to.
    pub fn hold(&self, on: bool, app_active: bool, now: Option<u32>) {
        if self.held.get() == Some(on) {
            // Coming back to the app gives its own window the focus, and gpui-webview gives the page's a press beside it.
            let here = now.is_some() && now == xid(self.page.window());
            let around = now.is_some() && now == container(&self.page);
            if app_active && if on { !here } else { here || around } {
                let _ = self.point_x(on);
            }
            return;
        }
        let Some(window) = self.page.window() else { return };
        let keys = gdk::EventMask::KEY_PRESS_MASK | gdk::EventMask::KEY_RELEASE_MASK;
        // Without the keys in its mask, X hands them on to the app's window around it.
        window.set_events(if on { window.events() | keys } else { window.events() - keys });
        window.display().flush();
        if app_active && let Err(error) = self.point_x(on) {
            tracing::warn!("webview: the keyboard did not follow the click: {error}");
        }
        if self.held.replace(Some(on)).unwrap_or(false) != on {
            tell(&self.page, on);
        }
    }

    /// Points the X focus at the page, or back at the app's window when the page has it.
    fn point_x(&self, on: bool) -> anyhow::Result<()> {
        let (page, container) = (xid(self.page.window()), xid(self.page.toplevel().and_then(|top| top.window())));
        let (Some(page), Some(container)) = (page, container) else { anyhow::bail!("the page has no X window") };
        with_x(|x| {
            let now = x.get_input_focus()?.reply()?.focus;
            let app = x.query_tree(container)?.reply()?.parent;
            let (from_page, to) = (now == page || now == container, if on { page } else { app });
            // Anything else focused is another program's, or a menu's.
            if now != to && (now == app || from_page) {
                x.set_input_focus(InputFocus::PARENT, to, x11rb::CURRENT_TIME)?.check()?;
            }
            Ok(())
        })
    }
}

/// The window X sends the keys to now.
pub fn focused() -> Option<u32> {
    with_x(|x| Ok(x.get_input_focus()?.reply()?.focus)).ok()
}

/// A menu of a page is open and takes the keys for it: moving the focus would close it.
pub fn menu_open() -> bool {
    gtk::grab_get_current().is_some()
}

fn xid(window: Option<gdk::Window>) -> Option<u32> {
    window?.downcast::<gdkx11::X11Window>().ok()?.xid().try_into().ok()
}

/// The X window a page is laid in, a child of the app's.
pub fn container(page: &gtk::Widget) -> Option<u32> {
    xid(page.toplevel()?.window())
}

/// One connection for all the pages, kept: these questions come at each frame of a resize.
pub fn with_x<T>(ask: impl FnOnce(&RustConnection) -> anyhow::Result<T>) -> anyhow::Result<T> {
    thread_local!(static X: Option<RustConnection> = x11rb::connect(None).ok().map(|(x, _)| x));
    X.with(|x| ask(x.as_ref().ok_or_else(|| anyhow::anyhow!("no X connection"))?))
}

/// The focus event GTK never gets from X, to the page's GTK window, which passes it on to the page.
fn tell(page: &gtk::Widget, on: bool) {
    let Some(top) = page.toplevel() else { return };
    let Some(window) = top.window() else { return };
    let mut event = gdk::Event::new(gdk::EventType::FocusChange);
    // SAFETY: a FocusChange event is a GdkEventFocus; it takes its own reference to the window and drops it when freed.
    unsafe {
        let raw: *mut gdk::ffi::GdkEvent = event.to_glib_none_mut().0;
        (*raw).focus_change.in_ = i16::from(on);
        (*raw).focus_change.window = window.to_glib_full();
    }
    event.set_device(page.display().default_seat().and_then(|seat| seat.keyboard()).as_ref());
    top.send_focus_change(&event);
}
