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
    let setup = std::fs::create_dir_all(&ctx.work)
        .and_then(|_| std::fs::create_dir_all(&canary_dir))
        .and_then(|_| std::fs::write(&ctx.canary, &ctx.canary_token));
    let mut lines = Vec::new();
    let mut engine_down: Option<String> = None;
    for id in mode.ids() {
        let result = match (&setup, &engine_down) {
            (Err(e), _) => Err(Failed::new(format!("could not make the check's folders: {e}"), "Free some disk space in Ducky's data folder, then check again.")),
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
    let mark = if line.ok { "ok  " } else { "FAIL" };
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
/// `--out <report.json>` writes the lines too.
pub fn handle(call: &crate::cli::SandboxCall) -> u8 {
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
    jobs().lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), job.clone());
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
}
