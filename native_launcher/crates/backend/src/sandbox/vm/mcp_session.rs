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
