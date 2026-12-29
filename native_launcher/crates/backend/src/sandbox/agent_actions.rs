//! Scoped agent actions on a chat's own services (S8.47): preview a change, then apply it
//! through the same [`Operations`] the sandbox tab uses, so both see one job, one progress
//! feed, one set of limits and one recovery story.
//!
//! - `sandbox_project_preview` checks an image spec or a list of project files for one
//!   service and answers a `revision`: the change pinned to the service's generation and its
//!   neighbours' generations, valid for [`PREVIEW_TTL_MS`].
//! - `sandbox_container_create` (a new service) and `sandbox_service_action` with
//!   `rebuild` need an unexpired revision that still matches: a changed service or neighbour
//!   answers `preview_stale`. `start`, `stop`, `restart` and `recover` need none.
//! - Every action runs as an [`Operations`] job under a key made from the request, so a
//!   repeat or a reconnect gets the first job back and the engine works once.
//! - `sandbox_job_cancel` cancels only the caller's own job.
//!
//! Scope is the trusted identity ([`agent_reads::caller`]); another chat's services, previews
//! and jobs answer `not_found`. The engine only ever gets a fixed program (`service`) and
//! checked arguments: no registry login, secret values, archive contents, free engine
//! arguments, host cleanup or volume deletion. `stop` never removes data. None of these tools
//! may be listed in Ask or Plan ([`ACTION_TOOLS`]); the Allow card comes first
//! (`tools.rs`). `stack_up` must plan through [`preflight`] too.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::agent_reads::{failed, Caller, Feed, Resource};
use crate::sandbox::operations::{Action, Job, JobState, OpError, Operations, Request};
use crate::sandbox::vm::{Generation, JobSpec, OperationKey, OwnerKey};

pub const ACTION_TOOLS: &[&str] = &["sandbox_project_preview", "sandbox_container_create", "sandbox_service_action", "sandbox_job_cancel"];
pub const SERVICE_ACTIONS: &[&str] = &["start", "stop", "restart", "rebuild", "recover"];
pub const PREVIEW_TTL_MS: u64 = 10 * 60_000;
pub const MAX_PREVIEWS_PER_CHAT: usize = 20;
pub const MAX_FILES: usize = 50;
/// How long a call waits for its job before answering with the job as it stands.
pub const SUBMIT_WAIT: Duration = Duration::from_millis(1500);
const JOB_TIMEOUT: Duration = Duration::from_secs(3600);
const NOT_READY: &str = "Sandbox services aren't running in this Ducky yet.";

// ---------------------------------------------------------------- the shared operations

fn slot() -> &'static RwLock<Option<Arc<Operations>>> {
    static OPS: OnceLock<RwLock<Option<Arc<Operations>>>> = OnceLock::new();
    OPS.get_or_init(|| RwLock::new(None))
}

/// The app's side: hand these tools the one `Operations` the tab uses.
pub fn connect_operations(ops: Arc<Operations>) {
    if let Ok(mut held) = slot().write() {
        *held = Some(ops);
    }
}

pub fn operations() -> Option<Arc<Operations>> {
    slot().read().ok().and_then(|held| held.clone())
}

pub fn not_ready() -> Value {
    failed(NOT_READY, "not_ready")
}

// ponytail: the chat's project stands in for the sandbox part of the owner key; switch to
// the box id when the tab names one.
pub fn owner(me: &Caller) -> OwnerKey {
    OwnerKey::new(me.chat.clone(), me.project.clone())
}

// ---------------------------------------------------------------- previews

#[derive(Clone, Debug)]
pub struct Preview {
    chat: String,
    project: String,
    pub service: String,
    pub verb: String,
    pub args: Vec<String>,
    pub generation: u64,
    neighbours: String,
    pub expires_ms: u64,
}

#[derive(Default)]
pub struct Previews(Mutex<HashMap<String, Preview>>);

pub fn previews() -> &'static Previews {
    static HELD: OnceLock<Previews> = OnceLock::new();
    HELD.get_or_init(Previews::default)
}

fn name_ok(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && !s.starts_with(['-', '.'])
        && !s.contains("..")
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

/// A plain reference (`name:tag`, `registry/name@sha256:...`). Credentials never ride in one
/// (`user:token@registry/...`): a private pull uses the grant the engine holds (S7.18).
fn image_ok(s: &str) -> bool {
    let userinfo = s.split_once('@').is_some_and(|(before, _)| !before.contains('/') && before.contains(':'));
    (1..=200).contains(&s.len()) && !s.starts_with('-') && !userinfo && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@".contains(c))
}

fn file_ok(s: &str) -> bool {
    (1..=200).contains(&s.len())
        && !s.starts_with(['/', '\\', '-'])
        && !s.contains(':')
        && !s.chars().any(char::is_control)
        && !s.split(['/', '\\']).any(|part| part == "..")
}

fn bad(why: &str) -> Value {
    failed(why, "bad_request")
}

fn service_of(feed: &dyn Feed, me: &Caller, name: &str) -> Option<Resource> {
    feed.resources().into_iter().find(|r| r.owner_chat == me.chat && (r.project.is_empty() || r.project == me.project) && r.kind == "service" && (r.name == name || r.id == name))
}

/// The other services' generations: a preview is stale once any of them changes.
fn neighbours(feed: &dyn Feed, me: &Caller, except: &str) -> String {
    let mut seen: Vec<String> = feed
        .resources()
        .into_iter()
        .filter(|r| r.owner_chat == me.chat && (r.project.is_empty() || r.project == me.project) && r.kind == "service" && r.name != except)
        .map(|r| format!("{}={}", r.name, r.generation))
        .collect();
    seen.sort();
    format!("{:x}", Sha256::digest(seen.join("\n").as_bytes()))
}

/// `sandbox_project_preview(service, image | files)`: what would change, and its revision.
pub fn preview(feed: &dyn Feed, me: &Caller, held: &Previews, service: &str, image: &str, files: &[String], now: u64) -> Value {
    let (service, image) = (service.trim(), image.trim());
    if !name_ok(service) {
        return bad("service must be 1-64 letters, digits, - _ . / and not start with - or .");
    }
    if image.is_empty() == files.is_empty() {
        return bad("Give either image or files, not both.");
    }
    if !image.is_empty() && !image_ok(image) {
        return bad("image must be a plain reference like name:tag or name@sha256:...");
    }
    if files.len() > MAX_FILES || files.iter().any(|f| !file_ok(f)) {
        return bad("files must be at most 50 project-relative paths, without .. or drive letters.");
    }
    let current = service_of(feed, me, service);
    let generation = current.as_ref().map_or(0, |r| r.generation);
    let verb = if current.is_some() { "rebuild" } else { "create" };
    let mut args = vec![verb.to_string(), service.to_string()];
    if image.is_empty() {
        args.push("--files".into());
        args.extend(files.iter().cloned());
    } else {
        args.extend(["--image".to_string(), image.to_string()]);
    }
    let near = neighbours(feed, me, service);
    let pinned = format!("{}\0{}\0{}\0{}\0{}", me.chat, me.project, args.join("\0"), generation, near);
    let revision = format!("{:x}", Sha256::digest(pinned.as_bytes()))[..32].to_string();
    let expires_ms = now + PREVIEW_TTL_MS;
    let mut map = held.0.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, p| p.expires_ms > now);
    let mut mine: Vec<(String, u64)> = map.iter().filter(|(_, p)| p.chat == me.chat).map(|(k, p)| (k.clone(), p.expires_ms)).collect();
    if mine.len() >= MAX_PREVIEWS_PER_CHAT {
        mine.sort_by_key(|(_, at)| *at);
        map.remove(&mine[0].0);
    }
    map.insert(revision.clone(), Preview { chat: me.chat.clone(), project: me.project.clone(), service: service.into(), verb: verb.into(), args: args.clone(), generation, neighbours: near, expires_ms });
    let next = if verb == "create" { "sandbox_container_create(revision)" } else { "sandbox_service_action(name, action=\"rebuild\", revision)" };
    let change = if image.is_empty() { format!("{verb} {service} from {} project file(s)", files.len()) } else { format!("{verb} {service} from image {image}") };
    json!({
        "ok": true, "as_of_ms": now, "revision": revision, "expires_ms": expires_ms, "service": service, "verb": verb,
        "generation": generation, "changes": [change], "next": next,
    })
}

/// The check every change goes through (tools here and `stack_up`): the revision is the
/// caller's, unexpired, the expected verb, and nothing it was pinned to has moved.
pub fn preflight(feed: &dyn Feed, me: &Caller, held: &Previews, revision: &str, verb: &str, now: u64) -> Result<Preview, Value> {
    let found = held.0.lock().unwrap_or_else(|e| e.into_inner()).get(revision.trim()).cloned();
    // A revision is the chat's: a session that names no project (the bridge route sends none)
    // uses the preview's own, so it carries across a chat's MCP sessions (S9.23).
    let Some(p) = found.filter(|p| p.chat == me.chat && (me.project.is_empty() || p.project == me.project)) else {
        return Err(failed("No preview with that revision in this chat; call sandbox_project_preview first.", "not_found"));
    };
    let me = &Caller { chat: me.chat.clone(), project: p.project.clone() };
    if p.expires_ms <= now {
        return Err(failed("That preview expired; call sandbox_project_preview again.", "preview_expired"));
    }
    if p.verb != verb {
        let use_instead = if p.verb == "create" { "sandbox_container_create" } else { "sandbox_service_action with action=rebuild" };
        return Err(failed(&format!("That preview is a {}; use {use_instead}.", p.verb), "wrong_preview"));
    }
    let now_gen = service_of(feed, me, &p.service).map_or(0, |r| r.generation);
    if now_gen != p.generation || neighbours(feed, me, &p.service) != p.neighbours {
        return Err(failed("The service or one next to it changed since the preview; call sandbox_project_preview again.", "preview_stale"));
    }
    Ok(p)
}

// ---------------------------------------------------------------- planning and running

/// What a call does next: answer now, or ask the Allow card and then [`submit`].
#[derive(Debug)]
pub enum Planned {
    Done(Value),
    Ask { request: Request, what: String, detail: String },
}

fn request(me: &Caller, key: String, service: &str, generation: u64, args: Vec<String>, heavy: bool) -> Request {
    Request {
        key: OperationKey(key),
        owner: owner(me),
        resource: service.into(),
        generation: Generation(generation),
        action: Action::Run(JobSpec { program: "service".into(), args, cwd: None, env: Vec::new(), timeout: JOB_TIMEOUT }),
        heavy,
        temps: Vec::new(),
    }
}

fn existing(ops: &Operations, me: &Caller, key: &str) -> Option<Job> {
    ops.list(&me.chat).into_iter().find(|j| j.key.0 == key && j.owner == owner(me))
}

fn ask(request: Request, what: String) -> Planned {
    let detail = match &request.action {
        Action::Run(spec) => format!("service {}", spec.args.join(" ")),
        Action::Delete => String::new(),
    };
    Planned::Ask { request, what, detail }
}

/// `sandbox_container_create(revision)`.
pub fn plan_create(ops: &Operations, feed: &dyn Feed, me: &Caller, held: &Previews, revision: &str, now: u64) -> Planned {
    let key = format!("agent:{}", revision.trim());
    if let Some(job) = existing(ops, me, &key) {
        return Planned::Done(action_view(&job));
    }
    match preflight(feed, me, held, revision, "create", now) {
        Err(why) => Planned::Done(why),
        Ok(p) => {
            let what = format!("Create service {}", p.service);
            ask(request(me, key, &p.service, p.generation, p.args, true), what)
        }
    }
}

/// `sandbox_service_action(name, action, revision)`.
pub fn plan_service_action(ops: &Operations, feed: &dyn Feed, me: &Caller, held: &Previews, name: &str, action: &str, revision: &str, now: u64) -> Planned {
    let (name, action) = (name.trim(), action.trim());
    if !SERVICE_ACTIONS.contains(&action) {
        // The tool's other actions (pause, rename, ...) are done before this: named here too.
        let all = [SERVICE_ACTIONS, crate::mcp::catalog::CONTAINER_ACTIONS].concat().join(", ");
        return Planned::Done(failed(&format!("action must be one of {all}."), "bad_action"));
    }
    if action == "rebuild" {
        if revision.trim().is_empty() {
            return Planned::Done(failed("A rebuild replaces the container: call sandbox_project_preview and pass its revision.", "needs_preview"));
        }
        let key = format!("agent:{}", revision.trim());
        if let Some(job) = existing(ops, me, &key) {
            return Planned::Done(action_view(&job));
        }
        return match preflight(feed, me, held, revision, "rebuild", now) {
            Err(why) => Planned::Done(why),
            Ok(p) if p.service != name && service_of(feed, me, name).map(|r| r.name) != Some(p.service.clone()) => {
                Planned::Done(failed("That revision is for another service.", "wrong_preview"))
            }
            Ok(p) => {
                let what = format!("Rebuild service {}", p.service);
                ask(request(me, key, &p.service, p.generation, p.args, true), what)
            }
        };
    }
    let Some(svc) = service_of(feed, me, name) else {
        return Planned::Done(failed(&format!("No service {name:?} in this chat's sandbox."), "not_found"));
    };
    // A retry while the job is queued or running gets that job; once it finished, asking
    // again (a second restart) is new work under the next key.
    let base = format!("agent:{action}:{}:{}", svc.name, svc.generation);
    let earlier: Vec<Job> = ops.list(&me.chat).into_iter().filter(|j| j.owner == owner(me) && (j.key.0 == base || j.key.0.starts_with(&format!("{base}#")))).collect();
    if let Some(live) = earlier.iter().find(|j| matches!(j.state, JobState::Queued | JobState::Running)) {
        return Planned::Done(job_view(live));
    }
    let key = if earlier.is_empty() { base } else { format!("{base}#{}", earlier.len()) };
    let what = format!("{}{} service {}", action[..1].to_uppercase(), &action[1..], svc.name);
    ask(request(me, key, &svc.name, svc.generation, vec![action.to_string(), svc.name.clone()], false), what)
}

/// Starts the job without holding the call for the whole build: answers the job as it
/// stands after `wait` (finished, running or queued). A repeat finds the same job.
pub fn submit(ops: Arc<Operations>, request: Request, wait: Duration) -> Value {
    let (chat, key, who) = (request.owner.chat.clone(), request.key.clone(), request.owner.clone());
    let (tx, rx) = mpsc::channel();
    let runner = ops.clone();
    std::thread::spawn(move || {
        let _ = tx.send(runner.start(request));
    });
    match rx.recv_timeout(wait) {
        Ok(Ok(job)) => action_view(&job),
        Ok(Err(e)) => op_failed(&e),
        Err(_) => match ops.list(&chat).into_iter().find(|j| j.key == key && j.owner == who) {
            Some(job) => action_view(&job),
            None => json!({"ok": true, "phase": "submitted", "note": "Call again with the same arguments to see the job."}),
        },
    }
}

/// The job an action answers with: one that already ended failed is not ok, with why. A stop
/// of a container Podman didn't know answered `ok: true` next to `state: failed`.
fn action_view(job: &Job) -> Value {
    let mut out = job_view(job);
    if let JobState::Failed(why) | JobState::Uncertain(why) = &job.state {
        out["ok"] = json!(false);
        out["code"] = out["failure_code"].clone();
        out["error"] = json!(why);
    }
    out
}

/// What `sandbox_image_build` is asked for a service made from `files` (relative to the
/// sandbox's work folder): the folder of its Dockerfile (or Containerfile) is the context, the
/// service's name the tag.
pub fn files_build(service: &str, files: &[String]) -> Result<Value, Value> {
    let is_recipe = |file: &&String| {
        let name = file.rsplit(['/', '\\']).next().unwrap_or_default().to_lowercase();
        matches!(name.as_str(), "dockerfile" | "containerfile") || name.starts_with("dockerfile.") || name.ends_with(".dockerfile")
    };
    let Some(recipe) = files.iter().find(is_recipe) else {
        return Err(bad("files needs a Dockerfile (or Containerfile) to build the service from; give one, or an image."));
    };
    let recipe = recipe.replace('\\', "/");
    let recipe = if recipe.starts_with("work/") { recipe } else { format!("work/{recipe}") };
    let context = recipe.rsplit_once('/').map_or("work", |(folder, _)| folder);
    Ok(json!({"context": context, "dockerfile": recipe, "tag": service.to_lowercase().replace('/', "-")}))
}

/// The owner keys the caller's own jobs carry: the chat in its project ([`owner`]), and the
/// chat's own sandbox (`(chat, chat)`), the key the Sandbox tab, image runs and boxes use for
/// a chat. A job the tab started for this chat (an image transfer) was "No such job" to the
/// chat's own agent. Still this chat only: another chat, or this chat in another project, is not.
fn own_key(ops: &Operations, me: &Caller, id: u64) -> Result<OwnerKey, OpError> {
    let mine = owner(me);
    let sandbox = OwnerKey::new(me.chat.clone(), me.chat.clone());
    match ops.status(id, &mine) {
        Ok(_) => Ok(mine),
        Err(OpError::NotOwner) if sandbox != mine => ops.status(id, &sandbox).map(|_| sandbox),
        Err(e) => Err(e),
    }
}

/// `sandbox_job_status` for an `Operations` job.
pub fn status(ops: &Operations, me: &Caller, id: u64) -> Value {
    own_key(ops, me, id).and_then(|who| ops.status(id, &who)).map(|j| job_view(&j)).unwrap_or_else(|e| op_failed(&e))
}

/// `sandbox_job_cancel(id)`: only the caller's own job.
/// A queued job turns `cancelled` a moment after the flag is set (its waiting thread marks
/// it); a running one when the engine stops it, which `sandbox_job_status` then shows.
pub fn cancel(ops: &Operations, me: &Caller, id: u64) -> Value {
    let who = match own_key(ops, me, id) {
        Ok(who) => who,
        Err(e) => return op_failed(&e),
    };
    let mut job = match ops.cancel(id, &who) {
        Ok(job) => job,
        Err(e) => return op_failed(&e),
    };
    // `cancel` answers a live job as it stood; an ended one was not touched.
    if !matches!(job.state, JobState::Queued | JobState::Running) {
        return already_done(&job);
    }
    for _ in 0..50 {
        if job.state != JobState::Queued {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        job = ops.status(id, &who).unwrap_or(job);
    }
    let mut out = job_view(&job);
    out["cancel_requested"] = json!(true);
    out
}

/// Cancelling a job that already ended (S9.23: a failed job answered `ok:true,
/// cancel_requested:true`). The tab says the same.
pub const ALREADY_DONE: &str = "That job already finished; there is nothing to cancel.";

fn already_done(job: &Job) -> Value {
    let mut out = job_view(job);
    out["ok"] = json!(false);
    out["code"] = json!("already_done");
    out["error"] = json!(ALREADY_DONE);
    out
}

pub fn op_failed(e: &OpError) -> Value {
    match e {
        OpError::NotOwner | OpError::NotFound => failed("No such job in this chat's sandbox.", "not_found"),
        OpError::KeyReused => failed(&e.to_string(), "key_reused"),
        OpError::Journal(_) => failed(&e.to_string(), "journal"),
        OpError::Cleared => failed(&e.to_string(), "conflict"),
    }
}

/// One job as the tab shows it: id, phase, failure code, what it changes and what to do next.
pub fn job_view(job: &Job) -> Value {
    let (phase, failure, hint) = match &job.state {
        JobState::Queued => ("queued", "", "Waiting for a free slot; sandbox_job_status shows when it starts."),
        JobState::Running => ("running", "", "sandbox_job_status shows its progress."),
        JobState::Succeeded => ("succeeded", "", ""),
        JobState::Failed(why) => ("failed", why.as_str(), "Read progress and output, fix the cause, then preview or call the action again."),
        JobState::Cancelled => ("cancelled", "", "Call the same action again to run it."),
        JobState::Interrupted => ("interrupted", "", "Ducky stopped before the engine did it: call the same action again; it runs once."),
        JobState::Uncertain(why) => ("uncertain", why.as_str(), "The engine shows something unexpected: check sandbox_inventory before trying again."),
    };
    let code = match phase {
        "failed" | "cancelled" | "interrupted" | "uncertain" => json!(phase),
        _ => Value::Null,
    };
    let outcome = job.outcome.as_ref().map(|o| json!({"exit_code": o.exit_code, "stdout": o.stdout, "stderr": o.stderr}));
    let progress: Vec<&String> = job.progress.iter().rev().take(10).rev().collect();
    // What the job changes: a job that failed, was cancelled or never reached the engine changed
    // nothing (S9.23: a create that failed at once still said `["probe"]`). An uncertain one may have.
    let changed: Vec<&String> = if matches!(phase, "failed" | "cancelled" | "interrupted") { vec![] } else { vec![&job.resource] };
    json!({
        // `state` as `agent_reads::job_status` names it, so one reader works for every job.
        "ok": true, "job_id": job.id, "phase": phase, "state": phase, "failure_code": code, "failure": failure,
        "changed_resources": changed, "recovery_hint": hint, "progress": progress, "outcome": outcome,
        "journal_error": job.journal_error,
    })
}

/// The four tools' input schemas, for the tool contract and the Python parity list.
pub fn schemas() -> Value {
    let text = |what: &str| json!({"type": "string", "description": what});
    json!({
        "sandbox_project_preview": {"type": "object", "required": ["service"], "properties": {
            "service": text("The service to create or rebuild."),
            "image": text("An image reference (name:tag or name@sha256:...). Give this or files."),
            "files": {"type": "array", "maxItems": MAX_FILES, "items": {"type": "string"}, "description": "The files the service is built from, relative to the sandbox's work folder, its Dockerfile among them. Its folder is built into an image first."},
            "pretty": {"type": "boolean"},
        }},
        "sandbox_container_create": {"type": "object", "required": ["revision"], "properties": {
            "revision": text("The revision sandbox_project_preview gave for a new service."),
            "pretty": {"type": "boolean"},
        }},
        "sandbox_service_action": {"type": "object", "required": ["name", "action"], "properties": {
            "name": text("The service's name or id."),
            "action": {"type": "string", "enum": SERVICE_ACTIONS},
            "revision": text("Needed for rebuild: the revision sandbox_project_preview gave."),
            "pretty": {"type": "boolean"},
        }},
        "sandbox_job_cancel": {"type": "object", "required": ["id"], "properties": {
            "id": {"type": "integer", "minimum": 0, "description": "The job_id an action gave back."},
            "pretty": {"type": "boolean"},
        }},
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Condvar;

    use super::*;
    use crate::sandbox::operations::MemJournal;
    use crate::sandbox::vm::{CancelReason, Capacity, Commands, EngineState, Health, Installer, InventorySnapshot, JobResult, Recovery, Services, Storage, VmResult};

    #[derive(Default)]
    struct Fake {
        runs: Mutex<Vec<Vec<String>>>,
        block: Mutex<bool>,
        wake: Condvar,
    }
    impl Fake {
        fn unblock(&self) {
            *self.block.lock().unwrap() = false;
            self.wake.notify_all();
        }
        fn runs(&self) -> Vec<Vec<String>> {
            self.runs.lock().unwrap().clone()
        }
    }
    impl Commands for Fake {
        fn run(&self, _: &OperationKey, _: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            self.runs.lock().unwrap().push(job.args.clone());
            let mut held = self.block.lock().unwrap();
            while *held {
                held = self.wake.wait(held).unwrap();
            }
            Ok(JobResult { exit_code: 0, stdout: b"done".to_vec(), stderr: Vec::new() })
        }
        fn cancel(&self, _: &OperationKey, _: CancelReason) -> VmResult<()> {
            Ok(())
        }
    }
    impl Health for Fake {
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
    }
    impl Storage for Fake {
        fn inventory(&self) -> VmResult<InventorySnapshot> {
            Ok(InventorySnapshot { state: EngineState::Ready, resources: Vec::new() })
        }
    }
    impl Capacity for Fake {}
    impl Services for Fake {}
    impl Recovery for Fake {}
    impl Installer for Fake {}

    #[derive(Default)]
    struct Shop(Mutex<Vec<Resource>>);
    impl Feed for Shop {
        fn resources(&self) -> Vec<Resource> {
            self.0.lock().unwrap().clone()
        }
        fn jobs(&self) -> Vec<super::super::agent_reads::Job> {
            Vec::new()
        }
        fn events(&self) -> Vec<super::super::agent_reads::Event> {
            Vec::new()
        }
    }
    impl Shop {
        fn add(&self, name: &str, chat: &str, generation: u64) {
            self.0.lock().unwrap().push(Resource {
                id: format!("id-{name}"), kind: "service".into(), name: name.into(), owner_chat: chat.into(), project: "P".into(),
                state: "running".into(), generation, ..Default::default()
            });
        }
        fn bump(&self, name: &str) {
            for r in self.0.lock().unwrap().iter_mut().filter(|r| r.name == name) {
                r.generation += 1;
            }
        }
    }

    const NOW: u64 = 1_000_000;
    const WAIT: Duration = Duration::from_millis(300);

    fn me(chat: &str) -> Caller {
        Caller { chat: chat.into(), project: "P".into() }
    }

    fn setup(heavy: usize) -> (Shop, Arc<Fake>, Arc<Operations>, Previews) {
        let shop = Shop::default();
        shop.add("api", "chat-a", 3);
        shop.add("db", "chat-a", 5);
        shop.add("theirs", "chat-b", 1);
        let engine = Arc::new(Fake::default());
        let ops = Arc::new(Operations::open(engine.clone(), Arc::new(MemJournal::default()), heavy));
        (shop, engine, ops, Previews::default())
    }

    fn asked(planned: Planned) -> Request {
        match planned {
            Planned::Ask { request, .. } => request,
            Planned::Done(out) => panic!("expected a card, got {out}"),
        }
    }

    fn answered(planned: Planned) -> Value {
        match planned {
            Planned::Done(out) => out,
            Planned::Ask { what, .. } => panic!("expected an answer, got a card for {what}"),
        }
    }

    fn revision(out: &Value) -> String {
        out["revision"].as_str().unwrap_or_else(|| panic!("no revision: {out}")).to_string()
    }

    #[test]
    fn a_revision_carries_to_another_session_of_the_same_chat_only() {
        let (shop, _engine, ops, held) = setup(2);
        let rev = revision(&preview(&shop, &me("chat-a"), &held, "api", "shop/api:dev", &[], NOW));
        // Another MCP session of the chat that names no project (the bridge route).
        let other_session = Caller { chat: "chat-a".into(), project: String::new() };
        let req = asked(plan_service_action(&ops, &shop, &other_session, &held, "api", "rebuild", &rev, NOW));
        assert_eq!(req.resource, "api");
        let other_chat = Caller { chat: "chat-b".into(), project: String::new() };
        assert_eq!(preflight(&shop, &other_chat, &held, &rev, "rebuild", NOW).unwrap_err()["code"], "not_found");
        let other_project = Caller { chat: "chat-a".into(), project: "Q".into() };
        assert_eq!(preflight(&shop, &other_project, &held, &rev, "rebuild", NOW).unwrap_err()["code"], "not_found");
    }

    #[test]
    fn a_job_that_failed_or_never_ran_changed_nothing() {
        use crate::sandbox::operations::Kind;
        let job = |state: JobState| Job {
            id: 1,
            key: OperationKey("agent:r".into()),
            owner: OwnerKey::new("chat-a", "shop"),
            resource: "probe".into(),
            generation: Generation(0),
            kind: Kind::Run,
            state,
            outcome: None,
            progress: vec![],
            journal_error: None,
        };
        for state in [JobState::Failed("VM operation not available: run".into()), JobState::Cancelled, JobState::Interrupted] {
            assert_eq!(job_view(&job(state.clone()))["changed_resources"], json!([]), "{state:?}");
        }
        for state in [JobState::Queued, JobState::Running, JobState::Succeeded, JobState::Uncertain("look".into())] {
            assert_eq!(job_view(&job(state.clone()))["changed_resources"], json!(["probe"]), "{state:?}");
        }
    }

    #[test]
    fn an_action_whose_job_failed_is_not_ok() {
        use crate::sandbox::operations::Kind;
        let job = |state: JobState| Job {
            id: 1,
            key: OperationKey("agent:stop:api:0".into()),
            owner: OwnerKey::new("chat-a", "shop"),
            resource: "api".into(),
            generation: Generation(0),
            kind: Kind::Run,
            state,
            outcome: None,
            progress: vec![],
            journal_error: None,
        };
        let out = action_view(&job(JobState::Failed("exit code 125: no container with name \"api\"".into())));
        assert_eq!((&out["ok"], &out["code"], &out["state"]), (&json!(false), &json!("failed"), &json!("failed")), "{out}");
        assert!(out["error"].as_str().unwrap().contains("no container"), "{out}");
        for state in [JobState::Queued, JobState::Running, JobState::Succeeded] {
            assert_eq!(action_view(&job(state.clone()))["ok"], true, "{state:?}");
        }
    }

    #[test]
    fn a_service_from_files_builds_its_dockerfiles_folder() {
        let files = |list: &[&str]| list.iter().map(|f| f.to_string()).collect::<Vec<_>>();
        assert_eq!(files_build("Shop/api", &files(&["api/app.py", "api/Dockerfile"])).unwrap(), json!({"context": "work/api", "dockerfile": "work/api/Dockerfile", "tag": "shop-api"}));
        assert_eq!(files_build("web", &files(&["work/web/Containerfile"])).unwrap()["context"], "work/web");
        assert_eq!(files_build("web", &files(&["Dockerfile"])).unwrap()["context"], "work");
        assert_eq!(files_build("web", &files(&["web/app.py"])).unwrap_err()["code"], "bad_request");
    }

    #[test]
    fn cancelling_an_ended_job_says_it_already_finished() {
        let (shop, _engine, ops, held) = setup(2);
        let rev = revision(&preview(&shop, &me("chat-a"), &held, "api", "shop/api:dev", &[], NOW));
        let done = submit(ops.clone(), asked(plan_service_action(&ops, &shop, &me("chat-a"), &held, "api", "rebuild", &rev, NOW)), WAIT);
        assert_eq!(done["phase"], "succeeded");
        let out = cancel(&ops, &me("chat-a"), done["job_id"].as_u64().unwrap());
        assert_eq!((&out["ok"], &out["code"], &out["error"]), (&json!(false), &json!("already_done"), &json!(ALREADY_DONE)), "{out}");
        assert_eq!(out["phase"], "succeeded", "the job is left as it ended");
        assert!(out.get("cancel_requested").is_none(), "{out}");
    }

    #[test]
    fn an_agent_rebuilds_only_its_api_and_the_tab_sees_the_same_job() {
        let (shop, engine, ops, held) = setup(2);
        let rev = revision(&preview(&shop, &me("chat-a"), &held, "api", "shop/api:dev", &[], NOW));
        let req = asked(plan_service_action(&ops, &shop, &me("chat-a"), &held, "api", "rebuild", &rev, NOW));
        assert_eq!((req.resource.as_str(), req.generation, req.heavy), ("api", Generation(3), true));
        let out = submit(ops.clone(), req, WAIT);
        assert_eq!(out["phase"], "succeeded");
        assert_eq!(out["changed_resources"], json!(["api"]));
        assert_eq!(engine.runs(), vec![vec!["rebuild", "api", "--image", "shop/api:dev"]]);
        let id = out["job_id"].as_u64().unwrap();
        assert_eq!(status(&ops, &me("chat-a"), id), out, "the tab and the tool read one job");
    }

    #[test]
    fn a_repeat_or_a_reconnect_gets_the_first_job_and_the_engine_works_once() {
        let (shop, engine, ops, held) = setup(2);
        let rev = revision(&preview(&shop, &me("chat-a"), &held, "web", "", &["web/Dockerfile".into()], NOW));
        let first = submit(ops.clone(), asked(plan_create(&ops, &shop, &me("chat-a"), &held, &rev, NOW)), WAIT);
        shop.add("web", "chat-a", 1);
        let again = answered(plan_create(&ops, &shop, &me("chat-a"), &held, &rev, NOW));
        assert_eq!(again["job_id"], first["job_id"]);
        assert_eq!(engine.runs().len(), 1);
        let restart = |ops: &Operations| plan_service_action(ops, &shop, &me("chat-a"), &held, "db", "restart", "", NOW);
        *engine.block.lock().unwrap() = true;
        let job = submit(ops.clone(), asked(restart(&ops)), WAIT);
        assert_eq!(job["phase"], "running");
        assert_eq!(answered(restart(&ops))["job_id"], job["job_id"], "a retry while it runs is the same job");
        engine.unblock();
        let id = job["job_id"].as_u64().unwrap();
        let began = std::time::Instant::now();
        while status(&ops, &me("chat-a"), id)["phase"] != "succeeded" {
            assert!(began.elapsed() < Duration::from_secs(30), "the job did not end well in 30 s");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(engine.runs().len(), 2);
        let second = submit(ops.clone(), asked(restart(&ops)), WAIT);
        assert_ne!(second["job_id"], job["job_id"], "a second restart after the first finished is new work");
        assert_eq!(engine.runs().len(), 3);
    }

    #[test]
    fn a_job_the_tab_started_for_this_chat_is_its_own() {
        let (_, _, ops, _) = setup(2);
        // The tab's transfer: owned by the chat's own sandbox key, as `panel::service_change` makes it.
        let mut tab = request(&me("chat-a"), "tab-transfer-1".into(), "api", 3, vec!["transfer".into(), "api".into()], true);
        tab.owner = OwnerKey::new("chat-a", "chat-a");
        let id = ops.start(tab).unwrap().id;
        let read = status(&ops, &me("chat-a"), id);
        assert_eq!((read["job_id"].as_u64(), read["state"].as_str()), (Some(id), Some("succeeded")), "{read}");
        assert_eq!(read["state"], read["phase"], "the same word under both names");
        assert_eq!(cancel(&ops, &me("chat-a"), id)["job_id"].as_u64(), Some(id));
        // Never another chat's, nor this chat's job in another project.
        assert_eq!(status(&ops, &me("chat-b"), id)["code"], "not_found");
        let mut other = request(&me("chat-a"), "elsewhere-1".into(), "api", 3, vec!["up".into(), "api".into()], false);
        other.owner = OwnerKey::new("chat-a", "Q");
        let theirs = ops.start(other).unwrap().id;
        assert_eq!(status(&ops, &me("chat-a"), theirs)["code"], "not_found");
        assert_eq!(cancel(&ops, &me("chat-a"), theirs)["code"], "not_found");
    }

    #[test]
    fn another_chat_is_refused_everywhere() {
        let (shop, _, ops, held) = setup(2);
        let rev = revision(&preview(&shop, &me("chat-a"), &held, "web", "web:1", &[], NOW));
        assert_eq!(answered(plan_create(&ops, &shop, &me("chat-b"), &held, &rev, NOW))["code"], "not_found");
        assert_eq!(answered(plan_service_action(&ops, &shop, &me("chat-b"), &held, "api", "stop", "", NOW))["code"], "not_found");
        assert_eq!(answered(plan_service_action(&ops, &shop, &me("chat-a"), &held, "theirs", "stop", "", NOW))["code"], "not_found");
        let job = submit(ops.clone(), asked(plan_create(&ops, &shop, &me("chat-a"), &held, &rev, NOW)), WAIT);
        let id = job["job_id"].as_u64().unwrap();
        assert_eq!(cancel(&ops, &me("chat-b"), id)["code"], "not_found");
        assert_eq!(status(&ops, &me("chat-b"), id)["code"], "not_found");
        let elsewhere = Caller { chat: "chat-a".into(), project: "Q".into() };
        assert_eq!(status(&ops, &elsewhere, id)["code"], "not_found");
    }

    #[test]
    fn a_changed_neighbour_or_an_old_preview_is_refused() {
        let (shop, engine, ops, held) = setup(2);
        let rev = revision(&preview(&shop, &me("chat-a"), &held, "api", "api:2", &[], NOW));
        shop.bump("db");
        assert_eq!(answered(plan_service_action(&ops, &shop, &me("chat-a"), &held, "api", "rebuild", &rev, NOW))["code"], "preview_stale");
        let rev = revision(&preview(&shop, &me("chat-a"), &held, "api", "api:2", &[], NOW));
        shop.bump("api");
        assert_eq!(answered(plan_service_action(&ops, &shop, &me("chat-a"), &held, "api", "rebuild", &rev, NOW))["code"], "preview_stale");
        let rev = revision(&preview(&shop, &me("chat-a"), &held, "api", "api:2", &[], NOW));
        let late = NOW + PREVIEW_TTL_MS;
        assert_eq!(answered(plan_service_action(&ops, &shop, &me("chat-a"), &held, "api", "rebuild", &rev, late))["code"], "preview_expired");
        assert_eq!(answered(plan_create(&ops, &shop, &me("chat-a"), &held, &rev, NOW))["code"], "wrong_preview");
        assert!(engine.runs().is_empty());
    }

    #[test]
    fn cancel_stops_only_the_owned_queued_job() {
        let (shop, engine, ops, held) = setup(1);
        *engine.block.lock().unwrap() = true;
        let one = revision(&preview(&shop, &me("chat-a"), &held, "one", "one:1", &[], NOW));
        let two = revision(&preview(&shop, &me("chat-a"), &held, "two", "two:1", &[], NOW));
        let first = submit(ops.clone(), asked(plan_create(&ops, &shop, &me("chat-a"), &held, &one, NOW)), WAIT);
        assert_eq!(first["phase"], "running");
        let second = submit(ops.clone(), asked(plan_create(&ops, &shop, &me("chat-a"), &held, &two, NOW)), WAIT);
        assert_eq!(second["phase"], "queued");
        let cancelled = cancel(&ops, &me("chat-a"), second["job_id"].as_u64().unwrap());
        assert_eq!((cancelled["phase"].clone(), cancelled["failure_code"].clone()), (json!("cancelled"), json!("cancelled")));
        engine.unblock();
        let id = first["job_id"].as_u64().unwrap();
        for _ in 0..200 {
            if status(&ops, &me("chat-a"), id)["phase"] == "succeeded" {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(status(&ops, &me("chat-a"), id)["phase"], "succeeded");
        assert_eq!(engine.runs().len(), 1, "the cancelled job never reached the engine");
    }

    #[test]
    fn bad_input_and_missing_services_never_reach_the_engine() {
        let (shop, engine, ops, held) = setup(2);
        let a = me("chat-a");
        for (service, image, files) in [
            ("-rf", "x:1", vec![]),
            ("api", "x 1", vec![]),
            ("api", "--privileged", vec![]),
            ("api", "", vec!["../secrets".to_string()]),
            ("api", "", vec!["C:/Windows".to_string()]),
            ("api", "x:1", vec!["a".to_string()]),
            ("api", "", vec![]),
        ] {
            assert_eq!(preview(&shop, &a, &held, service, image, &files, NOW)["code"], "bad_request", "{service} {image} {files:?}");
        }
        assert_eq!(answered(plan_service_action(&ops, &shop, &a, &held, "ghost", "start", "", NOW))["code"], "not_found");
        assert_eq!(answered(plan_service_action(&ops, &shop, &a, &held, "api", "rebuild", "", NOW))["code"], "needs_preview");
        let bad = answered(plan_service_action(&ops, &shop, &a, &held, "api", "down -v", "", NOW));
        assert_eq!(bad["code"], "bad_action");
        assert_eq!(bad["error"], "action must be one of start, stop, restart, rebuild, recover, pause, resume, kill, rename.");
        assert_eq!(answered(plan_create(&ops, &shop, &a, &held, "nope", NOW))["code"], "not_found");
        assert!(engine.runs().is_empty());
    }

    #[test]
    fn a_private_pull_never_carries_credentials() {
        let (shop, engine, _, held) = setup(2);
        let a = me("chat-a");
        assert_eq!(preview(&shop, &a, &held, "web", "user:hunter22@registry.example.com/web:1", &[], NOW)["code"], "bad_request");
        let ok = preview(&shop, &a, &held, "web", "registry.example.com/team/web@sha256:abc123", &[], NOW);
        assert_eq!(ok["ok"], true, "{ok}");
        assert!(preview(&shop, &a, &held, "web", "alpine@sha256:abc", &[], NOW)["ok"] == true);
        assert!(!ok.to_string().contains("hunter22"));
        assert!(engine.runs().is_empty(), "a preview never pulls");
    }

    #[test]
    fn stop_keeps_the_data() {
        let (shop, engine, ops, held) = setup(2);
        let req = asked(plan_service_action(&ops, &shop, &me("chat-a"), &held, "db", "stop", "", NOW));
        assert!(matches!(&req.action, Action::Run(spec) if spec.program == "service" && spec.args == ["stop", "db"] && spec.env.is_empty()));
        assert!(!req.heavy);
        assert_eq!(submit(ops.clone(), req, WAIT)["phase"], "succeeded");
        assert_eq!(engine.runs(), vec![vec!["stop", "db"]]);
    }

    #[test]
    fn previews_are_capped_per_chat() {
        let (shop, _, _, held) = setup(2);
        for i in 0..(MAX_PREVIEWS_PER_CHAT + 5) {
            revision(&preview(&shop, &me("chat-a"), &held, &format!("s{i}"), "x:1", &[], NOW + i as u64));
        }
        assert_eq!(held.0.lock().unwrap().len(), MAX_PREVIEWS_PER_CHAT);
    }

    #[test]
    fn every_action_has_a_schema_and_none_is_a_read() {
        let schemas = schemas();
        for name in ACTION_TOOLS {
            assert!(schemas[name]["properties"].is_object(), "{name} has no schema");
            assert!(!super::super::agent_reads::READ_ONLY_TOOLS.contains(name), "{name} must stay out of Ask and Plan");
        }
        assert_eq!(schemas.as_object().unwrap().len(), ACTION_TOOLS.len());
    }
}
