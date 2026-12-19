//! Webview panes (Linux, X11 or XWayland): a pane whose mod is `webview` shows the page in its
//! `props.url` through WebKitGTK, in a child window of the app window, the way `gpui-webview`
//! hosts it. Only local pages open (`crate::webview`).
//!
//! The pane is an ordinary mod block, so tabs, splits, layouts and `pane.close` treat it like any
//! other. This module owns the native views: it makes one when such a pane is shown, hides it while
//! its tab is not shown, and drops it with its pane.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use gpui::{App, AppContext as _, Context, Entity, Window};
use gpui_webview::WebView;
use serde_json::Value;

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

#[derive(Default)]
pub struct Webviews {
    panes: HashMap<String, Pane>,
}

fn theme() -> wry::Theme {
    if crate::settings::get().dark { wry::Theme::Dark } else { wry::Theme::Light }
}

fn open(props: &Value, window: &mut Window, cx: &mut App) -> Pane {
    let home: PathBuf = crate::mods::home();
    let url = match crate::webview::props_url(props, &home) {
        Ok(url) => url,
        Err(refusal) => return Pane::Refused { props: props.clone(), why: refusal.to_string() },
    };
    let builder = wry::WebViewBuilder::new()
        .with_url(url.as_str())
        // A page that started local stays local: links out are refused, not opened.
        .with_navigation_handler(move |to| {
            let ok = crate::webview::may_navigate(&to, &home);
            if !ok {
                tracing::info!("webview: refused navigation to {to}");
            }
            ok
        })
        .with_new_window_req_handler(|to, _| {
            tracing::info!("webview: refused new window for {to}");
            wry::NewWindowResponse::Deny
        });
    match WebView::build(builder, window, cx) {
        Ok(view) => {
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
                    let pane = open(props, window, cx);
                    self.panes.insert(slot.clone(), pane);
                }
            }
        }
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
