//! One wrapper decision for everything Ducky starts in a sandbox folder (S2.9): terminals,
//! apps, MCP servers and git all ask [`for_path`] / [`command`] / [`tokio_command`].
//!
//! A path outside every sandbox is never wrapped. A sandbox path is wrapped as
//! `<this exe> sandbox-exec -- argv…` with its rules in `DUCKY_WALLS_POLICY` when the machine
//! has native walls, refused with the fix when it has none, and left to the VM path
//! (S6.5-S6.10) when the VM holds the walls. [`wrapped_for`] is the pure choice.
//!
//! On Windows every walled start is built by `walls::start` (S1.18): the sandbox's drive letters
//! leased, the rules, folder and environment spelled on them. The [`Wrapper`], each [`Wrap`] it
//! makes and the [`Walled`] command hold those letters until the last of them is dropped.

use super::level::{level_for, Level};
use super::windows::Letters;
use super::{Leases, Policy, Wrap};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The variable that carries a walled child's rules.
pub const POLICY_ENV: &str = "DUCKY_WALLS_POLICY";
/// The variable that tells the helper the walled program's folder, on the sandbox's letter.
pub const CWD_ENV: &str = "DUCKY_WALLS_CWD";
/// The helper subcommand that starts a child inside the walls.
pub const HELPER: &str = "sandbox-exec";
/// Answered when the rules builder is not connected: fail closed, never start unwalled.
pub const NO_RULES: &str = "The sandbox rules are not available in this build; sandbox runs are refused.";
/// Answered for a sandbox path when the walls live in Ducky's Linux VM: the VM path starts it.
pub const IN_THE_VM: &str = "This sandbox's walls are in Ducky's Linux VM; start it through the VM.";

/// `exe sandbox-exec -- argv…` with `policy` in [`POLICY_ENV`].
pub fn wrap(exe: &Path, argv: &[String], policy: &Policy) -> Wrap {
    let mut args = vec![HELPER.to_string(), "--".to_string()];
    args.extend(argv.iter().cloned());
    let json = serde_json::to_string(policy).unwrap_or_default();
    Wrap { program: exe.to_path_buf(), args, env: vec![(POLICY_ENV.to_string(), json)], ..Default::default() }
}

/// One sandbox's walls: the helper to start, that chat's rules, and on Windows the variables
/// spelled on its letters and the letters themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wrapper {
    pub exe: PathBuf,
    pub policy: Policy,
    /// Added to every launch after the rules (empty off Windows letters).
    pub env: Vec<(String, String)>,
    /// Shared with every [`Wrap`] it makes.
    pub held: Leases,
}

impl Wrapper {
    /// No letters, nothing added: the walls as macOS and Linux start them.
    pub fn plain(exe: PathBuf, policy: Policy) -> Self {
        Self { exe, policy, env: Vec::new(), held: Leases::default() }
    }

    /// `argv` inside the walls, keeping `env_keep`, writing `pidfile` and recording denials
    /// when `trace`.
    pub fn wrap(&self, argv: &[String], env_keep: &[String], pidfile: Option<PathBuf>, trace: bool) -> Wrap {
        let mut policy = self.policy.clone();
        for name in env_keep {
            if !policy.env_keep.contains(name) {
                policy.env_keep.push(name.clone());
            }
        }
        policy.pidfile = pidfile.or(policy.pidfile);
        policy.trace = trace || policy.trace;
        let mut w = wrap(&self.exe, argv, &policy);
        w.env.extend(self.env.iter().cloned());
        w.held = self.held.clone();
        w
    }
}

/// The level decides; `make` builds the walls only for a native sandbox path. `owner` is the
/// chat whose sandbox holds the path (`""` = none).
fn choose<T>(owner: &str, level: &Level, make: impl FnOnce(&str) -> Result<T, String>) -> Result<Option<T>, String> {
    if owner.is_empty() {
        return Ok(None);
    }
    match level {
        Level::Off => Ok(None),
        Level::Native(_) => make(owner).map(Some),
        Level::Vm => Err(IN_THE_VM.to_string()),
        Level::Missing(why) => Err(why.clone()),
    }
}

/// The pure choice behind [`for_path`], without letters: `rules` builds that chat's policy
/// (called only when it is needed).
pub fn wrapper_for(
    exe: &Path,
    owner: &str,
    level: &Level,
    rules: impl FnOnce(&str) -> Result<Policy, String>,
) -> Result<Option<Wrapper>, String> {
    choose(owner, level, |owner| Ok(Wrapper::plain(exe.to_path_buf(), rules(owner)?)))
}

/// `argv` as it is started: `Ok(None)` = start it as is, `Ok(Some)` = start this wrapped
/// launch, `Err` = refused with the fix.
pub fn wrapped_for(
    exe: &Path,
    argv: &[String],
    owner: &str,
    level: &Level,
    rules: impl FnOnce(&str) -> Result<Policy, String>,
) -> Result<Option<Wrap>, String> {
    Ok(wrapper_for(exe, owner, level, rules)?.map(|w| w.wrap(argv, &[], None, false)))
}

// ---- this machine -------------------------------------------------------------------------

/// Builds a chat's rules on its leased letters (`walls::rules_on`). Rebuilt on every call (a new
/// worktree changes them); it must start no process.
pub type Rules = fn(owner: &str, letters: Option<Letters>) -> Result<Policy, String>;

static RULES: OnceLock<Rules> = OnceLock::new();

/// The rules owner connects `rules_on` here once at startup.
pub fn connect_rules(rules: Rules) {
    let _ = RULES.set(rules);
}

fn rules_for(owner: &str, letters: Option<Letters>) -> Result<Policy, String> {
    match RULES.get() {
        Some(rules) => rules(owner, letters),
        None => Err(NO_RULES.to_string()),
    }
}

/// For a launcher whose walls hook was never connected: something started in a sandbox
/// folder is refused with [`NO_RULES`], never started unwalled. `None` = `path` is outside
/// every sandbox, start it as it is.
pub fn unconnected(path: &Path) -> Option<String> {
    (!crate::sandbox::paths::owner_of(path).is_empty()).then(|| NO_RULES.to_string())
}

pub(super) fn this_exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("Ducky could not find its own program: {e}"))
}

/// The walls for something started in `path`. Outside every sandbox this answers at once;
/// for a sandbox path the level is that sandbox's own ([`level_for`]: a sandbox set to a Linux
/// box answers `IN_THE_VM`, never a native wrap); the first call measures the machine and on Windows may wait
/// for a free drive letter, so async callers run it in `spawn_blocking`. Links are resolved: a
/// link in a sandbox pointing outside is not a sandbox path. `NO_LETTER` is a refusal.
pub fn for_path(path: &Path) -> Result<Option<Wrapper>, String> {
    let owner = crate::sandbox::paths::owner_of(path);
    if owner.is_empty() {
        return Ok(None);
    }
    choose(&owner, &level_for(&owner), |owner| super::start(owner, path, &serde_json::Map::new(), rules_for))
}

/// `program args…` wrapped for `path`, as MCP sessions and apps take it: `None` = start as is.
pub fn for_launch(path: &Path, program: &Path, args: &[String], env_keep: &[String]) -> Option<Result<Wrap, String>> {
    match for_path(path) {
        Ok(None) => None,
        Ok(Some(w)) => Some(Ok(w.wrap(&argv_of(program, args), env_keep, None, false))),
        Err(fix) => Some(Err(fix)),
    }
}

fn argv_of(program: &Path, args: &[String]) -> Vec<String> {
    let mut argv = vec![program.to_string_lossy().into_owned()];
    argv.extend(args.iter().cloned());
    argv
}

/// A command ready to start, its folder and environment already on the sandbox's letters. It
/// holds those letters: keep it until the process exits.
pub struct Walled<C> {
    cmd: C,
    held: Leases,
}

impl<C> Walled<C> {
    pub fn map<D>(self, f: impl FnOnce(C) -> D) -> Walled<D> {
        Walled { cmd: f(self.cmd), held: self.held }
    }

    pub fn letters(&self) -> Option<Letters> {
        self.held.letters()
    }
}

impl<C> Deref for Walled<C> {
    type Target = C;
    fn deref(&self) -> &C {
        &self.cmd
    }
}

impl<C> DerefMut for Walled<C> {
    fn deref_mut(&mut self) -> &mut C {
        &mut self.cmd
    }
}

/// What [`command`] builds, without touching the machine: `wrapped` from [`wrapped_for`].
pub fn command_from(program: &Path, args: &[String], cwd: &Path, wrapped: Option<Wrap>) -> Walled<std::process::Command> {
    match wrapped {
        Some(w) => {
            let mut cmd = std::process::Command::new(&w.program);
            cmd.args(&w.args).envs(w.env.iter().map(|(k, v)| (k, v)));
            cmd.current_dir(w.cwd().unwrap_or_else(|| cwd.to_path_buf()));
            Walled { cmd, held: w.held }
        }
        None => {
            let mut cmd = std::process::Command::new(program);
            cmd.args(args).current_dir(cwd);
            Walled { cmd, held: Leases::default() }
        }
    }
}

/// `program args…` started in `cwd`: wrapped with its rules when `cwd` is in a sandbox with
/// walls, refused with the fix when it has none, else as is.
pub fn command(program: impl AsRef<Path>, args: &[String], cwd: &Path) -> Result<Walled<std::process::Command>, String> {
    let program = program.as_ref();
    let wrapped = for_path(cwd)?.map(|w| w.wrap(&argv_of(program, args), &[], None, false));
    Ok(command_from(program, args, cwd, wrapped))
}

/// [`command`] for tokio.
pub fn tokio_command(program: impl AsRef<Path>, args: &[String], cwd: &Path) -> Result<Walled<tokio::process::Command>, String> {
    command(program, args, cwd).map(|cmd| cmd.map(tokio::process::Command::from))
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::policy;
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    fn rules(owner: &str) -> Result<Policy, String> {
        Ok(Policy { container: format!("ducky-sbx-{owner}"), ..policy() })
    }

    fn never(_: &str) -> Result<Policy, String> {
        panic!("rules are not built for a path that is not wrapped")
    }

    const EXE: &str = "/opt/ducky/UEFN-Ducky";

    #[test]
    fn a_wrapped_command_starts_with_this_exe_and_carries_its_rules() {
        let w = wrap(Path::new(EXE), &argv(&["git", "status"]), &policy());
        assert_eq!(w.program, PathBuf::from(EXE));
        assert_eq!(w.args, argv(&["sandbox-exec", "--", "git", "status"]));
        assert_eq!(w.env.len(), 1);
        assert_eq!(w.env[0].0, "DUCKY_WALLS_POLICY");
        assert_eq!(serde_json::from_str::<Policy>(&w.env[0].1).unwrap(), policy());

        let wrapper = Wrapper::plain(EXE.into(), policy());
        let w = wrapper.wrap(&argv(&["node", "server.js"]), &argv(&["NODE_OPTIONS"]), Some("/sbx/pid".into()), true);
        let carried: Policy = serde_json::from_str(&w.env[0].1).unwrap();
        assert!(carried.env_keep.contains(&"PATH".to_string()) && carried.env_keep.contains(&"NODE_OPTIONS".to_string()));
        assert_eq!(carried.pidfile, Some(PathBuf::from("/sbx/pid")));
        assert!(carried.trace);

        let cmd = command_from(Path::new("git"), &argv(&["status"]), Path::new("/sbx/work/repo"), Some(wrap(Path::new(EXE), &argv(&["git", "status"]), &policy())));
        assert_eq!(cmd.get_program(), EXE);
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["sandbox-exec", "--", "git", "status"]);
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/sbx/work/repo")));
        assert!(cmd.get_envs().any(|(k, v)| k == "DUCKY_WALLS_POLICY" && v.is_some()));
    }

    #[test]
    fn a_path_in_a_sandbox_is_wrapped_when_native() {
        let got = wrapped_for(Path::new(EXE), &argv(&["git", "status"]), "chat-1", &Level::Native("bubblewrap"), rules)
            .unwrap()
            .expect("wrapped");
        assert_eq!(got.args[..2], ["sandbox-exec", "--"]);
        let carried: Policy = serde_json::from_str(&got.env[0].1).unwrap();
        assert_eq!(carried.container, "ducky-sbx-chat-1", "the wrapper holds that chat's rules");
        // A rules failure is a refusal, never an unwalled start.
        let broken = wrapped_for(Path::new(EXE), &argv(&["git"]), "chat-1", &Level::Native("seatbelt"), |_| Err(NO_RULES.into()));
        assert_eq!(broken.unwrap_err(), NO_RULES);
        assert_eq!(rules_for("chat-1", None).unwrap_err(), NO_RULES, "nothing connected: fail closed");
    }

    #[test]
    fn a_path_outside_a_sandbox_is_never_wrapped() {
        for level in [Level::Native("processcontainer"), Level::Vm, Level::Missing("no walls".into()), Level::Off] {
            assert_eq!(wrapped_for(Path::new(EXE), &argv(&["git"]), "", &level, never), Ok(None));
        }
        let outside = std::env::temp_dir();
        assert_eq!(for_path(&outside), Ok(None));
        let cmd = command("git", &argv(&["status"]), &outside).unwrap();
        assert_eq!(cmd.get_program(), "git");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["status"]);
        assert_eq!(cmd.get_current_dir(), Some(outside.as_path()));
    }

    #[test]
    fn a_link_out_of_a_sandbox_is_not_a_sandbox_path() {
        let id = format!("walls-wrap-{}", crate::api::uuid4());
        let work = crate::sandbox::paths::root().join(&id).join("work");
        let outside = std::env::temp_dir().join(format!("ducky-walls-outside-{id}"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = work.join("out");
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&outside).output().unwrap().status.success());
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        assert!(!crate::sandbox::paths::owner_of(&work).is_empty(), "the folder itself is a sandbox path");
        assert_eq!(crate::sandbox::paths::owner_of(&link), "", "the link resolves outside");
        assert_eq!(for_path(&link), Ok(None));

        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(crate::sandbox::paths::root().join(&id));
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn with_no_walls_a_sandbox_path_is_an_error_with_the_fix() {
        let fix = super::super::level::MACOS_FIX;
        let got = wrapped_for(Path::new(EXE), &argv(&["git"]), "chat-1", &Level::Missing(fix.into()), never);
        assert_eq!(got.unwrap_err(), fix);
        let vm = wrapped_for(Path::new(EXE), &argv(&["git"]), "chat-1", &Level::Vm, never);
        assert_eq!(vm.unwrap_err(), IN_THE_VM, "the VM path starts it, never an unwalled host start");
    }

    // ---- S1.18k: every walled start on its leased drive letter ----

    use super::super::fixtures::{fake_drives, letter_sandbox};
    use super::super::{hold_with, start_on, Os};

    type Take<'a> = &'a dyn Fn(&Path, bool) -> Result<super::super::drives::Lease, String>;

    /// `git status` in `sandbox`/work as [`command`] builds it, its letters leased by `take`.
    fn git_status(sandbox: &Path, take: Take) -> Result<Walled<std::process::Command>, String> {
        let cwd = sandbox.join("work");
        let w = start_on(Os::Windows, sandbox, "walls-wrap-chat", &cwd, &serde_json::Map::new(), |os, s| hold_with(os, s, take), |_, letters| {
            assert!(letters.is_some(), "the rules are built on the letters");
            Ok(policy())
        })?;
        let wrapped = choose("walls-wrap-chat", &Level::Native("processcontainer"), |_| Ok(w))?.map(|w| w.wrap(&argv(&["git", "status"]), &[], None, false));
        Ok(command_from(Path::new("git"), &argv(&["status"]), &cwd, wrapped))
    }

    #[test]
    fn a_wrapped_command_runs_on_its_letter() {
        let drives = fake_drives(&['C'], &['S', 'T', 'U']);
        let cmd = git_status(&letter_sandbox("walls-wrap-letter"), &|p, shared| drives.lease(p, None, shared)).unwrap();
        let on_s = |p: &std::ffi::OsStr| p.to_string_lossy().to_ascii_uppercase().starts_with("S:");
        assert!(on_s(cmd.get_current_dir().expect("a folder").as_os_str()), "{:?}", cmd.get_current_dir());
        let var = |key: &str| cmd.get_envs().find(|(k, _)| *k == key).and_then(|(_, v)| v).unwrap_or_else(|| panic!("{key} is set"));
        assert!(on_s(var("TEMP")), "TEMP={:?}", var("TEMP"));
        assert!(on_s(var(CWD_ENV)), "the helper starts the program on the letter");
        assert_eq!(cmd.get_args().take(4).collect::<Vec<_>>(), ["sandbox-exec", "--", "git", "status"]);
        assert_eq!(cmd.letters().map(|l| l.sandbox), Some('S'));
    }

    #[test]
    fn the_letter_is_held_until_the_command_guard_drops() {
        let drives = fake_drives(&[], &['S', 'T']);
        let take = |p: &Path, shared: bool| drives.lease(p, None, shared);
        let (a, b) = (letter_sandbox("walls-wrap-a"), letter_sandbox("walls-wrap-b"));
        let running = git_status(&a, &take).unwrap();
        assert!(hold_with(Os::Windows, &b, take).is_err(), "A's letter is held while its command lives");
        drop(running);
        assert_eq!(hold_with(Os::Windows, &b, take).unwrap().letters().map(|l| l.sandbox), Some('S'));
    }

    #[test]
    fn no_letter_refuses_the_wrapper_start() {
        let drives = fake_drives(&['S'], &['S']);
        let cwd = letter_sandbox("walls-wrap-full").join("work");
        let got = start_on(Os::Windows, &letter_sandbox("walls-wrap-full"), "walls-wrap-full", &cwd, &serde_json::Map::new(), |os, s| hold_with(os, s, |p, shared| drives.lease(p, None, shared)), |_, _| -> Result<Policy, String> {
            panic!("no rules are built without a letter")
        });
        assert!(got.unwrap_err().starts_with(super::super::drives::NO_LETTER), "the refusal reaches the caller; nothing starts");
    }

    #[test]
    fn macos_and_linux_wrappers_are_unchanged() {
        let sandbox = letter_sandbox("walls-wrap-unix");
        let cwd = sandbox.join("work");
        for os in [Os::Mac, Os::Linux] {
            let w = start_on(os, &sandbox, "walls-wrap-unix", &cwd, &serde_json::Map::new(), |os, s| hold_with(os, s, |_, _| panic!("no letter off Windows")), |_, letters| {
                assert!(letters.is_none());
                Ok(policy())
            })
            .unwrap();
            assert!(w.env.is_empty() && w.held.letters().is_none(), "{os:?}");
            let got = w.wrap(&argv(&["git", "status"]), &[], None, false);
            assert_eq!(got, wrap(&this_exe().unwrap(), &argv(&["git", "status"]), &policy()), "{os:?}: the plain wrap");
            let cmd = command_from(Path::new("git"), &argv(&["status"]), &cwd, Some(got));
            assert_eq!(cmd.get_current_dir(), Some(cwd.as_path()));
            assert_eq!(cmd.get_envs().map(|(k, _)| k.to_os_string()).collect::<Vec<_>>(), [POLICY_ENV]);
        }
    }

    // ---- OS7: each sandbox's own level ----

    #[test]
    fn a_sandbox_set_to_linux_is_not_wrapped_natively() {
        let chat = format!("walls-os7-ubuntu-{}", crate::api::uuid4());
        super::super::level::choose_saved(&chat, "ubuntu").unwrap();
        let level = level_for(&chat);
        let _ = super::super::level::choose_os(&chat, "");
        assert!(!matches!(level, Level::Native(_)), "a Linux box never runs on the PC's own walls: {level:?}");
        let got = choose(&chat, &level, |_| -> Result<Wrapper, String> { panic!("no native wrapper for a Linux sandbox") });
        assert!(got.is_err(), "the VM path starts it, or it is refused with the fix");
        if level == Level::Vm {
            assert_eq!(got.unwrap_err(), IN_THE_VM);
        }
        let source = include_str!("wrapper.rs");
        let body = &source[source.find("pub fn for_path(").unwrap()..source.find("pub fn for_launch(").unwrap()];
        assert!(body.contains("&level_for(&owner)"), "the wrap reads the sandbox's own level");
    }

    #[test]
    fn a_sandbox_with_no_choice_is_wrapped_as_before() {
        let chat = format!("walls-os7-none-{}", crate::api::uuid4());
        assert_eq!(&level_for(&chat), super::super::level::level(), "no choice: the PC's level");
        let native = choose(&chat, &Level::Native("processcontainer"), |owner| Ok(Wrapper::plain(EXE.into(), rules(owner)?))).unwrap().expect("wrapped");
        assert_eq!(native.policy.container, format!("ducky-sbx-{chat}"));
    }

    #[test]
    fn an_unconnected_launcher_refuses_a_sandbox_folder_only() {
        let root = crate::sandbox::paths::root().join(format!("unconnected-{}", crate::api::uuid4()));
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        assert_eq!(unconnected(&work).as_deref(), Some(NO_RULES), "never started unwalled");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(unconnected(&std::env::temp_dir()), None, "outside every sandbox: as before");
    }

    #[test]
    fn with_walls_off_nothing_is_wrapped() {
        assert_eq!(wrapped_for(Path::new(EXE), &argv(&["git"]), "chat-1", &Level::Off, never), Ok(None));
        let cmd = command_from(Path::new("git"), &argv(&["status"]), Path::new("/sbx/work"), None);
        assert_eq!(cmd.get_program(), "git");
        assert_eq!(cmd.get_envs().count(), 0);
    }
}
