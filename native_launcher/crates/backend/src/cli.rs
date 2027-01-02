//! The backend's command line, shared by `Ducky-Backend` and the launcher's `--backend`
//! role (`Ducky-Launcher.exe --backend`: the backend under the window's own image name, so
//! Task Manager keeps Ducky in one row).
//!
//! `[--port N]`: bind loopback, say hello on stdout, serve until stdin closes (the launcher
//! went away) or a `bye` line arrives. A `call` line on stdin is the window's own call
//! (`serve` answers it on stdout).
//!
//! `migrate <ducky.db> [--to N]`: bring that database to this build's schema, print one
//! JSON line and end.
//!
//! `--browser-relock <pid> <profile>`: once that process and its browser have exited, lock
//! that profile's saved browser logins again (`api::browser_vault_guard::start_helper`
//! starts it). Only a profile under Ducky's own `browser_logins` folder.
//!
//! `--update-probe <out.json>`: the update check (and on CI a Restart) the Mac install
//! check drives.
//!
//! `--verify-panel <out.json>`: the installer's gate, the packaged panel
//! (`_internal/frontend/ui_web`) matches its recovery archive.
//!
//! `--ensure-panel <dist>`: print the folder to serve that UI from: `dist` when it matches
//! its `panel-dist.zip`, else a copy rebuilt from it (the launcher asks).
//!
//! `mcp`: the MCP server on stdin/stdout, for an IDE's agent.
//!
//! `read-pdf`: one PDF from the web, the file on stdin and its text as JSON on stdout, with
//! little memory and time (`tools_web::pdf` starts it). No port, no database, no file.
//!
//! `dictate-offline <model>`: the offline speech engine in a process of its own, one phrase a
//! line on stdin and stdout (`voice::parakeet` starts it). No port, no database.
//!
//! `lore-library <status|drop|revert> <island>`: one call of Lore's library in a process of
//! its own, whose memory ends with it (`verse_editor::lore_ffi` and the plugin host start it).
//!
//! `sandbox <command> …`: the person's command line for sandboxes (`sandbox::cli`), and
//! `sandbox-connect <chat>`: what `ssh` starts to reach a Linux sandbox (`sandbox::ssh_door`).
//! Both ask the running Ducky and start no server of their own.
//!
//! `plain-keys`: switch win32 input mode off in the console this runs in
//! (`terminals::plain_keys` starts it, on Windows).
//!
//! The walled sandbox's own commands ([`SandboxRole`]), routed before any app start, tokio
//! runtime or data-folder access:
//! - `sandbox-exec -- <program> [args…]`: the helper that starts one walled command
//!   (`sandbox::walls::helper`); the words after `--` pass through untouched.
//! - `sandbox-relay --spec <relay.json>`: a walled run's network relay.
//! - `sandbox-check [--full] [--cluster] [--mode quick|full|cluster] [--out <report.json>]`:
//!   this PC's sandbox, line by line (`sandbox::check`).
//! - `sandbox-close --after <pid> [--vm] [--own <chat>,<chat>] [--cluster]`: once that Ducky has closed, stop the
//!   machines it left on (`sandbox::vm::at_close::hand_over` starts it).
//! - `--remove-sandbox-vm`: the uninstallers remove Ducky's sandbox VM (`sandbox::vm::uninstall`,
//!   which refuses while work runs or saved data has no recovery copy).
//!
//! A bad call prints its usage and exits [`EXIT_USAGE`]; a role this build has no handler
//! for exits [`EXIT_UNAVAILABLE`]. No window, no server either way.
#![allow(clippy::disallowed_methods)] // the process's entry: blocking stdin and exits by design

use std::io::{BufRead, Write};
use std::process::ExitCode;

use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::terminals::plain_keys::{self, COMMAND as PLAIN_KEYS};
use crate::tools_web::pdf::{self, WORD as READ_PDF};
use crate::verse_editor::lore_ffi::{self, WORD as LORE_LIBRARY};
use crate::voice::parakeet::{self, WORD as DICTATE_OFFLINE};

/// `heap-profile` builds: every allocation goes through dhat, so `serve` can report who made it.
/// Here rather than in a `main.rs`: both binaries (`Ducky-Backend`, the launcher's `--backend`) get it.
#[cfg(feature = "heap-profile")]
#[global_allocator]
static HEAP: dhat::Alloc = dhat::Alloc;

/// The first word of each command this answers, `--backend`'s own arguments aside.
pub const COMMANDS: [&str; 13] = ["mcp", "bridge", "migrate", PLAIN_KEYS, READ_PDF, DICTATE_OFFLINE, LORE_LIBRARY, "--browser-relock", "--update-probe", "--verify-panel", "--ensure-panel", REMOVE_SANDBOX_VM, SANDBOX];

/// The person's command line for sandboxes; its words follow (`sandbox list`).
pub const SANDBOX: &str = "sandbox";

/// Every `sandbox-*` first word belongs to the backend, unknown ones too (they are refused
/// there with usage, never taken for a launch).
pub const SANDBOX_PREFIX: &str = "sandbox-";

/// The uninstallers' word (AppRun, the Windows uninstaller).
pub const REMOVE_SANDBOX_VM: &str = "--remove-sandbox-vm";

/// Whether `word`, argv's first, is a backend command rather than a launch.
pub fn is_command(word: &str) -> bool {
    COMMANDS.contains(&word) || word.starts_with(SANDBOX_PREFIX)
}

/// Whether `word` goes to [`dispatch_sandbox`].
fn is_sandbox_word(word: &str) -> bool {
    word.starts_with(SANDBOX_PREFIX) || word == REMOVE_SANDBOX_VM
}

/// A malformed sandbox call: unknown role, missing, repeated or unknown flag (`EX_USAGE`).
pub const EXIT_USAGE: u8 = 64;
/// A well-formed sandbox call this build has no handler for (`EX_UNAVAILABLE`).
pub const EXIT_UNAVAILABLE: u8 = 69;

/// The walled sandbox's backend roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxRole {
    /// `sandbox-exec -- <program> [args…]`: start one walled command.
    Exec,
    /// `sandbox-relay --spec <relay.json>`: the network relay for a walled run.
    Relay,
    /// `sandbox-check [--full] [--cluster] [--mode …] [--out <report.json>]`.
    Check,
    /// `sandbox-close --after <pid> [--vm] [--own <chat>,<chat>] [--cluster]`: a closed Ducky's machines stop.
    Close,
    /// `--remove-sandbox-vm`: remove Ducky's sandbox VM.
    RemoveVm,
}

/// What a role accepts after its word.
pub struct Shape {
    /// Flags that must be there, each with one value.
    pub required: &'static [&'static str],
    /// Flags that may be there, each with one value.
    pub optional: &'static [&'static str],
    /// Flags with no value.
    pub switches: &'static [&'static str],
    /// `-- <program> [args…]` instead of flags.
    pub program: bool,
}

impl SandboxRole {
    pub const ALL: [SandboxRole; 5] = [SandboxRole::Exec, SandboxRole::Relay, SandboxRole::Check, SandboxRole::Close, SandboxRole::RemoveVm];

    pub fn name(self) -> &'static str {
        match self {
            SandboxRole::Exec => "sandbox-exec",
            SandboxRole::Relay => "sandbox-relay",
            SandboxRole::Check => "sandbox-check",
            SandboxRole::Close => crate::sandbox::vm::at_close::WORD,
            SandboxRole::RemoveVm => REMOVE_SANDBOX_VM,
        }
    }

    pub fn from_name(word: &str) -> Option<SandboxRole> {
        SandboxRole::ALL.into_iter().find(|r| r.name() == word)
    }

    pub fn shape(self) -> Shape {
        let none: &'static [&'static str] = &[];
        match self {
            SandboxRole::Exec => Shape { required: none, optional: none, switches: none, program: true },
            SandboxRole::Relay => Shape { required: &["--spec"], optional: none, switches: none, program: false },
            SandboxRole::Check => Shape { required: none, optional: &["--mode", "--out"], switches: &["--full", "--cluster"], program: false },
            SandboxRole::Close => Shape { required: &["--after"], optional: &["--own"], switches: &["--vm", "--cluster"], program: false },
            SandboxRole::RemoveVm => Shape { required: none, optional: none, switches: none, program: false },
        }
    }

    pub fn usage(self) -> String {
        let shape = self.shape();
        let mut line = format!("usage: {}", self.name());
        if shape.program {
            line.push_str(" -- <program> [args…]");
        }
        for flag in shape.required {
            line.push_str(&format!(" {flag} <value>"));
        }
        for flag in shape.switches {
            line.push_str(&format!(" [{flag}]"));
        }
        for flag in shape.optional {
            line.push_str(&format!(" [{flag} <value>]"));
        }
        line
    }
}

/// `--mode`'s words (`sandbox::check::Mode`).
const CHECK_MODES: [&str; 3] = ["quick", "full", "cluster"];

/// A parsed sandbox call: its role, its flags (a switch's value is empty) and, for
/// `sandbox-exec`, the program and its arguments exactly as given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxCall {
    pub role: SandboxRole,
    pub flags: Vec<(String, String)>,
    pub program: Vec<String>,
}

impl SandboxCall {
    pub fn get(&self, flag: &str) -> Option<&str> {
        self.flags.iter().find(|(f, _)| f == flag).map(|(_, v)| v.as_str())
    }
}

/// One role's entry; its return is the process's exit code.
pub type SandboxHandler = fn(&SandboxCall) -> u8;

/// Read `args` (the role first). Err is the message to print, usage included.
pub fn parse_sandbox(args: &[String]) -> Result<SandboxCall, String> {
    let word = args.first().map_or("", String::as_str);
    let Some(role) = SandboxRole::from_name(word) else {
        let known: Vec<&str> = SandboxRole::ALL.iter().map(|r| r.name()).collect();
        return Err(format!("unknown sandbox command `{word}`; known: {}", known.join(", ")));
    };
    let bad = |why: String| -> Result<SandboxCall, String> { Err(format!("{}: {why}\n{}", role.name(), role.usage())) };
    let shape = role.shape();
    if shape.program {
        // `--reset` first is the helper's own second run, inside the walls (`helper::RESET`).
        let reset = crate::sandbox::walls::helper::RESET;
        let (flags, rest) = match &args[1..] {
            [first, rest @ ..] if first == reset => (vec![(reset.to_string(), String::new())], rest),
            rest => (Vec::new(), rest),
        };
        return match rest {
            [dash, program @ ..] if dash == "--" && !program.is_empty() && !program[0].is_empty() => {
                Ok(SandboxCall { role, flags, program: program.to_vec() })
            }
            [dash, ..] if dash == "--" => bad("no program to start".into()),
            _ => bad("the program goes after `--`".into()),
        };
    }
    let mut flags: Vec<(String, String)> = Vec::new();
    let mut rest = args[1..].iter();
    while let Some(flag) = rest.next() {
        let switch = shape.switches.contains(&flag.as_str());
        if !switch && !shape.required.contains(&flag.as_str()) && !shape.optional.contains(&flag.as_str()) {
            return bad(format!("unknown option `{flag}`"));
        }
        if flags.iter().any(|(f, _)| f == flag) {
            return bad(format!("`{flag}` given twice"));
        }
        if switch {
            flags.push((flag.clone(), String::new()));
            continue;
        }
        match rest.next() {
            Some(value) if !value.is_empty() && !value.starts_with("--") => flags.push((flag.clone(), value.clone())),
            _ => return bad(format!("`{flag}` needs a value")),
        }
    }
    if let Some(missing) = shape.required.iter().find(|r| !flags.iter().any(|(f, _)| f == *r)) {
        return bad(format!("missing `{missing}`"));
    }
    let call = SandboxCall { role, flags, program: Vec::new() };
    if let Some(mode) = call.get("--mode").filter(|m| !CHECK_MODES.contains(m)) {
        return bad(format!("`--mode {mode}` is not one of {}", CHECK_MODES.join(", ")));
    }
    Ok(call)
}

/// `sandbox-exec`: the helper's own argv, `--reset` when given, `--` and the program's words
/// untouched.
pub fn helper_args(call: &SandboxCall) -> Vec<String> {
    let reset = crate::sandbox::walls::helper::RESET;
    let mut args: Vec<String> = call.get(reset).map(|_| reset.to_string()).into_iter().collect();
    args.push("--".to_string());
    args.extend(call.program.iter().cloned());
    args
}

fn exec(call: &SandboxCall) -> u8 {
    crate::sandbox::walls::helper::exec_main(&helper_args(call))
}

/// The handler each role runs in this build. `Relay` has none (exit [`EXIT_UNAVAILABLE`]):
/// `sandbox::relay` keeps its forwards inside the app and picks the way from the recorded
/// network outcome (`relay::way`); no process entry exists for this word.
pub fn sandbox_handler(role: SandboxRole) -> Option<SandboxHandler> {
    match role {
        SandboxRole::Exec => Some(exec),
        SandboxRole::Check => Some(crate::sandbox::check::handle),
        SandboxRole::Close => Some(crate::sandbox::vm::at_close::handle),
        SandboxRole::RemoveVm => Some(remove_vm),
        SandboxRole::Relay => None,
    }
}

// ---- `--remove-sandbox-vm` ----------------------------------------------------------------

/// One of Ducky's VM machines as this process read it. `containers` and `volumes` are only
/// read while it already runs: nothing is started to look. A stopped one's `volumes` come from
/// the note Ducky made when it stopped it, when there is one that counts ([`with_note`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmState {
    pub name: String,
    pub running: bool,
    pub containers: usize,
    /// Ducky's saved-data volumes (`ducky-vol-*`).
    pub volumes: Vec<String>,
    /// Its disk was never made (the first set-up stopped before that), so it holds no data.
    pub no_disk: bool,
    /// Stopped by Ducky and not run since, so `volumes` is all it holds (`sandbox::vm::at_stop`).
    pub noted: bool,
}

/// What a fresh process reads about this PC's sandbox VM. `Err` is a fact it couldn't read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmFacts {
    pub os: crate::sandbox::vm::uninstall::Os,
    pub tools_root: std::path::PathBuf,
    /// Windows: `uninstall::windows_podman`, None when missing.
    pub podman: Option<std::path::PathBuf>,
    pub app_data: std::path::PathBuf,
    pub lima_home: std::path::PathBuf,
    pub machine: Result<Option<VmState>, String>,
    pub k8s_machine: Result<Option<VmState>, String>,
    /// The backups of the running machines' `ducky-vol-*` volumes, from Ducky's backups folder.
    pub backups: Vec<BackupFact>,
}

/// A chat's own machine as this process read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnFact {
    pub chat: String,
    /// Its data root ([`crate::sandbox::vm::Machine::root`]).
    pub root: std::path::PathBuf,
    pub state: Result<Option<VmState>, String>,
}

impl OwnFact {
    /// For the removal: its folder, its name when it could be read, its volumes.
    fn own(&self) -> crate::sandbox::vm::uninstall::Own {
        let vm = self.state.as_ref().ok().cloned().flatten();
        crate::sandbox::vm::uninstall::Own { chat: self.chat.clone(), root: self.root.clone(), volumes: vm.as_ref().map(|vm| vm.volumes.clone()).unwrap_or_default(), machine: vm.map(|vm| vm.name) }
    }
}

/// Every chat's own machine on this PC, chosen now or left by an earlier run: their folders say
/// it. Read like the shared one ([`read_vm_facts`]); starts nothing.
fn read_own_machines(facts: &VmFacts) -> Vec<OwnFact> {
    crate::sandbox::vm::engine::own_machines_in(&facts.app_data).iter().filter_map(|machine| read_own(facts, machine)).collect()
}

fn read_own(facts: &VmFacts, machine: &crate::sandbox::vm::Machine) -> Option<OwnFact> {
    use crate::sandbox::vm::uninstall::{self, Os};
    let root = machine.root(&facts.app_data);
    let state = match facts.os {
        Os::Windows => {
            let read = podman_vm(facts.podman.as_deref(), &uninstall::windows_machine_env(&root), kept_name(&uninstall::windows_data(&root).join("machine-name")));
            with_note(read, &root, |name| wsl_disks(name, &registered_distros()))
        }
        Os::MacOs | Os::Linux => {
            let env = vec![("LIMA_HOME".to_string(), facts.lima_home.to_string_lossy().into_owned())];
            let limactl = crate::sandbox::vm::macos::limactl_in(&facts.tools_root);
            let name = crate::sandbox::vm::engine::machine_name(&root);
            with_note(lima_vm(&limactl, &env, &facts.lima_home, &name), &root, |name| lima_disks(&facts.lima_home.join(name)))
        }
    };
    Some(OwnFact { chat: machine.chat()?.to_string(), root, state })
}

/// What became of a chat's own machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnRemoval {
    /// It is gone, and these saved volumes with it.
    Gone(Vec<String>),
    /// It stays: the volumes that are known to be in it, and why.
    Kept(Vec<String>, String),
}

/// May `fact`'s machine go? Without the person's yes only when it is known to hold no saved
/// volume; one that could not be read stays either way.
fn own_may_go(fact: &OwnFact, yes: bool) -> Result<(), OwnRemoval> {
    match &fact.state {
        Err(why) => Err(OwnRemoval::Kept(Vec::new(), format!("Ducky could not look into it: {why}"))),
        Ok(Some(vm)) if !yes && !vm.volumes.is_empty() => Err(OwnRemoval::Kept(vm.volumes.clone(), "it holds saved data".into())),
        Ok(Some(vm)) if !yes && !vm.running && !vm.noted && !vm.no_disk => Err(OwnRemoval::Kept(Vec::new(), "it is off and may hold saved data (Ducky doesn't start it to check)".into())),
        Ok(_) => Ok(()),
    }
}

/// Removes one chat's own machine with its folder. `retire` stops it and keeps this Ducky from
/// using it again; it runs only once the machine may go. Blocks for minutes at worst.
pub fn remove_own_machine(machine: &crate::sandbox::vm::Machine, yes: bool, retire: impl FnOnce() -> Result<(), String>) -> OwnRemoval {
    use crate::sandbox::vm::uninstall;
    let facts = places();
    let Some(fact) = read_own(&facts, machine) else { return OwnRemoval::Kept(Vec::new(), "the shared machine is removed in Settings".into()) };
    if let Err(kept) = own_may_go(&fact, yes) {
        return kept;
    }
    let kept = |why: String| OwnRemoval::Kept(fact.own().volumes, why);
    if let Err(why) = retire() {
        return kept(why);
    }
    // A set-up that stopped half-way leaves a distro Podman doesn't list.
    let forgotten = forgotten_own(&facts, std::slice::from_ref(&fact));
    if !forgotten.is_empty() {
        if let Err(why) = clear_leftover_distros(&forgotten, &registered_distros(), std::slice::from_ref(&fact.root), unregister_distro) {
            return kept(why);
        }
    }
    let (w, own) = (vm_removal_of(&facts, &[]).0, fact.own());
    match uninstall::remove_own(&w, &own, uninstall::run_program, |dir| std::fs::remove_dir_all(dir)) {
        Ok(removed) if removed.ok() => OwnRemoval::Gone(own.volumes),
        Ok(removed) => kept(removed.failed.join("; ")),
        Err(why) => kept(why),
    }
}

/// The kept names in `own` that Podman no longer knows (Windows).
fn forgotten_own(facts: &VmFacts, own: &[OwnFact]) -> Vec<String> {
    use crate::sandbox::vm::uninstall::{windows_data, Os};
    if facts.os != Os::Windows {
        return Vec::new();
    }
    own.iter().filter(|fact| matches!(fact.state, Ok(None))).filter_map(|fact| kept_name(&windows_data(&fact.root).join("machine-name")).ok().flatten()).collect()
}

fn unregister_distro(name: &str) -> Result<(), String> {
    read_program(&crate::sandbox::wsl::wsl_exe(), &["--unregister", name], &[], READ_LIMIT).map(drop)
}

/// Ducky's volume backups folder under app data (`sandbox::panel`'s `backups_dir`: one folder
/// per chat, a `<id>.manifest.json` beside each archive). The removal keeps it.
pub const BACKUPS_DIR: &str = "sandbox-backups";

/// One backup as a fresh process reads it from its manifest. `verified` is a fresh
/// `backup::verify` (the archive read back against its manifest); `protected` is the manifest's
/// own `"protected": true`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupFact {
    /// The engine volume it came from (`ducky-vol-*`).
    pub volume: String,
    pub archive: std::path::PathBuf,
    pub archive_present: bool,
    pub verified: bool,
    pub protected: bool,
}

/// The `volumes` with no recovery copy: a backup of that exact volume, verified, protected,
/// its archive present, inside `backups_root` and outside every folder the removal deletes.
/// Anything less leaves the volume unrecovered (data-loss prevention: when unsure, refuse).
pub fn uncovered(volumes: &[String], backups: &[BackupFact], backups_root: &std::path::Path, removed: &[std::path::PathBuf]) -> Vec<String> {
    let covers = |b: &BackupFact, volume: &str| {
        b.volume == volume && b.verified && b.protected && b.archive_present && b.archive.starts_with(backups_root) && !removed.iter().any(|r| b.archive.starts_with(r))
    };
    volumes.iter().filter(|v| !backups.iter().any(|b| covers(b, v))).cloned().collect()
}

/// The backups in `root` (one folder per chat) of the `wanted` volumes. Reads files only; a
/// manifest it can't read is skipped (its volume then stays unrecovered).
#[allow(clippy::disallowed_methods)] // sync: the removal is a CLI process with no runtime
pub fn read_backups(root: &std::path::Path, wanted: &[String]) -> Vec<BackupFact> {
    use crate::sandbox::backup;
    let manifests = std::fs::read_dir(root).into_iter().flatten().flatten().flat_map(|chat| std::fs::read_dir(chat.path()).into_iter().flatten().flatten().map(|e| e.path()));
    manifests
        .filter(|p| p.to_string_lossy().ends_with(".manifest.json"))
        .filter_map(|path| {
            let bytes = std::fs::read(&path).ok()?;
            let raw: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
            let m: backup::Manifest = serde_json::from_slice(&bytes).ok()?;
            if !wanted.contains(&m.source.engine) {
                return None;
            }
            // The archive sits beside its manifest: a name with a path in it is not that.
            let plain = !m.archive.is_empty() && !m.archive.contains(['/', '\\']) && m.archive != ".." && m.archive != ".";
            let archive = path.parent()?.join(&m.archive);
            let archive_present = plain && archive.is_file();
            let verified = archive_present && backup::verify(&path, &backup::Limits::default()).is_ok();
            Some(BackupFact { volume: m.source.engine, archive, archive_present, verified, protected: raw["protected"] == true })
        })
        .collect()
}

/// The removal's `Where` and `Blockers` from `facts`. Never guesses towards removing: an
/// unread fact makes `identity_unsure`, and a stopped machine whose volumes nobody noted counts
/// as holding unrecovered data (it isn't started to check). A running or noted machine's
/// `ducky-vol-*` volume is unrecovered unless a verified, protected backup of it lies outside
/// what the removal deletes ([`uncovered`]).
///
/// The chats' own machines are part of it, by the same rules: they are read here, from the
/// folders under `facts.app_data`.
pub fn vm_removal(facts: &VmFacts) -> (crate::sandbox::vm::uninstall::Where, crate::sandbox::vm::uninstall::Blockers) {
    vm_removal_of(facts, &read_own_machines(facts))
}

fn vm_removal_of(facts: &VmFacts, own: &[OwnFact]) -> (crate::sandbox::vm::uninstall::Where, crate::sandbox::vm::uninstall::Blockers) {
    use crate::sandbox::vm::uninstall::{Blockers, Where};
    let mut blockers = Blockers::default();
    let mut volumes: Vec<String> = Vec::new();
    let mut name_of = |fact: &Result<Option<VmState>, String>, holds_data: bool, chat: Option<&str>| -> Option<String> {
        let vm = match fact {
            Err(why) => {
                blockers.identity_unsure = true;
                blockers.no_answer |= why.starts_with(crate::sandbox::vm::uninstall::NO_ANSWER);
                return None;
            }
            Ok(None) => return None,
            Ok(Some(vm)) => vm,
        };
        let called = chat.map_or_else(|| vm.name.clone(), |chat| format!("{}, the own machine of sandbox {chat}", vm.name));
        if vm.running && vm.containers > 0 {
            blockers.live.push(format!("{} running in {called}", vm.containers));
        }
        if vm.running || vm.noted {
            volumes.extend(vm.volumes.iter().cloned());
        } else if holds_data && !vm.no_disk {
            blockers.unrecovered.push(format!("data in the stopped {called} (Ducky doesn't start it to check)"));
        }
        Some(vm.name.clone())
    };
    let machine = name_of(&facts.machine, true, None);
    let k8s_machine = name_of(&facts.k8s_machine, false, None);
    for one in own {
        name_of(&one.state, true, Some(&one.chat));
    }
    let w = Where {
        os: facts.os,
        tools_root: facts.tools_root.clone(),
        podman: facts.podman.clone(),
        app_data: facts.app_data.clone(),
        lima_home: facts.lima_home.clone(),
        machine,
        k8s_machine,
        own: own.iter().map(OwnFact::own).collect(),
        // ponytail: S6.17's verified Linux IDs aren't kept where a fresh process can read
        // them, so nothing is removed by ID here; read them once S6.17 persists them.
        owned: Vec::new(),
        // The store and the recovery archives (`sandbox::backup` writes under `vm/backups`).
        keep: vec![facts.app_data.join("ducky.db"), facts.app_data.join("vm").join("backups"), facts.app_data.join(BACKUPS_DIR)],
    };
    let removed: Vec<std::path::PathBuf> = w.engine_folders().into_iter().chain([w.tools_root.clone(), w.lima_home.clone()]).collect();
    let theirs: Vec<String> = w.own.iter().flat_map(|own| own.volumes.iter().cloned()).collect();
    let mut backups = facts.backups.clone();
    if !theirs.is_empty() {
        backups.extend(read_backups(&facts.app_data.join(BACKUPS_DIR), &theirs));
    }
    blockers.unrecovered.extend(uncovered(&volumes, &backups, &facts.app_data.join(BACKUPS_DIR), &removed));
    (w, blockers)
}

/// The `ducky-vol-*` volumes whose machine a fully successful removal took: the machines in
/// `facts` that were read running or noted at their stop (only those list volumes). A removal
/// with any failure answers none, so a volume whose machine may still be there keeps its record.
pub fn removed_volumes(facts: &VmFacts, removed: &crate::sandbox::vm::uninstall::Removed) -> Vec<String> {
    if !removed.ok() {
        return Vec::new();
    }
    let known = [&facts.machine, &facts.k8s_machine].into_iter().filter_map(|m| m.as_ref().ok().cloned().flatten()).flat_map(|vm| vm.volumes);
    known.chain(removed.own_volumes.iter().cloned()).collect()
}

/// After a removal: forget [`removed_volumes`] in the volume index (`containers::volumes_path`).
/// A running backend reads the changed index again on its next use. Protected backups and
/// their manifests are not touched.
pub fn forget_removed_volumes(facts: &VmFacts, removed: &crate::sandbox::vm::uninstall::Removed) -> Result<Vec<String>, String> {
    if let (true, Ok(Some(vm))) = (removed.ok(), &facts.machine) {
        crate::sandbox::vm::at_stop::forget(&facts.app_data, &vm.name);
    }
    let gone = removed_volumes(facts, removed);
    if gone.is_empty() {
        return Ok(Vec::new());
    }
    crate::sandbox::volumes::Volumes::open(crate::sandbox::containers::volumes_path())?.forget(&gone)
}

/// How long one engine read of the removal may take: a hung WSL or Podman never hangs it.
const READ_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Run an engine program and answer its stdout; no window, no stdin. Past `limit` it is
/// killed and the error starts with `uninstall::NO_ANSWER`.
fn read_program(program: &std::path::Path, args: &[&str], env: &[(String, String)], limit: std::time::Duration) -> Result<String, String> {
    use crate::sandbox::vm::{engine, uninstall, VmError};
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).envs(env.iter().cloned());
    let shown = format!("{} {}", program.display(), args.join(" "));
    match engine::run_limited(cmd, limit) {
        Ok(ran) if ran.ok => Ok(ran.stdout),
        Ok(ran) => Err(format!("{shown}: {}", ran.stderr.trim())),
        Err(VmError::TimedOut { .. }) => Err(format!("{}{shown} took longer than {} s", uninstall::NO_ANSWER, limit.as_secs_f32())),
        Err(error) => Err(format!("{shown}: {error}")),
    }
}

/// `podman machine inspect`'s answer for a name with no machine ("Error: <name>: VM does not exist").
fn machine_gone(why: &str) -> bool {
    why.to_ascii_lowercase().contains("vm does not exist")
}

/// A kept machine-name file: absent is no machine; unreadable or empty is an unread fact.
fn kept_name(file: &std::path::Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(file) {
        Ok(text) if !text.trim().is_empty() => Ok(Some(text.trim().to_string())),
        Ok(_) => Err(format!("{} is empty", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}

/// Running containers in a `podman ps --format json` answer. A project's network gate is no
/// work: no list shows it, so nobody could stop it first.
fn running_containers(json: &str) -> Result<usize, String> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json.trim()).map_err(|e| format!("podman ps: {e}"))?;
    Ok(list.iter().filter(|c| c["State"].as_str().is_none_or(|s| s.eq_ignore_ascii_case("running"))).filter(|c| !crate::sandbox::net_rules::gate::is_gate(c)).count())
}

/// Ducky's saved-data volumes in a `podman volume ls --format json` answer: the same set the
/// Volumes page lists ([`crate::sandbox::volumes::engine_volumes`]).
fn ducky_volumes(json: &str) -> Result<Vec<String>, String> {
    Ok(crate::sandbox::volumes::engine_volumes(json)?.into_iter().map(|v| v.name).collect())
}

/// Whether a `podman machine inspect` answer says running.
fn inspect_running(json: &str) -> Result<bool, String> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json.trim()).map_err(|e| format!("podman machine inspect: {e}"))?;
    let state = list.first().and_then(|m| m["State"].as_str()).ok_or("podman machine inspect: no State")?;
    Ok(state.eq_ignore_ascii_case("running"))
}

/// A Podman machine (Windows): its state, and while it runs its containers and volumes.
/// A kept name the engine doesn't know is an unread fact, not "gone".
/// A kept name with no Podman to ask is an unread fact (`PODMAN_MISSING`).
fn podman_vm(podman: Option<&std::path::Path>, env: &[(String, String)], name: Result<Option<String>, String>) -> Result<Option<VmState>, String> {
    let Some(name) = name? else { return Ok(None) };
    let podman = podman.ok_or(crate::sandbox::vm::uninstall::PODMAN_MISSING)?;
    let inspected = match read_program(podman, &["machine", "inspect", &name], env, READ_LIMIT) {
        // A kept name whose machine Podman says is gone is no machine, not an unread fact: a
        // copy whose VM start stopped half-way could never remove it (S9.23).
        Err(why) if machine_gone(&why) => return Ok(None),
        inspected => inspected?,
    };
    let running = inspect_running(&inspected)?;
    let mut vm = VmState { name, running, containers: 0, volumes: Vec::new(), no_disk: false, noted: false };
    if running {
        vm.containers = running_containers(&read_program(podman, &["--connection", &vm.name, "ps", "--format", "json"], env, READ_LIMIT)?)?;
        vm.volumes = ducky_volumes(&read_program(podman, &["--connection", &vm.name, "volume", "ls", "--format", "json"], env, READ_LIMIT)?)?;
    }
    Ok(Some(vm))
}

/// A registered WSL distro: its name and where its disk lives (`BasePath`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Distro {
    pub name: String,
    pub base: std::path::PathBuf,
}

/// The kept machine names Podman no longer knows (their facts read `Ok(None)`), on Windows.
fn forgotten_machines(facts: &VmFacts) -> Vec<String> {
    if !matches!(facts.os, crate::sandbox::vm::uninstall::Os::Windows) {
        return Vec::new();
    }
    let files = [crate::sandbox::vm::uninstall::windows_data(&facts.app_data).join("machine-name"), facts.app_data.join("vm").join("k8s").join("machine-name")];
    [&facts.machine, &facts.k8s_machine].into_iter().zip(files).filter(|(fact, _)| matches!(fact, Ok(None))).filter_map(|(_, file)| kept_name(&file).ok().flatten()).collect()
}

/// Whether Windows path `path` is `root` or under it: case and slash blind, `\\?\` dropped; a
/// path with a `..` part is never inside.
fn inside(path: &std::path::Path, root: &std::path::Path) -> bool {
    let plain = |p: &std::path::Path| {
        let s = p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        s.strip_prefix(r"\\?\").unwrap_or(&s).trim_end_matches('\\').to_string()
    };
    let (p, r) = (plain(path), plain(root));
    !r.is_empty() && !p.split('\\').any(|part| part == "..") && (p == r || p.starts_with(&format!("{r}\\")))
}

/// The `podman-<machine>` distros still registered for `machines` (kept names Podman no longer
/// knows). One inside `roots` (the folders the removal deletes) goes through `unregister`; any
/// other is never touched and comes back in the second list. Err names the distro whose
/// unregister failed: the folders then stay, never deleted under a registered distro.
pub fn clear_leftover_distros(
    machines: &[String],
    registered: &[Distro],
    roots: &[std::path::PathBuf],
    mut unregister: impl FnMut(&str) -> Result<(), String>,
) -> Result<(Vec<String>, Vec<String>), String> {
    let (mut done, mut foreign) = (Vec::new(), Vec::new());
    for machine in machines {
        let want = format!("podman-{machine}");
        for d in registered.iter().filter(|d| d.name.eq_ignore_ascii_case(&want)) {
            if roots.iter().any(|root| inside(&d.base, root)) {
                unregister(&d.name).map_err(|why| format!("WSL distro {} is still registered: {why}", d.name))?;
                done.push(format!("WSL distro {}", d.name));
            } else {
                foreign.push(format!("WSL distro {} (at {}, not this copy of Ducky's)", d.name, d.base.display()));
            }
        }
    }
    Ok((done, foreign))
}

/// The WSL distros this user has registered (`HKCU\...\Lxss\{id}`: `DistributionName`,
/// `BasePath`). A key it can't read is left out.
/// ponytail: an unreadable Lxss key reads as nothing registered, as before this check.
#[cfg(windows)]
fn registered_distros() -> Vec<Distro> {
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Lxss");
    let mut lxss: HKEY = std::ptr::null_mut();
    // SAFETY: `key` ends in NUL and `lxss` takes the one handle, closed below.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_READ, &mut lxss) } != 0 {
        return Vec::new();
    }
    let text = |sub: &[u16], value: &str| -> Option<String> {
        let value = wide(value);
        let (mut buf, mut bytes) = (vec![0u16; 1024], 2048u32);
        // SAFETY: `sub` and `value` end in NUL; `buf` holds `bytes` bytes.
        let status = unsafe { RegGetValueW(lxss, sub.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut bytes) };
        (status == 0).then(|| String::from_utf16_lossy(&buf[..(bytes as usize / 2).min(buf.len())]).trim_end_matches('\0').to_string())
    };
    let mut out = Vec::new();
    for index in 0.. {
        let (mut name, mut len) = ([0u16; 256], 256u32);
        // SAFETY: `name` holds `len` characters; the other outputs are not asked for.
        let status = unsafe { RegEnumKeyExW(lxss, index, name.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
        match status {
            0 => {}
            234 => continue, // ERROR_MORE_DATA: not a distro id
            _ => break,      // ERROR_NO_MORE_ITEMS, or the key cannot be read
        }
        let sub: Vec<u16> = name[..len as usize].iter().copied().chain([0]).collect();
        if let (Some(name), Some(base)) = (text(&sub, "DistributionName"), text(&sub, "BasePath")) {
            out.push(Distro { name, base: base.into() });
        }
    }
    // SAFETY: the handle opened above, closed once.
    unsafe { RegCloseKey(lxss) };
    out
}

#[cfg(not(windows))]
fn registered_distros() -> Vec<Distro> {
    Vec::new()
}

/// The removal: refusals first (unchanged), then the leftover distros of `forgotten` machines
/// ([`clear_leftover_distros`]), then `remove_everything`. Answers the removal (Err: why it
/// stayed) and the distro lines to print first.
fn remove_vm_with(
    facts: &VmFacts,
    forgotten: &[String],
    registered: &[Distro],
    unregister: impl FnMut(&str) -> Result<(), String>,
    run: impl FnMut(&std::path::Path, &[String], &[(String, String)]) -> Result<(), String>,
    remove_dir: impl FnMut(&std::path::Path) -> std::io::Result<()>,
) -> (Result<crate::sandbox::vm::uninstall::Removed, String>, Vec<String>) {
    use crate::sandbox::vm::uninstall;
    let (w, blockers) = vm_removal(facts);
    let mut lines = Vec::new();
    if uninstall::refusal(&blockers).is_none() {
        match clear_leftover_distros(forgotten, registered, &w.engine_folders(), unregister) {
            Err(why) => return (Err(format!("{why}. Its folders are kept while it is registered.")), vec![format!("failed: {why}")]),
            Ok((done, foreign)) => {
                lines.extend(done.into_iter().map(|d| format!("removed: {d}")));
                lines.extend(foreign.into_iter().map(|f| format!("kept: {f}")));
            }
        }
    }
    (uninstall::remove_everything(&w, &blockers, run, remove_dir), lines)
}

/// Lima's names for an instance's disks and the image they are made from (2.3.1's
/// `pkg/limatype/filenames`, the older names too).
const LIMA_DISKS: [&str; 5] = ["image", "disk", "iso", "basedisk", "diffdisk"];

/// Whether the instance folder `dir` never got a disk: a set-up whose image download failed
/// leaves only its settings. A folder that can't be read counts as having one.
fn lima_has_no_disk(dir: &std::path::Path) -> bool {
    let Ok(mut entries) = std::fs::read_dir(dir) else { return false };
    entries.all(|entry| entry.is_ok_and(|e| !LIMA_DISKS.iter().any(|disk| e.file_name() == *disk)))
}

/// A Lima instance (macOS, Linux), when its folder is there.
fn lima_vm(limactl: &std::path::Path, env: &[(String, String)], lima_home: &std::path::Path, name: &str) -> Result<Option<VmState>, String> {
    if !lima_home.join(name).is_dir() {
        return Ok(None);
    }
    let listed = read_program(limactl, &["list", "--json", name], env, READ_LIMIT)?;
    let row: serde_json::Value = serde_json::from_str(listed.lines().next().unwrap_or("").trim()).map_err(|e| format!("limactl list: {e}"))?;
    let running = row["status"].as_str().ok_or("limactl list: no status")?.eq_ignore_ascii_case("running");
    let no_disk = !running && lima_has_no_disk(&lima_home.join(name));
    let mut vm = VmState { name: name.to_string(), running, containers: 0, volumes: Vec::new(), no_disk, noted: false };
    if running {
        vm.containers = running_containers(&read_program(limactl, &["shell", name, "podman", "ps", "--format", "json"], env, READ_LIMIT)?)?;
        vm.volumes = ducky_volumes(&read_program(limactl, &["shell", name, "podman", "volume", "ls", "--format", "json"], env, READ_LIMIT)?)?;
    }
    Ok(Some(vm))
}

/// The disk files in the Lima instance folder `dir`.
fn lima_disks(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    LIMA_DISKS.iter().map(|disk| dir.join(disk)).filter(|disk| disk.is_file()).collect()
}

/// The disk of `machine`'s WSL distro, where Windows has it registered.
fn wsl_disks(machine: &str, registered: &[Distro]) -> Vec<std::path::PathBuf> {
    let want = format!("podman-{machine}");
    registered.iter().filter(|d| d.name.eq_ignore_ascii_case(&want)).map(|d| d.base.join("ext4.vhdx")).collect()
}

/// A stopped machine with the volumes Ducky listed when it stopped it, when that note still
/// counts (`at_stop::volumes`: this machine's, its `disks` not written since). A running one,
/// one without a disk and one without such a note stay as they were read.
fn with_note(mut fact: Result<Option<VmState>, String>, app_data: &std::path::Path, disks: impl FnOnce(&str) -> Vec<std::path::PathBuf>) -> Result<Option<VmState>, String> {
    if let Ok(Some(vm)) = &mut fact {
        if !vm.running && !vm.no_disk {
            if let Some(volumes) = crate::sandbox::vm::at_stop::volumes(app_data, &vm.name, &disks(&vm.name)) {
                (vm.volumes, vm.noted) = (volumes, true);
            }
        }
    }
    fact
}

/// This PC's sandbox VM facts, for `vm_removal`: what `--remove-sandbox-vm` and the Sandbox
/// tab's `sandbox_vm_remove` both decide from. Only reads: kept machine-name files, and the
/// engine's own list/inspect answers. Starts nothing (a stopped machine stays stopped, no
/// machine name is made); a fact it couldn't read is that field's `Err`.
pub fn read_vm_facts() -> VmFacts {
    use crate::sandbox::vm::uninstall::Os;
    let VmFacts { os, tools_root, podman, app_data, lima_home, .. } = places();
    let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let (machine, k8s_machine) = match os {
        Os::Windows => {
            // The profile `uninstall::plan` removes it with (`windows::machine_env`).
            let env = crate::sandbox::vm::uninstall::windows_machine_env(&app_data);
            let k8s = app_data.join("vm").join("k8s");
            let k8s_env: Vec<(String, String)> =
                [("USERPROFILE", "home"), ("HOME", "home"), ("XDG_DATA_HOME", "data"), ("APPDATA", "appdata")].iter().map(|(k, sub)| (k.to_string(), s(&k8s.join(sub)))).collect();
            // The names `vm::windows::machine_name` / `vm::cluster::machine_name` keep; read, never
            // made (those functions write a new name when none is kept).
            let main = podman_vm(podman.as_deref(), &env, kept_name(&crate::sandbox::vm::uninstall::windows_data(&app_data).join("machine-name")));
            let main = with_note(main, &app_data, |name| wsl_disks(name, &registered_distros()));
            (main, podman_vm(podman.as_deref(), &k8s_env, kept_name(&k8s.join("machine-name"))))
        }
        // Ducky's Lima VMs: the engine's own and the cluster's.
        Os::MacOs | Os::Linux => {
            let limactl = crate::sandbox::vm::macos::limactl_in(&tools_root);
            let env = vec![("LIMA_HOME".to_string(), s(&lima_home))];
            #[cfg(unix)]
            let name = crate::sandbox::vm::engine::machine_name(&app_data);
            #[cfg(not(unix))]
            let name = String::new();
            let main = with_note(lima_vm(&limactl, &env, &lima_home, &name), &app_data, |name| lima_disks(&lima_home.join(name)));
            (main, lima_vm(&limactl, &env, &lima_home, "ducky-k8s"))
        }
    };
    let wanted: Vec<String> = [&machine, &k8s_machine].into_iter().filter_map(|m| m.as_ref().ok().cloned().flatten()).flat_map(|vm| vm.volumes).collect();
    let backups = if wanted.is_empty() { Vec::new() } else { read_backups(&app_data.join(BACKUPS_DIR), &wanted) };
    VmFacts { os, tools_root, podman, app_data, lima_home, machine, k8s_machine, backups }
}

/// Where Ducky's machines are on this PC, with none of them read. Two or three small files.
fn places() -> VmFacts {
    use crate::sandbox::vm::uninstall::{windows_podman, Os};
    let (app_data, tools_root) = (crate::app_data_dir(), crate::sandbox::paths::tools_root());
    let os = if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::MacOs
    } else {
        Os::Linux
    };
    let podman = if os == Os::Windows { windows_podman(&app_data, &tools_root) } else { None };
    VmFacts { os, tools_root, podman, app_data, lima_home: crate::sandbox::vm::macos::lima_home(), machine: Ok(None), k8s_machine: Ok(None), backups: Vec::new() }
}

/// How long the removal waits for a machine that is stopping: Ducky was closed a moment ago.
const STOPPING_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);

/// `--remove-sandbox-vm`: remove Ducky's sandbox VM unless something stands in the way. Prints
/// why it stayed or what went; exit 0 removed, 1 refused or partly failed.
fn remove_vm(_call: &SandboxCall) -> u8 {
    use crate::sandbox::vm::uninstall;
    // Read in the middle of a stop, a machine neither answers nor counts as stopped.
    let mut no_stop = crate::sandbox::vm::at_close::hold_off(&crate::app_data_dir(), STOPPING_LIMIT);
    let facts = read_vm_facts();
    for fact in [&facts.machine, &facts.k8s_machine] {
        if let Err(why) = fact {
            println!("Ducky couldn't read: {why}");
        }
    }
    // On Windows "gone" is also no `podman-<machine>` distro left registered (a set-up that
    // stopped half-way leaves one Podman no longer lists).
    let own = read_own_machines(&facts);
    for one in &own {
        if let Err(why) = &one.state {
            println!("Ducky couldn't read the own machine of sandbox {}: {why}", one.chat);
        }
    }
    let mut forgotten = forgotten_machines(&facts);
    forgotten.extend(forgotten_own(&facts, &own));
    let registered = if forgotten.is_empty() { Vec::new() } else { registered_distros() };
    let (got, lines) = remove_vm_with(&facts, &forgotten, &registered, unregister_distro, uninstall::run_program, |dir| {
        // The machines are gone by now; these files are in the folders that go next.
        no_stop.clear();
        std::fs::remove_dir_all(dir)
    });
    for line in &lines {
        println!("{line}");
    }
    match got {
        Err(why) => {
            println!("The sandbox VM stayed: {why}");
            1
        }
        Ok(removed) => {
            for line in &removed.done {
                println!("removed: {line}");
            }
            for line in &removed.failed {
                println!("failed: {line}");
            }
            for line in &removed.kept {
                println!("kept: {line}");
            }
            match forget_removed_volumes(&facts, &removed) {
                Ok(gone) => gone.iter().for_each(|v| println!("forgot: {v}")),
                Err(why) => println!("failed: forgetting the removed volumes: {why}"),
            }
            if removed.ok() {
                0
            } else {
                1
            }
        }
    }
}

/// Parse and run one sandbox call with `handler`'s table; returns the exit code.
pub fn dispatch_sandbox(args: &[String], handler: impl Fn(SandboxRole) -> Option<SandboxHandler>) -> u8 {
    let call = match parse_sandbox(args) {
        Ok(call) => call,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_USAGE;
        }
    };
    match handler(call.role) {
        Some(run) => run(&call),
        None => {
            eprintln!("{}: not available in this build", call.role.name());
            EXIT_UNAVAILABLE
        }
    }
}

pub fn port_arg(args: &[String]) -> u16 {
    let mut args = args.iter();
    while let Some(a) = args.next() {
        if a == "--port" {
            return args.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        }
    }
    0
}

/// Resolves when the launcher says bye or its end of stdin closes; its `call` lines go to
/// the second half.
fn launcher_lines() -> (oneshot::Receiver<()>, crate::LauncherCalls) {
    let (tx, rx) = oneshot::channel();
    let (calls_tx, calls) = tokio::sync::mpsc::unbounded_channel();
    // A plain thread: reading stdin blocks, and it has to outlive nothing.
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
            match msg["t"].as_str() {
                Some("bye") => break,
                Some("call") => drop(calls_tx.send(msg)),
                _ => {}
            }
        }
        let _ = tx.send(());
    });
    (rx, calls)
}

/// glibc's malloc gives threads their own arenas (up to 8 per core) and each keeps what it
/// frees. Tokio's blocking threads come and go, so a new one could land on a fresh arena: the
/// backend's memory then crept up ~24 KB per sandbox run for hundreds of runs while its live
/// heap stayed flat (Linux soak, 150 cycles). With two arenas it levels off after ~25 runs.
/// Before any thread starts; macOS and Windows allocators don't work this way.
fn few_malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: a malloc tuning call, made before this process starts any thread.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

/// The last trim, in milliseconds since the first call (0 = never).
static LAST_TRIM_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const TRIM_EVERY_MS: u64 = 1000;

/// Whether a trim at `now_ms` may run: one per [`TRIM_EVERY_MS`], whoever asks first.
fn trim_due(last: &std::sync::atomic::AtomicU64, now_ms: u64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let before = last.load(Relaxed);
    if before != 0 && now_ms.saturating_sub(before) < TRIM_EVERY_MS {
        return false;
    }
    last.compare_exchange(before, now_ms, Relaxed, Relaxed).is_ok()
}

/// glibc keeps what the backend frees at the top of its heaps and inside them: resident
/// memory then only grows (the Linux restart soak: ~16 KiB per sandbox run with a flat live
/// heap). `malloc_trim` hands those free pages back. Called when a sandbox job ends, on that
/// job's own blocking thread, at most once a second. Gives whether it trimmed; a no-op off
/// Linux with glibc, whose allocators give pages back on their own.
pub fn release_freed_memory() -> bool {
    static START: std::sync::LazyLock<std::time::Instant> = std::sync::LazyLock::new(std::time::Instant::now);
    if cfg!(not(all(target_os = "linux", target_env = "gnu"))) {
        return false;
    }
    let now_ms = u64::try_from(START.elapsed().as_millis()).unwrap_or(u64::MAX).saturating_add(1);
    if !trim_due(&LAST_TRIM_MS, now_ms) {
        return false;
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only walks the allocator's own free lists; any thread may call it.
    unsafe {
        libc::malloc_trim(0);
    }
    true
}

/// The commands that talk to the running Ducky, with the words after their own. Their code is
/// an `i32`: `sandbox run` ends with its program's, and Windows' don't fit an [`ExitCode`].
fn asks_ducky(args: &[String]) -> Option<i32> {
    let (first, rest) = args.split_first()?;
    match first.as_str() {
        SANDBOX => Some(crate::sandbox::cli::main(rest)),
        crate::sandbox::ssh_door::WORD => Some(i32::from(crate::sandbox::ssh_door::connect_main(rest))),
        _ => None,
    }
}

/// Run the backend with `args` (argv without the program, and without `--backend`).
pub fn run(args: Vec<String>) -> ExitCode {
    few_malloc_arenas();
    let first = args.first().map(String::as_str);
    if first == Some(PLAIN_KEYS) {
        return if plain_keys::print() { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    // Before the `sandbox-…` roles, whose prefix `sandbox-connect` shares.
    if let Some(code) = asks_ducky(&args) {
        std::process::exit(code);
    }
    if first.is_some_and(is_sandbox_word) {
        return ExitCode::from(dispatch_sandbox(&args, sandbox_handler));
    }
    if first == Some(READ_PDF) {
        return ExitCode::from(pdf::child());
    }
    if first == Some(DICTATE_OFFLINE) {
        return ExitCode::from(args.get(1).map_or(EXIT_USAGE, |model| parakeet::child(model)));
    }
    if first == Some(LORE_LIBRARY) {
        return ExitCode::from(lore_ffi::child(&args[1..]));
    }
    if first == Some("migrate") {
        let (ok, line) = crate::store::migrate::cli(&args[1..]);
        println!("{line}");
        return if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    if first == Some("mcp") {
        return mcp_stdio();
    }
    if first == Some("bridge") {
        // `UEFN-Ducky.exe bridge [--port N] [--ducky-run-id R]`: IDE configs written before
        // `mcp`, now that UEFN-Ducky.exe is this binary. The flags as `launcher.py` passed them.
        for (flag, key) in [("--port", "UEFN_DUCKY_PORT"), ("--ducky-run-id", "DUCKY_RUN_ID")] {
            if let Some(value) = args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)) {
                std::env::set_var(key, value);
            }
        }
        return mcp_stdio();
    }
    if first == Some("--browser-relock") {
        let pid = args.get(1).and_then(|p| p.parse::<u32>().ok());
        let profile = args.get(2).and_then(|p| relock_profile(std::path::Path::new(p), &crate::app_data_dir()));
        let (Some(pid), Some(profile)) = (pid, profile) else {
            eprintln!("usage: --browser-relock <pid> <profile under browser_logins>");
            return ExitCode::FAILURE;
        };
        let code = crate::api::browser_vault_guard::relock_after(pid, &profile);
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    if first == Some("--update-probe") {
        return update_probe(args.get(1).map_or("update-probe.json", String::as_str));
    }
    if first == Some("--verify-panel") {
        let data = std::env::current_exe().ok().and_then(|exe| exe.parent().map(crate::bundle_dir)).filter(|dir| dir.is_dir());
        let output = std::path::Path::new(args.get(1).map_or("panel-check.json", String::as_str));
        let code = crate::api::app_info::panel::check_installed_panel(output, data.as_deref());
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    if first == Some("--ensure-panel") {
        let dist = std::path::Path::new(args.get(1).map_or("", String::as_str));
        return match crate::api::app_info::panel::ensure_panel_dist(dist, None) {
            Ok(dir) => {
                println!("{}", dir.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("--ensure-panel: {e}");
                ExitCode::FAILURE
            }
        };
    }
    serve(port_arg(&args))
}

/// The profile `--browser-relock` may lock: `<data>/browser_logins/<a_ + 16 hex | _local>`,
/// links and `..` resolved first, so a helper started by anyone can't touch another folder.
fn relock_profile(profile: &std::path::Path, data: &std::path::Path) -> Option<std::path::PathBuf> {
    let real = std::fs::canonicalize(profile).ok()?;
    let leaf = real.file_name()?.to_str()?;
    let account = leaf.strip_prefix("a_").is_some_and(|id| id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    if !(account || leaf == "_local") {
        return None;
    }
    let home = std::fs::canonicalize(data.join("browser_logins")).ok()?;
    (real.parent() == Some(home.as_path()) && real.is_dir()).then_some(real)
}

/// `--update-probe <out.json>`: the update row's state, and with DUCKY_UPDATE_APPLY=1 on a
/// CI runner a Restart (`api::update::cli_probe`).
#[tokio::main]
async fn update_probe(output: &str) -> ExitCode {
    ExitCode::from(crate::api::update::cli_probe(std::path::Path::new(output)).await)
}

/// `mcp`: the MCP server on stdin/stdout, for an IDE's agent.
#[tokio::main]
async fn mcp_stdio() -> ExitCode {
    match crate::mcp::server::serve_stdio().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mcp: {e}");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn serve(port: u16) -> ExitCode {
    crate::log_panics();
    // Written when this returns (a `bye` or stdin closing), not when the process is killed.
    #[cfg(feature = "heap-profile")]
    let _heap = std::env::var_os("DUCKY_HEAP_PROFILE").map(|file| dhat::Profiler::builder().file_name(file).trim_backtraces(None).build());
    let listener = match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("bind 127.0.0.1: {e}");
            return ExitCode::FAILURE;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    {
        let mut out = std::io::stdout().lock();
        let mut hello = crate::hello_line(port);
        if let Some(token) = crate::unpublished_mcp_token() {
            let mut line: serde_json::Value = serde_json::from_str(&hello).unwrap_or_default();
            line["mcp_token"] = token.into();
            hello = line.to_string();
        }
        let _ = writeln!(out, "{hello}");
        let _ = out.flush();
    }
    let (gone, calls) = launcher_lines();
    match crate::serve(listener, async move { drop(gone.await) }, calls).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("serve: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freed_memory_is_trimmed_at_most_once_a_second() {
        let last = std::sync::atomic::AtomicU64::new(0);
        assert!(trim_due(&last, 5));
        assert!(!trim_due(&last, 500));
        assert!(!trim_due(&last, 1004));
        assert!(trim_due(&last, 1005));
        assert!(!trim_due(&last, 1006));
        assert!(trim_due(&last, 9000));
    }

    #[test]
    fn trimming_runs_only_on_linux_glibc_and_never_twice_in_a_row() {
        let (first, second) = (release_freed_memory(), release_freed_memory());
        if cfg!(all(target_os = "linux", target_env = "gnu")) {
            assert!(!(first && second), "two trims within a second");
        } else {
            assert!(!first && !second, "trimmed off Linux glibc");
        }
    }

    #[test]
    fn the_port_is_read_wherever_it_stands() {
        let words = |list: &[&str]| list.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(port_arg(&words(&["--port", "4200"])), 4200);
        assert_eq!(port_arg(&words(&["--x", "--port", "7"])), 7);
        assert_eq!((port_arg(&words(&[])), port_arg(&words(&["--port"])), port_arg(&words(&["--port", "x"]))), (0, 0, 0));
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn relock_takes_only_a_login_folder_under_ducky_s_own_data() {
        let data = std::env::temp_dir().join(format!("ducky-relock-{}", crate::api::uuid4()));
        let logins = data.join("browser_logins");
        // No two leaves differ only in case: Windows would take them for one folder.
        for leaf in ["a_0123456789abcdef", "_local", "a_ABCDEF0123456789", "a_0123", "b_0123456789abcdef", "other"] {
            std::fs::create_dir_all(logins.join(leaf)).unwrap();
        }
        std::fs::create_dir_all(data.join("elsewhere").join("_local")).unwrap();
        std::fs::write(logins.join("a_fedcba9876543210"), b"a file").unwrap();
        let ok = |rel: &str| relock_profile(&data.join(rel), &data).is_some();
        assert!(ok("browser_logins/a_0123456789abcdef"));
        assert!(ok("browser_logins/_local"));
        assert!(ok("browser_logins/other/../_local"), "the same folder by another road");
        for refused in [
            "browser_logins/a_ABCDEF0123456789",
            "browser_logins/a_0123",
            "browser_logins/b_0123456789abcdef",
            "browser_logins/other",
            "browser_logins/a_fedcba9876543210",
            "browser_logins/a_1111111111111111",
            "browser_logins/_local/..",
            "elsewhere/_local",
            "browser_logins",
        ] {
            assert!(!ok(refused), "{refused} was taken");
        }
        let outside = std::env::temp_dir().join(format!("ducky-relock-out-{}", crate::api::uuid4())).join("browser_logins").join("_local");
        std::fs::create_dir_all(&outside).unwrap();
        assert!(relock_profile(&outside, &data).is_none(), "another data folder's logins");
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(outside.parent().unwrap().parent().unwrap());
    }

    fn ok_handler(_: &SandboxCall) -> u8 {
        7
    }

    #[test]
    fn every_sandbox_role_is_a_backend_command() {
        for role in SandboxRole::ALL {
            assert!(is_command(role.name()));
            assert_eq!(SandboxRole::from_name(role.name()), Some(role));
        }
        assert!(is_command("sandbox-nope"), "unknown sandbox words still go to the backend, to be refused");
        assert!(is_command("mcp") && !is_command("C:/a.verse") && !is_command(""));
    }

    #[test]
    fn sandbox_is_a_command() {
        assert!(is_command("sandbox"));
        assert!(!is_command("sandboxes") && !is_command("C:/sandbox"));
        // Its own words and codes, with no Ducky asked: help, and a word it doesn't know.
        assert_eq!(asks_ducky(&words(&["sandbox", "--help"])), Some(0));
        assert_eq!(asks_ducky(&words(&["sandbox", "fly"])), Some(i32::from(EXIT_USAGE)));
    }

    #[test]
    fn sandbox_connect_reaches_the_door() {
        assert!(is_command(crate::sandbox::ssh_door::WORD));
        // The door's own usage: it wants exactly one sandbox.
        for call in [&["sandbox-connect"][..], &["sandbox-connect", "a", "b"]] {
            assert_eq!(asks_ducky(&words(call)), Some(i32::from(EXIT_USAGE)));
        }
        // `run` asks the door before the roles, which would refuse the word as unknown.
        assert_eq!(SandboxRole::from_name(crate::sandbox::ssh_door::WORD), None);
        let source = include_str!("cli.rs");
        let run = &source[source.find("pub fn run(args: Vec<String>)").unwrap()..];
        assert!(run.find("asks_ducky(&args)").unwrap() < run.find("is_sandbox_word").unwrap());
    }

    #[test]
    fn the_older_words_still_work() {
        for word in ["mcp", "bridge", "migrate", "--browser-relock", "--update-probe", "--verify-panel", "--ensure-panel", REMOVE_SANDBOX_VM, "sandbox-exec", "sandbox-check", "sandbox-nope"] {
            assert!(is_command(word), "{word}");
            assert_eq!(asks_ducky(&words(&[word])), None, "{word} keeps its own route");
        }
        assert_eq!(asks_ducky(&[]), None, "a plain start");
        assert_eq!(asks_ducky(&words(&["--port", "0"])), None);
        assert_eq!(parse_sandbox(&words(&["sandbox-check", "--full"])).unwrap().role, SandboxRole::Check);
        assert_eq!(dispatch_sandbox(&words(&["sandbox-nope"]), sandbox_handler), EXIT_USAGE);
    }

    #[test]
    fn the_remove_word_is_a_command() {
        assert!(is_command(REMOVE_SANDBOX_VM) && is_sandbox_word(REMOVE_SANDBOX_VM));
        assert_eq!(parse_sandbox(&words(&[REMOVE_SANDBOX_VM])).unwrap().role, SandboxRole::RemoveVm);
        assert!(!is_sandbox_word("mcp") && !is_sandbox_word("--browser-relock"), "other commands keep their own routes");
    }

    #[test]
    fn exec_passes_the_program_through_untouched() {
        let call = parse_sandbox(&words(&["sandbox-exec", "--", "C:/a b/py.exe", "-c", "print(\"x y\")", "", "--spec", "--"])).unwrap();
        assert_eq!(call.role, SandboxRole::Exec);
        assert_eq!(call.program, words(&["C:/a b/py.exe", "-c", "print(\"x y\")", "", "--spec", "--"]), "quotes, spaces, empty words and dashes kept");
        assert_eq!(helper_args(&call), words(&["--", "C:/a b/py.exe", "-c", "print(\"x y\")", "", "--spec", "--"]));
        // The walls' wrapper starts `sandbox-exec -- <argv>`: what it built comes back as is.
        assert_eq!(helper_args(&parse_sandbox(&words(&["sandbox-exec", "--", "git", "status"])).unwrap()), words(&["--", "git", "status"]));
        // The helper's second run, inside the walls on Windows letters, reaches it with its word.
        assert_eq!(helper_args(&parse_sandbox(&words(&["sandbox-exec", "--reset", "--", "sh", "-i"])).unwrap()), words(&["--reset", "--", "sh", "-i"]));
        assert!(parse_sandbox(&words(&["sandbox-exec", "--reset"])).is_err() && parse_sandbox(&words(&["sandbox-exec", "--", "--reset"])).unwrap().flags.is_empty());
    }

    #[test]
    fn check_takes_its_switches_mode_and_report() {
        let call = parse_sandbox(&words(&["sandbox-check", "--full", "--out", "C:/r.json", "--cluster"])).unwrap();
        assert_eq!(call.flags, vec![(String::from("--full"), String::new()), (String::from("--out"), String::from("C:/r.json")), (String::from("--cluster"), String::new())]);
        assert_eq!(parse_sandbox(&words(&["sandbox-check", "--mode", "cluster"])).unwrap().get("--mode"), Some("cluster"));
        assert_eq!(parse_sandbox(&words(&["sandbox-check"])).unwrap().flags, vec![]);
        assert_eq!(parse_sandbox(&words(&["sandbox-relay", "--spec", "r.json"])).unwrap().get("--spec"), Some("r.json"));
    }

    #[test]
    fn missing_arguments_answer_usage() {
        let err = parse_sandbox(&words(&["sandbox-exec"])).unwrap_err();
        assert!(err.contains("the program goes after `--`") && err.contains("usage: sandbox-exec -- <program> [args…]"), "{err}");
        assert!(parse_sandbox(&words(&["sandbox-exec", "--"])).unwrap_err().contains("no program to start"));
        assert!(parse_sandbox(&words(&["sandbox-exec", "--", ""])).unwrap_err().contains("no program to start"));
        assert!(parse_sandbox(&words(&["sandbox-relay"])).unwrap_err().contains("missing `--spec`"));
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec"])).unwrap_err().contains("needs a value"));
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec", ""])).unwrap_err().contains("needs a value"));
        assert!(parse_sandbox(&words(&["sandbox-check", "--out"])).unwrap_err().contains("needs a value"));
        assert_eq!(dispatch_sandbox(&words(&["sandbox-exec"]), |_| Some(ok_handler as SandboxHandler)), EXIT_USAGE, "no handler runs on a bad call");
    }

    #[test]
    fn malformed_argv_and_unknown_commands_are_refused() {
        assert!(parse_sandbox(&words(&["sandbox-exec", "git", "status"])).unwrap_err().contains("the program goes after `--`"));
        assert!(parse_sandbox(&words(&["sandbox-exec", "--spec", "run.json"])).unwrap_err().contains("the program goes after `--`"), "the old --spec shape");
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec", "a", "--net", "x"])).unwrap_err().contains("unknown option `--net`"));
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec=a"])).unwrap_err().contains("unknown option"));
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec", "a", "--spec", "b"])).unwrap_err().contains("given twice"));
        assert!(parse_sandbox(&words(&["sandbox-check", "--full", "--full"])).unwrap_err().contains("given twice"));
        assert!(parse_sandbox(&words(&["sandbox-check", "--out", "--full"])).unwrap_err().contains("needs a value"));
        assert!(parse_sandbox(&words(&["sandbox-check", "--mode", "deep"])).unwrap_err().contains("`--mode deep` is not one of quick, full, cluster"));
        assert!(parse_sandbox(&words(&["sandbox-check", "stray"])).unwrap_err().contains("unknown option `stray`"));
        assert!(parse_sandbox(&words(&[REMOVE_SANDBOX_VM, "--yes"])).unwrap_err().contains("unknown option `--yes`"));
        assert!(parse_sandbox(&words(&["sandbox-nope"])).unwrap_err().contains("unknown sandbox command `sandbox-nope`"));
        assert!(parse_sandbox(&words(&["sandbox-engine-remove"])).unwrap_err().contains("unknown sandbox command"));
        assert_eq!(dispatch_sandbox(&words(&["sandbox-nope"]), |_| Some(ok_handler as SandboxHandler)), EXIT_USAGE);
    }

    #[test]
    fn each_role_dispatches_to_its_handler_or_answers_unavailable() {
        for role in [SandboxRole::Exec, SandboxRole::Check, SandboxRole::Close, SandboxRole::RemoveVm] {
            assert!(sandbox_handler(role).is_some(), "{role:?} is attached");
        }
        // Unsupported relay: no process entry, exit 69.
        assert!(sandbox_handler(SandboxRole::Relay).is_none());
        assert_eq!(dispatch_sandbox(&words(&["sandbox-relay", "--spec", "r.json"]), sandbox_handler), EXIT_UNAVAILABLE);
        // The table picks per role.
        fn exec_seen(call: &SandboxCall) -> u8 {
            if call.role == SandboxRole::Exec && call.program == ["git"] { 3 } else { 99 }
        }
        let table = |r: SandboxRole| (r == SandboxRole::Exec).then_some(exec_seen as SandboxHandler);
        assert_eq!(dispatch_sandbox(&words(&["sandbox-exec", "--", "git"]), table), 3);
        assert_eq!(dispatch_sandbox(&words(&["sandbox-check"]), table), EXIT_UNAVAILABLE);
        assert_eq!(dispatch_sandbox(&words(&["sandbox-check"]), |_| Some(ok_handler as SandboxHandler)), 7);
    }

    #[test]
    fn check_dispatches_to_its_handler() {
        let attached = sandbox_handler(SandboxRole::Check).map(|h| h as usize);
        assert_eq!(attached, Some(crate::sandbox::check::handle as SandboxHandler as usize));
        assert_eq!(sandbox_handler(SandboxRole::RemoveVm).map(|h| h as usize), Some(remove_vm as SandboxHandler as usize));
    }

    use crate::sandbox::vm::uninstall::{self, Os};
    use std::path::PathBuf;

    fn vm(name: &str, running: bool, containers: usize, volumes: &[&str]) -> Result<Option<VmState>, String> {
        Ok(Some(VmState { name: name.into(), running, containers, volumes: words(volumes), no_disk: false, noted: false }))
    }

    /// Ducky stops an idle machine, and an uninstall then found it stopped: with the note of that
    /// stop it is judged as if it still ran, without one it stays.
    #[test]
    fn a_machine_ducky_stopped_is_judged_by_the_volumes_it_noted() {
        use crate::sandbox::vm::at_stop;
        let name = "ducky-0123456789ab";
        let dir = std::env::temp_dir().join(format!("ducky-cli-noted-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("diffdisk"), "disk").unwrap();
        let (vol, disks) = ("ducky-vol-chat1.db", || lima_disks(&dir));
        let stopped = |backups: Vec<BackupFact>| {
            let mut facts = win_facts(with_note(vm(name, false, 0, &[]), &dir, |_| disks()), Ok(None));
            facts.backups = backups;
            facts
        };
        // No note: refused, as before.
        let (got, ran) = removal(&stopped(Vec::new()));
        assert!(got.unwrap_err().contains("stopped ducky-0123456789ab") && ran.is_empty());
        // Empty at its stop: it goes.
        at_stop::write(&dir, name, &[]).unwrap();
        let (got, ran) = removal(&stopped(Vec::new()));
        assert!(got.is_ok_and(|r| r.ok()) && ran[0].ends_with("machine rm -f ducky-0123456789ab"), "{ran:?}");
        // It held a volume: refused by that volume's name, until a verified backup covers it.
        at_stop::write(&dir, name, &words(&[vol])).unwrap();
        let (got, ran) = removal(&stopped(Vec::new()));
        assert!(got.unwrap_err().contains(vol) && ran.is_empty());
        let mut unverified = backup_of(vol);
        unverified.verified = false;
        assert!(removal(&stopped(vec![unverified])).0.is_err());
        let covered = stopped(vec![backup_of(vol)]);
        let (got, _) = removal(&covered);
        let gone = got.unwrap();
        assert!(gone.ok());
        assert_eq!(removed_volumes(&covered, &gone), words(&[vol]), "and its record is forgotten with it");
        // Another machine's note says nothing about this one.
        std::fs::rename(at_stop::file(&dir, name), at_stop::file(&dir, "ducky-aaaaaaaaaaaa")).unwrap();
        std::fs::copy(at_stop::file(&dir, "ducky-aaaaaaaaaaaa"), at_stop::file(&dir, name)).unwrap();
        assert_eq!(with_note(vm("ducky-aaaaaaaaaaaa", false, 0, &[]), &dir, |_| disks()), vm("ducky-aaaaaaaaaaaa", false, 0, &[]));
        // A running machine is asked itself; the note is not looked at.
        at_stop::write(&dir, name, &words(&[vol])).unwrap();
        assert_eq!(with_note(vm(name, true, 0, &[]), &dir, |_| panic!("no look")), vm(name, true, 0, &[]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn own_fact(chat: &str, state: Result<Option<VmState>, String>) -> OwnFact {
        OwnFact { chat: chat.into(), root: PathBuf::from("C:/D/machines").join(chat), state }
    }

    #[test]
    fn a_removal_of_everything_asks_every_chats_own_machine_too() {
        let shared = win_facts(vm("uefn-ducky-1a2b3c4d", true, 0, &[]), Ok(None));
        // An empty one goes with the shared one, its folder too.
        let (w, blockers) = vm_removal_of(&shared, &[own_fact("chat-a", vm("uefn-ducky-9f9f9f9f", true, 0, &[])), own_fact("chat-b", Ok(None))]);
        assert_eq!(uninstall::refusal(&blockers), None);
        let steps = uninstall::plan(&w).unwrap();
        for chat in ["chat-a", "chat-b"] {
            assert!(steps.contains(&uninstall::Step::RemoveDir(PathBuf::from("C:/D/machines").join(chat))), "{chat}");
        }
        // Saved data, work and an unknown one each keep everything, by the chat's name.
        for (state, word) in [
            (vm("uefn-ducky-9f9f9f9f", true, 0, &["ducky-vol-chat-a.shop.db"]), "ducky-vol-chat-a.shop.db"),
            (vm("uefn-ducky-9f9f9f9f", false, 0, &[]), "sandbox chat-a"),
            (vm("uefn-ducky-9f9f9f9f", true, 2, &[]), "2 running in uefn-ducky-9f9f9f9f, the own machine of sandbox chat-a"),
            (Err("no answer".into()), "can't confirm"),
        ] {
            let (_, blockers) = vm_removal_of(&shared, &[own_fact("chat-a", state)]);
            assert!(uninstall::refusal(&blockers).is_some_and(|why| why.contains(word)), "{word}: {blockers:?}");
        }
        // Its volumes leave the index with it.
        let removed = uninstall::Removed { own_volumes: words(&["ducky-vol-chat-a.shop.db"]), ..Default::default() };
        assert_eq!(removed_volumes(&shared, &removed), words(&["ducky-vol-chat-a.shop.db"]));
        // A distro Podman forgot is found by the name in the machine's own folder.
        assert!(forgotten_own(&shared, &[own_fact("chat-b", Ok(None))]).is_empty(), "no name kept");
    }

    #[test]
    fn an_own_machine_with_saved_data_goes_only_with_a_yes() {
        let name = "ducky-aaaaaaaaaaaa";
        let noted = |volumes: &[&str]| Ok(Some(VmState { name: name.into(), running: false, containers: 0, volumes: words(volumes), no_disk: false, noted: true }));
        for empty in [vm(name, true, 1, &[]), noted(&[]), Ok(None)] {
            assert_eq!(own_may_go(&own_fact("chat-a", empty), false), Ok(()));
        }
        for held in [vm(name, true, 0, &["ducky-vol-chat-a.shop.db"]), noted(&["ducky-vol-chat-a.shop.db"])] {
            let fact = own_fact("chat-a", held);
            assert!(matches!(own_may_go(&fact, false), Err(OwnRemoval::Kept(volumes, _)) if volumes == words(&["ducky-vol-chat-a.shop.db"])));
            assert_eq!(own_may_go(&fact, true), Ok(()));
        }
        // Off, and nobody listed what it holds: it may hold data.
        let unknown = own_fact("chat-a", vm(name, false, 0, &[]));
        assert!(matches!(own_may_go(&unknown, false), Err(OwnRemoval::Kept(volumes, why)) if volumes.is_empty() && why.contains("may hold")));
        assert_eq!(own_may_go(&unknown, true), Ok(()));
        // Unread: not even with a yes.
        assert!(own_may_go(&own_fact("chat-a", Err("timed out".into())), true).is_err());
    }

    #[test]
    fn the_machines_own_disk_is_the_one_looked_at() {
        let registered = [podman_distro(own_dist()), Distro { name: "podman-other".into(), base: "C:/x".into() }];
        assert_eq!(wsl_disks(HALF_SET_UP, &registered), [own_dist().join("ext4.vhdx")]);
        assert!(wsl_disks("uefn-ducky-gone", &registered).is_empty(), "not registered: no disk, so no note counts");
    }

    #[test]
    fn a_set_up_that_never_made_its_disk_can_be_removed() {
        let mut facts = win_facts(vm("ducky-0123456789ab", false, 0, &[]), Ok(None));
        assert!(removal(&facts).0.unwrap_err().contains("no verified recovery copy"), "a stopped machine with a disk stays");
        if let Ok(Some(machine)) = &mut facts.machine {
            machine.no_disk = true;
        }
        let (got, ran) = removal(&facts);
        assert!(got.is_ok_and(|r| r.ok()) && ran[0].ends_with("machine rm -f ducky-0123456789ab"), "{ran:?}");
    }

    #[test]
    fn only_a_lima_folder_without_any_disk_counts_as_empty() {
        let dir = std::env::temp_dir().join(format!("ducky-lima-no-disk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("lima.yaml"), "vmType: qemu").unwrap();
        assert!(lima_has_no_disk(&dir), "settings only");
        for disk in LIMA_DISKS {
            std::fs::write(dir.join(disk), "").unwrap();
            assert!(!lima_has_no_disk(&dir), "{disk}");
            std::fs::remove_file(dir.join(disk)).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!lima_has_no_disk(&dir), "a folder it can't read is never called empty");
    }

    fn win_facts(machine: Result<Option<VmState>, String>, k8s_machine: Result<Option<VmState>, String>) -> VmFacts {
        VmFacts {
            os: Os::Windows,
            tools_root: PathBuf::from("C:/D/tools/sandbox"),
            podman: Some(PathBuf::from("C:/D/tools/sandbox/podman-5.4.2/usr/bin/podman.exe")),
            app_data: PathBuf::from("C:/D"),
            lima_home: PathBuf::from("C:/u/.ducky-lima"),
            machine,
            k8s_machine,
            backups: Vec::new(),
        }
    }

    /// `remove_everything` with these facts: what it ran, or why it refused.
    fn removal(facts: &VmFacts) -> (Result<uninstall::Removed, String>, Vec<String>) {
        let (w, b) = vm_removal(facts);
        let ran = std::cell::RefCell::new(Vec::new());
        let got = uninstall::remove_everything(
            &w,
            &b,
            |p, a, _| {
                ran.borrow_mut().push(format!("{} {}", p.display(), a.join(" ")));
                Ok(())
            },
            |d| {
                ran.borrow_mut().push(format!("rm {}", d.display()));
                Ok(())
            },
        );
        (got, ran.into_inner())
    }

    const HALF_SET_UP: &str = "uefn-ducky-fce43af2";

    /// Where Podman's WSL machine keeps its distro, under this install's profile.
    fn own_dist() -> PathBuf {
        uninstall::windows_data(&PathBuf::from("C:/D")).join(r"home\.local\share\containers\podman\machine\wsl\wsldist").join(HALF_SET_UP)
    }

    fn podman_distro(base: PathBuf) -> Distro {
        Distro { name: format!("podman-{HALF_SET_UP}"), base }
    }

    /// `remove_vm_with` for a machine Podman forgot: the answer, the printed lines and
    /// everything it did, in order (`unregister X`, programs, `rm` folders).
    fn forgotten_removal(facts: &VmFacts, registered: &[Distro], unregister_ok: bool) -> (Result<uninstall::Removed, String>, Vec<String>, Vec<String>) {
        let ran = std::cell::RefCell::new(Vec::new());
        let (got, lines) = remove_vm_with(
            facts,
            &words(&[HALF_SET_UP]),
            registered,
            |name| {
                ran.borrow_mut().push(format!("unregister {name}"));
                if unregister_ok { Ok(()) } else { Err("Wsl/Service/E_ACCESSDENIED".into()) }
            },
            |p, a, _| {
                ran.borrow_mut().push(format!("{} {}", p.display(), a.join(" ")));
                Ok(())
            },
            |d| {
                ran.borrow_mut().push(format!("rm {}", d.display()));
                Ok(())
            },
        );
        (got, lines, ran.into_inner())
    }

    #[test]
    fn a_forgotten_machines_distro_inside_this_install_is_unregistered_before_its_folders_go() {
        let facts = win_facts(Ok(None), Ok(None));
        let (got, lines, ran) = forgotten_removal(&facts, &[podman_distro(own_dist())], true);
        assert!(got.as_ref().is_ok_and(|r| r.ok()), "{got:?}");
        assert_eq!(ran.first().map(String::as_str), Some("unregister podman-uefn-ducky-fce43af2"), "{ran:?}");
        assert_eq!(ran.iter().filter(|r| r.starts_with("unregister")).count(), 1, "{ran:?}");
        assert!(ran.iter().any(|r| r.starts_with("rm ")), "the folders still go: {ran:?}");
        assert_eq!(lines, words(&["removed: WSL distro podman-uefn-ducky-fce43af2"]));
        // The same, `\\?\`-prefixed, other case and slashes, as the registry may write it.
        let raw = PathBuf::from(format!(r"\\?\{}", own_dist().to_string_lossy().replace('/', "\\").to_uppercase()));
        assert_eq!(forgotten_removal(&facts, &[podman_distro(raw)], true).2.first().map(String::as_str), Some("unregister podman-uefn-ducky-fce43af2"));
    }

    #[test]
    fn a_same_named_distro_elsewhere_is_never_touched_and_is_named() {
        let facts = win_facts(Ok(None), Ok(None));
        let escape = uninstall::windows_data(&PathBuf::from("C:/D")).join(r"..\..\..\Users\me\wsl").join(HALF_SET_UP);
        for base in [PathBuf::from(r"D:\other-ducky\wsldist\uefn-ducky-fce43af2"), PathBuf::from("C:/Dx/vm/podman"), escape] {
            let (got, lines, ran) = forgotten_removal(&facts, &[podman_distro(base.clone())], true);
            assert!(!ran.iter().any(|r| r.starts_with("unregister")), "{base:?}: {ran:?}");
            assert!(got.is_ok(), "{got:?}");
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].starts_with("kept: WSL distro podman-uefn-ducky-fce43af2 (at ") && lines[0].contains(&base.display().to_string()), "{lines:?}");
        }
    }

    #[test]
    fn a_failed_unregister_keeps_the_folders_and_names_the_distro() {
        let (got, lines, ran) = forgotten_removal(&win_facts(Ok(None), Ok(None)), &[podman_distro(own_dist())], false);
        let why = got.expect_err("a still-registered distro stops the removal");
        assert!(why.contains("podman-uefn-ducky-fce43af2") && why.contains("E_ACCESSDENIED"), "{why}");
        assert_eq!(ran, words(&["unregister podman-uefn-ducky-fce43af2"]), "nothing else ran, no folder went");
        assert!(lines.iter().any(|l| l.starts_with("failed: WSL distro podman-uefn-ducky-fce43af2")), "{lines:?}");
    }

    #[test]
    fn nothing_registered_removes_as_before_and_other_distros_are_ignored() {
        let facts = win_facts(Ok(None), Ok(None));
        let (before, before_ran) = removal(&facts);
        let others = [Distro { name: "Ubuntu-24.04".into(), base: own_dist() }, Distro { name: "podman-machine-default".into(), base: own_dist() }];
        for registered in [&[][..], &others[..]] {
            let (got, lines, ran) = forgotten_removal(&facts, registered, true);
            assert_eq!((got, lines, ran), (before.clone(), Vec::new(), before_ran.clone()));
        }
    }

    #[test]
    fn the_refusals_come_before_any_distro_is_touched() {
        let busy = win_facts(Ok(None), vm("uefn-ducky-1a2b3c4d-k8s", true, 1, &[]));
        let (got, lines, ran) = forgotten_removal(&busy, &[podman_distro(own_dist())], true);
        assert!(got.as_ref().is_err_and(|why| why.contains("Sandbox work is running")), "{got:?}");
        assert!(ran.is_empty() && lines.is_empty(), "{ran:?} {lines:?}");
    }

    #[test]
    fn only_kept_names_podman_forgot_are_checked() {
        // Off Windows, and for a machine Podman still lists, nothing is asked of WSL.
        let mut mac = win_facts(Ok(None), Ok(None));
        mac.os = Os::MacOs;
        assert!(forgotten_machines(&mac).is_empty());
        assert!(forgotten_machines(&win_facts(vm("uefn-ducky-1a2b3c4d", false, 0, &[]), Err("x".into()))).is_empty());
    }

    /// The panel (`sandbox::panel`) reads the same facts the CLI removal does.
    #[test]
    fn the_vm_facts_reader_is_callable_with_no_arguments() {
        let _: fn() -> VmFacts = read_vm_facts;
        let _: fn() -> crate::cli::VmFacts = crate::cli::read_vm_facts;
    }

    #[test]
    fn an_unreadable_fact_refuses_the_removal() {
        for facts in [
            win_facts(Err("C:/D/vm/podman/machine-name: access denied".into()), Ok(None)),
            win_facts(Ok(None), Err("podman machine inspect: no such machine".into())),
        ] {
            let (_, b) = vm_removal(&facts);
            assert!(b.identity_unsure, "{facts:?}");
            let (got, ran) = removal(&facts);
            assert!(got.is_err() && ran.is_empty(), "never guesses towards removing: {got:?} {ran:?}");
        }
        // A VM sandbox running: live work, so the VM stays and the reason says so.
        let (got, ran) = removal(&win_facts(vm("ducky-0123456789ab", true, 2, &[]), Ok(None)));
        assert!(got.unwrap_err().contains("Sandbox work is running (2 running in ducky-0123456789ab)") && ran.is_empty());
        // Saved data with no recovery check in this process, or in a stopped VM it won't start.
        let (_, b) = vm_removal(&win_facts(vm("ducky-0123456789ab", true, 0, &["ducky-vol-chat1.db"]), Ok(None)));
        assert_eq!(b.unrecovered, words(&["ducky-vol-chat1.db"]));
        let (got, ran) = removal(&win_facts(vm("ducky-0123456789ab", false, 0, &[]), Ok(None)));
        assert!(got.unwrap_err().contains("stopped ducky-0123456789ab") && ran.is_empty());
        // A running cluster is live; a stopped one holds no saved data.
        assert_eq!(vm_removal(&win_facts(Ok(None), vm("uefn-ducky-1a2b3c4d-k8s", true, 1, &[]))).1.live, words(&["1 running in uefn-ducky-1a2b3c4d-k8s"]));
        assert_eq!(vm_removal(&win_facts(Ok(None), vm("uefn-ducky-1a2b3c4d-k8s", false, 0, &[]))).1, uninstall::Blockers::default());
    }

    /// A backup of `volume` in chat-1's backups folder under `C:/D`, every check passing.
    fn backup_of(volume: &str) -> BackupFact {
        BackupFact { volume: volume.into(), archive: PathBuf::from("C:/D").join(BACKUPS_DIR).join("chat-1").join("b-1.tar"), archive_present: true, verified: true, protected: true }
    }

    /// The volumes `vm_removal` leaves unrecovered for one running, idle machine holding `volumes`.
    fn unrecovered_with(volumes: &[&str], backups: Vec<BackupFact>) -> Vec<String> {
        let mut facts = win_facts(vm("ducky-0123456789ab", true, 0, volumes), Ok(None));
        facts.backups = backups;
        vm_removal(&facts).1.unrecovered
    }

    #[test]
    fn only_a_verified_protected_backup_kept_outside_the_removal_recovers_a_volume() {
        let vol = "ducky-vol-chat1.db";
        assert!(unrecovered_with(&[vol], vec![backup_of(vol)]).is_empty(), "verified, protected, present, kept: recovered");
        let (got, _) = removal(&{
            let mut f = win_facts(vm("ducky-0123456789ab", true, 0, &[vol]), Ok(None));
            f.backups = vec![backup_of(vol)];
            f
        });
        assert!(got.unwrap().ok(), "the removal goes ahead");
        let worse: [(&str, fn(&mut BackupFact)); 6] = [
            ("unverified", |b| b.verified = false),
            ("unprotected", |b| b.protected = false),
            ("archive missing", |b| b.archive_present = false),
            ("another volume's", |b| b.volume = "ducky-vol-chat1.other".into()),
            ("inside the VM's data", |b| b.archive = PathBuf::from("C:/D/vm/podman/b-1.tar")),
            ("outside Ducky's backups", |b| b.archive = PathBuf::from("C:/elsewhere/b-1.tar")),
        ];
        for (what, make) in worse {
            let mut b = backup_of(vol);
            make(&mut b);
            assert_eq!(unrecovered_with(&[vol], vec![b]), words(&[vol]), "{what} backup: refused");
        }
        assert_eq!(unrecovered_with(&[vol], Vec::new()), words(&[vol]), "no backup: refused");
        // Two volumes, one covered: refused, naming only the other.
        let other = "ducky-vol-chat1.cache";
        assert_eq!(unrecovered_with(&[vol, other], vec![backup_of(vol)]), words(&[other]));
        let (got, ran) = removal(&{
            let mut f = win_facts(vm("ducky-0123456789ab", true, 0, &[vol, other]), Ok(None));
            f.backups = vec![backup_of(vol)];
            f
        });
        assert!(got.unwrap_err().contains(other) && ran.is_empty());
    }

    #[test]
    fn a_backups_manifest_is_read_strictly() {
        let root = std::env::temp_dir().join(format!("ducky-cli-backups-{}", std::process::id()));
        let chat = root.join("chat-1");
        std::fs::create_dir_all(&chat).unwrap();
        let manifest = |archive: &str, engine: &str, protected: bool| {
            let mut m = serde_json::json!({"format": 1, "source": {"chat": "chat-1", "project": "p", "name": "db", "engine": engine},
                "created": 1, "archive": archive, "archive_bytes": 0, "sha256": "00", "entries": []});
            if protected {
                m["protected"] = true.into();
            }
            m.to_string()
        };
        std::fs::write(chat.join("a.manifest.json"), manifest("a.tar", "ducky-vol-chat1.db", true)).unwrap();
        std::fs::write(chat.join("b.manifest.json"), manifest("../b.tar", "ducky-vol-chat1.db", true)).unwrap();
        std::fs::write(chat.join("c.manifest.json"), manifest("c.tar", "ducky-vol-chat1.other", true)).unwrap();
        std::fs::write(chat.join("d.manifest.json"), "not json").unwrap();
        std::fs::write(root.join("b.tar"), "outside").unwrap();
        let mut got = read_backups(&root, &words(&["ducky-vol-chat1.db"]));
        got.sort_by(|a, b| a.archive.cmp(&b.archive));
        // Only the wanted volume's; its archive missing (a) or named with a path (b) is never present or verified.
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got.iter().all(|b| b.volume == "ducky-vol-chat1.db" && b.protected && !b.archive_present && !b.verified), "{got:?}");
        // A damaged archive beside its manifest is present but not verified.
        std::fs::write(chat.join("a.tar"), "not the archive the manifest names").unwrap();
        let a = read_backups(&root, &words(&["ducky-vol-chat1.db"])).into_iter().find(|b| b.archive.ends_with("a.tar")).unwrap();
        assert!(a.archive_present && !a.verified, "{a:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_fully_successful_removal_forgets_its_machines_volumes() {
        let facts = win_facts(vm("ducky-0123456789ab", true, 0, &["ducky-vol-chat1.shop.db"]), vm("uefn-ducky-1a2b3c4d-k8s", false, 0, &[]));
        let all = uninstall::Removed { done: words(&["machine"]), ..Default::default() };
        assert_eq!(removed_volumes(&facts, &all), words(&["ducky-vol-chat1.shop.db"]), "machine A's volumes");
        let part = uninstall::Removed { done: words(&["machine"]), failed: words(&["C:/D/vm/podman: busy"]), ..Default::default() };
        assert!(removed_volumes(&facts, &part).is_empty(), "a failed removal forgets nothing");
        // A machine that was not there (or unread) lists no volumes to forget.
        assert!(removed_volumes(&win_facts(Ok(None), Err("unread".into())), &all).is_empty());
        // Forgetting A's keeps every other record (B's).
        let vols = crate::sandbox::volumes::Volumes::in_memory();
        let decl = serde_json::json!({"db": {}});
        let a = vols.declare("chat1", "shop", crate::sandbox::volumes::Kind::Volume, &decl, 1).unwrap()["db"].clone();
        vols.declare("chat2", "blog", crate::sandbox::volumes::Kind::Volume, &decl, 1).unwrap();
        assert_eq!(a, "ducky-vol-chat1.shop.db");
        assert_eq!(vols.forget(&removed_volumes(&facts, &all)).unwrap(), vec![a]);
        assert!(vols.list("chat1").is_empty() && vols.list("chat2").len() == 1);
    }

    #[test]
    fn remove_vm_builds_where_from_this_pc() {
        // `volumes` holds Ducky's own only: `ducky_volumes` drops the rest when the facts are read.
        let facts = win_facts(vm("ducky-0123456789ab", true, 0, &[]), vm("uefn-ducky-1a2b3c4d-k8s", false, 0, &[]));
        let (w, b) = vm_removal(&facts);
        assert_eq!(b, uninstall::Blockers::default(), "running, idle, no Ducky volumes: nothing in the way");
        assert_eq!((w.os, &w.tools_root, &w.app_data, &w.lima_home), (Os::Windows, &facts.tools_root, &facts.app_data, &facts.lima_home));
        assert_eq!((w.machine.as_deref(), w.k8s_machine.as_deref()), (Some("ducky-0123456789ab"), Some("uefn-ducky-1a2b3c4d-k8s")));
        assert!(w.owned.is_empty());
        assert_eq!(w.keep, vec![PathBuf::from("C:/D/ducky.db"), PathBuf::from("C:/D/vm/backups"), PathBuf::from("C:/D").join(BACKUPS_DIR)]);
        let (got, ran) = removal(&facts);
        assert!(got.unwrap().ok());
        assert!(ran.iter().any(|r| r.ends_with("machine rm -f ducky-0123456789ab")) && ran.iter().any(|r| r.ends_with("machine rm -f uefn-ducky-1a2b3c4d-k8s")), "{ran:?}");
        // Nothing made: no machine to remove, only Ducky's own engine folders.
        let (w, b) = vm_removal(&win_facts(Ok(None), Ok(None)));
        assert_eq!((w.machine, w.k8s_machine, b), (None, None, uninstall::Blockers::default()));
    }

    #[test]
    fn engine_answers_are_read_strictly() {
        assert_eq!(running_containers(r#"[{"State":"running"},{"State":"exited"},{}]"#), Ok(2));
        assert!(running_containers("Error: not json").is_err());
        let row = |name: &str, label: &str| format!(r#"{{"State":"running","Names":["{name}"],"Labels":{{"ducky.box":"{label}"}}}}"#);
        let gate = crate::sandbox::net_rules::gate::gate_name("chat-1");
        assert_eq!(running_containers(&format!("[{},{}]", row(&gate, "gate"), row("net-build-0123456789ab", "gate"))), Ok(0), "nobody can stop a gate, so it never keeps the VM");
        // A chat's box is work, and neither the label nor the name alone makes a gate.
        assert_eq!(running_containers(&format!("[{},{},{}]", row("ducky-chat-1", "1"), row("web", "gate"), row(&gate, ""))), Ok(3));
        assert_eq!(ducky_volumes(r#"[{"Name":"ducky-vol-a"},{"Name":"theirs"}]"#), Ok(words(&["ducky-vol-a"])));
        assert_eq!(inspect_running(r#"[{"State":"running"}]"#), Ok(true));
        assert_eq!(inspect_running(r#"[{"State":"stopped"}]"#), Ok(false));
        assert!(inspect_running("[]").is_err(), "no state is an unread fact");
        // A kept machine with no Podman to ask: unread (so refused); no machine: nothing to ask.
        assert_eq!(podman_vm(None, &[], Ok(Some("uefn-ducky-1a2b3c4d".into()))), Err(uninstall::PODMAN_MISSING.to_string()));
        assert_eq!(podman_vm(None, &[], Ok(None)), Ok(None));
        assert!(machine_gone("podman machine inspect uefn-ducky-1a: Error: uefn-ducky-1a: VM does not exist"));
        assert!(!machine_gone("podman machine inspect uefn-ducky-1a: Access is denied."), "an unread fact stays unsure");
        let dir = std::env::temp_dir().join(format!("ducky-cli-kept-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(kept_name(&dir.join("absent")), Ok(None));
        std::fs::write(dir.join("empty"), " \n").unwrap();
        assert!(kept_name(&dir.join("empty")).is_err());
        std::fs::write(dir.join("name"), "uefn-ducky-1a2b3c4d\n").unwrap();
        assert_eq!(kept_name(&dir.join("name")), Ok(Some("uefn-ducky-1a2b3c4d".into())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A program that never answers (Windows: `ping -n 30`; else `sleep 30`).
    fn hanging() -> (PathBuf, Vec<&'static str>) {
        if cfg!(windows) {
            (PathBuf::from("ping"), vec!["-n", "30", "127.0.0.1"])
        } else {
            (PathBuf::from("sleep"), vec!["30"])
        }
    }

    #[test]
    fn a_read_that_never_answers_ends_at_its_limit_and_refuses_the_removal() {
        let (program, args) = hanging();
        let started = std::time::Instant::now();
        let why = read_program(&program, &args, &[], std::time::Duration::from_millis(300)).unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "killed at the limit, not waited out");
        assert!(why.starts_with(uninstall::NO_ANSWER) && why.contains("took longer than 0.3 s"), "{why}");
        // A timed-out volume read on a running VM that may hold saved data: refused, nothing runs.
        let facts = win_facts(Err(why), Ok(None));
        let (_, b) = vm_removal(&facts);
        assert!(b.no_answer && b.identity_unsure);
        let (got, ran) = removal(&facts);
        assert_eq!(got.unwrap_err(), uninstall::NO_ANSWER_FIX);
        assert!(ran.is_empty(), "never removes on an unknown answer: {ran:?}");
        // Any other unread fact keeps its own refusal.
        let (_, b) = vm_removal(&win_facts(Err("access denied".into()), Ok(None)));
        assert!(b.identity_unsure && !b.no_answer);
    }

    #[test]
    fn a_normal_read_answers_its_stdout_and_a_failed_one_its_error() {
        let (program, args): (PathBuf, Vec<&str>) =
            if cfg!(windows) { (PathBuf::from("cmd"), vec!["/c", "echo", "[]"]) } else { (PathBuf::from("sh"), vec!["-c", "echo []"]) };
        assert_eq!(read_program(&program, &args, &[], READ_LIMIT).unwrap().trim(), "[]");
        let (program, args): (PathBuf, Vec<&str>) =
            if cfg!(windows) { (PathBuf::from("cmd"), vec!["/c", "exit", "3"]) } else { (PathBuf::from("sh"), vec!["-c", "exit 3"]) };
        let why = read_program(&program, &args, &[], READ_LIMIT).unwrap_err();
        assert!(!why.starts_with(uninstall::NO_ANSWER), "{why}");
    }
}
