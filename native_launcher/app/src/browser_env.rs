//! The Browser's WebView2 environment: the signed-in account's profile folder, the browser's
//! own flags, and a control per pane, saved or InPrivate.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::path::{Path, PathBuf};
use std::time::Duration;

use backend::store::account::LOCAL;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler};
use windows::core::{Interface, HSTRING, PCWSTR};

use super::{fail, on_controller, with};

pub(super) const SESSION_FAILED: &str = "The Browser couldn't start this page's session. Update WebView2 and try again.";
pub(super) const INIT_FAILED: &str = "WebView2 runtime failed to initialize";
/// Not the older `webview2_browser`: a Ducky up to 1.2.551 (still open during an update, or after
/// a step back) deletes the cookies in there whenever it runs with logins off, its default.
const PROFILE_FOLDER: &str = "browser_logins";
const CDP_ENV: &str = "UEFN_DUCKY_BROWSER_CDP";
/// WebRTC may use the public address only: a page can't read the PC's local network IPs. And a
/// website that calls a program on this PC or its network has to ask, as in Chrome: WebView2
/// leaves that check off by itself. `browser_guard.rs` answers no.
const FLAGS: &str = "--force-webrtc-ip-handling-policy=default_public_interface_only --enable-features=msWebViewAllowLocalNetworkAccessChecks";

/// A folder per Ducky account ([`LOCAL`] while nobody is signed in).
fn profiles() -> PathBuf {
    super::super::app_data().join(PROFILE_FOLDER)
}

/// The signed-in account's logins, site data and cache. None until the backend said who it is.
pub(super) fn profile_dir() -> Option<PathBuf> {
    with(|p| p.account.clone()).map(|account| profiles().join(account))
}

/// The first account to open the Browser on this PC takes over what was signed in to before
/// that. Waits a moment for a browser that still closes on those files.
fn take_over_signed_out(profiles: &Path, account: &str) {
    let from = profiles.join(LOCAL);
    let others = std::fs::read_dir(profiles).into_iter().flatten().flatten().any(|e| e.file_name() != LOCAL);
    if account == LOCAL || others || !from.is_dir() {
        return;
    }
    for _ in 0..40 {
        if std::fs::rename(&from, profiles.join(account)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Remote debugging for chrome-devtools-mcp, off by default (it makes Cloudflare loop).
pub(super) fn cdp_enabled() -> bool {
    std::env::var(CDP_ENV).is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

pub(super) fn start_env() {
    let Some(account) = with(|p| p.account.clone()) else {
        return with(|p| p.env_starting = false); // `account_is` starts it
    };
    let (root, wake) = (profiles(), super::super::wake_hwnd());
    std::thread::spawn(move || {
        take_over_signed_out(&root, &account);
        super::super::capture::on_ui_from(wake, move || open_env(account));
    });
}

fn open_env(account: String) {
    let dir = profiles().join(&account);
    let _ = std::fs::create_dir_all(&dir);
    let options = CoreWebView2EnvironmentOptions::default();
    let mut args = FLAGS.to_string();
    if cdp_enabled() {
        // port 0: the OS picks one; DevToolsActivePort is written under EBWebView.
        args.push_str(" --remote-debugging-port=0");
    }
    #[cfg(test)]
    args.push_str(&super::live::more_args());
    unsafe { options.set_additional_browser_arguments(args) };
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let who = account.clone();
    let done = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |res: windows::core::Result<()>, env: Option<ICoreWebView2Environment>| {
            on_env(&who, res.ok().and(env));
            Ok(())
        },
    ));
    if unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &HSTRING::from(dir.as_os_str()), &options, &done) }.is_err() {
        on_env(&account, None);
    }
}

fn on_env(account: &str, env: Option<ICoreWebView2Environment>) {
    if with(|p| p.account.as_deref() != Some(account)) {
        return start_env(); // someone else signed in meanwhile: their folder
    }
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
    let Some((host, gen, private)) = with(|p| p.get(id).filter(|x| x.controller.is_none()).map(|x| (x.host, x.gen, x.private))) else {
        return;
    };
    let started = (|| unsafe {
        let env10 = env.cast::<ICoreWebView2Environment10>()?;
        let opts = env10.CreateCoreWebView2ControllerOptions()?;
        opts.SetIsInPrivateModeEnabled(private)?;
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
        fail(id, gen, SESSION_FAILED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_account_takes_over_the_signed_out_logins() {
        let root = std::env::temp_dir().join(format!("ducky-logins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let has = |account: &str| root.join(account).join("cookies").is_file();
        take_over_signed_out(&root, "a_1"); // nothing there yet
        std::fs::create_dir_all(root.join(LOCAL)).unwrap();
        std::fs::write(root.join(LOCAL).join("cookies"), "x").unwrap();
        take_over_signed_out(&root, LOCAL);
        assert!(has(LOCAL));
        take_over_signed_out(&root, "a_1");
        assert!(has("a_1") && !root.join(LOCAL).exists());
        // Signed out again, then a friend signs in on this PC: what is there stays there.
        std::fs::create_dir_all(root.join(LOCAL)).unwrap();
        std::fs::write(root.join(LOCAL).join("cookies"), "x").unwrap();
        take_over_signed_out(&root, "a_2");
        assert!(has(LOCAL) && !root.join("a_2").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
