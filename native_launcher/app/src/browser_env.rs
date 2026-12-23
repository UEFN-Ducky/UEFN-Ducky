//! The Browser's WebView2 environment: which profile folder this run uses (InPrivate, or the
//! saved logins Windows Hello unlocks), the browser's own flags, and a control per pane.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::path::PathBuf;

use backend::api::account::vault;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler};
use windows::core::{Interface, HSTRING, PCWSTR};

use super::{fail, on_controller, with};

pub(super) const PRIVATE_FAILED: &str = "The Browser couldn't start a private session. Update WebView2 and try again.";
pub(super) const INIT_FAILED: &str = "WebView2 runtime failed to initialize";
const LOCKED_NOTE: &str = "Saved logins stayed locked";
const PROFILE_FOLDER: &str = "webview2_browser_private";
const CDP_ENV: &str = "UEFN_DUCKY_BROWSER_CDP";
/// WebRTC may use the public address only: a page can't read the PC's local network IPs.
const WEBRTC_ARG: &str = "--force-webrtc-ip-handling-policy=default_public_interface_only";

/// The folder this run's panes use: the saved-logins profile, or the InPrivate one.
pub(super) fn profile_dir() -> PathBuf {
    if with(|p| p.saved == Some(true)) {
        return vault::profile_dir("saved");
    }
    let dir = super::super::app_data().join(PROFILE_FOLDER);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// How this run keeps logins: (saved profile, note). `keep` asks `unlock` (Windows Hello:
/// "" or why it stayed locked); without it, logins an old Ducky left unlocked are deleted.
fn pick_profile(keep: bool, unlock: impl FnOnce() -> String, forget: impl FnOnce()) -> (bool, String) {
    if !keep {
        forget();
        return (false, String::new());
    }
    match unlock() {
        why if why.is_empty() => (true, String::new()),
        why => (false, format!("{LOCKED_NOTE} ({why}). This run keeps logins in memory only.")),
    }
}

/// Remote debugging for chrome-devtools-mcp, off by default (it makes Cloudflare loop).
pub(super) fn cdp_enabled() -> bool {
    std::env::var(CDP_ENV).is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// Decide (once a run) how logins are kept, then start the environment. Hello's prompt and
/// the vault's file work run on their own thread, never the UI thread.
pub(super) fn start_env() {
    let (keep, saved) = with(|p| (p.keep, p.saved));
    if saved.is_some() {
        return start_env_now();
    }
    let wake = super::super::wake_hwnd();
    let hwnd = super::super::window_of("main").map_or(0, |(h, _)| h.0 as isize);
    std::thread::spawn(move || {
        let (saved, note) = pick_profile(keep, || vault::unlock(hwnd), vault::forget_unlocked_logins);
        super::super::capture::on_ui_from(wake, move || {
            with(|p| {
                p.saved = Some(saved);
                p.note = note;
            });
            start_env_now();
        });
    });
}

fn start_env_now() {
    let options = CoreWebView2EnvironmentOptions::default();
    let mut args = WEBRTC_ARG.to_string();
    if cdp_enabled() {
        // port 0: the OS picks one; DevToolsActivePort is written under EBWebView.
        args.push_str(" --remote-debugging-port=0");
    }
    unsafe { options.set_additional_browser_arguments(args) };
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let done = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        |res: windows::core::Result<()>, env: Option<ICoreWebView2Environment>| {
            on_env(res.ok().and(env));
            Ok(())
        },
    ));
    let dir = HSTRING::from(profile_dir().as_os_str());
    if unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &dir, &options, &done) }.is_err() {
        on_env(None);
    }
}

fn on_env(env: Option<ICoreWebView2Environment>) {
    let waiting = with(|p| {
        p.env_starting = false;
        p.env = env.clone();
        std::mem::take(&mut p.waiting)
    });
    for id in waiting {
        match &env {
            Some(e) => create_controller(&id, e),
            None => {
                let gen = with(|p| p.get(&id).map(|x| x.gen));
                if let Some(gen) = gen {
                    fail(&id, gen, INIT_FAILED);
                }
            }
        }
    }
}

pub(super) fn create_controller(id: &str, env: &ICoreWebView2Environment) {
    let Some((host, gen)) = with(|p| p.get(id).filter(|x| x.controller.is_none()).map(|x| (x.host, x.gen))) else {
        return;
    };
    let saved = with(|p| p.saved == Some(true));
    let started = (|| unsafe {
        // InPrivate unless this run unlocked the saved profile: a pane that kept its logins
        // anywhere else would write them to disk unsealed.
        let env10 = env.cast::<ICoreWebView2Environment10>()?;
        let opts = env10.CreateCoreWebView2ControllerOptions()?;
        opts.SetIsInPrivateModeEnabled(!saved)?;
        let key = id.to_string();
        let done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
            move |res: windows::core::Result<()>, ctrl: Option<ICoreWebView2Controller>| {
                on_controller(&key, gen, res.ok().and(ctrl));
                Ok(())
            },
        ));
        env10.CreateCoreWebView2ControllerWithOptions(host, &opts, &done)
    })();
    if started.is_err() {
        fail(id, gen, PRIVATE_FAILED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_logins_only_after_hello_unlocks_them() {
        let mut forgot = false;
        assert_eq!(pick_profile(false, || panic!("never asks Hello"), || forgot = true), (false, String::new()));
        assert!(forgot, "memory mode deletes logins an old Ducky left unlocked");
        assert_eq!(pick_profile(true, String::new, || panic!("keeps the saved profile")), (true, String::new()));
        let (saved, note) = pick_profile(true, || "cancelled".into(), || panic!("keeps the saved profile"));
        assert!(!saved && note.starts_with(LOCKED_NOTE) && note.contains("cancelled"));
    }
}
