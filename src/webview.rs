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

/// Whether a page already shown may go to `target`: another local page, a `blob:` URL it made
/// itself, or `about:blank`.
pub fn may_navigate(target: &str, home: &Path) -> bool {
    match target.strip_prefix("blob:") {
        Some(origin) => check(origin, home).is_ok(),
        None => target == "about:blank" || check(target, home).is_ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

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

    #[test]
    fn a_page_only_navigates_to_local_pages() {
        let home = home();
        assert!(may_navigate("http://127.0.0.1:4401/other.html#card-3", &home));
        assert!(may_navigate("about:blank", &home));
        assert!(may_navigate("blob:http://127.0.0.1:4401/8a1b", &home));
        assert!(!may_navigate("blob:http://127.0.0.1.evil.com/8a1b", &home));
        assert!(!may_navigate("blob:https://example.com/8a1b", &home));
        assert!(!may_navigate("https://example.com/", &home));
        assert!(!may_navigate("http://localhost.evil.com/", &home));
        assert!(!may_navigate("javascript:alert(1)", &home));
    }
}
