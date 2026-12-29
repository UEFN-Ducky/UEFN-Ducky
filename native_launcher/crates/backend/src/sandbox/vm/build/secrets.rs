//! A saved secret for one build; its value never reaches an argument, a log or the image.
//!
//! The person saves a name and a value in the Sandbox tab; the value sits in the OS credential
//! store (`registry::OsVault`) and a build names it. [`stage`] writes the values a build needs
//! (and its SSH key, `ssh`) into a private folder in the VM's memory, over stdin. The build's
//! arguments carry that folder's path only, and dropping [`Staged`] removes it, whichever way
//! the build ended.
//!
//! Such a build's client runs inside the VM (`Options::client_in_vm`): Podman's remote client
//! would write each secret as a plain file into the build folder, where the sandbox reads it.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Map, Value};

use super::super::engine::{self, Os, Paths};
use super::super::Engine;
use super::{ssh, Options};
use crate::api::Api;
use crate::sandbox::panel::refusal;
use crate::sandbox::platform_notice;
use crate::sandbox::registry::{OsVault, Secret, Vault};

type Fields = Map<String, Value>;

/// Stands for the build's folder in the VM until [`Staged::fill`] puts its path in.
pub const FOLDER: &str = "@DUCKY_BUILD_FILES@";
/// The builder's own limit for one secret.
const MAX_VALUE: usize = 500 * 1024;
/// One small file into or out of the VM.
const GUEST_CALL: Duration = Duration::from_secs(60);

static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$").expect("secret name"));

/// Why `name` can't be a secret's name; Ok when it can.
fn check_name(name: &str) -> Result<(), String> {
    let upper = name.to_uppercase();
    if upper.starts_with("GIT_AUTH_") || upper.starts_with("HTTP_AUTH_") {
        return Err(format!("'{name}' does nothing here: Ducky's builder has no login for a private address in ADD. Clone it first, then COPY the folder."));
    }
    if !NAME.is_match(name) {
        return Err(format!("'{name}' is not a secret's name: letters, digits, '.', '_' and '-', at most 63."));
    }
    Ok(())
}

/// The arguments for `podman build`; none when nothing of this group is set. The paths hold
/// [`FOLDER`] until [`Staged::fill`].
pub fn args(options: &Options) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for name in &options.secrets {
        check_name(name)?;
        let value = format!("id={name},src={FOLDER}/{}", file_name(name));
        if !out.contains(&value) {
            out.extend(["--secret".to_string(), value]);
        }
    }
    Ok(out)
}

fn file_name(name: &str) -> String {
    format!("secret-{name}")
}

/// What the build's notes say about its secrets.
pub fn notes(options: &Options) -> Vec<String> {
    if options.secrets.is_empty() {
        return Vec::new();
    }
    vec!["A changed secret does not rebuild a cached step: build without cache after changing one.".into()]
}

// ---------------------------------------------------------------- the saved ones

/// The saved secrets: names in a file, values in the OS credential store.
pub struct Saved {
    dir: PathBuf,
    vault: Box<dyn Vault>,
}

/// One change of the names file at a time.
static CHANGE: Mutex<()> = Mutex::new(());

#[allow(clippy::disallowed_methods)] // sync: async callers wrap it in spawn_blocking
impl Saved {
    pub fn new(dir: PathBuf, vault: Box<dyn Vault>) -> Self {
        Self { dir, vault }
    }

    pub fn this_ducky() -> Self {
        let dir = crate::app_data_dir().join("sandbox").join("build-secrets");
        let vault = Box::new(OsVault::new(dir.join("values")));
        Self::new(dir, vault)
    }

    fn key(name: &str) -> String {
        format!("build-secret:{name}")
    }

    pub fn names(&self) -> Result<Vec<String>, String> {
        match std::fs::read_to_string(self.dir.join("names.json")) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("The list of build secrets can't be read: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(format!("The list of build secrets can't be read: {e}")),
        }
    }

    fn write_names(&self, names: &[String]) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("The list of build secrets can't be saved: {e}");
        std::fs::create_dir_all(&self.dir).map_err(failed)?;
        std::fs::write(self.dir.join("names.json"), json!(names).to_string()).map_err(failed)
    }

    pub fn add(&self, name: &str, value: &Secret) -> Result<(), String> {
        check_name(name)?;
        if value.expose().is_empty() {
            return Err("Type the secret's value.".into());
        }
        if value.expose().len() > MAX_VALUE {
            return Err("A build secret can be at most 500 KB.".into());
        }
        let _one = CHANGE.lock().unwrap_or_else(|p| p.into_inner());
        let mut names = self.names()?;
        self.vault.put(&Self::key(name), value).map_err(|e| format!("This PC's credential store did not take the secret: {e}"))?;
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
            names.sort();
            self.write_names(&names)?;
        }
        Ok(())
    }

    pub fn remove(&self, name: &str) -> Result<(), String> {
        let _one = CHANGE.lock().unwrap_or_else(|p| p.into_inner());
        let mut names = self.names()?;
        if !names.iter().any(|n| n == name) {
            return Err(unknown(name, &names));
        }
        self.vault.remove(&Self::key(name)).map_err(|e| format!("This PC's credential store did not remove the secret: {e}"))?;
        names.retain(|n| n != name);
        self.write_names(&names)
    }

    pub fn get(&self, name: &str) -> Result<Secret, String> {
        let names = self.names()?;
        if !names.iter().any(|n| n == name) {
            return Err(unknown(name, &names));
        }
        match self.vault.get(&Self::key(name)) {
            Ok(Some(value)) => Ok(value),
            Ok(None) => Err(format!("The build secret '{name}' has no value any more. The person adds it again in the Sandbox tab's Builds page.")),
            Err(e) => Err(format!("This PC's credential store did not give the build secret '{name}': {e}")),
        }
    }
}

fn unknown(name: &str, names: &[String]) -> String {
    let have = if names.is_empty() { "None is saved yet.".to_string() } else { format!("Saved: {}.", names.join(", ")) };
    format!("There is no build secret '{name}'. {have} The person adds one in the Sandbox tab's Builds page.")
}

// ---------------------------------------------------------------- one build's files

/// Where a build's files go. The real one is Ducky's VM; tests fake it.
pub trait Guest: Send + Sync {
    /// Writes `value` as `<folder>/<file>`, private to the VM's user; answers the folder's path.
    fn put(&self, folder: &str, file: &str, value: &Secret) -> Result<String, String>;
    fn remove(&self, folder: &str) -> Result<(), String>;
}

/// One build's secrets and key in the VM's memory. Keep it until the build ended (after
/// `stop_in_vm` for a cancelled one): dropping it removes them.
pub struct Staged {
    guest: Arc<dyn Guest>,
    folder: String,
    path: String,
    names: Vec<String>,
    values: Vec<Secret>,
}

impl Staged {
    /// Whether `file` is one of them.
    pub fn holds(&self, file: &str) -> bool {
        self.names.iter().any(|name| name == file)
    }

    /// `args` with the folder's path in the values that name one of its files.
    pub fn fill(&self, mut args: Vec<String>) -> Vec<String> {
        for at in 1..args.len() {
            if matches!(args[at - 1].as_str(), "--secret" | "--ssh" | "--authfile" | "--source-policy-file") {
                args[at] = args[at].replace(FOLDER, &self.path);
            }
        }
        args
    }

    /// The builder's output without the values a step printed, as they are or in base64. Call
    /// it before anything is parsed, kept or answered.
    pub fn scrub(&self, text: &str) -> String {
        let mut hidden: Vec<String> = Vec::new();
        for value in &self.values {
            let whole = value.expose();
            // Trimmed: a line break taken with it would join the next `STEP` line to this one.
            hidden.push(whole.trim().to_string());
            hidden.extend([whole, whole.trim()].map(|v| base64::engine::general_purpose::STANDARD.encode(v)));
            // The output is read line by line, so a value of several lines shows up as its lines.
            hidden.extend(whole.lines().map(str::trim).filter(|line| line.len() >= 8).map(String::from));
        }
        hidden.retain(|part| !part.is_empty());
        // Longest first: a part of a value never leaves the rest of it standing.
        hidden.sort_by_key(|part| std::cmp::Reverse(part.len()));
        hidden.dedup();
        hidden.iter().fold(text.to_string(), |text, part| text.replace(part.as_str(), "***"))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Once more after a dropped connection; what is left even then goes with the next
        // build's sweep, or with the VM (it is memory).
        if self.guest.remove(&self.folder).is_err() {
            if let Err(why) = self.guest.remove(&self.folder) {
                tracing::warn!("a build's files stay in the VM's memory until the next sweep: {why}");
            }
        }
    }
}

/// Puts the secrets and the key `options` name into the VM, waking it, and with them Ducky's own
/// files for this build (`more`: name and content). None when there is nothing to put there.
pub fn stage(engine: &dyn Engine, options: &Options, more: Vec<(String, Secret)>) -> Result<Option<Staged>, String> {
    if !options.client_in_vm() && more.is_empty() {
        return Ok(None);
    }
    let mut files = files(options, &Saved::this_ducky(), &ssh::Keys::this_ducky())?;
    files.extend(more);
    engine.wake().map_err(|e| e.to_string())?;
    let guest: Arc<dyn Guest> = Arc::new(Machine(engine.which()));
    // A unit test's build never reaches this PC's own VM.
    #[cfg(test)]
    let guest: Arc<dyn Guest> = {
        drop(guest);
        Arc::new(tests::FakeGuest::default())
    };
    stage_files(guest, files).map(Some)
}

/// Every file the build needs, read before the VM is touched: an unknown name wakes nothing.
pub(super) fn files(options: &Options, saved: &Saved, keys: &ssh::Keys) -> Result<Vec<(String, Secret)>, String> {
    let mut out: Vec<(String, Secret)> = Vec::new();
    for name in &options.secrets {
        check_name(name)?;
        if !out.iter().any(|(file, _)| *file == file_name(name)) {
            out.push((file_name(name), saved.get(name)?));
        }
    }
    if let Some(name) = &options.ssh {
        out.push((ssh::FILE.to_string(), keys.read(name)?));
    }
    Ok(out)
}

pub(super) fn stage_files(guest: Arc<dyn Guest>, files: Vec<(String, Secret)>) -> Result<Staged, String> {
    // Made first: a second file that fails still removes the first one.
    let mut staged = Staged { guest, folder: format!("ducky-files-{}", crate::api::uuid4()), path: String::new(), names: Vec::new(), values: Vec::new() };
    for (file, value) in files {
        staged.path = staged.guest.put(&staged.folder, &file, &value).map_err(|why| format!("The build's secret could not be put into Ducky's Linux VM: {why}"))?;
        staged.names.push(file);
        staged.values.push(value);
    }
    Ok(staged)
}

// ---------------------------------------------------------------- the VM

/// `$1` folder, `$2` file, `$3` bytes; the value on stdin. The runtime folder is memory (tmpfs)
/// and the VM user's own, as `engine::podman_with_host_file` uses it. A folder a crash left
/// behind goes after a day (a build runs 6 hours at most).
const PUT: &str = r#"r="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
[ -d "$r" ] && [ -w "$r" ] || r=/dev/shm
find "$r" -maxdepth 1 -type d -name 'ducky-files-*' -mmin +1440 -exec rm -rf {} + 2>/dev/null
umask 077
d="$r/$1"
mkdir -p "$d" && [ -O "$d" ] || exit 1
cat > "$d/$2" || exit 1
[ "$(wc -c < "$d/$2")" -eq "$3" ] || { echo "only a part of the file arrived" >&2; exit 1; }
echo "ducky-folder=$d""#;

/// `$1` folder.
const REMOVE: &str = r#"rm -rf "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/$1" "/dev/shm/$1""#;

/// The machine the build runs in.
struct Machine(crate::sandbox::vm::Machine);

impl Guest for Machine {
    fn put(&self, folder: &str, file: &str, value: &Secret) -> Result<String, String> {
        let bytes = value.expose().as_bytes();
        let said = in_vm(&self.0, PUT, &[folder, file, &bytes.len().to_string()], bytes)?;
        said.lines()
            .find_map(|line| line.trim().strip_prefix("ducky-folder="))
            .filter(|path| path.starts_with('/'))
            .map(String::from)
            .ok_or_else(|| "it did not say where the file is".to_string())
    }

    fn remove(&self, folder: &str) -> Result<(), String> {
        in_vm(&self.0, REMOVE, &[folder], &[]).map(drop)
    }
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The arguments that run `script` in the VM. ssh joins its arguments for the remote shell, so
/// Windows sends one quoted command; `limactl shell` quotes them itself.
fn guest_args(os: Os, machine: &str, script: &str, args: &[&str]) -> Vec<String> {
    let argv = ["sh", "-c", script, "ducky"].into_iter().chain(args.iter().copied());
    if os.lima() {
        return argv.map(String::from).collect();
    }
    let command = argv.map(quote).collect::<Vec<_>>().join(" ");
    vec!["machine".into(), "ssh".into(), machine.into(), command]
}

/// Ends the program when the call gives up on it.
struct Running(Child);

impl Drop for Running {
    #[allow(clippy::disallowed_methods)] // sync: a build runs on a blocking thread
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Reads a pipe on its own thread. `limactl`'s ssh master can hold a pipe open for good, so the
/// reader is never joined: what was said so far counts.
fn listen(pipe: Option<impl Read + Send + 'static>) -> (Arc<Mutex<Vec<u8>>>, std::sync::mpsc::Receiver<()>) {
    let said = Arc::new(Mutex::new(Vec::new()));
    let (done, ended) = std::sync::mpsc::channel();
    let into = Arc::clone(&said);
    std::thread::spawn(move || {
        if let Some(mut pipe) = pipe {
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                into.lock().unwrap_or_else(|p| p.into_inner()).extend_from_slice(&chunk[..n]);
            }
        }
        let _ = done.send(());
    });
    (said, ended)
}

/// Runs `script` in `which` machine with `stdin`; what it printed, or its last error line.
#[allow(clippy::disallowed_methods)] // sync: a build runs on a blocking thread
fn in_vm(which: &crate::sandbox::vm::Machine, script: &str, args: &[&str], stdin: &[u8]) -> Result<String, String> {
    let (os, paths) = (Os::current(), Paths::of(which));
    let machine = engine::machine_for(os, &paths);
    let mut cmd = engine::podman(os, &paths, &machine);
    if os.lima() {
        cmd.first_args.pop(); // "podman": a shell runs here
    }
    let mut child = cmd
        .command(&guest_args(os, &machine, script, args))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map(Running)
        .map_err(|e| format!("the VM's shell did not start: {e}"))?;
    if let Some(mut pipe) = child.0.stdin.take() {
        let bytes = stdin.to_vec();
        // Closed when written: the script's `cat` ends there.
        std::thread::spawn(move || pipe.write_all(&bytes));
    }
    let (out, err) = (listen(child.0.stdout.take()), listen(child.0.stderr.take()));
    let deadline = Instant::now() + GUEST_CALL;
    let status = loop {
        match child.0.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if Instant::now() >= deadline => return Err(format!("it did not answer within {} s", GUEST_CALL.as_secs())),
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let text = |(said, ended): (Arc<Mutex<Vec<u8>>>, std::sync::mpsc::Receiver<()>)| {
        let _ = ended.recv_timeout(Duration::from_secs(2));
        let said = said.lock().unwrap_or_else(|p| p.into_inner());
        String::from_utf8_lossy(&said).into_owned()
    };
    if status.success() {
        return Ok(text(out));
    }
    let why = text(err);
    Err(why.lines().map(str::trim).rfind(|line| !line.is_empty()).unwrap_or("it failed with no message").to_string())
}

// ---------------------------------------------------------------- the tab

/// `sandbox_build_secrets(action, name, value)`: `list`, `add` or `remove`. Answers the saved
/// names, never a value. This PC's window only (`panel::call_in`), never an agent tool.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("build_secrets") {
        return later;
    }
    tokio::task::spawn_blocking(move || answer(&Saved::this_ducky(), &args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

fn answer(saved: &Saved, args: &Fields) -> Value {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
    let name = text("name").trim();
    let done = match text("action") {
        "list" => Ok(()),
        "add" => saved.add(name, &Secret::new(text("value"))),
        "remove" => saved.remove(name),
        other => Err(format!("'{other}' is not an action: list, add or remove.")),
    };
    match done.and_then(|()| saved.names()) {
        Ok(names) => json!({"ok": true, "secrets": names}),
        Err(why) => refusal("invalid", why, None),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
pub(super) mod tests {
    use super::super::fake::Podman;
    use super::super::{build_with, Run, Spec};
    use super::*;
    use crate::sandbox::vm::{OperationKey, OwnerKey};
    use std::collections::HashMap;

    pub const VALUE: &str = "npm_CANARY-0123456789";

    #[derive(Default)]
    pub struct MemVault(Mutex<HashMap<String, Secret>>);

    impl Vault for MemVault {
        fn put(&self, key: &str, value: &Secret) -> Result<(), String> {
            self.0.lock().unwrap().insert(key.into(), value.clone());
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<Secret>, String> {
            Ok(self.0.lock().unwrap().get(key).cloned())
        }
        fn remove(&self, key: &str) -> Result<(), String> {
            self.0.lock().unwrap().remove(key);
            Ok(())
        }
    }

    /// The VM's folders: folder -> its files.
    #[derive(Default)]
    pub struct FakeGuest {
        pub folders: Mutex<HashMap<String, Vec<String>>>,
        /// This many files are taken, then `put` fails.
        pub room: Option<usize>,
    }

    impl Guest for FakeGuest {
        fn put(&self, folder: &str, file: &str, _: &Secret) -> Result<String, String> {
            let mut folders = self.folders.lock().unwrap();
            let files = folders.entry(folder.into()).or_default();
            if self.room.is_some_and(|room| files.len() >= room) {
                return Err("no room".into());
            }
            files.push(file.into());
            Ok(format!("/run/user/1000/{folder}"))
        }
        fn remove(&self, folder: &str) -> Result<(), String> {
            self.folders.lock().unwrap().remove(folder);
            Ok(())
        }
    }

    /// A folder of the test's own, removed at its end.
    pub struct Dir(pub PathBuf);

    impl Dir {
        pub fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ducky-build-files-{}", crate::api::uuid4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn saved(dir: &Dir) -> Saved {
        let saved = Saved::new(dir.0.clone(), Box::new(MemVault::default()));
        saved.add("npm", &Secret::new(VALUE)).unwrap();
        saved
    }

    fn npm() -> Options {
        Options { secrets: vec!["npm".into()], ..Default::default() }
    }

    /// One build of the scripted Podman while `options`' files are in the VM.
    pub fn build(podman: &Podman, options: Options) -> Run {
        let spec = Spec { tag: "app:dev", dockerfile: None, context: "/sandbox/app", timeout: Duration::from_secs(60), no_cache: false, build: 1, op: OperationKey("job".into()), options };
        build_with(podman, &OwnerKey::new("chat-1", "box"), &spec, None)
    }

    #[test]
    fn the_value_is_in_no_argument() {
        let dir = Dir::new();
        let guest = Arc::new(FakeGuest::default());
        let files = files(&npm(), &saved(&dir), &ssh::Keys::new(dir.0.clone())).unwrap();
        let staged = stage_files(guest.clone(), files).unwrap();
        let args = staged.fill(args(&npm()).unwrap());
        assert_eq!(args[0], "--secret");
        assert!(args[1].starts_with("id=npm,src=/run/user/1000/ducky-files-") && args[1].ends_with("/secret-npm"), "{args:?}");
        assert!(!args.join(" ").contains(VALUE));
        for os in [Os::Windows, Os::Linux, Os::MacOs] {
            assert!(!guest_args(os, "machine", PUT, &["folder", "secret-npm", "21"]).join(" ").contains(VALUE));
        }
    }

    #[test]
    fn duckys_own_files_are_named_by_their_place_in_the_vm() {
        let staged = stage_files(Arc::new(FakeGuest::default()), vec![("auth.json".into(), Secret::new("{}")), ("policy.json".into(), Secret::new("{}"))]).unwrap();
        let args = ["--authfile", "@DUCKY_BUILD_FILES@/auth.json", "--source-policy-file", "@DUCKY_BUILD_FILES@/policy.json", "-t", "x"].map(String::from).to_vec();
        let filled = staged.fill(args);
        assert!(filled[1].starts_with("/run/user/1000/") && filled[1].ends_with("/auth.json") && filled[3].ends_with("/policy.json"), "{filled:?}");
        assert!(staged.holds("policy.json") && !staged.holds("secret-npm"));
    }

    #[test]
    fn the_file_goes_after_a_cancel() {
        let dir = Dir::new();
        let guest = Arc::new(FakeGuest::default());
        let files = files(&npm(), &saved(&dir), &ssh::Keys::new(dir.0.clone())).unwrap();
        let staged = stage_files(guest.clone(), files).unwrap();
        assert_eq!(guest.folders.lock().unwrap().len(), 1);
        let podman = Podman::default();
        podman.0.lock().unwrap().cancelled = true;
        assert!(build(&podman, npm()).cancelled);
        drop(staged);
        assert!(guest.folders.lock().unwrap().is_empty());
    }

    #[test]
    fn a_second_file_that_fails_removes_the_first() {
        let guest = Arc::new(FakeGuest { room: Some(1), ..Default::default() });
        let files = vec![("secret-a".to_string(), Secret::new(VALUE)), ("secret-b".to_string(), Secret::new(VALUE))];
        let why = stage_files(guest.clone(), files).err().unwrap();
        assert!(why.contains("no room") && !why.contains(VALUE), "{why}");
        assert!(guest.folders.lock().unwrap().is_empty());
    }

    #[test]
    fn an_unknown_name_is_refused() {
        let dir = Dir::new();
        let options = Options { secrets: vec!["pypi".into()], ..Default::default() };
        let why = files(&options, &saved(&dir), &ssh::Keys::new(dir.0.clone())).err().unwrap();
        assert!(why.contains("'pypi'") && why.contains("Saved: npm."), "{why}");
        for name in ["", "a,src=/etc/passwd", "../x", "a b", "-x"] {
            let options = Options { secrets: vec![name.into()], ..Default::default() };
            assert!(args(&options).is_err(), "{name}");
        }
    }

    #[test]
    fn a_build_with_a_secret_runs_in_the_vm() {
        assert!(npm().client_in_vm());
        assert!(!Options::default().client_in_vm());
        assert_eq!(args(&Options::default()).unwrap(), Vec::<String>::new());
        assert!(notes(&npm())[0].contains("does not rebuild a cached step"));
        assert!(notes(&Options::default()).is_empty());
    }

    #[test]
    fn a_git_auth_name_says_clone_first() {
        let dir = Dir::new();
        for name in ["GIT_AUTH_TOKEN", "GIT_AUTH_TOKEN.github.com", "HTTP_AUTH_TOKEN_example.com"] {
            let options = Options { secrets: vec![name.into()], ..Default::default() };
            assert!(args(&options).unwrap_err().contains("Clone it first"), "{name}");
            assert!(saved(&dir).add(name, &Secret::new(VALUE)).unwrap_err().contains("Clone it first"), "{name}");
        }
    }

    #[test]
    fn a_value_a_step_printed_is_hidden() {
        let staged = stage_files(Arc::new(FakeGuest::default()), vec![("secret-npm".into(), Secret::new(format!("{VALUE}\nsecond-line-of-it\n")))]).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{VALUE}\nsecond-line-of-it\n"));
        let text = staged.scrub(&format!("STEP 1/1: RUN x\n{VALUE}\nsecond-line-of-it\n{encoded}\nkept"));
        assert_eq!(text, "STEP 1/1: RUN x\n***\n***\nkept");
    }

    #[test]
    fn the_tab_never_gets_a_value_back() {
        let dir = Dir::new();
        let saved = saved(&dir);
        let call = |args: Value| answer(&saved, args.as_object().unwrap());
        assert_eq!(call(json!({"action": "add", "name": "pypi", "value": VALUE})), json!({"ok": true, "secrets": ["npm", "pypi"]}));
        assert_eq!(call(json!({"action": "remove", "name": "npm"})), json!({"ok": true, "secrets": ["pypi"]}));
        assert_eq!(call(json!({"action": "remove", "name": "npm"}))["ok"], false);
        assert_eq!(call(json!({"action": "add", "name": "empty", "value": ""}))["ok"], false);
        assert_eq!(call(json!({"action": "show", "name": "pypi"}))["code"], "invalid");
        assert!(!std::fs::read_to_string(dir.0.join("names.json")).unwrap().contains(VALUE));
    }

    #[test]
    fn windows_sends_one_quoted_command() {
        let args = guest_args(Os::Windows, "ducky", "echo \"$1\"", &["it's"]);
        assert_eq!(args[..3], ["machine", "ssh", "ducky"]);
        assert_eq!(args[3], r#"'sh' '-c' 'echo "$1"' 'ducky' 'it'\''s'"#);
        assert_eq!(guest_args(Os::Linux, "ducky", "echo", &["a b"]), ["sh", "-c", "echo", "ducky", "a b"]);
    }
}
