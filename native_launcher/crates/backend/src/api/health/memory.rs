//! Who uses the memory, chat by chat ("163 programs, 14 GB" in Task Manager, and nobody could
//! say whose): Ducky itself, each chat with its agent, shells, programs and containers, the
//! Linux VM, and what Ducky started for no chat.
//!
//! One look at the process table gives every process exactly one [`Owner`], so the rows always
//! add up to the total. Sizes are what Task Manager shows ([`Proc::shown`]). A program whose
//! parent ended stays its chat's ([`Ledger`] remembers the parent), and one that ended is told
//! for ten more minutes with the most it held.
//!
//! Nothing here runs by itself: the health page asks while it is open, or a tool asks, and one
//! answer stands for [`EVERY`]. The rows name chats by title, so they are only ever given to
//! this PC's window and tools, never put in a report that is sent.
//!
//! ponytail: a program that started and ended between two looks was never seen; its chat's
//! containers are the watchdog's last measurement (a minute old at most), as asking Podman
//! takes 5 to 13 s.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{json, Value};

use super::{between, ducky_named, now, own_named, own_plugin_workers, probe, role, Api, AGENT_CLIS, LOOK_LIMIT, MB};
use crate::proc::{self, Proc, Table};
use crate::store::pyjson::{pystr, truthy};

/// One look stands for this long.
const EVERY: Duration = Duration::from_secs(5);
/// How long an ended program is still told.
const TOLD_FOR_S: f64 = 600.0;
/// Looks further apart than this don't know when a program ended: it counts from the last one.
const NEAR_S: f64 = 60.0;
/// An ended program that never held this much is not worth a line.
const ENDED_MIN_MB: u64 = 50;
const ENDED_ROWS: usize = 10;
const PROGRAM_ROWS: usize = 4;

/// What a chat's process works as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Agent,
    Shell,
    Program,
}

/// Whose a process is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Owner {
    Window,
    Background,
    Plugins,
    Chat(String, Work),
    /// The person's own terminals.
    Terminals,
    Vm,
    /// Started by Ducky, for no chat it knows.
    Rest,
}

// ------------------------------------------------------------------------- what was seen before

struct Seen {
    started: f64,
    owner: Owner,
    name: String,
    peak: u64,
    ended: Option<f64>,
}

/// The chats' processes of the looks before, by pid (a pid is used again).
#[derive(Default)]
struct Ledger {
    seen: HashMap<i64, Vec<Seen>>,
    /// Command lines already asked, by pid and start time.
    asked: HashMap<i64, (f64, Vec<String>)>,
    looked: f64,
}

/// macOS tells a start time to the second, and not always the same one.
fn same_start(a: f64, b: f64) -> bool {
    (a - b).abs() < 1.5
}

impl Ledger {
    /// The owner of `proc` from an earlier look: its own, or its ended parent's.
    fn owner(&self, proc: &Proc, orphan: bool) -> Option<Owner> {
        let own = self.seen.get(&proc.pid).into_iter().flatten().find(|seen| same_start(seen.started, proc.started));
        let parent = || {
            let lived = |seen: &&Seen| seen.started <= proc.started && seen.ended.is_none_or(|ended| proc.started <= ended);
            self.seen.get(&proc.ppid).into_iter().flatten().filter(lived).max_by(|a, b| a.started.total_cmp(&b.started))
        };
        own.or_else(|| orphan.then(parent).flatten()).map(|seen| seen.owner.clone())
    }

    fn cmdline(&mut self, proc: &Proc, ask: &dyn Fn(i64) -> Vec<String>) -> Vec<String> {
        match self.asked.get(&proc.pid) {
            Some((started, cmd)) if same_start(*started, proc.started) => cmd.clone(),
            _ => {
                let cmd = ask(proc.pid);
                self.asked.insert(proc.pid, (proc.started, cmd.clone()));
                cmd
            }
        }
    }

    /// Remember this look, and what ended since the last one.
    fn note(&mut self, procs: &Table, owners: &BTreeMap<i64, Owner>, at: f64) {
        for (pid, owner) in owners.iter().filter(|(_, owner)| matches!(owner, Owner::Chat(..))) {
            let proc = &procs[pid];
            let lives = self.seen.entry(*pid).or_default();
            match lives.iter_mut().find(|seen| same_start(seen.started, proc.started)) {
                Some(seen) => seen.peak = seen.peak.max(proc.shown),
                None => lives.push(Seen { started: proc.started, owner: owner.clone(), name: program(&proc.name), peak: proc.shown, ended: None }),
            }
        }
        let gone = if at - self.looked <= NEAR_S { at } else { self.looked };
        for (pid, lives) in &mut self.seen {
            for seen in lives.iter_mut().filter(|seen| seen.ended.is_none()) {
                if !procs.get(pid).is_some_and(|proc| same_start(seen.started, proc.started)) {
                    seen.ended = Some(gone);
                }
            }
            lives.retain(|seen| seen.ended.is_none_or(|ended| at - ended < TOLD_FOR_S));
        }
        self.seen.retain(|_, lives| !lives.is_empty());
        self.asked.retain(|pid, _| procs.contains_key(pid));
        self.looked = at;
    }

    /// What ended in the last ten minutes, one line per chat and program, the biggest first.
    fn ended(&self) -> Vec<Ended> {
        let mut out: Vec<Ended> = Vec::new();
        for seen in self.seen.values().flatten() {
            let (Some(at), Owner::Chat(chat, _)) = (seen.ended, &seen.owner) else { continue };
            match out.iter_mut().find(|row| row.chat == *chat && row.name == seen.name) {
                Some(row) => (row.peak, row.at) = (row.peak.max(seen.peak), row.at.max(at)),
                None => out.push(Ended { chat: chat.clone(), name: seen.name.clone(), peak: seen.peak, at }),
            }
        }
        out.retain(|row| in_mb(row.peak) >= ENDED_MIN_MB);
        out.sort_by(|a, b| b.peak.cmp(&a.peak).then_with(|| a.name.cmp(&b.name)));
        out.truncate(ENDED_ROWS);
        out
    }
}

#[derive(Debug, PartialEq)]
struct Ended {
    chat: String,
    name: String,
    peak: u64,
    at: f64,
}

/// A program's name as the person reads it: no ".exe", a capital first.
fn program(name: &str) -> String {
    let bare = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".EXE")).unwrap_or(name);
    let mut letters = bare.chars();
    letters.next().map_or_else(String::new, |first| first.to_uppercase().chain(letters).collect())
}

// ------------------------------------------------------------------------- whose is it

/// Where the processes hang.
struct Roots {
    /// The Ducky process everything hangs under (`health::root`), and this backend.
    top: i64,
    me: i64,
    /// Processes known to be somebody's: what they start is too, up to the next one here.
    marks: BTreeMap<i64, Owner>,
}

/// The chat a command line works for, by the sandbox or chat folder it names.
fn chat_in(cmd: &[String]) -> Option<String> {
    let text: Vec<char> = cmd.join(" ").replace('\\', "/").chars().collect();
    let id = |before: &str| between(&text, before, false, |c| c.is_ascii_hexdigit() || c == '-', "/");
    id("/sandboxes/").or_else(|| id("/conversations/")).filter(|id| id.len() >= 32)
}

struct Walk<'a> {
    procs: &'a Table,
    roots: &'a Roots,
    kids: HashMap<i64, Vec<i64>>,
    /// Ducky's own tree without the programs the person works in.
    own: HashSet<i64>,
    ledger: &'a mut Ledger,
    ask: &'a dyn Fn(i64) -> Vec<String>,
    out: BTreeMap<i64, Owner>,
}

impl Walk<'_> {
    /// `start` and what it started, each once, `owner` handed down.
    fn down(&mut self, start: i64, owner: Owner) {
        let mut stack = vec![(start, owner)];
        while let Some((pid, above)) = stack.pop() {
            if self.out.contains_key(&pid) || !self.procs.contains_key(&pid) {
                continue;
            }
            let Some(owner) = self.roots.marks.get(&pid).cloned().or_else(|| self.owner(pid, above)) else { continue };
            stack.extend(self.kids.get(&pid).into_iter().flatten().map(|kid| (*kid, owner.clone())));
            self.out.insert(pid, owner);
        }
    }

    /// Whose an unmarked process is, `above` being its parent's owner. `None`: the person's own
    /// program (UEFN, Blender), which Ducky only opened.
    fn owner(&mut self, pid: i64, above: Owner) -> Option<Owner> {
        let proc = &self.procs[&pid];
        let name = proc.name.to_lowercase();
        let ducky = ducky_named(proc) || own_named(&name);
        if matches!(above, Owner::Chat(..)) {
            // The tool server every agent shares hangs under the first one that started it.
            let shared = ducky && role(&self.ledger.cmdline(proc, self.ask)) == "shared tool server";
            return Some(if shared { Owner::Background } else { above });
        }
        if matches!(above, Owner::Terminals | Owner::Vm) {
            return Some(above);
        }
        if self.own.contains(&proc.ppid) && !self.own.contains(&pid) {
            // A program Ducky opened through a plugin names its chat only in its command line.
            return chat_in(&self.ledger.cmdline(proc, self.ask)).map(|chat| Owner::Chat(chat, Work::Program));
        }
        Some(if pid == self.roots.me {
            Owner::Background
        } else if pid == self.roots.top || name.contains("webview2") || name.contains("webkit") {
            Owner::Window
        } else if AGENT_CLIS.iter().any(|cli| name.starts_with(cli)) {
            chat_in(&self.ledger.cmdline(proc, self.ask)).map_or(Owner::Rest, |chat| Owner::Chat(chat, Work::Agent))
        } else if above == Owner::Plugins || name.starts_with("python") {
            Owner::Plugins
        } else if ducky {
            if self.ledger.cmdline(proc, self.ask).iter().any(|arg| arg == "--plugin-host") { Owner::Plugins } else { Owner::Background }
        } else if name == "conhost.exe" || name == "openconsole.exe" {
            Owner::Background
        } else {
            Owner::Rest
        })
    }
}

/// Every process that is Ducky's or a chat's, each with its one owner.
fn owners(procs: &Table, roots: &Roots, ledger: &mut Ledger, ask: &dyn Fn(i64) -> Vec<String>) -> BTreeMap<i64, Owner> {
    let mut kids: HashMap<i64, Vec<i64>> = HashMap::new();
    for proc in procs.values().filter(|proc| proc.pid != proc.ppid) {
        // A parent younger than its child is another program that got the pid.
        if procs.get(&proc.ppid).is_some_and(|parent| parent.started <= proc.started) {
            kids.entry(proc.ppid).or_default().push(proc.pid);
        }
    }
    let own = proc::own_tree(procs, roots.top).into_iter().collect();
    let mut walk = Walk { procs, roots, kids, own, ledger, ask, out: BTreeMap::new() };
    walk.down(roots.top, Owner::Window);
    for (pid, owner) in &roots.marks {
        walk.down(*pid, owner.clone());
    }
    for (pid, proc) in procs {
        if !walk.out.contains_key(pid) {
            if let Some(owner) = walk.ledger.owner(proc, proc::orphan(procs, *pid)) {
                walk.down(*pid, owner);
            }
        }
    }
    // Ducky's other processes: a tool server some IDE or an agent that ended started.
    for proc in procs.values().filter(|proc| ducky_named(proc)) {
        walk.down(proc.pid, Owner::Background);
    }
    walk.out
}

// ------------------------------------------------------------------------- how much

/// What the VM's own numbers add to the process table.
#[derive(Default)]
struct Inside {
    /// File cache, bytes.
    cache: u64,
    /// Bytes each chat's containers use.
    containers: BTreeMap<String, u64>,
}

#[derive(Default)]
struct Use {
    agent: u64,
    shells: u64,
    programs: u64,
    containers: u64,
    processes: usize,
    /// Its processes by program: count and bytes.
    names: BTreeMap<String, (usize, u64)>,
}

/// Bytes by owner.
#[derive(Default)]
struct Tally {
    window: u64,
    background: u64,
    plugins: u64,
    terminals: u64,
    rest: u64,
    vm_programs: u64,
    vm_cache: u64,
    chats: BTreeMap<String, Use>,
}

fn tally(procs: &Table, owners: &BTreeMap<i64, Owner>, inside: &Inside) -> Tally {
    let mut out = Tally::default();
    let mut vm = 0;
    for (pid, owner) in owners {
        let proc = &procs[pid];
        match owner {
            Owner::Window => out.window += proc.shown,
            Owner::Background => out.background += proc.shown,
            Owner::Plugins => out.plugins += proc.shown,
            Owner::Terminals => out.terminals += proc.shown,
            Owner::Rest => out.rest += proc.shown,
            // Windows keeps the VM's pages in no private working set.
            Owner::Vm => vm += proc.shown.max(proc.rss),
            Owner::Chat(chat, work) => {
                let used = out.chats.entry(chat.clone()).or_default();
                match work {
                    Work::Agent => used.agent += proc.shown,
                    Work::Shell => used.shells += proc.shown,
                    Work::Program => used.programs += proc.shown,
                }
                used.processes += 1;
                let name = used.names.entry(program(&proc.name)).or_default();
                *name = (name.0 + 1, name.1 + proc.shown);
            }
        }
    }
    // The containers' memory is the VM's: each chat's share moves to its row, never counted twice.
    out.vm_cache = inside.cache.min(vm);
    out.vm_programs = vm - out.vm_cache;
    for (chat, bytes) in &inside.containers {
        let taken = (*bytes).min(out.vm_programs);
        if taken > 0 {
            out.vm_programs -= taken;
            out.chats.entry(chat.clone()).or_default().containers = taken;
        }
    }
    out
}

// ------------------------------------------------------------------------- in words

/// A chat's title, and the team it is in.
#[derive(Clone, Default)]
struct Name {
    title: String,
    team_id: String,
    team: String,
}

fn in_mb(bytes: u64) -> u64 {
    (bytes as f64 / MB).round() as u64
}

fn size(mb: u64) -> String {
    if mb < 1024 { format!("{mb} MB") } else { format!("{:.1} GB", mb as f64 / 1024.0) }
}

/// `parts` (MB) in tenths of a GB that add up to the total's: the largest remainders round up.
fn tenths(parts: &[u64]) -> (u64, Vec<u64>) {
    let total = (parts.iter().sum::<u64>() * 10 + 512) / 1024;
    let mut out: Vec<u64> = parts.iter().map(|mb| mb * 10 / 1024).collect();
    let mut order: Vec<usize> = (0..parts.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(parts[i] * 10 % 1024));
    let missing = total.saturating_sub(out.iter().sum()) as usize;
    for &i in order.iter().take(missing) {
        out[i] += 1;
    }
    (total, out)
}

/// "12.3 GB: car team 7.1, Ducky itself 3.9, your other chats 1.3".
fn headline(ducky: u64, vm: u64, others: u64, chats: &[(String, u64)]) -> String {
    let mut chats = chats.to_vec();
    chats.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    // Two by name, and a third when it would be the only "other".
    let named = if chats.len() == 3 { 3 } else { 2 };
    let more: u64 = chats.iter().skip(named).map(|chat| chat.1).sum();
    let mut parts: Vec<(String, u64)> = chats.into_iter().take(named).collect();
    parts.extend([("Ducky itself".into(), ducky), ("the Linux VM".into(), vm), ("your other chats".into(), more), ("other programs Ducky started".into(), others)]);
    parts.sort_by_key(|part| std::cmp::Reverse(part.1));
    let (total, shares) = tenths(&parts.iter().map(|part| part.1).collect::<Vec<_>>());
    if total == 0 {
        // Too little for tenths of a GB: the biggest by name, never an empty list.
        return format!("{}: {}", size(parts.iter().map(|part| part.1).sum()), parts[0].0);
    }
    let tenth = |n: u64| format!("{}.{}", n / 10, n % 10);
    let words: Vec<String> = parts.iter().zip(&shares).filter(|(_, share)| **share > 0).map(|((name, _), share)| format!("{name} {}", tenth(*share))).collect();
    format!("{} GB: {}", tenth(total), words.join(", "))
}

fn ago(seconds: f64) -> String {
    match (seconds / 60.0).floor() as i64 {
        ..=0 => "less than a minute ago".into(),
        1 => "1 minute ago".into(),
        n => format!("{n} minutes ago"),
    }
}

/// The answer: `text`, `total_mb`, `rows` (biggest first; their `mb` add up to the total, and
/// each row's own parts to its `mb`) and `ended`.
fn report(used: &Tally, ended: &[Ended], names: &HashMap<String, Name>, at: f64) -> Value {
    let named = |chat: &str| names.get(chat).cloned().filter(|name| !name.title.is_empty()).unwrap_or_else(|| Name { title: "A chat that is gone".into(), ..Name::default() });
    let (window, background, plugins) = (in_mb(used.window), in_mb(used.background), in_mb(used.plugins));
    let (vm_programs, vm_cache) = (in_mb(used.vm_programs), in_mb(used.vm_cache));
    let (terminals, rest) = (in_mb(used.terminals), in_mb(used.rest));
    let ducky = window + background + plugins;
    let mut rows = vec![json!({"kind": "ducky", "title": "Ducky itself", "mb": ducky, "window_mb": window, "background_mb": background, "plugins_mb": plugins})];
    // The headline's: a team, or a chat in none, by id -> (title, MB).
    let mut groups: BTreeMap<String, (String, u64)> = BTreeMap::new();
    for (chat, part) in &used.chats {
        let name = named(chat);
        let (agent, shells, programs, containers) = (in_mb(part.agent), in_mb(part.shells), in_mb(part.programs), in_mb(part.containers));
        let mb = agent + shells + programs + containers;
        let mut top: Vec<(&String, &(usize, u64))> = part.names.iter().collect();
        top.sort_by(|a, b| b.1 .1.cmp(&a.1 .1));
        let top: Vec<Value> = top.into_iter().take(PROGRAM_ROWS).map(|(name, (count, bytes))| json!({"name": name, "count": count, "mb": in_mb(*bytes)})).collect();
        rows.push(json!({
            "kind": "chat", "id": chat, "title": name.title, "team_id": name.team_id, "team": name.team, "mb": mb,
            "agent_mb": agent, "shells_mb": shells, "programs_mb": programs, "containers_mb": containers, "processes": part.processes, "programs": top,
        }));
        let (id, title) = if name.team_id.is_empty() { (chat.clone(), name.title) } else { (name.team_id, name.team) };
        groups.entry(id).or_insert((title, 0)).1 += mb;
    }
    for row in [
        json!({"kind": "vm", "title": "Linux VM", "mb": vm_programs + vm_cache, "programs_mb": vm_programs, "file_cache_mb": vm_cache}),
        json!({"kind": "terminals", "title": "Your own terminals", "mb": terminals}),
        json!({"kind": "rest", "title": "Other programs Ducky started", "mb": rest}),
    ] {
        if row["mb"] != 0 {
            rows.push(row);
        }
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row["mb"].as_u64()));
    let total: u64 = rows.iter().filter_map(|row| row["mb"].as_u64()).sum();
    let ended: Vec<Value> = ended
        .iter()
        .map(|row| {
            let (title, peak) = (named(&row.chat).title, in_mb(row.peak));
            let text = format!("{title}: {}, up to {}, ended {}", row.name, size(peak), ago(at - row.at));
            json!({"id": row.chat, "title": title, "name": row.name, "peak_mb": peak, "ended_s_ago": (at - row.at).max(0.0).round(), "text": text})
        })
        .collect();
    let groups: Vec<(String, u64)> = groups.into_values().map(|(title, mb)| (title.chars().take(40).collect(), mb)).collect();
    json!({"text": headline(ducky, vm_programs + vm_cache, terminals + rest, &groups), "total_mb": total, "rows": rows, "ended": ended})
}

// ------------------------------------------------------------------------- this PC

/// Each chat's running CLI, as the plugin host noted it (`agent_pids/<chat>.json`, written by
/// `coding_agents/proc_exec.py`). A note older than its process is about another one: a host
/// that was killed left it, and the pid went on.
#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn agent_pids(base: &Path, procs: &Table) -> Vec<(i64, String)> {
    let mut out = Vec::new();
    for file in std::fs::read_dir(base.join("agent_pids")).into_iter().flatten().flatten() {
        let name = file.file_name().to_string_lossy().into_owned();
        let Some(chat) = name.strip_suffix(".json") else { continue };
        let note = std::fs::read(file.path()).ok().and_then(|text| serde_json::from_slice::<Value>(&text).ok());
        let written = file.metadata().and_then(|about| about.modified()).ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |at| at.as_secs_f64());
        if let Some(pid) = note.and_then(|note| note["pid"].as_i64()) {
            if procs.get(&pid).is_some_and(|proc| proc.started <= written + 2.0) {
                out.push((pid, chat.to_string()));
            }
        }
    }
    out
}

/// The VM's file cache and each chat's containers, from what was measured last: asks the VM
/// nothing. `None` when Ducky's VM is off.
fn inside_vm() -> Option<Inside> {
    use crate::sandbox::{inventory, stats, vm, watchdog};
    if !vm::pod_stats::machine_ready() {
        return None;
    }
    const BYTES: u64 = 1024 * 1024;
    let mut inside = Inside { cache: vm::memory_back::now().map_or(0, |memory| memory.cache_mb * BYTES), ..Inside::default() };
    let mut once = HashSet::new();
    for target in watchdog::rows_now().into_iter().chain(inventory::watched()).map(|row| row.target) {
        if matches!(target.measure, stats::Measure::Containers(_)) && once.insert((target.sandbox.clone(), target.name.clone())) {
            let mb = stats::meter().history(&target.name).last().map_or(0, |point| point.memory_mb);
            *inside.containers.entry(target.sandbox).or_default() += mb * BYTES;
        }
    }
    Some(inside)
}

/// One look at this PC. Blocks.
fn read(base: &Path) -> (Tally, Vec<Ended>, f64) {
    static LEDGER: Mutex<Option<Ledger>> = Mutex::new(None);
    let procs = proc::recent();
    let me = i64::from(std::process::id());
    let mut marks: BTreeMap<i64, Owner> = own_plugin_workers(base).into_keys().map(|pid| (pid, Owner::Plugins)).collect();
    // A worker's note can outlive it: only a pid that is still Ducky's or Python's counts.
    marks.retain(|pid, _| procs.get(pid).is_some_and(|proc| ducky_named(proc) || proc.name.to_lowercase().starts_with("python")));
    for (chat, agents, pids) in crate::terminals::manager::MANAGER.roots() {
        let owner = match (chat.is_empty(), agents) {
            (false, _) => Owner::Chat(chat, Work::Shell),
            (true, true) => Owner::Rest,
            (true, false) => Owner::Terminals,
        };
        marks.extend(pids.into_iter().map(|pid| (pid, owner.clone())));
    }
    for prog in crate::sandbox::programs::all().into_iter().filter(|prog| prog.alive()) {
        let pids = [Some(prog.pid), prog.walled_pid()];
        marks.extend(pids.into_iter().flatten().map(|pid| (i64::from(pid), Owner::Chat(prog.conv_id.clone(), Work::Program))));
    }
    marks.extend(agent_pids(base, &procs).into_iter().map(|(pid, chat)| (pid, Owner::Chat(chat, Work::Agent))));
    let inside = inside_vm();
    if inside.is_some() {
        let (names, _) = crate::sandbox::vm::pod_stats::vm_processes(crate::sandbox::vm::engine::Os::current());
        let ours = |proc: &&Proc| names.iter().any(|name| proc.name.trim_end_matches(".exe").eq_ignore_ascii_case(name));
        marks.extend(procs.values().filter(ours).map(|proc| (proc.pid, Owner::Vm)));
    }
    let roots = Roots { top: super::root(&procs, me), me, marks };
    let mut ledger = LEDGER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let ledger = ledger.get_or_insert_with(Ledger::default);
    let owners = owners(&procs, &roots, ledger, &|pid| proc::cmdline(pid).0);
    let at = now();
    ledger.note(&procs, &owners, at);
    (tally(&procs, &owners, &inside.unwrap_or_default()), ledger.ended(), at)
}

/// Each chat's title and its outermost team.
async fn names(api: &Api, ids: HashSet<String>) -> HashMap<String, Name> {
    let mut known: HashMap<String, Option<Value>> = HashMap::new();
    let mut out = HashMap::new();
    for id in ids {
        let mut name = Name::default();
        let mut cur = id.clone();
        for step in 0..8 {
            if let Entry::Vacant(slot) = known.entry(cur.clone()) {
                slot.insert(crate::agent::plans::team::chat(api, &cur).await);
            }
            let Some(Some(chat)) = known.get(&cur) else { break };
            let text = |key: &str| if truthy(&chat[key]) { pystr(&chat[key]).trim().to_string() } else { String::new() };
            if step == 0 {
                name.title = text("title");
            } else if truthy(&chat["is_group"]) {
                (name.team_id, name.team) = (cur.clone(), text("title"));
            }
            cur = text("parent_conv_id");
            if cur.is_empty() {
                break;
            }
        }
        out.insert(id, name);
    }
    out
}

static LAST: tokio::sync::Mutex<Option<(Instant, Value)>> = tokio::sync::Mutex::const_new(None);

/// Who uses the memory now ([`report`]); null when the look hung.
pub async fn look(api: &Arc<Api>) -> Value {
    let mut last = LAST.lock().await;
    if let Some((_, answer)) = last.as_ref().filter(|(at, _)| at.elapsed() < EVERY) {
        return answer.clone();
    }
    let base = api.repos.data_dir().to_path_buf();
    let Some((used, ended, at)) = probe(LOOK_LIMIT, move || Some(read(&base))).await else { return Value::Null };
    let ids = used.chats.keys().cloned().chain(ended.iter().map(|row| row.chat.clone())).collect();
    let answer = report(&used, &ended, &names(api, ids).await, at);
    *last = Some((Instant::now(), answer.clone()));
    answer
}

/// The person's Stop on a chat's row: its programs and its terminals end. The page stops the
/// turn itself first (`cancel_agent`); containers stay, as they are the Sandbox tab's to stop.
pub async fn stop_chat(api: &Arc<Api>, chat: &str) -> Value {
    if chat.is_empty() {
        return json!({"ok": false, "action": "stop_chat", "error": "Which chat?"});
    }
    let programs = crate::sandbox::programs::stop(chat, 0).await["stopped"].as_array().map_or(0, Vec::len);
    let terminals = crate::terminals::manager::MANAGER.close_chat_terminals(api, &[chat.to_string()], now(), true).await.len();
    *LAST.lock().await = None;
    json!({"ok": true, "action": "stop_chat", "programs_stopped": programs, "terminals_closed": terminals})
}

#[cfg(test)]
mod tests {
    use super::*;

    const GARAGE: &str = "11111111-2222-3333-4444-555555555555";
    const CITY: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const M: u64 = 1024 * 1024;

    /// (pid, parent, name, MB, started)
    type Line = (i64, i64, &'static str, u64, f64);

    fn table(rows: &[Line]) -> Table {
        rows.iter().map(|&(pid, ppid, name, mb, started)| (pid, Proc { pid, ppid, name: name.into(), shown: mb * M, rss: mb * M * 2, started, ..Proc::default() })).collect()
    }

    const PC: &[Line] = &[
        (1, 0, "explorer.exe", 200, 1.0),
        (2, 1, "chrome.exe", 4000, 2.0),
        (10, 1, "UEFN-Ducky.exe", 100, 10.0),
        (11, 10, "msedgewebview2.exe", 300, 11.0),
        (12, 10, "ducky-backend.exe", 500, 12.0),
        (13, 12, "UEFN-Ducky.exe", 400, 13.0),
        (14, 13, "python.exe", 90, 14.0),
        // Garage: its agent under the plugin host, a tool server of its own, and the shared one.
        (20, 13, "claude.exe", 600, 20.0),
        (21, 20, "UEFN-Ducky.exe", 60, 21.0),
        (22, 20, "UEFN-Ducky.exe", 70, 22.0),
        // Its terminal, a sandbox shell inside it, and Blender inside that.
        (30, 12, "bash.exe", 5, 30.0),
        (31, 30, "bash.exe", 5, 31.0),
        (32, 31, "blender.exe", 2000, 32.0),
        // City: a sandbox program whose walled child is outside the helper's tree.
        (40, 12, "walls.exe", 10, 40.0),
        (41, 1, "node.exe", 700, 41.0),
        // The person's: a terminal, UEFN opened from Ducky, and a Blender for a chat by its file.
        (50, 12, "powershell.exe", 80, 50.0),
        (51, 12, "UnrealEditorFortnite-Win64-Shipping.exe", 9000, 51.0),
        (52, 51, "FortniteClient-Win64-Shipping.exe", 5000, 52.0),
        (53, 13, "blender.exe", 1500, 53.0),
        (60, 12, "git.exe", 20, 60.0),
        (70, 1, "vmmemWSL", 0, 5.0),
    ];

    fn roots() -> Roots {
        let chat = |id: &str, work| Owner::Chat(id.into(), work);
        let marks = [
            (20, chat(GARAGE, Work::Agent)),
            (30, chat(GARAGE, Work::Shell)),
            (40, chat(CITY, Work::Program)),
            (41, chat(CITY, Work::Program)),
            (50, Owner::Terminals),
            (70, Owner::Vm),
        ];
        Roots { top: 10, me: 12, marks: marks.into() }
    }

    fn ask(pid: i64) -> Vec<String> {
        let line = match pid {
            13 => "UEFN-Ducky.exe --plugin-host".to_string(),
            21 => "UEFN-Ducky.exe bridge".to_string(),
            22 => "UEFN-Ducky.exe --shared-daemon".to_string(),
            53 => format!("blender.exe C:\\ProgramData\\Ducky\\sandboxes\\{CITY}\\work\\city.blend"),
            _ => String::new(),
        };
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn every_process_has_one_owner_and_the_rows_add_up() {
        let mut procs = table(PC);
        procs.get_mut(&70).unwrap().rss = 3000 * M;
        let owners = owners(&procs, &roots(), &mut Ledger::default(), &ask);
        let of = |pid: i64| owners.get(&pid).cloned();
        assert_eq!((of(10), of(11), of(12), of(13), of(14)), (Some(Owner::Window), Some(Owner::Window), Some(Owner::Background), Some(Owner::Plugins), Some(Owner::Plugins)));
        assert_eq!((of(21), of(22)), (Some(Owner::Chat(GARAGE.into(), Work::Agent)), Some(Owner::Background)), "the shared tool server is nobody's");
        assert_eq!(of(32), Some(Owner::Chat(GARAGE.into(), Work::Shell)), "a sandbox shell in a terminal is the chat's, all the way down");
        assert_eq!((of(41), of(53)), (Some(Owner::Chat(CITY.into(), Work::Program)), Some(Owner::Chat(CITY.into(), Work::Program))));
        assert_eq!((of(50), of(60), of(70)), (Some(Owner::Terminals), Some(Owner::Rest), Some(Owner::Vm)));
        assert_eq!((of(1), of(2), of(51), of(52)), (None, None, None, None), "the person's own programs are not counted");

        let inside = Inside { cache: 1200 * M, containers: [(CITY.to_string(), 800 * M)].into() };
        let used = tally(&procs, &owners, &inside);
        let team = Name { title: "City".into(), team_id: "t".into(), team: "Car team".into() };
        let names = HashMap::from([(GARAGE.to_string(), Name { title: "Garage".into(), ..team.clone() }), (CITY.to_string(), team)]);
        let out = report(&used, &[], &names, 100.0);
        let rows = out["rows"].as_array().unwrap();
        // All counted processes, and the VM by what Windows holds for it.
        let counted: u64 = owners.keys().map(|pid| if *pid == 70 { 3000 } else { procs[pid].shown / M }).sum();
        assert_eq!(out["total_mb"], counted);
        assert_eq!(rows.iter().map(|row| row["mb"].as_u64().unwrap()).sum::<u64>(), counted);
        for row in rows {
            let parts: u64 = row.as_object().unwrap().iter().filter(|(key, _)| key.ends_with("_mb")).filter_map(|(_, mb)| mb.as_u64()).sum();
            assert!(parts == 0 || parts == row["mb"].as_u64().unwrap(), "{row}");
        }
        let sizes: Vec<u64> = rows.iter().map(|row| row["mb"].as_u64().unwrap()).collect();
        assert!(sizes.is_sorted_by(|a, b| a >= b), "biggest first: {sizes:?}");
        let vm = rows.iter().find(|row| row["kind"] == "vm").unwrap();
        assert_eq!((&vm["programs_mb"], &vm["file_cache_mb"]), (&json!(1000), &json!(1200)), "the containers moved to their chat");
        assert_eq!(rows.iter().filter(|row| row["kind"] == "chat").map(|row| row["mb"].as_u64().unwrap()).sum::<u64>(), 5680);
        assert_eq!(out["text"], "9.2 GB: Car team 5.5, the Linux VM 2.2, Ducky itself 1.4, other programs Ducky started 0.1");
    }

    #[test]
    fn a_program_whose_parent_ended_stays_its_chats_and_a_pid_used_twice_does_not() {
        let mut ledger = Ledger::default();
        let mut look = |rows: &[Line], marks: &[(i64, Owner)], at: f64| {
            let procs = table(rows);
            let found = owners(&procs, &Roots { top: 10, me: 10, marks: marks.iter().cloned().collect() }, &mut ledger, &|_| Vec::new());
            ledger.note(&procs, &found, at);
            (found, ledger.ended())
        };
        let shell = [(30, Owner::Chat(GARAGE.into(), Work::Shell))];
        let ducky = (10, 1, "UEFN-Ducky.exe", 100, 10.0);
        look(&[ducky, (30, 10, "bash.exe", 5, 30.0), (31, 30, "blender.exe", 4800, 31.0)], &shell, 100.0);
        // The shell ended: what it started before, and what it started since the last look, stay.
        let (found, _) = look(&[ducky, (31, 30, "blender.exe", 300, 31.0), (33, 30, "node.exe", 50, 101.0)], &[], 105.0);
        assert_eq!(found.get(&31), Some(&Owner::Chat(GARAGE.into(), Work::Shell)));
        assert_eq!(found.get(&33), Some(&Owner::Chat(GARAGE.into(), Work::Shell)));
        // Both pids went to other programs, one a child of the new holder of the shell's pid.
        let (found, ended) = look(&[ducky, (30, 1, "chrome.exe", 900, 150.0), (31, 30, "chrome.exe", 900, 151.0)], &[], 160.0);
        assert_eq!(found.keys().copied().collect::<Vec<_>>(), [10]);
        assert_eq!(ended.first(), Some(&Ended { chat: GARAGE.into(), name: "Blender".into(), peak: 4800 * M, at: 160.0 }));
        let names = HashMap::from([(GARAGE.to_string(), Name { title: "Garage".into(), ..Name::default() })]);
        let said = report(&Tally::default(), &ended, &names, 290.0);
        assert_eq!(said["ended"][0]["text"], "Garage: Blender, up to 4.7 GB, ended 2 minutes ago");
        // Ten minutes later nothing is told any more.
        assert!(look(&[ducky], &[], 770.0).1.is_empty());
    }

    #[test]
    fn the_line_on_top_adds_up_and_names_the_biggest() {
        let gb = |tenths: u64| tenths * 1024 / 10 + 1;
        let one = |name: &str, tenths: u64| (name.to_string(), gb(tenths));
        assert_eq!(headline(gb(39), 0, 0, &[one("car team", 71), one("a", 5), one("b", 4), one("c", 2)]), "12.1 GB: car team 7.1, Ducky itself 3.9, your other chats 0.6, a 0.5");
        assert_eq!(headline(gb(16), 0, 0, &[]), "1.6 GB: Ducky itself 1.6");
        assert_eq!(headline(43, 0, 2, &[("a".into(), 5)]), "50 MB: Ducky itself", "too little for tenths");
        for parts in [vec![333, 333, 358], vec![1, 1, 1], vec![51, 51, 51, 51, 51], vec![], vec![7777, 1, 2049]] {
            let (total, shares) = tenths(&parts);
            assert_eq!(shares.iter().sum::<u64>(), total, "{parts:?}");
        }
    }

    #[test]
    fn a_chats_note_counts_only_for_the_process_it_was_written_for() {
        let base = std::env::temp_dir().join(format!("ducky-agent-pids-{}", std::process::id()));
        std::fs::create_dir_all(base.join("agent_pids")).unwrap();
        for (chat, pid) in [("a", 20), ("b", 21), ("gone", 99)] {
            std::fs::write(base.join(format!("agent_pids/{chat}.json")), json!({"pid": pid}).to_string()).unwrap();
        }
        std::fs::write(base.join("agent_pids/half.json"), "{").unwrap();
        // 21 started long after its note: the pid went to another program.
        let procs = table(&[(20, 1, "claude.exe", 1, 20.0), (21, 1, "chrome.exe", 1, now() + 3600.0)]);
        let found = agent_pids(&base, &procs);
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(found, [(20, "a".to_string())]);
    }

    #[test]
    fn titles_stay_out_of_the_report_auto_heal_reads() {
        // Only the window and this PC's tools ask `ducky_health_snapshot`; the report under it,
        // which auto-heal keeps records of, never holds the rows with chat titles.
        let source = include_str!("../health.rs");
        let report = &source[source.find("async fn snapshot(").unwrap()..source.find("fn sandbox_idle(").unwrap()];
        assert!(!report.contains("memory::look"));
    }
}
