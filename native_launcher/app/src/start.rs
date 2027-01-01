//! The start order and the exit code each outcome gives, kept free of Win32 so it tests
//! with a mock [`Host`]: instance hand-off, WebView2, window + splash, backend + hello,
//! navigate, then serve until the backend or the user ends it. The crash report is
//! written with the final code on every path.

use std::path::{Path, PathBuf};

use autostart::StartPlan;
use supervisor::protocol::Hello;
use supervisor::StartError;

use crate::exit;

/// How the running phase ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// The backend quit on purpose, or the user closed Ducky.
    Exited,
    /// The supervisor gave up with this contract code (22 after a crash loop).
    Fatal(i32, String),
}

/// Under this much free memory a launch with a window asks first (`low_memory.LAUNCH_GB`).
pub const LOW_MEMORY_GB: f64 = 1.0;
/// The first this many questions close by themselves after [`LOW_MEMORY_RECHECK_S`] and look
/// again: 30 s in which Ducky starts by itself once memory is back.
pub const LOW_MEMORY_AUTO_ASKS: u32 = 6;
pub const LOW_MEMORY_RECHECK_S: u32 = 5;

/// The low-memory question's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryAnswer {
    Retry,
    Continue,
    Cancel,
    /// A timed question closed by itself (no answer yet): look again.
    Timeout,
}

/// One launch's side effects, in the order [`launch`] calls them.
pub trait Host {
    /// A living Ducky took this launch's argv (or `--background` left it running).
    fn hand_off(&mut self) -> bool;
    /// The PC's free memory in GB; None: unknown or the check is off (no question then).
    fn free_memory_gb(&mut self) -> Option<f64> {
        None
    }
    /// The launcher's own low-memory box (no page exists yet). `timed`: it closes by itself
    /// after [`LOW_MEMORY_RECHECK_S`] with [`MemoryAnswer::Timeout`].
    fn ask_low_memory(&mut self, _free_gb: f64, _timed: bool) -> MemoryAnswer {
        MemoryAnswer::Continue
    }
    /// Serve the static UI on the public port (`crates/server`), backend paths held until
    /// hello. True = the page can load before hello and the backend binds an internal port.
    fn serve_static(&mut self) -> bool;
    /// Start `--backend` without waiting: Python's ~1.8 s boot runs while the window opens.
    fn spawn_backend(&mut self, plan: &StartPlan) -> Result<(), String>;
    fn webview2_ok(&mut self) -> bool;
    /// The window with the splash (hidden when the plan starts in the background).
    fn open_window(&mut self, plan: &StartPlan) -> Result<(), String>;
    /// Wait (pumping the window) for the backend's hello.
    fn wait_hello(&mut self) -> Result<Hello, StartError>;
    /// Let the held `/api`, `/__*` and websocket requests through to `hello.origin`.
    fn release(&mut self, hello: &Hello) -> Result<(), String>;
    /// Load the backend's page (or, started hidden, only report ready).
    fn navigate(&mut self, hello: &Hello) -> Result<(), String>;
    /// Page calls, tray, toasts and dialogs until the end.
    fn serve(&mut self) -> End;
    fn stage(&mut self, name: &str);
    /// Nothing is left but to close: this process is gone soon, whatever hangs. Not after a
    /// failure, which may still ask the person something.
    fn end_soon(&mut self) {}
    /// Bye to the backend and wait for it (so a fallback window doesn't hand off to it).
    fn stop_backend(&mut self);
    /// Started directly and failed with 20–24: roll back an update or show the error dialog.
    /// `ran`: the backend said hello first, so it may have upgraded ducky.db: never roll back.
    fn fallback(&mut self, code: u8, error: &str, ran: bool);
    /// Write the crash report with the final code.
    fn finish(&mut self, code: u8, error: &str);
}

/// A contract code from a crate (`supervisor::exit`, `window::EXIT_WEBVIEW2`) as the
/// launcher's exit code; anything outside the contract is a start error.
pub fn contract_code(code: i32) -> u8 {
    match code {
        0 | 20..=24 => code as u8,
        _ => exit::START_ERROR,
    }
}

/// Run one launch through `host`; returns the process exit code. `direct` = not started by
/// `native_switch.run_native` (which falls back itself on 20–24).
pub fn launch(host: &mut impl Host, plan: &StartPlan, direct: bool) -> u8 {
    let mut ran = false;
    let (code, error) = steps(host, plan, &mut ran);
    if code == exit::OK {
        host.end_soon();
    }
    host.stop_backend();
    if direct && crate::repoint::is_fallback_code(code) {
        host.fallback(code, &error, ran);
    }
    host.finish(code, &error);
    code
}

fn steps(host: &mut impl Host, plan: &StartPlan, ran: &mut bool) -> (u8, String) {
    if host.hand_off() {
        return (exit::OK, String::new());
    }
    host.stage("instance");
    if !memory_check(host, plan) {
        // The person chose Cancel: no backend, no window, no fallback.
        return (exit::OK, String::new());
    }
    if host.serve_static() {
        host.stage("static_served");
    }
    if let Err(e) = host.spawn_backend(plan) {
        return (exit::START_ERROR, format!("backend: {e}"));
    }
    host.stage("backend_spawned");
    // A failure from here on stops the spawned backend in `finish`.
    if !host.webview2_ok() {
        return (exit::WEBVIEW2_MISSING, "WebView2 missing or too old".into());
    }
    if let Err(e) = host.open_window(plan) {
        return (exit::START_ERROR, format!("window: {e}"));
    }
    host.stage("window");
    let hello = match host.wait_hello() {
        Ok(h) => h,
        Err(e) => return (contract_code(e.code), e.reason),
    };
    host.stage("hello");
    *ran = true;
    if hello.handoff {
        // The backend handed this launch to another Ducky: no page here.
        return (exit::OK, String::new());
    }
    if let Err(e) = host.release(&hello) {
        return (exit::START_ERROR, format!("release: {e}"));
    }
    if let Err(e) = host.navigate(&hello) {
        return (exit::START_ERROR, format!("navigate: {e}"));
    }
    match host.serve() {
        End::Exited => (exit::OK, String::new()),
        End::Fatal(code, reason) => (contract_code(code), reason),
    }
}

/// Under [`LOW_MEMORY_GB`] free, ask first, as the Python window did (`low_memory.check_at_launch`):
/// Try Again, Continue or Cancel, and while the first questions time out, start by itself
/// once memory is back. The answer goes into the launch record as `low_memory_start_<retry|
/// continue|cancel|auto>`. A start without a window (`--background`, sign-in) never asks.
/// False: Cancel, don't start.
fn memory_check(host: &mut impl Host, plan: &StartPlan) -> bool {
    if !plan.show_window {
        return true;
    }
    let Some(mut free) = host.free_memory_gb() else { return true };
    if free >= LOW_MEMORY_GB {
        return true;
    }
    let mut asked = 0;
    loop {
        let answer = host.ask_low_memory(free, asked < LOW_MEMORY_AUTO_ASKS);
        asked += 1;
        match answer {
            MemoryAnswer::Cancel => {
                host.stage("low_memory_start_cancel");
                return false;
            }
            MemoryAnswer::Continue => {
                host.stage("low_memory_start_continue");
                return true;
            }
            MemoryAnswer::Retry | MemoryAnswer::Timeout => {}
        }
        // Unknown now: it was known a moment ago, so don't hold the start on it.
        free = host.free_memory_gb().unwrap_or(LOW_MEMORY_GB);
        if free >= LOW_MEMORY_GB {
            host.stage(if answer == MemoryAnswer::Retry { "low_memory_start_retry" } else { "low_memory_start_auto" });
            return true;
        }
    }
}

/// The low-memory box's text (`low_memory._message_box`'s words).
pub fn low_memory_text(free_gb: f64, names: &str, timed: bool) -> String {
    let mut text = format!("Your PC has only {free_gb:.1} GB of memory free, so UEFN Ducky may close while it starts.\n\n");
    if !names.is_empty() {
        text += &format!("Using the most memory: {names}.\n\n");
    }
    if timed {
        text += &format!(
            "UEFN Ducky checks again every {LOW_MEMORY_RECHECK_S} seconds and starts by itself once {LOW_MEMORY_GB} GB is free. "
        );
    }
    text + "Close a program you don't need, then choose Try Again. Continue starts UEFN Ducky anyway."
}

/// The `n` programs using the most memory, one row per program name (all its processes
/// together): 'UnrealEditorFortnite 10.8 GB, msedge 2.1 GB'. `procs`: (name, private bytes).
pub fn biggest_programs<'a>(procs: impl IntoIterator<Item = (&'a str, u64)>, n: usize) -> String {
    let mut by_name: std::collections::BTreeMap<String, u64> = Default::default();
    for (name, bytes) in procs {
        let name = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".EXE")).unwrap_or(name).trim();
        if !name.is_empty() {
            *by_name.entry(name.to_string()).or_default() += bytes;
        }
    }
    let mut rows: Vec<(String, u64)> = by_name.into_iter().filter(|(_, b)| *b >= 100 << 20).collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows.iter()
        .take(n)
        .map(|(name, b)| format!("{name} {:.1} GB", *b as f64 / (1u64 << 30) as f64))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Load the page now? With the static UI served here (`early_page`) the WebView2 navigates
/// as soon as it is ready; otherwise it waits for the backend's hello.
pub fn should_navigate(page_host_ready: bool, navigated: bool, early_page: bool, backend_ready: bool) -> bool {
    page_host_ready
        && !navigated
        && splash::first_paint(early_page, backend_ready) == splash::FirstPaint::Navigate
}

/// Cancel this navigation? The WebView2 starts on about:blank (so the shim is in before
/// the page), which leaves it as the first history entry: Back (mouse button, Alt+Left)
/// past the app's first page would land there and drop the whole UI.
pub fn blocks_navigation(navigated: bool, uri: &str) -> bool {
    navigated && uri.trim().to_ascii_lowercase().starts_with("about:blank")
}

/// Pop-out `wid` shows another of your Duckies (`ducky_link::remote_wid`): its page works with
/// that Ducky's data, and of this one it may only ask for the link to it.
pub fn shows_other_ducky(wid: &str) -> bool {
    wid.starts_with("ducky-")
}

/// A pop-out's page (a focus window, another of your Duckies) on `port`, the one this window's
/// own page has. The backend only knows the usual port, which the last Ducky may still hold
/// (`Server::bind_ui`): a focus window opened there got that Ducky's page and "unauthorized"
/// for every plugin in it (Dec 2026).
pub fn own_page(url: &str, port: u16) -> String {
    let page = url.strip_prefix("http://127.0.0.1:").map(|rest| rest.trim_start_matches(|c: char| c.is_ascii_digit()));
    match page.filter(|page| port != 0 && ["/?focus=", "/remote-ducky/?"].iter().any(|own| page.starts_with(own))) {
        Some(page) => format!("http://127.0.0.1:{port}{page}"),
        None => url.to_string(),
    }
}

/// The panel's built web UI for a backend EXE, as `webview_app._web_root` finds it: the
/// PyInstaller `_internal` folder (`host/_internal` once the Python app moved there), a flat
/// (Nuitka) layout, or a source checkout.
pub fn web_dist(backend_exe: &Path) -> Option<PathBuf> {
    let dir = backend_exe.parent()?;
    let rel = Path::new("frontend").join("ui_web").join("web").join("dist");
    [backend::bundle_dir(dir).join(&rel), dir.join(&rel), dir.join("ducky_app").join(&rel)]
        .into_iter()
        .find(|d| d.join("index.html").is_file())
}

/// The verse-lsp folder a build ships (`verse_editor/lsp/detect.py`'s `_BUILTIN_BIN`), in the
/// same layouts as [`web_dist`]: Ducky-Backend gets it as `DUCKY_VERSE_LSP_BIN`.
pub fn verse_lsp_bin(backend_exe: &Path) -> Option<PathBuf> {
    let dir = backend_exe.parent()?;
    let rel = ["frontend", "ui_web", "verse_editor", "lsp", "bin", "win64"].iter().collect::<PathBuf>();
    [backend::bundle_dir(dir).join(&rel), dir.join(&rel), dir.join("ducky_app").join(&rel)].into_iter().find(|d| d.is_dir())
}

/// A downloaded version's folder under app data: the one of `versions/app`, `app.next`
/// and `app.previous` whose `.ready` names that version (`app_versions.version_dir`), else
/// `versions/app-<v>` (1.2.529 and older).
fn version_folder(app_data: &Path, version: &str) -> PathBuf {
    let versions = app_data.join(crate::repoint::VERSIONS_DIR);
    let holds = |dir: &Path| {
        std::fs::read_to_string(dir.join(".ready"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|j| j.get("version")?.as_str().map(str::to_owned))
    };
    crate::repoint::SLOT_DIRS
        .iter()
        .map(|s| versions.join(s))
        .find(|dir| holds(dir).as_deref() == Some(version.trim()))
        .unwrap_or_else(|| versions.join(format!("app-{}", version.trim())))
}

/// The UI to serve before hello. The root stub hands off to the version in
/// `versions/current.json`, and `app_versions.refresh_root_launcher` copies that version's
/// launcher into the root, so the root install's own `_internal` UI is an older build than
/// the backend that runs (1.2.478 drew 1.2.47x's UI, and its lazy chunks 404'd). An install
/// root (`_internal` beside the stub) serves the pointer's folder; anything else its own.
pub fn ui_dist(backend_exe: &Path, app_data: &Path) -> Option<PathBuf> {
    let dir = backend_exe.parent()?;
    let pointed = || {
        let p = crate::repoint::current_launcher(app_data, dir)?;
        web_dist(&p.exe.with_file_name(crate::repoint::STUB_EXE))
    };
    let install_root = backend::bundle_dir(dir).is_dir() && !dir.starts_with(app_data.join(crate::repoint::VERSIONS_DIR));
    install_root.then(pointed).flatten().or_else(|| web_dist(backend_exe)).map(whole_dist)
}

/// `dist`, or when a file of it is gone or changed since install, the copy
/// `Ducky-Backend --ensure-panel` rebuilt from its `panel-dist.zip`. Any failure (no
/// Ducky-Backend beside this launcher, no archive, 10 s gone): `dist` as it is.
/// ponytail: one process per start; the rebuilt copy is new each start of a damaged install.
pub fn whole_dist(dist: PathBuf) -> PathBuf {
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    let Some(backend) = std::env::current_exe().ok().map(|exe| exe.with_file_name(format!("Ducky-Backend{suffix}"))) else {
        return dist;
    };
    ensure_with(&backend, dist)
}

fn ensure_with(backend: &Path, dist: PathBuf) -> PathBuf {
    use std::process::{Command, Stdio};
    if !backend.is_file() {
        return dist;
    }
    let mut cmd = Command::new(backend);
    cmd.arg("--ensure-panel").arg(&dist).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let Ok(mut child) = cmd.spawn() else { return dist };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                return dist;
            }
        }
    }
    let mut out = String::new();
    let _ = std::io::Read::read_to_string(&mut child.stdout.take().expect("piped"), &mut out);
    let got = PathBuf::from(out.trim());
    if got.join("index.html").is_file() { got } else { dist }
}

/// The UI of the version that said hello (`versions/app-<v>`), when that folder has one.
pub fn hello_dist(app_data: &Path, app_version: &str) -> Option<PathBuf> {
    if app_version.trim().is_empty() {
        return None;
    }
    web_dist(&version_folder(app_data, app_version).join(crate::repoint::STUB_EXE)).map(whole_dist)
}

/// The backend at `origin` said hello: this launcher is the living Ducky now. `panel.pid`
/// names it (later launches hand off to it), and its own files and links go to the
/// backend's queue as a second launch's do, without raising the window (`?show=0`).
/// `ui_port`: where this launcher serves the page, 0 when it serves none (the usual port then).
pub fn claim_instance(args: &[std::ffi::OsString], origin: &str, ui_port: u16) {
    let Some(cfg) = ducky_instance::Config::from_env() else { return };
    // Before panel.pid: a launch that reads the pid finds its port.
    if ui_port != 0 {
        let _ = ducky_instance::pidfile::write_panel_port(&cfg.panel_live_port_path(), std::process::id(), ui_port);
    }
    let _ = ducky_instance::pidfile::write_panel_pid(&cfg.panel_pid_path(), std::process::id());
    let Some(port) = server::origin_addr(origin).map(|a| a.port()) else { return };
    let body = ducky_instance::payload::handoff_body(args, cfg.home.as_deref());
    let path = format!("{}?show=0", ducky_instance::HANDOFF_PATH);
    std::thread::spawn(move || ducky_instance::http::post_json(port, &path, &body, std::time::Duration::from_secs(5)));
}

/// This launcher is ending: `panel.pid` no longer names it.
pub fn release_instance() {
    if let Some(cfg) = ducky_instance::Config::from_env() {
        ducky_instance::pidfile::clear_panel_pid(&cfg.panel_pid_path(), std::process::id());
        ducky_instance::pidfile::clear_panel_port(&cfg.panel_live_port_path(), std::process::id());
    }
}

/// The page is up. Under `native_switch` (`native_child`): the ready file it waits for (it
/// records the start itself). A direct start: no ready file (nobody reads it), its own
/// `starts.json` row instead.
pub fn on_ready(app_data: &Path, native_child: bool, launcher_pid: u32, window_ms: u64, painted_ms: u64) -> std::io::Result<()> {
    if native_child {
        write_ready(app_data, launcher_pid, window_ms, painted_ms)
    } else {
        crate::starts::record(app_data, true, Some(window_ms), Some(painted_ms), "")
    }
}

/// `launcher/ready-<pid>.json`: `native_switch.run_native` waits for it, then exits.
pub fn ready_path(app_data: &Path, launcher_pid: u32) -> PathBuf {
    app_data.join("launcher").join(format!("ready-{launcher_pid}.json"))
}

pub fn write_ready(app_data: &Path, launcher_pid: u32, window_ms: u64, painted_ms: u64) -> std::io::Result<()> {
    let path = ready_path(app_data, launcher_pid);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::json!({"window_ms": window_ms, "painted_ms": painted_ms}).to_string();
    // Written whole, then renamed: the Python side may read it at any moment.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(handoff: bool) -> Hello {
        Hello {
            protocol: 1,
            app_version: "1.2.471".into(),
            port: 4199,
            origin: "http://127.0.0.1:4199".into(),
            profile_dir: String::new(),
            pid: 7,
            handoff,
            window_methods: vec![],
        }
    }

    #[derive(Default)]
    struct Mock {
        calls: Vec<String>,
        handed_off: bool,
        no_webview2: bool,
        window_err: bool,
        backend: Option<Result<Hello, StartError>>,
        end: Option<End>,
        finished: Option<u8>,
        /// Free memory each time it is read (the last one stays); empty: unknown.
        free: Vec<f64>,
        /// The person's answers in turn; past the end: Timeout.
        answers: Vec<MemoryAnswer>,
    }

    impl Host for Mock {
        fn hand_off(&mut self) -> bool {
            self.calls.push("hand_off".into());
            self.handed_off
        }
        fn free_memory_gb(&mut self) -> Option<f64> {
            self.calls.push("memory".into());
            let free = self.free.first().copied();
            if self.free.len() > 1 {
                self.free.remove(0);
            }
            free
        }
        fn ask_low_memory(&mut self, free_gb: f64, timed: bool) -> MemoryAnswer {
            self.calls.push(format!("ask({free_gb},{})", if timed { "timed" } else { "wait" }));
            if self.answers.is_empty() { MemoryAnswer::Timeout } else { self.answers.remove(0) }
        }
        fn serve_static(&mut self) -> bool {
            self.calls.push("static".into());
            true
        }
        fn release(&mut self, _hello: &Hello) -> Result<(), String> {
            self.calls.push("release".into());
            Ok(())
        }
        fn webview2_ok(&mut self) -> bool {
            self.calls.push("webview2".into());
            !self.no_webview2
        }
        fn open_window(&mut self, plan: &StartPlan) -> Result<(), String> {
            self.calls.push(format!("window(show={})", plan.show_window));
            if self.window_err { Err("no".into()) } else { Ok(()) }
        }
        fn spawn_backend(&mut self, _plan: &StartPlan) -> Result<(), String> {
            self.calls.push("spawn".into());
            Ok(())
        }
        fn wait_hello(&mut self) -> Result<Hello, StartError> {
            self.calls.push("hello".into());
            self.backend.take().unwrap_or_else(|| Ok(hello(false)))
        }
        fn navigate(&mut self, _hello: &Hello) -> Result<(), String> {
            self.calls.push("navigate".into());
            Ok(())
        }
        fn serve(&mut self) -> End {
            self.calls.push("serve".into());
            self.end.take().unwrap_or(End::Exited)
        }
        fn stage(&mut self, name: &str) {
            self.calls.push(format!("stage:{name}"));
        }
        fn stop_backend(&mut self) {
            self.calls.push("stop".into());
        }
        fn fallback(&mut self, code: u8, _error: &str, ran: bool) {
            self.calls.push(format!("fallback:{code}{}", if ran { ":ran" } else { "" }));
        }
        fn finish(&mut self, code: u8, _error: &str) {
            self.calls.push(format!("finish:{code}"));
            self.finished = Some(code);
        }
    }

    fn plan(args: &[&str]) -> StartPlan {
        let mut argv = vec!["Ducky-Launcher.exe".to_string()];
        argv.extend(args.iter().map(|s| s.to_string()));
        autostart::plan(&argv, None)
    }

    fn err(code: i32) -> Option<Result<Hello, StartError>> {
        Some(Err(StartError { code, reason: format!("code {code}") }))
    }

    #[test]
    fn the_shipped_verse_lsp_folder_is_found_beside_the_backend() {
        let root = std::env::temp_dir().join(format!("ducky-lsp-bin-{}", std::process::id()));
        let exe = root.join("UEFN-Ducky.exe");
        assert_eq!(verse_lsp_bin(&exe), None);
        let bin = root.join("_internal/frontend/ui_web/verse_editor/lsp/bin/win64");
        std::fs::create_dir_all(&bin).unwrap();
        assert_eq!(verse_lsp_bin(&exe), Some(bin));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn start_order_on_a_normal_launch() {
        let mut m = Mock::default();
        assert_eq!(launch(&mut m, &plan(&[]), false), 0);
        assert_eq!(
            m.calls,
            [
                "hand_off", "stage:instance", "memory", "static", "stage:static_served", "spawn", "stage:backend_spawned",
                "webview2", "window(show=true)", "stage:window", "hello", "stage:hello", "release", "navigate",
                "serve", "stop", "finish:0"
            ]
        );
    }

    #[test]
    fn memory_is_checked_before_the_backend_starts() {
        let mut m = Mock { free: vec![8.0], ..Default::default() };
        assert_eq!(launch(&mut m, &plan(&[]), false), 0);
        let at = |name: &str| m.calls.iter().position(|c| c == name).unwrap();
        assert!(at("hand_off") < at("memory") && at("memory") < at("spawn"));
        assert!(!m.calls.iter().any(|c| c.starts_with("ask")), "enough memory: no question");
        // Handed off: no check at all.
        let mut m = Mock { handed_off: true, free: vec![0.2], ..Default::default() };
        launch(&mut m, &plan(&[]), false);
        assert!(!m.calls.iter().any(|c| c == "memory"));
    }

    #[test]
    fn a_background_start_never_asks() {
        let mut m = Mock { free: vec![0.2], ..Default::default() };
        assert_eq!(launch(&mut m, &plan(&["--background"]), false), 0);
        assert!(!m.calls.iter().any(|c| c == "memory" || c.starts_with("ask")), "{:?}", m.calls);
        assert!(m.calls.contains(&"spawn".to_string()));
    }

    #[test]
    fn memory_that_comes_back_starts_by_itself() {
        let mut m = Mock { free: vec![0.4, 0.5, 0.7, 1.6], ..Default::default() };
        assert_eq!(launch(&mut m, &plan(&[]), false), 0);
        let asks: Vec<&String> = m.calls.iter().filter(|c| c.starts_with("ask")).collect();
        assert_eq!(asks, ["ask(0.4,timed)", "ask(0.5,timed)", "ask(0.7,timed)"]);
        let at = |name: &str| m.calls.iter().position(|c| c == name).unwrap();
        assert!(at("stage:low_memory_start_auto") < at("spawn"));
        // After 30 s of timed questions the box waits for the person.
        let mut m = Mock { free: vec![0.3], ..Default::default() };
        m.answers = vec![MemoryAnswer::Timeout; LOW_MEMORY_AUTO_ASKS as usize];
        m.answers.push(MemoryAnswer::Continue);
        assert_eq!(launch(&mut m, &plan(&[]), false), 0);
        assert_eq!(m.calls.iter().filter(|c| c.ends_with(",timed)")).count(), LOW_MEMORY_AUTO_ASKS as usize);
        assert!(m.calls.contains(&"ask(0.3,wait)".to_string()));
        assert!(m.calls.contains(&"stage:low_memory_start_continue".to_string()));
    }

    #[test]
    fn each_answer_is_recorded_and_cancel_starts_nothing() {
        let mut m = Mock { free: vec![0.3], answers: vec![MemoryAnswer::Cancel], ..Default::default() };
        assert_eq!(launch(&mut m, &plan(&[]), true), 0);
        assert!(m.calls.contains(&"stage:low_memory_start_cancel".to_string()));
        assert!(!m.calls.iter().any(|c| c == "spawn" || c.starts_with("window") || c.starts_with("fallback")));
        assert_eq!(m.finished, Some(0));
        // Try Again after closing a program: `retry`.
        let mut m = Mock { free: vec![0.3, 2.0], answers: vec![MemoryAnswer::Retry], ..Default::default() };
        launch(&mut m, &plan(&[]), false);
        assert!(m.calls.contains(&"stage:low_memory_start_retry".to_string()));
        // Try Again with still too little: asked again.
        let mut m = Mock { free: vec![0.3, 0.4], answers: vec![MemoryAnswer::Retry, MemoryAnswer::Continue], ..Default::default() };
        launch(&mut m, &plan(&[]), false);
        assert_eq!(m.calls.iter().filter(|c| c.starts_with("ask")).count(), 2);
        // Unknown memory: no question.
        let mut m = Mock::default();
        launch(&mut m, &plan(&[]), false);
        assert!(!m.calls.iter().any(|c| c.starts_with("ask")));
    }

    #[test]
    fn low_memory_box_names_the_biggest_programs() {
        let gb = 1u64 << 30;
        let procs = [("UnrealEditorFortnite.exe", 10 * gb), ("msedge.exe", gb), ("msedge.exe", gb), ("tiny.exe", 1 << 20), ("Discord.exe", gb / 2)];
        assert_eq!(biggest_programs(procs, 3), "UnrealEditorFortnite 10.0 GB, msedge 2.0 GB, Discord 0.5 GB");
        assert_eq!(biggest_programs(Vec::<(&str, u64)>::new(), 3), "");
        let text = low_memory_text(0.6, "UnrealEditorFortnite 10.0 GB", true);
        assert!(text.starts_with("Your PC has only 0.6 GB of memory free"), "{text}");
        assert!(text.contains("Using the most memory: UnrealEditorFortnite 10.0 GB.") && text.contains("every 5 seconds"));
        assert!(!low_memory_text(0.6, "", false).contains("Using the most memory"));
    }

    #[test]
    fn background_opens_hidden() {
        let mut m = Mock::default();
        launch(&mut m, &plan(&["--background"]), false);
        assert!(m.calls.contains(&"window(show=false)".to_string()));
    }

    #[test]
    fn instance_hand_off_exits_0_before_anything_else() {
        let mut m = Mock { handed_off: true, ..Default::default() };
        assert_eq!(launch(&mut m, &plan(&[]), false), 0);
        assert_eq!(m.calls, ["hand_off", "stop", "finish:0"]);
    }

    #[test]
    fn backend_hand_off_exits_0_without_a_page() {
        let mut m = Mock { backend: Some(Ok(hello(true))), ..Default::default() };
        assert_eq!(launch(&mut m, &plan(&[]), false), 0);
        assert!(!m.calls.iter().any(|c| c == "navigate" || c == "serve"));
        assert_eq!(m.finished, Some(0));
    }

    #[test]
    fn exit_codes_per_contract() {
        let run = |m: &mut Mock| launch(m, &plan(&[]), false);
        assert_eq!(run(&mut Mock { no_webview2: true, ..Default::default() }), 20);
        assert_eq!(run(&mut Mock { backend: err(21), ..Default::default() }), 21);
        assert_eq!(run(&mut Mock { backend: err(22), ..Default::default() }), 22);
        assert_eq!(run(&mut Mock { backend: err(23), ..Default::default() }), 23);
        // Backend exit 3 (BUSY) reaches the app as the supervisor's start error.
        assert_eq!(run(&mut Mock { backend: err(supervisor::exit::START_ERROR), ..Default::default() }), 24);
        assert_eq!(run(&mut Mock { window_err: true, ..Default::default() }), 24);
        assert_eq!(run(&mut Mock { end: Some(End::Fatal(22, "loop".into())), ..Default::default() }), 22);
        assert_eq!(run(&mut Mock { end: Some(End::Exited), ..Default::default() }), 0);
    }

    #[test]
    fn direct_start_falls_back_to_python_on_each_code() {
        let cases: Vec<(Mock, u8)> = vec![
            (Mock { no_webview2: true, ..Default::default() }, 20),
            (Mock { backend: err(21), ..Default::default() }, 21),
            (Mock { backend: err(22), ..Default::default() }, 22),
            (Mock { backend: err(23), ..Default::default() }, 23),
            (Mock { window_err: true, ..Default::default() }, 24),
        ];
        for (mut m, code) in cases {
            assert_eq!(launch(&mut m, &plan(&[]), true), code);
            let n = m.calls.len();
            // Backend stopped first, then the Python window, then the report.
            assert_eq!(m.calls[n - 3..], ["stop".to_string(), format!("fallback:{code}"), format!("finish:{code}")]);
        }
        // Started by run_native: Python falls back itself.
        let mut m = Mock { no_webview2: true, ..Default::default() };
        launch(&mut m, &plan(&[]), false);
        assert!(!m.calls.iter().any(|c| c.starts_with("fallback")));
        // A backend that ran and then crash-looped (22) is no failed start: never a rollback.
        let mut m = Mock { end: Some(End::Fatal(22, "loop".into())), ..Default::default() };
        assert_eq!(launch(&mut m, &plan(&[]), true), 22);
        assert!(m.calls.contains(&"fallback:22:ran".to_string()), "{:?}", m.calls);
        // Ok and hand-off never fall back.
        for mut m in [Mock::default(), Mock { handed_off: true, ..Default::default() }] {
            assert_eq!(launch(&mut m, &plan(&[]), true), 0);
            assert!(!m.calls.iter().any(|c| c.starts_with("fallback")));
        }
    }

    #[test]
    fn webview2_missing_stops_before_the_window() {
        let mut m = Mock { no_webview2: true, ..Default::default() };
        launch(&mut m, &plan(&[]), false);
        assert!(!m.calls.iter().any(|c| c.starts_with("window")));
        assert_eq!(m.calls.last().unwrap(), "finish:20");
    }

    #[test]
    fn backend_spawns_before_webview2_and_window() {
        let mut m = Mock::default();
        launch(&mut m, &plan(&[]), false);
        let at = |name: &str| m.calls.iter().position(|c| c.starts_with(name)).unwrap();
        assert!(at("spawn") < at("webview2"));
        assert!(at("spawn") < at("window"));
        assert!(at("window") < at("hello"));
        // Handed off before anything starts: no backend at all.
        let mut m = Mock { handed_off: true, ..Default::default() };
        launch(&mut m, &plan(&[]), false);
        assert!(!m.calls.iter().any(|c| c == "spawn"));
    }

    #[test]
    fn no_hello_still_gives_23_after_an_early_spawn() {
        let mut m = Mock { backend: err(supervisor::exit::NO_HELLO), ..Default::default() };
        assert_eq!(launch(&mut m, &plan(&[]), false), 23);
        assert!(!m.calls.iter().any(|c| c == "navigate" || c == "release"));
    }

    #[test]
    fn static_ui_before_spawn_and_release_right_after_hello() {
        let mut m = Mock::default();
        launch(&mut m, &plan(&[]), false);
        let at = |name: &str| m.calls.iter().position(|c| c == name).unwrap();
        assert!(at("static") < at("spawn"));
        assert_eq!(at("release"), at("stage:hello") + 1);
        assert!(at("release") < at("navigate"));
        // A hand-off hello releases nothing: that page belongs to another Ducky.
        let mut m = Mock { backend: Some(Ok(hello(true))), ..Default::default() };
        launch(&mut m, &plan(&[]), false);
        assert!(!m.calls.iter().any(|c| c == "release"));
    }

    #[test]
    fn page_loads_on_env_ready_not_on_hello() {
        // Static UI served here: navigate as soon as the WebView2 is ready, before hello.
        assert!(should_navigate(true, false, true, false));
        // Not before the WebView2 (and its shim) is ready, and only once.
        assert!(!should_navigate(false, false, true, false));
        assert!(!should_navigate(true, true, true, true));
        // No static UI here: wait for hello, as before.
        assert!(!should_navigate(true, false, false, false));
        assert!(should_navigate(true, false, false, true));
    }

    #[test]
    fn back_never_returns_to_about_blank() {
        // The first about:blank load (the page host) goes through.
        assert!(!blocks_navigation(false, "about:blank"));
        // Once the app loaded, history back to it is cancelled; the app's own pages are not.
        assert!(blocks_navigation(true, "about:blank"));
        assert!(blocks_navigation(true, "About:Blank#x"));
        assert!(!blocks_navigation(true, "http://127.0.0.1:4199/"));
    }

    #[test]
    fn a_focus_window_opens_on_this_duckys_own_port() {
        let usual = "http://127.0.0.1:4199/?focus=plugin%3Abrowser%3Abrowser&title=Browser&wid=focus-abb7f7ffb4f0";
        // The last Ducky still holds 4199, so this one's page is on another port.
        assert_eq!(own_page(usual, 61933), usual.replace("4199", "61933"));
        assert_eq!(own_page(usual, 4199), usual);
        let other_ducky = "http://127.0.0.1:4199/remote-ducky/?direct=ducky&to=key-1&name=PC";
        assert_eq!(own_page(other_ducky, 61933), other_ducky.replace("4199", "61933"));
        // No port known yet, or a page that is not Ducky's: as it came.
        assert_eq!(own_page(usual, 0), usual);
        for other in ["http://127.0.0.1:8080/", "https://uefnducky.org/?focus=x"] {
            assert_eq!(own_page(other, 61933), other);
        }
    }

    #[test]
    fn whole_dist_falls_back_to_the_dist() {
        let dist = PathBuf::from("C:/no/such/dist");
        assert_eq!(ensure_with(Path::new("C:/no/Ducky-Backend.exe"), dist.clone()), dist);
        // A program that fails is no answer either.
        let fails = std::env::current_exe().unwrap();
        assert_eq!(ensure_with(&fails, dist.clone()), dist);
    }

    #[test]
    fn web_dist_layouts() {
        let base = std::env::temp_dir().join(format!("ducky-dist-{}", std::process::id()));
        let rel = Path::new("frontend/ui_web/web/dist");
        for layout in ["host/_internal", "_internal", "", "ducky_app"] {
            let _ = std::fs::remove_dir_all(&base);
            let dist = base.join(layout).join(rel);
            std::fs::create_dir_all(&dist).unwrap();
            std::fs::write(dist.join("index.html"), "<html>").unwrap();
            assert_eq!(web_dist(&base.join("UEFN-Ducky.exe")), Some(dist), "{layout}");
        }
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(web_dist(&base.join("UEFN-Ducky.exe")), None);
    }

    #[test]
    fn ui_dist_follows_the_version_the_root_hands_off_to() {
        let base = std::env::temp_dir().join(format!("ducky-uidist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let rel = Path::new("_internal/frontend/ui_web/web/dist");
        let (root, app_data) = (base.join("Programs/UEFN Ducky"), base.join("UEFN-Ducky"));
        let ver = version_folder(&app_data, "1.2.478");
        for d in [&root, &ver] {
            std::fs::create_dir_all(d.join(rel)).unwrap();
            std::fs::write(d.join(rel).join("index.html"), "<html>").unwrap();
            std::fs::write(d.join(crate::repoint::LAUNCHER_EXE), "MZ").unwrap();
        }
        let stub = root.join(crate::repoint::STUB_EXE);
        // No pointer: the root's own UI.
        assert_eq!(ui_dist(&stub, &app_data), Some(root.join(rel)));
        std::fs::write(
            app_data.join("versions/current.json"),
            r#"{"version":"1.2.478","dir":"versions/app-1.2.478"}"#,
        )
        .unwrap();
        assert_eq!(ui_dist(&stub, &app_data), Some(ver.join(rel)));
        // A backend in a version folder is that version: its own UI.
        let vstub = ver.join(crate::repoint::STUB_EXE);
        assert_eq!(ui_dist(&vstub, &app_data), Some(ver.join(rel)));
        // Hello's version picks its folder; unknown versions pick nothing.
        assert_eq!(hello_dist(&app_data, "1.2.478"), Some(ver.join(rel)));
        assert_eq!(hello_dist(&app_data, "1.2.999"), None);
        assert_eq!(hello_dist(&app_data, ""), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn contract_code_mapping() {
        for c in [0, 20, 21, 22, 23, 24] {
            assert_eq!(contract_code(c) as i32, c);
        }
        assert_eq!(contract_code(3), 24);
        assert_eq!(contract_code(-1), 24);
        assert_eq!(contract_code(window::EXIT_WEBVIEW2), 20);
    }

    #[test]
    fn direct_start_records_a_row_native_child_writes_the_ready_file() {
        let dir = std::env::temp_dir().join(format!("ducky-onready-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        on_ready(&dir, false, 42, 40, 900).unwrap();
        assert!(!ready_path(&dir, 42).exists(), "direct start: no ready file");
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("launcher/starts.json")).unwrap()).unwrap();
        let rows = v["starts"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0]["mode"].as_str(), rows[0]["painted_ms"].as_u64()), (Some("native"), Some(900)));
        on_ready(&dir, true, 43, 40, 900).unwrap();
        assert!(ready_path(&dir, 43).is_file(), "native_switch still gets its ready file");
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("launcher/starts.json")).unwrap()).unwrap();
        assert_eq!(v["starts"].as_array().unwrap().len(), 1, "native_switch records that start itself");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ready_file_shape() {
        let dir = std::env::temp_dir().join(format!("ducky-ready-{}", std::process::id()));
        write_ready(&dir, 42, 120, 480).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(ready_path(&dir, 42)).unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"window_ms": 120, "painted_ms": 480}));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
