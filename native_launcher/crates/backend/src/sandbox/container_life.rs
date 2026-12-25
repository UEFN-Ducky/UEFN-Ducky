//! Pauses, resumes, kills and renames a container, and saves it as an image.
//!
//! A call names a row of the tab: a container's id, a stack (`stack:<chat>/<project>`) or a
//! Kubernetes-file pod (`pod:<chat>/<pod>`). What it covers comes from the inventory's rows and
//! is checked against the engine's own labels right before the engine is asked, never taken
//! from the caller's text. An agent names its own chat's container, service or stack.
//!
//! A paused container is neither running nor stopped: its programs are frozen and its memory
//! stays held. Nothing resumes it by itself.

#![allow(clippy::disallowed_methods)] // sync code only: `tab` and `agent` wrap it in spawn_blocking

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::inventory::{self, Row};
use super::panel::{refusal, unsupported};
use super::tools::{agent_feed, agent_reads};
use super::vm::{Engine, EngineState, JobSpec, OperationKey, OwnerKey};
use super::vm::limits::LimitsHost;
use super::{containers, paths, resource_control, rows};
use crate::api::Api;

type Fields = Map<String, Value>;

const TIMEOUT: Duration = Duration::from_secs(60);
/// What a kill may send. The ones that end a program are in [`ENDS`].
const SIGNALS: [&str; 7] = ["KILL", "TERM", "INT", "QUIT", "HUP", "USR1", "USR2"];
const ENDS: [&str; 4] = ["KILL", "TERM", "INT", "QUIT"];

// ---------------------------------------------------------------- what a call covers

/// The containers one call acts on.
#[derive(Debug, PartialEq)]
struct Target {
    row_id: String,
    chat: String,
    /// As the chat named it: `shop`, `web`.
    label: String,
    /// A stack or a pod: its containers change together.
    group: bool,
    /// Made by a compose or Kubernetes file, whole or one container of it.
    from_file: bool,
    names: Vec<String>,
}

fn detail(row: &Row) -> Value {
    serde_json::from_str(&row.detail).unwrap_or_default()
}

fn no_row(id: &str) -> Value {
    refusal("not_found", format!("No row '{id}' in the Sandbox tab: refresh it."), None)
}

/// What the row `id` stands for among `rows`. `asking`: the chat that asks, when one does;
/// another chat's row is not found.
fn target(rows: &[Row], id: &str, asking: Option<&str>) -> Result<Target, Value> {
    let found = if let Some(rest) = id.strip_prefix("stack:") {
        group(rows, id, rest, "project")
    } else if let Some(rest) = id.strip_prefix("pod:") {
        group(rows, id, rest, "pod")
    } else {
        let row = rows.iter().find(|r| r.id == id && !r.owner_chat.is_empty() && !rows::ducky_own(r));
        if row.is_some_and(|r| !detail(r)["cluster"].as_str().unwrap_or_default().is_empty()) {
            return Err(refusal("unsupported", "A cluster's node is not changed by itself; nothing ran.".into(), Some("Use the Kubernetes page.")));
        }
        row.map(|r| {
            // Its record's name first: the label keeps the one it was made with. A unit test
            // never reads this install's records.
            let renamed = if cfg!(test) { None } else { containers::plain_name(&r.owner_chat, &r.name) };
            let given = renamed.or_else(|| detail(r)["given"].as_str().filter(|g| !g.is_empty()).map(String::from));
            let label = given.unwrap_or_else(|| agent_feed::plain(&r.owner_chat, &r.name).to_string());
            let d = detail(r);
            let from_file = ["project", "pod"].iter().any(|key| d[*key].as_str().is_some_and(|v| !v.is_empty()));
            Target { row_id: id.into(), chat: r.owner_chat.clone(), label, group: false, from_file, names: vec![r.name.clone()] }
        })
    };
    found.filter(|t| asking.is_none_or(|chat| chat == t.chat)).ok_or_else(|| no_row(id))
}

/// Every container of `<chat>/<name>`, where `key` is the row detail that holds the name.
fn group(rows: &[Row], id: &str, rest: &str, key: &str) -> Option<Target> {
    let (chat, name) = rest.split_once('/').filter(|(chat, name)| !chat.is_empty() && !name.is_empty())?;
    let part = |r: &&Row| r.owner_chat == chat && !rows::ducky_own(r) && detail(r)[key] == name;
    let names: Vec<String> = rows.iter().filter(part).map(|r| r.name.clone()).collect();
    let label = agent_feed::plain(chat, name).to_string();
    (!names.is_empty()).then(|| Target { row_id: id.into(), chat: chat.into(), label, group: true, from_file: true, names })
}

/// The row id an agent of `chat` means by `asked`: one of its stacks or pods by name first
/// (a service of the same name is `<stack>/<service>`), else one container.
fn asked_row(rows: &[Row], chat: &str, asked: &str, one: impl FnOnce() -> Option<Row>) -> Option<String> {
    for (key, front) in [("project", "stack"), ("pod", "pod")] {
        for row in rows.iter().filter(|r| r.owner_chat == chat && !rows::ducky_own(r)) {
            let d = detail(row);
            let name = d[key].as_str().unwrap_or_default();
            if !name.is_empty() && (name == asked || agent_feed::plain(chat, name) == asked) {
                return Some(format!("{front}:{chat}/{name}"));
            }
        }
    }
    one().filter(|row| row.owner_chat == chat).map(|row| row.id)
}

// ---------------------------------------------------------------- a paused row

/// What anything that needs a running container answers for a paused one, with the call the
/// tab's Resume button makes.
pub fn paused_refusal(label: &str, row_id: &str) -> Value {
    let mut out = refusal("paused", format!("{label} is paused: resume it first. Nothing ran."), Some("Resume it, then try again."));
    out["action"] = json!({"label": "Resume", "method": "sandbox_container_state", "args": [row_id, "resume"]});
    out
}

/// [`paused_refusal`] when `asked` (a row's id or its container's name) is paused in `rows`:
/// a shell, a command and a file copy ask this first, so the engine's own error never shows.
pub fn refuse_paused(rows: &[Row], asked: &str) -> Option<Value> {
    let row = rows.iter().find(|r| (r.id == asked || r.name == asked) && r.state == "paused")?;
    let label = target(rows, &row.id, None).map_or_else(|_| row.name.clone(), |t| t.label);
    Some(paused_refusal(&label, &row.id))
}

/// [`refuse_paused`] on the rows as last listed. Reads the cache only.
pub fn refuse_paused_now(asked: &str) -> Option<Value> {
    refuse_paused(&inventory::shared()?.snapshot("service")?.rows, asked)
}

// ---------------------------------------------------------------- the engine

/// One Podman call: its exit code, stdout and stderr.
fn podman(engine: &dyn Engine, chat: &str, args: &[&str], names: &[String], timeout: Duration) -> Result<(i32, String, String), String> {
    let args = args.iter().map(|a| a.to_string()).chain(names.iter().cloned()).collect();
    let job = JobSpec { program: "podman".into(), args, cwd: None, env: Vec::new(), timeout };
    let op = OperationKey(format!("life-{}", crate::api::uuid4()));
    let out = engine.run(&op, &OwnerKey::new(chat, chat), &job).map_err(|e| e.to_string())?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    Ok((out.exit_code, text(&out.stdout), text(&out.stderr)))
}

/// The same, where only success counts; else what Podman said.
fn must(engine: &dyn Engine, chat: &str, args: &[&str], names: &[String]) -> Result<String, String> {
    match podman(engine, chat, args, names, TIMEOUT)? {
        (0, out, _) => Ok(out),
        (code, out, err) => Err([err, out].into_iter().find(|s| !s.is_empty()).unwrap_or_else(|| format!("exit code {code}")).chars().take(400).collect()),
    }
}

const STATE: &str = "{{.Name}}|{{.State.Status}}|{{index .Config.Labels \"ducky.chat\"}}";

/// Each container of `t` with its state, asked now. One another chat owns by now is left out
/// (no label at all: a stack from before labels, known to be this chat's by the ledger).
fn states(engine: &dyn Engine, t: &Target) -> Result<Vec<(String, String)>, Value> {
    // A container gone since the listing makes the call fail and the others are still printed.
    let (_, out, err) = podman(engine, &t.chat, &["container", "inspect", "--format", STATE], &t.names, TIMEOUT).map_err(|e| refusal("unknown", e, None))?;
    let seen: Vec<(String, String)> = out
        .lines()
        .filter_map(|line| {
            let mut parts = line.trim().splitn(3, '|');
            let (name, state, chat) = (parts.next()?, parts.next()?, parts.next().unwrap_or_default());
            (chat.is_empty() || chat == t.chat).then(|| (name.trim_start_matches('/').to_string(), state.to_string()))
        })
        .collect();
    if seen.is_empty() {
        return Err(refusal("not_found", format!("{} has no container now ({}).", t.label, if err.is_empty() { "nothing answered" } else { &err }), Some("Refresh the list.")));
    }
    Ok(seen)
}

/// `84.1MB` or `1.2GiB` in megabytes.
fn megabytes(text: &str) -> Option<f64> {
    let text = text.trim();
    let at = text.find(|c: char| c.is_ascii_alphabetic())?;
    let n: f64 = text[..at].trim().parse().ok()?;
    Some(n * match &text[at..] {
        "B" => 1e-6,
        "kB" | "KB" | "KiB" => 1e-3,
        "MB" | "MiB" => 1.0,
        "GB" | "GiB" => 1e3,
        _ => return None,
    })
}

/// What these containers hold now, in MB; None when the engine gave no numbers.
fn memory(engine: &dyn Engine, chat: &str, names: &[String]) -> Option<u64> {
    let out = must(engine, chat, &["stats", "--no-stream", "--format", "{{.MemUsage}}"], names).ok()?;
    let used: Vec<f64> = out.lines().filter_map(|line| megabytes(line.split('/').next()?)).collect();
    (!used.is_empty()).then(|| used.iter().sum::<f64>().round() as u64)
}

/// `KILL`, `SIGKILL` or nothing (KILL) as one of [`SIGNALS`].
fn signal_of(text: &str) -> Result<&'static str, Value> {
    let asked = text.trim().to_ascii_uppercase();
    let asked = asked.strip_prefix("SIG").unwrap_or(&asked);
    let asked = if asked.is_empty() { "KILL" } else { asked };
    SIGNALS.into_iter().find(|s| *s == asked).ok_or_else(|| refusal("invalid", format!("'{}' is not a signal Ducky sends; nothing ran.", text.trim()), Some(&format!("Choose one of: {}.", SIGNALS.join(", ")))))
}

/// `pause`, `resume` or `kill` on everything `t` covers. Asks nothing of a sleeping VM.
fn change(engine: &dyn Engine, t: &Target, action: &str, signal: &str) -> Value {
    if !matches!(action, "pause" | "resume" | "kill") {
        return refusal("invalid", format!("'{action}' is not pause, resume or kill; nothing ran."), None);
    }
    let signal = match signal_of(signal) {
        Ok(signal) => signal,
        Err(no) => return no,
    };
    if !matches!(engine.state(), EngineState::Ready | EngineState::Starting) {
        return refusal("disconnected", format!("Ducky's Linux VM isn't running, so {} isn't either; nothing ran.", t.label), Some("Start it first."));
    }
    let now = match states(engine, t) {
        Ok(now) => now,
        Err(no) => return no,
    };
    let of = |state: &str| -> Vec<String> { now.iter().filter(|(_, s)| s == state).map(|(name, _)| name.clone()).collect() };
    let (up, paused) = (of("running"), of("paused"));
    let services = |n: usize| if n == 1 { "1 service".to_string() } else { format!("{n} services") };
    let done = |state: &str, names: &[String], text: String| json!({"ok": true, "name": t.label, "row_id": t.row_id, "state": state, "containers": names, "text": text});
    let not_running = || refusal("invalid", format!("{} isn't running; nothing ran.", t.label), Some("Start it first."));
    match action {
        "pause" => {
            if up.is_empty() {
                return if paused.is_empty() { not_running() } else { done("paused", &paused, format!("{} is already paused.", t.label)) };
            }
            // Read while it still runs: a pause frees nothing, so this is what stays held.
            let held = memory(engine, &t.chat, &up);
            if let Err(why) = must(engine, &t.chat, &["pause"], &up) {
                // Half a stack paused is worse than none: what this call paused goes on.
                let _ = must(engine, &t.chat, &["unpause"], &up);
                return refusal("unknown", format!("{} was not paused and runs on: {why}", t.label), None);
            }
            let parts: Vec<String> = t.group.then(|| services(up.len())).into_iter().chain(held.map(|mb| format!("{mb} MB still held"))).collect();
            let tail = if parts.is_empty() { String::new() } else { format!(": {}", parts.join(", ")) };
            let mut out = done("paused", &up, format!("{} paused{tail}", t.label));
            out["memory_mb"] = json!(held);
            out
        }
        "resume" => {
            if paused.is_empty() {
                return if up.is_empty() { not_running() } else { done("running", &up, format!("{} is already running.", t.label)) };
            }
            if let Err(why) = must(engine, &t.chat, &["unpause"], &paused) {
                return refusal("unknown", format!("{} did not resume whole: {why}", t.label), Some("Resume it again."));
            }
            let tail = if t.group { format!(": {}", services(paused.len())) } else { String::new() };
            done("running", &paused, format!("{} resumed{tail}", t.label))
        }
        // A frozen program gets no signal.
        _ if !paused.is_empty() => paused_refusal(&t.label, &t.row_id),
        _ if up.is_empty() => not_running(),
        _ => match must(engine, &t.chat, &["kill", "--signal", signal], &up) {
            Ok(_) => {
                let ends = ENDS.contains(&signal);
                let mut out = done(if ends { "stopped" } else { "running" }, &up, if ends { format!("{} killed ({signal})", t.label) } else { format!("{signal} sent to {}", t.label) });
                out["signal"] = signal.into();
                out
            }
            Err(why) => refusal("unknown", format!("{} was not killed: {why}", t.label), None),
        },
    }
}

// ---------------------------------------------------------------- the live calls

fn no_vm() -> Value {
    refusal("disconnected", "Ducky's Linux VM is not set up on this PC yet.".into(), Some("Open the Sandbox tab's Linux setup."))
}

/// The containers as the engine lists them now (as last listed while it can't be asked).
fn listed() -> Option<Vec<Row>> {
    let inv = inventory::shared()?;
    inv.refresh("service").or_else(|| inv.snapshot("service")).map(|s| s.rows)
}

/// Runs `work` for the row `id` with its chat's containers, then lists the rows again.
fn on_row(id: &str, asking: Option<&str>, work: impl FnOnce(&containers::Ctx, &dyn Engine, &Target) -> Value) -> Value {
    let Some(rows) = listed() else { return no_vm() };
    let t = match target(&rows, id, asking) {
        Ok(t) => t,
        Err(no) => return no,
    };
    let root = match paths::sandbox_dir(&t.chat, false) {
        Ok(root) => root,
        Err(why) => return refusal("not_found", why, None),
    };
    let out = containers::with_live(&t.chat, "", &root, |ctx| ctx.engine.map_or_else(no_vm, |engine| work(ctx, engine, &t)));
    super::relist_shared();
    out.unwrap_or_else(|why| refusal("disconnected", why, None))
}

/// `work` with the row `id` as the one container of its own it must be (`containers::tab`).
pub(super) fn on_own_container(id: &str, work: impl FnOnce(&containers::Ctx, &str) -> Value) -> Value {
    on_row(id, None, |ctx, _, t| {
        let name = &t.names[0];
        if t.from_file || super::vm::run_image::is_run_name(name) {
            return refusal("unsupported", format!("{} gets its settings from what made it; nothing was changed.", t.label), Some("Change its file, or run the image again."));
        }
        work(ctx, name)
    })
}

/// `sandbox_container_state(row_id, action, signal)`.
fn state(id: &str, asking: Option<&str>, action: &str, signal: &str) -> Value {
    on_row(id, asking, |ctx, engine, t| {
        let out = change(engine, t, action, signal);
        // A kill is a deliberate end, as a stop is.
        if out["ok"] == true && out["state"] == "stopped" {
            for name in &t.names {
                if let Err(why) = containers::note_stop(ctx, name) {
                    tracing::warn!("a killed container's record was not saved: {why}");
                }
            }
        }
        out
    })
}

/// `sandbox_container_rename(row_id, name)`: a container of its own only. A stack's or a pod's
/// containers are named by their file.
fn rename(id: &str, asking: Option<&str>, to: &str) -> Value {
    let mut kept = None;
    let out = on_row(id, asking, |ctx, _, t| {
        let name = &t.names[0];
        if t.from_file || super::vm::run_image::is_run_name(name) {
            return refusal("unsupported", format!("{} gets its name from what made it; nothing was renamed.", t.label), Some("Change the name in its file, or in the run."));
        }
        let cap = kept_cap(&t.chat, name);
        match containers::rename(ctx, name, to) {
            Ok(rec) => {
                super::changes::recovery().renamed(&t.chat, name, &rec.container);
                kept = cap.map(|cap| (t.chat.clone(), rec.container.clone(), cap));
                json!({"ok": true, "name": rec.spec.name, "row_id": t.row_id, "container": rec.container, "text": format!("{} is now {}", t.label, rec.spec.name)})
            }
            Err(no) => {
                let mut out = refusal(if no.suggestion.is_some() { "busy" } else { "invalid" }, no.why, None);
                if let Some(free) = no.suggestion {
                    out["fix"] = format!("{free} is free.").into();
                    out["conflict"] = json!({"field": "name", "value": to, "suggestion": free});
                }
                out
            }
        }
    });
    // The caps Ducky's own watchdog keeps go by the container's name: once the rows show the
    // new one, its cap is kept under it.
    if let Some((chat, container, (memory_mb, cpus))) = kept {
        if let Err(why) = (resource_control::DEFAULT_SOURCES.keep)(&chat, &container, memory_mb, cpus) {
            tracing::warn!("a renamed container's cap was not carried over: {why}");
        }
    }
    out
}

/// The cap a container has now (MB, cores), as its row in the limits says it.
fn kept_cap(chat: &str, container: &str) -> Option<(u64, f64)> {
    let rows = resource_control::limits_host(chat).rows();
    rows.into_iter().find(|r| r.container.as_deref() == Some(container)).filter(|r| r.memory_mb > 0).map(|r| (r.memory_mb, r.cpus))
}

// ---------------------------------------------------------------- save as an image

const SAVE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Said before and after a save: Ducky reads the variables, never the files.
const WARNING: &str = "An image holds every file of the container, also a key someone typed into one. Look before you share it.";
/// Labels that say whose a container is and which stack it belongs to. In an image they would
/// make everything run from it look like that stack's.
const OWN_LABELS: [&str; 5] = ["ducky.", "com.docker.compose.", "io.podman.compose.", "io.x-k8s.", "PODMAN_"];
/// How well-known keys begin.
const KEY_STARTS: [&str; 9] = ["ghp_", "gho_", "github_pat_", "glpat-", "sk-", "xox", "AKIA", "eyJ", "-----BEGIN"];

/// Whether a variable looks like a key, by its name or its value.
fn key_like(name: &str, value: &str) -> bool {
    // `https://user:password@host`
    let login = value.split_once("://").and_then(|(_, rest)| rest.split('/').next()?.rsplit_once('@')).is_some_and(|(who, _)| who.contains(':'));
    !value.is_empty() && (super::walls::environment::secret_name(name) || login || KEY_STARTS.iter().any(|start| value.starts_with(start)))
}

/// What the person changes in the new image: only these names.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Changes {
    command: Option<Vec<String>>,
    entrypoint: Option<Vec<String>>,
    workdir: String,
    user: String,
    note: String,
    /// Only say what a save would leave out.
    check: bool,
}

impl Changes {
    fn read(given: &Value) -> Result<Self, String> {
        if given.is_null() {
            return Ok(Self::default());
        }
        let c: Self = serde_json::from_value(given.clone()).map_err(|e| format!("changes: {e}"))?;
        // The run form's own rules for a user and an entry point.
        super::run_options::RunOptions { user: c.user.clone(), entrypoint: c.entrypoint.clone(), ..Default::default() }.check()?;
        let words = c.command.iter().chain(&c.entrypoint).flatten().chain([&c.note, &c.workdir]);
        if words.into_iter().any(|w| w.len() > 4096 || w.chars().any(char::is_control)) {
            return Err("changes: no line breaks or control characters, and at most 4096 characters each.".into());
        }
        if !c.workdir.is_empty() && (!c.workdir.starts_with('/') || c.workdir.contains(char::is_whitespace)) {
            return Err(format!("The folder must be an absolute path in the container without spaces: {}", c.workdir));
        }
        Ok(c)
    }

    /// As `podman commit --change` values.
    fn lines(&self) -> Vec<String> {
        let list = |words: &[String]| serde_json::to_string(words).unwrap_or_else(|_| "[]".into());
        let mut out = Vec::new();
        out.extend(self.entrypoint.as_ref().map(|words| format!("ENTRYPOINT {}", list(words))));
        out.extend(self.command.as_ref().map(|words| format!("CMD {}", list(words))));
        out.extend((!self.workdir.is_empty()).then(|| format!("WORKDIR {}", self.workdir)));
        out.extend((!self.user.is_empty()).then(|| format!("USER {}", self.user)));
        out
    }
}

/// `NAME=value` lines of an engine's JSON list.
fn pairs(list: &Value) -> Vec<(String, String)> {
    let text = list.as_array().into_iter().flatten().filter_map(Value::as_str);
    text.map(|line| line.split_once('=').map_or((line.into(), String::new()), |(name, value)| (name.into(), value.into()))).collect()
}

/// An image's size in bytes and its variables.
fn image_facts(engine: &dyn Engine, chat: &str, image: &str) -> Result<(u64, Vec<(String, String)>), String> {
    let out = must(engine, chat, &["image", "inspect", "--format", "{{.Size}}|{{json .Config.Env}}"], &[image.to_string()])?;
    let (size, env) = out.split_once('|').ok_or("the engine answered something unreadable")?;
    Ok((size.trim().parse().map_err(|_| "the engine gave no size")?, pairs(&serde_json::from_str(env).unwrap_or_default())))
}

/// The volumes and folders mounted into a container, as people call them: none is in an image.
fn mounted(container: &Value) -> Vec<String> {
    let text = |m: &Value, key: &str| m[key].as_str().unwrap_or_default().to_string();
    let name = |m: &Value| match m["Type"].as_str() {
        Some("volume") => {
            let full = text(m, "Name");
            // `ducky-vol-<chat>.<project>.<name>`
            let own = full.strip_prefix("ducky-vol-").and_then(|rest| rest.rsplit('.').next()).map(String::from);
            format!("volume {}", own.unwrap_or(full))
        }
        _ => format!("folder {}", text(m, "Destination")),
    };
    container["Mounts"].as_array().into_iter().flatten().map(name).collect()
}

/// Saves the one container of `t` as the chat's image `tag`. `secrets`: variables known to hold
/// one, whatever their name. `note`: records the image as this chat's own, so it can be run
/// and built from. The container is frozen while it is read and goes on afterwards, whatever
/// happened.
fn save(engine: &dyn Engine, t: &Target, tag: &str, given: &Value, secrets: &[String], note: &dyn Fn(&str, &str) -> Result<(), String>) -> Value {
    let changes = match Changes::read(given) {
        Ok(changes) => changes,
        Err(why) => return refusal("invalid", why, None),
    };
    let [name] = t.names.as_slice() else {
        return refusal("unsupported", format!("{} has several containers: save one of them.", t.label), Some("Choose one service."));
    };
    if !super::vm::build::tag_ok(tag) && !(changes.check && tag.is_empty()) {
        return refusal("invalid", format!("'{tag}' is not an image name; nothing was saved."), Some("Use lowercase letters and digits, like api:fixed."));
    }
    let failed = |why: String| refusal("unknown", format!("{} was not saved: {why}", t.label), None);
    let seen = match must(engine, &t.chat, &["container", "inspect", "--format", "{{json .}}"], std::slice::from_ref(name)) {
        Ok(text) => serde_json::from_str::<Value>(&text).unwrap_or_default(),
        Err(why) => return failed(why),
    };
    let labels = seen["Config"]["Labels"].as_object().cloned().unwrap_or_default();
    if labels.get("ducky.chat").and_then(Value::as_str).is_some_and(|chat| !chat.is_empty() && chat != t.chat) {
        return no_row(&t.row_id);
    }
    // What the image it was made from already says is no secret of this container.
    let (base_size, base_env) = match image_facts(engine, &t.chat, seen["Image"].as_str().unwrap_or_default()) {
        Ok(facts) => facts,
        Err(why) => return failed(why),
    };
    let env = pairs(&seen["Config"]["Env"]).into_iter().filter(|pair| !base_env.contains(pair));
    let left_out: Vec<String> = env.filter(|(name, value)| secrets.contains(name) || key_like(name, value)).map(|(name, _)| name).collect();
    let mounts = mounted(&seen);
    let mut out = json!({"ok": true, "name": t.label, "row_id": t.row_id, "not_in_it": mounts, "env_left_out": left_out, "warning": WARNING});
    if changes.check {
        out["check"] = true.into();
        return out;
    }
    let owner = OwnerKey::new(t.chat.clone(), t.chat.clone());
    let target = super::vm::build::image_name(&owner, tag);
    let full = format!("localhost/{target}");
    match podman(engine, &t.chat, &["image", "exists"], std::slice::from_ref(&full), TIMEOUT) {
        Ok((1, ..)) => {}
        Ok((0, ..)) => return refusal("busy", format!("This chat already has an image {tag}; nothing was saved."), Some("Choose another name.")),
        Ok((_, _, why)) | Err(why) => return failed(why),
    }
    let mut args: Vec<String> = ["commit", "--quiet", "--pause=true"].map(String::from).into();
    if !changes.note.is_empty() {
        // Only Docker's format has a place for a comment.
        args.extend(["--format".into(), "docker".into(), format!("--message={}", changes.note)]);
    }
    let blank = |what: &str, name: &str| format!("{what} {name}=");
    let own = labels.keys().filter(|key| OWN_LABELS.iter().any(|front| key.starts_with(front)) && !key.contains(['=', ' ']));
    for line in changes.lines().into_iter().chain(left_out.iter().map(|name| blank("ENV", name))).chain(own.map(|key| blank("LABEL", key))) {
        args.push(format!("--change={line}"));
    }
    args.extend([name.clone(), full.clone()]);
    let was_paused = seen["State"]["Status"] == "paused";
    let made = podman(engine, &t.chat, &[], &args, SAVE_TIMEOUT);
    // Podman lets it go itself; a save cut short may not have.
    let frozen = !was_paused && must(engine, &t.chat, &["container", "inspect", "--format", "{{.State.Status}}"], std::slice::from_ref(name)).is_ok_and(|state| state == "paused");
    let stuck = frozen && must(engine, &t.chat, &["unpause"], std::slice::from_ref(name)).is_err();
    let with_stuck = |mut out: Value| {
        if stuck {
            out["paused"] = true.into();
            out["fix"] = format!("{} is still paused: resume it.", t.label).into();
        }
        out
    };
    match made {
        Ok((0, ..)) => {}
        Ok((_, _, why)) | Err(why) => return with_stuck(failed(why.chars().take(400).collect())),
    }
    let undo = |why: String| {
        let _ = must(engine, &t.chat, &["rmi"], std::slice::from_ref(&full));
        with_stuck(failed(why))
    };
    let (size, env) = match image_facts(engine, &t.chat, &full) {
        Ok(facts) => facts,
        Err(why) => return undo(why),
    };
    // Read back, not trusted: an image with a key in it is worse than none.
    if let Some((name, _)) = env.iter().find(|(name, value)| !value.is_empty() && left_out.contains(name)) {
        return undo(format!("the value of {name} would have been in it, so the image was removed."));
    }
    let id = must(engine, &t.chat, &["image", "inspect", "--format", "{{.Id}}"], std::slice::from_ref(&full)).unwrap_or_default();
    if let Err(why) = note(&target, &id) {
        return undo(format!("it could not be recorded as this chat's: {why}"));
    }
    let more = size.saturating_sub(base_size) / 1_000_000;
    let mut text = format!("Saved as {tag}, {more} MB more");
    if !mounts.is_empty() {
        text += &format!("; {} {} not part of it", mounts.join(", "), if mounts.len() == 1 { "is" } else { "are" });
    }
    if !left_out.is_empty() {
        text += &format!("; left out because {} like a key: {}", if left_out.len() == 1 { "it looks" } else { "they look" }, left_out.join(", "));
    }
    out["image"] = target.into();
    out["tag"] = tag.into();
    out["image_id"] = id.into();
    out["added_mb"] = more.into();
    out["text"] = text.into();
    with_stuck(out)
}

/// The saved image among the chat's builds: that list says which `ducky-<chat>/…` images are
/// its own (`containers::run_name`).
fn as_own(chat: &str, from: &str, image: &str, id: &str) -> Result<(), String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    super::builds::update(chat, |hist| {
        hist.last_id += 1;
        hist.records.push(super::builds::Record {
            id: hist.last_id,
            chat: chat.into(),
            context: format!("container {from}"),
            target: image.into(),
            platform: super::registry::host_platform(),
            builder: "saved container".into(),
            started: now,
            result: "succeeded".into(),
            image_id: (!id.is_empty()).then(|| id.to_string()),
            ..Default::default()
        });
    })
}

/// `sandbox_container_save_image(row_id, tag, changes)`.
fn save_image(id: &str, asking: Option<&str>, tag: &str, changes: &Value) -> Value {
    on_row(id, asking, |ctx, engine, t| {
        let secrets: Vec<String> = t.names.iter().filter_map(|name| containers::known(ctx, name)).flat_map(|rec| rec.spec.secrets.into_keys()).collect();
        save(engine, t, tag, changes, &secrets, &|image, id| as_own(&t.chat, &t.label, image, id))
    })
}

fn said(args: &Fields, key: &str) -> String {
    args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string()
}

async fn blocking(work: impl FnOnce() -> Value + Send + 'static) -> Value {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("container_life") {
        return later;
    }
    let id = said(&args, "row_id");
    match name {
        "sandbox_container_state" => blocking(move || state(&id, None, &said(&args, "action"), &said(&args, "signal"))).await,
        "sandbox_container_rename" => blocking(move || rename(&id, None, &said(&args, "name"))).await,
        "sandbox_container_save_image" => {
            let (tag, changes) = (said(&args, "tag"), args.get("changes").cloned().unwrap_or_default());
            if changes["check"] == true {
                return blocking(move || save_image(&id, None, &tag, &changes)).await;
            }
            // A big container takes longer than the tab waits: a job, read with `sandbox_job`.
            super::tab_job(format!("tab-save-image-{id}-{tag}"), Box::new(move || save_image(&id, None, &tag, &changes)))
        }
        _ => unsupported(name),
    }
}

/// An agent's call on its own chat's containers: `name`, `action` (pause, resume, kill with a
/// `signal`, rename with `to`, save_image with `tag` and `changes`);
/// `who` says which chat asks. The caller shows the Allow card first.
pub async fn agent(args: Value, who: Value) -> Value {
    if let Some(later) = super::platform_notice::later_here("container_life") {
        return later;
    }
    let Some(me) = agent_reads::caller(&who) else { return refusal("forbidden", "This call names no chat; nothing ran.".into(), None) };
    let args = args.as_object().cloned().unwrap_or_default();
    blocking(move || {
        let asked = said(&args, "name");
        let Some(rows) = listed() else { return no_vm() };
        // By the name its record has too: a renamed container's label keeps the old one.
        let one = || {
            let named = || rows.iter().find(|r| r.owner_chat == me.chat && containers::plain_name(&me.chat, &r.name).as_deref() == Some(asked.as_str())).cloned();
            agent_feed::container(&*inventory::shared()?, &me.chat, &asked).or_else(named)
        };
        let Some(id) = asked_row(&rows, &me.chat, &asked, one) else {
            return refusal("not_found", format!("No container, service or stack '{asked}' in this chat."), Some("sandbox_inventory lists them."));
        };
        match said(&args, "action").as_str() {
            "rename" => rename(&id, Some(&me.chat), &said(&args, "to")),
            "save_image" => save_image(&id, Some(&me.chat), &said(&args, "tag"), args.get("changes").unwrap_or(&Value::Null)),
            action => state(&id, Some(&me.chat), action, &said(&args, "signal")),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::super::vm::run_image::tests::{said as answer, Recorder};
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    fn row(id: &str, name: &str, chat: &str, state: &str, detail: Value) -> Row {
        Row { id: id.into(), kind: "service".into(), name: name.into(), owner_chat: chat.into(), state: state.into(), detail: detail.to_string() }
    }

    fn shop_rows() -> Vec<Row> {
        let of = |service: &str| json!({"project": "shop", "service": service});
        vec![
            row("a1", "shop-web-1", "chat-a", "running", of("web")),
            row("a2", "shop-db-1", "chat-a", "running", of("db")),
            row("a3", "shop-cache-1", "chat-a", "running", of("cache")),
            row("b1", "ducky-chat-a-mail", "chat-a", "running", json!({"given": "mail"})),
            row("c1", "dev-control-plane", "chat-a", "running", json!({"cluster": "dev"})),
            row("d1", "ducky-chat-a", "chat-a", "running", json!({"box": true})),
            row("z1", "shop-web-9", "chat-b", "running", of("web")),
        ]
    }

    type World = Arc<Mutex<BTreeMap<String, String>>>;

    /// Podman as it behaves: it pauses only what runs, unpauses only what is paused. `refuses`
    /// is a container whose pause fails after the others were paused.
    fn engine(states: &[(&str, &str)], refuses: &'static str) -> (World, Recorder) {
        let world: World = Arc::new(Mutex::new(states.iter().map(|(n, s)| (n.to_string(), s.to_string())).collect()));
        let seen = world.clone();
        let rec = Recorder::with(EngineState::Ready, move |job| {
            let mut now = seen.lock().unwrap();
            let named: Vec<String> = job.args.iter().filter(|a| now.contains_key(*a)).cloned().collect();
            match job.args[0].as_str() {
                "container" => answer(0, &named.iter().map(|n| format!("{n}|{}|chat-a\n", now[n])).collect::<String>()),
                "stats" => answer(0, &named.iter().map(|_| "136.6MB / 2GB\n").collect::<String>()),
                verb @ ("pause" | "unpause" | "kill") => {
                    let (from, to) = match verb { "pause" => ("running", "paused"), "unpause" => ("paused", "running"), _ => ("running", "exited") };
                    let mut code = 0;
                    for n in named {
                        if now[&n] != from || (verb == "pause" && n == refuses) {
                            code = 125;
                        } else {
                            now.insert(n, to.into());
                        }
                    }
                    answer(code, if code == 0 { "" } else { "container state improper" })
                }
                _ => answer(0, ""),
            }
        });
        (world, rec)
    }

    const UP: [(&str, &str); 3] = [("shop-web-1", "running"), ("shop-db-1", "running"), ("shop-cache-1", "running")];

    fn all(world: &World, state: &str) -> bool {
        world.lock().unwrap().values().all(|s| s == state)
    }

    #[test]
    fn a_paused_stack_resumes_whole() {
        let shop = target(&shop_rows(), "stack:chat-a/shop", None).unwrap();
        assert_eq!(shop.names, ["shop-web-1", "shop-db-1", "shop-cache-1"], "its own services only");
        let (world, rec) = engine(&UP, "");
        let out = change(&rec, &shop, "pause", "");
        assert_eq!(out["text"], "shop paused: 3 services, 410 MB still held", "{out}");
        assert!(all(&world, "paused"));
        assert_eq!(change(&rec, &shop, "pause", "")["ok"], true, "a second pause changes nothing");
        assert_eq!(change(&rec, &shop, "resume", "")["text"], "shop resumed: 3 services");
        assert!(all(&world, "running"));
    }

    #[test]
    fn a_stack_that_pauses_only_in_part_runs_on() {
        let shop = target(&shop_rows(), "stack:chat-a/shop", None).unwrap();
        let (world, rec) = engine(&UP, "shop-db-1");
        let out = change(&rec, &shop, "pause", "");
        assert_eq!(out["ok"], false);
        assert!(out["error"].as_str().unwrap().contains("runs on"), "{out}");
        assert!(all(&world, "running"), "nothing is left frozen");
    }

    #[test]
    fn a_stopped_service_stays_stopped_through_a_pause() {
        let shop = target(&shop_rows(), "stack:chat-a/shop", None).unwrap();
        let (world, rec) = engine(&[("shop-web-1", "running"), ("shop-db-1", "running"), ("shop-cache-1", "exited")], "");
        assert_eq!(change(&rec, &shop, "pause", "")["containers"], json!(["shop-web-1", "shop-db-1"]));
        assert_eq!(change(&rec, &shop, "resume", "")["ok"], true);
        assert_eq!(world.lock().unwrap()["shop-cache-1"], "exited");
    }

    #[test]
    fn a_paused_row_is_not_running_or_stopped() {
        let paused = containers::parse_state(r#"{"Status":"paused","Running":true}"#, false);
        assert_eq!(serde_json::to_value(&paused).unwrap(), json!({"state": "paused"}));
        assert_eq!(containers::parse_state(r#"{"Status":"paused"}"#, true), containers::Status::Paused, "an old stop mark changes nothing");
        // The idle stop doesn't count it as work.
        let ps = r#"[{"Id":"1","Names":["web"],"State":"paused","Labels":{}}]"#;
        assert_eq!(super::super::vm::engine::working_containers(ps), 0);
    }

    #[test]
    fn another_chats_row_is_refused() {
        let rows = shop_rows();
        for id in ["a1", "stack:chat-a/shop", "b1"] {
            assert_eq!(target(&rows, id, Some("chat-b")).unwrap_err()["code"], "not_found", "{id}");
            assert!(target(&rows, id, Some("chat-a")).is_ok(), "{id}");
        }
        // What is Ducky's own, or a cluster's, is nobody's to pause.
        assert_eq!(target(&rows, "d1", None).unwrap_err()["code"], "not_found");
        assert_eq!(target(&rows, "c1", None).unwrap_err()["code"], "unsupported");
        // By name an agent reaches its own chat only, a stack before a service.
        let none = || None;
        assert_eq!(asked_row(&rows, "chat-a", "shop", none).as_deref(), Some("stack:chat-a/shop"));
        assert_eq!(asked_row(&rows, "chat-c", "shop", none), None);
        assert_eq!(asked_row(&rows, "chat-c", "mail", || Some(rows[3].clone())), None);
        // A container that changed hands since the listing is left alone.
        let mut taken = target(&rows, "a1", None).unwrap();
        taken.chat = "chat-x".into();
        let (world, rec) = engine(&UP, "");
        assert_eq!(change(&rec, &taken, "pause", "")["code"], "not_found");
        assert!(all(&world, "running"));
    }

    #[test]
    fn a_command_on_a_paused_row_says_resume_first() {
        let mut rows = shop_rows();
        assert_eq!(refuse_paused(&rows, "b1"), None);
        rows[3].state = "paused".into();
        for asked in ["b1", "ducky-chat-a-mail"] {
            let out = refuse_paused(&rows, asked).unwrap();
            assert_eq!((out["ok"].clone(), out["code"].clone()), (json!(false), json!("paused")));
            assert_eq!(out["error"], "mail is paused: resume it first. Nothing ran.");
            assert_eq!(out["action"], json!({"label": "Resume", "method": "sandbox_container_state", "args": ["b1", "resume"]}));
        }
        // A signal to a frozen program is the same mistake.
        let (_, rec) = engine(&[("ducky-chat-a-mail", "paused")], "");
        assert_eq!(change(&rec, &target(&rows, "b1", None).unwrap(), "kill", "TERM")["code"], "paused");
    }

    #[test]
    fn a_kill_sends_only_a_listed_signal() {
        let mail = target(&shop_rows(), "b1", None).unwrap();
        let (_, rec) = engine(&[("ducky-chat-a-mail", "running")], "");
        for bad in ["STOP", "9", "-KILL", "KILL web"] {
            assert_eq!(change(&rec, &mail, "kill", bad)["code"], "invalid", "{bad}");
        }
        assert!(rec.jobs().is_empty(), "nothing ran");
        let out = change(&rec, &mail, "kill", "sigusr1");
        assert_eq!((out["state"].clone(), out["signal"].clone()), (json!("running"), json!("USR1")));
        assert!(rec.argvs().contains(&["kill", "--signal", "USR1", "ducky-chat-a-mail"].map(String::from).to_vec()));
        let (_, rec) = engine(&[("ducky-chat-a-mail", "running")], "");
        assert_eq!(change(&rec, &mail, "kill", "")["text"], "mail killed (KILL)");
        assert_eq!(change(&rec, &mail, "kill", "")["code"], "invalid", "it isn't running any more");
        assert_eq!(change(&rec, &mail, "freeze", "")["code"], "invalid");
    }

    #[test]
    fn a_sleeping_vm_is_not_woken() {
        let mail = target(&shop_rows(), "b1", None).unwrap();
        let rec = Recorder::new(EngineState::Sleeping);
        assert_eq!(change(&rec, &mail, "pause", "")["code"], "disconnected");
        assert!(rec.jobs().is_empty());
    }

    /// A container with a volume, a folder and three variables; `fail` is the verb that fails.
    /// Answers the engine and whether the container is frozen.
    fn savable(fail: &'static str, leaks: bool) -> (Arc<Mutex<bool>>, Recorder) {
        let frozen = Arc::new(Mutex::new(false));
        let seen = frozen.clone();
        let rec = Recorder::with(EngineState::Ready, move |job| {
            let last = job.args.last().unwrap().as_str();
            let mut frozen = seen.lock().unwrap();
            match (job.args[0].as_str(), job.args.get(1).map(String::as_str)) {
                ("container", _) if job.args[3] == "{{json .}}" => answer(0, &json!({
                    "Image": "base1", "State": {"Status": "running"},
                    "Config": {"Env": ["PATH=/bin", "GPG_KEY=public", "MODE=test", "API_TOKEN=canary-1", "DB=postgres://me:canary-2@db/x", "PLAIN=canary-3"],
                        "Labels": {"ducky.chat": "chat-a", "com.docker.compose.project": "shop", "maintainer": "me"}},
                    "Mounts": [{"Type": "volume", "Name": "ducky-vol-chat-a.shop.db-data", "Destination": "/data"}, {"Type": "bind", "Source": "/x", "Destination": "/site"}],
                }).to_string()),
                ("container", _) => answer(0, if *frozen { "paused" } else { "running" }),
                ("image", Some("exists")) => answer(1, ""),
                ("image", _) if last == "base1" => answer(0, r#"100000000|["PATH=/bin","GPG_KEY=public"]"#),
                ("image", _) if job.args[3] == "{{.Id}}" => answer(0, "new1"),
                ("image", _) => answer(0, &format!(r#"138000000|["PATH=/bin","API_TOKEN={}"]"#, if leaks { "canary-1" } else { "" })),
                ("commit", _) if fail == "commit" => {
                    *frozen = true; // cut short before Podman let it go
                    answer(125, "no space left on device")
                }
                ("unpause", _) => {
                    *frozen = false;
                    answer(0, "")
                }
                _ => answer(0, ""),
            }
        });
        (frozen, rec)
    }

    fn save_mail(rec: &Recorder, changes: Value) -> (Value, Vec<(String, String)>) {
        let mail = target(&shop_rows(), "b1", None).unwrap();
        let noted = Mutex::new(Vec::new());
        let out = save(rec, &mail, "api:fixed", &changes, &["PLAIN".into()], &|image, id| {
            noted.lock().unwrap().push((image.to_string(), id.to_string()));
            Ok(())
        });
        (out, noted.into_inner().unwrap())
    }

    fn commit_of(rec: &Recorder) -> Option<Vec<String>> {
        rec.argvs().into_iter().find(|a| a[0] == "commit")
    }

    #[test]
    fn volumes_are_named_as_left_out() {
        let (_, rec) = savable("", false);
        let (out, noted) = save_mail(&rec, Value::Null);
        let text = out["text"].as_str().unwrap_or_else(|| panic!("{out}"));
        assert!(text.starts_with("Saved as api:fixed, 38 MB more; volume db-data, folder /site are not part of it"), "{text}");
        // In the chat's own name space, and known as its own from then on.
        assert_eq!(noted, [("ducky-chat-a/api:fixed".to_string(), "new1".to_string())]);
        let args = commit_of(&rec).unwrap();
        assert_eq!(args[args.len() - 2..], ["ducky-chat-a-mail", "localhost/ducky-chat-a/api:fixed"]);
        assert!(args.contains(&"--pause=true".to_string()), "no file is half written: {args:?}");
        // What runs from it is no part of the stack; a label of the image's own stays.
        assert!(args.contains(&"--change=LABEL com.docker.compose.project=".to_string()), "{args:?}");
        assert!(!args.iter().any(|a| a.contains("maintainer")));
    }

    #[test]
    fn a_key_like_env_is_not_baked_in() {
        let (_, rec) = savable("", false);
        let (out, _) = save_mail(&rec, Value::Null);
        // By name, by a login in its value, and because the record says it is a secret. Not what the base image has.
        assert_eq!(out["env_left_out"], json!(["API_TOKEN", "DB", "PLAIN"]), "{out}");
        let args = commit_of(&rec).unwrap();
        for name in ["API_TOKEN", "DB", "PLAIN"] {
            assert!(args.contains(&format!("--change=ENV {name}=")), "{name} in {args:?}");
        }
        assert!(!format!("{out}{:?}", rec.argvs()).contains("canary"), "no value is ever said");
        // An engine that kept it anyway: no image is left behind.
        let (_, rec) = savable("", true);
        let (out, noted) = save_mail(&rec, Value::Null);
        assert_eq!(out["ok"], false);
        assert!(noted.is_empty() && rec.argvs().contains(&["rmi", "localhost/ducky-chat-a/api:fixed"].map(String::from).to_vec()), "{out}");
        assert!(!out.to_string().contains("canary"));
    }

    #[test]
    fn a_failed_save_resumes_the_container() {
        let (frozen, rec) = savable("commit", false);
        let (out, noted) = save_mail(&rec, Value::Null);
        assert_eq!(out["ok"], false);
        assert!(out["error"].as_str().unwrap().starts_with("mail was not saved"), "{out}");
        assert!(!*frozen.lock().unwrap(), "it runs on");
        assert!(noted.is_empty());
    }

    #[test]
    fn a_changed_command_is_in_the_image() {
        let (_, rec) = savable("", false);
        let changes = json!({"command": ["npm", "run it"], "entrypoint": [], "workdir": "/app", "user": "1000:1000", "note": "works again"});
        assert_eq!(save_mail(&rec, changes).0["ok"], true);
        let args = commit_of(&rec).unwrap();
        for want in [r#"--change=CMD ["npm","run it"]"#, "--change=ENTRYPOINT []", "--change=WORKDIR /app", "--change=USER 1000:1000", "--message=works again"] {
            assert!(args.iter().any(|a| a == want), "{want} in {args:?}");
        }
        // Nothing else can be changed, and no value starts a second line.
        for bad in [json!({"env": {"A": "b"}}), json!({"workdir": "app"}), json!({"note": "a\nUSER root"}), json!({"user": "a b"})] {
            let (_, rec) = savable("", false);
            assert_eq!(save_mail(&rec, bad.clone()).0["code"], "invalid", "{bad}");
            assert!(rec.jobs().is_empty());
        }
    }

    #[test]
    fn a_check_says_what_stays_out_and_saves_nothing() {
        let (_, rec) = savable("", false);
        let (out, noted) = save_mail(&rec, json!({"check": true}));
        assert_eq!((out["check"].clone(), out["not_in_it"].clone()), (json!(true), json!(["volume db-data", "folder /site"])));
        assert!(out["warning"].as_str().unwrap().contains("key someone typed"));
        assert!(commit_of(&rec).is_none() && noted.is_empty());
    }

    #[test]
    fn only_a_container_of_its_own_can_be_renamed() {
        let rows = shop_rows();
        for (id, from_file) in [("b1", false), ("a1", true), ("stack:chat-a/shop", true)] {
            assert_eq!(target(&rows, id, None).unwrap().from_file, from_file, "{id}");
        }
    }

    #[test]
    fn sizes_are_read_in_megabytes() {
        assert_eq!(megabytes("136.6MB "), Some(136.6));
        assert_eq!(megabytes("1.5GiB"), Some(1500.0));
        assert_eq!(megabytes("--"), None);
    }
}
