//! A traced run's rules (S3.9): the same walls, still blocking, plus a denial report in the
//! sandbox's `logs`. MXC never runs in `mode: "allow"` or `--audit` here: both switch the
//! walls off. The helper (`sandbox-exec`) passes [`DENIALS_ENV`] to MXC as the
//! `captureDenials` report file, with `retainEtl` false.

use super::net_rules::{self, Mode, Rules};
use super::vm::guest::{BOX_ROOT, FOLDERS};
use super::vm::mounts::git_mounts;
use super::walls::denials::{blocked, redact, report_in};
use super::walls::{Level, Loopback, Os, Policy};
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The variable that tells the walled helper where to write the denial report.
pub const DENIALS_ENV: &str = "DUCKY_WALLS_DENIALS";

/// A traced run: its rules, its report file and the variable that carries the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Traced {
    pub policy: Policy,
    pub report: PathBuf,
    pub env: (String, String),
}

/// Only Windows' native walls (MXC `captureDenials`) can record denials.
pub fn can_trace(os: Option<Os>, native: bool) -> bool {
    os == Some(Os::Windows) && native
}

/// `policy` with `trace` on and its report at `<sandbox>/logs/denials-<ms>.json`. `logs` is
/// never writable inside the walls: MXC writes the report from outside, so a grant there is
/// turned read-only.
pub fn traced(policy: &Policy, sandbox: &Path, ms: u64) -> Traced {
    let report = report_in(sandbox, ms);
    let logs = sandbox.join("logs");
    let mut policy = policy.clone();
    policy.trace = true;
    let (inside, rw): (Vec<_>, Vec<_>) = policy.rw.drain(..).partition(|p| p.starts_with(&logs));
    policy.rw = rw;
    for p in inside {
        if !policy.ro.contains(&p) {
            policy.ro.push(p);
        }
    }
    let env = (DENIALS_ENV.to_string(), report.display().to_string());
    Traced { policy, report, env }
}

/// Answered when a chat asks for another chat's sandbox rules.
pub const NOT_YOURS: &str = "Those sandbox rules belong to another chat; a chat reads only its own.";
pub const VM_BACKEND: &str = "Ducky Linux VM";

/// `sandbox_rules(conv_id)` for the access pane (S8.20's `SandboxRules`): read-only, and never
/// carries tokens, environment values, the pidfile or the person's home folder.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SandboxRules {
    /// "native", "linux_vm" or "none".
    pub walls: &'static str,
    pub walls_backend: String,
    pub write: Vec<String>,
    pub read: Vec<String>,
    pub network: Network,
    /// The person's network rule for this project's containers: `{mode, allow, block, words}`,
    /// or `{error}` when it can't be read (then no container starts).
    pub project_rule: Value,
    /// S3.9's newest denial report: `{target, at, op?, program?}`.
    pub blocked: Vec<Value>,
}

/// What a walled program can really reach: what the OS backend enforces, never just what the
/// policy asks. Unsure = reachable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Network {
    pub internet: bool,
    pub home_network: bool,
    pub this_pc: bool,
    /// One plain sentence per place the OS enforces less than Ducky asks; empty when none.
    pub limits: Vec<String>,
}

impl Network {
    fn all(open: bool) -> Network {
        Network { internet: open, home_network: open, this_pc: open, limits: vec![] }
    }
}

/// A Mac's local ports, open by Ducky's own rule (`walls/macos.rs` `mac_loopback`, S1.8), not by
/// the person: the same words as [`super::local_servers::WHY_OPEN`], and why.
pub const MAC_LOCAL_PORTS_OPEN: &str = "Local ports open: programs in this sandbox can reach every local port on this Mac. On macOS closing them would also cut a sandbox off from its own servers.";

/// The network `policy` really gives a walled program on `os`'s native walls.
///
/// Mirrors `walls::policy::egress_deny` (S2.4b): MXC 1.2.0's Seatbelt takes no address or port
/// rules, so on a Mac with internet on the home network and every local port stay reachable.
/// Windows and Linux deny the home-network ranges on the way out when `lan` is off; their
/// `this_pc` follows `loopback` (Windows sets it closed, S1.6).
pub fn network_for(os: Os, policy: &Policy) -> Network {
    let open_loopback = policy.loopback == Loopback::Open;
    if os != Os::Mac {
        // On Windows loopback opens only through the person's "allow local servers" switch
        // (`walls/windows.rs` `win_loopback`): say the walls are weaker and who chose it.
        let limits = if os == Os::Windows && open_loopback {
            vec![format!("{} Allowed by you.", super::local_servers::WHY_OPEN)]
        } else {
            vec![]
        };
        return Network { internet: policy.egress, home_network: policy.lan, this_pc: open_loopback, limits };
    }
    let mut weaker: Vec<&str> = Vec::new();
    if policy.egress && !policy.lan {
        weaker.push("the home network");
    }
    if policy.egress && !open_loopback {
        weaker.push("this Mac's local ports");
    }
    if !policy.deny_ports.is_empty() {
        weaker.push("single ports");
    }
    let mut limits = match weaker.split_last() {
        None => vec![],
        Some((last, [])) => vec![format!("macOS cannot block {last} for a walled program.")],
        Some((last, rest)) => vec![format!("macOS cannot block {} or {last} for a walled program.", rest.join(", "))],
    };
    // Open without the person choosing it is still a limit they are told (S1.8).
    if open_loopback {
        limits.push(MAC_LOCAL_PORTS_OPEN.to_string());
    }
    Network {
        internet: policy.egress,
        home_network: policy.lan || policy.egress,
        this_pc: open_loopback || policy.egress,
        limits,
    }
}

/// Said while the VM's firewall gave no answer yet (it answers when the VM starts).
pub const FIREWALL_UNKNOWN: &str = "The Linux VM's firewall has not answered yet, so the home network and this PC count as reachable.";

/// A box's network: the project's rule, and what the VM's firewall really loaded
/// (`host_blocked` in `status`, true only when the rules for this PC and for the home network
/// were both read back). Unknown = reachable, as for walled programs. Under a rule there is no
/// route at all, whatever the firewall says.
fn vm_network(rules: &Result<Rules, String>, status: &Value) -> Network {
    match rules {
        Err(_) => return Network::all(false),
        Ok(rules) if !rules.is_open() => {
            let limits = if rules.mode == Mode::Closed { vec![] } else { vec![format!("Network rule: {}.", rules.words()), net_rules::LIMITS.to_string()] };
            return Network { internet: rules.mode != Mode::Closed, home_network: false, this_pc: false, limits };
        }
        Ok(_) => {}
    }
    let closed = status["host_blocked"] == true;
    Network { internet: true, home_network: !closed, this_pc: !closed, limits: if closed { vec![] } else { vec![FIREWALL_UNKNOWN.to_string()] } }
}

/// The walls' own network, with the one part of a project's rule they know: on or off. The
/// policy decides what is enforced; this only says that single names are not.
fn native_network(mut net: Network, rules: &Result<Rules, String>) -> Network {
    if net.internet && rules.as_ref().is_ok_and(|r| !r.is_open()) {
        net.limits.push(net_rules::NATIVE.to_string());
    }
    net
}

/// The rules `caller` may see for `conv_id`'s sandbox at `sandbox`. `level` / `backend` are the
/// walls this machine uses; `policy` is the chat's computed rules (`policy_for`, S3.1), built
/// only for native walls. A Linux VM sandbox shows its recorded box mounts (S6.4): no engine is
/// asked, so reading rules never starts a guest.
pub fn sandbox_rules(
    caller: &str,
    conv_id: &str,
    sandbox: &Path,
    level: &Level,
    backend: &str,
    home: Option<&Path>,
    policy: impl FnOnce(&str) -> Result<Policy, String>,
) -> Result<SandboxRules, String> {
    if conv_id.is_empty() || caller != conv_id {
        return Err(NOT_YOURS.to_string());
    }
    let shown = |paths: &[PathBuf]| -> Vec<String> { paths.iter().map(|p| redact(&p.to_string_lossy(), home)).collect() };
    // The box's folders, then S6.8's git mounts (paths inside the box), each by its own
    // read-only flag. Read from the sandbox's records only: no engine, no guest start.
    let box_paths = |ro: bool| -> Vec<String> {
        let folders = FOLDERS.iter().filter(|&&(_, r)| r == ro).map(|(n, _)| format!("{BOX_ROOT}/{n}"));
        let git = git_mounts(sandbox).into_iter().filter(|m| m.read_only == ro).map(|m| redact(&m.guest, home));
        folders.chain(git).collect()
    };
    let rule = net_rules::rules_for(conv_id);
    let (walls, walls_backend, write, read, network) = match level {
        Level::Native => {
            let p = policy(conv_id)?;
            // ponytail: no host OS = no native walls; Mac is the weakest answer if it happens.
            let net = native_network(network_for(Os::host().unwrap_or(Os::Mac), &p), &rule);
            ("native", backend.to_string(), shown(&p.rw), shown(&p.ro), net)
        }
        // Ducky reaches the box through the relay only. The status is the last one heard: no
        // engine is asked.
        Level::Vm => ("linux_vm", VM_BACKEND.to_string(), box_paths(false), box_paths(true), vm_network(&rule, &super::vm::status())),
        Level::Off => ("none", String::new(), vec![], vec![], Network::all(true)),
        // Runs are refused: nothing reaches anything.
        Level::Missing(_) => ("none", String::new(), vec![], vec![], Network::all(false)),
    };
    let project_rule = match rule {
        Ok(r) => serde_json::json!({"mode": r.mode, "allow": r.allow, "block": r.block, "words": r.words()}),
        Err(why) => serde_json::json!({"error": why}),
    };
    Ok(SandboxRules { walls, walls_backend, write, read, network, project_rule, blocked: blocked(sandbox, home) })
}

#[cfg(test)]
mod tests {
    use super::super::walls::fixtures::policy;
    use super::*;

    #[test]
    fn a_trace_sets_block_mode_and_a_report_in_logs() {
        let sbx = Path::new("/sbx");
        let base = Policy { rw: vec!["/sbx/work".into(), "/sbx/logs".into()], ..policy() };
        let t = traced(&base, sbx, 1234);

        assert!(t.policy.trace);
        assert_eq!(t.report, PathBuf::from("/sbx/logs/denials-1234.json"));
        assert_eq!(t.env, (DENIALS_ENV.to_string(), t.report.display().to_string()));
        assert!(!t.policy.rw.iter().any(|p| p.starts_with("/sbx/logs")), "logs stay read-only inside the walls");
        assert!(t.policy.ro.contains(&PathBuf::from("/sbx/logs")));
        assert_eq!(Policy { trace: false, rw: base.rw.clone(), ro: base.ro.clone(), ..t.policy.clone() }, base, "nothing else loosens");

        let json = serde_json::to_string(&t.policy).unwrap().to_lowercase();
        assert!(!json.contains("\"allow\"") && !json.contains("audit"), "the walls keep blocking");
    }

    fn never(_: &str) -> Result<Policy, String> {
        panic!("no policy is built (and no guest started) for these rules")
    }

    fn temp_sandbox() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-rules-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        dir
    }

    #[test]
    fn an_owned_native_sandbox_shows_its_policy_without_secrets() {
        let sbx = temp_sandbox();
        let home = Path::new("/home/person");
        let p = Policy {
            rw: vec!["/home/person/sbx/work".into()],
            ro: vec!["/tools".into()],
            env_keep: vec!["GITHUB_TOKEN".into()],
            pidfile: Some("/home/person/sbx/pid".into()),
            loopback: Loopback::Open,
            ..policy()
        };
        let r = sandbox_rules("chat-1", "chat-1", &sbx, &Level::Native, "processcontainer", Some(home), |owner| {
            assert_eq!(owner, "chat-1");
            Ok(p.clone())
        })
        .unwrap();
        assert_eq!((r.walls, r.walls_backend.as_str()), ("native", "processcontainer"));
        assert_eq!(r.write, ["~/sbx/work"]);
        assert_eq!(r.read, ["/tools"]);
        assert_eq!(r.network, network_for(Os::host().unwrap_or(Os::Mac), &p), "what this OS enforces");
        assert!(r.blocked.is_empty());
        let json = serde_json::to_string(&r).unwrap();
        for secret in ["GITHUB_TOKEN", "pid", "ducky-sbx", "/home/person", "env"] {
            assert!(!json.contains(secret), "{secret} leaked: {json}");
        }
        let _ = std::fs::remove_dir_all(&sbx);
    }

    #[test]
    fn a_foreign_sandbox_is_refused() {
        let sbx = temp_sandbox();
        assert_eq!(sandbox_rules("chat-1", "chat-2", &sbx, &Level::Native, "x", None, never).unwrap_err(), NOT_YOURS);
        assert_eq!(sandbox_rules("", "", &sbx, &Level::Native, "x", None, never).unwrap_err(), NOT_YOURS);
        let _ = std::fs::remove_dir_all(&sbx);
    }

    #[test]
    fn a_guest_sandbox_shows_its_box_mounts_without_starting_it() {
        let sbx = temp_sandbox();
        // `never` panics if a policy is built; no engine is passed, so nothing can start.
        let r = sandbox_rules("c", "c", &sbx, &Level::Vm, "ignored", None, never).unwrap();
        assert_eq!((r.walls, r.walls_backend.as_str()), ("linux_vm", VM_BACKEND));
        assert_eq!(r.write, ["/sandbox/work", "/sandbox/downloads", "/sandbox/home", "/sandbox/appdata", "/sandbox/temp"]);
        assert_eq!(r.read, ["/sandbox/logs"]);
        assert!(r.network.internet);
        assert_eq!(r.project_rule["mode"], "open");
        let _ = std::fs::remove_dir_all(&sbx);
    }

    #[test]
    fn an_unloaded_firewall_is_not_called_closed() {
        let open = Ok(Rules::default());
        let loaded = vm_network(&open, &serde_json::json!({"host_blocked": true}));
        assert_eq!(loaded, Network { internet: true, home_network: false, this_pc: false, limits: vec![] });
        // Not loaded, and never asked: both count as reachable, and it is said.
        for status in [serde_json::json!({"host_blocked": false}), serde_json::json!({}), Value::Null] {
            let n = vm_network(&open, &status);
            assert!(n.home_network && n.this_pc, "{status}");
            assert_eq!(n.limits, [FIREWALL_UNKNOWN]);
        }
    }

    #[test]
    fn a_project_rule_is_told() {
        let listed = Rules { mode: Mode::Listed, allow: ["github.com".to_string()].into(), ..Rules::default() };
        let n = vm_network(&Ok(listed.clone()), &Value::Null);
        assert!(n.internet && !n.home_network && !n.this_pc, "no route but the gate, which refuses private addresses");
        assert_eq!(n.limits, ["Network rule: only 1 name.", net_rules::LIMITS]);
        let none = Rules { mode: Mode::Closed, ..Rules::default() };
        assert_eq!(vm_network(&Ok(none), &Value::Null), Network::all(false));
        assert_eq!(vm_network(&Err("damaged".into()), &Value::Null), Network::all(false), "nothing starts then");
        // Programs on this PC know on and off only: with a list they stay open, and that is said.
        let native = native_network(network_for(Os::Windows, &Policy { egress: true, ..policy() }), &Ok(listed));
        assert!(native.internet && native.limits.contains(&net_rules::NATIVE.to_string()));
        assert!(native_network(network_for(Os::Windows, &Policy { egress: true, ..policy() }), &Ok(Rules::default())).limits.is_empty());
    }

    #[test]
    fn a_guest_sandbox_lists_its_git_mounts() {
        use crate::sandbox::gitops::tests::{record_rows, repo_with_worktree};
        let base = std::env::temp_dir().join(format!("ducky-rules-git-{}", crate::api::uuid4()));
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        record_rows(&sandbox, &[(&repo, &tree)]);

        // `never` panics if a policy is built; no engine is passed, so no guest can start.
        let r = sandbox_rules("c", "c", &sandbox, &Level::Vm, "", None, never).unwrap();
        assert_eq!(r.write[0], "/sandbox/work");
        for part in ["/repo-git/0/objects", "/repo-git/0/worktrees/wt"] {
            assert!(r.write.iter().any(|w| w == part), "{part} writable: {:?}", r.write);
        }
        assert!(r.read.contains(&"/sandbox/logs".to_string()));
        assert!(r.read.contains(&"/repo-git/0".to_string()), "the repo's git folder is read-only: {:?}", r.read);
        assert!(r.write.iter().chain(&r.read).all(|p| p.starts_with('/')), "only paths inside the box: {r:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_newest_denials_are_in_blocked() {
        let sbx = temp_sandbox();
        let report = serde_json::json!({"denials": [{"path": "/home/person/.ssh/id_ed25519", "op": "read"}]});
        std::fs::write(report_in(&sbx, 9000), report.to_string()).unwrap();
        let r = sandbox_rules("c", "c", &sbx, &Level::Native, "bubblewrap", Some(Path::new("/home/person")), |_| Ok(policy())).unwrap();
        assert_eq!(r.blocked, [serde_json::json!({"target": "~/.ssh/id_ed25519", "at": 9, "op": "read"})]);
        let _ = std::fs::remove_dir_all(&sbx);
    }

    #[test]
    fn a_missing_policy_is_an_error_and_no_walls_say_none() {
        let sbx = temp_sandbox();
        let err = sandbox_rules("c", "c", &sbx, &Level::Native, "seatbelt", None, |_| Err("rules not connected".into()));
        assert_eq!(err.unwrap_err(), "rules not connected");
        let missing = sandbox_rules("c", "c", &sbx, &Level::Missing("fix".into()), "", None, never).unwrap();
        assert_eq!(missing.walls, "none");
        assert!(!missing.network.internet && missing.write.is_empty());
        assert_eq!(sandbox_rules("c", "c", &sbx, &Level::Off, "", None, never).unwrap().walls, "none");
        let _ = std::fs::remove_dir_all(&sbx);
    }

    #[test]
    fn a_mac_with_internet_reports_the_home_network_and_this_mac_as_reachable() {
        // Ducky asks for the home network and local ports closed; Seatbelt can't hold either.
        let asked = Policy { egress: true, lan: false, loopback: Loopback::Closed, deny_ports: vec![], ..policy() };
        let n = network_for(Os::Mac, &asked);
        assert!(n.internet && n.home_network && n.this_pc);
        assert_eq!(n.limits, ["macOS cannot block the home network or this Mac's local ports for a walled program."]);

        let ports = network_for(Os::Mac, &Policy { deny_ports: vec![445], ..asked.clone() });
        assert_eq!(ports.limits.len(), 1, "one sentence");
        assert!(ports.limits[0].contains("the home network, this Mac's local ports or single ports"));

        let offline = network_for(Os::Mac, &Policy { egress: false, ..asked });
        assert!(!offline.internet && !offline.home_network && !offline.this_pc && offline.limits.is_empty());
    }

    #[test]
    fn a_mac_says_its_local_ports_are_open() {
        // The rules a Mac sandbox really gets: loopback open by Ducky's own rule (E8).
        let sbx = Path::new("/Users/p/Library/Application Support/UEFN-Ducky/sandboxes/c1");
        let mac = super::super::walls::macos::mac_rules(sbx, Path::new("/Users/p"), &[], "c");
        assert_eq!(mac.loopback, Loopback::Open);
        let n = network_for(Os::Mac, &mac);
        assert!(n.this_pc, "reachable");
        assert_eq!(n.limits, [MAC_LOCAL_PORTS_OPEN], "and said so");
        assert!(!n.limits.iter().any(|l| l.contains("socket")), "Unix sockets outside the sandbox are closed (vendor/mxc-sdk/PATCH.md)");
        assert!(MAC_LOCAL_PORTS_OPEN.starts_with("Local ports open: programs in this sandbox can reach every local port on this Mac."));
        assert!(!n.limits.iter().any(|l| l.contains("Allowed by you")), "the person did not choose it");
        // The same rules on the other systems say nothing new.
        for os in [Os::Windows, Os::Linux] {
            assert!(!network_for(os, &mac).limits.iter().any(|l| l.contains("Mac") || l.contains("macOS")));
        }
        // No internet and loopback closed: MXC writes no outbound allow, so nothing is a limit.
        let offline = Policy { egress: false, lan: false, loopback: Loopback::Closed, ..mac };
        assert!(network_for(Os::Mac, &offline).limits.is_empty());
    }

    #[test]
    fn windows_reports_both_as_blocked() {
        let p = Policy { egress: true, lan: false, loopback: Loopback::Closed, deny_ports: vec![445], ..policy() };
        let n = network_for(Os::Windows, &p);
        assert_eq!(n, Network { internet: true, home_network: false, this_pc: false, limits: vec![] });
    }

    #[test]
    fn an_allowed_windows_sandbox_says_local_ports_are_open_by_the_person() {
        let p = Policy { egress: true, lan: false, loopback: Loopback::Open, deny_ports: vec![], ..policy() };
        let n = network_for(Os::Windows, &p);
        assert!(n.this_pc && n.internet && !n.home_network);
        assert_eq!(n.limits.len(), 1);
        assert!(n.limits[0].starts_with(super::super::local_servers::WHY_OPEN), "{:?}", n.limits);
        assert!(n.limits[0].ends_with("Allowed by you."));
        // Linux's open loopback is its own rule, not the person's switch.
        assert!(network_for(Os::Linux, &p).limits.is_empty());
    }

    #[test]
    fn linux_follows_its_rules() {
        let closed = Policy { egress: true, lan: false, loopback: Loopback::Closed, ..policy() };
        assert_eq!(network_for(Os::Linux, &closed), Network { internet: true, home_network: false, this_pc: false, limits: vec![] });
        let open = Policy { lan: true, loopback: Loopback::Open, ..closed };
        let n = network_for(Os::Linux, &open);
        assert!(n.home_network && n.this_pc && n.limits.is_empty());
    }

    #[test]
    fn limits_is_empty_when_nothing_is_weaker() {
        // A Mac with the internet off: nothing gets out, so nothing is weaker than asked.
        let mac = Policy { egress: false, lan: false, loopback: Loopback::Closed, deny_ports: vec![], ..policy() };
        assert!(network_for(Os::Mac, &mac).limits.is_empty());
        for os in [Os::Windows, Os::Linux] {
            assert!(network_for(os, &policy()).limits.is_empty());
        }
        let network = vm_network(&Ok(Rules::default()), &serde_json::json!({"host_blocked": true}));
        assert!(network.limits.is_empty());
        let json = serde_json::to_value(&network).unwrap();
        assert_eq!(json["limits"], serde_json::json!([]), "the field is always sent");
    }

    #[test]
    fn only_native_windows_walls_trace() {
        assert!(can_trace(Some(Os::Windows), true));
        assert!(!can_trace(Some(Os::Windows), false));
        assert!(!can_trace(Some(Os::Linux), true));
        assert!(!can_trace(Some(Os::Mac), true));
        assert!(!can_trace(None, true));
    }
}
