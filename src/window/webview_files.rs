//! Files on their way in and out of a webview page, where WebKitGTK stops short of a browser: an image or a file on the
//! clipboard reaches no paste event, a file dropped on the page goes to the app's window, and a download goes nowhere.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use base64::Engine as _;
use gtk::gdk::{Atom, SELECTION_CLIPBOARD};
use gtk::glib::object::ObjectExt as _;
use serde_json::json;
use url::Url;
use webkit2gtk::WebViewExt as _;

/// What one paste or drop may carry: a page takes it as a script, so it is held in memory several times over.
const MOST: u64 = 32 * 1024 * 1024;

/// What the clipboard holds that a page's own paste would miss.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Held {
    /// Text, or nothing: WebKitGTK pastes it.
    #[default]
    Other,
    Image,
    Files,
}

/// Reads the kind from the clipboard's targets. Copied text that also offers a picture of itself (a spreadsheet) is text.
pub fn held<'a>(targets: impl Iterator<Item = &'a str>) -> Held {
    let targets: Vec<&str> = targets.collect();
    let has = |names: &[&str]| targets.iter().any(|t| names.contains(t));
    if has(&["text/uri-list"]) && has(&["x-special/gnome-copied-files", "application/x-kde-cutselection", "x-special/nautilus-clipboard", "x-special/mate-copied-files"]) {
        Held::Files
    } else if has(&["image/png"]) && !has(&["UTF8_STRING", "text/plain", "text/plain;charset=utf-8", "STRING"]) {
        Held::Image
    } else {
        Held::Other
    }
}

/// The clipboard's kind, kept up to date, so a key press knows it without asking.
#[derive(Clone, Default)]
pub struct Clipboard(Rc<Cell<Held>>);

impl Clipboard {
    /// Starts following the clipboard. GTK must be initialized.
    pub fn follow() -> Self {
        let this = Self::default();
        let clipboard = gtk::Clipboard::get(&SELECTION_CLIPBOARD);
        let (kind, turn) = (this.0.clone(), Rc::new(Cell::new(0u64)));
        let read = move |clipboard: &gtk::Clipboard| {
            let (kind, turn) = (kind.clone(), turn.clone());
            // Until its owner answers, what was held before says nothing of what is held now.
            kind.set(Held::Other);
            turn.set(turn.get() + 1);
            let mine = turn.get();
            clipboard.request_contents(&Atom::intern("TARGETS"), move |_, selection| {
                let names: Vec<String> = selection.targets().unwrap_or_default().iter().map(|t| t.name().to_string()).collect();
                if turn.get() == mine {
                    kind.set(held(names.iter().map(String::as_str)));
                }
            });
        };
        read(&clipboard);
        clipboard.connect_local("owner-change", false, move |values| {
            if let Some(Ok(clipboard)) = values.first().map(|v| v.get::<gtk::Clipboard>()) {
                read(&clipboard);
            }
            None
        });
        this
    }

    /// Pastes an image or files into `page`. False when the page's own paste does it.
    pub fn paste(&self, page: &webkit2gtk::WebView) -> bool {
        let target = match self.0.get() {
            Held::Other => return false,
            Held::Image => "image/png",
            Held::Files => "text/uri-list",
        };
        let (page, image) = (page.downgrade(), self.0.get() == Held::Image);
        gtk::Clipboard::get(&SELECTION_CLIPBOARD).request_contents(&Atom::intern(target), move |_, selection| {
            let (Some(page), data) = (page.upgrade(), selection.data()) else { return };
            let files = match image {
                // What was copied changed since: the page's own paste takes what is there now.
                _ if data.is_empty() => return page.execute_editing_command("Paste"),
                true if data.len() as u64 > MOST => return tracing::warn!("webview: the image copied is too large for the page"),
                true => vec![Handed { name: "image.png".into(), bytes: data }],
                false => read(&listed(&String::from_utf8_lossy(&data))),
            };
            give(&page, Gesture::Paste, &files);
        });
        true
    }
}

/// The files of a `text/uri-list`.
fn listed(list: &str) -> Vec<PathBuf> {
    list.lines().filter(|l| !l.starts_with('#')).filter_map(|l| Url::parse(l.trim()).ok()).filter(|u| u.scheme() == "file").filter_map(|u| u.to_file_path().ok()).collect()
}

pub struct Handed {
    name: String,
    bytes: Vec<u8>,
}

/// Reads the plain files among `paths`, in order, up to `MOST` in all. A folder, or one file too many, is left out and logged.
pub fn read(paths: &[PathBuf]) -> Vec<Handed> {
    let mut left = MOST;
    let mut files = Vec::new();
    for path in paths {
        let Some(size) = std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file).map(|m| m.len()) else {
            tracing::info!("webview: {} is not a file, not given to the page", path.display());
            continue;
        };
        if size > left {
            tracing::warn!("webview: {} is too large for the page ({size} bytes)", path.display());
            continue;
        }
        match std::fs::read(path) {
            Ok(bytes) => {
                left = left.saturating_sub(bytes.len() as u64);
                files.push(Handed { name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), bytes });
            }
            Err(error) => tracing::warn!("webview: cannot read {}: {error}", path.display()),
        }
    }
    files
}

pub enum Gesture {
    /// Where the page has its caret.
    Paste,
    /// At a point of the pane, as a share of its width and height: the page may be zoomed.
    Drop(f32, f32),
}

/// Gives the page the files as the event a browser would have sent.
pub fn give(page: &webkit2gtk::WebView, gesture: Gesture, files: &[Handed]) {
    if !files.is_empty() {
        page.evaluate_javascript(&script(&gesture, files), None, None, gtk::gio::Cancellable::NONE, |result| {
            if let Err(error) = result {
                tracing::warn!("webview: the page did not take the files: {error}");
            }
        });
    }
}

fn script(gesture: &Gesture, files: &[Handed]) -> String {
    let files: Vec<_> = files.iter().map(|f| json!([f.name, mime(&f.name), base64::engine::general_purpose::STANDARD.encode(&f.bytes)])).collect();
    let (files, at) = (json!(files), match gesture {
        Gesture::Paste => json!(null),
        Gesture::Drop(x, y) => json!([x, y]),
    });
    format!(
        "((files, at) => {{
  const data = new DataTransfer();
  for (const [name, type, b64] of files) data.items.add(new File([Uint8Array.from(atob(b64), c => c.charCodeAt(0))], name, {{ type }}));
  const init = {{ bubbles: true, cancelable: true, composed: true }};
  // Into shadow roots, and frames of the same origin: another origin's cannot be reached.
  const inner = e => {{ try {{ return e?.shadowRoot || e?.contentDocument }} catch {{ return null }} }};
  if (!at) {{
    let to = document.activeElement;
    for (let root = inner(to); root?.activeElement; root = inner(to)) to = root.activeElement;
    return void (to || document.body).dispatchEvent(new ClipboardEvent('paste', {{ ...init, clipboardData: data }}));
  }}
  let clientX = at[0] * innerWidth, clientY = at[1] * innerHeight, to = document.elementFromPoint(clientX, clientY) || document.body;
  for (let root = inner(to); root; root = inner(to)) {{
    if (root === to.contentDocument) {{ const box = to.getBoundingClientRect(); clientX -= box.left; clientY -= box.top; }}
    const next = root.elementFromPoint(clientX, clientY);
    if (!next || next === to) break;
    to = next;
  }}
  for (const type of ['dragenter', 'dragover', 'drop']) to.dispatchEvent(new DragEvent(type, {{ ...init, clientX, clientY, dataTransfer: data }}));
}})({files}, {at})"
    )
}

/// The type a page tells files apart by. An unknown one is empty, as in a browser.
fn mime(name: &str) -> &'static str {
    match Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "md" => "text/markdown",
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "zip" => "application/zip",
        _ => "",
    }
}

/// Where a download proposed at `path` goes: the downloads folder, or home on a machine that names none. Only the last part
/// of the page's name for it counts, so it cannot leave the folder.
pub fn download_to(path: &Path, home: &Path) -> PathBuf {
    let folder = gtk::glib::user_special_dir(gtk::glib::UserDirectory::Downloads).unwrap_or_else(|| home.to_path_buf());
    let name = path.file_name().unwrap_or("download".as_ref());
    free(&folder.join(name))
}

/// A free name beside what is already there: `chart.png`, then `chart (1).png`.
fn free(wanted: &Path) -> PathBuf {
    let stem = wanted.file_stem().unwrap_or_default().to_string_lossy();
    let ext = wanted.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut names = std::iter::once(wanted.to_path_buf()).chain((1..).map(|n| wanted.with_file_name(format!("{stem} ({n}){ext}"))));
    names.find(|p| !p.exists()).unwrap_or_else(|| wanted.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copied_image_and_copied_files_are_ours_and_text_stays_the_page_s() {
        assert_eq!(held(["TARGETS", "image/png"].into_iter()), Held::Image);
        assert_eq!(held(["image/png", "UTF8_STRING"].into_iter()), Held::Other);
        assert_eq!(held(["text/uri-list", "x-special/gnome-copied-files", "UTF8_STRING"].into_iter()), Held::Files);
        // A link dragged or copied from a browser is a list of addresses too, and pastes as text.
        assert_eq!(held(["text/uri-list", "UTF8_STRING"].into_iter()), Held::Other);
        assert_eq!(held(std::iter::empty()), Held::Other);
    }

    #[test]
    fn a_list_of_addresses_gives_its_local_files() {
        assert_eq!(listed("# copied\r\nfile:///tmp/a%20b.png\r\nhttps://example.org/c.png\r\n"), [PathBuf::from("/tmp/a b.png")]);
    }

    #[test]
    fn a_folder_or_a_missing_file_is_left_out() {
        let dir = std::env::temp_dir().join(format!("herdr-webview-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let kept = dir.join("note.txt");
        std::fs::write(&kept, "x").unwrap();
        let read = read(&[dir.clone(), dir.join("gone"), kept]);
        assert_eq!(read.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["note.txt"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_name_cannot_end_the_script() {
        let evil = Handed { name: "a\"]]);alert(1).png".into(), bytes: b"x".to_vec() };
        let script = script(&Gesture::Drop(0.5, 0.25), &[evil]);
        assert!(script.ends_with(r#"([["a\"]]);alert(1).png","image/png","eA=="]], [0.5,0.25])"#), "{script}");
    }

    #[test]
    fn a_download_cannot_name_another_folder() {
        let home = std::env::temp_dir();
        for name in ["../../.config/autostart/x.desktop", "/etc/x.desktop"] {
            assert_eq!(download_to(Path::new(name), &home).parent(), download_to(Path::new("y"), &home).parent());
        }
    }

    #[test]
    fn a_download_never_takes_the_name_of_a_file() {
        let dir = std::env::temp_dir().join(format!("herdr-webview-free-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wanted = dir.join("chart.png");
        assert_eq!(free(&wanted), wanted);
        std::fs::write(&wanted, "").unwrap();
        assert_eq!(free(&wanted), dir.join("chart (1).png"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
