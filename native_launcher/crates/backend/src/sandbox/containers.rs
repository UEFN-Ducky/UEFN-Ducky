//! Containers for a chat's sandbox.
//!
//! One-off runs (S7.1): `sandbox_run(command, image=…)` becomes a [`vm::run_image`] request
//! and its answer the usual `output` / `exit_code` reply; `images` / `images_why` go into
//! `sandbox_open` and `sandbox_status`.
//!
//! Saved containers (S7.20): a [`Spec`] kept in [`Saved`] that starts the image as packaged.
//! An empty `command` keeps its ENTRYPOINT and CMD, so a shell-free image runs. A spec passes
//! the same checks as a stack ([`check_compose`] on a one-service model: binds inside the
//! sandbox, loopback ports, `restart: no`, no reserved labels), named data comes from
//! [`Volumes`], environment values and secrets reach Podman through the job's environment
//! (`-e NAME`), never its argv, and caps come from [`limit_flags`] (none on a `Watched`
//! machine). Ports are reserved before create and rechecked before each start. A deliberate
//! stop is recorded and nothing starts the container again by itself; a crash is tried again
//! only when the spec asks for it, at most [`MAX_TRIES`] times (`restart: on-failure:<n>`).
//! Changing a spec keeps the previous container and image until the new one is healthy.
//! Podman itself is only ever reached through the VM engine.

#![allow(clippy::disallowed_methods)] // sync code only: async callers, `tab` among them, wrap it in spawn_blocking

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::run_options::{lasting_host_name, RunOptions};
use super::stack_check::check_compose;
use super::vm::caps::{limit_flags, CapsLevel};
use super::vm::run_image::{self, chat_key, ready_image, Caps, Outcome, Request, Resolver, Rules, RULES};
use super::vm::{Engine, EngineState, JobSpec, OperationKey, OwnerKey};
use super::volumes::{Kind as VolumeKind, Volumes};

/// The memory cap of one image run when the caller names none.
// ponytail: fixed half of the VM's 2 GB; the containers budget (S8.26) replaces it once wired.
pub const DEFAULT_MEMORY_MB: u64 = 1024;
/// Default memory reservation per active background image run when checking the containers budget.
pub const DEFAULT_RUN_RESERVE_MB: u64 = 384;
const MIN_MEMORY_MB: u64 = 64;

/// `images` and `images_why` for `sandbox_open` / `sandbox_status`. Reads state only.
pub fn add_images(out: &mut Value, engine: Option<&dyn Engine>) {
    let (images, why) = run_image::availability(engine);
    out["images"] = json!(images);
    out["images_why"] = json!(why);
}

/// `sandbox_run` with `image`: blocking, call from `spawn_blocking`. `work` is the chat's
/// own sandbox work folder; `caps` is what the budget allows at this machine's caps level.
pub fn run(conv_id: &str, work: &Path, args: &Map<String, Value>, caps: Caps, engine: Option<&dyn Engine>, resolver: &dyn Resolver) -> Value {
    run_named(conv_id, work, args, caps, engine, resolver, None)
}

/// Like [`run`], with an optional pre-chosen container name so `sandbox_stop` can stop it.
pub fn run_named(
    conv_id: &str,
    work: &Path,
    args: &Map<String, Value>,
    caps: Caps,
    engine: Option<&dyn Engine>,
    resolver: &dyn Resolver,
    container: Option<String>,
) -> Value {
    let image = args.get("image").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let command = args.get("command").and_then(Value::as_str).unwrap_or_default().to_string();
    if command.trim().is_empty() {
        return json!({"ok": false, "error": "Pass the command to run in the image."});
    }
    let timeout_s = args.get("timeout_s").and_then(Value::as_f64).unwrap_or(600.0).clamp(5.0, 3600.0);
    let owner = OwnerKey::new(conv_id, conv_id);
    let caps = Caps { memory_mb: caps.memory_mb.max(MIN_MEMORY_MB), ..caps };
    let full = match run_name(&owner, &image, &super::builds::history(conv_id)) {
        Ok(full) => full,
        Err(error) => return json!({"ok": false, "image": image, "error": error}),
    };
    let req = Request { owner: &owner, image: &full, command: &command, work, caps, timeout: Duration::from_secs_f64(timeout_s) };
    let out = match container {
        Some(name) => run_image::run_named(engine, resolver, &req, name),
        None => run_image::run(engine, resolver, &req),
    };
    let ran = out.is_ok();
    with_missing_keys(reply(&image, out), if ran { super::key_gate::for_run(conv_id).notes } else { Vec::new() })
}

/// A run's answer names each key it went without: the program finds no such variable.
fn with_missing_keys(mut reply: Value, notes: Vec<String>) -> Value {
    if !notes.is_empty() {
        reply["note"] = json!(notes.join(" "));
    }
    reply
}

/// The name a one-off run asks the registry for (`vm::names::qualify`): this chat's own
/// built image, given as its tag (`app:current`) or in full (`ducky-<short>/app:current`, what
/// `sandbox_image_build` answers), is its local `localhost/…` image; another chat's is refused;
/// any other name gets its registry. "Own" = a succeeded build of that target in the chat's
/// history. Without this the build's own name went to Docker Hub as a private image.
pub fn run_name(owner: &OwnerKey, image: &str, hist: &super::builds::History) -> Result<String, String> {
    // A succeeded target's `-rollback` (the `previous_image` a rebuild answers) is the chat's too.
    let built = |name: &str| {
        hist.records.iter().any(|r| r.result == "succeeded" && (r.target == name || super::vm::build::rollback_name(&r.target) == name))
    };
    super::vm::names::qualify(owner, image, built)
}

/// The usual sandbox_run answer.
pub fn reply(image: &str, result: Result<Outcome, String>) -> Value {
    match result {
        Err(error) => json!({"ok": false, "image": image, "error": error}),
        Ok(out) => {
            let mut reply = json!({"ok": out.error.is_none(), "image": image, "image_id": out.image_id, "container": out.container,
                "output": out.output, "exit_code": out.exit_code});
            if let Some(error) = out.error {
                if error == run_image::TIMED_OUT {
                    reply["hint"] = json!("It timed out, so its container was removed. A first pull counts against timeout_s: pass a longer one.");
                }
                reply["error"] = json!(error);
            }
            reply
        }
    }
}

// ── saved containers (S7.20) ────────────────────────────────────────────────

/// How long `podman stop` waits after SIGTERM before it sends SIGKILL.
pub const STOP_GRACE_S: u32 = 10;
const JOB_TIMEOUT: Duration = Duration::from_secs(120);
const PULL_TIMEOUT: Duration = super::builds::BASE_PULL_TIMEOUT;
const PIDS: u32 = run_image::PIDS_LIMIT;
const MAX_PORTS: usize = 20;
/// Reads of a new definition's state before it counts as failed.
const SETTLE_TRIES: u32 = 30;

/// A sandbox folder (relative to the sandbox) mounted at `target`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Bind {
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub read_only: bool,
}

/// A named data volume of the chat's project, kept across recreate (S7.15).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Data {
    pub name: String,
    pub target: String,
}

/// `127.0.0.1:<host>` to `<container>`; `host` 0 picks a free port, kept from then on.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Port {
    pub container: u16,
    #[serde(default)]
    pub host: u16,
}

/// A saved container's definition.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Spec {
    pub name: String,
    pub image: String,
    /// The immutable id it runs (filled on create).
    #[serde(default)]
    pub image_id: String,
    /// None keeps the image's ENTRYPOINT and CMD; Some replaces CMD, item by item.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub binds: Vec<Bind>,
    #[serde(default)]
    pub data: Vec<Data>,
    /// Plain values by name.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Environment name to a secret reference; the value is fetched at create, never stored.
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    #[serde(default)]
    pub ports: Vec<Port>,
    pub memory_mb: u64,
    pub cpus: f64,
    /// What a crash does: "" or `no` = nothing, `on-failure` or `on-failure:<1 to 10>` = it is
    /// started again that many times ([`restart_tries`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub restart: String,
    /// The safe options of `docker run` beyond the fields above.
    #[serde(default)]
    pub options: RunOptions,
}

/// The most often a crashed container is started again by itself.
pub const MAX_TRIES: u32 = 10;
/// `on-failure` with no number: never Podman's own "for ever".
const DEFAULT_TRIES: u32 = 5;

/// How many times a crash is tried again under the rule `restart`; 0 = not at all.
pub fn restart_tries(restart: &str) -> Result<u32, String> {
    let restart = restart.trim();
    match restart.strip_prefix("on-failure") {
        _ if matches!(restart, "" | "no") => Ok(0),
        _ if matches!(restart, "always" | "unless-stopped") => Err(format!("'{restart}' is called Start with Ducky here: turn that on for the project. A crash is tried again with on-failure:5.")),
        Some("") => Ok(DEFAULT_TRIES),
        Some(rest) => rest
            .strip_prefix(':')
            .and_then(|n| n.parse().ok())
            .filter(|n| (1..=MAX_TRIES).contains(n))
            .ok_or_else(|| format!("restart: use on-failure:1 to on-failure:{MAX_TRIES}, not {restart}")),
        None => Err(format!("restart: use no or on-failure:<tries>, not {restart}")),
    }
}

/// The row's line: `worker: restarted 2 of 5 times`.
pub fn tries_text(name: &str, used: u64, of: u32) -> String {
    format!("{name}: restarted {used} of {of} times")
}

/// One saved container: its definition, the one before it, and whether a person stopped it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub spec: Spec,
    #[serde(default)]
    pub previous: Option<Spec>,
    pub container: String,
    pub generation: u64,
    /// A deliberate stop: nothing starts it again until someone asks.
    #[serde(default)]
    pub stopped: bool,
    /// The name a rename is giving it. Set before the engine is asked and gone once both names
    /// are changed: one still here was cut short ([`repair_renames`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renaming: Option<String>,
    /// The project it was made in: its saved secrets and data volumes are that project's. Empty
    /// in a record from before this was kept.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project: String,
}

/// Saved containers by chat, in one JSON file outside any sandbox (so a clear keeps them).
pub struct Saved {
    path: Option<PathBuf>,
    rows: Mutex<BTreeMap<String, Record>>,
}

pub fn saved_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-containers.json")
}

fn row_key(chat: &str, name: &str) -> String {
    format!("{chat}\n{name}")
}

impl Saved {
    pub fn in_memory() -> Self {
        Self { path: None, rows: Mutex::default() }
    }

    /// A missing file is empty; a damaged one is refused, never overwritten.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = path.into();
        let rows = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{} is damaged ({e}); fix or move it", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.to_string()),
        };
        Ok(Self { path: Some(path), rows: Mutex::new(rows) })
    }

    pub fn get(&self, chat: &str, name: &str) -> Option<Record> {
        self.rows.lock().unwrap_or_else(|p| p.into_inner()).get(&row_key(chat, name)).cloned()
    }

    pub fn list(&self, chat: &str) -> Vec<Record> {
        let prefix = row_key(chat, "");
        self.rows.lock().unwrap_or_else(|p| p.into_inner()).iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(_, r)| r.clone()).collect()
    }

    /// Every chat with a saved container.
    pub fn chats(&self) -> Vec<String> {
        self.rows.lock().unwrap_or_else(|p| p.into_inner()).keys().filter_map(|key| key.split_once('\n')).map(|(chat, _)| chat.to_string()).collect()
    }

    fn put(&self, chat: &str, record: Record) -> Result<(), String> {
        self.change(|rows| {
            rows.insert(row_key(chat, &record.spec.name), record);
        })
    }

    /// `record` in the place of the one named `from`, in one write.
    fn moved(&self, chat: &str, from: &str, record: Record) -> Result<(), String> {
        self.change(|rows| {
            rows.remove(&row_key(chat, from));
            rows.insert(row_key(chat, &record.spec.name), record);
        })
    }

    fn change(&self, with: impl FnOnce(&mut BTreeMap<String, Record>)) -> Result<(), String> {
        let mut rows = self.rows.lock().unwrap_or_else(|p| p.into_inner());
        with(&mut rows);
        let Some(path) = &self.path else { return Ok(()) };
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&*rows).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }
}

/// Secret references to values (the person's credential store). Values never reach argv,
/// a record, a reply or a log.
pub trait Secrets {
    fn value(&self, owner: &OwnerKey, reference: &str) -> Result<String, String>;
}

/// Loopback ports on this PC.
pub trait Ports {
    fn free(&self, port: u16) -> bool;
    /// A free port, for a suggestion or a `host: 0` mapping.
    fn any(&self) -> Option<u16>;
}

/// The real loopback.
pub struct LocalPorts;

impl Ports for LocalPorts {
    fn free(&self, port: u16) -> bool {
        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
    }
    fn any(&self) -> Option<u16> {
        // ponytail: the port is free now, not held; the start recheck catches a race.
        std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?.local_addr().ok().map(|a| a.port())
    }
}

/// What a saved container's call refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    Refused(String),
    /// `port` is taken on this PC; `suggestion` is free.
    Conflict { port: u16, suggestion: Option<u16> },
}

impl From<String> for Problem {
    fn from(why: String) -> Self {
        Problem::Refused(why)
    }
}

/// Where a saved container is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    Created,
    /// Running; its health check hasn't passed yet.
    Starting,
    Healthy,
    /// Running with no health check.
    Running,
    Unhealthy,
    /// Frozen by a pause: neither running nor stopped, and its memory is still held.
    Paused,
    /// Ended on its own: `signal` when killed by one, `oom` when its memory cap stopped it.
    Exited { code: i64, signal: Option<i64>, oom: bool, error: String },
    /// Stopped by a person (or a deliberate stop call).
    Stopped,
    /// The record is kept, its container is gone.
    Missing,
    /// The VM isn't running: nothing was woken to answer.
    VmStopped { why: String },
}

impl Status {
    fn up(&self) -> bool {
        matches!(self, Status::Starting | Status::Healthy | Status::Running | Status::Unhealthy)
    }
}

/// `podman container inspect --format {{json .State}}` to a [`Status`]; `stopped` is the
/// record's deliberate-stop mark.
pub fn parse_state(json: &str, stopped: bool) -> Status {
    let state: Value = serde_json::from_str(json.trim()).unwrap_or_default();
    let health = state["Health"]["Status"].as_str().or_else(|| state["Healthcheck"]["Status"].as_str()).unwrap_or_default();
    match state["Status"].as_str().unwrap_or_default() {
        "created" | "configured" | "initialized" => Status::Created,
        "paused" => Status::Paused,
        "running" => match health {
            "starting" => Status::Starting,
            "healthy" => Status::Healthy,
            "unhealthy" => Status::Unhealthy,
            _ => Status::Running,
        },
        "exited" | "stopped" | "dead" | "stopping" if stopped => Status::Stopped,
        "exited" | "stopped" | "dead" | "stopping" => {
            let code = state["ExitCode"].as_i64().unwrap_or(0);
            Status::Exited {
                code,
                signal: (129..=192).contains(&code).then(|| code - 128),
                oom: state["OOMKilled"].as_bool().unwrap_or(false),
                error: state["Error"].as_str().unwrap_or_default().to_string(),
            }
        }
        _ => Status::Missing,
    }
}

/// What comes from outside a container's own settings: the project's saved variables for a new
/// one, and what its network rule asks before a start.
#[derive(Clone, Copy)]
pub struct Around {
    /// `env_store::for_container`: chat, project and the folder the project is mounted at.
    pub vars: fn(&str, &str, &str) -> Vec<(String, String)>,
    /// `net_rules::before_start`: chat and container.
    pub before_start: fn(&str, &str) -> Result<(), String>,
}

/// The person's own.
const AROUND: Around = Around { vars: super::env_store::for_container, before_start: super::net_rules::before_start };

/// Everything a saved-container call needs.
pub struct Ctx<'a> {
    pub engine: Option<&'a dyn Engine>,
    pub resolver: &'a dyn Resolver,
    /// The person's rules for this project's containers.
    pub rules: Rules,
    pub around: Around,
    pub ports: &'a dyn Ports,
    pub secrets: &'a dyn Secrets,
    /// The person's own click. Anyone else may keep the secrets a container has, never name one.
    pub person: bool,
    pub volumes: &'a Volumes,
    pub saved: &'a Saved,
    pub level: CapsLevel,
    pub chat: &'a str,
    pub project: &'a str,
    /// The chat's sandbox folder: binds are relative to it and must stay inside.
    pub root: &'a Path,
    pub now: u64,
    /// Between state reads while a new definition starts (0 in tests).
    pub settle_wait: Duration,
}

fn ident_ok(name: &str, max: usize) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && name.len() <= max
}

/// Also `discovery.type`: no shell exports such a name, but programs read it.
fn env_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

fn guest_target_ok(target: &str) -> bool {
    target.starts_with('/') && target != "/" && !target.contains(':') && !target.split('/').any(|part| part == "..")
}

/// The spec's own fields; mounts, ports and names are checked again as a stack.
pub fn validate(spec: &Spec) -> Result<(), String> {
    if !ident_ok(&spec.name, 40) {
        return Err(format!("Not a container name: {} (lowercase letters, digits and -, at most 40)", spec.name));
    }
    run_image::image_ok(&spec.image)?;
    if spec.command.as_ref().is_some_and(Vec::is_empty) {
        return Err("command is an empty list: leave it out to keep the image's own entry point".into());
    }
    if spec.workdir.as_deref().is_some_and(|w| !guest_target_ok(w)) {
        return Err(format!("workdir must be an absolute path in the container: {}", spec.workdir.as_deref().unwrap_or_default()));
    }
    for target in spec.binds.iter().map(|b| &b.target).chain(spec.data.iter().map(|d| &d.target)) {
        if !guest_target_ok(target) {
            return Err(format!("mount target must be an absolute path in the container: {target}"));
        }
    }
    for name in spec.env.keys().chain(spec.secrets.keys()) {
        if !env_name_ok(name) {
            return Err(format!("Not an environment name: {name}"));
        }
        if spec.env.contains_key(name) && spec.secrets.contains_key(name) {
            return Err(format!("{name} is both a value and a secret"));
        }
    }
    restart_tries(&spec.restart)?;
    spec.options.check()?;
    spec.options.check_restart(&spec.restart)?;
    if spec.ports.len() > MAX_PORTS || spec.ports.iter().any(|p| p.container == 0) {
        return Err(format!("ports: at most {MAX_PORTS}, each with a container port"));
    }
    if spec.memory_mb < MIN_MEMORY_MB || spec.cpus.is_nan() || spec.cpus <= 0.0 {
        return Err(format!("memory_mb must be at least {MIN_MEMORY_MB} and cpus above 0"));
    }
    Ok(())
}

/// The spec as a one-service compose model through the stack checks; the checked service.
fn checked(ctx: &Ctx, spec: &Spec) -> Result<Value, String> {
    let mut volumes: Vec<Value> = spec.binds.iter().map(|b| json!({"type": "bind", "source": b.source, "target": b.target, "read_only": b.read_only})).collect();
    volumes.extend(spec.data.iter().map(|d| json!({"type": "volume", "source": d.name, "target": d.target})));
    let ports: Vec<Value> = spec.ports.iter().map(|p| json!({"target": p.container, "published": p.host, "protocol": "tcp"})).collect();
    let declared: Map<String, Value> = spec.data.iter().map(|d| (d.name.clone(), Value::Null)).collect();
    let mut services = Map::new();
    services.insert(spec.name.clone(), json!({"image": spec.image, "restart": "no", "ports": ports, "volumes": volumes}));
    let model = json!({"name": ctx.project, "volumes": declared, "services": services});
    let mut out = check_compose(&model, ctx.root, &[])?;
    Ok(out["services"][&spec.name].take())
}

fn job(ctx: &Ctx, op: &str, args: Vec<String>, env: Vec<(String, String)>, timeout: Duration) -> Result<(i32, String), String> {
    let engine = run_image::ensure_ready(ctx.engine)?;
    let spec = JobSpec { program: "podman".into(), args, cwd: None, env, timeout };
    let out = engine.run(&OperationKey(format!("{op}-{}", crate::api::uuid4())), &OwnerKey::new(ctx.chat, ctx.chat), &spec).map_err(|e| e.to_string())?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.exit_code, text))
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// `127.0.0.1` host ports for every mapping: a fixed one must be free, `0` takes any.
fn reserve(ports: &dyn Ports, wanted: &[Port]) -> Result<Vec<Port>, Problem> {
    wanted
        .iter()
        .map(|p| match p.host {
            0 => ports.any().map(|host| Port { host, ..p.clone() }).ok_or_else(|| Problem::Refused("No free port on this PC.".into())),
            host if ports.free(host) => Ok(p.clone()),
            host => Err(Problem::Conflict { port: host, suggestion: ports.any() }),
        })
        .collect()
}

/// The label with a container's allowed tries, so a listing can say `2 of 5`.
pub const TRIES_LABEL: &str = "ducky.restart";

/// The `podman container create` argv for a checked service. Nothing after the image when
/// there is no command, so ENTRYPOINT and CMD stay the image's own. `extra`: the project's own
/// flags ([`Rules::flags`]), none unless the person allowed some.
#[allow(clippy::too_many_arguments)] // each is one part of the one command line
pub fn create_args(spec: &Spec, service: &Value, volume_names: &BTreeMap<String, String>, container: &str, chat: &str, project: &str, level: CapsLevel, extra: &[String]) -> Vec<String> {
    // A rule that can't be read is no rule (`validate` refused it before).
    let tries = restart_tries(&spec.restart).unwrap_or(0);
    let restart = if tries == 0 { "--restart=no".to_string() } else { format!("--restart=on-failure:{tries}") };
    let mut out = args(&["container", "create", "--name", container, "--pull=never", &restart, "--security-opt", "no-new-privileges"]);
    let of = (tries > 0).then(|| format!("{TRIES_LABEL}={tries}"));
    for label in [format!("ducky.chat={chat}"), format!("ducky.project={project}"), format!("ducky.container={}", spec.name)].into_iter().chain(of) {
        out.extend(["--label".to_string(), label]);
    }
    out.extend(limit_flags(level, spec.memory_mb, spec.cpus, PIDS));
    if let Some(dir) = &spec.workdir {
        out.extend(["-w".to_string(), dir.clone()]);
    }
    for port in &spec.ports {
        out.extend(["-p".to_string(), format!("127.0.0.1:{}:{}/tcp", port.host, port.container)]);
    }
    for volume in service["volumes"].as_array().into_iter().flatten() {
        if let Some(mount) = volume["mount"].as_str() {
            out.extend(["--mount".to_string(), mount.to_string()]);
            continue;
        }
        let (source, target) = (volume["source"].as_str().unwrap_or_default(), volume["target"].as_str().unwrap_or_default());
        let mount = match volume["type"].as_str() {
            Some("bind") if volume["read_only"] == true => format!("{source}:{target}:ro"),
            Some("bind") => format!("{source}:{target}"),
            _ => format!("{}:{target}", volume_names.get(source).map_or(source, String::as_str)),
        };
        out.extend(["-v".to_string(), mount]);
    }
    for name in spec.env.keys().chain(spec.secrets.keys()) {
        out.extend(["-e".to_string(), name.clone()]);
    }
    out.extend(extra.iter().cloned());
    // `<repository>@<digest>`, as a run gives it: a bare `sha256:<manifest digest>` is read as an
    // image id, and Podman answered "image not known" (exit 125) for an image it held.
    out.push(run_image::run_reference(&spec.image, &spec.image_id));
    out.extend(spec.command.iter().flatten().cloned());
    out
}

/// Each folder of `spec` that is synced is mounted from its copy in the VM (`mounts::bind_args`),
/// which the checked `service` then names. Waits for a folder's first copy.
fn use_synced(root: &Path, spec: &Spec, service: &mut Value) {
    for volume in service["volumes"].as_array_mut().into_iter().flatten().filter(|volume| volume["type"] == "bind") {
        let Some(bind) = spec.binds.iter().find(|bind| volume["target"] == bind.target.as_str()) else { continue };
        let [flag, mount] = super::vm::mounts::bind_args(&root.join(&bind.source).to_string_lossy(), &bind.target, bind.read_only);
        if flag == "--mount" {
            volume["mount"] = mount.into();
        }
    }
}

/// The variables a new container gets: its own, then the project's saved ones it doesn't name.
fn all_vars(ctx: &Ctx, project: &str, spec: &Spec) -> BTreeMap<String, String> {
    // The folder the project's work is at inside it, "" without one.
    let work = spec.binds.iter().find(|bind| bind.source.trim_start_matches("./").trim_end_matches('/') == "work").or(spec.binds.first());
    let saved = (ctx.around.vars)(ctx.chat, project, work.map_or("", |bind| bind.target.as_str()));
    let mut all: Map<String, Value> = spec.env.iter().map(|(name, value)| (name.clone(), value.clone().into())).collect();
    // A name with a saved secret stays the secret's.
    super::env_store::add_to(&mut all, saved.into_iter().filter(|(name, _)| !spec.secrets.contains_key(name)).collect());
    all.into_iter().map(|(name, value)| (name, value.as_str().unwrap_or_default().to_string())).collect()
}

/// Checks, resolves the image (offline: a permitted cached id), reserves ports, mounts the
/// named data and creates `container`. Returns the spec as created (image id, host ports).
fn make(ctx: &Ctx, spec: &Spec, container: &str) -> Result<Spec, Problem> {
    validate(spec)?;
    let engine = run_image::ensure_ready(ctx.engine)?;
    let mut service = checked(ctx, spec)?;
    // As a run does: the image check asks the machine's own Podman and wakes nothing, so a
    // create on a sleeping machine was refused, each time it was asked again.
    let _held = engine.hold();
    engine.wake().map_err(|error| error.to_string())?;
    let owner = OwnerKey::new(ctx.chat, ctx.chat);
    // A call that names no project (a row's Stop, a remount) is the chat's own.
    let project = if ctx.project.is_empty() { ctx.chat } else { ctx.project };
    let mut extra = spec.options.flags_within(spec.memory_mb, ctx.level)?;
    if let Some(host) = lasting_host_name(&spec.name).filter(|_| !spec.data.is_empty() && spec.options.hostname.is_empty()) {
        extra.push(format!("--hostname={host}"));
    }
    extra.extend((ctx.rules.flags)(ctx.chat, project)?);
    let resolved = ready_image(ctx.resolver, &ctx.rules, &owner, project, &spec.image, PULL_TIMEOUT)?;
    let made = Spec { image_id: resolved.id, ports: reserve(ctx.ports, &spec.ports)?, ..spec.clone() };
    use_synced(ctx.root, &made, &mut service);
    // The saved ones are read again at each create: never part of the container's own record.
    let with_vars = Spec { env: all_vars(ctx, project, &made), ..made.clone() };
    let mut env: Vec<(String, String)> = with_vars.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    for (name, reference) in &made.secrets {
        // Never in the arguments (`-e NAME` alone), the record or an answer.
        env.push((name.clone(), ctx.secrets.value(&OwnerKey::new(ctx.chat, project), reference)?));
    }
    let mut volume_names = BTreeMap::new();
    if !made.data.is_empty() {
        let decls: Map<String, Value> = made.data.iter().map(|d| (d.name.clone(), Value::Null)).collect();
        ctx.volumes.declare(ctx.chat, ctx.project, VolumeKind::Volume, &Value::Object(decls), ctx.now)?;
        for d in &made.data {
            volume_names.insert(d.name.clone(), ctx.volumes.mount(ctx.chat, ctx.project, &d.name, container, container, ctx.now)?);
        }
    }
    let mut argv = create_args(&with_vars, &service, &volume_names, container, ctx.chat, ctx.project, ctx.level, &extra);
    // Volumes of the chat's stacks attached to this container (`volumes::attach`): every
    // create reads them again, so a replace or a remount keeps them.
    let at = argv.len() - 1 - made.command.as_ref().map_or(0, Vec::len);
    argv.splice(at..at, attach_mounts(ctx.volumes, ctx.chat, &spec.name));
    // The chat's keys, by name alone as a secret's; what the service names itself wins.
    for (name, value) in super::key_gate::for_run(ctx.chat).env {
        if !env.iter().any(|(own, _)| *own == name) {
            argv.splice(at..at, ["-e".to_string(), name.clone()]);
            env.push((name, value));
        }
    }
    let (code, output) = job(ctx, "create", argv, env, JOB_TIMEOUT)?;
    if code != 0 {
        unmount(ctx, &made, container);
        return Err(Problem::Refused(format!("{} was not created: {}", spec.name, output.trim())));
    }
    if let Err(why) = secrets_arrived(ctx, &made, container) {
        let _ = job(ctx, "rm", args(&["rm", "-f", container]), Vec::new(), JOB_TIMEOUT);
        unmount(ctx, &made, container);
        return Err(Problem::Refused(format!("{} was not created: {why}", spec.name)));
    }
    Ok(made)
}

/// Said by the engine for each variable a container has ([`secrets_arrived`]).
const HAS_ENV: &str = "ducky-env:";

/// Every secret of `made` is in `container`. `-e NAME` for a variable Podman's client does not
/// have is no error to Podman: the container is made without it, and the program inside would
/// fail for a reason nobody sees. Asks by name; no value is read back.
fn secrets_arrived(ctx: &Ctx, made: &Spec, container: &str) -> Result<(), String> {
    if made.secrets.is_empty() {
        return Ok(());
    }
    let each: String = made.secrets.keys().map(|name| format!(r#"{{{{if eq (printf "%.{}s" .) "{name}="}}}}{HAS_ENV}{name}{{{{println}}}}{{{{end}}}}"#, name.len() + 1)).collect();
    let format = format!("{{{{range .Config.Env}}}}{each}{{{{end}}}}");
    let (code, said) = job(ctx, "env", args(&["container", "inspect", "--format", &format, container]), Vec::new(), JOB_TIMEOUT)?;
    let there: Vec<&str> = said.lines().filter_map(|line| line.trim().strip_prefix(HAS_ENV)).collect();
    let missing: Vec<&str> = made.secrets.keys().map(String::as_str).filter(|name| code != 0 || !there.contains(name)).collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!("the saved value of {} did not reach it. This Ducky can't hand it to the Linux VM on this PC.", missing.join(", ")))
}

/// `-v <engine>:<path>[:ro]` for each volume attached to the saved container `name`.
pub fn attach_mounts(volumes: &Volumes, chat: &str, name: &str) -> Vec<String> {
    let target = format!("container:{name}");
    let mut out = Vec::new();
    for (_, engine, how) in volumes.attachments(chat).into_iter().filter(|(t, _, _)| *t == target) {
        let ro = if how.mode == super::volumes::Mode::Ro { ":ro" } else { "" };
        out.extend(["-v".to_string(), format!("{engine}:{}{ro}", how.path)]);
    }
    out
}

fn unmount(ctx: &Ctx, spec: &Spec, container: &str) {
    for d in &spec.data {
        if let Ok(v) = ctx.volumes.access(ctx.chat, ctx.project, &d.name) {
            let _ = ctx.volumes.unmount(&v.engine, container);
        }
    }
}

fn container_for(chat: &str, name: &str, generation: u64) -> String {
    format!("ducky-{}-{name}-{generation}", chat_key(chat))
}

fn record(ctx: &Ctx, name: &str) -> Result<Record, Problem> {
    known(ctx, name).ok_or_else(|| Problem::Refused(format!("No saved container '{name}' in this chat.")))
}

/// The chat's container `name` (the name it was given, or its container's): its saved record, or
/// one an agent's `sandbox_container_create` made (`ducky-<chat>-<name>`, no record of its own),
/// as the engine last listed it. Without it the tab's Stop and Restart and a volume attach
/// refused every such container.
pub fn known(ctx: &Ctx, name: &str) -> Option<Record> {
    if let Some(rec) = ctx.saved.list(ctx.chat).into_iter().find(|rec| rec.container == name && service_name(ctx.chat, name) != Some(&rec.spec.name)) {
        return Some(rec);
    }
    let name = service_name(ctx.chat, name).unwrap_or(name);
    let container = service_container(&OwnerKey::new(ctx.chat, ctx.project), name);
    let listed = listed_image(ctx.chat, &container);
    known_from(ctx.saved.get(ctx.chat, name), name, container, listed)
}

/// [`known`] from its parts. A record of that same container keeps its settings and takes the
/// image listed now: an agent's rebuild moves it to another image without telling the record.
fn known_from(saved: Option<Record>, name: &str, container: String, listed: Option<String>) -> Option<Record> {
    match (saved, listed) {
        (Some(mut rec), Some(image)) if rec.container == container && rec.spec.image != image => {
            rec.spec = Spec { image, image_id: String::new(), ..rec.spec };
            Some(rec)
        }
        (Some(rec), _) => Some(rec),
        (None, Some(image)) => {
            let spec = Spec { name: name.into(), image, memory_mb: DEFAULT_MEMORY_MB, cpus: 1.0, ..Spec::default() };
            Some(Record { spec, previous: None, container, generation: 1, stopped: false, renaming: None, project: String::new() })
        }
        (None, None) => None,
    }
}

/// The image `chat`'s `container` runs, from the shared inventory's rows (saved ones too).
fn listed_image(chat: &str, container: &str) -> Option<String> {
    // An image run is one-shot, never a container to keep. A unit test reads its own records,
    // never this install's inventory.
    if cfg!(test) || run_image::is_run_name(container) {
        return None;
    }
    let row = super::inventory::shared()?.snapshot("service")?.rows.into_iter().find(|r| r.owner_chat == chat && r.name == container)?;
    let detail: Value = serde_json::from_str(&row.detail).ok()?;
    detail["image"].as_str().filter(|image| !image.is_empty()).map(String::from)
}

/// The service a container name of `chat` stands for (`ducky-<chat>-web` is `web`).
pub fn service_name<'a>(chat: &str, container: &'a str) -> Option<&'a str> {
    container.strip_prefix(&service_container(&OwnerKey::new(chat, ""), "")).filter(|name| !name.is_empty())
}

/// The container's state, read once. A VM that isn't running is never woken to answer.
fn inspect(ctx: &Ctx, rec: &Record) -> Status {
    match ctx.engine.map(|e| e.state()) {
        Some(EngineState::Ready | EngineState::Starting) => {}
        _ => {
            let (_, why) = run_image::availability(ctx.engine);
            return Status::VmStopped { why: if why.is_empty() { "The sandbox VM is asleep; it starts with the next start.".into() } else { why } };
        }
    }
    match job(ctx, "inspect", args(&["container", "inspect", "--format", "{{json .State}}", &rec.container]), Vec::new(), JOB_TIMEOUT) {
        Ok((0, text)) => {
            let status = parse_state(&text, rec.stopped);
            note_end(ctx.chat, rec, &text, &status);
            status
        }
        _ => Status::Missing,
    }
}

/// How often `rec`'s container was started again after a crash, and how often it may be; None
/// without such a rule, or when the engine can't be asked (nothing is woken).
fn tries_of(ctx: &Ctx, rec: &Record) -> Option<(u64, u32)> {
    let of = restart_tries(&rec.spec.restart).ok().filter(|n| *n > 0)?;
    if !matches!(ctx.engine.map(|e| e.state()), Some(EngineState::Ready | EngineState::Starting)) {
        return None;
    }
    match job(ctx, "tries", args(&["container", "inspect", "--format", "{{.RestartCount}}", &rec.container]), Vec::new(), JOB_TIMEOUT) {
        Ok((0, text)) => Some((text.trim().parse().ok()?, of)),
        _ => None,
    }
}

/// [`tries_of`] for the chat's container `name`.
#[cfg(test)]
pub fn tries(ctx: &Ctx, name: &str) -> Option<(u64, u32)> {
    tries_of(ctx, &known(ctx, name)?)
}

/// A container that failed by itself leaves one row on its chat's timeline, so Diagnose can
/// say why (`oom` is the engine's own word). One per end: its time is the row's span, so
/// asking again adds none. A stop someone asked for and a clean exit leave none.
fn note_end(chat: &str, rec: &Record, state: &str, status: &Status) {
    use super::events::{reason_in, store, Draft, Kind};
    let Status::Exited { code, oom, error, .. } = status else { return };
    if *code == 0 && !oom {
        return;
    }
    let state: Value = serde_json::from_str(state.trim()).unwrap_or_default();
    let draft = Draft {
        service: rec.spec.name.clone(),
        kind: Kind::Exit,
        generation: rec.generation,
        action: "exited".into(),
        span: Some(format!("exit:{}:{}", rec.container, state["FinishedAt"].as_str().unwrap_or_default())),
        reason: reason_in(error),
        exit_code: Some(*code),
        oom_confirmed: *oom,
        detail: if error.is_empty() { Value::Null } else { json!({"message": format!("exited with code {code}: {error}")}) },
        ..Draft::default()
    };
    store().append(chat, chat, draft);
}

/// Save a new container and create it (not started). The same spec again converges.
pub fn create(ctx: &Ctx, spec: &Spec) -> Result<Status, Problem> {
    if let Some(rec) = ctx.saved.get(ctx.chat, &spec.name) {
        if same(&rec.spec, spec) {
            return Ok(inspect(ctx, &rec));
        }
        return Err(Problem::Refused(format!("'{}' already exists with other settings: preview and replace it.", spec.name)));
    }
    may_name(ctx, &BTreeMap::new(), &spec.secrets)?;
    let container = container_for(ctx.chat, &spec.name, 1);
    let made = make(ctx, spec, &container)?;
    ctx.saved.put(ctx.chat, Record { spec: made, previous: None, container, generation: 1, stopped: false, renaming: None, project: ctx.project.into() })?;
    Ok(Status::Created)
}

/// A secret a container does not have yet (`had`) is named by the person alone: with a name an
/// agent could read every value the person ever saved for the project.
fn may_name(ctx: &Ctx, had: &BTreeMap<String, String>, wanted: &BTreeMap<String, String>) -> Result<(), String> {
    match wanted.iter().find(|(name, reference)| had.get(*name) != Some(*reference)) {
        Some((name, _)) if !ctx.person => Err(format!("{name} is to get a saved secret, and only the person can name one; nothing was changed. Ask the person to add it in the run form.")),
        _ => Ok(()),
    }
}

// ── rename ──────────────────────────────────────────────────────────────────

/// One rename at a time, and no repair of one that is still going on.
static RENAMING: Mutex<()> = Mutex::new(());

/// The engine's name for `rec`'s container under the plain name `to`, in the form it has now.
fn container_named(chat: &str, rec: &Record, to: &str) -> String {
    let lone = |name: &str| service_container(&OwnerKey::new(chat, ""), name);
    if rec.container == lone(&rec.spec.name) { lone(to) } else { container_for(chat, to, rec.generation) }
}

/// A free plain name like `to`: `mail-2`, `mail-3`...
fn free_name(ctx: &Ctx, to: &str) -> Option<String> {
    let front = &to[..to.len().min(36)];
    (2..100).map(|n| format!("{front}-{n}")).find(|name| known(ctx, name).is_none())
}

/// What a rename refused: the reason and, for a taken name, a free one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotRenamed {
    pub why: String,
    pub suggestion: Option<String>,
}

impl From<String> for NotRenamed {
    fn from(why: String) -> Self {
        Self { why, suggestion: None }
    }
}

/// Gives the chat's container `name` the plain name `to`, in its record and in the engine
/// together. The container itself stays: its caps, ports and mounts are untouched. The intent
/// is saved first, so a stop of Ducky between the two is finished or taken back by
/// [`repair_renames`]. Answers the record as it is now.
pub fn rename(ctx: &Ctx, name: &str, to: &str) -> Result<Record, NotRenamed> {
    if !ident_ok(to, 40) {
        return Err(format!("Not a container name: {to} (lowercase letters, digits and -, at most 40)").into());
    }
    let _one = RENAMING.lock().unwrap_or_else(|p| p.into_inner());
    let rec = known(ctx, name).ok_or_else(|| format!("No saved container '{name}' in this chat."))?;
    if rec.spec.name == to {
        return Ok(rec);
    }
    if known(ctx, to).is_some() {
        return Err(NotRenamed { why: format!("This chat already has a container named {to}."), suggestion: free_name(ctx, to) });
    }
    run_image::ensure_ready(ctx.engine)?;
    let target = container_named(ctx.chat, &rec, to);
    ctx.saved.put(ctx.chat, Record { renaming: Some(to.into()), ..rec.clone() })?;
    let asked = job(ctx, "rename", args(&["rename", &rec.container, &target]), Vec::new(), JOB_TIMEOUT);
    // No answer (a time limit, a lost line) says nothing about what the engine did: the mark
    // stays and the next call looks.
    let (code, output) = asked.map_err(|why| format!("{name} may not be renamed yet: {why}. Ducky checks it at the next start."))?;
    if code != 0 {
        ctx.saved.put(ctx.chat, Record { renaming: None, ..rec })?;
        return Err(format!("{name} was not renamed: {}", output.trim()).into());
    }
    Ok(renamed(ctx, rec, to, target)?)
}

/// The engine has the new name: the record and the volume index follow.
fn renamed(ctx: &Ctx, rec: Record, to: &str, container: String) -> Result<Record, String> {
    let (from, was) = (rec.spec.name.clone(), rec.container.clone());
    for (target, engine, how) in ctx.volumes.attachments(ctx.chat) {
        if target == format!("container:{from}") {
            ctx.volumes.restore_attach(&engine, &format!("container:{to}"), Some(how))?;
            ctx.volumes.restore_attach(&engine, &target, None)?;
        }
    }
    for v in ctx.volumes.list(ctx.chat).into_iter().filter(|v| v.mounts.contains(&was)) {
        ctx.volumes.mount(ctx.chat, &v.key.project, &v.key.name, &container, &container, ctx.now)?;
        ctx.volumes.unmount(&v.engine, &was)?;
    }
    let done = Record { spec: Spec { name: to.into(), ..rec.spec }, container, renaming: None, ..rec };
    // Last: until this is saved the mark stays, and a repair does all of it again.
    ctx.saved.moved(ctx.chat, &from, done.clone())?;
    Ok(done)
}

/// Finishes or takes back a rename that a stop of Ducky cut short: the engine has the new name
/// (the record follows) or it does not (nothing changed). A sleeping VM is not woken for it.
fn repair_renames(ctx: &Ctx) {
    if !ctx.saved.list(ctx.chat).iter().any(|rec| rec.renaming.is_some()) || !matches!(ctx.engine.map(|e| e.state()), Some(EngineState::Ready)) {
        return;
    }
    let Ok(_one) = RENAMING.try_lock() else { return };
    for rec in ctx.saved.list(ctx.chat) {
        let Some(to) = rec.renaming.clone() else { continue };
        let target = container_named(ctx.chat, &rec, &to);
        let done = match job(ctx, "exists", args(&["container", "exists", &target]), Vec::new(), JOB_TIMEOUT) {
            Ok((0, _)) => renamed(ctx, rec, &to, target).map(|_| ()),
            Ok((1, _)) => ctx.saved.put(ctx.chat, Record { renaming: None, ..rec }),
            // Podman could not say: asked again next time.
            _ => Ok(()),
        };
        if let Err(why) = done {
            tracing::warn!("a rename cut short is not repaired yet: {why}");
        }
    }
}

/// The plain name of `chat`'s container `container` as its record has it now: its
/// `ducky.container` label keeps the name it was made with.
pub fn plain_name(chat: &str, container: &str) -> Option<String> {
    live_saved().ok()?.list(chat).into_iter().find(|rec| rec.container == container).map(|rec| rec.spec.name)
}

// ── containers from before the home network was closed ────────────────────

/// Rootless Podman's own networks, which a container had when it named none. The rules that
/// close the PC's and the home network cover bridges only, and a container keeps the network it
/// was made with.
const OPEN_NETWORKS: [&str; 2] = ["pasta", "slirp4netns"];

/// Whether `container` is on one of [`OPEN_NETWORKS`]. An error is not a no: ask before a start,
/// and don't start on one.
pub fn on_open_network(engine: &dyn Engine, chat: &str, container: &str) -> Result<bool, String> {
    let spec = JobSpec { program: "podman".into(), args: args(&["container", "inspect", "--format", "{{.HostConfig.NetworkMode}}", container]), cwd: None, env: Vec::new(), timeout: JOB_TIMEOUT };
    let out = engine.run(&OperationKey(format!("network-{}", crate::api::uuid4())), &OwnerKey::new(chat, chat), &spec).map_err(|e| e.to_string())?;
    if out.exit_code != 0 {
        return Err(format!("{container}'s network could not be read, so it was not started: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    // `slirp4netns:port_handler=…` carries its options.
    let mode = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(OPEN_NETWORKS.contains(&mode.split(':').next().unwrap_or_default()))
}

/// What the engine writes into every container, or what is gone at each start anyway.
const NOBODYS: [&str; 11] = ["/run", "/var/run", "/tmp", "/var/tmp", "/dev", "/proc", "/sys", "/etc/hosts", "/etc/hostname", "/etc/resolv.conf", "/etc/mtab"];

/// The files in a `podman diff --format json` answer that live in the container alone: no
/// folder that only leads to one, nothing of [`NOBODYS`], none of the places in `mounted`.
fn own_files(diff: &str, mounted: &[String]) -> Result<Vec<String>, String> {
    let diff: Value = serde_json::from_str(diff.trim()).map_err(|e| format!("its files could not be read: {e}"))?;
    let paths: Vec<&str> = ["added", "changed", "deleted"].iter().flat_map(|key| diff[*key].as_array().into_iter().flatten()).filter_map(Value::as_str).collect();
    let folders: std::collections::HashSet<&str> = paths.iter().flat_map(|&path| path.match_indices('/').map(move |(at, _)| &path[..at])).collect();
    let under = |path: &str, place: &str| path == place || path.strip_prefix(place).is_some_and(|rest| rest.starts_with('/'));
    let places = || NOBODYS.iter().copied().chain(mounted.iter().map(String::as_str));
    Ok(paths.iter().filter(|path| !folders.contains(**path) && !places().any(|place| under(path, place))).map(|path| path.to_string()).collect())
}

/// The start of a stopped container on an open network: made again on the closed one, through a
/// settings change's own swap, with its volumes. Files written into the container itself would
/// be lost with it, so one that has any is refused and left as it is.
fn off_the_open_network(ctx: &Ctx, rec: Record) -> Result<Status, Problem> {
    let name = rec.spec.name.clone();
    let refused = |why: String| Problem::Refused(format!("{name} was made before Ducky closed the home network to containers, so it was not started: {why} Rebuild it once: apply a change in its settings."));
    let mut mounted: Vec<String> = rec.spec.binds.iter().map(|b| b.target.clone()).chain(rec.spec.data.iter().map(|d| d.target.clone())).collect();
    mounted.extend(ctx.volumes.attachments(ctx.chat).into_iter().filter(|(target, _, _)| *target == format!("container:{name}")).map(|(_, _, how)| how.path));
    let own = match job(ctx, "diff", args(&["diff", "--format", "json", &rec.container]), Vec::new(), JOB_TIMEOUT) {
        Ok((0, text)) => own_files(&text, &mounted),
        Ok((_, why)) | Err(why) => Err(format!("its files could not be read: {}", why.trim())),
    };
    match own {
        Ok(own) if own.is_empty() => {}
        Ok(own) => {
            let some = own.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            return Err(refused(format!("a new one would not have the files written into it ({} in all: {some}). Copy them out or save it as an image.", own.len())));
        }
        Err(why) => return Err(refused(format!("{}.", why.trim_end_matches('.')))),
    }
    let (project, spec) = (project_of(ctx, &rec), rec.spec.clone());
    recreate(&Ctx { project: &project, ..*ctx }, rec, &spec)
}

/// The start of such a container, by the tab or an agent ([`start`] under its own chat). Blocking.
pub fn start_live(chat: &str, name: &str) -> Value {
    in_its_chat(chat, name, start)
}

/// The same for a restart, which also takes a running one off the open network.
pub fn restart_live(chat: &str, name: &str) -> Value {
    in_its_chat(chat, name, restart)
}

/// The engine's name of the chat's container `name` now: one made again counts up.
pub fn container_now(chat: &str, name: &str) -> String {
    let plain = service_name(chat, name).unwrap_or(name);
    live_saved().ok().and_then(|saved| saved.get(chat, plain)).map_or_else(|| name.to_string(), |rec| rec.container)
}

fn in_its_chat(chat: &str, name: &str, work: fn(&Ctx, &str) -> Result<Status, Problem>) -> Value {
    let root = match super::paths::sandbox_dir(chat, false) {
        Ok(root) => root,
        Err(why) => return super::panel::refusal("not_found", why, None),
    };
    with_live(chat, "", &root, |ctx| saved_reply(name, work(ctx, name))).unwrap_or_else(|why| super::panel::refusal("disconnected", why, None))
}

/// Start it with its saved settings. Already up: nothing changes.
pub fn start(ctx: &Ctx, name: &str) -> Result<Status, Problem> {
    let mut rec = record(ctx, name)?;
    run_image::ensure_ready(ctx.engine)?;
    let now = inspect(ctx, &rec);
    if now.up() {
        return Ok(now);
    }
    if now == Status::Paused {
        let (code, output) = job(ctx, "unpause", args(&["unpause", &rec.container]), Vec::new(), JOB_TIMEOUT)?;
        if code != 0 {
            return Err(Problem::Refused(format!("{name} did not resume: {}", output.trim())));
        }
        return Ok(inspect(ctx, &rec));
    }
    if now == Status::Missing {
        return Err(Problem::Refused(format!("{name}'s container is gone; its settings are kept: replace it to create it again.")));
    }
    if ctx.engine.map_or(Ok(false), |engine| on_open_network(engine, ctx.chat, &rec.container))? {
        return off_the_open_network(ctx, rec);
    }
    // Its project's network rule: the gate is up, and the container is not from before the rule.
    (ctx.around.before_start)(ctx.chat, &rec.container)?;
    // Rechecked at bind time: the port may have been taken since create.
    for port in &rec.spec.ports {
        if !ctx.ports.free(port.host) {
            return Err(Problem::Conflict { port: port.host, suggestion: ctx.ports.any() });
        }
    }
    let (code, output) = job(ctx, "start", args(&["start", &rec.container]), Vec::new(), JOB_TIMEOUT)?;
    if code != 0 {
        if output.contains("address already in use") {
            let port = rec.spec.ports.iter().map(|p| p.host).find(|p| output.contains(&format!(":{p}"))).unwrap_or(0);
            return Err(Problem::Conflict { port, suggestion: ctx.ports.any() });
        }
        return Err(Problem::Refused(format!("{name} did not start: {}", output.trim())));
    }
    rec.stopped = false;
    ctx.saved.put(ctx.chat, rec.clone())?;
    Ok(inspect(ctx, &rec))
}

/// `podman stop` for `rec`'s container with the wait its options name (else [`STOP_GRACE_S`]),
/// and the job's own limit, which is never shorter than that wait.
fn stop_args(rec: &Record) -> (Vec<String>, Duration) {
    let grace = rec.spec.options.stop_timeout.unwrap_or(STOP_GRACE_S);
    (args(&["stop", "--time", &grace.to_string(), &rec.container]), JOB_TIMEOUT + Duration::from_secs(grace.into()))
}

/// SIGTERM, then SIGKILL after [`STOP_GRACE_S`]. Recorded, so nothing restarts it silently.
pub fn stop(ctx: &Ctx, name: &str) -> Result<Status, Problem> {
    let mut rec = record(ctx, name)?;
    rec.stopped = true;
    ctx.saved.put(ctx.chat, rec.clone())?;
    // A VM that isn't running runs no container: nothing to wake.
    if !matches!(ctx.engine.map(|e| e.state()), Some(EngineState::Ready | EngineState::Starting)) {
        return Ok(Status::Stopped);
    }
    let (argv, limit) = stop_args(&rec);
    let halt = || job(ctx, "stop", argv.clone(), Vec::new(), limit);
    let (mut code, mut output) = halt()?;
    // Podman stops no paused container ("is in state paused"): it is let go first.
    if code != 0 && output.contains("paused") {
        job(ctx, "unpause", args(&["unpause", &rec.container]), Vec::new(), JOB_TIMEOUT)?;
        (code, output) = halt()?;
    }
    if code != 0 && !output.contains("no such container") {
        return Err(Problem::Refused(format!("{name} did not stop: {}", output.trim())));
    }
    Ok(inspect(ctx, &rec))
}

/// `container` was ended on purpose by something other than [`stop`] (a kill): nothing starts
/// it again by itself. A container Ducky keeps no record of is left as it is.
pub fn note_stop(ctx: &Ctx, container: &str) -> Result<(), String> {
    match known(ctx, container) {
        Some(rec) if !rec.stopped => ctx.saved.put(ctx.chat, Record { stopped: true, ..rec }),
        _ => Ok(()),
    }
}

/// Stop and start again: the same container, so every setting stays.
pub fn restart(ctx: &Ctx, name: &str) -> Result<Status, Problem> {
    stop(ctx, name)?;
    start(ctx, name)
}

pub fn status(ctx: &Ctx, name: &str) -> Result<Status, Problem> {
    Ok(inspect(ctx, &record(ctx, name)?))
}

/// The definition fields a person sets (not what create filled in).
fn same(a: &Spec, b: &Spec) -> bool {
    let plain = |s: &Spec| Spec { image_id: String::new(), ports: s.ports.iter().map(|p| Port { host: 0, ..p.clone() }).collect(), ..s.clone() };
    let fixed = |s: &Spec| s.ports.iter().map(|p| p.host).filter(|h| *h != 0).collect::<Vec<_>>();
    plain(a) == plain(b) && (fixed(b).is_empty() || fixed(a) == fixed(b))
}

fn mounts(spec: &Spec) -> Vec<String> {
    let mut out: Vec<String> = spec.binds.iter().map(|b| format!("{} -> {}{}", b.source, b.target, if b.read_only { " (read-only)" } else { "" })).collect();
    out.extend(spec.data.iter().map(|d| format!("data {} -> {}", d.name, d.target)));
    out
}

/// What replacing `old` with `new` does, shown before it happens.
pub fn preview(old: &Spec, new: &Spec) -> Value {
    let (before, after) = (mounts(old), mounts(new));
    json!({
        "replace": !same(old, new),
        "image": {"from": old.image, "to": new.image},
        "mounts_added": after.iter().filter(|m| !before.contains(m)).collect::<Vec<_>>(),
        "mounts_removed": before.iter().filter(|m| !after.contains(m)).collect::<Vec<_>>(),
        "ports": {"from": old.ports, "to": new.ports},
        "restart": {"from": old.restart, "to": new.restart},
        "options": {"from": old.options, "to": new.options},
        "keeps": "The current container and image stay until the new one is healthy.",
    })
}

/// Replace the definition: the old container stops (it is kept), the new one starts, and
/// only when it is running or healthy is the old one removed. Otherwise the new one goes and
/// the old one is started again if it ran.
pub fn replace(ctx: &Ctx, new: &Spec) -> Result<Status, Problem> {
    let rec = record(ctx, &new.name)?;
    if same(&rec.spec, new) {
        // The same settings on an open network are not the same container.
        let awake = ctx.engine.filter(|engine| matches!(engine.state(), EngineState::Ready));
        if !awake.map_or(Ok(false), |engine| on_open_network(engine, ctx.chat, &rec.container)).unwrap_or(false) {
            return Ok(inspect(ctx, &rec));
        }
    }
    may_name(ctx, &rec.spec.secrets, &new.secrets)?;
    recreate(ctx, rec, new)
}

/// The same definition in a new container, so its mounts match the volume index now (an
/// attach or a detach): [`replace`]'s safe swap, the old container kept until the new one runs.
pub fn remount(ctx: &Ctx, name: &str) -> Result<Status, Problem> {
    let rec = record(ctx, name)?;
    let spec = rec.spec.clone();
    recreate(ctx, rec, &spec)
}

fn recreate(ctx: &Ctx, rec: Record, new: &Spec) -> Result<Status, Problem> {
    // In the project it was made in, whoever asks: a row's call names none.
    let project = if rec.project.is_empty() { ctx.project.to_string() } else { rec.project.clone() };
    let ctx = &Ctx { project: &project, ..*ctx };
    validate(new)?;
    run_image::ensure_ready(ctx.engine)?;
    let before = inspect(ctx, &rec);
    if before == Status::Paused {
        return Err(Problem::Refused(format!("{} is paused: resume it first. Nothing was changed.", rec.spec.name)));
    }
    let was_up = before.up();
    if was_up {
        // `--rm`: this stop would delete the one container a failure falls back to.
        if rec.spec.options.remove_after {
            return Err(Problem::Refused(format!("{} is removed when it ends, so it can't be kept while a new one is tried. Nothing was changed: stop it and run it again with the new settings.", rec.spec.name)));
        }
        let (argv, limit) = stop_args(&rec);
        job(ctx, "stop", argv, Vec::new(), limit)?;
    }
    let back = |why: Problem| -> Problem {
        if was_up {
            let _ = job(ctx, "start", args(&["start", &rec.container]), Vec::new(), JOB_TIMEOUT);
        }
        why
    };
    let container = container_for(ctx.chat, &new.name, rec.generation + 1);
    let made = make(ctx, new, &container).map_err(back)?;
    let started = job(ctx, "start", args(&["start", &container]), Vec::new(), JOB_TIMEOUT);
    let probe = Record { spec: made.clone(), previous: None, container: container.clone(), generation: rec.generation + 1, stopped: false, renaming: None, project: project.clone() };
    let mut now = inspect(ctx, &probe);
    for _ in 0..SETTLE_TRIES {
        if !matches!(now, Status::Starting | Status::Created) {
            break;
        }
        std::thread::sleep(ctx.settle_wait);
        now = inspect(ctx, &probe);
    }
    // Up, but only because its restart rule already picked it up after a crash.
    if tries_of(ctx, &probe).is_some_and(|(used, _)| used > 0) {
        now = Status::Exited { code: 1, signal: None, oom: false, error: "it crashed right after its start".into() };
    }
    if !matches!(started, Ok((0, _))) || !matches!(now, Status::Healthy | Status::Running) {
        // A shell or an opened port may have joined it meanwhile: they end with it, and Podman
        // removes no container others are joined to.
        let _ = job(ctx, "stop", args(&["stop", "--time", "0", &container]), Vec::new(), JOB_TIMEOUT);
        let _ = job(ctx, "rm", args(&["rm", "-f", &container]), Vec::new(), JOB_TIMEOUT);
        unmount(ctx, &made, &container);
        return Err(back(Problem::Refused(format!(
            "The new definition of {} did not come up ({}); the previous one is kept.",
            new.name,
            serde_json::to_value(&now).ok().and_then(|v| v["state"].as_str().map(String::from)).unwrap_or_default()
        ))));
    }
    let _ = job(ctx, "rm", args(&["rm", "-f", &rec.container]), Vec::new(), JOB_TIMEOUT);
    unmount(ctx, &rec.spec, &rec.container);
    ctx.saved.put(ctx.chat, Record { spec: made, previous: Some(rec.spec), container, generation: rec.generation + 1, stopped: false, renaming: None, project: project.clone() })?;
    Ok(now)
}

// ── change the settings afterwards ──────────────────────────────────────────

/// A definition as the run form's fields (its `ContainerSpec`). Secrets are names only.
fn page_of(spec: &Spec) -> Value {
    json!({
        "name": spec.name, "image": spec.image, "args": spec.command,
        "ports": spec.ports.iter().map(|p| json!({"host_ip": "127.0.0.1", "host_port": p.host, "guest_port": p.container})).collect::<Vec<_>>(),
        "volumes": spec.data.iter().map(|d| json!({"name": d.name, "guest": d.target})).collect::<Vec<_>>(),
        "env": spec.env, "secrets": spec.secrets, "workdir": spec.workdir.clone().unwrap_or_default(), "restart": spec.restart, "options": spec.options,
        "limits": {"memory_mb": spec.memory_mb, "cpus": spec.cpus},
    })
}

/// `old` with the fields `page` names, in the shape of [`page_of`]. What it doesn't name stays,
/// folders and secrets among it; a field that can't be changed here is refused by name.
fn edited(old: &Spec, page: &Map<String, Value>) -> Result<Spec, String> {
    let mut new = old.clone();
    for (key, value) in page {
        let wrong = || format!("{key}: not in the form the run form sends it");
        let text = || value.as_str().map(|s| s.trim().to_string()).ok_or_else(wrong);
        let words = || serde_json::from_value::<BTreeMap<String, String>>(value.clone()).map_err(|_| wrong());
        let list = || value.as_array().ok_or_else(wrong);
        match key.as_str() {
            "image" => new = Spec { image: text()?, image_id: String::new(), ..new },
            "args" => new.command = serde_json::from_value::<Option<Vec<String>>>(value.clone()).map_err(|_| wrong())?.filter(|words| !words.is_empty()),
            "ports" => {
                let port = |p: &Value, key: &str| p[key].as_u64().and_then(|n| u16::try_from(n).ok()).ok_or_else(wrong);
                new.ports = list()?.iter().map(|p| Ok(Port { container: port(p, "guest_port")?, host: port(p, "host_port")? })).collect::<Result<_, String>>()?;
            }
            "volumes" => {
                let word = |v: &Value, key: &str| v[key].as_str().map(String::from).ok_or_else(wrong);
                new.data = list()?.iter().map(|v| Ok(Data { name: word(v, "name")?, target: word(v, "guest")? })).collect::<Result<_, String>>()?;
            }
            "env" => new.env = words()?,
            "secrets" => new.secrets = words()?,
            "workdir" => new.workdir = Some(text()?).filter(|w| !w.is_empty()),
            "restart" => new.restart = text()?,
            "options" => new.options = RunOptions::from_page(value)?,
            "limits" => {
                new.memory_mb = value["memory_mb"].as_u64().ok_or_else(wrong)?;
                new.cpus = value["cpus"].as_f64().ok_or_else(wrong)?;
            }
            other => return Err(format!("{other} can't be changed here.")),
        }
    }
    validate(&new)?;
    Ok(new)
}

/// The project `rec`'s data volumes are declared under: the one it was made in.
fn project_of(ctx: &Ctx, rec: &Record) -> String {
    if !rec.project.is_empty() {
        return rec.project.clone();
    }
    ctx.volumes.list(ctx.chat).into_iter().find(|v| v.mounts.contains(&rec.container)).map_or_else(|| ctx.chat.to_string(), |v| v.key.project)
}

/// `sandbox_container_edit` on the chat's container `name`. No `spec`: its settings now. Else
/// the named fields through [`replace`], so a failure keeps the old container (`old_runs` says
/// whether it is up). `own` reads a new image's name as this chat's own build.
fn edit(ctx: &Ctx, name: &str, spec: &Value, generation: u64, own: &dyn Fn(&str) -> Result<String, String>) -> Value {
    let Some(rec) = known(ctx, name) else {
        return super::panel::refusal("not_found", format!("No saved container '{name}' in this chat."), Some("Refresh the list."));
    };
    let given = match spec {
        Value::Null => return json!({"ok": true, "name": rec.spec.name, "spec": page_of(&rec.spec), "folders": mounts(&Spec { data: Vec::new(), ..rec.spec.clone() }), "generation": rec.generation}),
        Value::Object(given) => given,
        _ => return super::panel::refusal("invalid", "spec: the changed settings by name are needed; nothing was changed.".into(), None),
    };
    if generation != rec.generation {
        let mut out = super::panel::refusal("stale_generation", format!("{} was changed since you opened its settings; nothing was changed.", rec.spec.name), Some("Open them again."));
        out["generation"] = rec.generation.into();
        return out;
    }
    let project = project_of(ctx, &rec);
    let ctx = &Ctx { project: &project, ..*ctx };
    let new = edited(&rec.spec, given).and_then(|new| {
        let image = if new.image == rec.spec.image { new.image.clone() } else { own(&new.image)? };
        Ok(Spec { image, ..new })
    });
    let done = new.map_err(Problem::from).and_then(|new| replace(ctx, &new));
    let failed = done.is_err();
    let mut out = saved_reply(&rec.spec.name, done);
    if failed {
        out["code"] = "invalid".into();
        out["old_runs"] = status(ctx, &rec.spec.name).is_ok_and(|now| now.up()).into();
    }
    out["generation"] = known(ctx, &rec.spec.name).map_or(rec.generation, |rec| rec.generation).into();
    out
}

/// The tab's call: `sandbox_container_edit(row_id, spec, generation)`. Without a `spec` it
/// answers the settings; a change pulls and starts, so it is a job read with `sandbox_job`.
pub async fn tab(_api: std::sync::Arc<crate::api::Api>, name: &'static str, args: Map<String, Value>) -> Value {
    if name != "sandbox_container_edit" {
        return super::panel::unsupported(name);
    }
    let id = args.get("row_id").and_then(Value::as_str).unwrap_or_default().to_string();
    let spec = args.get("spec").cloned().unwrap_or_default();
    let generation = args.get("generation").and_then(Value::as_u64).unwrap_or(0);
    let (reads, key) = (spec.is_null(), format!("tab-edit-{id}-{generation}"));
    let work = move || {
        super::container_life::on_own_container(&id, |ctx, name| {
            edit(ctx, name, &spec, generation, &|image| own_image(&OwnerKey::new(ctx.chat, ctx.chat), image, &super::builds::history(ctx.chat)))
        })
    };
    if !reads {
        return super::tab_job(key, Box::new(work));
    }
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| super::panel::refusal("unknown", error.to_string(), None))
}

// ── the live context and project services ───────────────────────────────────

/// Answered when this PC has no Linux VM: nothing starts.
pub const NO_ENGINE: &str =
    "Ducky's Linux VM isn't set up on this PC, so containers can't start. Set it up in the Sandbox tab (Settings > Sandbox > Linux VM), then try again.";

/// The secrets the run form saved (`<project>.<NAME>`, RunImage.tsx `secretRef`), each for the
/// project it was saved in only. `get` reads one value from this PC's credential store.
pub struct FormSecrets {
    get: fn(&str) -> Result<String, String>,
}

static FORM_SECRETS: FormSecrets = FormSecrets { get: |reference| super::vm::build::secrets::Saved::this_ducky().get(reference).map(|value| value.expose().to_string()) };

/// The project's part of a reference to the variable `name`, as `secretRef` makes it.
fn reference_front(project: &str, name: &str) -> String {
    let mut slug = String::new();
    for c in project.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(62usize.saturating_sub(name.len()).max(1));
    if slug.is_empty() { "run".into() } else { slug }
}

impl Secrets for FormSecrets {
    fn value(&self, owner: &OwnerKey, reference: &str) -> Result<String, String> {
        let (front, name) = reference.split_once('.').unwrap_or_default();
        // With no project open the form says `run`, and the container's project is its chat.
        let own = front == reference_front(&owner.sandbox, name) || (front == "run" && owner.sandbox == owner.chat);
        if name.is_empty() || !own {
            return Err(format!("The secret '{reference}' was not saved for this project, so its containers can't have it. Save it in this project's run form."));
        }
        // The store's own words list the secrets of every project: they stay here.
        (self.get)(reference).map_err(|_| format!("The saved secret '{reference}' can't be read: it was removed, or this PC's credential store is locked. Save it again in the run form."))
    }
}

/// The named-volume index the live context uses.
pub fn volumes_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-volumes.json")
}

/// One instance per process, so two calls never write over each other's file.
fn once<T: Send + Sync>(cell: &'static OnceLock<T>, open: impl FnOnce() -> Result<T, String>) -> Result<&'static T, String> {
    if let Some(it) = cell.get() {
        return Ok(it);
    }
    let opened = open()?;
    Ok(cell.get_or_init(|| opened))
}

fn live_saved() -> Result<&'static Saved, String> {
    static SAVED: OnceLock<Saved> = OnceLock::new();
    once(&SAVED, || Saved::open(saved_path()))
}

pub(crate) fn live_volumes() -> Result<&'static Volumes, String> {
    static VOLUMES: OnceLock<Volumes> = OnceLock::new();
    once(&VOLUMES, || Volumes::open(volumes_path()))
}

/// The names of the data volumes `chat`'s container has, from Ducky's own index.
pub fn volumes_of(chat: &str, container: &str) -> Vec<String> {
    let all = live_volumes().map(|volumes| volumes.list(chat)).unwrap_or_default();
    all.into_iter().filter(|v| v.mounts.iter().any(|mounted| mounted == container)).map(|v| v.key.name).collect()
}

/// Every chat with a container saved on this PC. `Err`: the list can't be read, so nobody can
/// say that a chat has none.
pub fn container_owners() -> Result<Vec<String>, String> {
    Ok(live_saved()?.chats())
}

/// Every chat owning a volume in the live index; none when it can't be opened.
pub fn volume_owners() -> Vec<String> {
    live_volumes().map(Volumes::chats).unwrap_or_default()
}

/// The chat that owns the volume `engine` (its id) in the live index.
pub fn volume_owner(engine: &str) -> Option<String> {
    let vols = live_volumes().ok()?;
    vols.chats().into_iter().find(|chat| vols.list(chat).iter().any(|v| v.engine == engine))
}

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Run `f` with the production context: the engine of `chat`'s machine, the shared registry, this PC's
/// loopback ports and the saved-container and volume files. No VM: `Err(NO_ENGINE)` and
/// nothing starts. `root` is the chat's sandbox folder.
pub fn with_live<R>(chat: &str, project: &str, root: &Path, f: impl FnOnce(&Ctx) -> R) -> Result<R, String> {
    with_engine(super::vm::production_for(chat), chat, project, root, f)
}

fn with_engine<R>(engine: Option<Box<dyn Engine>>, chat: &str, project: &str, root: &Path, f: impl FnOnce(&Ctx) -> R) -> Result<R, String> {
    let Some(engine) = engine else { return Err(NO_ENGINE.into()) };
    let ctx = Ctx {
        engine: Some(engine.as_ref()),
        resolver: super::registry::shared(),
        rules: RULES,
        around: AROUND,
        ports: &LocalPorts,
        secrets: &FORM_SECRETS,
        // No agent's way in carries a secret's name (`an_agent_can_not_name_a_secret`).
        person: true,
        volumes: live_volumes()?,
        saved: live_saved()?,
        // The level the VM decided; `Watched` (no cap flags) while nothing is decided.
        level: super::vm::caps_level(&engine.which()),
        chat,
        project,
        root,
        now: now_s(),
        settle_wait: Duration::from_secs(1),
    };
    repair_renames(&ctx);
    Ok(f(&ctx))
}

/// A project service's container: `ducky-<chat>-<service>`.
pub fn service_container(owner: &OwnerKey, service: &str) -> String {
    format!("ducky-{}-{service}", chat_key(&owner.chat))
}

/// The podman argument lists for a project service made from an image (`create`) or moved to
/// a new image (`rebuild`), the image resolved to its digest first (and pulled by the
/// registry when missing). The default spec: the image's own entry point, no ports, caps from
/// the level. `rebuild` creates the new container before the old one goes, then renames it.
pub fn service_steps(owner: &OwnerKey, project: &str, verb: &str, service: &str, image: &str) -> Result<Vec<Vec<String>>, String> {
    let image = own_image(owner, image, &super::builds::history(&owner.chat))?;
    steps_with(super::registry::shared(), super::vm::caps_level(&super::vm::machine_of(&owner.chat)), owner, project, verb, service, &image)
}

/// The image a service create or rebuild names, as [`run_name`] reads it: this chat's own
/// build (its tag, `ducky-<short>/…` or `localhost/…`) is its local image and never asks a
/// registry; another chat's is refused; any other name stays as asked, for the registry.
/// Without this a rebuild from the project's own `app:r1` went to Docker Hub and came back
/// "private, no access to docker.io" (walls vm-projects-24.04).
fn own_image(owner: &OwnerKey, image: &str, hist: &super::builds::History) -> Result<String, String> {
    let full = run_name(owner, image, hist)?;
    Ok(if full.starts_with("localhost/") { full } else { image.to_string() })
}

/// The container a create or rebuild of `service` makes or replaces. A service of one of this
/// chat's stacks is named by its container (`ducky-<chat hash>-shop-api-1`, what the rows and
/// the preview carry): that container itself, whichever stack it is in (the caller's project
/// is the sandbox, not the stack). Anything else is a lone service of the chat:
/// `ducky-<chat>-<service>`. The rebuild put the chat's prefix in front of a stack container
/// ("no container with name ducky-<chat>-ducky-7d4f8670-shop-api-1", walls vm-projects-24.04).
fn target_container(owner: &OwnerKey, service: &str) -> String {
    if of_a_stack(owner, service) || service_name(&owner.chat, service).is_some() { service.to_string() } else { service_container(owner, service) }
}

/// Whether `service` is a container of one of the chat's stacks.
fn of_a_stack(owner: &OwnerKey, service: &str) -> bool {
    let stacks = super::vm::stacks::project_name(&owner.chat, "");
    service.starts_with(&stacks) && service.len() > stacks.len()
}

fn steps_with(resolver: &dyn Resolver, level: CapsLevel, owner: &OwnerKey, project: &str, verb: &str, service: &str, image: &str) -> Result<Vec<Vec<String>>, String> {
    steps_ruled(resolver, &RULES, level, owner, project, verb, service, image)
}

/// [`steps_with`] with the rules given.
#[allow(clippy::too_many_arguments)] // `steps_with`'s own, plus the rules
fn steps_ruled(resolver: &dyn Resolver, rules: &Rules, level: CapsLevel, owner: &OwnerKey, project: &str, verb: &str, service: &str, image: &str) -> Result<Vec<Vec<String>>, String> {
    if !matches!(verb, "create" | "rebuild") {
        return Err(format!("{verb} is a compose step, not one from an image (create or rebuild)"));
    }
    // The rows name a lone service by its container (`ducky-<chat>-web`): the name is what is
    // left of it. With the chat's id in it no such name ever passed the limit.
    let bare = service_name(&owner.chat, service).unwrap_or(service);
    if !ident_ok(bare, if of_a_stack(owner, service) { 128 } else { 40 }) {
        return Err(format!("Not a service name: {service}"));
    }
    run_image::image_ok(image)?;
    let extra = (rules.flags)(&owner.chat, project)?;
    let resolved = ready_image(resolver, rules, owner, project, image, PULL_TIMEOUT)?;
    let spec = Spec { name: bare.into(), image: image.into(), image_id: resolved.id, memory_mb: DEFAULT_MEMORY_MB, cpus: 1.0, ..Spec::default() };
    let name = target_container(owner, service);
    let create = |container: &str| create_args(&spec, &json!({}), &BTreeMap::new(), container, &owner.chat, project, level, &extra);
    Ok(if verb == "create" {
        vec![create(&name), args(&["start", &name])]
    } else {
        let next = format!("{name}-next");
        let grace = STOP_GRACE_S.to_string();
        vec![
            // A rebuild cancelled before its rename left `-next` behind: gone first, or this create meets the name.
            args(&["rm", "-f", "--ignore", &next]),
            create(&next),
            args(&["stop", "--time", &grace, &name]),
            args(&["rm", "-f", &name]),
            args(&["rename", &next, &name]),
            args(&["start", &name]),
        ]
    })
}

/// What puts `service` back after its rebuild ended early (cancelled or failed at any step), so
/// the last good container runs and no `-next` is left as a second row. Each step may fail and
/// the next still runs: the rename only works once the old container is gone (it was removed:
/// the new one takes its name), the `rm` clears a `-next` the old one outlived, and the start
/// brings up whichever now has the name (a no-op if it runs). The walls vm-projects row left
/// `api-1` stopped and `api-1-next` created after a cancel between the stop and the rename.
pub fn rebuild_undo(owner: &OwnerKey, service: &str) -> Vec<Vec<String>> {
    let name = target_container(owner, service);
    let next = format!("{name}-next");
    vec![args(&["rename", &next, &name]), args(&["rm", "-f", "--ignore", &next]), args(&["start", &name])]
}

/// A saved-container call's answer: `{ok, name, state…}` or `{ok: false, error[, conflict]}`.
pub fn saved_reply(name: &str, result: Result<Status, Problem>) -> Value {
    match result {
        Ok(status) => {
            let mut out = json!({"ok": true, "name": name});
            if let (Value::Object(out), Ok(Value::Object(fields))) = (&mut out, serde_json::to_value(&status)) {
                out.extend(fields);
            }
            out
        }
        Err(Problem::Refused(error)) => json!({"ok": false, "name": name, "error": error}),
        Err(Problem::Conflict { port, suggestion }) => json!({
            "ok": false, "name": name, "error": format!("Port {port} is in use on this PC."),
            "conflict": {"field": "port", "value": port, "suggestion": suggestion},
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::super::vm::run_image::tests::{said, Recorder, Registry, StoreInTheVm, CLOSED, FUSE, NO_RULES, UNSIGNED};
    use super::super::vm::{EngineState, FakeEngine};
    use super::*;
    use std::sync::Arc;

    fn args_of(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    fn caps(memory_mb: u64) -> Caps {
        Caps { level: CapsLevel::Total, memory_mb, cpus: 1.0 }
    }

    #[test]
    fn the_tool_answers_output_and_exit_code() {
        let engine = Recorder::new(EngineState::Ready);
        let out = run("chat-1", Path::new("/s/chat-1/work"), &args_of(json!({"command": "uname -m", "image": "alpine:latest"})), caps(512), Some(&engine), &Registry::public());
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["output"], "x86_64\n");
        assert_eq!(out["exit_code"], 0);
        assert!(engine.argvs()[0].contains(&"--memory=512m".to_string()));
    }

    #[test]
    fn a_chats_built_image_runs_by_the_name_its_build_answered() {
        use crate::sandbox::builds::{History, Record};
        let owner = OwnerKey::new("b2e65e88-aaaa", "b2e65e88-aaaa");
        let built = |target: &str, result: &str| Record { target: target.into(), result: result.into(), ..Record::default() };
        let hist = History { last_id: 3, records: vec![built("ducky-b2e65e88/app:current", "succeeded"), built("ducky-b2e65e88/broken:1", "failed")] };
        // The name `sandbox_image_build` answered, the bare tag and the local name: the chat's own image.
        for asked in ["ducky-b2e65e88/app:current", "app:current", "localhost/ducky-b2e65e88/app:current"] {
            assert_eq!(run_name(&owner, asked, &hist).unwrap(), "localhost/ducky-b2e65e88/app:current", "{asked}");
        }
        // The image a rebuild replaced keeps `-rollback` and runs as the chat's own.
        for asked in ["ducky-b2e65e88/app:current-rollback", "app:current-rollback"] {
            assert_eq!(run_name(&owner, asked, &hist).unwrap(), "localhost/ducky-b2e65e88/app:current-rollback", "{asked}");
        }
        // Another chat's image, or a build that never succeeded: refused, never sent to Docker Hub.
        for refused in ["ducky-0123abcd/app:current", "ducky-b2e65e88/broken:1", "ducky-b2e65e88/never:1"] {
            assert!(run_name(&owner, refused, &hist).unwrap_err().contains("not one of this chat's images"), "{refused}");
        }
        // Public images keep their registry; a tag this chat never built is the public one.
        assert_eq!(run_name(&owner, "alpine:3.20", &hist).unwrap(), "docker.io/library/alpine:3.20");
        assert_eq!(run_name(&owner, "broken:1", &hist).unwrap(), "docker.io/library/broken:1");
        assert!(body_has_run_name());
    }

    fn body_has_run_name() -> bool {
        let source = include_str!("containers.rs");
        let body = &source[source.find("pub fn run_named(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        body.find("run_name(&owner, &image, &super::builds::history(conv_id))").unwrap() < body.find("run_image::run_named(").unwrap()
    }

    #[test]
    fn the_cap_has_a_floor_and_the_timeout_is_clamped() {
        let engine = Recorder::new(EngineState::Ready);
        run("c", Path::new("/w"), &args_of(json!({"command": "ls", "image": "alpine", "timeout_s": 999999})), caps(0), Some(&engine), &Registry::public());
        let jobs = engine.jobs();
        let job = &jobs[0];
        assert!(job.args.contains(&"--memory=64m".to_string()));
        assert!(job.timeout <= Duration::from_secs(3600));
    }

    #[test]
    fn errors_and_timeouts_come_back_as_the_usual_reply() {
        let engine = Recorder::new(EngineState::Ready);
        let bad = run("c", Path::new("/w"), &args_of(json!({"command": "ls", "image": "-it"})), caps(512), Some(&engine), &Registry::public());
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["error"], "Not an image name: -it");
        let empty = run("c", Path::new("/w"), &args_of(json!({"image": "alpine"})), caps(512), Some(&engine), &Registry::public());
        assert_eq!(empty["ok"], false);
        let slow = Recorder::timing_out();
        let out = run("c", Path::new("/w"), &args_of(json!({"command": "sleep 9", "image": "alpine"})), caps(512), Some(&slow), &Registry::public());
        assert_eq!(out["error"], run_image::TIMED_OUT);
        assert!(out["exit_code"].is_null());
        assert_eq!(slow.argvs().last().unwrap()[..2], ["rm", "-f"]);
    }

    #[test]
    fn open_and_status_say_whether_images_run() {
        let mut out = json!({"ok": true});
        add_images(&mut out, None);
        assert_eq!(out["images"], false);
        assert!(!out["images_why"].as_str().unwrap().is_empty());
        let ready = FakeEngine::ready();
        add_images(&mut out, Some(&ready));
        assert_eq!((out["images"].clone(), out["images_why"].clone()), (json!(true), json!("")));
    }

    // ── saved containers ──

    struct FakePorts {
        busy: Mutex<Vec<u16>>,
    }
    impl Ports for FakePorts {
        fn free(&self, port: u16) -> bool {
            !self.busy.lock().unwrap().contains(&port)
        }
        fn any(&self) -> Option<u16> {
            (40000..41000).find(|p| self.free(*p))
        }
    }

    struct Vault;
    impl Secrets for Vault {
        fn value(&self, _owner: &OwnerKey, reference: &str) -> Result<String, String> {
            (reference == "db-pass").then(|| "canary-secret-7731".to_string()).ok_or_else(|| format!("no secret {reference}"))
        }
    }

    /// A Podman stand-in: `inspect` answers the shared state; `fail` makes a verb fail.
    struct Podman {
        state: Arc<Mutex<String>>,
        engine: Recorder,
    }

    /// What Podman says to [`secrets_arrived`] when every variable is there.
    fn env_names(job: &JobSpec) -> Option<String> {
        let format = job.args.get(3).filter(|format| format.contains(HAS_ENV))?;
        Some(format.split(HAS_ENV).skip(1).map(|rest| format!("{HAS_ENV}{}\n", rest.split('{').next().unwrap())).collect())
    }

    fn running(health: &str) -> String {
        json!({"Status": "running", "Running": true, "ExitCode": 0, "Health": {"Status": health}}).to_string()
    }

    fn podman(state: EngineState, fail: &'static str, out: &'static str) -> Podman {
        let shared = Arc::new(Mutex::new(json!({"Status": "created"}).to_string()));
        let seen = shared.clone();
        let engine = Recorder::with(state, move |job| {
            if let Some(names) = env_names(job) {
                return said(0, &names);
            }
            let verb = if job.args[0] == "container" { job.args[1].as_str() } else { job.args[0].as_str() };
            if verb == fail {
                return said(125, out);
            }
            match verb {
                "inspect" => said(0, &seen.lock().unwrap()),
                "start" => {
                    *seen.lock().unwrap() = running("");
                    said(0, "")
                }
                "stop" => {
                    *seen.lock().unwrap() = json!({"Status": "exited", "ExitCode": 143}).to_string();
                    said(0, "")
                }
                _ => said(0, ""),
            }
        });
        Podman { state: shared, engine }
    }

    struct World {
        ports: FakePorts,
        volumes: Volumes,
        saved: Saved,
        registry: Registry,
        root: PathBuf,
    }

    fn world() -> World {
        World {
            ports: FakePorts { busy: Mutex::new(vec![5432]) },
            volumes: Volumes::in_memory(),
            saved: Saved::in_memory(),
            registry: Registry { cached: vec!["nginx:1.27"], ..Registry::public() },
            root: std::env::temp_dir().join("ducky-containers-test").join("chat-1"),
        }
    }

    /// No saved variable and no network rule, whatever this PC's own say.
    const NOTHING: Around = Around { vars: |_, _, _| Vec::new(), before_start: |_, _| Ok(()) };

    fn ctx<'a>(w: &'a World, p: &'a Podman, level: CapsLevel) -> Ctx<'a> {
        Ctx {
            engine: Some(&p.engine), resolver: &w.registry, rules: NO_RULES, around: NOTHING, ports: &w.ports, secrets: &Vault, person: true, volumes: &w.volumes, saved: &w.saved,
            level, chat: "chat-1", project: "shop", root: &w.root, now: 1, settle_wait: Duration::ZERO,
        }
    }

    fn web() -> Spec {
        Spec { name: "web".into(), image: "nginx:1.27".into(), ports: vec![Port { container: 80, host: 8080 }], memory_mb: 256, cpus: 1.0, ..Spec::default() }
    }

    fn creates(p: &Podman) -> Vec<Vec<String>> {
        p.engine.argvs().into_iter().filter(|a| a[..2] == ["container", "create"]).collect()
    }

    #[test]
    fn the_default_entry_point_runs_without_a_shell() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        assert_eq!(create(&ctx(&w, &p, CapsLevel::Total), &web()), Ok(Status::Created));
        let made = creates(&p);
        let argv = &made[0];
        assert_eq!(*argv.last().unwrap(), run_image::run_reference(&web().image, "sha256:10"), "nothing after the image: {argv:?}");
        assert!(argv.last().unwrap().ends_with("@sha256:10"), "repository@digest, never a bare digest: {argv:?}");
        assert!(!argv.iter().any(|a| a == "sh" || a == "--entrypoint"));
        for want in ["127.0.0.1:8080:80/tcp", "--restart=no", "no-new-privileges", "--pull=never", "--memory=256m"] {
            assert!(argv.iter().any(|a| a == want), "{want} in {argv:?}");
        }
        assert!(!argv.iter().any(|a| a == "--privileged" || a.starts_with("--network")));
    }

    #[test]
    fn a_create_on_a_sleeping_machine_wakes_it_before_the_image_check() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let asleep = FakeEngine::sleeping();
        let store = StoreInTheVm(&asleep);
        let c = Ctx { engine: Some(&asleep), resolver: &store, ..ctx(&w, &p, CapsLevel::Total) };
        assert_eq!(create(&c, &web()), Ok(Status::Created));
        assert_eq!(asleep.starts(), 1);
        assert_eq!(w.saved.get("chat-1", "web").unwrap().spec.image_id, "sha256:7");
    }

    #[test]
    fn no_allowance_changes_no_argument() {
        let made = |rules: Rules| {
            let (w, p) = (world(), podman(EngineState::Ready, "", ""));
            create(&Ctx { rules, ..ctx(&w, &p, CapsLevel::Total) }, &web()).unwrap();
            creates(&p).remove(0)
        };
        let (without, with) = (made(NO_RULES), made(FUSE));
        let at = with.iter().position(|a| a == "--device").expect("the allowed device is asked for");
        assert_eq!(with[at + 1], "/dev/fuse");
        assert_eq!(at + 2, with.len() - 1, "right before the image: {with:?}");
        assert_eq!([&with[..at], &with[at + 2..]].concat(), without, "the rest is the same");
        // An agent's create and rebuild ask the same.
        let registry = Registry { cached: vec!["shop/api:dev"], ..Registry::public() };
        let owner = OwnerKey::new("chat-1", "chat-1");
        let steps = |rules: &Rules| steps_ruled(&registry, rules, CapsLevel::Watched, &owner, "shop", "create", "api", "shop/api:dev").unwrap();
        assert!(!steps(&NO_RULES)[0].iter().any(|a| a == "--device"));
        assert!(steps(&FUSE)[0].windows(2).any(|a| a == ["--device", "/dev/fuse"]));
    }

    #[test]
    fn a_projects_saved_variables_reach_a_new_container_and_not_its_record() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let vars = |_: &str, project: &str, at: &str| [("MODE", "saved"), ("TOKEN", "canary-saved"), ("PASS", "not-this"), ("WORKSPACE_DIR", at), ("PROJECT", project)].map(|(k, v)| (k.to_string(), v.to_string())).to_vec();
        let c = Ctx { around: Around { vars, ..NOTHING }, ..ctx(&w, &p, CapsLevel::Total) };
        let spec = Spec {
            env: BTreeMap::from([("MODE".into(), "own".into())]),
            secrets: BTreeMap::from([("PASS".into(), "db-pass".into())]),
            binds: vec![Bind { source: "work".into(), target: "/app".into(), read_only: false }],
            ..web()
        };
        create(&c, &spec).unwrap();
        let job = p.engine.jobs().into_iter().find(|job| job.args[..2] == ["container", "create"]).unwrap();
        let of = |name: &str| job.env.iter().filter(|(k, _)| k == name).map(|(_, v)| v.as_str()).collect::<Vec<_>>();
        assert_eq!((of("MODE"), of("TOKEN"), of("PASS")), (vec!["own"], vec!["canary-saved"], vec!["canary-secret-7731"]));
        assert_eq!((of("WORKSPACE_DIR"), of("PROJECT")), (vec!["/app"], vec!["shop"]));
        assert!(job.args.windows(2).any(|a| a == ["-e", "TOKEN"]) && !job.args.iter().any(|a| a.contains("canary")));
        assert_eq!(w.saved.get("chat-1", "web").unwrap().spec.env, spec.env, "read again at each create");
    }

    #[test]
    fn a_container_from_before_the_network_rule_is_not_started() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = Ctx { around: Around { before_start: |_, container| Err(format!("{container} is from before the rule.")), ..NOTHING }, ..ctx(&w, &p, CapsLevel::Total) };
        create(&c, &web()).unwrap();
        assert_eq!(start(&c, "web"), Err(Problem::Refused("ducky-chat-1-web-1 is from before the rule.".into())));
        assert!(!p.engine.argvs().iter().any(|a| a[0] == "start"));
    }

    #[test]
    fn a_synced_folder_is_mounted_from_its_copy() {
        let service = json!({"volumes": [{"type": "bind", "source": "/sbx/web", "target": "/app", "mount": "type=volume,source=ducky-sync-a1,destination=/app,subpath=src"}, {"type": "bind", "source": "/sbx/x", "target": "/x"}]});
        let made = create_args(&web(), &service, &BTreeMap::new(), "c", "chat-1", "shop", CapsLevel::Watched, &[]);
        assert!(made.windows(2).any(|a| a == ["--mount", "type=volume,source=ducky-sync-a1,destination=/app,subpath=src"]) && !made.iter().any(|a| a.contains("/sbx/web")), "{made:?}");
        assert!(made.windows(2).any(|a| a == ["-v", "/sbx/x:/x"]), "one that isn't synced stays a bind");
        // Nothing here is synced: the service is as it was checked.
        let spec = Spec { binds: vec![Bind { source: "work".into(), target: "/x".into(), read_only: false }], ..web() };
        let mut same = json!({"volumes": [{"type": "bind", "source": "/sbx/x", "target": "/x"}]});
        let before = same.clone();
        use_synced(Path::new("/nowhere"), &spec, &mut same);
        assert_eq!(same, before);
    }

    #[test]
    fn a_variable_may_have_a_dot_in_its_name() {
        for (name, ok) in [("discovery.type", true), ("xpack.security-mode", true), ("_x", true), ("1a", false), (".a", false), ("a b", false), ("a;b", false), ("a=b", false)] {
            assert_eq!(env_name_ok(name), ok, "{name}");
        }
    }

    #[test]
    fn a_refused_signature_starts_nothing() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = Ctx { rules: UNSIGNED, ..ctx(&w, &p, CapsLevel::Total) };
        assert!(matches!(create(&c, &web()), Err(Problem::Refused(why)) if why.contains("not signed")));
        assert!(p.engine.jobs().is_empty());
        assert!(w.saved.get("chat-1", "web").is_none());
        let owner = OwnerKey::new("chat-1", "chat-1");
        assert!(steps_ruled(&w.registry, &UNSIGNED, CapsLevel::Watched, &owner, "shop", "create", "web", "nginx:1.27").unwrap_err().contains("not signed"));
    }

    #[test]
    fn a_blocked_registry_pulls_nothing() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = Ctx { rules: CLOSED, ..ctx(&w, &p, CapsLevel::Total) };
        let far = Spec { image: "ghcr.io/a/b:1".into(), ..web() };
        assert!(matches!(create(&c, &far), Err(Problem::Refused(why)) if why.contains("may not reach ghcr.io")));
        assert_eq!(*w.registry.pulls.lock().unwrap(), 0);
        assert!(p.engine.jobs().is_empty());
        // An image already here needs no registry.
        assert_eq!(create(&c, &web()), Ok(Status::Created));
    }

    #[test]
    fn an_explicit_argv_follows_the_image_item_by_item() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let spec = Spec { command: Some(vec!["nginx".into(), "-g".into(), "daemon off;".into()]), ..web() };
        create(&ctx(&w, &p, CapsLevel::Total), &spec).unwrap();
        let made = creates(&p);
        let argv = &made[0];
        let image = run_image::run_reference(&web().image, "sha256:10");
        assert_eq!(argv[argv.len() - 4..], [image.as_str(), "nginx", "-g", "daemon off;"]);
    }

    #[test]
    fn no_cap_flags_on_a_watched_machine() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        create(&ctx(&w, &p, CapsLevel::Watched), &web()).unwrap();
        let made = creates(&p);
        let argv = &made[0];
        assert!(!argv.iter().any(|a| a.starts_with("--memory") || a.starts_with("--cpus") || a.starts_with("--pids-limit")), "{argv:?}");
    }

    #[test]
    fn a_taken_port_is_a_conflict_with_a_free_suggestion_and_nothing_is_created() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let spec = Spec { ports: vec![Port { container: 5432, host: 5432 }], ..web() };
        let err = create(&ctx(&w, &p, CapsLevel::Total), &spec).unwrap_err();
        assert_eq!(err, Problem::Conflict { port: 5432, suggestion: Some(40000) });
        assert!(creates(&p).is_empty());
        assert!(w.saved.get("chat-1", "web").is_none());
        let reply = saved_reply("web", Err(err));
        assert_eq!(reply["conflict"]["suggestion"], 40000);
        // Taken after create: the start recheck refuses before binding.
        create(&ctx(&w, &p, CapsLevel::Total), &web()).unwrap();
        w.ports.busy.lock().unwrap().push(8080);
        assert_eq!(start(&ctx(&w, &p, CapsLevel::Total), "web"), Err(Problem::Conflict { port: 8080, suggestion: Some(40000) }));
    }

    #[test]
    fn a_failed_start_says_why_and_stays_down() {
        let (w, p) = (world(), podman(EngineState::Ready, "start", "crun: executable file `/docker-entrypoint.sh` not found"));
        create(&ctx(&w, &p, CapsLevel::Total), &web()).unwrap();
        match start(&ctx(&w, &p, CapsLevel::Total), "web") {
            Err(Problem::Refused(why)) => assert!(why.contains("did not start") && why.contains("not found"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(status(&ctx(&w, &p, CapsLevel::Total), "web"), Ok(Status::Created));
    }

    #[test]
    fn a_late_exit_is_seen_with_its_signal_and_oom() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &web()).unwrap();
        assert_eq!(start(&c, "web"), Ok(Status::Running));
        *p.state.lock().unwrap() = json!({"Status": "exited", "ExitCode": 137, "OOMKilled": true}).to_string();
        assert_eq!(status(&c, "web"), Ok(Status::Exited { code: 137, signal: Some(9), oom: true, error: String::new() }));
        *p.state.lock().unwrap() = running("unhealthy");
        assert_eq!(status(&c, "web"), Ok(Status::Unhealthy));
    }

    #[test]
    fn a_container_that_failed_by_itself_leaves_one_row_with_its_reason() {
        use crate::sandbox::events::{store, Reader};
        let chat = "container-ended-chat";
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = Ctx { chat, ..ctx(&w, &p, CapsLevel::Total) };
        create(&c, &web()).unwrap();
        start(&c, "web").unwrap();
        let ends = |at: &str, code: i64, oom: bool| *p.state.lock().unwrap() = json!({"Status": "exited", "ExitCode": code, "OOMKilled": oom, "FinishedAt": at}).to_string();
        let rows = || store().agent_events().into_iter().filter(|e| e.owner_chat == chat && e.kind == "exited").count();
        ends("2026-12-23T03:00:00Z", 137, true);
        status(&c, "web").unwrap();
        status(&c, "web").unwrap();
        assert_eq!(rows(), 1, "asked twice, ended once");
        let d = store().diagnose(Reader::Ui, chat, chat, "web").unwrap();
        assert_eq!((d["reason"].as_str(), d["exit_code"].as_i64()), (Some("out_of_memory"), Some(137)), "{d}");
        ends("2026-12-23T03:05:00Z", 1, false);
        status(&c, "web").unwrap();
        assert_eq!(rows(), 2, "a second end is its own row");
        // A clean exit and a stop someone asked for are no failure to explain.
        ends("2026-12-23T03:06:00Z", 0, false);
        status(&c, "web").unwrap();
        stop(&c, "web").unwrap();
        ends("2026-12-23T03:07:00Z", 137, false);
        status(&c, "web").unwrap();
        assert_eq!(rows(), 2);
    }

    #[test]
    fn a_stopped_vm_is_reported_and_never_woken() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        create(&ctx(&w, &p, CapsLevel::Total), &web()).unwrap();
        let asleep = podman(EngineState::Sleeping, "", "");
        let c = ctx(&w, &asleep, CapsLevel::Total);
        assert!(matches!(status(&c, "web"), Ok(Status::VmStopped { .. })));
        assert_eq!(stop(&c, "web"), Ok(Status::Stopped));
        assert!(asleep.engine.jobs().is_empty(), "nothing ran in a sleeping VM");
        assert!(w.saved.get("chat-1", "web").unwrap().stopped);
        let absent = podman(EngineState::Absent, "", "");
        assert!(matches!(start(&ctx(&w, &absent, CapsLevel::Total), "web"), Err(Problem::Refused(why)) if why.contains("not installed")));
    }

    #[test]
    fn restart_keeps_limits_and_a_deliberate_stop_sticks() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &web()).unwrap();
        start(&c, "web").unwrap();
        assert_eq!(start(&c, "web"), Ok(Status::Running), "a second start converges");
        assert_eq!(stop(&c, "web"), Ok(Status::Stopped));
        assert_eq!(stop(&c, "web"), Ok(Status::Stopped), "a second stop converges");
        assert!(p.engine.argvs().iter().any(|a| a.len() > 3 && a[..3] == ["stop", "--time", "10"]), "graceful stop first");
        assert_eq!(status(&c, "web"), Ok(Status::Stopped), "an exit after a deliberate stop is not a crash");
        assert_eq!(restart(&c, "web"), Ok(Status::Running));
        assert_eq!(creates(&p).len(), 1, "restart reuses the container and its caps");
        assert!(creates(&p)[0].contains(&"--memory=256m".to_string()));
        assert!(!w.saved.get("chat-1", "web").unwrap().stopped);
    }

    #[test]
    fn a_paused_container_is_resumed_by_start_and_let_go_by_stop() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &web()).unwrap();
        start(&c, "web").unwrap();
        // Podman's own rules: a paused container is neither started nor stopped, only unpaused.
        let state = Arc::new(Mutex::new("paused"));
        let seen = state.clone();
        let frozen = Podman { state: p.state.clone(), engine: Recorder::with(EngineState::Ready, move |job| {
            let mut now = seen.lock().unwrap();
            match (job.args[0].as_str(), *now) {
                ("container", _) => said(0, &json!({"Status": *now, "ExitCode": 0}).to_string()),
                ("unpause", "paused") => { *now = "running"; said(0, "") }
                ("stop", "running") => { *now = "exited"; said(0, "") }
                (_, was) => said(125, &format!("Error: can only act on another state: web is in state {was}: container state improper")),
            }
        }) };
        let c = ctx(&w, &frozen, CapsLevel::Total);
        assert_eq!(status(&c, "web"), Ok(Status::Paused));
        assert!(matches!(replace(&c, &Spec { memory_mb: 512, ..web() }), Err(Problem::Refused(why)) if why.contains("resume it first")));
        assert_eq!(start(&c, "web"), Ok(Status::Running));
        *state.lock().unwrap() = "paused";
        assert_eq!(stop(&c, "web"), Ok(Status::Stopped));
    }

    #[test]
    fn a_crash_is_tried_again_up_to_the_limit() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &Spec { restart: "on-failure:5".into(), ..web() }).unwrap();
        let made = creates(&p).remove(0);
        for want in ["--restart=on-failure:5", "ducky.restart=5"] {
            assert!(made.iter().any(|a| a == want), "{want} in {made:?}");
        }
        assert!(!made.iter().any(|a| a == "--restart=no"));
        let counting = Podman { state: p.state.clone(), engine: Recorder::with(EngineState::Ready, |_| said(0, "2\n")) };
        assert_eq!(tries(&ctx(&w, &counting, CapsLevel::Total), "web"), Some((2, 5)));
        assert_eq!(tries_text("worker", 2, 5), "worker: restarted 2 of 5 times");
        // Never for ever, and never more than ten.
        for (rule, tries) in [("", Some(0)), ("no", Some(0)), ("on-failure", Some(5)), ("on-failure:1", Some(1)), ("on-failure:10", Some(10)), ("on-failure:0", None), ("on-failure:11", None), ("on-failure:x", None), ("on-failures", None), ("sometimes", None)] {
            assert_eq!(restart_tries(rule).ok(), tries, "{rule}");
        }
        assert!(restart_tries("always").unwrap_err().contains("Start with Ducky"));
        assert!(create(&c, &Spec { name: "other".into(), restart: "always".into(), ..web() }).is_err());
        // A record from before the rule loads without one.
        let old: Spec = serde_json::from_value(json!({"name": "web", "image": "nginx", "memory_mb": 256, "cpus": 1.0})).unwrap();
        assert_eq!((old.restart.as_str(), old.options), ("", RunOptions::default()));
    }

    #[test]
    fn a_stopped_container_stays_stopped() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &Spec { restart: "on-failure:3".into(), ..web() }).unwrap();
        start(&c, "web").unwrap();
        // Podman's rule skips a container its own `stop` ended: never a signal sent another way.
        assert_eq!(stop(&c, "web"), Ok(Status::Stopped));
        assert!(p.engine.argvs().iter().any(|a| a[0] == "stop"));
        assert!(!p.engine.argvs().iter().any(|a| a[0] == "kill"));
        assert_eq!(status(&c, "web"), Ok(Status::Stopped));
        // A kill the person asked for is remembered the same way.
        start(&c, "web").unwrap();
        note_stop(&c, "ducky-chat-1-web-1").unwrap();
        assert!(w.saved.get("chat-1", "web").unwrap().stopped);
    }

    fn as_is(image: &str) -> Result<String, String> {
        Ok(image.into())
    }

    #[test]
    fn a_change_names_only_its_fields_and_keeps_the_rest() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        let spec = Spec {
            env: BTreeMap::from([("MODE".into(), "test".into())]),
            secrets: BTreeMap::from([("PASS".into(), "db-pass".into())]),
            binds: vec![Bind { source: "work/site".into(), target: "/site".into(), read_only: true }],
            data: vec![Data { name: "pgdata".into(), target: "/data".into() }],
            ..web()
        };
        create(&c, &spec).unwrap();
        start(&c, "web").unwrap();
        // Asked as the tab asks: by the row, with no project named.
        let c = Ctx { project: "", ..c };
        let now = edit(&c, "ducky-chat-1-web-1", &Value::Null, 0, &as_is);
        assert_eq!((now["generation"].clone(), now["spec"]["ports"][0]["host_port"].clone()), (json!(1), json!(8080)), "{now}");
        assert_eq!(now["folders"], json!(["work/site -> /site (read-only)"]));
        assert!(!now.to_string().contains("canary"), "a secret is its name only");
        // What it answers is what it takes: sent back whole it changes nothing.
        let mut same = now["spec"].as_object().cloned().unwrap();
        same.remove("name");
        assert_eq!(edited(&w.saved.get("chat-1", "web").unwrap().spec, &same).unwrap(), Spec { image_id: String::new(), ..w.saved.get("chat-1", "web").unwrap().spec });

        let change = json!({"ports": [{"host_port": 8081, "guest_port": 80}], "env": {"MODE": "test", "LOG_LEVEL": "debug"}});
        let out = edit(&c, "ducky-chat-1-web-1", &change, 1, &as_is);
        assert_eq!((out["ok"].clone(), out["generation"].clone()), (json!(true), json!(2)), "{out}");
        let new = w.saved.get("chat-1", "web").unwrap().spec;
        assert_eq!((new.ports[0].host, new.env["LOG_LEVEL"].as_str()), (8081, "debug"));
        assert_eq!((new.binds, new.data, new.secrets, new.memory_mb), (spec.binds, spec.data, spec.secrets, 256), "what was not named stays");
        let made = creates(&p).pop().unwrap();
        assert!(made.iter().any(|a| a == "ducky-vol-chat-1.shop.pgdata:/data"), "the same volume: {made:?}");
        // A page opened before that change is told so.
        let old = edit(&c, "ducky-chat-1-web-2", &json!({"env": {}}), 1, &as_is);
        assert_eq!((old["code"].clone(), old["generation"].clone()), (json!("stale_generation"), json!(2)));
    }

    #[test]
    fn a_failed_change_keeps_the_old_container() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &web()).unwrap();
        start(&c, "web").unwrap();
        let kept = |out: &Value| {
            assert_eq!((out["ok"].clone(), out["old_runs"].clone(), out["generation"].clone()), (json!(false), json!(true), json!(1)), "{out}");
            let rec = w.saved.get("chat-1", "web").unwrap();
            assert_eq!((rec.container.as_str(), rec.spec.env.len()), ("ducky-chat-1-web-1", 0));
        };
        // A port in use says which one is free.
        let out = edit(&c, "web", &json!({"ports": [{"host_port": 5432, "guest_port": 80}]}), 1, &as_is);
        assert_eq!(out["conflict"]["suggestion"], 40000);
        kept(&out);
        // One that comes up sick is removed again.
        let sick = Podman { state: p.state.clone(), engine: Recorder::with(EngineState::Ready, |job| {
            let new = job.args.last().is_some_and(|a| a.ends_with("-2"));
            said(0, &running(if new { "unhealthy" } else { "" }))
        }) };
        let c = ctx(&w, &sick, CapsLevel::Total);
        let out = edit(&c, "web", &json!({"env": {"A": "b"}}), 1, &as_is);
        assert!(out["error"].as_str().unwrap().contains("previous one is kept"), "{out}");
        kept(&out);
        let ran = sick.engine.argvs();
        assert!(ran.iter().any(|a| a[0] == "rm" && a[2].ends_with("-2")) && !ran.iter().any(|a| a[0] == "rm" && a[2].ends_with("-1")), "{ran:?}");
        assert_eq!(ran.iter().rfind(|a| a[0] == "start").unwrap()[1], "ducky-chat-1-web-1", "started again");
        // What can't be read never reaches the engine.
        for bad in [json!({"privileged": true}), json!({"name": "x"}), json!({"ports": [{"host_port": 70000, "guest_port": 80}]}), json!({"options": {"cap_add": ["ALL"]}}), json!({"restart": "always"})] {
            kept(&edit(&c, "web", &bad, 1, &as_is));
        }
        assert_eq!(creates(&sick).len(), 1);
    }

    #[test]
    fn an_old_record_loads_without_options() {
        // As a Ducky from before the options and the restart rule wrote it.
        let old = json!({"chat-1\nweb": {"spec": {"name": "web", "image": "nginx:1.27", "image_id": "sha256:10", "command": null, "workdir": null, "binds": [], "data": [], "env": {}, "secrets": {}, "ports": [{"container": 80, "host": 8080}], "memory_mb": 256, "cpus": 1.0}, "previous": null, "container": "ducky-chat-1-web-1", "generation": 1, "stopped": false}});
        let path = std::env::temp_dir().join(format!("ducky-containers-old-{}.json", std::process::id()));
        std::fs::write(&path, old.to_string()).unwrap();
        let rec = Saved::open(&path).unwrap().get("chat-1", "web").unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!((&rec.spec.options, rec.spec.restart.as_str(), rec.renaming), (&RunOptions::default(), "", None));
        assert!(same(&rec.spec, &web()), "and is no change to anyone");
    }

    #[test]
    fn duckys_flags_win() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &web()).unwrap();
        let ducky: Vec<String> = creates(&p).remove(0).into_iter().filter(|a| a.starts_with("--")).map(|a| a.split('=').next().unwrap().to_string()).collect();
        let options = RunOptions {
            user: "1000:1000".into(), read_only: true, init: true, hostname: "db".into(), shm_size: 64, memory_reservation: 128,
            stop_timeout: Some(30), cap_drop: vec!["ALL".into()], labels: BTreeMap::from([("team".into(), "web".into())]), ..RunOptions::default()
        };
        let full = Spec { name: "full".into(), ports: Vec::new(), options, ..web() };
        create(&c, &full).unwrap();
        let made = creates(&p).pop().unwrap();
        for want in ["--user=1000:1000", "--read-only=true", "no-new-privileges", "--pull=never", "--memory=256m", "--pids-limit=2048"] {
            assert!(made.iter().any(|a| a == want), "{want} in {made:?}");
        }
        // No option is named like one of Ducky's own, so none can replace it (labels add up).
        for flag in full.options.flags().unwrap() {
            let name = flag.split('=').next().unwrap().to_string();
            assert!(name == "--label" || !ducky.contains(&name), "{flag}");
        }
        // Nor can a label take an owner's place.
        let theirs = RunOptions { labels: BTreeMap::from([("ducky.chat".into(), "chat-2".into())]), ..RunOptions::default() };
        assert!(create(&c, &Spec { name: "x".into(), options: theirs, ..web() }).is_err());
        // Its own stop time counts, and a change of an option is a change.
        stop(&c, "full").unwrap();
        assert!(p.engine.argvs().iter().any(|a| a[..] == ["stop", "--time", "30", "ducky-chat-1-full-1"]));
        let shown = preview(&web(), &Spec { options: RunOptions { read_only: true, ..RunOptions::default() }, ..web() });
        assert_eq!((shown["replace"].clone(), shown["options"]["to"]["read_only"].clone()), (json!(true), json!(true)));
    }

    #[test]
    fn a_container_removed_when_it_ends_is_not_stopped_for_a_change() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        let spec = Spec { options: RunOptions { remove_after: true, ..RunOptions::default() }, ..web() };
        create(&c, &spec).unwrap();
        start(&c, "web").unwrap();
        assert!(matches!(replace(&c, &Spec { memory_mb: 512, ..spec }), Err(Problem::Refused(why)) if why.contains("removed when it ends")));
        assert!(!p.engine.argvs().iter().any(|a| a[0] == "stop"), "it runs on");
    }

    #[test]
    fn the_run_options_stand_before_the_image() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &Spec { options: RunOptions { hostname: "db".into(), ..RunOptions::default() }, ..web() }).unwrap();
        let made = creates(&p).remove(0);
        assert_eq!(made[made.len() - 2], "--hostname=db", "{made:?}");
        // One that keeps data has the same computer name each time it is made; none without.
        let host = |spec: &Spec| {
            create(&c, spec).unwrap();
            creates(&p).pop().unwrap().into_iter().find(|a| a.starts_with("--hostname"))
        };
        let data = vec![Data { name: "home".into(), target: "/home/me".into() }];
        assert_eq!(host(&Spec { name: "desk-1".into(), ports: Vec::new(), data: data.clone(), ..web() }).as_deref(), Some("--hostname=desk-1"));
        let own = RunOptions { hostname: "box".into(), ..RunOptions::default() };
        assert_eq!(host(&Spec { name: "own".into(), ports: Vec::new(), data, options: own, ..web() }).as_deref(), Some("--hostname=box"));
        assert_eq!(host(&Spec { name: "bare".into(), ports: Vec::new(), ..web() }), None);
        // Removed when it ends and started again don't go together.
        let both = Spec { name: "both".into(), restart: "on-failure".into(), options: RunOptions { remove_after: true, ..RunOptions::default() }, ..web() };
        assert!(create(&c, &both).is_err());
    }

    #[test]
    fn the_caps_follow_a_rename() {
        use crate::sandbox::volumes::{Attach, Kind as VolKind, Mode};
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        let spec = Spec { data: vec![Data { name: "db".into(), target: "/data".into() }], ..web() };
        create(&c, &spec).unwrap();
        start(&c, "web").unwrap();
        w.volumes.declare("chat-1", "report", VolKind::Volume, &json!({"pages": null}), 1).unwrap();
        w.volumes.attach("chat-1", "report/pages", "container:web", Attach { mode: Mode::Ro, path: "/pages".into() }, &[], 2).unwrap();
        let rec = rename(&c, "web", "mail-test").unwrap();
        assert_eq!((rec.container.as_str(), rec.spec.memory_mb, rec.generation), ("ducky-chat-1-mail-test-1", 256, 1));
        assert!(p.engine.argvs().contains(&args(&["rename", "ducky-chat-1-web-1", "ducky-chat-1-mail-test-1"])));
        assert!(known(&c, "web").is_none());
        assert_eq!(known(&c, "ducky-chat-1-mail-test-1"), Some(rec));
        // The volumes know it by its new name, and the next container made keeps caps and mounts.
        let db = w.volumes.access("chat-1", "shop", "db").unwrap();
        assert_eq!(db.mounts.into_iter().collect::<Vec<_>>(), ["ducky-chat-1-mail-test-1"]);
        assert!(attach_mounts(&w.volumes, "chat-1", "web").is_empty());
        remount(&c, "mail-test").unwrap();
        let made = creates(&p).pop().unwrap();
        for want in ["ducky-chat-1-mail-test-2", "--memory=256m"] {
            assert!(made.iter().any(|a| a == want), "{want} in {made:?}");
        }
        assert!(made.iter().any(|a| a.ends_with(":/pages:ro")), "{made:?}");
    }

    #[test]
    fn a_taken_name_is_refused_with_a_free_one() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        for (name, host) in [("web", 8080), ("mail", 8081), ("mail-2", 8082)] {
            create(&c, &Spec { name: name.into(), ports: vec![Port { container: 80, host }], ..web() }).unwrap();
        }
        let no = rename(&c, "web", "mail").unwrap_err();
        assert_eq!((no.why.as_str(), no.suggestion.as_deref()), ("This chat already has a container named mail.", Some("mail-3")));
        assert!(rename(&c, "web", "Mail Test").is_err());
        assert_eq!(rename(&c, "web", "web").unwrap().spec.name, "web", "its own name changes nothing");
        assert!(!p.engine.argvs().iter().any(|a| a[0] == "rename"));
    }

    #[test]
    fn a_refused_rename_keeps_the_old_name() {
        let (w, p) = (world(), podman(EngineState::Ready, "rename", "the container name is already in use"));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &web()).unwrap();
        assert!(rename(&c, "web", "mail").unwrap_err().why.contains("already in use"));
        let rec = w.saved.get("chat-1", "web").unwrap();
        assert_eq!((rec.renaming, rec.container.as_str()), (None, "ducky-chat-1-web-1"));
    }

    #[test]
    fn a_half_done_rename_is_repaired() {
        // Ducky stopped after it saved the intent: (the engine already has the new name, what is left).
        for (exists, name, container) in [(0, "mail", "ducky-chat-1-mail-1"), (1, "web", "ducky-chat-1-web-1")] {
            let (w, p) = (world(), podman(EngineState::Ready, "", ""));
            create(&ctx(&w, &p, CapsLevel::Total), &web()).unwrap();
            let half = Record { renaming: Some("mail".into()), ..w.saved.get("chat-1", "web").unwrap() };
            w.saved.put("chat-1", half).unwrap();
            // Asleep: nothing is woken and the mark stays.
            let asleep = podman(EngineState::Sleeping, "", "");
            repair_renames(&ctx(&w, &asleep, CapsLevel::Total));
            assert!(asleep.engine.jobs().is_empty());
            let up = Podman { state: p.state.clone(), engine: Recorder::with(EngineState::Ready, move |_| said(exists, "")) };
            // Another test may be renaming right now, which a repair waits out until next time.
            for _ in 0..200 {
                repair_renames(&ctx(&w, &up, CapsLevel::Total));
                if w.saved.list("chat-1").iter().all(|rec| rec.renaming.is_none()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(up.engine.argvs(), [args(&["container", "exists", "ducky-chat-1-mail-1"])]);
            let rows = w.saved.list("chat-1");
            assert_eq!(rows.len(), 1, "never two records for one container");
            assert_eq!((rows[0].spec.name.as_str(), rows[0].container.as_str(), rows[0].renaming.as_deref()), (name, container, None));
        }
    }

    /// Podman with `web-1` stopped on `network`; a new container is on the bridge. `diff` is what
    /// was written into it.
    fn old_podman(network: &'static str, diff: &'static str) -> Podman {
        let up = Arc::new(Mutex::new(Vec::<String>::new()));
        let state = Arc::new(Mutex::new(String::new()));
        let engine = Recorder::with(EngineState::Ready, move |job| {
            let last = job.args.last().unwrap().clone();
            match job.args[0].as_str() {
                "container" if job.args[1] == "inspect" && job.args[3].contains("NetworkMode") => said(0, if last.ends_with("-1") { network } else { "bridge\n" }),
                "container" if job.args[1] == "inspect" => said(0, &if up.lock().unwrap().contains(&last) { running("") } else { json!({"Status": "exited", "ExitCode": 0}).to_string() }),
                "start" => {
                    up.lock().unwrap().push(last);
                    said(0, "")
                }
                "diff" => said(0, diff),
                _ => said(0, ""),
            }
        });
        Podman { state, engine }
    }

    #[test]
    fn an_old_container_never_starts_on_the_open_network() {
        let spec = Spec { data: vec![Data { name: "pgdata".into(), target: "/data".into() }], ..web() };
        // What an image's own start leaves behind is nobody's loss.
        const NOTHING: &str = r#"{"changed":["/etc","/run"],"added":["/run/web.pid","/etc/mtab","/data"],"deleted":[]}"#;
        const MINE: &str = r#"{"changed":["/srv","/srv/app"],"added":["/srv/app/notes.db","/tmp/x"]}"#;
        let started = |p: &Podman| p.engine.argvs().into_iter().filter(|a| a[0] == "start").map(|a| a[1].clone()).collect::<Vec<_>>();
        for network in ["pasta\n", "slirp4netns:port_handler=slirp4netns\n"] {
            let w = world();
            create(&ctx(&w, &podman(EngineState::Ready, "", ""), CapsLevel::Total), &spec).unwrap();
            // Made again on the closed network, with its volume, though the caller names no project.
            let p = old_podman(network, NOTHING);
            let c = Ctx { project: "", ..ctx(&w, &p, CapsLevel::Total) };
            assert_eq!(start(&c, "web"), Ok(Status::Running));
            assert_eq!(started(&p), ["ducky-chat-1-web-2"], "{network}");
            assert!(creates(&p)[0].iter().any(|a| a == "ducky-vol-chat-1.shop.pgdata:/data"));
            assert!(p.engine.argvs().contains(&args(&["rm", "-f", "ducky-chat-1-web-1"])), "never with its volumes");
            assert_eq!(w.saved.get("chat-1", "web").unwrap().generation, 2);
            // From then on it starts as it is.
            assert!(start(&c, "web").is_ok());
            assert_eq!(creates(&p).len(), 1);

            // One with files of its own is refused and kept, and so is one that can't be read.
            for (diff, says) in [(MINE, "1 in all: /srv/app/notes.db"), ("no json", "could not be read")] {
                let w = world();
                create(&ctx(&w, &podman(EngineState::Ready, "", ""), CapsLevel::Total), &spec).unwrap();
                let p = old_podman(network, diff);
                let c = ctx(&w, &p, CapsLevel::Total);
                assert!(matches!(start(&c, "web"), Err(Problem::Refused(why)) if why.contains(says) && why.contains("Rebuild it once")), "{diff}");
                assert!(started(&p).is_empty() && creates(&p).is_empty());
                assert!(!p.engine.argvs().iter().any(|a| a[0] == "rm"));
                // The rebuild someone then asks for goes through, also with the same settings.
                assert_eq!(replace(&c, &spec), Ok(Status::Running));
                assert_eq!(started(&p), ["ducky-chat-1-web-2"]);
            }
        }
        // On a bridge nothing is made again; a network that can't be read is no permission.
        let (w, p) = (world(), old_podman("bridge\n", MINE));
        create(&ctx(&w, &podman(EngineState::Ready, "", ""), CapsLevel::Total), &spec).unwrap();
        assert_eq!(start(&ctx(&w, &p, CapsLevel::Total), "web"), Ok(Status::Running));
        assert_eq!(started(&p), ["ducky-chat-1-web-1"]);
        let deaf = Recorder::with(EngineState::Ready, |_| said(125, ""));
        assert!(on_open_network(&deaf, "chat-1", "web").is_err());
    }

    const CANARY: &str = "canary-form-5513";

    /// The form's store with one secret of the project `shop`.
    const FORM: FormSecrets = FormSecrets { get: |reference| if reference == "shop.DB_PASSWORD" { Ok(CANARY.into()) } else { Err("There is no build secret. Saved: blog.API_KEY.".into()) } };

    fn with_password(reference: &str) -> Spec {
        Spec { secrets: BTreeMap::from([("DB_PASSWORD".into(), reference.into())]), ..web() }
    }

    #[test]
    fn a_saved_secret_reaches_the_container() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = Ctx { secrets: &FORM, ..ctx(&w, &p, CapsLevel::Total) };
        create(&c, &with_password("shop.DB_PASSWORD")).unwrap();
        start(&c, "web").unwrap();
        let creating = |p: &Podman| p.engine.jobs().into_iter().filter(|j| j.args[..2] == ["container", "create"]).collect::<Vec<_>>();
        assert_eq!(creating(&p)[0].env, [("DB_PASSWORD".to_string(), CANARY.to_string())]);
        assert!(creating(&p)[0].args.windows(2).any(|a| a == ["-e", "DB_PASSWORD"]));
        // A later change names no project and still gets it: the record knows its own.
        let out = edit(&Ctx { project: "", ..c }, "ducky-chat-1-web-1", &json!({"limits": {"memory_mb": 512, "cpus": 1.0}}), 1, &as_is);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(creating(&p)[1].env, creating(&p)[0].env);

        // Podman makes a container without a variable its client never got: that is no success.
        let w = world();
        let deaf = Podman { state: p.state.clone(), engine: Recorder::with(EngineState::Ready, |_| said(0, "")) };
        let why = create(&Ctx { secrets: &FORM, ..ctx(&w, &deaf, CapsLevel::Total) }, &with_password("shop.DB_PASSWORD")).unwrap_err();
        assert!(matches!(&why, Problem::Refused(why) if why.contains("DB_PASSWORD did not reach it")), "{why:?}");
        assert_eq!(deaf.engine.argvs().pop().unwrap(), ["rm", "-f", "ducky-chat-1-web-1"]);
        assert!(w.saved.get("chat-1", "web").is_none());
    }

    #[test]
    fn another_projects_secret_is_refused() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = Ctx { secrets: &FORM, ..ctx(&w, &p, CapsLevel::Total) };
        for (reference, says) in [("blog.API_KEY", "not saved for this project"), ("DB_PASSWORD", "not saved for this project"), ("run.DB_PASSWORD", "not saved for this project"), ("shop.GONE", "was removed")] {
            let Err(Problem::Refused(why)) = create(&c, &with_password(reference)) else { panic!("{reference}") };
            assert!(why.contains(says) && why.contains(&format!("'{reference}'")), "{why}");
            assert!(!why.contains("blog") || reference.starts_with("blog"), "no other project's secret is named: {why}");
        }
        // The right name from another project's container.
        let blog = Ctx { project: "blog", ..c };
        assert!(create(&blog, &with_password("shop.DB_PASSWORD")).is_err());
        assert!(creates(&p).is_empty());
        // As RunImage.tsx `secretRef` writes it.
        for (project, name, front) in [("My Shop (2)", "KEY", "My-Shop-2-"), ("--x", "KEY", "x"), ("", "KEY", "run"), ("äö", "KEY", "run")] {
            assert_eq!(reference_front(project, name), front, "{project}");
        }
        assert_eq!(reference_front(&"p".repeat(80), "DB_PASSWORD").len() + ".DB_PASSWORD".len(), 63, "cut as the form cuts it");
        assert_eq!(reference_front("shop", &"N".repeat(70)), "s");
    }

    #[test]
    fn an_agent_can_not_name_a_secret() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let person = Ctx { secrets: &FORM, ..ctx(&w, &p, CapsLevel::Total) };
        let agent = Ctx { person: false, ..person };
        let refused = |out: Result<Status, Problem>| assert!(matches!(&out, Err(Problem::Refused(why)) if why.contains("Ask the person to add it in the run form")), "{out:?}");
        refused(create(&agent, &with_password("shop.DB_PASSWORD")));
        create(&agent, &web()).unwrap();
        refused(replace(&agent, &with_password("shop.DB_PASSWORD")));
        assert_eq!(creates(&p).len(), 1, "only the one without a secret");
        // What the person gave it stays through an agent's change, under its own name only.
        replace(&person, &with_password("shop.DB_PASSWORD")).unwrap();
        assert!(replace(&agent, &Spec { memory_mb: 512, ..with_password("shop.DB_PASSWORD") }).is_ok());
        let moved = Spec { secrets: BTreeMap::from([("SHOWN".into(), "shop.DB_PASSWORD".into())]), ..web() };
        refused(replace(&agent, &moved));
        // The ways an agent makes a container have no place for one.
        let tools = crate::sandbox::tools::agent_actions::schemas();
        for tool in ["sandbox_project_preview", "sandbox_container_create", "sandbox_service_action"] {
            assert!(tools[tool]["properties"].as_object().unwrap().keys().all(|key| !key.contains("secret") && key != "spec"), "{tool}");
        }
        let source = include_str!("devcontainer.rs");
        let body = &source[source.find("fn spec_of(").unwrap()..];
        assert!(!body[..body.find("\n}\n").unwrap()].contains("secret"), "a Dev Container file names none either");
    }

    #[test]
    fn the_value_is_in_no_record_or_argument() {
        let path = std::env::temp_dir().join(format!("ducky-containers-secret-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (w, p) = (World { saved: Saved::open(&path).unwrap(), ..world() }, podman(EngineState::Ready, "", ""));
        let c = Ctx { secrets: &FORM, ..ctx(&w, &p, CapsLevel::Total) };
        let old = with_password("shop.DB_PASSWORD");
        create(&c, &old).unwrap();
        start(&c, "web").unwrap();
        let changed = edit(&c, "web", &json!({"env": {"MODE": "test"}}), 1, &as_is);
        let failed = edit(&c, "web", &json!({"ports": [{"host_port": 5432, "guest_port": 80}]}), 2, &as_is);
        assert_eq!((changed["ok"].clone(), failed["ok"].clone()), (json!(true), json!(false)));
        let rec = w.saved.get("chat-1", "web").unwrap();
        let shown = [changed, failed, edit(&c, "web", &Value::Null, 0, &as_is), preview(&old, &rec.spec)].map(|v| v.to_string()).join("\n");
        let said = format!("{shown}\n{rec:?}\n{}\n{:?}", std::fs::read_to_string(&path).unwrap(), p.engine.argvs());
        let _ = std::fs::remove_file(&path);
        assert!(!said.contains(CANARY), "{said}");
        // The definition before it has the name, and only the name.
        assert_eq!(rec.previous.unwrap().secrets["DB_PASSWORD"], "shop.DB_PASSWORD");
        assert!(p.engine.jobs().iter().any(|job| job.env.iter().any(|(_, value)| value == CANARY)), "it does travel, beside the arguments");
    }

    #[test]
    fn a_removed_image_offline_keeps_the_running_definition() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &web()).unwrap();
        start(&c, "web").unwrap();
        let offline = World { registry: Registry { offline: true, cached: vec![], ..Registry::public() }, ..world() };
        let c2 = Ctx { resolver: &offline.registry, ..ctx(&w, &p, CapsLevel::Total) };
        let err = replace(&c2, &Spec { image: "nginx:1.28".into(), ..web() }).unwrap_err();
        assert!(matches!(&err, Problem::Refused(why) if why.contains("offline")), "{err:?}");
        let rec = w.saved.get("chat-1", "web").unwrap();
        assert_eq!(rec.spec.image, "nginx:1.27");
        assert_eq!(rec.generation, 1);
        assert_eq!(status(&c, "web"), Ok(Status::Running), "the old container was started again");
    }

    #[test]
    fn a_saved_row_survives_reopen_and_a_failed_replacement() {
        let path = std::env::temp_dir().join(format!("ducky-containers-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let w = World { saved: Saved::open(&path).unwrap(), ..world() };
        let spec = Spec { env: BTreeMap::from([("MODE".into(), "test".into())]), secrets: BTreeMap::from([("PASS".into(), "db-pass".into())]),
            data: vec![Data { name: "pgdata".into(), target: "/var/lib/data".into() }], ..web() };
        let p = podman(EngineState::Ready, "", "");
        create(&ctx(&w, &p, CapsLevel::Total), &spec).unwrap();
        let job = p.engine.jobs().into_iter().find(|j| j.args[1] == "create").unwrap();
        assert!(job.env.contains(&("PASS".into(), "canary-secret-7731".into())));
        assert!(!job.args.iter().any(|a| a.contains("canary")), "a secret never reaches argv");
        assert!(job.args.iter().any(|a| a.starts_with("ducky-vol-chat-1.shop.pgdata:/var/lib/data")));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("canary"), "nor the saved file");

        let reopened = World { saved: Saved::open(&path).unwrap(), ..world() };
        assert_eq!(reopened.saved.get("chat-1", "web").unwrap().spec.env["MODE"], "test");

        // The new definition never gets healthy: removed, the old one kept and preview shown first.
        let sick = podman(EngineState::Ready, "", "");
        *sick.state.lock().unwrap() = running("healthy");
        let c = ctx(&reopened, &sick, CapsLevel::Total);
        let next = Spec { binds: vec![Bind { source: "work/site".into(), target: "/usr/share/nginx/html".into(), read_only: true }], ..spec.clone() };
        let shown = preview(&reopened.saved.get("chat-1", "web").unwrap().spec, &next);
        assert_eq!(shown["replace"], true);
        assert_eq!(shown["mounts_added"][0], "work/site -> /usr/share/nginx/html (read-only)");
        let failing = Podman { engine: Recorder::with(EngineState::Ready, |job| {
            if let Some(names) = env_names(job) {
                return said(0, &names);
            }
            if job.args[0] == "container" && job.args[1] == "inspect" && job.args.last().unwrap().ends_with("-2") {
                return said(0, &running("unhealthy"));
            }
            said(0, &running("healthy"))
        }), state: sick.state.clone() };
        let c = Ctx { engine: Some(&failing.engine), ..c };
        assert!(matches!(replace(&c, &next), Err(Problem::Refused(why)) if why.contains("previous one is kept")));
        let rec = reopened.saved.get("chat-1", "web").unwrap();
        assert_eq!((rec.generation, rec.spec.binds.len()), (1, 0));
        assert!(failing.engine.argvs().iter().any(|a| a[0] == "rm" && a[2].ends_with("-2")), "the failed new container is removed");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_healthy_replacement_keeps_the_previous_definition() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &web()).unwrap();
        start(&c, "web").unwrap();
        let next = Spec { memory_mb: 512, ..web() };
        assert_eq!(replace(&c, &next), Ok(Status::Running));
        let rec = w.saved.get("chat-1", "web").unwrap();
        assert_eq!((rec.generation, rec.spec.memory_mb, rec.previous.unwrap().memory_mb), (2, 512, 256));
        assert!(p.engine.argvs().iter().any(|a| a[0] == "rm" && a[2] == "ducky-chat-1-web-1"));
    }

    #[test]
    fn a_remount_puts_attached_volumes_on_a_new_container_and_a_detach_takes_them_off() {
        use crate::sandbox::volumes::{Attach, Kind as VolKind, Mode};
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &web()).unwrap();
        start(&c, "web").unwrap();
        let engine = w.volumes.declare("chat-1", "report", VolKind::Volume, &json!({"pages": null}), 1).unwrap()["pages"].clone();
        w.volumes.attach("chat-1", "report/pages", "container:web", Attach { mode: Mode::Ro, path: "/mnt/report/pages".into() }, &[], 2).unwrap();
        assert_eq!(remount(&c, "web"), Ok(Status::Running));
        let argv = creates(&p).last().unwrap().clone();
        let at = argv.iter().position(|a| *a == format!("{engine}:/mnt/report/pages:ro")).expect("mounted read-only");
        assert_eq!(argv[at - 1], "-v");
        assert!(at < argv.len() - 1, "before the image: {argv:?}");
        let rec = w.saved.get("chat-1", "web").unwrap();
        assert_eq!((rec.generation, rec.spec.memory_mb), (2, 256), "the same definition, a new container");
        // Stop and start keep the container, so the mount stays; a detach and a remount drop it.
        w.volumes.detach("chat-1", "report/pages", "container:web", 3).unwrap();
        remount(&c, "web").unwrap();
        assert!(!creates(&p).last().unwrap().iter().any(|a| a.starts_with(&engine)));
        assert_eq!(attach_mounts(&w.volumes, "chat-1", "web"), Vec::<String>::new());
    }

    #[test]
    fn a_create_from_an_image_gives_podman_steps_with_the_digest() {
        let registry = Registry { cached: vec!["shop/api:dev"], ..Registry::public() };
        let owner = OwnerKey::new("chat-1", "chat-1");
        let steps = steps_with(&registry, CapsLevel::Total, &owner, "shop", "create", "api", "shop/api:dev").unwrap();
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert_eq!(steps[0][..2], ["container", "create"]);
        // By `repository@digest`: a bare `sha256:<digest>` is an image id to Podman ("image not known", 125).
        assert_eq!(steps[0].last().unwrap(), "docker.io/shop/api@sha256:12", "the digest runs, nothing after it: {:?}", steps[0]);
        for want in ["--pull=never", "--restart=no", "no-new-privileges", "ducky-chat-1-api", "ducky.project=shop", "--memory=1024m"] {
            assert!(steps[0].iter().any(|a| a == want), "{want} in {:?}", steps[0]);
        }
        assert!(!steps[0].iter().any(|a| a == "-p"), "no ports by default");
        assert_eq!(steps[1], ["start", "ducky-chat-1-api"]);
        assert_eq!(*registry.pulls.lock().unwrap(), 0, "a cached image is not pulled");

        let fresh = Registry::public();
        steps_with(&fresh, CapsLevel::Watched, &owner, "shop", "create", "api", "shop/api:dev").unwrap();
        assert_eq!(*fresh.pulls.lock().unwrap(), 1, "a missing image is pulled before --pull=never");
        let offline = Registry { offline: true, ..Registry::public() };
        assert!(steps_with(&offline, CapsLevel::Total, &owner, "shop", "create", "api", "shop/api:dev").unwrap_err().contains("offline"));
        assert!(steps_with(&registry, CapsLevel::Total, &owner, "shop", "up", "api", "shop/api:dev").is_err());
        assert!(steps_with(&registry, CapsLevel::Total, &owner, "shop", "create", "-api", "shop/api:dev").is_err());
        assert!(steps_with(&registry, CapsLevel::Total, &owner, "shop", "create", "api", "--privileged").is_err());
    }

    #[test]
    fn a_rebuild_from_the_chats_own_build_stays_local_and_a_private_remote_is_still_refused() {
        use crate::sandbox::builds::{History, Record};
        let owner = OwnerKey::new("b2e65e88-aaaa", "shop");
        let hist = History { last_id: 1, records: vec![Record { target: "ducky-b2e65e88/app:r1".into(), result: "succeeded".into(), ..Record::default() }] };
        // The project's own tag, in each spelling: its local image, never Docker Hub's.
        for asked in ["app:r1", "ducky-b2e65e88/app:r1", "localhost/ducky-b2e65e88/app:r1"] {
            assert_eq!(own_image(&owner, asked, &hist).unwrap(), "localhost/ducky-b2e65e88/app:r1", "{asked}");
        }
        let local = "localhost/ducky-b2e65e88/app:r1";
        let registry = Registry { cached: vec![local], ..Registry::public() };
        let steps = steps_with(&registry, CapsLevel::Watched, &owner, "shop", "rebuild", "api", &own_image(&owner, "app:r1", &hist).unwrap()).unwrap();
        // steps[0] clears a cancelled rebuild's `-next`; steps[1] is the create.
        assert_eq!(steps[1].last().unwrap(), &format!("sha256:{}", local.len()), "run by its id: {:?}", steps[1]);
        assert_eq!(*registry.pulls.lock().unwrap(), 0, "nothing pulled");
        // Another chat's build is refused before any registry; other names stay as asked.
        assert!(own_image(&owner, "ducky-0123abcd/app:r1", &hist).unwrap_err().contains("not one of this chat's images"));
        assert_eq!(own_image(&owner, "private/api:1", &hist).unwrap(), "private/api:1");
        assert_eq!(own_image(&owner, "shop/api:dev", &hist).unwrap(), "shop/api:dev");
        // A remote private image without a grant is still refused as before.
        let err = steps_with(&Registry::public(), CapsLevel::Watched, &owner, "shop", "rebuild", "api", &own_image(&owner, "private/api:1", &hist).unwrap()).unwrap_err();
        assert!(err.contains("is private") && err.contains("Reconnect"), "{err}");
        let source = include_str!("containers.rs");
        let body = &source[source.find("pub fn service_steps(").unwrap()..];
        assert!(body[..body.find("\n}\n").unwrap()].contains("own_image(owner, image, &super::builds::history(&owner.chat))"));
    }

    #[test]
    fn a_create_names_a_pulled_image_by_repository_and_a_chats_build_by_its_id() {
        let args = |image: &str| create_args(&Spec { image: image.into(), image_id: "sha256:9".into(), ..Spec::default() }, &json!({}), &BTreeMap::new(), "c", "chat-1", "p", CapsLevel::Watched, &[]);
        assert_eq!(args("ghcr.io/nginxinc/nginx-unprivileged@sha256:9").last().unwrap(), "ghcr.io/nginxinc/nginx-unprivileged@sha256:9");
        assert_eq!(args("localhost/ducky-abc/app:current").last().unwrap(), "sha256:9", "never pulled under a repository name");
    }

    #[test]
    fn a_rebuild_of_a_stack_service_replaces_that_container_and_a_lone_one_keeps_its_name() {
        let registry = Registry { cached: vec!["shop/api:v2"], ..Registry::public() };
        // As project_services calls it: the project is the sandbox, the stack is `shop`.
        let owner = OwnerKey::new("chat-1", "box-1");
        let stack_api = format!("{}-api-1", crate::sandbox::vm::stacks::project_name("chat-1", "shop"));
        let steps = steps_with(&registry, CapsLevel::Watched, &owner, "box-1", "rebuild", &stack_api, "shop/api:v2").unwrap();
        assert_eq!(steps[0], ["rm", "-f", "--ignore", &format!("{stack_api}-next")], "a cancelled rebuild's leftover goes first");
        assert!(steps.contains(&vec!["stop".to_string(), "--time".into(), STOP_GRACE_S.to_string(), stack_api.clone()]), "{steps:?}");
        assert!(steps.contains(&vec!["rename".to_string(), format!("{stack_api}-next"), stack_api.clone()]), "{steps:?}");
        assert!(!steps.iter().flatten().any(|a| a.contains("ducky-chat-1-ducky-")), "never the chat's prefix on a stack container: {steps:?}");
        // A lone service keeps `ducky-<chat>-<service>`; another chat's stack container is never reached as is.
        assert_eq!(target_container(&owner, "api"), "ducky-chat-1-api");
        let other = format!("{}-api-1", crate::sandbox::vm::stacks::project_name("chat-2", "shop"));
        assert_eq!(target_container(&owner, &other), format!("ducky-chat-1-{other}"));
        let bare = crate::sandbox::vm::stacks::project_name("chat-1", "");
        assert_eq!(target_container(&owner, &bare), format!("ducky-chat-1-{bare}"), "the bare prefix is no container");
    }

    #[test]
    fn a_lone_service_is_rebuilt_by_the_name_its_row_has() {
        // The rows name it by its container, with the chat's whole id: longer than a service name may be.
        let owner = OwnerKey::new("b2e65e88-ecd9-49b7-9e34-e0d9a5c51312", "box-1");
        let row = service_container(&owner, "web");
        assert!(row.len() > 40);
        let registry = Registry { cached: vec!["shop/api:v2"], ..Registry::public() };
        let by = |name: &str| steps_with(&registry, CapsLevel::Watched, &owner, "box-1", "rebuild", name, "shop/api:v2").unwrap();
        assert_eq!(by(&row), by("web"), "one container, whichever name was given");
        assert_eq!(by(&row).last().unwrap(), &["start".to_string(), row.clone()]);
        assert_eq!(service_name(&owner.chat, &row), Some("web"));
        assert_eq!(service_name("another-chat", &row), None);
        assert!(steps_with(&registry, CapsLevel::Watched, &owner, "box-1", "create", &"x".repeat(41), "shop/api:v2").is_err());
    }

    #[test]
    fn a_container_an_agent_made_is_known_without_a_record() {
        let container = || "ducky-chat-1-web".to_string();
        let made = known_from(None, "web", container(), Some("nginx:1".into())).unwrap();
        assert_eq!((made.spec.name.as_str(), made.spec.image.as_str(), made.container.as_str(), made.spec.memory_mb), ("web", "nginx:1", "ducky-chat-1-web", DEFAULT_MEMORY_MB));
        validate(&made.spec).expect("a definition a remount can create again");
        // Its record (a Stop writes one) keeps its settings and follows an agent's rebuild.
        let stopped = Record { stopped: true, ..made.clone() };
        let moved = known_from(Some(stopped), "web", container(), Some("nginx:2".into())).unwrap();
        assert_eq!((moved.spec.image.as_str(), moved.stopped), ("nginx:2", true));
        // A container the tab made has a name of its own: another one's listing never changes it.
        let tabs = Record { container: "ducky-chat-1-web-1".into(), ..made };
        assert_eq!(known_from(Some(tabs.clone()), "web", container(), Some("nginx:9".into())), Some(tabs));
        assert_eq!(known_from(None, "web", container(), None), None);
        // A record is found by its container's name too (the rows and the baseline name it so).
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        create(&c, &web()).unwrap();
        assert_eq!(known(&c, "ducky-chat-1-web-1").map(|rec| rec.spec.name).as_deref(), Some("web"));
        assert_eq!(known(&c, "web").map(|rec| rec.container).as_deref(), Some("ducky-chat-1-web-1"));
        assert_eq!(known(&c, "nobody"), None);
    }

    #[test]
    fn a_rebuild_ended_early_puts_back_the_container_that_has_the_name() {
        let owner = OwnerKey::new("chat-1", "box-1");
        let stack_api = format!("{}-api-1", crate::sandbox::vm::stacks::project_name("chat-1", "shop"));
        let next = format!("{stack_api}-next");
        let undo = rebuild_undo(&owner, &stack_api);
        assert_eq!(undo, [vec!["rename".to_string(), next.clone(), stack_api.clone()], vec!["rm".into(), "-f".into(), "--ignore".into(), next], vec!["start".into(), stack_api.clone()]]);
        // The same container the rebuild's steps act on, for a stack service and a lone one.
        let steps = steps_with(&Registry { cached: vec!["shop/api:v2"], ..Registry::public() }, CapsLevel::Watched, &owner, "box-1", "rebuild", &stack_api, "shop/api:v2").unwrap();
        assert_eq!(steps.last(), undo.last(), "the rebuild's own last step is the undo's start");
        assert_eq!(rebuild_undo(&owner, "api")[2], ["start", "ducky-chat-1-api"]);
    }

    #[test]
    fn a_rebuild_keeps_the_old_container_until_the_new_one_exists() {
        let registry = Registry { cached: vec!["shop/api:v2"], ..Registry::public() };
        let owner = OwnerKey::new("chat-1", "chat-1");
        let steps = steps_with(&registry, CapsLevel::Watched, &owner, "shop", "rebuild", "api", "shop/api:v2").unwrap();
        // The last of each: the first `rm` clears a cancelled rebuild's `-next`.
        let at = |verb: &str| steps.iter().rposition(|s| s[0] == verb || (s[0] == "container" && s[1] == verb)).unwrap();
        assert!(at("create") < at("stop") && at("stop") < at("rm") && at("rm") < at("rename") && at("rename") < at("start"), "{steps:?}");
        assert!(steps[at("create")].iter().any(|a| a == "ducky-chat-1-api-next"));
        assert_eq!(steps[at("rename")], ["rename", "ducky-chat-1-api-next", "ducky-chat-1-api"]);
        assert!(!steps[at("create")].iter().any(|a| a.starts_with("--memory")), "no cap flags at Watched");
    }

    #[test]
    fn a_decided_caps_level_puts_cap_flags_on_the_create() {
        let registry = Registry { cached: vec!["shop/api:dev"], ..Registry::public() };
        let owner = OwnerKey::new("chat-1", "chat-1");
        let steps = steps_with(&registry, CapsLevel::Each, &owner, "shop", "create", "api", "shop/api:dev").unwrap();
        for want in ["--memory=1024m", "--cpus=1", "--pids-limit=2048"] {
            assert!(steps[0].iter().any(|a| a == want), "{want} in {:?}", steps[0]);
        }
        assert_eq!(steps[0].last().unwrap(), "docker.io/shop/api@sha256:12");
    }

    #[test]
    fn no_engine_starts_nothing() {
        let mut called = false;
        let out = with_engine(None, "chat-1", "shop", Path::new("/s"), |_| called = true);
        assert_eq!(out, Err(NO_ENGINE.to_string()));
        assert!(!called);
    }

    #[test]
    fn bad_specs_and_paths_outside_are_refused_before_the_engine() {
        let (w, p) = (world(), podman(EngineState::Ready, "", ""));
        let c = ctx(&w, &p, CapsLevel::Total);
        for spec in [
            Spec { name: "-x".into(), ..web() },
            Spec { command: Some(vec![]), ..web() },
            Spec { env: BTreeMap::from([("A=B".into(), "x".into())]), ..web() },
            Spec { binds: vec![Bind { source: "../../etc".into(), target: "/etc".into(), read_only: false }], ..web() },
            Spec { workdir: Some("relative".into()), ..web() },
        ] {
            assert!(create(&c, &spec).is_err(), "{spec:?}");
        }
        assert!(creates(&p).is_empty());
    }
}
