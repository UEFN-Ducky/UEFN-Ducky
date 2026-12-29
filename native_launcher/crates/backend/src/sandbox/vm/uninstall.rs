//! What Ducky's sandbox VM takes on disk, and removing it (S8.10).
//!
//! `disk_usage` reads file sizes and, only when the machine already runs, `podman system df`:
//! measuring never starts anything. `plan` lists what removal would do, only for Ducky's own
//! machines (`ducky-<hash>`, `uefn-ducky-<id>-k8s`, Lima's `ducky-k8s` on macOS and Linux)
//! and, on Linux, IDs S6.17 verified as Ducky's on the PC's own Podman (earlier builds). `refusal` says no while work runs or saved data has no
//! verified recovery. The store and the recovery index are never in the plan.
//!
//! Callers: the panel's `sandbox_vm_remove` (the person's click), `ducky_self_care`'s storage
//! report (`self_care_entry`) and each uninstaller via `UEFN-Ducky.exe --remove-sandbox-vm`.
//! Everything here blocks: call it from `spawn_blocking` or a thread.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

const MB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    MacOs,
}

/// Disk the sandbox VM takes, in MB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskUsage {
    pub machine_mb: u64,
    pub images_mb: u64,
    pub k8s_mb: u64,
}

impl DiskUsage {
    pub fn total_mb(&self) -> u64 {
        self.machine_mb + self.images_mb + self.k8s_mb
    }

    /// `Sandbox VM: 3.4 GB (machine 1.2, images 2.2)`; the cluster only when it has one.
    pub fn label(&self) -> String {
        let gb = |mb: u64| format!("{:.1}", mb as f64 / 1024.0);
        let mut parts = vec![format!("machine {}", gb(self.machine_mb)), format!("images {}", gb(self.images_mb))];
        if self.k8s_mb > 0 {
            parts.push(format!("cluster {}", gb(self.k8s_mb)));
        }
        format!("Sandbox VM: {} GB ({})", gb(self.total_mb()), parts.join(", "))
    }
}

/// Bytes under `path` (a file or a folder), 0 when missing. Symlinks are not followed.
pub fn size_of(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path).map(|dir| dir.flatten().map(|e| size_of(&e.path())).sum()).unwrap_or(0)
}

/// Image bytes in MB from `podman system df --format json` (the `Images` row's `RawSize`).
/// Unreadable output is 0.
pub fn images_mb_from_df(json: &str) -> u64 {
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(json.trim()) else { return 0 };
    rows.iter()
        .filter(|row| row["Type"].as_str().is_some_and(|t| t.eq_ignore_ascii_case("images")))
        .filter_map(|row| row["RawSize"].as_u64())
        .sum::<u64>()
        / MB
}

/// The sandbox VM's sizes. `machine_disk` and `k8s_disk` are the machines' disk files or
/// folders; `df` runs `podman system df --format json` and is only called when `running`
/// (the machine already runs), so measuring never starts the VM.
pub fn disk_usage(
    machine_disk: &[PathBuf],
    k8s_disk: &[PathBuf],
    running: bool,
    df: impl FnOnce() -> Option<String>,
    size: impl Fn(&Path) -> u64,
) -> DiskUsage {
    let mb = |paths: &[PathBuf]| paths.iter().map(|p| size(p)).sum::<u64>() / MB;
    let images_mb = if running { df().map(|j| images_mb_from_df(&j)).unwrap_or(0) } else { 0 };
    DiskUsage { machine_mb: mb(machine_disk), images_mb, k8s_mb: mb(k8s_disk) }
}

// ---------------------------------------------------------------- may it go

/// What stands in the way of removal right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Blockers {
    /// Projects or chats with a VM sandbox running (live work).
    pub live: Vec<String>,
    /// Saved data (volumes, retained boxes) without a verified recovery copy.
    pub unrecovered: Vec<String>,
    /// The machine's identity could not be confirmed as Ducky's.
    pub identity_unsure: bool,
    /// The engine didn't answer a read in time: what it holds is unknown.
    pub no_answer: bool,
}

impl Blockers {
    /// After 'Start over' (`sandbox::reset`): the person saw every volume by name and typed
    /// their yes, so running work and data without a copy no longer stand in the way. An
    /// identity nobody confirmed and an engine that gave no answer still do.
    pub fn agreed(self) -> Blockers {
        Blockers { live: Vec::new(), unrecovered: Vec::new(), ..self }
    }
}

/// The start of a read's error when the engine ran past its time limit.
pub const NO_ANSWER: &str = "Ducky's Linux VM didn't answer: ";

/// The refusal for [`Blockers::no_answer`]: never removed on an unknown answer.
pub const NO_ANSWER_FIX: &str =
    "Ducky's Linux VM didn't answer, so Ducky can't check it for saved sandbox data and it stays. Restart the PC, then remove the sandbox VM again.";

/// Why removal is refused now, or None when it may go.
pub fn refusal(b: &Blockers) -> Option<String> {
    if b.no_answer {
        return Some(NO_ANSWER_FIX.into());
    }
    if b.identity_unsure {
        return Some("Ducky can't confirm the sandbox VM is its own, so it stays.".into());
    }
    if !b.live.is_empty() {
        return Some(format!("Sandbox work is running ({}). Stop it first, then remove the sandbox VM.", b.live.join(", ")));
    }
    if !b.unrecovered.is_empty() {
        return Some(format!(
            "Saved sandbox data has no verified recovery copy ({}). Export or delete it first, then remove the sandbox VM.",
            b.unrecovered.join(", ")
        ));
    }
    None
}

/// The storage report's row and `ducky_self_care`'s offer: removal is offered only when
/// nothing blocks it.
pub fn self_care_entry(usage: &DiskUsage, blockers: &Blockers) -> Value {
    let why_not = refusal(blockers);
    let mut row = json!({
        "name": "Sandbox VM",
        "label": usage.label(),
        "machine_mb": usage.machine_mb,
        "images_mb": usage.images_mb,
        "k8s_mb": usage.k8s_mb,
        "total_mb": usage.total_mb(),
    });
    match why_not {
        None if usage.total_mb() > 0 => row["offer"] = json!({"action": "sandbox_vm_remove", "label": "Remove the sandbox VM"}),
        None => {}
        Some(why) => row["kept"] = json!(why),
    }
    row
}

/// `ducky_self_care`'s storage row for the sandbox VM, or None when no machine was made. Only
/// the disk files are measured: the machine's disk already holds its images, and nothing is
/// asked of the machine, so a stopped one stays stopped.
pub fn self_care_row(w: &Where, blockers: &Blockers, size: impl Fn(&Path) -> u64) -> Option<Value> {
    if w.machine.is_none() && w.k8s_machine.is_none() && w.own.is_empty() {
        return None;
    }
    let usage = disk_usage(&w.machine_disk(), &w.k8s_disk(), false, || None, size);
    Some(self_care_entry(&usage, blockers))
}

// ---------------------------------------------------------------- what goes

/// Where Ducky's engine lives on this PC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Where {
    pub os: Os,
    /// Shared portable tools (`sandbox::paths::tools_root`).
    pub tools_root: PathBuf,
    /// Windows: the Podman client the machine was made with ([`windows_podman`]); None when
    /// neither it nor the tools folder's is there (no machine is then removed).
    pub podman: Option<PathBuf>,
    /// This Ducky's data root (`app_data_dir`).
    pub app_data: PathBuf,
    /// macOS and Linux `LIMA_HOME` (`~/.ducky-lima`).
    pub lima_home: PathBuf,
    /// Ducky's machine (`engine::machine_name`), when one was made.
    pub machine: Option<String>,
    /// The cluster's machine (`cluster::machine_name` on Windows, `ducky-k8s` on macOS and Linux).
    pub k8s_machine: Option<String>,
    /// The chats' own machines.
    pub own: Vec<Own>,
    /// Linux: what S6.17 verified as Ducky's on the PC's own Podman (nothing else is touched).
    pub owned: Vec<Owned>,
    /// Never deleted, nor any folder holding one: the store and the recovery index.
    pub keep: Vec<PathBuf>,
}

/// A chat's own machine: its folder and, when one was made, its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Own {
    pub chat: String,
    /// `<app data>/machines/<chat>` (`engine::Machine::root`).
    pub root: PathBuf,
    pub machine: Option<String>,
    /// The saved volumes read in it.
    pub volumes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owned {
    Container(String),
    Image(String),
}

/// The Windows machine's private profile under `app_data`: `windows::data_dir`.
pub fn windows_data(app_data: &Path) -> PathBuf {
    app_data.join("vm").join("podman")
}

/// A kept machine and no Podman to remove it with: refused, folders kept.
pub const PODMAN_MISSING: &str = "Ducky's Podman is missing, so the sandbox VM can't be removed safely.";

/// Windows' `podman.exe` as `engine::windows_exe` picks it: the path `windows::ensure_ready`
/// saved in `podman-exe` (`<tools>/podman-<version>/usr/bin/podman.exe`), else the tools
/// folder's, else the pinned one Ducky downloaded: `podman-exe` is saved only when a set-up ended
/// ready, and a VM whose first start failed must be removable too. Only a program that is there;
/// None when none is.
pub fn windows_podman(app_data: &Path, tools_root: &Path) -> Option<PathBuf> {
    let saved = std::fs::read_to_string(windows_data(app_data).join("podman-exe"))
        .ok()
        .map(|saved| PathBuf::from(saved.trim()))
        .filter(|saved| !saved.as_os_str().is_empty() && saved.is_file());
    let downloaded = tools_root.join(format!("podman-{}", crate::sandbox::wsl::PODMAN_VERSION)).join("usr").join("bin").join("podman.exe");
    saved.or_else(|| [tools_root.join("podman").join("podman.exe"), downloaded].into_iter().find(|p| p.is_file()))
}

/// The Windows machine's Podman environment, as `windows::machine_env` sets it: the whole
/// profile moves (Podman ignores `XDG_CONFIG_HOME` on Windows). PATH is inherited.
pub fn windows_machine_env(app_data: &Path) -> Vec<(String, String)> {
    let data = windows_data(app_data);
    let at = |sub: &str| data.join(sub).to_string_lossy().into_owned();
    [("USERPROFILE", "home"), ("HOME", "home"), ("APPDATA", "appdata"), ("XDG_DATA_HOME", "data"), ("TEMP", "temp"), ("TMP", "temp")]
        .iter()
        .map(|(key, sub)| (key.to_string(), at(sub)))
        .collect()
}

/// Why a downloaded engine program stays after the VM is removed.
pub const SHARED_PROGRAM: &str =
    "the downloaded program stays. It is in the tools folder every Ducky sandbox on this PC shares, another Ducky's VM may need it to be removed, and the next set-up uses it again. Delete the folder by hand to free its space";

impl Where {
    /// The downloaded engine programs that are on disk: Podman's folder in the shared tools
    /// folder (Windows) or Lima's (macOS, Linux). Never removed with the VM ([`SHARED_PROGRAM`]).
    pub fn shared_programs(&self) -> Vec<PathBuf> {
        let folder = match self.os {
            // `<tools>/podman-<version>/usr/bin/podman.exe`: the folder right under the tools root.
            Os::Windows => self.podman.as_ref().and_then(|exe| exe.ancestors().find(|dir| dir.parent() == Some(self.tools_root.as_path()))).map(Path::to_path_buf),
            Os::MacOs | Os::Linux => Some(super::macos::lima_folder_in(&self.tools_root)),
        };
        folder.into_iter().filter(|dir| dir.is_dir()).collect()
    }

    /// Folders made only for the engine: Ducky's Podman profile, the cluster's profile, Lima's
    /// home and those of the chats' own machines.
    pub fn engine_folders(&self) -> Vec<PathBuf> {
        let mut folders = match self.os {
            Os::Windows => vec![windows_data(&self.app_data), self.app_data.join("vm").join("k8s")],
            Os::MacOs | Os::Linux => vec![self.lima_home.clone(), self.app_data.join("vm").join("k8s")],
        };
        folders.extend(self.own.iter().map(|own| own.root.clone()));
        folders
    }

    /// The machines' disks, for `disk_usage`.
    pub fn machine_disk(&self) -> Vec<PathBuf> {
        let own = self.own.iter().filter_map(|own| match self.os {
            Os::Windows => Some(windows_data(&own.root)),
            Os::MacOs | Os::Linux => own.machine.as_ref().map(|name| self.lima_home.join(name)),
        });
        let mut disks: Vec<PathBuf> = match (self.os, &self.machine) {
            // The disk itself stands in the folder the person chose, once it was moved there.
            (Os::Windows, Some(_)) => std::iter::once(windows_data(&self.app_data)).chain(crate::sandbox::place::folder().map(|to| to.join("vm"))).collect(),
            (Os::MacOs | Os::Linux, Some(name)) => vec![self.lima_home.join(name)],
            _ => Vec::new(),
        };
        disks.extend(own);
        disks
    }

    pub fn k8s_disk(&self) -> Vec<PathBuf> {
        match (self.os, &self.k8s_machine) {
            (Os::MacOs | Os::Linux, Some(name)) => vec![self.lima_home.join(name)],
            (_, Some(_)) => vec![self.app_data.join("vm").join("k8s")],
            _ => Vec::new(),
        }
    }
}

/// One removal step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Run { program: PathBuf, args: Vec<String>, env: Vec<(String, String)> },
    RemoveDir(PathBuf),
}

fn hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// `ducky-` and 12 hex digits (`engine::machine_name`, macOS and Linux), or Windows'
/// `uefn-ducky-<id>` by `windows::machine_name`'s own rule (lowercase letters, digits and
/// `-`). Never a cluster's `…-k8s` name: that is [`is_duckys_cluster`].
pub fn is_duckys_machine(name: &str) -> bool {
    let windows = name.strip_prefix("uefn-ducky-").is_some_and(|id| {
        !id.is_empty() && !name.ends_with("-k8s") && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    });
    windows || name.strip_prefix("ducky-").is_some_and(|h| h.len() == 12 && hex(h))
}

/// `uefn-ducky-<id>-k8s` (`cluster::machine_name`) or the Lima `ducky-k8s` (macOS, Linux).
pub fn is_duckys_cluster(name: &str) -> bool {
    name == "ducky-k8s"
        || name
            .strip_prefix("uefn-ducky-")
            .and_then(|rest| rest.strip_suffix("-k8s"))
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// A full or short Podman ID (12 to 64 lowercase hex digits).
pub fn is_podman_id(id: &str) -> bool {
    (12..=64).contains(&id.len()) && hex(id)
}

fn under(path: &Path, root: &Path) -> bool {
    path.starts_with(root) && path != root
}

/// Lima instances in the shared `LIMA_HOME` that are not this Ducky's: `~/.ducky-lima` is one per
/// account, and every Ducky data folder on the PC keeps its own `ducky-<hash>` VM there. Lima's
/// own `_config` and the like start with `_`.
fn other_lima_instances(w: &Where) -> Vec<String> {
    let own = |name: &str| w.own.iter().any(|own| own.machine.as_deref() == Some(name));
    let ours = |name: &str| w.machine.as_deref() == Some(name) || w.k8s_machine.as_deref() == Some(name) || own(name);
    let Ok(entries) = std::fs::read_dir(&w.lima_home) else { return Vec::new() };
    let mut others: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('_') && !ours(name))
        .collect();
    others.sort();
    others
}

/// The step that removes `own`'s machine; None when none was made.
fn own_machine_step(w: &Where, own: &Own) -> Result<Option<Step>, String> {
    let Some(name) = &own.machine else { return Ok(None) };
    if !is_duckys_machine(name) {
        return Err(format!("{name} is not Ducky's machine"));
    }
    let args = |words: &[&str]| words.iter().map(|word| word.to_string()).collect::<Vec<_>>();
    Ok(Some(match w.os {
        Os::Windows => {
            let program = w.podman.clone().ok_or_else(|| PODMAN_MISSING.to_string())?;
            Step::Run { program, args: args(&["machine", "rm", "-f", name]), env: windows_machine_env(&own.root) }
        }
        Os::MacOs | Os::Linux => {
            let env = vec![("LIMA_HOME".to_string(), w.lima_home.to_string_lossy().into_owned())];
            Step::Run { program: super::macos::limactl_in(&w.tools_root), args: args(&["delete", "-f", name]), env }
        }
    }))
}

/// Removes one chat's own machine and its folder. The caller asked whether it may go; the shared
/// machine, the cluster and Lima's home are not touched.
pub fn remove_own(
    w: &Where,
    own: &Own,
    run: impl FnMut(&Path, &[String], &[(String, String)]) -> Result<(), String>,
    remove_dir: impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<Removed, String> {
    if !under(&own.root, &w.app_data) || own.root.file_name().and_then(|name| name.to_str()) != Some(own.chat.as_str()) {
        return Err(format!("{} is not one of Ducky's folders", own.root.display()));
    }
    let steps = own_machine_step(w, own)?.into_iter().chain([Step::RemoveDir(own.root.clone())]);
    Ok(carry_out(steps, run, remove_dir))
}

/// What removing everything does here, in order: machines first, then their folders.
/// Refuses a name or ID that isn't Ducky's and a folder that is not under Ducky's own roots
/// or that holds the store or the recovery index.
pub fn plan(w: &Where) -> Result<Vec<Step>, String> {
    let s = |v: &str| v.to_string();
    let mut steps = Vec::new();
    let podman = || w.podman.clone().ok_or_else(|| PODMAN_MISSING.to_string());
    let limactl = super::macos::limactl_in(&w.tools_root);
    let lima_env = vec![(s("LIMA_HOME"), w.lima_home.to_string_lossy().into_owned())];
    match w.os {
        Os::Windows => {
            if let Some(name) = &w.machine {
                if !is_duckys_machine(name) {
                    return Err(format!("{name} is not Ducky's machine"));
                }
                steps.push(Step::Run { program: podman()?, args: vec![s("machine"), s("rm"), s("-f"), name.clone()], env: windows_machine_env(&w.app_data) });
            }
            if let Some(name) = &w.k8s_machine {
                if !is_duckys_cluster(name) {
                    return Err(format!("{name} is not Ducky's cluster machine"));
                }
                // As cluster::podman_env: the cluster's machine lives in its own profile.
                let k8s = w.app_data.join("vm").join("k8s");
                let at = |sub: &str| k8s.join(sub).to_string_lossy().into_owned();
                let env = vec![
                    (s("USERPROFILE"), at("home")),
                    (s("HOME"), at("home")),
                    (s("XDG_DATA_HOME"), at("data")),
                    (s("APPDATA"), at("appdata")),
                ];
                steps.push(Step::Run { program: podman()?, args: vec![s("machine"), s("rm"), s("-f"), name.clone()], env });
            }
        }
        Os::MacOs | Os::Linux => {
            for name in w.machine.iter().chain(&w.k8s_machine) {
                if !is_duckys_machine(name) && !is_duckys_cluster(name) {
                    return Err(format!("{name} is not Ducky's machine"));
                }
                steps.push(Step::Run { program: limactl.clone(), args: vec![s("delete"), s("-f"), name.clone()], env: lima_env.clone() });
            }
        }
    }
    for own in &w.own {
        steps.extend(own_machine_step(w, own)?);
    }
    if w.os == Os::Linux {
        // Earlier builds' leftovers on the PC's own Podman: only what S6.17 verified,
        // containers before their images.
        let mut owned = w.owned.clone();
        owned.sort_by_key(|o| matches!(o, Owned::Image(_)));
        for o in owned {
            let (args, id) = match o {
                Owned::Container(id) => (vec![s("rm"), s("-f"), id.clone()], id),
                Owned::Image(id) => (vec![s("rmi"), s("-f"), id.clone()], id),
            };
            if !is_podman_id(&id) {
                return Err(format!("{id} is not a verified Podman ID"));
            }
            steps.push(Step::Run { program: PathBuf::from("podman"), args, env: Vec::new() });
        }
    }
    for dir in w.engine_folders() {
        let ours = under(&dir, &w.app_data) || (w.os != Os::Windows && dir == w.lima_home && dir.ends_with(".ducky-lima"));
        if !ours {
            return Err(format!("{} is not one of Ducky's folders", dir.display()));
        }
        if w.keep.iter().any(|k| k.starts_with(&dir)) {
            return Err(format!("{} holds saved data, so it stays", dir.display()));
        }
        // Another Ducky's VM lives in the shared Lima home: `limactl delete` took ours, the home stays.
        if w.os != Os::Windows && dir == w.lima_home && !other_lima_instances(w).is_empty() {
            continue;
        }
        steps.push(Step::RemoveDir(dir));
    }
    Ok(steps)
}

/// What a removal did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    pub done: Vec<String>,
    pub failed: Vec<String>,
    /// What stayed on purpose, and why.
    pub kept: Vec<String>,
    /// The saved volumes that went with the chats' own machines.
    pub own_volumes: Vec<String>,
}

impl Removed {
    pub fn ok(&self) -> bool {
        self.failed.is_empty()
    }
    pub fn to_json(&self) -> Value {
        json!({"ok": self.ok(), "done": self.done, "failed": self.failed, "kept": self.kept})
    }
}

/// Removes the sandbox VM: refuses while `blockers` say no, then runs `plan(w)` through `run`
/// (a program's exit, `Ok` when it succeeded) and `remove_dir`. A failed machine removal keeps
/// the folders, so a machine is never left without its disk.
pub fn remove_everything(
    w: &Where,
    blockers: &Blockers,
    run: impl FnMut(&Path, &[String], &[(String, String)]) -> Result<(), String>,
    remove_dir: impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<Removed, String> {
    if let Some(why) = refusal(blockers) {
        return Err(why);
    }
    let mut out = carry_out(plan(w)?, run, remove_dir);
    if out.ok() {
        out.own_volumes = w.own.iter().flat_map(|own| own.volumes.iter().cloned()).collect();
        out.kept = w.shared_programs().iter().map(|dir| format!("{}: {SHARED_PROGRAM}", dir.display())).collect();
        let others = if w.os == Os::Windows { Vec::new() } else { other_lima_instances(w) };
        if !others.is_empty() {
            out.kept.push(format!("{}: another Ducky's VM is in it ({})", w.lima_home.display(), others.join(", ")));
        }
    }
    Ok(out)
}

/// Runs `steps` in order; once one failed, no folder goes.
fn carry_out(
    steps: impl IntoIterator<Item = Step>,
    mut run: impl FnMut(&Path, &[String], &[(String, String)]) -> Result<(), String>,
    mut remove_dir: impl FnMut(&Path) -> std::io::Result<()>,
) -> Removed {
    let mut out = Removed::default();
    for step in steps {
        match step {
            Step::Run { program, args, env } => {
                let what = format!("{} {}", program.file_name().unwrap_or_default().to_string_lossy(), args.join(" "));
                match run(&program, &args, &env) {
                    Ok(()) => out.done.push(what),
                    Err(error) => out.failed.push(format!("{what}: {error}")),
                }
            }
            Step::RemoveDir(dir) if out.ok() => match remove_dir(&dir) {
                Ok(()) => out.done.push(format!("deleted {}", dir.display())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => out.failed.push(format!("{}: {error}", dir.display())),
            },
            Step::RemoveDir(dir) => out.failed.push(format!("{} kept: its machine is still there", dir.display())),
        }
    }
    out
}

/// Runs one engine program for `remove_everything`, Ducky's own environment plus `env`.
pub fn run_program(program: &Path, args: &[String], env: &[(String, String)]) -> Result<(), String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).envs(env.iter().cloned()).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stderr).to_lowercase();
    // Already gone is the goal.
    if text.contains("does not exist") || text.contains("no such") || text.contains("not found") {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&out.stderr).trim().chars().take(300).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const DF: &str = r#"[
        {"Type":"Images","Total":3,"Active":1,"RawSize":2362232012,"RawReclaimable":0,"TotalCount":3},
        {"Type":"Containers","Total":1,"Active":1,"RawSize":4096,"RawReclaimable":0,"TotalCount":1},
        {"Type":"Local Volumes","Total":1,"Active":1,"RawSize":999999999,"RawReclaimable":0,"TotalCount":1}
    ]"#;

    fn win() -> Where {
        Where {
            os: Os::Windows,
            tools_root: PathBuf::from("C:/Ducky/tools"),
            podman: Some(PathBuf::from("C:/Ducky/tools/podman-5.4.2/usr/bin/podman.exe")),
            app_data: PathBuf::from("C:/Ducky/data"),
            lima_home: PathBuf::from("C:/unused/.ducky-lima"),
            machine: Some("ducky-0123456789ab".into()),
            k8s_machine: Some("uefn-ducky-1a2b3c4d-k8s".into()),
            own: Vec::new(),
            owned: Vec::new(),
            keep: vec![PathBuf::from("C:/Ducky/data/sandbox-store"), PathBuf::from("C:/Ducky/data/recovery.json")],
        }
    }

    fn mac() -> Where {
        Where {
            os: Os::MacOs,
            tools_root: PathBuf::from("/t"),
            podman: None,
            app_data: PathBuf::from("/u/Library/Application Support/UEFN-Ducky"),
            lima_home: PathBuf::from("/u/.ducky-lima"),
            machine: Some("ducky-0123456789ab".into()),
            k8s_machine: Some("ducky-k8s".into()),
            own: Vec::new(),
            owned: Vec::new(),
            keep: Vec::new(),
        }
    }

    fn args(steps: &[Step]) -> Vec<String> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Run { args, .. } => Some(args.join(" ")),
                Step::RemoveDir(_) => None,
            })
            .collect()
    }

    #[test]
    fn sizes_are_read_from_sample_df_json_and_the_disk_file() {
        assert_eq!(images_mb_from_df(DF), 2252, "Images row only, volumes and containers apart");
        assert_eq!(images_mb_from_df("not json"), 0);
        let size = |p: &Path| if p.ends_with("podman") { 1258291200 } else { 0 };
        let w = win();
        let usage = disk_usage(&w.machine_disk(), &[], true, || Some(DF.into()), size);
        assert_eq!(usage, DiskUsage { machine_mb: 1200, images_mb: 2252, k8s_mb: 0 });
        assert_eq!(usage.label(), "Sandbox VM: 3.4 GB (machine 1.2, images 2.2)");
    }

    #[test]
    fn size_of_sums_a_real_folder() {
        let dir = std::env::temp_dir().join(format!("ducky-vm-size-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a"), [0u8; 10]).unwrap();
        std::fs::write(dir.join("sub").join("b"), [0u8; 5]).unwrap();
        assert_eq!(size_of(&dir), 15);
        assert_eq!(size_of(&dir.join("missing")), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nothing_is_started_just_to_measure() {
        let asked = RefCell::new(false);
        let usage = disk_usage(&win().machine_disk(), &win().k8s_disk(), false, || {
            *asked.borrow_mut() = true;
            Some(DF.into())
        }, |_| 0);
        assert!(!*asked.borrow(), "podman is never called while the machine is stopped");
        assert_eq!(usage.images_mb, 0);
    }

    #[test]
    fn only_duckys_own_machines_are_removed() {
        let steps = plan(&win()).unwrap();
        assert_eq!(args(&steps), ["machine rm -f ducky-0123456789ab", "machine rm -f uefn-ducky-1a2b3c4d-k8s"]);
        let Step::Run { env, .. } = &steps[1] else { panic!() };
        assert!(env.contains(&("APPDATA".into(), win().app_data.join("vm").join("k8s").join("appdata").to_string_lossy().into_owned())));
        assert_eq!(args(&plan(&mac()).unwrap()), ["delete -f ducky-0123456789ab", "delete -f ducky-k8s"]);
        for (machine, k8s) in [("podman-machine-default", "uefn-ducky-1a2b-k8s"), ("ducky-0123456789ab", "k8s"), ("ducky-XYZ", "ducky-k8s")] {
            let mut w = win();
            w.machine = Some(machine.into());
            w.k8s_machine = Some(k8s.into());
            assert!(plan(&w).is_err(), "{machine} / {k8s}");
        }
        let mut w = mac();
        w.machine = Some("default".into());
        assert!(plan(&w).is_err());
    }

    #[test]
    fn the_shared_lima_home_stays_while_another_duckys_vm_is_in_it() {
        let root = std::env::temp_dir().join(format!("ducky-lima-shared-{}", std::process::id()));
        let home = root.join(".ducky-lima");
        let mut w = linux();
        w.lima_home = home.clone();
        for dir in ["_config", "ducky-0123456789ab", "ducky-k8s"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        // Only our VMs and Lima's own folder: the home goes.
        assert!(plan(&w).unwrap().contains(&Step::RemoveDir(home.clone())));
        // Another data folder's VM: ours is deleted by limactl, the home and theirs stay.
        std::fs::create_dir_all(home.join("ducky-aaaaaaaaaaaa")).unwrap();
        let steps = plan(&w).unwrap();
        assert_eq!(args(&steps), ["delete -f ducky-0123456789ab", "delete -f ducky-k8s"]);
        assert!(!steps.contains(&Step::RemoveDir(home.clone())));
        let out = remove_everything(&w, &Blockers::default(), |_, _, _| Ok(()), |_| Ok(())).unwrap();
        assert!(out.kept.iter().any(|k| k.contains("another Ducky's VM is in it (ducky-aaaaaaaaaaaa)")), "{:?}", out.kept);
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn linux() -> Where {
        Where {
            os: Os::Linux,
            tools_root: PathBuf::from("/t"),
            podman: None,
            app_data: PathBuf::from("/home/u/.local/share/UEFN-Ducky"),
            lima_home: PathBuf::from("/home/u/.ducky-lima"),
            machine: Some("ducky-0123456789ab".into()),
            k8s_machine: Some("ducky-k8s".into()),
            own: Vec::new(),
            owned: Vec::new(),
            keep: Vec::new(),
        }
    }

    #[test]
    fn linux_removes_its_lima_vms_and_their_home_as_the_mac_does() {
        let w = linux();
        let steps = plan(&w).unwrap();
        assert_eq!(args(&steps), ["delete -f ducky-0123456789ab", "delete -f ducky-k8s"]);
        let Step::Run { program, env, .. } = &steps[0] else { panic!() };
        assert_eq!(program, &super::super::macos::limactl_in(&w.tools_root), "Ducky's own limactl, never PATH's");
        assert_eq!(env, &[("LIMA_HOME".to_string(), "/home/u/.ducky-lima".to_string())]);
        assert_eq!(w.engine_folders(), [PathBuf::from("/home/u/.ducky-lima"), w.app_data.join("vm").join("k8s")]);
        assert!(steps.contains(&Step::RemoveDir(PathBuf::from("/home/u/.ducky-lima"))));
        assert_eq!(w.machine_disk(), [PathBuf::from("/home/u/.ducky-lima/ducky-0123456789ab")]);
        assert_eq!(w.k8s_disk(), [PathBuf::from("/home/u/.ducky-lima/ducky-k8s")]);
        // A foreign Lima instance is never deleted.
        let mut other = linux();
        other.machine = Some("default".into());
        assert!(plan(&other).is_err());
        // Lima's downloaded folder stays, said why.
        let dir = std::env::temp_dir().join(format!("ducky-uninstall-linux-{}", std::process::id()));
        let mut kept = linux();
        kept.tools_root = dir.clone();
        std::fs::create_dir_all(super::super::macos::lima_folder_in(&dir)).unwrap();
        assert_eq!(kept.shared_programs(), [super::super::macos::lima_folder_in(&dir)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn own_of(w: &Where, chat: &str, machine: &str) -> Own {
        Own { chat: chat.into(), root: w.app_data.join("machines").join(chat), machine: Some(machine.into()), volumes: vec![format!("ducky-vol-{chat}.shop.db")] }
    }

    #[test]
    fn removing_everything_knows_every_chats_own_machine() {
        for mut w in [win(), linux(), mac()] {
            let name = if w.os == Os::Windows { "uefn-ducky-9f9f9f9f" } else { "ducky-aaaaaaaaaaaa" };
            w.own = vec![own_of(&w, "chat-a", name)];
            let steps = plan(&w).unwrap();
            assert!(args(&steps).iter().any(|a| a.ends_with(&format!(" -f {name}"))), "{steps:?}");
            assert!(steps.contains(&Step::RemoveDir(w.own[0].root.clone())));
            if w.os == Os::Windows {
                // Podman knows it only by its own profile.
                let env = steps.iter().find_map(|s| match s { Step::Run { args, env, .. } if args.last().unwrap() == name => Some(env), _ => None }).unwrap();
                assert_eq!(env, &windows_machine_env(&w.own[0].root));
                assert!(w.machine_disk().contains(&windows_data(&w.own[0].root)));
            } else {
                assert!(w.machine_disk().contains(&w.lima_home.join(name)));
            }
            let out = remove_everything(&w, &Blockers::default(), |_, _, _| Ok(()), |_| Ok(())).unwrap();
            assert_eq!(out.own_volumes, ["ducky-vol-chat-a.shop.db"]);
            let failed = remove_everything(&w, &Blockers::default(), |_, _, _| Err("busy".into()), |_| panic!("no folder goes")).unwrap();
            assert!(failed.own_volumes.is_empty());
            w.own[0].machine = Some("podman-machine-default".into());
            assert!(plan(&w).is_err(), "never a machine that isn't Ducky's");
        }
    }

    #[test]
    fn one_chats_machine_goes_alone() {
        for w in [win(), linux()] {
            let own = own_of(&w, "chat-a", if w.os == Os::Windows { "uefn-ducky-9f9f9f9f" } else { "ducky-aaaaaaaaaaaa" });
            let (ran, gone) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
            let out = remove_own(&w, &own, |_, args, _| { ran.borrow_mut().push(args.join(" ")); Ok(()) }, |dir| { gone.borrow_mut().push(dir.to_path_buf()); Ok(()) }).unwrap();
            assert!(out.ok());
            assert_eq!((ran.borrow().len(), gone.borrow().clone()), (1, vec![own.root.clone()]), "the shared machine, the cluster and Lima's home stay");
            assert!(ran.borrow()[0].ends_with(own.machine.as_deref().unwrap()));
            let kept = remove_own(&w, &own, |_, _, _| Err("busy".into()), |_| panic!("its folder stays")).unwrap();
            assert!(!kept.ok());
            // Only ever its own folder.
            for root in [w.app_data.clone(), PathBuf::from("/elsewhere/chat-a"), w.app_data.join("machines").join("chat-b")] {
                let wrong = Own { root, ..own.clone() };
                assert!(remove_own(&w, &wrong, |_, _, _| panic!("nothing runs"), |_| panic!("nothing goes")).is_err());
            }
        }
    }

    #[test]
    fn only_verified_owned_ids_go() {
        let mut w = linux();
        w.machine = None;
        w.k8s_machine = None;
        w.owned = vec![Owned::Image("abcdef0123456789".into()), Owned::Container("0123456789ab".into())];
        assert_eq!(args(&plan(&w).unwrap()), ["rm -f 0123456789ab", "rmi -f abcdef0123456789"], "containers first");
        for bad in ["alpine:latest", "abc", "--all", "ABCDEF0123456789"] {
            w.owned = vec![Owned::Image(bad.into())];
            assert!(plan(&w).is_err(), "{bad}");
        }
        w.owned.clear();
        assert!(plan(&w).unwrap().iter().all(|s| matches!(s, Step::RemoveDir(_))), "no system podman call");
    }

    #[test]
    fn uninstall_preserves_retained_data() {
        let w = win();
        let steps = plan(&w).unwrap();
        for step in &steps {
            if let Step::RemoveDir(dir) = step {
                assert!(w.keep.iter().all(|k| !k.starts_with(dir)), "{} holds kept data", dir.display());
                assert!(dir.starts_with(&w.app_data) && dir != &w.app_data);
            }
        }
        // Kept data inside an engine folder keeps the whole plan from running.
        let mut inside = win();
        inside.keep.push(PathBuf::from("C:/Ducky/data/vm/podman/volumes-export"));
        assert!(plan(&inside).unwrap_err().contains("saved data"));
        // Saved data without a recovery copy refuses outright.
        let blockers = Blockers { unrecovered: vec!["db volume".into()], ..Blockers::default() };
        let ran = RefCell::new(0);
        let out = remove_everything(&w, &blockers, |_, _, _| { *ran.borrow_mut() += 1; Ok(()) }, |_| Ok(()));
        assert!(out.unwrap_err().contains("recovery"));
        assert_eq!(*ran.borrow(), 0);
    }

    #[test]
    fn a_yes_covers_data_and_running_work_never_an_unknown_machine() {
        let work = Blockers { live: vec!["2 running".into()], unrecovered: vec!["db-data".into()], ..Blockers::default() };
        assert!(refusal(&work).is_some());
        assert_eq!(refusal(&work.agreed()), None);
        for unknown in [Blockers { identity_unsure: true, ..Blockers::default() }, Blockers { no_answer: true, ..Blockers::default() }] {
            assert!(refusal(&unknown.agreed()).is_some());
        }
    }

    #[test]
    fn removal_is_refused_while_a_vm_sandbox_runs() {
        let blockers = Blockers { live: vec!["chat 1".into()], ..Blockers::default() };
        let ran = RefCell::new(0);
        let out = remove_everything(&win(), &blockers, |_, _, _| { *ran.borrow_mut() += 1; Ok(()) }, |_| Ok(()));
        assert!(out.unwrap_err().contains("running"));
        assert_eq!(*ran.borrow(), 0);
        let unsure = Blockers { identity_unsure: true, ..Blockers::default() };
        assert!(refusal(&unsure).is_some());
        let usage = DiskUsage { machine_mb: 1200, images_mb: 0, k8s_mb: 0 };
        assert!(self_care_entry(&usage, &blockers).get("offer").is_none());
        assert_eq!(self_care_entry(&usage, &Blockers::default())["offer"]["action"], "sandbox_vm_remove");
        assert!(self_care_entry(&DiskUsage::default(), &Blockers::default()).get("offer").is_none(), "nothing to remove");
    }

    #[test]
    fn self_care_lists_the_machine_with_its_offer_and_no_machine_no_row() {
        let size = |p: &Path| if p.ends_with("podman") { 3 * 1024 * MB } else if p.ends_with("k8s") { 512 * MB } else { 0 };
        let row = self_care_row(&win(), &Blockers::default(), size).expect("a row");
        assert_eq!(row["total_mb"], 3584, "{row}");
        assert_eq!(row["offer"]["action"], "sandbox_vm_remove");
        // Work running in it: the size shows, removal is not offered.
        let busy = Blockers { live: vec!["1 running in ducky-0123456789ab".into()], ..Blockers::default() };
        let kept = self_care_row(&win(), &busy, size).expect("a row");
        assert!(kept.get("offer").is_none() && kept["kept"].as_str().is_some_and(|why| why.contains("running")), "{kept}");
        let none = Where { machine: None, k8s_machine: None, ..win() };
        assert!(self_care_row(&none, &Blockers::default(), |_| panic!("nothing is measured")).is_none());
    }

    #[test]
    fn a_failed_machine_removal_keeps_its_folders() {
        let deleted = RefCell::new(Vec::new());
        let out = remove_everything(
            &win(),
            &Blockers::default(),
            |_, args, _| if args.last().is_some_and(|n| n.ends_with("k8s")) { Err("busy".into()) } else { Ok(()) },
            |dir| { deleted.borrow_mut().push(dir.to_path_buf()); Ok(()) },
        )
        .unwrap();
        assert!(!out.ok());
        assert!(deleted.borrow().is_empty());
        let all = remove_everything(&win(), &Blockers::default(), |_, _, _| Ok(()), |_| Ok(())).unwrap();
        assert!(all.ok());
        assert_eq!(all.done.len(), 4);
    }

    #[test]
    fn windows_real_machine_name_is_duckys() {
        for name in ["uefn-ducky-1a2b3c4d", "uefn-ducky-0f", "ducky-0123456789ab"] {
            assert!(is_duckys_machine(name), "{name}");
        }
        let mut w = win();
        w.machine = Some("uefn-ducky-1a2b3c4d".into());
        w.k8s_machine = None;
        let steps = plan(&w).unwrap();
        assert_eq!(args(&steps), ["machine rm -f uefn-ducky-1a2b3c4d"]);
        // A stopped, empty machine: the machine and its profile folder go.
        let deleted = RefCell::new(Vec::new());
        let out = remove_everything(&w, &Blockers::default(), |_, _, _| Ok(()), |dir| {
            deleted.borrow_mut().push(dir.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert!(out.ok());
        assert!(deleted.borrow().contains(&PathBuf::from("C:/Ducky/data/vm/podman")), "{:?}", deleted.borrow());
    }

    #[test]
    fn a_cluster_name_is_not_the_machine() {
        for name in ["uefn-ducky-1a2b3c4d-k8s", "ducky-k8s"] {
            assert!(!is_duckys_machine(name), "{name}");
            assert!(is_duckys_cluster(name), "{name}");
        }
        let mut w = win();
        w.machine = Some("uefn-ducky-1a2b3c4d-k8s".into());
        assert!(plan(&w).unwrap_err().contains("is not Ducky's machine"));
    }

    #[test]
    fn windows_engine_folders_match_the_machines_data_dir() {
        let w = win();
        let data = PathBuf::from("C:/Ducky/data/vm/podman");
        assert_eq!(windows_data(&w.app_data), data);
        assert_eq!(w.engine_folders(), [data.clone(), PathBuf::from("C:/Ducky/data/vm/k8s")]);
        assert_eq!(w.machine_disk(), std::slice::from_ref(&data));
        let Step::Run { env, .. } = &plan(&w).unwrap()[0] else { panic!() };
        assert_eq!(env, &windows_machine_env(&w.app_data));
        // Compared as paths: on Windows the joined text mixes `/` and `\`.
        for (key, sub) in [("USERPROFILE", "home"), ("HOME", "home"), ("APPDATA", "appdata"), ("XDG_DATA_HOME", "data"), ("TEMP", "temp")] {
            assert!(env.iter().any(|(k, v)| k == key && Path::new(v) == data.join(sub)), "{key}");
        }
        assert!(env.iter().all(|(k, _)| k != "XDG_CONFIG_HOME"), "ignored on Windows");
    }

    /// A throwaway app data and tools root.
    fn roots(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("ducky-uninstall-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (app, tools) = (base.join("data"), base.join("tools"));
        std::fs::create_dir_all(windows_data(&app)).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        (base, app, tools)
    }

    fn program(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"exe").unwrap();
    }

    #[test]
    fn the_removal_uses_the_saved_podman() {
        let (base, app, tools) = roots("saved");
        let real = tools.join("podman-5.4.2").join("usr").join("bin").join("podman.exe");
        program(&real);
        program(&tools.join("podman").join("podman.exe"));
        std::fs::write(windows_data(&app).join("podman-exe"), format!("{}\r\n", real.display())).unwrap();
        assert_eq!(windows_podman(&app, &tools), Some(real.clone()), "the saved one wins over the tools folder's");
        let mut w = win();
        w.podman = windows_podman(&app, &tools);
        let Step::Run { program, .. } = &plan(&w).unwrap()[0] else { panic!() };
        assert_eq!(program, &real);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_shared_podman_program_stays_and_the_answer_says_so() {
        let (base, app, tools) = roots("kept");
        let real = tools.join("podman-6.2.1").join("usr").join("bin").join("podman.exe");
        program(&real);
        let mut w = win();
        (w.app_data, w.tools_root, w.podman, w.keep) = (app.clone(), tools.clone(), Some(real.clone()), Vec::new());
        let gone = RefCell::new(Vec::new());
        let out = remove_everything(&w, &Blockers::default(), |_, _, _| Ok(()), |dir| {
            gone.borrow_mut().push(dir.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert!(out.ok() && gone.borrow().iter().all(|dir| dir.starts_with(&app)), "only Ducky's own data folders go: {:?}", gone.borrow());
        assert_eq!(out.kept, [format!("{}: {SHARED_PROGRAM}", tools.join("podman-6.2.1").display())]);
        assert_eq!(out.to_json()["kept"][0], out.kept[0]);
        assert!(real.is_file(), "the program is still there");
        // A failed removal names no leftovers as kept on purpose; a program that is not on disk is not named.
        let failed = remove_everything(&w, &Blockers::default(), |_, _, _| Err("busy".into()), |_| Ok(())).unwrap();
        assert!(!failed.ok() && failed.kept.is_empty());
        w.podman = Some(tools.join("podman-9").join("usr").join("bin").join("podman.exe"));
        assert!(w.shared_programs().is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn no_saved_path_falls_back_to_the_tools_folder() {
        let (base, app, tools) = roots("fallback");
        assert_eq!(windows_podman(&app, &tools), None, "neither is there");
        let fallback = tools.join("podman").join("podman.exe");
        program(&fallback);
        assert_eq!(windows_podman(&app, &tools), Some(fallback.clone()));
        // A saved path whose program is gone, or an empty file: the tools folder's.
        std::fs::write(windows_data(&app).join("podman-exe"), tools.join("podman-9").join("podman.exe").display().to_string()).unwrap();
        assert_eq!(windows_podman(&app, &tools), Some(fallback.clone()));
        std::fs::write(windows_data(&app).join("podman-exe"), "  \n").unwrap();
        assert_eq!(windows_podman(&app, &tools), Some(fallback));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_vm_whose_first_start_failed_is_removed_with_the_downloaded_podman() {
        let (base, app, tools) = roots("half-made");
        // The set-up kept the machine's name and downloaded Podman; it saved no `podman-exe`.
        let real = tools.join(format!("podman-{}", crate::sandbox::wsl::PODMAN_VERSION)).join("usr").join("bin").join("podman.exe");
        program(&real);
        assert_eq!(windows_podman(&app, &tools), Some(real.clone()));
        let mut w = win();
        w.podman = windows_podman(&app, &tools);
        let Step::Run { program, args, .. } = &plan(&w).unwrap()[0] else { panic!() };
        assert_eq!((program, &args[..3]), (&real, &["machine".to_string(), "rm".into(), "-f".into()][..]));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_missing_podman_refuses_and_keeps_the_folders() {
        for (machine, k8s) in [(Some("uefn-ducky-1a2b3c4d"), None), (None, Some("uefn-ducky-1a2b3c4d-k8s"))] {
            let mut w = win();
            w.podman = None;
            w.machine = machine.map(String::from);
            w.k8s_machine = k8s.map(String::from);
            assert_eq!(plan(&w).unwrap_err(), PODMAN_MISSING);
            let touched = RefCell::new(0);
            let out = remove_everything(&w, &Blockers::default(), |_, _, _| { *touched.borrow_mut() += 1; Ok(()) }, |_| { *touched.borrow_mut() += 1; Ok(()) });
            assert_eq!(out.unwrap_err(), PODMAN_MISSING);
            assert_eq!(*touched.borrow(), 0, "no machine rm, so no folder goes");
        }
        // No machine kept: nothing needs Podman, only Ducky's own folders go.
        let mut w = win();
        w.podman = None;
        w.machine = None;
        w.k8s_machine = None;
        assert!(plan(&w).unwrap().iter().all(|s| matches!(s, Step::RemoveDir(_))));
    }

    #[test]
    fn a_foreign_machine_stays_refused() {
        for name in ["uefn-ducky-", "uefn-ducky-ABC", "uefn-ducky-a b", "uefn-duckyx", "podman-machine-default", "ducky-XYZ", "ducky-0123", "my-uefn-ducky-1a2b"] {
            assert!(!is_duckys_machine(name), "{name}");
            let mut w = win();
            w.machine = Some(name.into());
            assert!(plan(&w).is_err(), "{name}");
        }
    }
}
