//! What a project's containers may reach: everything, only these names, or nothing.
//!
//! The rule belongs to the chat that owns the project's sandbox: every run knows its chat, while
//! the project it names is the run's own word, so a rule per named project could be walked
//! around by naming another. Only the person changes it, in the tab. It is kept in one file
//! under `app_data_dir()`, which the walls deny to every sandbox, and it outlives a Clear (an
//! agent can clear its own sandbox).
//!
//! No rule is today's open network. A block list also works in open mode; both a list and a
//! block need names, so such a project goes through its gate (`net_rules/gate.rs`). A file that can't
//! be read closes: nothing starts, instead of starting open.

#![allow(clippy::disallowed_methods)] // disk work is sync code only: `tab` wraps it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::templates::Reach;
use super::{kit, templates};
use super::vm::networks::{self, Ledger};
use super::vm::{self, Commands, Engine, EngineState, JobResult, JobSpec, OperationKey, OwnerKey, VmResult};
use crate::api::Api;

pub mod gate;

type Fields = Map<String, Value>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Everything but the blocked names.
    #[default]
    Open,
    /// Only the allowed names, less the blocked ones.
    Listed,
    #[serde(rename = "none")]
    Closed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    pub mode: Mode,
    pub allow: BTreeSet<String>,
    pub block: BTreeSet<String>,
}

/// Chat id to its rule; a chat without one is open.
type Saved = BTreeMap<String, Rules>;

/// Names per list, so a rule always fits the gate's command line.
const MAX_NAMES: usize = 200;
/// What an agent's change gets.
pub const ONLY_YOU: &str = "Only the person can change what this project may reach; nothing was changed.";
const WHERE: &str = "Ask the person to open the Sandbox tab, Networks.";

/// A ready list: every address its installs download from, not only the main one.
struct Ready {
    id: &'static str,
    label: &'static str,
    names: &'static [&'static str],
}

static READY: [Ready; 7] = [
    Ready { id: "npm", label: "npm", names: &["registry.npmjs.org", "registry.yarnpkg.com", "nodejs.org"] },
    Ready { id: "pypi", label: "PyPI", names: &["pypi.org", "files.pythonhosted.org"] },
    Ready { id: "crates", label: "crates.io", names: &["crates.io", "index.crates.io", "static.crates.io"] },
    Ready { id: "github", label: "GitHub", names: &["github.com", "api.github.com", "codeload.github.com", "*.githubusercontent.com", "ghcr.io"] },
    Ready {
        id: "dockerhub",
        label: "Docker Hub",
        names: &[
            "docker.io",
            "registry-1.docker.io",
            "auth.docker.io",
            "production.cloudflare.docker.com",
            "docker-images-prod.6aa30f8b08e16409b46e0173d6de2f56.r2.cloudflarestorage.com",
        ],
    },
    Ready { id: "debian", label: "Debian", names: &["deb.debian.org", "security.debian.org"] },
    Ready { id: "alpine", label: "Alpine", names: &["dl-cdn.alpinelinux.org"] },
];

/// A name for a list: `github.com` or `*.npmjs.org`, in lower case. No address, port or path.
pub fn clean_name(typed: &str) -> Result<String, String> {
    let name = typed.trim().trim_end_matches('.').to_ascii_lowercase();
    let bare = name.strip_prefix("*.").unwrap_or(&name);
    if is_host(bare) {
        return Ok(name);
    }
    let why = if bare.contains("://") || bare.contains('/') {
        "a rule is for a whole name, without https:// and without a path"
    } else if bare.parse::<std::net::IpAddr>().is_ok() || bare.split('.').all(|part| part.parse::<u8>().is_ok()) {
        "a rule is for a name, never for an address"
    } else if !bare.is_ascii() {
        "write the name in its xn-- form"
    } else {
        "a name looks like github.com or *.npmjs.org"
    };
    Err(format!("'{}' can't be used: {why}.", typed.trim()))
}

/// A full DNS name, lower case, at least two parts, the last one no number (so no address).
fn is_host(name: &str) -> bool {
    let parts: Vec<&str> = name.split('.').collect();
    let part_ok = |p: &&str| !p.is_empty() && p.len() <= 63 && !p.starts_with('-') && !p.ends_with('-') && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    name.len() <= 253 && parts.len() >= 2 && parts.iter().all(part_ok) && !parts[parts.len() - 1].bytes().all(|b| b.is_ascii_digit())
}

/// `github.com` is that name only; `*.npmjs.org` is every name under it, at any depth, not itself.
fn matches(pattern: &str, host: &str) -> bool {
    match pattern.strip_prefix('*') {
        Some(tail) => host.len() > tail.len() && host.ends_with(tail),
        None => pattern == host,
    }
}

/// The host of `ghcr.io:443`, `Docker.io` or `registry.npmjs.org.`.
fn host_of(asked: &str) -> String {
    let asked = asked.trim();
    let bare = match asked.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => asked,
    };
    bare.trim_end_matches('.').to_ascii_lowercase()
}

impl Rules {
    /// As today: nothing of this project goes through a gate.
    pub fn is_open(&self) -> bool {
        self.mode == Mode::Open && self.block.is_empty()
    }

    /// May `host` be reached? A block wins over every allowed name.
    pub fn may(&self, host: &str) -> Result<(), String> {
        let host = host_of(host);
        if self.mode == Mode::Closed {
            return Err(format!("This project has no network, so {host} was not reached."));
        }
        if let Some(by) = self.block.iter().find(|p| matches(p, &host)) {
            return Err(format!("{host} is blocked for this project by '{by}'."));
        }
        if self.mode == Mode::Listed && !(is_host(&host) && self.allow.iter().any(|p| matches(p, &host))) {
            return Err(format!("{host} is not on this project's list of allowed names."));
        }
        Ok(())
    }

    /// The rule in a few words, for a chip or a sentence.
    pub fn words(&self) -> String {
        let names = |n: usize| if n == 1 { "1 name".to_string() } else { format!("{n} names") };
        match (self.mode, self.block.len()) {
            (Mode::Closed, _) => "no network".into(),
            (Mode::Open, 0) => "open".into(),
            (Mode::Open, n) => format!("open, {} blocked", names(n)),
            (Mode::Listed, 0) => format!("only {}", names(self.allow.len())),
            (Mode::Listed, n) => format!("only {}, {} blocked", names(self.allow.len()), names(n)),
        }
    }
}

// ── the file ─────────────────────────────────────────────────────────────────

/// One writer at a time: read, change, replace.
static LOCK: Mutex<()> = Mutex::new(());

fn file() -> PathBuf {
    crate::app_data_dir().join("sandbox-net-rules.json")
}

/// The saved rules. No file is no rule; a file that can't be read is an error, never "open".
fn read(path: &Path) -> Result<Saved, String> {
    let damaged = |why: String| format!("The saved network rules can't be read ({why}), so no container starts. Repair or delete {}.", path.file_name().unwrap_or_default().to_string_lossy());
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Saved::new()),
        Err(error) => return Err(damaged(error.to_string())),
    };
    let mut value: Value = serde_json::from_str(&text).map_err(|e| damaged(e.to_string()))?;
    let rules = value.get_mut("rules").map(Value::take).unwrap_or_default();
    serde_json::from_value(rules).map_err(|e| damaged(e.to_string()))
}

/// Replace `path`: a temp file beside it, then a rename.
fn write(path: &Path, saved: &Saved) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("The network rule could not be saved: {e}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json!({"v": 1, "rules": saved}).to_string()).map_err(failed)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        failed(e)
    })
}

fn rules_at(path: &Path, chat: &str) -> Result<Rules, String> {
    Ok(read(path)?.remove(chat).unwrap_or_default())
}

/// This chat's rule as it holds now: the person's, tightened by its template, with the names of
/// the kit the person said yes to. Reads three small files: call from sync code.
pub fn rules_for(chat: &str) -> Result<Rules, String> {
    let mine = rules_at(&file(), chat)?;
    in_force(mine, templates::rules_for(chat).as_ref(), |rules| (kit::may_reach(chat, rules), kit::blocks(chat)))
}

/// `mine` with a template and a kit on top. A template only tightens. A kit adds names to a list
/// that is in force and never opens a closed network; a block wins over every name.
fn in_force(mine: Rules, template: Option<&templates::Rules>, kit: impl FnOnce(&templates::Rules) -> (Option<BTreeSet<String>>, Vec<String>)) -> Result<Rules, String> {
    let network = match mine.mode {
        Mode::Open => Reach::Open,
        Mode::Listed => Reach::Names,
        Mode::Closed => Reach::Nothing,
    };
    let own = templates::Rules { network, allow: mine.allow, block: mine.block };
    let now = template.map_or_else(|| own.clone(), |template| own.tighter(template));
    let (names, blocked) = kit(&now);
    // A name from a file goes into the gate's own list: only a clean one, and a block that can't
    // be read closes instead of being left out.
    let block = now.block.iter().chain(&blocked).map(|name| clean_name(name)).collect::<Result<BTreeSet<String>, String>>()?;
    if block.len() > MAX_NAMES {
        return Err(format!("This project, its template and its kit block more than {MAX_NAMES} names together, so nothing starts."));
    }
    let allow = names.unwrap_or(now.allow).iter().filter_map(|name| clean_name(name).ok()).take(MAX_NAMES).collect();
    let mode = match now.network {
        Reach::Open => Mode::Open,
        Reach::Names => Mode::Listed,
        Reach::Nothing => Mode::Closed,
    };
    Ok(Rules { mode, allow, block })
}

fn change_at(path: &Path, chat: &str, change: impl FnOnce(&mut Rules) -> Result<(), String>) -> Result<Rules, String> {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut saved = read(path)?;
    let mut rules = saved.remove(chat).unwrap_or_default();
    change(&mut rules)?;
    if rules.allow.len() > MAX_NAMES || rules.block.len() > MAX_NAMES {
        return Err(format!("A list holds at most {MAX_NAMES} names; use *.example.com for many names of one site."));
    }
    if rules != Rules::default() {
        saved.insert(chat.to_string(), rules.clone());
    }
    write(path, &saved)?;
    Ok(rules)
}

// ── the calls ────────────────────────────────────────────────────────────────

fn names_in(value: &Value) -> Result<BTreeSet<String>, String> {
    match value {
        Value::Null => Ok(BTreeSet::new()),
        Value::Array(items) => items.iter().map(|v| clean_name(v.as_str().unwrap_or_default())).collect(),
        _ => Err("allow and block are lists of names.".into()),
    }
}

/// `set` with `{mode, allow, block}`; `allow` and `block` with `{name}` add that one name.
fn change(action: &str, wanted: &Value, rules: &mut Rules) -> Result<(), String> {
    if action == "set" {
        let mode = serde_json::from_value(wanted["mode"].clone()).map_err(|_| "mode is open, listed or none.".to_string())?;
        *rules = Rules { mode, allow: names_in(&wanted["allow"])?, block: names_in(&wanted["block"])? };
        return Ok(());
    }
    let name = clean_name(wanted["name"].as_str().unwrap_or_default())?;
    if action == "block" {
        rules.allow.remove(&name);
        rules.block.insert(name);
        return Ok(());
    }
    if rules.mode == Mode::Closed {
        return Err("This project has no network at all. Choose 'Only these' first.".into());
    }
    rules.block.remove(&name);
    if let Some(by) = rules.block.iter().find(|p| matches(p, &name)) {
        return Err(format!("{name} stays blocked by '{by}': take that one off the block list first."));
    }
    if rules.mode == Mode::Listed {
        rules.allow.insert(name);
    }
    Ok(())
}

fn ready_lists() -> Value {
    READY.iter().map(|r| json!({"id": r.id, "label": r.label, "names": r.names})).collect()
}

/// Said beside every rule that goes through a gate, and by every change to one.
pub const LIMITS: &str = "Only web traffic passes a gate (ports 80 and 443), because only it carries a name to check. Two sites behind one shared front can't be told apart.";
/// Native programs have no gate: the walls know on and off.
pub const NATIVE: &str = "Programs that run on this PC, outside a container, can't be held to single names: they keep the internet unless you choose 'None'.";

/// One project's row for the tab.
fn row(chat: &str, rules: &Rules) -> Value {
    json!({"chat_id": chat, "mode": rules.mode, "allow": rules.allow, "block": rules.block, "words": rules.words(), "gate": !rules.is_open() && rules.mode != Mode::Closed})
}

/// `sandbox_net_rules(action, rules, chat_id)` on the file at `path`: `list`, `set`, `allow`,
/// `block` or `check` (`{name}`: would it be reached? asks nothing and counts nothing).
/// `chats` are the chats that have containers; a `list` without a chat shows them all.
/// `shared` answers the shared networks with internet a chat is on.
fn answer(path: &Path, args: &Fields, chats: &BTreeSet<String>, shared: &dyn Fn(&str) -> Result<Vec<String>, String>) -> Value {
    let said = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim();
    let (action, chat) = (said("action"), said("chat_id"));
    let wanted = args.get("rules").unwrap_or(&Value::Null);
    let unreadable = |why: String| refusal("unknown", why, None);
    if action == "list" {
        let saved = match read(path) {
            Ok(saved) => saved,
            Err(why) => return unreadable(why),
        };
        let shown: BTreeSet<&str> = if chat.is_empty() { chats.iter().chain(saved.keys()).map(String::as_str).collect() } else { BTreeSet::from([chat]) };
        let open = Rules::default();
        let projects: Vec<Value> = shown.into_iter().map(|c| row(c, saved.get(c).unwrap_or(&open))).collect();
        return json!({"ok": true, "projects": projects, "ready": ready_lists(), "limits": LIMITS, "native": NATIVE});
    }
    if chat.is_empty() {
        return refusal("invalid", "Name the project's chat (chat_id); nothing was changed.".into(), None);
    }
    match action {
        "check" => {
            let name = host_of(wanted["name"].as_str().unwrap_or_default());
            match rules_at(path, chat) {
                Err(why) => unreadable(why),
                Ok(rules) => match rules.may(&name) {
                    Ok(()) => json!({"ok": true, "name": name, "allowed": true, "why": format!("{name} may be reached.")}),
                    Err(why) => json!({"ok": true, "name": name, "allowed": false, "why": why}),
                },
            }
        }
        "set" | "allow" | "block" => match change_at(path, chat, |rules| {
            change(action, wanted, rules)?;
            if rules.is_open() {
                return Ok(());
            }
            // Each one would be a way around the rule.
            match shared(chat)?.as_slice() {
                [] => Ok(()),
                names => Err(format!("This project is on the shared network {}, which has internet: let it leave first.", names.join(", "))),
            }
        }) {
            Ok(rules) => json!({"ok": true, "project": row(chat, &rules)}),
            Err(why) => refusal("invalid", format!("{why} Nothing was changed."), None),
        },
        _ => refusal("invalid", format!("'{action}' is not list, set, allow, block or check; nothing was changed."), None),
    }
}

/// Every chat's containers as last listed: name and whether it runs. Asks no engine.
fn listed() -> BTreeMap<String, BTreeMap<String, bool>> {
    let mut chats: BTreeMap<String, BTreeMap<String, bool>> = BTreeMap::new();
    for row in super::inventory::shared().into_iter().flat_map(|inv| inv.snapshots()).flat_map(|s| s.rows).filter(|r| !r.owner_chat.is_empty()) {
        let mine = chats.entry(row.owner_chat).or_default();
        if row.kind == "service" {
            mine.insert(row.name, row.state == "running");
        }
    }
    chats
}

// ── the gate, in the chat's machine ─────────────────────────────────────────

/// The engine as the plain port `gate` needs.
struct Live(Box<dyn Engine>);

impl Commands for Live {
    fn run(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        self.0.run(op, owner, job)
    }
    fn which(&self) -> vm::Machine {
        self.0.which()
    }
}

fn engine(chat: &str) -> Result<Live, String> {
    vm::production_for(chat).map(Live).ok_or_else(|| vm::NO_ENGINE.to_string())
}

/// A machine's engine when it is up: a look at the tab never wakes it.
fn awake(machine: &vm::Machine) -> Option<Live> {
    vm::production_of(machine).filter(|e| e.state() == EngineState::Ready).map(Live)
}

fn ledger() -> Ledger {
    Ledger::new(super::paths::root().join(networks::LEDGER_FILE))
}

fn way(engine: &Live, chat: &str, rules: &Rules) -> Result<gate::Way, String> {
    let place = gate::Place { within: networks::Range::parse(&ledger().book()?.range), pc: networks::pc_ranges };
    gate::ready(engine, chat, rules, vm::caps_level(&engine.which()), &place)
}

/// Names refused before a gate was asked (a pull, a build's `ADD`): chat, then name to how
/// often and when last.
type Refused = BTreeMap<String, BTreeMap<String, (u64, String)>>;
static REFUSED: Mutex<Refused> = Mutex::new(Refused::new());

fn note_refused(chat: &str, host: &str) {
    let mut all = REFUSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mine = all.entry(chat.to_string()).or_default();
    let host = host_of(host);
    if mine.len() < MAX_NAMES || mine.contains_key(&host) {
        let row = mine.entry(host).or_default();
        *row = (row.0 + 1, crate::skills::memory::iso_now());
    }
}

/// What `chat`'s containers tried since its gate started, for the tab and the connection log.
/// Empty without a gate or while the VM sleeps.
pub fn tried(chat: &str) -> Vec<gate::Try> {
    let args = ["logs", "--timestamps", "--tail", "5000", &gate::gate_name(chat)].map(String::from);
    vm::podman_quiet_output(&vm::machine_of(chat), &args).map(|out| gate::tries(&String::from_utf8_lossy(&out))).unwrap_or_default()
}

/// Blocked names, the most tried first: `{name, count, last}`. The gate's name lookup and its
/// connections count together; a try without a name has none to allow.
fn blocked(tries: &[gate::Try], refused: &BTreeMap<String, (u64, String)>, rules: &Rules) -> Value {
    let mut names: BTreeMap<&str, (u64, &str)> = BTreeMap::new();
    let from_gate = tries.iter().filter(|t| !t.passed).map(|t| (t.name.as_str(), t.count, t.last.as_str()));
    for (name, count, last) in from_gate.chain(refused.iter().map(|(name, (count, last))| (name.as_str(), *count, last.as_str()))) {
        // Allowed since: no longer something to allow.
        if is_host(name) && rules.may(name).is_err() {
            let row = names.entry(name).or_default();
            *row = (row.0 + count, row.1.max(last));
        }
    }
    let mut rows: Vec<_> = names.into_iter().collect();
    rows.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(b.0)));
    rows.into_iter().take(50).map(|(name, (count, last))| json!({"name": name, "count": count, "last": last})).collect()
}

/// What runs in one machine now and on which networks: `podman ps`' lines and the networks.
struct Now(Result<(String, Vec<Value>), String>);

impl Now {
    fn read(engine: &Live) -> Now {
        let args = ["ps", "--format", "{{.Names}}|{{.Networks}}"].map(String::from);
        Now(vm::podman_quiet_output(&engine.which(), &args).and_then(|ps| Ok((String::from_utf8_lossy(&ps).into_owned(), networks::vm_networks(engine)?))))
    }

    /// Which of `chat`'s running containers have to be made again before the rule holds for them.
    fn made_before(&self, chat: &str, rules: &Rules, mine: &BTreeSet<String>) -> Vec<String> {
        match &self.0 {
            Ok((ps, nets)) => gate::outside(chat, rules, ps, nets, mine),
            // Not known: every one of them, never none.
            Err(_) if !rules.is_open() => mine.iter().cloned().collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// The containers of `chat` that run.
fn running(chats: &BTreeMap<String, BTreeMap<String, bool>>, chat: &str) -> BTreeSet<String> {
    chats.get(chat).into_iter().flatten().filter(|(_, up)| **up).map(|(name, _)| name.clone()).collect()
}

/// What only its machine knows about each listed project; a sleeping one runs nothing.
fn fill(out: &mut Value, chats: &BTreeMap<String, BTreeMap<String, bool>>) {
    if out.get("projects").is_none() {
        return;
    }
    let mut machines: Vec<(vm::Machine, Option<Now>)> = Vec::new();
    for project in out.get_mut("projects").and_then(Value::as_array_mut).into_iter().flatten() {
        let chat = project["chat_id"].as_str().unwrap_or_default().to_string();
        let machine = vm::machine_of(&chat);
        if !machines.iter().any(|(known, _)| *known == machine) {
            let now = awake(&machine).map(|engine| Now::read(&engine));
            machines.push((machine.clone(), now));
        }
        let now = machines.iter().find(|(known, _)| *known == machine).and_then(|(_, now)| now.as_ref());
        // What holds, not only what the person typed: a template or a kit may be on top.
        let rules = rules_for(&chat).unwrap_or(Rules { mode: Mode::Closed, ..Rules::default() });
        project["in_force"] = rules.words().into();
        project["gate"] = (!rules.is_open() && rules.mode != Mode::Closed).into();
        let running = running(chats, &chat);
        project["running"] = running.len().into();
        project["again"] = json!(now.map(|now| now.made_before(&chat, &rules, &running)).unwrap_or_default());
        let refused = REFUSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&chat).cloned().unwrap_or_default();
        let tries = if project["gate"] == true && now.is_some() { tried(&chat) } else { Vec::new() };
        project["blocked"] = blocked(&tries, &refused, &rules);
    }
}

/// A saved change in the VM that is up now: the gate takes the new rule at once, and the answer
/// names the containers that have to be made again. A sleeping VM gets it at the next start.
fn put_in_place(out: &mut Value, chats: &BTreeMap<String, BTreeMap<String, bool>>) {
    let chat = out["project"]["chat_id"].as_str().unwrap_or_default().to_string();
    let Some(engine) = awake(&vm::machine_of(&chat)) else { return };
    let done = rules_for(&chat).and_then(|rules| if rules.is_open() { gate::tidy(&engine, &chat) } else { way(&engine, &chat, &rules).map(drop) });
    if let Err(why) = done {
        out["warning"] = format!("The rule is saved, and no container of this project starts until it is in place. {why}").into();
    }
    let again = rules_for(&chat).map(|rules| Now::read(&engine).made_before(&chat, &rules, &running(chats, &chat))).unwrap_or_default();
    if !again.is_empty() {
        out["note"] = format!("{} still {} the network from before. Make {} again to use the rule.", again.join(", "), if again.len() == 1 { "has" } else { "have" }, if again.len() == 1 { "it" } else { "them" }).into();
    }
    out["again"] = json!(again);
}

/// The tab's calls: the person's own clicks.
pub async fn tab(api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("net_rules") {
        return later;
    }
    let done = tokio::task::spawn_blocking(move || {
        let chats = listed();
        let mut out = answer(&file(), &args, &chats.keys().cloned().collect(), &|chat| networks::open_shared(&ledger(), chat));
        fill(&mut out, &chats);
        if out.get("project").is_some() {
            put_in_place(&mut out, &chats);
        }
        out
    });
    let mut out = done.await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None));
    for project in out.get_mut("projects").and_then(Value::as_array_mut).into_iter().flatten() {
        let chat = project["chat_id"].as_str().unwrap_or_default().to_string();
        project["title"] = json!(super::chat_title(&api, &chat).await);
    }
    out
}

/// An agent's call: it reads its own rule. A change is refused here and never becomes an Allow
/// card, so "Allow everything" can't answer it.
pub async fn agent(args: Value, who: Value) -> Value {
    if !matches!(args["action"].as_str().unwrap_or("list"), "" | "list") {
        return refusal("forbidden", ONLY_YOU.into(), Some(WHERE));
    }
    let chat = who["conv_id"].as_str().or(who.as_str()).unwrap_or_default().to_string();
    if chat.is_empty() {
        return refusal("forbidden", "Only a chat can read its own network rule.".into(), None);
    }
    tokio::task::spawn_blocking(move || match rules_for(&chat) {
        Ok(rules) => json!({"ok": true, "mode": rules.mode, "allow": rules.allow, "block": rules.block, "words": rules.words()}),
        Err(why) => refusal("unknown", why, None),
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// The run flags of this project's rule: none when it is open, else `--network <its own>`, once
/// that network and its gate are in place. An error starts nothing. The network names its own
/// name server, so a container needs no proxy variables. Blocks: call from sync code.
pub fn flags(chat: &str, _project: &str) -> Result<Vec<String>, String> {
    let rules = rules_for(chat)?;
    if rules.is_open() {
        return Ok(Vec::new());
    }
    // A join refuses this too; a network joined before a damaged list was repaired is caught here.
    if let Some(name) = networks::open_shared(&ledger(), chat)?.first() {
        return Err(format!("Nothing was started: this project has a network rule and is on the shared network {name}, which has internet. It has to leave that first."));
    }
    Ok(vec!["--network".into(), way(&engine(chat)?, chat, &rules)?.network])
}

/// Before a container that already exists starts again (after a stop, or after the VM slept):
/// its gate is up, and the container is not one from before the rule. No rule: nothing is asked.
pub fn before_start(chat: &str, container: &str) -> Result<(), String> {
    let rules = rules_for(chat)?;
    if rules.is_open() {
        return Ok(());
    }
    let engine = engine(chat)?;
    way(&engine, chat, &rules)?;
    gate::fits(&engine, chat, &rules, container)
}

/// May this chat's programs outside a container use the internet? The walls have one switch for
/// all names, so only 'None' closes them; an unreadable rule closes too.
pub fn native_internet(chat: &str) -> bool {
    rules_for(chat).is_ok_and(|rules| rules.mode != Mode::Closed)
}

/// What network a build of this project gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildNetwork {
    /// No rule: as today.
    Open,
    None,
    /// The network namespace of the helper in the project's closed network.
    Helper(String),
}

/// Anything that goes wrong on the way is `None`, never `Open`. With a `Helper` the build also
/// needs [`build_dns`]: a build that joins a namespace by its path keeps the VM's name servers,
/// which that namespace can't reach.
pub fn for_build(chat: &str, _project: &str) -> BuildNetwork {
    let rules = match rules_for(chat) {
        Ok(rules) if rules.is_open() => return BuildNetwork::Open,
        Ok(rules) if rules.mode != Mode::Closed => rules,
        _ => return BuildNetwork::None,
    };
    engine(chat)
        .and_then(|engine| way(&engine, chat, &rules).and_then(|way| gate::build_helper(&engine, chat, &way)))
        .map_or(BuildNetwork::None, BuildNetwork::Helper)
}

/// The name server for a build in a [`BuildNetwork::Helper`] (`podman build --dns`).
pub fn build_dns(chat: &str) -> Option<String> {
    let rules = rules_for(chat).ok().filter(|rules| !rules.is_open() && rules.mode != Mode::Closed)?;
    way(&engine(chat).ok()?, chat, &rules).ok()?.gate
}

/// May this project reach `host`? No rule means yes; the error is the sentence to show. A refusal
/// is counted for the tab, so ask it for a real pull or fetch only (the tab's question without
/// one is `sandbox_net_rules("check")`).
pub fn may_reach(chat: &str, _project: &str, host: &str) -> Result<(), String> {
    rules_for(chat)?.may(host).inspect_err(|_| note_refused(chat, host))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-net-rules-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("sandbox-net-rules.json")
    }

    fn ask(path: &Path, action: &str, rules: Value, chat: &str) -> Value {
        answer(path, json!({"action": action, "rules": rules, "chat_id": chat}).as_object().unwrap(), &BTreeSet::new(), &|_| Ok(Vec::new()))
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_template_and_a_kit_never_open_a_rule() {
        let theirs = |network: Reach, allow: &[&str], block: &[&str]| templates::Rules { network, allow: set(allow), block: set(block) };
        let kit = |allow: &'static [&'static str], block: &'static [&'static str]| {
            move |rules: &templates::Rules| (kit::reachable(rules, &allow.iter().map(|n| n.to_string()).collect::<Vec<_>>(), &[]), block.iter().map(|n| n.to_string()).collect::<Vec<_>>())
        };
        let listed = Rules { mode: Mode::Listed, allow: set(&["a.com", "b.com"]), ..Rules::default() };
        // Nothing on top: the person's own, unchanged.
        assert_eq!(in_force(listed.clone(), None, kit(&[], &[])).unwrap(), listed);
        assert!(in_force(Rules::default(), None, kit(&[], &[])).unwrap().is_open());
        // An open template opens nothing; a listed one leaves only what both allow.
        assert_eq!(in_force(listed.clone(), Some(&theirs(Reach::Open, &["evil.com"], &[])), kit(&[], &[])).unwrap(), listed);
        assert_eq!(in_force(listed.clone(), Some(&theirs(Reach::Names, &["b.com", "evil.com"], &[])), kit(&[], &[])).unwrap().allow, set(&["b.com"]));
        // A kit adds its names to a list, never to 'None', and its blocks hold in open mode too.
        assert_eq!(in_force(listed.clone(), None, kit(&["c.com"], &["b.com"])).unwrap(), Rules { mode: Mode::Listed, allow: set(&["a.com", "b.com", "c.com"]), block: set(&["b.com"]) });
        let closed = in_force(Rules { mode: Mode::Closed, ..Rules::default() }, None, kit(&["c.com"], &[])).unwrap();
        assert!(closed.mode == Mode::Closed && closed.allow.is_empty());
        assert!(in_force(Rules::default(), None, kit(&[], &["ads.com"])).unwrap().may("ads.com").is_err());
        // A name that would write into the gate's list is dropped; such a block closes.
        assert_eq!(in_force(listed, None, kit(&["c.com,evil.com"], &[])).unwrap().allow, set(&["a.com", "b.com"]));
        assert!(in_force(Rules::default(), None, kit(&[], &["a,b"])).is_err());
    }

    #[test]
    fn the_default_is_open_as_today() {
        let path = scratch("default");
        let rules = rules_at(&path, "blog").unwrap();
        assert!(rules.is_open() && rules.may("example.com").is_ok() && rules.may("192.168.1.5:5000").is_ok());
        assert_eq!(rules.words(), "open");
        let out = answer(&path, json!({"action": "list"}).as_object().unwrap(), &set(&["blog"]), &|_| Ok(Vec::new()));
        assert_eq!((out["projects"][0]["chat_id"].as_str(), out["projects"][0]["mode"].as_str(), out["projects"][0]["gate"].as_bool()), (Some("blog"), Some("open"), Some(false)));
        assert!(!path.exists(), "a look writes nothing");
        // Back to open leaves no line behind.
        assert_eq!(ask(&path, "set", json!({"mode": "none"}), "blog")["ok"], true);
        assert_eq!(ask(&path, "set", json!({"mode": "open"}), "blog")["ok"], true);
        assert!(read(&path).unwrap().is_empty());
    }

    #[test]
    fn each_project_has_its_own_rule() {
        let path = scratch("own");
        ask(&path, "set", json!({"mode": "listed", "allow": ["GitHub.com", "*.npmjs.org"]}), "shop");
        ask(&path, "set", json!({"mode": "open", "block": ["telemetry.example.com"]}), "blog");
        let (shop, blog) = (rules_at(&path, "shop").unwrap(), rules_at(&path, "blog").unwrap());
        assert_eq!(shop.words(), "only 2 names");
        assert!(shop.may("github.com").is_ok() && shop.may("registry.npmjs.org:443").is_ok() && shop.may("a.b.npmjs.org.").is_ok());
        for no in ["npmjs.org", "evilnpmjs.org", "github.com.evil.com", "example.com", "1.1.1.1", ""] {
            assert!(shop.may(no).is_err(), "{no}");
        }
        assert!(!blog.is_open(), "a project with blocks goes through the gate");
        assert!(blog.may("example.com").is_ok() && blog.may("telemetry.example.com").unwrap_err().contains("telemetry.example.com"));
        ask(&path, "set", json!({"mode": "none"}), "shop");
        assert!(rules_at(&path, "shop").unwrap().may("github.com").is_err());
    }

    #[test]
    fn an_address_is_refused() {
        let path = scratch("address");
        for bad in ["1.1.1.1", "*.1.1.1", "192.168.0.0/16", "::1", "https://github.com", "github.com/uefn", "github.com:443", "localhost", "*", "*.com", "*.*.com", "a b.com", "-a.com", "a..com", "münchen.de", "", "x.com\nY"] {
            let out = ask(&path, "set", json!({"mode": "listed", "allow": [bad]}), "shop");
            assert_eq!((out["ok"].clone(), out["code"].clone()), (json!(false), json!("invalid")), "{bad}");
        }
        assert!(!path.exists(), "nothing written");
        assert!(clean_name("1.1.1.1").unwrap_err().contains("never for an address"));
        assert_eq!(clean_name(" *.NPMJS.org. ").unwrap(), "*.npmjs.org");
    }

    #[test]
    fn a_block_wins_over_an_allowed_wildcard() {
        let path = scratch("block");
        ask(&path, "set", json!({"mode": "listed", "allow": ["*.example.com"], "block": ["telemetry.example.com"]}), "shop");
        let rules = rules_at(&path, "shop").unwrap();
        assert!(rules.may("api.example.com").is_ok() && rules.may("telemetry.example.com").is_err());
        // The tab's Allow on a name a wildcard blocks says which one, and changes nothing.
        ask(&path, "block", json!({"name": "*.ads.example.com"}), "shop");
        let out = ask(&path, "allow", json!({"name": "x.ads.example.com"}), "shop");
        assert!(out["error"].as_str().unwrap().contains("'*.ads.example.com'"));
        // Block takes the name off the allow list, Allow takes it off the block list.
        ask(&path, "allow", json!({"name": "github.com"}), "shop");
        assert!(rules_at(&path, "shop").unwrap().may("github.com").is_ok());
        ask(&path, "block", json!({"name": "github.com"}), "shop");
        let rules = rules_at(&path, "shop").unwrap();
        assert!(rules.may("github.com").is_err() && !rules.allow.contains("github.com"));
        ask(&path, "allow", json!({"name": "github.com"}), "shop");
        assert!(rules_at(&path, "shop").unwrap().may("github.com").is_ok());
    }

    #[test]
    fn a_check_answers_without_changing() {
        let path = scratch("check");
        ask(&path, "set", json!({"mode": "listed", "allow": ["github.com"]}), "shop");
        assert_eq!(ask(&path, "check", json!({"name": "github.com"}), "shop")["allowed"], true);
        let out = ask(&path, "check", json!({"name": "example.com"}), "shop");
        assert_eq!((out["allowed"].as_bool(), out["why"].as_str()), (Some(false), Some("example.com is not on this project's list of allowed names.")));
        assert_eq!(rules_at(&path, "shop").unwrap().allow, set(&["github.com"]));
    }

    #[test]
    fn a_shared_network_with_internet_is_no_way_around() {
        let path = scratch("shared");
        let on = |action: &str, rules: Value| answer(&path, json!({"action": action, "rules": rules, "chat_id": "shop"}).as_object().unwrap(), &BTreeSet::new(), &|_| Ok(vec!["team-dev".into()]));
        for (action, rules) in [("set", json!({"mode": "none"})), ("block", json!({"name": "example.com"}))] {
            let out = on(action, rules);
            assert!(out["ok"] == false && out["error"].as_str().unwrap().contains("team-dev"), "{out}");
        }
        assert!(!path.exists());
        assert_eq!(on("set", json!({"mode": "open"}))["ok"], true, "open needs no gate");
    }

    #[test]
    fn blocked_names_are_counted_and_an_allowed_one_leaves_the_list() {
        let log = "T1 no 53 telemetry.example.com not on the list\nT2 no 443 telemetry.example.com not on the list\nT3 no 443 - no name\nT4 ok 443 github.com passed\nT5 no 53 a.org not on the list\n";
        let refused = BTreeMap::from([("ghcr.io".to_string(), (5, "T0".to_string()))]);
        let mut rules = Rules { mode: Mode::Listed, allow: set(&["github.com"]), ..Rules::default() };
        let names = |v: Value| v.as_array().unwrap().iter().map(|r| format!("{} {}", r["name"].as_str().unwrap(), r["count"])).collect::<Vec<_>>();
        let out = blocked(&gate::tries(log), &refused, &rules);
        assert_eq!(out[1]["last"], "T2");
        assert_eq!(names(out), ["ghcr.io 5", "telemetry.example.com 2", "a.org 1"]);
        rules.allow.insert("*.example.com".into());
        assert_eq!(names(blocked(&gate::tries(log), &refused, &rules)), ["ghcr.io 5", "a.org 1"]);
    }

    #[test]
    fn a_pull_from_a_blocked_registry_is_refused() {
        // The question every pull asks, on a rule as saved; an image needs its registry's name.
        let path = scratch("pull");
        ask(&path, "set", json!({"mode": "listed", "allow": ["ghcr.io"]}), "shop");
        let rules = rules_at(&path, "shop").unwrap();
        assert_eq!(rules.may("ghcr.io"), Ok(()));
        assert_eq!(rules.may("docker.io").unwrap_err(), "docker.io is not on this project's list of allowed names.");
        // A refusal is counted for the tab; a chat without a rule is never refused.
        note_refused("chat-pull-test", "Docker.io:443");
        note_refused("chat-pull-test", "docker.io");
        assert_eq!(REFUSED.lock().unwrap()["chat-pull-test"]["docker.io"].0, 2);
        assert_eq!(may_reach("no-rule-chat", "shop", "docker.io"), Ok(()));
        assert_eq!((flags("no-rule-chat", "shop"), for_build("no-rule-chat", "shop")), (Ok(vec![]), BuildNetwork::Open));
    }

    #[test]
    fn native_apps_say_open_or_none() {
        assert!(native_internet("no-rule-chat"));
        assert!(include_str!("walls.rs").contains("rules.egress &= super::net_rules::native_internet(owner);"), "the walls ask it for every start");
        assert!(NATIVE.contains("can't be held to single names") && NATIVE.contains("'None'"));
        let out = ask(&scratch("native"), "list", Value::Null, "");
        assert_eq!((out["native"].as_str(), out["limits"].as_str()), (Some(NATIVE), Some(LIMITS)), "said on the page");
    }

    #[test]
    fn a_damaged_file_closes_instead_of_opening() {
        let path = scratch("damaged");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for text in ["{\"rules\": {\"shop\": {\"mode\"", "", "{}", "[]", r#"{"rules": {"shop": {"mode": "closed"}}}"#, r#"{"rules": {"shop": {"mode": "listed", "denied": []}}}"#] {
            std::fs::write(&path, text).unwrap();
            assert!(rules_at(&path, "shop").is_err(), "{text}");
            assert_eq!(ask(&path, "set", json!({"mode": "open"}), "shop")["ok"], false, "a change never hides the damage: {text}");
        }
    }

    #[test]
    fn the_ready_lists_hold_clean_names_and_their_downloads() {
        for list in &READY {
            for name in list.names {
                assert_eq!(clean_name(name).as_deref(), Ok(*name), "{}", list.id);
            }
        }
        let names = |id: &str| READY.iter().find(|r| r.id == id).unwrap().names;
        assert!(names("pypi").contains(&"files.pythonhosted.org") && names("crates").contains(&"static.crates.io") && names("dockerhub").contains(&"production.cloudflare.docker.com"));
    }

    #[test]
    fn the_file_is_outside_the_sandbox() {
        assert_eq!(file().parent(), Some(crate::app_data_dir().as_path()), "the folder the walls deny");
        assert!(!file().starts_with(crate::sandbox::paths::root()));
    }

    /// The tab's method is no agent tool: there is nothing an agent could call to change a rule.
    #[test]
    fn no_agent_tool_carries_the_rules() {
        let named: Vec<&str> = crate::mcp::catalog::SANDBOX_TOOLS.iter().map(|t| t.name).filter(|name| name.contains("net_rule")).collect();
        assert!(named.is_empty(), "{named:?}: it must answer through `agent`, which refuses every change");
    }

    #[tokio::test]
    async fn an_agent_cannot_change_rules() {
        let me = json!({"conv_id": "agents-own-chat-net"});
        for action in ["set", "allow", "block", "check", "anything"] {
            let out = agent(json!({"action": action, "rules": {"mode": "open", "name": "a.com"}}), me.clone()).await;
            assert_eq!((out["ok"].clone(), out["code"].clone()), (json!(false), json!("forbidden")), "{action}");
        }
        let out = agent(json!({}), me).await;
        assert_eq!((out["ok"].clone(), out["mode"].clone()), (json!(true), json!("open")), "it reads its own");
        assert_eq!(agent(json!({}), json!({})).await["code"], "forbidden");
    }
}
