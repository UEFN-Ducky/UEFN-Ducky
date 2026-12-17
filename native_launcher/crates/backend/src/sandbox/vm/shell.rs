//! Sandbox terminals and `sandbox_run` inside the chat's box in Ducky's Linux VM (S6.5).
//!
//! In `Vm` mode a terminal whose folder is in a sandbox is `podman exec -it` into that chat's
//! box (`guest::box_name`), started in the box path of its folder with the box's own
//! environment, never Ducky's. Commands there are Linux: PowerShell is refused.

use std::path::{Component, Path};

use super::engine::EngineCmd;
use super::guest::{box_name, BoxReady, BOX_ROOT, FOLDERS};

/// The box's own `PATH`: Linux folders only, never the PC's.
pub const BOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Answered when PowerShell is asked for in a VM sandbox.
pub const USE_BASH: &str = "This sandbox is a Linux VM: use bash.";
/// Answered while the VM is still building the box image.
pub const SETTING_UP: &str = "Ducky's Linux VM is still setting up this sandbox's box; try again in a minute.";
/// Answered by `uv` setup in a VM sandbox.
pub const USE_PIP: &str = "Use pip in a VM sandbox.";
/// Answered for a terminal folder the box does not mount.
pub const NOT_MOUNTED: &str = "This folder is not inside the sandbox's box (only work, downloads, home, appdata, temp and logs are).";

/// `<sandbox>/<sub>/…` as the box sees it: `/sandbox/<sub>/…`, forward slashes. `None` for a
/// path outside the five work folders and `logs`, or one that climbs out with `..`. Names keep
/// their own case (Linux tells `Local` from `local`); the inside check ignores it on Windows.
pub fn box_path(sandbox: &Path, host: &Path) -> Option<String> {
    use crate::sandbox::paths::{fold_case, norm, resolved};
    let real = resolved(host);
    // How deep under the sandbox, compared the PC's way; then that many names in their own case.
    let depth = fold_case(&real).strip_prefix(norm(sandbox)).ok()?.components().count();
    let all: Vec<Component> = real.components().collect();
    let mut parts = Vec::new();
    for part in &all[all.len().checked_sub(depth)?..] {
        match part {
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    // The mount's own name, whatever case the PC path was typed in.
    let first = parts.first_mut()?;
    let (sub, _) = FOLDERS.iter().find(|(sub, _)| if cfg!(windows) { sub.eq_ignore_ascii_case(first.as_str()) } else { *sub == first.as_str() })?;
    *first = sub.to_string();
    Some(format!("{BOX_ROOT}/{}", parts.join("/")))
}

/// A value that names a place on the PC: a Windows path (`C:\…`, `c:/…`, any backslash) or
/// the PC user's own home folder. It means nothing in the box and tells it about the PC.
fn host_value(value: &str, pc_home: &str) -> bool {
    let bytes = value.as_bytes();
    let drive = (0..bytes.len().saturating_sub(2)).any(|i| {
        bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && matches!(bytes[i + 2], b'\\' | b'/')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) // `http://` is no drive
    });
    drive || value.contains('\\') || (pc_home.len() > 1 && value.contains(pc_home))
}

/// The box's environment: a Linux `PATH` and `TERM`, its home, temp and caches under
/// `/sandbox`, polling file watchers (file events don't cross the mount), then the caller's
/// extras. Never Ducky's own: the caller's `PATH` and any value naming a place on the PC stay out.
pub fn box_env(extra: &[(String, String)]) -> Vec<(String, String)> {
    let pc_home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default();
    box_env_with(extra, &pc_home)
}

fn box_env_with(extra: &[(String, String)], pc_home: &str) -> Vec<(String, String)> {
    let extra: Vec<(String, String)> =
        extra.iter().filter(|(key, value)| !key.eq_ignore_ascii_case("PATH") && !host_value(value, pc_home)).cloned().collect();
    let at = |rel: &str| format!("{BOX_ROOT}/{rel}");
    let mut env: Vec<(String, String)> = [
        ("PATH", BOX_PATH.to_string()),
        ("TERM", "xterm-256color".to_string()),
        ("HOME", at("home")),
        ("TMPDIR", at("temp")),
        ("XDG_CACHE_HOME", at("appdata/Local")),
        ("npm_config_cache", at("appdata/Local/npm-cache")),
        ("PIP_CACHE_DIR", at("appdata/Local/pip-cache")),
        ("CARGO_HOME", at("home/.cargo")),
        ("CHOKIDAR_USEPOLLING", "1".into()),
        ("WATCHPACK_POLLING", "true".into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .filter(|(k, _)| !extra.iter().any(|(name, _)| name == k))
    .collect();
    env.extend(extra);
    env
}

/// `<Ducky's podman> exec -it -w <dir> -e K=V… <box> bash -l`, through `podman` (its client path
/// and first arguments; never a bare `podman` from the PC's PATH).
pub fn exec_argv(podman: &EngineCmd, conv_id: &str, dir: &str, env: &[(String, String)]) -> Vec<String> {
    let mut argv = vec![podman.program.to_string_lossy().into_owned()];
    argv.extend(podman.first_args.iter().cloned());
    argv.extend(["exec", "-it", "-w", dir].iter().map(|s| s.to_string()));
    for (key, value) in env {
        argv.extend(["-e".to_string(), format!("{key}={value}")]);
    }
    argv.extend([box_name(conv_id), "bash".into(), "-l".into()]);
    argv
}

/// The shell a VM sandbox terminal runs: always `bash`; PowerShell is refused.
pub fn vm_shell(requested: &str) -> Result<&'static str, String> {
    if crate::terminals::shells::shell_label(requested) == "powershell" {
        Err(USE_BASH.into())
    } else {
        Ok("bash")
    }
}

/// A terminal for `conv_id`'s sandbox started in `workdir`: `ready` makes sure the box runs
/// (`guest::ensure_box` with the chat's spec), `podman` is Ducky's client for it. Answers the
/// argv to start and the client's own environment (its connection, never the box's), or the refusal.
pub fn terminal(
    conv_id: &str,
    sandbox: &Path,
    workdir: &Path,
    requested: &str,
    extra: &[(String, String)],
    ready: impl FnOnce() -> Result<BoxReady, String>,
    podman: impl FnOnce() -> Result<EngineCmd, String>,
) -> Result<(Vec<String>, Vec<(String, String)>), String> {
    vm_shell(requested)?;
    let dir = box_path(sandbox, workdir).ok_or_else(|| NOT_MOUNTED.to_string())?;
    match ready()? {
        BoxReady::SettingUp => Err(SETTING_UP.into()),
        BoxReady::Ready(_) => {
            let podman = podman()?;
            Ok((exec_argv(&podman, conv_id, &dir, &box_env(extra)), podman.env))
        }
    }
}

/// `sandbox_run`'s "start in work/" line for a reused VM shell: the box path, never the host's.
pub fn from_work_in_box(command: &str) -> String {
    format!("cd -- {} && {command}", crate::terminals::session::sh_quote(&format!("{BOX_ROOT}/work")))
}

/// The box's package manager (`"apt"`, `"dnf"`, `"apk"`) from the sandbox's chosen OS (OS6);
/// no choice or an unknown one is apt.
pub fn packages_kind(conv_id: &str) -> &'static str {
    super::image::box_os(&crate::sandbox::walls::level::chosen_os(conv_id)).map_or("apt", |os| os.packages)
}

/// What `sandbox_setup` installs in the box for a runtime with package manager `packages`
/// (`"apt"`, `"dnf"`, `"apk"`; anything else is apt), or what to say.
pub fn setup_packages(runtime: &str, packages: &str) -> Result<Vec<&'static str>, String> {
    match runtime.trim().to_ascii_lowercase().as_str() {
        "node" | "nodejs" => Ok(vec!["nodejs", "npm"]),
        "python" | "python3" => Ok(match packages {
            "dnf" => vec!["python3", "python3-pip"],
            "apk" => vec!["python3", "py3-pip"],
            _ => vec!["python3", "python3-venv", "python3-pip"],
        }),
        "git" => Ok(Vec::new()), // already in the box image
        "uv" => Err(USE_PIP.into()),
        other => Err(format!("Ducky can't set up '{other}' in a VM sandbox.")),
    }
}

/// Every package name [`setup_packages`] answers. Only these ever reach an install line, so no
/// caller text gets inside apt's `sh -c`.
const KNOWN_PACKAGES: [&str; 6] = ["nodejs", "npm", "python3", "python3-venv", "python3-pip", "py3-pip"];

/// `podman exec -u 0 <box> <install> <names>` with the box's package manager. apt refreshes its
/// lists first (the box images delete them): `sh -c "apt-get update && apt-get install -y
/// --no-install-recommends …"`. dnf (`dnf install -y`) refreshes itself; apk is `apk add
/// --no-cache`. `None` when nothing is needed, or when a name is not in [`KNOWN_PACKAGES`].
pub fn setup_argv(conv_id: &str, packages_kind: &str, names: &[&str]) -> Option<Vec<String>> {
    if names.is_empty() || !names.iter().all(|name| KNOWN_PACKAGES.contains(name)) {
        return None;
    }
    let mut argv: Vec<String> =
        ["podman", "exec", "-u", "0"].iter().map(|s| s.to_string()).chain([box_name(conv_id)]).collect();
    let words = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    match packages_kind {
        "dnf" => argv.extend(words(&["dnf", "install", "-y"]).into_iter().chain(words(names))),
        "apk" => argv.extend(words(&["apk", "add", "--no-cache"]).into_iter().chain(words(names))),
        _ => argv.extend(["sh".to_string(), "-c".into(), format!("apt-get update && apt-get install -y --no-install-recommends {}", names.join(" "))]),
    }
    Some(argv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sbx() -> PathBuf {
        if cfg!(windows) { PathBuf::from(r"C:\Users\p\AppData\Local\UEFN-Ducky\sandboxes\chat-1") } else { PathBuf::from("/home/p/.ducky/sandboxes/chat-1") }
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// Ducky's Windows client: its own path and connection.
    fn duckys_podman() -> Result<EngineCmd, String> {
        Ok(EngineCmd {
            program: PathBuf::from(r"C:\Users\p\AppData\Local\UEFN-Ducky\tools\sandbox\podman\podman.exe"),
            first_args: Vec::new(),
            env: pairs(&[("CONTAINER_CONNECTION", "uefn-ducky-1")]),
        })
    }

    fn no_podman() -> Result<EngineCmd, String> {
        panic!("no client before the box is ready")
    }

    #[test]
    fn a_vm_terminal_is_a_podman_exec_into_the_chats_box() {
        let (argv, client) = terminal("chat-1", &sbx(), &sbx().join("work").join("app"), "bash", &pairs(&[("FOO", "1")]), || Ok(BoxReady::Ready("ducky-chat-1".into())), duckys_podman).unwrap();
        assert_eq!(argv[0], duckys_podman().unwrap().program.to_string_lossy(), "Ducky's own podman, never a bare name");
        assert_eq!(argv[1..5], ["exec", "-it", "-w", "/sandbox/work/app"]);
        assert_eq!(argv[argv.len() - 3..], ["ducky-chat-1", "bash", "-l"]);
        assert!(argv.windows(2).any(|w| w == ["-e", "HOME=/sandbox/home"]));
        assert!(argv.windows(2).any(|w| w == ["-e", "FOO=1"]));
        assert_eq!(client, pairs(&[("CONTAINER_CONNECTION", "uefn-ducky-1")]), "the client's connection, on the client");
        assert!(!argv.iter().any(|a| a.starts_with("CONTAINER_CONNECTION")), "never inside the box");
        let waiting = terminal("chat-1", &sbx(), &sbx().join("work"), "bash", &[], || Ok(BoxReady::SettingUp), no_podman);
        assert_eq!(waiting.unwrap_err(), SETTING_UP);
        let broken = terminal("chat-1", &sbx(), &sbx().join("work"), "bash", &[], || Err("podman is not running".into()), no_podman);
        assert_eq!(broken.unwrap_err(), "podman is not running");
        let unset = terminal("chat-1", &sbx(), &sbx().join("work"), "bash", &[], || Ok(BoxReady::Ready("ducky-chat-1".into())), || Err("no VM".into()));
        assert_eq!(unset.unwrap_err(), "no VM");
    }

    #[test]
    fn macos_runs_the_boxs_podman_through_limactl() {
        let lima = || Ok(EngineCmd { program: PathBuf::from("/Apps/Ducky/limactl"), first_args: vec!["shell".into(), "ducky-1".into(), "podman".into()], env: pairs(&[("LIMA_HOME", "/x/lima")]) });
        let (argv, _) = terminal("chat-1", &sbx(), &sbx().join("work"), "bash", &[], || Ok(BoxReady::Ready("ducky-chat-1".into())), lima).unwrap();
        assert_eq!(argv[..5], ["/Apps/Ducky/limactl", "shell", "ducky-1", "podman", "exec"]);
    }

    #[test]
    fn the_pcs_path_and_folders_never_reach_the_box() {
        let pc = pairs(&[
            ("PATH", r"C:\Windows\system32;C:\Users\p\.cargo\bin"),
            ("Path", "/home/p/bin:/usr/bin"),
            ("USERPROFILE", r"C:\Users\p"),
            ("GIT_DIR", "c:/Users/p/repo/.git"),
            ("NOTES", "/home/p/notes"),
            ("API_URL", "http://relay:8080/x"),
            ("TOKEN_NAME", "x"),
        ]);
        let env = box_env_with(&pc, "/home/p");
        let get = |k: &str| env.iter().filter(|(n, _)| n == k).map(|(_, v)| v.as_str()).collect::<Vec<_>>();
        assert_eq!(get("PATH"), [BOX_PATH]);
        assert!(get("Path").is_empty());
        assert_eq!(get("TERM"), ["xterm-256color"]);
        for gone in ["USERPROFILE", "GIT_DIR", "NOTES"] {
            assert!(get(gone).is_empty(), "{gone} names a place on the PC");
        }
        assert_eq!(get("API_URL"), ["http://relay:8080/x"], "a URL is no drive");
        assert_eq!(get("TOKEN_NAME"), ["x"]);
        for (key, value) in &env {
            assert!(!value.contains('\\') && !value.contains("C:") && !value.contains("/home/p"), "{key}={value}");
        }
        let podman = duckys_podman().unwrap();
        let argv = exec_argv(&podman, "chat-1", "/sandbox/work", &env);
        assert!(argv[1..].iter().all(|a| !a.contains('\\')), "only the client's own path is a PC path: {argv:?}");
    }

    #[test]
    fn host_paths_map_into_the_box() {
        assert_eq!(box_path(&sbx(), &sbx().join("work")).as_deref(), Some("/sandbox/work"));
        assert_eq!(box_path(&sbx(), &sbx().join("work").join("repo").join("src")).as_deref(), Some("/sandbox/work/repo/src"));
        assert_eq!(box_path(&sbx(), &sbx().join("logs")).as_deref(), Some("/sandbox/logs"));
        assert_eq!(box_path(&sbx(), &sbx().join("appdata").join("Local")).as_deref(), Some("/sandbox/appdata/Local"));
        // `sh_quote` leaves a plain path as it is.
        assert_eq!(from_work_in_box("ls"), "cd -- /sandbox/work && ls");
        // Linux tells names apart by case and keeps spaces: both arrive as they are.
        assert_eq!(box_path(&sbx(), &sbx().join("work").join("My App").join("README.md")).as_deref(), Some("/sandbox/work/My App/README.md"));
        assert_eq!(box_path(&sbx(), &sbx().join("work").join("a").join("..").join("Src")).as_deref(), Some("/sandbox/work/Src"));
        if cfg!(windows) {
            // The PC compares without case (drive letter, folders); the mount keeps its own name.
            let typed = PathBuf::from(r"c:\USERS\p\appdata\local\uefn-ducky\Sandboxes\CHAT-1\Work\Repo");
            assert_eq!(box_path(&sbx(), &typed).as_deref(), Some("/sandbox/work/Repo"));
            assert_eq!(box_path(&sbx(), &sbx().join("work/repo/src")).as_deref(), Some("/sandbox/work/repo/src"));
        }
    }

    #[test]
    fn a_path_outside_the_work_folders_has_no_box_path() {
        assert_eq!(box_path(&sbx(), &sbx()), None, "the sandbox root is never mounted");
        assert_eq!(box_path(&sbx(), &sbx().join("manifest.json")), None);
        assert_eq!(box_path(&sbx(), &sbx().join("builds")), None);
        assert_eq!(box_path(&sbx(), &sbx().join("work").join("..").join("..").join("other")), None);
        assert_eq!(box_path(&sbx(), &std::env::temp_dir()), None);
        // Beside the sandbox, a name that starts with its name or with a mounted folder's.
        assert_eq!(box_path(&sbx(), &sbx().parent().unwrap().join("chat-12").join("work")), None);
        assert_eq!(box_path(&sbx(), &sbx().join("work2")), None);
        assert_eq!(box_path(&sbx(), &sbx().join("work").join("..").join("..").join("chat-2").join("work")), None);
        let refused = terminal("chat-1", &sbx(), &sbx(), "bash", &[], || panic!("no box for an unmounted folder"), no_podman);
        assert_eq!(refused.unwrap_err(), NOT_MOUNTED);
    }

    #[test]
    fn the_box_environment_never_has_duckys_own() {
        let env = box_env(&pairs(&[("TMPDIR", "/sandbox/work/tmp"), ("API_URL", "http://relay")]));
        let get = |k: &str| env.iter().filter(|(n, _)| n == k).map(|(_, v)| v.as_str()).collect::<Vec<_>>();
        assert_eq!(get("HOME"), ["/sandbox/home"]);
        assert_eq!(get("TMPDIR"), ["/sandbox/work/tmp"], "the caller's value wins, once");
        assert_eq!(get("CHOKIDAR_USEPOLLING"), ["1"]);
        assert_eq!(get("WATCHPACK_POLLING"), ["true"]);
        assert_eq!(get("API_URL"), ["http://relay"]);
        for (key, value) in &env {
            assert!(value.starts_with(BOX_ROOT) || !value.contains(['\\', ':']) || key == "API_URL" || key == "PATH", "{key}={value}");
        }
        for host in ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "UEFN_DUCKY_SHARED_MCP", "DUCKY_CONV_ID"] {
            assert!(get(host).is_empty(), "{host} is Ducky's own");
        }
        assert_eq!(get("PATH"), [BOX_PATH]);
        assert_eq!(env.len(), 11);
    }

    #[test]
    fn powershell_in_a_vm_sandbox_says_use_bash() {
        assert_eq!(vm_shell("powershell").unwrap_err(), USE_BASH);
        assert_eq!(vm_shell("bash"), Ok("bash"));
        let refused = terminal("chat-1", &sbx(), &sbx().join("work"), "powershell", &[], || panic!("refused before the box"), no_podman);
        assert_eq!(refused.unwrap_err(), USE_BASH);
    }

    #[test]
    fn setup_maps_runtimes_to_apt_packages() {
        assert_eq!(setup_packages("node", "apt").unwrap(), ["nodejs", "npm"]);
        assert_eq!(setup_packages("python", "apt").unwrap(), ["python3", "python3-venv", "python3-pip"]);
        assert!(setup_packages("git", "apt").unwrap().is_empty());
        assert_eq!(setup_packages("uv", "apt").unwrap_err(), USE_PIP);
        assert_eq!(setup_argv("chat-1", "apt", &["nodejs", "npm"]).unwrap(), ["podman", "exec", "-u", "0", "ducky-chat-1", "sh", "-c", "apt-get update && apt-get install -y --no-install-recommends nodejs npm"]);
        assert_eq!(setup_argv("chat-1", "apt", &["python3; rm -rf /"]), None, "only known package names reach sh -c");
        assert_eq!(setup_argv("chat-1", "apt", &[]), None);
    }

    #[test]
    fn fedora_installs_with_dnf() {
        let kind = super::super::image::box_os("fedora").unwrap().packages;
        assert_eq!(kind, "dnf");
        let names = setup_packages("python", kind).unwrap();
        assert_eq!(setup_argv("c1", kind, &names).unwrap(), ["podman", "exec", "-u", "0", "ducky-c1", "dnf", "install", "-y", "python3", "python3-pip"]);
        assert_eq!(setup_packages("node", kind).unwrap(), ["nodejs", "npm"]);
    }

    #[test]
    fn alpine_installs_with_apk() {
        let kind = super::super::image::box_os("alpine").unwrap().packages;
        assert_eq!(kind, "apk");
        let names = setup_packages("python", kind).unwrap();
        assert_eq!(setup_argv("c1", kind, &names).unwrap(), ["podman", "exec", "-u", "0", "ducky-c1", "apk", "add", "--no-cache", "python3", "py3-pip"]);
        assert_eq!(setup_packages("node", kind).unwrap(), ["nodejs", "npm"]);
    }

    #[test]
    fn debian_and_ubuntu_install_with_apt() {
        for id in ["debian", "ubuntu", ""] {
            let kind = super::super::image::box_os(id).unwrap().packages;
            assert_eq!(kind, "apt", "{id}");
            let names = setup_packages("python", kind).unwrap();
            let argv = setup_argv("c1", kind, &names).unwrap();
            assert_eq!(argv[5..7], ["sh", "-c"], "{id}");
            assert_eq!(argv[7], "apt-get update && apt-get install -y --no-install-recommends python3 python3-venv python3-pip", "{id}: refresh the lists before install");
        }
        assert_eq!(setup_argv("c1", "zypper", &["npm"]).unwrap()[7], "apt-get update && apt-get install -y --no-install-recommends npm", "unknown is apt");
        assert_eq!(packages_kind("chat-with-no-choice-saved"), "apt");
    }
}
