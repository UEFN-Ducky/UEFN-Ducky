//! The real host: kind, Podman and kubectl as programs on this PC.

use super::*;

// ---- the real machines ----

/// The person's own helm settings among `names`. `HELM_KUBEAPISERVER`, `HELM_KUBETOKEN` and the like
/// count for more than the kubeconfig a command names: with them Ducky's helm would work on the
/// person's other cluster.
pub(super) fn persons_helm(names: impl Iterator<Item = std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    names.filter(|name| name.to_string_lossy().to_ascii_uppercase().starts_with("HELM_")).collect()
}

/// Why a program failed: what it said, its error lines first and any Go stack trace left out
/// ([`super::super::said::telling`]), or its exit code when nothing it said is a reason.
pub(super) fn why_failed(said: &str, status: std::process::ExitStatus) -> String {
    super::super::said::or_exit_code(super::super::said::telling(said, 600), "it", status.code())
}

/// Runs a program with its environment and none of [`persons_helm`]; Ok(stdout), else
/// Err([`why_failed`]).
pub(super) async fn run(exe: &Path, args: &[String], env: &[(String, String)], seconds: u64) -> Result<String, String> {
    let mut command = tokio::process::Command::new(exe);
    for name in persons_helm(std::env::vars_os().map(|(name, _)| name)) {
        command.env_remove(name);
    }
    command.args(args).envs(env.iter().cloned()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let program = exe.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    let shown = format!("{program} {}", args.iter().take(2).cloned().collect::<Vec<_>>().join(" "));
    match tokio::time::timeout(Duration::from_secs(seconds), command.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Ok(Ok(out)) => {
            let said = format!("{}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
            Err(format!("{shown}: {}", why_failed(&said, out.status)))
        }
        Ok(Err(error)) => Err(format!("{shown}: {error}")),
        Err(_) => Err(format!("{shown} took longer than {seconds} s")),
    }
}

/// What the cluster VM's starts said, in Lima's home (Lima skips names with a `_` first). Its
/// first start once took 22 minutes, and no word of it was kept anywhere.
pub(super) const VM_LOG: &str = "_ducky-k8s-start.log";

/// The last thing a start of the cluster VM said, for who waits for it; None without a Lima VM.
pub fn vm_step() -> Option<String> {
    read_step(&super::super::macos::lima_home().join(VM_LOG), 0)
}

#[allow(clippy::disallowed_methods)] // one small file, on a waiting thread
pub(super) fn read_step(log: &Path, from: usize) -> Option<String> {
    last_step(&said_since(log, from))
}

#[allow(clippy::disallowed_methods)] // one small file, once per start
pub(super) fn said_since(log: &Path, from: usize) -> String {
    let bytes = std::fs::read(log).unwrap_or_default();
    String::from_utf8_lossy(bytes.get(from..).unwrap_or_default()).into_owned()
}

/// The last line of limactl's log in plain words: the `msg` of `time="…" level=info msg="…"`.
pub(super) fn last_step(log: &str) -> Option<String> {
    let line = log.split(['\n', '\r']).map(str::trim).rfind(|line| !line.is_empty())?;
    let words = match line.split_once("msg=") {
        Some((_, msg)) if msg.starts_with('"') => msg[1..].split("\" ").next().unwrap_or_default().trim_end_matches('"').replace("\\\"", "\""),
        Some((_, msg)) => msg.to_string(),
        None => line.to_string(),
    };
    Some(words.chars().take(200).collect())
}

/// [`run`] for a start that takes minutes: every word goes to `log` as it is said, and its
/// errors are read back from there. A log that can't be opened never stops a start.
pub(super) async fn run_logged(exe: &Path, args: &[String], env: &[(String, String)], seconds: u64, log: &Path) -> Result<(), String> {
    #[allow(clippy::disallowed_methods)] // one small file, once per start
    let open = || -> std::io::Result<(std::fs::File, std::fs::File, usize)> {
        if let Some(dir) = log.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let out = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
        let from = out.metadata()?.len() as usize;
        Ok((out.try_clone()?, out, from))
    };
    let Ok((out, err, from)) = open() else { return run(exe, args, env, seconds).await.map(drop) };
    let mut command = tokio::process::Command::new(exe);
    command.args(args).envs(env.iter().cloned()).stdin(Stdio::null()).stdout(Stdio::from(out)).stderr(Stdio::from(err)).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let program = exe.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    let shown = format!("{program} {}", args.iter().take(2).cloned().collect::<Vec<_>>().join(" "));
    match tokio::time::timeout(Duration::from_secs(seconds), command.status()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("{shown}: {}", why_failed(&said_since(log, from), status))),
        Ok(Err(error)) => Err(format!("{shown}: {error}")),
        Err(_) => {
            let last = read_step(log, from).map(|step| format!("; its last words: {step}")).unwrap_or_default();
            Err(format!("{shown} took longer than {seconds} s{last}"))
        }
    }
}

pub(super) fn system32() -> PathBuf {
    std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into()).join("System32")
}

/// The cluster machine's private profile, apart from Ducky's own Podman machine.
pub fn data_dir() -> PathBuf {
    crate::app_data_dir().join("vm").join("k8s")
}

/// The cluster machine's name kept in `data`; None before the first cluster.
#[allow(clippy::disallowed_methods)] // a small file, called from spawn_blocking or tests
pub(super) fn kept_name(data: &Path) -> Option<String> {
    let kept = std::fs::read_to_string(data.join("machine-name")).ok()?;
    let name = kept.trim();
    let valid = name.starts_with("uefn-ducky-") && name.ends_with("-k8s") && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    valid.then(|| name.to_string())
}

/// This install's cluster machine name `uefn-ducky-<id>-k8s`, made once and kept in `data`
/// (WSL distro names are global, so two installs must not share one).
#[allow(clippy::disallowed_methods)] // a small file, called from spawn_blocking or tests
pub fn machine_name(data: &Path) -> String {
    let file = data.join("machine-name");
    if let Some(kept) = kept_name(data) {
        return kept;
    }
    let id: String = crate::api::uuid4().chars().filter(char::is_ascii_hexdigit).take(8).collect::<String>().to_ascii_lowercase();
    let name = format!("uefn-ducky-{id}-k8s");
    let _ = std::fs::create_dir_all(data);
    let _ = std::fs::write(&file, &name);
    name
}

/// The private profile folders made under [`data_dir`] before Podman runs.
pub const PROFILE_DIRS: [&str; 4] = ["home", "data", "temp", "appdata"];

/// The variable that picks Podman's connection (S1.13).
pub const CONNECTION: &str = "CONTAINER_CONNECTION";

/// `env` for a container command (anything but `podman machine …`, `kind` through the Podman
/// provider included): it names the cluster machine, so it never acts on the person's default
/// connection or Ducky's other machine.
pub fn container_env(env: &[(String, String)], machine: &str) -> Vec<(String, String)> {
    let mut out: Vec<_> = env.iter().filter(|(key, _)| key != CONNECTION).cloned().collect();
    out.push((CONNECTION.into(), machine.into()));
    out
}

/// Podman's private environment for the cluster machine (as S1.3's recipe). APPDATA moves
/// too: Podman keeps `containers\podman-connections.json` there on Windows (S1.13).
pub fn podman_env(data: &Path, podman_bin: &Path) -> Vec<(String, String)> {
    let system = system32();
    let inherited = std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect::<Vec<_>>()).unwrap_or_default();
    let path = std::env::join_paths([podman_bin.to_path_buf(), system.join("OpenSSH"), system].into_iter().chain(inherited))
        .map(|joined| joined.to_string_lossy().into_owned())
        .unwrap_or_default();
    let at = |sub: &str| data.join(sub).to_string_lossy().into_owned();
    vec![
        ("USERPROFILE".into(), at("home")),
        ("HOME".into(), at("home")),
        ("XDG_DATA_HOME".into(), at("data")),
        ("TEMP".into(), at("temp")),
        ("TMP".into(), at("temp")),
        ("APPDATA".into(), at("appdata")),
        ("PATH".into(), path),
        super::super::compose::provider(),
    ]
}

pub(super) async fn wsl_version() -> Option<(u32, u32, u32)> {
    let mut command = tokio::process::Command::new(system32().join("wsl.exe"));
    command.arg("--version").env("WSL_UTF8", "1").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let out = tokio::time::timeout(Duration::from_secs(30), command.output()).await.ok()?.ok()?;
    // Without WSL_UTF8 taking, wsl.exe answers UTF-16LE: dropping the NULs reads its ASCII.
    let text: Vec<u8> = out.stdout.into_iter().filter(|b| *b != 0).collect();
    parse_wsl_version(&String::from_utf8_lossy(&text))
}

#[derive(Clone)]
pub(super) enum Driver {
    Podman { exe: PathBuf, env: Vec<(String, String)> },
    /// macOS and Linux.
    Lima { limactl: PathBuf, home: PathBuf },
}

/// The machine for this PC's OS.
pub struct RealHost {
    pub(super) driver: Mutex<Option<Driver>>,
    pub(super) name: Mutex<String>,
}

impl RealHost {
    pub fn new() -> Self {
        Self { driver: Mutex::new(None), name: Mutex::new(String::new()) }
    }

    pub(super) fn driver(&self) -> Result<Driver, String> {
        self.driver.lock().unwrap_or_else(|poison| poison.into_inner()).clone().ok_or_else(|| "the cluster machine is not prepared".to_string())
    }

    pub(super) async fn podman(&self, args: Vec<String>, seconds: u64) -> Result<String, String> {
        let _held = super::super::docker_name::held_for(&args);
        match self.driver()? {
            Driver::Podman { exe, env } if args.first().map(String::as_str) == Some("machine") => run(&exe, &args, &env, seconds).await,
            Driver::Podman { exe, env } => run(&exe, &args, &container_env(&env, &self.connection()), seconds).await,
            _ => Err("not a Podman machine".into()),
        }
    }

    pub(super) async fn limactl(&self, args: Vec<String>, seconds: u64) -> Result<String, String> {
        match self.driver()? {
            Driver::Lima { limactl, home } => run(&limactl, &args, &[("LIMA_HOME".into(), home.to_string_lossy().into_owned())], seconds).await,
            _ => Err("not a Lima VM".into()),
        }
    }

    /// A `limactl start`, its words kept in [`VM_LOG`].
    pub(super) async fn lima_start(&self, args: Vec<String>, seconds: u64) -> Result<(), String> {
        match self.driver()? {
            Driver::Lima { limactl, home } => run_logged(&limactl, &args, &[("LIMA_HOME".into(), home.to_string_lossy().into_owned())], seconds, &home.join(VM_LOG)).await,
            _ => Err("not a Lima VM".into()),
        }
    }

    /// The rootful machine's container connection: Podman names it `<machine>-root`.
    pub(super) fn connection(&self) -> String {
        format!("{}-root", self.name())
    }

    /// The environment kind, kubectl and helm run with: the cluster machine's connection, the
    /// Podman provider, and helm's folders in Ducky's data (never the person's).
    pub(super) fn tool_env(&self) -> Result<Vec<(String, String)>, String> {
        let podman = match self.driver()? {
            Driver::Podman { env, .. } => container_env(&env, &self.connection()),
            Driver::Lima { .. } => return Err("the Lima cluster's tools run inside its VM (guest_call), never on the PC".into()),
        };
        let helm = crate::app_data_dir().join("k8s").join("helm");
        let mut env = rootless::kind_env(&podman);
        for (key, sub) in [("HELM_CACHE_HOME", "cache"), ("HELM_CONFIG_HOME", "config"), ("HELM_DATA_HOME", "data")] {
            env.push((key.into(), helm.join(sub).to_string_lossy().into_owned()));
        }
        Ok(env)
    }

    pub(super) fn machine(&self, verb: &str) -> Vec<String> {
        vec!["machine".into(), verb.into(), self.name()]
    }

    /// `argv` in the Mac's cluster VM (as root when `root`); Ok(stdout).
    pub(super) async fn in_guest(&self, root: bool, argv: &[String], seconds: u64) -> Result<String, String> {
        self.limactl(lima_shell_args(LIMA_INSTANCE, root, argv), seconds).await
    }

    /// `limactl start` of the cluster VM, made first when it isn't there. A guest that never
    /// answered (or an image download cut off) is started once more, as the sandbox VM's set-up
    /// does ([`super::super::macos::transient_start`]). A failed start is always stopped by force: left
    /// half started, the next start took it for a running VM and hung in its shell (walls
    /// vm-guests-22.04: one silent boot failed two clusters).
    pub(super) async fn lima_up(&self) -> Result<(), String> {
        if let Driver::Lima { home, .. } = self.driver()? {
            // The words of this start only.
            let _ = tokio::fs::remove_file(home.join(VM_LOG)).await;
        }
        let mut again = false;
        loop {
            let (args, seconds) = if self.exists().await {
                (vec!["start".into(), "--tty=false".into(), LIMA_INSTANCE.into()], INIT_SECONDS)
            } else {
                (lima_create_args(LIMA_INSTANCE), INIT_SECONDS * 2)
            };
            let Err(error) = self.lima_start(args, seconds).await else { return Ok(()) };
            // Lima watches a start for ten minutes only; a guest still installing is waited for.
            if let (true, Driver::Lima { limactl, home }) = (super::super::macos::still_starting(&error), self.driver()?) {
                if super::super::macos::finishes_by_itself(&limactl, &home, LIMA_INSTANCE).await {
                    return Ok(());
                }
            }
            let _ = self.lima_stop_force().await;
            if again || !super::super::macos::transient_start(&error) {
                return Err(error);
            }
            again = true;
        }
    }

    pub(super) async fn lima_stop_force(&self) -> Result<(), String> {
        self.limactl(vec!["stop".into(), "--force".into(), LIMA_INSTANCE.into()], 120).await.map(|_| ())
    }

    /// After every `limactl start` of the Mac's cluster VM: the Mac's addresses blocked in the
    /// guest (no rules, no cluster: the VM is stopped again), then the Linux tools in place.
    pub(super) async fn guest_ready(&self) -> Result<(), String> {
        let mut blocked = super::super::macos::block_host(LIMA_INSTANCE).await;
        // A guest that just booted can drop the first ssh (`kex_exchange_identification:
        // Connection reset by peer`, Mac vm-x64-cluster): that step runs once more. A guest that
        // refused the rules is never retried into passing.
        if blocked["host_blocked"] != true && ssh_dropped(blocked["host_block"].as_str().unwrap_or_default()) {
            tokio::time::sleep(Duration::from_secs(10)).await;
            blocked = super::super::macos::block_host(LIMA_INSTANCE).await;
        }
        if blocked["host_blocked"] != true {
            let _ = self.stop().await;
            return Err(format!("the cluster VM's firewall could not be set, so it was stopped ({})", blocked["host_block"].as_str().unwrap_or("no reason given")));
        }
        let arch = Target::current().map(|t| t.arch).ok_or("this Mac's CPU is unknown")?;
        let said = self.in_guest(true, &["sh".into(), "-c".into(), guest_tools_script(arch)?], INIT_SECONDS).await?;
        if said.contains(GUEST_TOOLS_OK) {
            Ok(())
        } else {
            Err(format!("kind, kubectl and helm were not set up in the cluster VM: {}", said.trim().chars().take(300).collect::<String>()))
        }
    }

    /// kind, kubectl or helm inside the Mac's cluster VM ([`guest_call`]): inputs copied in,
    /// the call as root, outputs copied back to the Mac, the staging folder removed.
    pub(super) async fn guest_tool(&self, exe: &Path, args: &[String], seconds: u64) -> Result<String, String> {
        let call = guest_call(exe, args, &crate::app_data_dir().join("k8s"), &super::super::super::paths::root(), &crate::api::uuid4());
        let done = async {
            if !call.inputs.is_empty() {
                let mut mkdir = vec!["mkdir".to_string(), "-p".to_string()];
                mkdir.extend(call.inputs.iter().map(|(_, folder)| folder.clone()));
                self.in_guest(false, &mkdir, 60).await?;
                for (from, folder) in &call.inputs {
                    let copy = vec!["copy".into(), "-r".into(), from.to_string_lossy().into_owned(), format!("{LIMA_INSTANCE}:{folder}/")];
                    self.limactl(copy, LOAD_SECONDS).await?;
                }
            }
            let out = self.in_guest(true, &["sh".into(), "-c".into(), call.script()], seconds).await?;
            for (_, staged, to) in &call.outputs {
                if let Some(parent) = to.parent() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                self.limactl(vec!["copy".into(), format!("{LIMA_INSTANCE}:{staged}"), to.to_string_lossy().into_owned()], 120).await?;
            }
            for (guest, to, fresh) in &call.folders {
                // Never straight into the sandbox: a link in there would be followed.
                let here = crate::app_data_dir().join("k8s").join("made").join(crate::api::uuid4());
                tokio::fs::create_dir_all(&here).await.map_err(|error| error.to_string())?;
                let copied = self.limactl(vec!["copy".into(), "-r".into(), format!("{LIMA_INSTANCE}:{guest}"), format!("{}/", here.to_string_lossy())], LOAD_SECONDS).await;
                let (from, to, fresh) = (here.join(guest.rsplit('/').next().unwrap_or_default()), to.clone(), *fresh);
                let home = match copied {
                    Ok(_) => tokio::task::spawn_blocking(move || bring_home(&from, &to, fresh)).await.unwrap_or_else(|error| Err(error.to_string())),
                    Err(error) => Err(error),
                };
                let _ = tokio::fs::remove_dir_all(&here).await;
                home?;
            }
            Ok::<String, String>(out)
        }
        .await;
        if call.staged() {
            let _ = self.in_guest(true, &["rm".into(), "-rf".into(), call.stage.clone()], 60).await;
        }
        done
    }
}

impl Default for RealHost {
    fn default() -> Self {
        Self::new()
    }
}

impl Host for RealHost {
    async fn facts(&self) -> Facts {
        let target = Target::current();
        let memory_bytes = tokio::task::spawn_blocking(|| crate::proc::memory().0).await.unwrap_or(0);
        let windows = target.map(|t| t.os) == Some(Os::Windows);
        let (wsl_reason, wsl_version) = if windows { (wsl::state().await.reason().map(String::from), wsl_version().await) } else { (None, None) };
        Facts { target, memory_bytes, wsl_reason, wsl_version }
    }

    async fn prepare(&self) -> Result<(), String> {
        let driver = match Target::current().map(|t| t.os) {
            Some(Os::Windows) => {
                let podman = runtimes::setup("podman").await;
                if podman["ok"] != true {
                    return Err(unavailable(&format!("Podman could not be set up ({})", podman["error"].as_str().unwrap_or("unknown error"))));
                }
                let bin = Path::new(podman["path"].as_str().unwrap_or_default()).join("usr").join("bin");
                let data = data_dir();
                for sub in PROFILE_DIRS {
                    let _ = tokio::fs::create_dir_all(data.join(sub)).await;
                }
                let at = data.clone();
                let name = tokio::task::spawn_blocking(move || machine_name(&at)).await.map_err(|error| error.to_string())?;
                *self.name.lock().unwrap_or_else(|poison| poison.into_inner()) = name;
                Driver::Podman { exe: bin.join("podman.exe"), env: podman_env(&data, &bin) }
            }
            // macOS and Linux: the second, mount-less Lima VM.
            Some(Os::Macos | Os::Linux) => {
                // Only looks: Lima is downloaded by the VM's own set-up (`macos::setup_lima`),
                // which on Linux checked KVM and QEMU first.
                let limactl = super::super::macos::limactl_in(&super::super::super::paths::tools_root());
                if !tokio::fs::metadata(&limactl).await.is_ok_and(|meta| meta.is_file()) {
                    return Err(unavailable(super::super::macos::NOT_SET_UP));
                }
                *self.name.lock().unwrap_or_else(|poison| poison.into_inner()) = LIMA_INSTANCE.into();
                let home = super::super::macos::lima_home();
                Driver::Lima { limactl, home }
            }
            None => return Err(unavailable("this PC's OS or CPU has no cluster tools")),
        };
        *self.driver.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(driver);
        Ok(())
    }

    async fn tools(&self) -> Result<kind::Tools, String> {
        match self.driver()? {
            // Set up in the VM after each start (`guest_ready`): nothing on the Mac.
            Driver::Lima { .. } => guest_tools(Target::current().map(|t| t.arch).ok_or("this Mac's CPU is unknown")?),
            _ => kind::ensure_tools().await,
        }
    }

    fn name(&self) -> String {
        self.name.lock().unwrap_or_else(|poison| poison.into_inner()).clone()
    }

    async fn exists(&self) -> bool {
        match self.driver() {
            Ok(Driver::Podman { .. }) => self.podman(self.machine("inspect"), 60).await.is_ok(),
            Ok(Driver::Lima { home, .. }) => tokio::fs::metadata(home.join(LIMA_INSTANCE).join("lima.yaml")).await.is_ok_and(|meta| meta.is_file()),
            Err(_) => false,
        }
    }

    async fn create(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } => {
                let hiding = super::super::start_menu::watch(&format!("podman-{}", self.name()));
                let init = windows::init_run(self.podman(windows_init_args(&self.name()), windows::FIRST_INIT_SECONDS), &data_dir()).await;
                drop(hiding);
                let again = async {
                    let _ = self.podman(self.machine("stop"), 180).await;
                    self.start().await
                };
                super::super::windows::up_after_init(init, self.exists(), again).await?;
                let said = self.shell(true, &hide_drives_script()).await?;
                if !said.contains("ducky-k8s-hidden") {
                    return Err("hiding the PC's drives did not finish".into());
                }
                self.podman(self.machine("stop"), 180).await?;
                self.start().await
            }
            Driver::Lima { .. } => {
                self.lima_up().await?;
                self.guest_ready().await
            }
        }
    }

    async fn start(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } => {
                // One that runs already may have been opened by the person (Explorer lists it under
                // Linux): it would go off under the cluster.
                let name = self.name();
                windows::started(self.podman(self.machine("start"), INIT_SECONDS).await, || windows::keep_on(&name)).await?;
                // ponytail: modules are VM-wide in WSL; loading them again each start is harmless
                let _ = self.shell(true, &format!("modprobe -a {NFT_MODULES}")).await;
                Ok(())
            }
            Driver::Lima { .. } => {
                self.lima_up().await?;
                self.guest_ready().await
            }
        }
    }

    async fn stop(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } => self.podman(self.machine("stop"), 180).await.map(|_| ()),
            // A guest that hangs won't stop politely.
            Driver::Lima { .. } => match self.limactl(vec!["stop".into(), LIMA_INSTANCE.into()], 180).await {
                Ok(_) => Ok(()),
                Err(_) => self.lima_stop_force().await,
            },
        }
    }

    async fn remove(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } => {
                let mut args = self.machine("rm");
                args.push("-f".into());
                self.podman(args, 300).await.map(|_| ())
            }
            Driver::Lima { .. } => self.limactl(vec!["delete".into(), "-f".into(), LIMA_INSTANCE.into()], 300).await.map(|_| ()),
        }
    }

    async fn bridge_check(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } | Driver::Lima { .. } => match self.shell(true, BRIDGE_CHECK).await {
                Ok(said) if said.contains("ducky-bridge-ok") => Ok(()),
                Ok(said) => Err(said.trim().chars().take(300).collect()),
                Err(error) => Err(error),
            },
        }
    }

    async fn shell(&self, root: bool, script: &str) -> Result<String, String> {
        match self.driver()? {
            Driver::Podman { .. } => self.podman(podman_ssh_args(&self.name(), root, script), 120).await,
            Driver::Lima { .. } => self.in_guest(root, &["sh".into(), "-c".into(), script.into()], 120).await,
        }
    }

    async fn tool(&self, exe: &Path, args: &[String], seconds: u64) -> Result<String, String> {
        if matches!(self.driver()?, Driver::Lima { .. }) {
            return self.guest_tool(exe, args, seconds).await;
        }
        let mut env = self.tool_env()?;
        let program = exe.file_stem().unwrap_or_default().to_string_lossy();
        let set = |key: &str| env.iter().find(|(name, _)| name == key).map(|(_, value)| value.clone()).or_else(|| std::env::var(key).ok());
        let door = if super::super::tool_door::wanted(&program, set) { Some(super::super::tool_door::Door::open().await?) } else { None };
        env.extend(door.iter().flat_map(super::super::tool_door::Door::env));
        run(exe, args, &env, seconds).await
    }

    async fn save_image(&self, image: &str, dest: &Path) -> Result<(), String> {
        let args: Vec<String> = vec!["save".into(), "--format".into(), "docker-archive".into(), "-o".into(), dest.to_string_lossy().into_owned(), image.into()];
        match self.driver()? {
            Driver::Podman { exe, .. } => {
                // Built images live in Ducky's own Podman machine: its private profile and name.
                let main = crate::app_data_dir().join("vm").join("podman");
                let name = tokio::fs::read_to_string(main.join("machine-name")).await.map_err(|_| "Ducky's image machine is not set up yet".to_string())?;
                let bin = exe.parent().map(Path::to_path_buf).unwrap_or_default();
                run(&exe, &args, &container_env(&podman_env(&main, &bin), name.trim()), LOAD_SECONDS).await.map(|_| ())
            }
            Driver::Lima { .. } => {
                // Built images live in Ducky's own VM: saved there, copied to `dest` on the Mac
                // (outside every sandbox), and `kind load` copies that into the cluster VM.
                // Neither VM gets a mount for it.
                let vm = super::super::engine::machine_for(super::super::engine::Os::current(), &super::super::engine::Paths::this_ducky());
                let (argv, copy, gone) = lima_save_args(&vm, image, dest, &crate::api::uuid4());
                let saved = match self.limactl(argv, LOAD_SECONDS).await {
                    Ok(_) => self.limactl(copy, LOAD_SECONDS).await.map(|_| ()),
                    Err(error) => Err(error),
                };
                let _ = self.limactl(gone, 60).await;
                saved
            }
        }
    }

    async fn network_rm(&self, network: &str) -> Result<(), String> {
        let args: Vec<String> = vec!["network".into(), "rm".into(), network.into()];
        match self.driver()? {
            Driver::Podman { .. } => self.podman(args, 60).await.map(|_| ()),
            Driver::Lima { .. } => self.in_guest(true, &guest_podman(&args), 60).await.map(|_| ()),
        }
    }

    async fn node(&self, verb: &str, node: &str) -> Result<(), String> {
        let args: Vec<String> = vec![verb.into(), node.into()];
        match self.driver()? {
            Driver::Podman { .. } => self.podman(args, 120).await.map(|_| ()),
            Driver::Lima { .. } => self.in_guest(true, &guest_podman(&args), 120).await.map(|_| ()),
        }
    }

    async fn limit_node(&self, node: &str, share: Budget) -> Result<(), String> {
        let args = rootless::node_cap_args(node, share);
        match self.driver()? {
            Driver::Podman { .. } => self.podman(args, 60).await.map(|_| ()),
            Driver::Lima { .. } => self.in_guest(true, &guest_podman(&args), 60).await.map(|_| ()),
        }
    }
}

/// `podman <args>` in the Mac's cluster VM (run as root: kind's nodes are rootful there).
pub(super) fn guest_podman(args: &[String]) -> Vec<String> {
    std::iter::once("podman".to_string()).chain(args.iter().cloned()).collect()
}

/// The three `limactl` calls that hand `image` from Ducky's own VM `vm` to `dest` on the Mac:
/// `podman save` into the VM's /tmp, `limactl copy` out, and the VM's copy removed.
pub fn lima_save_args(vm: &str, image: &str, dest: &Path, id: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let tmp = format!("/tmp/ducky-load-{id}.tar");
    let save: Vec<String> = ["podman", "save", "--format", "docker-archive", "-o", &tmp, image].map(String::from).into();
    (
        lima_shell_args(vm, false, &save),
        vec!["copy".into(), format!("{vm}:{tmp}"), dest.to_string_lossy().into_owned()],
        lima_shell_args(vm, false, &["rm".into(), "-f".into(), tmp]),
    )
}
