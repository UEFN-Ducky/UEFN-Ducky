//! Start a sandbox's stdio MCP server inside the sandbox walls (S3.5): the walls helper wraps
//! the server's argv and passes its piped stdin and stdout through.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tokio::io::AsyncReadExt;
use tokio::process::ChildStderr;
use tokio::task::JoinHandle;

use crate::sandbox::walls::{Leases, Wrap};

/// One program start: what to run, its arguments and the variables added to its env. A walled
/// Windows start also has its folder on the sandbox's drive letter (`cwd`) and that letter's
/// leases (`held`): keep them until the server has exited, or the letter can go to another
/// sandbox under it (S1.18o).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub held: Leases,
}

/// `launch` wrapped by the walls: the `Wrap`'s program and args, the variables the session
/// already added then the `Wrap`'s, its folder on the letter and its leases.
pub fn wrapped_launch(launch: Launch, w: Wrap) -> Launch {
    let cwd = w.cwd();
    Launch { program: w.program, args: w.args, env: launch.env.into_iter().chain(w.env).collect(), cwd, held: w.held }
}

/// The walls for a launch, given the server's working folder, its launch and the env names it
/// keeps: `None` = walls off (start as before); `Some(Ok)` = start this wrapped launch (the
/// helper and its rules variable); `Some(Err)` = refused, the error is the fix and the tool's
/// answer (never an unwalled start).
pub type Walls = fn(workdir: &Path, launch: Launch, env_keep: &[String]) -> Option<Result<Launch, String>>;

static WALLS: OnceLock<Walls> = OnceLock::new();

/// Swaps the walls decision (tests, a future owner); the default is [`from_wrapper`].
pub fn connect_walls(walls: Walls) {
    let _ = WALLS.set(walls);
}

/// No walls: the launch as given.
pub fn walls_off(_: &Path, _: Launch, _: &[String]) -> Option<Result<Launch, String>> {
    None
}

/// S2.9's one wrapper decision (`walls::wrapper::for_launch`) as MCP sessions take it.
pub fn from_wrapper(workdir: &Path, launch: Launch, env_keep: &[String]) -> Option<Result<Launch, String>> {
    let got = crate::sandbox::walls::wrapper::for_launch(workdir, &launch.program, &launch.args, env_keep);
    got.map(|got| got.map(|w| wrapped_launch(launch, w)))
}

/// A wrapper answer as a [`Launch`] (folder, env and leases kept): an error (`NO_LETTER`
/// among them) stays the answer.
pub fn as_launch(got: Option<Result<Wrap, String>>) -> Option<Result<Launch, String>> {
    got.map(|got| got.map(|w| wrapped_launch(Launch::default(), w)))
}

pub fn walls() -> Walls {
    WALLS.get().copied().unwrap_or(from_wrapper)
}

/// A refusal as the agent reads it: "start it through the VM" with no box for the folder (the
/// caller found none) means the box is still starting or failed, which is what it says.
pub fn box_not_ready_or(fix: String) -> String {
    if fix == crate::sandbox::walls::wrapper::IN_THE_VM { super::apps::BOX_NOT_READY.to_string() } else { fix }
}

/// What to start for `exe args` in `workdir` (no VM box holds it), and whether the walls wrap it.
pub fn plan(walls: Walls, workdir: &Path, exe: &Path, args: &[String], env_keep: &[String]) -> Result<(Launch, bool), String> {
    let launch = Launch { program: exe.to_path_buf(), args: args.to_vec(), ..Launch::default() };
    match walls(workdir, launch.clone(), env_keep) {
        None => Ok((launch, false)),
        Some(Ok(wrapped)) => Ok((wrapped, true)),
        Some(Err(fix)) => Err(box_not_ready_or(fix)),
    }
}

/// The watchdog row's name for a server (`<chat>/<this>`; the socket notice shows it).
pub fn watched_name(exe: &Path) -> String {
    format!("mcp {}", exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
}

// A VM sandbox (S6.7) is the one sandbox apps use: same box, same engine hook
// (`apps::connect_vm`; no engine lookup on main yet, so `vm_for` answers natively until then).
pub use super::apps::{box_path, vm_for, VmBox};

pub const LINUX_HINT: &str = "This sandbox is a Linux VM: start the server with node or python.";
/// `look` in a VM sandbox lists `windows: []`; `capture` answers this.
pub const NO_WINDOWS: &str = "A VM sandbox has no windows.";

// The server leads its own process group (pid file $1); the stop ends that group.
use super::apps::{SESSION as GROUP_LEADER, STOP as KILL_GROUP};

/// The `podman exec -i` that starts `exe args` in the VM box with stdin and stdout passed
/// straight through, and the one that kills what it left running (its process group).
/// `env` = the caller's variables (host paths would mean nothing in the box).
pub fn plan_vm(vm: &VmBox, exe: &Path, args: &[String], workdir: &Path, env: &[(String, String)], tag: &str) -> Result<(Launch, Launch), String> {
    let windows_only = exe.extension().and_then(|e| e.to_str()).is_some_and(|e| ["exe", "cmd", "bat", "com", "ps1"].contains(&e.to_ascii_lowercase().as_str()));
    if windows_only {
        return Err(LINUX_HINT.into());
    }
    let outside = || "The command is outside the VM sandbox's folder.".to_string();
    let (box_exe, box_dir) = (box_path(vm, exe).ok_or_else(outside)?, box_path(vm, workdir).ok_or_else(outside)?);
    let pidfile = format!("/tmp/ducky-mcp-{tag}.pgid");
    let mut start = vec!["exec".to_string(), "-i".into(), "-w".into(), box_dir];
    for (name, value) in env {
        start.extend(["-e".to_string(), format!("{name}={value}")]);
    }
    start.extend([vm.container.clone(), "sh".into(), "-c".into(), GROUP_LEADER.into(), GROUP_LEADER.into(), pidfile.clone(), box_exe]);
    start.extend(args.iter().cloned());
    let kill = ["exec", vm.container.as_str(), "sh", "-c", KILL_GROUP, pidfile.as_str()].map(str::to_string).to_vec();
    let launch = |args: Vec<String>| Launch { program: vm.podman.clone(), args: vm.podman_args.iter().cloned().chain(args).collect(), env: vm.podman_env.clone(), ..Launch::default() };
    Ok((launch(start), launch(kill)))
}

/// Runs a VM session's cleanup (`plan_vm`'s second launch); a failure only leaves strays.
pub async fn run_cleanup(cleanup: Launch) {
    let mut kill = tokio::process::Command::new(&cleanup.program);
    kill.args(&cleanup.args).env_clear().envs(cleanup.env).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    kill.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), kill.status()).await;
}

/// The helper's exit code when it could not raise the walls.
pub const HELPER_FAILED: i32 = 125;
const STDERR_KEEP: usize = 4000;

/// Why the session closed before its first answer, when the helper says the walls did not start.
pub fn walls_failed(code: Option<i32>, stderr: &str) -> Option<String> {
    (code == Some(HELPER_FAILED)).then(|| format!("the sandbox walls did not start: {}", stderr.trim()))
}

/// Drains a walled server's stderr so a chatty server never blocks on a full pipe; the task's
/// answer is its first `STDERR_KEEP` bytes (where the helper says why it failed).
pub fn keep_stderr(mut stderr: ChildStderr) -> JoinHandle<String> {
    tokio::spawn(async move {
        let (mut kept, mut chunk) = (Vec::new(), [0u8; 4096]);
        while let Ok(read) = stderr.read(&mut chunk).await {
            if read == 0 {
                break;
            }
            let room = STDERR_KEEP.saturating_sub(kept.len());
            kept.extend_from_slice(&chunk[..read.min(room)]);
        }
        String::from_utf8_lossy(&kept).into_owned()
    })
}
