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

use gpui::{App, AppContext as _, Context, Entity, Window};
use gpui_webview::WebView;
use serde_json::Value;
use url::Url;

use crate::webview::{Link, classify};

enum Pane {
    Shown { props: Value, view: Entity<WebView> },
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
    /// Local pages the panes' links ask to open in a new tab. The webview callbacks run outside
    /// the window, so they queue the address here and the window opens the tab.
    tabs: (async_channel::Sender<String>, async_channel::Receiver<String>),
}

impl Default for Webviews {
    fn default() -> Self {
        Self { panes: HashMap::new(), tabs: async_channel::unbounded() }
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

fn open(props: &Value, tabs: &async_channel::Sender<String>, window: &mut Window, cx: &mut App) -> Pane {
    let home: PathBuf = crate::mods::home();
    let url = match crate::webview::props_url(props, &home) {
        Ok(url) => url,
        Err(refusal) => return Pane::Refused { props: props.clone(), why: refusal.to_string() },
    };
    let (nav_current, nav_home, nav_tabs) = (url.clone(), home.clone(), tabs.clone());
    let (window_current, window_tabs) = (url.clone(), tabs.clone());
    let builder = wry::WebViewBuilder::new()
        .with_url(url.as_str())
        // A page never gets a window of its own: the link goes where `route` sends it.
        .with_new_window_req_handler(move |to, _| {
            route(&to, &window_current, &home, &window_tabs);
            wry::NewWindowResponse::Deny
        });
    match WebView::build(builder, window, cx) {
        Ok(view) => {
            guard_navigations(&view, nav_current, nav_home, nav_tabs);
            let _ = view.set_theme(theme());
            Pane::Shown { props: props.clone(), view: cx.new(|_| view) }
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
        let shown: HashSet<&str> = wanted.iter().map(|(slot, _)| slot.as_str()).collect();
        for (slot, pane) in &self.panes {
            if let Pane::Shown { view, .. } = pane
                && !shown.contains(slot.as_str())
                && view.read(cx).visible()
            {
                let _ = view.read(cx).set_visible(false);
            }
        }
        for (slot, props) in wanted {
            match self.panes.get(slot) {
                // Same page: only bring it back if its tab was away.
                Some(pane) if pane.props() == props => {
                    if let Pane::Shown { view, .. } = pane
                        && !view.read(cx).visible()
                    {
                        let _ = view.read(cx).set_visible(true);
                    }
                }
                // Its props changed: a new pane in its place (the old view goes with the old entry).
                _ => {
                    let pane = open(props, &self.tabs.0, window, cx);
                    self.panes.insert(slot.clone(), pane);
                }
            }
        }
    }

    /// The local pages the panes' links ask to open, one address per click.
    pub fn tab_requests(&self) -> async_channel::Receiver<String> {
        self.tabs.1.clone()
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
