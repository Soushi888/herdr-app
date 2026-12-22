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
use std::cell::Cell;
use std::rc::Rc;

use gpui::{App, AppContext as _, Context, Entity, Keystroke, Window};
use gpui_webview::WebView;
use serde_json::Value;
use url::Url;

use crate::webview::{Link, Pressed, app_key, classify};

enum Pane {
    /// `failed`: the page did not load (its server was down), so showing it again loads it again.
    Shown { props: Value, view: Entity<WebView>, failed: Rc<Cell<bool>> },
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
}

impl Default for Webviews {
    fn default() -> Self {
        Self { panes: HashMap::new(), shown: HashSet::new(), covered: false, asked: HashMap::new(), tabs: async_channel::unbounded(), keys: async_channel::unbounded() }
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
/// embeds apps that way) stays in its frame and is never routed: only the main frame's
/// navigations go where `route` sends them. Each decision is logged with its frame and gesture.
fn guard_navigations(view: &WebView, current: Url, home: PathBuf, tabs: async_channel::Sender<String>) {
    use webkit2gtk::glib::Cast;
    use webkit2gtk::{NavigationPolicyDecision, NavigationPolicyDecisionExt, PolicyDecisionExt, PolicyDecisionType, URIRequestExt, WebViewExt};
    use wry::WebViewExtUnix;
    view.raw().webview().connect_decide_policy(move |_, decision, kind| {
        if kind != PolicyDecisionType::NavigationAction {
            return false;
        }
        let Some(nav) = decision.downcast_ref::<NavigationPolicyDecision>() else { return false };
        let Some(mut action) = nav.navigation_action() else { return false };
        let Some(to) = action.request().and_then(|r| r.uri()) else { return false };
        let frame = action.frame_name();
        tracing::info!("webview: navigation to {to} frame={frame:?} gesture={}", action.is_user_gesture());
        if frame.is_some() {
            decision.use_();
        } else if route(&to, &current, &home, &tabs) {
            decision.use_();
        } else {
            decision.ignore();
        }
        true
    });
}

/// Hands the app the keys bound everywhere, which the page's window would otherwise keep
/// (`crate::webview::app_key`). The list is read at the press, so a change of keys.json counts at once.
fn forward_keys(view: &WebView, keys: async_channel::Sender<Keystroke>) {
    use gtk::gdk::ModifierType;
    use gtk::glib::Propagation;
    use gtk::prelude::WidgetExt as _;
    use wry::WebViewExtUnix;
    view.raw().webview().connect_key_press_event(move |_, event| {
        let (state, key) = (event.state(), event.keyval());
        let name = key.to_lower().name();
        let pressed = Pressed {
            ctrl: state.contains(ModifierType::CONTROL_MASK),
            alt: state.contains(ModifierType::MOD1_MASK),
            shift: state.contains(ModifierType::SHIFT_MASK),
            name: name.as_deref().unwrap_or_default(),
            typed: key.to_unicode(),
        };
        // Plain typing never gets as far as reading the keys.
        let bound = std::iter::once(()).flat_map(|()| crate::keys::listing()).filter(|(section, ..)| section == "global").map(|(_, keys, _)| keys);
        match app_key(&pressed, bound) {
            Some(key) if keys.try_send(key.clone()).is_ok() => Propagation::Stop,
            _ => Propagation::Proceed,
        }
    });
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

fn open(props: &Value, asked: Option<Url>, tabs: &async_channel::Sender<String>, keys: &async_channel::Sender<Keystroke>, window: &mut Window, cx: &mut App) -> Pane {
    let home: PathBuf = crate::mods::home();
    let url = match crate::webview::props_url(props, &home) {
        Ok(url) => url,
        Err(refusal) => return Pane::Refused { props: props.clone(), why: refusal.to_string() },
    };
    let (nav_current, nav_home, nav_tabs) = (url.clone(), home.clone(), tabs.clone());
    let (window_current, window_tabs) = (url.clone(), tabs.clone());
    let builder = wry::WebViewBuilder::new()
        .with_url(asked.as_ref().unwrap_or(&url).as_str())
        // A page never gets a window of its own: the link goes where `route` sends it.
        .with_new_window_req_handler(move |to, _| {
            route(&to, &window_current, &home, &window_tabs);
            wry::NewWindowResponse::Deny
        });
    match WebView::build(builder, window, cx) {
        Ok(view) => {
            super::gtk_pump::start(cx);
            guard_navigations(&view, nav_current, nav_home, nav_tabs);
            forward_keys(&view, keys.clone());
            let _ = view.set_theme(theme());
            let failed = watch_failure(&view);
            Pane::Shown { props: props.clone(), view: cx.new(|_| view), failed }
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
        self.asked.retain(|slot, _| alive.contains(slot));
        self.shown = wanted.iter().map(|(slot, _)| slot.clone()).collect();
        for (slot, props) in wanted {
            // New, or its props changed: a new pane in its place (the old view goes with the old entry).
            if self.panes.get(slot).is_none_or(|pane| pane.props() != props) {
                let pane = open(props, self.asked.remove(slot), &self.tabs.0, &self.keys.0, window, cx);
                self.panes.insert(slot.clone(), pane);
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

    /// The local pages the panes' links ask to open, one address per click.
    pub fn tab_requests(&self) -> async_channel::Receiver<String> {
        self.tabs.1.clone()
    }

    /// The app's keys pressed in a page, one per press.
    pub fn key_presses(&self) -> async_channel::Receiver<Keystroke> {
        self.keys.1.clone()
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
