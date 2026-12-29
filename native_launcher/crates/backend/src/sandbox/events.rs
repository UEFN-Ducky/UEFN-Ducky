//! A bounded event timeline per sandbox project (S7.26): lifecycle, health, builds, limit
//! changes, stats peaks, exits and operation ids, so an exit or a high memory reading can be
//! tied to the build, restart or cap change before it.
//!
//! Callers push events as they happen ([`Store::append`]); nothing here polls. Each
//! `(owner, project)` keeps a ring of [`MAX_EVENTS`] with its own sequence numbers; dropped
//! events show as a `gap` in [`Page`]. A span id seen again (a reconnect replaying its stream)
//! is dropped. The UI and an authorized agent read the same pages ([`Reader`]).
//! [`Store::diagnose`] names the reason and the next safe actions; out of memory only when
//! the exit carried a confirmed OOM ([`super::vm::exit::why_it_ended`]), never from exit 137
//! alone. [`Store::diagnostic_preview`] is local only: versions, check results and redacted
//! structured events; no logs, paths, env values, file content or tokens, and no upload.
//! [`Diagnostics`] is the same as one zip, saved where the person picks: the parts they leave
//! ticked, services numbered instead of named. It is never sent.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
use serde_json::{json, Map, Value};

use super::changes;
use crate::api::Api;

/// Events kept per project; older ones become a `gap`.
pub const MAX_EVENTS: usize = 512;
/// Projects kept; the least recently written one goes first.
pub const MAX_PROJECTS: usize = 128;
/// Events per page.
pub const MAX_PAGE: usize = 100;
/// `detail` bigger than this (as JSON) is replaced by `{"truncated": true}`.
pub const MAX_DETAIL_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// start / stop / restart / create / remove (`action`).
    #[default]
    Lifecycle,
    /// A health check result (`ok`).
    Health,
    /// The build the service runs from now (`build`, `op_id`).
    Build,
    /// A memory cap change (`mb`).
    Limit,
    /// A stats peak (`mb`).
    Stats,
    /// The service ended (`exit_code`, `oom_confirmed`).
    Exit,
    /// A long operation's progress (`op_id`).
    Operation,
}

/// Why a service is not running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    FailedHealth,
    PortInUse,
    ImageAccess,
    OutOfMemory,
    Disk,
    EngineUnavailable,
    Unknown,
}

/// One event as the caller hands it in; [`Store::append`] adds `seq` and `at`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Draft {
    pub service: String,
    pub kind: Kind,
    /// The resource's generation (bumped on every recreate).
    pub generation: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
    /// Same span id twice = a replay after a reconnect; the second is dropped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub oom_confirmed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub detail: Value,
}

impl Draft {
    /// The event in words: what its caller wrote, else what its fields say.
    pub fn said(&self) -> String {
        if let Some(text) = self.detail.as_str().or_else(|| self.detail["message"].as_str()).filter(|text| !text.trim().is_empty()) {
            return text.to_string();
        }
        match self.kind {
            Kind::Lifecycle | Kind::Operation => self.action.clone(),
            Kind::Health => if self.ok == Some(true) { "healthy" } else { "unhealthy" }.to_string(),
            Kind::Exit => format!("exited with code {}{}", self.exit_code.unwrap_or(-1), if self.oom_confirmed { " (out of memory)" } else { "" }),
            Kind::Limit => format!("memory cap {} MB", self.mb.unwrap_or(0)),
            Kind::Stats => format!("peak {} MB", self.mb.unwrap_or(0)),
            Kind::Build => format!("runs build {}", self.build.clone().unwrap_or_default()),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Event {
    /// Its place among every project's events (`seq` counts one project's).
    #[serde(skip)]
    pub order: u64,
    pub seq: u64,
    /// UTC, `%Y-%m-%dT%H:%M:%SZ`.
    pub at: String,
    #[serde(flatten)]
    pub draft: Draft,
}

#[derive(Debug, Serialize)]
pub struct Page {
    pub events: Vec<Event>,
    /// `after` for the next page; `None` when this one reached the end.
    pub next: Option<u64>,
    /// `[first, last]` sequence numbers that were dropped before `after` could read them.
    pub gap: Option<[u64; 2]>,
    pub retained: usize,
    pub max_events: usize,
}

/// Who reads: the Sandbox tab sees every owner; an agent only its own chat's.
#[derive(Clone, Copy)]
pub enum Reader<'a> {
    Ui,
    Agent(&'a str),
}

#[derive(Default)]
struct Ring {
    events: VecDeque<Event>,
    last_seq: u64,
    spans: HashSet<String>,
    touched: u64,
}

#[derive(Default)]
struct Inner {
    rings: HashMap<(String, String), Ring>,
    tick: u64,
}

#[derive(Default)]
pub struct Store {
    inner: Mutex<Inner>,
    /// The app's own store tells the person what its events mean ([`super::notices`]).
    tells: bool,
}

/// The app's one store.
pub fn store() -> &'static Store {
    static STORE: OnceLock<Store> = OnceLock::new();
    STORE.get_or_init(|| Store { tells: true, ..Store::default() })
}

pub(crate) fn check(reader: Reader, owner: &str) -> Result<(), String> {
    match reader {
        Reader::Agent(chat) if chat != owner => Err("These events belong to another chat's sandbox.".into()),
        _ => Ok(()),
    }
}

impl Store {
    /// All recorded events shaped for `sandbox_events` (`agent_reads::Feed::events`).
    pub fn agent_events(&self) -> Vec<crate::sandbox::tools::agent_reads::Event> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for ((owner, _), ring) in &inner.rings {
            for e in &ring.events {
                let kind = serde_json::to_value(e.draft.kind).ok().and_then(|k| k.as_str().map(String::from)).unwrap_or_default();
                out.push(crate::sandbox::tools::agent_reads::Event {
                    // A chat has more than one project here: their own numbers would mix up a
                    // reader that pages by the last one it saw.
                    seq: e.order,
                    at_ms: crate::sandbox::panel::utc_ms(&e.at),
                    owner_chat: owner.clone(),
                    project: String::new(),
                    name: e.draft.service.clone(),
                    kind: if e.draft.action.is_empty() { kind } else { e.draft.action.clone() },
                    message: e.draft.said(),
                });
            }
        }
        out
    }

    /// Adds one event; `None` when its span was already seen (a reconnect replay).
    pub fn append(&self, owner: &str, project: &str, mut draft: Draft) -> Option<u64> {
        if serde_json::to_string(&draft.detail).map_or(0, |s| s.len()) > MAX_DETAIL_BYTES {
            draft.detail = json!({"truncated": true});
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.tick += 1;
        let tick = inner.tick;
        let key = (owner.to_string(), project.to_string());
        if !inner.rings.contains_key(&key) && inner.rings.len() >= MAX_PROJECTS {
            // ponytail: O(projects) scan per new project, fine at 128.
            if let Some(oldest) = inner.rings.iter().min_by_key(|(_, r)| r.touched).map(|(k, _)| k.clone()) {
                inner.rings.remove(&oldest);
            }
        }
        let ring = inner.rings.entry(key).or_default();
        ring.touched = tick;
        if let Some(span) = &draft.span {
            if !ring.spans.insert(span.clone()) {
                return None;
            }
        }
        ring.last_seq += 1;
        let seq = ring.last_seq;
        ring.events.push_back(Event { order: tick, seq, at: crate::skills::memory::iso_now(), draft });
        while ring.events.len() > MAX_EVENTS {
            if let Some(span) = ring.events.pop_front().and_then(|e| e.draft.span) {
                ring.spans.remove(&span);
            }
        }
        if self.tells {
            let service = ring.events.back().map(|e| e.draft.service.clone()).unwrap_or_default();
            let mine: Vec<Event> = ring.events.iter().filter(|e| e.draft.service == service).cloned().collect();
            drop(inner);
            super::notices::on_events(owner, &mine);
        }
        Some(seq)
    }

    /// The newest `limit` events of every chat, oldest first.
    fn latest(&self, limit: usize) -> Vec<Event> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut all: Vec<Event> = inner.rings.values().flat_map(|ring| ring.events.iter().cloned()).collect();
        all.sort_by_key(|e| e.order);
        all.split_off(all.len().saturating_sub(limit))
    }

    fn events(&self, reader: Reader, owner: &str, project: &str) -> Result<Vec<Event>, String> {
        check(reader, owner)?;
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(inner.rings.get(&(owner.to_string(), project.to_string())).map(|r| r.events.iter().cloned().collect()).unwrap_or_default())
    }

    /// Events after `after`, oldest first, at most `limit` (clamped to 1..=[`MAX_PAGE`]).
    pub fn page(&self, reader: Reader, owner: &str, project: &str, after: u64, limit: usize) -> Result<Page, String> {
        let all = self.events(reader, owner, project)?;
        let gap = all.first().filter(|first| first.seq > after + 1).map(|first| [after + 1, first.seq - 1]);
        let limit = limit.clamp(1, MAX_PAGE);
        let rest: Vec<Event> = all.iter().filter(|e| e.seq > after).cloned().collect();
        let more = rest.len() > limit;
        let events: Vec<Event> = rest.into_iter().take(limit).collect();
        let next = if more { events.last().map(|e| e.seq) } else { None };
        Ok(Page { events, next, gap, retained: all.len(), max_events: MAX_EVENTS })
    }

    /// Why `service` is not running, what changed before, the next safe actions and links.
    pub fn diagnose(&self, reader: Reader, owner: &str, project: &str, service: &str) -> Result<Value, String> {
        let all = self.events(reader, owner, project)?;
        // A job's or build's end counts too (`ok` set): a start, pull or build that failed is
        // often the only trace a service left; a job's `started` line and a cancel someone
        // asked for carry none, nor does the build a service runs from now.
        let status = all.iter().rev().find(|e| {
            e.draft.service == service
                && (matches!(e.draft.kind, Kind::Health | Kind::Exit | Kind::Lifecycle) || (matches!(e.draft.kind, Kind::Operation | Kind::Build) && e.draft.ok.is_some()))
        });
        let Some(failure) = status.filter(|e| failed(e)) else {
            return Ok(json!({"service": service, "state": if status.is_some() { "ok" } else { "unknown" }}));
        };
        let reason = reason_of(failure);
        let changes = changes::preceding(&all, failure);
        let mut links = vec![
            json!({"kind": "log", "tool": "sandbox_stack_logs", "args": {"project": project, "service": service}}),
            json!({"kind": "stats", "tool": "sandbox_stats", "args": {"project": project}}),
        ];
        if let Some(op) = changes["build"]["op_id"].as_str() {
            links.push(json!({"kind": "build", "op_id": op}));
        }
        links.push(json!({"kind": "preview", "tool": "sandbox_diagnostic_preview", "args": {"project": project}}));
        let mut out = json!({
            "service": service,
            "state": "failed",
            "reason": reason,
            "seq": failure.seq,
            "at": failure.at,
            "generation": failure.draft.generation,
            "changes": changes,
            "next_actions": next_actions(reason),
            "links": links,
        });
        if let Some(code) = failure.draft.exit_code {
            out["exit_code"] = code.into();
            if code == 137 && !failure.draft.oom_confirmed {
                out["note"] = "Exit 137 without an OOM report: a plain kill or the sandbox budget, so not called out of memory.".into();
            }
        }
        Ok(out)
    }

    /// The local diagnostic preview: `versions` and `checks` the caller ran, plus the last
    /// [`MAX_PAGE`] events with only their structured fields. Never uploaded.
    pub fn diagnostic_preview(
        &self,
        reader: Reader,
        owner: &str,
        project: &str,
        versions: &[(&str, &str)],
        checks: &[(&str, bool)],
    ) -> Result<Value, String> {
        let all = self.events(reader, owner, project)?;
        let versions: Map<String, Value> = versions.iter().map(|(k, v)| (safe(k), safe(v).into())).collect();
        let checks: Vec<Value> = checks.iter().map(|(name, ok)| json!({"name": safe(name), "ok": ok})).collect();
        let events: Vec<Value> = all.iter().rev().take(MAX_PAGE).rev().map(redacted).collect();
        Ok(json!({"versions": versions, "checks": checks, "events": events, "uploaded": false}))
    }
}

fn failed(e: &Event) -> bool {
    match e.draft.kind {
        Kind::Exit => true,
        Kind::Health => e.draft.ok == Some(false),
        _ => e.draft.reason.is_some() || e.draft.ok == Some(false),
    }
}

fn reason_of(e: &Event) -> Reason {
    if e.draft.oom_confirmed {
        return Reason::OutOfMemory;
    }
    match (e.draft.kind, e.draft.reason) {
        // OOM must be confirmed by the engine, never claimed by a caller's guess.
        (_, Some(Reason::OutOfMemory)) => Reason::Unknown,
        (_, Some(reason)) => reason,
        (Kind::Health, None) => Reason::FailedHealth,
        _ => Reason::Unknown,
    }
}

/// The reason a failure's own words name (Podman's, the engine's, a tool's), so Diagnose can
/// give its fix; `None` when they name none. Never out of memory: only the engine confirms that.
pub fn reason_in(text: &str) -> Option<Reason> {
    let text = text.to_lowercase();
    let says = |words: &[&str]| words.iter().any(|w| text.contains(w));
    // A pull or build that ran out of space names the image too: the disk is the cause.
    if says(&["no space left on device", "enospc", "disk full", "disk is full", "not enough space on the disk", "there is not enough space", "disk quota exceeded"]) {
        return Some(Reason::Disk);
    }
    if says(&["address already in use", "port is already allocated", "port already in use", "eaddrinuse", "only one usage of each socket address"]) {
        return Some(Reason::PortInUse);
    }
    if says(&[
        "cannot connect to podman",
        "cannot connect to the docker daemon",
        "is the docker daemon running",
        "machine is not running",
        "vm is not running",
        "engine is not running",
        "engine is not ready",
    ]) {
        return Some(Reason::EngineUnavailable);
    }
    if says(&[
        "image not known",
        "manifest unknown",
        "pull access denied",
        "repository does not exist",
        "requested access to the resource is denied",
        "failed to resolve reference",
        "unable to pull",
        "error pulling image",
        "no such image",
    ]) {
        return Some(Reason::ImageAccess);
    }
    None
}

fn next_actions(reason: Reason) -> Vec<&'static str> {
    match reason {
        Reason::FailedHealth => vec!["Read its logs, fix the health check or the start command, then restart it."],
        Reason::PortInUse => vec!["Free the port or give the service another one, then start it again."],
        Reason::ImageAccess => vec!["Check the image name and that it is public or already pulled; build it again if it was local."],
        Reason::OutOfMemory => vec![
            "Do not retry it as is.",
            "Raise its cap with sandbox_limits, or make it use less memory.",
        ],
        Reason::Disk => vec!["Free sandbox space (old images, volumes, builds), then start it again."],
        Reason::EngineUnavailable => vec!["Start the sandbox engine again, then the service."],
        Reason::Unknown => vec!["Read its logs and stats around the exit; restart it once if nothing points to a cause."],
    }
}

/// Short version-like words pass; anything else (paths, long tokens, spaces) is redacted.
pub(crate) fn safe(s: &str) -> String {
    let ok = !s.is_empty() && s.len() <= 40 && s.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
    if ok { s.to_string() } else { "redacted".to_string() }
}

/// An event with no free text: no detail, build reference, span or unknown action.
fn redacted(e: &Event) -> Value {
    let d = &e.draft;
    let action = if ["start", "stop", "restart", "create", "remove"].contains(&d.action.as_str()) { d.action.as_str() } else { "" };
    json!({
        "seq": e.seq,
        "at": e.at,
        "kind": d.kind,
        "service": safe(&d.service),
        "generation": d.generation,
        "action": action,
        "op_id": d.op_id.as_deref().map(safe),
        "ok": d.ok,
        "reason": d.reason,
        "exit_code": d.exit_code,
        "oom_confirmed": d.oom_confirmed,
        "mb": d.mb,
    })
}

// ── the diagnostics as one file ────────────────────────────────────────────

/// The parts of the file: id, what the person reads, its name in the zip.
pub const PARTS: &[(&str, &str, &str)] = &[
    ("versions", "Versions of Ducky and this PC's system", "versions.json"),
    ("checks", "The last check's results", "checks.json"),
    ("events", "The last events, services numbered instead of named", "events.json"),
    ("engine_log", "The end of the engine's own log: times, events and exit codes", "engine-log.json"),
    ("settings", "Which sandbox settings were changed, not their values", "settings.json"),
    ("rows", "How many containers, images and volumes there are, by state", "rows.json"),
];
/// Lines kept of the engine's log.
const ENGINE_LOG_LINES: usize = 200;

/// What the file is made of, as read; [`Diagnostics::part`] is the only way out and redacts.
#[derive(Default)]
pub struct Diagnostics {
    pub versions: Vec<(String, String)>,
    pub checks: Vec<(String, bool)>,
    pub events: Vec<Event>,
    /// `podman events --format json`, one object per line.
    pub engine_log: String,
    /// A setting's name and whether the person changed it.
    pub settings: Vec<(String, bool)>,
    /// Each row's kind and state.
    pub rows: Vec<(String, String)>,
}

impl Diagnostics {
    fn part(&self, id: &str) -> Value {
        match id {
            "versions" => Value::Object(self.versions.iter().map(|(k, v)| (safe(k), safe(v).into())).collect()),
            "checks" => self.checks.iter().map(|(name, ok)| json!({"name": safe(name), "ok": ok})).collect(),
            "events" => {
                let mut names: Vec<&str> = Vec::new();
                self.events
                    .iter()
                    .map(|e| {
                        let name = e.draft.service.as_str();
                        let at = names.iter().position(|n| *n == name).unwrap_or_else(|| {
                            names.push(name);
                            names.len() - 1
                        });
                        let mut out = redacted(e);
                        out["service"] = format!("service-{}", at + 1).into();
                        // An operation id can hold the names the service was started with.
                        out["op_id"] = Value::Null;
                        out
                    })
                    .collect()
            }
            "engine_log" => {
                let lines: Vec<Value> = self.engine_log.lines().filter_map(engine_line).collect();
                lines[lines.len().saturating_sub(ENGINE_LOG_LINES)..].to_vec().into()
            }
            "settings" => Value::Object(self.settings.iter().map(|(k, changed)| (safe(k), if *changed { "changed" } else { "default" }.into())).collect()),
            "rows" => {
                let mut counts: std::collections::BTreeMap<String, u64> = Default::default();
                for (kind, state) in &self.rows {
                    *counts.entry(format!("{} {}", safe(kind), safe(state))).or_default() += 1;
                }
                json!(counts)
            }
            _ => Value::Null,
        }
    }

    fn text(&self, id: &str) -> String {
        serde_json::to_string_pretty(&self.part(id)).unwrap_or_default()
    }

    /// The parts as the person sees them before saving.
    fn list(&self) -> Vec<Value> {
        PARTS.iter().map(|(id, label, file)| json!({"id": id, "label": label, "file": file, "bytes": self.text(id).len()})).collect()
    }

    /// The zip with `parts` only.
    pub fn zip(&self, parts: &[String]) -> Result<Vec<u8>, String> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let packed = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (id, _, file) in PARTS.iter().filter(|(id, _, _)| parts.iter().any(|p| p == id)) {
            zip.start_file(*file, packed).map_err(|e| e.to_string())?;
            zip.write_all(self.text(id).as_bytes()).map_err(|e| e.to_string())?;
        }
        Ok(zip.finish().map_err(|e| e.to_string())?.into_inner())
    }
}

/// One line of the engine's log: when, what kind of thing, what happened and an exit code.
/// Never a name, an image or a label; a line that isn't the engine's JSON is left out.
fn engine_line(line: &str) -> Option<Value> {
    let said: Value = serde_json::from_str(line.trim()).ok()?;
    let said = said.as_object()?;
    let mut out = Map::new();
    for (key, value) in said {
        let key = key.to_lowercase();
        let kept = match (key.as_str(), value) {
            ("time" | "timenano" | "containerexitcode", Value::Number(n)) => json!(n),
            ("time", Value::String(at)) if at.len() <= 40 && at.starts_with(|c: char| c.is_ascii_digit()) && at.chars().all(|c| c.is_ascii_digit() || "-:.+TZ".contains(c)) => json!(at),
            ("type" | "status", Value::String(word)) if word.len() <= 20 && word.chars().all(|c| c.is_ascii_lowercase() || "_-".contains(c)) => json!(word),
            _ => continue,
        };
        out.insert(key, kept);
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// Everything the file is made of, read now. The engine is asked only when it is awake.
async fn collect(api: &Arc<Api>) -> Diagnostics {
    let checks = Box::pin(super::panel::call(api.clone(), "sandbox_checks", Map::new(), super::panel::Caller::Local)).await;
    let checks = checks["checks"]
        .as_array()
        .into_iter()
        .flatten()
        // `<run>:<check>`: the check's own name.
        .filter_map(|c| Some((c["id"].as_str()?.rsplit(':').next()?.to_string(), c["status"] == "pass")))
        .collect();
    let settings = match crate::api::settings::load(api).await {
        Ok(saved) => super::settings::FIELDS
            .iter()
            .map(|key| {
                let value = saved.get(key);
                // Every sandbox field is off at 0, empty or false, but the VM's idle time.
                let changed = if *key == "sandbox_idle_stop_minutes" { value.as_f64().is_some_and(|m| m != 10.0) } else { crate::store::pyjson::truthy(value) };
                (key.to_string(), changed)
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    let (engine_log, rows) = tokio::task::spawn_blocking(|| {
        let args = ["events", "--stream=false", "--since", "24h", "--format", "json"].map(String::from);
        // Every machine that is up, one after the other; each line is an event of its own.
        let logs = super::vm::every_vm().into_iter().filter_map(|(machine, _)| super::vm::podman_quiet_output(&machine, &args).ok());
        let log: String = logs.map(|out| String::from_utf8_lossy(&out).into_owned()).collect();
        let rows = super::inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).map(|r| (r.kind, r.state)).collect()).unwrap_or_default();
        (log, rows)
    })
    .await
    .unwrap_or_default();
    Diagnostics {
        versions: [("ducky", env!("CARGO_PKG_VERSION")), ("system", std::env::consts::OS), ("processor", std::env::consts::ARCH)].map(|(k, v)| (k.to_string(), v.to_string())).to_vec(),
        checks,
        events: store().latest(MAX_PAGE),
        engine_log,
        settings,
        rows,
    }
}

/// The ticked parts of a call; empty = the person only looks at the list.
fn ticked(parts: Option<&Value>) -> Result<Vec<String>, String> {
    let parts = match parts {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(parts)) => parts,
        Some(_) => return Err("parts must be a list".into()),
    };
    parts
        .iter()
        .map(|p| {
            let id = p.as_str().unwrap_or_default();
            if PARTS.iter().any(|(known, _, _)| *known == id) { Ok(id.to_string()) } else { Err(format!("no part '{id}'")) }
        })
        .collect()
}

/// Why nothing may be written at `path`, in one sentence.
async fn no_place(path: &str, replace: bool) -> Option<String> {
    let file = std::path::Path::new(path);
    if !file.is_absolute() {
        return Some(format!("'{path}' is not a full path; name the file from its drive or root on."));
    }
    let folder = file.parent().unwrap_or(file);
    if !tokio::fs::metadata(folder).await.is_ok_and(|m| m.is_dir()) {
        return Some(format!("The folder '{}' is not there.", folder.display()));
    }
    if !replace && tokio::fs::symlink_metadata(file).await.is_ok() {
        return Some(taken(path));
    }
    None
}

fn taken(path: &str) -> String {
    format!("'{path}' is there already; name another file.")
}

/// Save the diagnostics at `path`: `{ok, saved, path, bytes}`. No `parts` = every part. A file
/// that is there is only replaced with `replace` (the save dialog asked the person already).
/// For the dialog's answer and this PC's own command line; the panel method takes no path, so
/// no page or remote caller can write a file where it likes.
pub(crate) async fn save_to(api: &Arc<Api>, path: &str, parts: &[String], replace: bool) -> Value {
    if let Some(why) = no_place(path, replace).await {
        return super::panel::refusal("invalid", why, None);
    }
    write_to(&collect(api).await, path, parts, replace).await
}

async fn write_to(all: &Diagnostics, path: &str, parts: &[String], replace: bool) -> Value {
    use super::panel::refusal;
    use tokio::io::AsyncWriteExt;
    let every: Vec<String> = PARTS.iter().map(|(id, _, _)| id.to_string()).collect();
    let zip = match all.zip(if parts.is_empty() { &every } else { parts }) {
        Ok(zip) => zip,
        Err(why) => return refusal("unknown", format!("The file could not be made: {why}"), None),
    };
    let mut how = tokio::fs::OpenOptions::new();
    // `create_new`: a file made since the look is not replaced either.
    how.write(true).create(replace).truncate(replace).create_new(!replace);
    let written = async {
        let mut file = how.open(path).await?;
        file.write_all(&zip).await?;
        file.flush().await
    };
    match written.await {
        Ok(()) => json!({"ok": true, "saved": true, "path": path, "bytes": zip.len()}),
        Err(why) if !replace && why.kind() == std::io::ErrorKind::AlreadyExists => refusal("invalid", taken(path), None),
        Err(why) => refusal("unknown", format!("The file could not be written: {why}"), Some("Pick another folder, or free some space.")),
    }
}

/// `sandbox_diagnostics_save(parts)`: no parts answers the list (`{parts}`); else the window
/// asks where, and the zip with those parts is written there (`{saved, path, bytes}`;
/// `saved: false` when the person closed the dialog).
pub async fn tab(api: Arc<Api>, name: &'static str, args: Map<String, Value>) -> Value {
    use super::panel::{refusal, unsupported};
    use crate::port_window::pick;
    if name != "sandbox_diagnostics_save" {
        return unsupported(name);
    }
    let parts = match ticked(args.get("parts")) {
        Ok(parts) => parts,
        Err(why) => return refusal("invalid", why, None),
    };
    if parts.is_empty() {
        return json!({"ok": true, "parts": collect(&api).await.list()});
    }
    let today: String = crate::skills::memory::iso_now().chars().take(10).collect();
    let asked = json!([pick::SAVE, "", false, format!("ducky-sandbox-{today}.zip"), ["Zip files (*.zip)"]]);
    let Some(picked) = pick::dialog(asked).await else {
        return refusal("unavailable", "No Ducky window is open to ask where to save it.".into(), Some("Open Ducky's window on this PC and save from there."));
    };
    let Some(path) = picked.into_iter().next() else { return json!({"ok": true, "saved": false}) };
    let path = if path.to_lowercase().ends_with(".zip") { path } else { format!("{path}.zip") };
    save_to(&api, &path, &parts, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The zip's files by name.
    fn unzip(bytes: Vec<u8>) -> HashMap<String, String> {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        (0..zip.len())
            .map(|i| {
                let mut file = zip.by_index(i).unwrap();
                let mut text = String::new();
                std::io::Read::read_to_string(&mut file, &mut text).unwrap();
                (file.name().unwrap().to_string(), text)
            })
            .collect()
    }

    fn all_parts() -> Vec<String> {
        PARTS.iter().map(|(id, _, _)| id.to_string()).collect()
    }

    #[test]
    fn no_path_name_or_key_is_in_the_file() {
        let store = Store::default();
        store.append("CANARY-chat", "CANARY-shop", Draft {
            op_id: Some("up/r1/CANARY-shop/CANARY-db".into()),
            build: Some("C:/Users/CANARY/app".into()),
            action: "CANARY".into(),
            detail: json!({"message": "password=CANARY in /home/CANARY/app"}),
            ..ev("CANARY-db", Kind::Build)
        });
        store.append("CANARY-chat", "CANARY-shop", Draft { exit_code: Some(1), ..ev("CANARY-db", Kind::Exit) });
        store.append("CANARY-chat", "CANARY-shop", ev("CANARY-web", Kind::Lifecycle));
        let all = Diagnostics {
            versions: vec![("ducky".into(), "1.2.600".into()), ("podman".into(), "C:/Users/CANARY/podman.exe".into())],
            checks: vec![("walls".into(), true), ("CANARY check /home/CANARY".into(), false)],
            events: store.latest(100),
            engine_log: [
                r#"{"Name":"CANARY-db","Image":"CANARY/private:1","Status":"died","Type":"container","Time":"2026-12-24T03:00:00.5+01:00","ContainerExitCode":1,"Attributes":{"key":"CANARY"}}"#,
                r#"{"Status":"CANARY words","Type":"container","time":1798000000}"#,
                "time=CANARY not json",
            ]
            .join("\n"),
            settings: vec![("sandbox_cpu_budget".into(), true)],
            rows: vec![("volume".into(), "present".into()), ("volume".into(), "present".into())],
        };
        let files = unzip(all.zip(&all_parts()).unwrap());
        assert_eq!(files.len(), PARTS.len());
        for (name, text) in &files {
            assert!(!text.contains("CANARY"), "{name}: {text}");
        }
        let events: Value = serde_json::from_str(&files["events.json"]).unwrap();
        assert_eq!([&events[0]["service"], &events[1]["service"], &events[2]["service"]], ["service-1", "service-1", "service-2"], "told apart, not named");
        assert_eq!(events[1]["exit_code"], 1);
        let log: Value = serde_json::from_str(&files["engine-log.json"]).unwrap();
        assert_eq!((log.as_array().unwrap().len(), &log[0]["status"], &log[0]["containerexitcode"]), (2, &json!("died"), &json!(1)));
        assert!(files["settings.json"].contains("\"sandbox_cpu_budget\": \"changed\""));
        assert!(files["rows.json"].contains("\"volume present\": 2"));
    }

    #[test]
    fn an_unticked_part_is_missing() {
        let parts = ticked(Some(&json!(["versions", "events"]))).unwrap();
        let files = unzip(Diagnostics::default().zip(&parts).unwrap());
        let mut names: Vec<&str> = files.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(names, ["events.json", "versions.json"]);
        assert!(ticked(None).unwrap().is_empty(), "no parts: the list is asked for");
        assert!(ticked(Some(&json!(["passwords"]))).is_err() && ticked(Some(&json!("all"))).is_err());
        assert_eq!(Diagnostics::default().list().len(), PARTS.len());
    }

    /// A new folder of this test's own and an app without a window.
    fn place(tag: &str) -> (std::path::PathBuf, Arc<Api>) {
        let dir = std::env::temp_dir().join(format!("ducky-diagnostics-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.join("data"))), HashMap::new());
        (dir, api)
    }

    #[tokio::test]
    async fn the_panel_method_takes_no_path() {
        let (dir, api) = place("panel");
        let file = dir.join("out.zip");
        let call = |args: Value| tab(api.clone(), "sandbox_diagnostics_save", args.as_object().unwrap().clone());
        assert_eq!(call(json!({"parts": {"file": file}})).await["code"], "invalid");
        assert_eq!(call(json!({"parts": file})).await["code"], "invalid");
        // A path beside the parts is not read: the window is asked, and none is open here.
        assert_eq!(call(json!({"parts": ["versions"], "path": file, "file": file})).await["code"], "unavailable");
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn save_to_writes_every_part() {
        let (dir, _) = place("every");
        let file = dir.join("out.zip");
        let path = file.to_str().unwrap();
        let out = write_to(&Diagnostics::default(), path, &[], false).await;
        let bytes = std::fs::read(&file).unwrap();
        assert_eq!(out, json!({"ok": true, "saved": true, "path": path, "bytes": bytes.len()}));
        assert_eq!(unzip(bytes).len(), PARTS.len());
        // Named parts only, over the longer file before it.
        assert_eq!(write_to(&Diagnostics::default(), path, &["versions".to_string()], true).await["ok"], true);
        assert_eq!(unzip(std::fs::read(&file).unwrap()).into_keys().collect::<Vec<_>>(), ["versions.json"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_existing_file_is_not_replaced_unasked() {
        let (dir, api) = place("existing");
        let file = dir.join("mine.zip");
        std::fs::write(&file, "mine").unwrap();
        let path = file.to_str().unwrap();
        let gone = dir.join("no-such-folder").join("out.zip");
        for (path, said) in [(path, "there already"), ("out.zip", "not a full path"), (gone.to_str().unwrap(), "is not there")] {
            let out = save_to(&api, path, &[], false).await;
            assert_eq!(out["code"], "invalid", "{out}");
            assert!(out["error"].as_str().unwrap().contains(said), "{out}");
        }
        // Made between the look and the write: still refused.
        assert_eq!(write_to(&Diagnostics::default(), path, &[], false).await["code"], "invalid");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ev(service: &str, kind: Kind) -> Draft {
        Draft { service: service.into(), kind, generation: 1, ..Draft::default() }
    }

    #[test]
    fn concurrent_appends_get_unique_contiguous_seqs() {
        let store = Arc::new(Store::default());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();
                std::thread::spawn(move || (0..50).map(|_| store.append("a", "p", ev("api", Kind::Operation)).unwrap()).collect::<Vec<_>>())
            })
            .collect();
        let mut seqs: Vec<u64> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
        seqs.sort();
        assert_eq!(seqs, (1..=400).collect::<Vec<_>>());
    }

    #[test]
    fn overflow_keeps_the_newest_and_marks_the_gap() {
        let store = Store::default();
        for _ in 0..MAX_EVENTS + 10 {
            store.append("a", "p", ev("api", Kind::Operation));
        }
        let page = store.page(Reader::Ui, "a", "p", 0, 10).unwrap();
        assert_eq!(page.gap, Some([1, 10]));
        assert_eq!(page.events[0].seq, 11);
        assert_eq!(page.retained, MAX_EVENTS);
        // A reader already past the drop sees no gap.
        assert_eq!(store.page(Reader::Ui, "a", "p", 10, 1).unwrap().gap, None);
    }

    #[test]
    fn paging_is_deterministic_and_capped() {
        let store = Store::default();
        for i in 0..250 {
            store.append("a", "p", Draft { detail: json!({"i": i}), ..ev("api", Kind::Operation) });
        }
        let first = store.page(Reader::Ui, "a", "p", 0, 10_000).unwrap();
        assert_eq!(first.events.len(), MAX_PAGE);
        let (mut after, mut seen) = (0, vec![]);
        loop {
            let page = store.page(Reader::Ui, "a", "p", after, 0).unwrap();
            assert!(page.events.len() <= 1, "limit 0 clamps to 1");
            seen.extend(page.events.iter().map(|e| e.seq));
            match page.next {
                Some(n) => after = n,
                None => break,
            }
        }
        assert_eq!(seen, (1..=250).collect::<Vec<_>>());
        // Oversized detail is cut.
        store.append("a", "p", Draft { detail: json!({"x": "y".repeat(MAX_DETAIL_BYTES)}), ..ev("api", Kind::Operation) });
        let last = store.page(Reader::Ui, "a", "p", 250, 5).unwrap();
        assert_eq!(last.events[0].draft.detail, json!({"truncated": true}));
    }

    #[test]
    fn project_count_is_bounded() {
        let store = Store::default();
        for i in 0..=MAX_PROJECTS {
            store.append("a", &format!("p{i}"), ev("api", Kind::Operation));
        }
        assert!(store.page(Reader::Ui, "a", "p0", 0, 5).unwrap().events.is_empty());
        assert_eq!(store.page(Reader::Ui, "a", &format!("p{MAX_PROJECTS}"), 0, 5).unwrap().events.len(), 1);
    }

    #[test]
    fn a_reconnect_replay_is_deduplicated() {
        let store = Store::default();
        let span = || Draft { span: Some("op-7:3".into()), ..ev("api", Kind::Health) };
        assert_eq!(store.append("a", "p", span()), Some(1));
        assert_eq!(store.append("a", "p", span()), None);
        assert_eq!(store.page(Reader::Ui, "a", "p", 0, 10).unwrap().events.len(), 1);
    }

    #[test]
    fn exit_137_alone_is_not_out_of_memory() {
        let store = Store::default();
        store.append("a", "p", Draft { exit_code: Some(137), ..ev("api", Kind::Exit) });
        let d = store.diagnose(Reader::Ui, "a", "p", "api").unwrap();
        assert_eq!(d["reason"], "unknown");
        assert!(d["note"].as_str().unwrap().contains("137"));
        // A caller's unconfirmed OOM guess is not trusted either.
        store.append("a", "p", Draft { exit_code: Some(137), reason: Some(Reason::OutOfMemory), ..ev("api", Kind::Exit) });
        assert_eq!(store.diagnose(Reader::Ui, "a", "p", "api").unwrap()["reason"], "unknown");
    }

    #[test]
    fn confirmed_oom_links_the_peak_and_the_cap() {
        let store = Store::default();
        store.append("a", "p", Draft { build: Some("img@sha256:1".into()), op_id: Some("op-1".into()), ..ev("api", Kind::Build) });
        store.append("a", "p", Draft { mb: Some(256), ..ev("api", Kind::Limit) });
        store.append("a", "p", Draft { mb: Some(250), ..ev("api", Kind::Stats) });
        store.append("a", "p", Draft { exit_code: Some(137), oom_confirmed: true, ..ev("api", Kind::Exit) });
        let d = store.diagnose(Reader::Ui, "a", "p", "api").unwrap();
        assert_eq!(d["reason"], "out_of_memory");
        assert_eq!(d["changes"]["limit"]["mb"], 256);
        assert_eq!(d["changes"]["peak"]["mb"], 250);
        assert_eq!(d["changes"]["build"]["op_id"], "op-1");
        assert!(d.get("note").is_none());
        assert!(d["links"].as_array().unwrap().iter().any(|l| l["kind"] == "build" && l["op_id"] == "op-1"));
        assert!(d["next_actions"][0].as_str().unwrap().starts_with("Do not retry"));
    }

    #[test]
    fn health_reasons_and_recovery() {
        let store = Store::default();
        store.append("a", "p", Draft { ok: Some(false), reason: Some(Reason::PortInUse), ..ev("web", Kind::Health) });
        let d = store.diagnose(Reader::Ui, "a", "p", "web").unwrap();
        assert_eq!(d["reason"], "port_in_use");
        assert_eq!(d["links"][0]["kind"], "log");
        store.append("a", "p", Draft { ok: Some(false), ..ev("web", Kind::Health) });
        assert_eq!(store.diagnose(Reader::Ui, "a", "p", "web").unwrap()["reason"], "failed_health");
        store.append("a", "p", Draft { ok: Some(true), ..ev("web", Kind::Health) });
        assert_eq!(store.diagnose(Reader::Ui, "a", "p", "web").unwrap()["state"], "ok");
        assert_eq!(store.diagnose(Reader::Ui, "a", "p", "nope").unwrap()["state"], "unknown");
    }

    #[test]
    fn a_failures_own_words_name_its_reason() {
        let cases = [
            ("Error: write /var/lib/containers/x: no space left on device", Some(Reason::Disk)),
            ("Error: copying image: ENOSPC while pulling docker.io/library/node", Some(Reason::Disk)),
            ("rootlessport listen tcp 0.0.0.0:8080: bind: address already in use", Some(Reason::PortInUse)),
            ("Bind for 0.0.0.0:5432 failed: port is already allocated", Some(Reason::PortInUse)),
            ("Error: sha256:f0425016: image not known", Some(Reason::ImageAccess)),
            ("Error: initializing source docker://acme/private:1: reading manifest 1: manifest unknown", Some(Reason::ImageAccess)),
            ("pull access denied for acme/app, repository does not exist", Some(Reason::ImageAccess)),
            ("Cannot connect to Podman. Please verify your connection", Some(Reason::EngineUnavailable)),
            ("Error: podman machine is not running", Some(Reason::EngineUnavailable)),
            ("exit code 1: TypeError: x is undefined", None),
            ("Killed (out of memory)", None),
        ];
        for (text, want) in cases {
            assert_eq!(reason_in(text), want, "{text}");
        }
    }

    #[test]
    fn a_failed_jobs_end_gives_its_reason_and_its_fix() {
        let store = Store::default();
        let end = |ok: Option<bool>, text: &str| Draft { ok, reason: reason_in(text), detail: json!(text), ..ev("api", Kind::Operation) };
        store.append("a", "p", end(None, "up started"));
        assert_eq!(store.diagnose(Reader::Ui, "a", "p", "api").unwrap()["state"], "unknown", "a job still running says nothing yet");
        let fixes = [
            ("up failed: no space left on device", "disk", "Free sandbox space"),
            ("up failed: bind: address already in use", "port_in_use", "Free the port"),
            ("up failed: manifest unknown", "image_access", "Check the image name"),
            ("up failed: cannot connect to Podman", "engine_unavailable", "Start the sandbox engine"),
        ];
        for (text, reason, fix) in fixes {
            store.append("a", "p", end(Some(false), text));
            let d = store.diagnose(Reader::Ui, "a", "p", "api").unwrap();
            assert_eq!((d["state"].as_str(), d["reason"].as_str()), (Some("failed"), Some(reason)), "{text}");
            assert!(d["next_actions"][0].as_str().unwrap().starts_with(fix), "{d}");
        }
        // A cancel someone asked for ends with no `ok`: the failure before it still shows.
        store.append("a", "p", end(None, "up cancelled"));
        assert_eq!(store.diagnose(Reader::Ui, "a", "p", "api").unwrap()["reason"], "engine_unavailable");
        store.append("a", "p", end(Some(true), "up done"));
        assert_eq!(store.diagnose(Reader::Ui, "a", "p", "api").unwrap()["state"], "ok");
    }

    #[test]
    fn an_agent_reads_every_event_in_words_and_in_order() {
        let store = Store::default();
        store.append("a", "p", Draft { action: "restart".into(), detail: json!("restart started"), ..ev("api", Kind::Operation) });
        store.append("a", "a", Draft { action: "build".into(), detail: json!({"message": "build done"}), ..ev("web:1", Kind::Build) });
        store.append("a", "p", Draft { exit_code: Some(137), oom_confirmed: true, ..ev("api", Kind::Exit) });
        let mut seen = store.agent_events();
        seen.sort_by_key(|e| e.seq);
        let said: Vec<(&str, &str, &str)> = seen.iter().map(|e| (e.name.as_str(), e.kind.as_str(), e.message.as_str())).collect();
        assert_eq!(said, [("api", "restart", "restart started"), ("web:1", "build", "build done"), ("api", "exit", "exited with code 137 (out of memory)")]);
        assert_eq!(seen.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3], "one number for the whole chat, so `since` misses none");
        let now = crate::sandbox::tools::agent_reads::now_ms();
        assert!(seen.iter().all(|e| now.saturating_sub(e.at_ms) < 60_000), "when it happened");
    }

    #[test]
    fn owners_are_isolated_and_agents_only_read_their_own() {
        let store = Store::default();
        store.append("chat-a", "p", ev("api", Kind::Operation));
        store.append("chat-b", "p", ev("db", Kind::Operation));
        let a = store.page(Reader::Agent("chat-a"), "chat-a", "p", 0, 10).unwrap();
        assert_eq!(a.events.len(), 1);
        assert_eq!(a.events[0].draft.service, "api");
        assert!(store.page(Reader::Agent("chat-a"), "chat-b", "p", 0, 10).is_err());
        assert!(store.diagnose(Reader::Agent("chat-a"), "chat-b", "p", "db").is_err());
        assert!(store.diagnostic_preview(Reader::Agent("chat-a"), "chat-b", "p", &[], &[]).is_err());
        assert_eq!(store.page(Reader::Ui, "chat-b", "p", 0, 10).unwrap().events.len(), 1);
    }

    #[test]
    fn the_preview_carries_no_canaries() {
        let store = Store::default();
        store.append("a", "p", Draft {
            span: Some("CANARY-span".into()),
            build: Some("C:/Users/CANARY/app".into()),
            action: "CANARY action".into(),
            op_id: Some("op /CANARY/x".into()),
            detail: json!({"env": {"API_KEY": "CANARY-key"}, "log": "CANARY line", "file": "CANARY content"}),
            ..ev("api", Kind::Build)
        });
        store.append("a", "p", Draft { exit_code: Some(1), ..ev("api", Kind::Exit) });
        let preview = store
            .diagnostic_preview(Reader::Ui, "a", "p", &[("ducky", "1.2.600"), ("podman", "C:/Users/CANARY/podman.exe")], &[("walls", true), ("ghp_CANARYtokenCANARYtokenCANARYtokenCANARY", false)])
            .unwrap();
        let text = preview.to_string();
        assert!(!text.contains("CANARY"), "{text}");
        assert_eq!(preview["versions"]["ducky"], "1.2.600");
        assert_eq!(preview["versions"]["podman"], "redacted");
        assert_eq!(preview["events"].as_array().unwrap().len(), 2);
        assert_eq!(preview["uploaded"], false);
    }
}
