//! One-off jobs and jobs by a clock in a stack.
//!
//! A job is one container beside the stack: a service's image with another command, on the
//! stack's networks and volumes, with that service's caps, none of its published ports, and
//! gone when it ends (`podman run --rm`). It runs through the one job journal
//! (`project_services::operations`), so the Activity page lists and cancels it too. A service
//! whose profile isn't active is read from the file again and passes the same checks.
//!
//! A file's `jobs` with a time ([`stack_check::jobs`]) start only after the person said yes to
//! exactly this content: what was checked then is kept and is what runs. Any change to the
//! file asks again. They run while Ducky runs, one at a time per job, never for a stack that
//! is stopped or taken down.

#![allow(clippy::disallowed_methods)] // sync code; the async fns only hand it to spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::operations::{Action, Job as Journaled, JobState, Operations, Request};
use super::panel::{refusal, unsupported};
use super::stack_check::jobs::{self, in_words, next_of, Job};
use super::stack_check::scale::{self, mem_mb};
use super::stack_check::{self, Ctx};
use super::vm::caps::CapsLevel;
use super::vm::run_image::PIDS_LIMIT;
use super::vm::stacks::{self, Runner, Stack, Stacks};
use super::vm::{Commands, Generation, JobSpec, OperationKey, OwnerKey};
use super::volumes::{engine_name, VolumeKey};
use super::{containers, extras, inventory, paths, platform_notice, resource_control};
use crate::api::Api;

type Fields = Map<String, Value>;

const RUN_TIMEOUT: Duration = Duration::from_secs(3600);
const TIDY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a start waits for a quick end before it answers "running".
const QUICK: Duration = Duration::from_millis(1500);
const RUNS_KEPT: usize = 50;
const TICK: Duration = Duration::from_secs(15);
/// A time this many seconds ago was missed (Ducky was closed, or the PC slept).
const LATE: u64 = 120;

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
}

/// A command line as words: spaces part them, quotes hold them together. No shell reads it.
pub fn words(line: &str) -> Result<Vec<String>, String> {
    let (mut out, mut word, mut quote) = (Vec::new(), None::<String>, None::<char>);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_with(String::new);
            }
            (None | Some('"'), '\\') => {
                let next = chars.next().ok_or("the command ends with a lone \\")?;
                let word = word.get_or_insert_with(String::new);
                // Inside double quotes only these are escaped; a Windows-like path keeps its \.
                if quote.is_some() && !matches!(next, '"' | '\\' | '$' | '`') {
                    word.push('\\');
                }
                word.push(next);
            }
            (None, c) if c.is_whitespace() => out.extend(word.take()),
            (_, c) => word.get_or_insert_with(String::new).push(c),
        }
    }
    if quote.is_some() {
        return Err("the command has a quote that never ends".into());
    }
    out.extend(word);
    Ok(out)
}

// ---------------------------------------------------------------- the container of one job

/// What a job of a service leaves out on purpose.
const NOT_IN_A_JOB: [&str; 21] = [
    // The project's devices come from its own flags ([`allow`]).
    "devices", "ports", "expose", "restart", "depends_on", "healthcheck", "labels", "profiles", "pull_policy", "build", "scale",
    "post_start", "pre_stop", "hostname", "stop_signal", "stop_grace_period", "tty", "stdin_open", "models", "container_name", "deploy",
];
const IN_A_JOB: [&str; 20] = [
    "image", "command", "entrypoint", "environment", "volumes", "networks", "secrets", "configs", "tmpfs", "working_dir", "user",
    "init", "platform", "mem_limit", "cpus", "pids_limit", "read_only", "cap_drop", "security_opt", "shm_size",
];
/// Variables Podman's own client reads: a job's value for one goes in as an argument, so the
/// client on the PC keeps its own.
const CLIENTS_OWN: [&str; 12] = ["path", "home", "userprofile", "systemroot", "temp", "tmp", "tmpdir", "appdata", "localappdata", "xdg_runtime_dir", "ssh_auth_sock", "lima_home"];

/// One job, ready to start.
#[derive(Debug)]
struct Plan {
    container: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    image: String,
    memory_mb: Option<u64>,
    /// Settings of the service a job can't take over, named for the person.
    left_out: Vec<String>,
}

/// The engine's name of a network or volume the model calls `key`.
fn engine_word(model: &Value, top: &str, key: &str, project: &str) -> String {
    model[top][key]["name"].as_str().map_or_else(|| format!("{project}_{key}"), String::from)
}

fn plan(stack: &Stack, model: &Value, service: &str, command: &[String], level: CapsLevel, id: &str) -> Result<Plan, String> {
    let def = model["services"].get(service).filter(|def| def.is_object()).ok_or_else(|| format!("The stack '{}' has no service '{service}'.", stack.name))?;
    let text = |key: &str| def[key].as_str().filter(|v| !v.is_empty());
    let image = match text("image") {
        Some(image) => image.to_string(),
        // A `build:` service of the tab's stacks runs this chat's own build.
        None if def["build"].is_object() => format!("localhost/{}", super::vm::build::image_name(&OwnerKey::new(&*stack.chat, &*stack.name), service)),
        None => return Err(format!("Service {service} has no image.")),
    };
    // An image is an argument here: nothing that Podman could read as a flag.
    super::vm::run_image::image_ok(&image)?;
    let container = format!("{}-{service}-job-{id}", stack.project);
    let mut args: Vec<String> = ["run", "--rm", "--pull=never", "--name", container.as_str(), "--security-opt", "no-new-privileges"].map(String::from).to_vec();
    let mut add = |flag: &str, value: String| args.extend([flag.to_string(), value]);
    for label in [format!("ducky.chat={}", stack.chat), format!("ducky.project={}", stack.name), format!("ducky.job={service}")] {
        add("--label", label);
    }
    let memory_mb = mem_mb(&def["mem_limit"]).or((level == CapsLevel::Each).then_some(containers::DEFAULT_MEMORY_MB));
    // At `Watched` the engine refuses a capped container; the watchdog holds it.
    if level != CapsLevel::Watched {
        if let Some(mb) = memory_mb {
            add("--memory", format!("{mb}m"));
            add("--memory-swap", format!("{mb}m"));
        }
        // A service read from the file again has no caps yet: a stack's service gets these too.
        let cpus = def["cpus"].as_f64().or_else(|| def["cpus"].as_str()?.parse().ok()).filter(|c| *c > 0.0).unwrap_or(stacks::SERVICE_CPUS);
        add("--cpus", cpus.to_string());
        add("--pids-limit", def["pids_limit"].as_u64().filter(|n| *n > 0).unwrap_or(u64::from(PIDS_LIMIT)).to_string());
    }
    for (key, flag) in [("working_dir", "--workdir"), ("user", "--user"), ("platform", "--platform"), ("shm_size", "--shm-size")] {
        if let Some(value) = text(key) {
            add(flag, value.into());
        }
    }
    for cap in strings(&def["cap_drop"]) {
        add("--cap-drop", cap);
    }
    for option in strings(&def["security_opt"]).into_iter().filter(|o| !o.starts_with("no-new-privileges")) {
        add("--security-opt", option);
    }
    match def["networks"].as_object().filter(|nets| !nets.is_empty()) {
        Some(nets) => nets.keys().for_each(|key| add("--network", engine_word(model, "networks", key, &stack.project))),
        None => add("--network", engine_word(model, "networks", "default", &stack.project)),
    }
    for volume in def["volumes"].as_array().into_iter().flatten() {
        let (source, target) = (volume["source"].as_str().unwrap_or_default(), volume["target"].as_str().unwrap_or_default());
        let ro = if volume["read_only"] == true { ":ro" } else { "" };
        match volume["type"].as_str() {
            Some("bind") => add("--volume", format!("{source}:{target}{ro}")),
            Some("tmpfs") => add("--tmpfs", target.into()),
            _ if source.is_empty() => add("--volume", target.into()),
            _ => add("--volume", format!("{}:{target}{ro}", engine_word(model, "volumes", source, &stack.project))),
        }
    }
    for (top, folder) in [("secrets", "/run/secrets/"), ("configs", "/")] {
        for item in def[top].as_array().into_iter().flatten() {
            let source = item["source"].as_str().or(item.as_str()).unwrap_or_default();
            let file = model[top][source]["file"].as_str().ok_or_else(|| format!("Service {service} uses {source}, which has no file."))?;
            let target = item["target"].as_str().unwrap_or(source);
            let target = if target.starts_with('/') { target.to_string() } else { format!("{folder}{target}") };
            add("--volume", format!("{file}:{target}:ro"));
        }
    }
    let tmpfs = def["tmpfs"].as_str().map(|one| vec![one.to_string()]).unwrap_or_else(|| strings(&def["tmpfs"]));
    tmpfs.into_iter().for_each(|one| add("--tmpfs", one));
    let mut env = Vec::new();
    for (name, value) in def["environment"].as_object().into_iter().flatten() {
        let value = match value {
            Value::Null => continue,
            Value::String(value) => value.clone(),
            other => other.to_string(),
        };
        if CLIENTS_OWN.contains(&name.to_ascii_lowercase().as_str()) {
            add("--env", format!("{name}={value}"));
        } else {
            // Its value never stands in a process list.
            add("--env", name.clone());
            env.push((name.clone(), value));
        }
    }
    if let Some(entry) = def["entrypoint"].as_array() {
        add("--entrypoint", Value::Array(entry.clone()).to_string());
    }
    for (key, flag) in [("init", "--init"), ("read_only", "--read-only")] {
        if def[key] == true {
            args.push(flag.into());
        }
    }
    args.push(image.clone());
    args.extend(if command.is_empty() { strings(&def["command"]) } else { command.to_vec() });
    let left_out = def.as_object().into_iter().flatten().filter(|(key, value)| !value.is_null() && !NOT_IN_A_JOB.contains(&key.as_str()) && !IN_A_JOB.contains(&key.as_str())).map(|(key, _)| key.clone()).collect();
    Ok(Plan { container, args, env, image, memory_mb, left_out })
}

/// The project's own flags (`extras::flags`): its devices, and the gate of its network rule. The
/// running copy of a stack behind the gate names that network already.
fn allow(plan: &mut Plan, flags: &[String]) {
    for flag in flags.chunks(2) {
        if !plan.args.windows(2).any(|pair| pair == flag) {
            drop(plan.args.splice(1..1, flag.iter().cloned()));
        }
    }
}

/// A model read from the file again gets the stack's own networks and volumes: the names the
/// running copy has, and for a volume only this service uses the name a stack gives it.
fn adopt(model: &mut Value, running: &Value, stack: &Stack) {
    for top in ["networks", "volumes"] {
        for (key, def) in model.get_mut(top).and_then(Value::as_object_mut).into_iter().flatten() {
            if let Some(same) = running[top].get(key.as_str()).filter(|same| !same.is_null()) {
                *def = same.clone();
            } else if top == "volumes" && def["external"] != true {
                *def = json!({"external": true, "name": engine_name(&VolumeKey { chat: stack.chat.clone(), project: stack.name.clone(), name: key.clone() })});
            }
        }
    }
}

// ---------------------------------------------------------------- running it

/// What a run needs of this PC; a fake engine in tests.
struct World<'a> {
    ops: &'a Operations,
    engine: &'a dyn Commands,
    /// Wakes the VM and gets the images it lacks, by the registry's rules.
    ready: &'a dyn Fn(&OwnerKey, &[String]) -> Result<(), String>,
}

fn request(key: &str, owner: &OwnerKey, resource: String, args: Vec<String>, env: Vec<(String, String)>) -> Request {
    Request {
        key: OperationKey(key.into()),
        owner: owner.clone(),
        resource,
        generation: Generation(0),
        action: Action::Run(JobSpec { program: "podman".into(), args, cwd: None, env, timeout: RUN_TIMEOUT }),
        heavy: false,
        temps: Vec::new(),
    }
}

/// The journal key of a run.
fn key_of(id: &str, service: &str) -> String {
    format!("job/{id}/{service}")
}

/// Starts `plan` and waits for its end. `first` is the compose step that brings up what it
/// depends on. The container is gone afterwards, whichever way it ended.
fn carry_out(world: &World, stack: &Stack, service: &str, id: &str, plan: Plan, first: Option<Vec<String>>, stopped: &dyn Fn() -> bool) -> Value {
    let owner = OwnerKey::new(&*stack.chat, &*stack.name);
    let begun = Instant::now();
    let failed = |why: String| json!({"ok": false, "state": "failed", "exit_code": null, "output": "", "lines": 0, "seconds": begun.elapsed().as_secs(), "error": why, "left_out": []});
    if let Err(why) = (world.ready)(&owner, std::slice::from_ref(&plan.image)) {
        return failed(why);
    }
    if let Some(args) = first {
        match world.ops.start(request(&format!("job-needs/{id}/{service}"), &owner, format!("{service}-job"), args, Vec::new())) {
            Ok(Journaled { state: JobState::Succeeded, .. }) => {}
            Ok(job) => return failed(format!("What {service} depends on did not start: {}", why_of(&job.state))),
            Err(why) => return failed(why.to_string()),
        }
    }
    if stopped() {
        return json!({"ok": false, "state": "cancelled", "exit_code": null, "output": "", "lines": 0, "seconds": begun.elapsed().as_secs(), "left_out": []});
    }
    let job = match world.ops.start(request(&key_of(id, service), &owner, format!("{service}-job"), plan.args, plan.env)) {
        Ok(job) => job,
        Err(why) => return failed(why.to_string()),
    };
    if job.outcome.is_none() {
        // Cancelled or timed out: only Podman's client ended, the container is still there.
        let rm = JobSpec { program: "podman".into(), args: ["rm", "--force", "--ignore", plan.container.as_str()].map(String::from).to_vec(), cwd: None, env: Vec::new(), timeout: TIDY_TIMEOUT };
        let _ = world.engine.run(&OperationKey(format!("job-tidy/{id}")), &owner, &rm);
    }
    let mut out = result(&job, begun.elapsed().as_secs());
    out["left_out"] = json!(plan.left_out);
    out
}

fn why_of(state: &JobState) -> String {
    match state {
        JobState::Failed(why) | JobState::Uncertain(why) => why.clone(),
        JobState::Cancelled => "it was cancelled".into(),
        other => format!("{other:?}").to_lowercase(),
    }
}

/// A job's end as the tab and the tools read it. The program's own exit code is the answer.
fn result(job: &Journaled, seconds: u64) -> Value {
    let (code, output) = match &job.outcome {
        Some(end) => (Some(end.exit_code), format!("{}{}{}", end.stdout, if end.stdout.is_empty() || end.stdout.ends_with('\n') || end.stderr.is_empty() { "" } else { "\n" }, end.stderr)),
        None => (None, String::new()),
    };
    let state = match job.state {
        JobState::Succeeded => "done",
        JobState::Cancelled => "cancelled",
        _ => "failed",
    };
    let mut out = json!({"ok": state == "done", "state": state, "exit_code": code, "lines": output.lines().count(), "output": output, "seconds": seconds});
    // 125: Podman's own words, the program never ran.
    if state == "failed" && code.is_none_or(|code| code == 125) {
        out["error"] = json!(why_of(&job.state));
    }
    out
}

/// What is asked of a stack.
#[derive(Clone, Debug, Default)]
struct Ask {
    chat: String,
    /// The stack's name or its compose project.
    stack: String,
    service: String,
    command: Vec<String>,
    /// Start what the service depends on first.
    start_needed: bool,
}

fn find(all: &Stacks, chat: &str, which: &str) -> Result<Stack, Value> {
    all.mine(chat).into_iter().find(|s| s.name == which || s.project == which).ok_or_else(|| refusal("not_found", format!("No stack '{which}' is up in this chat."), Some("Start the project first.")))
}

fn invalid(why: String) -> Value {
    refusal("invalid", why, None)
}

/// The host folders of a running copy's service, read again: a link put there since would
/// lead out of the sandbox. Its paths are the machine's; one outside the sandbox's own folder
/// there was added by Ducky itself.
fn binds_still_inside(def: &Value, sandbox: &Path) -> Result<(), String> {
    let base = super::vm::paths::machine_path(&sandbox.to_string_lossy()).unwrap_or_default();
    let host: Vec<String> = def["volumes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["type"] == "bind")
        .filter_map(|v| v["source"].as_str())
        .filter_map(|source| {
            let under = !base.is_empty() && source.get(..base.len()).is_some_and(|start| start.eq_ignore_ascii_case(&base));
            under.then(|| sandbox.join(source[base.len()..].trim_start_matches('/')).to_string_lossy().into_owned())
        })
        .collect();
    stack_check::still_inside(&host, sandbox)
}

/// The file a stack came from, read, resolved and checked again.
struct Fresh {
    /// The model with the asked service, checked and on the stack's own networks and volumes.
    model: Option<(Value, Vec<String>)>,
    jobs: Vec<Job>,
}

fn stack_file(stack: &Stack, sandbox: &Path) -> Result<PathBuf, String> {
    if stack.file.trim().is_empty() {
        return Err("Ducky didn't note which file this project came from; start the project again, then its jobs can be read.".into());
    }
    let file = sandbox.join(&stack.file);
    stack_check::still_inside(&[file.to_string_lossy().into_owned()], sandbox)?;
    Ok(file)
}

fn read_fresh(resolve: jobs::Resolve, stack: &Stack, running: &Value, sandbox: &Path, volumes: &[String], service: Option<&str>) -> Result<Fresh, String> {
    let file = stack_file(stack, sandbox)?;
    let (mut model, needs) = match service {
        Some(service) => jobs::resolve_service(resolve, &file, &stack.project, service)?,
        None => (jobs::resolve(resolve, &file, &stack.project)?, Vec::new()),
    };
    // The shared networks the running copy joined, each checked when it started.
    let joined: Vec<String> = running["networks"].as_object().into_iter().flatten().filter_map(|(_, def)| def["name"].as_str()?.strip_prefix("ducky-net-").map(String::from)).collect();
    let ctx = Ctx { root: sandbox, joined: &joined, volumes };
    let mut found = jobs::checked(&model, &ctx)?;
    for job in &mut found {
        adopt(&mut job.model, running, stack);
    }
    if let Some(top) = model.as_object_mut() {
        top.remove("jobs");
    }
    let one = match service.and_then(|name| model["services"].get(name).cloned().map(|def| (name, def))) {
        None => None,
        Some((name, def)) => {
            model["services"] = json!({ name: def });
            let mut checked = stack_check::check_with(&model, &ctx)?.0;
            adopt(&mut checked, running, stack);
            Some((checked, needs))
        }
    };
    Ok(Fresh { model: one, jobs: found })
}

/// Everything about this PC a run looks up, once.
fn live(ask: &Ask, id: &str, stopped: &dyn Fn() -> bool) -> Result<Value, Value> {
    let all = stacks::production().map_err(|why| refusal("unknown", why, None))?;
    let stack = find(all, &ask.chat, &ask.stack)?;
    let sandbox = paths::sandbox_dir(&ask.chat, false).map_err(invalid)?;
    let text = all.read_checked(&stack.digest).map_err(|why| refusal("stale_generation", why, None))?;
    let running: Value = serde_json::from_str(&text).unwrap_or_default();
    let (model, needs) = if running["services"].get(&ask.service).is_some() {
        binds_still_inside(&running["services"][&ask.service], &sandbox).map_err(invalid)?;
        let needs = running["services"][&ask.service]["depends_on"].as_object().map(|deps| deps.keys().cloned().collect()).unwrap_or_default();
        (running.clone(), needs)
    } else {
        // Not part of what runs: a job of the file, or a service of a profile that is off.
        let runner = stacks::live_runner_downloading(&ask.chat).map_err(|why| refusal("disconnected", why, None))?;
        let fresh = read_fresh(&|file, project| runner.resolve(file, project), &stack, &running, &sandbox, &own_volumes(&ask.chat), Some(&ask.service)).map_err(invalid)?;
        match (fresh.jobs.into_iter().find(|job| job.name == ask.service), fresh.model) {
            (Some(job), _) if !job.manual => return Err(invalid(format!("The file says {} is never run by hand (manual: false).", job.name))),
            (Some(job), _) => (staged(&stack, job.model).map_err(invalid)?, job.needs),
            (None, Some((model, needs))) => (staged(&stack, model).map_err(invalid)?, needs),
            (None, None) => return Err(refusal("not_found", format!("The stack '{}' has no service or job '{}'.", stack.name, ask.service), None)),
        }
    };
    own_image(&stack, &model["services"][&ask.service]["image"]).map_err(invalid)?;
    let plan = plan(&stack, &model, &ask.service, &ask.command, super::vm::caps_level(&super::vm::machine_of(&ask.chat)), id).map_err(invalid)?;
    let down = not_running(&stack, &needs);
    let first = (ask.start_needed && !needs.is_empty()).then(|| needs_up(&stack, &needs));
    let mut out = start(&stack, &ask.service, id, plan, first, stopped)?;
    if !ask.start_needed && !down.is_empty() {
        out["note"] = json!(format!("{} depends on {}, which isn't running; it was not started.", ask.service, down.join(" and ")));
    }
    Ok(out)
}

/// A model that is no running copy names its secrets and configs as the file does: put into the
/// VM and mounted from there, as a start of the stack does it.
fn staged(stack: &Stack, mut model: Value) -> Result<Value, String> {
    if ["secrets", "configs"].iter().any(|top| model[*top].as_object().is_some_and(|all| !all.is_empty())) {
        super::vm::vm_of(&super::vm::machine_of(&stack.chat)).wake().map_err(|why| why.to_string())?;
        stacks::stage_files(&stack.project, &mut model)?;
    }
    Ok(model)
}

/// The compose step that brings up `needs` and waits until they are ready.
fn needs_up(stack: &Stack, needs: &[String]) -> Vec<String> {
    let file = stacks::default_root().join("checked").join(format!("{}.json", stack.digest)).to_string_lossy().into_owned();
    let mut args: Vec<String> = ["compose", "-p", stack.project.as_str(), "-f", file.as_str(), "up", "-d", "--wait", "--no-build", "--pull", "never"].map(String::from).to_vec();
    args.extend(needs.iter().cloned());
    args
}

/// Another chat's image is refused, as `sandbox_run` refuses it.
fn own_image(stack: &Stack, image: &Value) -> Result<(), String> {
    match image.as_str().filter(|i| !i.is_empty()) {
        Some(image) => containers::run_name(&OwnerKey::new(&*stack.chat, &*stack.name), image, &super::builds::history(&stack.chat)).map(drop),
        None => Ok(()),
    }
}

/// [`carry_out`] in the chat's machine, inside the containers budget.
fn start(stack: &Stack, service: &str, id: &str, mut plan: Plan, first: Option<Vec<String>>, stopped: &dyn Fn() -> bool) -> Result<Value, Value> {
    if super::vm::production_for(&stack.chat).is_none() {
        return Err(refusal("disconnected", containers::NO_ENGINE.into(), None));
    }
    let budget = resource_control::budgets().containers.memory_mb;
    if let Some(mb) = plan.memory_mb.filter(|mb| budget > 0 && *mb > budget) {
        return Err(refusal("over_budget", format!("{service} may use {mb} MB, and all containers together have {budget} MB."), Some("Lower its mem_limit, or raise the containers budget in the Limits dialog.")));
    }
    // The project's network rule holds a job as it holds the stack's services.
    stacks::behind_rule(stack).map_err(|why| refusal("forbidden", why, None))?;
    allow(&mut plan, &extras::flags(&stack.chat, &stack.name).map_err(|why| refusal("forbidden", why, None))?);
    let vm = super::vm::vm_of(&super::vm::machine_of(&stack.chat));
    let ready = |owner: &OwnerKey, images: &[String]| -> Result<(), String> {
        // The chat's own builds are local; nothing pulls them. The rest by the rules of a run:
        // an allowed image, from a registry the project may reach.
        let pull: Vec<String> = images.iter().filter(|image| !image.starts_with("localhost/")).cloned().collect();
        super::project_services::pull_images(owner, &pull)
    };
    // The idle stop never ends the VM between the steps.
    let _held = Commands::hold(&*vm);
    let world = World { ops: super::project_services::operations(), engine: &*vm, ready: &ready };
    let out = carry_out(&world, stack, service, id, plan, first, stopped);
    inventory::services_changed();
    Ok(out)
}

fn own_volumes(chat: &str) -> Vec<String> {
    containers::live_volumes().map(|all| all.list(chat).into_iter().map(|v| v.engine).collect()).unwrap_or_default()
}

fn services_up(stack: &Stack) -> Vec<String> {
    inventory::services().into_iter().filter(|s| s.owner == stack.chat && (s.project == stack.name || s.project == stack.project) && s.running).map(|s| s.service).collect()
}

/// Of `needs`, what the last listing shows as not running; nothing when it lists none at all.
fn not_running(stack: &Stack, needs: &[String]) -> Vec<String> {
    let up = services_up(stack);
    needs.iter().filter(|name| !up.is_empty() && !up.contains(name)).cloned().collect()
}

fn short_id() -> String {
    crate::api::uuid4().chars().filter(char::is_ascii_hexdigit).take(12).collect()
}

// ---------------------------------------------------------------- the runs this Ducky started

struct Running {
    id: String,
    ask: Ask,
    stop: bool,
    /// The end; None while it runs.
    end: Option<Value>,
}

static RUNS: Mutex<Vec<Running>> = Mutex::new(Vec::new());

fn remember(id: &str, ask: &Ask) {
    let mut runs = locked(&RUNS);
    runs.push(Running { id: id.into(), ask: ask.clone(), stop: false, end: None });
    while runs.len() > RUNS_KEPT {
        let Some(at) = runs.iter().position(|run| run.end.is_some()) else { break };
        runs.remove(at);
    }
}

/// A run as the tab shows it; only its own chat's.
fn shown(id: &str, chat: &str) -> Value {
    let runs = locked(&RUNS);
    let Some(run) = runs.iter().find(|run| run.id == id && run.ask.chat == chat) else {
        return refusal("not_found", "That run is not known any more.".into(), None);
    };
    let mut out = run.end.clone().unwrap_or_else(|| json!({"state": if run.stop { "cancelling" } else { "running" }}));
    out["id"] = json!(run.id);
    out["service"] = json!(run.ask.service);
    out["command"] = json!(run.ask.command.join(" "));
    // The call worked; how the job itself ended stands in `state` and `exit_code`.
    if let Some(fields) = out.as_object_mut() {
        fields.remove("ok");
    }
    json!({"ok": true, "run": out})
}

/// Starts a run on its own thread. One that ends or is refused at once is the answer itself.
fn begin(ask: Ask) -> Value {
    let id = short_id();
    remember(&id, &ask);
    let (sent, got) = std::sync::mpsc::channel();
    let (mine, asked) = (id.clone(), ask.clone());
    std::thread::spawn(move || {
        let stopped = || locked(&RUNS).iter().any(|run| run.id == mine && run.stop);
        let out = live(&asked, &mine, &stopped);
        if let Some(run) = locked(&RUNS).iter_mut().find(|run| run.id == mine) {
            run.end = Some(match &out {
                Ok(end) => end.clone(),
                Err(refused) => json!({"state": "failed", "exit_code": null, "output": "", "lines": 0, "seconds": 0, "error": refused["error"]}),
            });
        }
        let _ = sent.send(out.err());
    });
    match got.recv_timeout(QUICK) {
        Ok(Some(refused)) => refused,
        _ => shown(&id, &ask.chat),
    }
}

/// Stops a run: one that waits never starts, one that runs ends with its container.
fn cancel(ops: &Operations, id: &str, chat: &str) -> Value {
    let service = {
        let mut runs = locked(&RUNS);
        let Some(run) = runs.iter_mut().find(|run| run.id == id && run.ask.chat == chat) else {
            return refusal("not_found", "That run is not known any more.".into(), None);
        };
        run.stop = true;
        run.ask.service.clone()
    };
    let key = key_of(id, &service);
    if let Some(job) = ops.list(chat).into_iter().find(|job| job.key.0 == key) {
        let _ = ops.cancel(job.id, &job.owner);
    }
    shown(id, chat)
}

// ---------------------------------------------------------------- jobs by a clock

/// How a job last ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Last {
    at: u64,
    state: String,
    exit_code: Option<i64>,
    seconds: u64,
    #[serde(default)]
    error: String,
}

/// A job the person said yes to: exactly what was checked then.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Clocked {
    chat: String,
    stack: String,
    job: Job,
    /// The file (and the `.env` beside it) the yes was for.
    file: String,
    on: bool,
    next: Option<u64>,
    last: Option<Last>,
}

impl Clocked {
    fn is(&self, chat: &str, stack: &str, job: &str) -> bool {
        self.chat == chat && self.stack == stack && self.job.name == job
    }

    /// Is it time? Moves `next` on either way. A time missed while Ducky was closed counts
    /// once when the file says so, and is left out otherwise.
    fn due(&mut self, now: u64) -> bool {
        let Some(next) = self.next.filter(|next| self.on && *next <= now) else { return false };
        let late = now - next >= LATE;
        let catch_up = self.job.times.iter().any(|when| when.missed_one && jobs::next_time(when, next - 1).is_some_and(|at| at <= now));
        let this_minute = next_of(&self.job.times, now.saturating_sub(60)).is_some_and(|at| at <= now);
        self.next = next_of(&self.job.times, now);
        !late || catch_up || this_minute
    }
}

/// The jobs with a yes, in one file outside every sandbox.
struct Clock {
    path: PathBuf,
    rows: Mutex<Vec<Clocked>>,
    /// Jobs running now, as (chat, stack, job): one at a time each.
    busy: Mutex<Vec<(String, String, String)>>,
}

impl Clock {
    /// A damaged file is an error, never an empty start.
    fn open(path: PathBuf) -> Result<Clock, String> {
        let rows = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|why| format!("{} is damaged ({why}); no job was started", path.display()))?,
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(why) => return Err(why.to_string()),
        };
        Ok(Clock { path, rows: Mutex::new(rows), busy: Mutex::new(Vec::new()) })
    }

    fn change<T>(&self, change: impl FnOnce(&mut Vec<Clocked>) -> T) -> Result<T, String> {
        let mut rows = locked(&self.rows);
        let mut next = rows.clone();
        let out = change(&mut next);
        if next != *rows {
            let said = |why: &dyn std::fmt::Display| format!("the jobs could not be saved: {why}");
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir).map_err(|why| said(&why))?;
            }
            let tmp = self.path.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&next).map_err(|why| said(&why))?).and_then(|()| std::fs::rename(&tmp, &self.path)).map_err(|why| said(&why))?;
            *rows = next;
        }
        Ok(out)
    }

    fn get(&self, chat: &str, stack: &str, job: &str) -> Option<Clocked> {
        locked(&self.rows).iter().find(|row| row.is(chat, stack, job)).cloned()
    }

    /// The person's yes for `job` as it stands in `file` now.
    fn allow(&self, chat: &str, stack: &str, job: Job, file: String, now: u64) -> Result<(), String> {
        if job.times.is_empty() {
            return Err(format!("{} has no time in the file; run it by hand.", job.name));
        }
        self.change(|rows| {
            let last = rows.iter().find(|row| row.is(chat, stack, &job.name)).and_then(|row| row.last.clone());
            rows.retain(|row| !row.is(chat, stack, &job.name));
            let next = next_of(&job.times, now);
            rows.push(Clocked { chat: chat.into(), stack: stack.into(), job, file, on: true, next, last });
        })
    }

    fn turn_off(&self, chat: &str, stack: &str, job: &str) -> Result<(), String> {
        self.change(|rows| rows.iter_mut().filter(|row| row.is(chat, stack, job)).for_each(|row| row.on = false))
    }

    /// The jobs to start now. `file_now` hashes a stack's file as it is (None: the stack is
    /// gone), `up` says whether it runs: neither is asked while nothing is due.
    fn tick(&self, now: u64, file_now: &dyn Fn(&Clocked) -> Option<String>, up: &dyn Fn(&Clocked) -> bool) -> Vec<Clocked> {
        if !locked(&self.rows).iter().any(|row| row.on && row.next.is_some_and(|next| next <= now)) {
            return Vec::new();
        }
        let due = self.change(|rows| {
            let mut due = Vec::new();
            for row in rows.iter_mut() {
                if row.due(now) {
                    due.push(row.clone());
                }
            }
            due
        });
        match due {
            Ok(due) => due.into_iter().filter(|row| file_now(row).as_ref() == Some(&row.file) && up(row)).collect(),
            Err(why) => {
                // Not saved: it could run again after a restart, so it doesn't run now.
                eprintln!("[sandbox] {why}");
                Vec::new()
            }
        }
    }

    /// Runs `row` unless the run before it still goes, and keeps how it ended.
    fn run(&self, row: &Clocked, now: u64, work: impl FnOnce(&Clocked) -> Value) -> bool {
        let me = (row.chat.clone(), row.stack.clone(), row.job.name.clone());
        {
            let mut busy = locked(&self.busy);
            if busy.contains(&me) {
                return false;
            }
            busy.push(me.clone());
        }
        let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(row))).unwrap_or_else(|_| json!({"state": "failed", "error": "the run stopped unexpectedly"}));
        self.ended(&row.chat, &row.stack, &row.job.name, now, &end);
        locked(&self.busy).retain(|one| *one != me);
        true
    }

    fn ended(&self, chat: &str, stack: &str, job: &str, at: u64, end: &Value) {
        let last = Last {
            at,
            state: end["state"].as_str().unwrap_or("failed").into(),
            exit_code: end["exit_code"].as_i64(),
            seconds: end["seconds"].as_u64().unwrap_or(0),
            error: end["error"].as_str().unwrap_or_default().into(),
        };
        if let Err(why) = self.change(|rows| rows.iter_mut().filter(|row| row.is(chat, stack, job)).for_each(|row| row.last = Some(last.clone()))) {
            eprintln!("[sandbox] {why}");
        }
    }

    /// The jobs of a stack's file for the tab. One whose file changed since the yes is off and
    /// asks again.
    fn listed(&self, chat: &str, stack: &str, jobs: &[Job], file: &str) -> Vec<Value> {
        jobs.iter()
            .map(|job| {
                let row = self.get(chat, stack, &job.name);
                let same = row.as_ref().is_some_and(|row| row.file == file);
                let on = row.as_ref().is_some_and(|row| row.on) && same;
                let running = locked(&self.busy).iter().any(|(c, s, j)| c == chat && s == stack && *j == job.name);
                json!({
                    "name": job.name,
                    "when": job.times.iter().map(in_words).collect::<Vec<_>>().join(", "),
                    "command": strings(&job.model["services"][&job.name]["command"]).join(" "),
                    "scheduled": !job.times.is_empty(),
                    "manual": job.manual,
                    "on": on,
                    "changed": row.as_ref().is_some_and(|row| row.on) && !same,
                    "running": running,
                    "next": row.as_ref().filter(|_| on).and_then(|row| row.next),
                    "last": row.and_then(|row| row.last),
                })
            })
            .collect()
    }
}

/// The file and the `.env` beside it, hashed.
fn file_hash(file: &Path) -> Option<String> {
    let mut hash = Sha256::new();
    hash.update(std::fs::read(file).ok()?);
    hash.update([0]);
    hash.update(std::fs::read(file.with_file_name(".env")).unwrap_or_default());
    Some(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn clock() -> Result<&'static Clock, String> {
    static CLOCK: OnceLock<Clock> = OnceLock::new();
    if let Some(clock) = CLOCK.get() {
        return Ok(clock);
    }
    let opened = Clock::open(stacks::default_root().join("jobs.json"))?;
    Ok(CLOCK.get_or_init(|| opened))
}

/// App start: looks every 15 s for a job whose time has come. A second call does nothing.
/// Costs one look at a list in memory while nothing is due.
pub fn start_clock() {
    static ON: OnceLock<()> = OnceLock::new();
    if cfg!(test) || ON.set(()).is_err() {
        return;
    }
    std::thread::spawn(|| loop {
        std::thread::sleep(TICK);
        let clock = match clock() {
            Ok(clock) => clock,
            Err(why) => {
                eprintln!("[sandbox] {why}");
                return;
            }
        };
        let now = now_s();
        for row in clock.tick(now, &file_as_it_is, &stack_is_up) {
            std::thread::spawn(move || clock.run(&row, now, run_clocked));
        }
    });
}

fn stack_of(row: &Clocked) -> Option<Stack> {
    stacks::production().ok()?.get(&row.chat, &row.stack)
}

fn file_as_it_is(row: &Clocked) -> Option<String> {
    let sandbox = paths::sandbox_dir(&row.chat, false).ok()?;
    file_hash(&stack_file(&stack_of(row)?, &sandbox).ok()?)
}

/// Never wakes the VM: one that sleeps runs no stack.
fn stack_is_up(row: &Clocked) -> bool {
    if let Some(all) = inventory::shared() {
        all.refresh("service");
    }
    stack_of(row).is_some_and(|stack| !services_up(&stack).is_empty())
}

fn run_clocked(row: &Clocked) -> Value {
    let go = || -> Result<Value, Value> {
        let stack = stack_of(row).ok_or_else(|| invalid("The stack is not up.".into()))?;
        let sandbox = paths::sandbox_dir(&row.chat, false).map_err(invalid)?;
        stack_check::still_inside(&row.job.binds, &sandbox).map_err(invalid)?;
        own_image(&stack, &row.job.model["services"][&row.job.name]["image"]).map_err(invalid)?;
        let id = short_id();
        let model = staged(&stack, row.job.model.clone()).map_err(invalid)?;
        let plan = plan(&stack, &model, &row.job.name, &[], super::vm::caps_level(&super::vm::machine_of(&row.chat)), &id).map_err(invalid)?;
        start(&stack, &row.job.name, &id, plan, None, &|| false)
    };
    go().unwrap_or_else(|refused| json!({"state": "failed", "error": refused["error"]}))
}

/// Jobs already read, by chat, stack and the file's hash: the page asks every few seconds and
/// a resolve takes one or two.
static READ: Mutex<Vec<(String, String, String, Vec<Job>)>> = Mutex::new(Vec::new());

/// The jobs in the stack's file as it is now, and the file's hash.
fn jobs_of(chat: &str, stack: &Stack) -> Result<(Vec<Job>, String), Value> {
    let sandbox = paths::sandbox_dir(chat, false).map_err(invalid)?;
    let file = stack_file(stack, &sandbox).map_err(invalid)?;
    let hash = file_hash(&file).ok_or_else(|| refusal("not_found", format!("{} can't be read.", stack.file), None))?;
    // A running copy that changed may have other networks: part of what the answer is for.
    let mark = format!("{hash}{}", stack.digest);
    if let Some((_, _, _, jobs)) = locked(&READ).iter().find(|(c, s, h, _)| c == chat && *s == stack.name && *h == mark) {
        return Ok((jobs.clone(), hash));
    }
    let running: Value = stacks::production().and_then(|all| all.read_checked(&stack.digest)).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    // Looks only: opening the page never wakes the VM.
    let runner = stacks::live_runner(chat).map_err(|why| refusal("disconnected", why, None))?;
    let fresh = read_fresh(&|file, project| runner.resolve(file, project), stack, &running, &sandbox, &own_volumes(chat), None).map_err(invalid)?;
    let mut read = locked(&READ);
    read.retain(|(c, s, _, _)| !(c == chat && *s == stack.name));
    read.push((chat.into(), stack.name.clone(), mark, fresh.jobs.clone()));
    Ok((fresh.jobs, hash))
}

/// The stack's services for the tab: how many copies, each one's memory cap, and a port of
/// the PC that keeps a service to one copy.
fn services_of(stack: &Stack) -> Vec<Value> {
    let text = stacks::production().and_then(|all| all.read_checked(&stack.digest)).unwrap_or_default();
    service_rows(&serde_json::from_str(&text).unwrap_or_default())
}

fn service_rows(running: &Value) -> Vec<Value> {
    let all = running["services"].as_object().into_iter().flatten();
    all.map(|(name, def)| json!({"name": name, "copies": scale::copies(def), "memory_mb": mem_mb(&def["mem_limit"]), "fixed_port": scale::fixed_port(def)})).collect()
}

/// `sandbox_stack_jobs`: `list`, `on` (the person's yes), `off`, `run`, and for a run its
/// `result` and `cancel` (`job` is the run's id there).
fn jobs_call(action: &str, chat: &str, project: &str, job: &str) -> Value {
    match action {
        "result" => return shown(job, chat),
        "cancel" => return cancel(super::project_services::operations(), job, chat),
        "run" => return begin(Ask { chat: chat.into(), stack: project.into(), service: job.into(), ..Ask::default() }),
        "list" | "on" | "off" => {}
        _ => return invalid(format!("'{action}' is not list, on, off, run, result or cancel; nothing was changed.")),
    }
    let answer = || -> Result<Value, Value> {
        let unknown = |why: String| refusal("unknown", why, None);
        let stack = find(stacks::production().map_err(unknown)?, chat, project)?;
        let clock = clock().map_err(unknown)?;
        if action == "off" {
            // Needs no VM: turning a job off always works.
            clock.turn_off(chat, &stack.name, job).map_err(unknown)?;
        }
        let services = services_of(&stack);
        let (found, file) = match jobs_of(chat, &stack) {
            Ok(read) => read,
            // One-off jobs and copies work without the file: only the clock jobs are missing.
            Err(refused) if action != "on" => return Ok(json!({"ok": true, "services": services, "jobs": [], "jobs_error": refused["error"]})),
            Err(refused) => return Err(refused),
        };
        if action == "on" {
            let one = found.iter().find(|one| one.name == job).cloned().ok_or_else(|| refusal("not_found", format!("The file has no job '{job}'."), None))?;
            clock.allow(chat, &stack.name, one, file.clone(), now_s()).map_err(invalid)?;
            start_clock();
        }
        Ok(json!({"ok": true, "services": services, "jobs": clock.listed(chat, &stack.name, &found, &file)}))
    };
    answer().unwrap_or_else(|refused| refused)
}

// ---------------------------------------------------------------- the callers

fn field(args: &Fields, name: &str) -> String {
    args.get(name).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string()
}

/// `command`: a line, or its words.
fn command(args: &Fields) -> Result<Vec<String>, String> {
    match args.get("command") {
        Some(Value::Array(_)) => Ok(strings(&args["command"])),
        Some(Value::String(line)) => words(line),
        _ => Ok(Vec::new()),
    }
}

fn ask_of(args: &Fields, chat: String) -> Result<Ask, Value> {
    let ask = Ask { chat, stack: field(args, "project"), service: field(args, "service"), command: command(args).map_err(invalid)?, start_needed: args.get("start_needed") == Some(&Value::Bool(true)) };
    if ask.chat.is_empty() || ask.stack.is_empty() || ask.service.is_empty() {
        return Err(invalid("A job needs the chat, the project and the service; nothing ran.".into()));
    }
    Ok(ask)
}

async fn blocking(work: impl FnOnce() -> Value + Send + 'static) -> Value {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("stack_jobs") {
        return later;
    }
    let chat = field(&args, "chat_id");
    match name {
        "sandbox_stack_job" => blocking(move || ask_of(&args, chat).map_or_else(|refused| refused, begin)).await,
        "sandbox_stack_jobs" => blocking(move || jobs_call(&field(&args, "action"), &chat, &field(&args, "project"), &field(&args, "job"))).await,
        _ => unsupported(name),
    }
}

/// An agent's call; `who` says which chat asks. It runs a one-off job of its own chat's stack
/// (`project`, `service`, `command`, `start_needed`) and reads or stops it (`action`: `result`
/// or `cancel`, with `job`). Turning a clock job on is the person's.
pub async fn agent(args: Value, who: Value) -> Value {
    if let Some(later) = platform_notice::later_here("stack_jobs") {
        return later;
    }
    let args = args.as_object().cloned().unwrap_or_default();
    let chat = who["conv_id"].as_str().map(str::trim).unwrap_or_default().to_string();
    let action = field(&args, "action");
    match action.as_str() {
        "" | "run" => blocking(move || ask_of(&args, chat).map_or_else(|refused| refused, begin)).await,
        "list" | "result" | "cancel" => blocking(move || jobs_call(&action, &chat, &field(&args, "project"), &field(&args, "job"))).await,
        _ => refusal("forbidden", "Only the person turns a job by a clock on or off, in the Sandbox tab.".into(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::super::operations::MemJournal;
    use super::super::vm::{CancelReason, Capacity, EngineState, Health, Installer, JobResult, Recovery, Services, Storage, VmError, VmResult};
    use super::*;
    use crate::sandbox::stack_check::jobs::When;
    use std::sync::Condvar;

    /// An engine that keeps what it was asked and lists the containers that are there.
    #[derive(Default)]
    struct Eng {
        asked: Mutex<Vec<JobSpec>>,
        there: Mutex<Vec<String>>,
        code: i32,
        /// A run waits until it is cancelled.
        hangs: bool,
        cancelled: Mutex<bool>,
        bell: Condvar,
    }

    impl Commands for Eng {
        fn run(&self, _: &OperationKey, _: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            job.validate()?;
            locked(&self.asked).push(job.clone());
            let name = job.args.iter().skip_while(|a| *a != "--name").nth(1).cloned();
            match job.args[0].as_str() {
                "run" => {
                    if self.hangs {
                        locked(&self.there).extend(name);
                        let mut cancelled = locked(&self.cancelled);
                        while !*cancelled {
                            cancelled = self.bell.wait(cancelled).unwrap();
                        }
                        return Err(VmError::Cancelled(CancelReason::ByCaller));
                    }
                    // `--rm` takes it away at its end.
                    if !job.args.contains(&"--rm".to_string()) {
                        locked(&self.there).extend(name);
                    }
                    Ok(JobResult { exit_code: self.code, stdout: b"one\ntwo\n".to_vec(), stderr: Vec::new() })
                }
                "rm" => {
                    locked(&self.there).retain(|there| Some(there) != job.args.last());
                    Ok(JobResult { exit_code: 0, stdout: Vec::new(), stderr: Vec::new() })
                }
                _ => Ok(JobResult { exit_code: 0, stdout: Vec::new(), stderr: Vec::new() }),
            }
        }
        fn cancel(&self, _: &OperationKey, _: CancelReason) -> VmResult<()> {
            *locked(&self.cancelled) = true;
            self.bell.notify_all();
            Ok(())
        }
    }
    impl Health for Eng {
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
    }
    impl Storage for Eng {}
    impl Capacity for Eng {}
    impl Services for Eng {}
    impl Recovery for Eng {}
    impl Installer for Eng {}

    fn stack() -> Stack {
        Stack { chat: "chat-a".into(), name: "shop".into(), project: "ducky-1234-shop".into(), digest: "d".into(), file: "work/compose.yaml".into(), services: vec!["api".into(), "db".into()] }
    }

    /// The running copy as `stack_up` stores it.
    fn running() -> Value {
        json!({
            "name": "ducky-1234-shop",
            "services": {
                "api": {"image": "api:1", "command": ["npm", "start"], "entrypoint": null, "environment": {"DB_HOST": "db", "PATH": "/app/bin", "NONE": null},
                        "ports": [{"target": 80, "published": "8080", "host_ip": "127.0.0.1"}], "networks": {"default": null}, "mem_limit": "536870912", "cpus": 0.5,
                        "volumes": [{"type": "volume", "source": "files", "target": "/files"}, {"type": "bind", "source": "/ducky/data/chat-a/work/seed", "target": "/seed", "read_only": true}],
                        "labels": {"ducky.chat": "chat-a"}, "sysctls": {"a": "b"}},
                "db": {"image": "postgres:16", "networks": {"default": null}},
            },
            "networks": {"default": {"name": "ducky-1234-shop_default"}},
            "volumes": {"files": {"external": true, "name": "ducky-vol-chat-a.shop.files"}},
        })
    }

    fn made(command: &[&str], level: CapsLevel) -> Plan {
        plan(&stack(), &running(), "api", &command.iter().map(|w| w.to_string()).collect::<Vec<_>>(), level, "abc").unwrap()
    }

    fn after<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2).filter(|w| w[0] == flag).map(|w| w[1].as_str()).collect()
    }

    fn ops(engine: &Arc<Eng>) -> Operations {
        Operations::open(engine.clone(), Arc::new(MemJournal::default()), 2)
    }

    fn go(engine: &Arc<Eng>) -> Value {
        let ops = ops(engine);
        carry_out(&World { ops: &ops, engine: engine.as_ref(), ready: &|_, _| Ok(()) }, &stack(), "api", "abc", made(&["npm", "run", "migrate"], CapsLevel::Total), None, &|| false)
    }

    #[test]
    fn the_job_reaches_the_database_by_name() {
        let plan = made(&["npm", "run", "migrate"], CapsLevel::Total);
        assert_eq!(after(&plan.args, "--network"), ["ducky-1234-shop_default"], "the network `db` has its name on");
        assert_eq!(after(&plan.args, "--volume"), ["ducky-vol-chat-a.shop.files:/files", "/ducky/data/chat-a/work/seed:/seed:ro"]);
        assert_eq!(plan.args[plan.args.len() - 4..], ["api:1", "npm", "run", "migrate"]);
        assert_eq!(plan.env, [("DB_HOST".to_string(), "db".to_string())]);
        assert_eq!(after(&plan.args, "--env"), ["DB_HOST", "PATH=/app/bin"], "the client on the PC keeps its own PATH");
        assert!(!plan.args.iter().any(|a| a == "-p" || a.contains("8080")), "no published port");
        assert_eq!(plan.left_out, ["sysctls"]);
        // No command of its own: the service's.
        assert_eq!(made(&[], CapsLevel::Total).args.last().unwrap(), "start");
    }

    #[test]
    fn the_caps_of_the_service_apply() {
        let plan = made(&["x"], CapsLevel::Total);
        assert_eq!((after(&plan.args, "--memory"), after(&plan.args, "--cpus")), (vec!["512m"], vec!["0.5"]));
        assert!(plan.args.windows(2).any(|w| w == ["--security-opt", "no-new-privileges"]));
        assert!(after(&made(&["x"], CapsLevel::Watched).args, "--memory").is_empty());
        let db = super::plan(&stack(), &running(), "db", &[], CapsLevel::Total, "abc").unwrap();
        assert_eq!(after(&db.args, "--cpus"), ["1"], "a service that names no cores gets one");
    }

    #[test]
    fn a_job_gets_the_projects_gate_and_devices_once() {
        let mut plan = made(&["x"], CapsLevel::Total);
        let flags = ["--network", "ducky-out-a", "--device", "/dev/fuse"].map(String::from);
        allow(&mut plan, &flags);
        allow(&mut plan, &flags);
        assert_eq!((after(&plan.args, "--device"), plan.args[0].as_str()), (vec!["/dev/fuse"], "run"));
        assert_eq!(after(&plan.args, "--network"), ["ducky-out-a", "ducky-1234-shop_default"]);
        assert_eq!(plan.args.last().unwrap(), "x", "before the image, never the job's own words");
        // The rule is asked before anything is pulled or started.
        let source = include_str!("stack_jobs.rs");
        let start = &source[source.find("\nfn start(").unwrap()..];
        assert!(start.find("stacks::behind_rule(stack)").unwrap() < start.find("carry_out(").unwrap());
    }

    #[test]
    fn it_is_gone_afterwards() {
        let engine = Arc::new(Eng::default());
        let out = go(&engine);
        assert_eq!((&out["state"], &out["lines"]), (&json!("done"), &json!(2)));
        assert!(locked(&engine.there).is_empty());
        // A cancel ends Podman's client only: the container is removed by name.
        let engine = Arc::new(Eng { hangs: true, ..Eng::default() });
        let (ops, worker) = (Arc::new(ops(&engine)), engine.clone());
        let theirs = ops.clone();
        let run = std::thread::spawn(move || {
            carry_out(&World { ops: &theirs, engine: worker.as_ref(), ready: &|_, _| Ok(()) }, &stack(), "api", "abc", made(&["x"], CapsLevel::Total), None, &|| false)
        });
        let began = std::time::Instant::now();
        while locked(&engine.there).is_empty() {
            assert!(began.elapsed() < Duration::from_secs(30), "no container was made in 30 s");
            std::thread::sleep(Duration::from_millis(5));
        }
        let job = ops.list("chat-a").pop().unwrap();
        assert_eq!(job.key.0, key_of("abc", "api"));
        ops.cancel(job.id, &job.owner).unwrap();
        assert_eq!(run.join().unwrap()["state"], "cancelled");
        assert!(locked(&engine.there).is_empty());
    }

    #[test]
    fn its_exit_code_is_the_answer() {
        let out = go(&Arc::new(Eng { code: 3, ..Eng::default() }));
        assert_eq!((&out["ok"], &out["state"], &out["exit_code"], &out["output"]), (&json!(false), &json!("failed"), &json!(3), &json!("one\ntwo\n")));
        assert!(out.get("error").is_none(), "the program's own end, not Ducky's");
        assert!(go(&Arc::new(Eng { code: 125, ..Eng::default() }))["error"].is_string());
    }

    #[test]
    fn a_job_stopped_before_its_start_never_starts() {
        let engine = Arc::new(Eng::default());
        let ops = ops(&engine);
        let world = World { ops: &ops, engine: engine.as_ref(), ready: &|_, _| Ok(()) };
        assert_eq!(carry_out(&world, &stack(), "api", "abc", made(&["x"], CapsLevel::Total), None, &|| true)["state"], "cancelled");
        assert!(locked(&engine.asked).is_empty());
    }

    #[test]
    fn a_service_of_an_inactive_profile_can_run() {
        let root = std::env::temp_dir().join(format!("ducky-stack-jobs-{}", crate::api::uuid4()));
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::write(root.join("work/compose.yaml"), "services:\n  db: {image: postgres:16}\n  migrate:\n    image: api:1\n    command: [npm, run, migrate]\n    profiles: [tools]\n    depends_on: [db]\n").unwrap();
        // Compose leaves out what no active profile has.
        let resolve = |file: &Path, project: &str| {
            let mut doc: Value = serde_norway::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
            doc["services"].as_object_mut().unwrap().retain(|_, s| s.get("profiles").is_none());
            doc["services"]["migrate"]["volumes"] = json!([{"type": "volume", "source": "files", "target": "/f"}, {"type": "volume", "source": "own", "target": "/o"}]);
            doc["name"] = json!(project);
            doc["networks"] = json!({"default": {"name": format!("{project}_default"), "ipam": {}}});
            doc["volumes"] = json!({"files": {"name": format!("{project}_files")}, "own": {"name": format!("{project}_own")}});
            Ok::<_, String>(doc.to_string())
        };
        let fresh = read_fresh(&resolve, &stack(), &running(), &root, &[], Some("migrate")).unwrap();
        let (model, needs) = fresh.model.unwrap();
        assert_eq!(needs, ["db"]);
        let plan = plan(&stack(), &model, "migrate", &[], CapsLevel::Total, "abc").unwrap();
        assert_eq!(plan.args[plan.args.len() - 4..], ["api:1", "npm", "run", "migrate"]);
        assert_eq!(after(&plan.args, "--network"), ["ducky-1234-shop_default"]);
        assert_eq!(after(&plan.args, "--volume"), ["ducky-vol-chat-a.shop.files:/f", "ducky-vol-chat-a.shop.own:/o"], "the stack's own data");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_tab_reads_copies_caps_and_fixed_ports() {
        assert_eq!(service_rows(&running()), [
            json!({"name": "api", "copies": 1, "memory_mb": 512, "fixed_port": "8080"}),
            json!({"name": "db", "copies": 1, "memory_mb": null, "fixed_port": null}),
        ]);
    }

    #[test]
    fn a_command_line_is_words() {
        assert_eq!(words(r#"npm run "a b" 'c "d"' e\ f"#).unwrap(), ["npm", "run", "a b", "c \"d\"", "e f"]);
        assert_eq!(words(r#"sh -c "echo \"hi\" \n" ''"#).unwrap(), ["sh", "-c", r#"echo "hi" \n"#, ""]);
        assert!(words("say 'hi").is_err());
        assert!(words("  ").unwrap().is_empty());
    }

    // ---- the clock

    const T0: u64 = 1_700_000_000; // 22:13:20 UTC

    fn import(cron: &str, missed_one: bool) -> Job {
        Job { name: "import".into(), times: vec![When { cron: cron.into(), local: false, missed_one }], manual: true, needs: Vec::new(), model: json!({"services": {"import": {"image": "api:1", "command": ["npm", "run", "import"]}}}), binds: Vec::new() }
    }

    fn on(cron: &str, missed_one: bool) -> (Clock, PathBuf) {
        let path = std::env::temp_dir().join(format!("ducky-clock-{}.json", crate::api::uuid4()));
        let clock = Clock::open(path.clone()).unwrap();
        clock.allow("chat-a", "shop", import(cron, missed_one), "f1".into(), T0).unwrap();
        (clock, path)
    }

    fn same(_: &Clocked) -> Option<String> {
        Some("f1".into())
    }

    #[test]
    fn a_job_runs_at_its_time() {
        let (clock, path) = on("*/15 * * * *", false);
        let due = |now| clock.tick(now, &same, &|_| true).len();
        assert_eq!(due(T0 + 60), 0);
        assert_eq!(due(T0 + 100), 1, "22:15");
        assert_eq!(due(T0 + 115), 0, "once in its minute");
        assert_eq!(due(T0 + 1_000), 1, "22:30");
        // Ducky was closed over a time, and it is no time now: left out, or once when the file asks.
        let (closed, other) = on("0 3 * * *", false);
        assert!(closed.tick(T0 + 40_000, &same, &|_| true).is_empty());
        let (kept, third) = on("0 3 * * *", true);
        assert_eq!(kept.tick(T0 + 40_000, &same, &|_| true).len(), 1);
        assert!(kept.tick(T0 + 40_015, &same, &|_| true).is_empty());
        // The yes and the next time outlive a restart.
        assert_eq!(Clock::open(path.clone()).unwrap().get("chat-a", "shop", "import"), clock.get("chat-a", "shop", "import"));
        for path in [path, other, third] {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn two_runs_never_overlap() {
        let (clock, path) = on("* * * * *", false);
        let row = clock.get("chat-a", "shop", "import").unwrap();
        let ran = clock.run(&row, T0, |row| {
            assert!(!clock.run(row, T0 + 60, |_| unreachable!()));
            assert_eq!(clock.listed("chat-a", "shop", std::slice::from_ref(&row.job), "f1")[0]["running"], true);
            json!({"state": "failed", "exit_code": 2, "seconds": 12})
        });
        assert!(ran);
        let last = clock.get("chat-a", "shop", "import").unwrap().last.unwrap();
        assert_eq!((last.at, last.exit_code, last.seconds), (T0, Some(2), 12));
        assert!(clock.run(&row, T0 + 120, |_| json!({"state": "done", "exit_code": 0})), "free again");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_changed_schedule_asks_again() {
        let (clock, path) = on("* * * * *", false);
        let job = import("*/5 * * * *", false);
        let shown = &clock.listed("chat-a", "shop", std::slice::from_ref(&job), "f2")[0];
        assert_eq!((&shown["on"], &shown["changed"], &shown["next"]), (&json!(false), &json!(true), &Value::Null));
        assert!(clock.tick(T0 + 60, &|_| Some("f2".into()), &|_| true).is_empty());
        clock.allow("chat-a", "shop", job.clone(), "f2".into(), T0 + 60).unwrap();
        let shown = &clock.listed("chat-a", "shop", &[job], "f2")[0];
        assert_eq!((&shown["on"], &shown["changed"], &shown["when"]), (&json!(true), &json!(false), &json!("every 5 minutes")));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_stopped_stack_runs_nothing() {
        let (clock, path) = on("* * * * *", false);
        assert!(clock.tick(T0 + 60, &same, &|_| false).is_empty(), "stopped");
        assert!(clock.tick(T0 + 120, &|_| None, &|_| true).is_empty(), "taken down");
        clock.turn_off("chat-a", "shop", "import").unwrap();
        assert!(clock.tick(T0 + 180, &same, &|_| unreachable!()).is_empty(), "turned off");
        let _ = std::fs::remove_file(path);
    }
}
