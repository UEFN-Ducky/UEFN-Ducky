//! Check this PC's sandbox with one command (S8.34): `UEFN-Ducky sandbox-check [--full]
//! [--cluster]` and the panel's `sandbox_check` / `sandbox_check_result`.
//!
//! [`run`] works in a throwaway sandbox `check-<8 hex>` with a canary folder beside it
//! (outside it), so this PC's real walls and real engine are what is tested. Each line is
//! `{id, ok, text, fix}`; a failed line's `fix` is the sentence the app shows elsewhere
//! (`walls_why`, `caps_why`). What the check made is removed at the end, pass or fail, and
//! nothing else is touched: never the person's own sandboxes or files.
//!
//! After the mode's lines come this PC's own ([`pc_lines`]): the internet, a proxy, the clock,
//! the disk and what else gets in a sandbox's way. A line Ducky can repair names its repair
//! ([`repair_of`]); `sandbox_check(mode="fix:<repair>")` runs it as a job of one line.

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
    /// The lines about this PC itself, after the mode's own.
    fn pc(&mut self) -> Vec<Line> {
        Vec::new()
    }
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

/// The dashboard's check: [`Real`]'s steps and this PC's own lines. The command keeps to the
/// steps: its exit code judges the sandbox, not somebody's internet.
struct Dashboard;

impl Runner for Dashboard {
    fn step(&mut self, id: &str, ctx: &Ctx) -> Result<String, Failed> {
        Real.step(id, ctx)
    }

    fn level(&self) -> String {
        Real.level()
    }

    fn pc(&mut self) -> Vec<Line> {
        pc_lines(&Pc::read())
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
    for line in runner.pc() {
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
/// The check is about the PC, so its steps run in the shared machine.
fn production_probe(id: &str, ctx: &Ctx) -> Option<Result<String, Failed>> {
    if let Some(line) = later_line(id) {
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

/// The engine's line; `None` = this PC never set the engine up: a PC that can't run the VM
/// (Linux without KVM or QEMU) says why with its fix, any other says to set it up. That is
/// this PC's own reason, not a check the build lacks.
fn engine_line(state: Option<super::vm::EngineState>) -> Result<String, Failed> {
    engine_line_with(state, super::vm::kvm::host_refusal)
}

fn engine_line_with(state: Option<super::vm::EngineState>, cannot: impl FnOnce() -> Option<(String, String)>) -> Result<String, Failed> {
    match state {
        Some(state) => engine_step(state),
        None => match cannot() {
            Some((reason, fix)) => Err(Failed::new(reason, fix)),
            None => Err(Failed::new("Ducky's Linux VM isn't set up on this PC", ENGINE_SETUP_FIX)),
        },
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
/// The cap must stop the program within this, counted from its container's start: on a
/// one-CPU Intel Mac VM a start alone took 40 s (Dec 2026), which the cap is not about.
const CAP_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
/// 137 = killed (SIGKILL): the kernel's OOM killer, or the watchdog.
const KILLED: i32 = 137;

pub const IMAGE_FIX: &str =
    "Ducky's Linux VM could not run an image: check this PC's internet connection, then check again.";
/// The cap line's container didn't start, so nothing was learnt about the cap.
pub const CAP_START_FIX: &str =
    "Ducky's Linux VM didn't start the cap's test container: check again; if it says this again, restart Ducky's Linux VM from the Sandbox tab.";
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
        Ok(out) => Err(no_image(&String::from_utf8_lossy(&out.stderr), format!("alpine exited {}", out.exit_code))),
        Err(e) => Err(no_image(&e.to_string(), e.to_string())),
    }
}

/// The image line's failure: which of the internet's troubles it was, when it was one.
fn no_image(said: &str, else_text: String) -> Failed {
    use super::health_watch::{cause_of, missing, pc_sees, way_back, Seen};
    // The PC is looked at only when the words are about the internet at all.
    let cause = cause_of(said, Seen { online: true, names: true }).and_then(|_| cause_of(said, pc_sees()));
    match cause {
        Some(cause) => Failed::new(missing(cause, "alpine", "docker.io", &[]), way_back(cause)),
        None => Failed::new(else_text, IMAGE_FIX),
    }
}

fn cap_step<E: super::vm::Commands + ?Sized>(engine: &E, owner: &super::vm::OwnerKey, name: &str) -> Result<String, Failed> {
    // `tail` keeps the one 200 MB "line" of zeros in memory.
    let hog = "head -c 209715200 /dev/zero | tail > /dev/null";
    // Started detached, so the start has its own time and CAP_LIMIT counts only the program's.
    let started = podman(
        engine,
        owner,
        &["run", "-d", "--name", name, "--memory", "64m", "--memory-swap", "64m", IMAGE, "sh", "-c", hog],
        JOB_LIMIT,
    );
    let result = match started {
        Ok(out) if out.exit_code == 0 => cap_wait(engine, owner, name),
        Ok(out) => Err(Failed::new(
            format!("the cap's test container didn't start: podman run exited {}: {}", out.exit_code, String::from_utf8_lossy(&out.stderr).trim()),
            CAP_START_FIX,
        )),
        Err(e) => Err(Failed::new(format!("the cap's test container didn't start: {e}"), CAP_START_FIX)),
    };
    let _ = podman(engine, owner, &["rm", "-f", name], JOB_LIMIT);
    result
}

/// `podman wait` prints the container's exit code; 137 means the cap stopped the program.
fn cap_wait<E: super::vm::Commands + ?Sized>(engine: &E, owner: &super::vm::OwnerKey, name: &str) -> Result<String, Failed> {
    match podman(engine, owner, &["wait", name], CAP_LIMIT) {
        Ok(out) if out.exit_code == 0 => match String::from_utf8_lossy(&out.stdout).trim().parse::<i32>() {
            Ok(KILLED) => Ok("a 64 MB cap stopped a 200 MB program".into()),
            Ok(code) => Err(Failed::new(format!("a 200 MB program under a 64 MB cap exited {code}"), caps_fix())),
            Err(_) => Err(Failed::new(
                format!("podman wait gave no exit code for the cap's program: {:?}", String::from_utf8_lossy(&out.stdout).trim()),
                caps_fix(),
            )),
        },
        Ok(out) => Err(Failed::new(
            format!("podman wait exited {} for the cap's program: {}", out.exit_code, String::from_utf8_lossy(&out.stderr).trim()),
            caps_fix(),
        )),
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

// ---- this PC itself -------------------------------------------------------------------------

pub const WSL_OLD_FIX: &str = "Update WSL. Windows asks for an administrator first.";
pub const WSL_MISSING_FIX: &str = "Turn on WSL. Windows asks for an administrator first, then restart the PC.";
pub const FIRMWARE_FIX: &str = "Turn on virtualization (Intel VT-x or AMD-V/SVM) in the PC's BIOS or UEFI settings, then start Windows again.";
pub const PLATFORM_FIX: &str = "Turn on the Windows feature 'Virtual Machine Platform'. Windows asks for an administrator first, then restart the PC.";
pub const HYPERVISOR_FIX: &str = "Some games and older VM programs turn Windows' hypervisor off. As an administrator run: bcdedit /set hypervisorlaunchtype auto. Then restart the PC.";
pub const VM_CLOCK_FIX: &str = "Set the Linux VM's clock to this PC's.";
const PC_CLOCK_FIX: &str = "Turn on 'Set time automatically' in this PC's date and time settings, then check again.";
const CERTIFICATE_FIX: &str = "Add your company's or security program's certificate in the Sandbox tab's settings, then check again.";
const PROXY_FIX: &str = "Start the proxy, or correct its address in this PC's network settings, then check again.";
const CLASH_FIX: &str = "Change the address range of that network or VPN, or turn the VPN off while containers run.";
const DISK_FIX: &str = "Free some space on the Sandbox tab's Storage page, then check again.";
const PLACE_FIX: &str = "Move the project to a folder on this PC's own disk: watching files and file locks don't work well there.";
const ECRYPTFS_FIX: &str = "Move Ducky's data to a folder outside the encrypted home folder: long file names don't fit there.";
const ROOT_FIX: &str = "Start Ducky as your normal user: as root its sandboxes lose a part of their walls.";

/// Why Windows runs no virtual machine; each has its own fix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoVm {
    /// Off in the firmware.
    Firmware,
    /// The Windows feature 'Virtual Machine Platform' is missing.
    Platform,
    /// Windows doesn't start its hypervisor (`hypervisorlaunchtype` is off).
    Hypervisor,
    /// Another program holds the CPU's virtualization.
    HeldBy(String),
}

impl NoVm {
    /// The reason and its fix.
    fn sentence(&self) -> (String, String) {
        let (why, fix) = match self {
            NoVm::Firmware => ("virtualization is off in the PC's firmware", FIRMWARE_FIX),
            NoVm::Platform => ("the Windows feature 'Virtual Machine Platform' is missing", PLATFORM_FIX),
            NoVm::Hypervisor => ("Windows doesn't start its hypervisor", HYPERVISOR_FIX),
            NoVm::HeldBy(program) => {
                let fix = format!("Turn off 'hardware-assisted virtualization' in {program}'s settings, then restart the PC.");
                return (format!("{program} holds the CPU's virtualization"), fix);
            }
        };
        (why.into(), fix.into())
    }

    pub fn failed(&self) -> Failed {
        let (why, fix) = self.sentence();
        Failed::new(why, fix)
    }
}

/// What Windows says about virtual machines and security programs. None: not known.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Windows {
    pub hypervisor: Option<bool>,
    pub firmware: Option<bool>,
    pub platform: Option<bool>,
    pub security: Vec<String>,
}

/// Security programs known to hold the CPU's virtualization.
const HOLDERS: [&str; 2] = ["avast", "avg"];

impl Windows {
    /// From [`WINDOWS_FACTS`]' `key=value` lines.
    fn from_said(said: &str) -> Windows {
        let mut out = Windows::default();
        for (key, value) in said.lines().filter_map(|line| line.trim().split_once('=')) {
            let truth = match value.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "2" | "3" => Some(false),
                _ => None,
            };
            match key {
                "hypervisor" => out.hypervisor = truth,
                "firmware" => out.firmware = truth,
                "platform" => out.platform = truth,
                "security" if !value.trim().is_empty() => out.security.push(value.trim().to_string()),
                _ => {}
            }
        }
        out
    }

    /// Why no VM runs, or None when one can or nobody knows. With the hypervisor running the
    /// CPU reports its firmware switch as off, so that is asked only without one.
    pub fn no_vm(&self) -> Option<NoVm> {
        if self.hypervisor != Some(true) && self.firmware == Some(false) {
            return Some(NoVm::Firmware);
        }
        if self.platform == Some(false) {
            return Some(NoVm::Platform);
        }
        if self.hypervisor != Some(false) || self.firmware != Some(true) {
            return None;
        }
        let holder = self.security.iter().find(|name| name.to_lowercase().split_whitespace().next().is_some_and(|first| HOLDERS.contains(&first)));
        Some(holder.map_or(NoVm::Hypervisor, |name| NoVm::HeldBy(name.clone())))
    }
}

/// Reads only, and needs no administrator (`bcdedit` would: the hypervisor's launch type is
/// told from what runs).
const WINDOWS_FACTS: &str = "'hypervisor=' + (Get-CimInstance Win32_ComputerSystem).HypervisorPresent; \
    'firmware=' + (Get-CimInstance Win32_Processor | Select-Object -First 1).VirtualizationFirmwareEnabled; \
    'platform=' + (Get-CimInstance Win32_OptionalFeature | Where-Object Name -eq 'VirtualMachinePlatform').InstallState; \
    Get-CimInstance -Namespace root/SecurityCenter2 -ClassName AntiVirusProduct | ForEach-Object { 'security=' + $_.displayName }";

fn windows_facts() -> Windows {
    if !cfg!(windows) {
        return Windows::default();
    }
    let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    let mut cmd = std::process::Command::new(system.join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe"));
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", WINDOWS_FACTS]);
    // Its own modules, not PowerShell 7's, when Ducky was started from there.
    cmd.env_remove("PSModulePath");
    super::vm::engine::run_limited(cmd, std::time::Duration::from_secs(30)).map(|ran| Windows::from_said(&ran.stdout)).unwrap_or_default()
}

/// Why Windows runs no VM, and its fix, for a PC whose WSL says virtualization is missing. Asked
/// once per run of Ducky (a PowerShell call): each of the fixes ends with a restart. Blocks.
pub fn why_no_vm() -> Option<(String, String)> {
    static WHY: std::sync::OnceLock<Option<(String, String)>> = std::sync::OnceLock::new();
    WHY.get_or_init(|| windows_facts().no_vm().map(|no| no.sentence())).clone()
}

/// What one HTTPS call to Docker Hub's address told: any answer will do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Web {
    pub answered: bool,
    /// The other side's clock.
    pub date: Option<i64>,
    /// Why there was no answer, every cause in it.
    pub error: String,
}

fn web() -> Web {
    let ask = || -> Result<Web, String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        rt.block_on(async {
            let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).build().map_err(|e| said_by(&e))?;
            let answer = client.get("https://registry-1.docker.io/v2/").send().await.map_err(|e| said_by(&e))?;
            let date = answer.headers().get("date").and_then(|d| d.to_str().ok()).and_then(http_date);
            Ok(Web { answered: true, date, error: String::new() })
        })
    };
    ask().unwrap_or_else(|error| Web { error, ..Web::default() })
}

/// An error with the ones behind it: the certificate's own words are the last of them.
fn said_by(error: &dyn std::error::Error) -> String {
    let mut said = error.to_string();
    let mut next = error.source();
    while let Some(why) = next {
        said.push_str(&format!(": {why}"));
        next = why.source();
    }
    said
}

/// `Thu, 24 Dec 2026 12:00:00 GMT` in seconds since 1970.
fn http_date(text: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let words: Vec<&str> = text.split_whitespace().collect();
    let [_, day, month, year, time, "GMT"] = words.as_slice() else { return None };
    let (day, year): (i64, i64) = (day.parse().ok()?, year.parse().ok()?);
    let month = MONTHS.iter().position(|m| m == month)? as i64 + 1;
    let clock: Vec<i64> = time.split(':').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    let [h, m, s] = clock.as_slice() else { return None };
    // Days since 1970 with the year beginning in March, so a leap day is its last.
    let (y, shifted) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * shifted + 2) / 5 + day - 1 - 719_468;
    Some(days * 86_400 + h * 3600 + m * 60 + s)
}

/// The proxy this PC goes through: `(its address without a login, whether it answers)`.
fn proxy() -> Option<(String, bool)> {
    let given = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"].iter().find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()));
    let address = proxy_address(&given.or_else(windows_proxy)?)?;
    let answers = std::net::ToSocketAddrs::to_socket_addrs(address.as_str())
        .is_ok_and(|mut found| found.any(|at| std::net::TcpStream::connect_timeout(&at, std::time::Duration::from_secs(3)).is_ok()));
    Some((address, answers))
}

/// `host:port` of a proxy as people write it (`http://name:password@host:8080/`,
/// `http=a:1;https=b:2`). A login never leaves this function.
fn proxy_address(given: &str) -> Option<String> {
    let one = given.split(';').find_map(|part| part.trim().strip_prefix("https=")).or_else(|| given.split(';').next())?;
    let one = one.trim().strip_prefix("http=").unwrap_or(one.trim());
    let (scheme, rest) = one.split_once("://").unwrap_or(("http", one));
    let host = rest.rsplit('@').next()?.split('/').next()?.trim();
    if host.is_empty() {
        return None;
    }
    let port = match scheme {
        "https" => 443,
        s if s.starts_with("socks") => 1080,
        _ => 80,
    };
    let has_port = host.rsplit_once(':').is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    Some(if has_port { host.to_string() } else { format!("{host}:{port}") })
}

/// The proxy in Windows' own settings, when it is on.
#[cfg(windows)]
fn windows_proxy() -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let (enable, server) = (wide("ProxyEnable"), wide("ProxyServer"));
    let (mut on, mut size) = (0u32, 4u32);
    // SAFETY: the names end in NUL and `on` holds the 4 bytes `size` says.
    let read = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), enable.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut on as *mut u32).cast(), &mut size) };
    if read != 0 || on == 0 {
        return None;
    }
    let (mut text, mut bytes) = (vec![0u16; 1024], 2048u32);
    // SAFETY: the names end in NUL and `text` holds `bytes` bytes.
    let read = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), server.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), text.as_mut_ptr().cast(), &mut bytes) };
    (read == 0).then(|| String::from_utf16_lossy(&text[..(bytes as usize / 2).min(text.len())]).trim_end_matches('\0').to_string()).filter(|s| !s.is_empty())
}

#[cfg(not(windows))]
fn windows_proxy() -> Option<String> {
    None
}

/// Why a folder works badly for a project, or None.
fn bad_place(path: &str, network_drive: bool) -> Option<&'static str> {
    let plain = path.replace('/', r"\").to_lowercase();
    let plain = plain.strip_prefix(r"\\?\unc\").map_or(plain.clone(), |rest| format!(r"\\{rest}"));
    if plain.starts_with(r"\\wsl.localhost\") || plain.starts_with(r"\\wsl$\") {
        Some("inside a WSL distro")
    } else if (plain.starts_with(r"\\") && !plain.starts_with(r"\\?\") && path.starts_with('\\')) || network_drive {
        Some("on a network drive")
    } else {
        None
    }
}

#[cfg(windows)]
fn on_network_drive(path: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_REMOTE: u32 = 4;
    let text = path.to_string_lossy();
    let [letter, b':', ..] = text.as_bytes() else { return false };
    let root: Vec<u16> = format!("{}:\\", *letter as char).encode_utf16().chain([0]).collect();
    // SAFETY: `root` ends in NUL.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
}

#[cfg(not(windows))]
fn on_network_drive(_path: &Path) -> bool {
    false
}

/// The projects sandboxes have a worktree of: the ones containers work on.
fn projects() -> Vec<String> {
    let mut out: Vec<String> = super::paths::list_sandboxes()
        .iter()
        .filter_map(|row| row["path"].as_str())
        .flat_map(|sandbox| super::gitops::records(Path::new(sandbox)))
        .filter_map(|row| row["repo"].as_str().map(String::from))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether `folder` is on an eCryptfs mount, by `/proc/mounts`: the longest mount above it.
fn on_ecryptfs(mounts: &str, folder: &Path) -> bool {
    mounts
        .lines()
        .filter_map(|line| {
            let mut words = line.split(' ');
            let (at, kind) = (words.nth(1)?, words.next()?);
            folder.starts_with(at).then_some((at.len(), kind))
        })
        .max_by_key(|(len, _)| *len)
        .is_some_and(|(_, kind)| kind == "ecryptfs")
}

/// `.wslconfig` tells WSL to keep the memory a build used. WSL's own default gives it back, but
/// only while no container runs.
fn keeps_memory(wslconfig: &str) -> bool {
    wslconfig.lines().filter_map(|line| line.split(['#', ';']).next()?.split_once('=')).any(|(key, value)| {
        key.trim().eq_ignore_ascii_case("autoMemoryReclaim") && value.trim().trim_matches('"').eq_ignore_ascii_case("disabled")
    })
}

/// Podman's own address ranges: `10.88.0.0/16`, and the networks it makes from `10.89.0.0` on.
fn clashes(ip: std::net::IpAddr) -> bool {
    matches!(ip, std::net::IpAddr::V4(v4) if v4.octets()[0] == 10 && (88..=89).contains(&v4.octets()[1]))
}

/// What [`pc_lines`] judges. Read once by [`Pc::read`]; tests make their own.
#[derive(Clone, Debug)]
pub struct Pc {
    pub seen: super::health_watch::Seen,
    pub web: Web,
    /// This PC's own clock when `web` answered.
    pub now: i64,
    pub proxy: Option<(String, bool)>,
    pub vm_clock_off: Option<i64>,
    pub disk: Option<super::health_watch::Place>,
    pub address: Option<std::net::IpAddr>,
    pub windows: Windows,
    pub wsl: Option<super::wsl::WslState>,
    pub wslconfig: String,
    /// What the Linux VM's memory held at Ducky's last look.
    pub vm_memory: Option<super::vm::memory_back::Memory>,
    /// A project's folder, and whether its drive is a network's.
    pub projects: Vec<(String, bool)>,
    pub encrypted_home: bool,
    pub root: bool,
}

impl Pc {
    /// This PC now. The slow reads run side by side.
    #[allow(clippy::disallowed_methods)] // sync: a check runs on a blocking thread
    pub fn read() -> Pc {
        use super::health_watch;
        let (web, seen, windows, wsl, proxy) = std::thread::scope(|s| {
            let web = s.spawn(web);
            let seen = s.spawn(health_watch::pc_sees);
            let windows = s.spawn(windows_facts);
            let proxy = s.spawn(proxy);
            let wsl = s.spawn(|| cfg!(windows).then(|| tokio::runtime::Builder::new_current_thread().enable_all().build().ok().map(|rt| rt.block_on(super::wsl::state()))).flatten());
            (
                web.join().unwrap_or_default(),
                seen.join().unwrap_or(health_watch::Seen { online: true, names: true }),
                windows.join().unwrap_or_default(),
                wsl.join().ok().flatten(),
                proxy.join().ok().flatten(),
            )
        });
        let home = std::env::var_os("USERPROFILE").filter(|_| cfg!(windows)).map(PathBuf::from);
        #[cfg(unix)]
        // SAFETY: reads this process's own user id.
        let root = unsafe { libc::geteuid() } == 0;
        #[cfg(not(unix))]
        let root = false;
        Pc {
            seen,
            web,
            now: super::paths::now() as i64,
            proxy,
            vm_clock_off: health_watch::vm_clock_off(),
            disk: health_watch::pc_place(),
            address: health_watch::way_out(),
            windows,
            wsl,
            wslconfig: home.and_then(|home| std::fs::read_to_string(home.join(".wslconfig")).ok()).unwrap_or_default(),
            vm_memory: super::vm::memory_back::now(),
            projects: projects().into_iter().map(|p| (p.clone(), on_network_drive(Path::new(&p)))).collect(),
            encrypted_home: on_ecryptfs(&std::fs::read_to_string("/proc/mounts").unwrap_or_default(), &crate::app_data_dir()),
            root,
        }
    }
}

/// A clock this far off (seconds) breaks certificates and logins.
const CLOCK_OFF: i64 = 120;

/// The lines about this PC. What is in order is said shortly or, for the rarer things (a
/// project's place, WSL, virtualization, `.wslconfig`), not at all.
pub fn pc_lines(pc: &Pc) -> Vec<Line> {
    use super::health_watch::{size, span, way_back, Cause, WAIT_AT};
    use super::wsl::WslState;
    let mut out: Vec<Line> = Vec::new();
    let mut say = |id: &str, result: Result<String, Failed>| {
        out.push(match result {
            Ok(text) => Line { id: id.into(), ok: true, text, fix: String::new() },
            Err(f) => Line { id: id.into(), ok: false, text: f.text, fix: f.fix },
        });
    };
    // An answer counts more than the look at the names: a proxy finds them itself.
    let internet = match (pc.web.answered || pc.seen.names, pc.seen.online) {
        (true, _) => Ok("this PC reaches the internet".to_string()),
        (_, false) => Err(Failed::new("no internet: what is on this PC still runs, nothing new comes in", way_back(Cause::NoNetwork))),
        _ => Err(Failed::new("the internet is there, but names aren't found", way_back(Cause::NoNames))),
    };
    let online = internet.is_ok();
    say("internet", internet);
    say("proxy", match &pc.proxy {
        None => Ok("no proxy".into()),
        Some((address, true)) => Ok(format!("the proxy {address} answers")),
        Some((address, false)) => Err(Failed::new(format!("the proxy {address} doesn't answer"), PROXY_FIX)),
    });
    let said = pc.web.error.to_lowercase();
    let untrusted = said.contains("certificate");
    let dated = untrusted && (said.contains("expired") || said.contains("not valid yet") || said.contains("notvalidyet"));
    if pc.web.answered {
        say("certificate", Ok("secure connections are trusted".into()));
    } else if dated {
        say("certificate", Err(Failed::new("certificates look out of date: this PC's date may be wrong", PC_CLOCK_FIX)));
    } else if untrusted {
        say("certificate", Err(Failed::new("something between this PC and the internet signs with its own certificate", CERTIFICATE_FIX)));
    } else if online {
        say("certificate", Err(Failed::new("Docker Hub gave no answer to a secure connection", way_back(Cause::AddressDown))));
    }
    let off = pc.web.date.map(|theirs| pc.now - theirs).filter(|off| off.abs() > CLOCK_OFF);
    let which = |off: i64| if off < 0 { "behind" } else { "ahead" };
    say("clock", match (off, pc.vm_clock_off) {
        (Some(off), _) => Err(Failed::new(format!("this PC's clock is {} {}", span(off.unsigned_abs()), which(off)), PC_CLOCK_FIX)),
        (None, Some(off)) => Err(Failed::new(format!("the Linux VM's clock is {} {}", span(off.unsigned_abs()), which(off)), VM_CLOCK_FIX)),
        (None, None) if pc.web.date.is_some() => Ok("the clock is right".into()),
        // Nothing to compare it with: not a pass.
        (None, None) => Err(Failed::new(format!("{NOT_RUN}no answer from the internet to compare the clock with"), way_back(Cause::NoNetwork))),
    });
    if let Some(disk) = &pc.disk {
        let free = format!("{} free on {}", size(disk.free), disk.name);
        say("disk", if disk.free < WAIT_AT { Err(Failed::new(format!("only {free}: pulls, builds and backups wait"), DISK_FIX)) } else { Ok(free) });
    }
    if let Some(address) = pc.address {
        say("address", if clashes(address) { Err(Failed::new(format!("this PC's address {address} is in the range containers use"), CLASH_FIX)) } else { Ok("no address clash with containers".into()) });
    }
    if !pc.windows.security.is_empty() {
        say("security", Ok(format!("{} is on", pc.windows.security.join(", "))));
    }
    for (project, network) in &pc.projects {
        if let Some(why) = bad_place(project, *network) {
            say("place", Err(Failed::new(format!("{project} is {why}"), PLACE_FIX)));
        }
    }
    if pc.encrypted_home {
        say("home", Err(Failed::new("Ducky's data is in an encrypted home folder (eCryptfs)", ECRYPTFS_FIX)));
    }
    if pc.root {
        say("root", Err(Failed::new("Ducky runs as root", ROOT_FIX)));
    }
    if let Some(why) = pc.windows.no_vm() {
        say("virtualization", Err(why.failed()));
    }
    match pc.wsl {
        Some(WslState::Old) => say("wsl", Err(Failed::new("WSL is too old", WSL_OLD_FIX))),
        Some(WslState::NotInstalled) => say("wsl", Err(Failed::new("WSL isn't on this PC", WSL_MISSING_FIX))),
        _ => {}
    }
    let kept = keeps_memory(&pc.wslconfig).then_some("WSL keeps the memory a build used: your .wslconfig says autoMemoryReclaim=disabled.");
    let held = pc.vm_memory.map(|memory| format!("The Linux VM's memory: {}.", memory.text()));
    if kept.is_some() || held.is_some() {
        let parts = [held.as_deref(), kept, Some("Ducky gives a large file cache back to Windows once builds and pulls are done.")];
        say("memory", Ok(parts.into_iter().flatten().collect::<Vec<_>>().join(" ")));
    }
    out
}

// ---- the repairs ------------------------------------------------------------------------------

/// The repair behind a failed line's Fix button and whether Windows asks for an administrator;
/// None when only the person can do it.
pub fn repair_of(line: &Line) -> Option<(&'static str, bool)> {
    if line.ok {
        return None;
    }
    match line.fix.as_str() {
        WSL_OLD_FIX | CLUSTER_WSL_FIX => Some(("update_wsl", true)),
        WSL_MISSING_FIX | PLATFORM_FIX => Some(("enable_wsl", true)),
        VM_CLOCK_FIX => Some(("clock", false)),
        ENGINE_FIX | ENGINE_SETUP_FIX => Some(("engine", false)),
        STACK_FIX => Some(("names", false)),
        _ => None,
    }
}

const TRY_AGAIN: &str = "Check again; if it stays, use Reset in the Sandbox tab.";

/// Run one repair. Only from the person's click: `sandbox_check` is no agent tool.
fn repair(which: &str) -> Result<String, Failed> {
    use super::{health_watch, vm, wsl};
    let answered = |answer: Value, done: &str| {
        if answer["ok"] == true {
            Ok(done.to_string())
        } else {
            Err(Failed::new(answer["error"].as_str().unwrap_or("Windows didn't finish it"), "Press Fix again and answer Windows' question with Yes."))
        }
    };
    let runtime = || tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| Failed::new(e.to_string(), TRY_AGAIN));
    match which {
        "update_wsl" => {
            let click = wsl::LocalClick::from_panel(true).map_err(|e| Failed::new(e, TRY_AGAIN))?;
            answered(runtime()?.block_on(vm::windows::update_wsl(&click)), "WSL is updated")
        }
        "enable_wsl" => answered(runtime()?.block_on(wsl::enable_wsl()), "WSL is turned on: restart the PC to finish"),
        "clock" if health_watch::set_vm_clock() => Ok("the Linux VM's clock is set".into()),
        "clock" => Err(Failed::new("the Linux VM's clock could not be set", health_watch::STOP_AND_START)),
        // The start writes the machine's files, its mount and its firewall again.
        "engine" => {
            if vm::engine::started().is_some() {
                vm::engine::global().stop_for_person().map_err(|e| Failed::new(e.to_string(), TRY_AGAIN))?;
            }
            vm::vm().set_up_blocking().map(|()| "the Linux VM's files are made again and it runs".to_string()).map_err(|e| Failed::new(e.to_string(), TRY_AGAIN))
        }
        "names" => {
            let (Some(networks), Some(containers)) = (health_watch::podman(&["network", "ls", "--format", "json"]), health_watch::podman(&["ps", "-a", "--format", "json"])) else {
                return Err(Failed::new("the Linux VM gives no answer", ENGINE_FIX));
            };
            // Without a force: Podman itself refuses one that is in use after all.
            let gone = stale_networks(&networks, &containers).iter().filter(|name| health_watch::podman(&["network", "rm", name]).is_some()).count();
            Ok(format!("{gone} left-over network names cleared"))
        }
        other => Err(Failed::new(format!("there is no repair called {other}"), TRY_AGAIN)),
    }
}

/// Networks nothing can use any more: this check's own, and those of a compose project with no
/// container left (its next start makes them again). A network the person made has neither mark.
fn stale_networks(networks: &str, containers: &str) -> Vec<String> {
    const PROJECT: &str = "com.docker.compose.project";
    let rows = |json: &str| serde_json::from_str::<Vec<Value>>(json.trim()).unwrap_or_default();
    // An unreadable list of containers proves nothing unused.
    let Ok(containers) = serde_json::from_str::<Vec<Value>>(containers.trim()) else { return Vec::new() };
    let field = |row: &Value, a: &str, b: &str| row[a].as_str().or_else(|| row[b].as_str()).map(String::from);
    rows(networks)
        .iter()
        .filter_map(|n| {
            let name = field(n, "name", "Name")?;
            let labels = if n["labels"].is_object() { &n["labels"] } else { &n["Labels"] };
            let used = containers.iter().any(|c| c["Networks"].as_array().into_iter().flatten().any(|used| used == name.as_str()));
            let left_over = match labels[PROJECT].as_str() {
                Some(project) => !containers.iter().any(|c| c["Labels"][PROJECT] == project),
                None => name.starts_with(CHECK_PREFIX),
            };
            (!used && left_over).then_some(name)
        })
        .collect()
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
    /// A repair, not a check: left out of [`recent`].
    repair: bool,
}

type Jobs = Mutex<HashMap<String, Arc<Mutex<Job>>>>;

fn jobs() -> &'static Jobs {
    static JOBS: OnceLock<Jobs> = OnceLock::new();
    JOBS.get_or_init(Default::default)
}

/// Start a check on its own thread with `runner`; answers its id.
// ponytail: finished jobs stay until the app closes (a few lines each); prune if people run hundreds.
pub fn start_in(root: PathBuf, mode: Mode, mut runner: Box<dyn Runner>) -> String {
    let (id, job) = add_job(false);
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

fn add_job(repair: bool) -> (String, Arc<Mutex<Job>>) {
    let id = format!("{}-{}", if repair { "fix" } else { "check" }, hex8());
    let mut all = jobs().lock().unwrap_or_else(|e| e.into_inner());
    let job = Arc::new(Mutex::new(Job { repair, n: all.len(), ..Job::default() }));
    all.insert(id.clone(), job.clone());
    (id, job)
}

/// Start repair `which` on its own thread; its one line is how it ended.
fn start_repair(which: String, run: fn(&str) -> Result<String, Failed>) -> String {
    let (id, job) = add_job(true);
    std::thread::spawn(move || {
        let _done = DoneOnDrop(job.clone());
        let line = match run(&which) {
            Ok(text) => Line { id: which, ok: true, text, fix: String::new() },
            Err(f) => Line { id: which, ok: false, text: f.text, fix: f.fix },
        };
        job.lock().unwrap_or_else(|e| e.into_inner()).lines.push(line);
    });
    id
}

/// A line as the dashboard gets it: with `repair: {id, admin}` when Ducky can do its fix.
fn shown(line: &Line) -> Value {
    let mut out = json!(line);
    if let Some((id, admin)) = repair_of(line) {
        out["repair"] = json!({"id": id, "admin": admin});
    }
    out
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
    let mut ids: Vec<(usize, String)> = all
        .iter()
        .filter_map(|(id, job)| {
            let job = job.lock().unwrap_or_else(|e| e.into_inner());
            (!job.repair).then(|| (job.n, id.clone()))
        })
        .collect();
    ids.sort_by(|a, b| b.0.cmp(&a.0));
    ids.into_iter().take(20).map(|(_, id)| id).collect()
}

/// Panel `sandbox_check(mode)`: `{id}`. `fix:<repair>` runs a line's repair instead of a check;
/// it is read with `sandbox_check_result` too.
pub fn sandbox_check(args: &Value) -> Value {
    if let Some(which) = args["mode"].as_str().and_then(|mode| mode.strip_prefix("fix:")) {
        return json!({"id": start_repair(which.to_string(), repair)});
    }
    let mode = Mode::parse(args["mode"].as_str());
    json!({"id": start_in(super::paths::root(), mode, Box::new(Dashboard))})
}

/// Panel `sandbox_check_result(id)`: `{id, lines, done}` (the lines so far).
pub fn sandbox_check_result(args: &Value) -> Value {
    let id = args["id"].as_str().unwrap_or_default();
    let job = jobs().lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned();
    match job {
        Some(job) => {
            let job = job.lock().unwrap_or_else(|e| e.into_inner());
            json!({"id": id, "lines": job.lines.iter().map(shown).collect::<Vec<_>>(), "done": job.done})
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
            if id != "nope" && !no_engine {
                continue;
            }
            assert!(production_probe(id, &ctx).is_none(), "{id} without an engine is an honest fail");
            assert_eq!(Real.step(id, &ctx).unwrap_err().fix, NOT_CONNECTED_FIX);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn linux_runs_the_container_lines_as_every_os_does() {
        // No line answers for Linux up front any more: its VM's state decides, as on the Mac.
        let source = include_str!("check.rs");
        let product = &source[..source.find("\nmod tests {").unwrap()];
        assert!(!product.contains("target_os = \"linux\""), "no Linux-only answer in the check");
        let probe = &product[product.find("fn production_probe(").unwrap()..];
        assert!(probe[..probe.find("match id {").unwrap()].contains("later_line(id)"));
    }

    #[test]
    fn a_pc_without_an_engine_names_its_reason() {
        let missing = engine_line(None).unwrap_err();
        assert_ne!(missing.fix, NOT_CONNECTED_FIX);
        assert!(!missing.fix.is_empty(), "{missing:?}");
        assert!(!missing.text.contains("podman is not installed"), "the PC's own Podman is never the engine: {missing:?}");
        let set_up = engine_line_with(None, || None).unwrap_err();
        assert_eq!((set_up.text.as_str(), set_up.fix.as_str()), ("Ducky's Linux VM isn't set up on this PC", ENGINE_SETUP_FIX));
        // A Linux PC without KVM: its own reason and fix, never "set it up".
        use super::super::vm::kvm::{KVM_MISSING, KVM_MISSING_FIX};
        let no_kvm = engine_line_with(None, || Some((KVM_MISSING.into(), KVM_MISSING_FIX.into()))).unwrap_err();
        assert_eq!((no_kvm.text.as_str(), no_kvm.fix.as_str()), (KVM_MISSING, KVM_MISSING_FIX));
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

    use super::super::vm::{Commands, FakeEngine, JobResult, JobSpec, OperationKey, OwnerKey, VmError, VmResult};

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

    /// A fake engine for the cap line: `run` answers `start`, `wait` answers `wait`, `rm` exits 0.
    fn cap_engine(
        start: fn(&JobSpec) -> VmResult<JobResult>,
        wait: fn(&JobSpec) -> VmResult<JobResult>,
    ) -> crate::sandbox::vm::run_image::tests::Recorder {
        use crate::sandbox::vm::run_image::tests::{said, Recorder};
        Recorder::with(crate::sandbox::vm::EngineState::Ready, move |job| match job.args[0].as_str() {
            "run" => start(job),
            "wait" => wait(job),
            _ => said(0, ""),
        })
    }

    fn started(_: &JobSpec) -> VmResult<JobResult> {
        crate::sandbox::vm::run_image::tests::said(0, "0123abcd\n")
    }

    fn waited(code: &'static str) -> VmResult<JobResult> {
        crate::sandbox::vm::run_image::tests::said(0, code)
    }

    #[test]
    fn the_cap_probe_passes_only_when_the_program_was_killed() {
        let dir = root("cap");
        let ctx = ctx_in(&dir);
        // A start that takes long has the run's own time; the cap's 30 s count from the wait on.
        let killed = cap_engine(started, |_| waited("137\n"));
        assert_eq!(container_step("cap", &killed, &ctx).unwrap().unwrap(), "a 64 MB cap stopped a 200 MB program");
        let jobs = killed.jobs();
        let words: Vec<&str> = jobs.iter().map(|j| j.args[0].as_str()).collect();
        assert_eq!(words, ["run", "wait", "rm"], "{:?}", killed.argvs());
        let run = &jobs[0].args;
        assert!(run.windows(2).any(|w| w[0] == "--memory" && w[1] == "64m") && run.windows(2).any(|w| w[0] == "--memory-swap" && w[1] == "64m"));
        assert!(run.iter().any(|a| a == "-d") && !run.iter().any(|a| a == "--rm") && run.iter().any(|a| a.contains("209715200")));
        assert_eq!((jobs[0].timeout, jobs[1].timeout), (JOB_LIMIT, CAP_LIMIT));
        assert_eq!(jobs[1].args[1], jobs[0].args[3], "the wait is for the container just started");
        assert_eq!(jobs[2].args, ["rm", "-f", jobs[0].args[3].as_str()]);

        // The program ended by itself: the cap didn't hold.
        let finished = container_step("cap", &cap_engine(started, |_| waited("0\n")), &ctx).unwrap().unwrap_err();
        assert!(finished.text.contains("exited 0") && !finished.fix.is_empty(), "{}", finished.text);
        assert!(container_step("cap", &cap_engine(started, |_| waited("1\n")), &ctx).unwrap().is_err());
        // Still running when the cap's time is up.
        let slow = cap_engine(started, |job| Err(VmError::TimedOut { after: job.timeout }));
        let late = container_step("cap", &slow, &ctx).unwrap().unwrap_err();
        assert!(late.text.contains("didn't stop") && late.text.contains("30s"), "{}", late.text);
        assert_eq!(slow.argvs().last().unwrap()[0], "rm", "a late program is removed");

        // A start that fails or runs out of time says so, not that the cap failed.
        let refused = cap_engine(|_| Ok(JobResult { exit_code: 125, stdout: Vec::new(), stderr: b"no space left".to_vec() }), |_| waited("137\n"));
        let no_start = container_step("cap", &refused, &ctx).unwrap().unwrap_err();
        assert!(no_start.text.contains("didn't start") && no_start.text.contains("no space left"), "{}", no_start.text);
        assert_eq!(no_start.fix, CAP_START_FIX);
        assert!(!refused.argvs().iter().any(|a| a[0] == "wait"), "no wait for a container that never started");
        let start_late = cap_engine(|job| Err(VmError::TimedOut { after: job.timeout }), |_| waited("137\n"));
        let no_start = container_step("cap", &start_late, &ctx).unwrap().unwrap_err();
        assert!(no_start.text.contains("didn't start") && !no_start.text.contains("cap didn't stop"), "{}", no_start.text);
        assert_eq!(start_late.argvs().last().unwrap()[0], "rm");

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

    // ── this PC's own lines ──

    use super::super::health_watch::{Place, Seen};
    use super::super::wsl::WslState;

    /// A PC with nothing in the way.
    fn good_pc() -> Pc {
        Pc {
            seen: Seen { online: true, names: true },
            web: Web { answered: true, date: Some(1_000_000), error: String::new() },
            now: 1_000_003,
            proxy: None,
            vm_clock_off: None,
            disk: Some(Place { name: "C".into(), free: 90 << 30 }),
            address: Some("192.168.1.5".parse().unwrap()),
            windows: Windows { hypervisor: Some(true), firmware: Some(false), platform: Some(true), security: vec!["Windows Defender".into()] },
            wsl: Some(WslState::Ready),
            wslconfig: String::new(),
            vm_memory: None,
            projects: vec![(r"C:\code\shop".into(), false)],
            encrypted_home: false,
            root: false,
        }
    }

    fn line_of(pc: &Pc, id: &str) -> Option<Line> {
        pc_lines(pc).into_iter().find(|l| l.id == id)
    }

    #[test]
    fn a_pc_in_order_passes_every_line() {
        let lines = pc_lines(&good_pc());
        assert!(lines.iter().all(|l| l.ok), "{lines:?}");
        let ids: Vec<&str> = lines.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids, ["internet", "proxy", "certificate", "clock", "disk", "address", "security"], "the rarer things are silent");
    }

    #[test]
    fn each_trouble_has_its_line_and_its_fix() {
        let failed = |pc: Pc, id: &str, says: &str| {
            let line = line_of(&pc, id).unwrap_or_else(|| panic!("no line {id}"));
            assert!(!line.ok && !line.fix.is_empty() && line.text.contains(says), "{line:?}");
        };
        let dead = Web { answered: false, date: None, error: "dns error".into() };
        failed(Pc { seen: Seen { online: false, names: false }, web: dead.clone(), ..good_pc() }, "internet", "no internet");
        failed(Pc { seen: Seen { online: true, names: false }, web: dead.clone(), ..good_pc() }, "internet", "names");
        failed(Pc { proxy: Some(("proxy.corp:8080".into(), false)), ..good_pc() }, "proxy", "proxy.corp:8080");
        let signed = Web { error: "error sending request: invalid peer certificate: UnknownIssuer".into(), ..dead.clone() };
        failed(Pc { web: signed, ..good_pc() }, "certificate", "its own certificate");
        let expired = Web { error: "invalid peer certificate: Expired".into(), ..dead };
        failed(Pc { web: expired, ..good_pc() }, "certificate", "date");
        failed(Pc { now: 1_000_000 - 7 * 3600, ..good_pc() }, "clock", "this PC's clock is 7 h behind");
        failed(Pc { vm_clock_off: Some(-600), ..good_pc() }, "clock", "the Linux VM's clock is 10 min behind");
        failed(Pc { disk: Some(Place { name: "C".into(), free: 1 << 30 }), ..good_pc() }, "disk", "only 1 GB free on C");
        failed(Pc { address: Some("10.88.3.4".parse().unwrap()), ..good_pc() }, "address", "10.88.3.4");
        failed(Pc { encrypted_home: true, ..good_pc() }, "home", "eCryptfs");
        failed(Pc { root: true, ..good_pc() }, "root", "root");
        assert!(!clashes("10.8.0.2".parse().unwrap()) && clashes("10.89.0.7".parse().unwrap()));
    }

    #[test]
    fn a_wsl_share_is_named() {
        for (path, network, says) in [
            (r"\\wsl.localhost\Ubuntu\home\kim\shop", false, Some("inside a WSL distro")),
            (r"\\wsl$\Ubuntu\home\kim\shop", false, Some("inside a WSL distro")),
            (r"\\?\UNC\wsl.localhost\Ubuntu\shop", false, Some("inside a WSL distro")),
            (r"\\nas\code\shop", false, Some("on a network drive")),
            (r"Z:\shop", true, Some("on a network drive")),
            (r"C:\code\shop", false, None),
            (r"\\?\C:\code\shop", false, None),
            ("/home/kim/shop", false, None),
        ] {
            assert_eq!(bad_place(path, network), says, "{path}");
        }
        let pc = Pc { projects: vec![(r"\\wsl.localhost\Ubuntu\shop".into(), false)], ..good_pc() };
        assert!(line_of(&pc, "place").unwrap().text.starts_with(r"\\wsl.localhost\Ubuntu\shop is inside"));
        let mounts = "/dev/sda1 / ext4 rw 0 0\n/home/.ecryptfs/kim/.Private /home/kim ecryptfs rw 0 0\n";
        assert!(on_ecryptfs(mounts, Path::new("/home/kim/.local/share/ducky")));
        assert!(!on_ecryptfs(mounts, Path::new("/home/ann/.local/share/ducky")));
    }

    #[test]
    fn three_virtualization_causes_have_three_fixes() {
        let facts = |hypervisor, firmware, platform, security: &[&str]| Windows { hypervisor: Some(hypervisor), firmware: Some(firmware), platform: Some(platform), security: security.iter().map(|s| s.to_string()).collect() };
        let firmware = facts(false, false, true, &[]).no_vm().unwrap();
        let platform = facts(false, true, false, &[]).no_vm().unwrap();
        let hypervisor = facts(false, true, true, &["Windows Defender"]).no_vm().unwrap();
        assert_eq!((&firmware, &platform, &hypervisor), (&NoVm::Firmware, &NoVm::Platform, &NoVm::Hypervisor));
        // The fourth: another program holds it.
        let held = facts(false, true, true, &["Avast Antivirus"]).no_vm().unwrap();
        assert_eq!(held, NoVm::HeldBy("Avast Antivirus".into()));
        let mut fixes: Vec<String> = [&firmware, &platform, &hypervisor, &held].iter().map(|why| why.failed().fix).collect();
        assert!(fixes[1..].iter().all(|fix| !fix.contains("BIOS")), "only the firmware's own cause sends anybody there");
        fixes.sort();
        fixes.dedup();
        assert_eq!(fixes.len(), 4);
        // A running hypervisor makes the CPU report its firmware switch as off: nothing is wrong.
        assert_eq!(facts(true, false, true, &["Avast Antivirus"]).no_vm(), None);
        assert_eq!(Windows::default().no_vm(), None, "not known is not off");
        let said = "hypervisor=False\r\nfirmware=True\r\nplatform=2\r\nsecurity=Windows Defender\r\nsecurity=Avast Antivirus\r\n";
        assert_eq!(Windows::from_said(said), facts(false, true, false, &["Windows Defender", "Avast Antivirus"]));
    }

    #[test]
    fn the_default_memory_setting_is_silent() {
        for quiet in ["", "[wsl2]\nmemory=8GB\n", "[experimental]\nautoMemoryReclaim=dropCache\n", "[experimental]\n# autoMemoryReclaim=disabled\n"] {
            assert_eq!(line_of(&Pc { wslconfig: quiet.into(), ..good_pc() }, "memory"), None, "{quiet}");
        }
        let line = line_of(&Pc { wslconfig: "[experimental]\r\nautoMemoryReclaim = Disabled # mine\r\n".into(), ..good_pc() }, "memory").unwrap();
        assert!(line.ok && line.text.contains("autoMemoryReclaim=disabled"), "advice, not a failure");
        assert!(!line.text.contains("by itself"), "WSL does not give it back while a container runs");
        let memory = crate::sandbox::vm::memory_back::Memory { programs_mb: 2048, cache_mb: 17306 };
        let line = line_of(&Pc { vm_memory: Some(memory), ..good_pc() }, "memory").unwrap();
        assert!(line.ok && line.text.starts_with("The Linux VM's memory: programs 2 GB, file cache 16.9 GB. Ducky gives"), "{}", line.text);
        // The file is read, never written.
        let code = include_str!("check.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
        assert_eq!(code.matches("join(\".wslconfig\")").count(), 1);
        assert!(code.contains("read_to_string(home.join(\".wslconfig\"))"));
    }

    #[test]
    fn a_line_names_its_repair_and_says_when_windows_asks_first() {
        let old = line_of(&Pc { wsl: Some(WslState::Old), ..good_pc() }, "wsl").unwrap();
        assert_eq!(old.text, "WSL is too old");
        assert_eq!(shown(&old)["repair"], json!({"id": "update_wsl", "admin": true}));
        assert!(old.fix.contains("administrator"));
        let clock = line_of(&Pc { vm_clock_off: Some(-600), ..good_pc() }, "clock").unwrap();
        assert_eq!(repair_of(&clock), Some(("clock", false)));
        let full = line_of(&Pc { disk: Some(Place { name: "C".into(), free: 0 }), ..good_pc() }, "disk").unwrap();
        assert_eq!(shown(&full).get("repair"), None, "what to delete is the person's choice");
        for (fix, admin) in [(WSL_OLD_FIX, true), (WSL_MISSING_FIX, true), (PLATFORM_FIX, true), (ENGINE_FIX, false), (STACK_FIX, false)] {
            let line = Line { id: "x".into(), ok: false, text: String::new(), fix: fix.into() };
            assert_eq!(repair_of(&line).unwrap().1, admin, "{fix}");
            assert!(!admin || fix.contains("administrator"), "{fix}");
        }
    }

    #[test]
    fn a_repair_is_a_job_of_one_line_and_no_check() {
        let id = start_repair("clock".into(), |which| Ok(format!("{which} set")));
        let mut answer = Value::Null;
        for _ in 0..200 {
            answer = sandbox_check_result(&json!({"id": id}));
            if answer["done"] == true {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(answer["lines"], json!([{"id": "clock", "ok": true, "text": "clock set", "fix": ""}]));
        assert!(!recent().contains(&id));
        assert!(repair("format C").unwrap_err().text.contains("no repair"));
    }

    #[test]
    fn only_networks_nothing_can_use_are_cleared() {
        let networks = r#"[
            {"name":"podman","labels":{}},
            {"name":"ducky-check-1a2b","labels":{}},
            {"name":"shop_default","labels":{"com.docker.compose.project":"shop"}},
            {"name":"old_default","labels":{"com.docker.compose.project":"old"}},
            {"name":"mine","labels":{}}
        ]"#;
        let containers = r#"[{"Names":["ducky-shop-web"],"State":"exited","Networks":[],"Labels":{"com.docker.compose.project":"shop"}}]"#;
        assert_eq!(stale_networks(networks, containers), ["ducky-check-1a2b", "old_default"]);
        assert!(stale_networks(networks, "not json").is_empty(), "an unread list proves nothing unused");
    }

    #[test]
    fn a_proxy_is_shown_without_its_login() {
        for (given, want) in [("http://kim:secret@proxy.corp:8080/", "proxy.corp:8080"), ("proxy.corp", "proxy.corp:80"), ("http=a:1;https=b:2", "b:2"), ("socks5://10.0.0.1", "10.0.0.1:1080")] {
            assert_eq!(proxy_address(given).as_deref(), Some(want), "{given}");
        }
        assert_eq!(proxy_address(""), None);
    }

    #[test]
    fn the_other_sides_date_is_read() {
        assert_eq!(http_date("Thu, 01 Jan 1970 00:00:10 GMT"), Some(10));
        assert_eq!(http_date("Thu, 24 Dec 2026 12:00:00 GMT"), Some(1_798_113_600));
        assert_eq!(http_date("yesterday"), None);
    }

    #[test]
    fn an_image_that_cannot_come_says_which_trouble_it_was() {
        assert_eq!(no_image("", "alpine exited 1".into()), Failed::new("alpine exited 1", IMAGE_FIX));
        let limited = no_image("toomanyrequests: You have reached your pull rate limit", String::new());
        assert!(limited.text.contains("limits downloads") && limited.fix != IMAGE_FIX, "{limited:?}");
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
