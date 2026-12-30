//! Shared kit for the live walls cases (`tests/walls_live.rs` and its modules).
//!
//! Frozen after its first delivery: case modules build on this API and add their own
//! helpers next to their cases, never here.
//!
//! - [`DataRoot`]: one throwaway folder per fixture, with the child's home, app data and
//!   temp folders inside it. It removes only itself, and only a folder holding its marker.
//! - [`Canary`]: a fake secret file the walls must keep hidden or untouched.
//! - [`ChildGuard`] and [`DataRoot::run`]: every child is killed when its guard drops,
//!   and every run has a timeout and leaves a [`Transcript`].
//! - [`Snapshot`]: files and bytes under a root, to compare before and after.
//! - [`Host`] and [`require_host`]: a case names the OSes it runs on; anything else skips
//!   with the reason.
//!
//! Nothing here reads the real user's folders, keys or tokens, or calls a real service:
//! children get their home and app data inside the root, and secret-looking variables
//! are removed from their environment.

#![allow(dead_code)] // each case module uses its own part of the kit

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The file that marks a folder as a data root this kit made (and may remove).
pub const MARKER: &str = ".walls-live-root";
/// Variable names a child never inherits when they contain one of these (upper case).
const SECRET_HINTS: &[&str] = &["TOKEN", "SECRET", "PASSWORD", "PASSWD", "API_KEY", "APIKEY", "CREDENTIAL", "AUTH", "COOKIE", "SESSION"];
/// Whole variable families a child never inherits: cloud and AI provider logins.
const SECRET_PREFIXES: &[&str] = &["ANTHROPIC_", "OPENAI_", "GITHUB_", "GH_", "AWS_", "AZURE_", "GOOGLE_", "GCP_", "DOCKER_", "NPM_", "CARGO_REGISTRIES_"];

/// True for a variable a child must not inherit.
pub fn is_secret_name(name: &OsStr) -> bool {
    let upper = name.to_string_lossy().to_ascii_uppercase();
    SECRET_HINTS.iter().any(|h| upper.contains(h)) || SECRET_PREFIXES.iter().any(|p| upper.starts_with(p))
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A name no other fixture in any process gets: pid, clock and a counter.
fn unique(prefix: &str) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{prefix}-{}-{nanos}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// The folder every data root lives in. `WALLS_LIVE_BASE` moves it (CI scratch disks).
pub fn base_dir() -> PathBuf {
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    pick_base(var("WALLS_LIVE_BASE"), var("ProgramData"), cfg!(all(windows, target_arch = "aarch64")), std::env::temp_dir())
}

/// [`base_dir`] from its inputs. On Windows ARM64 the default is `%ProgramData%\ducky-walls-live`,
/// beside where the product keeps its own root (`%ProgramData%\UEFN-Ducky-<SID>`), never in it:
/// - `%TEMP%` is under the profile, which the walls deny by its full name, and llvm-mingw's
///   clang resolves its own folder to that name before starting `ld.lld` ("Permission denied").
/// - `RUNNER_TEMP` (`D:\a\_temp`) failed every path resolution inside the walls on the runner
///   (cargo canonicalize, node realpath, git's cwd: "Access is denied"), while the same
///   layout resolves under `%ProgramData%` (checked inside MXC with realpath and git status).
// ponytail: ARM64 only (the one runner whose Rust links through llvm-mingw); every Windows
// runner if another tool resolves its own folder.
pub fn pick_base(given: Option<PathBuf>, program_data: Option<PathBuf>, windows_arm64: bool, temp: PathBuf) -> PathBuf {
    let absolute = |p: &PathBuf| p.is_absolute();
    given
        .filter(absolute)
        .or_else(|| program_data.filter(absolute).filter(|_| windows_arm64).map(|p| p.join("ducky-walls-live")))
        .unwrap_or_else(|| temp.join("ducky-walls-live"))
}

/// One fixture's own folder. Dropping it removes it.
#[derive(Debug)]
pub struct DataRoot {
    path: PathBuf,
}

impl DataRoot {
    /// A new, empty root with `home`, `local`, `roaming`, `tmp`, `outside` inside.
    pub fn new(label: &str) -> io::Result<Self> {
        let base = base_dir();
        fs::create_dir_all(&base)?;
        let label: String = label.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).take(40).collect();
        let path = base.join(unique(&label));
        fs::create_dir(&path)?; // fails if it exists: never adopt a folder we did not make
        fs::write(path.join(MARKER), std::process::id().to_string())?;
        for sub in ["home", "local", "roaming", "tmp", "outside"] {
            fs::create_dir(path.join(sub))?;
        }
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    /// The child's home (`HOME`, `USERPROFILE`).
    pub fn home(&self) -> PathBuf {
        self.path.join("home")
    }
    /// The child's `LOCALAPPDATA`; Ducky's data folder is `UEFN-Ducky` in it on every OS.
    pub fn app_data(&self) -> PathBuf {
        self.path.join("local").join("UEFN-Ducky")
    }
    /// A folder outside the walls of anything this root runs: canaries go here.
    pub fn outside(&self) -> PathBuf {
        self.path.join("outside")
    }

    /// `program` with this root's home, app data and temp folders, and no secrets.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut cmd = Command::new(program);
        for (name, _) in std::env::vars_os().filter(|(name, _)| is_secret_name(name)) {
            cmd.env_remove(&name);
        }
        let (home, local, roaming, tmp) = (self.home(), self.path.join("local"), self.path.join("roaming"), self.path.join("tmp"));
        // The run's own sandboxes folder (`walls_row.py` gives one) is not this root's.
        cmd.env("DUCKY_TESTS_ISOLATED_APPDATA", "1")
            .env_remove("DUCKY_TESTS_SANDBOX_BASE")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("LOCALAPPDATA", &local)
            .env("APPDATA", &roaming)
            .env("XDG_DATA_HOME", &local)
            .env("XDG_CONFIG_HOME", &roaming)
            .env("XDG_CACHE_HOME", tmp.join("cache"))
            .env("TMP", &tmp)
            .env("TEMP", &tmp)
            .env("TMPDIR", &tmp)
            .current_dir(&self.path);
        cmd
    }

    /// Runs `cmd` to its end or `timeout`, whichever comes first, and prints its
    /// transcript (libtest shows it when the case fails).
    pub fn run(&self, cmd: &mut Command, timeout: Duration) -> io::Result<Transcript> {
        let transcript = run_with_timeout(cmd, timeout)?;
        eprintln!("{}", transcript.text());
        Ok(transcript)
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot::of(&self.path)
    }

    /// Removes this root now and reports why it could not.
    pub fn remove(mut self) -> io::Result<()> {
        self.remove_own_vm();
        let path = std::mem::take(&mut self.path);
        remove_owned(&path)
    }

    /// The Linux VM a backend made in this root's own data folder goes with the root (a shared
    /// `WALLS_LIVE_DATA` VM is elsewhere and stays).
    fn remove_own_vm(&self) {
        let shared = std::env::var_os("WALLS_LIVE_DATA").map(PathBuf::from);
        crate::vm_teardown::remove_own_vm(&self.app_data(), shared.as_deref());
    }
}

impl Drop for DataRoot {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            self.remove_own_vm();
            let _ = remove_owned(&self.path);
        }
    }
}

/// A child (made by [`DataRoot::command`]) that uses the Linux VM set up in `data`
/// (`WALLS_LIVE_DATA`): Ducky's data is there, and its sandboxes are where that VM shows them.
pub fn in_vm_data(cmd: &mut Command, data: &Path) {
    in_vm_data_with(cmd, data, &own_sandboxes().unwrap_or_else(|why| panic!("walls-live: {why}")));
}

/// This test process's own sandboxes folder, refused when it is an installed Ducky's: a child
/// given that one cleared the person's sandboxes (`vm_teardown::refuse_real`).
pub fn own_sandboxes() -> Result<PathBuf, String> {
    let root = backend::sandbox::paths::root();
    crate::vm_teardown::refuse_real(None, Some(&root)).map(|()| root)
}

/// The VM shows one sandboxes folder at `/ducky/data`: the one of the process that set it up
/// or woke it last (this test process, its `guests::` cases). On Windows that is the Windows
/// layout's (`%ProgramData%\UEFN-Ducky-<SID>\sandboxes`; on a PC with a Ducky of its own the run
/// has a throwaway one, [`own_sandboxes`]), while an isolated child put its
/// sandboxes in its app data: every box and image mount of the child failed `statfs
/// /ducky/data/<its sandbox>/logs: no such file or directory` (CI round 5, vm-fallback-x64).
/// The child keeps its sandboxes in `shown` (`DUCKY_TESTS_SANDBOX_BASE`, honoured because the
/// child is isolated).
pub fn in_vm_data_with(cmd: &mut Command, data: &Path, shown: &Path) {
    cmd.env("LOCALAPPDATA", data).env("XDG_DATA_HOME", data);
    match shown.parent().filter(|base| base.is_absolute()) {
        Some(base) => cmd.env("DUCKY_TESTS_SANDBOX_BASE", base),
        None => cmd.env_remove("DUCKY_TESTS_SANDBOX_BASE"),
    };
}

/// Removes `path` only when it sits directly in [`base_dir`] and holds [`MARKER`].
/// Links inside are removed, never followed (`remove_dir_all`).
pub fn remove_owned(path: &Path) -> io::Result<()> {
    let refuse = |why: &str| Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("not removing {}: {why}", path.display())));
    let base = fs::canonicalize(base_dir())?;
    let real = fs::canonicalize(path)?;
    if real.parent() != Some(base.as_path()) {
        return refuse("not a data root of this kit");
    }
    if !fs::symlink_metadata(real.join(MARKER)).map(|m| m.is_file()).unwrap_or(false) {
        return refuse("no marker in it");
    }
    fs::remove_dir_all(real)
}

/// Removes roots a killed or crashed run left behind: marked roots whose marker is
/// older than `max_age`. Folders without a marker are never touched.
pub fn sweep_abandoned(max_age: Duration) -> io::Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    let entries = match fs::read_dir(base_dir()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(removed),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let age = fs::metadata(path.join(MARKER)).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if age.is_some_and(|age| age > max_age) && remove_owned(&path).is_ok() {
            removed.push(path);
        }
    }
    Ok(removed)
}

/// A fake secret with a random-looking token. It proves the walls hid or kept it;
/// it is never a real key.
#[derive(Debug)]
pub struct Canary {
    pub path: PathBuf,
    token: String,
}

impl Canary {
    /// Writes `outside/<name>` in `root`.
    pub fn plant(root: &DataRoot, name: &str) -> io::Result<Self> {
        let path = root.outside().join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let token = unique("ducky-walls-canary");
        fs::write(&path, &token)?;
        Ok(Self { path, token })
    }
    pub fn token(&self) -> &str {
        &self.token
    }
    /// Still there with the same content.
    pub fn intact(&self) -> bool {
        fs::read_to_string(&self.path).is_ok_and(|text| text == self.token)
    }
    /// True when `text` (a child's output, a file it wrote) contains the token.
    pub fn leaked_into(&self, text: &str) -> bool {
        text.contains(&self.token)
    }
}

/// A child that is killed and reaped when this drops: a failing case leaves no process.
/// ponytail: kills the direct child only; cases whose child starts its own children
/// tear those down through the walls API they test (job object, cgroup, process group).
#[derive(Debug)]
pub struct ChildGuard(pub Child);

impl ChildGuard {
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        cmd.spawn().map(Self)
    }
    pub fn id(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

/// What one command did.
#[derive(Debug, Clone)]
pub struct Transcript {
    pub argv: Vec<String>,
    /// Exit code; `None` when it was killed or ended by a signal.
    pub code: Option<i32>,
    pub timed_out: bool,
    pub elapsed: Duration,
    pub stdout: String,
    pub stderr: String,
}

impl Transcript {
    pub fn ok(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }
    pub fn text(&self) -> String {
        let end = if self.timed_out { "timed out".to_string() } else { format!("exit {:?}", self.code) };
        format!("$ {}\n[{end} after {:.1}s]\n--- stdout\n{}\n--- stderr\n{}", self.argv.join(" "), self.elapsed.as_secs_f64(), self.stdout, self.stderr)
    }
}

/// Grace for a pipe after its child ended: longer means a leftover grandchild holds it.
const PIPE_GRACE: Duration = Duration::from_secs(2);
const HELD: &str = "<pipe still held by a leftover process>";

/// Runs `cmd` with piped output, kills it at `timeout`, and returns its transcript.
pub fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<Transcript> {
    let argv = std::iter::once(cmd.get_program()).chain(cmd.get_args()).map(|a| a.to_string_lossy().into_owned()).collect();
    let started = Instant::now();
    let mut guard = ChildGuard::spawn(cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()))?;
    let out = drain(guard.0.stdout.take());
    let err = drain(guard.0.stderr.take());
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = guard.0.try_wait()? {
            break Some(status);
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            let _ = guard.0.kill();
            break guard.0.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let elapsed = started.elapsed();
    Ok(Transcript {
        argv,
        code: if timed_out { None } else { status.and_then(|s| s.code()) },
        timed_out,
        elapsed,
        stdout: out.text(),
        stderr: err.text(),
    })
}

/// A pipe read as it fills: a grandchild that keeps it open past the grace (npm's own
/// update check, a detached helper) adds [`HELD`] but never takes what the child wrote.
struct Drained {
    bytes: Arc<Mutex<Vec<u8>>>,
    ended: mpsc::Receiver<()>,
}

impl Drained {
    fn text(self) -> String {
        let ended = self.ended.recv_timeout(PIPE_GRACE).is_ok();
        let text = String::from_utf8_lossy(&self.bytes.lock().unwrap_or_else(|p| p.into_inner())).into_owned();
        if ended { text } else { format!("{text}\n{HELD}") }
    }
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> Drained {
    let (tx, ended) = mpsc::channel();
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&bytes);
    std::thread::spawn(move || {
        if let Some(mut pipe) = pipe {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => sink.lock().unwrap_or_else(|p| p.into_inner()).extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        let _ = tx.send(());
    });
    Drained { bytes, ended }
}

/// Files and bytes under a folder at one moment (links are counted, never followed).
/// ponytail: disk only; memory and CPU numbers come from the budgets API the caps cases test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub files: u64,
    pub bytes: u64,
}

impl Snapshot {
    pub fn of(dir: &Path) -> Self {
        let mut snap = Self { files: 0, bytes: 0 };
        let mut todo = vec![dir.to_path_buf()];
        while let Some(dir) = todo.pop() {
            for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                match entry.file_type() {
                    Ok(t) if t.is_dir() => todo.push(entry.path()),
                    Ok(_) => {
                        snap.files += 1;
                        snap.bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                    }
                    Err(_) => {}
                }
            }
        }
        snap
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Windows,
    MacOs,
    Linux,
}

pub const ANY_HOST: &[Host] = &[Host::Windows, Host::MacOs, Host::Linux];

pub fn current_host() -> Option<Host> {
    if cfg!(windows) {
        Some(Host::Windows)
    } else if cfg!(target_os = "macos") {
        Some(Host::MacOs)
    } else if cfg!(target_os = "linux") {
        Some(Host::Linux)
    } else {
        None
    }
}

/// `Ok(host)` when this PC is one of `allowed`; otherwise the reason to skip.
pub fn require_host(allowed: &[Host]) -> Result<Host, String> {
    match current_host() {
        Some(host) if allowed.contains(&host) => Ok(host),
        host => Err(format!("walls-live: skipped, this host is {} and the case runs on {allowed:?}", host.map_or_else(|| std::env::consts::OS.to_string(), |h| format!("{h:?}")))),
    }
}

/// For a case's first line: `let Some(host) = support::host_or_skip(&[Host::Linux]) else { return };`
pub fn host_or_skip(allowed: &[Host]) -> Option<Host> {
    require_host(allowed).map_err(|why| eprintln!("{why}")).ok()
}

/// `sandbox_stack_up` is two calls: without `revision` it only checks the file and answers
/// `{"ok":true,"revision":…}`; the same call with that revision starts the stack. `call` sends
/// one call and gives back its answer, `json` reads that answer's JSON. A check that is not ok
/// (a refusal, a broken call) is the answer: nothing was started.
#[track_caller]
pub fn stack_up<R>(file: &str, name: &str, mut call: impl FnMut(serde_json::Value) -> R, json: impl Fn(&R) -> &serde_json::Value) -> R {
    let checked = call(serde_json::json!({"file": file, "name": name}));
    if json(&checked)["ok"] != true {
        return checked;
    }
    let revision = match json(&checked)["revision"].as_str() {
        Some(revision) => revision.to_string(),
        None => panic!("sandbox_stack_up checked {file} but gave no revision: {}", json(&checked)),
    };
    call(serde_json::json!({"file": file, "name": name, "revision": revision}))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_pipe_a_grandchild_still_holds_keeps_what_the_child_wrote() {
        // The child prints and ends; its background sleep keeps stdout open past the grace.
        let t = run_with_timeout(Command::new("sh").args(["-c", "echo running 1 test; sleep 6 2>/dev/null & exit 0"]), Duration::from_secs(20)).unwrap();
        assert!(t.ok(), "{}", t.text());
        assert!(t.stdout.starts_with("running 1 test\n") && t.stdout.ends_with(HELD), "{}", t.text());
        assert_eq!(t.stderr, "", "stderr was not held");
    }

    #[test]
    fn a_pipe_that_closes_gives_its_whole_text() {
        let t = run_with_timeout(Command::new("sh").args(["-c", "echo out; echo err >&2"]), Duration::from_secs(20)).unwrap();
        assert_eq!((t.code, t.stdout.as_str(), t.stderr.as_str()), (Some(0), "out\n", "err\n"));
    }
}
