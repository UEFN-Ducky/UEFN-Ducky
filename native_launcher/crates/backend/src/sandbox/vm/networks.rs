//! Shared networks (S7.7): sandboxes stay apart unless a chat joins a network on purpose.
//! `sandbox_network_join(name)` creates `ducky-net-<name>` in Ducky's Linux VM if missing
//! and connects each of this chat's running stack services, pods and VM boxes to it, each
//! reachable by its service name. Joining lets other sandboxes on the network reach these
//! services, so the tool asks first ([`allow_prompt`]) and status shows it.
//!
//! Who sits on which network lives in one backend [`Ledger`] file (all chats); the names a
//! chat joined live in its sandbox manifest (kind `network`), so a stack started later joins
//! them too ([`verified`]: `stacks` adds each to the stack's model as an external network).
//! A cleared chat leaves them all ([`leave_all`], from `teardown`).

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{Commands, JobSpec, OperationKey, OwnerKey, VmError};
use crate::sandbox::paths;

pub const MAX_NETWORKS: usize = 4;
pub const PREFIX: &str = "ducky-net-";
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
static LEDGER: Mutex<()> = Mutex::new(());

/// `^[a-z0-9][a-z0-9-]{0,30}$`.
pub fn net_name_ok(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if first_ok && rest_ok && name.len() <= 31 {
        Ok(())
    } else {
        Err(format!("Not a network name: {name:?}. Use 1-31 lowercase letters, digits or '-', starting with a letter or digit."))
    }
}

/// The Podman network behind a shared name.
pub fn network_id(name: &str) -> String {
    format!("{PREFIX}{name}")
}

/// The Allow card's text.
pub fn allow_prompt(name: &str) -> String {
    format!("Join the shared network {name}? Other sandboxes on it can reach this sandbox's services.")
}

/// One running container of this chat: a stack service, a pod or a VM box.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub container: String,
    /// The name other sandboxes reach it by (`http://<service>:<port>`).
    pub service: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seat {
    pub title: String,
    pub members: Vec<Member>,
}

/// network name → chat id → that chat's seat.
pub type Seats = BTreeMap<String, BTreeMap<String, Seat>>;

/// The ledger's file name in the sandboxes folder.
pub const LEDGER_FILE: &str = "networks.json";

/// No VM to ask: a leave still gives the seat back, and every podman step fails on its own.
pub struct NoVm;
impl Commands for NoVm {}

/// Every chat's seats, in one JSON file next to the sandboxes.
pub struct Ledger {
    pub path: PathBuf,
}

impl Ledger {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The one ledger, beside `sandbox`: every chat's sandbox folder sits in `paths::root()`,
    /// where the Sandbox tab keeps it too (`paths::root().join(LEDGER_FILE)`).
    pub fn beside(sandbox: &Path) -> Self {
        Self::new(sandbox.parent().map_or_else(paths::root, Path::to_path_buf).join(LEDGER_FILE))
    }

    pub fn read(&self) -> Seats {
        std::fs::read_to_string(&self.path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    fn write(&self, seats: &Seats) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(seats).map_err(|e| e.to_string())?;
        let part = self.path.with_extension("json.part");
        std::fs::write(&part, text).and_then(|_| std::fs::rename(&part, &self.path)).map_err(|e| format!("Could not save the network list: {e}"))
    }

    /// Read, change and save under one lock: two chats joining at once both land.
    fn update<T>(&self, change: impl FnOnce(&mut Seats) -> Result<T, String>) -> Result<T, String> {
        let _held = LEDGER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut seats = self.read();
        let out = change(&mut seats)?;
        self.write(&seats)?;
        Ok(out)
    }
}

/// Who is asking: the chat, its title (`chat_title`) and its sandbox folder (the manifest).
pub struct Chat<'a> {
    pub owner: &'a OwnerKey,
    pub title: &'a str,
    pub sandbox: &'a Path,
}

fn podman<E: Commands + ?Sized>(engine: &E, owner: &OwnerKey, args: &[&str]) -> Result<i32, String> {
    let job = JobSpec { program: "podman".into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout: STEP_TIMEOUT };
    let op = OperationKey(format!("net-{}-{}", owner.chat, args.join("-")));
    match engine.run(&op, owner, &job) {
        Ok(out) if out.exit_code == 0 || args[1] == "exists" => Ok(out.exit_code),
        Ok(out) => Err(format!("podman {} failed: {}", args[..2].join(" "), String::from_utf8_lossy(&out.stderr).trim())),
        Err(VmError::TimedOut { .. }) => Err(format!("podman {} timed out", args[..2].join(" "))),
        Err(error) => Err(error.to_string()),
    }
}

fn connect<E: Commands + ?Sized>(engine: &E, owner: &OwnerKey, net: &str, members: &[Member]) -> Result<(), String> {
    for m in members {
        podman(engine, owner, &["network", "connect", "--alias", &m.service, net, &m.container])?;
    }
    Ok(())
}

/// A service name already used on `name` by another chat.
fn clash(seats: &Seats, name: &str, chat: &str, members: &[Member]) -> Result<(), String> {
    let taken: Vec<&str> = seats.get(name).into_iter().flatten().filter(|(c, _)| *c != chat).flat_map(|(_, s)| s.members.iter().map(|m| m.service.as_str())).collect();
    match members.iter().find(|m| taken.contains(&m.service.as_str())) {
        Some(m) => Err(format!("Service name {} is already on {name}: rename one.", m.service)),
        None => Ok(()),
    }
}

/// `sandbox_network_join(name)`: create the network if missing, connect `members` by service
/// name, remember the name in the manifest. Call only after the Allow card said yes.
pub fn join<E: Commands + ?Sized>(engine: &E, ledger: &Ledger, me: &Chat, name: &str, members: &[Member]) -> Result<Value, String> {
    net_name_ok(name)?;
    let chat = me.owner.chat.as_str();
    let seats = ledger.read();
    let mine = seats.iter().filter(|(_, chats)| chats.contains_key(chat)).count();
    if !seats.get(name).is_some_and(|c| c.contains_key(chat)) && mine >= MAX_NETWORKS {
        return Err(format!("This sandbox is already on {MAX_NETWORKS} networks: leave one first."));
    }
    clash(&seats, name, chat, members)?;
    let net = network_id(name);
    if podman(engine, me.owner, &["network", "exists", &net])? != 0 {
        podman(engine, me.owner, &["network", "create", &net])?;
    }
    let had: Vec<Member> = seats.get(name).and_then(|c| c.get(chat)).map(|s| s.members.clone()).unwrap_or_default();
    let fresh: Vec<Member> = members.iter().filter(|m| !had.contains(m)).cloned().collect();
    connect(engine, me.owner, &net, &fresh)?;
    ledger.update(|seats| {
        clash(seats, name, chat, &fresh)?;
        let seat = seats.entry(name.into()).or_default().entry(chat.into()).or_default();
        seat.title = me.title.into();
        seat.members.extend(fresh.iter().cloned());
        Ok(())
    })?;
    if had.is_empty() && !remembered(me.sandbox).iter().any(|n| n == name) {
        paths::record(me.sandbox, "network", json!({"action": "join", "name": name}));
    }
    Ok(json!({"ok": true, "network": name, "connected": fresh.iter().map(|m| &m.service).collect::<Vec<_>>()}))
}

/// `sandbox_network_leave(name)`: disconnect this chat's containers; the last chat out
/// removes the network.
pub fn leave<E: Commands + ?Sized>(engine: &E, ledger: &Ledger, me: &Chat, name: &str) -> Result<Value, String> {
    net_name_ok(name)?;
    let chat = me.owner.chat.as_str();
    let net = network_id(name);
    let seat = ledger.read().get(name).and_then(|c| c.get(chat)).cloned();
    for m in seat.iter().flat_map(|s| &s.members) {
        // ponytail: a container that already stopped has left on its own; keep going.
        let _ = podman(engine, me.owner, &["network", "disconnect", &net, &m.container]);
    }
    let last = ledger.update(|seats| {
        let Some(chats) = seats.get_mut(name) else { return Ok(false) };
        chats.remove(chat);
        let empty = chats.is_empty();
        if empty {
            seats.remove(name);
        }
        Ok(empty)
    })?;
    // The seat is gone: the manifest says so too, even when the network itself can't go.
    if remembered(me.sandbox).iter().any(|n| n == name) {
        paths::record(me.sandbox, "network", json!({"action": "leave", "name": name}));
    }
    if last {
        podman(engine, me.owner, &["network", "rm", &net])?;
    }
    Ok(json!({"ok": true, "network": name, "removed": last}))
}

/// Every network this chat is on by either record: its manifest or a seat.
fn on_networks(ledger: &Ledger, me: &Chat) -> Vec<String> {
    let mut names = remembered(me.sandbox);
    names.extend(ledger.read().into_iter().filter(|(_, c)| c.contains_key(&me.owner.chat)).map(|(n, _)| n));
    names.sort();
    names.dedup();
    names
}

/// The chat is on a shared network: a clear has seats to give back.
pub fn on_any(ledger: &Ledger, me: &Chat) -> bool {
    !on_networks(ledger, me).is_empty()
}

/// `clear`: leave every network this chat joined, the names it left. Each is tried: one that
/// fails (the VM can't remove the network) never keeps the chat's seat on the others.
pub fn leave_all<E: Commands + ?Sized>(engine: &E, ledger: &Ledger, me: &Chat) -> Result<Vec<String>, String> {
    let names = on_networks(ledger, me);
    let failed: Vec<String> = names.iter().filter_map(|name| leave(engine, ledger, me, name).err()).collect();
    match failed.first() {
        Some(first) => Err(first.clone()),
        None => Ok(names),
    }
}

/// The networks this sandbox joined and hasn't left, from its manifest. S7.6 adds each to a
/// stack's checked model as an external network (`network_id`).
pub fn remembered(sandbox: &Path) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for event in paths::events(sandbox).iter().filter(|e| e["kind"] == "network") {
        let Some(name) = event["name"].as_str() else { continue };
        names.retain(|n| n != name);
        if event["action"] == "join" {
            names.push(name.into());
        }
    }
    names
}

/// The shared networks this chat may name as external in a compose file (`check_compose`'s
/// `joined`): remembered in its own manifest AND seated in the ledger. Either record alone
/// (a copied manifest, a stale seat) is not membership.
pub fn verified(ledger: &Ledger, me: &Chat) -> Vec<String> {
    let seats = ledger.read();
    remembered(me.sandbox).into_iter().filter(|n| seats.get(n).is_some_and(|c| c.contains_key(&me.owner.chat))).collect()
}

/// `status.networks`: each joined name with the titles of the other chats on it.
pub fn status(ledger: &Ledger, chat: &str) -> Value {
    let rows: Vec<Value> = ledger
        .read()
        .iter()
        .filter(|(_, chats)| chats.contains_key(chat))
        .map(|(name, chats)| {
            let others: Vec<&str> = chats.iter().filter(|(c, _)| *c != chat).map(|(_, s)| s.title.as_str()).collect();
            let services: Vec<&str> = chats[chat].members.iter().map(|m| m.service.as_str()).collect();
            json!({"name": name, "network": network_id(name), "services": services, "other_chats": others})
        })
        .collect();
    Value::Array(rows)
}

#[cfg(test)]
mod tests {
    use super::super::{JobResult, VmResult};
    use super::*;

    /// A fake VM: remembers which networks exist and records every podman job.
    #[derive(Default)]
    struct Vm {
        nets: Mutex<Vec<String>>,
        jobs: Mutex<Vec<Vec<String>>>,
    }

    impl Commands for Vm {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            job.validate()?;
            let a = job.args.clone();
            self.jobs.lock().unwrap().push(a.clone());
            let mut nets = self.nets.lock().unwrap();
            let code = match a[1].as_str() {
                "exists" => i32::from(!nets.contains(&a[2])),
                "create" => {
                    nets.push(a[2].clone());
                    0
                }
                "rm" => {
                    nets.retain(|n| n != &a[2]);
                    0
                }
                _ => 0,
            };
            Ok(JobResult { exit_code: code, stdout: Vec::new(), stderr: Vec::new() })
        }
    }

    impl Vm {
        fn jobs(&self, verb: &str) -> Vec<Vec<String>> {
            self.jobs.lock().unwrap().iter().filter(|a| a[1] == verb).cloned().collect()
        }
    }

    struct Setup {
        root: PathBuf,
        dirs: Vec<PathBuf>,
        ledger: Ledger,
        owners: Vec<OwnerKey>,
    }

    fn setup() -> Setup {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("ducky-net-test-{}-{n}", std::process::id()));
        let dirs: Vec<PathBuf> = ["a", "b"].iter().map(|c| root.join(c)).collect();
        dirs.iter().for_each(|d| std::fs::create_dir_all(d).unwrap());
        let ledger = Ledger::new(root.join("networks.json"));
        Setup { root, dirs, ledger, owners: vec![OwnerKey::new("a", "box"), OwnerKey::new("b", "box")] }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Setup {
        fn chat(&self, i: usize) -> Chat<'_> {
            Chat { owner: &self.owners[i], title: ["API chat", "Web chat"][i], sandbox: &self.dirs[i] }
        }
    }

    fn m(container: &str, service: &str) -> Member {
        Member { container: container.into(), service: service.into() }
    }

    #[test]
    fn joining_creates_the_network_once_and_connects_each_service_by_name() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-api", "api"), m("a-db", "db")]).unwrap();
        join(&vm, &s.ledger, &s.chat(1), "team-dev", &[m("b-web", "web")]).unwrap();
        assert_eq!(vm.jobs("create"), [["network", "create", "ducky-net-team-dev"]]);
        let connects = vm.jobs("connect");
        assert_eq!(connects.len(), 3);
        assert_eq!(connects[0], ["network", "connect", "--alias", "api", "ducky-net-team-dev", "a-api"]);
        assert_eq!(connects[2], ["network", "connect", "--alias", "web", "ducky-net-team-dev", "b-web"]);
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-api", "api")]).unwrap();
        assert_eq!(vm.jobs("connect").len(), 3, "joining again connects nothing twice");
        assert!(allow_prompt("team-dev").contains("Other sandboxes on it can reach this sandbox's services"));
    }

    #[test]
    fn a_bad_network_name_is_refused() {
        let (s, vm) = (setup(), Vm::default());
        for bad in ["", "-x", "Team", "a_b", "a b", "--rm", &"a".repeat(32)] {
            assert!(join(&vm, &s.ledger, &s.chat(0), bad, &[]).unwrap_err().starts_with("Not a network name"), "{bad}");
        }
        assert!(net_name_ok(&"a".repeat(31)).is_ok() && net_name_ok("0-x").is_ok());
        assert!(vm.jobs.lock().unwrap().is_empty());
        for n in ["n1", "n2", "n3", "n4"] {
            join(&vm, &s.ledger, &s.chat(0), n, &[]).unwrap();
        }
        assert!(join(&vm, &s.ledger, &s.chat(0), "n5", &[]).unwrap_err().contains("already on 4 networks"));
        assert!(join(&vm, &s.ledger, &s.chat(0), "n4", &[]).is_ok(), "rejoining one it is on is fine");
    }

    #[test]
    fn status_lists_networks_and_the_other_chats_on_them() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-api", "api")]).unwrap();
        join(&vm, &s.ledger, &s.chat(0), "solo", &[]).unwrap();
        join(&vm, &s.ledger, &s.chat(1), "team-dev", &[m("b-web", "web")]).unwrap();
        assert_eq!(
            status(&s.ledger, "a"),
            json!([
                {"name": "solo", "network": "ducky-net-solo", "services": [], "other_chats": []},
                {"name": "team-dev", "network": "ducky-net-team-dev", "services": ["api"], "other_chats": ["Web chat"]},
            ])
        );
        assert_eq!(status(&s.ledger, "b")[0]["other_chats"], json!(["API chat"]));
        assert_eq!(status(&s.ledger, "nobody"), json!([]));
    }

    #[test]
    fn the_last_chat_to_leave_removes_the_network() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-api", "api")]).unwrap();
        join(&vm, &s.ledger, &s.chat(1), "team-dev", &[m("b-web", "web")]).unwrap();
        assert_eq!(leave(&vm, &s.ledger, &s.chat(0), "team-dev").unwrap()["removed"], false);
        assert_eq!(vm.jobs("disconnect"), [["network", "disconnect", "ducky-net-team-dev", "a-api"]]);
        assert!(vm.jobs("rm").is_empty());
        assert!(remembered(s.chat(0).sandbox).is_empty());
        leave_all(&vm, &s.ledger, &s.chat(1)).unwrap();
        assert_eq!(vm.jobs("rm"), [["network", "rm", "ducky-net-team-dev"]]);
        assert!(s.ledger.read().is_empty());
        assert!(vm.nets.lock().unwrap().is_empty());
    }

    #[test]
    fn a_clear_without_a_vm_still_gives_every_seat_back() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "solo", &[m("a-api", "api")]).unwrap();
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-db", "db")]).unwrap();
        join(&vm, &s.ledger, &s.chat(1), "team-dev", &[m("b-web", "web")]).unwrap();
        assert!(on_any(&s.ledger, &s.chat(0)));
        // The last one out of `solo` can't remove it with no VM: the other seat still goes.
        assert!(leave_all(&NoVm, &s.ledger, &s.chat(0)).is_err());
        assert!(!on_any(&s.ledger, &s.chat(0)), "no seat or remembered network left");
        assert_eq!(status(&s.ledger, "a"), json!([]));
        assert_eq!(status(&s.ledger, "b")[0]["other_chats"], json!([]), "the other chat no longer lists it");
        // With a VM every leave works and the names come back.
        let (t, vm) = (setup(), Vm::default());
        join(&vm, &t.ledger, &t.chat(0), "solo", &[]).unwrap();
        assert_eq!(leave_all(&vm, &t.ledger, &t.chat(0)).unwrap(), ["solo"]);
        assert_eq!(Ledger::beside(&t.dirs[0]).path, t.ledger.path, "the ledger sits beside the sandboxes");
    }

    #[test]
    fn a_left_network_is_no_longer_remembered_for_a_later_stack() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[]).unwrap();
        join(&vm, &s.ledger, &s.chat(0), "other", &[]).unwrap();
        leave(&vm, &s.ledger, &s.chat(0), "other").unwrap();
        assert_eq!(remembered(s.chat(0).sandbox), ["team-dev"]);
        // A later stack gets these from its model (stacks.rs `attach_networks`), not a second join.
        let stacks = include_str!("stacks.rs");
        assert!(stacks.contains("let joined = networks::verified(&networks::Ledger::beside(ctx.sandbox), &me);") && stacks.contains("attach_networks(&mut checked, &joined)"));
    }

    #[test]
    fn only_a_membership_on_both_records_is_verified() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[]).unwrap();
        assert_eq!(verified(&s.ledger, &s.chat(0)), ["team-dev"]);
        assert!(verified(&s.ledger, &s.chat(1)).is_empty(), "another chat's seat is not this chat's");
        paths::record(s.chat(1).sandbox, "network", json!({"action": "join", "name": "team-dev"}));
        assert!(verified(&s.ledger, &s.chat(1)).is_empty(), "a manifest line alone is not membership");
        leave(&vm, &s.ledger, &s.chat(0), "team-dev").unwrap();
        let reloaded = Ledger::new(s.ledger.path.clone());
        assert!(verified(&reloaded, &s.chat(0)).is_empty(), "a leave survives a restart");
    }

    #[test]
    fn a_name_clash_is_reported() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-api", "api")]).unwrap();
        let err = join(&vm, &s.ledger, &s.chat(1), "team-dev", &[m("b-api", "api")]).unwrap_err();
        assert_eq!(err, "Service name api is already on team-dev: rename one.");
        assert_eq!(vm.jobs("connect").len(), 1, "nothing of B's was connected");
        assert!(status(&s.ledger, "b").as_array().unwrap().is_empty());
    }
}
