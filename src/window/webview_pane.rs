//! Webview panes (Linux, X11 or XWayland): a pane whose mod is `webview` shows the page in its
//! `props.url` through WebKitGTK, in a child window of the app window, the way `gpui-webview`
//! hosts it. Only local pages open (`crate::webview`). A link inside a page goes where
//! `crate::webview::classify` says: the same page stays, another local page opens in a new webview
//! tab, an http(s) page elsewhere opens in the system browser, anything else is refused.
//!
//! The pane is an ordinary mod block, so tabs, splits, layouts and `pane.close` treat it like any
//! other. This module owns the native views: it makes one when such a pane is shown, hides it while
//! its tab is not shown, and drops it with its pane.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{App, AppContext as _, Context, Entity, Keystroke, Window};
use gpui_webview::WebView;
use serde_json::Value;
use url::Url;

use super::webview_files::{self, Clipboard, Gesture};
use crate::webview::{Link, Pressed, app_key, classify};

enum Pane {
    /// `failed`: the page did not load (its server was down), so showing it again loads it again.
    Shown { props: Value, view: Entity<WebView>, failed: Rc<Cell<bool>>, focus: super::webview_focus::Focus },
    Refused { props: Value, why: String },
}

impl Pane {
    fn props(&self) -> &Value {
        match self {
            Self::Shown { props, .. } | Self::Refused { props, .. } => props,
        }
    }
}

/// What a pane draws.
pub enum Body<'a> {
    Page(&'a Entity<WebView>),
    Refused(&'a str),
}

pub struct Webviews {
    panes: HashMap<String, Pane>,
    /// The panes on screen, and whether something the app draws lies over them (`cover`).
    shown: HashSet<String>,
    covered: bool,
    /// The address to load in a pane asked for before its view was made (a tab restored, never shown yet).
    asked: HashMap<String, Url>,
    /// Local pages the panes' links ask to open in a new tab. The webview callbacks run outside
    /// the window, so they queue the address here and the window opens the tab.
    tabs: (async_channel::Sender<String>, async_channel::Receiver<String>),
    /// The app's own keys, pressed while a page holds the keyboard.
    keys: (async_channel::Sender<Keystroke>, async_channel::Receiver<Keystroke>),
    /// Steps of zoom the pages ask for, and the zoom they all have.
    zooms: (async_channel::Sender<i32>, async_channel::Receiver<i32>),
    zoom: f64,
    /// Files the pages saved, or None for one that failed.
    saved: (async_channel::Sender<Option<PathBuf>>, async_channel::Receiver<Option<PathBuf>>),
    /// Where the app draws notifications, cut out of the pages, and what each page was last cut by.
    cut: HashMap<String, [i32; 6]>,
    /// Followed from the first page on.
    clipboard: Option<Clipboard>,
}

impl Default for Webviews {
    fn default() -> Self {
        Self { panes: HashMap::new(), shown: HashSet::new(), covered: false, asked: HashMap::new(), tabs: async_channel::unbounded(), keys: async_channel::unbounded(), zooms: async_channel::unbounded(), zoom: 1.0, saved: async_channel::unbounded(), cut: HashMap::new(), clipboard: None }
    }
}

fn theme() -> wry::Theme {
    if crate::settings::get().dark { wry::Theme::Dark } else { wry::Theme::Light }
}

/// Acts on a link or navigation out of the page at `current`. True when the pane itself may
/// navigate there; the other three outcomes leave the pane where it is.
fn route(to: &str, current: &Url, home: &Path, tabs: &async_channel::Sender<String>) -> bool {
    match classify(to, current, home) {
        Link::SamePage => true,
        Link::OtherLocalPage(url) => {
            if tabs.try_send(url.to_string()).is_err() {
                tracing::warn!("webview: cannot open {url} in a new tab");
            }
            false
        }
        // Only an http or https URL gets here (`classify`): it goes as one argument, never a shell string.
        Link::External(url) => {
            crate::links::open(&crate::links::Target::Url(url.to_string()));
            false
        }
        Link::Refused => {
            tracing::info!("webview: refused navigation to {to}");
            false
        }
    }
}

/// Decides the page's navigations ourselves, on the WebKitGTK view, instead of through wry's
/// navigation handler, which sees only the URI. A navigation inside an iframe (a prototype board
/// embeds apps that way) stays in its frame and is never routed: only the main frame's go where
/// `route` sends them. WebKit names the frame only when the page did, so a link is known to be in a
/// frame by the press before it (`in_frame`), and what a script or an iframe asks for is let through
/// here and judged at its answer, which says whether it is for the page itself.
fn guard_navigations(view: &WebView, current: Url, home: PathBuf, tabs: async_channel::Sender<String>, in_frame: Rc<Cell<Option<Instant>>>) {
    use webkit2gtk::glib::Cast;
    use webkit2gtk::{NavigationPolicyDecision, NavigationPolicyDecisionExt, NavigationType, PolicyDecisionExt, PolicyDecisionType, ResponsePolicyDecision, ResponsePolicyDecisionExt, URIRequestExt, WebViewExt};
    // The load under way is the page's own (opened, or loaded again), whatever address its server sends it on to.
    let own = Cell::new(false);
    web_page(view).connect_decide_policy(move |_, decision, kind| {
        if kind == PolicyDecisionType::Response {
            let Some(answer) = decision.downcast_ref::<ResponsePolicyDecision>() else { return false };
            let Some(to) = answer.request().and_then(|r| r.uri()) else { return false };
            if !answer.is_main_frame_main_resource() {
                return false;
            }
            if !answer.is_mime_type_supported() {
                // An answer no page can show, an archive or a spreadsheet, is a file to save.
                decision.download();
            } else if (own.take() && !matches!(classify(&to, &current, &home), Link::Refused | Link::External(_))) || route(&to, &current, &home, &tabs) {
                decision.use_();
            } else {
                decision.ignore();
            }
            return true;
        }
        if kind != PolicyDecisionType::NavigationAction {
            return false;
        }
        let Some(nav) = decision.downcast_ref::<NavigationPolicyDecision>() else { return false };
        let Some(mut action) = nav.navigation_action() else { return false };
        let Some(to) = action.request().and_then(|r| r.uri()) else { return false };
        let (frame, how) = (action.frame_name(), action.navigation_type());
        let short: String = to.chars().take(200).collect();
        tracing::info!("webview: navigation to {short} frame={frame:?} {how:?} gesture={}", action.is_user_gesture());
        let link = matches!(how, NavigationType::LinkClicked | NavigationType::FormSubmitted | NavigationType::FormResubmitted);
        let pressed_in_frame = link && in_frame.take().is_some_and(|at| at.elapsed() < Duration::from_secs(2));
        let scheme = Url::parse(&to).map(|url| url.scheme().to_owned()).unwrap_or_default();
        if how == NavigationType::Reload {
            // The page itself, wherever its own script took its address since.
            own.set(true);
            decision.use_();
        } else if link && matches!(scheme.as_str(), "blob" | "data") {
            // A page saves what it drew (a figure, an export) through such an address, and shows nothing by one.
            decision.download();
        } else if frame.is_some() || pressed_in_frame {
            own.set(false);
            decision.use_();
        } else if !link && matches!(scheme.as_str(), "http" | "https" | "blob" | "data" | "about") {
            if !action.is_redirect() {
                own.set(matches!(classify(&to, &current, &home), Link::SamePage));
            }
            decision.use_();
        } else if route(&to, &current, &home, &tabs) {
            decision.use_();
        } else {
            decision.ignore();
        }
        true
    });
}

/// The keys a page was given, by the X server's clock: the time of the newest, and the keys of that instant. A key handed back
/// is never newer, however many are on their way at once, so none is ever given a third time.
#[derive(Default)]
struct Given {
    newest: Option<u32>,
    keys: Vec<u16>,
}

impl Given {
    fn is_new(&mut self, time: u32, key: u16) -> bool {
        // The clock wraps after 49 days.
        let later = self.newest.is_none_or(|newest| time.wrapping_sub(newest).cast_signed() > 0);
        if later {
            self.newest = Some(time);
            self.keys.clear();
        }
        let new = later || (self.newest == Some(time) && !self.keys.contains(&key));
        if new {
            self.keys.push(key);
        }
        new
    }
}

/// Hands the app the keys bound everywhere, which the page's window would otherwise keep
/// (`crate::webview::app_key`). The list is read at the press, so a change of keys.json counts at once.
fn forward_keys(view: &WebView, keys: async_channel::Sender<Keystroke>, clipboard: Clipboard) {
    use gtk::gdk::ModifierType;
    use gtk::glib::Propagation;
    use gtk::glib::object::ObjectExt as _;
    use gtk::glib::value::ToValue as _;
    use gtk::prelude::WidgetExt as _;
    use wry::WebViewExtUnix;
    // Whether the key being given is new to the page, rather than one WebKit hands back.
    let fresh = Rc::new(Cell::new(false));
    let (unread, given) = (fresh.clone(), RefCell::new(Given::default()));
    view.raw().webview().connect_key_press_event(move |page, event| {
        fresh.set(given.borrow_mut().is_new(event.time(), event.hardware_keycode()));
        let (state, key) = (event.state(), event.keyval());
        let name = key.to_lower().name();
        let pressed = Pressed {
            ctrl: state.contains(ModifierType::CONTROL_MASK),
            alt: state.contains(ModifierType::MOD1_MASK),
            shift: state.contains(ModifierType::SHIFT_MASK),
            name: name.as_deref().unwrap_or_default(),
            typed: key.to_unicode(),
        };
        let paste = (pressed.ctrl && !pressed.alt && !pressed.shift && pressed.name == "v") || (pressed.shift && !pressed.ctrl && !pressed.alt && pressed.name == "Insert");
        if paste && clipboard.paste(page) {
            return Propagation::Stop;
        }
        if crate::webview::zoom_key(&pressed) {
            return Propagation::Proceed;
        }
        // Plain typing never gets as far as reading the keys.
        let bound = std::iter::once(()).flat_map(|()| crate::keys::listing()).filter(|(section, ..)| section == "global").map(|(_, keys, _)| keys);
        match app_key(&pressed, bound) {
            Some(key) if keys.try_send(key.clone()).is_ok() => Propagation::Stop,
            _ => Propagation::Proceed,
        }
    });
    // WebKit hands each key a page left alone back to its own widget, and lets that one through unread. When the page was
    // hidden by then (the key opened the palette), it is the next letter typed that goes unread: it is given again.
    view.raw().webview().connect_local("key-press-event", true, move |values| {
        let (page, event) = (values.first()?.get::<webkit2gtk::WebView>().ok()?, values.get(1)?.get::<gtk::gdk::Event>().ok()?);
        Some((unread.replace(false) && page.event(&event)).to_value())
    });
}

/// A page with nothing cut out.
const WHOLE: [i32; 6] = [0; 6];

/// Leaves out of a page's window the hole `[width, height, x, y, width, height]` asks for, or nothing for an empty one.
/// Asked of X itself: GDK does nothing for a window it did not make.
fn shape(view: &WebView, [width, height, x, y, w, h]: [i32; 6]) -> anyhow::Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
    use x11rb::protocol::xproto::{ClipOrdering, Rectangle};
    let Some(window) = super::webview_focus::container(&page(view)) else { anyhow::bail!("the page has no X window") };
    let area = |x: i32, y: i32, w: i32, h: i32| anyhow::Ok(Rectangle { x: x.try_into()?, y: y.try_into()?, width: w.try_into()?, height: h.try_into()? });
    super::webview_focus::with_x(|x11| {
        if w == 0 {
            x11.shape_mask(SO::SET, SK::BOUNDING, window, 0, 0, x11rb::NONE)?.check()?;
        } else {
            x11.shape_rectangles(SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, window, 0, 0, &[area(0, 0, width, height)?])?.check()?;
            x11.shape_rectangles(SO::SUBTRACT, SK::BOUNDING, ClipOrdering::UNSORTED, window, 0, 0, &[area(x, y, w, h)?])?.check()?;
        }
        x11.flush()?;
        Ok(())
    })
}

fn web_page(view: &WebView) -> webkit2gtk::WebView {
    use wry::WebViewExtUnix;
    view.raw().webview()
}

fn page(view: &WebView) -> gtk::Widget {
    use gtk::glib::Cast as _;
    web_page(view).upcast()
}

/// True once the page could not be loaded. A navigation this pane refused, or one cancelled by the
/// next, ends as a failed load too and is not one.
fn watch_failure(view: &WebView) -> Rc<Cell<bool>> {
    use webkit2gtk::{NetworkError, PolicyError, WebViewExt};
    use wry::WebViewExtUnix;
    let failed = Rc::new(Cell::new(false));
    let flag = failed.clone();
    view.raw().webview().connect_load_failed(move |_, _, uri, error| {
        if !error.is::<PolicyError>() && !error.matches(NetworkError::Cancelled) {
            tracing::warn!("webview: {uri} did not load: {error}");
            flag.set(true);
        }
        false
    });
    failed
}

fn open(props: &Value, asked: Option<Url>, focus: Option<gpui::FocusHandle>, tabs: &async_channel::Sender<String>, keys: &async_channel::Sender<Keystroke>, zooms: &async_channel::Sender<i32>, zoom: f64, saved: &async_channel::Sender<Option<PathBuf>>, clipboard: &mut Option<Clipboard>, window: &mut Window, cx: &mut App) -> Pane {
    let home: PathBuf = crate::mods::home();
    let url = match crate::webview::props_url(props, &home) {
        Ok(url) => url,
        Err(refusal) => return Pane::Refused { props: props.clone(), why: refusal.to_string() },
    };
    let (nav_current, nav_home, nav_tabs) = (url.clone(), home.clone(), tabs.clone());
    let (window_current, window_tabs) = (url.clone(), tabs.clone());
    let (zooms, saved) = (zooms.clone(), saved.clone());
    let builder = wry::WebViewBuilder::new()
        .with_url(asked.as_ref().unwrap_or(&url).as_str())
        // A page never gets a window of its own: the link goes where `route` sends it.
        .with_new_window_req_handler(move |to, _| {
            route(&to, &window_current, &home, &window_tabs);
            wry::NewWindowResponse::Deny
        });
    let builder = builder.with_download_started_handler(super::webview_around::place(crate::mods::home()));
    match WebView::build(builder, window, cx) {
        Ok(view) => {
            super::gtk_pump::start(cx);
            let in_frame = Rc::new(Cell::new(None));
            guard_navigations(&view, nav_current, nav_home, nav_tabs, in_frame.clone());
            forward_keys(&view, keys.clone(), clipboard.get_or_insert_with(Clipboard::follow).clone());
            let _ = view.set_zoom(zoom);
            let _ = view.set_theme(theme());
            let failed = watch_failure(&view);
            let (inner, again) = (web_page(&view), failed.clone());
            super::webview_around::listen(&inner, zooms, move || again.set(false), in_frame);
            super::webview_around::report_downloads(&inner, saved);
            let focus = super::webview_focus::Focus::new(page(&view), focus.unwrap_or_else(|| cx.focus_handle()));
            Pane::Shown { props: props.clone(), view: cx.new(|_| view), failed, focus }
        }
        Err(error) => {
            tracing::warn!("webview: cannot start: {error}");
            Pane::Refused { props: props.clone(), why: format!("The webview could not start: {error}") }
        }
    }
}

impl Webviews {
    /// `wanted`: the webview panes on screen now with their props. `alive`: every webview pane that
    /// still exists (in a tab or a layout), shown or not.
    pub fn sync<T: 'static>(&mut self, wanted: &[(String, Value)], alive: &HashSet<String>, window: &mut Window, cx: &mut Context<T>) {
        self.panes.retain(|slot, _| alive.contains(slot));
        self.cut.retain(|slot, _| alive.contains(slot));
        self.asked.retain(|slot, _| alive.contains(slot));
        self.shown = wanted.iter().map(|(slot, _)| slot.clone()).collect();
        for (slot, props) in wanted {
            // New, or its props changed: a new pane in its place (the old view goes with the old entry).
            if self.panes.get(slot).is_none_or(|pane| pane.props() != props) {
                // The page made again in its pane keeps the pane's focus.
                let pane = open(props, self.asked.remove(slot), self.focus_handle(slot), &self.tabs.0, &self.keys.0, &self.zooms.0, self.zoom, &self.saved.0, &mut self.clipboard, window, cx);
                self.panes.insert(slot.clone(), pane);
                self.cut.remove(slot);
            }
        }
        self.apply(cx);
    }

    /// The page of `slot`, asked for again at `url`: taken to the anchor, or loaded again when it had failed.
    pub fn show_again(&mut self, slot: &str, url: Url, cx: &mut App) {
        match self.panes.get(slot) {
            Some(Pane::Shown { view, failed, .. }) => {
                if failed.replace(false) {
                    view.update(cx, |view, _| view.load_url(url.as_str()));
                } else if let Some(script) = crate::webview::anchor_script(&url) {
                    let _ = view.read(cx).raw().evaluate_script(&script);
                }
            }
            // Made, or tried again, when its tab is shown.
            _ => {
                self.panes.remove(slot);
                self.asked.insert(slot.to_owned(), url);
            }
        }
    }

    /// The page is a child window above everything the app draws, so a dialog, a menu or an app
    /// screen over it would be open and unseen: pages step aside while one is, and come back after.
    pub fn cover(&mut self, covered: bool, cx: &mut App) {
        if self.covered != covered {
            self.covered = covered;
            self.apply(cx);
        }
    }

    fn apply(&self, cx: &mut App) {
        for (slot, pane) in &self.panes {
            let want = !self.covered && self.shown.contains(slot);
            if let Pane::Shown { view, .. } = pane
                && view.read(cx).visible() != want
            {
                let _ = view.read(cx).set_visible(want);
            }
        }
    }

    /// Gives the keys to the page whose pane has the app's focus, and takes them back from the others.
    pub fn follow_focus(&self, window: &Window) {
        use super::webview_focus::{focused, menu_open};
        if self.panes.is_empty() || menu_open() {
            return;
        }
        let active = window.is_window_active();
        let pages = self.panes.iter().filter_map(|(slot, pane)| match pane {
            Pane::Shown { focus, .. } => Some((focus, active && !self.covered && self.shown.contains(slot) && focus.handle.is_focused(window))),
            Pane::Refused { .. } => None,
        });
        // Taken back first: a page only takes the focus from the app's own window.
        let (on, off): (Vec<_>, Vec<_>) = pages.partition(|(_, on)| *on);
        let now = (active && !self.shown.is_empty()).then(focused).flatten();
        for (focus, _) in off {
            focus.hold(false, active, now);
        }
        for (focus, _) in on {
            focus.hold(true, active, now);
        }
    }

    /// The focus of `slot`'s page in the app.
    pub fn focus_handle(&self, slot: &str) -> Option<gpui::FocusHandle> {
        match self.panes.get(slot) {
            Some(Pane::Shown { focus, .. }) => Some(focus.handle.clone()),
            _ => None,
        }
    }

    /// The local pages the panes' links ask to open, one address per click.
    pub fn tab_requests(&self) -> async_channel::Receiver<String> {
        self.tabs.1.clone()
    }

    /// The app's keys pressed in a page, one per press.
    pub fn key_presses(&self) -> async_channel::Receiver<Keystroke> {
        self.keys.1.clone()
    }

    /// The steps of zoom the pages ask for.
    pub fn zoom_requests(&self) -> async_channel::Receiver<i32> {
        self.zooms.1.clone()
    }

    /// Zooms every page by a step, as they are all read by the same eyes.
    pub fn zoom(&mut self, step: i32, cx: &App) {
        self.zoom = crate::webview::zoomed(self.zoom, step);
        for pane in self.panes.values() {
            if let Pane::Shown { view, .. } = pane {
                let _ = view.read(cx).set_zoom(self.zoom);
            }
        }
    }

    /// The files the pages saved.
    pub fn saves(&self) -> async_channel::Receiver<Option<PathBuf>> {
        self.saved.1.clone()
    }

    pub fn any_shown(&self) -> bool {
        !self.shown.is_empty() && !self.covered
    }

    /// Cuts `hole`, where the app draws its notifications, out of the pages, which are windows above it.
    pub fn cut(&mut self, hole: gpui::Bounds<gpui::Pixels>, scale: f32, cx: &App) {
        for slot in &self.shown {
            let Some(Pane::Shown { view, .. }) = self.panes.get(slot) else { continue };
            let view = view.read(cx);
            let (area, px) = (view.bounds(), |v: gpui::Pixels| (f32::from(v) * scale).round() as i32);
            let over = area.intersect(&hole);
            let hole = if over.is_empty() { [0; 4] } else { [px(over.origin.x - area.origin.x), px(over.origin.y - area.origin.y), px(over.size.width), px(over.size.height)] };
            // A whole page is the same whatever its size.
            let now = if hole[2] <= 0 || hole[3] <= 0 { WHOLE } else { [px(area.size.width), px(area.size.height), hole[0], hole[1], hole[2], hole[3]] };
            if self.cut.get(slot).copied().unwrap_or(WHOLE) == now {
                continue;
            }
            match shape(view, now) {
                Ok(()) => {
                    self.cut.insert(slot.clone(), now);
                    // What a closed notification uncovers is bare until the page draws, which a still page does not do by itself.
                    gtk::prelude::WidgetExt::queue_draw(&page(view));
                }
                Err(error) => tracing::warn!("webview: the page still covers the notifications: {error}"),
            }
        }
    }

    /// Files dropped on `slot`, at a share of its width and height.
    pub fn dropped(&self, slot: &str, paths: &[PathBuf], x: f32, y: f32, cx: &App) {
        use wry::WebViewExtUnix;
        if let Some(Pane::Shown { view, .. }) = self.panes.get(slot) {
            webview_files::give(&view.read(cx).raw().webview(), Gesture::Drop(x, y), &webview_files::read(paths));
        }
    }

    /// The address `slot` shows now, its anchor included; the one it was asked for when the page has none yet.
    pub fn address(&self, slot: &str, cx: &App) -> Option<String> {
        let Pane::Shown { props, view, .. } = self.panes.get(slot)? else { return None };
        let now = view.read(cx).raw().url().ok().filter(|url| Url::parse(url).is_ok_and(|url| url.scheme() != "about"));
        now.or_else(|| props.get("url").and_then(Value::as_str).map(str::to_owned))
    }

    pub fn owns(&self, slot: &str) -> bool {
        self.panes.contains_key(slot)
    }

    pub fn body(&self, slot: &str) -> Option<Body<'_>> {
        Some(match self.panes.get(slot)? {
            Pane::Shown { view, .. } => Body::Page(view),
            Pane::Refused { why, .. } => Body::Refused(why),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Given;

    #[test]
    fn a_key_handed_back_is_never_new_however_many_are_on_their_way() {
        let mut given = Given::default();
        for time in 0..500 {
            assert!(given.is_new(time, 38));
        }
        assert!((0..500).all(|time| !given.is_new(time, 38)));
        assert!(given.is_new(499, 39), "another key of the same instant is new");
        assert!(!given.is_new(499, 39));
    }

    #[test]
    fn the_clock_of_the_x_server_may_wrap() {
        let mut given = Given::default();
        assert!(given.is_new(u32::MAX - 1, 38));
        assert!(given.is_new(3, 38));
        assert!(!given.is_new(u32::MAX - 1, 38));
    }
}
