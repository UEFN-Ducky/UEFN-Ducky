//! Ducky updates itself (`frontend/update_swap.py`: `_loop`, `check_soon`,
//! `check_and_stage`, `failure_message`, `switch`, `_relaunch`, `_stop_chats`, `apply_now`;
//! `frontend/app_versions.py`: `own_start_env`, `start_dir`, `start_detached`).
//!
//! A task checks the feed soon after start and every 30 minutes, gets a newer version
//! ready ([`super::stage`]), then switches once nothing would be cut off
//! ([`super::swap::idle_reasons`]). The switch stops the running chats (their turns are
//! saved), writes the handover, starts the new version with `--after-update <pid>` and
//! closes this backend: a `quit` event tells the launcher the exit is no crash.
//!
//! This loop is the only updater: there is no Python one to hand it to. Window placement
//! (maximized) is the launcher's, so the handover says only hidden or not: the window's own
//! word ([`window_hidden`]), or its page's report.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::Notify;

use super::fetch::{Fail, Plan};
use super::stage::{prune, stage, Job};
use super::swap::{self, idle_reasons, next_check, settle_after, work_reasons, Busy, CHECK_AFTER_START_S, IDLE_TICK_S};
use super::versions::{is_ready, Versions, APP_EXE};
use super::{allowed, check, download_word, refused, set, stopped, update_base, wait_word, STATE};
use crate::agent::turn::state::RUNS;
use crate::api::site::app_version;
use crate::api::Api;
use crate::store::now;
use crate::store::pyjson::{pystr, truthy};

/// Downloads that failed this many times in a row bring back the Setup popup.
pub const FAILURES_FOR_SETUP: u32 = 2;
const SCHEDULE_MARGIN_S: f64 = 5.0 * 60.0;
const REMOTE_RECENT_S: f64 = 10.0 * 60.0;
/// A stopped chat finishes its current tool and saves its turn; past this it is cut off.
const CHAT_STOP_WAIT: Duration = Duration::from_secs(10);
pub const SWITCHED_FROM_ENV: &str = "UEFN_DUCKY_SWITCHED_FROM";
const LAUNCHER_ENV: &str = "UEFN_DUCKY_LAUNCHER_EXE";
/// What Ducky-Launcher.exe sets for its own backend: a version started on its own must not
/// inherit them, or it takes itself for a launcher's backend and never starts its own.
const LAUNCHER_CHILD_ENV: [&str; 3] = ["UEFN_DUCKY_NATIVE_CHILD", "UEFN_DUCKY_BACKEND_EXE", "UEFN_DUCKY_BACKEND_UI_PORT"];
/// This start's no-GPU drawing is not the next one's (`busy_pc.without_software`).
const WEBVIEW_ARGS_ENV: &str = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS";
const SOFTWARE_ARG: &str = "--disable-gpu";
pub const AFTER_UPDATE_ARG: &str = "--after-update";
pub const BACKGROUND_ARG: &str = "--background";

/// The loop was asked to start here (once per backend).
static ASKED: AtomicBool = AtomicBool::new(false);
/// The loop runs (`update_swap._thread`).
pub static RUNNING: AtomicBool = AtomicBool::new(false);
static WAKE: Notify = Notify::const_new();
static CHECK_NOW: AtomicBool = AtomicBool::new(false);
/// The main window is in the tray, as the window itself said last.
static IN_TRAY: AtomicBool = AtomicBool::new(false);

/// The window went to the tray, started there, or came back (`__window_hidden`). A Ducky that
/// started in the tray has no page: nothing polls the status that starts the updater, and
/// nothing reports an idle window. Until somebody opened it, it never looked for an update
/// and the chats an update had stopped didn't go on.
pub fn window_hidden(api: &Arc<Api>, hidden: bool) {
    IN_TRAY.store(hidden, Ordering::SeqCst);
    if hidden {
        ensure_started(api);
    }
}

/// The main window is in the tray: nobody looks at it.
pub fn in_tray() -> bool {
    IN_TRAY.load(Ordering::SeqCst)
}

/// `failure_message`: what the update row says when a download stopped.
pub fn failure_message(fail: &Fail) -> String {
    let raw: String = fail.to_string().chars().take(160).collect();
    match fail.retryable() {
        true => format!("The connection to the update server kept dropping. Ducky keeps what it got and tries again in {} minutes. ({raw})", (swap::RETRY_FAILED_S / 60.0) as u64),
        false => fail.to_string().chars().take(300).collect(),
    }
}

/// `launcher_exe`: the UEFN-Ducky.exe that was started before any hand-off.
fn launcher_exe() -> PathBuf {
    let named = std::env::var(LAUNCHER_ENV).ok().map(|raw| raw.trim().to_string()).filter(|raw| !raw.is_empty()).map(PathBuf::from);
    let exe = named.or_else(|| std::env::current_exe().ok()).unwrap_or_else(|| PathBuf::from(APP_EXE));
    match exe.file_name().is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case(APP_EXE)) {
        true => exe,
        false => exe.with_file_name(APP_EXE), // Ducky-Launcher.exe or Ducky-Backend.exe: its sibling
    }
}

fn versions(api: &Api) -> Versions {
    Versions::of(api.repos.data_dir())
}

/// What a start of another version is: its program, arguments, folder and environment.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub exe: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub set: Vec<(String, String)>,
    pub remove: Vec<String>,
}

/// `own_start_env`, `start_dir` and `_relaunch`'s arguments: start `exe` (the version
/// `from` switches away from, None for a restart of this one) after this process `pid`.
pub fn launch(exe: &Path, versions: &Versions, from: Option<&str>, hidden: bool, pid: u32, webview_args: Option<&str>, launcher: &Path) -> Launch {
    let mut args = vec![AFTER_UPDATE_ARG.to_string(), pid.to_string()];
    if hidden {
        // In the tray now: the next Ducky starts there too.
        args.push(BACKGROUND_ARG.into());
    }
    // Never inside a version folder, which Windows then refuses to rename.
    let cwd = match exe.starts_with(&versions.root) {
        true => versions.root.parent().unwrap_or(&versions.root).to_path_buf(),
        false => exe.parent().unwrap_or(Path::new(".")).to_path_buf(),
    };
    let mut set = vec![(LAUNCHER_ENV.to_string(), launcher.to_string_lossy().to_string())];
    let mut remove: Vec<String> = LAUNCHER_CHILD_ENV.iter().map(|name| name.to_string()).chain(["UEFN_DUCKY_NO_NATIVE".to_string()]).collect();
    if let Some(given) = webview_args {
        let rest: Vec<&str> = given.split_whitespace().filter(|arg| *arg != SOFTWARE_ARG).collect();
        match rest.is_empty() {
            true => remove.push(WEBVIEW_ARGS_ENV.into()),
            false => set.push((WEBVIEW_ARGS_ENV.into(), rest.join(" "))),
        }
    }
    if let Some(from) = from {
        set.push((SWITCHED_FROM_ENV.into(), from.into()));
    }
    Launch { exe: exe.to_path_buf(), args, cwd, set, remove }
}

/// Starting a process and ending this one: tests give their own.
pub trait Seam: Send + Sync {
    /// `start_detached`: start it on its own, outliving this process.
    fn start(&self, launch: &Launch) -> bool;
    /// This run's `boot.json` says `handoff`: the next start reads no crash and no
    /// `app_unclean_exit` (Dec 11 2026: 18 on 16 PCs, a release day of 26 updates).
    fn handed_off(&self);
    fn exit(&self);
}

/// The switch's last steps: the run is marked handed off before the process ends, as
/// Python's swap did (`update_swap` and `boot_report.mark`).
fn finish_switch(seam: &dyn Seam) {
    seam.handed_off();
    seam.exit();
}

pub struct Real;

impl Seam for Real {
    #[allow(clippy::disallowed_methods)] // a spawn returns at once
    fn start(&self, launch: &Launch) -> bool {
        #[cfg(windows)]
        const TRIES: [u32; 2] = [0x0100_0000, 0]; // CREATE_BREAKAWAY_FROM_JOB first
        #[cfg(not(windows))]
        const TRIES: [u32; 1] = [0];
        TRIES.iter().any(|_extra| {
            let mut command = std::process::Command::new(&launch.exe);
            command.args(&launch.args).current_dir(&launch.cwd).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            for name in &launch.remove {
                command.env_remove(name);
            }
            command.envs(launch.set.iter().map(|(k, v)| (k, v)));
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(0x0000_0200 | 0x0000_0008 | _extra); // NEW_PROCESS_GROUP | DETACHED
            }
            command.spawn().is_ok()
        })
    }

    fn handed_off(&self) {
        crate::api::reports::boot::mark("handoff", "");
    }

    fn exit(&self) {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{}", json!({"t": "event", "name": "quit", "data": {"reason": "update"}}));
        let _ = out.flush();
        std::process::exit(0);
    }
}

/// `_running_chats`: running chats a switch carries (`conv_id`, `mode`, `model`), and how
/// many team chats run (a team chat can't be continued: it holds the switch).
async fn running_chats(api: &Api) -> (Vec<Value>, usize) {
    let (mut carried, mut teams) = (Vec::new(), 0);
    for conv_id in RUNS.running() {
        let chat = crate::agent::plans::team::chat(api, &conv_id).await.unwrap_or(Value::Null);
        if truthy(&chat["is_group"]) {
            teams += 1;
            continue;
        }
        let said = |key: &str| chat.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        carried.push(json!({"conv_id": conv_id, "mode": said("mode"), "model": said("model")}));
    }
    (carried, teams)
}

fn main_hidden(windows: &[(String, swap::Window)]) -> bool {
    IN_TRAY.load(Ordering::SeqCst) || windows.iter().any(|(name, row)| name == "main" && !row.visible)
}

/// What the other services say for `work_reasons` and `idle_reasons`, with the chats a
/// switch would carry.
async fn busy(api: &Arc<Api>, windows: &[(String, swap::Window)]) -> (Busy, Vec<Value>) {
    let (carried, teams) = running_chats(api).await;
    let data_dir = api.repos.data_dir().to_path_buf();
    let workflow = tokio::task::spawn_blocking(move || crate::workflows::runner::live_runs::runs(&data_dir, "").iter().any(|run| run["state"] == "started")).await.ok();
    let due = crate::workflows::scheduler::due_within(api, SCHEDULE_MARGIN_S).await.ok().map(|due| due.into_iter().next());
    // ponytail: the phone's link report through presence's probe, its only reader yet.
    let report = crate::panel_rest::presence::probe(api, "state", &Value::Null).await["report"].clone();
    let at = report["at"].as_f64().unwrap_or(0.0);
    let remote = ["connecting", "connected", "open"].contains(&report["state"].as_str().unwrap_or_default()) && now() - at < REMOTE_RECENT_S;
    let busy = Busy {
        team_chats: Some(teams),
        chats: Some(carried.len()),
        workflow_running: workflow,
        terminals: crate::terminals::manager::MANAGER.list().len(),
        due_soon: due,
        remote_connected: remote,
        hidden: main_hidden(windows),
    };
    (busy, carried)
}

/// `idle_reasons` now (empty: it may switch).
pub async fn waiting_for(api: &Arc<Api>) -> Vec<String> {
    let windows = swap::fresh(now());
    idle_reasons(&busy(api, &windows).await.0, &windows, super::STARTED.elapsed().as_secs_f64())
}

/// `_stop_chats`: stop the running chats so their turns are saved; the new version
/// continues them.
async fn stop_chats(chats: &[Value]) {
    let ids: Vec<String> = chats.iter().map(|chat| pystr(&chat["conv_id"])).collect();
    for id in &ids {
        RUNS.cancel(id, false);
    }
    let deadline = Instant::now() + CHAT_STOP_WAIT;
    while Instant::now() < deadline && ids.iter().any(|id| RUNS.is_running(id)) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// `_relaunch`: start `exe` (`version`, or this one again when None) and close this backend.
async fn relaunch(api: &Arc<Api>, seam: &dyn Seam, exe: &Path, version: Option<&str>) -> Value {
    let windows = swap::fresh(now());
    let hidden = main_hidden(&windows);
    let (_, chats) = busy(api, &windows).await;
    stop_chats(&chats).await;
    let versions = versions(api);
    let handover = json!({"hidden": hidden, "maximized": false, "from": app_version(), "chats": chats});
    {
        let versions = versions.clone();
        #[allow(clippy::disallowed_methods)] // inside spawn_blocking
        let _ = tokio::task::spawn_blocking(move || versions.write_handover(&handover)).await;
    }
    let launcher = launcher_exe();
    let webview = std::env::var(WEBVIEW_ARGS_ENV).ok();
    let start = launch(exe, &versions, version.map(|_| app_version()), hidden, std::process::id(), webview.as_deref(), &launcher);
    if !seam.start(&start) {
        if let Some(version) = version {
            refused(false);
            stopped(api, "update_switch.refused.start_failed", version).await;
        }
        let api = Arc::clone(api);
        tokio::spawn(async move { continue_chats(&api, chats).await });
        return json!({"ok": false, "error": format!("{} could not be started.", version.unwrap_or(app_version()))});
    }
    if let Some(version) = version {
        let (versions, version, installed_dir) = (versions.clone(), version.to_string(), launcher.parent().map(Path::to_path_buf).unwrap_or_default());
        let _ = tokio::task::spawn_blocking(move || versions.write_current(&version, "", &installed_dir)).await;
        set("switching", None, String::new());
    }
    eprintln!("switching to {}", version.unwrap_or("this version again"));
    crate::terminals::manager::MANAGER.shutdown_all(api);
    finish_switch(seam);
    json!({"ok": true})
}

/// The person asked for a restart of this version: as a switch, running chats go on after it.
pub async fn restart(api: &Arc<Api>, seam: &dyn Seam) -> Value {
    relaunch(api, seam, &launcher_exe(), None).await
}

/// Why `switch_target` refused a version.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Refused {
    /// Its folder isn't there or isn't complete.
    NotReady,
    /// It was rolled back from (its backend missed the hello) or failed to start too often.
    MarkedBad,
    /// It failed to start before; this refusal marks it bad.
    FailedStarts,
}

impl Refused {
    /// `update_switch.refused.<word>`.
    pub fn word(self) -> &'static str {
        match self {
            Refused::NotReady => "not_ready",
            Refused::MarkedBad => "marked_bad",
            Refused::FailedStarts => "failed_starts",
        }
    }

    /// The version can't be used again: the update row offers the web Setup.
    pub fn bad(self) -> bool {
        self != Refused::NotReady
    }

    /// What the update row says.
    pub fn message(self, version: &str) -> String {
        match self {
            Refused::NotReady | Refused::MarkedBad => format!("{version} isn't ready."),
            Refused::FailedStarts => format!("{version} didn't start before."),
        }
    }
}

/// `switch`'s checks: `version`'s folder when it is ready, not bad, and has not failed
/// to start too often (that start is counted). Blocking.
pub fn switch_target(versions: &Versions, version: &str) -> Result<PathBuf, Refused> {
    let folder = versions.version_dir(version);
    if versions.is_bad(version) {
        return Err(Refused::MarkedBad);
    }
    if !is_ready(&folder) {
        return Err(Refused::NotReady);
    }
    if !versions.record_start(version) {
        return Err(Refused::FailedStarts);
    }
    Ok(folder.join(APP_EXE))
}

/// `switch`: close this version and start `version` where the window was.
pub async fn switch(api: &Arc<Api>, seam: &dyn Seam, version: &str) -> Value {
    let (versions, wanted) = (versions(api), version.to_string());
    #[allow(clippy::disallowed_methods)] // inside spawn_blocking
    let target = tokio::task::spawn_blocking(move || switch_target(&versions, &wanted)).await.unwrap_or(Err(Refused::NotReady));
    match target {
        Ok(exe) => relaunch(api, seam, &exe, Some(version)).await,
        Err(why) => {
            let error = why.message(version);
            if why == Refused::FailedStarts {
                set("failed", None, error.trim_end_matches('.').to_string());
            }
            refused(why.bad());
            stopped(api, &format!("update_switch.refused.{}", why.word()), version).await;
            json!({"ok": false, "error": error})
        }
    }
}

/// `apply_now`'s gate: the version to switch to, or why not.
pub fn apply_gate(phase: &str, version: &str, busy: Vec<String>) -> Result<String, Value> {
    if phase != "ready" || version.is_empty() {
        return Err(json!({"ok": false, "error": "No update is ready yet."}));
    }
    if !busy.is_empty() {
        return Err(json!({"ok": false, "error": format!("Waits for: {}", busy.join(", ")), "waiting_for": busy}));
    }
    Ok(version.to_string())
}

/// `apply_now`: the person asked to update now; it switches unless that would cut off
/// running work (running chats carry over).
pub async fn apply_now(api: &Arc<Api>, seam: &dyn Seam) -> Value {
    let (phase, version) = {
        let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        (state.phase, state.version.clone())
    };
    let windows = swap::fresh(now());
    let reasons = work_reasons(&busy(api, &windows).await.0, &windows);
    if let (Some(first), "ready", false) = (reasons.first(), phase, version.is_empty()) {
        stopped(api, &format!("update_switch.postponed.{}", wait_word(first)), &version).await;
    }
    match apply_gate(phase, &version, reasons) {
        Ok(version) => switch(api, seam, &version).await,
        Err(gate) => gate,
    }
}

/// `check_and_stage`: ask the feed and get its newer version ready.
pub async fn check_and_stage(api: &Arc<Api>) -> bool {
    let versions = versions(api);
    let Some(update) = check(api).await else {
        let quiet = STATE.lock().unwrap_or_else(|e| e.into_inner()).error.is_empty();
        if quiet {
            let _ = tokio::task::spawn_blocking(move || prune(&versions, app_version())).await;
        }
        return false;
    };
    let version = pystr(&update["version"]).trim().to_string();
    // A version rolled back from (its backend missed the hello) is never fetched again.
    if versions.is_bad(&version) {
        refused(true);
        stopped(api, "update_switch.refused.marked_bad", &version).await;
        return false;
    }
    set("downloading", Some(version.clone()), String::new());
    super::progress(0, 0);
    let base = update_base(api).await.unwrap_or_default();
    #[allow(clippy::disallowed_methods)] // inside spawn_blocking
    let key = tokio::task::spawn_blocking(super::sign::pinned_key).await.unwrap_or_default();
    let running = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    let installed = launcher_exe().parent().map(Path::to_path_buf);
    let progress = |done: u64, total: u64| super::progress(done, total);
    let job = Job { api: Some(api), versions: &versions, base_url: &base, key: &key, sources: running.into_iter().chain(installed).collect(), plan: Plan::background(), progress: Some(&progress) };
    match stage(&job, &update).await {
        Ok(_) => {
            set("ready", None, String::new());
            super::failed(None);
            let versions = versions.clone();
            let _ = tokio::task::spawn_blocking(move || prune(&versions, app_version())).await;
            true
        }
        Err(error) => {
            eprintln!("update {version} did not download: {error}");
            stopped(api, &format!("update_download.{}", download_word(&error)), &version).await;
            // A try that moved the download forward resumes in a few minutes: only tries
            // that got nothing count toward bringing back Setup.
            super::failed(Some(error));
            false
        }
    }
}

/// `continue_chats`: continue the chats a switch stopped (the new version after a switch,
/// or this one when the switch failed).
async fn continue_chats(api: &Arc<Api>, chats: Vec<Value>) {
    for chat in chats {
        let conv_id = pystr(&chat["conv_id"]);
        if conv_id.is_empty() {
            continue;
        }
        let mode = Some(pystr(&chat["mode"])).filter(|m| !m.is_empty()).unwrap_or_else(|| "agent".into());
        if let Err(error) = crate::panel_chats::send::continue_after_update(api, &conv_id, &mode).await {
            eprintln!("chat {conv_id} did not continue after the update: {error}");
        }
    }
}

/// Start the background updater once (installed copies only), and continue the chats the
/// previous version stopped for its switch: the page's first status poll means the panel is
/// up, or the window says it stays in the tray ([`window_hidden`]).
pub fn ensure_started(api: &Arc<Api>) {
    if ASKED.swap(true, Ordering::SeqCst) {
        return;
    }
    let api = Arc::clone(api);
    tokio::spawn(async move {
        let versions = versions(&api);
        #[allow(clippy::disallowed_methods)] // inside spawn_blocking
        let chats = tokio::task::spawn_blocking(move || versions.take_handover_chats()).await.unwrap_or_default();
        continue_chats(&api, chats).await;
        if !allowed(&api).await {
            return;
        }
        set("idle", None, String::new());
        RUNNING.store(true, Ordering::SeqCst);
        run(api).await;
    });
}

async fn rest(seconds: f64) -> bool {
    tokio::time::timeout(Duration::from_secs_f64(seconds), WAKE.notified()).await.is_ok()
}

/// `_loop`.
async fn run(api: Arc<Api>) {
    rest(CHECK_AFTER_START_S).await;
    let mut due = 0.0;
    loop {
        let at = now();
        if at >= due || CHECK_NOW.swap(false, Ordering::SeqCst) {
            check_and_stage(&api).await;
            let failed = STATE.lock().unwrap_or_else(|e| e.into_inner()).phase == "failed";
            due = next_check(at, failed);
        }
        let (phase, version) = {
            let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
            (state.phase, state.version.clone())
        };
        if phase == "ready" && !version.is_empty() {
            match waiting_for(&api).await.first() {
                None => {
                    switch(&api, &Real, &version).await;
                }
                Some(first) => stopped(&api, &format!("update_switch.postponed.{}", wait_word(first)), &version).await,
            }
        }
        let before = Instant::now();
        if !rest(IDLE_TICK_S).await {
            let settle = settle_after(before.elapsed().as_secs_f64());
            if settle > 0.0 {
                rest(settle).await;
            }
        }
    }
}

/// `check_soon`: Settings' Check for updates runs the next check now. False when the loop
/// does not run here.
pub fn check_soon() -> bool {
    if !RUNNING.load(Ordering::SeqCst) {
        return false;
    }
    CHECK_NOW.store(true, Ordering::SeqCst);
    WAKE.notify_one();
    true
}

#[cfg(test)]
mod tests {
    use super::super::versions::tests::{ready, temp};
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        started: Mutex<Vec<Launch>>,
        refuse: bool,
        steps: Mutex<Vec<&'static str>>,
    }

    impl Seam for Fake {
        fn start(&self, launch: &Launch) -> bool {
            self.started.lock().unwrap().push(launch.clone());
            !self.refuse
        }

        fn handed_off(&self) {
            self.steps.lock().unwrap().push("handed_off");
        }

        fn exit(&self) {
            self.steps.lock().unwrap().push("exit");
        }
    }

    #[test]
    fn a_switch_marks_the_run_handed_off_before_it_exits() {
        let fake = Fake::default();
        finish_switch(&fake);
        assert_eq!(*fake.steps.lock().unwrap(), ["handed_off", "exit"]);
    }

    /// The updater waits less for a window in the tray and starts the next version there. A
    /// Ducky that started in the tray has no page that says so: the window's word counts.
    #[test]
    fn a_window_in_the_tray_is_hidden_with_or_without_a_page() {
        let page = |visible| vec![("main".to_string(), swap::Window { at: 0.0, visible, idle_s: 0.0, dirty: 0, jobs: Vec::new() })];
        assert!(!main_hidden(&[]) && !main_hidden(&page(true)) && main_hidden(&page(false)));
        IN_TRAY.store(true, Ordering::SeqCst);
        let (no_page, stale) = (main_hidden(&[]), main_hidden(&page(true)));
        IN_TRAY.store(false, Ordering::SeqCst);
        assert!(no_page && stale);
    }

    #[test]
    fn a_version_not_ready_bad_or_that_failed_to_start_is_refused() {
        let versions = temp("switch");
        assert_eq!(switch_target(&versions, "2.0.0").unwrap_err(), Refused::NotReady);
        ready(&versions.next(), "2.0.0");
        assert_eq!(switch_target(&versions, "2.0.0").unwrap(), versions.next().join(APP_EXE));
        assert!(switch_target(&versions, "2.0.0").is_ok(), "a second start that never reached ready");
        assert_eq!(switch_target(&versions, "2.0.0").unwrap_err(), Refused::FailedStarts);
        assert_eq!(switch_target(&versions, "2.0.0").unwrap_err(), Refused::MarkedBad, "now it is bad");
        let _ = std::fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn a_refusal_says_the_same_words_and_names_its_why() {
        assert_eq!(Refused::NotReady.message("2.0.0"), "2.0.0 isn't ready.");
        assert_eq!(Refused::MarkedBad.message("2.0.0"), "2.0.0 isn't ready.");
        assert_eq!(Refused::FailedStarts.message("2.0.0"), "2.0.0 didn't start before.");
        let words: Vec<&str> = [Refused::NotReady, Refused::MarkedBad, Refused::FailedStarts].iter().map(|why| why.word()).collect();
        assert_eq!(words, ["not_ready", "marked_bad", "failed_starts"]);
        // Only a version that can't be used again offers the web Setup at once.
        assert!(!Refused::NotReady.bad() && Refused::MarkedBad.bad() && Refused::FailedStarts.bad());
    }

    #[test]
    fn apply_now_waits_for_named_work() {
        assert_eq!(apply_gate("idle", "2.0.0", vec![]).unwrap_err()["error"], "No update is ready yet.");
        assert_eq!(apply_gate("ready", "", vec![]).unwrap_err()["error"], "No update is ready yet.");
        let busy = apply_gate("ready", "2.0.0", vec!["1 terminal open".into(), "a workflow running".into()]).unwrap_err();
        assert_eq!(busy, json!({"ok": false, "error": "Waits for: 1 terminal open, a workflow running", "waiting_for": ["1 terminal open", "a workflow running"]}));
        assert_eq!(apply_gate("ready", "2.0.0", vec![]).unwrap(), "2.0.0");
    }

    #[test]
    fn a_switch_starts_the_new_version_on_its_own_and_never_a_real_process_in_tests() {
        let versions = temp("launch");
        let exe = versions.next().join(APP_EXE);
        let launcher = PathBuf::from("C:/Programs/UEFN Ducky/UEFN-Ducky.exe");
        let start = launch(&exe, &versions, Some("1.0.0"), true, 42, Some("--disable-gpu --foo"), &launcher);
        assert_eq!(start.args, ["--after-update", "42", "--background"]);
        assert_eq!(start.cwd, versions.root.parent().unwrap());
        assert!(start.set.contains(&(SWITCHED_FROM_ENV.into(), "1.0.0".into())) && start.set.contains(&(WEBVIEW_ARGS_ENV.into(), "--foo".into())));
        assert!(start.set.contains(&(LAUNCHER_ENV.into(), launcher.to_string_lossy().to_string())));
        assert!(LAUNCHER_CHILD_ENV.iter().all(|name| start.remove.contains(&name.to_string())));
        let restart = launch(&launcher, &versions, None, false, 7, Some("--disable-gpu"), &launcher);
        assert_eq!((restart.args.len(), restart.cwd.as_path()), (2, launcher.parent().unwrap()));
        assert!(restart.remove.contains(&WEBVIEW_ARGS_ENV.to_string()) && !restart.set.iter().any(|(name, _)| name == SWITCHED_FROM_ENV));

        let fake = Fake { refuse: true, ..Fake::default() };
        assert!(!fake.start(&start) && fake.started.lock().unwrap().len() == 1);
        let _ = std::fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn a_failed_download_says_why_in_plain_words() {
        assert!(failure_message(&Fail::Read("reset".into())).starts_with("The connection to the update server kept dropping."));
        assert!(failure_message(&Fail::Read("reset".into())).contains("tries again in 5 minutes"));
        assert_eq!(failure_message(&Fail::Http(404)), Fail::Http(404).to_string());
    }
}
