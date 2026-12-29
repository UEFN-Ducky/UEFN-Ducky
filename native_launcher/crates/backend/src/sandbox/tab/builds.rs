//! The tab's Builds and Activity pages: build history, watch and cancel; jobs and their timeline.

use std::sync::Arc;

use serde_json::{json, Value};

use super::data::backup_job;
use super::Fields;
use crate::api::Api;
use crate::sandbox::events::Reader;
use crate::sandbox::inventory::Row;
use crate::sandbox::panel::{asking_chat, no_engine, pick, refusal, unsupported, utc_ms};
use crate::sandbox::vm::OwnerKey;

/// The panel methods [`answer`] serves.
pub const SERVED: &[&str] = &[
    "sandbox_build_start",
    "sandbox_build_secrets",
    "sandbox_build_ssh",
    "sandbox_build_cache",
    "sandbox_build_history",
    "sandbox_build_watch",
    "sandbox_build_cancel",
    "sandbox_jobs",
    "sandbox_job",
    "sandbox_job_cancel",
    "sandbox_timeline",
];

pub async fn answer(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    use crate::sandbox::inventory;
    use crate::sandbox::vm::build::{cache, secrets, ssh};
    match name {
        // The build form's request names a folder; a compose service's build names its service.
        "sandbox_build_start" => match form_request(&args) {
            Some(request) => tokio::task::spawn_blocking(move || start_build(asking_chat(&args), request))
                .await
                .unwrap_or_else(|error| refusal("unknown", error.to_string(), None)),
            None => super::compose::answer(api, name, args).await,
        },
        "sandbox_build_secrets" => secrets::tab(api, name, args).await,
        "sandbox_build_ssh" => ssh::tab(api, name, args).await,
        "sandbox_build_cache" => cache::tab(api, name, args).await,
        "sandbox_build_history" | "sandbox_build_watch" | "sandbox_build_cancel" => {
            let inv = inventory::shared();
            tokio::task::spawn_blocking(move || {
                use crate::sandbox::{builds, vm};
                let rows: Vec<Row> = inv.as_deref().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                let history = |chat: &str| builds::history(chat);
                match name {
                    "sandbox_build_history" => build_history_answer(&args, &rows, &history),
                    "sandbox_build_watch" => build_watch_answer(&args, &rows, &history),
                    // Reads the engine's state only: no VM answers `disconnected`.
                    _ => {
                        let stop = |chat: &str, id: u64| builds::cancel(vm::production_for(chat).ok_or(builds::NO_VM)?.as_ref(), chat, id);
                        cancel_build(&args, &rows, &history, (!vm::every_vm().is_empty()).then_some(stop))
                    }
                }
            })
            .await
            .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
        }
        "sandbox_jobs" | "sandbox_job" | "sandbox_job_cancel" | "sandbox_timeline" => {
            let inv = inventory::shared();
            tokio::task::spawn_blocking(move || {
                use crate::sandbox::project_services;
                let rows: Vec<Row> = inv.as_deref().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
                // The one journal: the same `Operations` the agent tools read and cancel through.
                let ops = project_services::operations();
                // `""`: the tab named no chat, so every chat's jobs.
                let list = |chat: &str| if chat.is_empty() { ops.list_all() } else { ops.list(chat) };
                match name {
                    "sandbox_jobs" => jobs_answer_with(&args, &rows, &list, &crate::sandbox::tab_jobs_kept()),
                    // A backup settles in its own call and keeps no journal entry: its id finds its manifest.
                    // The tab's own Start / Stop / Restart run as tab jobs (`tab-…` ids).
                    "sandbox_job" if crate::sandbox::tab_job_status(&pick(&args, "job_id")).is_some() => {
                        let id = pick(&args, "job_id");
                        let mut out = json!({"ok": true, "job": crate::sandbox::tab_job_status(&id)});
                        if let Some(bytes) = crate::sandbox::volume_tools::progress(&id) {
                            out["job"]["done_bytes"] = json!(bytes);
                        }
                        out
                    }
                    "sandbox_job" => Some(job_answer(&args, &rows, &list))
                        .filter(|out| out["code"] != "not_found")
                        .or_else(|| backup_job(&args, &crate::app_data_dir().join("sandbox-backups")))
                        .unwrap_or_else(|| no_job(&args)),
                    // A volume job runs outside the journal and stops itself.
                    "sandbox_job_cancel" if crate::sandbox::volume_tools::cancel(&pick(&args, "job_id")) => {
                        json!({"ok": true, "job": crate::sandbox::tab_job_status(&pick(&args, "job_id")), "cancel_requested": true})
                    }
                    "sandbox_job_cancel" => cancel_job(&args, &rows, &list, |id, owner| ops.cancel(id, owner)),
                    _ => timeline_answer(&args, &list, &stored_events),
                }
            })
            .await
            .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
        }
        _ => unsupported(name),
    }
}

// ── the Activity page: jobs, one job, cancel, timeline ─────────────────────────────

use crate::sandbox::operations::{Job, JobState, OpError};

type JobList<'a> = &'a dyn Fn(&str) -> Vec<Job>;

/// The chats whose jobs the tab may show: the asking chat, else every chat with a row.
pub(super) fn job_chats(args: &Fields, rows: &[Row]) -> Vec<String> {
    let asking = asking_chat(args);
    if !asking.is_empty() {
        return vec![asking];
    }
    let mut chats: Vec<String> = rows.iter().map(|r| r.owner_chat.clone()).filter(|c| !c.is_empty()).collect();
    chats.sort();
    chats.dedup();
    chats
}

/// One job as `SandboxJob` (panel.ts). `started` is 0: the journal keeps no times.
pub(super) fn page_job(job: &Job, rows: &[Row]) -> Value {
    let (state, error) = match &job.state {
        JobState::Queued => ("queued", None),
        JobState::Running => ("running", None),
        JobState::Succeeded => ("done", None),
        JobState::Failed(why) | JobState::Uncertain(why) => ("failed", Some(why.clone())),
        JobState::Cancelled => ("cancelled", None),
        JobState::Interrupted => ("failed", Some("Ducky stopped before the engine finished it; run it again.".to_string())),
    };
    // The operation key starts with the verb word (`up/<request>/<sandbox>/<service>@<gen>`).
    let action = job.key.0.split('/').next().unwrap_or_default();
    let service_of = |r: &Row| serde_json::from_str::<Value>(&r.detail).ok().and_then(|d| d["service"].as_str().map(String::from));
    let row_id = rows.iter().find(|r| r.owner_chat == job.owner.chat && (r.name == job.resource || service_of(r).as_deref() == Some(job.resource.as_str()))).map(|r| r.id.clone());
    json!({
        "id": job.id.to_string(),
        "job_id": job.id,
        "row_id": row_id,
        "action": action,
        "kind": format!("service {action}"),
        "resource": job.resource,
        // Every chat's jobs share the page when no chat asks: each names its own.
        "chat": job.owner.chat,
        "state": state,
        "started": 0,
        "ended": null,
        "error": error,
        "lines": job.progress,
    })
}

/// The job `job_id` names among the chats the caller may see.
fn find_job(args: &Fields, list: JobList) -> Option<Job> {
    let id = pick(args, "job_id").trim().parse::<u64>().ok().or_else(|| args.get("job_id").and_then(Value::as_u64))?;
    tab_jobs(args, list).into_iter().find(|job| job.id == id)
}

/// The jobs the caller may see: the asking chat's, else every chat's (`list("")`). Read from
/// the journal, never from the rows: a chat whose only job failed has no row, so an agent's
/// failed create and the tab's own were missing from the tab (S9.23).
fn tab_jobs(args: &Fields, list: JobList) -> Vec<Job> {
    list(&asking_chat(args))
}

fn no_job(args: &Fields) -> Value {
    refusal("not_found", format!("No job '{}' in the Sandbox tab.", pick(args, "job_id")), None)
}

/// `sandbox_jobs(cursor, limit)`: `SandboxPage<SandboxJob>`, newest first.
#[cfg(test)]
fn jobs_answer(args: &Fields, rows: &[Row], list: JobList) -> Value {
    jobs_answer_with(args, rows, list, &[])
}

/// [`jobs_answer`] with the tab's own Start / Stop / Restart jobs (`tab_job`) first, newest
/// first: they ran outside the journal, so Activity said "No jobs yet" after a stack Stop.
fn jobs_answer_with(args: &Fields, rows: &[Row], list: JobList, tab: &[Value]) -> Value {
    let chat = asking_chat(args);
    let mut all: Vec<Value> = tab.iter().rev().filter_map(|job| tab_job_item(job, rows, &chat)).collect();
    let mut journal: Vec<Job> = tab_jobs(args, list);
    journal.sort_by(|a, b| b.id.cmp(&a.id));
    all.extend(journal.iter().map(|job| page_job(job, rows)));
    let from = pick(args, "cursor").parse::<usize>().unwrap_or(0).min(all.len());
    let limit = args.get("limit").and_then(Value::as_u64).map_or(100, |l| l.clamp(1, 500) as usize);
    let to = (from + limit).min(all.len());
    json!({"ok": true, "items": all[from..to].to_vec(), "next_cursor": (to < all.len()).then(|| to.to_string())})
}

/// One tab job (`tab-sandbox_action-<action>-<row id>-<generation>`) as `SandboxJob`; with an
/// asking chat, only a job on one of its rows (a project row names its chat).
fn tab_job_item(job: &Value, rows: &[Row], chat: &str) -> Option<Value> {
    let id = job["id"].as_str()?;
    let (action, rest) = id.strip_prefix("tab-sandbox_action-")?.split_once('-')?;
    let target = rest.rsplit_once('-').map_or(rest, |(target, _)| target);
    let owner = match target.strip_prefix("stack:") {
        Some(stack) => stack.split_once('/').map(|(owner, _)| owner.to_string()),
        None => rows.iter().find(|r| r.id == target).map(|r| r.owner_chat.clone()),
    };
    if !chat.is_empty() && owner.as_deref() != Some(chat) {
        return None;
    }
    let resource = target.strip_prefix("stack:").and_then(|s| s.split_once('/')).map(|(_, project)| project.to_string())
        .or_else(|| rows.iter().find(|r| r.id == target).map(|r| r.name.clone()))
        .unwrap_or_else(|| target.to_string());
    Some(json!({
        "id": id,
        "row_id": target,
        "action": action,
        "kind": format!("tab {action}"),
        "resource": resource,
        "state": job["state"],
        "started": job["started"].as_u64().unwrap_or(0),
        "ended": job["ended"],
        "error": job["error"],
        "lines": [],
    }))
}

/// `sandbox_job(job_id)`: `{job}` (VolumesPage's `VolumeJob` reads the same fields).
fn job_answer(args: &Fields, rows: &[Row], list: JobList) -> Value {
    match find_job(args, list) {
        Some(job) => json!({"ok": true, "job": page_job(&job, rows)}),
        None => no_job(args),
    }
}

/// `sandbox_job_cancel(job_id)`: the owner comes from the journal, never the arguments.
fn cancel_job(args: &Fields, rows: &[Row], list: JobList, cancel: impl FnOnce(u64, &OwnerKey) -> Result<Job, OpError>) -> Value {
    let Some(job) = find_job(args, list) else { return no_job(args) };
    if !matches!(job.state, JobState::Queued | JobState::Running) {
        let mut out = refusal("already_done", crate::sandbox::tools::agent_actions::ALREADY_DONE.into(), None);
        out["job"] = page_job(&job, rows);
        return out;
    }
    match cancel(job.id, &job.owner) {
        Ok(job) => json!({"ok": true, "job": page_job(&job, rows), "cancel_requested": true}),
        Err(OpError::NotFound | OpError::NotOwner) => no_job(args),
        Err(error) => refusal("conflict", error.to_string(), None),
    }
}

/// Every event the store keeps for (chat, project), oldest first. The tab reads every owner.
fn stored_events(chat: &str, project: &str) -> Vec<crate::sandbox::events::Event> {
    let store = crate::sandbox::events::store();
    let (mut out, mut after) = (Vec::new(), 0);
    while let Ok(page) = store.page(Reader::Ui, chat, project, after, 1000) {
        out.extend(page.events);
        match page.next {
            Some(next) if next > after => after = next,
            _ => break,
        }
    }
    out
}

/// `sandbox_timeline(job_id, filter)`: `TimelineReply`, the job's service's events oldest first.
// ponytail: events carry no job id in production (`op_id` is unset), so the job's service stands in for it.
fn timeline_answer(args: &Fields, list: JobList, events: &dyn Fn(&str, &str) -> Vec<crate::sandbox::events::Event>) -> Value {
    use crate::sandbox::events::Kind;
    let Some(job) = find_job(args, list) else { return no_job(args) };
    let filter = args.get("filter").cloned().unwrap_or(Value::Null);
    let service = filter["service"].as_str().filter(|s| !s.is_empty()).unwrap_or(&job.resource).to_string();
    let since = filter["since"].as_u64().unwrap_or(0);
    let mut list: Vec<(u64, u64, Value)> = events(&job.owner.chat, &job.owner.sandbox)
        .into_iter()
        .filter(|e| e.draft.service == service)
        .map(|e| {
            let d = &e.draft;
            let kind = match d.kind {
                Kind::Lifecycle | Kind::Health | Kind::Exit => "state",
                Kind::Limit | Kind::Stats => "stats",
                Kind::Build | Kind::Operation => "stage",
            };
            (utc_ms(&e.at), e.seq, json!({"at": utc_ms(&e.at), "kind": kind, "text": d.said(), "service": d.service}))
        })
        .filter(|(at, _, _)| *at >= since)
        .collect();
    list.sort_by_key(|(at, seq, _)| (*at, *seq));
    json!({"ok": true, "jobId": job.id.to_string(), "events": list.into_iter().map(|(_, _, e)| e).collect::<Vec<_>>(), "gaps": []})
}

// ── the Builds page: start, history, watch, cancel ──────────────────────────────

use crate::sandbox::builds::{self, History, Record};

/// The build form's request (`{context, dockerfile, tag, cache, secrets, ssh, cache_repo,
/// cache_write, platforms, …}`) as it is: `builds::parse` reads and checks every field, and
/// refuses one it doesn't know. None: a compose service's build.
fn form_request(args: &Fields) -> Option<Value> {
    let request = args.get("request")?;
    request.get("context").and_then(Value::as_str).filter(|context| !context.trim().is_empty())?;
    Some(request.clone())
}

/// How long a start waits for the build's record before it answers: the panel's call ends at 30 s.
const BUILD_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// The person's own build from the form: `{build}` as soon as it is recorded; it goes on by
/// itself and `sandbox_build_watch` follows it. A refusal before that comes back as the answer.
fn start_build(chat: String, request: Value) -> Value {
    use crate::sandbox::{inventory, registry, tools, vm};
    if chat.is_empty() {
        return refusal("invalid", "sandbox_build_start needs the chat whose folder it builds (chat_id); nothing ran.".into(), None);
    }
    let before = builds::history(&chat).last_id;
    let owner = OwnerKey::new(chat.clone(), String::new());
    let image = vm::build::image_name(&owner, &pick(&Fields::from_iter([("request".to_string(), request.clone())]), "tag"));
    let asked = chat.clone();
    let work = move || {
        let engine = vm::production_for(&asked);
        let to_box = |path: &std::path::Path| vm::paths::client_path(&path.to_string_lossy());
        // As an agent's build: permitted, then pulled when missing (the build itself never pulls).
        let bases = |bases: &[String]| {
            tools::bases_ok(bases)?;
            if let Some(engine) = engine.as_deref() {
                engine.wake().map_err(|error| error.to_string())?;
            }
            builds::fetch_bases(registry::shared(), &owner, bases, &builds::history(&asked))
        };
        let built = builds::image_build_by(vm::build::cache::Asker::Person, engine.as_deref(), &owner, &asked, &request, &to_box, &bases);
        if let Some(image) = built.as_ref().ok().and_then(|answer| answer["image"].as_str()) {
            inventory::image_ran_by(image, &asked);
        }
        built.map(|_| ())
    };
    begun(BUILD_WAIT, work, || builds::history(&chat).records.into_iter().find(|r| r.id > before && r.target == image))
}

/// Runs `work` on its own thread and answers the build once `recorded` finds it, or why it was
/// refused before it was recorded.
#[allow(clippy::disallowed_methods)] // sleeps on the panel's blocking pool only
fn begun(wait: std::time::Duration, work: impl FnOnce() -> Result<(), String> + Send + 'static, recorded: impl Fn() -> Option<Record>) -> Value {
    let (sent, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(work());
    });
    let until = std::time::Instant::now() + wait;
    loop {
        let end = ended.recv_timeout(std::time::Duration::from_millis(200));
        if let Some(record) = recorded() {
            return json!({"ok": true, "build": page_build(&record)});
        }
        match end {
            Ok(Err(why)) => return refusal("invalid", why, None),
            Ok(Ok(())) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return refusal("unknown", "The build stopped before it was recorded.".into(), Some("Try again.")),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if std::time::Instant::now() >= until => {
                return refusal("setting_up", "Ducky is still starting its VM or fetching the base image. The build goes on and is listed here once it starts.".into(), None);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

type BuildHistory<'a> = &'a dyn Fn(&str) -> History;

/// One build as `BuildsPage.tsx`'s `BuildRecord`. `id` is the build's job id (unique, names its chat).
fn page_build(r: &Record) -> Value {
    let running = r.result == "running";
    // What a Retry sends again: every choice by name, and the chat whose folder it builds.
    let mut request = builds::request_again(r);
    request["chat_id"] = json!(r.chat);
    let stages: Vec<Value> = r
        .stages
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let status = match r.result.as_str() {
                "running" => "running",
                "failed" if r.failed_stage.as_deref() == Some(s.name.as_str()) => "failed",
                "cancelled" => "cancelled",
                _ => "done",
            };
            json!({"id": i.to_string(), "name": s.name, "status": status, "cached": (s.steps > 0 && s.unknown == 0).then_some(s.cached == s.steps), "elapsed_s": null})
        })
        .collect();
    // ponytail: a stage's log is one text; lines are split here and stamped with the build's start.
    let log: Vec<Value> = r
        .stages
        .iter()
        .enumerate()
        .flat_map(|(i, s)| s.log.lines().map(move |text| json!({"at": r.started, "stream": "stdout", "text": text, "stage": i.to_string()})))
        .collect();
    json!({
        "id": r.job,
        "build": r.id,
        "source": "chat",
        "status": r.result,
        "request": request,
        "revision": r.revision,
        "started": r.started,
        "finished": (!running).then_some(r.started + r.seconds),
        "stages": stages,
        "cache": r.stages_known.then(|| json!({"hits": r.stages.iter().map(|s| s.cached).sum::<usize>(), "misses": r.stages.iter().map(|s| s.built).sum::<usize>()})),
        "image": r.image_id,
        "log": log,
        "log_truncated": false,
        "changed_inputs": r.changes,
        "error": r.error,
    })
}

/// The chats' records: the asking chat's, else every chat with a row. Each record stays
/// with the chat whose history holds it.
fn chat_builds(args: &Fields, rows: &[Row], history: BuildHistory) -> Vec<Record> {
    build_chats(args, rows, crate::sandbox::builds::chats).iter().flat_map(|chat| history(chat).records.into_iter().map(move |mut r| {
        r.chat = chat.clone();
        r
    })).collect()
}

/// Whose builds the page shows: the asking chat's; else every chat with a row and every chat
/// with a build history (`saved`). A chat with builds but no live row (its containers gone,
/// the VM asleep) was missing, so the page listed no build at all.
fn build_chats(args: &Fields, rows: &[Row], saved: impl FnOnce() -> Vec<String>) -> Vec<String> {
    let mut chats = job_chats(args, rows);
    if asking_chat(args).is_empty() {
        chats.extend(saved());
        chats.sort();
        chats.dedup();
    }
    chats
}

fn find_build(args: &Fields, rows: &[Row], history: BuildHistory) -> Result<Record, Value> {
    let id = pick(args, "job_id");
    chat_builds(args, rows, history).into_iter().find(|r| r.job == id).ok_or_else(|| refusal("not_found", format!("No build '{id}' in the Sandbox tab."), None))
}

/// `sandbox_build_history(cursor, limit)`: `SandboxPage<BuildRecord>`, newest first.
fn build_history_answer(args: &Fields, rows: &[Row], history: BuildHistory) -> Value {
    let mut all = chat_builds(args, rows, history);
    all.sort_by(|a, b| b.started.total_cmp(&a.started).then(b.id.cmp(&a.id)));
    let from = pick(args, "cursor").parse::<usize>().unwrap_or(0).min(all.len());
    let limit = args.get("limit").and_then(Value::as_u64).map_or(100, |l| l.clamp(1, 500) as usize);
    let to = (from + limit).min(all.len());
    let items: Vec<Value> = all[from..to].iter().map(page_build).collect();
    json!({"ok": true, "items": items, "builds": items, "next_cursor": (to < all.len()).then(|| to.to_string())})
}

/// `sandbox_build_watch(job_id, cursor)`: `{build}` as builds.rs last recorded it, and its lines
/// from `cursor` on (`builds::lines_after`): `lines`, `next` (the next cursor), `missed`.
fn build_watch_answer(args: &Fields, rows: &[Row], history: BuildHistory) -> Value {
    match find_build(args, rows, history) {
        Ok(record) => {
            let cursor = args.get("cursor").and_then(Value::as_u64).or_else(|| pick(args, "cursor").parse().ok()).unwrap_or(0);
            let new = builds::lines_after(&record.chat, record.id, cursor);
            json!({"ok": true, "build": page_build(&record), "lines": new.lines, "next": new.next, "missed": new.missed})
        }
        Err(refused) => refused,
    }
}

/// `sandbox_build_cancel(job_id)`: `builds::cancel` for the chat whose history holds the build.
fn cancel_build(args: &Fields, rows: &[Row], history: BuildHistory, cancel: Option<impl FnOnce(&str, u64) -> Result<(), String>>) -> Value {
    let record = match find_build(args, rows, history) {
        Ok(record) => record,
        Err(refused) => return refused,
    };
    let Some(cancel) = cancel else { return no_engine() };
    match cancel(&record.chat, record.id) {
        Ok(()) => {
            let now = history(&record.chat).records.into_iter().find(|r| r.id == record.id).unwrap_or(record);
            json!({"ok": true, "build": page_build(&now), "cancel_requested": true})
        }
        Err(error) => refusal("conflict", error, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::panel::tests::{api, body_in, container, fields};
    use crate::sandbox::panel::{call, Caller};
    use crate::sandbox::vm::Generation;

    fn body_of(name: &str) -> &'static str {
        body_in(include_str!("builds.rs"), name)
    }

    fn job(id: u64, chat: &str, resource: &str, state: JobState) -> Job {
        Job {
            id,
            key: crate::sandbox::vm::OperationKey(format!("up/r{id}/shop/{resource}@0")),
            owner: OwnerKey::new(chat, "shop"),
            resource: resource.into(),
            generation: Generation(0),
            kind: crate::sandbox::operations::Kind::Run,
            state,
            outcome: None,
            progress: vec![],
            journal_error: None,
        }
    }

    /// chat-a has jobs 1, 2, 3; chat-b has job 9; chat-c (no row: its create failed) has job 5.
    /// `""` is every chat's, as the dispatch's `ops.list_all()`.
    fn journal(chat: &str) -> Vec<Job> {
        match chat {
            "chat-a" => vec![job(1, "chat-a", "web", JobState::Succeeded), job(2, "chat-a", "db", JobState::Failed("boom".into())), job(3, "chat-a", "web", JobState::Running)],
            "chat-b" => vec![job(9, "chat-b", "api", JobState::Queued)],
            "chat-c" => vec![job(5, "chat-c", "probe", JobState::Failed("VM operation not available: run".into()))],
            "" => ["chat-a", "chat-b", "chat-c"].into_iter().flat_map(journal).collect(),
            _ => vec![],
        }
    }

    #[test]
    fn the_job_list_is_newest_first_and_paged() {
        let rows = [container("web", "chat-a", "running"), container("api", "chat-b", "running")];
        let first = jobs_answer(&fields(&[("chat_id", json!("chat-a")), ("limit", json!(2))]), &rows, &journal);
        let ids: Vec<&str> = first["items"].as_array().unwrap().iter().filter_map(|j| j["id"].as_str()).collect();
        assert_eq!(ids, ["3", "2"], "{first}");
        assert_eq!(first["next_cursor"], "2");
        assert_eq!(first["items"][1]["state"], "failed");
        assert_eq!(first["items"][1]["error"], "boom");
        let second = jobs_answer(&fields(&[("chat_id", json!("chat-a")), ("limit", json!(2)), ("cursor", json!("2"))]), &rows, &journal);
        assert_eq!(second["items"][0]["id"], "1");
        assert_eq!(second["items"][0]["state"], "done");
        assert_eq!(second["next_cursor"], Value::Null);
        // No chat named: every chat's jobs, newest first; chat-c has no row (S9.23: an agent's
        // failed create never reached the tab), and its job is listed and found.
        let all = jobs_answer(&Fields::new(), &rows, &journal);
        assert_eq!(all["items"][0]["id"], "9", "{all}");
        assert_eq!(all["items"].as_array().unwrap().len(), 5);
        assert!(all["items"].as_array().unwrap().iter().all(|j| j["chat"].as_str().is_some_and(|c| c.starts_with("chat-"))), "each job names its chat: {all}");
        let failed = job_answer(&fields(&[("job_id", json!("5"))]), &rows, &journal);
        assert_eq!((&failed["job"]["state"], &failed["job"]["error"]), (&json!("failed"), &json!("VM operation not available: run")), "{failed}");
        // The dispatch hands the tab every chat's jobs for `""`.
        assert!(body_of("answer").contains("if chat.is_empty() { ops.list_all() } else { ops.list(chat) }"));
    }

    #[test]
    fn the_tabs_own_start_and_stop_are_listed_first() {
        let rows = [container("web", "chat-a", "running"), container("api", "chat-b", "running")];
        let web = &rows[0].id;
        let tab = [
            json!({"id": "tab-sandbox_action-stop-stack:chat-a/shop-7", "state": "done", "started": 100, "ended": 130, "error": null}),
            json!({"id": format!("tab-sandbox_action-start-{web}-8"), "state": "running", "started": 140, "ended": null, "error": null}),
            json!({"id": "tab-sandbox_action-restart-stack:chat-b/blog-9", "state": "failed", "started": 150, "ended": 160, "error": "no"}),
        ];
        let all = jobs_answer_with(&Fields::new(), &rows, &journal, &tab);
        let items = all["items"].as_array().unwrap();
        assert_eq!(items.len(), 8, "3 tab jobs and 5 journal jobs: {all}");
        assert_eq!((&items[0]["action"], &items[0]["resource"], &items[0]["state"]), (&json!("restart"), &json!("blog"), &json!("failed")));
        assert_eq!((&items[1]["action"], &items[1]["row_id"], &items[1]["started"]), (&json!("start"), &json!(web), &json!(140)));
        assert_eq!((&items[2]["row_id"], &items[2]["resource"], &items[2]["ended"]), (&json!("stack:chat-a/shop"), &json!("shop"), &json!(130)));
        assert_eq!(items[3]["id"], "9", "the journal follows");
        // A chat sees only its own tab jobs.
        let a = jobs_answer_with(&fields(&[("chat_id", json!("chat-a"))]), &rows, &journal, &tab);
        let actions: Vec<&str> = a["items"].as_array().unwrap().iter().take(2).filter_map(|j| j["action"].as_str()).collect();
        assert_eq!(actions, ["start", "stop"], "{a}");
        // Anything that isn't a tab action's job is left out.
        assert!(tab_job_item(&json!({"id": "tab-sandbox_image_remove--x-1"}), &rows, "").is_none());
    }

    #[test]
    fn a_job_of_another_chat_is_not_shown_to_a_chat_caller() {
        let rows = [container("web", "chat-a", "running"), container("api", "chat-b", "running")];
        let as_b = |extra: (&str, Value)| fields(&[("chat_id", json!("chat-b")), extra]);
        assert_eq!(job_answer(&as_b(("job_id", json!("1"))), &rows, &journal)["code"], "not_found");
        let listed = jobs_answer(&as_b(("limit", json!(100))), &rows, &journal);
        assert!(listed["items"].as_array().unwrap().iter().all(|j| j["id"] == "9"), "{listed}");
        let refused = cancel_job(&as_b(("job_id", json!("1"))), &rows, &journal, |_, _| panic!("another chat's job is never cancelled"));
        assert_eq!(refused["code"], "not_found", "{refused}");
        // The owner comes from the journal, whatever the arguments say.
        let mine = cancel_job(&fields(&[("job_id", json!("3"))]), &rows, &journal, |id, owner| {
            assert_eq!((id, owner.chat.as_str()), (3, "chat-a"));
            Ok(job(3, "chat-a", "web", JobState::Cancelled))
        });
        assert_eq!(mine["job"]["state"], "cancelled", "{mine}");
    }

    #[test]
    fn cancelling_an_ended_job_says_it_already_finished() {
        let rows = [container("web", "chat-a", "running")];
        // Succeeded, failed, and chat-c's failed create (S9.23 answered `ok:true, cancel_requested:true`).
        for id in ["1", "2", "5"] {
            let out = cancel_job(&fields(&[("job_id", json!(id))]), &rows, &journal, |_, _| panic!("an ended job is never cancelled"));
            assert_eq!((&out["ok"], &out["code"], &out["job"]["id"]), (&json!(false), &json!("already_done"), &json!(id)), "{out}");
            assert!(out.get("cancel_requested").is_none(), "{out}");
        }
    }

    #[test]
    fn an_unknown_job_is_not_found() {
        let rows = [container("web", "chat-a", "running")];
        let unknown = fields(&[("job_id", json!("99"))]);
        assert_eq!(job_answer(&unknown, &rows, &journal)["code"], "not_found");
        assert_eq!(timeline_answer(&unknown, &journal, &|_, _| panic!("no events read for an unknown job"))["code"], "not_found");
        assert_eq!(cancel_job(&unknown, &rows, &journal, |_, _| panic!("nothing cancelled"))["code"], "not_found");
        assert_eq!(utc_ms("1970-01-02T00:00:01Z"), 86_401_000);
    }

    /// chat-a: builds 1 (failed) and 2 (running); chat-b: build 1.
    fn build_book(chat: &str) -> History {
        let record = |id: u64, result: &str, started: f64| Record { id, chat: chat.into(), job: format!("image-build-{chat}-{id}"), target: format!("ducky-x/api:{id}"), result: result.into(), started, changes: vec!["Dockerfile".into()], ..Default::default() };
        match chat {
            "chat-a" => History { last_id: 2, records: vec![record(1, "failed", 10.0), record(2, "running", 20.0)] },
            "chat-b" => History { last_id: 1, records: vec![record(1, "succeeded", 30.0)] },
            _ => History::default(),
        }
    }

    #[test]
    fn the_build_history_is_the_chats_own() {
        let rows = [container("web", "chat-a", "running"), container("api", "chat-b", "running")];
        let out = build_history_answer(&fields(&[("chat_id", json!("chat-a"))]), &rows, &build_book);
        let ids: Vec<&str> = out["items"].as_array().unwrap().iter().filter_map(|b| b["id"].as_str()).collect();
        assert_eq!(ids, ["image-build-chat-a-2", "image-build-chat-a-1"], "only chat-a's, newest first: {out}");
        assert_eq!(out["items"][1]["status"], "failed");
        assert_eq!(out["items"][1]["changed_inputs"], json!(["Dockerfile"]));
        assert_eq!(out["items"][0]["finished"], Value::Null, "a running build has no end");
        // chat-b can't watch chat-a's build.
        let foreign = build_watch_answer(&fields(&[("chat_id", json!("chat-b")), ("job_id", json!("image-build-chat-a-2"))]), &rows, &build_book);
        assert_eq!(foreign["code"], "not_found", "{foreign}");
        assert!(body_of("answer").contains("builds::history(chat)"), "the panel reads builds.rs's history");
    }

    #[test]
    fn the_build_request_carries_the_new_fields() {
        let request = json!({"context": "work/api", "dockerfile": "", "tag": "api:1", "cache": "normal", "secrets": ["npm"], "ssh": "id_ed25519", "cache_repo": "ghcr.io/me/cache", "cache_write": true, "platforms": ["linux/amd64", "linux/arm64"], "retry_of": "image-build-chat-a-1"});
        let sent = form_request(&fields(&[("request", request.clone()), ("chat_id", json!("chat-a"))])).expect("the form's build");
        assert_eq!(sent, request, "every field reaches builds::parse, which checks it");
        // A compose service's build stays a service job.
        assert!(form_request(&fields(&[("request", json!({"service": "web"}))])).is_none());
        assert!(form_request(&fields(&[("service", json!("web"))])).is_none());
        assert!(body_of("start_build").contains("Asker::Person"), "only the person's own build writes a shared cache");
        assert_eq!(start_build(String::new(), request)["code"], "invalid", "no chat: nothing runs");
        // A Retry of a listed build names its chat by itself.
        let again = page_build(&Record { chat: "chat-b".into(), ..Default::default() });
        assert_eq!(asking_chat(&fields(&[("request", again["request"].clone())])), "chat-b", "{again}");
    }

    #[test]
    fn a_started_build_answers_its_record_and_a_refused_one_its_reason() {
        use std::time::{Duration, Instant};
        let record = || Record { id: 3, chat: "chat-a".into(), job: "image-build-chat-a-3".into(), result: "running".into(), ..Default::default() };
        let at = Instant::now();
        let out = begun(Duration::from_secs(20), || { std::thread::sleep(Duration::from_secs(2)); Ok(()) }, || Some(record()));
        assert_eq!((&out["ok"], &out["build"]["id"], &out["build"]["status"]), (&json!(true), &json!("image-build-chat-a-3"), &json!("running")), "{out}");
        assert!(at.elapsed() < Duration::from_secs(1), "it never waits for the build");
        let refused = begun(Duration::from_secs(20), || Err("The context 'x' is not a folder.".into()), || None);
        assert_eq!((&refused["code"], &refused["error"]), (&json!("invalid"), &json!("The context 'x' is not a folder.")));
        let slow = begun(Duration::from_millis(100), || { std::thread::sleep(Duration::from_secs(1)); Ok(()) }, || None);
        assert_eq!(slow["code"], "setting_up", "{slow}");
    }

    #[tokio::test]
    async fn each_connected_call_answers_for_itself() {
        for name in ["sandbox_build_secrets", "sandbox_build_ssh", "sandbox_build_cache"] {
            assert!(SERVED.contains(&name), "{name}");
            let args = || fields(&[("action", json!("nope"))]);
            let out = call(api(), name, args(), Caller::Local).await;
            assert!(crate::sandbox::platform_notice::on_this_pc::answered(&out), "{name}: {out}");
            assert_eq!(call(api(), name, args(), Caller::Remote).await["code"], "forbidden", "{name}");
        }
    }

    #[test]
    fn the_tab_lists_builds_of_chats_without_a_row() {
        // No chat asked and no row at all (no container left, VM asleep): the saved histories still list.
        let saved = || vec!["chat-b".to_string(), "chat-a".to_string()];
        assert_eq!(build_chats(&fields(&[]), &[], saved), ["chat-a", "chat-b"]);
        let rows = [container("web", "chat-a", "running")];
        assert_eq!(build_chats(&fields(&[]), &rows, saved), ["chat-a", "chat-b"], "a chat with a row and a history once");
        // An asking chat sees its own only.
        assert_eq!(build_chats(&fields(&[("chat_id", json!("chat-b"))]), &rows, || panic!("no other chat read")), ["chat-b"]);
        assert!(body_of("chat_builds").contains("build_chats(args, rows, crate::sandbox::builds::chats)"));
    }

    #[test]
    fn a_build_cancel_without_a_vm_is_disconnected() {
        let rows = [container("web", "chat-a", "running")];
        let args = fields(&[("job_id", json!("image-build-chat-a-2"))]);
        let out = cancel_build(&args, &rows, &build_book, None::<fn(&str, u64) -> Result<(), String>>);
        assert_eq!(out["code"], no_engine()["code"], "{out}");
        // With a VM: the build's own chat and number, from the history.
        let ok = cancel_build(&args, &rows, &build_book, Some(|chat: &str, id: u64| {
            assert_eq!((chat, id), ("chat-a", 2));
            Ok(())
        }));
        assert_eq!(ok["cancel_requested"], true, "{ok}");
    }

    #[test]
    fn a_job_with_no_row_yet_is_listed_when_the_tab_names_no_chat() {
        // chat-c's job has no row (a stack still building): the tab, naming no chat, still sees it.
        let listed = jobs_answer(&fields(&[("limit", json!(100))]), &[], &journal);
        let ids: Vec<&str> = listed["items"].as_array().unwrap().iter().filter_map(|j| j["id"].as_str()).collect();
        assert!(ids.contains(&"5") && ids.contains(&"9") && ids.contains(&"3"), "{listed}");
    }
}
