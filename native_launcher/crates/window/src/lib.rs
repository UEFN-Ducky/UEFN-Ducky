//! Ducky-Launcher's window: a frameless Win32 window hosting WebView2 on the same
//! profile folder, origin and browser arguments as the pywebview window
//! (`frontend/ui_web/webview_app.py`, `frontend/ui_web/win_frameless.py`).
//!
//! The pure parts (profile path, start URL, browser args, version compare, hit-test)
//! build and test on any OS; the Win32 host is Windows-only.

pub mod config;
pub mod hittest;
pub mod version;

#[cfg(windows)]
pub mod win;

pub use config::{
    browser_env_defaults, debug_port_from_env, fallback_profile_dir, options_browser_args,
    profile_dir, start_url, UrlError,
};
pub use hittest::{hit_test, min_track_size, resize_border_px, HitConfig, Rect};
pub use version::{version_at_least, webview2_version, webview2_version_ok, MIN_WEBVIEW2_VERSION};

/// Launcher exit code when WebView2 is missing or older than [`MIN_WEBVIEW2_VERSION`].
pub const EXIT_WEBVIEW2: i32 = 20;

/// `Ok(version)` when WebView2 is usable, else `Err(EXIT_WEBVIEW2)`.
pub fn check_webview2() -> Result<String, i32> {
    match webview2_version() {
        Some(v) if version_at_least(&v, MIN_WEBVIEW2_VERSION) => Ok(v),
        _ => Err(EXIT_WEBVIEW2),
    }
}

/// Microsoft's WebView2 page with the Evergreen installer (`frontend/webview2_runtime.py`).
pub const WEBVIEW2_DOWNLOAD_PAGE: &str = "https://developer.microsoft.com/microsoft-edge/webview2/";

/// The message for exit 20, in the old window's words: what is missing, where to get it,
/// and the question whether to open that page. `found`: the version this PC has (too old);
/// None: it has none.
pub fn webview2_missing_message(found: Option<&str>) -> String {
    let what = match found.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => format!("this PC has an old one (version {v}; Ducky needs {MIN_WEBVIEW2_VERSION} or newer)"),
        None => "this PC doesn't have it. Tools that remove Microsoft Edge take it out too".to_string(),
    };
    format!(
        "UEFN Ducky needs Microsoft's free WebView2 Runtime to show its window, and {what}.\n\n\
         Get the Evergreen installer from Microsoft: {WEBVIEW2_DOWNLOAD_PAGE}\n\
         Install it, then start UEFN Ducky again. Your chats and settings are kept.\n\n\
         Open the download page now?"
    )
}

#[cfg(test)]
mod message_tests {
    use super::*;

    #[test]
    fn missing_webview2_says_what_to_install_and_where() {
        let none = webview2_missing_message(None);
        assert!(none.contains("WebView2 Runtime") && none.contains(WEBVIEW2_DOWNLOAD_PAGE), "{none}");
        assert!(none.contains("doesn't have it") && none.ends_with("Open the download page now?"));
        let old = webview2_missing_message(Some("80.0.361.48"));
        assert!(old.contains("version 80.0.361.48") && old.contains(MIN_WEBVIEW2_VERSION), "{old}");
        assert!(!old.contains("doesn't have it"));
        assert_eq!(webview2_missing_message(Some("  ")), none);
    }
}

/// What a failed WebView2 process means for a launcher window, and the word it is counted
/// under. Until Dec 2026 the main window had no handler: a dead page stayed blank, where the
/// Python window (`webview_recover.py`) had reloaded or rebuilt it.
pub mod recover {
    use std::time::{Duration, Instant};

    /// `COREWEBVIEW2_PROCESS_FAILED_KIND` values the rule reads.
    pub const BROWSER_EXITED: i32 = 0;
    pub const RENDER_EXITED: i32 = 1;
    pub const RENDER_UNRESPONSIVE: i32 = 2;
    pub const GPU_EXITED: i32 = 6;

    /// At most this many reloads in [`RELOAD_WINDOW`]: a page that dies on load must not loop.
    pub const MAX_RELOADS: usize = 3;
    pub const RELOAD_WINDOW: Duration = Duration::from_secs(5 * 60);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Failed {
        /// The GPU, a frame's renderer, utility and helper processes: WebView2 starts them
        /// again by itself, and the page lives on.
        Ignore,
        /// The page's renderer died or hung: the page is blank until it loads again.
        Reload,
        /// The browser process died: the control is closed for good; only a new one helps.
        Rebuild,
    }

    pub fn failed_kind(kind: i32) -> Failed {
        match kind {
            BROWSER_EXITED => Failed::Rebuild,
            RENDER_EXITED | RENDER_UNRESPONSIVE => Failed::Reload,
            _ => Failed::Ignore,
        }
    }

    /// The process's exit code as a short word, as `webview_recover.exit_reason` names it
    /// (`oom`, `killed`, else `x0517a7ed`); `unknown` without one.
    pub fn exit_name(exit: Option<u32>) -> String {
        let Some(code) = exit else { return "unknown".into() };
        match code {
            0xE000_0008 => "oom",
            0xC000_0005 => "access_violation",
            0xC000_0409 => "fast_fail",
            0xC000_0374 => "heap_corruption",
            0xC000_001D => "illegal_instruction",
            0x8000_0003 => "breakpoint",
            0xC000_00FD => "stack_overflow",
            0xC000_0017 => "no_memory",
            // DBG_TERMINATE_PROCESS: another program ended it (Task Manager, antivirus, logoff).
            0x4001_0004 => "killed",
            _ => return format!("x{code:08x}"),
        }
        .into()
    }

    /// `webview_<browser|render|gpu>_exit_<reason>` for the launch record; None for the
    /// processes nobody counts. A hung page has no exit code: its reason is `hung`.
    pub fn counter(kind: i32, exit: Option<u32>) -> Option<String> {
        let what = match kind {
            BROWSER_EXITED => "browser",
            RENDER_EXITED | RENDER_UNRESPONSIVE => "render",
            GPU_EXITED => "gpu",
            _ => return None,
        };
        let why = if kind == RENDER_UNRESPONSIVE { "hung".to_string() } else { exit_name(exit) };
        Some(format!("webview_{what}_exit_{why}"))
    }

    /// The reloads of the last [`RELOAD_WINDOW`].
    #[derive(Debug, Default)]
    pub struct ReloadBudget {
        at: Vec<Instant>,
    }

    impl ReloadBudget {
        /// May the page reload `now`? Yes counts it.
        pub fn allow(&mut self, now: Instant) -> bool {
            self.at.retain(|t| now.saturating_duration_since(*t) < RELOAD_WINDOW);
            if self.at.len() >= MAX_RELOADS {
                return false;
            }
            self.at.push(now);
            true
        }
    }

    /// A window's one WebView2 control. Making a new one ([`Slot::begin`]) hands back the live
    /// one to close, and a control asked for earlier that only arrives now is refused
    /// ([`Slot::attach`]): a rebuilt window never ends up with two controls (two pages, two
    /// sets of handlers answering one call).
    #[derive(Debug)]
    pub struct Slot<T> {
        gen: u64,
        live: Option<T>,
    }

    impl<T> Default for Slot<T> {
        fn default() -> Self {
            Slot { gen: 0, live: None }
        }
    }

    impl<T> Slot<T> {
        /// A new control is being made: its generation, and the live one to close.
        pub fn begin(&mut self) -> (u64, Option<T>) {
            self.gen += 1;
            (self.gen, self.live.take())
        }

        /// The control asked for as `gen` is still the one wanted.
        pub fn is_current(&self, gen: u64) -> bool {
            gen == self.gen
        }

        /// The control made for `gen` arrived. Err (close it): a newer one was asked for, or
        /// this generation already has its control.
        pub fn attach(&mut self, gen: u64, control: T) -> Result<(), T> {
            if gen != self.gen || self.live.is_some() {
                return Err(control);
            }
            self.live = Some(control);
            Ok(())
        }

        pub fn get(&self) -> Option<&T> {
            self.live.as_ref()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn creating_twice_leaves_one_control() {
            let mut slot = Slot::default();
            let (first, old) = slot.begin();
            assert_eq!(old, None);
            assert_eq!(slot.attach(first, "a"), Ok(()));
            // The browser died: a rebuild hands back the dead control to close.
            let (second, old) = slot.begin();
            assert_eq!(old, Some("a"));
            assert_eq!(slot.get(), None);
            // Rebuilt again before the second arrived: the second is stale when it comes.
            let (third, _) = slot.begin();
            assert!(!slot.is_current(second));
            assert_eq!(slot.attach(second, "b"), Err("b"));
            assert_eq!(slot.attach(third, "c"), Ok(()));
            // One generation never gets a second control.
            assert_eq!(slot.attach(third, "d"), Err("d"));
            assert_eq!(slot.get(), Some(&"c"));
        }

        #[test]
        fn each_kind_gets_its_rule() {
            assert_eq!(failed_kind(BROWSER_EXITED), Failed::Rebuild);
            assert_eq!(failed_kind(RENDER_EXITED), Failed::Reload);
            assert_eq!(failed_kind(RENDER_UNRESPONSIVE), Failed::Reload);
            // The Dec 17 report: the GPU process died; WebView2 starts it again itself.
            assert_eq!(failed_kind(GPU_EXITED), Failed::Ignore);
            for other in [3, 4, 5, 7, 8, 9, -1] {
                assert_eq!(failed_kind(other), Failed::Ignore, "{other}");
            }
        }

        #[test]
        fn counter_words_name_the_process_and_why() {
            assert_eq!(counter(GPU_EXITED, Some(0x0517_A7ED)).as_deref(), Some("webview_gpu_exit_x0517a7ed"));
            assert_eq!(counter(RENDER_EXITED, Some(0xC000_0005)).as_deref(), Some("webview_render_exit_access_violation"));
            assert_eq!(counter(RENDER_UNRESPONSIVE, None).as_deref(), Some("webview_render_exit_hung"));
            assert_eq!(counter(BROWSER_EXITED, Some(0xE000_0008)).as_deref(), Some("webview_browser_exit_oom"));
            assert_eq!(counter(BROWSER_EXITED, Some(0x4001_0004)).as_deref(), Some("webview_browser_exit_killed"));
            assert_eq!(counter(BROWSER_EXITED, None).as_deref(), Some("webview_browser_exit_unknown"));
            assert_eq!(counter(4, Some(1)), None);
        }

        #[test]
        fn at_most_three_reloads_in_five_minutes() {
            let t0 = Instant::now();
            let mut b = ReloadBudget::default();
            assert!(b.allow(t0));
            assert!(b.allow(t0 + Duration::from_secs(1)));
            assert!(b.allow(t0 + Duration::from_secs(2)));
            assert!(!b.allow(t0 + Duration::from_secs(3)), "the fourth in 5 minutes waits");
            assert!(!b.allow(t0 + Duration::from_secs(299)));
            // Five minutes after the first, one slot is free again.
            assert!(b.allow(t0 + RELOAD_WINDOW));
            assert!(!b.allow(t0 + RELOAD_WINDOW), "and only one");
        }
    }
}
