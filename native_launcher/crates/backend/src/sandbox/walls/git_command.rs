//! Ducky's own git (and the compilers `code.rs` starts) in a folder the caller names (S3.8,
//! S6.10). Outside every sandbox it starts as is. In a sandbox folder the walled code owns
//! `.git/config` and the hooks, so git runs inside the walls: natively through
//! [`wrapper::command`], and when the walls are Ducky's Linux VM as `podman exec` in that
//! chat's box. It never falls back to the PC's git for a VM sandbox.

use std::path::Path;
use std::sync::OnceLock;

use super::level::{level, Level};
use super::wrapper;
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

/// [`skips_git`] for this machine. Measures the machine on its first sandbox call: blocking.
pub fn skips_git_at(path: &Path) -> bool {
    let owner = crate::sandbox::paths::owner_of(path);
    !owner.is_empty() && skips_git(&owner, level())
}

/// `program args…` for `cwd`: as is outside every sandbox, walled natively, a `podman exec` in
/// the chat's box in VM mode, or refused with the fix. `host_paths`: see [`vm_argv`]. Blocks on
/// a sandbox path's first call: async callers use `spawn_blocking`.
pub fn command(program: impl AsRef<Path>, args: &[String], cwd: &Path, host_paths: &[usize]) -> Result<std::process::Command, String> {
    let owner = crate::sandbox::paths::owner_of(cwd);
    if owner.is_empty() || *level() != Level::Vm {
        return wrapper::command(program, args, cwd);
    }
    let sandbox = crate::sandbox::paths::sandbox_dir(&owner, false)?;
    let program = program.as_ref().to_string_lossy().into_owned();
    let argv = box_argv(&owner, &sandbox, cwd, &program, args, host_paths, VM_BOX.get())?;
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    Ok(cmd)
}

/// [`command`] for tokio.
pub fn tokio_command(program: impl AsRef<Path>, args: &[String], cwd: &Path, host_paths: &[usize]) -> Result<tokio::process::Command, String> {
    command(program, args, cwd, host_paths).map(tokio::process::Command::from)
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

    #[test]
    fn search_in_a_vm_sandbox_never_starts_git() {
        assert!(skips_git("b2e65e88", &Level::Vm));
        assert!(!skips_git("", &Level::Vm), "a project folder keeps git");
        assert!(!skips_git("b2e65e88", &Level::Native("bubblewrap")), "native walls run git walled");
        assert!(!skips_git_at(&std::env::temp_dir()));
    }
}
