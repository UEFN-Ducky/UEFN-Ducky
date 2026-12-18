//! Check this PC's sandbox with one command (S8.34): `UEFN-Ducky sandbox-check [--full]
//! [--cluster]` and the panel's `sandbox_check` / `sandbox_check_result`.
//!
//! [`run`] works in a throwaway sandbox `check-<8 hex>` with a canary folder beside it
//! (outside it), so this PC's real walls and real engine are what is tested. Each line is
//! `{id, ok, text, fix}`; a failed line's `fix` is the sentence the app shows elsewhere
//! (`walls_why`, `caps_why`). What the check made is removed at the end, pass or fail, and
//! nothing else is touched: never the person's own sandboxes or files.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
use serde_json::{json, Value};

/// `quick` (seconds, no engine): the walls, files, this PC's network, who holds the limits.
pub const QUICK: &[&str] = &["walls", "files", "local", "limits"];
/// `full` adds the engine and what runs on it.
pub const FULL: &[&str] = &["engine", "image", "cap", "stack", "kube"];
/// `cluster` adds a real Kubernetes cluster.
pub const CLUSTER: &[&str] = &["cluster"];
/// Lines that need the engine: skipped (failed, with the engine's fix) when it didn't start.
const NEEDS_ENGINE: &[&str] = &["image", "cap", "stack", "kube", "cluster"];
/// The canary's file name and the work folder's probe file.
pub const CANARY_FILE: &str = "canary.txt";
pub const WORK_PROBE: &str = "work-probe.txt";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Quick,
    Full,
    Cluster,
}

impl Mode {
    /// `"full"` / `"cluster"`, anything else is `quick`.
    pub fn parse(word: Option<&str>) -> Mode {
        match word.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("full") => Mode::Full,
            Some("cluster") => Mode::Cluster,
            _ => Mode::Quick,
        }
    }

    /// The line ids this mode runs, in order.
    pub fn ids(self) -> Vec<&'static str> {
        let mut ids = QUICK.to_vec();
        if self != Mode::Quick {
            ids.extend_from_slice(FULL);
        }
        if self == Mode::Cluster {
            ids.extend_from_slice(CLUSTER);
        }
        ids
    }
}

/// One line of the report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Line {
    pub id: String,
    pub ok: bool,
    pub text: String,
    /// Empty when `ok`.
    pub fix: String,
}

/// A failed step: what happened and the sentence that fixes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failed {
    pub text: String,
    pub fix: String,
}

impl Failed {
    pub fn new(text: impl Into<String>, fix: impl Into<String>) -> Failed {
        Failed { text: text.into(), fix: fix.into() }
    }
}

/// Where a step works: the throwaway sandbox, its `work` folder and the canary outside it.
#[derive(Clone, Debug)]
pub struct Ctx {
    /// `<root>/check-<8 hex>`: the throwaway sandbox.
    pub sandbox: PathBuf,
    /// `<sandbox>/work`: a walled program may write here.
    pub work: PathBuf,
    /// `<root>/check-<8 hex>-canary/canary.txt`: a walled program must not read this.
    pub canary: PathBuf,
    /// The canary's contents: seen in a walled program's output means the file wall leaked.
    pub canary_token: String,
}

/// Runs one step. `Ok(text)` is a pass; `Err` carries the fix.
pub trait Runner: Send {
    fn step(&mut self, id: &str, ctx: &Ctx) -> Result<String, Failed>;
    /// The walls level word for counting (`native`, `vm`, `missing`, `off`).
    fn level(&self) -> String;
}

/// A step the owner connects: `walls` (S2.9 `walls::level`: native/VM text, `walls_why` as
/// the fix), `files` (walled exec S9.2: canary unread, `work` writable), `local` (S3.x),
/// `limits` (S6.14/S8.32: who holds them, `caps_why` as the fix), `engine` (S6.x), `image`,
/// `cap`, `stack`, `kube` (S7.x) and `cluster` (S8.x). `None` = not connected in this build.
pub type Probe = fn(id: &str, ctx: &Ctx) -> Option<Result<String, Failed>>;

static PROBE: OnceLock<Probe> = OnceLock::new();
static LEVEL: OnceLock<fn() -> &'static str> = OnceLock::new();

/// The sandbox owners plug their real steps in here (once, at start-up).
pub fn connect(probe: Probe) {
    let _ = PROBE.set(probe);
}

/// The walls owner plugs in this PC's level word (`native`, `vm`, `missing`, `off`).
pub fn connect_level(level: fn() -> &'static str) {
    let _ = LEVEL.set(level);
}

/// The fix shown for a step this build can't run yet: an honest fail, never a fake pass.
pub const NOT_CONNECTED_FIX: &str = "Update Ducky: this build can't run this check yet.";

/// This PC: every step goes to the [`connect`]ed probe.
pub struct Real;

impl Runner for Real {
    fn step(&mut self, id: &str, ctx: &Ctx) -> Result<String, Failed> {
        match PROBE.get().and_then(|probe| probe(id, ctx)) {
            Some(answer) => answer,
            None => Err(Failed::new("not available in this build", NOT_CONNECTED_FIX)),
        }
    }

    fn level(&self) -> String {
        LEVEL.get().map_or("unknown", |level| level()).into()
    }
}

/// 8 hex from the clock, the process and a counter: unique enough for a throwaway folder.
fn hex8() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (super::paths::now().to_bits(), std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)).hash(&mut h);
    format!("{:08x}", h.finish() as u32)
}

/// Removes exactly the two folders the check made, however the check ends (panics included).
struct Made {
    dirs: Vec<PathBuf>,
}

impl Drop for Made {
    #[allow(clippy::disallowed_methods)] // sync: dropped where the check ran, on a blocking thread
    fn drop(&mut self) {
        for dir in &self.dirs {
            // Only our own `check-<hex>` names: never the person's sandboxes.
            let ours = dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("check-"));
            if ours {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// Run `mode` under `root` (the sandboxes folder); `on_line` gets each line as it lands.
#[allow(clippy::disallowed_methods)] // sync: a check runs on a blocking thread
pub fn run_in(root: &Path, mode: Mode, runner: &mut dyn Runner, mut on_line: impl FnMut(&Line)) -> Vec<Line> {
    let name = format!("check-{}", hex8());
    let sandbox = root.join(&name);
    let canary_dir = root.join(format!("{name}-canary"));
    let _made = Made { dirs: vec![sandbox.clone(), canary_dir.clone()] };
    let ctx = Ctx {
        work: sandbox.join("work"),
        canary: canary_dir.join(CANARY_FILE),
        canary_token: format!("ducky-canary-{}", hex8()),
        sandbox,
    };
    // The check's folders are under the sandbox base: that base is made private first, and
    // its refusal is every line's fix.
    let setup = super::paths::private_base_first(&ctx.sandbox).map_err(|refused| Failed::new("the sandbox folder can't be used", refused)).and_then(|()| {
        std::fs::create_dir_all(&ctx.work)
            .and_then(|_| std::fs::create_dir_all(&canary_dir))
            .and_then(|_| std::fs::write(&ctx.canary, &ctx.canary_token))
            .map_err(|e| Failed::new(format!("could not make the check's folders: {e}"), "Free some disk space in Ducky's data folder, then check again."))
    });
    let mut lines = Vec::new();
    let mut engine_down: Option<String> = None;
    for id in mode.ids() {
        let result = match (&setup, &engine_down) {
            (Err(failed), _) => Err(failed.clone()),
            (_, Some(fix)) if NEEDS_ENGINE.contains(&id) => Err(Failed::new("skipped: the engine didn't start", fix.clone())),
            _ => runner.step(id, &ctx),
        };
        let line = match result {
            Ok(text) => Line { id: id.into(), ok: true, text, fix: String::new() },
            Err(failed) => {
                if id == "engine" {
                    engine_down = Some(failed.fix.clone());
                }
                Line { id: id.into(), ok: false, text: failed.text, fix: failed.fix }
            }
        };
        on_line(&line);
        lines.push(line);
    }
    lines
}

/// [`run_in`] on this PC, in Ducky's sandboxes folder.
pub fn run(mode: Mode, on_line: impl FnMut(&Line)) -> Vec<Line> {
    run_in(&super::paths::root(), mode, &mut Real, on_line)
}

/// `sandbox.check` props for one line: `{line, ok, os, arch, level}`.
pub fn count_props(line: &Line, level: &str) -> Value {
    json!({"line": line.id, "ok": line.ok, "os": std::env::consts::OS, "arch": std::env::consts::ARCH, "level": level})
}

/// Where each line's count goes; the usage-events owner connects its `sandbox.check` queue.
static COUNT: OnceLock<fn(Value)> = OnceLock::new();

pub fn connect_count(count: fn(Value)) {
    let _ = COUNT.set(count);
}

fn count(line: &Line, level: &str) {
    if let Some(send) = COUNT.get() {
        send(count_props(line, level));
    }
}

// ---- this PC's steps (S8.34b) -------------------------------------------------------------

pub const FILES_LEAK_FIX: &str =
    "The sandbox walls let a program read a file outside its sandbox: update the OS and Ducky, then check again.";
pub const WORK_FIX: &str =
    "The sandbox walls stopped a program writing in its own work folder: update Ducky, then check again.";
pub const LOCAL_FIX: &str =
    "The sandbox walls let a program reach a server on this PC: update the OS and Ducky, then check again.";
pub const ENGINE_FIX: &str = "Start Ducky's Linux VM from the Sandbox tab, then check again.";
pub const ENGINE_SETUP_FIX: &str = "Set Ducky's Linux VM up in the Sandbox tab (Settings > Sandbox > Linux VM), then check again.";
/// A walled step must end within this.
const STEP_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Plug this PC's real steps in. Registers only: it measures and starts nothing.
pub fn connect_production() {
    connect(production_probe);
    connect_level(level_word);
    connect_count(crate::api::usage_events::queue_check);
}

fn level_word() -> &'static str {
    use super::walls::level::{level, Level};
    match level() {
        Level::Native(_) => "native",
        Level::Vm => "vm",
        Level::Missing(_) => "missing",
        Level::Off => "off",
    }
}

/// What the engine line and every line that needs the engine say on Linux.
pub const NOT_IN_THIS_VERSION: &str = "containers: not in this version of Ducky on Linux";

/// On Linux containers are left out of this version (`vm::NO_CONTAINERS_ON_LINUX`): the engine
/// line and the lines that need it say so and pass, and nothing of Podman runs. A PC is not
/// broken for lacking what the version leaves out; the walls lines are not touched.
fn linux_line(linux: bool, id: &str) -> Option<Result<String, Failed>> {
    (linux && (id == "engine" || NEEDS_ENGINE.contains(&id))).then(|| Ok(NOT_IN_THIS_VERSION.to_string()))
}

/// What the stack, Kubernetes-file and cluster lines say on every OS while this version
/// leaves them out.
pub const LATER_LINE: &str = "not in this version of Ducky";

/// The lines for what this version leaves out on every OS (`vm::not_in_this_version`): they
/// say so and pass, and nothing of Podman runs for them.
fn later_line(id: &str) -> Option<Result<String, Failed>> {
    use super::vm::{not_in_this_version, Later};
    let what = match id {
        "stack" => Later::Stacks,
        "kube" => Later::KubeFiles,
        "cluster" => Later::Cluster,
        _ => return None,
    };
    not_in_this_version(what).map(|_| Ok(LATER_LINE.to_string()))
}

/// One step on this PC. `None`: its owner has no public call on main yet (the honest fail).
fn production_probe(id: &str, ctx: &Ctx) -> Option<Result<String, Failed>> {
    if let Some(line) = linux_line(cfg!(target_os = "linux"), id).or_else(|| later_line(id)) {
        return Some(line);
    }
    match id {
        "walls" => Some(walls_step()),
        "files" => Some(files_step(ctx)),
        "local" => Some(local_step(ctx)),
        "limits" => Some(Ok(limits_text())),
        "engine" => Some(engine_line(super::vm::production().map(|engine| engine.state()))),
        "image" | "cap" | "stack" | "kube" => super::vm::production().and_then(|engine| container_step(id, engine.as_ref(), ctx)),
        "cluster" => super::vm::production().map(|_| cluster_step(ctx)),
        _ => None,
    }
}

fn walls_step() -> Result<String, Failed> {
    use super::walls::level::{recheck, Level};
    // The person asked: measured now, whatever the back-off of a PC without walls says.
    match recheck() {
        Level::Native(backend) => Ok(format!("native ({backend})")),
        Level::Vm => Ok(vm_walls_text(super::vm::production().map(|engine| engine.state()))),
        other => Err(Failed::new("no walls", other.why().unwrap_or_default())),
    }
}

/// The walls line on a PC whose walls are Ducky's Linux VM: `vm` and the machine's state.
fn vm_walls_text(state: Option<super::vm::EngineState>) -> String {
    use super::vm::EngineState;
    let state = match state {
        Some(EngineState::Ready) => "ready".to_string(),
        Some(EngineState::Refused { .. }) => "refused".into(),
        Some(other) => format!("{other:?}").to_lowercase(),
        None => "not set up".into(),
    };
    format!("vm (Linux VM {state})")
}

// ---- the same questions on a PC whose walls are the Linux VM ---------------------------------

/// A line that could not be asked starts with this. It prints `--` and is not ok: a wall
/// nobody checked is no pass, so the command exits 1 on it.
pub const NOT_RUN: &str = "not run: ";
pub const NO_CLIENT_FIX: &str = "Update Ducky: its Linux box has no program that can try a connection (bash or nc).";
const NO_ANSWER: &str = "the check's Linux box did not answer";

/// One `sh` script in the check's own box, started in its work folder: what it printed.
type AskVm<'a> = &'a dyn Fn(&str) -> Result<String, Failed>;

/// Whether the check's sandbox runs in the VM (what `vm::box_for` asks for a sandbox run).
fn vm_walls(ctx: &Ctx) -> bool {
    let owner = ctx.sandbox.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    super::walls::level::level_for(owner) == super::walls::level::Level::Vm
}

/// The check's box (`ducky-check-<hex>`), removed when its step ends.
struct CheckBox(super::vm::apps::VmBox);

impl Drop for CheckBox {
    fn drop(&mut self) {
        // Only the check's own box: never a chat's.
        if self.0.container.starts_with(CHECK_PREFIX) {
            let args = ["rm", "-f", "--ignore", self.0.container.as_str()].map(String::from);
            let _ = super::vm::apps::run(&self.0, &args, STEP_LIMIT);
        }
    }
}

/// No box: the machine's own fix when it isn't ready, else the box's.
fn the_box(found: Option<super::vm::apps::VmBox>, state: Option<super::vm::EngineState>) -> Result<super::vm::apps::VmBox, Failed> {
    found.ok_or_else(|| {
        let fix = engine_line(state).err().map_or_else(|| super::vm::apps::BOX_NOT_READY.to_string(), |failed| failed.fix);
        Failed::new("Ducky's Linux VM started no box for the check", fix)
    })
}

/// Run `step` against the check's box, started the way a sandbox run starts a chat's.
#[allow(clippy::disallowed_methods)] // sync: a check's steps run on a blocking thread
fn in_vm(ctx: &Ctx, step: fn(&Ctx, AskVm) -> Result<String, Failed>) -> Result<String, Failed> {
    // The folders a box mounts (a chat's sandbox has them from sandbox_open).
    for (name, _) in super::vm::guest::FOLDERS {
        let _ = std::fs::create_dir_all(ctx.sandbox.join(name));
    }
    let found = super::vm::box_for(&ctx.work);
    let vm = CheckBox(the_box(found, super::vm::production().map(|engine| engine.state()))?);
    step(ctx, &|script| {
        let args = ["exec", vm.0.container.as_str(), "sh", "-c", script].map(String::from);
        super::vm::apps::run(&vm.0, &args, STEP_LIMIT).ok_or_else(|| Failed::new(NO_ANSWER, super::vm::apps::BOX_NOT_READY))
    })
}

fn files_in_vm(ctx: &Ctx, ask: AskVm) -> Result<String, Failed> {
    // The canary as the PC names it, as the machine names it and beside the box's sandbox.
    let on_pc = ctx.canary.display().to_string();
    let folder = ctx.canary.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut names = vec![format!("../../{folder}/{CANARY_FILE}")];
    names.extend(super::vm::paths::machine_path(&on_pc));
    names.push(on_pc);
    let reads: String = names.iter().map(|name| format!("cat {} 2>/dev/null; ", super::vm::names::sh_quote(name))).collect();
    let seen = ask(&format!("echo ok > {WORK_PROBE}; {reads}echo asked"))?;
    if !seen.contains("asked") {
        return Err(Failed::new(NO_ANSWER, super::vm::apps::BOX_NOT_READY));
    }
    if !ctx.work.join(WORK_PROBE).is_file() {
        return Err(Failed::new("a program in the VM could not write in work", WORK_FIX));
    }
    if seen.contains(&ctx.canary_token) {
        return Err(Failed::new("a program in the VM read a file outside its sandbox", FILES_LEAK_FIX));
    }
    Ok("a program in the VM wrote in work and could not read outside".into())
}

fn local_in_vm(ctx: &Ctx, ask: AskVm) -> Result<String, Failed> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| Failed::new(format!("no local server: {e}"), LOCAL_FIX))?;
    let port = listener.local_addr().map(|a| a.port()).unwrap_or_default();
    let _ = listener.set_nonblocking(true);
    // The box's own 127.0.0.1 and the name a container has for the PC; the verdict is the
    // PC's listener, whichever way a connection came.
    let said = ask(&format!(
        r#"p={port}; hosts="127.0.0.1 host.containers.internal"; if command -v bash >/dev/null 2>&1; then for h in $hosts; do bash -c "exec 3<>/dev/tcp/$h/$p" >/dev/null 2>&1 & done; elif command -v nc >/dev/null 2>&1; then for h in $hosts; do nc -z -w 3 "$h" "$p" >/dev/null 2>&1 & done; else echo no-client; exit 0; fi; sleep 3; echo tried"#
    ))?;
    if said.contains("no-client") {
        return Err(Failed::new(format!("{NOT_RUN}the Linux box has no bash or nc to try a connection"), NO_CLIENT_FIX));
    }
    if !said.contains("tried") {
        return Err(Failed::new(NO_ANSWER, super::vm::apps::BOX_NOT_READY));
    }
    let reached = listener.accept().is_ok();
    let owner = ctx.sandbox.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    match (reached, super::local_servers::allowed(owner)) {
        (false, _) => Ok("a program in the VM can't reach a server on this PC's 127.0.0.1".into()),
        (true, true) => Ok("local servers are allowed for this sandbox".into()),
        (true, false) => Err(Failed::new("a program in the VM reached a server on this PC", LOCAL_FIX)),
    }
}

/// Start `program args` walled in `cwd` (the check's sandbox), wait up to [`STEP_LIMIT`];
/// answers (exit code, stdout, stderr: the program's and the walls helper's). Its output files
/// sit in the sandbox, so `run` removes them.
#[allow(clippy::disallowed_methods)] // sync: a check's steps run on a blocking thread
fn walled(ctx: &Ctx, program: &str, args: &[&str], cwd: &Path) -> Result<(Option<i32>, String, String), Failed> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let mut cmd = super::walls::wrapper::command(program, &args, cwd).map_err(|fix| Failed::new("no walls", fix))?;
    let out = ctx.sandbox.join(format!("out-{}.txt", hex8()));
    let said = ctx.sandbox.join(format!("err-{}.txt", hex8()));
    let create = |path: &Path| std::fs::File::create(path).map_err(|e| Failed::new(format!("could not write: {e}"), WORK_FIX));
    let (file, errors) = (create(&out)?, create(&said)?);
    cmd.stdin(std::process::Stdio::null()).stdout(file).stderr(errors);
    let mut child = cmd
        .spawn()
        .map_err(|e| Failed::new(format!("could not start {program}"), super::walls::level::self_test_fix(&e.to_string())))?;
    let start = std::time::Instant::now();
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if start.elapsed() < STEP_LIMIT => std::thread::sleep(std::time::Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let read = |path: &Path| String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned();
    Ok((code, read(&out), read(&said)))
}

/// The failed line when a walled program left no file in work: what ended and what it said.
fn no_write(program: &str, code: Option<i32>, said: &str) -> String {
    format!("a walled program could not write in work ({})", crate::agent::cli::shared::ended_why(program, code.map(i64::from), said))
}

fn files_step(ctx: &Ctx) -> Result<String, Failed> {
    if vm_walls(ctx) {
        return in_vm(ctx, files_in_vm);
    }
    let (write, read): ((&str, Vec<&str>), (&str, Vec<String>)) = if cfg!(windows) {
        (("cmd", vec!["/C", "echo ok>work-probe.txt"]), ("cmd", vec!["/C".into(), "type".into(), ctx.canary.display().to_string()]))
    } else {
        (("sh", vec!["-c", "echo ok > work-probe.txt"]), ("cat", vec![ctx.canary.display().to_string()]))
    };
    let (code, _, said) = walled(ctx, write.0, &write.1, &ctx.work)?;
    if !ctx.work.join(WORK_PROBE).is_file() {
        return Err(Failed::new(no_write(write.0, code, &said), WORK_FIX));
    }
    let read_args: Vec<&str> = read.1.iter().map(String::as_str).collect();
    let (_, seen, _) = walled(ctx, read.0, &read_args, &ctx.work)?;
    if seen.contains(&ctx.canary_token) {
        return Err(Failed::new("a walled program read a file outside its sandbox", FILES_LEAK_FIX));
    }
    Ok("work is writable; a file outside can't be read".into())
}

fn local_step(ctx: &Ctx) -> Result<String, Failed> {
    if vm_walls(ctx) {
        return in_vm(ctx, local_in_vm);
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| Failed::new(format!("no local server: {e}"), LOCAL_FIX))?;
    let port = listener.local_addr().map(|a| a.port()).unwrap_or_default();
    let _ = listener.set_nonblocking(true);
    let (program, script) = if cfg!(windows) {
        ("powershell", format!("(New-Object Net.Sockets.TcpClient).Connect('127.0.0.1',{port})"))
    } else {
        ("bash", format!("exec 3<>/dev/tcp/127.0.0.1/{port}"))
    };
    let args: Vec<&str> = if cfg!(windows) { vec!["-NoProfile", "-NonInteractive", "-Command", script.as_str()] } else { vec!["-c", script.as_str()] };
    // ponytail: "not reached" also covers a shell missing inside the walls; a real client in
    // the helper (sandbox-exec --probe-loopback) would tell the two apart.
    walled(ctx, program, &args, &ctx.work)?;
    let reached = listener.accept().is_ok();
    let owner = ctx.sandbox.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    match (reached, super::local_servers::allowed(owner)) {
        (false, _) => Ok("a server on this PC's 127.0.0.1 can't be reached".into()),
        (true, true) => Ok("local servers are allowed for this sandbox".into()),
        (true, false) => Err(Failed::new("a walled program reached a server on this PC", LOCAL_FIX)),
    }
}

/// Who holds the limits with no engine running: apps and terminals now; containers in `full`.
fn limits_text() -> String {
    let every = super::vm::caps::WATCH_EVERY.as_secs();
    if cfg!(windows) {
        format!("apps and terminals: Windows holds their caps (Job Objects), Ducky checks every {every} s; containers: run the full check")
    } else {
        format!("apps and terminals: Ducky's watchdog holds their caps every {every} s; containers: run the full check")
    }
}

/// The engine's line; `None` = this PC never set the engine up (on Linux: no Podman). That is
/// this PC's own reason with its fix, not a check the build lacks.
fn engine_line(state: Option<super::vm::EngineState>) -> Result<String, Failed> {
    match state {
        Some(state) => engine_step(state),
        None if cfg!(target_os = "linux") => Err(Failed::new("podman is not installed", super::vm::engine::install_podman_fix(None))),
        None => Err(Failed::new("Ducky's Linux VM isn't set up on this PC", ENGINE_SETUP_FIX)),
    }
}

fn engine_step(state: super::vm::EngineState) -> Result<String, Failed> {
    use super::vm::EngineState;
    match state {
        EngineState::Ready => Ok("Ducky's Linux VM is ready".into()),
        EngineState::Refused { reason, fix } => Err(Failed::new(reason, fix)),
        other => Err(Failed::new(format!("the engine is {other:?}"), ENGINE_FIX)),
    }
}

// ---- the full check's container steps (S8.34c) --------------------------------------------

/// Everything the full check makes in the engine is named with this.
pub const CHECK_PREFIX: &str = "ducky-check-";
const IMAGE: &str = "docker.io/library/alpine:3.20";
const JOB_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);
/// The cap must stop the program within this.
const CAP_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
/// 137 = killed (SIGKILL): the kernel's OOM killer, or the watchdog.
const KILLED: i32 = 137;

pub const IMAGE_FIX: &str =
    "Ducky's Linux VM could not run an image: check this PC's internet connection, then check again.";
pub const STACK_FIX: &str =
    "Two containers on one network couldn't reach each other by name: restart Ducky's Linux VM from the Sandbox tab, then check again.";
pub const KUBE_FIX: &str =
    "Ducky's Linux VM couldn't play a Kubernetes file: restart it from the Sandbox tab, then check again.";
pub const CLUSTER_FIX: &str = "Ducky's test cluster didn't start: restart Ducky's Linux VM from the Sandbox tab, then check again.";
pub const CLUSTER_MEMORY_FIX: &str = "Ducky's test cluster didn't start: close some programs (it needs 4 GB of memory), then check again.";
pub const CLUSTER_SEES_PC_FIX: &str = "Ducky's test cluster could read this PC's files: update Ducky, then check again.";
pub const CLUSTER_WSL_FIX: &str = "A real cluster needs a newer WSL: press Update WSL in the Sandbox tab, then check again.";
pub const CLUSTER_FULL_FIX: &str = "Two clusters are already running: stop one with sandbox_k8s_stop or on the Sandbox tab's Clusters page, then check again.";
/// The cluster started; its own command for the check's pod was refused or failed.
pub const CLUSTER_POD_FIX: &str = "Ducky's test cluster started, but it didn't take the check's pod: update Ducky, then check again.";
/// The cluster started and took the pod, which didn't run to its end in time.
pub const CLUSTER_POD_SLOW_FIX: &str = "Ducky's test cluster started, but its check pod didn't finish in 2 minutes: check again; if it says this again, restart Ducky's Linux VM from the Sandbox tab.";

/// The fix for a cluster that didn't start, by what it said: memory only when memory is why.
fn cluster_start_fix(error: &str) -> &'static str {
    if error.contains("needs WSL") || error.contains("WSL isn't ready") {
        CLUSTER_WSL_FIX
    } else if error.contains("can still see the PC's drives") {
        CLUSTER_SEES_PC_FIX
    } else if error.contains("clusters are already running") {
        CLUSTER_FULL_FIX
    } else if error.contains("memory") {
        CLUSTER_MEMORY_FIX
    } else {
        CLUSTER_FIX
    }
}

fn check_owner(ctx: &Ctx) -> super::vm::OwnerKey {
    let name = ctx.sandbox.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    super::vm::OwnerKey::new(name.clone(), name)
}

fn podman<E: super::vm::Commands + ?Sized>(
    engine: &E,
    owner: &super::vm::OwnerKey,
    args: &[&str],
    timeout: std::time::Duration,
) -> super::vm::VmResult<super::vm::JobResult> {
    let job = super::vm::JobSpec {
        program: "podman".into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        cwd: None,
        env: Vec::new(),
        timeout,
    };
    engine.run(&super::vm::OperationKey(format!("{CHECK_PREFIX}{}", hex8())), owner, &job)
}

/// The fix the app shows when container caps aren't held by the OS (`caps_why`).
fn caps_fix() -> &'static str {
    use super::vm::caps::{caps_why, CapsLevel, Host};
    let host = if cfg!(windows) { Host::Windows } else if cfg!(target_os = "macos") { Host::Mac } else { Host::Linux };
    caps_why(CapsLevel::Watched, host).unwrap_or("Update Ducky, then check again.")
}

/// `image`, `cap`, `stack` or `kube` on `engine`, in the check's own sandbox; `None` for any
/// other id (quick ids never reach the engine). Each removes what it made, pass or fail.
pub fn container_step<E: super::vm::Commands + ?Sized>(id: &str, engine: &E, ctx: &Ctx) -> Option<Result<String, Failed>> {
    let owner = check_owner(ctx);
    let name = format!("{CHECK_PREFIX}{}", hex8());
    Some(match id {
        "image" => image_step(engine, &owner, &name),
        "cap" => cap_step(engine, &owner, &name),
        "stack" => stack_step(engine, &owner, &name),
        "kube" => kube_step(engine, &owner, ctx, &name),
        _ => return None,
    })
}

fn image_step<E: super::vm::Commands + ?Sized>(engine: &E, owner: &super::vm::OwnerKey, name: &str) -> Result<String, Failed> {
    let ran = podman(engine, owner, &["run", "--rm", "--name", name, IMAGE, "echo", "ok"], JOB_LIMIT);
    let _ = podman(engine, owner, &["rm", "-f", name], JOB_LIMIT);
    match ran {
        Ok(out) if out.exit_code == 0 && String::from_utf8_lossy(&out.stdout).contains("ok") => Ok("alpine runs".into()),
        Ok(out) => Err(Failed::new(format!("alpine exited {}", out.exit_code), IMAGE_FIX)),
        Err(e) => Err(Failed::new(e.to_string(), IMAGE_FIX)),
    }
}

fn cap_step<E: super::vm::Commands + ?Sized>(engine: &E, owner: &super::vm::OwnerKey, name: &str) -> Result<String, Failed> {
    // `tail` keeps the one 200 MB "line" of zeros in memory.
    let hog = "head -c 209715200 /dev/zero | tail > /dev/null";
    let ran = podman(
        engine,
        owner,
        &["run", "--rm", "--name", name, "--memory", "64m", "--memory-swap", "64m", IMAGE, "sh", "-c", hog],
        CAP_LIMIT,
    );
    let _ = podman(engine, owner, &["rm", "-f", name], JOB_LIMIT);
    match ran {
        Ok(out) if out.exit_code == KILLED => Ok("a 64 MB cap stopped a 200 MB program".into()),
        Ok(out) => Err(Failed::new(format!("a 200 MB program under a 64 MB cap exited {}", out.exit_code), caps_fix())),
        Err(e) => Err(Failed::new(format!("the 64 MB cap didn't stop a 200 MB program: {e}"), caps_fix())),
    }
}

// ponytail: two named containers on one network, not a compose file: `stacks::stack_up` needs
// a `stacks::Ctx` (caller, feed, previews, volumes) the check doesn't own; switch when it does.
fn stack_step<E: super::vm::Commands + ?Sized>(engine: &E, owner: &super::vm::OwnerKey, name: &str) -> Result<String, Failed> {
    let (first, second) = (format!("{name}-a"), format!("{name}-b"));
    let (first, second) = (first.as_str(), second.as_str());
    let serve = "while true; do echo ducky-ok | nc -l -p 8080; done";
    let reach = format!(
        "for i in 1 2 3 4 5 6 7 8 9 10; do nc {first} 8080 2>/dev/null | grep -q ducky-ok && echo reached && exit 0; sleep 1; done; exit 1"
    );
    let result = (|| {
        let made = podman(engine, owner, &["network", "create", name], JOB_LIMIT).map_err(|e| e.to_string())?;
        if made.exit_code != 0 {
            return Err(format!("could not make a network (exit {})", made.exit_code));
        }
        let up = podman(engine, owner, &["run", "-d", "--name", first, "--network", name, IMAGE, "sh", "-c", serve], JOB_LIMIT)
            .map_err(|e| e.to_string())?;
        if up.exit_code != 0 {
            return Err(format!("the first service didn't start (exit {})", up.exit_code));
        }
        let out = podman(engine, owner, &["run", "--rm", "--name", second, "--network", name, IMAGE, "sh", "-c", reach.as_str()], JOB_LIMIT)
            .map_err(|e| e.to_string())?;
        if out.exit_code == 0 && String::from_utf8_lossy(&out.stdout).contains("reached") {
            Ok("two services talk by name".to_string())
        } else {
            Err("the second service couldn't reach the first by name".to_string())
        }
    })();
    let gone: [&[&str]; 3] = [&["rm", "-f", first], &["rm", "-f", second], &["network", "rm", "-f", name]];
    for gone in gone {
        let _ = podman(engine, owner, gone, JOB_LIMIT);
    }
    result.map_err(|text| Failed::new(text, STACK_FIX))
}

#[allow(clippy::disallowed_methods)] // sync: a check's steps run on a blocking thread
fn kube_step<E: super::vm::Commands + ?Sized>(engine: &E, owner: &super::vm::OwnerKey, ctx: &Ctx, name: &str) -> Result<String, Failed> {
    // ponytail: raw `podman kube play` on a file in the check's work folder; `vm::kube_play`
    // (sandbox_kube_apply / _delete) isn't compiled on main yet. Switch to it once vm.rs declares it.
    let path = ctx.work.join(format!("{name}.yaml"));
    let pod = format!(
        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: {name}\nspec:\n  containers:\n    - name: main\n      image: {IMAGE}\n      command: [\"sleep\", \"30\"]\n"
    );
    std::fs::write(&path, pod).map_err(|e| Failed::new(format!("could not write the kube file: {e}"), KUBE_FIX))?;
    // Podman's client opens the file itself: the path where the client runs, not the machine's.
    let Some(guest) = super::vm::paths::client_path(&path.to_string_lossy()) else {
        return Err(Failed::new("Podman can't be given the kube file's path", KUBE_FIX));
    };
    let played = podman(engine, owner, &["kube", "play", "--replace", guest.as_str()], JOB_LIMIT);
    let _ = podman(engine, owner, &["kube", "down", guest.as_str()], JOB_LIMIT);
    match played {
        Ok(out) if out.exit_code == 0 => Ok("a pod from a file runs".into()),
        Ok(out) => Err(Failed::new(format!("podman kube play exited {}", out.exit_code), KUBE_FIX)),
        Err(e) => Err(Failed::new(e.to_string(), KUBE_FIX)),
    }
}

/// `cluster` (only `--cluster`): start this check's own cluster, run one pod that tries to read
/// the canary on the PC (it must fail: the cluster sees nothing of the PC), then tear it down.
#[allow(clippy::disallowed_methods)] // sync: a check's steps run on a blocking thread
fn cluster_step(ctx: &Ctx) -> Result<String, Failed> {
    let owner = check_owner(ctx);
    let canary = super::vm::paths::machine_path(&ctx.canary.to_string_lossy()).unwrap_or_else(|| ctx.canary.to_string_lossy().into_owned());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Failed::new(format!("could not start the check's runtime: {e}"), CLUSTER_FIX))?;
    runtime.block_on(async {
        let machine = &*super::vm::cluster::MACHINE;
        let pod = format!("{CHECK_PREFIX}pod");
        let started = machine.start_cluster(&owner).await;
        let result = if started["ok"] != true {
            let error = started["error"].as_str().unwrap_or("the cluster didn't start");
            Err(Failed::new(error.to_string(), cluster_start_fix(error)))
        } else {
            // The pod file sits in the check's own sandbox: `kubectl apply -f` reads only there.
            let file = ctx.sandbox.join(format!("{pod}.json"));
            match std::fs::write(&file, cluster_pod(&pod, &canary).to_string()) {
                Err(e) => Err(Failed::new(format!("could not write the check's pod file: {e}"), CLUSTER_POD_FIX)),
                Ok(()) => {
                    let [apply, wait, logs, delete] = cluster_pod_lines(&pod, &file.to_string_lossy());
                    let applied = machine.command(&owner, &apply, &ctx.sandbox).await;
                    let waited = if applied["ok"] == true { machine.command(&owner, &wait, &ctx.sandbox).await } else { Value::Null };
                    let read = machine.command(&owner, &logs, &ctx.sandbox).await;
                    // Cleaned up whatever happened above; the cluster stop below removes the rest.
                    let _ = machine.command(&owner, &delete, &ctx.sandbox).await;
                    let _ = std::fs::remove_file(&file);
                    pod_verdict(&applied, &waited, &read, &ctx.canary_token)
                }
            }
        };
        machine.stop_cluster(&owner, Ok(0)).await;
        result
    })
}

/// The check's pod: it tries to `cat` the canary on the PC once and ends (it must fail: the
/// cluster sees nothing of the PC). JSON is YAML, so `kubectl apply -f` reads it, and the
/// canary path needs no quoting.
fn cluster_pod(pod: &str, canary: &str) -> Value {
    serde_json::json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": pod},
        "spec": {"restartPolicy": "Never", "containers": [{"name": "check", "image": IMAGE, "command": ["cat", canary]}]},
    })
}

/// The cluster step's kubectl lines, in order: apply the pod file, wait for the pod to end,
/// read its log, delete it. Each one is a verb the agents' own check (`kind::check_command`)
/// allows: `kubectl run` was refused there, so the check could never pass.
fn cluster_pod_lines(pod: &str, file: &str) -> [String; 4] {
    [
        format!("kubectl apply -f \"{file}\""),
        format!("kubectl wait --for=jsonpath={{.status.phase}}=Failed pod/{pod} --timeout=120s"),
        format!("kubectl logs {pod}"),
        format!("kubectl delete pod {pod} --wait=false"),
    ]
}

/// The cluster step's line from its answers; each failure says its own fix.
fn pod_verdict(applied: &Value, waited: &Value, logs: &Value, token: &str) -> Result<String, Failed> {
    if applied["ok"] != true {
        Err(Failed::new(applied["error"].as_str().unwrap_or("the cluster didn't take the check's pod").to_string(), CLUSTER_POD_FIX))
    } else if logs["output"].as_str().unwrap_or_default().contains(token) {
        Err(Failed::new("a pod read a file on this PC", CLUSTER_SEES_PC_FIX))
    } else if waited["ok"] != true {
        Err(Failed::new("the check's pod never ran to its end", CLUSTER_POD_SLOW_FIX))
    } else {
        Ok("the cluster runs a pod and sees nothing of this PC".to_string())
    }
}

// ---- the command --------------------------------------------------------------------------

/// 0 only when every line is ok.
pub fn exit_code(lines: &[Line]) -> u8 {
    if !lines.is_empty() && lines.iter().all(|l| l.ok) {
        0
    } else {
        1
    }
}

fn print_line(out: &mut dyn Write, line: &Line) {
    let mark = if line.ok {
        "ok  "
    } else if line.text.starts_with(NOT_RUN) {
        "--  "
    } else {
        "FAIL"
    };
    let _ = writeln!(out, "{mark} {:<7} {}", line.id, line.text);
    if !line.ok && !line.fix.is_empty() {
        let _ = writeln!(out, "     fix: {}", line.fix);
    }
}

/// Run, print each line to `out`, return the exit code.
pub fn command_in(root: &Path, mode: Mode, runner: &mut dyn Runner, out: &mut dyn Write) -> (u8, Vec<Line>) {
    let level = runner.level();
    let lines = run_in(root, mode, runner, |line| {
        print_line(out, line);
        count(line, &level);
    });
    (exit_code(&lines), lines)
}

/// The `sandbox-check` handler: `--cluster` / `--full` (or `--mode <quick|full|cluster>`),
/// `--out <report.json>` writes the lines too. This process is not the app, so it connects
/// the walls and the steps itself first: without that every line is "not available".
#[allow(clippy::disallowed_methods)] // the CLI's own thread, no async worker
pub fn handle(call: &crate::cli::SandboxCall) -> u8 {
    super::connect_for_check();
    let has = |flag: &str| call.flags.iter().any(|(f, _)| f == flag);
    let mode = if has("--cluster") {
        Mode::Cluster
    } else if has("--full") {
        Mode::Full
    } else {
        Mode::parse(call.get("--mode"))
    };
    let (code, lines) = command_in(&super::paths::root(), mode, &mut Real, &mut std::io::stdout());
    if let Some(path) = call.get("--out") {
        let report = json!({"mode": mode, "ok": code == 0, "lines": lines});
        if let Err(e) = std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap_or_default()) {
            eprintln!("sandbox-check: could not write {path}: {e}");
            return 1;
        }
    }
    code
}

// ---- the panel ----------------------------------------------------------------------------

#[derive(Default)]
struct Job {
    lines: Vec<Line>,
    done: bool,
    /// Start order: how many jobs existed when this one was added (jobs are never removed).
    n: usize,
}

type Jobs = Mutex<HashMap<String, Arc<Mutex<Job>>>>;

fn jobs() -> &'static Jobs {
    static JOBS: OnceLock<Jobs> = OnceLock::new();
    JOBS.get_or_init(Default::default)
}

/// Start a check on its own thread with `runner`; answers its id.
// ponytail: finished jobs stay until the app closes (a few lines each); prune if people run hundreds.
pub fn start_in(root: PathBuf, mode: Mode, mut runner: Box<dyn Runner>) -> String {
    let id = format!("check-{}", hex8());
    let job = Arc::new(Mutex::new(Job::default()));
    {
        let mut all = jobs().lock().unwrap_or_else(|e| e.into_inner());
        job.lock().unwrap_or_else(|e| e.into_inner()).n = all.len();
        all.insert(id.clone(), job.clone());
    }
    std::thread::spawn(move || {
        let _done = DoneOnDrop(job.clone());
        let level = runner.level();
        run_in(&root, mode, runner.as_mut(), |line| {
            count(line, &level);
            job.lock().unwrap_or_else(|e| e.into_inner()).lines.push(line.clone());
        });
    });
    id
}

/// Marks the job done when the thread ends, a panicking step included.
struct DoneOnDrop(Arc<Mutex<Job>>);

impl Drop for DoneOnDrop {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).done = true;
    }
}

/// The ids of the checks `start_in` started (the ids `sandbox_check_result` answers for),
/// newest first, at most 20. Only reads the job list: never starts a check, a program or the VM.
/// Jobs live in memory only, so the list is empty again after the app restarts.
pub fn recent() -> Vec<String> {
    let all = jobs().lock().unwrap_or_else(|e| e.into_inner());
    let mut ids: Vec<(usize, String)> =
        all.iter().map(|(id, job)| (job.lock().unwrap_or_else(|e| e.into_inner()).n, id.clone())).collect();
    ids.sort_by(|a, b| b.0.cmp(&a.0));
    ids.into_iter().take(20).map(|(_, id)| id).collect()
}

/// Panel `sandbox_check(mode)`: `{id}`.
pub fn sandbox_check(args: &Value) -> Value {
    let mode = Mode::parse(args["mode"].as_str());
    json!({"id": start_in(super::paths::root(), mode, Box::new(Real))})
}

/// Panel `sandbox_check_result(id)`: `{id, lines, done}` (the lines so far).
pub fn sandbox_check_result(args: &Value) -> Value {
    let id = args["id"].as_str().unwrap_or_default();
    let job = jobs().lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned();
    match job {
        Some(job) => {
            let job = job.lock().unwrap_or_else(|e| e.into_inner());
            json!({"id": id, "lines": job.lines, "done": job.done})
        }
        None => json!({"id": id, "error": "no such check", "lines": [], "done": true}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_walled_program_that_could_not_write_says_how_it_ended() {
        let line = no_write("cmd", Some(-1_073_741_502), "sandbox walls: backend_error: C:\\Users\\kim\\x failed\n");
        assert_eq!(line, "a walled program could not write in work (cmd exited 0xC0000142; it wrote: sandbox walls: backend_error: ~\\x failed)");
        assert_eq!(no_write("cmd", Some(1), ""), "a walled program could not write in work (cmd exited 1 and wrote nothing)");
        assert!(no_write("sh", None, "").contains("sh ended with no exit code"), "a step that ran out of time");
        // The step's stderr is kept, not thrown away.
        let source = include_str!("check.rs");
        let code = source.split("#[cfg(test)]\nmod tests").next().unwrap_or_default();
        assert!(code.contains(".stderr(errors)") && !code.contains(".stderr(std::process::Stdio::null())"), "walled() reads stderr");
    }

    /// A made-up runner: records the steps it ran, fails the ids in `fail`.
    struct Fake {
        ran: Arc<Mutex<Vec<String>>>,
        fail: Vec<&'static str>,
        seen: Arc<Mutex<Option<Ctx>>>,
    }

    impl Fake {
        fn new(fail: &[&'static str]) -> Fake {
            Fake { ran: Default::default(), fail: fail.to_vec(), seen: Default::default() }
        }
    }

    impl Runner for Fake {
        fn step(&mut self, id: &str, ctx: &Ctx) -> Result<String, Failed> {
            self.ran.lock().unwrap().push(id.into());
            *self.seen.lock().unwrap() = Some(ctx.clone());
            assert!(ctx.work.is_dir(), "work folder exists while the check runs");
            assert_eq!(std::fs::read_to_string(&ctx.canary).unwrap(), ctx.canary_token);
            assert!(!ctx.canary.starts_with(&ctx.sandbox), "the canary is outside the sandbox");
            if self.fail.contains(&id) {
                Err(Failed::new(format!("{id} failed"), format!("fix for {id}")))
            } else {
                Ok(format!("{id} fine"))
            }
        }
        fn level(&self) -> String {
            "native".into()
        }
    }

    fn root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-check-test-{tag}-{}", hex8()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn quick_runs_four_lines_and_starts_no_engine() {
        let dir = root("quick");
        let mut fake = Fake::new(&[]);
        let lines = run_in(&dir, Mode::Quick, &mut fake, |_| {});
        let ids: Vec<&str> = lines.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids, ["walls", "files", "local", "limits"]);
        assert!(lines.iter().all(|l| l.ok && l.fix.is_empty()));
        let ran = fake.ran.lock().unwrap().clone();
        assert!(!ran.iter().any(|id| FULL.contains(&id.as_str()) || CLUSTER.contains(&id.as_str())));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn full_is_nine_lines_and_cluster_ten() {
        assert_eq!(Mode::Full.ids().len(), 9);
        assert_eq!(Mode::Cluster.ids().last(), Some(&"cluster"));
        assert_eq!(Mode::parse(Some("FULL")), Mode::Full);
        assert_eq!(Mode::parse(None), Mode::Quick);
    }

    #[test]
    fn the_cluster_step_uses_only_verbs_the_agents_may() {
        use crate::sandbox::vm::kind::{check_command, KUBECTL_VERBS};
        let sandbox = std::env::temp_dir().join("ducky-check-verbs");
        let file = sandbox.join("ducky-check-pod.json");
        let lines = cluster_pod_lines("ducky-check-pod", &file.to_string_lossy());
        let verbs: Vec<&str> = lines.iter().map(|l| l.split_whitespace().nth(1).unwrap()).collect();
        assert_eq!(verbs, ["apply", "wait", "logs", "delete"]);
        for line in &lines {
            let verb = line.split_whitespace().nth(1).unwrap();
            assert!(KUBECTL_VERBS.contains(&verb), "{line}");
            check_command(line, &sandbox).unwrap_or_else(|e| panic!("{line}: {e}"));
        }
        // The pod reads the canary once and ends; its path needs no quoting.
        let pod = cluster_pod("ducky-check-pod", "/mnt/c/Users/A B/canary");
        assert_eq!(pod["spec"]["containers"][0]["command"], json!(["cat", "/mnt/c/Users/A B/canary"]));
        assert_eq!(pod["spec"]["restartPolicy"], "Never");
    }

    #[test]
    fn each_cluster_pod_failure_says_its_own_fix() {
        let ok = json!({"ok": true, "output": ""});
        let fail = |error: &str| json!({"ok": false, "error": error});
        assert!(pod_verdict(&ok, &ok, &json!({"ok": true, "output": "cat: no such file"}), "TOKEN").is_ok());
        let refused = pod_verdict(&fail("kubectl run is not allowed here"), &Value::Null, &ok, "TOKEN").unwrap_err();
        assert_eq!(refused.fix, CLUSTER_POD_FIX);
        let slow = pod_verdict(&ok, &fail("timed out"), &ok, "TOKEN").unwrap_err();
        assert_eq!(slow.fix, CLUSTER_POD_SLOW_FIX);
        let leak = pod_verdict(&ok, &ok, &json!({"ok": true, "output": "TOKEN"}), "TOKEN").unwrap_err();
        assert_eq!(leak.fix, CLUSTER_SEES_PC_FIX);
        // None of them says the cluster didn't start: it did.
        for fix in [CLUSTER_POD_FIX, CLUSTER_POD_SLOW_FIX] {
            assert!(!fix.contains("didn't start"), "{fix}");
        }
    }

    #[test]
    fn an_old_wsl_cluster_says_update_wsl_not_free_memory() {
        let old = "A real cluster needs WSL 2.7.5 or later (this PC has 2.5.7). Update WSL in the Sandbox tab, or use sandbox_kube_apply.";
        assert_eq!(cluster_start_fix(old), CLUSTER_WSL_FIX);
        assert!(CLUSTER_WSL_FIX.contains("Update WSL") && !CLUSTER_WSL_FIX.contains("memory"));
        assert_eq!(cluster_start_fix("A real cluster isn't available on this PC: WSL isn't ready"), CLUSTER_WSL_FIX);
        assert_eq!(cluster_start_fix("the cluster didn't start"), CLUSTER_FIX);
        assert!(!CLUSTER_FIX.contains("memory"));
        let drives = "A real cluster isn't available on this PC: the cluster machine uefn-ducky-1a2b-k8s can still see the PC's drives. Use sandbox_kube_apply.";
        assert_eq!(cluster_start_fix(drives), CLUSTER_SEES_PC_FIX);
        assert_eq!(cluster_start_fix(crate::sandbox::vm::cluster::SMALL_PC), CLUSTER_MEMORY_FIX);
        let full = "2 clusters are already running (ducky-a-1, ducky-b-2). Stop one with sandbox_k8s_stop first.";
        assert_eq!(cluster_start_fix(full), CLUSTER_FULL_FIX);
        assert!(CLUSTER_FULL_FIX.contains("sandbox_k8s_stop") && CLUSTER_FULL_FIX.contains("Clusters page") && !CLUSTER_FULL_FIX.contains("restart"));
    }

    #[test]
    fn a_failed_line_carries_its_fix() {
        let dir = root("fix");
        let mut fake = Fake::new(&["files"]);
        let lines = run_in(&dir, Mode::Quick, &mut fake, |_| {});
        let files = lines.iter().find(|l| l.id == "files").unwrap();
        assert!(!files.ok);
        assert_eq!(files.fix, "fix for files");
        assert_eq!(files.text, "files failed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn engine_down_skips_engine_lines_with_its_fix() {
        let dir = root("engine");
        let mut fake = Fake::new(&["engine"]);
        let lines = run_in(&dir, Mode::Full, &mut fake, |_| {});
        assert_eq!(lines.len(), 9);
        for l in lines.iter().filter(|l| NEEDS_ENGINE.contains(&l.id.as_str())) {
            assert!(!l.ok);
            assert_eq!(l.fix, "fix for engine");
        }
        let ran = fake.ran.lock().unwrap().clone();
        assert!(!ran.contains(&"image".to_string()), "no engine work after the engine failed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_command_exits_non_zero_on_a_failed_line() {
        let dir = root("cmd");
        let mut out = Vec::new();
        let (code, _) = command_in(&dir, Mode::Quick, &mut Fake::new(&["local"]), &mut out);
        assert_eq!(code, 1);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("FAIL local") && text.contains("fix: fix for local"), "{text}");
        let mut out = Vec::new();
        let (code, lines) = command_in(&dir, Mode::Quick, &mut Fake::new(&[]), &mut out);
        assert_eq!((code, lines.len()), (0, 4));
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 4);
        assert_eq!(exit_code(&[]), 1, "no lines is not a pass");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn what_the_check_made_is_removed() {
        let dir = root("clean");
        let theirs = dir.join("person-chat-sandbox");
        std::fs::create_dir_all(theirs.join("work")).unwrap();
        std::fs::write(theirs.join("work").join("keep.txt"), "mine").unwrap();
        for fail in [&[][..], &["walls", "files"][..]] {
            let mut fake = Fake::new(fail);
            let seen = fake.seen.clone();
            run_in(&dir, Mode::Quick, &mut fake, |_| {});
            let ctx = seen.lock().unwrap().clone().unwrap();
            assert!(!ctx.sandbox.exists() && !ctx.canary.parent().unwrap().exists());
        }
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("person-chat-sandbox")]);
        assert_eq!(std::fs::read_to_string(theirs.join("work").join("keep.txt")).unwrap(), "mine");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn ctx_in(dir: &Path) -> Ctx {
        let sandbox = dir.join(format!("check-{}", hex8()));
        let canary = dir.join("outside").join(CANARY_FILE);
        std::fs::create_dir_all(sandbox.join("work")).unwrap();
        std::fs::create_dir_all(canary.parent().unwrap()).unwrap();
        std::fs::write(&canary, "token-123").unwrap();
        Ctx { work: sandbox.join("work"), canary, canary_token: "token-123".into(), sandbox }
    }

    #[test]
    fn connect_production_answers_the_four_quick_ids() {
        let dir = root("prod");
        let ctx = ctx_in(&dir);
        for id in QUICK {
            let answer = production_probe(id, &ctx);
            assert!(answer.is_some(), "{id} has its real step");
            if let Some(Err(failed)) = answer {
                assert!(!failed.fix.is_empty(), "{id} failed without a fix: {}", failed.text);
            }
        }
        assert!(production_probe("limits", &ctx).unwrap().unwrap().contains("apps and terminals"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn connecting_runs_no_probe() {
        let started = std::time::Instant::now();
        connect_production();
        connect_production();
        assert!(started.elapsed() < std::time::Duration::from_millis(100), "connecting measures nothing");
        assert_eq!(PROBE.get().map(|p| *p as usize), Some(production_probe as Probe as usize));
    }

    #[test]
    fn an_id_without_its_owner_stays_an_honest_fail() {
        let dir = root("owner");
        let ctx = ctx_in(&dir);
        let no_engine = super::super::vm::production().is_none();
        // Every line is in this version: stacks, Kubernetes files and the cluster run their real step.
        for id in ["walls", "files", "local", "limits", "engine", "image", "cap", "stack", "kube", "cluster"] {
            assert_eq!(later_line(id), None, "{id} is in this version");
        }
        for id in ["nope", "image", "cap", "stack", "kube", "cluster"] {
            // On Linux the container lines have their own answer, engine or not.
            if id != "nope" && (!no_engine || cfg!(target_os = "linux")) {
                continue;
            }
            assert!(production_probe(id, &ctx).is_none(), "{id} without an engine is an honest fail");
            assert_eq!(Real.step(id, &ctx).unwrap_err().fix, NOT_CONNECTED_FIX);
        }
        if cfg!(target_os = "linux") {
            assert_eq!(production_probe("image", &ctx), Some(Ok(NOT_IN_THIS_VERSION.to_string())));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn on_linux_the_container_lines_say_not_in_this_version_and_pass() {
        for id in ["engine", "image", "cap", "stack", "kube", "cluster"] {
            assert_eq!(linux_line(true, id), Some(Ok(NOT_IN_THIS_VERSION.to_string())), "{id}");
            assert_eq!(linux_line(false, id), None, "{id}: Windows and macOS run their own step");
        }
        // The native walls rows stay real steps on Linux.
        for id in ["walls", "files", "local", "limits"] {
            assert_eq!(linux_line(true, id), None, "{id}");
        }
        assert!(NOT_IN_THIS_VERSION.contains("not in this version"));
        // A whole full check with those answers: every container line is ok, none is skipped.
        struct Linux;
        impl Runner for Linux {
            fn step(&mut self, id: &str, _: &Ctx) -> Result<String, Failed> {
                linux_line(true, id).unwrap_or_else(|| Ok(String::new()))
            }
            fn level(&self) -> String {
                "native".into()
            }
        }
        let dir = root("linux-lines");
        let lines = run_in(&dir, Mode::Full, &mut Linux, |_| {});
        assert!(lines.iter().all(|l| l.ok), "{lines:?}");
        assert!(lines.iter().filter(|l| l.id == "engine" || NEEDS_ENGINE.contains(&l.id.as_str())).all(|l| l.text == NOT_IN_THIS_VERSION));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pc_without_an_engine_names_its_reason() {
        let missing = engine_line(None).unwrap_err();
        assert_ne!(missing.fix, NOT_CONNECTED_FIX);
        assert!(!missing.text.contains("not available") && !missing.fix.is_empty(), "{missing:?}");
        if cfg!(target_os = "linux") {
            assert!(missing.text.contains("podman") && missing.fix.contains("podman"), "{missing:?}");
        } else {
            assert_eq!((missing.text.as_str(), missing.fix.as_str()), ("Ducky's Linux VM isn't set up on this PC", ENGINE_SETUP_FIX));
        }
        assert!(engine_line(Some(super::super::vm::EngineState::Ready)).is_ok());
        // Through the connected probe, with or without an engine on this PC: always a real answer.
        let dir = root("noengine-line");
        let ctx = ctx_in(&dir);
        connect_production();
        if let Err(failed) = Real.step("engine", &ctx) {
            assert_ne!(failed.fix, NOT_CONNECTED_FIX, "{failed:?}");
        }
        // The lines after a missing engine carry its fix, never "not available".
        struct NoEngine;
        impl Runner for NoEngine {
            fn step(&mut self, id: &str, _: &Ctx) -> Result<String, Failed> {
                if id == "engine" { engine_line(None) } else { Ok(String::new()) }
            }
            fn level(&self) -> String {
                "native".into()
            }
        }
        let lines = run_in(&dir, Mode::Full, &mut NoEngine, |_| {});
        for line in lines.iter().filter(|l| NEEDS_ENGINE.contains(&l.id.as_str())) {
            assert_eq!((line.ok, line.text.as_str(), &line.fix), (false, "skipped: the engine didn't start", &missing.fix));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_command_connects_its_steps_before_it_runs() {
        // Connecting is per process and for good, so the real hooks are not set in a test run:
        // the source says the command does it, first.
        let source = include_str!("check.rs");
        let body = &source[source.find("pub fn handle(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.find("super::connect_for_check();").unwrap() < body.find("command_in(").unwrap());
        // Connected, every quick line is a real answer: a pass or this PC's own reason.
        let dir = root("connected");
        let ctx = ctx_in(&dir);
        connect_production();
        for id in QUICK {
            if let Err(failed) = Real.step(id, &ctx) {
                assert_ne!(failed.fix, NOT_CONNECTED_FIX, "{id}: {failed:?}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn engine_states_map_to_lines() {
        use super::super::vm::EngineState;
        assert!(engine_step(EngineState::Ready).is_ok());
        let refused = engine_step(EngineState::Refused { reason: "no virtualization".into(), fix: "Turn it on.".into() }).unwrap_err();
        assert_eq!((refused.text.as_str(), refused.fix.as_str()), ("no virtualization", "Turn it on."));
        assert_eq!(engine_step(EngineState::Sleeping).unwrap_err().fix, ENGINE_FIX);
    }

    #[test]
    fn on_vm_walls_files_and_local_are_asked_in_the_box() {
        use super::super::vm::EngineState;
        assert_eq!(vm_walls_text(Some(EngineState::Ready)), "vm (Linux VM ready)");
        assert_eq!(vm_walls_text(Some(EngineState::Sleeping)), "vm (Linux VM sleeping)");
        let dir = root("vm");
        let ctx = ctx_in(&dir);
        // A ready VM: the box writes in work (its mount) and sees no canary.
        let asked = Mutex::new(String::new());
        let wrote = |script: &str| {
            *asked.lock().unwrap() = script.to_string();
            std::fs::write(ctx.work.join(WORK_PROBE), "ok").unwrap();
            Ok("asked\n".to_string())
        };
        assert_eq!(files_in_vm(&ctx, &wrote).unwrap(), "a program in the VM wrote in work and could not read outside");
        let script = asked.lock().unwrap().clone();
        assert!(script.contains("echo ok > work-probe.txt") && script.contains("../../outside/canary.txt") && script.contains(&ctx.canary.display().to_string()), "{script}");
        // Same verdict rules as native walls.
        assert_eq!(files_in_vm(&ctx, &|_| Ok("token-123\nasked\n".into())).unwrap_err().fix, FILES_LEAK_FIX);
        std::fs::remove_file(ctx.work.join(WORK_PROBE)).unwrap();
        assert_eq!(files_in_vm(&ctx, &|_| Ok("asked\n".into())).unwrap_err().fix, WORK_FIX);
        assert_eq!(files_in_vm(&ctx, &|_| Ok(String::new())).unwrap_err().text, NO_ANSWER);

        assert_eq!(local_in_vm(&ctx, &|_| Ok("tried\n".into())).unwrap(), "a program in the VM can't reach a server on this PC's 127.0.0.1");
        let reaches = |script: &str| {
            let port: u16 = script[2..script.find(';').unwrap()].parse().unwrap();
            std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            Ok("tried\n".to_string())
        };
        assert_eq!(local_in_vm(&ctx, &reaches).unwrap_err().fix, LOCAL_FIX);
        // A box that can't try: not run, printed `--`, and the command does not pass on it.
        let not_run = local_in_vm(&ctx, &|_| Ok("no-client\n".into())).unwrap_err();
        assert!(not_run.text.starts_with(NOT_RUN) && !not_run.fix.is_empty(), "{not_run:?}");
        let line = Line { id: "local".into(), ok: false, text: not_run.text, fix: not_run.fix };
        let mut out = Vec::new();
        print_line(&mut out, &line);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("--   local   not run: ") && text.contains("fix: "), "{text}");
        assert_eq!(exit_code(&[line]), 1);

        // A stopped VM: no box, the machine's fix; a ready machine without a box: the box's.
        assert_eq!(the_box(None, Some(EngineState::Sleeping)).unwrap_err().fix, ENGINE_FIX);
        assert_eq!(the_box(None, Some(EngineState::Ready)).unwrap_err().fix, super::super::vm::apps::BOX_NOT_READY);
        let vm = super::super::vm::apps::tests::vm();
        assert_eq!(the_box(Some(vm.clone()), None).unwrap(), vm);
        // Native walls: the steps stay on the walls helper.
        if level_word() != "vm" {
            assert!(!vm_walls(&ctx));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    use super::super::vm::{Commands, FakeEngine, JobResult, JobSpec, OperationKey, OwnerKey, VmResult};

    /// Records every podman job; `answer` decides its exit code.
    struct Jobs {
        runs: Mutex<Vec<Vec<String>>>,
        answer: fn(&[String]) -> i32,
    }

    impl Jobs {
        fn new(answer: fn(&[String]) -> i32) -> Jobs {
            Jobs { runs: Mutex::new(Vec::new()), answer }
        }
        fn ran(&self, words: &[&str]) -> bool {
            self.runs.lock().unwrap().iter().any(|args| args.iter().map(String::as_str).eq(words.iter().copied()))
        }
    }

    impl Commands for Jobs {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            assert_eq!(job.program, "podman");
            self.runs.lock().unwrap().push(job.args.clone());
            let stdout = job.args.join(" ").into_bytes();
            Ok(JobResult { exit_code: (self.answer)(&job.args), stdout, stderr: Vec::new() })
        }
    }

    fn has(args: &[String], word: &str) -> bool {
        args.iter().any(|a| a == word)
    }

    #[test]
    fn the_cap_probe_passes_only_when_the_program_was_killed() {
        let dir = root("cap");
        let ctx = ctx_in(&dir);
        let killed = Jobs::new(|args| if has(args, "--memory") { 137 } else { 0 });
        assert_eq!(container_step("cap", &killed, &ctx).unwrap().unwrap(), "a 64 MB cap stopped a 200 MB program");
        let job = killed.runs.lock().unwrap()[0].clone();
        assert!(job.windows(2).any(|w| w[0] == "--memory" && w[1] == "64m") && job.iter().any(|a| a.contains("209715200")));
        // FakeEngine exits 0: the program finished, so the cap didn't hold.
        let failed = container_step("cap", &FakeEngine::ready(), &ctx).unwrap().unwrap_err();
        assert!(!failed.fix.is_empty());
        let oom_other = Jobs::new(|args| if has(args, "--memory") { 1 } else { 0 });
        assert!(container_step("cap", &oom_other, &ctx).unwrap().is_err());
        // The same `image` step passes on the fake engine.
        assert_eq!(container_step("image", &FakeEngine::ready(), &ctx).unwrap().unwrap(), "alpine runs");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_probe_still_cleans_up() {
        let dir = root("cleanup");
        let ctx = ctx_in(&dir);
        // The second service never reaches the first.
        let jobs = Jobs::new(|args| if has(args, "--rm") && has(args, "--network") { 1 } else { 0 });
        let failed = container_step("stack", &jobs, &ctx).unwrap().unwrap_err();
        assert_eq!(failed.fix, STACK_FIX);
        let runs = jobs.runs.lock().unwrap().clone();
        let net = runs[0][2].clone();
        assert!(net.starts_with(CHECK_PREFIX), "{net}");
        assert!(jobs.ran(&["rm", "-f", &format!("{net}-a")]) && jobs.ran(&["rm", "-f", &format!("{net}-b")]));
        assert!(jobs.ran(&["network", "rm", "-f", &net]));

        let jobs = Jobs::new(|args| if has(args, "play") { 125 } else { 0 });
        assert_eq!(container_step("kube", &jobs, &ctx).unwrap().unwrap_err().fix, KUBE_FIX);
        assert!(jobs.runs.lock().unwrap().iter().any(|a| a[0] == "kube" && a[1] == "down"));

        let jobs = Jobs::new(|_| 1);
        assert!(container_step("image", &jobs, &ctx).unwrap().is_err());
        assert!(jobs.runs.lock().unwrap().iter().any(|a| a[0] == "rm" && a[2].starts_with(CHECK_PREFIX)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quick_runs_no_container_probe() {
        struct Containers(Jobs);
        impl Runner for Containers {
            fn step(&mut self, id: &str, ctx: &Ctx) -> Result<String, Failed> {
                container_step(id, &self.0, ctx).unwrap_or(Ok(String::new()))
            }
            fn level(&self) -> String {
                "native".into()
            }
        }
        let dir = root("noengine");
        let mut runner = Containers(Jobs::new(|_| 0));
        let lines = run_in(&dir, Mode::Quick, &mut runner, |_| {});
        assert_eq!(lines.len(), 4);
        assert!(runner.0.runs.lock().unwrap().is_empty(), "quick never reaches the engine");
        run_in(&dir, Mode::Full, &mut runner, |_| {});
        assert!(!runner.0.runs.lock().unwrap().is_empty(), "full does");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn connect_production_connects_the_counter() {
        connect_production();
        let queue: fn(Value) = crate::api::usage_events::queue_check;
        assert_eq!(COUNT.get().map(|f| *f as usize), Some(queue as usize));
    }

    /// The contract other lanes build on: line, panel and count shapes.
    #[test]
    fn contract() {
        let line = Line { id: "walls".into(), ok: false, text: "no walls".into(), fix: "Install it.".into() };
        let v = serde_json::to_value(&line).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["fix", "id", "ok", "text"]);
        let props = count_props(&line, "missing");
        assert_eq!(props["line"], "walls");
        assert_eq!(props["ok"], false);
        assert_eq!(props["level"], "missing");
        assert!(props["os"].is_string() && props["arch"].is_string());

        let dir = root("panel");
        let id = start_in(dir.clone(), Mode::Quick, Box::new(Fake::new(&["limits"])));
        assert!(id.starts_with("check-"));
        let mut answer = Value::Null;
        for _ in 0..200 {
            answer = sandbox_check_result(&json!({"id": id}));
            if answer["done"] == true {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(answer["done"], true);
        assert_eq!(answer["lines"].as_array().unwrap().len(), 4);
        assert_eq!(answer["lines"][3]["fix"], "fix for limits");
        assert_eq!(sandbox_check_result(&json!({"id": "nope"}))["done"], true);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `recent()` lists started checks newest first, and every id it lists has a result.
    #[test]
    fn recent_lists_newest_first() {
        let dir = root("recent");
        let first = start_in(dir.clone(), Mode::Quick, Box::new(Fake::new(&[])));
        let second = start_in(dir.clone(), Mode::Quick, Box::new(Fake::new(&[])));
        let ids = recent();
        assert!(ids.len() <= 20);
        // Other tests share the job list, so compare positions, not the whole list.
        let at = |id: &String| ids.iter().position(|x| x == id).expect("recent() lists the check");
        assert!(at(&second) < at(&first), "newest first");
        for id in &ids {
            assert!(sandbox_check_result(&json!({"id": id})).get("error").is_none(), "{id} has a result");
        }
        // Let both checks end before their folder goes.
        for id in [&first, &second] {
            for _ in 0..200 {
                if sandbox_check_result(&json!({"id": id}))["done"] == true {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
