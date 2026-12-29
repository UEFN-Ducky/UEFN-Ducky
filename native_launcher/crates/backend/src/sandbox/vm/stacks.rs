//! Compose stacks (S7.6): `sandbox_stack_up(file, name, revision="")`, `sandbox_stack_down(name)`
//! and `sandbox_stack_logs(name, service="", lines=200)`: a web, API and database project run
//! as one unit through S7.5's `docker-compose`.
//!
//! `stack_up` has two calls. The first resolves the file where only the sandbox is visible
//! (`config --format json` in the walls, in the VM box or in Lima, never with the API
//! address), checks it (S7.4), pins its images (no implicit build or pull), maps its named
//! volumes to S7.15's engine names, adds the networks the chat joined (S7.7), strips limits
//! the engine refuses at caps level `watched` (S6.14b), stores that checked copy immutably in
//! Ducky's private state (outside the sandbox) and answers a `revision`
//! (`agent_actions::preview`). The second call, with that revision, passes
//! `agent_actions::preflight` (owner, expiry, generations; S8.47) and runs `up` on the
//! checked copy, fed on stdin: never on the agent's file.
//!
//! `down` never passes `-v`: named data stays (S7.15). `clear` takes down only stacks this
//! chat verifiably owns and retains their volumes. Blocking: call from `spawn_blocking`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::super::tools::agent_actions::{self, Previews};
use super::super::tools::agent_reads::{failed, Caller, Feed};
use super::super::paths::norm;
use super::super::registry::Secret;
use super::super::runtimes::{Arch, Os as ToolOs, Target};
use super::super::stack_check;
use super::super::{compose_preview, extras, net_rules, signatures};
use super::super::volumes::{self, VolumeKey, Volumes};
use super::super::walls;
use super::apps::{self, VmBox};
use super::caps::{self, CapsLevel};
use super::compose::{self, Guest, Invocation, Route};
use super::engine::{MachineState, Os as EngineOs};
use super::networks;

pub const TOOLS: [&str; 3] = ["sandbox_stack_up", "sandbox_stack_down", "sandbox_stack_logs"];
pub const MAX_STACKS: usize = 4;
pub const LOG_CHARS: usize = 20_000;
pub const DEFAULT_LINES: u32 = 200;
const MAX_LINES: u32 = 5_000;
const CONFIG_SECONDS: u64 = 60;
const UP_SECONDS: u64 = 900;
const QUICK_SECONDS: u64 = 120;
/// How a compose run that was ended at its limit starts its reason.
const TOO_LONG: &str = "docker-compose took longer than";
/// In a VM box: the Linux compose binary arrives on stdin, `$1` bytes long (empty: not known),
/// then `config` runs on the box's view. Each run has its own part file, and half a binary (the
/// connection dropped) never runs: it would end without a word. The version is in its name, so
/// two Duckys never run each other's; it loads nothing from git or a registry
/// (`compose::LOCAL_ONLY`).
const BOX_CONFIG: &str = r#"export COMPOSE_EXPERIMENTAL_GIT_REMOTE=false COMPOSE_EXPERIMENTAL_OCI_REMOTE=false; f=/tmp/ducky-compose-5.8.1; p="$f.$$.part"; n=$1; shift; cat > "$p" && { [ -z "$n" ] || [ "$(wc -c < "$p")" -eq "$n" ] || { echo "only a part of docker-compose arrived" >&2; false; }; } && chmod 755 "$p" && mv -f "$p" "$f" || { rm -f "$p"; exit 1; }; exec "$f" "$@""#;

/// `^[a-z0-9][a-z0-9-]{0,30}$`
pub fn stack_name_ok(name: &str) -> bool {
    let bytes = name.as_bytes();
    let ok = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (1..=31).contains(&bytes.len()) && ok(&bytes[0]) && bytes.iter().all(|b| ok(b) || *b == b'-')
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The compose project: one per chat and stack name, so two chats' `shop` never meet.
pub fn project_name(chat: &str, name: &str) -> String {
    format!("ducky-{}-{name}", &hex(&Sha256::digest(chat.as_bytes()))[..8])
}

/// Ducky's private stack state, outside every sandbox.
pub fn default_root() -> PathBuf {
    crate::app_data_dir().join("vm").join("stacks")
}

fn tail_chars(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit { text.to_string() } else { text.chars().skip(count - limit).collect() }
}

// ---------------------------------------------------------------- where compose runs

/// Where `config` resolves a file so `env_file`, `extends` and `include` see only the sandbox.
#[derive(Debug, Clone)]
pub enum Isolation {
    /// Native walls (S2.9).
    Walls,
    /// The sandbox's VM box (S6.4).
    Box(VmBox),
    /// macOS: inside Lima.
    Lima(Guest),
}

pub fn config_args(project: &str, file: &str) -> Vec<String> {
    ["-p", project, "-f", file, "config", "--format", "json"].map(str::to_string).to_vec()
}

fn std_command(invocation: &Invocation) -> Command {
    let mut command = Command::new(&invocation.program);
    command.args(&invocation.args).env_clear().envs(invocation.env.iter().cloned());
    command
}

/// The `config` command. The walls arm's holds the sandbox's drive-letter lease (Windows):
/// keep it until the run has returned, dropping it frees the letter.
pub enum Resolved {
    Walled(walls::wrapper::Walled<Command>),
    Plain(Command),
}

impl std::ops::Deref for Resolved {
    type Target = Command;
    fn deref(&self) -> &Command {
        match self {
            Resolved::Walled(walled) => walled,
            Resolved::Plain(command) => command,
        }
    }
}

impl std::ops::DerefMut for Resolved {
    fn deref_mut(&mut self) -> &mut Command {
        match self {
            Resolved::Walled(walled) => walled,
            Resolved::Plain(command) => command,
        }
    }
}

type Wrapper<'a> = &'a dyn Fn(&Path, &[String], &Path) -> Result<walls::wrapper::Walled<Command>, String>;

fn walls_command(program: &Path, args: &[String], cwd: &Path) -> Result<walls::wrapper::Walled<Command>, String> {
    walls::wrapper::command(program, args, cwd)
}

/// The `config` run for `file` (a PC path in `sandbox`), and what it reads on stdin (the box's
/// binary). Never carries the API address: it only reads files.
pub fn resolve_command(isolation: &Isolation, pc_binary: &Path, linux_binary: &Path, base_env: &[(String, String)], sandbox: &Path, file: &Path, project: &str) -> Result<(Resolved, Option<PathBuf>), String> {
    resolve_command_with(isolation, pc_binary, linux_binary, base_env, sandbox, file, project, &walls_command)
}

#[allow(clippy::too_many_arguments)]
fn resolve_command_with(isolation: &Isolation, pc_binary: &Path, linux_binary: &Path, base_env: &[(String, String)], sandbox: &Path, file: &Path, project: &str, wrapper: Wrapper) -> Result<(Resolved, Option<PathBuf>), String> {
    let dir = file.parent().unwrap_or(sandbox);
    let args = match isolation {
        // The file by name from its folder: the wrapper moves that folder onto the sandbox's
        // letter, and a real path would bypass it. Its folder and environment stay as given.
        Isolation::Walls => config_args(project, &file.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()),
        Isolation::Box(vm) => config_args(project, &in_box(vm, file)?),
        Isolation::Lima(_) => config_args(project, &file.to_string_lossy()),
    };
    resolve_in(isolation, pc_binary, linux_binary, base_env, dir, &args, wrapper)
}

fn in_box(vm: &VmBox, path: &Path) -> Result<String, String> {
    apps::box_path(vm, path).ok_or_else(|| "The compose file is outside the VM sandbox's folder.".to_string())
}

/// A `config` run in `dir` (a PC path) with exactly `args`, which name files from there.
fn resolve_in(isolation: &Isolation, pc_binary: &Path, linux_binary: &Path, base_env: &[(String, String)], dir: &Path, args: &[String], wrapper: Wrapper) -> Result<(Resolved, Option<PathBuf>), String> {
    match isolation {
        Isolation::Walls => {
            let route = Route::Pc { binary: pc_binary.to_path_buf(), docker_host: String::new() };
            let invocation = compose::config(&route, base_env, "", args);
            // A refusal (NO_LETTER) comes back as the error: nothing runs.
            let mut walled = wrapper(&invocation.program, &invocation.args, dir)?;
            // Only the foreign addresses go; the walls' own variables stay.
            walled.env_remove("DOCKER_HOST").env_remove("DOCKER_CONTEXT");
            for (key, value) in compose::LOCAL_ONLY {
                walled.env(key, value);
            }
            Ok((Resolved::Walled(walled), None))
        }
        Isolation::Box(vm) => {
            let bytes = linux_binary.metadata().map(|meta| meta.len().to_string()).unwrap_or_default();
            let mut run: Vec<String> = vec!["exec".into(), "-i".into(), "-w".into(), in_box(vm, dir)?, vm.container.clone(), "sh".into(), "-c".into(), BOX_CONFIG.into(), "compose".into(), bytes];
            run.extend(args.iter().cloned());
            Ok((Resolved::Plain(apps::podman(vm, &run)), Some(linux_binary.to_path_buf())))
        }
        Isolation::Lima(guest) => {
            let route = Route::Guest { guest: guest.clone(), docker_host: String::new() };
            Ok((Resolved::Plain(std_command(&compose::config(&route, base_env, &dir.to_string_lossy(), args))), None))
        }
    }
}

enum Input {
    Nothing,
    Bytes(Vec<u8>),
    File(PathBuf),
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut out);
        }
        out
    })
}

#[allow(clippy::disallowed_methods)] // blocking by design: callers use spawn_blocking
fn run_blocking(command: &mut Command, input: Input, seconds: u64) -> Result<String, String> {
    command.stdin(if matches!(input, Input::Nothing) { Stdio::null() } else { Stdio::piped() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|error| format!("docker-compose: {error}"))?;
    if let Some(mut pipe) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = match input {
                Input::Bytes(bytes) => pipe.write_all(&bytes),
                Input::File(path) => std::fs::File::open(path).and_then(|mut file| std::io::copy(&mut file, &mut pipe).map(|_| ())),
                Input::Nothing => Ok(()),
            };
        });
    }
    let (out, err) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{TOO_LONG} {seconds} s"));
            }
        }
    };
    let stdout = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
    match stderr.trim() {
        _ if status.success() => Ok(stdout),
        "" => Err(compose::silent("docker-compose", status)),
        words => Err(tail_chars(words, 2_000)),
    }
}

/// A model the VM box resolved names its host folders the box's way (`/sandbox/…`): written
/// back as the PC paths they are, so the inside check and the machine translation run on a PC
/// path as they do for native walls, never a box path against the PC folder. A path that is no
/// plain name under the box root stays as it is, and the check refuses it.
fn pc_view(vm: &VmBox, text: &str) -> Result<String, String> {
    let mut model: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let back = |value: &mut Value| {
        if let Some(pc) = value.as_str().and_then(|boxed| apps::pc_path(vm, boxed)) {
            *value = Value::String(pc.to_string_lossy().into_owned());
        }
    };
    for top in ["secrets", "configs"] {
        for item in model.get_mut(top).and_then(Value::as_object_mut).into_iter().flat_map(|items| items.values_mut()) {
            if let Some(file) = item.get_mut("file") {
                back(file);
            }
        }
    }
    // A job of an included file comes back as Compose wrote it, its folders like a service's.
    let parts = model.as_object_mut().into_iter().flatten().filter(|(top, _)| matches!(top.as_str(), "services" | "jobs"));
    for service in parts.filter_map(|(_, all)| all.as_object_mut()).flat_map(|all| all.values_mut()) {
        if let Some(context) = service.get_mut("build").and_then(|build| build.get_mut("context")) {
            back(context);
        }
        // An image, a service or an address among them is no path of the box and stays.
        for context in service.get_mut("build").and_then(|build| build.get_mut("additional_contexts")).and_then(Value::as_object_mut).into_iter().flat_map(|all| all.values_mut()) {
            back(context);
        }
        // Watch mode looks at these folders on the PC (`compose_watch`).
        for rule in service.get_mut("develop").and_then(|develop| develop.get_mut("watch")).and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(path) = rule.get_mut("path") {
                back(path);
            }
        }
        for volume in service.get_mut("volumes").and_then(Value::as_array_mut).into_iter().flatten() {
            if volume.get("type").and_then(Value::as_str) == Some("bind") {
                if let Some(source) = volume.get_mut("source") {
                    back(source);
                }
            }
        }
    }
    serde_json::to_string(&model).map_err(|error| error.to_string())
}

/// What stacks need from compose; a fake in tests.
pub trait Runner {
    /// `config --format json` of `file` (a PC path) where only the sandbox is visible.
    fn resolve(&self, file: &Path, project: &str) -> Result<String, String>;
    /// Ducky's own compose run at Podman's API (S7.5), `stdin` being the checked copy.
    fn compose(&self, args: &[String], stdin: Option<&[u8]>, seconds: u64) -> Result<String, String>;
    /// `podman volume create --ignore` with Ducky's owner labels: a named volume the checked
    /// copy names as `external`, made before `up` (an existing one is kept as it is).
    fn volume_create(&self, name: &str, chat: &str, stack: &str) -> Result<(), String>;
}

/// The real runner for one sandbox: S7.5's route and Ducky's environment.
pub struct Live {
    /// The machine the chat's stacks run in.
    pub machine: super::Machine,
    pub route: Route,
    pub base_env: Vec<(String, String)>,
    pub isolation: Isolation,
    pub sandbox: PathBuf,
    /// The PC's compose (native walls resolve with it).
    pub pc_binary: PathBuf,
    /// The hash-checked Linux compose (piped into a VM box).
    pub linux_binary: PathBuf,
    /// The VM stays up while its runner lives: while `down` stops a stack its containers are no
    /// longer "running", so nothing else held it and the idle stop cut the call (S6.11).
    _held: super::idle::Hold,
}

impl Live {
    /// [`Runner::resolve`] of a project of several files: `args` (`compose_preview::compose_args`)
    /// run in `dir`, a PC path inside the sandbox.
    pub fn resolve_args(&self, dir: &Path, args: &[String]) -> Result<String, String> {
        self.resolved(resolve_in(&self.isolation, &self.pc_binary, &self.linux_binary, &self.base_env, dir, args, &walls_command)?)
    }

    fn resolved(&self, (mut resolved, stdin): (Resolved, Option<PathBuf>)) -> Result<String, String> {
        // `resolved` (and the walls' letter it holds) lives until the config run has returned.
        let mut ask = || run_blocking(&mut resolved, stdin.clone().map_or(Input::Nothing, Input::File), CONFIG_SECONDS);
        // Asked again when the connection into the VM dropped: `config` only reads files.
        let out = ask().or_else(|why| if why.contains(compose::SILENT) { ask() } else { Err(why) });
        drop(resolved);
        match &self.isolation {
            Isolation::Box(vm) => out.and_then(|text| pc_view(vm, &text)),
            _ => out,
        }
    }
}

impl Runner for Live {
    fn resolve(&self, file: &Path, project: &str) -> Result<String, String> {
        self.resolved(resolve_command(&self.isolation, &self.pc_binary, &self.linux_binary, &self.base_env, &self.sandbox, file, project)?)
    }
    fn compose(&self, args: &[String], stdin: Option<&[u8]>, seconds: u64) -> Result<String, String> {
        // Every start of a stack comes through here, whoever asks: its secrets' files with it.
        with_files(&InVm(self.machine.clone()), production().ok(), args, stdin, || {
            let invocation = compose::compose(&self.route, &self.base_env, "", args);
            run_blocking(&mut std_command(&invocation), stdin.map_or(Input::Nothing, |bytes| Input::Bytes(bytes.to_vec())), seconds)
        })
    }
    fn volume_create(&self, name: &str, chat: &str, stack: &str) -> Result<(), String> {
        super::podman_quiet(&self.machine, &volume_create_args(name, chat, stack))
    }
}

// ---------------------------------------------------------------- a stack's secret files

/// In a checked copy: what each file Ducky writes for the stack holds, by the file's name: a
/// saved secret's NAME (never its value) or a config's text. Compose ignores an `x-` key.
const FILES_KEY: &str = "x-ducky-files";
/// The VM's memory: gone when the VM stops, so [`with_files`] writes the files at every start.
const FILES_ROOT: &str = "/dev/shm";
const FILE_SECONDS: u64 = 60;
/// `ducky-<8 characters of the chat's hash>-`: what keeps one chat's secrets from another's.
const PROJECT_FRONT: usize = 15;

fn files_folder(project: &str) -> String {
    format!("ducky-stack-{project}")
}

/// The name a compose project's secret `name` is saved under: `<project>.<NAME>`, as the run
/// form's `secretRef` makes it for a selected stack. The project comes from the chat's own id
/// ([`project_name`]), so a stack another chat calls the same never reaches it.
pub(crate) fn secret_ref(project: &str, name: &str) -> Result<String, String> {
    let mut front = String::new();
    for c in project.chars() {
        // The form writes several dashes as one.
        if c != '-' || !front.ends_with('-') {
            front.push(c);
        }
    }
    front.truncate(62usize.saturating_sub(name.len()));
    if front.len() <= PROJECT_FRONT {
        return Err(format!("Nothing was started: the secret's name {name} is too long."));
    }
    Ok(format!("{front}.{name}"))
}

/// The secrets saved for the compose project `project` ([`project_name`]) among all the saved
/// `names`: each by its own name, never a value.
pub(crate) fn secrets_of(names: &[String], project: &str) -> Vec<String> {
    let mine = |saved: &String| {
        let (_, name) = saved.split_once('.')?;
        secret_ref(project, name).is_ok_and(|own| own == *saved).then(|| name.to_string())
    };
    names.iter().filter_map(mine).collect()
}

/// Where the files go and the saved values come from; a fake in tests.
trait StackFiles {
    fn secret(&self, reference: &str) -> Result<Secret, String>;
    fn put(&self, folder: &str, file: &str, value: &Secret) -> Result<(), String>;
    fn remove(&self, folder: &str) -> Result<(), String>;
}

/// The stack's machine and this PC's credential store.
struct InVm(super::Machine);

/// `$1` folder, `$2` file, `$3` bytes; the value on stdin. The folder is the VM user's alone, so
/// nobody else in the VM gets to a file; in a container that mounts one its service can read it,
/// whichever user that is. A new file each time: a running container keeps the one it has.
/// `chcon`: on a VM with SELinux (Lima's Fedora) a container may read only files with its own
/// label, whatever their mode says; a VM without it (WSL) refuses the word, and needs none.
const PUT_FILE: &str = r#"umask 077
d="/dev/shm/$1"
mkdir -p "$d" && [ ! -L "$d" ] && [ -O "$d" ] && chmod 700 "$d" || exit 1
t="$d/.$2.$$"
cat > "$t" || { rm -f "$t"; exit 1; }
[ "$(wc -c < "$t")" -eq "$3" ] || { rm -f "$t"; echo "only a part of the file arrived" >&2; exit 1; }
chcon -t container_file_t "$t" 2>/dev/null || true
chmod 444 "$t" && mv -f "$t" "$d/$2""#;
/// `$1` folder.
const REMOVE_FILES: &str = r#"rm -rf "/dev/shm/$1""#;

/// Runs `script` in `which` machine. ssh joins its arguments for the remote shell, so Windows
/// sends one quoted command; `limactl shell` quotes them itself.
#[allow(clippy::disallowed_methods)] // blocking by design: callers use spawn_blocking
fn in_vm(which: &super::Machine, script: &str, args: &[&str], stdin: &[u8]) -> Result<(), String> {
    let (os, paths) = (EngineOs::current(), super::engine::Paths::of(which));
    let machine = super::engine::machine_for(os, &paths);
    let mut podman = super::engine::podman(os, &paths, &machine);
    let argv: Vec<String> = ["sh", "-c", script, "ducky"].iter().chain(args).map(|arg| arg.to_string()).collect();
    let argv = if os.lima() {
        podman.first_args.pop(); // "podman": a shell runs here
        argv
    } else {
        let quoted: Vec<String> = argv.iter().map(|arg| format!("'{}'", arg.replace('\'', r"'\''"))).collect();
        vec!["machine".into(), "ssh".into(), machine, quoted.join(" ")]
    };
    let mut child = podman.command(&argv).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|error| format!("the VM's shell did not start: {error}"))?;
    if let Some(mut pipe) = child.stdin.take() {
        let bytes = stdin.to_vec();
        // Closed when written: the script's `cat` ends there.
        std::thread::spawn(move || pipe.write_all(&bytes));
    }
    // Not joined, unlike `run_blocking`: `limactl`'s ssh can hold the pipe open for good.
    let (said, hears) = std::sync::mpsc::channel();
    let stderr = child.stderr.take();
    std::thread::spawn(move || said.send(drain(stderr).join().unwrap_or_default()));
    let deadline = Instant::now() + Duration::from_secs(FILE_SECONDS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => {
                let why = hears.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
                let why = String::from_utf8_lossy(&why).lines().map(str::trim).rfind(|line| !line.is_empty()).unwrap_or("it failed with no message").to_string();
                return Err(why);
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("it did not answer within {FILE_SECONDS} s"));
            }
        }
    }
}

impl StackFiles for InVm {
    fn secret(&self, reference: &str) -> Result<Secret, String> {
        saved_secret(reference)
    }
    fn put(&self, folder: &str, file: &str, value: &Secret) -> Result<(), String> {
        let bytes = value.expose().as_bytes();
        in_vm(&self.0, PUT_FILE, &[folder, file, &bytes.len().to_string()], bytes)
    }
    fn remove(&self, folder: &str) -> Result<(), String> {
        in_vm(&self.0, REMOVE_FILES, &[folder], &[])
    }
}

/// The secrets are this PC's, whichever machine a stack is in.
fn saved_secret(reference: &str) -> Result<Secret, String> {
    super::build::secrets::Saved::this_ducky().get(reference)
}

/// The store's own words list every project's secrets, so they stay out of this sentence.
fn not_saved(project: &str, name: &str) -> String {
    let reference = secret_ref(project, name).unwrap_or_else(|_| name.to_string());
    format!("Nothing was started: the secret {name} is not saved for this project, or this PC's credential store is locked. The person saves it in the Sandbox tab's Builds page, under the name {reference}.")
}

/// The secrets and configs of `model` a service uses and Ducky has to write.
fn files_wanted(model: &Value) -> Vec<stack_check::files::Given> {
    let used = |top: &str, key: &str| {
        let services = model.get("services").and_then(Value::as_object).into_iter().flatten();
        services.flat_map(|(_, service)| service.get(top).and_then(Value::as_array).into_iter().flatten()).any(|used| used["source"] == key)
    };
    stack_check::files::given(model).into_iter().filter(|given| used(given.top, &given.key)).collect()
}

/// Every saved secret `model` names is there for this project; the error names the one that isn't.
fn secrets_saved(model: &Value, project: &str, allows: &dyn Allows) -> Result<(), String> {
    for given in files_wanted(model) {
        if let stack_check::files::Holds::Secret(name) = &given.holds {
            allows.secret(&secret_ref(project, name)?).map_err(|_| not_saved(project, name))?;
        }
    }
    Ok(())
}

/// Mounts each of the files from its place in the VM and notes what it holds. Writes nothing.
fn name_files(model: &mut Value, project: &str) {
    // Ducky's own key: what a file of the person says there counts for nothing.
    if let Some(all) = model.as_object_mut() {
        all.remove(FILES_KEY);
    }
    let mut files = Map::new();
    for given in files_wanted(model) {
        let file = format!("{}-{}", given.top, &hex(&Sha256::digest(given.key.as_bytes()))[..12]);
        stack_check::files::mount(model, &given, &format!("{FILES_ROOT}/{}/{file}", files_folder(project)));
        files.insert(file, match given.holds {
            stack_check::files::Holds::Secret(name) => json!({"secret": name}),
            // Compose reads `$` in every text of the file.
            stack_check::files::Holds::Text(text) => json!({"text": text.replace('$', "$$")}),
        });
    }
    if !files.is_empty() {
        model[FILES_KEY] = Value::Object(files);
    }
}

/// Writes the files a checked copy names, all values read before the VM is touched.
fn write_files(files: &dyn StackFiles, project: &str, model: &Value) -> Result<(), String> {
    let mut values = Vec::new();
    for (file, holds) in model.get(FILES_KEY).and_then(Value::as_object).into_iter().flatten() {
        let value = match holds["secret"].as_str() {
            Some(name) => files.secret(&secret_ref(project, name)?).map_err(|_| not_saved(project, name))?,
            None => Secret::new(holds["text"].as_str().unwrap_or_default().replace("$$", "$")),
        };
        values.push((file, value));
    }
    for (file, value) in values {
        files.put(&files_folder(project), file, &value).map_err(|why| format!("Nothing was started: a secret or config could not be put into Ducky's Linux VM ({why})."))?;
    }
    Ok(())
}

/// Compose's own word in its arguments (`up`, `down`), and the project they name.
fn verb_and_project(args: &[String]) -> (&str, &str) {
    let (mut verb, mut project) = ("", "");
    let mut rest = args.iter().map(String::as_str);
    while let Some(arg) = rest.next() {
        match arg {
            "-p" => project = rest.next().unwrap_or_default(),
            "-f" => {
                rest.next();
            }
            _ if arg.starts_with('-') => {}
            _ => {
                verb = arg;
                break;
            }
        }
    }
    (verb, project)
}

/// One compose run with the stack's files: written before anything starts (after a restart of
/// the VM they are gone), removed once the stack is down. The checked copy it runs names them, or
/// the ledger's for a run without one.
fn with_files(files: &dyn StackFiles, stacks: Option<&Stacks>, args: &[String], stdin: Option<&[u8]>, run: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
    let (verb, project) = verb_and_project(args);
    let (starts, ends) = (matches!(verb, "up" | "start" | "restart"), verb == "down");
    if project.is_empty() || !(starts || ends) {
        return run();
    }
    let model: Option<Value> = match stdin {
        Some(bytes) => serde_json::from_slice(bytes).ok(),
        None => stacks.and_then(|all| all.read_checked(&all.of_project(project)?.digest).ok()).and_then(|text| serde_json::from_str(&text).ok()),
    };
    if starts {
        if let Some(model) = &model {
            write_files(files, project, model)?;
        }
    }
    let out = run()?;
    // A stack that never came up is in no ledger: its files go too.
    if ends && model.is_none_or(|model| model.get(FILES_KEY).is_some()) {
        if let Err(why) = files.remove(&files_folder(project)) {
            eprintln!("[sandbox] the files of {project} stay in the VM's memory until it stops: {why}");
        }
    }
    Ok(out)
}

/// For a model that is no stack's checked copy (a one-off job of a service whose profile is not
/// active): mounts its secrets and configs and writes them, as a start of `project` does.
pub fn stage_files(project: &str, model: &mut Value) -> Result<(), String> {
    name_files(model, project);
    // The project's name says whose it is.
    write_files(&InVm(super::machine_with(project)), project, model)
}

// ---------------------------------------------------------------- private state

/// A stack that is up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stack {
    pub chat: String,
    pub name: String,
    pub project: String,
    pub digest: String,
    pub file: String,
    pub services: Vec<String>,
}

/// A checked stack waiting for its revision to be applied.
#[derive(Clone, Debug)]
struct Pending {
    stack: Stack,
    /// The top-level `volumes:` as S7.15 `declare` takes them.
    decls: Value,
    /// What `strip_limits` took out, for the watchdog (S8.31).
    watched: Value,
    /// The binds' real host paths at the check: read again before `up` (a link made since).
    binds: Vec<String>,
    /// The file as resolved, before the check: the binds by their PC paths, and its `models`.
    given: Value,
}

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
    up: BTreeMap<String, Stack>,
    /// The Compose each stack was last started whole with; none for one from a Ducky before
    /// this was noted. A new Compose makes some containers again, and the answer says so.
    #[serde(default)]
    compose: BTreeMap<String, String>,
    #[serde(skip)]
    pending: BTreeMap<String, Pending>,
}

fn key(chat: &str, name: &str) -> String {
    format!("{chat}\n{name}")
}

/// Stacks that are up, plus their checked copies under `root` (never in a sandbox).
pub struct Stacks {
    root: PathBuf,
    ledger: Mutex<Ledger>,
    /// The `down` runs at work now, by compose project ([`Stacks::down_once`]).
    downs: Mutex<BTreeMap<String, Arc<Down>>>,
}

/// One `down` at work, and how it ended once it has.
#[derive(Default)]
struct Down {
    ended: Mutex<Option<Result<(), String>>>,
    said: Condvar,
}

#[allow(clippy::disallowed_methods)] // small files; callers use spawn_blocking
impl Stacks {
    /// An unreadable ledger is an error, never an empty start: that would forget owned stacks.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        let ledger = match std::fs::read_to_string(root.join("stacks.json")) {
            Ok(text) => serde_json::from_str(&text).map_err(|error| format!("stack ledger is unreadable ({error}); nothing was changed"))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ledger::default(),
            Err(error) => return Err(format!("stack ledger: {error}")),
        };
        Ok(Self { root, ledger: Mutex::new(ledger), downs: Mutex::default() })
    }

    /// `work` takes `project` down. One asked while another is still at it (an agent's call beside
    /// the tab's Remove, a clear of the chat) waits for that one's end and never starts a second.
    fn down_once(&self, project: &str, work: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let (down, running) = {
            let mut downs = self.downs.lock().unwrap_or_else(|error| error.into_inner());
            let running = downs.get(project).cloned();
            let joins = running.is_some();
            (running.unwrap_or_else(|| Arc::clone(downs.entry(project.to_string()).or_default())), joins)
        };
        let stopped = || Err("taking it down stopped unexpectedly".to_string());
        if running {
            let ended = down.ended.lock().unwrap_or_else(|error| error.into_inner());
            let ended = down.said.wait_while(ended, |ended| ended.is_none()).unwrap_or_else(|error| error.into_inner());
            return ended.as_ref().map_or_else(stopped, Result::clone);
        }
        // A panic must not leave the others waiting for good.
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|_| stopped());
        self.downs.lock().unwrap_or_else(|error| error.into_inner()).remove(project);
        *down.ended.lock().unwrap_or_else(|error| error.into_inner()) = Some(out.clone());
        down.said.notify_all();
        out
    }

    fn lock(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn save(&self, ledger: &Ledger) -> Result<(), String> {
        std::fs::create_dir_all(&self.root).map_err(|error| error.to_string())?;
        let text = serde_json::to_string_pretty(ledger).map_err(|error| error.to_string())?;
        let path = self.root.join("stacks.json");
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|error| format!("stack ledger: {error}"))
    }

    fn checked_path(&self, digest: &str) -> PathBuf {
        self.root.join("checked").join(format!("{digest}.json"))
    }

    /// Stores the checked copy once, read-only; its name is its SHA-256.
    pub fn store_checked(&self, model: &Value) -> Result<String, String> {
        let text = serde_json::to_string(model).map_err(|error| error.to_string())?;
        let digest = hex(&Sha256::digest(text.as_bytes()));
        let path = self.checked_path(&digest);
        if path.is_file() {
            self.read_checked(&digest)?;
            return Ok(digest);
        }
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &text).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|error| format!("checked copy: {error}"))?;
        if let Ok(meta) = std::fs::metadata(&path) {
            let mut permissions = meta.permissions();
            permissions.set_readonly(true);
            let _ = std::fs::set_permissions(&path, permissions);
        }
        Ok(digest)
    }

    /// The checked copy, refused when it no longer matches its digest.
    pub fn read_checked(&self, digest: &str) -> Result<String, String> {
        let changed = || "The checked copy of this stack changed; call sandbox_stack_up(file, name) again.".to_string();
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(changed());
        }
        let text = std::fs::read_to_string(self.checked_path(digest)).map_err(|_| changed())?;
        if hex(&Sha256::digest(text.as_bytes())) != digest {
            return Err(changed());
        }
        Ok(text)
    }

    pub fn mine(&self, chat: &str) -> Vec<Stack> {
        self.lock().up.values().filter(|stack| stack.chat == chat).cloned().collect()
    }

    /// Every stack that is up as `(compose project, chat)`: who a stack's containers belong to,
    /// from this ledger (never guessed from a name).
    pub fn owners(&self) -> Vec<(String, String)> {
        self.lock().up.values().map(|stack| (stack.project.clone(), stack.chat.clone())).collect()
    }

    pub fn get(&self, chat: &str, name: &str) -> Option<Stack> {
        self.lock().up.get(&key(chat, name)).cloned()
    }

    /// The stack that runs as compose project `project`, whoever's it is.
    fn of_project(&self, project: &str) -> Option<Stack> {
        self.lock().up.values().find(|stack| stack.project == project).cloned()
    }

    /// A stack that wasn't up before is all of this Ducky's Compose; one that was keeps its mark,
    /// since only a part of it may have been started now ([`Self::record_started`] is the whole).
    pub fn record_up(&self, stack: Stack) -> Result<(), String> {
        let mut ledger = self.lock();
        let key = key(&stack.chat, &stack.name);
        if ledger.up.insert(key.clone(), stack).is_none() {
            ledger.compose.insert(key, compose::COMPOSE_VERSION.into());
        }
        self.save(&ledger)
    }

    pub fn forget(&self, chat: &str, name: &str) -> Result<(), String> {
        let mut ledger = self.lock();
        ledger.up.remove(&key(chat, name));
        ledger.compose.remove(&key(chat, name));
        self.save(&ledger)
    }

    /// Whether the chat's stack `name` is up and was last started by another Compose.
    fn last_up_by_another_compose(&self, chat: &str, name: &str) -> bool {
        let ledger = self.lock();
        let key = key(chat, name);
        ledger.up.contains_key(&key) && ledger.compose.get(&key).is_none_or(|version| version != compose::COMPOSE_VERSION)
    }

    /// [`Self::record_up`] of a whole stack, by the Compose of this Ducky.
    fn record_started(&self, stack: Stack) -> Result<(), String> {
        let mut ledger = self.lock();
        let key = key(&stack.chat, &stack.name);
        ledger.compose.insert(key.clone(), compose::COMPOSE_VERSION.into());
        ledger.up.insert(key, stack);
        self.save(&ledger)
    }

    fn hold(&self, revision: &str, pending: Pending) {
        self.lock().pending.insert(revision.to_string(), pending);
    }

    fn pending(&self, revision: &str) -> Option<Pending> {
        self.lock().pending.get(revision.trim()).cloned()
    }

    fn drop_pending(&self, revision: &str) {
        self.lock().pending.remove(revision.trim());
    }
}

// ---------------------------------------------------------------- the checked model

/// `services.*.build` runs nothing here: a service needs its image built first
/// (`sandbox_image_build`, S7.21), and nothing is pulled or built implicitly.
// ponytail: build sections are refused unless they name an image; resolve S7.22/S7.23 pinned
// build tags here once those land.
fn pin_images(model: &mut Value) -> Result<(), String> {
    for (name, service) in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        let Some(service) = service.as_object_mut() else { continue };
        let has_image = service.get("image").and_then(Value::as_str).is_some_and(|image| !image.is_empty());
        if service.remove("build").is_some() && !has_image {
            return Err(format!("Service {name} builds an image: build it first with sandbox_image_build and name it in `image`."));
        }
        if !has_image {
            return Err(format!("Service {name} has no image."));
        }
        service.insert("pull_policy".into(), "never".into());
    }
    Ok(())
}

/// The top-level `volumes:` as S7.15 `declare` takes them (labels only).
fn volume_decls(model: &Value) -> Value {
    let mut out = Map::new();
    // An `external` one is declared already, by the project it belongs to.
    for (key, def) in model.get("volumes").and_then(Value::as_object).into_iter().flatten().filter(|(_, def)| def["external"] != true) {
        let mut kept = Map::new();
        if let Some(labels) = def.get("labels") {
            kept.insert("labels".into(), labels.clone());
        }
        out.insert(key.clone(), Value::Object(kept));
    }
    Value::Object(out)
}

/// Every service's containers carry `ducky.chat`, as Ducky's other containers do: the Sandbox
/// tab lists them under their chat and its project actions and clear find them.
pub(crate) fn attach_owner(model: &mut Value, chat: &str) {
    for service in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flat_map(|s| s.values_mut()) {
        if !service["labels"].is_object() {
            service["labels"] = json!({});
        }
        service["labels"]["ducky.chat"] = json!(chat);
    }
}

/// `podman volume create` for a stack's named volume, labelled with its chat and stack.
pub fn volume_create_args(name: &str, chat: &str, stack: &str) -> Vec<String> {
    vec!["volume".into(), "create".into(), "--ignore".into(), "--label".into(), format!("ducky.chat={chat}"), "--label".into(), format!("ducky.stack={stack}"), name.into()]
}

/// The engine volumes [`attach_volumes`] named in the checked copy: compose won't make an
/// `external` volume, so each is made before `up`.
fn external_volumes(model: &Value) -> Vec<String> {
    model.get("volumes").and_then(Value::as_object).into_iter().flatten()
        .filter(|(_, def)| def["external"] == true)
        .filter_map(|(_, def)| def["name"].as_str().filter(|n| n.starts_with("ducky-vol-")).map(String::from))
        .collect()
}

/// Each named volume becomes S7.15's stable engine volume, so `down` and a new `up` keep it. An
/// `external` one (the check allows only the chat's own) stays the volume it names.
fn attach_volumes(model: &mut Value, chat: &str, stack: &str) {
    let Some(defs) = model.get_mut("volumes").and_then(Value::as_object_mut) else { return };
    for (name, def) in defs.iter_mut().filter(|(_, def)| def["external"] != true) {
        let engine = volumes::engine_name(&VolumeKey { chat: chat.into(), project: stack.into(), name: name.clone() });
        *def = json!({"external": true, "name": engine});
    }
}

/// The compose key an attached volume is named by in a checked copy.
const ATTACH_KEY: &str = "ducky-attach-";

/// The chat's attaches to `stack`'s services: (service, engine volume, attach).
pub fn stack_attachments(vols: &Volumes, chat: &str, stack: &str) -> Vec<(String, String, volumes::Attach)> {
    let prefix = format!("{stack}/");
    vols.attachments(chat).into_iter().filter_map(|(target, engine, how)| target.strip_prefix(&prefix).map(|service| (service.to_string(), engine, how))).collect()
}

/// The checked copy with exactly `attached` as extra mounts: earlier attach entries go, each
/// attach becomes an `external` engine volume mounted into its service (read-only when it is).
/// A service the model doesn't have is skipped.
pub fn with_attachments(model: &mut Value, attached: &[(String, String, volumes::Attach)]) {
    if let Some(defs) = model.get_mut("volumes").and_then(Value::as_object_mut) {
        defs.retain(|key, _| !key.starts_with(ATTACH_KEY));
    }
    for service in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flat_map(|s| s.values_mut()) {
        if let Some(list) = service.get_mut("volumes").and_then(Value::as_array_mut) {
            list.retain(|v| !v["source"].as_str().is_some_and(|s| s.starts_with(ATTACH_KEY)));
        }
    }
    for (service, engine, how) in attached {
        let Some(def) = model.get_mut("services").and_then(|s| s.get_mut(service.as_str())) else { continue };
        let key = format!("{ATTACH_KEY}{}", &hex(&Sha256::digest(engine.as_bytes()))[..12]);
        if !def["volumes"].is_array() {
            def["volumes"] = json!([]);
        }
        if let Some(list) = def["volumes"].as_array_mut() {
            list.push(json!({"type": "volume", "source": key, "target": how.path, "read_only": how.mode == volumes::Mode::Ro}));
        }
        if !model["volumes"].is_object() {
            model["volumes"] = json!({});
        }
        model["volumes"][&key] = json!({"external": true, "name": engine});
    }
}

/// The networks this sandbox joined (S7.7), external in the model and on every service that has
/// networks: one with a `network_mode` can't be on another too.
pub(crate) fn attach_networks(model: &mut Value, joined: &[String]) {
    if joined.is_empty() {
        return;
    }
    let ids: Vec<String> = joined.iter().map(|name| networks::network_id(name)).collect();
    if !model.get("networks").is_some_and(Value::is_object) {
        model["networks"] = json!({});
    }
    for id in &ids {
        model["networks"][id] = json!({"external": true, "name": id});
    }
    for service in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten().map(|(_, s)| s) {
        if service.get("network_mode").and_then(Value::as_str).is_some_and(|mode| !mode.is_empty()) {
            continue;
        }
        if !service.get("networks").is_some_and(Value::is_object) {
            service["networks"] = json!({"default": null});
        }
        for id in &ids {
            service["networks"][id] = Value::Null;
        }
    }
}

// ---------------------------------------------------------------- what a start adds

/// What the person set for a project, as a start asks for it; tests answer in its place.
trait Allows {
    fn flags(&self, chat: &str, stack: &str) -> Result<Vec<String>, String> {
        extras::flags(chat, stack)
    }
    fn rule(&self, chat: &str) -> Result<net_rules::Rules, String> {
        net_rules::rules_for(chat)
    }
    fn may_reach(&self, chat: &str, stack: &str, host: &str) -> Result<(), String> {
        net_rules::may_reach(chat, stack, host)
    }
    fn image(&self, chat: &str, image: &str, digest: &str) -> Result<(), String> {
        signatures::allowed(chat, image, digest)
    }
    fn synced(&self, path: &Path) -> Option<(String, String)> {
        super::mounts::synced(path)
    }
    /// Is a secret saved under `reference`? Its value stays in the store.
    fn secret(&self, reference: &str) -> Result<(), String> {
        saved_secret(reference).map(drop)
    }
    /// Addresses for the stack's own networks `names`, when the person chose a range. The names
    /// start with the stack's project, which says whose it is.
    fn subnets(&self, names: &[String]) -> Result<BTreeMap<String, String>, String> {
        if cfg!(test) {
            return Ok(BTreeMap::new());
        }
        let book = networks::Ledger::new(super::super::paths::root().join("networks.json")).book()?;
        let machine = super::machine_with(names.first().map_or("", String::as_str));
        let engine = super::production_of(&machine).ok_or_else(|| super::NO_ENGINE.to_string())?;
        networks::stack_subnets(engine.as_ref(), &book, names)
    }
}

/// The saved answers.
struct Saved;
impl Allows for Saved {}

/// The compose key a synced folder's volume is named by in a checked copy.
const SYNC_KEY: &str = "ducky-sync-";
/// A project's own closed network (`net_rules`), as `extras::flags` names it.
const GATE_PREFIX: &str = "ducky-out-";

/// The rule in the preview's words.
fn network_words(rules: &net_rules::Rules) -> &'static str {
    match rules.mode {
        net_rules::Mode::Closed => "closed",
        net_rules::Mode::Listed => "only these names",
        net_rules::Mode::Open if rules.is_open() => "open",
        net_rules::Mode::Open => "all but the blocked names",
    }
}

/// Each bind of `given` whose folder is synced becomes the volume that holds its copy, in the
/// checked `model`. `given` has the PC paths; the checked model already names the machine's.
fn use_synced(model: &mut Value, given: &Value, folder: &Path, allows: &dyn Allows) -> Vec<String> {
    let mut notes = Vec::new();
    for (service, def) in given.get("services").and_then(Value::as_object).into_iter().flatten() {
        for bind in def.get("volumes").and_then(Value::as_array).into_iter().flatten().filter(|v| v["type"] == "bind") {
            let (Some(source), Some(target)) = (bind["source"].as_str(), bind["target"].as_str()) else { continue };
            let real = super::super::paths::resolved(Path::new(source));
            let Some((volume, below)) = allows.synced(&real) else { continue };
            let mounted = model.get_mut("services").and_then(|s| s.get_mut(service.as_str())).and_then(|s| s.get_mut("volumes")).and_then(Value::as_array_mut);
            let Some(entry) = mounted.into_iter().flatten().find(|v| v["type"] == "bind" && v["target"] == target) else { continue };
            let key = format!("{SYNC_KEY}{}", &hex(&Sha256::digest(volume.as_bytes()))[..12]);
            let mut from_volume = json!({"type": "volume", "source": key, "target": target, "read_only": entry["read_only"] == true});
            if !below.is_empty() {
                from_volume["volume"] = json!({"subpath": below});
            }
            *entry = from_volume;
            if !model["volumes"].is_object() {
                model["volumes"] = json!({});
            }
            model["volumes"][&key] = json!({"external": true, "name": volume});
            let shown = real.strip_prefix(folder).map_or_else(|_| source.to_string(), |rest| format!("./{}", rest.to_string_lossy().replace('\\', "/")));
            notes.push(format!("{service} reads {shown} from its synced copy"));
        }
    }
    notes
}

/// Writes a project's run flags into every service, as `extras::flags` gives them to a single
/// container: a device as `devices`, the gate as a network. Behind a gate no network of the file
/// may be a way out: its own become internal, a shared one stops the start. `ruled` without a
/// gate stops it too, as does a flag that has no translation here.
fn obey(model: &mut Value, flags: &[String], ruled: bool) -> Result<(), String> {
    let (mut devices, mut gate, mut unlabelled) = (Vec::new(), None, false);
    let mut rest = flags.iter().map(String::as_str);
    while let Some(flag) = rest.next() {
        match (flag, rest.next()) {
            ("--device", Some(device)) => devices.push(json!({"source": device, "target": device, "permissions": "rwm"})),
            ("--network", Some(network)) if gate.is_none() && network.starts_with(GATE_PREFIX) => gate = Some(network),
            // Only beside a device (`extras::check`), and only that: a container's label lets it open none.
            (option, Some(value)) if [option, value] == crate::sandbox::devices::NO_LABEL => unlabelled = true,
            (_, value) => return Err(format!("Nothing was started: Ducky can't give a stack this project's `{}`.", [Some(flag), value].into_iter().flatten().collect::<Vec<_>>().join(" "))),
        }
    }
    if ruled && gate.is_none() {
        return Err("Nothing was started: this project has a network rule, but nothing that holds its containers to it.".into());
    }
    if devices.is_empty() && gate.is_none() {
        return Ok(());
    }
    for (name, service) in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        if !devices.is_empty() && !service["devices"].is_array() {
            service["devices"] = json!([]);
        }
        if let Some(list) = service.get_mut("devices").and_then(Value::as_array_mut) {
            for device in &devices {
                if !list.contains(device) {
                    list.push(device.clone());
                }
            }
        }
        if unlabelled && !devices.is_empty() {
            let label = json!(crate::sandbox::devices::NO_LABEL[1]);
            match service.get_mut("security_opt").and_then(Value::as_array_mut) {
                Some(options) if options.contains(&label) => {}
                Some(options) => options.push(label),
                None => service["security_opt"] = json!([label]),
            }
        }
        let Some(gate) = gate else { continue };
        match service.get("network_mode").and_then(Value::as_str).unwrap_or_default() {
            "" => {}
            // No network at all, or the one of a service that is held to the rule itself.
            mode if mode == "none" || mode.starts_with("service:") => continue,
            mode => return Err(format!("Nothing was started: {name} asks for the network '{mode}', a way around this project's network rule.")),
        }
        let mut joined = match service.get("networks") {
            Some(Value::Object(own)) if !own.is_empty() => own.clone(),
            Some(Value::Array(own)) if !own.is_empty() => own.iter().filter_map(Value::as_str).map(|net| (net.to_string(), Value::Null)).collect(),
            _ => Map::from_iter([("default".to_string(), Value::Null)]),
        };
        joined.insert(gate.to_string(), Value::Null);
        service["networks"] = Value::Object(joined);
    }
    let Some(gate) = gate else { return Ok(()) };
    if !model["networks"].is_object() {
        model["networks"] = json!({});
    }
    if model["networks"]["default"].is_null() {
        model["networks"]["default"] = json!({});
    }
    for (name, net) in model.get_mut("networks").and_then(Value::as_object_mut).into_iter().flatten() {
        if net.get("external").is_some_and(|external| !external.is_null() && external != false) {
            return Err(format!("Nothing was started: this project has a network rule, and the shared network '{name}' could be a way around it. Leave that network, or open the project's rule."));
        }
        if !net.is_object() {
            *net = json!({});
        }
        net["internal"] = json!(true);
    }
    model["networks"][gate] = json!({"external": true, "name": gate});
    Ok(())
}

/// The stack's own networks get their addresses in the person's range (`networks::new_subnet`
/// does it for the shared ones). Without a chosen range the engine picks, as before.
fn number_networks(model: &mut Value, project: &str, allows: &dyn Allows) -> Result<(), String> {
    let own = |def: &Value| def["external"] != true;
    let name = |key: &str, def: &Value| def["name"].as_str().map_or_else(|| format!("{project}_{key}"), String::from);
    let names: Vec<String> = model.get("networks").and_then(Value::as_object).into_iter().flatten().filter(|(_, def)| own(def)).map(|(key, def)| name(key, def)).collect();
    if names.is_empty() {
        return Ok(());
    }
    let subnets = allows.subnets(&names)?;
    for (key, def) in model.get_mut("networks").and_then(Value::as_object_mut).into_iter().flatten().filter(|(_, def)| own(def)) {
        if let Some(subnet) = subnets.get(&name(key, def)) {
            if !def.is_object() {
                *def = json!({});
            }
            def["ipam"] = json!({"config": [{"subnet": subnet}]});
        }
    }
    Ok(())
}

/// The registry an image comes from; None for one of Ducky's own, which is never fetched.
fn registry_of(image: &str) -> Option<&str> {
    match image.split_once('/') {
        Some(("localhost", _)) => None,
        Some((first, _)) if first.starts_with("ducky-") => None,
        Some((first, _)) if first.contains(['.', ':']) => Some(first),
        _ => Some("docker.io"),
    }
}

/// Before anything is pulled: every image is one this chat may run, and each one the VM lacks
/// comes from a registry the project may reach. The engine pulls, not a container, so the gate
/// alone would not hold it.
fn images_ok(ctx: &Ctx, stack: &str, images: &[String], ruled: bool, allows: &dyn Allows) -> Result<(), String> {
    let chat = &ctx.me.chat;
    for image in images {
        allows.image(chat, image, image.split_once('@').map_or("", |(_, digest)| digest))?;
    }
    if ruled {
        for image in ctx.images.missing(images)? {
            if let Some(host) = registry_of(&image) {
                allows.may_reach(chat, stack, host).map_err(|why| format!("{image} was not pulled: {why}"))?;
            }
        }
    }
    Ok(())
}

/// The model a start runs: the checked copy with synced folders, the copies' and models' needs
/// and the project's allowances. Without any of them it is the checked copy itself.
fn started(chat: &str, stack: &str, file: &Path, given: &Value, checked: &Value, ruled: bool, allows: &dyn Allows) -> Result<(Value, Vec<String>), String> {
    let mut model = checked.clone();
    let file = super::super::paths::resolved(file);
    let mut notes = use_synced(&mut model, given, file.parent().unwrap_or(&file), allows);
    notes.extend(stack_check::scale::apply(chat, &mut model)?);
    notes.extend(stack_check::models::apply(chat, given, &mut model)?);
    let project = project_name(chat, stack);
    secrets_saved(&model, &project, allows)?;
    name_files(&mut model, &project);
    // Last, so nothing added above gets around it.
    obey(&mut model, &allows.flags(chat, stack)?, ruled)?;
    number_networks(&mut model, &project, allows)?;
    Ok((model, notes))
}

/// The cores a service gets when its file names none.
pub const SERVICE_CPUS: f64 = 1.0;

/// Every service's caps, as a single container has them. S6.14b: at `watched` the engine refuses
/// a capped container (S1.10), so they are taken out and answered for the watchdog to hold.
fn cap(level: CapsLevel, model: &mut Value, cap_mb: u64) -> Value {
    if level == CapsLevel::Watched {
        return caps::strip_limits(model);
    }
    caps::fill_mem_limits(level, model, cap_mb);
    stack_check::walls::hold_caps(level, model, SERVICE_CPUS);
    json!({})
}

/// [`started`] with the caps, for the Compose page, whose starts run through
/// `project_services::submit`: `given` is the resolved model, `checked` its checked copy, `file`
/// the first compose file. An error stops the start with its sentence.
pub fn ready_model(chat: &str, stack: &str, file: &Path, given: &Value, checked: &Value, level: CapsLevel, cap_mb: u64) -> Result<(Value, Vec<String>), String> {
    let ruled = !Saved.rule(chat)?.is_open();
    let mut capped = checked.clone();
    cap(level, &mut capped, cap_mb);
    started(chat, stack, file, given, &capped, ruled, &Saved)
}

/// A stack that came up before its project got a network rule still has its open networks:
/// starting its containers again would open them again.
fn still_held(stacks: &Stacks, stack: &Stack, allows: &dyn Allows) -> Result<(), String> {
    if allows.rule(&stack.chat)?.is_open() {
        return Ok(());
    }
    let model: Value = serde_json::from_str(&stacks.read_checked(&stack.digest)?).map_err(|error| error.to_string())?;
    if model["networks"].as_object().is_some_and(|nets| nets.keys().any(|net| net.starts_with(GATE_PREFIX))) {
        return Ok(());
    }
    Err(format!("The stack '{}' came up before this project got its network rule. Bring it up again with sandbox_stack_up; nothing was started.", stack.name))
}

/// [`still_held`] for a job beside `stack` (`stack_jobs`): its containers join the stack's
/// networks, so those must be the ones behind the project's rule.
pub fn behind_rule(stack: &Stack) -> Result<(), String> {
    still_held(production()?, stack, &Saved)
}

fn service_names(model: &Value) -> Vec<String> {
    model.get("services").and_then(Value::as_object).map(|services| services.keys().cloned().collect()).unwrap_or_default()
}

/// (service, named volume) pairs the checked model mounts.
fn mounts(model: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (service, def) in model.get("services").and_then(Value::as_object).into_iter().flatten() {
        for volume in def.get("volumes").and_then(Value::as_array).into_iter().flatten() {
            if volume["type"] == "volume" {
                if let Some(source) = volume["source"].as_str() {
                    out.push((service.clone(), source.to_string()));
                }
            }
        }
    }
    out
}

/// `docker-compose ps --format json`: one JSON object per line (S1.9); an array is read too.
fn ps_rows(text: &str) -> Vec<Value> {
    let mut rows = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Array(items)) => rows.extend(items),
            Ok(row @ Value::Object(_)) => rows.push(row),
            _ => {}
        }
    }
    rows
}

/// [`ps_rows`] as the tools answer them.
pub fn parse_ps(text: &str) -> Vec<Value> {
    ps_rows(text)
        .iter()
        .map(|row| {
            let mut ports: Vec<(u64, u64, String)> = row["Publishers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["PublishedPort"].as_u64().filter(|port| *port > 0).map(|port| (port, p["TargetPort"].as_u64().unwrap_or(0), p["Protocol"].as_str().unwrap_or("tcp").to_string())))
                .collect();
            ports.sort();
            ports.dedup(); // IPv4 and IPv6 list each port twice
            json!({
                "service": row["Service"], "state": row["State"], "health": row["Health"],
                "ports": ports.iter().map(|(port, target, protocol)| json!({"port": port, "target": target, "protocol": protocol})).collect::<Vec<_>>(),
            })
        })
        .collect()
}

// ---------------------------------------------------------------- the tools

/// A stack's images: which this VM doesn't have yet, and their pull. Through the registry
/// port and rules `sandbox_run` and image builds use (allowed names, grants): `up` itself
/// never pulls (`--pull never`).
pub trait Images {
    /// The images of `images` the VM's store lacks; an image no run may use is refused.
    fn missing(&self, images: &[String]) -> Result<Vec<String>, String>;
    /// Pulls every image of `images` the VM's store lacks.
    fn pull(&self, images: &[String]) -> Result<(), String>;
}

/// Each service's image, once each, in the model's order.
fn service_images(model: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for service in model.get("services").and_then(Value::as_object).into_iter().flatten().map(|(_, s)| s) {
        if let Some(image) = service.get("image").and_then(Value::as_str).filter(|i| !i.is_empty()) {
            if !out.iter().any(|seen| seen == image) {
                out.push(image.to_string());
            }
        }
    }
    out
}

/// Everything one call needs, handed in by the tool's wiring.
pub struct Ctx<'a> {
    pub me: &'a Caller,
    pub sandbox: &'a Path,
    pub feed: &'a dyn Feed,
    pub previews: &'a Previews,
    pub volumes: &'a Volumes,
    pub stacks: &'a Stacks,
    pub runner: &'a dyn Runner,
    pub images: &'a dyn Images,
    pub caps: CapsLevel,
    /// S6.12's per-container cap, filled in at caps level `each`.
    pub cap_mb: u64,
    pub now_ms: u64,
}

impl Ctx<'_> {
    fn now_s(&self) -> u64 {
        self.now_ms / 1000
    }
}

/// `file` (sandbox-relative) as a real path inside the sandbox, in its own case: a VM box
/// reads it on Linux, where `norm`'s one case on Windows would name another file.
fn inside_sandbox(sandbox: &Path, file: &str) -> Result<PathBuf, String> {
    let given = Path::new(file.trim());
    let bad = file.trim().is_empty() || given.is_absolute() || file.contains(':') || file.split(['/', '\\']).any(|part| part == "..");
    let real = super::super::paths::resolved(&sandbox.join(given));
    if bad || !super::super::paths::fold_case(&real).starts_with(norm(sandbox)) {
        return Err(format!("file must be a compose file inside this chat's sandbox, like work/compose.yaml: {file}"));
    }
    if !real.is_file() {
        return Err(format!("No compose file at {file}."));
    }
    Ok(real)
}

/// What one `sandbox_stack_up` asks, to know its retry by: an apply by its revision, a check
/// by the stack's name and the file as it is now. Empty when the file can't be read (the
/// check refuses that at once, so there is nothing to retry).
#[allow(clippy::disallowed_methods)] // one small file; callers use spawn_blocking
pub fn asked_key(sandbox: &Path, file: &str, name: &str, revision: &str) -> String {
    let revision = revision.trim();
    if !revision.is_empty() {
        return revision.to_string();
    }
    let Ok(text) = inside_sandbox(sandbox, file).and_then(|path| std::fs::read(path).map_err(|error| error.to_string())) else { return String::new() };
    format!("check {} {} {}", name.trim(), file.trim(), hex(&Sha256::digest(&text)))
}

/// `sandbox_stack_up(file, name, revision="")`.
pub fn stack_up(ctx: &Ctx, file: &str, name: &str, revision: &str) -> Value {
    stack_up_with(ctx, file, name, revision, &Saved)
}

fn stack_up_with(ctx: &Ctx, file: &str, name: &str, revision: &str, allows: &dyn Allows) -> Value {
    let name = name.trim();
    if !stack_name_ok(name) {
        return failed("name must be 1-31 lowercase letters, digits or -, starting with a letter or digit.", "bad_name");
    }
    if ctx.stacks.mine(&ctx.me.chat).iter().filter(|stack| stack.name != name).count() >= MAX_STACKS {
        return failed("A chat runs at most 4 stacks; take one down with sandbox_stack_down first.", "too_many_stacks");
    }
    let project = project_name(&ctx.me.chat, name);
    if revision.trim().is_empty() { check(ctx, file, name, &project, allows) } else { apply(ctx, name, &project, revision, allows) }
}

fn check(ctx: &Ctx, file: &str, name: &str, project: &str, allows: &dyn Allows) -> Value {
    let path = match inside_sandbox(ctx.sandbox, file) {
        Ok(path) => path,
        Err(why) => return failed(&why, "bad_file"),
    };
    // Before Compose reads anything: no file it includes or extends is outside the sandbox or an
    // address. A file that can't be read gets Compose's own words below.
    let files = [path.clone()];
    let req = compose_preview::Request { owner: &ctx.me.chat, root: ctx.sandbox, files: &files, profiles: &[], env: &[], resolved: &Value::Null, joined: &[] };
    if let Some(bad) = compose_preview::before_compose(&req, &[]).into_iter().find(|p| p.kind != "invalid") {
        let at = [bad.file, bad.field].into_iter().flatten().collect::<Vec<_>>().join(", ");
        return failed(&format!("{} ({at})", bad.message), "not_allowed");
    }
    // `jobs` and `models`, which the pinned Compose doesn't know, come back in for the check.
    let model: Value = match stack_check::jobs::resolve(&|file, project| ctx.runner.resolve(file, project), &path, project) {
        Ok(model) => model,
        Err(why) => return failed(&format!("The compose file didn't resolve: {why}"), "invalid_file"),
    };
    // Seated in the ledger as well as remembered here: a copied manifest alone joins nothing.
    let owner = agent_actions::owner(ctx.me);
    let me = networks::Chat { owner: &owner, title: "", sandbox: ctx.sandbox };
    let joined = networks::verified(&networks::Ledger::beside(ctx.sandbox), &me);
    let own: Vec<String> = ctx.volumes.list(&ctx.me.chat).into_iter().map(|v| v.engine).collect();
    let known = stack_check::Ctx { root: ctx.sandbox, joined: &joined, volumes: &own };
    let ((mut checked, mut notes), binds) = match stack_check::check_with(&model, &known).and_then(|checked| Ok((checked, stack_check::host_binds(&model, ctx.sandbox)?))) {
        Ok(both) => both,
        Err(why) => return failed(&why, "not_allowed"),
    };
    let network = match allows.rule(&ctx.me.chat) {
        Ok(rules) => {
            if !rules.is_open() {
                notes.extend(stack_check::service_keys::drop_dns(&mut checked));
            }
            network_words(&rules)
        }
        Err(why) => return failed(&why, "not_allowed"),
    };
    if let Err(why) = secrets_saved(&checked, project, allows) {
        return failed(&why, "secret_missing");
    }
    if let Err(why) = pin_images(&mut checked) {
        return failed(&why, "needs_build");
    }
    // Named in the preview; the confirming call pulls them before `up`.
    let pulls = match ctx.images.missing(&service_images(&checked)) {
        Ok(pulls) => pulls,
        Err(why) => return failed(&why, "image_refused"),
    };
    let decls = volume_decls(&checked);
    attach_volumes(&mut checked, &ctx.me.chat, name);
    // Volumes of the chat's other stacks attached to this one's services: kept across updates.
    with_attachments(&mut checked, &stack_attachments(ctx.volumes, &ctx.me.chat, name));
    attach_networks(&mut checked, &joined);
    attach_owner(&mut checked, &ctx.me.chat);
    if ctx.stacks.last_up_by_another_compose(&ctx.me.chat, name) {
        notes.push(MAY_BE_MADE_AGAIN.into());
    }
    let watched = cap(ctx.caps, &mut checked, ctx.cap_mb);
    let digest = match ctx.stacks.store_checked(&checked) {
        Ok(digest) => digest,
        Err(why) => return failed(&why, "state_failed"),
    };
    let preview = agent_actions::preview(ctx.feed, ctx.me, ctx.previews, name, "", &[file.trim().to_string()], ctx.now_ms);
    let Some(revision) = preview["revision"].as_str().filter(|_| preview["ok"] == true).map(str::to_string) else {
        return preview;
    };
    let services = service_names(&checked);
    let stack = Stack { chat: ctx.me.chat.clone(), name: name.into(), project: project.into(), digest, file: file.trim().into(), services: services.clone() };
    ctx.stacks.hold(&revision, Pending { stack, decls, watched: watched.clone(), binds, given: model });
    json!({
        "ok": true, "stack": name, "revision": revision, "expires_ms": preview["expires_ms"], "services": services,
        "pulls": pulls, "network": network, "notes": notes, "watched_limits": watched, "next": format!("sandbox_stack_up(file, name, revision=\"{revision}\")"),
    })
}

fn apply(ctx: &Ctx, name: &str, project: &str, revision: &str, allows: &dyn Allows) -> Value {
    let me = ctx.me;
    let exists = ctx.feed.resources().iter().any(|r| r.owner_chat == me.chat && (r.project.is_empty() || r.project == me.project) && r.kind == "service" && r.name == name);
    let preview = match agent_actions::preflight(ctx.feed, me, ctx.previews, revision, if exists { "rebuild" } else { "create" }, ctx.now_ms) {
        Ok(preview) => preview,
        Err(why) => return why,
    };
    let Some(pending) = ctx.stacks.pending(revision).filter(|p| p.stack.chat == me.chat && p.stack.name == name && preview.service == name) else {
        return failed("No checked stack for that revision; call sandbox_stack_up(file, name) again.", "not_found");
    };
    let mut checked = match ctx.stacks.read_checked(&pending.stack.digest) {
        Ok(text) => text,
        Err(why) => return failed(&why, "checked_copy_changed"),
    };
    // The sandbox's own code can put a link where a checked bind was since the preview.
    if let Err(why) = stack_check::still_inside(&pending.binds, ctx.sandbox) {
        return failed(&why, "not_allowed");
    }
    let previewed: Value = serde_json::from_str(&checked).unwrap_or_default();
    let ruled = match allows.rule(&me.chat) {
        Ok(rules) => !rules.is_open(),
        Err(why) => return failed(&why, "not_allowed"),
    };
    let (model, mut notes) = match started(&me.chat, name, &ctx.sandbox.join(&pending.stack.file), &pending.given, &previewed, ruled, allows) {
        Ok(both) => both,
        Err(why) => return failed(&why, "not_allowed"),
    };
    // What runs is what the ledger names: a later start or attach keeps all of it.
    let mut stack = pending.stack;
    if model != previewed {
        match ctx.stacks.store_checked(&model).and_then(|digest| Ok((ctx.stacks.read_checked(&digest)?, digest))) {
            Ok((text, digest)) => (checked, stack.digest) = (text, digest),
            Err(why) => return failed(&why, "state_failed"),
        }
    }
    let images = service_images(&model);
    if let Err(why) = images_ok(ctx, name, &images, ruled, allows) {
        return failed(&why, "image_refused");
    }
    // `up` never pulls: an image the VM lacks (since the preview, too) is pulled first.
    if let Err(why) = ctx.images.pull(&images) {
        return failed(&why, "pull_failed");
    }
    if let Err(why) = ctx.volumes.declare(&me.chat, name, volumes::Kind::Volume, &pending.decls, ctx.now_s()) {
        return failed(&why, "volumes_refused");
    }
    // `external` in the checked copy: compose uses them but never makes them (L1b: every
    // stack with a named volume failed `up` with "external volume … not found").
    for volume in external_volumes(&model) {
        if let Err(why) = ctx.runner.volume_create(&volume, &me.chat, name) {
            return failed(&format!("Making the stack's volume {volume} failed: {why}"), "volume_failed");
        }
    }
    // Only a start after an update of Compose asks what runs before it.
    let before = if ctx.stacks.last_up_by_another_compose(&me.chat, name) { containers_of(ctx.runner, project) } else { BTreeMap::new() };
    let args: Vec<String> = ["-p", project, "-f", "-", "up", "-d", "--no-build", "--pull", "never", "--remove-orphans"].map(str::to_string).to_vec();
    if let Err(why) = up_once_more(ctx.runner, &args, checked.as_bytes(), std::time::Duration::from_secs(3)) {
        // A new stack that failed half way is recorded nowhere, so no tool could take its
        // containers down again, and they held its volume. Taken down here (data stays). A
        // stack that was already up keeps what still runs.
        if ctx.stacks.get(&me.chat, name).is_none() {
            let down: Vec<String> = ["-p", project, "down", "--remove-orphans"].map(str::to_string).to_vec();
            let _ = ctx.runner.compose(&down, None, UP_SECONDS);
        }
        return failed(&format!("docker-compose up failed: {why}"), "up_failed");
    }
    for (service, volume) in mounts(&model) {
        let _ = ctx.volumes.mount(&me.chat, name, &volume, &format!("{project}-{service}"), name, ctx.now_s());
    }
    ctx.stacks.drop_pending(revision);
    if let Err(why) = ctx.stacks.record_started(stack) {
        return failed(&why, "state_failed");
    }
    if !before.is_empty() {
        notes.extend(made_again(&before, &containers_of(ctx.runner, project)));
    }
    // Beside the Compose page's own (`sandbox_revisions` reads both). The stack is up: a record
    // that can't be written is said, never a failed start.
    if let Err(why) = super::super::services::record_applied(&ctx.stacks.root.join("previews"), revision.trim(), &me.chat, name, &model, ctx.now_s()) {
        notes.push(format!("This start is not in the stack's revisions: {why}"));
    }
    let services = ps(ctx.runner, project).unwrap_or_default();
    json!({"ok": true, "stack": name, "revision": revision.trim(), "services": services, "notes": notes, "watched_limits": pending.watched})
}

/// Compose `up`, asked once more after `wait` when the engine found no `/etc/resolv.conf`.
/// WSL writes that file again while the machine runs, and for a moment it is not there: a
/// container that starts then fails "failed to stat resolv.conf path ... no such file or
/// directory". `up` is safe to repeat; any other failure is answered as it is.
#[allow(clippy::disallowed_methods)] // stack up's blocking thread (`spawn_blocking`)
fn up_once_more(runner: &dyn Runner, args: &[String], checked: &[u8], wait: std::time::Duration) -> Result<String, String> {
    match runner.compose(args, Some(checked), UP_SECONDS) {
        Err(why) if why.contains("resolv.conf") && why.contains("no such file") => {
            std::thread::sleep(wait);
            runner.compose(args, Some(checked), UP_SECONDS)
        }
        out => out,
    }
}

/// Whether this chat's stack `stack` is up with a service `service`.
pub fn has_service(ctx: &Ctx, stack: &str, service: &str) -> bool {
    ctx.stacks.get(&ctx.me.chat, stack).is_some_and(|s| s.services.iter().any(|x| x == service))
}

/// After an attach or detach: the stack's checked copy with the chat's attaches now, stored
/// as a new checked copy, and only `service` recreated from it (`up --no-deps`), so the
/// other services keep running. The ledger then points at the new copy: a later start, stop
/// or `sandbox_stack_up` keeps the mounts.
pub fn reapply(ctx: &Ctx, stack: &str, service: &str) -> Result<(), String> {
    let me = ctx.me;
    let up = ctx.stacks.get(&me.chat, stack).ok_or_else(|| format!("No stack '{stack}' in this chat."))?;
    still_held(ctx.stacks, &up, &Saved)?;
    let mut model: Value = serde_json::from_str(&ctx.stacks.read_checked(&up.digest)?).map_err(|error| error.to_string())?;
    with_attachments(&mut model, &stack_attachments(ctx.volumes, &me.chat, stack));
    let digest = ctx.stacks.store_checked(&model)?;
    let checked = ctx.stacks.read_checked(&digest)?;
    let args: Vec<String> = ["-p", up.project.as_str(), "-f", "-", "up", "-d", "--no-build", "--pull", "never", "--no-deps", service].map(str::to_string).to_vec();
    ctx.runner.compose(&args, Some(checked.as_bytes()), UP_SECONDS).map_err(|why| format!("docker-compose up failed: {why}"))?;
    ctx.stacks.record_up(Stack { digest, ..up })
}

fn ps(runner: &dyn Runner, project: &str) -> Result<Vec<Value>, String> {
    let args: Vec<String> = ["-p", project, "ps", "--all", "--format", "json"].map(str::to_string).to_vec();
    runner.compose(&args, None, QUICK_SECONDS).map(|text| parse_ps(&text))
}

/// In the check of a stack that an earlier Compose started.
const MAY_BE_MADE_AGAIN: &str = "This stack was started by an earlier Docker Compose. Starting it again may make some of its containers again; the data in its volumes stays, a file written elsewhere in a container does not.";

/// The stack's containers by id, each with its service. One that can't be read is left out: it
/// only feeds a note.
fn containers_of(runner: &dyn Runner, project: &str) -> BTreeMap<String, String> {
    let args: Vec<String> = ["-p", project, "ps", "--all", "--format", "json"].map(str::to_string).to_vec();
    let text = runner.compose(&args, None, QUICK_SECONDS).unwrap_or_default();
    ps_rows(&text).iter().filter_map(|row| Some((row["ID"].as_str()?.to_string(), row["Service"].as_str()?.to_string()))).collect()
}

/// The services that still run but in another container than before, in one sentence.
fn made_again(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Option<String> {
    let still: std::collections::BTreeSet<&str> = after.values().map(String::as_str).collect();
    let again: std::collections::BTreeSet<&str> = before.iter().filter(|(id, service)| !after.contains_key(*id) && still.contains(service.as_str())).map(|(_, service)| service.as_str()).collect();
    let names = again.into_iter().collect::<Vec<_>>().join(", ");
    (!names.is_empty()).then(|| format!("Made again, since this is their first start with Docker Compose {}: {names}. The data in their volumes stayed.", compose::COMPOSE_VERSION))
}

/// `down` without `-v`: containers and the stack's network go, named data stays (S7.15). It has
/// the time an `up` has: on a slow PC stopping a database takes minutes. Ended at that limit, the
/// stack stays in the ledger, so the next one finishes what is left.
fn take_down(stacks: &Stacks, runner: &dyn Runner, stack: &Stack) -> Result<(), String> {
    stacks.down_once(&stack.project, || {
        let args: Vec<String> = ["-p", stack.project.as_str(), "down", "--remove-orphans"].map(str::to_string).to_vec();
        match runner.compose(&args, None, UP_SECONDS) {
            Ok(_) => Ok(()),
            Err(why) if why.starts_with(TOO_LONG) => Err(format!("{why}, so it was ended part way. Take the stack down again: that finishes the rest")),
            Err(why) => Err(why),
        }
    })
}

/// `sandbox_stack_down(name)`.
pub fn stack_down(ctx: &Ctx, name: &str) -> Value {
    let Some(stack) = ctx.stacks.get(&ctx.me.chat, name.trim()) else {
        return failed(&format!("No stack '{}' in this chat.", name.trim()), "not_found");
    };
    if let Err(why) = take_down(ctx.stacks, ctx.runner, &stack) {
        return failed(&format!("docker-compose down failed: {why}"), "down_failed");
    }
    let _ = ctx.volumes.down(&ctx.me.chat, &stack.name, ctx.now_s());
    if let Err(why) = ctx.stacks.forget(&ctx.me.chat, &stack.name) {
        return failed(&why, "state_failed");
    }
    let kept: Vec<String> = ctx.volumes.list(&ctx.me.chat).into_iter().filter(|v| v.key.project == stack.name).map(|v| v.key.name).collect();
    json!({"ok": true, "stack": stack.name, "kept_volumes": kept})
}

/// The Sandbox tab's project buttons on this chat's stack `which` (its compose project, as the
/// rows' `detail.project` name it, or its stack name): `start`, `stop` and `restart` are one
/// compose job for every service; `remove` (or `delete`) is [`stack_down`]. With `service` (a
/// service row's own buttons) start, stop and restart are that one service's job. Another
/// chat's project, or a service the stack doesn't have, is not found.
pub fn stack_action(ctx: &Ctx, which: &str, action: &str, service: &str) -> Value {
    let which = which.trim();
    let Some(stack) = ctx.stacks.mine(&ctx.me.chat).into_iter().find(|s| s.project == which || s.name == which) else {
        return failed(&format!("No stack '{which}' in this chat."), "not_found");
    };
    let service = service.trim();
    if !service.is_empty() && !stack.services.iter().any(|s| s == service) {
        return failed(&format!("The stack '{}' has no service '{service}'.", stack.name), "not_found");
    }
    match action {
        "remove" | "delete" if service.is_empty() => stack_down(ctx, &stack.name),
        "start" | "stop" | "restart" => {
            if action != "stop" {
                if let Err(why) = still_held(ctx.stacks, &stack, &Saved) {
                    return failed(&why, "not_allowed");
                }
            }
            let mut args: Vec<String> = ["-p", stack.project.as_str(), action].map(str::to_string).to_vec();
            if !service.is_empty() {
                args.push(service.into());
            }
            match ctx.runner.compose(&args, None, UP_SECONDS) {
                Ok(_) => json!({"ok": true, "stack": stack.name, "project": stack.project, "service": service, "action": action, "services": ps(ctx.runner, &stack.project).unwrap_or_default()}),
                Err(why) => failed(&format!("docker-compose {action} failed: {why}"), &format!("{action}_failed")),
            }
        }
        _ if !service.is_empty() => failed(&format!("One service of a stack can be started, stopped or restarted, not '{action}'."), "bad_request"),
        _ => failed(&format!("A stack can be started, stopped, restarted or removed, not '{action}'."), "bad_request"),
    }
}

/// `sandbox_stack_logs(name, service="", lines=200)`: the last lines, cut at 20,000 characters.
pub fn stack_logs(ctx: &Ctx, name: &str, service: &str, lines: u32) -> Value {
    let Some(stack) = ctx.stacks.get(&ctx.me.chat, name.trim()) else {
        return failed(&format!("No stack '{}' in this chat.", name.trim()), "not_found");
    };
    let service = service.trim();
    if !service.is_empty() && !stack.services.iter().any(|s| s == service) {
        return failed(&format!("The stack '{}' has no service '{service}'.", stack.name), "not_found");
    }
    let lines = if lines == 0 { DEFAULT_LINES } else { lines.min(MAX_LINES) };
    let mut args: Vec<String> = ["-p", stack.project.as_str(), "logs", "--no-color", "--tail"].map(str::to_string).to_vec();
    args.push(lines.to_string());
    if !service.is_empty() {
        args.push(service.into());
    }
    match ctx.runner.compose(&args, None, QUICK_SECONDS) {
        Ok(text) => json!({"ok": true, "stack": stack.name, "service": service, "lines": lines, "logs": tail_chars(&text, LOG_CHARS), "cut": text.chars().count() > LOG_CHARS}),
        Err(why) => failed(&format!("docker-compose logs failed: {why}"), "logs_failed"),
    }
}

/// A sandbox clear: takes down the stacks this chat verifiably owns (never `-v`) and retains
/// their named volumes for the owner.
pub fn clear(chat: &str, stacks: &Stacks, volumes: &Volumes, runner: &dyn Runner, now_s: u64) -> Value {
    let mut taken = Vec::new();
    let mut removed = Vec::new();
    let mut failures = Vec::new();
    for stack in stacks.mine(chat).into_iter().filter(|stack| stack.chat == chat && stack.project == project_name(chat, &stack.name)) {
        match take_down(stacks, runner, &stack) {
            Ok(()) => {
                let _ = stacks.forget(chat, &stack.name);
                removed.push(format!("stack {} ({} containers)", stack.name, stack.services.len()));
                taken.push(stack.name);
            }
            Err(why) => failures.push(json!({"stack": stack.name, "error": why})),
        }
    }
    let kept = volumes.clear(chat, now_s).unwrap_or_else(|why| json!({"error": why}));
    json!({"ok": failures.is_empty(), "taken_down": taken, "removed": removed, "failed": failures, "volumes": kept})
}

/// `(compose project, chat)` of every stack up, from the app's ledger; none without one.
pub fn project_owners() -> Vec<(String, String)> {
    production().map(Stacks::owners).unwrap_or_default()
}

/// The three tools' input schemas, for the tool contract and the catalog.
pub fn schemas() -> Value {
    let text = |what: &str| json!({"type": "string", "description": what});
    json!({
        "sandbox_stack_up": {"type": "object", "required": ["file", "name"], "properties": {
            "file": text("The compose file inside this chat's sandbox, like work/compose.yaml."),
            "name": {"type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,30}$", "description": "The stack's name; at most 4 stacks per chat."},
            "revision": text("Leave empty to check the file; then pass the revision it gave to start the stack."),
            "pretty": {"type": "boolean"},
        }},
        "sandbox_stack_down": {"type": "object", "required": ["name"], "properties": {
            "name": text("The stack to take down. Named volumes keep their data."),
            "pretty": {"type": "boolean"},
        }},
        "sandbox_stack_logs": {"type": "object", "required": ["name"], "properties": {
            "name": text("The stack."),
            "service": text("One service of the stack; empty for all."),
            "lines": {"type": "integer", "minimum": 1, "maximum": MAX_LINES, "default": DEFAULT_LINES},
            "pretty": {"type": "boolean"},
        }},
    })
}

// ---------------------------------------------------------------- production

static PRODUCTION: OnceLock<Stacks> = OnceLock::new();

/// The app's one stack store, at [`default_root`] (`project_services` reads its `checked`).
pub fn production() -> Result<&'static Stacks, String> {
    production_in(&PRODUCTION, default_root)
}

/// Opened on first use; an unreadable ledger is answered (not kept), so a fixed file works later.
fn production_in(cell: &'static OnceLock<Stacks>, root: impl FnOnce() -> PathBuf) -> Result<&'static Stacks, String> {
    if let Some(stacks) = cell.get() {
        return Ok(stacks);
    }
    let opened = Stacks::open(root())?;
    Ok(cell.get_or_init(|| opened))
}

pub const NO_VM: &str = "Ducky's Linux VM hasn't started in this Ducky run, so no stack can be reached. Start a container or stack first.";
pub const VM_STOPPED: &str = "Ducky's Linux VM is stopped. Start a container or stack to wake it, then try again.";
pub const VM_NOT_SET_UP: &str = "Ducky's Linux VM isn't set up on this PC. Set it up from the sandbox tab first.";
/// Only for a box that is not there: one that could not be asked for answers its own reason
/// ([`look_for_box`]).
pub const NO_BOX: &str = "This sandbox's VM box isn't running yet; sandbox_stack_up starts it.";
pub const NO_COMPOSE: &str = "docker-compose isn't downloaded yet: it downloads with the first sandbox_stack_up.";

/// What [`live_runner`] reads about this PC; read only, nothing is started or woken.
#[derive(Clone, Debug)]
pub struct Facts {
    pub os: EngineOs,
    pub state: MachineState,
    pub level: walls::level::Level,
    /// The chat's VM box, when its sandbox runs in the VM (`vm::box_or_why`).
    pub vm_box: Option<VmBox>,
    /// `compose::compose_root()`.
    pub compose_root: PathBuf,
    pub arch: Option<Arch>,
    /// For a call that starts something: only this Ducky's compose will do, never the one an
    /// older Ducky left (`compose::usable_in`).
    pub fresh: bool,
}

/// Where `config` resolves and the compose binaries it uses.
#[derive(Clone, Debug)]
pub struct Picked {
    pub isolation: Isolation,
    pub pc_binary: PathBuf,
    pub linux_binary: PathBuf,
}

fn downloaded(facts: &Facts, os: ToolOs) -> Result<PathBuf, String> {
    let spec = facts.arch.and_then(|arch| compose::row(os, arch)).ok_or("No docker-compose build for this PC's CPU.")?;
    let own = compose::binary_in(&facts.compose_root, spec);
    compose::usable_in(&facts.compose_root, spec).filter(|path| !facts.fresh || *path == own).ok_or_else(|| NO_COMPOSE.to_string())
}

/// Which isolation and binaries this PC has now, or a plain sentence saying what is missing.
#[allow(clippy::disallowed_methods)] // two stats
pub fn pick(facts: &Facts, guest: impl FnOnce() -> Guest) -> Result<Picked, String> {
    match &facts.state {
        MachineState::Ready => {}
        MachineState::Stopped => return Err(VM_STOPPED.into()),
        MachineState::NotSetUp => return Err(VM_NOT_SET_UP.into()),
        MachineState::EngineDown | MachineState::Unknown => return Err(format!("{}. {}", super::engine::NOT_ANSWERING, super::engine::TRY_AGAIN)),
        MachineState::Cannot { reason, fix } => return Err(format!("{reason} {fix}")),
    }
    let linux = downloaded(facts, ToolOs::Linux);
    // macOS and Linux: compose and its containers run inside Ducky's Lima VM, whatever the walls.
    if facts.os.lima() {
        let linux = linux?;
        return Ok(Picked { isolation: Isolation::Lima(guest()), pc_binary: linux.clone(), linux_binary: linux });
    }
    let pc_os = if facts.os == EngineOs::Windows { ToolOs::Windows } else { ToolOs::Linux };
    let pc_binary = downloaded(facts, pc_os)?;
    match &facts.level {
        walls::level::Level::Native(_) => Ok(Picked { isolation: Isolation::Walls, linux_binary: linux.unwrap_or_else(|_| pc_binary.clone()), pc_binary }),
        walls::level::Level::Vm => {
            let vm = facts.vm_box.clone().ok_or(NO_BOX)?;
            Ok(Picked { isolation: Isolation::Box(vm), pc_binary, linux_binary: linux? })
        }
        level => Err(level.why().unwrap_or(walls::level::NO_WALLS_OS).to_string()),
    }
}

/// A future run to its end on its own thread and runtime: safe from any blocking caller.
fn block_on<T: Send + 'static>(future: impl std::future::Future<Output = T> + Send + 'static) -> Result<T, String> {
    std::thread::spawn(move || tokio::runtime::Builder::new_current_thread().enable_all().build().map(|runtime| runtime.block_on(future)).map_err(|error| error.to_string()))
        .join()
        .map_err(|_| "the compose route check stopped unexpectedly".to_string())?
}

/// `runner`, with docker-compose downloaded when that is all it misses: this PC's own build
/// first (`download(false)`), then the Linux one when the pick still misses it (a VM box,
/// macOS). A failed download is the answer, with its own reason, never [`NO_COMPOSE`].
fn runner_after_download<T>(runner: impl Fn() -> Result<T, String>, download: impl Fn(bool) -> Result<(), String>) -> Result<T, String> {
    for linux in [false, true] {
        match runner() {
            Err(why) if why == NO_COMPOSE => download(linux)?,
            other => return other,
        }
    }
    runner()
}

/// The Compose preview's answer while docker-compose is on its way (the page asks again).
pub const FETCHING_COMPOSE: &str = "Ducky is getting docker-compose for its VM (the first time only, about a minute). Preview again shortly.";

/// The preview's first-time set-up: running, the machine it was done for last (each has its own
/// copy of the binary), and the reason the last one failed (said once).
struct Fetch {
    running: bool,
    ready: Option<super::Machine>,
    failed: Option<String>,
}
static FETCH: std::sync::Mutex<Fetch> = std::sync::Mutex::new(Fetch { running: false, ready: None, failed: None });

/// [`live_runner`] for the Sandbox tab's Compose preview: never wakes the VM and never waits
/// on a first set-up (a panel call ends at 30 s). The first time, docker-compose is downloaded
/// (pinned, hash-checked, as [`live_runner_downloading`] does) and its route made: on Windows
/// that installs the Linux binary in the machine, longer than a panel call. That runs on its
/// own thread and the page is told [`FETCHING_COMPOSE`] until a runner came back once; a
/// failed set-up is the next answer, with its own reason. A VM that isn't up answers at once.
/// Blocking.
pub fn live_runner_fetching(chat: &str) -> Result<Live, String> {
    let machine = super::machine_of(chat);
    if super::engine::started_of(&machine).is_none() {
        return Err(NO_VM.to_string());
    }
    let mut fetch = FETCH.lock().unwrap_or_else(|e| e.into_inner());
    if fetch.ready.as_ref() == Some(&machine) {
        drop(fetch);
        let found = live_runner(chat);
        if !matches!(&found, Err(why) if why == NO_COMPOSE) {
            return found;
        }
        fetch = FETCH.lock().unwrap_or_else(|e| e.into_inner());
        fetch.ready = None;
    }
    if let Some(failed) = fetch.failed.take() {
        return Err(failed);
    }
    if !fetch.running {
        fetch.running = true;
        let chat = chat.to_string();
        std::thread::spawn(move || {
            let _held = held_up(&machine);
            let got = runner_after_download(|| fresh_runner(&chat).map(|_| ()), |linux| block_on(compose::ensure_pinned(linux))?);
            let mut fetch = FETCH.lock().unwrap_or_else(|e| e.into_inner());
            *fetch = Fetch { running: false, ready: got.is_ok().then_some(machine), failed: got.err() };
        });
    }
    Err(FETCHING_COMPOSE.to_string())
}

/// The VM isn't there to look at (not started in this run, or stopped): the one state where
/// "start Ducky's VM" is the fix.
pub fn vm_away(error: &str) -> bool {
    error == NO_VM || error == VM_STOPPED
}

/// [`live_runner`] for `sandbox_stack_up`, the one call that starts something: it wakes the
/// VM as a job does ([`wake_vm`]) and downloads docker-compose (pinned and hash-checked,
/// `compose::ensure_compose`), waiting for both. `live_runner` itself only looks: it told the
/// call that starts a stack to "start a container or stack" first, and its pick refused a PC
/// without the binary before the download could run. Blocking.
pub fn live_runner_downloading(chat: &str) -> Result<Live, String> {
    let machine = super::machine_of(chat);
    let on_vm = walls::level::level_for(chat) == walls::level::Level::Vm;
    let ready = || box_ready(on_vm, || start_chat_box(chat), Instant::now() + BOX_WAIT, BOX_LOOK);
    let woken = || {
        wake_vm(&machine)?;
        let held = held_up(&machine);
        ready().map(|()| held)
    };
    starting_runner(woken, || fresh_runner(chat), |linux| block_on(compose::ensure_pinned(linux))?)
}

/// Keeps `machine` up while it lives, and starts none.
fn held_up(machine: &super::Machine) -> Option<super::idle::Hold> {
    super::engine::started_of(machine).map(|engine| engine.hold())
}

/// How long `sandbox_stack_up` waits for its sandbox's box: its own `up` bound.
const BOX_WAIT: Duration = Duration::from_secs(UP_SECONDS);
const BOX_LOOK: Duration = Duration::from_secs(3);

fn start_chat_box(chat: &str) -> Result<super::guest::BoxReady, String> {
    super::start_box(chat, &super::super::paths::sandbox_dir(chat, false)?)
}

/// A stack of a sandbox on VM walls runs in its box: made the way opening a terminal makes it
/// (`vm::start_box`), and waited for while the VM or another call is still setting it up,
/// until `until`. Never "open a terminal first" ([`NO_BOX`] was that answer on a fresh
/// sandbox); a start that fails is the answer, with its own reason. Blocking.
#[allow(clippy::disallowed_methods)] // stack up's blocking thread (`spawn_blocking`)
fn box_ready(on_vm: bool, start: impl Fn() -> Result<super::guest::BoxReady, String>, until: Instant, look: Duration) -> Result<(), String> {
    use super::guest::BoxReady;
    if !on_vm {
        return Ok(());
    }
    loop {
        match start()? {
            BoxReady::Ready(_) => return Ok(()),
            BoxReady::SettingUp if Instant::now() < until => std::thread::sleep(look),
            BoxReady::SettingUp => return Err(super::shell::SETTING_UP.into()),
        }
    }
}

/// The wake, then [`runner_after_download`]. A wake that fails is the answer, with its
/// reason; nothing is looked at or downloaded after it. What `wake` gives keeps the VM up until
/// the runner is there: a first docker-compose is downloaded and copied into the VM, and on a
/// slow Mac the idle stop came in the middle of it. Half a binary stayed in the VM, or every
/// call into it "ended without a word" (walls release-x64, Dec 28 2026).
fn starting_runner<T, H>(wake: impl FnOnce() -> Result<H, String>, runner: impl Fn() -> Result<T, String>, download: impl Fn(bool) -> Result<(), String>) -> Result<T, String> {
    let _held = wake()?;
    runner_after_download(runner, download)
}

/// Wake `machine` for a stack, the way a job is woken (`Vm::wake`: a start or a stop in
/// flight is waited for, the PC's addresses are blocked before anything runs). A PC whose VM
/// was never set up is not set up by a stack: that stays the Sandbox tab's.
fn wake_vm(machine: &super::Machine) -> Result<(), String> {
    if super::production_of(machine).is_none() {
        return Err(VM_NOT_SET_UP.into());
    }
    super::vm_of(machine).wake().map_err(|refused| match refused {
        super::VmError::Refused { reason, fix } => format!("{reason} {fix}"),
        other => other.to_string(),
    })
}

/// How long, and how often, a stack's down, logs, stop or clear asks again for its box.
const BOX_ASK_FOR: Duration = Duration::from_secs(10);
const BOX_ASK_EVERY: Duration = Duration::from_secs(1);

/// The machine's state and, on one that is up, the box a stack was started from. A look that
/// fails (one Podman call without an answer on a busy PC) is asked again for `wait`; after
/// that its own reason is the answer, never [`NO_BOX`]. The state is read before each look: a
/// look starts a machine that is off, and taking a stack down must not. Blocking.
#[allow(clippy::disallowed_methods)] // live_runner's blocking thread (`spawn_blocking`)
fn look_for_box(state: impl Fn() -> MachineState, look: impl Fn() -> Result<Option<VmBox>, String>, wait: Duration, pause: Duration) -> Result<(MachineState, Option<VmBox>), String> {
    let mut until = None;
    loop {
        let now = state();
        let failed = match now {
            MachineState::Ready => match look() {
                Ok(found) => return Ok((now, found)),
                Err(why) => Some(why),
            },
            // No clear answer: `pick` says so when it stays that way.
            MachineState::Unknown | MachineState::EngineDown => None,
            _ => return Ok((now, None)),
        };
        // Counted from the first failure: a slow one is asked again too.
        if Instant::now() >= *until.get_or_insert_with(|| Instant::now() + wait) {
            return failed.map_or(Ok((now, None)), Err);
        }
        std::thread::sleep(pause);
    }
}

/// The real [`Live`] runner for `chat`'s sandbox. Reads state only: a VM that isn't running,
/// walls that aren't there or a compose that isn't downloaded answer what to set up.
/// Until this Ducky's compose is there, an older Ducky's will do. Blocking: call from
/// `spawn_blocking`.
pub fn live_runner(chat: &str) -> Result<Live, String> {
    runner_for(chat, false)
}

/// [`live_runner`] with this Ducky's own compose and no other: for what starts a stack.
fn fresh_runner(chat: &str) -> Result<Live, String> {
    runner_for(chat, true)
}

/// A chat's own machine that isn't made yet is only off: its first stack or container makes it,
/// and there is nothing to set up in the Sandbox tab.
fn shown(state: MachineState, which: &super::Machine) -> MachineState {
    if state == MachineState::NotSetUp && *which != super::Machine::Shared { MachineState::Stopped } else { state }
}

fn runner_for(chat: &str, fresh: bool) -> Result<Live, String> {
    let sandbox = super::super::paths::sandbox_dir_in_place(chat)?;
    let which = super::machine_of(chat);
    let engine = super::engine::started_of(&which).ok_or(NO_VM)?;
    // Before the first look: the looks and compose's way into the VM can take minutes.
    let held = engine.hold();
    let (os, machine, paths) = (engine.os(), engine.machine().to_string(), super::engine::Paths::of(&which));
    // The sandbox's own choice (a Linux box runs in the VM); the PC's level when it has none.
    let level = walls::level::level_for(chat);
    // macOS and Linux resolve in the Lima machine itself, never in a box.
    let (state, vm_box) = if level == walls::level::Level::Vm && !os.lima() {
        look_for_box(|| engine.machine_state(), || super::box_or_why(&sandbox), BOX_ASK_FOR, BOX_ASK_EVERY)
            .inspect_err(|why| tracing::warn!("sandbox stacks: no answer from the sandbox's Linux box: {why}"))?
    } else {
        (engine.machine_state(), None)
    };
    let facts = Facts {
        os,
        state: shown(state, &which),
        level,
        vm_box,
        compose_root: compose::compose_root(),
        arch: Target::current().map(|target| target.arch),
        fresh,
    };
    let lima = super::engine::limactl(&paths).program;
    let guest = Guest::Lima { limactl: lima.clone(), lima_home: paths.lima_home.clone(), instance: machine.clone() };
    let picked = pick(&facts, || guest)?;
    let podman = super::engine::podman(os, &paths, &machine);
    let route = match os {
        EngineOs::Windows => block_on(async move { compose::route_windows(&podman.program, &podman.env, &machine, fresh).await })?,
        EngineOs::MacOs | EngineOs::Linux => {
            let home = paths.lima_home.clone();
            block_on(async move { compose::route_lima(&lima, &home, &machine, fresh).await })?
        }
    }?;
    Ok(Live { machine: which, route, base_env: std::env::vars().collect(), isolation: picked.isolation, sandbox, pc_binary: picked.pc_binary, linux_binary: picked.linux_binary, _held: held })
}

/// `sandbox_clear`'s stacks: [`clear`] with the app's store and `chat`'s live runner. `volumes`
/// is the caller's one store (`containers::with_live`'s `ctx.volumes`), never a second one.
pub fn clear_live(chat: &str, volumes: &Volumes, now_s: u64) -> Value {
    clear_with(chat, production(), || live_runner(chat), volumes, now_s)
}

fn clear_with<R: Runner>(chat: &str, stacks: Result<&Stacks, String>, runner: impl FnOnce() -> Result<R, String>, volumes: &Volumes, now_s: u64) -> Value {
    // No stack of this chat's: nothing in the VM to take down, so no runner. Its box lookup
    // starts a stopped VM (walls vm-soak-idle: the clear of a sandbox with no stack brought the
    // VM up 31 minutes into an idle window).
    if let Ok(stacks) = &stacks {
        if !stacks.mine(chat).iter().any(|stack| stack.chat == chat && stack.project == project_name(chat, &stack.name)) {
            let kept = volumes.clear(chat, now_s).unwrap_or_else(|why| json!({"error": why}));
            return json!({"ok": true, "taken_down": [], "removed": [], "failed": [], "volumes": kept});
        }
    }
    match stacks.and_then(|stacks| runner().map(|runner| (stacks, runner))) {
        Ok((stacks, runner)) => clear(chat, stacks, volumes, &runner, now_s),
        Err(error) => json!({"ok": false, "code": "disconnected", "error": error}),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod production_tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-stacks-prod-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn production_opens_one_store_at_the_default_root() {
        static CELL: OnceLock<Stacks> = OnceLock::new();
        let root = temp("one");
        let first = production_in(&CELL, || root.clone()).unwrap();
        let second = production_in(&CELL, || panic!("opened twice")).unwrap();
        assert!(std::ptr::eq(first, second), "one store per process");
        assert_eq!(first.root, root);
        // An unreadable ledger is answered, not cached: a fixed file opens later.
        static BROKEN: OnceLock<Stacks> = OnceLock::new();
        let bad = temp("bad");
        std::fs::write(bad.join("stacks.json"), "{not json").unwrap();
        assert!(production_in(&BROKEN, || bad.clone()).is_err());
        std::fs::remove_file(bad.join("stacks.json")).unwrap();
        assert!(production_in(&BROKEN, || bad.clone()).is_ok());
        // The app's store sits where project_services reads `default_root()/checked`.
        let source = include_str!("stacks.rs");
        assert!(source.contains("production_in(&PRODUCTION, default_root)"));
        assert!(default_root().ends_with(Path::new("vm").join("stacks")));
    }

    fn facts(os: EngineOs, state: MachineState, level: walls::level::Level, compose_root: &Path) -> Facts {
        Facts { os, state, level, vm_box: None, compose_root: compose_root.to_path_buf(), arch: Some(Arch::X64), fresh: true }
    }

    fn lima() -> Guest {
        Guest::Lima { limactl: "/t/limactl".into(), lima_home: "/h/.ducky-lima".into(), instance: "ducky-1".into() }
    }

    fn with_binaries(tag: &str) -> PathBuf {
        let root = temp(tag);
        for (os, arch) in [(ToolOs::Windows, Arch::X64), (ToolOs::Linux, Arch::X64)] {
            let path = compose::binary_in(&root, compose::row(os, arch).unwrap());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
        }
        root
    }

    #[test]
    fn live_runner_without_a_vm_says_what_is_missing() {
        let native = || walls::level::Level::Native("processcontainer");
        let ready = with_binaries("ready");
        let empty = temp("empty");
        for (state, says) in [(MachineState::Stopped, VM_STOPPED), (MachineState::NotSetUp, VM_NOT_SET_UP)] {
            assert_eq!(pick(&facts(EngineOs::Windows, state, native(), &ready), lima).unwrap_err(), says);
        }
        let own = crate::sandbox::vm::Machine::own("chat-a").unwrap();
        assert_eq!((shown(MachineState::NotSetUp, &own), shown(MachineState::Ready, &own)), (MachineState::Stopped, MachineState::Ready));
        assert_eq!(shown(MachineState::NotSetUp, &crate::sandbox::vm::Machine::Shared), MachineState::NotSetUp);
        for unclear in [MachineState::Unknown, MachineState::EngineDown] {
            assert!(pick(&facts(EngineOs::Windows, unclear, native(), &empty), lima).unwrap_err().contains("is not answering right now"), "never 'stopped'");
        }
        let cannot = MachineState::Cannot { reason: "Virtualization is off.".into(), fix: "Turn it on in the firmware.".into() };
        assert_eq!(pick(&facts(EngineOs::Linux, cannot, native(), &ready), lima).unwrap_err(), "Virtualization is off. Turn it on in the firmware.");
        assert_eq!(pick(&facts(EngineOs::Windows, MachineState::Ready, native(), &empty), lima).unwrap_err(), NO_COMPOSE, "never downloads here");
        assert_eq!(pick(&facts(EngineOs::Windows, MachineState::Ready, walls::level::Level::Vm, &ready), lima).unwrap_err(), NO_BOX);
        let missing = walls::level::Level::Missing("Install bubblewrap.".into());
        assert_eq!(pick(&facts(EngineOs::Windows, MachineState::Ready, missing, &ready), lima).unwrap_err(), "Install bubblewrap.");

        let walls = pick(&facts(EngineOs::Windows, MachineState::Ready, native(), &ready), lima).unwrap();
        assert!(matches!(walls.isolation, Isolation::Walls));
        assert!(walls.pc_binary.ends_with("docker-compose.exe"));
        // macOS and Linux resolve inside Lima, on native walls or a missing level alike: the
        // stack's containers never run on the PC's own engine.
        for os in [EngineOs::MacOs, EngineOs::Linux] {
            for level in [native(), walls::level::Level::Missing("Install bubblewrap.".into())] {
                let picked = pick(&facts(os, MachineState::Ready, level, &ready), lima).unwrap();
                assert!(matches!(picked.isolation, Isolation::Lima(_)), "{os:?} resolves inside Lima");
                assert!(picked.pc_binary.ends_with("docker-compose") && picked.linux_binary == picked.pc_binary);
            }
        }
        let vm = VmBox { podman_args: Vec::new(), podman: "podman".into(), podman_env: vec![], container: "ducky-c".into(), host_root: "/sb".into(), box_root: "/sandbox".into() };
        let boxed = pick(&Facts { vm_box: Some(vm), ..facts(EngineOs::Windows, MachineState::Ready, walls::level::Level::Vm, &ready) }, lima).unwrap();
        assert!(matches!(boxed.isolation, Isolation::Box(_)));
        assert!(boxed.linux_binary.ends_with("docker-compose"));

        // live_runner reads the started engine only: no engine in this run is the plain answer.
        let source = include_str!("stacks.rs");
        let body = &source[source.find("pub fn live_runner(").unwrap()..source.find("pub fn clear_live(").unwrap()];
        assert!(body.contains("engine::started_of(&which)") && !body.contains("engine::global()") && !body.contains("ensure_ready") && !body.contains("ensure_compose"));
    }

    /// Right after an update of Ducky: a stack still goes down with the compose that is there,
    /// and the next start gets the new one.
    #[test]
    fn an_older_duckys_compose_takes_a_stack_down_but_starts_none() {
        let root = temp("before");
        let spec = compose::row(ToolOs::Windows, Arch::X64).unwrap();
        let old = root.join(spec.folder.replace(compose::COMPOSE_VERSION, "2.40.3")).join(spec.check);
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"x").unwrap();
        let look = |fresh: bool| pick(&Facts { fresh, ..facts(EngineOs::Windows, MachineState::Ready, walls::level::Level::Native("processcontainer"), &root) }, lima);
        assert_eq!(look(false).unwrap().pc_binary, old);
        assert_eq!(look(true).unwrap_err(), NO_COMPOSE, "which is what downloads the new one");
        let new = compose::binary_in(&root, spec);
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::write(&new, b"x").unwrap();
        assert!([true, false].iter().all(|fresh| look(*fresh).unwrap().pc_binary == new));
        let source = include_str!("stacks.rs");
        let up = &source[source.find("pub fn live_runner_downloading(").unwrap()..source.find("const BOX_WAIT").unwrap()];
        assert!(up.contains("|| fresh_runner(chat)"), "{up}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_first_stack_up_downloads_compose_and_other_calls_never_do() {
        use std::cell::RefCell;
        let native = || walls::level::Level::Native("processcontainer");
        let root = temp("fresh");
        let put = |os: ToolOs| {
            let path = compose::binary_in(&root, compose::row(os, Arch::X64).unwrap());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
        };
        let runner = |level: walls::level::Level| pick(&Facts { vm_box: Some(VmBox { podman_args: Vec::new(), podman: "podman".into(), podman_env: vec![], container: "ducky-c".into(), host_root: "/sb".into(), box_root: "/sandbox".into() }), ..facts(EngineOs::Windows, MachineState::Ready, level, &root) }, lima);
        // A status or list call on a fresh PC: the plain answer, nothing fetched.
        assert_eq!(runner(native()).unwrap_err(), NO_COMPOSE);
        // Stack up, the download refused: its own reason, and the stack does not run.
        let refused = runner_after_download(|| runner(native()), |_| Err("docker-compose 5.8.1 could not be downloaded from github.com: http 403".to_string())).unwrap_err();
        assert!(refused.contains("github.com") && refused.contains("403") && refused != NO_COMPOSE, "{refused}");
        // Stack up, the download works: this PC's build is enough for native walls.
        let fetched = RefCell::new(Vec::new());
        let download = |linux: bool| {
            fetched.borrow_mut().push(linux);
            put(if linux { ToolOs::Linux } else { ToolOs::Windows });
            Ok(())
        };
        let picked = runner_after_download(|| runner(native()), download).unwrap();
        assert!(matches!(picked.isolation, Isolation::Walls));
        assert_eq!(*fetched.borrow(), [false], "the Linux build is not fetched for nothing");
        // A VM box also needs the Linux build: fetched next, then the stack runs.
        let boxed = runner_after_download(|| runner(walls::level::Level::Vm), download).unwrap();
        assert!(matches!(boxed.isolation, Isolation::Box(_)));
        // (The PC's build is asked for first again: there already, so nothing is fetched for it.)
        assert_eq!(*fetched.borrow(), [false, false, true]);
        // Any other refusal passes through and fetches nothing.
        let stopped = runner_after_download(|| pick(&facts(EngineOs::Windows, MachineState::Stopped, native(), &root), lima), |_| panic!("fetched for a stopped VM")).unwrap_err();
        assert_eq!(stopped, VM_STOPPED);
        // Stack up from asleep: the wake comes first, then the look (and only then a download).
        let order = RefCell::new(Vec::new());
        let woken = starting_runner(
            || {
                order.borrow_mut().push("wake");
                Ok(())
            },
            || {
                order.borrow_mut().push("look");
                runner(native())
            },
            |_| panic!("compose is there"),
        );
        assert!(woken.is_ok());
        assert_eq!(*order.borrow(), ["wake", "look"]);
        // A wake that fails is the answer: nothing is looked at, nothing fetched.
        let asleep = starting_runner(|| Err::<(), _>("WSL would not start Try again.".to_string()), || -> Result<Picked, String> { panic!("looked after a failed wake") }, |_| panic!("fetched after a failed wake")).unwrap_err();
        assert_eq!(asleep, "WSL would not start Try again.");
        // Only stack up wakes: the looking runner (status, logs, down, clear, the preview) never does.
        let source = include_str!("stacks.rs");
        let code = &source[..source.find("\nmod production_tests {").unwrap()];
        assert!(code.contains("wake_vm(&machine)?"), "the chat's own machine");
        assert_eq!(code.matches("wake_vm").count() - code.matches("[`wake_vm`]").count(), 2, "its definition and stack up's one call");
        let looking = &code[code.find("pub fn live_runner(").unwrap()..code.find("pub fn clear_live(").unwrap()];
        assert!(!looking.contains("wake") && !looking.contains("vm()"), "a read never wakes the VM");
        // Only sandbox_stack_up takes the downloading runner.
        let tools = include_str!("../tools.rs");
        assert_eq!(tools.matches("stacks::live_runner_downloading(").count(), 1);
        let up = &tools[tools.find("async fn sandbox_stack_up(").unwrap()..tools.find("async fn sandbox_stack_down(").unwrap()];
        assert!(up.contains("stack_tool(args, who, Some(what), true,"), "{up}");
    }

    /// A Mac's first stack: the VM's idle time ran out while docker-compose was on its way into it.
    #[test]
    fn the_vm_stays_up_while_compose_is_on_its_way_into_it() {
        let (vm, _fake) = super::super::engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
        assert_eq!(vm.ensure_ready(), Ok(()));
        let idle_stop = |hours: u64| vm.stop_if_idle(Instant::now() + Duration::from_secs(hours * 3600));
        let looks = std::cell::Cell::new(0);
        let made = starting_runner(
            || Ok(vm.hold()),
            || {
                assert!(!idle_stop(1), "stopped while the runner was made ready");
                looks.set(looks.get() + 1);
                if looks.get() == 1 { Err(NO_COMPOSE.to_string()) } else { Ok(vm.hold()) }
            },
            |_| {
                assert!(!idle_stop(1), "stopped during the download");
                Ok(())
            },
        );
        assert!(made.is_ok() && !idle_stop(1), "and the runner itself keeps it up");
        drop(made);
        assert!(idle_stop(2), "with the runner gone it stops as before");
        // The app's own calls: the hold is taken before the first look, right after the wake, and
        // on the preview's thread; every caller of a runner has it with the runner.
        let source = include_str!("stacks.rs");
        let part = |from: &str, to: &str| &source[source.find(from).unwrap()..source.find(to).unwrap()];
        let look = part("pub fn live_runner(", "pub fn clear_live(");
        assert!(look.find("let held = engine.hold();").unwrap() < look.find("look_for_box(").unwrap() && look.contains("_held: held"), "{look}");
        let up = part("pub fn live_runner_downloading(", "const BOX_WAIT");
        assert!(up.find("wake_vm(&machine)?").unwrap() < up.find("= held_up(").unwrap() && up.find("= held_up(").unwrap() < up.find("ready().map").unwrap(), "{up}");
        let preview = part("pub fn live_runner_fetching(", "pub fn vm_away(");
        assert!(preview.find("let _held = held_up(&machine);").unwrap() < preview.find("runner_after_download(").unwrap(), "{preview}");
    }

    #[test]
    fn stack_up_makes_the_box_itself_and_waits_while_it_is_set_up() {
        use super::super::guest::BoxReady;
        let (later, now, look) = (Instant::now() + Duration::from_secs(60), Instant::now(), Duration::from_millis(1));
        // The Windows CI runner: a fresh sandbox whose box another call was still setting up
        // answered "open a terminal first". Stack up asks again until the box runs.
        let asked = std::cell::RefCell::new(0);
        let start = || {
            *asked.borrow_mut() += 1;
            Ok(if *asked.borrow() < 3 { BoxReady::SettingUp } else { BoxReady::Ready("ducky-c1".into()) })
        };
        assert_eq!(box_ready(true, start, later, look), Ok(()));
        assert_eq!(*asked.borrow(), 3);
        // Past the bound: the plain "still setting up", never the terminal hint.
        let late = box_ready(true, || Ok(BoxReady::SettingUp), now, look).unwrap_err();
        assert_eq!(late, super::super::shell::SETTING_UP);
        // A start that fails is the answer with its own reason, at once.
        assert_eq!(box_ready(true, || Err("The sandbox image could not be built: no network".into()), later, look), Err("The sandbox image could not be built: no network".to_string()));
        // Native walls: no box, nothing started.
        assert_eq!(box_ready(false, || -> Result<BoxReady, String> { panic!("started a box on native walls") }, later, look), Ok(()));
        assert!(!NO_BOX.contains("terminal"), "{NO_BOX}");
        // Stack up runs it after the wake, before the look.
        let source = include_str!("stacks.rs");
        let up = &source[source.find("pub fn live_runner_downloading(").unwrap()..source.find("const BOX_WAIT").unwrap()];
        assert!(up.find("wake_vm(&machine)?").unwrap() < up.find("ready().map").unwrap() && up.contains("start_chat_box(chat)"), "{up}");
    }

    #[test]
    fn the_tabs_preview_fetches_compose_but_never_wakes() {
        let source = include_str!("stacks.rs");
        let body = &source[source.find("pub fn live_runner_fetching(").unwrap()..source.find("pub fn vm_away(").unwrap()];
        assert!(body.contains("runner_after_download(") && body.contains("ensure_pinned") && !body.contains("wake"), "{body}");
        // The download runs on its own thread; the call answers at once (the panel route ends at 30 s).
        assert!(body.contains("std::thread::spawn(") && body.contains("Err(FETCHING_COMPOSE.to_string())"), "{body}");
        // The first route (on Windows it installs compose in the machine) runs only on that
        // thread: the call looks itself only once a runner came back.
        let on_call = &body[..body.find("std::thread::spawn(").unwrap()];
        assert_eq!(on_call.matches("live_runner(chat)").count(), 1, "{body}");
        assert!(on_call.find("if fetch.ready").unwrap() < on_call.find("live_runner(chat)").unwrap() && body.contains("ready: got.is_ok()"), "{body}");
        assert!(body.contains("engine::started_of(&machine).is_none()"), "a VM that isn't up answers at once");
        assert!(include_str!("../tab/compose.rs").contains("error == stacks::FETCHING_COMPOSE"));
        assert!(vm_away(NO_VM) && vm_away(VM_STOPPED) && !vm_away(NO_COMPOSE));
        assert!(include_str!("../tab/compose.rs").contains("stacks::live_runner_fetching(&chat)"));
    }

    /// live_runner's facts take the sandbox's own level, the one place that decides it.
    fn runner_level_source() -> &'static str {
        let source = include_str!("stacks.rs");
        &source[source.find("pub fn live_runner(").unwrap()..source.find("pub fn clear_live(").unwrap()]
    }

    #[test]
    fn a_stack_of_a_sandbox_set_to_linux_runs_in_its_box() {
        // A Windows PC with native walls; the chat chose Ubuntu, so level_for answers Vm.
        let ready = with_binaries("linux-choice");
        let vm = VmBox { podman_args: Vec::new(), podman: "podman.exe".into(), podman_env: vec![], container: "ducky-c1".into(), host_root: "C:/sb/c1".into(), box_root: "/sandbox".into() };
        let chosen = Facts { vm_box: Some(vm), ..facts(EngineOs::Windows, MachineState::Ready, walls::level::Level::Vm, &ready) };
        let picked = pick(&chosen, lima).unwrap();
        assert!(matches!(picked.isolation, Isolation::Box(_)), "the boxed runner, not the native walls");
        assert!(picked.linux_binary.ends_with("docker-compose"));
        assert!(picked.pc_binary.ends_with("docker-compose.exe"));
        let body = runner_level_source();
        assert!(body.contains("walls::level::level_for(chat)"), "the chat's own level");
        assert!(!body.contains("walls::level::level()"), "not the PC's");
    }

    #[test]
    fn a_stack_of_a_sandbox_with_no_choice_runs_as_before() {
        // No choice saved: level_for is the PC's level, so native walls still resolve in the walls.
        let ready = with_binaries("no-choice");
        let picked = pick(&facts(EngineOs::Windows, MachineState::Ready, walls::level::Level::Native("processcontainer"), &ready), lima).unwrap();
        assert!(matches!(picked.isolation, Isolation::Walls));
        // And a PC without native walls still boxes, as it did with level().
        let vm = VmBox { podman_args: Vec::new(), podman: "podman".into(), podman_env: vec![], container: "ducky-c2".into(), host_root: "/sb/c2".into(), box_root: "/sandbox".into() };
        let boxed = pick(&Facts { vm_box: Some(vm), ..facts(EngineOs::Windows, MachineState::Ready, walls::level::Level::Vm, &ready) }, lima).unwrap();
        assert!(matches!(boxed.isolation, Isolation::Box(_)));
        // One place decides: the level comes only from level_for, pick never reads it itself.
        let source = include_str!("stacks.rs");
        let pick_body = &source[source.find("pub fn pick(").unwrap()..source.find("fn block_on<").unwrap()];
        assert!(!pick_body.contains("level_for(") && !pick_body.contains("level::level()"));
        assert_eq!(runner_level_source().matches("level_for(").count(), 1);
    }

    struct Downs(Mutex<Vec<Vec<String>>>);
    impl Runner for Downs {
        fn resolve(&self, _file: &Path, _project: &str) -> Result<String, String> {
            Err("unused".into())
        }
        fn compose(&self, args: &[String], _stdin: Option<&[u8]>, _seconds: u64) -> Result<String, String> {
            self.0.lock().unwrap().push(args.to_vec());
            Ok(String::new())
        }
        fn volume_create(&self, _name: &str, _chat: &str, _stack: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn clear_live_keeps_named_volumes() {
        let chat = "chat-1";
        let volumes = Volumes::in_memory();
        volumes.declare(chat, "shop", volumes::Kind::Volume, &json!({"data": {}}), 1).unwrap();
        let stacks = Stacks::open(temp("clear")).unwrap();
        stacks.record_up(Stack { chat: chat.into(), name: "shop".into(), project: project_name(chat, "shop"), digest: String::new(), file: String::new(), services: vec!["db".into()] }).unwrap();

        // Not connected: answered, nothing touched.
        let off = clear_with::<Downs>(chat, Ok(&stacks), || Err(NO_VM.into()), &volumes, 5);
        assert_eq!(off["code"], "disconnected");
        assert_eq!(off["error"], NO_VM);
        assert_eq!(volumes.access(chat, "shop", "data").unwrap().state, volumes::State::Attached);
        assert!(stacks.get(chat, "shop").is_some());

        // Connected: the stack goes down without -v and its volume is retained.
        let done = clear_with(chat, Ok(&stacks), || Ok(Downs(Mutex::new(Vec::new()))), &volumes, 6);
        assert_eq!(done["taken_down"], json!(["shop"]), "{done}");
        assert_eq!(volumes.access(chat, "shop", "data").unwrap().state, volumes::State::Retained);
        assert!(stacks.get(chat, "shop").is_none());
        let source = include_str!("stacks.rs");
        assert!(source.contains("clear_with(chat, production(), || live_runner(chat), volumes, now_s)"));
    }

    /// walls vm-soak-idle: the clear of a sandbox with no stack built the live runner, whose box
    /// lookup brought a stopped VM up 31 minutes into the idle window.
    #[test]
    fn a_clear_with_no_stack_never_builds_the_runner() {
        let chat = "chat-no-stack";
        let volumes = Volumes::in_memory();
        let stacks = Stacks::open(temp("no-stack")).unwrap();
        // Another chat's stack is not this chat's to take down.
        stacks.record_up(Stack { chat: "chat-other".into(), name: "shop".into(), project: project_name("chat-other", "shop"), digest: String::new(), file: String::new(), services: vec!["db".into()] }).unwrap();
        let done = clear_with::<Downs>(chat, Ok(&stacks), || panic!("the runner wakes the VM: never built for a clear with no stack"), &volumes, 5);
        assert_eq!((&done["ok"], &done["taken_down"], &done["failed"]), (&json!(true), &json!([]), &json!([])), "{done}");
        assert!(stacks.get("chat-other", "shop").is_some(), "the other chat's stack stays");
        // With a stack of its own, the clear still needs the runner (and says so when it has none).
        stacks.record_up(Stack { chat: chat.into(), name: "web".into(), project: project_name(chat, "web"), digest: String::new(), file: String::new(), services: vec!["web".into()] }).unwrap();
        assert_eq!(clear_with::<Downs>(chat, Ok(&stacks), || Err(NO_VM.into()), &volumes, 6)["code"], "disconnected");
    }

    /// What taking down a chat's one stack on VM walls answers, with the machine's `state` and the
    /// `look` at its box as given.
    fn down_with(state: impl Fn() -> MachineState, look: impl Fn() -> Result<Option<VmBox>, String>) -> Value {
        let (chat, root) = ("chat-1", with_binaries("look"));
        let stacks = Stacks::open(temp("look-stacks")).unwrap();
        stacks.record_up(Stack { chat: chat.into(), name: "shop".into(), project: project_name(chat, "shop"), digest: String::new(), file: String::new(), services: vec!["db".into()] }).unwrap();
        let runner = || {
            let (state, vm_box) = look_for_box(state, look, Duration::from_millis(50), Duration::from_millis(1))?;
            pick(&Facts { vm_box, ..facts(EngineOs::Windows, state, walls::level::Level::Vm, &root) }, lima).map(|_| Downs(Mutex::new(Vec::new())))
        };
        let done = clear_with(chat, Ok(&stacks), runner, &Volumes::in_memory(), 5);
        assert_eq!(stacks.get(chat, "shop").is_none(), done["taken_down"] == json!(["shop"]), "{done}");
        done
    }

    fn a_box() -> Result<Option<VmBox>, String> {
        Ok(Some(VmBox { podman_args: Vec::new(), podman: "podman.exe".into(), podman_env: vec![], container: "ducky-chat-1".into(), host_root: "C:/sb/chat-1".into(), box_root: "/sandbox".into() }))
    }

    /// Windows fallback row, Dec 28 2026: a stack that ran was refused its down with "this
    /// sandbox's VM box isn't running yet", because one look at the box got no answer.
    #[test]
    fn a_stack_goes_down_when_the_first_look_at_its_box_fails() {
        let looks = std::cell::Cell::new(0);
        let second = || {
            looks.set(looks.get() + 1);
            if looks.get() == 1 { Err("connection refused".to_string()) } else { a_box() }
        };
        assert_eq!(down_with(|| MachineState::Ready, second)["taken_down"], json!(["shop"]));
        assert_eq!(looks.get(), 2);
        // The machine's own state got no answer once.
        let states = std::cell::Cell::new(0);
        let unclear_once = || {
            states.set(states.get() + 1);
            if states.get() == 1 { MachineState::Unknown } else { MachineState::Ready }
        };
        assert_eq!(down_with(unclear_once, a_box)["taken_down"], json!(["shop"]));
    }

    #[test]
    fn a_box_that_never_answers_is_refused_with_its_own_reason() {
        let looks = std::cell::Cell::new(0);
        let refused = down_with(|| MachineState::Ready, || {
            looks.set(looks.get() + 1);
            Err("The sandbox box could not be started: no space left on device".into())
        });
        assert_eq!((&refused["code"], &refused["error"]), (&json!("disconnected"), &json!("The sandbox box could not be started: no space left on device")));
        assert!(looks.get() > 1, "asked again before it is refused");
        // Really no box: the one case that says so. No answer from the machine is said as that.
        assert_eq!(down_with(|| MachineState::Ready, || Ok(None))["error"], NO_BOX);
        assert!(down_with(|| MachineState::Unknown, a_box)["error"].as_str().unwrap().starts_with(super::super::engine::NOT_ANSWERING));
    }

    #[test]
    fn taking_a_stack_down_never_starts_a_stopped_vm() {
        // A look at the box starts the machine (`vm::start_box`), so there is none.
        assert_eq!(down_with(|| MachineState::Stopped, || panic!("looked at the box of a stopped VM"))["error"], VM_STOPPED);
        // It stopped while it was asked again: no further look.
        let looks = std::cell::Cell::new(0);
        let state = || if looks.get() == 0 { MachineState::Ready } else { MachineState::Stopped };
        let stopped = down_with(state, || {
            looks.set(looks.get() + 1);
            Err("connection refused".into())
        });
        assert_eq!((&stopped["error"], looks.get()), (&json!(VM_STOPPED), 1));
        // The real runner asks this way, and only where a stack runs in a box.
        let body = runner_level_source();
        assert!(body.contains("look_for_box(|| engine.machine_state(), || super::box_or_why(&sandbox), BOX_ASK_FOR, BOX_ASK_EVERY)") && body.contains("Level::Vm && !os.lima()"), "{body}");
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::super::super::tools::agent_reads::{Event, Job, Resource};
    use super::*;

    const CHAT: &str = "chat-a";

    struct FakeFeed(Mutex<Vec<Resource>>);
    impl Feed for FakeFeed {
        fn resources(&self) -> Vec<Resource> {
            self.0.lock().unwrap().clone()
        }
        fn jobs(&self) -> Vec<Job> {
            Vec::new()
        }
        fn events(&self) -> Vec<Event> {
            Vec::new()
        }
    }

    #[test]
    fn up_is_asked_once_more_only_when_the_engine_found_no_resolv_conf() {
        struct Fails(Mutex<Vec<&'static str>>, Mutex<usize>);
        impl Runner for Fails {
            fn resolve(&self, _file: &Path, _project: &str) -> Result<String, String> {
                Err("unused".into())
            }
            fn compose(&self, _args: &[String], _stdin: Option<&[u8]>, _seconds: u64) -> Result<String, String> {
                *self.1.lock().unwrap() += 1;
                let mut left = self.0.lock().unwrap();
                if left.is_empty() {
                    Ok("up".into())
                } else {
                    Err(left.remove(0).into())
                }
            }
            fn volume_create(&self, _name: &str, _chat: &str, _stack: &str) -> Result<(), String> {
                Ok(())
            }
        }
        const GONE: &str = "Error response from daemon: failed to stat resolv.conf path: lstat /etc/resolv.conf: no such file or directory";
        let none = std::time::Duration::ZERO;
        let once = Fails(Mutex::new(vec![GONE]), Mutex::new(0));
        assert_eq!(up_once_more(&once, &[], b"", none), Ok("up".into()));
        assert_eq!(*once.1.lock().unwrap(), 2);
        // Still gone the second time: that failure is the answer, never a third try.
        let twice = Fails(Mutex::new(vec![GONE, GONE]), Mutex::new(0));
        assert_eq!(up_once_more(&twice, &[], b"", none), Err(GONE.into()));
        assert_eq!(*twice.1.lock().unwrap(), 2);
        // Any other failure is answered at once.
        let other = Fails(Mutex::new(vec!["bind: address already in use"]), Mutex::new(0));
        assert!(up_once_more(&other, &[], b"", none).is_err());
        assert_eq!(*other.1.lock().unwrap(), 1);
    }

    #[derive(Default)]
    struct FakeRunner {
        resolved: String,
        resolve_error: Option<String>,
        ps: String,
        logs: String,
        resolves: Mutex<Vec<PathBuf>>,
        calls: Mutex<Vec<(Vec<String>, Option<Vec<u8>>)>>,
    }

    impl Runner for FakeRunner {
        fn resolve(&self, file: &Path, _project: &str) -> Result<String, String> {
            self.resolves.lock().unwrap().push(file.to_path_buf());
            match &self.resolve_error {
                Some(why) => Err(why.clone()),
                None => Ok(self.resolved.clone()),
            }
        }
        fn compose(&self, args: &[String], stdin: Option<&[u8]>, _seconds: u64) -> Result<String, String> {
            self.calls.lock().unwrap().push((args.to_vec(), stdin.map(<[u8]>::to_vec)));
            Ok(if args.iter().any(|a| a == "ps") { self.ps.clone() } else if args.iter().any(|a| a == "logs") { self.logs.clone() } else { String::new() })
        }
        fn volume_create(&self, name: &str, chat: &str, stack: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push((volume_create_args(name, chat, stack), None));
            Ok(())
        }
    }

    impl FakeRunner {
        fn calls(&self) -> Vec<(Vec<String>, Option<Vec<u8>>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    /// The registry side: `missing` is what the VM lacks, `refuse` an image no run may use.
    #[derive(Default)]
    struct FakeImages {
        missing: Vec<String>,
        refuse: Option<String>,
        pull_fails: Option<String>,
        pulled: Mutex<Vec<Vec<String>>>,
    }

    impl Images for FakeImages {
        fn missing(&self, images: &[String]) -> Result<Vec<String>, String> {
            match &self.refuse {
                Some(why) => Err(why.clone()),
                None => Ok(images.iter().filter(|i| self.missing.contains(i)).cloned().collect()),
            }
        }
        fn pull(&self, images: &[String]) -> Result<(), String> {
            self.pulled.lock().unwrap().push(images.to_vec());
            self.pull_fails.clone().map_or(Ok(()), Err)
        }
    }

    struct World {
        images: FakeImages,
        sandbox: PathBuf,
        feed: FakeFeed,
        previews: Previews,
        volumes: Volumes,
        stacks: Stacks,
        me: Caller,
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-stacks-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("sandbox").join("work")).unwrap();
        std::fs::write(dir.join("sandbox").join("work").join("compose.yaml"), "services: {}\n").unwrap();
        dir
    }

    fn world(tag: &str) -> World {
        let dir = scratch(tag);
        World {
            images: FakeImages::default(),
            sandbox: dir.join("sandbox"),
            feed: FakeFeed(Mutex::new(Vec::new())),
            previews: Previews::default(),
            volumes: Volumes::in_memory(),
            stacks: Stacks::open(dir.join("state")).unwrap(),
            me: Caller { chat: CHAT.into(), project: "p".into() },
        }
    }

    fn ctx<'a>(w: &'a World, runner: &'a FakeRunner, caps: CapsLevel) -> Ctx<'a> {
        Ctx { me: &w.me, sandbox: &w.sandbox, feed: &w.feed, previews: &w.previews, volumes: &w.volumes, stacks: &w.stacks, runner, images: &w.images, caps, cap_mb: 512, now_ms: 1_000_000 }
    }

    /// `config --format json` of a web, api and db stack.
    fn shop() -> String {
        let p = project_name(CHAT, "shop");
        json!({
            "name": p,
            "services": {
                "web": {"image": "nginx:1.27", "ports": [{"mode": "ingress", "target": 80, "published": "8080", "protocol": "tcp"}]},
                "api": {"image": "ducky-1234/api:latest", "build": {"context": "."}, "depends_on": {"db": {"condition": "service_started", "required": true}}},
                "db": {"image": "postgres:16", "mem_limit": "268435456", "volumes": [{"type": "volume", "source": "data", "target": "/var/lib/postgresql/data", "volume": {}}]},
            },
            "volumes": {"data": {"name": format!("{p}_data")}},
        })
        .to_string()
    }

    fn runner() -> FakeRunner {
        FakeRunner { resolved: shop(), ..FakeRunner::default() }
    }

    fn up(w: &World, r: &FakeRunner) -> Value {
        let first = stack_up(&ctx(w, r, CapsLevel::Total), "work/compose.yaml", "shop", "");
        assert_eq!(first["ok"], true, "{first}");
        let revision = first["revision"].as_str().unwrap().to_string();
        stack_up(&ctx(w, r, CapsLevel::Total), "work/compose.yaml", "shop", &revision)
    }

    /// The networks the compose `up` was handed.
    fn ran_networks(r: &FakeRunner) -> Value {
        let calls = r.calls();
        let (_, stdin) = calls.iter().rev().find(|(args, _)| args.contains(&"up".to_string())).expect("an up ran");
        serde_json::from_slice::<Value>(stdin.as_ref().unwrap()).unwrap()["networks"].clone()
    }

    #[test]
    fn a_stack_joins_only_the_shared_networks_its_chat_is_seated_on() {
        let remember = |w: &World| crate::sandbox::paths::record(&w.sandbox, "network", json!({"action": "join", "name": "team-dev"}));
        // A manifest line alone (a copied sandbox): the stack is not put on the network.
        let copied = world("net-copied");
        remember(&copied);
        let r = runner();
        assert_eq!(up(&copied, &r)["ok"], true);
        assert!(ran_networks(&r).get("ducky-net-team-dev").is_none(), "{}", ran_networks(&r));
        // Remembered and seated: it is.
        let seated = world("net-seated");
        remember(&seated);
        let seats: networks::Seats = [("team-dev".to_string(), [(CHAT.to_string(), networks::Seat::default())].into_iter().collect())].into_iter().collect();
        std::fs::write(networks::Ledger::beside(&seated.sandbox).path, serde_json::to_vec(&seats).unwrap()).unwrap();
        let r = runner();
        assert_eq!(up(&seated, &r)["ok"], true);
        assert_eq!(ran_networks(&r)["ducky-net-team-dev"], json!({"external": true, "name": "ducky-net-team-dev"}));
    }

    #[test]
    fn every_service_carries_its_chat_and_clear_takes_only_that_chats_stacks() {
        let w = world("owner");
        let r = runner();
        assert_eq!(up(&w, &r)["ok"], true);
        // The checked copy compose ran: each service labelled with the chat that started it.
        let calls = r.calls();
        let (_, stdin) = calls.iter().find(|(args, _)| args.contains(&"up".to_string())).unwrap();
        let ran: Value = serde_json::from_slice(stdin.as_ref().unwrap()).unwrap();
        for service in ["web", "api", "db"] {
            assert_eq!(ran["services"][service]["labels"]["ducky.chat"], CHAT, "{service}");
        }
        assert!(w.stacks.owners().contains(&(project_name(CHAT, "shop"), CHAT.to_string())));
        // Another chat's stack is never taken by this chat's clear.
        let other = Stack { chat: "chat-b".into(), name: "shop".into(), project: project_name("chat-b", "shop"), digest: String::new(), file: String::new(), services: vec!["web".into()] };
        w.stacks.record_up(other).unwrap();
        let cleared = clear(CHAT, &w.stacks, &w.volumes, &r, 5);
        assert_eq!(cleared["removed"], json!(["stack shop (3 containers)"]), "{cleared}");
        assert!(w.stacks.mine(CHAT).is_empty());
        assert_eq!(w.stacks.mine("chat-b").len(), 1, "chat-b's stack stays");
    }

    #[test]
    fn each_named_volume_is_made_with_its_owner_before_up() {
        let w = world("volume");
        let r = runner();
        assert_eq!(up(&w, &r)["ok"], true);
        let calls = r.calls();
        let engine = volumes::engine_name(&VolumeKey { chat: CHAT.into(), project: "shop".into(), name: "data".into() });
        let made = calls.iter().position(|(args, _)| *args == volume_create_args(&engine, CHAT, "shop")).expect("the volume is made");
        let ran = calls.iter().position(|(args, _)| args.contains(&"up".to_string())).unwrap();
        assert!(made < ran, "made before up: {calls:?}");
        // The checked copy names it external, so compose uses that one and makes none itself.
        let ran: Value = serde_json::from_slice(calls[ran].1.as_ref().unwrap()).unwrap();
        assert_eq!(ran["volumes"]["data"], json!({"external": true, "name": engine}));
        assert!(volume_create_args(&engine, CHAT, "shop").windows(2).any(|p| p == ["--label".to_string(), format!("ducky.chat={CHAT}")]));
        assert_eq!(external_volumes(&json!({"volumes": {"x": {"external": true, "name": "someone-elses"}}})), Vec::<String>::new(), "only Ducky's own names");
    }

    /// A stack that binds `work/<folder>` (compose's resolved, absolute spelling).
    fn binding(w: &World, folder: &str) -> FakeRunner {
        let source = w.sandbox.join("work").join(folder).to_string_lossy().into_owned();
        let model = json!({"name": project_name(CHAT, "shop"), "services": {"web": {"image": "nginx:1.27", "volumes": [{"type": "bind", "source": source, "target": "/x"}]}}});
        FakeRunner { resolved: model.to_string(), ..FakeRunner::default() }
    }

    #[test]
    fn a_missing_image_is_named_at_the_check_and_pulled_before_up() {
        let w = World { images: FakeImages { missing: vec!["postgres:16".into()], ..FakeImages::default() }, ..world("pull") };
        let r = runner();
        let first = stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "");
        assert_eq!(first["pulls"], json!(["postgres:16"]), "{first}");
        assert!(w.images.pulled.lock().unwrap().is_empty(), "the check pulls nothing");
        let out = stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", first["revision"].as_str().unwrap());
        assert_eq!(out["ok"], true, "{out}");
        let pulled = w.images.pulled.lock().unwrap().clone();
        assert_eq!(pulled.len(), 1, "one pull, before up: {pulled:?}");
        let mut got = pulled[0].clone();
        got.sort();
        assert_eq!(got, ["ducky-1234/api:latest", "nginx:1.27", "postgres:16"], "every service's image");
        // An image no run may use: the check refuses, nothing is held or run.
        let refused = World { images: FakeImages { refuse: Some("registry.example/private/x is private".into()), ..FakeImages::default() }, ..world("pull-refused") };
        let r = runner();
        let out = stack_up(&ctx(&refused, &r, CapsLevel::Total), "work/compose.yaml", "shop", "");
        assert_eq!((&out["code"], &out["error"]), (&json!("image_refused"), &json!("registry.example/private/x is private")), "{out}");
        // A pull that fails at confirm: no `up`.
        let failing = World { images: FakeImages { pull_fails: Some("offline".into()), ..FakeImages::default() }, ..world("pull-fails") };
        let r = runner();
        let first = stack_up(&ctx(&failing, &r, CapsLevel::Total), "work/compose.yaml", "shop", "");
        let out = stack_up(&ctx(&failing, &r, CapsLevel::Total), "work/compose.yaml", "shop", first["revision"].as_str().unwrap());
        assert_eq!((&out["code"], &out["error"]), (&json!("pull_failed"), &json!("offline")), "{out}");
        assert!(!r.calls().iter().any(|(args, _)| args.contains(&"up".to_string())), "no up after a failed pull");
    }

    #[test]
    fn a_link_put_where_a_checked_bind_was_is_refused_at_confirm() {
        let w = world("relink");
        let away = std::env::temp_dir().join(format!("ducky-stacks-away-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&away).unwrap();
        // A plain folder inside the sandbox passes both calls.
        std::fs::create_dir_all(w.sandbox.join("work").join("data")).unwrap();
        let plain = binding(&w, "data");
        assert_eq!(up(&w, &plain)["ok"], true);
        // The check passes (`late` doesn't exist yet), then the sandbox's code links it outside.
        let r = binding(&w, "late");
        let first = stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "");
        assert_eq!(first["ok"], true, "{first}");
        crate::sandbox::paths::tests::link_folder(&away, &w.sandbox.join("work").join("late"));
        let confirm = stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", first["revision"].as_str().unwrap());
        assert_eq!(confirm["code"], "not_allowed", "{confirm}");
        assert!(confirm["error"].as_str().unwrap().starts_with("volume outside the sandbox"), "{confirm}");
        assert!(r.calls().is_empty(), "nothing ran");
        // A link there before the check is refused at the check.
        let again = stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "");
        assert_eq!(again["code"], "not_allowed", "{again}");
        let _ = std::fs::remove_dir(w.sandbox.join("work").join("late"));
        let _ = std::fs::remove_dir_all(&away);
    }

    /// The script itself, with a `chcon` that answers as SELinux's and as one without SELinux.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stacks_file_gets_the_label_a_container_may_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ducky-chcon-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (fake, log) = (dir.join("chcon"), dir.join("log"));
        std::fs::write(&fake, "#!/bin/sh\necho \"$1 $2\" > \"$CHCON_LOG\"\nexit \"$CHCON_EXIT\"\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let folder = format!("ducky-test-{}", crate::api::uuid4());
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default());
        for exit in ["0", "1"] {
            let mut child = Command::new("sh")
                .args(["-c", PUT_FILE, "ducky", &folder, "secrets-1", "5"])
                .env("PATH", &path)
                .env("CHCON_LOG", &log)
                .env("CHCON_EXIT", exit)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(b"value").unwrap();
            assert!(child.wait().unwrap().success(), "chcon answered {exit}");
            assert_eq!(std::fs::read_to_string(&log).unwrap().trim(), "-t container_file_t");
            assert_eq!(std::fs::read_to_string(format!("/dev/shm/{folder}/secrets-1")).unwrap(), "value");
        }
        let _ = std::fs::remove_dir_all(format!("/dev/shm/{folder}"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_walls_arm_keeps_its_letter_until_config_returns() {
        // The guard the wrapper hands back is what runs: its folder (the letter spelling) as given.
        let lettered = PathBuf::from("S:\\work");
        let wrapper = |program: &Path, args: &[String], _real: &Path| -> Result<walls::wrapper::Walled<Command>, String> { Ok(walls::wrapper::command_from(program, args, &lettered, None)) };
        let base = vec![("DOCKER_HOST".to_string(), "npipe:////./pipe/x".to_string()), ("PATH".to_string(), "C:/bin".to_string())];
        let file = Path::new("C:/sb/c1/work/compose.yaml");
        let (resolved, stdin) = resolve_command_with(&Isolation::Walls, Path::new("C:/tools/docker-compose.exe"), Path::new("dc"), &base, Path::new("C:/sb/c1"), file, "ducky-x-shop", &wrapper).unwrap();
        assert!(matches!(resolved, Resolved::Walled(_)), "the lease guard is kept, not unwrapped");
        assert_eq!(stdin, None);
        assert_eq!(resolved.get_current_dir(), Some(lettered.as_path()), "no real-path folder over the letter");
        let args: Vec<String> = resolved.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["-p", "ducky-x-shop", "-f", "compose.yaml", "config", "--format", "json"], "the file by name from the lettered folder");
        assert!(resolved.get_envs().any(|(k, v)| k == "DOCKER_HOST" && v.is_none()), "the API address is removed, nothing set");

        // Live::resolve hands the guard to `resolved`, which holds it until run_blocking has returned.
        let source = include_str!("stacks.rs");
        assert!(source.contains(concat!("self.resolved(", "resolve_command(&self.isolation")));
        let body = &source[source.find("    fn resolved(&self, ").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let (run, dropped) = (body.find("run_blocking(&mut resolved").unwrap(), body.find("drop(resolved)").unwrap());
        assert!(run < dropped, "{body}");
        let walls_arm = &source[source.find("Isolation::Walls => {").unwrap()..source.find("Isolation::Box(vm) => {").unwrap()];
        assert!(walls_arm.contains("Resolved::Walled(walled)") && walls_arm.contains("compose::config("));
        assert!(!walls_arm.contains(".current_dir(") && !walls_arm.contains("env_clear") && !walls_arm.contains(".envs("));
        assert!(source.contains("walls::wrapper::command(program, args, cwd)"), "production uses the walls' wrapper");
    }

    #[test]
    fn no_letter_resolves_nothing() {
        let refuse = |_: &Path, _: &[String], _: &Path| -> Result<walls::wrapper::Walled<Command>, String> { Err(format!("{}: every letter is in use.", walls::drives::NO_LETTER)) };
        let got = resolve_command_with(&Isolation::Walls, Path::new("dc.exe"), Path::new("dc"), &[], Path::new("C:/sb/c1"), Path::new("C:/sb/c1/work/compose.yaml"), "p", &refuse);
        let error = got.err().expect("refused");
        assert!(error.starts_with(walls::drives::NO_LETTER), "{error}");
        // stack_up answers it as the resolve error; nothing is checked, stored or run.
        let w = world("letter");
        let r = FakeRunner { resolve_error: Some(error), ..FakeRunner::default() };
        let answer = stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "");
        assert_eq!(answer["code"], "invalid_file");
        assert!(answer["error"].as_str().unwrap().contains(walls::drives::NO_LETTER));
        assert!(r.calls().is_empty());
        assert!(w.stacks.lock().pending.is_empty());
    }

    #[test]
    fn the_box_and_lima_arms_are_unchanged() {
        let vm = VmBox { podman_args: Vec::new(), podman: "podman".into(), podman_env: vec![], container: "ducky-c1".into(), host_root: PathBuf::from("/sb/c1"), box_root: "/sandbox".into() };
        let base = vec![("DOCKER_HOST".to_string(), "unix:///elsewhere.sock".to_string())];
        let file = Path::new("/sb/c1/work/compose.yaml");
        let (command, stdin) = resolve_command(&Isolation::Box(vm), Path::new("dc"), Path::new("/tools/linux/docker-compose"), &base, Path::new("/sb/c1"), file, "ducky-x-shop").unwrap();
        assert!(matches!(command, Resolved::Plain(_)));
        let args: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(&args[..5], &["exec", "-i", "-w", "/sandbox/work", "ducky-c1"]);
        assert_eq!(args[9], "", "the binary's size: no such file here");
        assert_eq!(&args[10..], &["-p", "ducky-x-shop", "-f", "/sandbox/work/compose.yaml", "config", "--format", "json"], "the box's view of the file");
        assert_eq!(stdin, Some(PathBuf::from("/tools/linux/docker-compose")));
        assert!(!command.get_envs().any(|(k, _)| k == "DOCKER_HOST"));

        let guest = Guest::Lima { limactl: "/t/limactl".into(), lima_home: "/h/.ducky-lima".into(), instance: "ducky".into() };
        let (command, _) = resolve_command(&Isolation::Lima(guest), Path::new("dc"), Path::new("dc-linux"), &base, Path::new("/sb/c1"), file, "p").unwrap();
        assert!(matches!(command, Resolved::Plain(_)));
        let args: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(&args[..2], &["shell", "ducky"]);
        assert!(!args.iter().any(|a| a.contains("DOCKER_HOST")), "config never gets the API address");
        assert!(!command.get_envs().any(|(k, _)| k == "DOCKER_HOST"));
    }

    /// The box's `config` with half of the binary (the connection dropped): refused in words, never
    /// run, and nothing of it stays in the way of the next one.
    #[cfg(unix)]
    #[test]
    fn half_a_compose_never_runs_in_the_box() {
        let dir = std::env::temp_dir().join(format!("ducky-half-box-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = "#!/bin/sh\necho \"ran $*\"\n";
        let (all, half) = (dir.join("all"), dir.join("half"));
        std::fs::write(&all, program).unwrap();
        std::fs::write(&half, &program[..14]).unwrap();
        assert!(BOX_CONFIG.contains(&format!("f=/tmp/ducky-compose-{};", compose::COMPOSE_VERSION)));
        assert!(compose::LOCAL_ONLY.iter().all(|(key, value)| BOX_CONFIG.contains(&format!("{key}={value}"))));
        let script = BOX_CONFIG.replace(&format!("/tmp/ducky-compose-{}", compose::COMPOSE_VERSION), &dir.join("compose").to_string_lossy());
        let run = |binary: &Path, size: &str| run_blocking(Command::new("sh").args(["-c", &script, "compose", size, "-p", "shop", "config"]), Input::File(binary.to_path_buf()), 20);
        let size = program.len().to_string();
        assert_eq!(run(&half, &size).unwrap_err(), "only a part of docker-compose arrived");
        assert!(!dir.join("compose").exists());
        assert_eq!(run(&all, &size).unwrap(), "ran -p shop config\n");
        assert_eq!(run(&all, "").unwrap(), "ran -p shop config\n", "a size nobody knows is not checked");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3, "no part file stays");
        // Killed by the system: it says nothing, the answer still has a reason.
        let why = run_blocking(Command::new("sh").args(["-c", "kill -9 $$"]), Input::Nothing, 20).unwrap_err();
        assert!(why.starts_with("docker-compose ended without a word (signal: 9"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_compose_file_in_a_box_sandbox_reaches_the_box_in_its_own_case() {
        // The Windows CI runner: the checked path came back in one case and the box arm said
        // "outside the VM sandbox's folder". Its sandbox folder, spelled through temp_dir
        // (`RUNNER~1` there), and a file whose names have capitals.
        let sandbox = std::env::temp_dir().join(format!("ducky-box-case-{}", std::process::id())).join("Chat-1");
        std::fs::create_dir_all(sandbox.join("Work")).unwrap();
        std::fs::write(sandbox.join("Work").join("Compose.yaml"), "services: {}\n").unwrap();
        let typed = if cfg!(windows) { "work/compose.yaml" } else { "Work/Compose.yaml" };
        let file = inside_sandbox(&sandbox, typed).unwrap();
        let vm = VmBox { podman_args: Vec::new(), podman: "podman".into(), podman_env: vec![], container: "ducky-c1".into(), host_root: sandbox.clone(), box_root: "/sandbox".into() };
        let (command, _) = resolve_command(&Isolation::Box(vm), Path::new("dc"), Path::new("/tools/linux/docker-compose"), &[], &sandbox, &file, "p").unwrap();
        let args: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(&args[..4], &["exec", "-i", "-w", "/sandbox/Work"], "{args:?}");
        assert!(args.windows(2).any(|w| w == ["-f", "/sandbox/Work/Compose.yaml"]), "the names as on disk: {args:?}");
        // A file outside is still refused before anything runs.
        assert!(inside_sandbox(&sandbox, "../Other/Compose.yaml").is_err());
        let _ = std::fs::remove_dir_all(sandbox.parent().unwrap());
    }

    #[test]
    fn a_box_resolved_bind_is_checked_as_its_pc_path() {
        // The box path (T1, 6 cases): `config` ran in the box, so its binds said
        // `/sandbox/work/…`, and the inside check compared that with the PC folder.
        let base = std::env::temp_dir().join(format!("ducky-box-bind-{}", std::process::id()));
        let sandbox = base.join("chat-1");
        std::fs::create_dir_all(sandbox.join("work").join("fx-main").join("api")).unwrap();
        std::fs::create_dir_all(base.join("chat-2").join("work")).unwrap();
        let vm = VmBox { podman_args: Vec::new(), podman: "podman".into(), podman_env: vec![], container: "ducky-c1".into(), host_root: sandbox.clone(), box_root: "/sandbox".into() };
        let model = |source: &str| json!({"name": "p", "services": {"api": {"image": "busybox", "volumes": [{"type": "bind", "source": source, "target": "/data"}]}}});
        let boxed = |source: &str| -> Value { serde_json::from_str(&pc_view(&vm, &model(source).to_string()).unwrap()).unwrap() };
        let inside = boxed("/sandbox/work/fx-main/api");
        let checked = stack_check::check_compose(&inside, &sandbox, &[]).expect("a bind inside the box sandbox is accepted");
        let pc = sandbox.join("work").join("fx-main").join("api");
        assert_eq!(checked["services"]["api"]["volumes"][0]["source"], crate::sandbox::vm::paths::machine_path(&norm(&pc).to_string_lossy()).unwrap(), "written as the machine sees the PC folder");
        assert_eq!(checked["services"]["api"]["volumes"][0]["target"], "/data", "the container's side is untouched");
        assert_eq!(stack_check::host_binds(&inside, &sandbox).unwrap(), vec![norm(&pc).to_string_lossy().into_owned()]);
        // Still refused in the box's form: a climb out, a neighbour chat, a path elsewhere.
        let neighbour = base.join("chat-2").join("work").to_string_lossy().into_owned();
        for outside in ["/sandbox/../chat-2/work", "/sandbox/work/../../chat-2/work", "/etc", neighbour.as_str()] {
            let err = stack_check::check_compose(&boxed(outside), &sandbox, &[]).unwrap_err();
            assert!(err.starts_with("volume outside the sandbox"), "{outside}: {err}");
        }
        // A named volume and the container targets are left alone; a native model needs no view.
        let named = json!({"name": "p", "services": {"api": {"image": "busybox", "volumes": [{"type": "volume", "source": "data", "target": "/sandbox/x"}]}}});
        assert_eq!(serde_json::from_str::<Value>(&pc_view(&vm, &named.to_string()).unwrap()).unwrap(), named);
        let native = model(&pc.to_string_lossy());
        assert!(stack_check::check_compose(&native, &sandbox, &[]).is_ok(), "native walls resolve PC paths, checked as before");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_checked_copy_runs_unchanged_never_the_agents_file() {
        let w = world("copy");
        let r = runner();
        let first = stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "");
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(r.resolves.lock().unwrap()[0], super::super::super::paths::resolved(&w.sandbox.join("work/compose.yaml")));
        // The agent rewrites its file after the check: nothing changes.
        std::fs::write(w.sandbox.join("work/compose.yaml"), "services: {evil: {privileged: true}}").unwrap();
        let revision = first["revision"].as_str().unwrap();
        let done = stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", revision);
        assert_eq!(done["ok"], true, "{done}");
        let calls = r.calls();
        let (args, stdin) = calls.iter().find(|(args, _)| args.contains(&"up".to_string())).unwrap();
        assert!(args.windows(2).any(|pair| pair == ["-f", "-"]), "fed on stdin: {args:?}");
        for flag in ["--no-build", "--pull", "never", "-d"] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
        let model: Value = serde_json::from_slice(stdin.as_ref().unwrap()).unwrap();
        assert!(model["services"].get("evil").is_none());
        assert_eq!(model["services"]["web"]["ports"][0]["host_ip"], "127.0.0.1", "S7.4's checked copy");
        assert!(model["services"]["api"].get("build").is_none(), "no implicit build");
        assert_eq!(model["services"]["api"]["pull_policy"], "never");
        let engine = volumes::engine_name(&VolumeKey { chat: CHAT.into(), project: "shop".into(), name: "data".into() });
        assert_eq!(model["volumes"]["data"], json!({"external": true, "name": engine}));

        // A checked copy that changed on disk is refused.
        let w2 = world("tamper");
        let first = stack_up(&ctx(&w2, &r, CapsLevel::Total), "work/compose.yaml", "shop", "");
        let digest = w2.stacks.lock().pending.values().next().unwrap().stack.digest.clone();
        let path = w2.stacks.checked_path(&digest);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&path, perms).unwrap();
        std::fs::write(&path, "{\"services\":{}}").unwrap();
        let refused = stack_up(&ctx(&w2, &r, CapsLevel::Total), "work/compose.yaml", "shop", first["revision"].as_str().unwrap());
        assert_eq!(refused["code"], "checked_copy_changed");
    }

    /// Answers `ps` with one set of containers before an `up` and another after it.
    struct Replaces {
        inner: FakeRunner,
        rows: [&'static str; 2],
    }
    impl Runner for Replaces {
        fn resolve(&self, file: &Path, project: &str) -> Result<String, String> {
            self.inner.resolve(file, project)
        }
        fn compose(&self, args: &[String], stdin: Option<&[u8]>, seconds: u64) -> Result<String, String> {
            let ups = self.inner.calls().iter().filter(|(args, _)| args.contains(&"up".to_string())).count();
            let said = self.inner.compose(args, stdin, seconds)?;
            Ok(if args.iter().any(|a| a == "ps") { self.rows[ups.min(1)].to_string() } else { said })
        }
        fn volume_create(&self, name: &str, chat: &str, stack: &str) -> Result<(), String> {
            self.inner.volume_create(name, chat, stack)
        }
    }

    #[test]
    fn a_stack_of_an_earlier_compose_comes_up_with_its_volume_and_says_what_was_made_again() {
        let mut w = world("new-compose");
        // The ledger as an older Ducky left it: the stack is up, and no word of its Compose.
        let stack = Stack { chat: CHAT.into(), name: "shop".into(), project: project_name(CHAT, "shop"), digest: String::new(), file: String::new(), services: vec!["web".into(), "db".into()] };
        let root = w.stacks.root.clone();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("stacks.json"), json!({"up": {(key(CHAT, "shop")): stack}}).to_string()).unwrap();
        w.stacks = Stacks::open(&root).unwrap();
        w.stacks.record_up(w.stacks.get(CHAT, "shop").unwrap()).unwrap();
        assert!(w.stacks.last_up_by_another_compose(CHAT, "shop"), "one service started again is not the whole stack");
        let start = || {
            let r = Replaces { inner: runner(), rows: ["{\"ID\":\"a1\",\"Service\":\"web\"}\n{\"ID\":\"b1\",\"Service\":\"db\"}\n{\"ID\":\"c1\",\"Service\":\"gone\"}", "{\"ID\":\"a2\",\"Service\":\"web\"}\n{\"ID\":\"b1\",\"Service\":\"db\"}"] };
            let plain = FakeRunner::default();
            let with = || Ctx { runner: &r, ..ctx(&w, &plain, CapsLevel::Total) };
            let first = stack_up(&with(), "work/compose.yaml", "shop", "");
            let done = stack_up(&with(), "work/compose.yaml", "shop", first["revision"].as_str().unwrap());
            assert_eq!(done["ok"], true, "{done}");
            (first, done, r.inner.calls())
        };
        let says = |answer: &Value, what: &str| answer["notes"].as_array().unwrap().iter().any(|note| note.as_str().unwrap().contains(what));
        let (first, done, calls) = start();
        assert!(says(&first, "started by an earlier Docker Compose"), "{first}");
        assert!(says(&done, &format!("Docker Compose {}: web. The data", compose::COMPOSE_VERSION)), "{done}");
        // The volume is the stack's own as before: made only if it is not there, never by Compose.
        let engine = volumes::engine_name(&VolumeKey { chat: CHAT.into(), project: "shop".into(), name: "data".into() });
        assert!(calls.iter().any(|(args, _)| *args == volume_create_args(&engine, CHAT, "shop")));
        assert!(!calls.iter().any(|(args, _)| args.iter().any(|a| a == "down" || a == "-v" || a == "-V")), "{calls:?}");
        // From then on it is this Compose's own.
        let (first, done, _) = start();
        assert!(!says(&first, "earlier Docker Compose") && !says(&done, "Made again"), "{first} {done}");
        let again = Stacks::open(&w.stacks.root).unwrap();
        assert!(!again.last_up_by_another_compose(CHAT, "shop"), "kept over a restart");
        again.forget(CHAT, "shop").unwrap();
        assert!(!again.last_up_by_another_compose(CHAT, "shop"), "a stack that is down is nobody's");
        // One the Compose page starts first is this Compose's too.
        again.record_up(Stack { chat: CHAT.into(), name: "page".into(), project: project_name(CHAT, "page"), digest: String::new(), file: String::new(), services: vec![] }).unwrap();
        assert!(!again.last_up_by_another_compose(CHAT, "page"));
    }

    #[test]
    fn an_agents_start_is_a_revision_and_the_same_copy_again_is_not() {
        use crate::sandbox::services;
        let w = world("revisions");
        let kept = || services::list(&w.stacks.root.join("previews"), CHAT, "shop");
        let r = runner();
        // A check starts nothing, so it is no revision.
        assert_eq!(stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "")["ok"], true);
        assert!(kept().is_empty());
        let done = up(&w, &r);
        assert_eq!(done["ok"], true, "{done}");
        let first = kept();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, done["revision"].as_str().unwrap());
        assert!(first[0].applied.is_some() && first[0].checked["services"]["web"]["image"] == "nginx:1.27", "{:?}", first[0]);
        assert_eq!(up(&w, &r)["ok"], true);
        assert_eq!(kept().len(), 1, "nothing changed");
        let newer = FakeRunner { resolved: shop().replace("nginx:1.27", "nginx:1.28"), ..FakeRunner::default() };
        assert_eq!(up(&w, &newer)["ok"], true);
        let both = kept();
        assert_eq!(both.iter().map(|r| r.checked["services"]["web"]["image"].as_str().unwrap()).collect::<Vec<_>>(), ["nginx:1.27", "nginx:1.28"], "in their order within one second");
        assert!(services::list(&w.stacks.root.join("previews"), "chat-b", "shop").is_empty());
    }

    #[test]
    fn an_invalid_file_is_refused() {
        let w = world("file");
        let r = runner();
        for bad in ["../other/compose.yaml", "/etc/compose.yaml", "C:/x/compose.yaml", "", "work/missing.yaml"] {
            assert_eq!(stack_up(&ctx(&w, &r, CapsLevel::Total), bad, "shop", "")["code"], "bad_file", "{bad}");
        }
        let broken = FakeRunner { resolve_error: Some("yaml: line 3: mapping values are not allowed".into()), ..FakeRunner::default() };
        assert_eq!(stack_up(&ctx(&w, &broken, CapsLevel::Total), "work/compose.yaml", "shop", "")["code"], "invalid_file");
        let privileged = FakeRunner { resolved: json!({"name": project_name(CHAT, "shop"), "services": {"x": {"image": "a", "privileged": true}}}).to_string(), ..FakeRunner::default() };
        let refused = stack_up(&ctx(&w, &privileged, CapsLevel::Total), "work/compose.yaml", "shop", "");
        assert_eq!(refused["code"], "not_allowed");
        assert!(refused["error"].as_str().unwrap().contains("privileged"));
        let builds = FakeRunner { resolved: json!({"name": "x", "services": {"x": {"build": {"context": "."}}}}).to_string(), ..FakeRunner::default() };
        assert_eq!(stack_up(&ctx(&w, &builds, CapsLevel::Total), "work/compose.yaml", "x", "")["code"], "needs_build");
        assert!(r.calls().is_empty(), "nothing ran");
    }

    #[test]
    fn an_invalid_name_is_refused() {
        for good in ["shop", "a", "web-2", "0x", &"a".repeat(31)] {
            assert!(stack_name_ok(good), "{good}");
        }
        for bad in ["", "-shop", "Shop", "shop_db", "shop.db", "a/b", &"a".repeat(32), "shop "] {
            assert!(!stack_name_ok(bad), "{bad}");
        }
        let w = world("name");
        let r = runner();
        assert_eq!(stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "My Shop", "")["code"], "bad_name");
        assert_ne!(project_name("chat-a", "shop"), project_name("chat-b", "shop"));
    }

    #[test]
    fn a_fifth_stack_is_refused() {
        let w = world("five");
        let r = runner();
        for n in 0..MAX_STACKS {
            let name = format!("s{n}");
            w.stacks.record_up(Stack { chat: CHAT.into(), project: project_name(CHAT, &name), name, digest: String::new(), file: String::new(), services: vec![] }).unwrap();
        }
        assert_eq!(stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "")["code"], "too_many_stacks");
        // Re-applying one of the four is not a fifth.
        let again = FakeRunner { resolved: shop().replace(&project_name(CHAT, "shop"), &project_name(CHAT, "s0")), ..FakeRunner::default() };
        assert_eq!(stack_up(&ctx(&w, &again, CapsLevel::Total), "work/compose.yaml", "s0", "")["ok"], true);
    }

    #[test]
    fn data_is_kept_on_down_and_clear() {
        let w = world("data");
        let r = runner();
        assert_eq!(up(&w, &r)["ok"], true);
        let data = w.volumes.access(CHAT, "shop", "data").unwrap();
        assert!(!data.mounts.is_empty());
        let down = stack_down(&ctx(&w, &r, CapsLevel::Total), "shop");
        assert_eq!(down["ok"], true, "{down}");
        assert_eq!(down["kept_volumes"], json!(["data"]));
        let calls = r.calls();
        let (args, _) = calls.iter().find(|(args, _)| args.contains(&"down".to_string())).unwrap();
        assert!(!args.iter().any(|a| a == "-v" || a == "--volumes" || a == "--rmi"), "{args:?}");
        assert!(w.volumes.access(CHAT, "shop", "data").is_ok(), "data stays attached to the project");
        assert!(w.stacks.get(CHAT, "shop").is_none());

        // clear: only verified owned stacks go, volumes are retained.
        assert_eq!(up(&w, &r)["ok"], true);
        let forged = Stack { chat: CHAT.into(), name: "other".into(), project: "someone-elses-project".into(), digest: String::new(), file: String::new(), services: vec![] };
        w.stacks.record_up(forged).unwrap();
        let before = r.calls().len();
        let cleared = clear(CHAT, &w.stacks, &w.volumes, &r, 5);
        assert_eq!(cleared["taken_down"], json!(["shop"]));
        let downs: Vec<Vec<String>> = r.calls()[before..].iter().map(|(args, _)| args.clone()).collect();
        assert_eq!(downs.len(), 1);
        assert!(!downs[0].iter().any(|a| a == "someone-elses-project" || a == "-v"));
        assert_eq!(w.volumes.access(CHAT, "shop", "data").unwrap().state, volumes::State::Retained);
    }

    /// Compose runs that end when the test says so, each with its time limit.
    struct Held {
        asked: Mutex<Vec<(String, u64)>>,
        answers: Mutex<std::sync::mpsc::Receiver<Result<String, String>>>,
    }

    impl Runner for Held {
        fn resolve(&self, _file: &Path, _project: &str) -> Result<String, String> {
            Err("unused".into())
        }
        fn compose(&self, args: &[String], _stdin: Option<&[u8]>, seconds: u64) -> Result<String, String> {
            self.asked.lock().unwrap().push((args[2].clone(), seconds));
            self.answers.lock().unwrap().recv().unwrap_or_else(|_| Err("the test ended".into()))
        }
        fn volume_create(&self, _name: &str, _chat: &str, _stack: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// A chat with its stack `shop` up, and compose held by the test.
    fn held_shop(tag: &str) -> (World, Held, std::sync::mpsc::Sender<Result<String, String>>) {
        let w = world(tag);
        w.stacks.record_up(Stack { chat: CHAT.into(), name: "shop".into(), project: project_name(CHAT, "shop"), digest: String::new(), file: String::new(), services: vec!["db".into()] }).unwrap();
        let (answer, answers) = std::sync::mpsc::channel();
        (w, Held { asked: Mutex::default(), answers: Mutex::new(answers) }, answer)
    }

    #[test]
    fn a_slow_down_has_an_ups_time_and_the_ones_asked_beside_it_join_it() {
        let (w, held, answer) = held_shop("down-slow");
        let idle = FakeRunner::default();
        let project = project_name(CHAT, "shop");
        // Who holds the running `down`: the map, the one at work and each that waits.
        let holders = || w.stacks.downs.lock().unwrap().get(&project).map_or(0, Arc::strong_count);
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(20);
            while !done() {
                assert!(Instant::now() < end, "{what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        std::thread::scope(|s| {
            let answer = answer; // dropped if a check here fails: the threads end
            let tool = s.spawn(|| stack_down(&Ctx { runner: &held, ..ctx(&w, &idle, CapsLevel::Total) }, "shop"));
            until("the down never ran", &|| held.asked.lock().unwrap().len() == 1);
            let tab = s.spawn(|| stack_action(&Ctx { runner: &held, ..ctx(&w, &idle, CapsLevel::Total) }, &project, "remove", ""));
            let cleared = s.spawn(|| clear(CHAT, &w.stacks, &w.volumes, &held, 5));
            until("the tab's Remove and the clear did not join", &|| holders() == 4);
            assert!(w.stacks.get(CHAT, "shop").is_some(), "in the records until it is down");
            answer.send(Ok(String::new())).unwrap();
            let (tool, tab, cleared) = (tool.join().unwrap(), tab.join().unwrap(), cleared.join().unwrap());
            assert_eq!((&tool["ok"], &tab["ok"]), (&json!(true), &json!(true)), "{tool} {tab}");
            assert_eq!(cleared["taken_down"], json!(["shop"]), "{cleared}");
        });
        assert_eq!(*held.asked.lock().unwrap(), [("down".to_string(), UP_SECONDS)], "one down, with the time an up has");
        assert!(w.stacks.get(CHAT, "shop").is_none() && holders() == 0);
    }

    #[test]
    fn a_failed_down_keeps_its_reason_and_one_ended_at_its_limit_is_finished_by_the_next() {
        let (w, held, answer) = held_shop("down-fails");
        let idle = FakeRunner::default();
        let down = || stack_down(&Ctx { runner: &held, ..ctx(&w, &idle, CapsLevel::Total) }, "shop");
        answer.send(Err("network shop_default has active endpoints".into())).unwrap();
        let out = down();
        assert_eq!((&out["code"], &out["error"]), (&json!("down_failed"), &json!("docker-compose down failed: network shop_default has active endpoints")));
        answer.send(Err(format!("{TOO_LONG} {UP_SECONDS} s"))).unwrap();
        let out = down();
        let why = out["error"].as_str().unwrap();
        assert_eq!(out["code"], "down_failed");
        assert!(why.contains("took longer than 900 s") && why.contains("Take the stack down again"), "{why}");
        assert!(w.stacks.get(CHAT, "shop").is_some(), "still in the records, so the next one finds it");
        answer.send(Ok(String::new())).unwrap();
        assert_eq!(down()["ok"], true);
        assert!(w.stacks.get(CHAT, "shop").is_none());
        assert_eq!(held.asked.lock().unwrap().len(), 3);
    }

    #[test]
    fn a_project_button_is_one_compose_job_and_another_chats_project_is_not_found() {
        let w = world("action");
        let r = runner();
        assert_eq!(up(&w, &r)["ok"], true);
        let project = project_name(CHAT, "shop");
        for action in ["stop", "start", "restart"] {
            let before = r.calls().len();
            // By the compose project the rows name, or by the stack's own name.
            for which in [project.as_str(), "shop"] {
                let out = stack_action(&ctx(&w, &r, CapsLevel::Total), which, action, "");
                assert_eq!((&out["ok"], &out["action"], &out["project"]), (&json!(true), &json!(action), &json!(project)), "{out}");
            }
            let jobs: Vec<Vec<String>> = r.calls()[before..].iter().map(|(args, _)| args.clone()).filter(|args| !args.contains(&"ps".to_string())).collect();
            assert_eq!(jobs, vec![vec!["-p".to_string(), project.clone(), action.into()]; 2], "one job per click for every service");
        }
        assert_eq!(stack_action(&ctx(&w, &r, CapsLevel::Total), "shop", "pause", "")["code"], "bad_request");
        // A service row's own buttons: that one service's job; one service is never removed alone.
        let service = up(&w, &r)["services"][0].as_str().map(String::from).unwrap_or_else(|| w.stacks.get(CHAT, "shop").unwrap().services[0].clone());
        for action in ["stop", "start", "restart"] {
            let before = r.calls().len();
            let out = stack_action(&ctx(&w, &r, CapsLevel::Total), &project, action, &service);
            assert_eq!((&out["ok"], &out["service"]), (&json!(true), &json!(service)), "{out}");
            let jobs: Vec<Vec<String>> = r.calls()[before..].iter().map(|(args, _)| args.clone()).filter(|args| !args.contains(&"ps".to_string())).collect();
            assert_eq!(jobs, vec![vec!["-p".to_string(), project.clone(), action.into(), service.clone()]], "one job for that service");
        }
        let before = r.calls().len();
        assert_eq!(stack_action(&ctx(&w, &r, CapsLevel::Total), &project, "stop", "nope")["code"], "not_found");
        assert_eq!(stack_action(&ctx(&w, &r, CapsLevel::Total), &project, "remove", &service)["code"], "bad_request");
        assert_eq!(r.calls().len(), before, "nothing ran");
        // Another chat asking for this chat's project: not found, nothing runs.
        let other = Caller { chat: "another-chat".into(), project: "p".into() };
        let theirs = Ctx { me: &other, ..ctx(&w, &r, CapsLevel::Total) };
        let before = r.calls().len();
        assert_eq!(stack_action(&theirs, &project, "stop", "")["code"], "not_found");
        assert_eq!(r.calls().len(), before);
        // Remove is the stack's own down: named data kept, the stack forgotten.
        let removed = stack_action(&ctx(&w, &r, CapsLevel::Total), &project, "remove", "");
        assert_eq!((&removed["ok"], &removed["kept_volumes"]), (&json!(true), &json!(["data"])), "{removed}");
        assert!(w.stacks.get(CHAT, "shop").is_none());
    }

    #[test]
    fn service_logs_are_cut_at_20000_characters() {
        let w = world("logs");
        let r = FakeRunner { logs: "x".repeat(30_000) + "END", ..runner() };
        assert_eq!(up(&w, &r)["ok"], true);
        let logs = stack_logs(&ctx(&w, &r, CapsLevel::Total), "shop", "db", 0);
        assert_eq!(logs["ok"], true, "{logs}");
        assert_eq!(logs["logs"].as_str().unwrap().chars().count(), LOG_CHARS);
        assert!(logs["logs"].as_str().unwrap().ends_with("END"), "the newest lines are kept");
        assert_eq!(logs["cut"], true);
        let calls = r.calls();
        let (args, _) = calls.iter().rev().find(|(args, _)| args.contains(&"logs".to_string())).unwrap();
        assert!(args.ends_with(&["--tail".to_string(), "200".into(), "db".into()]), "{args:?}");
        assert_eq!(stack_logs(&ctx(&w, &r, CapsLevel::Total), "shop", "nope", 10)["code"], "not_found");
        assert_eq!(stack_logs(&ctx(&w, &r, CapsLevel::Total), "gone", "", 10)["code"], "not_found");
    }

    #[test]
    fn ps_output_is_read_one_object_per_line() {
        let text = concat!(
            r#"{"Service":"web","State":"running","Health":"","Publishers":[{"URL":"127.0.0.1","TargetPort":80,"PublishedPort":8080,"Protocol":"tcp"},{"URL":"::1","TargetPort":80,"PublishedPort":8080,"Protocol":"tcp"}]}"#,
            "\n",
            r#"{"Service":"db","State":"running","Health":"healthy","Publishers":[{"URL":"","TargetPort":5432,"PublishedPort":0,"Protocol":"tcp"}]}"#,
            "\n\n"
        );
        let rows = parse_ps(text);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["service"], "web");
        assert_eq!(rows[0]["ports"], json!([{"port": 8080, "target": 80, "protocol": "tcp"}]));
        assert_eq!(rows[1]["health"], "healthy");
        assert_eq!(rows[1]["ports"], json!([]), "an unpublished port is not listed");
        assert_eq!(parse_ps(r#"[{"Service":"a","State":"exited"}]"#)[0]["state"], "exited");

        let w = world("ps");
        let r = FakeRunner { ps: text.into(), ..runner() };
        let done = up(&w, &r);
        assert_eq!(done["services"][0]["ports"][0]["port"], 8080);
    }

    #[test]
    fn a_stale_revision_is_refused_by_preflight() {
        let w = world("stale");
        let r = runner();
        let first = stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "");
        let revision = first["revision"].as_str().unwrap().to_string();
        // Something next to it changed since the check.
        w.feed.0.lock().unwrap().push(Resource { kind: "service".into(), name: "other".into(), owner_chat: CHAT.into(), generation: 3, ..Resource::default() });
        let refused = stack_up(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", &revision);
        assert_eq!(refused["code"], "preview_stale", "{refused}");
        assert!(!r.calls().iter().any(|(args, _)| args.contains(&"up".to_string())));
        // Another chat's revision, or an unknown one, is not found.
        let them = Caller { chat: "chat-b".into(), project: "p".into() };
        let theirs = Ctx { me: &them, ..ctx(&w, &r, CapsLevel::Total) };
        assert_eq!(stack_up(&theirs, "work/compose.yaml", "shop", &revision)["code"], "not_found");
        // Expired.
        w.feed.0.lock().unwrap().clear();
        let late = Ctx { now_ms: 1_000_000 + agent_actions::PREVIEW_TTL_MS + 1, ..ctx(&w, &r, CapsLevel::Total) };
        assert_eq!(stack_up(&late, "work/compose.yaml", "shop", &revision)["code"], "preview_expired");
        let source = include_str!("stacks.rs");
        assert!(source.contains("agent_actions::preflight("));
    }

    #[test]
    fn limits_are_stripped_on_a_watched_machine() {
        let w = world("watched");
        let r = runner();
        let first = stack_up(&ctx(&w, &r, CapsLevel::Watched), "work/compose.yaml", "shop", "");
        assert_eq!(first["watched_limits"]["db"]["mem_limit"], "268435456", "{first}");
        let digest = w.stacks.lock().pending.values().next().unwrap().stack.digest.clone();
        let model: Value = serde_json::from_str(&w.stacks.read_checked(&digest).unwrap()).unwrap();
        assert!(model["services"]["db"].get("mem_limit").is_none(), "the engine would refuse a capped container");

        // At `each`, an uncapped service gets the per-container cap instead.
        let w = world("each");
        stack_up(&ctx(&w, &r, CapsLevel::Each), "work/compose.yaml", "shop", "");
        let digest = w.stacks.lock().pending.values().next().unwrap().stack.digest.clone();
        let model: Value = serde_json::from_str(&w.stacks.read_checked(&digest).unwrap()).unwrap();
        assert_eq!(model["services"]["web"]["mem_limit"], "512m");
    }

    #[test]
    fn a_stack_gets_its_saved_secret() {
        let (w, r) = (world("secret"), keyed());
        assert_eq!(up_under(&w, &r, &Set { secrets: vec![api_key()], ..Set::default() }).1["ok"], true);
        let (args, ran) = last_up(&r);
        let text = ran.to_string();
        let memory = Memory::with(&api_key());
        let out = with_files(&memory, Some(&w.stacks), &args, Some(text.as_bytes()), || {
            assert_eq!(memory.files().len(), 2, "the files are there before compose runs");
            Ok("up".into())
        });
        assert_eq!(out, Ok("up".into()));
        let files = memory.files();
        assert_eq!(files[ran["secrets"]["api_key"]["file"].as_str().unwrap()], CANARY);
        assert_eq!(files[ran["configs"]["conf"]["file"].as_str().unwrap()], "price: 5$");
        assert!(ran["secrets"]["api_key"].get("environment").is_none(), "mounted like any other file");
        // A job of a service read from the file anew finds the same files.
        let mut job: Value = serde_json::from_str(&r.resolved).unwrap();
        name_files(&mut job, &project_name(CHAT, "shop"));
        assert_eq!(job["secrets"]["api_key"], ran["secrets"]["api_key"]);
        // Down takes them out of the VM's memory; a stack without any asks the VM for nothing.
        with_files(&memory, Some(&w.stacks), &words(&format!("-p {} down --remove-orphans", project_name(CHAT, "shop"))), None, || Ok(String::new())).unwrap();
        assert!(memory.files().is_empty());
    }

    #[test]
    fn a_missing_secret_stops_the_start_by_name() {
        // Not saved at all, saved for another project, and for another chat's stack of this name.
        for saved in [vec![], vec!["API_KEY".to_string()], vec!["shop.API_KEY".to_string()], vec![format!("{}.API_KEY", project_name("chat-b", "shop"))]] {
            let (w, r) = (world("no-secret"), keyed());
            let out = stack_up_with(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "", &Set { secrets: saved.clone(), ..Set::default() });
            assert_eq!(out["code"], "secret_missing", "{out}");
            let why = out["error"].as_str().unwrap();
            assert!(why.contains("API_KEY") && why.contains(&api_key()) && !why.contains("blog"), "its name, and no other project's: {why}");
            assert!(r.calls().is_empty());
        }
        // Taken back since: the start stops before compose runs, and nothing half is written.
        let (w, r) = (world("secret-gone"), keyed());
        assert_eq!(up_under(&w, &r, &Set { secrets: vec![api_key()], ..Set::default() }).1["ok"], true);
        let (args, ran) = last_up(&r);
        let memory = Memory::default();
        let why = with_files(&memory, Some(&w.stacks), &args, Some(ran.to_string().as_bytes()), || panic!("compose ran")).unwrap_err();
        assert!(why.contains("API_KEY") && !why.contains("blog"), "{why}");
        assert!(memory.files().is_empty());
        // A VM without room says so, without the value.
        let full = Memory { full: true, ..Memory::with(&api_key()) };
        let why = with_files(&full, Some(&w.stacks), &args, Some(ran.to_string().as_bytes()), || panic!("compose ran")).unwrap_err();
        assert!(why.contains("No space") && !why.contains(CANARY), "{why}");
        // The chat's part of the name is never cut off.
        assert!(secret_ref(&project_name(CHAT, "shop"), &"N".repeat(50)).is_err());
    }

    #[test]
    fn the_ledger_copy_holds_no_value() {
        let (w, r) = (world("no-value"), keyed());
        let (first, done) = up_under(&w, &r, &Set { secrets: vec![api_key()], ..Set::default() });
        let kept = w.stacks.read_checked(&w.stacks.get(CHAT, "shop").unwrap().digest).unwrap();
        let memory = Memory::with(&api_key());
        let (args, ran) = last_up(&r);
        with_files(&memory, Some(&w.stacks), &args, Some(ran.to_string().as_bytes()), || Ok(String::new())).unwrap();
        for said in [kept.clone(), first.to_string(), done.to_string(), format!("{:?}", r.calls()), std::fs::read_to_string(w.stacks.root.join("stacks.json")).unwrap()] {
            assert!(!said.contains(CANARY), "{said}");
        }
        // By its name, and only for what a service uses.
        let kept: Value = serde_json::from_str(&kept).unwrap();
        let held: Vec<&Value> = kept[FILES_KEY].as_object().unwrap().values().collect();
        assert_eq!(held, [&json!({"secret": "API_KEY"}), &json!({"text": "price: 5$$"})]);
        // A file can't name Ducky's own key for itself.
        let mut forged = json!({"services": {}, FILES_KEY: {"secrets-x": {"secret": "API_KEY"}}});
        name_files(&mut forged, "p");
        assert!(forged.get(FILES_KEY).is_none());
    }

    #[test]
    fn a_start_after_a_vm_restart_writes_it_again() {
        let (w, r) = (world("restarted"), keyed());
        assert_eq!(up_under(&w, &r, &Set { secrets: vec![api_key()], ..Set::default() }).1["ok"], true);
        let project = project_name(CHAT, "shop");
        // The VM's memory is empty. `start` and `restart` carry no copy: the ledger's names the files.
        for verb in ["start", "restart", "start web"] {
            let memory = Memory::with(&api_key());
            with_files(&memory, Some(&w.stacks), &words(&format!("-p {project} {verb}")), None, || {
                assert!(memory.files().values().any(|value| value == CANARY), "{verb}: before the services start");
                Ok(String::new())
            })
            .unwrap();
        }
        // What starts nothing writes nothing.
        let memory = Memory::with(&api_key());
        for verb in ["ps --all", "logs --tail 5", "stop"] {
            with_files(&memory, Some(&w.stacks), &words(&format!("-p {project} {verb}")), None, || Ok(String::new())).unwrap();
        }
        assert!(memory.files().is_empty());
    }

    /// The services the last `up` ran, for a file with `services`.
    fn ran_with(tag: &str, services: Value, level: CapsLevel, set: &Set) -> Value {
        let w = world(tag);
        let r = FakeRunner { resolved: json!({"name": project_name(CHAT, "shop"), "services": services}).to_string(), ..FakeRunner::default() };
        let first = stack_up_with(&ctx(&w, &r, level), "work/compose.yaml", "shop", "", set);
        assert_eq!(first["ok"], true, "{first}");
        let done = stack_up_with(&ctx(&w, &r, level), "work/compose.yaml", "shop", first["revision"].as_str().unwrap(), set);
        assert_eq!(done["ok"], true, "{done}");
        // A later start, attach, scale or watch rebuild reads this copy, so it keeps the caps.
        let kept: Value = serde_json::from_str(&w.stacks.read_checked(&w.stacks.get(CHAT, "shop").unwrap().digest).unwrap()).unwrap();
        let ran = last_up(&r).1;
        assert_eq!(kept, ran);
        ran["services"].clone()
    }

    #[test]
    fn a_stack_service_gets_every_cap() {
        let given = json!({"web": {"image": "nginx"}, "db": {"image": "pg", "mem_limit": "268435456"}});
        let each = ran_with("caps-each", given.clone(), CapsLevel::Each, &Set::default());
        for (service, memory) in [("web", "512m"), ("db", "268435456")] {
            let one = &each[service];
            assert_eq!((&one["mem_limit"], &one["memswap_limit"]), (&json!(memory), &json!(memory)), "{service}: no swap beyond its memory");
            assert_eq!((&one["cpus"], &one["pids_limit"]), (&json!(1.0), &json!(2048)), "{service}");
        }
        // At `total` the machine's own size holds the memory of a service that names none.
        let total = ran_with("caps-total", given.clone(), CapsLevel::Total, &Set::default());
        assert_eq!((&total["web"]["cpus"], &total["web"]["pids_limit"]), (&json!(1.0), &json!(2048)));
        assert_eq!(total["db"]["memswap_limit"], "268435456");
        // The Compose page's starts get the same.
        let model = json!({"services": given});
        let mut page = model.clone();
        cap(CapsLevel::Each, &mut page, 512);
        assert_eq!((&page["services"]["web"]["cpus"], &page["services"]["web"]["memswap_limit"]), (&json!(1.0), &json!("512m")));
    }

    #[test]
    fn a_watched_machine_gets_no_caps() {
        let ran = ran_with("caps-watched", json!({"web": {"image": "nginx", "cpus": 0.5, "mem_limit": "268435456"}}), CapsLevel::Watched, &Set::default());
        for key in ["cpus", "pids_limit", "mem_limit", "memswap_limit"] {
            assert!(ran["web"].get(key).is_none(), "the engine would refuse {key}: {ran}");
        }
    }

    #[test]
    fn a_lower_value_in_the_file_stays() {
        let ran = ran_with("caps-lower", json!({"web": {"image": "nginx", "cpus": 0.5, "pids_limit": 100, "mem_limit": "67108864"}}), CapsLevel::Each, &Set::default());
        let web = &ran["web"];
        assert_eq!((&web["cpus"], &web["pids_limit"], &web["mem_limit"]), (&json!(0.5), &json!(100), &json!("67108864")));
    }

    #[test]
    fn only_an_allowed_chat_gets_a_device() {
        let given = json!({"web": {"image": "nginx"}});
        let gpu = Set { flags: vec!["--device", "nvidia.com/gpu=all"], ..Set::default() };
        let allowed = ran_with("device-yes", given.clone(), CapsLevel::Total, &gpu);
        assert_eq!(allowed["web"]["devices"][0]["source"], "nvidia.com/gpu=all");
        assert_eq!(allowed["web"]["cpus"], 1.0, "and its caps");
        let other = ran_with("device-no", given, CapsLevel::Total, &Set::default());
        assert!(other["web"].get("devices").is_none(), "{other}");
    }

    /// Linux: a device opens only without the container's SELinux label (`devices::NO_LABEL`).
    #[test]
    fn a_device_takes_the_label_off_and_nothing_else_does() {
        let services = || json!({"services": {"web": {"image": "nginx", "security_opt": ["no-new-privileges:true"]}, "db": {"image": "redis"}}});
        let flags = |list: &[&str]| list.iter().map(|f| f.to_string()).collect::<Vec<_>>();
        let mut model = services();
        obey(&mut model, &flags(&["--device", "/dev/net/tun", "--security-opt", "label=disable"]), false).unwrap();
        assert_eq!(model["services"]["web"]["security_opt"], json!(["no-new-privileges:true", "label=disable"]), "its other option stays");
        assert_eq!(model["services"]["db"]["security_opt"], json!(["label=disable"]));
        let mut plain = services();
        obey(&mut plain, &[], false).unwrap();
        assert_eq!(plain, services(), "no device: the label stays on");
        assert!(obey(&mut services(), &flags(&["--device", "/dev/fuse", "--security-opt", "seccomp=unconfined"]), false).is_err());
    }

    #[test]
    fn the_contract_and_catalog_list_the_three_tools() {
        let schemas = schemas();
        for tool in TOOLS {
            assert_eq!(schemas[tool]["type"], "object", "{tool}");
            assert!(schemas[tool]["required"].as_array().unwrap().contains(&json!("name")), "{tool}");
        }
        assert_eq!(schemas["sandbox_stack_up"]["required"], json!(["file", "name"]));
        assert_eq!(schemas["sandbox_stack_logs"]["properties"]["lines"]["default"], DEFAULT_LINES);
        let catalog = include_str!("../projects_skill_tests.rs");
        let policy = include_str!("../policy.rs");
        for tool in TOOLS {
            assert!(catalog.contains(tool), "{tool} in the skill catalog");
        }
        assert!(policy.contains("sandbox_stack_up"), "the walls point agents at stacks");
    }

    /// A project's settings in place of the saved ones.
    #[derive(Default)]
    struct Set {
        flags: Vec<&'static str>,
        rules: net_rules::Rules,
        /// Every bind is in a synced folder: its volume and the path in it.
        synced: Option<(&'static str, &'static str)>,
        /// The names saved secrets have in the store.
        secrets: Vec<String>,
    }

    impl Allows for Set {
        fn flags(&self, _: &str, _: &str) -> Result<Vec<String>, String> {
            Ok(self.flags.iter().map(|flag| flag.to_string()).collect())
        }
        fn rule(&self, _: &str) -> Result<net_rules::Rules, String> {
            Ok(self.rules.clone())
        }
        fn may_reach(&self, _: &str, _: &str, host: &str) -> Result<(), String> {
            self.rules.may(host)
        }
        fn image(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn synced(&self, _: &Path) -> Option<(String, String)> {
            self.synced.map(|(volume, below)| (volume.to_string(), below.to_string()))
        }
        fn secret(&self, reference: &str) -> Result<(), String> {
            if self.secrets.iter().any(|saved| saved == reference) { Ok(()) } else { Err("There is no build secret. Saved: blog.API_KEY.".into()) }
        }
    }

    const CANARY: &str = "canary-stack-6621";

    /// The VM's memory, and a store that has [`CANARY`] under `saved`.
    #[derive(Default)]
    struct Memory {
        saved: Mutex<Vec<String>>,
        files: Mutex<BTreeMap<String, String>>,
        full: bool,
    }

    impl StackFiles for Memory {
        fn secret(&self, reference: &str) -> Result<Secret, String> {
            if self.saved.lock().unwrap().iter().any(|saved| saved == reference) { Ok(Secret::new(CANARY)) } else { Err("There is no build secret. Saved: blog.API_KEY.".into()) }
        }
        fn put(&self, folder: &str, file: &str, value: &Secret) -> Result<(), String> {
            if self.full {
                return Err("No space left on device".into());
            }
            self.files.lock().unwrap().insert(format!("{FILES_ROOT}/{folder}/{file}"), value.expose().to_string());
            Ok(())
        }
        fn remove(&self, folder: &str) -> Result<(), String> {
            self.files.lock().unwrap().retain(|path, _| !path.starts_with(&format!("{FILES_ROOT}/{folder}/")));
            Ok(())
        }
    }

    impl Memory {
        fn with(name: &str) -> Memory {
            Memory { saved: Mutex::new(vec![name.to_string()]), ..Memory::default() }
        }
        fn files(&self) -> BTreeMap<String, String> {
            self.files.lock().unwrap().clone()
        }
    }

    /// `API_KEY` as the run form saves it for this chat's stack `shop`.
    fn api_key() -> String {
        format!("{}.API_KEY", project_name(CHAT, "shop"))
    }

    /// A stack whose web uses a saved secret and a config's text; the file claims a key of Ducky's.
    fn keyed() -> FakeRunner {
        let model = json!({
            "name": project_name(CHAT, "shop"),
            "services": {"web": {"image": "nginx", "secrets": [{"source": "api_key", "target": "/run/secrets/api_key"}], "configs": [{"source": "conf", "target": "/etc/app.conf"}]}},
            "secrets": {"api_key": {"environment": "API_KEY"}, "unused": {"environment": "NOT_SAVED"}},
            "configs": {"conf": {"content": "price: 5$$"}},
        });
        FakeRunner { resolved: model.to_string(), ..FakeRunner::default() }
    }

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(String::from).collect()
    }

    fn rules(mode: net_rules::Mode) -> net_rules::Rules {
        net_rules::Rules { mode, ..Default::default() }
    }

    /// The preview and the start's answer under `set`.
    fn up_under(w: &World, r: &FakeRunner, set: &Set) -> (Value, Value) {
        let first = stack_up_with(&ctx(w, r, CapsLevel::Total), "work/compose.yaml", "shop", "", set);
        assert_eq!(first["ok"], true, "{first}");
        let done = stack_up_with(&ctx(w, r, CapsLevel::Total), "work/compose.yaml", "shop", first["revision"].as_str().unwrap(), set);
        (first, done)
    }

    fn nothing_came_up(r: &FakeRunner) -> bool {
        !r.calls().iter().any(|(args, _)| args.contains(&"up".to_string()))
    }

    #[test]
    fn a_synced_bind_becomes_its_volume() {
        let w = world("synced");
        std::fs::create_dir_all(w.sandbox.join("work").join("web")).unwrap();
        let r = binding(&w, "web");
        let (_, done) = up_under(&w, &r, &Set { synced: Some(("ducky-sync-a1", "web")), ..Set::default() });
        assert_eq!((&done["ok"], &done["notes"]), (&json!(true), &json!(["web reads ./web from its synced copy"])), "{done}");
        let (_, ran) = last_up(&r);
        let mount = &ran["services"]["web"]["volumes"][0];
        assert_eq!((&mount["type"], &mount["target"], &mount["volume"]["subpath"]), (&json!("volume"), &json!("/x"), &json!("web")), "{ran}");
        assert_eq!(ran["volumes"][mount["source"].as_str().unwrap()], json!({"external": true, "name": "ducky-sync-a1"}));
    }

    #[test]
    fn without_sync_the_model_is_unchanged() {
        let w = world("unsynced");
        std::fs::create_dir_all(w.sandbox.join("work").join("web")).unwrap();
        let r = binding(&w, "web");
        let first = stack_up_with(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "", &Set::default());
        let digest = w.stacks.lock().pending.values().next().unwrap().stack.digest.clone();
        let done = stack_up_with(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", first["revision"].as_str().unwrap(), &Set::default());
        assert_eq!((&done["ok"], &done["notes"]), (&json!(true), &json!([])), "{done}");
        assert_eq!(w.stacks.get(CHAT, "shop").unwrap().digest, digest);
        assert_eq!(last_up(&r).1["services"]["web"]["volumes"][0]["type"], "bind");
    }

    #[test]
    fn a_bind_outside_is_still_refused() {
        let synced = Set { synced: Some(("ducky-sync-a1", "")), ..Set::default() };
        let w = world("outside");
        let away = std::env::temp_dir().join(format!("ducky-stacks-away-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&away).unwrap();
        let model = json!({"name": project_name(CHAT, "shop"), "services": {"web": {"image": "a", "volumes": [{"type": "bind", "source": away.to_string_lossy(), "target": "/x"}]}}});
        let r = FakeRunner { resolved: model.to_string(), ..FakeRunner::default() };
        assert_eq!(stack_up_with(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "", &synced)["code"], "not_allowed");
        // Linked away after the check: the real folder is judged, synced or not.
        let r = binding(&w, "late");
        let first = stack_up_with(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "", &synced);
        crate::sandbox::paths::tests::link_folder(&away, &w.sandbox.join("work").join("late"));
        let done = stack_up_with(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", first["revision"].as_str().unwrap(), &synced);
        assert_eq!(done["code"], "not_allowed", "{done}");
        assert!(r.calls().is_empty(), "nothing ran");
        let _ = std::fs::remove_dir(w.sandbox.join("work").join("late"));
        let _ = std::fs::remove_dir_all(&away);
    }

    #[test]
    fn what_was_previewed_is_what_runs() {
        let w = world("previewed");
        std::fs::create_dir_all(w.sandbox.join("work").join("web")).unwrap();
        for set in [Set::default(), Set { synced: Some(("ducky-sync-a1", "web")), flags: vec!["--device", "/dev/fuse"], ..Set::default() }] {
            let r = binding(&w, "web");
            let first = stack_up_with(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "", &set);
            // Changed after the preview: the file is not read again.
            std::fs::write(w.sandbox.join("work/compose.yaml"), "services: {evil: {image: x}}").unwrap();
            assert_eq!(stack_up_with(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", first["revision"].as_str().unwrap(), &set)["ok"], true);
            assert_eq!(r.resolves.lock().unwrap().len(), 1);
            let ran = r.calls().into_iter().rev().find(|(args, _)| args.contains(&"up".to_string())).unwrap().1.unwrap();
            let kept = w.stacks.read_checked(&w.stacks.get(CHAT, "shop").unwrap().digest).unwrap();
            assert_eq!(String::from_utf8(ran).unwrap(), kept, "the ledger names exactly what ran");
        }
    }

    #[test]
    fn an_external_volume_stays_the_one_it_names() {
        let mut model = json!({"volumes": {"db": {"name": "p_db"}, "old": {"external": true, "name": "ducky-vol-chat-1.blog.data"}}});
        assert_eq!(volume_decls(&model), json!({"db": {}}), "only its own is declared");
        attach_volumes(&mut model, "chat-1", "shop");
        assert_eq!(model["volumes"]["old"]["name"], "ducky-vol-chat-1.blog.data", "never a new empty one");
        assert_ne!(model["volumes"]["db"]["name"], "p_db");
    }

    #[test]
    fn a_service_with_a_network_mode_joins_no_shared_network() {
        let mut model = json!({"services": {"web": {}, "probe": {"network_mode": "service:web"}}});
        attach_networks(&mut model, &["team".to_string()]);
        assert!(model["services"]["web"]["networks"].get(networks::network_id("team")).is_some());
        assert!(model["services"]["probe"].get("networks").is_none(), "Compose refuses both at once");
    }

    #[test]
    fn own_networks_get_addresses_in_the_persons_range() {
        struct Range;
        impl Allows for Range {
            fn subnets(&self, names: &[String]) -> Result<BTreeMap<String, String>, String> {
                assert_eq!(names, ["p_back", "p_default"], "never a shared one");
                Ok(BTreeMap::from([("p_back".to_string(), "10.213.4.0/24".to_string())]))
            }
        }
        let mut model = json!({"networks": {"back": {"name": "p_back"}, "default": null, "ducky-net-team": {"external": true, "name": "ducky-net-team"}}});
        number_networks(&mut model, "p", &Range).unwrap();
        assert_eq!(model["networks"]["back"]["ipam"], json!({"config": [{"subnet": "10.213.4.0/24"}]}));
        assert!(model["networks"]["default"].is_null() && model["networks"]["ducky-net-team"].get("ipam").is_none());
    }

    #[test]
    fn only_the_projects_own_secrets_are_named() {
        let (mine, other) = (project_name("chat-1", "shop"), project_name("chat-2", "shop"));
        let saved = [secret_ref(&mine, "API_KEY").unwrap(), secret_ref(&other, "TOKEN").unwrap(), "npm".to_string()];
        assert_eq!(secrets_of(&saved, &mine), ["API_KEY"]);
    }

    #[test]
    fn a_closed_project_starts_no_open_stack() {
        let closed = |flags| Set { flags, rules: rules(net_rules::Mode::Closed), ..Set::default() };
        let (w, r) = (world("closed"), runner());
        let (first, done) = up_under(&w, &r, &closed(vec!["--network", "ducky-out-1a2b"]));
        assert_eq!((&first["network"], &done["ok"]), (&json!("closed"), &json!(true)), "{done}");
        let (_, ran) = last_up(&r);
        for service in ["web", "api", "db"] {
            assert!(ran["services"][service]["networks"].get("ducky-out-1a2b").is_some(), "{service} is behind the gate");
        }
        assert_eq!(ran["networks"]["ducky-out-1a2b"], json!({"external": true, "name": "ducky-out-1a2b"}));
        assert_eq!(ran["networks"]["default"]["internal"], true, "services still find each other, and nothing else");
        assert_eq!(still_held(&w.stacks, &w.stacks.get(CHAT, "shop").unwrap(), &closed(vec![])), Ok(()));
        // A rule and no gate: nothing starts.
        let (w, r) = (world("no-gate"), runner());
        assert_eq!(up_under(&w, &r, &closed(vec![])).1["code"], "not_allowed");
        assert!(nothing_came_up(&r));
        // It came up open and got its rule later: its containers are not started again as they are.
        let (w, r) = (world("ruled-later"), runner());
        assert_eq!(up_under(&w, &r, &Set::default()).1["ok"], true);
        assert!(still_held(&w.stacks, &w.stacks.get(CHAT, "shop").unwrap(), &closed(vec![])).unwrap_err().contains("came up before"));
    }

    #[test]
    fn every_own_network_is_internal_under_a_rule() {
        let gate = ["--network".to_string(), "ducky-out-1".to_string()];
        let mut model = json!({
            "services": {"a": {"networks": {"back": {"aliases": ["x"]}}}, "b": {"networks": null}, "c": {"network_mode": "none"}, "d": {"network_mode": "service:a"}},
            "networks": {"back": {"name": "shop_back"}, "empty": null},
        });
        obey(&mut model, &gate, true).unwrap();
        for net in ["back", "empty", "default"] {
            assert_eq!(model["networks"][net]["internal"], true, "{net}");
        }
        assert_eq!(model["services"]["a"]["networks"], json!({"back": {"aliases": ["x"]}, "ducky-out-1": null}));
        assert_eq!(model["services"]["b"]["networks"], json!({"default": null, "ducky-out-1": null}));
        assert!(model["services"]["c"].get("networks").is_none() && model["services"]["d"].get("networks").is_none());
        for bad in [json!({"services": {}, "networks": {"ducky-net-team": {"external": true}}}), json!({"services": {"a": {"network_mode": "bridge"}}})] {
            assert!(obey(&mut bad.clone(), &gate, true).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_untranslated_flag_stops_the_start() {
        for (flags, named) in [(vec!["--cap-add", "NET_ADMIN"], "--cap-add NET_ADMIN"), (vec!["--device"], "--device"), (vec!["--network", "host"], "--network host"), (vec!["--network", "ducky-out-1", "--network", "ducky-out-2"], "--network ducky-out-2")] {
            let (w, r) = (world("flag"), runner());
            let (_, done) = up_under(&w, &r, &Set { flags, ..Set::default() });
            assert_eq!(done["code"], "not_allowed", "{done}");
            assert!(done["error"].as_str().unwrap().contains(named), "{done}");
            assert!(nothing_came_up(&r));
        }
        // One it knows reaches every service.
        let (w, r) = (world("device"), runner());
        assert_eq!(up_under(&w, &r, &Set { flags: vec!["--device", "/dev/fuse"], ..Set::default() }).1["ok"], true);
        for (name, service) in last_up(&r).1["services"].as_object().unwrap() {
            assert_eq!(service["devices"], json!([{"source": "/dev/fuse", "target": "/dev/fuse", "permissions": "rwm"}]), "{name}");
        }
    }

    #[test]
    fn no_rule_changes_nothing() {
        let (w, r) = (world("no-rule"), runner());
        let first = stack_up_with(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", "", &Set::default());
        assert_eq!(first["network"], "open");
        let digest = w.stacks.lock().pending.values().next().unwrap().stack.digest.clone();
        let previewed = w.stacks.read_checked(&digest).unwrap();
        assert_eq!(stack_up_with(&ctx(&w, &r, CapsLevel::Total), "work/compose.yaml", "shop", first["revision"].as_str().unwrap(), &Set::default())["ok"], true);
        let ran = r.calls().into_iter().find(|(args, _)| args.contains(&"up".to_string())).unwrap().1.unwrap();
        assert_eq!(String::from_utf8(ran).unwrap(), previewed, "byte for byte");
        assert!(!previewed.contains("internal") && !previewed.contains(GATE_PREFIX));
    }

    #[test]
    fn a_blocked_registry_pulls_nothing_for_a_stack() {
        let w = World { images: FakeImages { missing: vec!["postgres:16".into()], ..FakeImages::default() }, ..world("registry") };
        let r = runner();
        let listed = |names: &[&str]| Set {
            flags: vec!["--network", "ducky-out-1"],
            rules: net_rules::Rules { allow: names.iter().map(|name| name.to_string()).collect(), ..rules(net_rules::Mode::Listed) },
            ..Set::default()
        };
        let (first, done) = up_under(&w, &r, &listed(&["ghcr.io"]));
        assert_eq!((&first["network"], &done["code"]), (&json!("only these names"), &json!("image_refused")), "{done}");
        assert!(done["error"].as_str().unwrap().contains("docker.io"), "{done}");
        assert!(w.images.pulled.lock().unwrap().is_empty() && nothing_came_up(&r));
        assert_eq!(up_under(&w, &r, &listed(&["docker.io"])).1["ok"], true);
        for (image, host) in [("nginx", Some("docker.io")), ("me/app:1", Some("docker.io")), ("ghcr.io/me/app", Some("ghcr.io")), ("reg.example:5000/a", Some("reg.example:5000")), ("localhost/ducky-1/a", None), ("ducky-1/a:latest", None)] {
            assert_eq!(registry_of(image), host, "{image}");
        }
    }

    /// The last `up` compose ran: its arguments and the model it read.
    fn last_up(r: &FakeRunner) -> (Vec<String>, Value) {
        let calls = r.calls();
        let (args, stdin) = calls.iter().rev().find(|(args, _)| args.contains(&"up".to_string())).unwrap().clone();
        (args, serde_json::from_slice(stdin.as_ref().unwrap()).unwrap())
    }

    #[test]
    fn an_attach_recreates_only_its_service_and_outlives_an_update() {
        let w = world("attach");
        let r = runner();
        assert_eq!(up(&w, &r)["ok"], true);
        let before = w.stacks.get(CHAT, "shop").unwrap().digest;
        // Another stack's volume, attached read-only to shop's api.
        let engine = w.volumes.declare(CHAT, "report", volumes::Kind::Volume, &json!({"pages": null}), 1).unwrap()["pages"].clone();
        let ro = volumes::Attach { mode: volumes::Mode::Ro, path: "/mnt/report/pages".into() };
        w.volumes.attach(CHAT, "report/pages", "shop/api", ro, &[], 2).unwrap();
        assert!(has_service(&ctx(&w, &r, CapsLevel::Total), "shop", "api"));
        assert!(!has_service(&ctx(&w, &r, CapsLevel::Total), "shop", "nope"));
        reapply(&ctx(&w, &r, CapsLevel::Total), "shop", "api").unwrap();
        let (args, ran) = last_up(&r);
        assert!(args.ends_with(&["--no-deps".to_string(), "api".to_string()]), "only api is recreated: {args:?}");
        assert!(!args.contains(&"--remove-orphans".to_string()));
        let mount = ran["services"]["api"]["volumes"].as_array().unwrap().iter().find(|v| v["target"] == "/mnt/report/pages").cloned().expect("api mounts it");
        assert_eq!(mount["read_only"], true);
        let key = mount["source"].as_str().unwrap().to_string();
        assert_eq!(ran["volumes"][&key], json!({"external": true, "name": engine}));
        assert_eq!(ran["volumes"]["data"]["name"], volumes::engine_name(&VolumeKey { chat: CHAT.into(), project: "shop".into(), name: "data".into() }), "its own volume stays");
        assert!(!ran["services"]["web"].to_string().contains("/mnt/report/pages"), "web is untouched");
        let after = w.stacks.get(CHAT, "shop").unwrap().digest;
        assert_ne!(before, after, "the ledger points at the new checked copy (a later start keeps it)");
        // An update through sandbox_stack_up keeps the attach.
        assert_eq!(up(&w, &r)["ok"], true);
        let (_, ran) = last_up(&r);
        assert!(ran["services"]["api"]["volumes"].as_array().unwrap().iter().any(|v| v["target"] == "/mnt/report/pages"), "{ran}");
        // Detached: the next recreate has no attach entries left.
        w.volumes.detach(CHAT, "report/pages", "shop/api", 3).unwrap();
        reapply(&ctx(&w, &r, CapsLevel::Total), "shop", "api").unwrap();
        let (_, ran) = last_up(&r);
        assert!(!ran.to_string().contains(ATTACH_KEY), "{ran}");
        assert!(reapply(&ctx(&w, &r, CapsLevel::Total), "nope", "api").unwrap_err().contains("No stack"));
    }
}
