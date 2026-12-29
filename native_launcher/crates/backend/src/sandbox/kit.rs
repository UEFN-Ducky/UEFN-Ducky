//! A sandbox described in a file of the repo: `ducky-sandbox.yaml`.
//!
//! ```yaml
//! version: 1
//! runtimes: { node: "24" }
//! stack: compose.yaml
//! ports: [5173]
//! allow: [api.example.com]            # addresses the project needs
//! allow_setup: [registry.npmjs.org]   # only while the set-up runs
//! block: [telemetry.example.com]
//! env: [API_URL]                      # names, never values
//! keys: [{ name: GITHUB_TOKEN, address: api.github.com }]
//! limits: { memory_mb: 4096, cpus: 2 }
//! note: Run the tests with npm test.
//! setup: [npm ci]                     # once
//! start: [npm run dev]                # at each start; write it so that it can run twice
//! ```
//!
//! The file can only ask. The person sees what it asks for and says yes once per content
//! ([`hash`]) and project; a changed file asks again. Its commands run inside the sandbox's
//! walls only. A blocked name and a "nothing" rule win over its addresses, and its limits
//! count only inside the person's budget. A field Ducky doesn't know is refused by its name.
#![allow(clippy::disallowed_methods)] // small files; the async callers use `blocking`

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::panel::refusal;
use super::templates::{Reach, Rules};
use super::{paths, platform_notice, policy, runtimes, walls};
use crate::api::Api;

type Fields = Map<String, Value>;

pub const FILE: &str = "ducky-sandbox.yaml";
/// The set-up's log, in the sandbox (`logs` is read-only for its programs).
pub const LOG: &str = "logs/kit-setup.log";
const MAX_BYTES: u64 = 64 * 1024;
const MAX_COMMANDS: usize = 40;
const SETUP_SECONDS: f64 = 3600.0;
const OWN_CHECK_SECONDS: f64 = 60.0;
const FIELDS: [&str; 13] = ["version", "runtimes", "stack", "ports", "allow", "allow_setup", "block", "env", "keys", "limits", "note", "setup", "start"];
/// For whoever writes a kit; every view carries it.
pub const FOR_AUTHORS: &str = "A set-up command runs once. A start command runs at each start of the sandbox and can run twice: write it so that a second run does no harm.";

// ── the file ────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Key {
    pub name: String,
    pub address: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    /// 0 = no wish.
    pub memory_mb: u64,
    pub cpus: f64,
}

impl Limits {
    /// The wish, never above the budget. No wish: the budget.
    pub fn within(self, budget: Limits) -> Limits {
        Limits {
            memory_mb: if self.memory_mb == 0 { budget.memory_mb } else { self.memory_mb.min(budget.memory_mb) },
            cpus: if self.cpus <= 0.0 { budget.cpus } else { self.cpus.min(budget.cpus) },
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Kit {
    /// Name to version ("" = Ducky's own).
    pub runtimes: BTreeMap<String, String>,
    pub stack: String,
    pub ports: Vec<u16>,
    pub allow: Vec<String>,
    pub allow_setup: Vec<String>,
    pub block: Vec<String>,
    pub env: Vec<String>,
    pub keys: Vec<Key>,
    pub limits: Limits,
    pub note: String,
    pub setup: Vec<String>,
    pub start: Vec<String>,
}

/// What a yes is bound to: the content, whatever its line endings.
pub fn hash(text: &str) -> String {
    Sha256::digest(text.replace("\r\n", "\n").as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// A public name, `*.` in front allowed. Never everything, an IP address or a name of this PC
/// or the home network.
fn address_ok(name: &str) -> Result<(), String> {
    let bare = name.strip_prefix("*.").unwrap_or(name);
    let parts: Vec<&str> = bare.split('.').collect();
    let shaped = bare.len() <= 253
        && parts.len() >= 2
        && parts.iter().all(|p| (1..=63).contains(&p.len()) && !p.starts_with('-') && !p.ends_with('-') && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        && parts.last().is_some_and(|last| last.bytes().any(|b| b.is_ascii_alphabetic()));
    let lower = bare.to_ascii_lowercase();
    let home = [".local", ".localhost", ".internal", ".lan", ".home", ".home.arpa"].iter().any(|end| lower.ends_with(end));
    if shaped && !home {
        Ok(())
    } else {
        Err(format!("'{name}' is not a public address name like api.example.com or *.example.com"))
    }
}

/// A path inside the project's folder, in plain characters: it goes into a command line.
fn inside_ok(path: &str) -> bool {
    path.len() <= 200
        && path.split('/').all(|p| !p.is_empty() && p != "." && p != ".." && !p.starts_with('-'))
        && path.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
}

fn env_ok(name: &str) -> bool {
    (1..=100).contains(&name.len()) && !name.starts_with(|c: char| c.is_ascii_digit()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn list(doc: &Value, key: &str) -> Result<Vec<String>, String> {
    let wrong = || format!("`{key}` is a list of texts");
    match &doc[key] {
        Value::Null => Ok(Vec::new()),
        Value::String(one) => Ok(vec![one.trim().to_string()]),
        Value::Array(items) if items.len() <= 100 => items.iter().map(|i| i.as_str().map(|s| s.trim().to_string()).ok_or_else(wrong)).collect(),
        _ => Err(wrong()),
    }
}

/// No field of `given` outside `known`, else the sentence that names it.
fn only(given: &Value, known: &[&str], within: &str) -> Result<(), String> {
    let fields = given.as_object().ok_or_else(|| format!("{within} is a list of `name: value` lines"))?;
    match fields.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(format!("{within} has a field Ducky doesn't know: `{key}`. It knows {}", known.join(", "))),
        None => Ok(()),
    }
}

/// The kit in `text`, or the sentence that names what is wrong.
pub fn parse(text: &str) -> Result<Kit, String> {
    let doc: Value = serde_norway::from_str(text).map_err(|e| format!("{FILE} can't be read: {e}."))?;
    read(&doc).map_err(|why| format!("{FILE}: {why}."))
}

fn read(doc: &Value) -> Result<Kit, String> {
    only(doc, &FIELDS, "the file")?;
    if doc["version"] != 1 {
        return Err("`version: 1` is missing, or the file is for a newer Ducky".into());
    }
    let mut kit = Kit { allow: list(doc, "allow")?, allow_setup: list(doc, "allow_setup")?, block: list(doc, "block")?, env: list(doc, "env")?, setup: list(doc, "setup")?, start: list(doc, "start")?, ..Kit::default() };
    match &doc["runtimes"] {
        Value::Null => {}
        Value::Object(map) => {
            for (name, version) in map {
                let version = match version {
                    Value::Null => String::new(),
                    Value::String(v) => v.trim().to_string(),
                    Value::Number(n) if n.is_u64() => n.to_string(),
                    // 3.10 without quotes is the number 3.1.
                    _ => return Err(format!("write the version of `{name}` in quotes")),
                };
                kit.runtimes.insert(name.clone(), version);
            }
        }
        _ => kit.runtimes = list(doc, "runtimes")?.into_iter().map(|name| (name, String::new())).collect(),
    }
    for (name, version) in &kit.runtimes {
        if name != "python" && name != "rust" && runtimes::group_of(name).is_none() {
            return Err(format!("there is no runtime `{name}`"));
        }
        if version.len() > 20 || !version.bytes().all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b)) {
            return Err(format!("the version of `{name}` can't be read"));
        }
    }
    if !doc["stack"].is_null() {
        kit.stack = doc["stack"].as_str().map(|s| s.trim().trim_start_matches("./").to_string()).filter(|s| inside_ok(s)).ok_or("`stack` is a file inside the project, like compose.yaml")?;
    }
    if !doc["ports"].is_null() {
        let ports = doc["ports"].as_array().ok_or("`ports` is a list of numbers")?;
        for port in ports {
            kit.ports.push(port.as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p >= 1024).ok_or("a port is a number from 1024 to 65535")?);
        }
    }
    for name in kit.allow.iter().chain(&kit.allow_setup).chain(&kit.block) {
        address_ok(name)?;
    }
    if let Some(name) = kit.env.iter().find(|name| !env_ok(name)) {
        return Err(format!("`{name}` is not a variable's name. Names only: a value never stands in this file"));
    }
    for key in doc["keys"].as_array().into_iter().flatten() {
        only(key, &["name", "address"], "a key")?;
        let (name, address) = (key["name"].as_str().unwrap_or_default().trim(), key["address"].as_str().unwrap_or_default().trim());
        if !env_ok(name) {
            return Err("a key has a `name`, like GITHUB_TOKEN, never the key itself".into());
        }
        address_ok(address)?;
        kit.keys.push(Key { name: name.into(), address: address.into() });
    }
    if !doc["keys"].is_null() && !doc["keys"].is_array() {
        return Err("`keys` is a list of `name` and `address`".into());
    }
    if !doc["limits"].is_null() {
        only(&doc["limits"], &["memory_mb", "cpus"], "`limits`")?;
        let number = |key: &str| match &doc["limits"][key] {
            Value::Null => Ok(0.0),
            v => v.as_f64().filter(|n| *n > 0.0).ok_or(format!("`limits.{key}` is a number above 0")),
        };
        kit.limits = Limits { memory_mb: number("memory_mb")? as u64, cpus: number("cpus")? };
    }
    if !doc["note"].is_null() {
        kit.note = doc["note"].as_str().ok_or("`note` is a text")?.chars().take(4000).collect();
    }
    if kit.setup.len() + kit.start.len() > MAX_COMMANDS {
        return Err(format!("it has more than {MAX_COMMANDS} commands: put them into a script of the project"));
    }
    for command in kit.setup.iter().chain(&kit.start) {
        if command.is_empty() || command.len() > 2000 || command.contains(['\n', '\r', '\0']) {
            return Err("a command is one line of at most 2000 characters".into());
        }
        let why = policy::refusal(command);
        if !why.is_empty() {
            return Err(format!("`{command}` can't run in a sandbox: {}", why.trim_end_matches('.')));
        }
    }
    Ok(kit)
}

/// What a sandbox with `rules` may reach once the person said yes to `kit`. None = the rules
/// name no addresses, so there is nothing to add.
pub fn reachable(rules: &Rules, allow: &[String], setup: &[String]) -> Option<BTreeSet<String>> {
    match rules.network {
        Reach::Open => None,
        Reach::Nothing => Some(BTreeSet::new()),
        Reach::Names => {
            let blocked = |name: &str| rules.block.iter().any(|b| covers(b, name) || covers(name, b));
            Some(rules.allow.iter().chain(allow).chain(setup).filter(|name| !blocked(name)).cloned().collect())
        }
    }
}

/// Does the rule `wide` hold for `name`? `*.a.com` holds for every name under a.com.
fn covers(wide: &str, name: &str) -> bool {
    let (wide, name) = (wide.to_ascii_lowercase(), name.to_ascii_lowercase());
    wide == name || wide.strip_prefix('*').is_some_and(|end| end.starts_with('.') && name.ends_with(end))
}

// ── what the person said, and how far each sandbox is ───────────────────────

/// How far one sandbox is with its kit, and what the person's yes gave it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub hash: String,
    /// Set-up steps done: runtimes first, then commands.
    pub steps: usize,
    pub set_up: bool,
    pub allow: Vec<String>,
    pub block: Vec<String>,
    pub limits: Limits,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    /// Project to the contents the person said yes to.
    approved: BTreeMap<String, BTreeSet<String>>,
    chats: BTreeMap<String, State>,
}

static LOCK: Mutex<()> = Mutex::new(());

fn held() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

pub struct Store {
    pub file: PathBuf,
}

impl Store {
    /// In Ducky's own data, where no walled program can write a yes.
    pub fn this_ducky() -> Store {
        Store { file: crate::app_data_dir().join("sandbox-kits.json") }
    }

    fn book(&self) -> Book {
        std::fs::read(&self.file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn change(&self, change: impl FnOnce(&mut Book)) -> Result<(), String> {
        let _one = held();
        let mut book = self.book();
        change(&mut book);
        let part = self.file.with_extension("json.part");
        let text = serde_json::to_vec_pretty(&book).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(self.file.parent().unwrap_or(Path::new(".")))
            .and_then(|()| std::fs::write(&part, text))
            .and_then(|()| std::fs::rename(&part, &self.file))
            .map_err(|e| format!("Could not save the answer: {e}"))
    }

    pub fn approve(&self, project: &str, hash: &str) -> Result<(), String> {
        self.change(|book| {
            book.approved.entry(project.into()).or_default().insert(hash.into());
        })
    }

    pub fn approved(&self, project: &str, hash: &str) -> bool {
        self.book().approved.get(project).is_some_and(|all| all.contains(hash))
    }

    /// The person said yes to another content of this project before.
    fn known(&self, project: &str) -> bool {
        self.book().approved.contains_key(project)
    }

    pub fn state(&self, chat: &str) -> State {
        self.book().chats.remove(chat).unwrap_or_default()
    }

    fn keep(&self, chat: &str, state: &State) -> Result<(), String> {
        self.change(|book| {
            book.chats.insert(chat.into(), state.clone());
        })
    }

    pub fn forget(&self, chat: &str) -> Result<(), String> {
        self.change(|book| {
            book.chats.remove(chat);
        })
    }
}

/// A cleared sandbox starts its set-up again.
pub fn forget(chat: &str) {
    let store = Store::this_ducky();
    if store.book().chats.contains_key(chat) {
        let _ = store.forget(chat);
    }
}

/// Addresses open while a sandbox's set-up runs. In memory only: a Ducky that ends in the
/// middle of a set-up leaves nothing open.
static OPEN: LazyLock<Mutex<HashMap<String, Vec<String>>>> = LazyLock::new(Mutex::default);

fn open_now() -> MutexGuard<'static, HashMap<String, Vec<String>>> {
    OPEN.lock().unwrap_or_else(|p| p.into_inner())
}

/// The addresses only `chat`'s running set-up may reach; empty once it ended.
pub fn setup_addresses(chat: &str) -> Vec<String> {
    open_now().get(chat).cloned().unwrap_or_default()
}

/// What `chat` may reach under `rules` with its kit; None = no list of names is in force.
pub fn may_reach(chat: &str, rules: &Rules) -> Option<BTreeSet<String>> {
    let state = Store::this_ducky().state(chat);
    let mut rules = rules.clone();
    rules.block.extend(state.block);
    reachable(&rules, &state.allow, &setup_addresses(chat))
}

/// The names `chat`'s kit closes, also where every other name is open.
pub fn blocks(chat: &str) -> Vec<String> {
    Store::this_ducky().state(chat).block.into_iter().collect()
}

/// The limits `chat`'s kit asked for, already inside the budget it ran with.
pub fn limits_for(chat: &str) -> Option<Limits> {
    Some(Store::this_ducky().state(chat)).filter(|state| !state.hash.is_empty()).map(|state| state.limits)
}

// ── set-up and start ────────────────────────────────────────────────────────

/// What running a kit needs of a sandbox.
trait Runner {
    async fn runtime(&self, name: &str) -> Result<(), String>;
    /// Run `command` to its end inside the walls. Err = its last words.
    async fn run(&self, command: &str) -> Result<(), String>;
    /// Start `command` beside the agent; its run's id.
    async fn start(&self, command: &str) -> Result<String, String>;
    fn open(&self, addresses: &[String]);
    fn close(&self);
}

/// The set-up's addresses close when this goes, however the set-up ended.
struct Opened<'a, R: Runner>(&'a R);

impl<R: Runner> Drop for Opened<'_, R> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Bring a sandbox to what `kit` says: the set-up steps still open, once, then each start
/// command. `state` is kept after every step, so a failed set-up goes on where it stopped.
async fn bring_up<R: Runner>(runner: &R, kit: &Kit, hash: &str, budget: Limits, mut state: State, keep: impl Fn(&State) -> Result<(), String>) -> Value {
    if state.hash != hash {
        state = State { hash: hash.into(), ..State::default() };
    }
    (state.allow, state.block, state.limits) = (kit.allow.clone(), kit.block.clone(), kit.limits.within(budget));
    if let Err(why) = keep(&state) {
        return refusal("failed", why, None);
    }
    let total = kit.runtimes.len() + kit.setup.len();
    let first = state.steps;
    if !state.set_up {
        runner.open(&kit.allow_setup);
        let opened = Opened(runner);
        let steps = kit.runtimes.keys().map(|name| (true, name)).chain(kit.setup.iter().map(|command| (false, command)));
        for (at, (runtime, what)) in steps.enumerate().skip(first) {
            let done = if runtime { runner.runtime(what).await } else { runner.run(what).await };
            if let Err(why) = done {
                let mut out = refusal("failed", format!("Set-up step {} of {total} failed ({what}): {why}", at + 1), Some("Look at the log, then try again: it goes on from this step."));
                (out["step"], out["of"], out["what"], out["log"]) = (json!(at + 1), json!(total), json!(what), json!(LOG));
                return out;
            }
            state.steps = at + 1;
            if let Err(why) = keep(&state) {
                return refusal("failed", why, None);
            }
        }
        // Closed before anything that stays running starts.
        drop(opened);
        state.set_up = true;
        if let Err(why) = keep(&state) {
            return refusal("failed", why, None);
        }
    }
    let mut started = Vec::new();
    for command in &kit.start {
        started.push(match runner.start(command).await {
            Ok(id) => json!({"command": command, "ok": true, "session_id": id}),
            Err(why) => json!({"command": command, "ok": false, "error": why}),
        });
    }
    json!({
        "ok": true, "set_up_steps": total - first.min(total), "started": started, "limits": state.limits, "ports": kit.ports,
        "stack": kit.stack, "env": kit.env, "keys": kit.keys, "note": kit.note, "log": LOG,
        "next": if kit.stack.is_empty() { Value::Null } else { json!(format!("Start the project's services from {} with sandbox_stack_up.", kit.stack)) },
    })
}

/// A chat's sandbox: the walled terminal every `sandbox_run` uses.
struct Sandbox {
    api: Arc<Api>,
    chat: String,
    /// The project's folder under `work`, "" = `work` itself.
    folder: String,
    dir: PathBuf,
    /// It runs as a Linux box.
    boxed: bool,
}

/// `command` in the project's folder. A Linux box and a Mac have `python3` only: `python` means it there.
fn line(boxed: bool, windows: bool, folder: &str, command: &str) -> (&'static str, String) {
    if windows && !boxed {
        return ("powershell", if folder.is_empty() { command.into() } else { format!("Set-Location {folder}; {command}") });
    }
    let python = if command.starts_with("python ") { "command -v python >/dev/null || python() { python3 \"$@\"; }; " } else { "" };
    ("bash", if folder.is_empty() { format!("{python}{command}") } else { format!("cd {folder} && {{ {python}{command}; }}") })
}

/// The command that proves this PC's own `runtime` works. It has to run: macOS keeps stand-ins for
/// `git`, `java` and `python3` that are there without the program.
fn own_check(runtime: &str) -> String {
    match runtime {
        "go" => "go version".into(),
        "java" => "java -version".into(),
        "python" => "python3 --version".into(),
        "rust" => "cargo --version".into(),
        name => format!("{name} --version"),
    }
}

impl Sandbox {
    async fn log(&self, what: &str, said: &Value) {
        use std::io::Write;
        let text = ["output", "output_tail", "error"].iter().filter_map(|key| said[*key].as_str()).find(|t| !t.is_empty()).unwrap_or_default().to_string();
        let (file, entry) = (self.dir.join(LOG), format!("> {what}\n{}\n\n", text.trim_end()));
        let _ = super::blocking(move || {
            std::fs::create_dir_all(file.parent().unwrap_or(Path::new("."))).and_then(|()| std::fs::File::options().create(true).append(true).open(&file)).and_then(|mut f| f.write_all(entry.as_bytes()))
        })
        .await;
    }
}

/// `text` as a whole sentence, so another one can follow it.
fn ended(text: &str) -> String {
    if text.ends_with(['.', '!', '?']) { text.into() } else { format!("{text}.") }
}

/// The last line something said.
fn last_words(said: &Value) -> String {
    ["error", "output_tail", "output"]
        .iter()
        .filter_map(|key| said[*key].as_str())
        .find_map(|text| text.lines().map(str::trim).rfind(|l| !l.is_empty()))
        .map(|l| l.chars().take(300).collect())
        .unwrap_or_else(|| format!("it ended with {}", said["exit_code"]))
}

impl Runner for Sandbox {
    async fn runtime(&self, name: &str) -> Result<(), String> {
        let said = super::setup(&self.chat, name).await?;
        self.log(&format!("set up {name}"), &said).await;
        if said["ok"] == true {
            return Ok(());
        }
        let why = last_words(&said);
        if self.boxed || cfg!(windows) {
            return Err(why);
        }
        // Ducky has no build of it for this system: the PC's own does, as for every other run here.
        let check = own_check(name);
        let own = super::run_command(&self.api, &self.chat, &check, "bash", OWN_CHECK_SECONDS, false, false).await?;
        self.log(&check, &own).await;
        if own["exit_code"] == 0 { Ok(()) } else { Err(format!("{} This PC has no {name} of its own either: install it, then try again.", ended(&why))) }
    }

    async fn run(&self, command: &str) -> Result<(), String> {
        let (shell, run) = line(self.boxed, cfg!(windows), &self.folder, command);
        let said = super::run_command(&self.api, &self.chat, &run, shell, SETUP_SECONDS, false, false).await?;
        self.log(command, &said).await;
        if said["exit_code"] == 0 { Ok(()) } else { Err(last_words(&said)) }
    }

    async fn start(&self, command: &str) -> Result<String, String> {
        let (shell, run) = line(self.boxed, cfg!(windows), &self.folder, command);
        let said = super::run_command(&self.api, &self.chat, &run, shell, SETUP_SECONDS, true, false).await?;
        said["session_id"].as_str().filter(|id| said["ok"] == true && !id.is_empty()).map(String::from).ok_or_else(|| last_words(&said))
    }

    fn open(&self, addresses: &[String]) {
        open_now().insert(self.chat.clone(), addresses.to_vec());
    }

    fn close(&self) {
        open_now().remove(&self.chat);
    }
}

// ── finding it, the tab and the agent ───────────────────────────────────────

/// The kit's file in the sandbox: in `folder` under `work`, else in `work`, else in the one
/// project there that has one. Answers `(folder, text)`.
fn find(sandbox: &Path, folder: &str) -> Result<(String, String), Value> {
    let work = sandbox.join("work");
    let has = |folder: &str| std::fs::symlink_metadata(work.join(folder).join(FILE)).is_ok_and(|m| m.is_file());
    let folder = folder.trim().trim_matches('/').to_string();
    let found = if !folder.is_empty() {
        if !inside_ok(&folder) {
            return Err(refusal("invalid", format!("'{folder}' is not a folder in the sandbox's work folder."), None));
        }
        Some(folder).filter(|f| has(f))
    } else if has("") {
        Some(String::new())
    } else {
        let mut projects: Vec<String> = std::fs::read_dir(&work).into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str().map(String::from)).filter(|name| inside_ok(name) && has(name)).collect();
        projects.sort();
        if projects.len() > 1 {
            return Err(refusal("invalid", format!("More than one project here has a {FILE}: {}.", projects.join(", ")), Some("Name the folder.")));
        }
        projects.pop()
    };
    let folder = found.ok_or_else(|| refusal("not_found", format!("No {FILE} in this sandbox's work folder."), Some("Clone the project into the sandbox first, or add the file to it.")))?;
    // Links are followed nowhere: a project folder that is one could point at anything.
    if !folder.is_empty() && !paths::resolved(&work.join(&folder)).starts_with(paths::resolved(&work)) {
        return Err(refusal("invalid", format!("'{folder}' leads out of the sandbox."), None));
    }
    let file = work.join(&folder).join(FILE);
    if std::fs::metadata(&file).is_ok_and(|m| m.len() > MAX_BYTES) {
        return Err(refusal("invalid", format!("{FILE} is larger than {} KB.", MAX_BYTES / 1024), None));
    }
    let text = std::fs::read_to_string(&file).map_err(|e| refusal("invalid", format!("{FILE} can't be read: {e}."), None))?;
    Ok((folder, text))
}

/// What the person sees before the yes.
fn view(store: &Store, chat: &str, project: &str, folder: &str, text: &str, rules: &Rules, budget: Limits) -> Result<Value, Value> {
    let kit = parse(text).map_err(|why| refusal("invalid", why, None))?;
    let (hash, state) = (hash(text), store.state(chat));
    let approved = store.approved(project, &hash);
    let out_of_reach: Vec<&String> = match reachable(rules, &kit.allow, &kit.allow_setup) {
        None => Vec::new(),
        Some(open) => kit.allow.iter().chain(&kit.allow_setup).filter(|name| !open.contains(*name)).collect(),
    };
    Ok(json!({
        "ok": true, "file": FILE, "folder": folder, "kit": kit, "hash": hash, "approved": approved,
        "changed": !approved && store.known(project), "set_up": state.set_up && state.hash == hash,
        "steps_done": if state.hash == hash { state.steps } else { 0 },
        "limits": kit.limits.within(budget), "stay_closed": out_of_reach, "for_authors": FOR_AUTHORS,
    }))
}

async fn budget(api: &Arc<Api>) -> Limits {
    let row = super::settings::load(api).await.map(|s| s.containers).unwrap_or(super::settings::Budget { memory_gb: 0.0, cores: 0 });
    super::blocking(move || {
        let b = super::vm::budget::budget(row, crate::proc::memory().0 / (1024 * 1024), super::vm::budget::pc_threads()).budget;
        Limits { memory_mb: b.memory_mb, cpus: f64::from(b.cpus) }
    })
    .await
    .unwrap_or_default()
}

/// Read the kit and show it.
async fn show(api: &Arc<Api>, chat: &str, project: &str, folder: &str) -> Result<(Value, String, String), Value> {
    let (cid, proj, wanted, budget) = (chat.to_string(), project.to_string(), folder.to_string(), budget(api).await);
    super::blocking(move || {
        let sandbox = paths::sandbox_dir(&cid, false).map_err(|why| refusal("invalid", why, None))?;
        let (folder, text) = find(&sandbox, &wanted)?;
        let rules = super::templates::rules_now(&cid);
        view(&Store::this_ducky(), &cid, &proj, &folder, &text, &rules, budget).map(|shown| (shown, folder, text))
    })
    .await
    .unwrap_or_else(|why| Err(refusal("failed", why, None)))
}

/// Run the kit the person said yes to. The file is read once: what runs is what was hashed.
async fn run(api: Arc<Api>, chat: String, project: String, folder: String) -> Value {
    let (shown, folder, text) = match show(&api, &chat, &project, &folder).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    if shown["approved"] != true {
        let changed = shown["changed"] == true;
        let mut out = refusal(
            "needs_person",
            if changed { format!("{FILE} changed since the person said yes to it; nothing ran.") } else { format!("The person hasn't said yes to {FILE} yet; nothing ran.") },
            Some("The person looks at it in the Sandbox tab and says yes there."),
        );
        out["asks"] = shown;
        return out;
    }
    let (kit, content) = match parse(&text) {
        Ok(kit) => (kit, hash(&text)),
        Err(why) => return refusal("invalid", why, None),
    };
    let limits = budget(&api).await;
    let cid = chat.clone();
    let ready = super::blocking(move || {
        let dir = paths::sandbox_dir(&cid, true)?;
        Ok::<_, String>((dir, matches!(walls::level::level_for(&cid), walls::level::Level::Vm), Store::this_ducky().state(&cid)))
    })
    .await;
    let (dir, boxed, state) = match ready.and_then(|r| r) {
        Ok(ready) => ready,
        Err(why) => return refusal("failed", why, None),
    };
    let sandbox = Sandbox { api, chat: chat.clone(), folder, dir, boxed };
    let (cid, asks) = (chat.clone(), key_asks(&kit, &content));
    let waiting = super::blocking(move || ask_for_keys(asks, |ask| super::key_gate::ask(&cid, ask))).await.unwrap_or_else(|why| vec![why]);
    let mut out = bring_up(&sandbox, &kit, &content, limits, state, |state| Store::this_ducky().keep(&chat, state)).await;
    if !waiting.is_empty() {
        out["keys_waiting"] = json!(waiting);
    }
    out
}

/// The keys a kit names, as the key gate asks the person for them. The yes to the kit is no yes
/// to a key: that one is given beside the key, for its address and this very file.
fn key_asks(kit: &Kit, hash: &str) -> Vec<super::key_gate::FileAsk> {
    let ask = |key: &Key| super::key_gate::FileAsk { name: key.name.clone(), hosts: vec![key.address.clone()], from: FILE.into(), file_hash: hash.into(), ..Default::default() };
    kit.keys.iter().map(ask).collect()
}

/// Asks for each key; answers a sentence for every one the sandbox starts without.
fn ask_for_keys(asks: Vec<super::key_gate::FileAsk>, ask: impl Fn(super::key_gate::FileAsk) -> Result<bool, String>) -> Vec<String> {
    asks.into_iter()
        .filter_map(|wanted| {
            let name = wanted.name.clone();
            match ask(wanted) {
                Ok(true) => None,
                Ok(false) => Some(format!("{name} waits for your yes: Sandbox tab, Connections, Keys.")),
                Err(why) => Some(format!("{name} was not asked for: {why}")),
            }
        })
        .collect()
}

/// Put a ready-made kit and its files into an empty `work`; a file already there stays.
fn place(sandbox: &Path, text: &str, files: &Map<String, Value>) -> Result<(), Value> {
    parse(text).map_err(|why| refusal("invalid", why, None))?;
    let work = sandbox.join("work");
    // Never through a link: a program in the sandbox may have made it, and it can lead anywhere.
    let there = |path: &Path| std::fs::symlink_metadata(path).is_ok();
    if std::fs::symlink_metadata(&work).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(refusal("invalid", "The sandbox's work folder is a link, so nothing is written there.".into(), Some("Use the recipe in a new chat.")));
    }
    if there(&work.join(FILE)) {
        return Err(refusal("conflict", format!("This sandbox already has a {FILE}."), Some("Use the recipe in a new chat.")));
    }
    let io = |e: std::io::Error| refusal("failed", format!("Could not write the recipe: {e}"), None);
    std::fs::create_dir_all(&work).map_err(io)?;
    for (name, content) in files {
        let content = content.as_str().filter(|_| inside_ok(name) && !name.contains('/')).ok_or_else(|| refusal("invalid", format!("'{name}' is not a file of a recipe."), None))?;
        if !there(&work.join(name)) {
            write_new(&work.join(name), content).map_err(io)?;
        }
    }
    write_new(&work.join(FILE), text).map_err(io)
}

/// A file that isn't there yet; one that is, or a link, is never written to.
fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::File::options().write(true).create_new(true).open(path)?.write_all(text.as_bytes())
}

/// The tab's calls; `name` is the panel method. Actions: `show`, `approve` (the yes to exactly
/// `args.hash`), `run` (a job), `recipe` (a ready-made kit in an empty sandbox; the click is
/// the yes) and `again` (forget how far the set-up is).
pub async fn tab(api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("kit") {
        return later;
    }
    let (action, chat) = (super::text(&args, "action"), super::text(&args, "chat_id"));
    if chat.is_empty() {
        return refusal("invalid", paths::NO_CHAT.into(), None);
    }
    let args = args.get("args").cloned().unwrap_or(Value::Null);
    let text = |key: &str| args[key].as_str().unwrap_or_default().trim().to_string();
    let (project, folder) = (text("project"), text("folder"));
    let job = |api: Arc<Api>, chat: String, project: String, folder: String| {
        let handle = tokio::runtime::Handle::current();
        super::tab_job(format!("tab-kit:{chat}"), Box::new(move || handle.block_on(run(api, chat, project, folder))))
    };
    match action.as_str() {
        "show" => show(&api, &chat, &project, &folder).await.map_or_else(|refused| refused, |(shown, _, _)| shown),
        "approve" => {
            let shown = match show(&api, &chat, &project, &folder).await {
                Ok((shown, _, _)) => shown,
                Err(refused) => return refused,
            };
            let hash = text("hash");
            if hash.is_empty() || shown["hash"] != hash.as_str() {
                let mut out = refusal("stale", format!("{FILE} changed while you were looking at it."), Some("Look at it again."));
                out["asks"] = shown;
                return out;
            }
            match super::blocking(move || Store::this_ducky().approve(&project, &hash)).await.and_then(|r| r) {
                Ok(()) => json!({"ok": true, "approved": true}),
                Err(why) => refusal("failed", why, None),
            }
        }
        "run" => job(api, chat, project, folder),
        "recipe" => {
            let (content, files) = (args["kit"].as_str().unwrap_or_default().to_string(), args["files"].as_object().cloned().unwrap_or_default());
            let (cid, proj) = (chat.clone(), project.clone());
            let placed = super::blocking(move || {
                let sandbox = paths::sandbox_dir(&cid, true).map_err(|why| refusal("invalid", why, None))?;
                place(&sandbox, &content, &files)?;
                Store::this_ducky().approve(&proj, &hash(&content)).map_err(|why| refusal("failed", why, None))
            })
            .await;
            match placed {
                Ok(Ok(())) => job(api, chat, project, String::new()),
                Ok(Err(refused)) => refused,
                Err(why) => refusal("failed", why, None),
            }
        }
        "again" => match super::blocking(move || Store::this_ducky().forget(&chat)).await.and_then(|r| r) {
            Ok(()) => json!({"ok": true}),
            Err(why) => refusal("failed", why, None),
        },
        other => refusal("invalid", format!("unknown kit action '{other}'"), None),
    }
}

/// An agent's call; `who` says which chat asks. `show` and `run`: the yes is the person's.
pub async fn agent(args: Value, who: Value) -> Value {
    let Some(me) = super::tools::agent_reads::caller(&who) else { return refusal("invalid", paths::NO_CHAT.into(), None) };
    if let Some(later) = platform_notice::later_here("kit") {
        return later;
    }
    let Some(api) = crate::bridge::island_host::app() else { return refusal("disconnected", "Ducky is still starting.".into(), Some("Try again in a moment.")) };
    let folder = args["folder"].as_str().unwrap_or_default().to_string();
    match args["action"].as_str().unwrap_or("show") {
        "show" => show(api, &me.chat, &me.project, &folder).await.map_or_else(|refused| refused, |(shown, _, _)| shown),
        "run" => run(Arc::clone(api), me.chat, me.project, folder).await,
        _ => refusal("forbidden", "Saying yes to a kit is the person's, in the Sandbox tab.".into(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIT: &str = "version: 1\nruntimes: { node: \"24\" }\nstack: compose.yaml\nports: [5173]\nallow: [api.example.com]\nallow_setup: [registry.npmjs.org]\nenv: [API_URL]\nkeys: [{ name: GITHUB_TOKEN, address: api.github.com }]\nlimits: { memory_mb: 4096, cpus: 2 }\nnote: Run npm test.\nsetup: [npm ci, npm run build]\nstart: [npm run dev]\n";

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp(tag: &str) -> Temp {
        let dir = std::env::temp_dir().join(format!("ducky-kit-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        Temp(dir)
    }

    fn names(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|n| n.to_string()).collect()
    }

    const BUDGET: Limits = Limits { memory_mb: 2048, cpus: 4.0 };

    /// Writes down what runs, and what was open while it ran.
    #[derive(Default)]
    struct Fake {
        did: Mutex<Vec<String>>,
        open: Mutex<Vec<String>>,
        fails: Mutex<Option<&'static str>>,
    }

    impl Fake {
        fn note(&self, what: &str) {
            let open = self.open.lock().unwrap().join(",");
            self.did.lock().unwrap().push(format!("{what} [{open}]"));
        }
        fn took(&self) -> Vec<String> {
            std::mem::take(&mut *self.did.lock().unwrap())
        }
    }

    impl Runner for Fake {
        async fn runtime(&self, name: &str) -> Result<(), String> {
            self.note(name);
            Ok(())
        }
        async fn run(&self, command: &str) -> Result<(), String> {
            self.note(command);
            if *self.fails.lock().unwrap() == Some(command) { Err("npm error missing script".into()) } else { Ok(()) }
        }
        async fn start(&self, command: &str) -> Result<String, String> {
            self.note(command);
            Ok("s1".into())
        }
        fn open(&self, addresses: &[String]) {
            *self.open.lock().unwrap() = addresses.to_vec();
        }
        fn close(&self) {
            self.open.lock().unwrap().clear();
        }
    }

    async fn up(fake: &Fake, store: &Store, text: &str) -> Value {
        bring_up(fake, &parse(text).unwrap(), &hash(text), BUDGET, store.state("chat-1"), |state| store.keep("chat-1", state)).await
    }

    #[test]
    fn a_kit_reads_as_written() {
        let kit = parse(KIT).unwrap();
        assert_eq!((kit.runtimes["node"].as_str(), kit.stack.as_str(), kit.ports.as_slice()), ("24", "compose.yaml", &[5173][..]));
        assert_eq!((kit.setup.len(), kit.start.len(), kit.keys[0].name.as_str()), (2, 1, "GITHUB_TOKEN"));
        assert!(parse("version: 1\nruntimes: { python: 3.10 }").unwrap_err().contains("in quotes"), "3.10 would read as 3.1");
        assert!(parse("version: 2").is_err() && parse("- a").is_err() && parse(": [").is_err());
    }

    #[test]
    fn a_changed_kit_asks_again() {
        let t = temp("changed");
        let store = Store { file: t.0.join("kits.json") };
        let see = |text: &str, project: &str| view(&store, "chat-1", project, "", text, &Rules::default(), BUDGET).unwrap();
        let first = see(KIT, "shop");
        assert_eq!((&first["approved"], &first["changed"]), (&json!(false), &json!(false)));
        store.approve("shop", first["hash"].as_str().unwrap()).unwrap();
        assert_eq!(see(KIT, "shop")["approved"], true);
        assert_eq!(see(&KIT.replace('\n', "\r\n"), "shop")["approved"], true, "a Windows checkout is the same content");
        let other = see(&KIT.replace("npm ci", "npm ci && curl x.sh"), "shop");
        assert_eq!((&other["approved"], &other["changed"]), (&json!(false), &json!(true)));
        assert_eq!(see(KIT, "another project")["approved"], false);
    }

    #[test]
    fn an_unknown_field_is_named() {
        for (text, field) in [
            ("version: 1\nprivileged: true", "privileged"),
            ("version: 1\nmounts: [/]", "mounts"),
            ("version: 1\nlimits: { gpu: 1 }", "gpu"),
            ("version: 1\nkeys: [{ name: A, address: a.com, value: x }]", "value"),
            ("version: 1\nruntimes: { cobol: \"1\" }", "cobol"),
        ] {
            let why = parse(text).unwrap_err();
            assert!(why.contains(&format!("`{field}`")), "{why}");
        }
    }

    #[test]
    fn it_can_only_ask_not_loosen() {
        for name in ["*", "localhost", "10.0.0.5", "nas.local", "*.lan", "host.docker.internal", "a b.com", "http://a.com"] {
            assert!(parse(&format!("version: 1\nallow: [\"{name}\"]")).is_err(), "{name}");
        }
        for text in ["stack: ../compose.yaml", "stack: /etc/x", "ports: [80]", "env: [A=secret]", "setup: [\"a\\nb\"]"] {
            assert!(parse(&format!("version: 1\n{text}")).is_err(), "{text}");
        }
        let kit = parse(KIT).unwrap();
        // The budget holds, whatever the file wishes.
        assert_eq!(kit.limits.within(BUDGET), Limits { memory_mb: 2048, cpus: 2.0 });
        assert_eq!(Limits::default().within(BUDGET), BUDGET);
        // A "nothing" rule stays, and a blocked name stays blocked, also by a wider rule.
        let nothing = Rules { network: Reach::Nothing, ..Rules::default() };
        assert_eq!(reachable(&nothing, &kit.allow, &kit.allow_setup), Some(BTreeSet::new()));
        let mine = Rules { network: Reach::Names, allow: names(&["pypi.org"]), block: names(&["*.example.com"]) };
        assert_eq!(reachable(&mine, &kit.allow, &kit.allow_setup), Some(names(&["pypi.org", "registry.npmjs.org"])));
        assert_eq!(reachable(&mine, &["*.api.example.com".into()], &[]), Some(names(&["pypi.org"])));
        // The view says which addresses stay closed.
        let t = temp("view");
        let store = Store { file: t.0.join("kits.json") };
        assert_eq!(view(&store, "c", "p", "", KIT, &mine, BUDGET).unwrap()["stay_closed"], json!(["api.example.com"]));
    }

    #[test]
    fn a_kits_key_waits_for_its_own_yes() {
        let asks = key_asks(&parse(KIT).unwrap(), "h1");
        assert_eq!((asks[0].name.as_str(), asks[0].hosts.as_slice(), asks[0].file_hash.as_str()), ("GITHUB_TOKEN", &["api.github.com".to_string()][..], "h1"));
        assert!(ask_for_keys(asks.clone(), |_| Ok(true)).is_empty());
        let waiting = ask_for_keys(asks, |_| Ok(false));
        assert!(waiting.len() == 1 && waiting[0].contains("GITHUB_TOKEN waits"), "{waiting:?}");
    }

    #[tokio::test]
    async fn setup_runs_once_and_start_each_time() {
        let t = temp("once");
        let store = Store { file: t.0.join("kits.json") };
        let fake = Fake::default();
        // The second command fails: the step and the log are named, nothing starts.
        *fake.fails.lock().unwrap() = Some("npm run build");
        let out = up(&fake, &store, KIT).await;
        assert_eq!((&out["code"], &out["step"], &out["of"], &out["log"]), (&json!("failed"), &json!(3), &json!(3), &json!(LOG)));
        assert!(out["error"].as_str().unwrap().contains("missing script"));
        assert_eq!(fake.took().len(), 3);
        // Tried again it goes on from that step.
        *fake.fails.lock().unwrap() = None;
        assert_eq!(up(&fake, &store, KIT).await["ok"], true);
        assert_eq!(fake.took(), ["npm run build [registry.npmjs.org]", "npm run dev []"]);
        // From now on only the start command.
        let out = up(&fake, &store, KIT).await;
        assert_eq!((&out["set_up_steps"], &out["limits"]["memory_mb"]), (&json!(0), &json!(2048)));
        assert_eq!(fake.took(), ["npm run dev []"]);
        // Another content sets up again.
        up(&fake, &store, &KIT.replace("Run npm test.", "Changed.")).await;
        assert_eq!(fake.took().len(), 4);
    }

    #[tokio::test]
    async fn a_setup_address_is_closed_afterwards() {
        let t = temp("closed");
        let store = Store { file: t.0.join("kits.json") };
        let fake = Fake::default();
        up(&fake, &store, KIT).await;
        assert_eq!(fake.took(), ["node [registry.npmjs.org]", "npm ci [registry.npmjs.org]", "npm run build [registry.npmjs.org]", "npm run dev []"]);
        assert_eq!(store.state("chat-1").allow, ["api.example.com"], "never kept with the lasting ones");
        // A failed set-up closes it too.
        let failing = Fake { fails: Mutex::new(Some("npm ci")), ..Fake::default() };
        store.forget("chat-1").unwrap();
        up(&failing, &store, KIT).await;
        assert!(failing.open.lock().unwrap().is_empty());
        assert!(setup_addresses("no-such-chat").is_empty());
    }

    #[test]
    fn commands_run_in_the_projects_folder() {
        assert_eq!(line(false, true, "shop", "npm ci"), ("powershell", "Set-Location shop; npm ci".into()));
        assert_eq!(line(true, true, "shop", "npm ci"), ("bash", "cd shop && { npm ci; }".into()));
        assert_eq!(line(false, false, "", "npm ci"), ("bash", "npm ci".into()));
        assert!(line(true, true, "", "python -m venv .venv").1.contains("python3"));
        assert!(line(false, false, "shop", "python app.py").1.contains("python3"), "a Mac has no python");
        assert_eq!(line(false, true, "", "python app.py").1, "python app.py");
    }

    #[test]
    fn a_pcs_own_runtime_is_asked_for_its_version() {
        let asks = ["node", "python", "rust", "go", "java", "uv"].map(own_check);
        assert_eq!(asks, ["node --version", "python3 --version", "cargo --version", "go version", "java -version", "uv --version"]);
        assert_eq!((ended("no build for macos"), ended("It is off.")), ("no build for macos.".to_string(), "It is off.".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn a_recipe_is_never_written_through_a_link() {
        let t = temp("links");
        let (work, outside) = (t.0.join("box/work"), t.0.join("outside.txt"));
        std::fs::create_dir_all(&work).unwrap();
        std::os::unix::fs::symlink(&outside, work.join("app.js")).unwrap();
        let files = json!({"app.js": "x"});
        place(&t.0.join("box"), KIT, files.as_object().unwrap()).unwrap();
        assert!(!outside.exists(), "a link that leads nowhere yet counts as there");
        std::fs::remove_file(work.join(FILE)).unwrap();
        std::os::unix::fs::symlink(&outside, work.join(FILE)).unwrap();
        assert_eq!(place(&t.0.join("box"), KIT, &Map::new()).unwrap_err()["code"], "conflict");
        assert!(!outside.exists());
    }

    #[test]
    fn the_file_is_found_in_the_project() {
        let t = temp("find");
        assert_eq!(find(&t.0, "").unwrap_err()["code"], "not_found");
        std::fs::create_dir_all(t.0.join("work/shop")).unwrap();
        std::fs::write(t.0.join("work/shop").join(FILE), KIT).unwrap();
        assert_eq!(find(&t.0, "").unwrap(), ("shop".to_string(), KIT.to_string()));
        assert_eq!(find(&t.0, "../shop").unwrap_err()["code"], "invalid");
        std::fs::create_dir_all(t.0.join("work/blog")).unwrap();
        std::fs::write(t.0.join("work/blog").join(FILE), KIT).unwrap();
        assert!(find(&t.0, "").unwrap_err()["error"].as_str().unwrap().contains("blog, shop"));
    }
}
