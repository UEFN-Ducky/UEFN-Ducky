//! Ducky's own git (and the compilers `code.rs` starts) in a folder the caller names (S3.8,
//! S6.10). Outside every sandbox it starts as is. In a sandbox folder the walled code owns
//! `.git/config` and the hooks, so git runs inside the walls: natively through
//! [`wrapper::command`], and when the walls are Ducky's Linux VM as `podman exec` in that
//! chat's box. It never falls back to the PC's git for a VM sandbox.

use std::path::Path;
use std::sync::OnceLock;

use super::level::{level_for, Level};
use super::wrapper::{self, Walled};
use crate::sandbox::vm::engine::EngineCmd;
use crate::sandbox::vm::guest::BoxReady;
use crate::sandbox::vm::mounts::git_env;
use crate::sandbox::vm::shell::{box_env, box_path, NOT_MOUNTED, SETTING_UP};

/// Answered in VM mode while no box starter is connected: refused, never the PC's git.
pub const NO_VM_BOX: &str = "Ducky's Linux VM can't run git in this sandbox yet; sandbox runs are refused.";

/// Makes sure the chat's box runs (`vm::guest::ensure_box` with its spec), as terminals' `vm_box`.
pub type VmBox = fn(conv_id: &str, sandbox: &Path) -> Result<BoxReady, String>;

static VM_BOX: OnceLock<VmBox> = OnceLock::new();

/// The walls owner connects the box starter here once at startup.
pub fn connect_vm_box(vm_box: VmBox) {
    let _ = VM_BOX.set(vm_box);
}

/// `podman exec -w <box dir> -e K=V… <box> <program> <args…>`. `host_paths` are the positions in
/// `args` holding PC paths inside the sandbox (`-C <root>`, a pathspec): they become box paths.
/// A folder the box does not mount is refused.
pub fn vm_argv(
    name: &str,
    sandbox: &Path,
    cwd: &Path,
    program: &str,
    args: &[String],
    host_paths: &[usize],
    env: &[(String, String)],
) -> Result<Vec<String>, String> {
    let dir = box_path(sandbox, cwd).ok_or(NOT_MOUNTED)?;
    let mut argv: Vec<String> = ["podman", "exec", "-w", dir.as_str()].map(String::from).to_vec();
    for (key, value) in env {
        argv.extend(["-e".to_string(), format!("{key}={value}")]);
    }
    argv.extend([name.to_string(), program.to_string()]);
    for (i, arg) in args.iter().enumerate() {
        argv.push(if host_paths.contains(&i) { box_path(sandbox, Path::new(arg)).ok_or(NOT_MOUNTED)? } else { arg.clone() });
    }
    Ok(argv)
}

/// The VM launch for `cwd` in `owner`'s `sandbox`: the box started first, its own environment
/// plus the worktree's git variables (S6.8). Every failure is a refusal with the fix.
fn box_argv(owner: &str, sandbox: &Path, cwd: &Path, program: &str, args: &[String], host_paths: &[usize], vm_box: Option<&VmBox>) -> Result<Vec<String>, String> {
    let vm_box = vm_box.ok_or(NO_VM_BOX)?;
    let name = match vm_box(owner, sandbox)? {
        BoxReady::Ready(name) => name,
        BoxReady::SettingUp => return Err(SETTING_UP.into()),
    };
    let env = box_env(&git_env(sandbox, cwd, &|p: &Path| box_path(sandbox, p)));
    vm_argv(&name, sandbox, cwd, program, args, host_paths, &env)
}

/// Search and find read a VM sandbox's mounted folder with the file walker: no git there.
pub fn skips_git(owner: &str, level: &Level) -> bool {
    !owner.is_empty() && *level == Level::Vm
}

/// [`skips_git`] for the sandbox holding `path`, by its own OS choice (`level_for`). Measures the
/// machine on its first sandbox call: blocking.
pub fn skips_git_at(path: &Path) -> bool {
    let owner = crate::sandbox::paths::owner_of(path);
    !owner.is_empty() && skips_git(&owner, &level_for(&owner))
}

/// Whether `owner`'s git runs in its box (`Ok(true)`) or as the wrapper starts it (`Ok(false)`:
/// a project folder, native walls, walls off). A sandbox whose level is `Missing` (a Linux box
/// this PC can't start, or no walls) is refused here: the wrapper reads the PC's level and would
/// start it on the PC's native walls.
fn in_box(owner: &str, level: &Level) -> Result<bool, String> {
    match level {
        _ if owner.is_empty() => Ok(false),
        Level::Vm => Ok(true),
        Level::Missing(why) => Err(why.clone()),
        _ => Ok(false),
    }
}

/// A command with no letters held: the `podman exec` of a VM box.
/// ponytail: wrapper has no public plain constructor; `command_from(.., None)` is its unleased guard.
fn unleased(cmd: std::process::Command) -> Walled<std::process::Command> {
    wrapper::command_from(Path::new(""), &[], Path::new(""), None).map(|_| cmd)
}

/// `argv` ([`vm_argv`], which names `podman`) by Ducky's own client: its path, machine and profile.
/// No PC has a `podman` on its PATH for the box, so every clone in a Linux sandbox answered
/// "program not found" (seen live).
fn by_own_podman(podman: &EngineCmd, argv: &[String]) -> std::process::Command {
    podman.command(&argv[1..])
}

/// The choice behind [`command`]: `walled` (the wrapper's guard, passed through with its letters)
/// unless `vm`, then the box's `podman exec` from `boxed`. A refusal from either (`NO_LETTER`,
/// the box setting up) reaches the caller unchanged and nothing starts.
fn route(
    vm: bool,
    walled: impl FnOnce() -> Result<Walled<std::process::Command>, String>,
    boxed: impl FnOnce() -> Result<std::process::Command, String>,
) -> Result<Walled<std::process::Command>, String> {
    if !vm {
        return walled();
    }
    boxed().map(unleased)
}

/// `program args…` for `cwd`: as is outside every sandbox, walled natively, a `podman exec` in
/// the chat's box in VM mode, or refused with the fix. `host_paths`: see [`vm_argv`]. Blocks on
/// a sandbox path's first call: async callers use `spawn_blocking`. Keep the returned guard
/// until the process exits: on Windows it holds the sandbox's drive letters.
pub fn command(program: impl AsRef<Path>, args: &[String], cwd: &Path, host_paths: &[usize]) -> Result<Walled<std::process::Command>, String> {
    let owner = crate::sandbox::paths::owner_of(cwd);
    // The sandbox's own level: a Linux box chosen on a PC with native walls runs in the box.
    let vm = if owner.is_empty() { false } else { in_box(&owner, &level_for(&owner))? };
    let program = program.as_ref();
    route(vm, || wrapper::command(program, args, cwd), || {
        let sandbox = crate::sandbox::paths::sandbox_dir(&owner, false)?;
        let argv = box_argv(&owner, &sandbox, cwd, &program.to_string_lossy(), args, host_paths, VM_BOX.get())?;
        Ok(by_own_podman(&crate::sandbox::vm::box_podman(&owner)?, &argv))
    })
}

/// [`command`] for tokio.
pub fn tokio_command(program: impl AsRef<Path>, args: &[String], cwd: &Path, host_paths: &[usize]) -> Result<Walled<tokio::process::Command>, String> {
    command(program, args, cwd, host_paths).map(|cmd| cmd.map(tokio::process::Command::from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|w| w.to_string()).collect()
    }

    fn sandbox() -> PathBuf {
        PathBuf::from("/data/sandboxes/b2e65e88")
    }

    fn ready(conv_id: &str, _: &Path) -> Result<BoxReady, String> {
        Ok(BoxReady::Ready(format!("ducky-{conv_id}")))
    }

    fn setting_up(_: &str, _: &Path) -> Result<BoxReady, String> {
        Ok(BoxReady::SettingUp)
    }

    fn broken(_: &str, _: &Path) -> Result<BoxReady, String> {
        Err("The sandbox box could not be made: no space".into())
    }

    #[test]
    fn git_for_a_vm_sandbox_folder_is_a_podman_exec_in_its_box() {
        let cwd = sandbox().join("work").join("repo");
        let argv = box_argv("b2e65e88", &sandbox(), &cwd, "git", &words(&["status"]), &[], Some(&(ready as VmBox))).unwrap();
        assert_eq!(argv[..4], ["podman", "exec", "-w", "/sandbox/work/repo"]);
        assert_eq!(argv[argv.len() - 3..], ["ducky-b2e65e88", "git", "status"]);
        assert!(argv.contains(&"HOME=/sandbox/home".to_string()), "the box's own environment: {argv:?}");
    }

    #[test]
    fn host_paths_in_arguments_become_box_paths() {
        let root = sandbox().join("work").join("repo");
        let args = vec!["-C".to_string(), root.to_string_lossy().into_owned(), "status".into()];
        let argv = vm_argv("ducky-x", &sandbox(), &root, "git", &args, &[1], &[]).unwrap();
        assert_eq!(argv[argv.len() - 4..], ["git", "-C", "/sandbox/work/repo", "status"]);
        // Only the named positions are mapped; a path the box does not mount is refused.
        let outside = vec!["-C".to_string(), "/home/person/repo".into()];
        assert_eq!(vm_argv("ducky-x", &sandbox(), &root, "git", &outside, &[1], &[]), Err(NOT_MOUNTED.to_string()));
        assert_eq!(vm_argv("ducky-x", &sandbox(), &sandbox(), "git", &[], &[], &[]), Err(NOT_MOUNTED.to_string()), "the sandbox root is not mounted");
    }

    #[test]
    fn git_never_runs_on_the_pc_for_a_vm_sandbox() {
        let cwd = sandbox().join("work");
        let args = words(&["status"]);
        assert_eq!(box_argv("b2e65e88", &sandbox(), &cwd, "git", &args, &[], None), Err(NO_VM_BOX.to_string()));
        assert_eq!(box_argv("b2e65e88", &sandbox(), &cwd, "git", &args, &[], Some(&(setting_up as VmBox))), Err(SETTING_UP.to_string()));
        assert!(box_argv("b2e65e88", &sandbox(), &cwd, "git", &args, &[], Some(&(broken as VmBox))).unwrap_err().contains("no space"));
        // Outside every sandbox: the usual start, whatever the level.
        let cmd = command("git", &args, &std::env::temp_dir(), &[]).unwrap();
        assert_eq!(cmd.get_program(), "git");
    }

    // ---- S1.18r: the wrapper's guard, letters and all ----

    use super::super::drives::NO_LETTER;
    use super::super::fixtures::{fake_drives, letter_sandbox, policy};
    use super::super::{hold_with, start_on, Os};

    /// `git status` in `sandbox`/work, walled on Windows with its letters leased by `take`.
    fn walled_git(sandbox: &Path, owner: &str, take: &dyn Fn(&Path, bool) -> Result<super::super::drives::Lease, String>) -> Result<Walled<std::process::Command>, String> {
        let cwd = sandbox.join("work");
        let w = start_on(Os::Windows, sandbox, owner, &cwd, &serde_json::Map::new(), |os, s| hold_with(os, s, take), |_, _| Ok(policy()))?;
        let wrap = w.wrap(&words(&["git", "status"]), &[], None, false);
        Ok(wrapper::command_from(Path::new("git"), &words(&["status"]), &cwd, Some(wrap)))
    }

    fn own_podman() -> EngineCmd {
        EngineCmd { program: "/d/tools/podman.exe".into(), first_args: words(&["--connection", "ducky-root"]), env: vec![("XDG_CONFIG_HOME".into(), "/d/vm".into())] }
    }

    #[test]
    fn the_box_is_reached_by_duckys_own_podman_never_one_on_the_path() {
        let argv = box_argv("b2e65e88", &sandbox(), &sandbox().join("work"), "git", &words(&["clone"]), &[], Some(&(ready as VmBox))).unwrap();
        let cmd = by_own_podman(&own_podman(), &argv);
        assert_eq!(cmd.get_program(), "/d/tools/podman.exe");
        let said: Vec<_> = cmd.get_args().collect();
        assert_eq!(said[..4], ["--connection", "ducky-root", "exec", "-w"]);
        assert_eq!(said[said.len() - 3..], ["ducky-b2e65e88", "git", "clone"]);
        assert!(cmd.get_envs().any(|(key, _)| key == "XDG_CONFIG_HOME"), "and its profile");
    }

    fn no_box() -> Result<std::process::Command, String> {
        panic!("a natively walled start never builds a box launch")
    }

    #[test]
    fn the_walled_git_command_keeps_its_letter_until_it_ends() {
        let drives = fake_drives(&[], &['S', 'T']);
        let take = |p: &Path, shared: bool| drives.lease(p, None, shared);
        let (a, b) = (letter_sandbox("git-cmd-a"), letter_sandbox("git-cmd-b"));
        let running = route(false, || walled_git(&a, "git-cmd-a", &take), no_box).unwrap();
        assert_eq!(running.letters().map(|l| l.sandbox), Some('S'), "the guard comes back with its letter");
        assert_eq!(running.get_args().take(4).collect::<Vec<_>>(), ["sandbox-exec", "--", "git", "status"]);
        assert!(hold_with(Os::Windows, &b, take).is_err(), "the letter is held while git runs");
        drop(running);
        assert_eq!(hold_with(Os::Windows, &b, take).unwrap().letters().map(|l| l.sandbox), Some('S'), "free again after the call");
    }

    #[test]
    fn a_plain_git_command_is_unchanged() {
        let outside = std::env::temp_dir();
        let cmd = command("git", &words(&["status"]), &outside, &[]).unwrap();
        assert_eq!(cmd.get_program(), "git");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["status"]);
        assert_eq!(cmd.get_current_dir(), Some(outside.as_path()));
        assert!(cmd.letters().is_none(), "no letter outside a sandbox");
        // A VM box launch holds no letter either.
        let boxed = route(true, || panic!("a VM sandbox never starts the PC's git"), || Ok(by_own_podman(&own_podman(), &words(&["podman", "exec", "ducky-x", "git", "status"])))).unwrap();
        assert_eq!(boxed.get_program(), "/d/tools/podman.exe");
        assert!(boxed.letters().is_none());
    }

    #[test]
    fn no_letter_runs_no_git() {
        let drives = fake_drives(&['S'], &['S']);
        let full = letter_sandbox("git-cmd-full");
        let got = route(false, || walled_git(&full, "git-cmd-full", &|p, shared| drives.lease(p, None, shared)), no_box);
        assert!(got.err().expect("refused").starts_with(NO_LETTER), "the wrapper's refusal reaches the caller unchanged");
        let tokio = tokio_command("git", &words(&["status"]), &std::env::temp_dir(), &[]).unwrap();
        assert!(tokio.letters().is_none());
    }

    // ---- OS8: each sandbox's own OS choice ----

    #[test]
    fn git_for_a_sandbox_set_to_linux_never_runs_on_the_pc() {
        // c1 chose ubuntu on a PC with native walls: level_for("c1") is Vm, or Missing when the
        // VM can't start. Neither hands git to the PC's wrapper.
        assert!(skips_git("c1", &Level::Vm));
        assert_eq!(in_box("c1", &Level::Vm), Ok(true));
        let fix = "This sandbox is set to run Linux in Ducky's Linux VM, which this PC can't start: install Ducky's Linux VM.";
        assert_eq!(in_box("c1", &Level::Missing(fix.into())), Err(fix.to_string()), "refused, never the PC's walls");
        let boxed = route(in_box("c1", &Level::Vm).unwrap(), || panic!("a Linux sandbox never starts the PC's git"), || Ok(by_own_podman(&own_podman(), &words(&["podman", "exec", "ducky-c1", "git", "status"])))).unwrap();
        assert_eq!(boxed.get_program(), "/d/tools/podman.exe");
    }

    #[test]
    fn git_for_a_sandbox_with_no_choice_runs_as_before() {
        // c2 kept this PC: level_for("c2") is the PC's level, so git goes to the wrapper as before.
        for pc in [Level::Native("processcontainer"), Level::Off] {
            assert!(!skips_git("c2", &pc));
            assert_eq!(in_box("c2", &pc), Ok(false));
        }
        // A project folder keeps git on the PC whatever the level.
        for level in [Level::Vm, Level::Missing("no walls".into()), Level::Native("seatbelt")] {
            assert_eq!(in_box("", &level), Ok(false));
            assert!(!skips_git("", &level));
        }
        assert!(!skips_git_at(&std::env::temp_dir()));
    }

    #[test]
    fn search_in_a_vm_sandbox_never_starts_git() {
        assert!(skips_git("b2e65e88", &Level::Vm));
        assert!(!skips_git("", &Level::Vm), "a project folder keeps git");
        assert!(!skips_git("b2e65e88", &Level::Native("bubblewrap")), "native walls run git walled");
        assert!(!skips_git_at(&std::env::temp_dir()));
    }
}
