//! The Browser starts before it is clicked: while the pointer rests on its button, the browser
//! and one hidden, empty control are made in the main window, and the first saved page there
//! takes them. Starting the browser alone took about 400 ms before a page could load.
//!
//! A child of `browser_pane.rs`, on the window's thread.

use std::cell::RefCell;
use std::time::Duration;

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Controller, ICoreWebView2Environment};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;

use super::environment::{cdp_enabled, make_controller, start_env};
use super::{make_host, with};

/// A warm control nobody took is closed after this: it holds a browser's memory.
pub(super) const UNUSED: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 60 });
/// Below this much free memory a browser nobody asked for yet is a burden.
const MIN_FREE_MB: u64 = 2048;

#[derive(Default)]
struct Warm {
    /// Bumped at each start and each end, so a late callback of an old one changes nothing.
    gen: u64,
    /// Warming or warm.
    on: bool,
    parent: Option<HWND>,
    host: Option<HWND>,
    ctrl: Option<ICoreWebView2Controller>,
    #[cfg(test)]
    taken: u32,
}

thread_local! {
    static WARM: RefCell<Warm> = RefCell::default();
}

fn state<R>(f: impl FnOnce(&mut Warm) -> R) -> R {
    WARM.with(|w| f(&mut w.borrow_mut()))
}

/// Is a browser worth starting now? `open`: pages are open (the browser is warm already).
fn should_warm(open: bool, account: bool, locked: bool, remote: bool, free_mb: u64) -> bool {
    !open && account && !locked && !remote && free_mb >= MIN_FREE_MB
}

/// The `warm` command: start the browser and a hidden control now. Answers at once; `warm` is
/// true while the browser is, or soon will be, ready for a page.
pub(super) fn warm() -> Value {
    let open = with(|p| !p.list.is_empty());
    if open || state(|w| w.on) {
        return json!({"ok": true, "warm": true});
    }
    let account = with(|p| p.account.is_some());
    if !should_warm(open, account, super::lock::locked(), cdp_enabled(), free_mb()) {
        return json!({"ok": true, "warm": false});
    }
    let Some((parent, _)) = super::super::window_of("main") else {
        return json!({"ok": true, "warm": false});
    };
    let gen = state(|w| {
        w.gen += 1;
        w.on = true;
        w.parent = Some(parent);
        w.gen
    });
    let wake = super::super::wake_hwnd();
    std::thread::spawn(move || {
        std::thread::sleep(UNUSED);
        super::super::capture::on_ui_from(wake, move || expire(gen));
    });
    match with(|p| p.env.clone()) {
        Some(env) => make(&env),
        None if !with(|p| std::mem::replace(&mut p.env_starting, true)) => start_env(),
        None => {} // starting already: `env_is` comes
    }
    json!({"ok": true, "warm": true})
}

/// The environment is there (or could not start): make the warm control, unless a page
/// waited for it too and so needs none.
pub(super) fn env_is(env: Option<ICoreWebView2Environment>) {
    if !state(|w| w.on && w.host.is_none()) {
        return;
    }
    match env {
        Some(env) if with(|p| p.list.is_empty()) => make(&env),
        _ => drop_it(),
    }
}

fn make(env: &ICoreWebView2Environment) {
    let Some(parent) = state(|w| w.parent) else { return drop_it() };
    let Some(host) = make_host(parent) else { return drop_it() };
    let gen = state(|w| {
        w.host = Some(host);
        w.gen
    });
    if make_controller(env, host, false, "", move |ctrl| made(gen, ctrl)).is_err() {
        drop_it();
    }
}

fn made(gen: u64, ctrl: Option<ICoreWebView2Controller>) {
    let Some(ctrl) = ctrl else {
        if state(|w| w.gen == gen) {
            drop_it();
        }
        return;
    };
    // Ended meanwhile, or a page opened while it started and made a control of its own.
    if !state(|w| w.gen == gen && w.on) || with(|p| !p.list.is_empty()) {
        unsafe {
            let _ = ctrl.Close();
        }
        if state(|w| w.gen == gen) {
            drop_it();
        }
        return;
    }
    unsafe {
        let _ = ctrl.SetIsVisible(false);
    }
    state(|w| w.ctrl = Some(ctrl));
}

/// The warm control and its host window, for the first page of the main profile that opens in `parent`.
/// None: none is ready there; the page makes its own.
pub(super) fn take(parent: HWND) -> Option<(HWND, ICoreWebView2Controller)> {
    state(|w| {
        if !w.on || w.parent != Some(parent) || w.ctrl.is_none() {
            return None;
        }
        let taken = (w.host.take()?, w.ctrl.take()?);
        w.gen += 1;
        w.on = false;
        w.parent = None;
        #[cfg(test)]
        {
            w.taken += 1;
        }
        Some(taken)
    })
}

/// Close the warm control, if any: the account changed, Ducky closes, or nobody took it.
pub(super) fn drop_it() {
    let (host, ctrl) = state(|w| {
        w.gen += 1;
        w.on = false;
        w.parent = None;
        (w.host.take(), w.ctrl.take())
    });
    unsafe {
        if let Some(c) = ctrl {
            let _ = c.Close();
        }
        if let Some(h) = host {
            let _ = DestroyWindow(h);
        }
    }
}

/// Nobody took it: it goes, and the browser with it when no page uses it.
fn expire(gen: u64) {
    if !state(|w| w.gen == gen && w.on) {
        return;
    }
    drop_it();
    with(|p| {
        if p.list.is_empty() && !p.env_starting {
            p.env = None;
        }
    });
}

#[cfg(test)]
pub(super) fn ready() -> bool {
    state(|w| w.on && w.ctrl.is_some())
}

#[cfg(test)]
pub(super) fn taken() -> u32 {
    state(|w| w.taken)
}

/// `MEMORYSTATUSEX`: the app's `windows` crate leaves out `Win32_System_SystemInformation`.
#[repr(C)]
#[derive(Default)]
struct MemoryStatus {
    length: u32,
    load: u32,
    total_phys: u64,
    avail_phys: u64,
    total_page_file: u64,
    avail_page_file: u64,
    total_virtual: u64,
    avail_virtual: u64,
    avail_extended_virtual: u64,
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalMemoryStatusEx(buffer: *mut MemoryStatus) -> i32;
}

/// Free memory in MB; 0 when Windows doesn't say (then nothing is warmed).
fn free_mb() -> u64 {
    let mut status = MemoryStatus { length: std::mem::size_of::<MemoryStatus>() as u32, ..Default::default() };
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return 0;
    }
    status.avail_phys / (1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_warms_only_a_browser_that_is_cold_and_wanted() {
        assert!(should_warm(false, true, false, false, 4096));
        assert!(!should_warm(true, true, false, false, 4096), "pages are open: warm already");
        assert!(!should_warm(false, false, false, false, 4096), "no account: no folder yet");
        assert!(!should_warm(false, true, true, false, 4096), "the logins are locked");
        assert!(!should_warm(false, true, false, true, 4096), "remote debugging is on");
        assert!(!should_warm(false, true, false, false, 2047), "too little memory free");
        assert!(should_warm(false, true, false, false, MIN_FREE_MB));
    }

    #[test]
    fn windows_says_how_much_memory_is_free() {
        assert!(free_mb() > 0);
    }

    #[test]
    fn nothing_warm_gives_nothing_to_take() {
        assert!(take(HWND::default()).is_none());
        drop_it(); // nothing to close
        assert!(!ready());
    }
}
