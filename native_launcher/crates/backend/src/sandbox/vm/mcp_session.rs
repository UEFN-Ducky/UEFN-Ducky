//! Start a sandbox's stdio MCP server inside the sandbox walls (S3.5): the walls helper wraps
//! the server's argv and passes its piped stdin and stdout through.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tokio::io::AsyncReadExt;
use tokio::process::ChildStderr;
use tokio::task::JoinHandle;

/// One program start: what to run, its arguments and the variables added to its env.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// `walls::for_path` as MCP sessions use it, given the server's working folder, its launch and
/// the env names it keeps: `None` = walls off (start as before); `Some(Ok)` = start this
/// wrapped launch (the helper and its rules variable); `Some(Err)` = no walls here, the error
/// is the fix and the tool's answer.
pub type Walls = fn(workdir: &Path, launch: Launch, env_keep: &[String]) -> Option<Result<Launch, String>>;

static WALLS: OnceLock<Walls> = OnceLock::new();

/// The walls owner connects `walls::for_path` here once at startup.
pub fn connect_walls(walls: Walls) {
    let _ = WALLS.set(walls);
}

// ponytail: until walls::for_path is connected, sessions start as before.
pub fn walls_off(_: &Path, _: Launch, _: &[String]) -> Option<Result<Launch, String>> {
    None
}

pub fn walls() -> Walls {
    WALLS.get().copied().unwrap_or(walls_off)
}

/// What to start for `exe args` in `workdir`, and whether the walls wrap it.
pub fn plan(walls: Walls, workdir: &Path, exe: &Path, args: &[String], env_keep: &[String]) -> Result<(Launch, bool), String> {
    let launch = Launch { program: exe.to_path_buf(), args: args.to_vec(), env: Vec::new() };
    match walls(workdir, launch.clone(), env_keep) {
        None => Ok((launch, false)),
        Some(Ok(wrapped)) => Ok((wrapped, true)),
        Some(Err(fix)) => Err(fix),
    }
}

/// A sandbox that lives in Ducky's Linux VM (S6.7): the podman client that reaches it, the
/// variables that client needs (its private profile), the container (`ducky-<ownerKey>`) and
/// where the sandbox folder sits inside the box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmBox {
    pub podman: PathBuf,
    pub podman_env: Vec<(String, String)>,
    pub container: String,
    pub host_root: PathBuf,
    pub box_root: String,
}

/// The VM box for a sandbox folder, `None` when it runs natively.
pub type VmFor = fn(sandbox: &Path) -> Option<VmBox>;

static VM: OnceLock<VmFor> = OnceLock::new();

/// The VM engine owner connects its lookup here once at startup.
pub fn connect_vm(vm: VmFor) {
    let _ = VM.set(vm);
}

// ponytail: until the VM engine is connected, every sandbox runs natively.
pub fn no_vm(_: &Path) -> Option<VmBox> {
    None
}

pub fn vm_for() -> VmFor {
    VM.get().copied().unwrap_or(no_vm)
}

/// `host` inside the box (`vm::box_path`): the same place under `box_root`, `/`-separated.
pub fn box_path(vm: &VmBox, host: &Path) -> Option<String> {
    let rest = host.strip_prefix(&vm.host_root).ok()?;
    let parts: Vec<String> = rest.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect();
    Some(std::iter::once(vm.box_root.trim_end_matches('/').to_string()).chain(parts).collect::<Vec<_>>().join("/"))
}

pub const LINUX_HINT: &str = "This sandbox is a Linux VM: start the server with node or python.";
/// `look` in a VM sandbox lists `windows: []`; `capture` answers this.
pub const NO_WINDOWS: &str = "A VM sandbox has no windows.";

// Makes the server its own process group's leader (re-exec under setsid when it isn't),
// writes that group's id to the pid file ($1), then becomes the server.
const GROUP_LEADER: &str = r#"[ "$(cut -d' ' -f5 /proc/$$/stat)" = "$$" ] || exec setsid sh -c "$0" "$0" "$@"; echo $$ > "$1"; shift; exec "$@""#;
// Kills the group the pid file names (never group 0 or 1), then drops the file.
const KILL_GROUP: &str = r#"g=$(cat "$0" 2>/dev/null); [ "${g:-0}" -gt 1 ] && kill -KILL -- "-$g"; rm -f "$0""#;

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
    let launch = |args| Launch { program: vm.podman.clone(), args, env: vm.podman_env.clone() };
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
