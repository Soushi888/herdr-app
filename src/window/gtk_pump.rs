//! Runs GTK's main loop as its events arrive. `gpui-webview` looks for them every 16 ms, and one key typed in a page
//! takes several turns of that loop (the key in, the frame out, its acknowledgement), each waiting for the next look:
//! letters appeared 60 ms after the key where a browser takes 6. Here a thread sleeps on the file descriptors GLib
//! itself would sleep on, and wakes the app's thread the moment one is ready. The 16 ms look stays as the safety net.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use gpui::{App, Global};
use gtk::glib::{self, ffi, translate::ToGlibPtr as _};

/// One turn never holds the app's thread longer than this, however much a page has to say.
const TURN: Duration = Duration::from_millis(4);

struct Started;
impl Global for Started {}

/// What GLib wants to sleep on: its descriptors, and how long at most (-1: until one is ready).
struct Sleep {
    fds: Vec<libc::pollfd>,
    timeout: i32,
}

/// Starts the loop, once, after `gpui-webview` has initialized GTK.
pub fn start(cx: &mut App) {
    if cx.has_global::<Started>() || !gtk::is_initialized_main_thread() {
        return;
    }
    let (sleep_tx, sleep_rx) = mpsc::channel::<Sleep>();
    let (woken_tx, woken_rx) = async_channel::bounded::<()>(1);
    let sleeper = std::thread::Builder::new().name("gtk-events".into()).spawn(move || {
        while let Ok(mut sleep) = sleep_rx.recv() {
            wait(&mut sleep);
            if woken_tx.send_blocking(()).is_err() {
                return;
            }
        }
    });
    if let Err(error) = sleeper {
        tracing::warn!("webview: no thread for GTK's events, pages keep the slower loop: {error}");
        return;
    }
    cx.set_global(Started);
    cx.spawn(async move |_| {
        loop {
            let turn = Instant::now();
            while gtk::events_pending() && turn.elapsed() < TURN {
                gtk::main_iteration_do(false);
            }
            if sleep_tx.send(next_sleep()).is_err() || woken_rx.recv().await.is_err() {
                return;
            }
        }
    })
    .detach();
}

/// Asks GLib what it would sleep on now. On the app's thread, which owns the default context.
fn next_sleep() -> Sleep {
    let context = glib::MainContext::default();
    // Another owner is inside the loop already: look again soon.
    let Ok(_owned) = context.acquire() else { return Sleep { fds: Vec::new(), timeout: 16 } };
    let raw = context.to_glib_none().0;
    let (mut priority, mut timeout) = (0, -1);
    let mut fds: Vec<ffi::GPollFD> = Vec::new();
    // SAFETY: this thread owns the context (acquired above); `query` writes at most `fds.len()` entries and returns how many there are.
    unsafe {
        ffi::g_main_context_prepare(raw, &mut priority);
        loop {
            let count = ffi::g_main_context_query(raw, priority, &mut timeout, fds.as_mut_ptr(), fds.len() as i32);
            let count = usize::try_from(count).unwrap_or(0);
            if count <= fds.len() {
                fds.truncate(count);
                break;
            }
            fds.resize(count, ffi::GPollFD { fd: -1, events: 0, revents: 0 });
        }
    }
    Sleep { fds: fds.iter().map(|f| libc::pollfd { fd: f.fd, events: f.events as i16, revents: 0 }).collect(), timeout }
}

/// Sleeps until a descriptor is ready or the time is up. A descriptor closed meanwhile answers at once (POLLNVAL) and is
/// gone from the next `next_sleep`; one that keeps answering is slowed to a millisecond a turn instead of a spin.
fn wait(sleep: &mut Sleep) {
    // SAFETY: the pointer and length are those of a live, exclusively borrowed Vec.
    let ready = unsafe { libc::poll(sleep.fds.as_mut_ptr(), sleep.fds.len() as libc::nfds_t, sleep.timeout) };
    if ready < 0 || sleep.fds.iter().any(|f| f.revents & (libc::POLLNVAL | libc::POLLERR | libc::POLLHUP) != 0) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;

    #[test]
    fn a_ready_descriptor_ends_the_sleep_at_once_and_a_quiet_one_lasts_its_time() {
        let (mut near, far) = std::os::unix::net::UnixStream::pair().unwrap();
        let sleep = |timeout| Sleep { fds: vec![libc::pollfd { fd: far.as_raw_fd(), events: libc::POLLIN, revents: 0 }], timeout };
        let quiet = Instant::now();
        wait(&mut sleep(30));
        assert!(quiet.elapsed() >= Duration::from_millis(29));
        near.write_all(b"x").unwrap();
        let mut ready = sleep(5_000);
        let start = Instant::now();
        wait(&mut ready);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_ne!(ready.fds[0].revents & libc::POLLIN, 0);
    }

    #[test]
    fn a_closed_descriptor_does_not_spin() {
        let start = Instant::now();
        for _ in 0..5 {
            wait(&mut Sleep { fds: vec![libc::pollfd { fd: 1_000_000, events: libc::POLLIN, revents: 0 }], timeout: 5_000 });
        }
        assert!(start.elapsed() >= Duration::from_millis(5) && start.elapsed() < Duration::from_secs(1));
    }
}
