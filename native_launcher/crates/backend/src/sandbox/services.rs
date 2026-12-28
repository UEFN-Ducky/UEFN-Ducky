//! Services of a checked Compose project.
//!
//! - Revisions (S7.22): the checked copy a preview approved, one private JSON file each.
//! - Rollouts (S7.23): `apply` starts services in dependency order and waits on the
//!   conditions dependents declare; `act` stops, starts, restarts, rebuilds or recreates
//!   one service with `--no-deps`, so the rest keep running. Readiness is "ready"
//!   (health check passed), "completed" (one-shot job exited 0) or "running" (no probe
//!   to verify it); anything else names the failing service, its reason and bounded logs.
//! - Changes (S7.23): `begin` records the previous image and spec before a change,
//!   `finish` its outcome; `rollback` restores them only when asked. Named volumes, binds
//!   and databases are never rolled back or removed. A change left running by a backend
//!   exit is `reconcile`d (S6.18 style) before another may start.
//!
//! - Shown revisions: `tab` and `agent` read the applied ones back, newest first, with what
//!   changed and how it ended; a secret-looking value never leaves this file.
//!
//! Every engine call goes through `Compose`, the same call shape as vm::stacks::Runner.

#![allow(clippy::disallowed_methods)] // sync code: `tab`, `agent` and async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

// ---------------------------------------------------------------- revisions (S7.22)

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Revision {
    pub id: String,
    pub owner: String,
    pub project: String,
    pub created: u64,
    pub expires: u64,
    /// Hash of the files, profiles and interpolation env the preview read.
    pub fingerprint: String,
    /// Image reference -> local image ID at preview time.
    pub images: BTreeMap<String, String>,
    /// Hash of the services running at preview time.
    pub state: String,
    /// The checked spec: the copy that runs, never the source again.
    pub checked: Value,
    #[serde(default)]
    pub applied: Option<u64>,
}

/// Ids come from callers: hex and dashes only, so no path ever leaves `dir`.
fn file(dir: &Path, id: &str) -> Result<PathBuf, String> {
    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Err(format!("not a revision id: {id}"));
    }
    Ok(dir.join(format!("{id}.json")))
}

#[cfg(unix)]
fn private(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}

// ponytail: on Windows the folder sits in the user's own app data, which only that user reads.
#[cfg(not(unix))]
fn private(_dir: &Path) {}

fn write_json<T: Serialize>(dir: &Path, id: &str, value: &T) -> Result<(), String> {
    let path = file(dir, id)?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    private(dir);
    let body = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

fn read_json<T: DeserializeOwned>(dir: &Path, id: &str) -> Result<T, String> {
    let body = std::fs::read(file(dir, id)?).map_err(|_| format!("no such record: {id}"))?;
    serde_json::from_slice(&body).map_err(|e| format!("record {id} is damaged: {e}"))
}

fn read_all<T: DeserializeOwned>(dir: &Path) -> Vec<T> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|body| serde_json::from_slice::<T>(&body).ok())
        .collect()
}

pub fn save(dir: &Path, revision: &Revision) -> Result<(), String> {
    write_json(dir, &revision.id, revision)
}

pub fn load(dir: &Path, id: &str) -> Result<Revision, String> {
    read_json(dir, id).map_err(|e| if e.starts_with("no such record") { format!("no such preview: {id}") } else { e })
}

/// One owner's revisions of one project, oldest first.
pub fn list(dir: &Path, owner: &str, project: &str) -> Vec<Revision> {
    let mut out: Vec<Revision> = read_all::<Revision>(dir).into_iter().filter(|r| r.owner == owner && r.project == project).collect();
    out.sort_by_key(|r| r.created);
    out
}

/// The copy a stack was just started from (`stacks::apply`), as an applied revision: an agent's
/// stack has no preview of the Compose page. The same copy started again is no new revision.
// ponytail: no image ids, so a tag that means another image now shows no change; the page's
// preview reads them.
pub fn record_applied(dir: &Path, id: &str, owner: &str, project: &str, checked: &Value, now: u64) -> Result<(), String> {
    let newest = list(dir, owner, project).into_iter().filter(|r| r.applied.is_some()).max_by_key(|r| (r.applied, r.created));
    if newest.as_ref().is_some_and(|r| r.checked == *checked) {
        return Ok(());
    }
    // Two starts within one second keep their order.
    let at = newest.and_then(|r| r.applied).map_or(now, |last| now.max(last + 1));
    // A check's id is made of the names it was asked with: the same file with other words in it
    // has the same one, and must not take the older revision's place.
    let id = if load(dir, id).is_ok() { crate::api::uuid4() } else { id.to_string() };
    save(dir, &Revision {
        id, owner: owner.into(), project: project.into(), created: at, expires: at, fingerprint: String::new(),
        images: BTreeMap::new(), state: String::new(), checked: checked.clone(), applied: Some(at),
    })
}

// ---------------------------------------------------------------- the engine call

pub const POLL_SECONDS: u64 = 2;
/// How long one compose command may take.
pub const STEP_SECONDS: u64 = 600;
pub const LOG_LINES: u32 = 50;
pub const LOG_CHARS: usize = 4000;

/// One compose run at Ducky's engine (vm::stacks::Runner::compose has this shape).
pub trait Compose {
    fn compose(&self, args: &[String], stdin: Option<&[u8]>, seconds: u64) -> Result<String, String>;
    fn pause(&self, seconds: u64) {
        std::thread::sleep(Duration::from_secs(seconds));
    }
}

/// A project as the engine knows it: its compose project name and checked spec.
#[derive(Clone, Copy)]
pub struct Target<'a> {
    pub runner: &'a dyn Compose,
    pub project: &'a str,
    pub checked: &'a Value,
}

impl Target<'_> {
    /// `-p <project> [-f -] <tail…>`; the checked spec goes in on stdin when `with_spec`.
    fn run(&self, tail: &[&str], with_spec: bool) -> Result<String, String> {
        let mut args = vec!["-p".to_string(), self.project.to_string()];
        let body = self.checked.to_string();
        if with_spec {
            args.extend(["-f".to_string(), "-".to_string()]);
        }
        args.extend(tail.iter().map(|s| s.to_string()));
        self.runner.compose(&args, with_spec.then_some(body.as_bytes()), STEP_SECONDS)
    }

    fn up(&self, service: &str, recreate: bool) -> Result<String, String> {
        let mut tail = vec!["up", "-d", "--no-deps", "--no-build", "--pull", "never"];
        if recreate {
            tail.push("--force-recreate");
        }
        tail.push(service);
        self.run(&tail, true)
    }

    fn logs(&self, service: &str) -> String {
        let lines = LOG_LINES.to_string();
        let text = self.run(&["logs", "--no-color", "--tail", lines.as_str(), service], false).unwrap_or_default();
        let count = text.chars().count();
        text.chars().skip(count.saturating_sub(LOG_CHARS)).collect()
    }
}

// ---------------------------------------------------------------- dependencies

fn names(checked: &Value) -> Vec<String> {
    checked["services"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default()
}

/// (dependency, condition) of one service.
fn deps(checked: &Value, service: &str) -> Vec<(String, String)> {
    match checked["services"][service].get("depends_on") {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| (k.clone(), v.get("condition").and_then(Value::as_str).unwrap_or("service_started").to_string()))
            .collect(),
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).map(|k| (k.to_string(), "service_started".to_string())).collect(),
        _ => vec![],
    }
}

/// Start order: every service after its dependencies.
pub fn order(checked: &Value) -> Result<Vec<String>, String> {
    let all = names(checked);
    let mut done: Vec<String> = Vec::new();
    // ponytail: O(n²) over at most 50 services (stack_check/limits.rs).
    while done.len() < all.len() {
        let next = all.iter().find(|s| !done.contains(s) && deps(checked, s).iter().all(|(d, _)| done.contains(d) || !all.contains(d)));
        match next {
            Some(service) => done.push(service.clone()),
            None => return Err("services depend on each other in a circle".into()),
        }
    }
    Ok(done)
}

/// Services that lose `service` when it stops, directly or through others.
pub fn dependents(checked: &Value, service: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut queue = vec![service.to_string()];
    while let Some(current) = queue.pop() {
        for name in names(checked) {
            if name != service && !out.contains(&name) && deps(checked, &name).iter().any(|(d, _)| *d == current) {
                out.push(name.clone());
                queue.push(name);
            }
        }
    }
    out.sort();
    out
}

/// The strongest condition any dependent puts on `service`.
fn need(checked: &Value, service: &str) -> String {
    let conditions: Vec<String> = names(checked).iter().flat_map(|s| deps(checked, s)).filter(|(d, _)| d == service).map(|(_, c)| c).collect();
    for strong in ["service_completed_successfully", "service_healthy"] {
        if conditions.iter().any(|c| c == strong) {
            return strong.into();
        }
    }
    "service_started".into()
}

fn has_probe(checked: &Value, service: &str) -> bool {
    let health = &checked["services"][service]["healthcheck"];
    health.is_object() && health["disable"] != Value::Bool(true) && health["test"] != serde_json::json!(["NONE"])
}

fn named_volumes(checked: &Value) -> Vec<String> {
    let mut out: Vec<String> = checked["services"]
        .as_object()
        .into_iter()
        .flatten()
        .flat_map(|(_, s)| s["volumes"].as_array().cloned().unwrap_or_default())
        .filter(|v| v["type"] == "volume")
        .filter_map(|v| v["source"].as_str().map(str::to_string))
        .collect();
    out.sort();
    out.dedup();
    out
}

// ---------------------------------------------------------------- rollouts

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct ServiceState {
    pub service: String,
    /// ready, running (no probe), completed, unchanged, stopped, failed, blocked or cancelled.
    pub state: &'static str,
    pub reason: String,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Failure {
    pub service: String,
    pub reason: String,
    /// The last lines, at most LOG_CHARS characters.
    pub logs: String,
    pub recovery: String,
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Rollout {
    pub ok: bool,
    /// Some services changed, others failed or never started.
    pub partial: bool,
    pub services: Vec<ServiceState>,
    pub failed: Option<Failure>,
    /// Dependents that lose the service while it changes.
    pub affected: Vec<String>,
    /// Named volumes left exactly as they are (never rolled back).
    pub kept_data: Vec<String>,
}

fn st(service: &str, state: &'static str, reason: &str) -> ServiceState {
    ServiceState { service: service.into(), state, reason: reason.into() }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().chars().take(300).collect()
}

fn rows(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Array(items)) => out.extend(items),
            Ok(row @ Value::Object(_)) => out.push(row),
            _ => {}
        }
    }
    out
}

/// The service's container row from `ps --all`, if it has one.
fn row(t: &Target, service: &str) -> Option<Value> {
    let text = t.run(&["ps", "--all", "--format", "json", service], false).ok()?;
    rows(&text).into_iter().find(|r| r["Service"] == service)
}

/// Waits until `service` meets `need` (a depends_on condition) or `deadline` seconds pass.
pub fn wait_ready(t: &Target, service: &str, need: &str, deadline: u64) -> ServiceState {
    let probe = has_probe(t.checked, service);
    let tries = (deadline / POLL_SECONDS).max(1);
    let mut last = String::from("not created");
    for attempt in 0..tries {
        if attempt > 0 {
            t.runner.pause(POLL_SECONDS);
        }
        let Some(row) = row(t, service) else { continue };
        let state = row["State"].as_str().unwrap_or_default().to_string();
        let health = row["Health"].as_str().unwrap_or_default().to_string();
        let code = row["ExitCode"].as_i64().unwrap_or(0);
        match state.as_str() {
            "exited" | "dead" if code == 0 => return st(service, "completed", "finished with exit code 0"),
            "exited" | "dead" => return st(service, "failed", &format!("exited with code {code}")),
            "running" if health == "unhealthy" => return st(service, "failed", "health check failed (unhealthy)"),
            "running" if need != "service_completed_successfully" && health == "healthy" => {
                return st(service, "ready", "health check passed")
            }
            "running" if need == "service_started" && !probe => return st(service, "running", "running; it has no health check to verify it"),
            _ => {}
        }
        last = if health.is_empty() { state } else { format!("{state}, {health}") };
    }
    st(service, "failed", &format!("not ready after {deadline}s ({last})"))
}

fn failure(t: &Target, service: &str, reason: &str) -> Failure {
    Failure {
        service: service.into(),
        reason: reason.into(),
        logs: t.logs(service),
        recovery: format!("roll {service} back to its previous version, or fix it and preview again"),
    }
}

/// Starts a checked project in dependency order. `unchanged` services keep running untouched;
/// `cancel` stops the rollout before the next service.
pub fn apply(t: &Target, unchanged: &[String], cancel: &AtomicBool, deadline: u64) -> Rollout {
    let mut out = Rollout { kept_data: named_volumes(t.checked), ..Rollout::default() };
    let order = match order(t.checked) {
        Ok(order) => order,
        Err(why) => {
            out.failed = Some(Failure { service: String::new(), reason: why, logs: String::new(), recovery: "fix depends_on and preview again".into() });
            return out;
        }
    };
    let (mut bad, mut changed) = (Vec::<String>::new(), false);
    for service in &order {
        if cancel.load(Ordering::SeqCst) {
            out.services.push(st(service, "cancelled", "the update was cancelled before this service"));
            bad.push(service.clone());
            continue;
        }
        if let Some(dep) = deps(t.checked, service).into_iter().map(|(d, _)| d).find(|d| bad.contains(d)) {
            out.services.push(st(service, "blocked", &format!("waits for {dep}, which is not ready")));
            bad.push(service.clone());
            continue;
        }
        if unchanged.contains(service) {
            out.services.push(st(service, "unchanged", "kept running, not restarted"));
            continue;
        }
        changed = true;
        let state = match t.up(service, false) {
            Err(why) => st(service, "failed", &format!("could not start: {}", first_line(&why))),
            Ok(_) => wait_ready(t, service, &need(t.checked, service), deadline),
        };
        if state.state == "failed" {
            bad.push(service.clone());
            out.failed.get_or_insert_with(|| failure(t, service, &state.reason));
        }
        out.services.push(state);
    }
    out.ok = bad.is_empty();
    out.partial = !out.ok && changed;
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Stop,
    Start,
    Restart,
    Rebuild,
    Recreate,
}

/// One action on one service; other services, volumes, networks and limits stay as they are.
pub fn act(t: &Target, service: &str, action: Action, deadline: u64) -> Rollout {
    let mut out = Rollout { kept_data: named_volumes(t.checked), ..Rollout::default() };
    if t.checked["services"].get(service).is_none() {
        out.failed = Some(Failure { service: service.into(), reason: "no such service in this project".into(), logs: String::new(), recovery: "pick one of the project's services".into() });
        return out;
    }
    if action != Action::Start {
        out.affected = dependents(t.checked, service);
    }
    let step = match action {
        Action::Stop => t.run(&["stop", service], false),
        Action::Start => t.run(&["start", service], false),
        Action::Restart => t.run(&["restart", service], false),
        Action::Rebuild if t.checked["services"][service].get("build").is_none() => Err(format!("{service} has no build section to rebuild")),
        Action::Rebuild => t.run(&["build", service], true).and_then(|_| t.up(service, true)),
        Action::Recreate => t.up(service, true),
    };
    let state = match step {
        Err(why) => st(service, "failed", &first_line(&why)),
        Ok(_) if action == Action::Stop => st(service, "stopped", "stopped; its data is kept"),
        Ok(_) => wait_ready(t, service, &need(t.checked, service), deadline),
    };
    out.ok = state.state != "failed";
    if !out.ok {
        out.failed = Some(failure(t, service, &state.reason));
    }
    out.services.push(state);
    out
}

// ---------------------------------------------------------------- changes and rollback

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Previous {
    /// The image ID (digest) the service ran before the change.
    pub image_id: String,
    /// Its checked service spec before the change.
    pub spec: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Change {
    pub id: String,
    pub owner: String,
    pub project: String,
    pub action: String,
    pub services: Vec<String>,
    pub previous: BTreeMap<String, Previous>,
    /// running, done, failed, cancelled, unresolved, settled or rolled_back.
    pub state: String,
    pub detail: String,
    pub started: u64,
}

fn changes_dir(dir: &Path) -> PathBuf {
    dir.join("changes")
}

/// One owner's changes of one project, oldest first.
pub fn changes(dir: &Path, owner: &str, project: &str) -> Vec<Change> {
    let mut out: Vec<Change> = read_all::<Change>(&changes_dir(dir)).into_iter().filter(|c| c.owner == owner && c.project == project).collect();
    out.sort_by_key(|c| c.started);
    out
}

fn open_change(dir: &Path, id: &str, owner: &str) -> Result<Change, String> {
    let change: Change = read_json(&changes_dir(dir), id)?;
    if change.owner != owner {
        return Err("this change belongs to another owner".into());
    }
    Ok(change)
}

/// Records the previous image and spec before a change. Refused while an earlier change
/// of the project is still running or unresolved.
pub fn begin(dir: &Path, owner: &str, project: &str, action: &str, services: &[String], previous: BTreeMap<String, Previous>, now: u64) -> Result<Change, String> {
    if let Some(open) = changes(dir, owner, project).into_iter().find(|c| c.state == "running" || c.state == "unresolved") {
        return Err(format!("an earlier change ({} of {}) is not settled: {}", open.action, open.services.join(", "), if open.detail.is_empty() { "reconcile it first" } else { open.detail.as_str() }));
    }
    let change = Change {
        id: crate::api::uuid4(), owner: owner.into(), project: project.into(), action: action.into(), services: services.to_vec(),
        previous, state: "running".into(), detail: String::new(), started: now,
    };
    write_json(&changes_dir(dir), &change.id, &change)?;
    Ok(change)
}

pub fn finish(dir: &Path, change: &mut Change, rollout: &Rollout) -> Result<(), String> {
    change.state = if rollout.ok {
        "done"
    } else if rollout.services.iter().any(|s| s.state == "cancelled") {
        "cancelled"
    } else {
        "failed"
    }
    .into();
    change.detail = rollout.failed.as_ref().map(|f| format!("{}: {}", f.service, f.reason)).unwrap_or_default();
    write_json(&changes_dir(dir), &change.id, change)
}

/// After a backend exit: every change still marked running is compared with the engine.
/// All its services up → done; anything else → unresolved, naming what is left. Returns
/// the changes that are now unresolved. Nothing is restarted or removed here.
pub fn reconcile(t: &Target, dir: &Path, owner: &str) -> Vec<Change> {
    let mut unresolved = Vec::new();
    for mut change in changes(dir, owner, t.project).into_iter().filter(|c| c.state == "running") {
        let left: Vec<String> = change
            .services
            .iter()
            .filter_map(|service| {
                let Some(row) = row(t, service) else { return Some(format!("{service}: not created")) };
                let state = row["State"].as_str().unwrap_or_default();
                let healthy = !has_probe(t.checked, service) || row["Health"] == "healthy";
                match state {
                    "running" if healthy => None,
                    "exited" | "dead" if row["ExitCode"].as_i64() == Some(0) => None,
                    "exited" | "dead" => Some(format!("{service}: exited with code {}", row["ExitCode"].as_i64().unwrap_or(-1))),
                    other => Some(format!("{service}: {other} {}", row["Health"].as_str().unwrap_or_default()).trim_end().to_string()),
                }
            })
            .collect();
        if left.is_empty() {
            change.state = "done".into();
            change.detail = "finished before Ducky stopped".into();
        } else {
            change.state = "unresolved".into();
            change.detail = format!("{} was interrupted; {}; data kept. Roll it back or settle it to retry", change.action, left.join("; "));
            unresolved.push(change.clone());
        }
        let _ = write_json(&changes_dir(dir), &change.id, &change);
    }
    unresolved
}

/// The person accepts an unresolved change as it is, so a new change may start.
pub fn settle(dir: &Path, id: &str, owner: &str) -> Result<(), String> {
    let mut change = open_change(dir, id, owner)?;
    if change.state != "unresolved" {
        return Err(format!("only an unresolved change can be settled; this one is {}", change.state));
    }
    change.state = "settled".into();
    write_json(&changes_dir(dir), &change.id, &change)
}

/// Explicit only: puts each changed service back on its previous image and spec,
/// recreating just those services. Volumes, binds and databases stay exactly as they are.
pub fn rollback(t: &Target, dir: &Path, id: &str, owner: &str, local_images: &BTreeSet<String>, deadline: u64) -> Result<Rollout, String> {
    let mut change = open_change(dir, id, owner)?;
    match change.state.as_str() {
        "rolled_back" => return Err("this change was already rolled back".into()),
        "running" => return Err("this change is still running; reconcile it first".into()),
        _ => {}
    }
    if change.previous.is_empty() {
        return Err("nothing to restore: no previous version was recorded".into());
    }
    if let Some((service, prev)) = change.previous.iter().find(|(_, p)| !local_images.contains(&p.image_id)) {
        return Err(format!("the previous image of {service} ({}) is gone, so it cannot be restored", prev.image_id));
    }
    let mut spec = t.checked.clone();
    for (service, prev) in &change.previous {
        let mut restored = prev.spec.clone();
        if let Some(map) = restored.as_object_mut() {
            map.remove("build");
            map.insert("image".into(), Value::String(prev.image_id.clone()));
        }
        spec["services"][service.as_str()] = restored;
    }
    let target = Target { runner: t.runner, project: t.project, checked: &spec };
    let mut out = Rollout { kept_data: named_volumes(&spec), ..Rollout::default() };
    for service in order(&spec)?.into_iter().filter(|s| change.previous.contains_key(s)) {
        let state = match target.up(&service, true) {
            Err(why) => st(&service, "failed", &first_line(&why)),
            Ok(_) => wait_ready(&target, &service, &need(&spec, &service), deadline),
        };
        if state.state == "failed" && out.failed.is_none() {
            out.failed = Some(Failure { recovery: "fix it and preview again".into(), ..failure(&target, &service, &state.reason) });
        }
        out.services.push(state);
    }
    out.ok = out.failed.is_none();
    change.state = if out.ok { "rolled_back" } else { "failed" }.into();
    change.detail = out.failed.as_ref().map(|f| format!("rollback: {}: {}", f.service, f.reason)).unwrap_or_default();
    write_json(&changes_dir(dir), &change.id, &change)?;
    Ok(out)
}

// ---------------------------------------------------------------- shown revisions

const MAX_PAGE: usize = 100;
/// Changes named in one summary; the rest are counted.
const MAX_WORDS: usize = 4;

/// What the engine side knows about an applied revision.
struct Ended {
    /// healthy, unhealthy, done, failed, cancelled, running or applied (outcome not known).
    state: String,
    /// The project's name on its rows, which `sandbox_change_*` take.
    row_project: String,
}

/// A setting or flag whose value is a secret: the environment's own rule, and the short
/// spellings a compose file uses (`DB_PASS`, `--requirepass`).
fn secret_setting(name: &str) -> bool {
    let name = name.replace(['-', '.'], "_").to_ascii_uppercase();
    super::walls::environment::secret_name(&name) || ["PASS", "PASSPHRASE", "SALT", "DSN"].iter().any(|end| name.ends_with(end))
}

/// Numbers for hidden values: the same value has the same number within one project, so a
/// changed password shows as changed and is still never shown.
#[derive(Default)]
struct Hidden(Vec<String>);

impl Hidden {
    fn mark(&mut self, value: &str) -> String {
        let at = self.0.iter().position(|v| v == value).unwrap_or_else(|| {
            self.0.push(value.to_string());
            self.0.len() - 1
        });
        format!("hidden #{}", at + 1)
    }

    /// `value` of the setting `name` as it may be shown.
    fn shown(&mut self, name: &str, value: &str) -> String {
        if !value.is_empty() && secret_setting(name) {
            return self.mark(value);
        }
        let clean = crate::api::privacy::scrub(value);
        if clean == value { clean } else { format!("{clean} ({})", self.mark(value)) }
    }

    /// One entry of a list: `NAME=value`, a word after a flag (`--password x`), or a whole
    /// shell line, read word by word.
    fn entry(&mut self, before: &str, text: &str) -> String {
        if text.contains(char::is_whitespace) && !secret_setting(before.trim_start_matches('-')) {
            let words: Vec<&str> = text.split_whitespace().collect();
            return words.iter().enumerate().map(|(i, word)| self.entry(if i == 0 { "" } else { words[i - 1] }, word)).collect::<Vec<_>>().join(" ");
        }
        if let Some((name, value)) = text.split_once('=') {
            return format!("{name}={}", self.shown(name.trim_start_matches('-'), value));
        }
        let flag = if before.starts_with('-') && !text.starts_with('-') { before.trim_start_matches('-') } else { "" };
        self.shown(flag, text)
    }
}

fn plain(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), String::from)
}

fn flatten(path: &str, name: &str, value: &Value, hidden: &mut Hidden, out: &mut BTreeMap<String, String>) {
    match value {
        Value::Null => {}
        Value::Object(map) => map.iter().for_each(|(key, value)| flatten(&format!("{path}.{key}"), key, value, hidden, out)),
        Value::Array(list) if list.iter().any(|v| v.is_object() || v.is_array()) => {
            list.iter().enumerate().for_each(|(i, value)| flatten(&format!("{path}.{i}"), name, value, hidden, out));
        }
        Value::Array(list) => {
            let words: Vec<String> = list.iter().map(plain).collect();
            let shown: Vec<String> = words.iter().enumerate().map(|(i, word)| hidden.entry(if i == 0 { "" } else { &words[i - 1] }, word)).collect();
            out.insert(path.to_string(), shown.join(" "));
        }
        value => {
            out.insert(path.to_string(), hidden.shown(name, &plain(value)));
        }
    }
}

/// A revision's services as `service.setting` -> value, secrets hidden. `image_id` is the
/// digest the image reference meant at that time.
fn fields(revision: &Revision, hidden: &mut Hidden) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (service, spec) in revision.checked["services"].as_object().into_iter().flatten() {
        flatten(service, service, spec, hidden, &mut out);
        if let Some(id) = spec["image"].as_str().and_then(|image| revision.images.get(image)) {
            out.insert(format!("{service}.image_id"), id.clone());
        }
    }
    out
}

/// Every field that differs: `{field, before, after}`; null = not there.
fn compare(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<Value> {
    let all: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    all.into_iter().filter(|field| before.get(*field) != after.get(*field)).map(|field| json!({"field": field, "before": before.get(field), "after": after.get(field)})).collect()
}

/// `postgres:17.2` -> (`postgres`, `17.2`); a registry's port is not a tag.
fn image_parts(image: &str) -> (&str, &str) {
    image.rsplit_once(':').filter(|(_, tag)| !tag.contains('/')).unwrap_or((image, ""))
}

/// What changed from `old` to `new` in a few words: "postgres 17.2 → 18.0 · api environment changed".
fn in_words(old: &Revision, new: &Revision, changed: &[Value]) -> String {
    let (was, is) = (names(&old.checked), names(&new.checked));
    let mut words: Vec<String> = is.iter().filter(|s| !was.contains(s)).map(|s| format!("{s} added")).collect();
    words.extend(was.iter().filter(|s| !is.contains(s)).map(|s| format!("{s} removed")));
    for service in is.iter().filter(|s| was.contains(s)) {
        let mine: Vec<(&str, &Value)> = changed.iter().filter_map(|c| Some((c["field"].as_str()?.strip_prefix(service.as_str())?.strip_prefix('.')?, c))).collect();
        let image = mine.iter().find(|(setting, _)| *setting == "image").map(|(_, c)| *c);
        if let Some((before, after)) = image.and_then(|c| Some((c["before"].as_str()?, c["after"].as_str()?))) {
            let ((repo, from), (now, to)) = (image_parts(before), image_parts(after));
            words.push(if repo == now && !from.is_empty() && !to.is_empty() { format!("{} {from} → {to}", repo.rsplit('/').next().unwrap_or(repo)) } else { format!("{service} image changed") });
        } else if mine.iter().any(|(setting, _)| *setting == "image_id") {
            words.push(format!("{service} image changed"));
        }
        let settings: BTreeSet<&str> = mine.iter().map(|(setting, _)| setting.split('.').next().unwrap_or(setting)).filter(|s| !matches!(*s, "image" | "image_id")).collect();
        words.extend(settings.into_iter().map(|setting| format!("{service} {} changed", setting.replace('_', " "))));
    }
    if words.is_empty() {
        return "nothing changed".into();
    }
    let more = words.len().saturating_sub(MAX_WORDS);
    words.truncate(MAX_WORDS);
    if more > 0 {
        words.push(format!("{more} more"));
    }
    words.join(" · ")
}

/// Every applied revision, newest first, numbered per project from its first one. A preview
/// nobody applied changed nothing, so it isn't one.
fn told(all: Vec<Revision>, ended: &dyn Fn(&Revision, bool) -> Ended) -> Vec<Value> {
    let mut projects: BTreeMap<(String, String), Vec<Revision>> = BTreeMap::new();
    for revision in all.into_iter().filter(|r| r.applied.is_some()) {
        projects.entry((revision.owner.clone(), revision.project.clone())).or_default().push(revision);
    }
    let mut out: Vec<(u64, usize, Value)> = Vec::new();
    for mut revisions in projects.into_values() {
        revisions.sort_by_key(|r| (r.applied, r.created));
        let mut hidden = Hidden::default();
        let shown: Vec<BTreeMap<String, String>> = revisions.iter().map(|r| fields(r, &mut hidden)).collect();
        for (i, r) in revisions.iter().enumerate() {
            let (at, number) = (r.applied.unwrap_or(r.created), i + 1);
            let summary = if i == 0 { "first version".to_string() } else { in_words(&revisions[i - 1], r, &compare(&shown[i - 1], &shown[i])) };
            let ended = ended(r, number == revisions.len());
            out.push((at, number, json!({
                "id": r.id, "chat_id": r.owner, "project": r.project, "row_project": ended.row_project, "generation": number, "newest": number == revisions.len(),
                "at": at, "summary": summary, "state": ended.state, "services": names(&r.checked), "images": r.images, "fields": shown[i],
            })));
        }
    }
    out.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));
    out.into_iter().map(|(_, _, row)| row).collect()
}

/// One page after `cursor` (the id of the last row seen, so a new revision shifts nothing), or
/// with `compare: [id, id]` those two side by side. `chat`: only that chat's.
fn revisions_answer(all: Vec<Revision>, args: &Map<String, Value>, chat: Option<&str>, ended: &dyn Fn(&Revision, bool) -> Ended) -> Value {
    use super::panel::refusal;
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let mut rows = told(all.into_iter().filter(|r| chat.is_none_or(|chat| r.owner == chat)).collect(), ended);
    if let Some(two) = args.get("compare").filter(|v| !v.is_null()) {
        let ids: Vec<&str> = two.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let [a, b] = ids.as_slice() else { return refusal("invalid", "Name two revisions to compare.".into(), None) };
        let find = |id: &str| rows.iter().find(|r| r["id"] == id);
        let (Some(a), Some(b)) = (find(a), find(b)) else { return refusal("not_found", "One of those revisions isn't here.".into(), Some("List the revisions again.")) };
        if a["project"] != b["project"] || a["chat_id"] != b["chat_id"] {
            return refusal("invalid", "Those revisions belong to two projects.".into(), None);
        }
        let map = |row: &Value| -> BTreeMap<String, String> { serde_json::from_value(row["fields"].clone()).unwrap_or_default() };
        return json!({"ok": true, "project": a["project"], "before": a["generation"], "after": b["generation"], "changes": compare(&map(a), &map(b))});
    }
    let project = text("project");
    if !project.is_empty() {
        rows.retain(|r| r["project"] == project.as_str() || r["row_project"] == project.as_str());
    }
    let cursor = text("cursor");
    if !cursor.is_empty() {
        let Some(at) = rows.iter().position(|r| r["id"] == cursor.as_str()) else { return refusal("invalid", "That page is gone.".into(), Some("List the revisions again.")) };
        rows.drain(..=at);
    }
    let limit = args.get("limit").and_then(Value::as_u64).map_or(MAX_PAGE, |n| (n as usize).clamp(1, MAX_PAGE));
    let next = if rows.len() > limit { rows[limit - 1]["id"].clone() } else { Value::Null };
    rows.truncate(limit);
    json!({"ok": true, "generation": rows.first().map_or(0, |r| r["at"].as_u64().unwrap_or(0)), "items": rows, "next_cursor": next})
}

/// How the jobs of one apply ended together.
fn jobs_state(states: &[super::operations::JobState]) -> Option<&'static str> {
    use super::operations::JobState as S;
    if states.is_empty() {
        return None;
    }
    let any = |test: fn(&S) -> bool| states.iter().any(test);
    Some(if any(|s| matches!(s, S::Failed(_) | S::Interrupted | S::Uncertain(_))) {
        "failed"
    } else if any(|s| matches!(s, S::Queued | S::Running)) {
        "running"
    } else if any(|s| matches!(s, S::Cancelled)) {
        "cancelled"
    } else {
        "done"
    })
}

/// The saved revisions with what the job journal and the last listing say. Reads files and
/// caches only: no engine call. Blocking.
fn revisions_live(args: &Map<String, Value>, chat: Option<&str>) -> Value {
    use super::vm::stacks;
    let dir = stacks::default_root().join("previews");
    let jobs = super::project_services::operations().list_all();
    let running = super::inventory::services();
    let ended = |r: &Revision, newest: bool| {
        let labels = [r.project.clone(), stacks::project_name(&r.owner, &r.project)];
        let now: Vec<_> = running.iter().filter(|s| s.owner == r.owner && labels.contains(&s.project)).collect();
        let row_project = now.first().map_or_else(|| r.project.clone(), |s| s.project.clone());
        // An apply's jobs carry its preview's id (`project_services::Change::request`).
        let mark = format!("/{}/", r.id);
        let states: Vec<_> = jobs.iter().filter(|j| j.key.0.contains(&mark) && !j.key.0.ends_with("#last-good")).map(|j| j.state.clone()).collect();
        let by_jobs = jobs_state(&states).map(String::from);
        let by_change = || changes(&dir, &r.owner, &r.project).into_iter().rev().find(|c| r.applied.is_some_and(|at| c.started >= at)).filter(|_| newest).map(|c| c.state);
        let mut state = by_jobs.or_else(by_change).unwrap_or_else(|| "applied".into());
        // Only the newest one is what runs now, so only it has a health.
        if newest && matches!(state.as_str(), "done" | "applied") {
            if now.iter().any(|s| s.healthy == Some(false)) {
                state = "unhealthy".into();
            } else if now.iter().any(|s| s.healthy == Some(true)) && now.iter().all(|s| s.running) {
                state = "healthy".into();
            }
        }
        Ended { state, row_project }
    };
    revisions_answer(read_all::<Revision>(&dir), args, chat, &ended)
}

/// `sandbox_revisions(cursor, limit)`: every chat's applied revisions, newest first.
pub async fn tab(_api: std::sync::Arc<crate::api::Api>, _name: &'static str, args: Map<String, Value>) -> Value {
    if let Some(later) = super::platform_notice::later_here("revisions") {
        return later;
    }
    tokio::task::spawn_blocking(move || revisions_live(&args, None)).await.unwrap_or_else(|error| super::panel::refusal("unknown", error.to_string(), None))
}

/// The agent's read: its own chat's revisions, a page or `compare: [id, id]`. The chat comes
/// from the call, never from its arguments.
pub async fn agent(args: Value, who: Value) -> Value {
    use super::tools::agent_reads::{caller, failed};
    if args.get("conv_id").is_some() {
        return failed("This tool reads this chat only.", "untrusted_caller");
    }
    let Some(me) = caller(&who) else { return failed("This tool needs a chat: it reads that chat's revisions.", "no_chat") };
    if let Some(later) = super::platform_notice::later_here("revisions") {
        return later;
    }
    let args = args.as_object().cloned().unwrap_or_default();
    let mut out = tokio::task::spawn_blocking(move || revisions_live(&args, Some(&me.chat))).await.unwrap_or_else(|error| failed(&error.to_string(), "unknown"));
    // A page names what changed; every setting of every revision is only in the comparison.
    for row in out.get_mut("items").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(row) = row.as_object_mut() {
            row.remove("fields");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::sync::Arc;

    #[test]
    fn revisions_round_trip_and_ids_stay_in_the_folder() {
        let dir = temp("revs");
        let mut rev = Revision {
            id: "ab12".into(), owner: "chat-1".into(), project: "shop".into(), created: 5, expires: 10,
            fingerprint: "f".into(), images: BTreeMap::new(), state: "s".into(), checked: json!({}), applied: None,
        };
        save(&dir, &rev).unwrap();
        rev.id = "0cd3".into();
        rev.created = 1;
        save(&dir, &rev).unwrap();
        assert_eq!(load(&dir, "0cd3").unwrap(), rev);
        let ids: Vec<String> = list(&dir, "chat-1", "shop").into_iter().map(|r| r.id).collect();
        assert_eq!(ids, ["0cd3", "ab12"]);
        assert!(list(&dir, "chat-2", "shop").is_empty());
        assert!(load(&dir, "../x").unwrap_err().starts_with("not a revision id"));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn temp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ducky-services-{tag}-{}", crate::api::uuid4()))
    }

    /// A pretend engine: records every command, answers `ps` from per-service queues
    /// (the last row repeats) and fails the commands named in `fail` ("build api").
    #[derive(Default)]
    struct Fake {
        log: RefCell<Vec<String>>,
        specs: RefCell<Vec<Value>>,
        ps: RefCell<BTreeMap<String, VecDeque<Value>>>,
        fail: BTreeSet<String>,
        pauses: Cell<u32>,
        cancel_after_up: Option<(String, Arc<AtomicBool>)>,
    }

    impl Compose for Fake {
        fn compose(&self, args: &[String], stdin: Option<&[u8]>, _seconds: u64) -> Result<String, String> {
            assert_eq!(args[..2], ["-p".to_string(), "shop".to_string()]);
            let rest: Vec<&str> = args[2..].iter().map(String::as_str).filter(|a| *a != "-f" && *a != "-").collect();
            self.log.borrow_mut().push(rest.join(" "));
            if let Some(body) = stdin {
                self.specs.borrow_mut().push(serde_json::from_slice(body).unwrap());
            }
            let (verb, service) = (rest[0], rest.last().copied().unwrap_or_default());
            if self.fail.contains(&format!("{verb} {service}")) {
                return Err(format!("{verb} failed for {service}\nstep 3/7 ..."));
            }
            if let Some((after, flag)) = &self.cancel_after_up {
                if verb == "up" && after == service {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            match verb {
                "ps" => {
                    let mut map = self.ps.borrow_mut();
                    let queue = map.entry(service.to_string()).or_default();
                    let row = if queue.len() > 1 { queue.pop_front() } else { queue.front().cloned() };
                    Ok(row.map(|r| r.to_string()).unwrap_or_default())
                }
                "logs" => Ok(format!("{}\n", "x".repeat(99)).repeat(200)),
                _ => Ok(String::new()),
            }
        }
        fn pause(&self, _seconds: u64) {
            self.pauses.set(self.pauses.get() + 1);
        }
    }

    fn ps_row(service: &str, state: &str, health: &str, code: i64) -> Value {
        json!({"Service": service, "State": state, "Health": health, "ExitCode": code})
    }

    /// db (probe, orders volume) <- migrate (one-shot) <- api (build, no probe) <- web.
    fn shop() -> Value {
        json!({"name": "shop", "services": {
            "web": {"image": "nginx:1", "depends_on": {"api": {"condition": "service_started"}}},
            "api": {"image": "shop/api:2", "build": {"context": "."},
                    "depends_on": {"db": {"condition": "service_healthy"}, "migrate": {"condition": "service_completed_successfully"}}},
            "migrate": {"image": "shop/api:2", "command": ["migrate"], "depends_on": {"db": {"condition": "service_healthy"}}},
            "db": {"image": "postgres:16", "healthcheck": {"test": ["CMD", "pg_isready"]},
                   "volumes": [{"type": "volume", "source": "orders", "target": "/var/lib/postgresql/data"}]},
        }})
    }

    fn healthy() -> Fake {
        let fake = Fake::default();
        for row in [ps_row("db", "running", "healthy", 0), ps_row("migrate", "exited", "", 0), ps_row("api", "running", "", 0), ps_row("web", "running", "", 0)] {
            fake.ps.borrow_mut().insert(row["Service"].as_str().unwrap().to_string(), VecDeque::from([row]));
        }
        fake
    }

    fn set_ps(fake: &Fake, service: &str, rows: Vec<Value>) {
        fake.ps.borrow_mut().insert(service.into(), rows.into());
    }

    fn states(r: &Rollout) -> Vec<(&str, &str)> {
        r.services.iter().map(|s| (s.service.as_str(), s.state)).collect()
    }

    fn ups(fake: &Fake) -> Vec<String> {
        fake.log.borrow().iter().filter(|l| l.starts_with("up ")).map(|l| l.rsplit(' ').next().unwrap().to_string()).collect()
    }

    #[test]
    fn dependencies_start_in_order_and_wait_for_health() {
        let fake = healthy();
        set_ps(&fake, "db", vec![ps_row("db", "running", "starting", 0), ps_row("db", "running", "starting", 0), ps_row("db", "running", "healthy", 0)]);
        let spec = shop();
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        let r = apply(&t, &[], &AtomicBool::new(false), 60);
        assert!(r.ok, "{r:?}");
        assert_eq!(ups(&fake), ["db", "migrate", "api", "web"]);
        assert_eq!(states(&r), [("db", "ready"), ("migrate", "completed"), ("api", "running"), ("web", "running")]);
        assert_eq!(fake.pauses.get(), 2, "db was polled until healthy");
        assert_eq!(r.kept_data, ["orders"]);
        assert_eq!(order(&json!({"services": {"a": {"depends_on": ["b"]}, "b": {"depends_on": ["a"]}}})).unwrap_err(), "services depend on each other in a circle");
    }

    #[test]
    fn a_failed_health_check_names_the_service_and_blocks_its_dependents() {
        let fake = healthy();
        set_ps(&fake, "db", vec![ps_row("db", "running", "unhealthy", 0)]);
        let spec = shop();
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        let r = apply(&t, &[], &AtomicBool::new(false), 60);
        assert!(!r.ok && r.partial);
        let failed = r.failed.as_ref().unwrap();
        assert_eq!(failed.service, "db");
        assert!(failed.reason.contains("unhealthy"));
        assert!(!failed.logs.is_empty() && failed.logs.chars().count() <= LOG_CHARS);
        assert!(failed.recovery.contains("roll db back"));
        assert_eq!(states(&r)[1..], [("migrate", "blocked"), ("api", "blocked"), ("web", "blocked")]);
        assert_eq!(ups(&fake), ["db"], "nothing that waits on db was started");

        // A probe that never passes runs out of time.
        let fake = healthy();
        set_ps(&fake, "db", vec![ps_row("db", "running", "starting", 0)]);
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        let state = wait_ready(&t, "db", "service_healthy", 6);
        assert_eq!((state.state, state.reason.as_str()), ("failed", "not ready after 6s (running, starting)"));
    }

    #[test]
    fn a_one_shot_job_must_finish_cleanly() {
        let fake = healthy();
        set_ps(&fake, "migrate", vec![ps_row("migrate", "running", "", 0), ps_row("migrate", "exited", "", 1)]);
        let spec = shop();
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        let r = apply(&t, &[], &AtomicBool::new(false), 60);
        assert_eq!(r.failed.as_ref().unwrap().reason, "exited with code 1");
        assert_eq!(states(&r), [("db", "ready"), ("migrate", "failed"), ("api", "blocked"), ("web", "blocked")]);
    }

    #[test]
    fn rebuilding_one_service_leaves_the_rest_alone() {
        let fake = healthy();
        let spec = shop();
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        let r = act(&t, "api", Action::Rebuild, 60);
        assert!(r.ok, "{r:?}");
        assert_eq!(*fake.log.borrow(), [
            "build api", "up -d --no-deps --no-build --pull never --force-recreate api", "ps --all --format json api",
        ]);
        assert_eq!(r.affected, ["web"], "the preview shows web loses api while it changes");
        assert_eq!(act(&t, "db", Action::Rebuild, 60).failed.unwrap().reason, "db has no build section to rebuild");
        let stopped = act(&t, "web", Action::Stop, 60);
        assert_eq!(states(&stopped), [("web", "stopped")]);
        assert!(act(&t, "nope", Action::Restart, 60).failed.is_some());
    }

    #[test]
    fn unchanged_services_are_not_restarted_and_data_is_never_touched() {
        let fake = healthy();
        let spec = shop();
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        let r = apply(&t, &["db".to_string(), "migrate".to_string()], &AtomicBool::new(false), 60);
        assert!(r.ok, "{r:?}");
        assert_eq!(ups(&fake), ["api", "web"], "db and migrate were not restarted");
        assert_eq!(states(&r)[..2], [("db", "unchanged"), ("migrate", "unchanged")]);
        for line in fake.log.borrow().iter() {
            assert!(!line.contains(" db") && !line.starts_with("down") && !line.starts_with("rm") && !line.contains("-v"), "{line}");
        }
    }

    #[test]
    fn a_cancelled_update_stops_before_the_next_service() {
        let cancel = Arc::new(AtomicBool::new(false));
        let fake = Fake { cancel_after_up: Some(("migrate".into(), cancel.clone())), ..healthy() };
        let spec = shop();
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        let r = apply(&t, &[], &cancel, 60);
        assert!(!r.ok && r.partial);
        assert_eq!(ups(&fake), ["db", "migrate"]);
        assert_eq!(states(&r)[2..], [("api", "cancelled"), ("web", "cancelled")]);
        let dir = temp("cancel");
        let mut change = begin(&dir, "chat-1", "shop", "apply", &["api".into()], BTreeMap::new(), 1).unwrap();
        finish(&dir, &mut change, &r).unwrap();
        assert_eq!(change.state, "cancelled");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_rebuild_rolls_back_to_the_previous_image_on_request() {
        let dir = temp("rollback");
        let spec = shop();
        let previous = BTreeMap::from([("api".to_string(), Previous { image_id: "sha256:old".into(), spec: spec["services"]["api"].clone() })]);
        let fake = Fake { fail: BTreeSet::from(["build api".to_string()]), ..healthy() };
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        let mut change = begin(&dir, "chat-1", "shop", "rebuild", &["api".into()], previous, 1).unwrap();
        let r = act(&t, "api", Action::Rebuild, 60);
        let failed = r.failed.clone().unwrap();
        assert_eq!((failed.service.as_str(), failed.reason.as_str()), ("api", "build failed for api"));
        assert!(fake.log.borrow().iter().all(|l| !l.ends_with(" web") && !l.ends_with(" db")), "web and db untouched");
        finish(&dir, &mut change, &r).unwrap();
        assert_eq!(change.state, "failed");

        let gone = rollback(&t, &dir, &change.id, "chat-1", &BTreeSet::new(), 60).unwrap_err();
        assert!(gone.contains("sha256:old") && gone.contains("gone"));
        assert!(rollback(&t, &dir, &change.id, "chat-2", &BTreeSet::new(), 60).is_err());

        let fake = healthy();
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        let local = BTreeSet::from(["sha256:old".to_string()]);
        let r = rollback(&t, &dir, &change.id, "chat-1", &local, 60).unwrap();
        assert!(r.ok, "{r:?}");
        assert_eq!(ups(&fake), ["api"], "only api is recreated");
        let sent = fake.specs.borrow()[0].clone();
        assert_eq!(sent["services"]["api"]["image"], "sha256:old");
        assert!(sent["services"]["api"].get("build").is_none());
        assert_eq!(sent["services"]["db"], spec["services"]["db"], "the database keeps its spec and its orders volume");
        assert_eq!(r.kept_data, ["orders"]);
        assert!(rollback(&t, &dir, &change.id, "chat-1", &local, 60).unwrap_err().contains("already rolled back"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_interrupted_change_is_reconciled_before_a_retry() {
        let dir = temp("reconcile");
        let spec = shop();
        let change = begin(&dir, "chat-1", "shop", "rebuild", &["api".into()], BTreeMap::new(), 1).unwrap();
        assert!(begin(&dir, "chat-1", "shop", "restart", &["web".into()], BTreeMap::new(), 2).unwrap_err().contains("not settled"));

        let fake = healthy();
        set_ps(&fake, "api", vec![ps_row("api", "exited", "", 137)]);
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        let open = reconcile(&t, &dir, "chat-1");
        assert_eq!(open.len(), 1);
        assert!(open[0].detail.contains("api: exited with code 137") && open[0].detail.contains("data kept"), "{}", open[0].detail);
        assert!(fake.log.borrow().iter().all(|l| l.starts_with("ps ")), "reconcile only looks");
        assert!(begin(&dir, "chat-1", "shop", "restart", &["web".into()], BTreeMap::new(), 2).unwrap_err().contains("api: exited"));
        settle(&dir, &change.id, "chat-1").unwrap();
        let next = begin(&dir, "chat-1", "shop", "restart", &["web".into()], BTreeMap::new(), 3).unwrap();

        // A change whose services did come up is simply done.
        let fake = healthy();
        let t = Target { runner: &fake, project: "shop", checked: &spec };
        assert!(reconcile(&t, &dir, "chat-1").is_empty());
        let states: Vec<String> = changes(&dir, "chat-1", "shop").into_iter().map(|c| c.state).collect();
        assert_eq!(states, ["settled", "done"]);
        assert_eq!(changes(&dir, "chat-1", "shop")[1].id, next.id);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An applied revision of `chat`'s shop: its database's tag and password.
    fn shown_rev(id: &str, chat: &str, at: u64, tag: &str, password: &str) -> Revision {
        let image = format!("postgres:{tag}");
        Revision {
            id: id.into(), owner: chat.into(), project: "shop".into(), created: at, expires: at + 10, fingerprint: String::new(),
            images: BTreeMap::from([(image.clone(), format!("sha256:{tag}"))]), state: String::new(),
            checked: json!({"services": {"db": {"image": image, "command": ["serve", "--password", password],
                "environment": {"POSTGRES_PASSWORD": password, "MODE": "fast", "URL": format!("postgres://shop:{password}@db/shop")}}}}),
            applied: Some(at),
        }
    }

    fn page(all: &[Revision], args: Value, chat: Option<&str>) -> Value {
        let ended = |_: &Revision, newest: bool| Ended { state: if newest { "healthy" } else { "done" }.into(), row_project: "ducky-1-shop".into() };
        revisions_answer(all.to_vec(), args.as_object().unwrap(), chat, &ended)
    }

    fn ids(out: &Value) -> Vec<&str> {
        out["items"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect()
    }

    #[test]
    fn newest_first_in_pages() {
        let mut all: Vec<Revision> = [("a1", 10, "17.1"), ("a3", 30, "18.0"), ("a2", 20, "17.2")].iter().map(|(id, at, tag)| shown_rev(id, "chat-1", *at, tag, "p")).collect();
        all.push(Revision { applied: None, ..shown_rev("a4", "chat-1", 40, "19.0", "p") });
        let first = page(&all, json!({"limit": 2}), None);
        assert_eq!((ids(&first), &first["next_cursor"]), (vec!["a3", "a2"], &json!("a2")), "a preview nobody applied is not one");
        let newest = &first["items"][0];
        assert_eq!((&newest["generation"], &newest["summary"], &newest["state"]), (&json!(3), &json!("postgres 17.2 → 18.0"), &json!("healthy")));
        assert_eq!(newest["images"]["postgres:18.0"], "sha256:18.0");
        // One applied meanwhile doesn't shift the next page.
        all.push(shown_rev("a5", "chat-1", 50, "18.1", "p"));
        let second = page(&all, json!({"limit": 2, "cursor": "a2"}), None);
        assert_eq!((ids(&second), &second["next_cursor"], &second["items"][0]["summary"]), (vec!["a1"], &Value::Null, &json!("first version")));
        assert_eq!(page(&all, json!({"cursor": "ff"}), None)["code"], "invalid");
    }

    #[test]
    fn a_password_is_hidden() {
        let all = [shown_rev("a1", "chat-1", 10, "17.2", "hunter2-old"), shown_rev("a2", "chat-1", 20, "17.2", "hunter2-new")];
        let list = page(&all, json!({}), None);
        let two = page(&all, json!({"compare": ["a1", "a2"]}), None);
        assert!(!list.to_string().contains("hunter2") && !two.to_string().contains("hunter2"), "{list} {two}");
        // It still shows that it changed, and what isn't secret stays readable.
        let row = two["changes"].as_array().unwrap().iter().find(|c| c["field"] == "db.environment.POSTGRES_PASSWORD").unwrap();
        assert_ne!(row["before"], row["after"]);
        assert_eq!(list["items"][0]["fields"]["db.environment.MODE"], "fast");
        assert_eq!(list["items"][0]["summary"], "db command changed · db environment changed");
        assert_eq!(page(&all, json!({"compare": ["a1"]}), None)["code"], "invalid");
        let mut hidden = Hidden::default();
        assert_eq!(hidden.shown("DB_PASS", "abc"), "hidden #1");
        assert_eq!(hidden.entry("-c", "redis-server --requirepass abc --port 6379"), "redis-server --requirepass hidden #1 --port 6379");
        assert_eq!(hidden.entry("", "API_TOKEN=xyz"), "API_TOKEN=hidden #2");
    }

    #[test]
    fn another_chat_sees_none() {
        let all = [shown_rev("a1", "chat-1", 10, "17.2", "p"), shown_rev("b1", "chat-2", 20, "17.2", "p")];
        assert_eq!(ids(&page(&all, json!({}), Some("chat-1"))), ["a1"]);
        assert!(ids(&page(&all, json!({}), Some("chat-3"))).is_empty());
        assert_eq!(page(&all, json!({"compare": ["a1", "b1"]}), Some("chat-1"))["code"], "not_found");
        assert_eq!(page(&all, json!({"compare": ["a1", "b1"]}), None)["code"], "invalid", "two projects");
    }

    #[test]
    fn an_apply_ended_as_its_worst_job_did() {
        use crate::sandbox::operations::JobState as S;
        assert_eq!(jobs_state(&[]), None);
        assert_eq!(jobs_state(&[S::Succeeded, S::Succeeded]), Some("done"));
        assert_eq!(jobs_state(&[S::Succeeded, S::Running]), Some("running"));
        assert_eq!(jobs_state(&[S::Running, S::Failed("exit 1".into())]), Some("failed"));
    }
}
