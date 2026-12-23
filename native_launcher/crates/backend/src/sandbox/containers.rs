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
//! stop is recorded and nothing starts the container again by itself (`--restart=no`).
//! Changing a spec keeps the previous container and image until the new one is healthy.
//! Podman itself is only ever reached through the VM engine.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::stack_check::check_compose;
use super::vm::caps::{limit_flags, CapsLevel};
use super::vm::run_image::{self, chat_key, unresolved_message, Caps, Outcome, Request, Resolver};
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
    reply(&image, out)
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
const PULL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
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
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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

    fn put(&self, chat: &str, record: Record) -> Result<(), String> {
        let mut rows = self.rows.lock().unwrap_or_else(|p| p.into_inner());
        rows.insert(row_key(chat, &record.spec.name), record);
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
        "running" | "paused" => match health {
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

/// Everything a saved-container call needs.
pub struct Ctx<'a> {
    pub engine: Option<&'a dyn Engine>,
    pub resolver: &'a dyn Resolver,
    pub ports: &'a dyn Ports,
    pub secrets: &'a dyn Secrets,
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

fn env_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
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

/// The `podman container create` argv for a checked service. Nothing after the image when
/// there is no command, so ENTRYPOINT and CMD stay the image's own.
pub fn create_args(spec: &Spec, service: &Value, volume_names: &BTreeMap<String, String>, container: &str, chat: &str, project: &str, level: CapsLevel) -> Vec<String> {
    let mut out = args(&["container", "create", "--name", container, "--pull=never", "--restart=no", "--security-opt", "no-new-privileges"]);
    for label in [format!("ducky.chat={chat}"), format!("ducky.project={project}"), format!("ducky.container={}", spec.name)] {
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
    // `<repository>@<digest>`, as a run gives it: a bare `sha256:<manifest digest>` is read as an
    // image id, and Podman answered "image not known" (exit 125) for an image it held.
    out.push(run_image::run_reference(&spec.image, &spec.image_id));
    out.extend(spec.command.iter().flatten().cloned());
    out
}

/// Checks, resolves the image (offline: a permitted cached id), reserves ports, mounts the
/// named data and creates `container`. Returns the spec as created (image id, host ports).
fn make(ctx: &Ctx, spec: &Spec, container: &str) -> Result<Spec, Problem> {
    validate(spec)?;
    run_image::ensure_ready(ctx.engine)?;
    let service = checked(ctx, spec)?;
    let owner = OwnerKey::new(ctx.chat, ctx.chat);
    let resolved = ctx.resolver.resolve(&owner, &spec.image).map_err(|why| unresolved_message(&spec.image, &why))?;
    if !resolved.cached {
        ctx.resolver.pull(&owner, &spec.image, &resolved, PULL_TIMEOUT).map_err(|why| unresolved_message(&spec.image, &why))?;
    }
    let made = Spec { image_id: resolved.id, ports: reserve(ctx.ports, &spec.ports)?, ..spec.clone() };
    let mut env: Vec<(String, String)> = made.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    for (name, reference) in &made.secrets {
        env.push((name.clone(), ctx.secrets.value(&owner, reference)?));
    }
    let mut volume_names = BTreeMap::new();
    if !made.data.is_empty() {
        let decls: Map<String, Value> = made.data.iter().map(|d| (d.name.clone(), Value::Null)).collect();
        ctx.volumes.declare(ctx.chat, ctx.project, VolumeKind::Volume, &Value::Object(decls), ctx.now)?;
        for d in &made.data {
            volume_names.insert(d.name.clone(), ctx.volumes.mount(ctx.chat, ctx.project, &d.name, container, container, ctx.now)?);
        }
    }
    let mut argv = create_args(&made, &service, &volume_names, container, ctx.chat, ctx.project, ctx.level);
    // Volumes of the chat's stacks attached to this container (`volumes::attach`): every
    // create reads them again, so a replace or a remount keeps them.
    let at = argv.len() - 1 - made.command.as_ref().map_or(0, Vec::len);
    argv.splice(at..at, attach_mounts(ctx.volumes, ctx.chat, &spec.name));
    let (code, output) = job(ctx, "create", argv, env, JOB_TIMEOUT)?;
    if code != 0 {
        unmount(ctx, &made, container);
        return Err(Problem::Refused(format!("{} was not created: {}", spec.name, output.trim())));
    }
    Ok(made)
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
            Some(Record { spec, previous: None, container, generation: 1, stopped: false })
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
    let container = container_for(ctx.chat, &spec.name, 1);
    let made = make(ctx, spec, &container)?;
    ctx.saved.put(ctx.chat, Record { spec: made, previous: None, container, generation: 1, stopped: false })?;
    Ok(Status::Created)
}

/// Start it with its saved settings. Already up: nothing changes.
pub fn start(ctx: &Ctx, name: &str) -> Result<Status, Problem> {
    let mut rec = record(ctx, name)?;
    run_image::ensure_ready(ctx.engine)?;
    let now = inspect(ctx, &rec);
    if now.up() {
        return Ok(now);
    }
    if now == Status::Missing {
        return Err(Problem::Refused(format!("{name}'s container is gone; its settings are kept: replace it to create it again.")));
    }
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

/// SIGTERM, then SIGKILL after [`STOP_GRACE_S`]. Recorded, so nothing restarts it silently.
pub fn stop(ctx: &Ctx, name: &str) -> Result<Status, Problem> {
    let mut rec = record(ctx, name)?;
    rec.stopped = true;
    ctx.saved.put(ctx.chat, rec.clone())?;
    // A VM that isn't running runs no container: nothing to wake.
    if !matches!(ctx.engine.map(|e| e.state()), Some(EngineState::Ready | EngineState::Starting)) {
        return Ok(Status::Stopped);
    }
    let grace = STOP_GRACE_S.to_string();
    let (code, output) = job(ctx, "stop", args(&["stop", "--time", &grace, &rec.container]), Vec::new(), JOB_TIMEOUT)?;
    if code != 0 && !output.contains("no such container") {
        return Err(Problem::Refused(format!("{name} did not stop: {}", output.trim())));
    }
    Ok(inspect(ctx, &rec))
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
        "keeps": "The current container and image stay until the new one is healthy.",
    })
}

/// Replace the definition: the old container stops (it is kept), the new one starts, and
/// only when it is running or healthy is the old one removed. Otherwise the new one goes and
/// the old one is started again if it ran.
pub fn replace(ctx: &Ctx, new: &Spec) -> Result<Status, Problem> {
    let rec = record(ctx, &new.name)?;
    if same(&rec.spec, new) {
        return Ok(inspect(ctx, &rec));
    }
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
    validate(new)?;
    run_image::ensure_ready(ctx.engine)?;
    let was_up = inspect(ctx, &rec).up();
    if was_up {
        job(ctx, "stop", args(&["stop", "--time", &STOP_GRACE_S.to_string(), &rec.container]), Vec::new(), JOB_TIMEOUT)?;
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
    let probe = Record { spec: made.clone(), previous: None, container: container.clone(), generation: rec.generation + 1, stopped: false };
    let mut now = inspect(ctx, &probe);
    for _ in 0..SETTLE_TRIES {
        if !matches!(now, Status::Starting | Status::Created) {
            break;
        }
        std::thread::sleep(ctx.settle_wait);
        now = inspect(ctx, &probe);
    }
    if !matches!(started, Ok((0, _))) || !matches!(now, Status::Healthy | Status::Running) {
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
    ctx.saved.put(ctx.chat, Record { spec: made, previous: Some(rec.spec), container, generation: rec.generation + 1, stopped: false })?;
    Ok(now)
}

// ── the live context and project services ───────────────────────────────────

/// Answered when this PC has no Linux VM: nothing starts.
pub const NO_ENGINE: &str =
    "Ducky's Linux VM isn't set up on this PC, so containers can't start. Set it up in the Sandbox tab (Settings > Sandbox > Linux VM), then try again.";

/// Secret references for live containers. No production secret store for container
/// environments exists on main yet, so every reference is refused with the way around it.
pub struct NoSecrets;

impl Secrets for NoSecrets {
    fn value(&self, _owner: &OwnerKey, reference: &str) -> Result<String, String> {
        Err(format!("Secret references aren't connected on this PC yet, so '{reference}' can't be used: leave it out or pass a plain env value."))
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

/// Run `f` with the production context: Ducky's VM engine, the shared registry, this PC's
/// loopback ports and the saved-container and volume files. No VM: `Err(NO_ENGINE)` and
/// nothing starts. `root` is the chat's sandbox folder.
pub fn with_live<R>(chat: &str, project: &str, root: &Path, f: impl FnOnce(&Ctx) -> R) -> Result<R, String> {
    with_engine(super::vm::production(), chat, project, root, f)
}

fn with_engine<R>(engine: Option<Box<dyn Engine>>, chat: &str, project: &str, root: &Path, f: impl FnOnce(&Ctx) -> R) -> Result<R, String> {
    let Some(engine) = engine else { return Err(NO_ENGINE.into()) };
    let ctx = Ctx {
        engine: Some(engine.as_ref()),
        resolver: super::registry::shared(),
        ports: &LocalPorts,
        secrets: &NoSecrets,
        volumes: live_volumes()?,
        saved: live_saved()?,
        // The level the VM decided; `Watched` (no cap flags) while nothing is decided.
        level: super::vm::caps_level(),
        chat,
        project,
        root,
        now: now_s(),
        settle_wait: Duration::from_secs(1),
    };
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
    steps_with(super::registry::shared(), super::vm::caps_level(), owner, project, verb, service, &image)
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
    let resolved = resolver.resolve(owner, image).map_err(|why| unresolved_message(image, &why))?;
    if !resolved.cached {
        resolver.pull(owner, image, &resolved, PULL_TIMEOUT).map_err(|why| unresolved_message(image, &why))?;
    }
    let spec = Spec { name: bare.into(), image: image.into(), image_id: resolved.id, memory_mb: DEFAULT_MEMORY_MB, cpus: 1.0, ..Spec::default() };
    let name = target_container(owner, service);
    let create = |container: &str| create_args(&spec, &json!({}), &BTreeMap::new(), container, &owner.chat, project, level);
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
    use super::super::vm::run_image::tests::{said, Recorder, Registry};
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

    fn running(health: &str) -> String {
        json!({"Status": "running", "Running": true, "ExitCode": 0, "Health": {"Status": health}}).to_string()
    }

    fn podman(state: EngineState, fail: &'static str, out: &'static str) -> Podman {
        let shared = Arc::new(Mutex::new(json!({"Status": "created"}).to_string()));
        let seen = shared.clone();
        let engine = Recorder::with(state, move |job| {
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

    fn ctx<'a>(w: &'a World, p: &'a Podman, level: CapsLevel) -> Ctx<'a> {
        Ctx {
            engine: Some(&p.engine), resolver: &w.registry, ports: &w.ports, secrets: &Vault, volumes: &w.volumes, saved: &w.saved,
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
        let args = |image: &str| create_args(&Spec { image: image.into(), image_id: "sha256:9".into(), ..Spec::default() }, &json!({}), &BTreeMap::new(), "c", "chat-1", "p", CapsLevel::Watched);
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
