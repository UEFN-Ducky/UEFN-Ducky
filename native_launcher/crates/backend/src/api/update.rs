//! Is there a newer version (`frontend/version_check.py`: `get_app_update_status`;
//! `frontend/update_swap.py`: `status`, `check_and_stage`'s check; `frontend/updater.py`:
//! `linux_update_status`, `pick_asset`, `get_update_progress`), and the network test.
//!
//! The background updater ([`switch`]) gets a found version ready ([`stage`]) and switches
//! to it once nothing would be cut off ([`swap`]). It runs only where the launcher names
//! this backend the updater; elsewhere a copy past its start grace says its background
//! updater is not running, which offers Setup, as Python does for a copy whose updater
//! never started.

#[path = "update_fetch.rs"]
pub mod fetch;
pub mod network;
#[path = "update_setup.rs"]
pub mod setup;
#[path = "update_sign.rs"]
pub mod sign;
#[path = "update_stage.rs"]
pub mod stage;
#[path = "update_swap.rs"]
pub mod swap;
#[path = "update_switch.rs"]
pub mod switch;
#[path = "update_unix.rs"]
pub mod unix;
#[path = "update_versions.rs"]
pub mod versions;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use reqwest::Url;
use serde_json::{json, Map, Value};

use super::app_info::notes::{self, newer, parse_version, stripped};
use super::app_info::{feed, get_install_info, keep_notes, kept_notes, update_base};
use super::site::{app_version, resolve_base_url, DEFAULT_BASE_URL};
use super::usage::track;
use super::usage::words::code_of;
use super::Api;
use crate::store::pyjson::truthy;
use crate::store::{kv, now};

type Fields = Map<String, Value>;

/// The background updater gets this long to start before the update check calls it missing.
const NOT_RUNNING_AFTER: Duration = Duration::from_secs(5 * 60);
/// The new version shows "Updated to ..." this long after a switch.
const UPDATED_NOTE: Duration = Duration::from_secs(10 * 60);
const SWITCHED_FROM: &str = "UEFN_DUCKY_SWITCHED_FROM";
const META_RECOVERED: &str = "usage.update_check_recovered";
/// Failed tries in a row (a download or a switch) before the update row offers the web Setup.
pub const OFFER_SETUP_AFTER: u32 = 3;

/// The update row: `off` until the updater starts or a check ran here, then `checking`,
/// `idle`, `downloading`, `ready`, `failed` and `switching`.
struct State {
    phase: &'static str,
    version: String,
    error: String,
    done: u64,
    total: u64,
    /// Downloads in a row that got nothing.
    failures: u32,
    /// Tries in a row that ended without an update: a failed download or a refused switch.
    tries: u32,
    /// The version it tried to switch to is marked bad.
    bad: bool,
}

static STATE: Mutex<State> = Mutex::new(State { phase: "off", version: String::new(), error: String::new(), done: 0, total: 0, failures: 0, tries: 0, bad: false });
/// The update stops already counted this run, as `code@version`: a switch that waits is
/// asked again every few seconds.
static STOPS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// When this backend started (`serve` reads it first).
pub static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);
/// This session's first `update.check` was counted.
static COUNTED: AtomicBool = AtomicBool::new(false);
/// This session's checks: how many ended, and whether one failed since the last that worked.
static CHECKS: AtomicU32 = AtomicU32::new(0);
static CHECK_FAILED: AtomicBool = AtomicBool::new(false);
/// Update checks in a row that found no network at all.
static NO_NETWORK: AtomicU32 = AtomicU32::new(0);
/// So many checks in a row without a network are counted as one failure.
const NO_NETWORK_COUNTS: u32 = 3;
/// The (what, stage) failures to reach the site this session already counted.
static NET_FAILS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn set(phase: &'static str, version: Option<String>, error: String) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.phase = phase;
    state.error = error;
    if let Some(version) = version {
        state.version = version;
    }
}

/// A download's packed bytes done of its total.
fn progress(done: u64, total: u64) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    (state.done, state.total) = (done, total);
}

/// How one try at updating ended.
enum Ended {
    /// The new version is downloaded and ready.
    Staged,
    /// The download stopped, with why.
    DownloadFailed(String),
    /// The switch was refused; `bad` when its version is marked bad.
    Refused { bad: bool },
}

/// `ended` on the update row: a try that moved the download forward does not count toward
/// bringing back Setup, every try that ended without an update counts toward the web Setup
/// offer, and one that worked clears both.
fn record(state: &mut State, ended: Ended) {
    match ended {
        Ended::Staged => (state.failures, state.tries, state.bad) = (0, 0, false),
        Ended::DownloadFailed(error) => {
            state.failures += u32::from(state.done == 0);
            state.tries += 1;
            state.phase = "failed";
            state.error = error;
        }
        Ended::Refused { bad } => {
            state.tries += 1;
            state.bad |= bad;
        }
    }
}

/// A download ended: `None` it worked, else why it stopped.
fn failed(error: Option<String>) {
    let ended = error.map_or(Ended::Staged, Ended::DownloadFailed);
    record(&mut STATE.lock().unwrap_or_else(|e| e.into_inner()), ended);
}

/// A switch was refused: one more failed try (`bad`: its version is marked bad).
fn refused(bad: bool) {
    record(&mut STATE.lock().unwrap_or_else(|e| e.into_inner()), Ended::Refused { bad });
}

/// `update_download.<why>`: what a download's error reads as. The disk ran full, the
/// update didn't check out (its signature, hashes or file list), or anything else.
pub fn download_word(error: &str) -> &'static str {
    const FULL: [&str; 6] = ["not enough space", "no space left", "disk full", "disk is full", "(os error 112)", "(os error 28)"];
    const CHECK: [&str; 6] = ["signature", "did not match its hash", "is not signed by", "file list", "unknown packing", "the update has no "];
    let lower = error.to_lowercase();
    match () {
        _ if FULL.iter().any(|word| lower.contains(word)) => "disk_full",
        _ if CHECK.iter().any(|word| lower.contains(word)) => "check_failed",
        _ => "failed",
    }
}

/// `update_switch.postponed.<why>`: the first of `idle_reasons`' reasons as one word.
pub fn wait_word(reason: &str) -> &'static str {
    let reason = reason.to_lowercase();
    let has = |word: &str| reason.contains(word);
    match () {
        _ if has("team chat") => "team_chat",
        _ if has("starting soon") || has("scheduled") => "scheduled",
        _ if has("workflow") => "workflow",
        _ if has("terminal") => "terminal",
        _ if has("unsaved") => "unsaved",
        _ if has("chat") => "chat",
        _ if has("phone or another pc") => "remote",
        _ if has("not answering") => "window",
        _ if has("using ducky") => "in_use",
        _ => "other",
    }
}

/// The `error.code` row of an update that stopped: `code` is `update_download.<why>`,
/// `update_switch.postponed.<why>` or `update_switch.refused.<why>`, `version` the one
/// this PC runs now.
pub fn stop_row(code: &str) -> Fields {
    let kind = if code.starts_with("update_switch.postponed.") { "busy" } else { "other" };
    let row = json!({"code": code, "where": "other", "kind": kind, "version": app_version()});
    row.as_object().cloned().unwrap_or_default()
}

/// True the first time this run that `code` stopped the update to `target`.
fn first_stop(code: &str, target: &str) -> bool {
    let key = format!("{code}@{target}");
    let mut counted = STOPS.lock().unwrap_or_else(|e| e.into_inner());
    if counted.contains(&key) {
        return false;
    }
    counted.push(key);
    true
}

/// Count where the update to `target` stopped: one row per ending and version a run.
/// A finished update is counted at the next start (`update.installed`).
pub async fn stopped(api: &Api, code: &str, target: &str) {
    if first_stop(code, target) {
        track(api, "error.code", &stop_row(code)).await;
    }
}

/// `update_swap.status`: a start that came from a switch says so for a while.
fn shown(state: &State, switched_from: &str, up: Duration) -> Value {
    // `offer_setup`: updating keeps failing here, so the row offers the web Setup.
    let offer = state.tries >= OFFER_SETUP_AFTER || state.bad;
    let mut out = json!({"phase": state.phase, "version": state.version, "done": state.done, "total": state.total, "error": state.error, "failures": state.failures, "offer_setup": offer});
    if !switched_from.is_empty() && ["off", "idle", "checking"].contains(&state.phase) && up < UPDATED_NOTE {
        out["phase"] = "updated".into();
        out["version"] = app_version().into();
        out["previous"] = switched_from.into();
    }
    out
}

fn status() -> Value {
    let switched_from = std::env::var(SWITCHED_FROM).unwrap_or_default();
    shown(&STATE.lock().unwrap_or_else(|e| e.into_inner()), switched_from.trim(), STARTED.elapsed())
}

pub async fn get_auto_update_status(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    switch::ensure_started(&api);
    let mut out = status();
    if out["phase"] == "ready" {
        out["waiting_for"] = switch::waiting_for(&api).await.into();
    }
    Ok(out)
}

/// `report_update_ui`: a window's word on whether Ducky is in use.
pub async fn report_update_ui(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    switch::ensure_started(&api);
    swap::report(args.get("state").and_then(Value::as_object).unwrap_or(&Map::new()), now());
    Ok(Value::Null)
}

/// `apply_auto_update_now`: the person's Update now.
pub async fn apply_auto_update_now(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(switch::apply_now(&api, &switch::Real).await)
}

/// Settings' Check for updates: the state as it is, and a check started now.
pub async fn check_auto_update_now(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let before = status();
    if !switch::check_soon() && allowed(&api).await {
        tokio::spawn(async move { check(&api).await });
    }
    Ok(before)
}

/// `get_update_progress`: the Setup download's progress.
pub async fn get_update_progress(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(setup::snapshot())
}

/// `apply_update`: download (or reuse) Setup, check it, start it silently, and close once
/// the install is under way.
pub async fn apply_update(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    // A Mac's app updates as Linux's AppImage does: from the feed's `app` asset.
    let status = if cfg!(target_os = "macos") { linux_status(&api, "app", None).await } else { update_status(&api, &Value::Null).await };
    let places = setup::places(&api).await;
    Ok(setup::apply(Some(&api), Arc::new(setup::Real), &status, &places).await)
}

/// `cancel_update`.
pub async fn cancel_update(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(setup::cancel())
}

/// `launch_uninstall`: open UEFN Ducky's own uninstaller.
pub async fn launch_uninstall(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(setup::uninstall(&install_info(&api).await, &setup::Real).await)
}

/// `is_frozen_dev_exe`: the started program's name marks a dev build.
fn dev_exe() -> bool {
    let named = std::env::var_os("UEFN_DUCKY_LAUNCHER_EXE").map(std::path::PathBuf::from).or_else(|| std::env::current_exe().ok());
    named.and_then(|exe| exe.file_stem().map(|stem| stem.to_string_lossy().to_lowercase())).is_some_and(|stem| stem.starts_with("uefn-ducky-dev"))
}

/// `update_channel`: Store updates are for installed production copies only.
fn channel(install: &Value) -> &'static str {
    match () {
        _ if dev_exe() => "dev",
        _ if install["installed"] == true => "installed",
        _ => "portable",
    }
}

async fn install_info(api: &Arc<Api>) -> Value {
    get_install_info(Arc::clone(api), Map::new()).await.unwrap_or_else(|_| json!({}))
}

/// `_auto_update_allowed`: an installed copy, or a local rehearsal's feed on any copy
/// but a dev build.
async fn allowed(api: &Arc<Api>) -> bool {
    let channel = channel(&install_info(api).await);
    let loopback = || async {
        let host = update_base(api).await.ok().and_then(|base| Url::parse(&base).ok()).and_then(|url| url.host_str().map(str::to_lowercase));
        host.is_some_and(|host| ["127.0.0.1", "localhost", "[::1]"].contains(&host.as_str()))
    };
    channel == "installed" || (channel != "dev" && loopback().await)
}

/// `feed_is_paused`.
fn paused(payload: &Fields) -> bool {
    ["true", "1"].contains(&stripped(payload.get("downloadsPaused")).to_lowercase().as_str())
}

/// `extract_remote_version`.
fn remote_version(payload: &Fields) -> Option<String> {
    ["currentVersion", "current_version", "version"].into_iter().find_map(|key| notes::said(payload, key))
}

/// `feed_update`: the feed's update pack when it is for a version newer than `current`.
fn feed_update<'a>(payload: &'a Fields, current: &str) -> Option<&'a Fields> {
    let update = payload.get("update")?.as_object()?;
    let (remote, mine) = (parse_version(&stripped(update.get("version")))?, parse_version(current)?);
    let named = ["packUrl", "manifestUrl", "manifestSha256"].iter().all(|key| !stripped(update.get(*key)).is_empty());
    (remote > mine && named).then_some(update)
}

/// `a or b`.
fn either(a: Option<&Value>, b: Option<&Value>) -> Value {
    a.filter(|a| truthy(a)).or(b).cloned().unwrap_or(Value::Null)
}

fn os_name() -> &'static str {
    if cfg!(windows) { "windows" } else { std::env::consts::OS }
}

/// A CPU's name as the feed spells it.
fn chip(machine: &str) -> String {
    match machine.to_lowercase().as_str() {
        "x86_64" | "amd64" | "x64" => "x64".to_string(),
        "aarch64" | "arm64" => "arm64".to_string(),
        other => other.to_string(),
    }
}

/// The chip whose file this copy updates with, as `pick_asset` is asked for it: a Windows copy
/// moves to the PC's own CPU, any other stays on the build it is.
pub(super) fn feed_arch() -> String {
    chip(if cfg!(windows) { native_machine() } else { std::env::consts::ARCH })
}

/// `pick_asset`: the feed's `assets` row for an OS, CPU and install kind. Windows falls
/// back to the old top-level installer fields (always the x64 Setup).
fn pick_asset(payload: &Fields, os: &str, machine: &str, kind: &str) -> Option<Fields> {
    let arch = chip(machine);
    let package = match kind {
        "installer" => "setup",
        "app" => "app-zip",
        "appimage" | "deb" | "rpm" | "flatpak" | "aur" => kind,
        _ => return None,
    };
    let rows = payload.get("assets").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let is = |row: &Fields, key: &str, word: &str| row.get(key).and_then(Value::as_str) == Some(word);
    if let Some(row) = rows.iter().filter_map(Value::as_object).find(|row| is(row, "os", os) && is(row, "arch", &arch) && is(row, "package", package)) {
        return Some(row.clone());
    }
    let url = either(payload.get("installerUrl"), payload.get("installer_url"));
    let old = (os, package, arch.as_str()) == ("windows", "setup", "x64") && truthy(&url);
    let sha256 = either(payload.get("installerSha256"), payload.get("sha256"));
    old.then(|| json!({"os": "windows", "arch": "x64", "package": "setup", "url": url, "sha256": sha256, "sig_url": null}).as_object().cloned().unwrap_or_default())
}

/// `native_machine`: the PC's own CPU, even from an x64 build running emulated on arm64.
fn native_machine() -> &'static str {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
        let (mut process, mut native) = (0u16, 0u16);
        // SAFETY: both out values are whole u16s of this frame.
        if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } != 0 {
            match native {
                0xAA64 => return "ARM64",
                0x8664 => return "AMD64",
                _ => {}
            }
        }
    }
    std::env::consts::ARCH
}

/// `absolute_installer_url`: a feed link, made whole against the feed's own address.
fn absolute(link: Option<&Value>, base: &str) -> Value {
    let text = stripped(link);
    let lower = text.to_lowercase();
    match () {
        _ if text.is_empty() => Value::Null,
        _ if lower.starts_with("https://") || lower.starts_with("http://") => text.into(),
        _ => match Url::parse(&format!("{}/", base.trim_end_matches('/'))).and_then(|base| base.join(text.trim_start_matches('/'))) {
            Ok(whole) => whole.to_string().into(),
            Err(_) => Value::Null,
        },
    }
}

/// What this copy is, as the status reads it (a test names its own).
struct Copy {
    install: Value,
    channel: String,
    /// The background download keeps failing here, or is not running at all: Setup is offered.
    stuck: bool,
    machine: String,
}

async fn this_copy(api: &Arc<Api>, named: &Value) -> Copy {
    let install = if named["install"].is_object() { named["install"].clone() } else { install_info(api).await };
    Copy {
        channel: named["channel"].as_str().unwrap_or(channel(&install)).to_string(),
        install,
        stuck: named["stuck"].as_bool().unwrap_or_else(|| {
            let failures = STATE.lock().unwrap_or_else(|e| e.into_inner()).failures;
            (!switch::RUNNING.load(Ordering::SeqCst) && STARTED.elapsed() > NOT_RUNNING_AFTER) || failures >= switch::FAILURES_FOR_SETUP
        }),
        machine: named["machine"].as_str().unwrap_or(native_machine()).to_string(),
    }
}

async fn download_page(api: &Api) -> String {
    format!("{}/download", resolve_base_url(api).await.unwrap_or_else(|_| DEFAULT_BASE_URL.to_string()).trim_end_matches('/'))
}

/// `_app_update_status` (Windows and macOS): the feed against the running version, and
/// for an installed copy what to update with.
async fn app_status(api: &Api, copy: &Copy) -> Value {
    let mut result = json!({
        "local_version": app_version(),
        "remote_version": null,
        "update_available": false,
        "installed": copy.install["installed"],
        "channel": copy.channel,
        "install_location": copy.install["install_location"],
        "install_scope": copy.install["install_scope"],
        "installer_url": null,
        "installer_sha256": null,
        "release_notes": null,
        "versions": [],
        // The feed offers an update pack: installed copies update in the background.
        "update_pack": false,
        "download_url": download_page(api).await,
        // none | no_release | up_to_date | update_available | paused | error
        "feed_status": "none",
        "error": null,
    });
    // Someone is looking at the button: an answer in about 10 s.
    let fed = feed(api, Duration::from_secs(5), 2).await;
    if !fed.fallback.is_empty() {
        result["fallback"] = fed.fallback.into();
    }
    // An empty feed object is an answer with nothing in it, not a failure.
    let (payload, error) = match fed.payload {
        Ok(payload) => (Some(payload), None),
        Err(None) => (Some(Map::new()), None),
        Err(error) => (None, error),
    };
    match payload.as_ref().filter(|payload| !payload.is_empty()) {
        Some(payload) => {
            let versions = notes::release_versions(payload);
            keep_notes(api, &versions).await;
            result["versions"] = versions.into();
            result["release_notes"] = notes::said(payload, "releaseNotes").or_else(|| notes::said(payload, "notes")).into();
            result["remote_version"] = remote_version(payload).into();
        }
        None => {
            if let Some(kept) = kept_notes(api).await {
                result["versions"] = kept["versions"].clone();
            }
        }
    }
    if copy.channel != "installed" {
        return result;
    }
    let Some(payload) = payload else {
        result["feed_status"] = "error".into();
        result["error"] = error.unwrap_or_else(|| "Empty version-check response".to_string()).into();
        result["net_stage"] = if fed.stage.is_empty() { "other" } else { fed.stage }.into();
        return result;
    };
    let remote = result["remote_version"].as_str().unwrap_or_default().to_string();
    result["feed_status"] = match () {
        _ if paused(&payload) => "paused",
        _ if remote.is_empty() => "no_release",
        _ if newer(app_version(), &remote) => "update_available",
        _ => "up_to_date",
    }
    .into();
    if result["feed_status"] == "update_available" {
        let setup = pick_asset(&payload, "windows", &copy.machine, "installer").or_else(|| pick_asset(&payload, "windows", "AMD64", "installer")).unwrap_or_default();
        // ponytail: the feed's update pack is the x64 app folder; an arm64 copy (or an x64
        // one moving to arm64) takes the full Setup until the release publishes an arm64 pack.
        let x64_only = !cfg!(windows) || (setup.get("arch").is_none_or(|arch| arch == "x64") && cfg!(target_arch = "x86_64"));
        result["update_available"] = true.into();
        result["update_pack"] = (x64_only && feed_update(&payload, app_version()).is_some() && !copy.stuck).into();
        result["installer_url"] = absolute(setup.get("url"), &update_base(api).await.unwrap_or_default());
        result["installer_sha256"] = setup.get("sha256").cloned().unwrap_or(Value::Null);
    }
    result
}

/// `linux_update_status`: the same question for a Linux copy of install kind `kind`,
/// which also says what the update button does. `given` is a feed object already read.
async fn linux_status(api: &Api, kind: &str, given: Option<Fields>) -> Value {
    let action = match kind {
        "appimage" | "installer" | "app" => "restart",
        "deb" | "rpm" | "flatpak" => "install",
        "aur" => "manual",
        _ => "none",
    };
    let failed = api.repos.data_dir().join("versions").join("appimage_swap.failed");
    #[allow(clippy::disallowed_methods)] // inside spawn_blocking
    let last_failure = tokio::task::spawn_blocking(move || std::fs::read_to_string(failed).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok())).await;
    let mut result = json!({
        "local_version": app_version(),
        "remote_version": null,
        "update_available": false,
        "installed": false,
        "channel": if kind == "source" { "portable" } else { "installed" },
        "install_kind": kind,
        "update_action": action,
        "asset": null,
        "installer_url": null,
        "installer_sha256": null,
        "release_notes": null,
        "download_url": download_page(api).await,
        "feed_status": "none",
        "error": null,
        // An AppImage update that did not start and was rolled back.
        "last_failure": last_failure.ok().flatten().filter(Value::is_object),
    });
    if kind == "source" {
        return result;
    }
    if dev_exe() {
        result["channel"] = "dev".into();
        return result;
    }
    let payload = match given {
        Some(payload) if payload.is_empty() => Err(None),
        Some(payload) => Ok(payload),
        None => feed(api, Duration::from_secs(5), 2).await.payload,
    };
    let payload = match payload {
        Ok(payload) => payload,
        Err(error) => {
            result["feed_status"] = "error".into();
            result["error"] = error.unwrap_or_else(|| "Empty version-check response".to_string()).into();
            return result;
        }
    };
    result["release_notes"] = either(payload.get("releaseNotes"), payload.get("notes"));
    if paused(&payload) {
        result["feed_status"] = "paused".into();
        return result;
    }
    let remote = remote_version(&payload).unwrap_or_default();
    result["remote_version"] = remote_version(&payload).into();
    result["feed_status"] = if remote.is_empty() { "no_release" } else { "up_to_date" }.into();
    if !newer(app_version(), &remote) {
        return result;
    }
    if let Some(mut asset) = pick_asset(&payload, os_name(), std::env::consts::ARCH, kind) {
        let base = update_base(api).await.unwrap_or_default();
        for link in ["url", "sig_url"] {
            asset.insert(link.to_string(), absolute(asset.get(link), &base));
        }
        result["installer_url"] = asset["url"].clone();
        result["installer_sha256"] = asset.get("sha256").cloned().unwrap_or(Value::Null);
        result["asset"] = asset.into();
    }
    result["feed_status"] = "update_available".into();
    result["update_available"] = true.into();
    result
}

/// One payload for the page and the updater: the remote version against this one, and
/// whether this copy is installed. Read-only.
async fn update_status(api: &Arc<Api>, named: &Value) -> Value {
    let copy = this_copy(api, named).await;
    let result = match copy.install["install_kind"].as_str() {
        Some(kind) if cfg!(target_os = "linux") => linux_status(api, kind, None).await,
        _ => app_status(api, &copy).await,
    };
    // The session's first check: why a PC stays on an old build (a portable copy, a
    // paused feed, a feed error, an update waiting).
    if !COUNTED.swap(true, Ordering::Relaxed) {
        let props = json!({"status": result["feed_status"], "channel": result["channel"], "pack": truthy(&result["update_pack"])});
        track(api, "update.check", props.as_object().expect("an object")).await;
    }
    result
}

pub async fn get_app_update_status(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(update_status(&api, &Value::Null).await)
}

/// Settings → App Info "Test network": DNS, IPv4, IPv6, proxy and HTTPS to the site, and
/// a secure connection to the storage host the update downloads come from.
pub async fn run_network_test(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let base = update_base(&api).await.map_err(|refused| refused.message)?;
    let url = Url::parse(&format!("{base}/")).map_err(|error| error.to_string())?;
    Ok(network::diagnose(&url, &format!("{base}/api/v1/files/app-release/latest")).await)
}

/// `usage_stats.update_check_done`: one check ended. A check that works after a failed
/// one this session is counted, once per UTC day per PC (one failure after sleep is no
/// stuck PC).
async fn check_done(api: &Api, ok: bool) {
    CHECKS.fetch_add(1, Ordering::Relaxed);
    if !ok {
        CHECK_FAILED.store(true, Ordering::Relaxed);
        return;
    }
    NO_NETWORK.store(0, Ordering::Relaxed);
    let (true, Ok(store)) = (CHECK_FAILED.swap(false, Ordering::Relaxed), api.repos.store().await) else { return };
    let today = network::utc_day(now());
    if kv::meta_get(store, META_RECOVERED.to_string()).await.ok().flatten().as_deref() != Some(today.as_str()) {
        let _ = kv::meta_set(store, META_RECOVERED.to_string(), today).await;
        track(api, "update.check_recovered", json!({"v": app_version()}).as_object().expect("an object")).await;
    }
}

/// Whether a failed update check is worth a count. A PC that is offline or just waking up
/// (no DNS answer, no connection) is no fault of Ducky or the Store: only a session that stays
/// without a network counts, once. Dec 28 2026: 5 of 6 "failed checks" were such PCs.
fn check_counts(stage: &str, without_network: &AtomicU32) -> bool {
    if !["dns", "connect"].contains(&stage) {
        return true;
    }
    without_network.fetch_add(1, Ordering::Relaxed) + 1 == NO_NETWORK_COUNTS
}

/// `usage_stats.net_fail`: the app couldn't reach the site (`code`: what it tried). Once
/// per UTC day per PC per code and stage: the day is kept in ducky.db, which every
/// process on the PC shares. `status` is the site's answer when it did answer.
pub async fn net_fail(api: &Api, code: &str, stage: &str, status: u16) {
    if code == "update_check" && !check_counts(stage, &NO_NETWORK) {
        return;
    }
    {
        let mut counted = NET_FAILS.lock().unwrap_or_else(|e| e.into_inner());
        let this = (code.to_string(), stage.to_string());
        if counted.contains(&this) {
            return;
        }
        counted.push(this);
    }
    let Ok(store) = api.repos.store().await else { return };
    let (key, today) = (format!("usage.net_fail.{}.{stage}", code_of(code)), network::utc_day(now()));
    if kv::meta_get(store, key.clone()).await.ok().flatten().as_deref() == Some(today.as_str()) {
        return;
    }
    let _ = kv::meta_set(store, key, today).await;
    let kind = match (stage, status) {
        ("timeout", _) => "timeout",
        ("dns" | "connect" | "proxy", _) => "offline",
        (_, 429) => "rate_limit",
        (_, 500..=599) => "server_error",
        _ => "other",
    };
    let mode = tokio::task::spawn_blocking(super::site::proxy::mode).await.unwrap_or("none");
    let mut props = json!({"code": code_of(code), "where": "store", "kind": kind, "version": app_version(), "net_stage": stage, "proxy": mode});
    if stage == "http" && (100..=599).contains(&status) {
        props["reason"] = format!("http_{status}").into();
    }
    if code == "update_check" {
        // The session's first check, or a recheck after one that ended.
        props["attempt"] = if CHECKS.load(Ordering::Relaxed) == 0 { "first" } else { "later" }.into();
    }
    track(api, "error.code", props.as_object().expect("an object")).await;
}

/// The check of `check_and_stage`: ask the feed, and answer its update pack when it is
/// for a newer version.
pub async fn check(api: &Api) -> Option<Fields> {
    set("checking", None, String::new());
    let fed = feed(api, Duration::from_secs(8), 5).await.payload;
    check_done(api, !matches!(fed, Err(Some(_)))).await;
    let payload = match fed {
        Ok(payload) if !paused(&payload) => payload,
        Ok(_) | Err(None) => Map::new(),
        Err(Some(error)) => {
            set("idle", None, error);
            return None;
        }
    };
    let update = feed_update(&payload, app_version()).cloned();
    set("idle", update.as_ref().map(|update| stripped(update.get("version"))), String::new());
    update
}

/// The update probe's report keys (macos-install-check's update and rollback jobs read them).
const PROBE_KEYS: [&str; 6] = ["local_version", "remote_version", "update_available", "feed_status", "error", "last_failure"];
const UPDATE_APPLY_ENV: &str = "DUCKY_UPDATE_APPLY";

/// The probe's apply: the app is not closed, so the report is still written.
struct StayOpen;

impl setup::Installer for StayOpen {
    fn launch(&self, _exe: &std::path::Path, _args: &[String], _machine: bool) -> (i32, bool) {
        (1, false)
    }

    fn exit_soon(&self) {}
}

/// `Ducky-Backend --update-probe <out.json>`: what the update row reads (this copy's version,
/// the feed's, last_failure). With DUCKY_UPDATE_APPLY=1 on a CI runner it also presses
/// Restart (download, verify, swap, watchdog). DUCKY_UPDATE_BASE_URL points it at a test feed.
/// The exit code: 1 when the apply failed.
pub async fn cli_probe(output: &std::path::Path) -> u8 {
    let api = Api::new(Arc::new(crate::store::http::Repos::new(crate::app_data_dir())), std::collections::HashMap::new());
    let status = linux_status(&api, "app", None).await;
    let mut report: Fields = PROBE_KEYS.iter().map(|key| (key.to_string(), status[*key].clone())).collect();
    if std::env::var(UPDATE_APPLY_ENV).as_deref() == Ok("1") {
        let ci = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true") && std::env::var("DUCKY_SANDBOX").as_deref() == Ok("1");
        let applied = match ci {
            true => unix::apply(Some(&api), &status, &download_page(&api).await, Arc::new(StayOpen), cfg!(target_os = "macos")).await,
            false => json!({"ok": false, "error": format!("{UPDATE_APPLY_ENV} works only on a CI runner (GITHUB_ACTIONS, DUCKY_SANDBOX=1)")}),
        };
        report.insert("apply".into(), applied);
    }
    #[allow(clippy::disallowed_methods)] // a CLI run, nothing else on this runtime
    let written = std::fs::write(output, serde_json::to_string_pretty(&report).unwrap_or_default());
    if let Err(error) = written {
        eprintln!("update-probe: {}: {error}", output.display());
        return 1;
    }
    let word = |key: &str| report[key].as_str().map_or_else(|| "None".to_string(), str::to_string);
    let applied = report.get("apply").map(|apply| match apply["ok"] == true {
        true => ", apply ok".to_string(),
        false => format!(", apply FAILED: {}", apply["error"].as_str().unwrap_or("None")),
    });
    println!("update-probe: {} -> {}{}", word("local_version"), word("remote_version"), applied.as_deref().unwrap_or(""));
    u8::from(report.get("apply").is_some_and(|apply| apply["ok"] != true))
}

/// The parity tests' way in (`/__rs/update/<what>`): a check now, and the status of a
/// copy the test describes (installed, on some CPU, of some Linux install kind).
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    match what {
        "check" => json!({"update": check(api).await, "status": status()}),
        "linux" => linux_status(api, body["kind"].as_str().unwrap_or_default(), body["payload"].as_object().cloned()).await,
        _ => update_status(api, body).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(value: Value) -> Fields {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn a_start_from_a_switch_says_updated_for_ten_minutes() {
        let state = |phase| State { phase, version: "9.9.9".to_string(), error: String::new(), done: 0, total: 0, failures: 0, tries: 0, bad: false };
        let plain = json!({"phase": "idle", "version": "9.9.9", "done": 0, "total": 0, "error": "", "failures": 0, "offer_setup": false});
        assert_eq!(shown(&state("idle"), "", Duration::ZERO), plain);
        assert_eq!(shown(&state("idle"), "1.0.0", UPDATED_NOTE), plain);
        let updated = shown(&state("off"), "1.0.0", Duration::from_secs(5));
        assert_eq!((&updated["phase"], &updated["version"], &updated["previous"]), (&json!("updated"), &json!(app_version()), &json!("1.0.0")));
    }

    #[test]
    fn three_failed_tries_or_a_bad_version_offer_the_web_setup_and_one_success_clears_it() {
        let mut state = State { phase: "idle", version: "2.0.0".to_string(), error: String::new(), done: 0, total: 0, failures: 0, tries: 0, bad: false };
        let offered = |state: &State| shown(state, "", UPDATED_NOTE)["offer_setup"] == true;
        for _ in 1..OFFER_SETUP_AFTER {
            record(&mut state, Ended::DownloadFailed("HTTP Error 503".into()));
            assert!(!offered(&state), "not yet after {} tries", state.tries);
        }
        record(&mut state, Ended::Refused { bad: false });
        assert!(offered(&state) && state.tries == OFFER_SETUP_AFTER);
        record(&mut state, Ended::Staged);
        assert!(!offered(&state) && state.tries == 0 && state.failures == 0);
        record(&mut state, Ended::Refused { bad: true });
        assert!(offered(&state), "a version marked bad offers it at once");
        record(&mut state, Ended::Staged);
        assert!(!offered(&state));
    }

    #[test]
    fn a_pc_that_is_offline_for_a_moment_is_no_failed_check() {
        let without = AtomicU32::new(0);
        let counted: Vec<bool> = (0..5).map(|_| check_counts("dns", &without)).collect();
        assert_eq!(counted, [false, false, true, false, false], "a session that stays offline counts once");
        for stage in ["timeout", "http", "tls", "proxy"] {
            assert!(check_counts(stage, &AtomicU32::new(0)), "{stage}: the Store or this PC's set-up");
        }
    }

    #[test]
    fn each_way_an_update_stops_is_one_error_code_row() {
        assert_eq!(download_word("There is not enough space on the disk. (os error 112)"), "disk_full");
        assert_eq!(download_word("No space left on device (os error 28)"), "disk_full");
        assert_eq!(download_word("the update's signature did not check out"), "check_failed");
        assert_eq!(download_word("app/x.dll did not match its hash"), "check_failed");
        assert_eq!(download_word("HTTP Error 404"), "failed");
        assert_eq!(wait_word("2 team chats running"), "team_chat");
        assert_eq!(wait_word("Nightly chat sweep starting soon"), "scheduled");
        assert_eq!(wait_word("1 chat running"), "chat");
        assert_eq!(wait_word("you, using Ducky"), "in_use");
        assert_eq!(wait_word("a phone or another PC connected"), "remote");
        assert_eq!(wait_word("Building the island"), "other");

        let codes = ["update_download.failed", "update_download.check_failed", "update_download.disk_full", "update_switch.postponed.in_use", "update_switch.refused.marked_bad", "update_switch.refused.start_failed"];
        for code in codes {
            let row = stop_row(code);
            // The Store's list keeps every word of it: the code is any slug.
            let kept = super::super::usage::validate("error.code", &row).expect("a listed event");
            assert_eq!((&kept["code"], &kept["where"]), (&json!(code), &json!("other")), "{kept:?}");
            assert_eq!(kept["kind"], if code.contains("postponed") { "busy" } else { "other" });
            assert_eq!(row["version"], app_version());
            assert!(first_stop(code, "test-9.9.9"), "{code}: its first ending sends a row");
            assert!(!first_stop(code, "test-9.9.9"), "{code}: the same ending again sends none");
        }
        assert!(first_stop("update_download.failed", "test-9.9.10"), "another version is another row");
    }

    #[test]
    fn the_feed_names_a_pack_only_for_a_newer_version_with_all_its_links() {
        let pack = |version: &str| json!({"update": {"version": version, "packUrl": "p", "manifestUrl": "m", "manifestSha256": "s"}});
        assert!(feed_update(&fields(pack(" 2.0.0 ")), "1.9.9").is_some());
        assert!(feed_update(&fields(pack("1.9.9")), "1.9.9").is_none() && feed_update(&fields(pack("next")), "1.9.9").is_none() && feed_update(&fields(pack("2.0.0")), "dev").is_none());
        assert!(feed_update(&fields(json!({"update": {"version": "2.0.0", "packUrl": "p", "manifestUrl": " ", "manifestSha256": "s"}})), "1.0.0").is_none());
        assert!(feed_update(&fields(json!({"update": "2.0.0"})), "1.0.0").is_none());
        for (value, is) in [(json!(true), true), (json!(" TRUE "), true), (json!(1), true), (json!("1"), true), (json!(false), false), (json!("yes"), false), (json!(null), false), (json!(1.0), false)] {
            assert_eq!(paused(&fields(json!({"downloadsPaused": value}))), is, "{value}");
        }
    }

    #[test]
    fn an_asset_is_picked_by_os_cpu_and_kind_and_a_link_is_made_whole() {
        let feed = fields(json!({
            "assets": [{"os": "windows", "arch": "arm64", "package": "setup", "url": "/arm.exe"}, {"os": "linux", "arch": "x64", "package": "appimage", "url": "a.AppImage"}, "not a row"],
            "installer_url": "old.exe",
            "installerSha256": "",
            "sha256": "abc",
        }));
        // The feed is asked for one of the two chips it knows, spelled its way.
        assert!(["x64", "arm64"].contains(&feed_arch().as_str()));
        assert_eq!((chip("AMD64"), chip("aarch64"), chip("riscv64")), ("x64".into(), "arm64".into(), "riscv64".into()));
        assert_eq!(pick_asset(&feed, "windows", "ARM64", "installer").unwrap()["url"], "/arm.exe");
        assert_eq!(pick_asset(&feed, "linux", "x86_64", "appimage").unwrap()["url"], "a.AppImage");
        let old = pick_asset(&feed, "windows", "AMD64", "installer").unwrap();
        assert_eq!((&old["url"], &old["sha256"], &old["arch"]), (&json!("old.exe"), &json!("abc"), &json!("x64")));
        assert!(pick_asset(&feed, "linux", "aarch64", "appimage").is_none() && pick_asset(&feed, "windows", "AMD64", "portable").is_none());
        assert!(pick_asset(&fields(json!({"assets": "none"})), "windows", "AMD64", "installer").is_none());

        let base = "http://127.0.0.1:9/";
        assert_eq!(absolute(Some(&json!(" files/setup.exe ")), base), "http://127.0.0.1:9/files/setup.exe");
        assert_eq!(absolute(Some(&json!("//files/x")), base), "http://127.0.0.1:9/files/x");
        assert_eq!(absolute(Some(&json!("HTTPS://cdn.example/x")), base), "HTTPS://cdn.example/x");
        assert!(absolute(Some(&json!("  ")), base).is_null() && absolute(None, base).is_null() && absolute(Some(&json!("x")), "").is_null());
    }
}
