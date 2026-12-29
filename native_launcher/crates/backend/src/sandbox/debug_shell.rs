//! A debug shell beside a container that has no shell of its own.
//!
//! A helper container of Ducky's own image joins the container's processes and network; the
//! container's files are at `/proc/1/root`. The kernel shows them only to exactly the user and
//! group the container's first process runs as, so a short look ([`probe_args`]) reads both as
//! numbers first: a name like `nginx` means nothing in Ducky's image. No right is ever added.
//! Where the files stay closed without one, the shell says so ([`CLOSED`]) and still shows
//! processes and network.
//!
//! The helper ends with the container it joined. While it is there Podman refuses to remove that
//! container (`has dependent containers`), so closing the terminal removes the helper ([`Ends`]).

use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::inventory::{self, Row};
use super::panel::{refusal, unsupported};
use super::rows;
use super::vm::caps::{limit_flags, CapsLevel};
use super::vm::image::{box_image, ensure_box_image, BoxImage};
use super::vm::{self, Commands, JobResult, JobSpec, Machine, OperationKey, OwnerKey};
use crate::api::Api;
use crate::terminals::manager::{shell_title, MANAGER, NO_VM, START_IT_FIRST};

type Fields = Map<String, Value>;

/// How long an agent's command may run; the tool itself ends after 300 s.
const LIMIT: Duration = Duration::from_secs(180);
const STEP: Duration = Duration::from_secs(60);
/// Most bytes of an agent's command that are answered.
const OUTPUT_BYTES: usize = 16_000;
const CLOSED: &str = "The container's files can't be read without an added right, and Ducky adds none. Its processes and network are visible.";
/// Said on the agent helper's stderr when `/proc/1/root` stays closed.
const CLOSED_MARK: &str = "ducky-files-closed";

/// The agent's command (`$1`): its output and errors as one stream, cut by `head` so a flood
/// ends there, and its own exit code.
const RUN: &str = r#"ls /proc/1/root/ >/dev/null 2>&1 || echo ducky-files-closed >&2
set -o pipefail
bash -c "$1" 2>&1 </dev/null | head -c 16000"#;

/// The person's shell; `$1` is said first when the files stay closed.
const SHELL: &str = r#"ls /proc/1/root/ >/dev/null 2>&1 || echo "$1"
exec bash"#;

fn podman(engine: &dyn Commands, args: &[String], timeout: Duration) -> Result<JobResult, String> {
    // A key of its own per call: the engine answers a known key from memory.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let op = OperationKey(format!("debug-shell:{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    let job = JobSpec { program: "podman".into(), args: args.to_vec(), cwd: None, env: Vec::new(), timeout };
    engine.run(&op, &OwnerKey::new("ducky", "debug-shell"), &job).map_err(|e| e.to_string())
}

/// What every helper starts with. `ducky.box` keeps it out of the lists, as Ducky's own.
fn helper_args(id: &str, level: CapsLevel) -> Vec<String> {
    let mut args: Vec<String> = ["run", "--rm", "--pull=never", "--log-driver=none", "--label=ducky.box=debug"].map(String::from).into();
    args.extend([format!("--label=ducky.debug={id}"), format!("--pid=container:{id}")]);
    args.extend(["--security-opt=no-new-privileges", "--workdir=/"].map(String::from));
    args.extend(limit_flags(level, 512, 1.0, 256));
    args
}

/// Who the container's first process runs as: any helper may read that, it needs no network.
fn probe_args(id: &str, level: CapsLevel, image: &str) -> Vec<String> {
    let mut args = helper_args(id, level);
    args.extend(["--network=none", image, "cat", "/proc/1/status"].map(String::from));
    args
}

/// The helper as the container's own user, in its network (so under its network rules).
fn joined_args(id: &str, user: &str, level: CapsLevel) -> Vec<String> {
    let mut args = helper_args(id, level);
    args.extend([format!("--network=container:{id}"), format!("--user={user}")]);
    args
}

fn shell_args(id: &str, user: &str, level: CapsLevel, image: &str, name: &str) -> Vec<String> {
    let mut args = joined_args(id, user, level);
    args.extend(["-it", "--name", name, image, "bash", "-c", SHELL, "debug", CLOSED].map(String::from));
    args
}

fn run_args(id: &str, user: &str, level: CapsLevel, image: &str, command: &str) -> Vec<String> {
    let mut args = joined_args(id, user, level);
    args.push(format!("--timeout={}", LIMIT.as_secs()));
    args.extend([image, "bash", "-c", RUN, "debug", command].map(String::from));
    args
}

/// `user:group` in `/proc/1/status`, the effective ones.
fn runs_as(status: &str) -> Option<String> {
    let id = |key: &str| status.lines().find_map(|line| line.strip_prefix(key))?.split_whitespace().nth(1)?.parse::<u32>().ok();
    Some(format!("{}:{}", id("Uid:")?, id("Gid:")?))
}

/// The containers as last listed, Ducky's own left out. No engine call.
fn listed() -> Vec<Row> {
    inventory::shared().and_then(|inv| inv.snapshot("service")).map(|snap| snap.rows).unwrap_or_default().into_iter().filter(|row| !rows::ducky_own(row)).collect()
}

/// `chat`'s own container; another chat's reads as missing.
fn own<'a>(rows: &'a [Row], chat: &str, name: &str) -> Result<&'a Row, Value> {
    rows.iter()
        .find(|row| !chat.is_empty() && !name.is_empty() && row.owner_chat == chat && row.name == name)
        .ok_or_else(|| refusal("not_found", format!("This chat has no container '{name}'."), None))
}

/// A listed container that runs and has a plain id to join.
fn joinable(row: &Row) -> Result<(), Value> {
    if row.state != "running" {
        let mut out = refusal("invalid", format!("{} is not running.", row.name), Some(START_IT_FIRST));
        out["reason"] = "stopped".into();
        return Err(out);
    }
    if row.id.is_empty() || !row.id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(refusal("invalid", format!("{} has no container id to join.", row.name), None));
    }
    Ok(())
}

fn failed(why: impl Into<String>) -> Value {
    refusal("failed", format!("The debug shell could not start: {}", why.into()), None)
}

fn last_words(out: &JobResult) -> String {
    let said = String::from_utf8_lossy(&out.stderr);
    said.lines().map(str::trim).rfind(|line| !line.is_empty()).unwrap_or("Podman gave no reason.").to_string()
}

/// Makes Ducky's image in `machine` as a tab job: longer than a call from the page lives.
fn make_image(machine: Machine) -> Value {
    let job = format!("tab-debug-helper{}", machine.chat().map(|chat| format!("-{chat}")).unwrap_or_default());
    let work = move || {
        let Some(engine) = vm::production_of(&machine) else { return failed(NO_VM) };
        match ensure_box_image(engine.as_ref()) {
            Ok(BoxImage::Ready(_)) => json!({"ok": true}),
            Ok(BoxImage::SettingUp) => refusal("setting_up", "Ducky's image is still being made.".into(), None),
            Err(why) => failed(why),
        }
    };
    let _ = super::tab_job(job, Box::new(work));
    refusal("setting_up", "Ducky is making the image with the debug tools (a few minutes, only the first time).".into(), Some("Try again when it is done."))
}

/// The `user:group` to join `id` as. Blocking.
fn user_of(engine: &dyn Commands, id: &str, level: CapsLevel, image: &str) -> Result<String, Value> {
    let looked = podman(engine, &probe_args(id, level, image), STEP).map_err(failed)?;
    if looked.exit_code != 0 {
        return Err(failed(last_words(&looked)));
    }
    runs_as(&String::from_utf8_lossy(&looked.stdout)).ok_or_else(|| failed("the container's user could not be read."))
}

/// The image is there, else it is being made and the answer says so. Blocking.
fn image_ready(engine: &dyn Commands) -> Result<String, Value> {
    let image = box_image();
    let there = podman(engine, &["image", "exists", &image].map(String::from), STEP).map_err(failed)?;
    if there.exit_code == 0 { Ok(image) } else { Err(make_image(engine.which())) }
}

/// Goes with the terminal: a closed one leaves its helper running in the VM otherwise.
struct Ends {
    machine: Machine,
    helper: String,
    hold: Option<Box<dyn Any + Send>>,
}

impl Drop for Ends {
    fn drop(&mut self) {
        let (machine, helper, hold) = (self.machine.clone(), std::mem::take(&mut self.helper), self.hold.take());
        // Off this thread: it may be an async one. The VM stays up until the helper is gone.
        std::thread::spawn(move || {
            let _ = vm::podman_quiet(&machine, &["rm", "-f", "-t", "0", "--ignore", &helper].map(String::from));
            drop(hold);
        });
    }
}

struct Open {
    argv: Vec<String>,
    env: Vec<(String, String)>,
    ends: Ends,
}

/// Everything before the terminal itself. Blocking.
fn prepare(row: &Row) -> Result<Open, Value> {
    joinable(row)?;
    let machine = inventory::machine_of(row);
    let engine = vm::production_of(&machine).ok_or_else(|| failed(NO_VM))?;
    let image = image_ready(engine.as_ref())?;
    let level = vm::caps_level(&machine);
    let user = user_of(engine.as_ref(), &row.id, level, &image)?;
    let started = vm::engine::started_of(&machine).ok_or_else(|| failed(NO_VM))?;
    let client = vm::podman_of(&machine).ok_or_else(|| failed(NO_VM))?;
    let helper = format!("ducky-debug-{}", crate::api::uuid4());
    let mut argv = vec![client.program.to_string_lossy().into_owned()];
    argv.extend(client.first_args);
    argv.extend(shell_args(&row.id, &user, level, &image, &helper));
    Ok(Open { argv, env: client.env, ends: Ends { machine, helper, hold: Some(Box::new(started.hold())) } })
}

/// The tab's calls; `name` is the panel method. `sandbox_debug_shell(row_id)` answers what
/// `sandbox_shell` answers.
pub async fn tab(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if name != "sandbox_debug_shell" {
        return unsupported(name);
    }
    let row_id = args.get("row_id").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let Some(row) = listed().into_iter().find(|row| row.id == row_id) else {
        return refusal("not_found", format!("No container '{row_id}' in the Sandbox tab; nothing was opened."), None);
    };
    let (chat, container) = (row.owner_chat.clone(), row.name.clone());
    let open = match tokio::task::spawn_blocking(move || prepare(&row)).await {
        Ok(Ok(open)) => open,
        Ok(Err(no)) => return no,
        Err(error) => return failed(error.to_string()),
    };
    let title = format!("{} debug", shell_title(&chat, &container, ""));
    // Ducky's tools folder, never a sandbox folder, as every container shell.
    let cwd = super::paths::tools_root();
    let mut opened = MANAGER.spawn_argv(&api, &open.argv, &cwd.to_string_lossy(), &title, &open.env, Some(Box::new(open.ends))).await;
    if opened["ok"] == true {
        MANAGER.set_debug_target(opened["session_id"].as_str().unwrap_or_default(), &chat, &container);
        opened["debug"] = true.into();
        opened["reused"] = false.into();
    }
    opened
}

/// An agent's call; `who` says which chat asks. `{name, command}`: one command, its output.
pub async fn agent(args: Value, who: Value) -> Value {
    let text = |from: &Value, key: &str| from[key].as_str().unwrap_or_default().trim().to_string();
    let (chat, name, command) = (text(&who, "conv_id"), text(&args, "name"), text(&args, "command"));
    if command.is_empty() {
        return refusal("invalid", "command is required.".into(), None);
    }
    let row = match own(&listed(), &chat, &name) {
        Ok(row) => row.clone(),
        Err(no) => return no,
    };
    tokio::task::spawn_blocking(move || {
        let machine = inventory::machine_of(&row);
        let Some(engine) = vm::production_of(&machine) else { return failed(NO_VM) };
        let ready = joinable(&row).and_then(|()| image_ready(engine.as_ref()));
        match ready {
            Ok(image) => run_one(engine.as_ref(), &row.id, vm::caps_level(&machine), &image, &command).unwrap_or_else(|no| no),
            Err(no) => no,
        }
    })
    .await
    .unwrap_or_else(|error| failed(error.to_string()))
}

/// One command beside the container `id`. Blocking.
fn run_one(engine: &dyn Commands, id: &str, level: CapsLevel, image: &str, command: &str) -> Result<Value, Value> {
    let user = user_of(engine, id, level, image)?;
    let began = std::time::Instant::now();
    // Podman ends the helper at `LIMIT`; the call itself gets a little longer.
    let ran = podman(engine, &run_args(id, &user, level, image, command), LIMIT + Duration::from_secs(20)).map_err(failed)?;
    // Podman's own code, with nothing from the command: the helper did not start.
    if ran.exit_code == 125 && ran.stdout.is_empty() {
        return Err(failed(last_words(&ran)));
    }
    let mut out = json!({"ok": true, "exit_code": ran.exit_code, "output": String::from_utf8_lossy(&ran.stdout), "user": user, "files": "/proc/1/root"});
    if ran.stdout.len() >= OUTPUT_BYTES {
        out["truncated"] = true.into();
    }
    if ran.exit_code != 0 && began.elapsed() >= LIMIT {
        out["timed_out"] = true.into();
    }
    if String::from_utf8_lossy(&ran.stderr).contains(CLOSED_MARK) {
        out["files"] = Value::Null;
        out["note"] = CLOSED.into();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::sandbox::vm::VmResult;

    const ID: &str = "4f1c0ffee";
    const STATUS: &str = "Name:\thttpd\nUid:\t1000\t1234\t1234\t1234\nGid:\t0\t0\t0\t0\n";

    /// Answers the look with `status` and the command with `ran`; keeps what was asked.
    struct Fake {
        status: (i32, &'static str),
        ran: (i32, &'static str, &'static str),
        asked: Mutex<Vec<Vec<String>>>,
    }

    impl Fake {
        fn new(status: (i32, &'static str), ran: (i32, &'static str, &'static str)) -> Self {
            Fake { status, ran, asked: Mutex::new(Vec::new()) }
        }
    }

    impl Commands for Fake {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            self.asked.lock().unwrap().push(job.args.clone());
            let (exit_code, stdout, stderr) = if job.args.iter().any(|a| a == "/proc/1/status") { (self.status.0, self.status.1, "") } else { self.ran };
            Ok(JobResult { exit_code, stdout: stdout.into(), stderr: stderr.into() })
        }
    }

    fn row(chat: &str, name: &str, state: &str) -> Row {
        Row { id: ID.into(), kind: "service".into(), name: name.into(), owner_chat: chat.into(), state: state.into(), detail: "{}".into() }
    }

    #[test]
    fn the_debug_box_has_no_added_rights() {
        let level = CapsLevel::Each;
        let all = [
            probe_args(ID, level, "ducky-box:1"),
            shell_args(ID, "1234:1234", level, "ducky-box:1", "ducky-debug-1"),
            run_args(ID, "1234:1234", level, "ducky-box:1", "--privileged"),
        ];
        for args in &all {
            // Podman's own options end at the image; what follows is the program's.
            let end = args.iter().position(|a| a == "ducky-box:1").unwrap();
            let options = &args[..end];
            for never in ["--privileged", "--cap-add", "--device", "--userns", "--volume", "-v", "--mount", "--ipc", "host"] {
                assert!(!options.iter().any(|a| a == never || a.starts_with(&format!("{never}=")) || a.ends_with("=host")), "{never}: {options:?}");
            }
            for want in ["--rm", "--security-opt=no-new-privileges", "--pid=container:4f1c0ffee", "--pull=never", "--label=ducky.box=debug"] {
                assert!(options.iter().any(|a| a == want), "{want}: {options:?}");
            }
        }
        assert!(all[0].contains(&"--network=none".to_string()), "the look needs no network");
        for args in &all[1..] {
            assert!(args.contains(&"--user=1234:1234".to_string()) && args.contains(&"--network=container:4f1c0ffee".to_string()), "{args:?}");
        }
        assert_eq!(all[2].last().unwrap(), "--privileged", "the command is one word, never an option");
    }

    #[test]
    fn only_the_chats_container_can_be_joined() {
        let rows = [row("chat-1", "shop-web-1", "running"), row("chat-2", "theirs", "running")];
        assert_eq!(own(&rows, "chat-1", "shop-web-1").unwrap().name, "shop-web-1");
        for (chat, name) in [("chat-1", "theirs"), ("", "theirs"), ("chat-1", ""), ("chat-1", ID)] {
            assert_eq!(own(&rows, chat, name).unwrap_err()["code"], "not_found", "{chat} {name}");
        }
        assert!(joinable(&rows[0]).is_ok());
        assert_eq!(joinable(&row("chat-1", "web", "stopped")).unwrap_err()["reason"], "stopped");
        for id in ["", "--privileged", "a b"] {
            assert!(joinable(&Row { id: id.into(), ..row("chat-1", "web", "running") }).is_err(), "{id:?}");
        }
    }

    #[test]
    fn it_joins_as_exactly_the_containers_user() {
        assert_eq!(runs_as(STATUS).as_deref(), Some("1234:0"), "the effective user, as numbers");
        assert_eq!(runs_as("Name:\thttpd\n"), None);
        let engine = Fake::new((0, STATUS), (3, "PID 1\n", ""));
        let out = run_one(&engine, ID, CapsLevel::Watched, "ducky-box:1", "ps aux; exit 3").unwrap();
        assert_eq!(out, json!({"ok": true, "exit_code": 3, "output": "PID 1\n", "user": "1234:0", "files": "/proc/1/root"}));
        let asked = engine.asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].contains(&"--user=1234:0".to_string()) && asked[1].ends_with(&["ps aux; exit 3".to_string()]), "{:?}", asked[1]);
    }

    #[test]
    fn files_that_stay_closed_are_said_plainly() {
        assert!(RUN.contains(CLOSED_MARK) && RUN.contains(&format!("head -c {OUTPUT_BYTES}")));
        let engine = Fake::new((0, STATUS), (0, "PID 1\n", "ducky-files-closed\n"));
        let out = run_one(&engine, ID, CapsLevel::Watched, "ducky-box:1", "ps aux").unwrap();
        assert_eq!((&out["ok"], &out["files"], &out["note"]), (&json!(true), &Value::Null, &json!(CLOSED)));
        assert_eq!(engine.asked.lock().unwrap().len(), 2, "never tried again with more rights");
    }

    #[test]
    fn a_helper_that_did_not_start_says_why() {
        let gone = Fake::new((125, ""), (0, "", ""));
        assert_eq!(run_one(&gone, ID, CapsLevel::Watched, "ducky-box:1", "ps").unwrap_err()["code"], "failed");
        assert_eq!(gone.asked.lock().unwrap().len(), 1, "the command never ran");
        let late = Fake::new((0, STATUS), (125, "", "Trying\nError: no such container\n"));
        let no = run_one(&late, ID, CapsLevel::Watched, "ducky-box:1", "ps").unwrap_err();
        assert!(no["error"].as_str().unwrap().ends_with("Error: no such container"), "{no}");
    }
}
