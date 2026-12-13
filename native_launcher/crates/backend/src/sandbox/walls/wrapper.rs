//! One wrapper decision for everything Ducky starts in a sandbox folder (S2.9): terminals,
//! apps, MCP servers and git all ask [`for_path`] / [`command`] / [`tokio_command`].
//!
//! A path outside every sandbox is never wrapped. A sandbox path is wrapped as
//! `<this exe> sandbox-exec -- argv…` with its rules in `DUCKY_WALLS_POLICY` when the machine
//! has native walls, refused with the fix when it has none, and left to the VM path
//! (S6.5-S6.10) when the VM holds the walls. [`wrapped_for`] is the pure choice.

use super::level::{level, Level};
use super::{Policy, Wrap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The variable that carries a walled child's rules.
pub const POLICY_ENV: &str = "DUCKY_WALLS_POLICY";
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
    Wrap { program: exe.to_path_buf(), args, env: vec![(POLICY_ENV.to_string(), json)] }
}

/// One sandbox's walls: the helper to start and that chat's rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wrapper {
    pub exe: PathBuf,
    pub policy: Policy,
}

impl Wrapper {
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
        wrap(&self.exe, argv, &policy)
    }
}

/// The pure choice behind [`for_path`]: `owner` is the chat whose sandbox holds the path
/// (`""` = none), `rules` builds that chat's policy (called only when it is needed).
pub fn wrapper_for(
    exe: &Path,
    owner: &str,
    level: &Level,
    rules: impl FnOnce(&str) -> Result<Policy, String>,
) -> Result<Option<Wrapper>, String> {
    if owner.is_empty() {
        return Ok(None);
    }
    match level {
        Level::Off => Ok(None),
        Level::Native(_) => Ok(Some(Wrapper { exe: exe.to_path_buf(), policy: rules(owner)? })),
        Level::Vm => Err(IN_THE_VM.to_string()),
        Level::Missing(why) => Err(why.clone()),
    }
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

/// Builds a chat's rules (`policy_for`, S3.1). Rebuilt on every call (a new worktree changes
/// them); it must start no process.
pub type Rules = fn(owner: &str) -> Result<Policy, String>;

static RULES: OnceLock<Rules> = OnceLock::new();

/// The rules owner connects `policy_for` here once at startup.
pub fn connect_rules(rules: Rules) {
    let _ = RULES.set(rules);
}

fn rules_for(owner: &str) -> Result<Policy, String> {
    match RULES.get() {
        Some(rules) => rules(owner),
        None => Err(NO_RULES.to_string()),
    }
}

fn this_exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("Ducky could not find its own program: {e}"))
}

/// The walls for something started in `path`. Outside every sandbox this answers at once;
/// for a sandbox path the first call measures the machine ([`level`]), so async callers run
/// it in `spawn_blocking`. Links are resolved: a link in a sandbox pointing outside is not a
/// sandbox path.
pub fn for_path(path: &Path) -> Result<Option<Wrapper>, String> {
    let owner = crate::sandbox::paths::owner_of(path);
    if owner.is_empty() {
        return Ok(None);
    }
    wrapper_for(&this_exe()?, &owner, level(), rules_for)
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

/// What [`command`] builds, without touching the machine: `wrapped` from [`wrapped_for`].
pub fn command_from(program: &Path, args: &[String], cwd: &Path, wrapped: Option<Wrap>) -> std::process::Command {
    let mut cmd = match wrapped {
        Some(w) => {
            let mut cmd = std::process::Command::new(&w.program);
            cmd.args(&w.args).envs(w.env.iter().map(|(k, v)| (k, v)));
            cmd
        }
        None => {
            let mut cmd = std::process::Command::new(program);
            cmd.args(args);
            cmd
        }
    };
    cmd.current_dir(cwd);
    cmd
}

/// `program args…` started in `cwd`: wrapped with its rules when `cwd` is in a sandbox with
/// walls, refused with the fix when it has none, else as is.
pub fn command(program: impl AsRef<Path>, args: &[String], cwd: &Path) -> Result<std::process::Command, String> {
    let program = program.as_ref();
    let wrapped = for_path(cwd)?.map(|w| w.wrap(&argv_of(program, args), &[], None, false));
    Ok(command_from(program, args, cwd, wrapped))
}

/// [`command`] for tokio.
pub fn tokio_command(program: impl AsRef<Path>, args: &[String], cwd: &Path) -> Result<tokio::process::Command, String> {
    command(program, args, cwd).map(tokio::process::Command::from)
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

        let wrapper = Wrapper { exe: EXE.into(), policy: policy() };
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
        assert_eq!(rules_for("chat-1").unwrap_err(), NO_RULES, "nothing connected: fail closed");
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

    #[test]
    fn with_walls_off_nothing_is_wrapped() {
        assert_eq!(wrapped_for(Path::new(EXE), &argv(&["git"]), "chat-1", &Level::Off, never), Ok(None));
        let cmd = command_from(Path::new("git"), &argv(&["status"]), Path::new("/sbx/work"), None);
        assert_eq!(cmd.get_program(), "git");
        assert_eq!(cmd.get_envs().count(), 0);
    }
}
