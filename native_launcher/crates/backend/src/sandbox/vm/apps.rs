//! Sandbox apps in Ducky's Linux VM (S6.6): what `podman` is asked to start an app in the
//! sandbox's box in its own session, stop its whole group, read the box's listening ports and
//! find a program on the box's PATH. `programs` runs these; the local `podman` client's
//! output feeds its log as a native program's does.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// A sandbox that lives in Ducky's Linux VM: the podman client that reaches it, the variables
/// that client needs (its private profile), the container (`ducky-<ownerKey>`) and where the
/// sandbox folder sits inside the box.
// ponytail: the same shape as vm::mcp_session::VmBox; one type once both modules are built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmBox {
    pub podman: PathBuf,
    /// Arguments before Podman's own: `shell <machine> podman` when `podman` is macOS's limactl.
    pub podman_args: Vec<String>,
    pub podman_env: Vec<(String, String)>,
    pub container: String,
    pub host_root: PathBuf,
    pub box_root: String,
}

/// The VM box for a program's folder, `None` when it runs natively.
pub type VmFor = fn(cwd: &Path) -> Option<VmBox>;

static VM: OnceLock<VmFor> = OnceLock::new();

/// The VM engine owner connects its lookup here once at startup.
pub fn connect_vm(vm: VmFor) {
    let _ = VM.set(vm);
}

// ponytail: until the VM engine is connected, every sandbox app runs natively.
fn no_vm(_: &Path) -> Option<VmBox> {
    None
}

pub fn vm_for() -> VmFor {
    VM.get().copied().unwrap_or(no_vm)
}

/// A VM PC whose chat box isn't there (still starting, or its start failed): nothing runs
/// outside the box, and the agent learns what to do.
pub const BOX_NOT_READY: &str = "This sandbox's Linux box isn't ready yet: it is still starting, or its start failed. Try again in a moment; sandbox_status shows the box's state.";

pub const LINUX_HINT: &str = "This sandbox is a Linux VM: start the app with a Linux program (node, python3, …).";

/// `host` inside the box: the same place under `box_root`, `/`-separated. Inside is decided
/// the PC's way (one case on Windows, links, junctions and short names resolved on both
/// sides); the names go on in their own case (Linux tells `Local` from `local`).
pub fn box_path(vm: &VmBox, host: &Path) -> Option<String> {
    use crate::sandbox::paths::{fold_case, norm, resolved};
    use std::path::Component;
    if !host.has_root() {
        return None;
    }
    let real = resolved(host);
    let depth = fold_case(&real).strip_prefix(norm(&vm.host_root)).ok()?.components().count();
    let all: Vec<Component> = real.components().collect();
    let parts = all[all.len().checked_sub(depth)?..]
        .iter()
        .map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some(std::iter::once(vm.box_root.trim_end_matches('/').to_string()).chain(parts).collect::<Vec<_>>().join("/"))
}

/// The PC path a box path (`/sandbox/…`) names: `box_path` backwards. Only plain names under
/// `box_root`: `..`, `.` or a path elsewhere answers `None` (the caller's inside check refuses it).
pub fn pc_path(vm: &VmBox, boxed: &str) -> Option<PathBuf> {
    let root = vm.box_root.trim_end_matches('/');
    let rest = boxed.strip_prefix(root)?;
    if !rest.is_empty() && !rest.starts_with('/') {
        return None;
    }
    rest.split('/').filter(|part| !part.is_empty()).try_fold(vm.host_root.clone(), |pc, part| (part != "." && part != ".." && !part.contains(['\\', ':'])).then(|| pc.join(part)))
}

/// The box's name for `program`: a sandbox path mapped into the box, any other path's bare
/// name (`python.exe` → `python`) for the box's PATH to find. Windows-only programs refuse.
pub fn box_program(vm: &VmBox, program: &str) -> Result<String, String> {
    let path = Path::new(program);
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    if ["cmd", "bat", "com", "ps1"].contains(&ext.as_str()) {
        return Err(LINUX_HINT.into());
    }
    if let Some(inside) = box_path(vm, path) {
        return Ok(inside);
    }
    // A PC path's last part on any host (`\` is no separator on a Mac or Linux PC).
    let base = program.rsplit(['\\', '/']).next().unwrap_or_default();
    let name = if ext == "exe" { &base[..base.len().saturating_sub(4)] } else { base };
    Some(name.to_string()).filter(|n| !n.is_empty()).ok_or_else(|| LINUX_HINT.into())
}

/// Whether `value` names a PC path (a `PATH`-like list counts when any entry does).
fn host_path(value: &str) -> bool {
    let drive = |part: &str| part.len() > 2 && part.as_bytes()[1] == b':' && matches!(part.as_bytes()[2], b'\\' | b'/');
    value.split(';').any(drive) || value.split([';', ':']).any(|part| (part.starts_with('/') && !part.starts_with("//")) || part.starts_with("\\\\"))
}

/// The run env as the box sees it: sandbox paths mapped into the box, other PC paths dropped
/// (the box keeps its own PATH, HOME, …), everything else as given.
pub fn box_env(vm: &VmBox, env: &[(String, String)]) -> Vec<(String, String)> {
    env.iter()
        .filter_map(|(name, value)| match box_path(vm, Path::new(value)) {
            Some(inside) => Some((name.clone(), inside)),
            _ if host_path(value) => None,
            _ => Some((name.clone(), value.clone())),
        })
        .collect()
}

/// Makes the app its own process group's leader (re-exec under setsid when it isn't), writes
/// that group's id to the pid file ($1), then becomes the app.
pub const SESSION: &str = r#"[ "$(cut -d' ' -f5 /proc/$$/stat)" = "$$" ] || exec setsid sh -c "$0" "$0" "$@"; echo $$ > "$1"; shift; exec "$@""#;
/// Ends the group the pid file ($0) names (never group 0 or 1): TERM, 2 s, KILL; drops the file.
pub const STOP: &str = r#"g=$(cat "$0" 2>/dev/null); if [ "${g:-0}" -gt 1 ]; then kill -TERM -- "-$g" 2>/dev/null; sleep 2; kill -KILL -- "-$g" 2>/dev/null; fi; rm -f "$0""#;

/// The pid file in the box's own `/tmp` for the app logging as `tag`.
pub fn pid_file(tag: &str) -> String {
    format!("/tmp/ducky-{tag}.pid")
}

/// `podman` args that start `argv` (already box names) in `cwd`'s box folder.
pub fn start_args(vm: &VmBox, argv: &[String], cwd: &Path, env: &[(String, String)], pidfile: &str) -> Result<Vec<String>, String> {
    let dir = box_path(vm, cwd).ok_or("The app's folder is outside the VM sandbox's folder.")?;
    let mut args = vec!["exec".to_string(), "-w".into(), dir];
    for (name, value) in env {
        args.extend(["-e".to_string(), format!("{name}={value}")]);
    }
    args.extend([vm.container.clone(), "sh".into(), "-c".into(), SESSION.into(), SESSION.into(), pidfile.into()]);
    args.extend(argv.iter().cloned());
    Ok(args)
}

/// `podman` args that end the app's whole group inside the box.
pub fn stop_args(vm: &VmBox, pidfile: &str) -> Vec<String> {
    ["exec", vm.container.as_str(), "sh", "-c", STOP, pidfile].map(str::to_string).to_vec()
}

/// `podman` args that print the box's TCP tables.
pub fn ports_args(vm: &VmBox) -> Vec<String> {
    ["exec", vm.container.as_str(), "cat", "/proc/net/tcp", "/proc/net/tcp6"].map(str::to_string).to_vec()
}

/// `podman` args that print where the box's PATH finds `name`.
pub fn which_args(vm: &VmBox, name: &str) -> Vec<String> {
    ["exec", vm.container.as_str(), "sh", "-c", r#"command -v "$0""#, name].map(str::to_string).to_vec()
}

/// The local `podman` client for `vm`, with its private profile and no window.
pub fn podman(vm: &VmBox, args: &[String]) -> Command {
    let mut command = Command::new(&vm.podman);
    command.args(&vm.podman_args).args(args).env_clear().envs(vm.podman_env.iter().map(|(k, v)| (k, v)));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

/// Run `podman args` for at most `timeout`; its standard output (`None`: it could not start
/// or ran out of time). Blocking: call from `spawn_blocking`.
pub fn run(vm: &VmBox, args: &[String], timeout: Duration) -> Option<String> {
    let mut child = podman(vm, args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut out, &mut text);
        text
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return reader.join().ok(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Where the box's PATH finds `name` (a path is mapped as is). Blocking.
pub fn which(vm: &VmBox, name: &str) -> Result<String, String> {
    let program = box_program(vm, name)?;
    if program.starts_with('/') {
        return Ok(program);
    }
    run(vm, &which_args(vm, &program), Duration::from_secs(20))
        .map(|out| out.trim().to_string())
        .filter(|found| found.starts_with('/'))
        .ok_or_else(|| format!("{program} isn't on the VM sandbox's PATH."))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn vm() -> VmBox {
        VmBox {
            podman: PathBuf::from("/opt/ducky/podman"),
            podman_args: Vec::new(),
            podman_env: vec![("XDG_DATA_HOME".into(), "/opt/ducky/vm".into())],
            container: "ducky-chat-1".into(),
            host_root: PathBuf::from("/data/sandboxes/chat-1"),
            box_root: "/sandbox".into(),
        }
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn a_vm_app_starts_in_its_own_session_with_a_pid_file() {
        let vm = vm();
        let env = box_env(&vm, &[("PORT".into(), "8000".into()), ("HOME".into(), "/data/sandboxes/chat-1/home".into()), ("PATH".into(), "/usr/bin:/data/tools".into()), ("URL".into(), "http://x".into())]);
        assert_eq!(env, vec![("PORT".to_string(), "8000".to_string()), ("HOME".into(), "/sandbox/home".into()), ("URL".into(), "http://x".into())], "sandbox paths mapped, PC paths dropped");
        let pid = pid_file("1797.log");
        assert_eq!(pid, "/tmp/ducky-1797.log.pid");
        let args = start_args(&vm, &words(&["python3", "-m", "http.server", "8000"]), Path::new("/data/sandboxes/chat-1/work/app"), &env, &pid).unwrap();
        assert_eq!(args[..3], words(&["exec", "-w", "/sandbox/work/app"]));
        assert!(args.windows(2).any(|w| w == words(&["-e", "PORT=8000"])));
        let at = args.iter().position(|a| a == "ducky-chat-1").unwrap();
        assert_eq!(args[at + 1..at + 3], words(&["sh", "-c"]));
        assert!(args[at + 3].contains("setsid") && args[at + 3].contains(r#"echo $$ > "$1""#), "its own session, its group id in the pid file");
        assert_eq!(args[at + 5], pid);
        assert_eq!(args[at + 6..], words(&["python3", "-m", "http.server", "8000"]));
        assert!(start_args(&vm, &words(&["x"]), Path::new("/elsewhere"), &[], &pid).is_err(), "never outside the sandbox folder");
    }

    #[test]
    fn a_box_path_is_inside_however_the_pc_spells_it() {
        // temp_dir is `C:\Users\RUNNER~1\…` on the Windows CI runner: a short name on one side.
        let root = std::env::temp_dir().join(format!("ducky-box-path-{}", std::process::id())).join("Chat-1");
        std::fs::create_dir_all(root.join("Work")).unwrap();
        std::fs::write(root.join("Work").join("Compose.yaml"), "x").unwrap();
        let vm = VmBox { host_root: root.clone(), ..vm() };
        let want = Some("/sandbox/Work/Compose.yaml".to_string());
        // Long names (canonical, `\\?\` on Windows) against the root as spelled.
        assert_eq!(box_path(&vm, &std::fs::canonicalize(root.join("Work").join("Compose.yaml")).unwrap()), want);
        if cfg!(windows) {
            // One case, as `paths::norm` hands it on: the names as on disk.
            let lower = PathBuf::from(root.to_string_lossy().to_lowercase()).join("work").join("compose.yaml");
            assert_eq!(box_path(&vm, &lower), want);
            // A junction to the sandbox.
            let link = root.parent().unwrap().join("Linked");
            let made = Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&root).output().unwrap();
            assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
            assert_eq!(box_path(&vm, &link.join("Work").join("Compose.yaml")), want);
        }
        // Outside stays outside: a climb out, a neighbour that starts the same, a relative name.
        assert_eq!(box_path(&vm, &root.join("Work").join("..").join("..").join("other.yaml")), None);
        assert_eq!(box_path(&vm, &root.parent().unwrap().join("Chat-10").join("x")), None);
        assert_eq!(box_path(&vm, Path::new("Work/Compose.yaml")), None);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn a_box_path_names_its_pc_path_and_nothing_outside() {
        let vm = vm();
        let pc = |rest: &[&str]| Some(rest.iter().fold(vm.host_root.clone(), |p, r| p.join(r)));
        assert_eq!(pc_path(&vm, "/sandbox/work/fx-main/api"), pc(&["work", "fx-main", "api"]));
        assert_eq!(pc_path(&vm, "/sandbox"), pc(&[]));
        assert_eq!(pc_path(&vm, "/sandbox/"), pc(&[]));
        for outside in ["/sandbox/../chat-2/work", "/sandbox/work/../../etc", "/sandbox/./work", "/sandboxes/chat-2", "/etc/passwd", r"/sandbox/work/..\..\chat-2", "/sandbox/C:/x", "work/x"] {
            assert_eq!(pc_path(&vm, outside), None, "{outside}");
        }
    }

    #[test]
    fn stopping_a_vm_app_kills_its_group_inside_the_box() {
        let args = stop_args(&vm(), "/tmp/ducky-1.pid");
        assert_eq!(args, words(&["exec", "ducky-chat-1", "sh", "-c", STOP, "/tmp/ducky-1.pid"]));
        assert!(STOP.contains(r#"kill -TERM -- "-$g""#) && STOP.contains(r#"kill -KILL -- "-$g""#) && STOP.contains("sleep 2"));
        assert!(STOP.contains(r#""${g:-0}" -gt 1"#), "never group 0 or 1");
    }

    #[test]
    fn a_vm_program_is_looked_up_inside_the_box() {
        let vm = vm();
        assert_eq!(which_args(&vm, "python3"), words(&["exec", "ducky-chat-1", "sh", "-c", r#"command -v "$0""#, "python3"]));
        assert_eq!(box_program(&vm, "/data/sandboxes/chat-1/work/run.sh"), Ok("/sandbox/work/run.sh".into()));
        assert_eq!(box_program(&vm, r"C:\Python\python.exe"), Ok("python".into()));
        assert_eq!(box_program(&vm, "node"), Ok("node".into()));
        assert_eq!(box_program(&vm, "build.bat"), Err(LINUX_HINT.into()));
        assert_eq!(which(&vm, "/data/sandboxes/chat-1/work/run.sh"), Ok("/sandbox/work/run.sh".into()), "a sandbox path needs no lookup");
        assert_eq!(ports_args(&vm), words(&["exec", "ducky-chat-1", "cat", "/proc/net/tcp", "/proc/net/tcp6"]));
    }
}
