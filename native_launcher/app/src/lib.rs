//! Ducky-Launcher: shows Ducky's window fast; all of Ducky's logic stays in the Python backend
//! (`UEFN-Ducky.exe --backend [same argv]`).

pub mod argv;
pub mod closing;
pub mod console;
pub mod crash_dump;
pub mod dialog;
pub mod exit;
#[cfg(unix)]
pub mod linux;
#[cfg(target_os = "macos")]
mod mac_menu;
pub mod page;
pub mod repoint;
pub mod rollback;
pub mod smoke;
pub mod start;
pub mod starts;
pub mod trim;
#[cfg(windows)]
mod spell;
#[cfg(windows)]
mod ui;
#[cfg(unix)]
mod unix_notify;
#[cfg(unix)]
mod unix_ui;

use std::ffi::OsString;
use std::time::Duration;

/// How long a second launch waits for a launcher that is already starting Ducky: as long as
/// that launcher itself waits for its backend's hello, plus a margin. A dead owner's lock is
/// abandoned and taken at once, so only a living, still-starting Ducky is waited for.
/// Was 5 s: the first start after an update took ~40 s (Nov 10 2026), so a second click
/// opened a second Ducky beside the one still "loading".
pub const LOCK_WAIT: Duration =
    Duration::from_secs(supervisor::HELLO_CAP.as_secs() + 10);

/// Ducky's app version (the Python `frontend.__version__` this launcher ships with).
pub const APP_VERSION: &str = env!("DUCKY_APP_VERSION");

#[cfg(windows)]
fn env_is(name: &str, value: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v.trim() == value)
}

/// The flags WebView2 adds to every browser this process starts.
#[cfg(windows)]
const BROWSER_ARGS_ENV: &str = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS";
/// Draw without the graphics card ([`gpu_was_full`]).
#[cfg(windows)]
const NO_GPU: &str = "--disable-gpu";

/// WebView2 takes orders from the environment: another browser, another profile folder, a port
/// to control it. Only Ducky's own count (a Ducky before this one passes them on), whatever
/// other programs left in there.
#[cfg(windows)]
fn is_own_setting(name: &str, value: &str) -> bool {
    match name.to_ascii_uppercase().as_str() {
        "WEBVIEW2_DEFAULT_BACKGROUND_COLOR" => true,
        BROWSER_ARGS_ENV => value.split_whitespace().all(|flag| flag == NO_GPU || window::config::DEFAULT_ENV_BROWSER_ARGS.split(' ').any(|own| own == flag)),
        other => !other.starts_with("WEBVIEW2_"),
    }
}

/// The running Ducky notes how full the graphics card is every 30 s (`launcher/gpu.json`,
/// `frontend/busy_pc.py`: same 90% and 10 minutes there). True when the note is that fresh
/// and says the card was full: this start draws its window without the card, because a
/// window drawn on a full card froze 127 times in an hour (Nov 17 2026).
pub fn gpu_was_full(note: &str, now: f64) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(note) else {
        return false;
    };
    let (Some(share), Some(at)) = (v["share"].as_f64(), v["at"].as_f64()) else {
        return false;
    };
    share >= 0.90 && (-60.0..600.0).contains(&(now - at))
}

/// Run a normal launch with the user's arguments (argv[0] removed, order kept).
/// Returns the process exit code (see [`exit`]).
#[cfg(windows)]
pub fn run(args: Vec<OsString>) -> u8 {
    for (name, value) in std::env::vars_os() {
        if !is_own_setting(&name.to_string_lossy(), &value.to_string_lossy()) {
            std::env::remove_var(&name);
        }
    }
    let exe = std::env::current_exe().unwrap_or_default();
    let app_data = ducky_instance::Config::from_env().map(|c| c.app_data).unwrap_or_default();
    let native_child = env_is(repoint::NATIVE_CHILD_ENV, "1");
    // ponytail: a read_dir of the small launcher/ folder on the start path; move it to a
    // thread if it ever shows in the timings.
    starts::sweep_ready(&app_data, starts::READY_MAX_AGE);
    let instead = repoint::before_start(
        &exe,
        &args,
        env_is(repoint::HOP_ENV, "1"),
        native_child,
        &app_data,
        &repoint::root_version(&exe),
        || repoint::native_setting(&app_data),
        || supervisor::policy::CrashLoop::load(&app_data).active(supervisor::policy::unix_now()),
    );
    // A hop that can't start runs this root's own install here instead.
    if instead.is_some_and(|spawn| spawn.start().is_ok()) {
        return exit::OK;
    }
    // Before any WebView2 starts, and inherited by the backend (its browser panes).
    let note = std::fs::read_to_string(app_data.join("launcher").join("gpu.json")).unwrap_or_default();
    if std::env::var_os(BROWSER_ARGS_ENV).is_none() && gpu_was_full(&note, supervisor::policy::unix_now()) {
        std::env::set_var(BROWSER_ARGS_ENV, format!("{} {NO_GPU}", window::config::DEFAULT_ENV_BROWSER_ARGS));
    }
    let mut host = ui::UiHost::new(args);
    let plan = host.plan();
    start::launch(&mut host, &plan, !native_child)
}

#[cfg(unix)]
pub fn run(args: Vec<OsString>) -> u8 {
    linux::run(args)
}

#[cfg(test)]
mod tests {
    use super::gpu_was_full;

    #[cfg(windows)]
    #[test]
    fn webview2_takes_orders_from_ducky_only() {
        use super::{is_own_setting, BROWSER_ARGS_ENV};
        let ours = window::config::DEFAULT_ENV_BROWSER_ARGS;
        for (name, value) in [
            (BROWSER_ARGS_ENV, ours.to_string()),
            (BROWSER_ARGS_ENV, format!("{ours} --disable-gpu")),
            (BROWSER_ARGS_ENV, "--disable-gpu".into()),
            ("WEBVIEW2_DEFAULT_BACKGROUND_COLOR", "FF0A0A0A".into()),
            ("PATH", "--remote-debugging-port=1".into()),
        ] {
            assert!(is_own_setting(name, &value), "{name}={value}");
        }
        for (name, value) in [
            (BROWSER_ARGS_ENV, format!("{ours} --remote-debugging-port=9222")),
            ("webview2_additional_browser_arguments", "--no-sandbox".into()),
            ("WEBVIEW2_USER_DATA_FOLDER", "C:/x".into()),
            ("WebView2_Pipe_For_Script_Debugger", "x".into()),
        ] {
            assert!(!is_own_setting(name, &value), "{name}={value}");
        }
    }

    #[test]
    fn a_fresh_note_of_a_full_card_draws_without_it() {
        assert!(gpu_was_full(r#"{"share": 0.96, "at": 1000.0}"#, 1030.0));
        assert!(!gpu_was_full(r#"{"share": 0.61, "at": 1000.0}"#, 1030.0)); // room on the card
        assert!(!gpu_was_full(r#"{"share": 0.96, "at": 1000.0}"#, 1700.0)); // an old note
        assert!(!gpu_was_full(r#"{"share": 0.96, "at": 9000.0}"#, 1030.0)); // from the future
        assert!(!gpu_was_full("", 1030.0));
        assert!(!gpu_was_full(r#"{"share": "x"}"#, 1030.0));
    }
}
