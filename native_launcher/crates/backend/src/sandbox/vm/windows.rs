//! Ducky's Podman machine on Windows (S6.2): one rootless WSL machine kept apart from the
//! person's own Podman (private profile and data folders, S1.3 step 2), created once with
//! its limits, mounting only the sandboxes folder when that works (S1.3 step 6).
//! The WSL distro shows as `podman-uefn-ducky` in `wsl -l`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};

use super::super::{paths, runtimes, wsl};

/// Global names (the pipe and the WSL distro are `podman-<name>`), so one Ducky-only name.
pub const MACHINE: &str = "uefn-ducky";
pub const CPUS: u32 = 2;
pub const MEMORY_MB: u32 = 2048;
pub const DISK_GB: u32 = 20;
/// Marker files in [`data_dir`]: the machine exists / the one-folder step has run.
const READY: &str = "machine-ready";
const MOUNTS: &str = "mounts";

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The machine's private home, data and temp; outside the sandboxes folder it mounts.
pub fn data_dir() -> PathBuf {
    crate::app_data_dir().join("vm").join("podman")
}

/// `machine init` arguments: rootless (never `--rootful`), with the machine's own limits.
pub fn init_args(name: &str) -> Vec<String> {
    let mut args: Vec<String> = ["machine", "init", name, "--now"].map(String::from).into();
    for (flag, value) in [("--cpus", CPUS), ("--memory", MEMORY_MB), ("--disk-size", DISK_GB)] {
        args.push(flag.into());
        args.push(value.to_string());
    }
    args
}

/// Podman's environment: `XDG_CONFIG_HOME` is ignored on Windows, so the whole profile moves;
/// `ssh-keygen` (OpenSSH) and `wsl.exe` (System32) must be on PATH for `machine init`.
pub fn machine_env(data: &Path, podman_bin: &Path) -> Vec<(String, String)> {
    let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into()).join("System32");
    let path = std::env::join_paths([podman_bin.to_path_buf(), system.join("OpenSSH"), system.clone()].into_iter().chain(std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default()))
        .map(|joined| joined.to_string_lossy().into_owned())
        .unwrap_or_default();
    let at = |sub: &str| data.join(sub).to_string_lossy().into_owned();
    vec![
        ("USERPROFILE".into(), at("home")),
        ("HOME".into(), at("home")),
        ("XDG_DATA_HOME".into(), at("data")),
        ("TEMP".into(), at("temp")),
        ("TMP".into(), at("temp")),
        ("PATH".into(), path),
    ]
}

/// Has Ducky's machine been created on this PC? Cheap: a marker, no process.
#[allow(clippy::disallowed_methods)] // a stat, called from spawn_blocking or tests
pub fn machine_exists() -> bool {
    data_dir().join(READY).is_file()
}

struct Podman {
    exe: PathBuf,
    env: Vec<(String, String)>,
}

impl Podman {
    /// Runs podman; Ok(stdout) on success, else Err(the tail of what it said).
    async fn run(&self, args: &[String], seconds: u64) -> Result<String, String> {
        let mut command = tokio::process::Command::new(&self.exe);
        command.args(args).envs(self.env.iter().cloned()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let shown = args.iter().take(2).cloned().collect::<Vec<_>>().join(" ");
        match tokio::time::timeout(Duration::from_secs(seconds), command.output()).await {
            Ok(Ok(out)) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
            Ok(Ok(out)) => {
                let said = format!("{}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
                let said = said.trim();
                Err(format!("podman {shown}: {}", said.chars().skip(said.chars().count().saturating_sub(600)).collect::<String>()))
            }
            Ok(Err(error)) => Err(format!("podman {shown}: {error}")),
            Err(_) => Err(format!("podman {shown} took longer than {seconds} s")),
        }
    }

    async fn root_sh(&self, script: &str) -> Result<String, String> {
        let args = ["machine", "ssh", MACHINE, "sudo", "sh", "-c", script].map(String::from);
        self.run(&args, 120).await
    }

    async fn restart(&self) -> Result<(), String> {
        self.run(&["machine".into(), "stop".into(), MACHINE.into()], 180).await?;
        self.start().await
    }

    async fn start(&self) -> Result<(), String> {
        match self.run(&["machine".into(), "start".into(), MACHINE.into()], 600).await {
            Err(error) if !error.contains("already running") => Err(error),
            _ => Ok(()),
        }
    }
}

/// Turn the automount of every drive off and mount only `root`; if the check after the
/// restart fails, put automount back. Returns "one-folder" or "automount".
async fn mount_one_folder(podman: &Podman, root: &Path) -> String {
    let (Some(script), Some(check)) = (wsl::one_folder_script(root), wsl::check_script(root)) else {
        return "automount".into();
    };
    if podman.root_sh(&script).await.is_ok() && podman.restart().await.is_ok() {
        let shell = ["machine", "ssh", MACHINE, "sh", "-c", check.as_str()].map(String::from);
        if podman.run(&shell, 60).await.is_ok_and(|said| said.contains("ducky-one-folder")) {
            return "one-folder".into();
        }
    }
    let _ = podman.root_sh(wsl::RESTORE_SCRIPT).await;
    let _ = podman.restart().await;
    "automount".into()
}

/// S6.2: Podman's zip, then Ducky's machine (created once, started when stopped). Answers
/// like `runtimes::setup`; without WSL 2 it answers S8.5's reason and tries nothing.
pub async fn ensure_ready() -> Value {
    let _held = LOCK.lock().await;
    if let Err(reason) = wsl::gate(wsl::wsl2_ready().await) {
        return json!({"ok": false, "runtime": "podman", "error": reason, "fix": "wsl --install"});
    }
    let zip = runtimes::setup_pinned("podman").await;
    if zip["ok"] != true {
        return zip;
    }
    let bin = Path::new(zip["path"].as_str().unwrap_or_default()).join("usr").join("bin");
    let data = data_dir();
    for sub in ["home", "data", "temp"] {
        let _ = tokio::fs::create_dir_all(data.join(sub)).await;
    }
    let podman = Podman { exe: bin.join("podman.exe"), env: machine_env(&data, &bin) };
    let made = podman.run(&["machine".into(), "inspect".into(), MACHINE.into()], 60).await.is_ok();
    let up = if made { podman.start().await } else { podman.run(&init_args(MACHINE), 900).await.map(|_| ()) };
    if let Err(error) = up {
        return json!({"ok": false, "runtime": "podman", "error": format!("Setting up Ducky's Podman machine failed: {error}")});
    }
    let mounts = match tokio::fs::read_to_string(data.join(MOUNTS)).await {
        Ok(done) => done.trim().to_string(),
        Err(_) => {
            let chosen = mount_one_folder(&podman, &paths::root()).await;
            let _ = tokio::fs::write(data.join(MOUNTS), &chosen).await;
            chosen
        }
    };
    let _ = tokio::fs::write(data.join(READY), MACHINE).await;
    json!({"ok": true, "runtime": "podman", "path": podman.exe.to_string_lossy(), "version": wsl::PODMAN_VERSION, "machine": MACHINE, "mounts": mounts, "already": made})
}

/// S6.2's name for the same step: the zip, then the machine.
pub async fn setup_windows() -> Value {
    ensure_ready().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_init_is_rootless_with_its_limits() {
        let args = init_args(MACHINE);
        assert_eq!(args, ["machine", "init", "uefn-ducky", "--now", "--cpus", "2", "--memory", "2048", "--disk-size", "20"]);
        assert!(!args.iter().any(|arg| arg.contains("rootful") || arg.contains("privileged") || arg.starts_with("-v") || arg == "--volume"));
    }

    #[test]
    fn the_machine_lives_in_a_private_profile_outside_the_sandboxes() {
        let data = data_dir();
        assert!(!paths::is_inside(&data, &paths::root()));
        let env = machine_env(&data, Path::new(r"C:\tools\podman\usr\bin"));
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("USERPROFILE"), data.join("home").to_string_lossy());
        assert_eq!(get("XDG_DATA_HOME"), data.join("data").to_string_lossy());
        assert!(get("PATH").contains("OpenSSH") && get("PATH").starts_with(r"C:\tools\podman\usr\bin"));
    }

    #[tokio::test]
    async fn without_wsl_the_answer_is_the_wsl_reason() {
        if wsl::wsl2_ready().await {
            return; // this PC has WSL 2; the gate itself is covered in wsl::tests
        }
        let answer = ensure_ready().await;
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["error"], wsl::NEEDS_WSL);
        assert_eq!(answer["fix"], "wsl --install");
    }
}
