//! Which pages the webview pane may show.
//!
//! The first slice shows local pages only: a board or a design system served on this
//! computer, or a file under the person's home. Everything else is refused, both when the
//! pane is asked for (`webview.open`, `tab.new` and `pane.split` with the `webview` mod) and
//! again when the page tries to navigate away from where it started.

use std::fmt;
use std::path::Path;

use serde_json::Value;
use url::{Host, Url};

/// The shipped mod that marks a pane as a webview pane. Its `props.url` is the page.
pub const MOD: &str = "webview";

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Missing,
    Malformed,
    Scheme(String),
    Credentials,
    NotLoopback(String),
    FileOutsideHome,
    FileUnreadable,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "webview needs a url"),
            Self::Malformed => write!(f, "webview url is not a valid URL"),
            Self::Scheme(s) => write!(f, "webview shows http, https and file URLs, not {s:?}"),
            Self::Credentials => write!(f, "webview URLs carry no user name or password"),
            Self::NotLoopback(h) => write!(f, "webview shows local pages only (127.0.0.1, localhost, ::1 or a file under home), not {h:?}"),
            Self::FileOutsideHome => write!(f, "webview shows files under your home folder only"),
            Self::FileUnreadable => write!(f, "webview cannot read that file"),
        }
    }
}

/// Whether `raw` is a page the webview may show. `home` is the folder `file:` URLs must be inside.
pub fn check(raw: &str, home: &Path) -> Result<Url, Refusal> {
    let url = Url::parse(raw.trim()).map_err(|_| Refusal::Malformed)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Refusal::Credentials);
    }
    match url.scheme() {
        "http" | "https" => match url.host() {
            Some(Host::Domain(d)) if d == "localhost" => Ok(url),
            Some(Host::Ipv4(ip)) if ip.is_loopback() => Ok(url),
            Some(Host::Ipv6(ip)) if ip.is_loopback() => Ok(url),
            other => Err(Refusal::NotLoopback(other.map_or_else(String::new, |h| h.to_string()))),
        },
        "file" => {
            if !matches!(url.host(), None | Some(Host::Domain("localhost"))) {
                return Err(Refusal::NotLoopback(url.host_str().unwrap_or_default().to_owned()));
            }
            let path = url.to_file_path().map_err(|()| Refusal::Malformed)?;
            // The real path, so `..` and symbolic links cannot leave home.
            let real = path.canonicalize().map_err(|_| Refusal::FileUnreadable)?;
            let home = home.canonicalize().map_err(|_| Refusal::FileOutsideHome)?;
            if real.starts_with(&home) { Ok(url) } else { Err(Refusal::FileOutsideHome) }
        }
        other => Err(Refusal::Scheme(other.to_owned())),
    }
}

/// The page a `webview` mod instance asks for, from its `props.url`.
pub fn props_url(props: &Value, home: &Path) -> Result<Url, Refusal> {
    check(props.get("url").and_then(Value::as_str).ok_or(Refusal::Missing)?, home)
}

/// The same checks against the person's real home, for the app itself.
pub fn props_url_here(props: &Value) -> Result<Url, Refusal> {
    props_url(props, &crate::mods::home())
}

/// What a link or navigation inside a webview pane asks for, decided from where it points.
#[derive(Debug, PartialEq, Eq)]
pub enum Link {
    /// The page the pane already shows (a `#fragment` move, a reload), a `blob:` URL it made
    /// itself, or `about:blank`: the pane navigates in place.
    SamePage,
    /// Another local page (loopback, or a file under home): it opens in a new webview tab.
    OtherLocalPage(Url),
    /// An http or https page on another host: it goes to the system browser. Nothing else does.
    External(Url),
    /// Anything else (other schemes, credentials, files outside home): nothing happens.
    Refused,
}

/// Where a navigation from the page at `current` to `target` goes. Pure: it opens nothing.
pub fn classify(target: &str, current: &Url, home: &Path) -> Link {
    if let Some(origin) = target.strip_prefix("blob:") {
        return if check(origin, home).is_ok() { Link::SamePage } else { Link::Refused };
    }
    if target == "about:blank" {
        return Link::SamePage;
    }
    match check(target, home) {
        Ok(url) if without_fragment(&url) == without_fragment(current) => Link::SamePage,
        Ok(url) => Link::OtherLocalPage(url),
        // `check` refused the host: an http(s) page elsewhere is the system browser's.
        Err(Refusal::NotLoopback(_)) => match Url::parse(target.trim()) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => Link::External(url),
            _ => Link::Refused,
        },
        Err(_) => Link::Refused,
    }
}

/// The tab name of a page opened with none: its file name without `.html`, else its host and port.
pub fn page_name(url: &Url) -> String {
    let file = url.path_segments().and_then(|mut s| s.next_back()).unwrap_or_default();
    let stem = file.strip_suffix(".html").or_else(|| file.strip_suffix(".htm")).unwrap_or(file);
    if !stem.is_empty() && stem != "index" {
        return stem.replace("%20", " ");
    }
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_owned(),
        _ => "page".to_owned(),
    }
}

/// A key press as the page's window received it.
pub struct Pressed<'a> {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// The key's X name (`k`, `Page_Down`, `F2`), as if Caps Lock and Shift were up for a letter.
    pub name: &'a str,
    /// The character it types, when it types one.
    pub typed: Option<char>,
}

/// The app key a press in a page stands for, among the keys bound everywhere (`global` in
/// keys.json), or None when the key is the page's. A page is a window of its own, so while it holds
/// the keyboard the app never sees a key: without this, no shortcut works after a click in a page.
/// Plain typing is always the page's.
pub fn app_key(pressed: &Pressed<'_>, bound: impl IntoIterator<Item = String>) -> Option<gpui::Keystroke> {
    let function = pressed.name.strip_prefix('F').is_some_and(|n| n.parse::<u8>().is_ok());
    if !pressed.ctrl && !pressed.alt && !function {
        return None;
    }
    let named = match pressed.name {
        "ISO_Left_Tab" => "tab".to_owned(),
        "Return" | "KP_Enter" => "enter".to_owned(),
        name => name.replace('_', "").to_lowercase(),
    };
    let typed = pressed.typed.filter(|c| !c.is_control() && *c != ' ').map(|c| c.to_lowercase().to_string());
    bound.into_iter().filter_map(|keys| gpui::Keystroke::parse_with_os(&keys, gpui::OperatingSystem::Linux).ok()).find(|k| {
        let m = &k.modifiers;
        let same = m.control == pressed.ctrl && m.alt == pressed.alt && !m.platform;
        // A symbol typed with Shift (`ctrl-?`, `ctrl-+`) is bound with or without naming Shift.
        let symbol = typed.as_deref() == Some(k.key.as_str()) && (m.shift == pressed.shift || (!m.shift && !k.key.chars().all(char::is_alphanumeric)));
        same && (symbol || (typed.is_none() && k.key == named && m.shift == pressed.shift))
    })
}

/// The page zooms a browser steps through.
const ZOOMS: [f64; 13] = [0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];

/// The zoom one step in or out of `now`, or the page's own size for a step of 0.
pub fn zoomed(now: f64, step: i32) -> f64 {
    match step {
        0 => 1.0,
        1.. => ZOOMS.into_iter().find(|z| *z > now + 0.001).unwrap_or(3.0),
        _ => ZOOMS.into_iter().rev().find(|z| *z < now - 0.001).unwrap_or(0.5),
    }
}

/// Whether a press is a browser's page zoom, which the page's script takes even when the app binds the same keys for itself.
pub fn zoom_key(pressed: &Pressed<'_>) -> bool {
    pressed.ctrl && !pressed.alt && matches!(pressed.typed, Some('+' | '=' | '-' | '0'))
}

/// Runs in every page: what a browser does around it. A page that handles the wheel or the key itself keeps it.
pub const AROUND: &str = r#"(() => {
  if (window !== top) return;
  const zoom = (event, step) => { event.preventDefault(); window.ipc.postMessage('zoom ' + step); };
  let turned = 0;
  addEventListener('wheel', event => {
    if (!event.ctrlKey || event.defaultPrevented || !event.deltaY) return;
    event.preventDefault();
    turned = Math.sign(turned) === Math.sign(event.deltaY) ? turned + event.deltaY : event.deltaY;
    if (Math.abs(turned) >= 50) { zoom(event, turned < 0 ? 1 : -1); turned = 0; }
  }, { passive: false });
  addEventListener('keydown', event => {
    if (event.defaultPrevented || event.altKey || event.metaKey) return;
    if (event.key === 'F5' || (event.ctrlKey && event.key.toLowerCase() === 'r')) { event.preventDefault(); location.reload(); }
    else if (event.ctrlKey && (event.key === '+' || event.key === '=')) zoom(event, 1);
    else if (event.ctrlKey && event.key === '-') zoom(event, -1);
    else if (event.ctrlKey && event.key === '0') zoom(event, 0);
  });
})()"#;

/// The step a page's message asks the zoom to take.
pub fn zoom_asked(message: &str) -> Option<i32> {
    message.strip_prefix("zoom ")?.parse().ok().filter(|step| (-1..=1).contains(step))
}

/// Whether a webview pane with these props shows the page at `url`, whatever the anchor.
pub fn shows(props: &Value, url: &Url) -> bool {
    let shown = props.get("url").and_then(Value::as_str).and_then(|u| Url::parse(u).ok());
    shown.is_some_and(|shown| without_fragment(&shown) == without_fragment(url))
}

/// The script that takes a page already open to `url`'s anchor, or None when it has none. The page
/// is never loaded again for it: what the reader has open or half written stays.
pub fn anchor_script(url: &Url) -> Option<String> {
    let hash = serde_json::to_string(&format!("#{}", url.fragment()?)).ok()?;
    Some(format!("(h => {{ if (location.hash !== h) location.hash = h; else document.getElementById(decodeURIComponent(h.slice(1)))?.scrollIntoView() }})({hash})"))
}

fn without_fragment(url: &Url) -> Url {
    let mut url = url.clone();
    url.set_fragment(None);
    url
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn a_page_zooms_by_a_browser_s_steps() {
        assert_eq!([zoomed(1.0, 1), zoomed(1.1, -1), zoomed(1.75, 0), zoomed(3.0, 1), zoomed(0.5, -1)], [1.1, 1.0, 1.0, 3.0, 0.5]);
        assert_eq!(["zoom 1", "zoom -1", "zoom 7", "hello"].map(zoom_asked), [Some(1), Some(-1), None, None]);
        let press = |ctrl, alt, typed| Pressed { ctrl, alt, shift: false, name: "", typed: Some(typed) };
        assert!(zoom_key(&press(true, false, '+')) && !zoom_key(&press(true, true, '+')) && !zoom_key(&press(false, false, '0')) && !zoom_key(&press(true, false, 'k')));
    }

    fn home() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("herdr-webview-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("boards")).unwrap();
        std::fs::write(dir.join("boards/a.html"), "<p>a</p>").unwrap();
        dir
    }

    fn ok(raw: &str) -> bool {
        check(raw, &home()).is_ok()
    }

    #[test]
    fn a_page_gives_the_app_its_own_keys_and_keeps_the_rest() {
        let bound = || ["ctrl-shift-k", "ctrl-tab", "ctrl-shift-tab", "alt-left", "ctrl-pagedown", "ctrl-?", "ctrl-=", "alt-1", "f2", "ctrl-space", "alt-enter"].map(str::to_owned);
        let key = |mods: &str, name: &str, typed: Option<char>| {
            let p = Pressed { ctrl: mods.contains('c'), alt: mods.contains('a'), shift: mods.contains('s'), name, typed };
            app_key(&p, bound()).map(|k| k.unparse(gpui::OperatingSystem::Linux))
        };
        assert_eq!(key("cs", "k", Some('K')).as_deref(), Some("ctrl-shift-k"));
        assert_eq!(key("c", "Tab", Some('\t')).as_deref(), Some("ctrl-tab"));
        assert_eq!(key("cs", "ISO_Left_Tab", None).as_deref(), Some("ctrl-shift-tab"));
        assert_eq!(key("a", "Left", None).as_deref(), Some("alt-left"));
        assert_eq!(key("c", "Page_Down", None).as_deref(), Some("ctrl-pagedown"));
        assert_eq!(key("cs", "question", Some('?')).as_deref(), Some("ctrl-?"));
        assert_eq!(key("", "F2", None).as_deref(), Some("f2"));
        assert_eq!(key("c", "space", Some(' ')).as_deref(), Some("ctrl-space"));
        assert_eq!(key("a", "Return", Some('\r')).as_deref(), Some("alt-enter"));
        // The page's: its drawer, its send, copy, typing.
        for (mods, name, typed) in [("c", "k", Some('k')), ("c", "Return", Some('\r')), ("cs", "Return", Some('\r')), ("c", "c", Some('c')), ("", "k", Some('k')), ("s", "question", Some('?')), ("", "Tab", Some('\t'))] {
            assert_eq!(key(mods, name, typed), None, "{mods} {name}");
        }
    }

    #[test]
    fn an_anchor_is_followed_in_the_open_page_as_plain_text() {
        let script = |u: &str| anchor_script(&Url::parse(u).unwrap());
        assert_eq!(script("http://127.0.0.1:1/a.html"), None);
        assert!(script("http://127.0.0.1:1/a.html#q-K3").unwrap().ends_with("(\"#q-K3\")"));
        // A quote in an anchor cannot leave the string it is in.
        assert!(!script("http://127.0.0.1:1/a.html#\");alert(1);(\"").unwrap().contains("#\")"));
    }

    #[test]
    fn a_pane_shows_its_page_whatever_the_anchor() {
        let page = Url::parse("http://127.0.0.1:4401/a.html#x").unwrap();
        assert!(shows(&json!({ "url": "http://127.0.0.1:4401/a.html" }), &page));
        assert!(!shows(&json!({ "url": "http://127.0.0.1:4401/b.html" }), &page));
        assert!(!shows(&json!({}), &page));
    }

    #[test]
    fn a_page_with_no_name_is_named_after_its_file() {
        for (raw, name) in [
            ("http://127.0.0.1:4401/pm/un-board.html#q-K3", "un-board"),
            ("http://127.0.0.1:4401/un%20board.html", "un board"),
            ("http://127.0.0.1:4401/", "127.0.0.1:4401"),
            ("http://localhost/docs/index.html", "localhost"),
        ] {
            assert_eq!(page_name(&Url::parse(raw).unwrap()), name);
        }
    }

    #[test]
    fn loopback_pages_are_shown() {
        for raw in [
            "http://127.0.0.1:4401/board.html",
            "http://127.0.0.1/",
            "http://127.5.6.7:8080/x",
            "http://localhost:3000/",
            "http://LOCALHOST:3000/",
            "http://[::1]:5173/",
            "https://localhost/",
            "http://2130706433/",
        ] {
            assert!(ok(raw), "{raw} is local and must be shown");
        }
    }

    #[test]
    fn everything_that_is_not_loopback_is_refused() {
        for raw in [
            "https://example.com/",
            "http://evil.com/",
            "http://localhost.evil.com/",
            "http://127.0.0.1.evil.com/",
            "http://0.0.0.0:8080/",
            "http://192.168.1.10/",
            "http://10.0.0.1/",
            "http://[2001:db8::1]/",
            "http://localhost./",
            "http://127.0.0.1@evil.com/",
            "http://evil.com#@127.0.0.1/",
            "http://evil.com\\@127.0.0.1/",
            "https://herdr.dev/",
        ] {
            assert!(!ok(raw), "{raw} is not local and must be refused");
        }
    }

    #[test]
    fn credentials_and_other_schemes_are_refused() {
        assert_eq!(check("http://me:pw@127.0.0.1/", &home()), Err(Refusal::Credentials));
        assert_eq!(check("http://me@127.0.0.1/", &home()), Err(Refusal::Credentials));
        for raw in ["ftp://127.0.0.1/", "javascript:alert(1)", "data:text/html,<p>x</p>", "ws://127.0.0.1/", "about:blank", "", "not a url", "127.0.0.1:4401"] {
            assert!(!ok(raw), "{raw:?} must be refused");
        }
    }

    #[test]
    fn files_under_home_are_shown_and_nothing_else() {
        let home = home();
        let inside = Url::from_file_path(home.join("boards/a.html")).unwrap();
        assert!(check(inside.as_str(), &home).is_ok());
        let outside = Url::from_file_path("/etc/hostname").unwrap();
        assert_eq!(check(outside.as_str(), &home), Err(Refusal::FileOutsideHome));
        // `..` is resolved before the check.
        let sneaky = format!("file://{}/boards/../../../../etc/hostname", home.display());
        assert!(check(&sneaky, &home).is_err(), "{sneaky} leaves home");
        // A file on another host is not ours.
        assert!(check("file://example.com/etc/hostname", &home).is_err());
        // A missing file is refused, not guessed.
        let missing = Url::from_file_path(home.join("boards/missing.html")).unwrap();
        assert_eq!(check(missing.as_str(), &home), Err(Refusal::FileUnreadable));
    }

    #[test]
    fn a_symbolic_link_cannot_lead_out_of_home() {
        let home = home();
        let link = home.join("boards/link.html");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("/etc/hostname", &link).unwrap();
        let url = Url::from_file_path(&link).unwrap();
        assert_eq!(check(url.as_str(), &home), Err(Refusal::FileOutsideHome));
    }

    #[test]
    fn mod_props_carry_the_url() {
        let home = home();
        assert!(props_url(&json!({"url": "http://127.0.0.1:4401/x.html"}), &home).is_ok());
        assert_eq!(props_url(&json!({}), &home), Err(Refusal::Missing));
        assert_eq!(props_url(&Value::Null, &home), Err(Refusal::Missing));
        assert_eq!(props_url(&json!({"url": 4}), &home), Err(Refusal::Missing));
        assert!(props_url(&json!({"url": "https://example.com"}), &home).is_err());
    }

    fn current() -> Url {
        Url::parse("http://127.0.0.1:4401/board.html").unwrap()
    }

    fn classify_here(target: &str) -> Link {
        classify(target, &current(), &home())
    }

    fn url(raw: &str) -> Url {
        Url::parse(raw).unwrap()
    }

    #[test]
    fn the_page_itself_stays_in_place() {
        for target in [
            "http://127.0.0.1:4401/board.html",
            "http://127.0.0.1:4401/board.html#card-3",
            "http://127.0.0.1:4401/board.html#",
            "about:blank",
            "blob:http://127.0.0.1:4401/8a1b",
        ] {
            assert_eq!(classify_here(target), Link::SamePage, "{target}");
        }
        // A query string or another path is another page.
        assert_eq!(classify_here("http://127.0.0.1:4401/board.html?x=1"), Link::OtherLocalPage(url("http://127.0.0.1:4401/board.html?x=1")));
    }

    #[test]
    fn another_local_page_opens_in_a_new_tab() {
        for target in [
            "http://127.0.0.1:4401/other.html",
            "http://127.0.0.1:4401/other.html#card-3",
            "http://127.0.0.1:4402/board.html",
            "http://localhost:4401/board.html",
            "http://[::1]:4401/",
            "https://localhost/",
        ] {
            assert_eq!(classify_here(target), Link::OtherLocalPage(url(target)), "{target}");
        }
        let home = home();
        let file = Url::from_file_path(home.join("boards/a.html")).unwrap();
        assert_eq!(classify(file.as_str(), &current(), &home), Link::OtherLocalPage(file));
    }

    #[test]
    fn an_external_http_page_goes_to_the_system_browser() {
        for target in [
            "https://example.com/",
            "http://example.com/a?b=c#d",
            "https://herdr.dev/",
            "http://localhost.evil.com/",
            "http://127.0.0.1.evil.com/",
            "http://192.168.1.10/",
            "http://0.0.0.0:8080/",
            "http://[2001:db8::1]/",
            "HTTPS://EXAMPLE.COM/",
        ] {
            assert!(matches!(classify_here(target), Link::External(_)), "{target}");
        }
        assert_eq!(classify_here("https://example.com/"), Link::External(url("https://example.com/")));
    }

    #[test]
    fn only_http_and_https_ever_reach_the_system_browser() {
        for target in [
            "javascript:alert(1)",
            "data:text/html,<p>x</p>",
            "file:///etc/hostname",
            "file://example.com/etc/hostname",
            "ftp://example.com/",
            "mailto:me@example.com",
            "ssh://example.com/",
            "custom-scheme://x",
            "vbscript:x",
            "blob:https://example.com/8a1b",
            "blob:http://127.0.0.1.evil.com/8a1b",
            "-n",
            "--help",
            "",
            "not a url",
            "example.com",
        ] {
            assert_eq!(classify_here(target), Link::Refused, "{target:?}");
        }
    }

    #[test]
    fn a_link_with_credentials_is_refused_everywhere() {
        for target in ["http://me:pw@example.com/", "https://me@example.com/", "http://me:pw@127.0.0.1:4401/x"] {
            assert_eq!(classify_here(target), Link::Refused, "{target}");
        }
        // The host is example.com, whatever comes before the @.
        assert!(matches!(classify_here("http://127.0.0.1@evil.com/"), Link::Refused));
    }

    #[test]
    fn a_file_outside_home_is_refused_and_one_inside_is_local() {
        assert_eq!(classify_here("file:///etc/hostname"), Link::Refused);
        let sneaky = format!("file://{}/boards/../../../../etc/hostname", home().display());
        assert_eq!(classify_here(&sneaky), Link::Refused);
    }
}
