//! What a browser does around a page: zoom, reload, find, and saving files. The script (`crate::webview::AROUND`) runs in a
//! world of its own, whose functions the page cannot reach, and its messages come on a channel of ours: wry's reads the
//! page's address as an `http::Uri` and aborts the app on a `file:` one.

use std::cell::Cell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::gio::Cancellable;
use gtk::glib::object::ObjectExt as _;
use webkit2gtk::{
    DownloadExt as _, UserContentInjectedFrames, UserContentManagerExt as _, UserScript, UserScriptInjectionTime, WebContextExt as _, WebView,
    WebViewExt as _,
};

use crate::webview::{AROUND, Asked, asked};

const WORLD: &str = "herdr";
/// More files than this in `SPELL` is a page gone wrong, not a person saving.
const MOST_SAVED: usize = 10;
const SPELL: Duration = Duration::from_secs(10);

/// Listens to our script in `page`. `reloading` runs before a reload.
pub fn listen(page: &WebView, zooms: async_channel::Sender<i32>, reloading: impl Fn() + 'static, in_frame: Rc<Cell<Option<Instant>>>) {
    let Some(manager) = page.user_content_manager() else { return };
    manager.register_script_message_handler_in_world(WORLD, WORLD);
    manager.add_script(&UserScript::for_world(AROUND, UserContentInjectedFrames::AllFrames, UserScriptInjectionTime::Start, WORLD, &[], &[]));
    let page = page.downgrade();
    manager.connect_script_message_received(Some(WORLD), move |_, message| {
        let (Some(page), Some(message)) = (page.upgrade(), message.js_value()) else { return };
        match asked(&message.to_string()) {
            Some(Asked::Zoom(step)) => drop(zooms.try_send(step)),
            Some(Asked::Reload) => {
                reloading();
                page.reload();
            }
            Some(Asked::Save(url)) => drop(page.download_uri(url)),
            Some(Asked::InFrame) => in_frame.set(Some(Instant::now())),
            Some(Asked::Find) => page.evaluate_javascript("herdrFind()", Some(WORLD), None, Cancellable::NONE, |_| {}),
            None => {}
        }
    });
}

/// Where a download goes, for wry's handler: it always answers WebKit first, with the folder the app was started in when the
/// machine names no downloads folder. False past `MOST_SAVED`, and `refused` says so to `report_downloads`.
pub fn place(home: PathBuf, refused: Rc<Cell<bool>>) -> impl FnMut(String, &mut PathBuf) -> bool {
    let mut recent = VecDeque::new();
    move |_, path| {
        *path = super::webview_files::download_to(path, &home);
        let kept = in_time(&mut recent, Instant::now());
        if !kept {
            refused.set(true);
            tracing::warn!("webview: too many downloads at once, {} is not saved", path.display());
        }
        kept
    }
}

/// Tells `saved` where each download of the page went, or None for one that failed. Not through wry's handler, which calls
/// every download failed once one has.
pub fn report_downloads(page: &WebView, saved: async_channel::Sender<Option<PathBuf>>, refused: Rc<Cell<bool>>) {
    let Some(context) = page.web_context() else { return };
    context.connect_download_started(move |_, download| {
        let (failed, quiet, saved) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)), saved.clone());
        let (failure, hush, refused) = (failed.clone(), quiet.clone(), refused.clone());
        download.connect_failed(move |_, error| {
            tracing::warn!("webview: a download was not saved: {error}");
            failure.set(true);
            hush.set(refused.take());
        });
        download.connect_finished(move |download| {
            if quiet.get() {
                return;
            }
            let _ = saved.try_send(download.destination().map(PathBuf::from).filter(|_| !failed.get()));
        });
    });
}

/// Whether one more file may be saved now.
fn in_time(recent: &mut VecDeque<Instant>, now: Instant) -> bool {
    recent.retain(|at| now.duration_since(*at) < SPELL);
    recent.push_back(now);
    recent.len() <= MOST_SAVED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_cannot_fill_the_downloads_folder() {
        let (start, mut recent) = (Instant::now(), VecDeque::new());
        assert!((0..MOST_SAVED).all(|_| in_time(&mut recent, start)));
        assert!(!in_time(&mut recent, start));
        assert!(in_time(&mut recent, start + SPELL));
    }
}
