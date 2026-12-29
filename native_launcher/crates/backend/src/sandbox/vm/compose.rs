//! `docker-compose` v5 for stacks (S7.5): the open-source binary talking to Podman's
//! Docker-compatible API. It downloads itself on first stack use, pinned and hash-checked.
//!
//! - Windows: the PC's `docker-compose.exe` at the machine's named pipe. When the pipe does not
//!   answer `/_ping` (S1.3 saw `win-sshproxy` fail), the Linux binary runs inside the machine
//!   through `podman machine ssh`, at its rootless socket, paths as the machine sees them (S7.12).
//! - Linux: the PC's binary at the rootless socket `podman info` names.
//! - macOS: the Linux binary inside the Lima VM (`limactl shell`), same folder paths.
//!
//! The API address controls all of Podman: only Ducky holds it. It is read from Podman, never
//! guessed, and only ever lands in an [`Invocation`] built here for Ducky's own compose run;
//! never pass it into a walled or boxed environment (S9.2, E18). `config` gets none (S7.6).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;

use super::super::runtimes::{Arch, Kind, Manifest, Os, Target};
use super::super::{fetch, paths};

pub const COMPOSE_VERSION: &str = "5.8.1";
/// The release an older Ducky pinned. What it downloaded still stops, lists and restarts stacks
/// until this Ducky has its own ([`usable_in`]); a new start always gets [`COMPOSE_VERSION`].
const BEFORE: &str = "2.40.3";

/// docker/compose v5.8.1 release assets, checked against the release's `checksums.txt`.
pub const MANIFESTS: [Manifest; 4] = [
    Manifest {
        name: "compose",
        version: COMPOSE_VERSION,
        os: Os::Windows,
        arch: Arch::X64,
        kind: Kind::File,
        url: "https://github.com/docker/compose/releases/download/v5.8.1/docker-compose-windows-x86_64.exe",
        sha256: "7a0e8c884521adfb5dbf7c6250f89172cd7f5cb68ce284c401cc3fe1a116f988",
        folder: "compose-5.8.1-windows-x64",
        strip: "",
        check: "docker-compose.exe",
    },
    Manifest {
        name: "compose",
        version: COMPOSE_VERSION,
        os: Os::Windows,
        arch: Arch::Arm64,
        kind: Kind::File,
        url: "https://github.com/docker/compose/releases/download/v5.8.1/docker-compose-windows-aarch64.exe",
        sha256: "b20430bda14878cee26410c1aadd6e0282a44c26f81bad540d7c8c101b4b9139",
        folder: "compose-5.8.1-windows-arm64",
        strip: "",
        check: "docker-compose.exe",
    },
    Manifest {
        name: "compose",
        version: COMPOSE_VERSION,
        os: Os::Linux,
        arch: Arch::X64,
        kind: Kind::File,
        url: "https://github.com/docker/compose/releases/download/v5.8.1/docker-compose-linux-x86_64",
        sha256: "cf2713394ca63900da5d00e0be12045634cea93a504e1ab2f2ae24eed7f2d359",
        folder: "compose-5.8.1-linux-x64",
        strip: "",
        check: "docker-compose",
    },
    Manifest {
        name: "compose",
        version: COMPOSE_VERSION,
        os: Os::Linux,
        arch: Arch::Arm64,
        kind: Kind::File,
        url: "https://github.com/docker/compose/releases/download/v5.8.1/docker-compose-linux-aarch64",
        sha256: "e169103deb35aa6633a78eca0a2a0658275d573dd689a33c839c71badfa00cce",
        folder: "compose-5.8.1-linux-arm64",
        strip: "",
        check: "docker-compose",
    },
];

/// Compose is about 35 MB; anything far bigger is not it.
const MAX_BYTES: u64 = 200 * 1024 * 1024;
/// Where a guest keeps its copy (a Linux VM's own disk: the PC's tools folder is not mounted there).
/// The version is in the name: two Duckys of different versions on one VM each keep their own.
const GUEST_BINARY: &str = "$HOME/.local/share/uefn-ducky/docker-compose-5.8.1";
const GUEST_BEFORE: &str = "$HOME/.local/share/uefn-ducky/docker-compose-2.40.3";
/// Compose loads projects and includes from git and registries by itself, on unless told so.
/// Ducky refuses such a file before Compose sees it (`compose_preview::before_compose`); this
/// holds the program itself to it too.
pub(super) const LOCAL_ONLY: [(&str, &str); 2] = [("COMPOSE_EXPERIMENTAL_GIT_REMOTE", "false"), ("COMPOSE_EXPERIMENTAL_OCI_REMOTE", "false")];
/// How often a connection into the guest that dropped is made again, and the wait before it.
const GUEST_TRIES: usize = 3;
const GUEST_PAUSE: Duration = Duration::from_secs(2);
/// In [`silent`]'s sentence.
pub(super) const SILENT: &str = "ended without a word";
/// Inherited variables that would point compose somewhere else; Ducky sets its own or none.
const FOREIGN: [&str; 2] = ["DOCKER_HOST", "DOCKER_CONTEXT"];

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The pinned build for `os`/`arch`. macOS has none of its own: it runs Linux's inside Lima.
pub fn row(os: Os, arch: Arch) -> Option<&'static Manifest> {
    let os = if os == Os::Macos { Os::Linux } else { os };
    MANIFESTS.iter().find(|spec| spec.os == os && spec.arch == arch)
}

/// `tools_root()/compose`: one copy for every sandbox.
pub fn compose_root() -> PathBuf {
    paths::tools_root().join("compose")
}

/// `PODMAN_COMPOSE_PROVIDER` for every Podman Ducky runs: its own pinned compose, downloaded or
/// not. Without it `podman compose` took the first compose on the PC's PATH, Docker Desktop's
/// `docker-compose.exe` (S9.23); a missing pinned file fails plainly instead.
pub const PROVIDER_ENV: &str = "PODMAN_COMPOSE_PROVIDER";

pub fn provider() -> (String, String) {
    let os = if cfg!(windows) { Os::Windows } else { Os::Linux };
    let root = compose_root();
    let path = pinned_for(os).map(|spec| usable_in(&root, spec).unwrap_or_else(|| binary_in(&root, spec))).unwrap_or_else(|_| root.join("docker-compose"));
    (PROVIDER_ENV.into(), path.to_string_lossy().into_owned())
}

pub fn binary_in(root: &Path, spec: &Manifest) -> PathBuf {
    root.join(spec.folder).join(spec.check)
}

/// `spec`'s binary under `root`, or while that is not downloaded yet the one of the release
/// before it: right after an update of Ducky, and without a network, a stack still goes down.
#[allow(clippy::disallowed_methods)] // two stats
pub fn usable_in(root: &Path, spec: &Manifest) -> Option<PathBuf> {
    let before = root.join(spec.folder.replace(COMPOSE_VERSION, BEFORE)).join(spec.check);
    [binary_in(root, spec), before].into_iter().find(|path| path.is_file())
}

/// The binary for `spec`, downloaded (hash-checked) on first use.
pub async fn ensure_compose(spec: &'static Manifest) -> Result<PathBuf, String> {
    let _guard = LOCK.lock().await;
    let binary = ensure_compose_in(&compose_root(), spec, |part| async move { fetch::download(spec.url, &part, MAX_BYTES, spec.sha256, 1800.0).await.map(|_| ()) }).await?;
    let folder = binary.parent().map(Path::to_path_buf).unwrap_or_default();
    let _ = tokio::task::spawn_blocking(move || crate::sandbox::label::tools_in(&folder)).await;
    Ok(binary)
}

/// `sandbox_stack_up`'s download, before the stack's runner is picked (`stacks::pick` only
/// looks, it never downloads): this PC's own build, or with `linux` the one a VM box or
/// macOS runs.
pub async fn ensure_pinned(linux: bool) -> Result<(), String> {
    let os = if cfg!(windows) && !linux { Os::Windows } else { Os::Linux };
    ensure_compose(pinned_for(os)?).await.map(|_| ())
}

/// [`ensure_compose`] in `root`, with the download passed in (it writes the `.part` file it is
/// given). A failed download answers where it came from and why, and leaves nothing behind.
async fn ensure_compose_in<F, Fut>(root: &Path, spec: &Manifest, download: F) -> Result<PathBuf, String>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let target = binary_in(root, spec);
    if tokio::fs::metadata(&target).await.map(|meta| meta.is_file()).unwrap_or(false) {
        return Ok(target);
    }
    let folder = target.parent().map(Path::to_path_buf).unwrap_or_default();
    let under = folder.clone();
    tokio::task::spawn_blocking(move || paths::private_base_first(&under)).await.map_err(|error| error.to_string())??;
    tokio::fs::create_dir_all(&folder).await.map_err(|error| format!("compose folder: {error}"))?;
    // Its own name per call: `LOCK` holds one process only, and two Ducky processes on one app
    // data shared `<check>.part`; one moved it while the other still wrote it (os error 2).
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let part = folder.join(format!("{}.{}-{}.part", spec.check, std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let installed = |target: PathBuf| async move { tokio::fs::metadata(&target).await.map(|meta| meta.is_file()).unwrap_or(false) };
    if let Err(error) = download(part.clone()).await {
        let _ = tokio::fs::remove_file(&part).await;
        // Another process installed it meanwhile: hash-checked, the same file.
        if installed(target.clone()).await {
            return Ok(target);
        }
        let host = spec.url.split('/').nth(2).unwrap_or(spec.url);
        return Err(format!("docker-compose {} could not be downloaded from {host}: {error}", spec.version));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755)).await.map_err(|error| error.to_string())?;
    }
    if let Err(error) = tokio::fs::rename(&part, &target).await {
        let _ = tokio::fs::remove_file(&part).await;
        // Windows refuses to replace a file in use: the other process's copy stays and serves.
        if !installed(target.clone()).await {
            return Err(format!("compose install: {error}"));
        }
    }
    Ok(target)
}

fn this_arch() -> Result<Arch, String> {
    Target::current().map(|target| target.arch).ok_or_else(|| "this PC's CPU has no docker-compose build".to_string())
}

fn pinned_for(os: Os) -> Result<&'static Manifest, String> {
    let arch = this_arch()?;
    row(os, arch).ok_or_else(|| format!("no docker-compose build for {os:?} {arch:?}"))
}

// ---- The API address, read from Podman ----

/// `podman machine inspect <name>` (JSON) → the machine's API pipe, `\\.\pipe\<name>`.
pub fn pipe_from_machine_inspect(json: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(json).map_err(|error| format!("podman machine inspect: {error}"))?;
    let machine = value.as_array().and_then(|list| list.first()).unwrap_or(&value);
    machine
        .pointer("/ConnectionInfo/PodmanPipe/Path")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty())
        .map(|path| path.trim().to_string())
        .ok_or_else(|| "podman machine inspect named no API pipe".to_string())
}

/// `\\.\pipe\x` as compose's `DOCKER_HOST`: `npipe:////./pipe/x`.
pub fn npipe_host(pipe: &str) -> String {
    format!("npipe://{}", pipe.replace('\\', "/"))
}

/// `podman info --format json` → its rootless API socket as `unix://<path>`; refused when
/// Podman says the socket does not exist.
pub fn host_from_info(json: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(json).map_err(|error| format!("podman info: {error}"))?;
    let socket = value.pointer("/host/remoteSocket").ok_or("podman info named no API socket")?;
    let path = socket.get("path").and_then(Value::as_str).map(str::trim).filter(|path| !path.is_empty()).ok_or("podman info named no API socket")?;
    if socket.get("exists").and_then(Value::as_bool) != Some(true) {
        return Err(format!("Podman's API socket {path} is not running: start it with `systemctl --user enable --now podman.socket`"));
    }
    Ok(if path.starts_with("unix://") { path.to_string() } else { format!("unix://{path}") })
}

/// Does the pipe answer `GET /_ping` within 5 s?
#[cfg(windows)]
pub async fn pipe_answers(pipe: &str) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;
    let attempt = async {
        let mut client = ClientOptions::new().open(pipe).ok()?;
        client.write_all(b"GET /_ping HTTP/1.1\r\nHost: podman\r\nConnection: close\r\n\r\n").await.ok()?;
        let mut buf = [0u8; 256];
        let read = client.read(&mut buf).await.ok()?;
        let head = String::from_utf8_lossy(&buf[..read]).to_string();
        Some(head.starts_with("HTTP/1.") && head.split_whitespace().nth(1) == Some("200"))
    };
    tokio::time::timeout(Duration::from_secs(5), attempt).await.ok().flatten().unwrap_or(false)
}

#[cfg(not(windows))]
pub async fn pipe_answers(_pipe: &str) -> bool {
    false
}

/// Where compose runs on Windows, from the pipe's answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Side {
    Pc,
    Machine,
}

pub fn windows_side(pipe_answered: bool) -> Side {
    if pipe_answered { Side::Pc } else { Side::Machine }
}

// ---- Where compose runs ----

/// A Linux VM compose runs inside.
#[derive(Debug, Clone)]
pub enum Guest {
    /// macOS and Linux: Ducky's Lima instance.
    Lima { limactl: PathBuf, lima_home: PathBuf, instance: String },
    /// Windows: Ducky's Podman machine; `env` is podman's private profile (`windows::machine_env`).
    Machine { podman: PathBuf, env: Vec<(String, String)>, name: String },
}

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

impl Guest {
    /// `argv` run in the guest: (program, args, the PC-side environment it needs).
    fn shell(&self, argv: Vec<String>) -> (PathBuf, Vec<String>, Vec<(String, String)>) {
        match self {
            // limactl shell quotes its arguments itself.
            Guest::Lima { limactl, lima_home, instance } => {
                let mut args = vec!["shell".to_string(), instance.clone()];
                args.extend(argv);
                (limactl.clone(), args, vec![("LIMA_HOME".into(), lima_home.to_string_lossy().into_owned())])
            }
            // ssh joins its arguments with spaces for the remote shell: send one quoted command.
            Guest::Machine { podman, env, name } => {
                let command = argv.iter().map(|arg| sh_quote(arg)).collect::<Vec<_>>().join(" ");
                (podman.clone(), vec!["machine".into(), "ssh".into(), name.clone(), command], env.clone())
            }
        }
    }
}

/// How Ducky reaches compose: the PC's binary, or the Linux one inside a guest.
#[derive(Debug, Clone)]
pub enum Route {
    Pc { binary: PathBuf, docker_host: String },
    Guest { guest: Guest, docker_host: String },
}

/// One compose run. `env` is the whole environment: [`Invocation::command`] clears the rest.
#[derive(Debug, Clone)]
pub struct Invocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl Invocation {
    pub fn command(&self) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.program);
        command.args(&self.args).env_clear().envs(self.env.iter().cloned()).kill_on_drop(true);
        no_window(&mut command);
        command
    }
}

/// The machine route runs `podman.exe` (a console program) from the windowless backend: without
/// this each compose run opened a visible `podman.exe` console (S9.12).
fn no_window(command: &mut tokio::process::Command) {
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let _ = command;
}

fn build(route: &Route, base_env: &[(String, String)], cwd: &str, args: &[String], with_api: bool) -> Invocation {
    let ours = |key: &str| FOREIGN.iter().chain(LOCAL_ONLY.iter().map(|(name, _)| name)).any(|name| key.eq_ignore_ascii_case(name));
    let mut env: Vec<(String, String)> = base_env.iter().filter(|(key, _)| !ours(key)).cloned().collect();
    env.extend(LOCAL_ONLY.map(|(key, value)| (key.to_string(), value.to_string())));
    match route {
        Route::Pc { binary, docker_host } => {
            if with_api {
                env.push(("DOCKER_HOST".into(), docker_host.clone()));
            }
            Invocation { program: binary.clone(), args: args.to_vec(), env }
        }
        Route::Guest { guest, docker_host } => {
            // `sh -c` script, `$0` = compose, `$1` = the folder as the guest sees it.
            let mut argv: Vec<String> = Vec::new();
            if with_api {
                argv.extend(["env".to_string(), format!("DOCKER_HOST={docker_host}")]);
            }
            argv.extend(["sh".to_string(), "-c".into(), guest_script(), "compose".into(), cwd.to_string()]);
            argv.extend(args.iter().cloned());
            let (program, args, pc_env) = guest.shell(argv);
            for (key, value) in pc_env {
                env.retain(|(have, _)| !have.eq_ignore_ascii_case(&key));
                env.push((key, value));
            }
            Invocation { program, args, env }
        }
    }
}

/// Runs the guest's compose in the folder `$1`: this Ducky's, or while only an older Ducky's is
/// there that one ([`install_in_guest`] decides whether that will do).
fn guest_script() -> String {
    let local: String = LOCAL_ONLY.iter().map(|(key, value)| format!(" {key}={value}")).collect();
    format!(
        r#"export{local}; d=$1; shift; [ -z "$d" ] || cd "$d" || exit 1; f="{GUEST_BINARY}"; [ -x "$f" ] || [ ! -x "{GUEST_BEFORE}" ] || f="{GUEST_BEFORE}"; exec "$f" "$@""#
    )
}

/// `docker-compose <args>` at Podman's API, with Ducky's environment `base_env`. `cwd` is the
/// stack's folder as the guest sees it (macOS: the same path; the machine: S7.12's mapping;
/// the PC route: ignored, set the command's current dir). Guest `args` are guest paths too.
pub fn compose(route: &Route, base_env: &[(String, String)], cwd: &str, args: &[String]) -> Invocation {
    build(route, base_env, cwd, args, true)
}

/// `docker-compose config`-style runs (S7.6): they only read files, so no API address.
pub fn config(route: &Route, base_env: &[(String, String)], cwd: &str, args: &[String]) -> Invocation {
    build(route, base_env, cwd, args, false)
}

// ---- Probing this PC ----

/// Why a run failed that said nothing: its connection into the guest dropped, or the guest's
/// kernel ended it. An empty reason told nobody anything ("The compose file didn't resolve: ").
pub(super) fn silent(program: &str, status: std::process::ExitStatus) -> String {
    format!("{program} {SILENT} ({status})")
}

async fn run(program: &Path, args: &[String], env: &[(String, String)], stdin: Option<&Path>, seconds: u64) -> Result<String, String> {
    let mut command = tokio::process::Command::new(program);
    command.args(args).envs(env.iter().cloned()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    no_window(&mut command);
    match stdin {
        Some(file) => {
            let file = tokio::fs::File::open(file).await.map_err(|error| error.to_string())?.into_std().await;
            command.stdin(Stdio::from(file));
        }
        None => {
            command.stdin(Stdio::null());
        }
    }
    let shown = program.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    match tokio::time::timeout(Duration::from_secs(seconds), command.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Ok(Ok(out)) => Err(match String::from_utf8_lossy(&out.stderr).trim() {
            "" => silent(&shown, out.status),
            words => format!("{shown}: {words}"),
        }),
        Ok(Err(error)) => Err(format!("{shown}: {error}")),
        Err(_) => Err(format!("{shown} took longer than {seconds} s")),
    }
}

async fn in_guest(guest: &Guest, argv: &[&str], stdin: Option<&Path>, seconds: u64) -> Result<String, String> {
    let (program, args, env) = guest.shell(argv.iter().map(|arg| arg.to_string()).collect());
    run(&program, &args, &env, stdin, seconds).await
}

/// `ask` again while `again` says its failure is worth it, [`GUEST_TRIES`] times in all.
async fn once_more<T, Fut>(pause: Duration, again: impl Fn(&str) -> bool, mut ask: impl FnMut() -> Fut) -> Result<T, String>
where
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let mut tries = 1;
    loop {
        match ask().await {
            Err(why) if tries < GUEST_TRIES && again(&why) => tracing::warn!(target: "sandbox", "compose in the VM, try {tries}: {why}"),
            out => return out,
        }
        tries += 1;
        tokio::time::sleep(pause).await;
    }
}

/// The guest's rootless API socket, from its own `podman info`.
async fn guest_socket(guest: &Guest) -> Result<String, String> {
    let info = once_more(GUEST_PAUSE, |why| why.contains(SILENT), || in_guest(guest, &["podman", "info", "--format", "json"], None, 60)).await?;
    host_from_info(&info)
}

/// Copy the hash-checked Linux binary into the guest once (its disk, not a PC mount). A copy
/// there that is not whole is replaced. Not `fresh`: an older Ducky's copy in the guest will do
/// while this PC has not downloaded the new one.
async fn install_in_guest(guest: &Guest, fresh: bool) -> Result<(), String> {
    let spec = pinned_for(Os::Linux)?;
    let bytes = |path: PathBuf| async move { tokio::fs::metadata(path).await.map(|meta| meta.len().to_string()) };
    // This PC's copy can be gone while the guest's is there: then it only has to be runnable.
    let whole = bytes(binary_in(&compose_root(), spec)).await.unwrap_or_default();
    let check = guest_check();
    if in_guest(guest, &["sh", "-c", check.as_str(), "compose", whole.as_str()], None, 60).await.is_ok() {
        return Ok(());
    }
    if !fresh && whole.is_empty() && in_guest(guest, &["sh", "-c", guest_has(GUEST_BEFORE).as_str(), "compose", ""], None, 60).await.is_ok() {
        return Ok(());
    }
    let local = ensure_compose(spec).await?;
    let whole = bytes(local.clone()).await.map_err(|error| format!("docker-compose: {error}"))?;
    let install = guest_install();
    let argv = ["sh", "-c", install.as_str(), "compose", whole.as_str()];
    once_more(GUEST_PAUSE, |_| true, || in_guest(guest, &argv, Some(&local), 300)).await.map(|_| ())
}

/// Is the guest's copy runnable, and `$1` bytes long (empty: any length)?
fn guest_check() -> String {
    guest_has(GUEST_BINARY)
}

fn guest_has(binary: &str) -> String {
    format!(r#"f="{binary}"; [ -x "$f" ] && {{ [ -z "$1" ] || [ "$(wc -c < "$f")" -eq "$1" ]; }}"#)
}

/// The guest's install of the binary on stdin, `$1` bytes long: each shell writes its own `.part`
/// (`$$`), then moves it over the binary. Several Ducky processes share one VM; with one
/// `$f.part` for all, one moved it away while another still wrote it, and that one's `chmod`
/// failed. The size is counted before the move: a connection that drops ends `cat` like the end
/// of the file, and half a binary stayed in the VM for good (Dec 2026, every stack on that Mac
/// failed without a word).
fn guest_install() -> String {
    format!(
        r#"f="{GUEST_BINARY}"; p="$f.$$.part"; mkdir -p "${{f%/*}}" && cat > "$p" && {{ [ "$(wc -c < "$p")" -eq "$1" ] || {{ echo "only a part of docker-compose arrived" >&2; false; }}; }} && chmod 755 "$p" && mv -f "$p" "$f" || {{ rm -f "$p"; exit 1; }}"#
    )
}

/// The PC's own binary for a route: `fresh` is [`COMPOSE_VERSION`] and nothing else.
async fn on_pc(fresh: bool) -> Result<PathBuf, String> {
    let spec = pinned_for(Os::Windows)?;
    match usable_in(&compose_root(), spec).filter(|_| !fresh) {
        Some(binary) => Ok(binary),
        None => ensure_compose(spec).await,
    }
}

/// Windows: the machine's pipe when it answers, else inside the machine. `fresh`: for a call
/// that starts something, which never runs an older Ducky's compose.
pub async fn route_windows(podman: &Path, podman_env: &[(String, String)], machine: &str, fresh: bool) -> Result<Route, String> {
    let inspect = run(podman, &["machine".into(), "inspect".into(), machine.into()], podman_env, None, 60).await?;
    let pipe = pipe_from_machine_inspect(&inspect)?;
    match windows_side(pipe_answers(&pipe).await) {
        Side::Pc => Ok(Route::Pc { binary: on_pc(fresh).await?, docker_host: npipe_host(&pipe) }),
        Side::Machine => {
            let guest = Guest::Machine { podman: podman.to_path_buf(), env: podman_env.to_vec(), name: machine.to_string() };
            let docker_host = guest_socket(&guest).await?;
            install_in_guest(&guest, fresh).await?;
            Ok(Route::Guest { guest, docker_host })
        }
    }
}

/// macOS and Linux: the Linux binary inside Ducky's Lima VM, at the guest's rootless socket.
/// Never the PC's own Podman socket. `fresh`: see [`route_windows`].
pub async fn route_lima(limactl: &Path, lima_home: &Path, instance: &str, fresh: bool) -> Result<Route, String> {
    let guest = Guest::Lima { limactl: limactl.to_path_buf(), lima_home: lima_home.to_path_buf(), instance: instance.to_string() };
    let docker_host = guest_socket(&guest).await?;
    install_in_guest(&guest, fresh).await?;
    Ok(Route::Guest { guest, docker_host })
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn every_compose_spawn_is_windowless() {
        // Each tokio Command made here gets `no_window` before it runs (podman.exe from the
        // windowless backend opened a visible console, S9.12).
        let source = include_str!("compose.rs");
        let product = source.split("#[cfg(test)]").next().unwrap();
        let spawns = product.matches("tokio::process::Command::new(").count();
        assert_eq!(spawns, 2, "a new spawn point: give it no_window");
        assert_eq!(product.matches("no_window(&mut command);").count(), spawns);
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|item| item.to_string()).collect()
    }

    fn has_host(invocation: &Invocation) -> bool {
        invocation.env.iter().any(|(key, _)| key == "DOCKER_HOST") || invocation.args.iter().any(|arg| arg.contains("DOCKER_HOST"))
    }

    fn machine() -> Route {
        Route::Guest {
            guest: Guest::Machine { podman: PathBuf::from("podman.exe"), env: vec![("HOME".into(), "C:/d/home".into())], name: "uefn-ducky-1234abcd".into() },
            docker_host: "unix:///run/user/1000/podman/podman.sock".into(),
        }
    }

    fn lima() -> Route {
        Route::Guest {
            guest: Guest::Lima { limactl: PathBuf::from("/t/lima/bin/limactl"), lima_home: PathBuf::from("/Users/a/.ducky-lima"), instance: "ducky".into() },
            docker_host: "unix:///run/user/501/podman/podman.sock".into(),
        }
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods)]
    async fn a_missing_binary_is_downloaded_once_and_a_failed_download_says_where_and_why() {
        let root = std::env::temp_dir().join(format!("ducky-compose-get-{}", crate::api::uuid4()));
        let spec = row(Os::Windows, Arch::X64).unwrap();
        let target = binary_in(&root, spec);
        // GitHub answers 403: the answer names the host and the status, and nothing is left.
        let refused = ensure_compose_in(&root, spec, |part| async move {
            std::fs::write(&part, b"half").unwrap();
            Err("http 403".to_string())
        })
        .await
        .unwrap_err();
        assert_eq!(refused, format!("docker-compose {COMPOSE_VERSION} could not be downloaded from github.com: http 403"));
        assert!(!target.exists() && std::fs::read_dir(target.parent().unwrap()).unwrap().next().is_none(), "no half file stays");
        // The download works: the binary is in place under its own name.
        let got = ensure_compose_in(&root, spec, |part| async move { std::fs::write(&part, b"compose").map_err(|e| e.to_string()) }).await.unwrap();
        assert_eq!(got, target);
        assert_eq!(std::fs::read(&target).unwrap(), b"compose");
        // There already: nothing is fetched again.
        let again = ensure_compose_in(&root, spec, |_| async { panic!("downloaded twice") }).await.unwrap();
        assert_eq!(again, target);
        // The real download keeps its pin and its hash check.
        let source = include_str!("compose.rs");
        assert!(source.contains("fetch::download(spec.url, &part, MAX_BYTES, spec.sha256, 1800.0)"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The download as `fetch::save_stream` makes it: `<part>.part`, then moved onto `part`.
    async fn staged(part: PathBuf, gate: std::sync::Arc<tokio::sync::Barrier>) -> Result<(), String> {
        let mut staging = part.clone().into_os_string();
        staging.push(".part");
        tokio::fs::write(&staging, b"compose").await.map_err(|e| e.to_string())?;
        gate.wait().await;
        tokio::fs::rename(&staging, &part).await.map_err(|e| e.to_string())
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods)]
    async fn two_first_downloads_at_once_both_end_with_the_binary() {
        // The Windows CI runner: parallel Ducky processes on one app data shared one `.part`
        // name; the second move found nothing ("cannot find the file specified").
        let root = std::env::temp_dir().join(format!("ducky-compose-race-{}", crate::api::uuid4()));
        let spec = row(Os::Linux, Arch::X64).unwrap();
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let (a, b) = tokio::join!(ensure_compose_in(&root, spec, |part| staged(part, gate.clone())), ensure_compose_in(&root, spec, |part| staged(part, gate.clone())));
        let target = binary_in(&root, spec);
        assert_eq!((a, b), (Ok(target.clone()), Ok(target.clone())));
        assert_eq!(std::fs::read(&target).unwrap(), b"compose");
        let left: Vec<_> = std::fs::read_dir(target.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, [target.file_name().unwrap().to_os_string()], "no part file stays");
        // A download that fails because another process installed the binary meanwhile.
        let _ = std::fs::remove_file(&target);
        let other = target.clone();
        let got = ensure_compose_in(&root, spec, |_| async move {
            std::fs::write(&other, b"theirs").unwrap();
            Err("The system cannot find the file specified. (os error 2)".to_string())
        })
        .await;
        assert_eq!(got, Ok(target.clone()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn each_compose_row_has_an_https_url_and_a_sha256_per_os_and_arch() {
        for os in [Os::Windows, Os::Linux] {
            for arch in [Arch::X64, Arch::Arm64] {
                let rows: Vec<&Manifest> = MANIFESTS.iter().filter(|spec| spec.os == os && spec.arch == arch).collect();
                assert_eq!(rows.len(), 1, "{os:?} {arch:?}");
                let spec = rows[0];
                assert!(spec.url.starts_with(&format!("https://github.com/docker/compose/releases/download/v{COMPOSE_VERSION}/")), "{}", spec.url);
                assert!(spec.sha256.len() == 64 && spec.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()));
                assert_eq!(spec.kind, Kind::File);
                assert_eq!(spec.version, COMPOSE_VERSION);
                assert_eq!(spec.check.ends_with(".exe"), os == Os::Windows);
            }
            // macOS runs Linux's build inside Lima.
            assert_eq!(row(Os::Macos, Arch::Arm64).map(|spec| spec.os), Some(Os::Linux));
        }
        let folders: std::collections::HashSet<&str> = MANIFESTS.iter().map(|spec| spec.folder).collect();
        assert_eq!(folders.len(), MANIFESTS.len(), "each build has its own folder");
        assert!(binary_in(Path::new("/tools/compose"), &MANIFESTS[0]).ends_with("compose-5.8.1-windows-x64/docker-compose.exe"));
        // Every place that keeps a copy names the version, so no other Ducky's is replaced.
        assert!(folders.iter().all(|folder| folder.starts_with(&format!("compose-{COMPOSE_VERSION}-"))));
        assert!(GUEST_BINARY.ends_with(&format!("docker-compose-{COMPOSE_VERSION}")) && GUEST_BEFORE.ends_with(&format!("docker-compose-{BEFORE}")));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn an_older_duckys_compose_serves_until_the_new_one_is_there() {
        let root = std::env::temp_dir().join(format!("ducky-compose-before-{}", crate::api::uuid4()));
        let put = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        };
        for spec in &MANIFESTS {
            assert_eq!(usable_in(&root, spec), None);
            let old = root.join(spec.folder.replace(COMPOSE_VERSION, "2.40.3")).join(spec.check);
            put(&old);
            assert_eq!(usable_in(&root, spec), Some(old.clone()));
            let new = binary_in(&root, spec);
            put(&new);
            assert_eq!(usable_in(&root, spec), Some(new));
            assert!(old.is_file(), "the older Ducky's own copy stays");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The guest's script with both, one and no binary: the new one wins, the old one serves.
    #[cfg(unix)]
    #[test]
    fn the_guest_runs_its_newest_compose() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("ducky-compose-guest-{}", crate::api::uuid4()));
        let dir = home.join(".local/share/uefn-ducky");
        std::fs::create_dir_all(&dir).unwrap();
        let put = |version: &str| {
            let path = dir.join(format!("docker-compose-{version}"));
            std::fs::write(&path, format!("#!/bin/sh\necho \"{version} $COMPOSE_EXPERIMENTAL_GIT_REMOTE $COMPOSE_EXPERIMENTAL_OCI_REMOTE $*\"\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let ask = || std::process::Command::new("sh").args(["-c", &guest_script(), "compose", "/", "ps", "-a"]).env("HOME", &home).output().unwrap();
        let none = ask();
        assert!(!none.status.success() && String::from_utf8_lossy(&none.stderr).contains(COMPOSE_VERSION), "{none:?}");
        for version in [BEFORE, COMPOSE_VERSION] {
            put(version);
            assert_eq!(String::from_utf8_lossy(&ask().stdout), format!("{version} false false ps -a\n"));
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn compose_loads_nothing_from_git_or_a_registry() {
        let base = vec![("compose_experimental_git_remote".to_string(), "true".to_string())];
        let pc = Route::Pc { binary: PathBuf::from("dc"), docker_host: "unix:///x.sock".into() };
        for (key, value) in LOCAL_ONLY {
            for run in [compose(&pc, &base, "", &strings(&["up"])), config(&pc, &base, "", &strings(&["config"]))] {
                let set: Vec<&str> = run.env.iter().filter(|(have, _)| have.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str()).collect();
                assert_eq!(set, [value], "{key}");
            }
            for route in [lima(), machine()] {
                let run = config(&route, &base, "/w", &strings(&["config"]));
                assert!(run.args.iter().any(|arg| arg.contains(&format!("{key}={value}"))), "{run:?}");
            }
        }
    }

    #[test]
    fn the_api_address_is_read_from_podman_not_guessed() {
        let inspect = r#"[{"Name":"uefn-ducky-1234abcd","ConnectionInfo":{"PodmanSocket":null,"PodmanPipe":{"Path":"\\\\.\\pipe\\podman-uefn-ducky-1234abcd"}}}]"#;
        let pipe = pipe_from_machine_inspect(inspect).unwrap();
        assert_eq!(pipe, r"\\.\pipe\podman-uefn-ducky-1234abcd");
        assert_eq!(npipe_host(&pipe), "npipe:////./pipe/podman-uefn-ducky-1234abcd");
        assert!(pipe_from_machine_inspect(r#"[{"ConnectionInfo":{"PodmanPipe":null}}]"#).is_err());
        assert!(pipe_from_machine_inspect("[]").is_err());

        let info = r#"{"host":{"remoteSocket":{"path":"/run/user/1000/podman/podman.sock","exists":true}}}"#;
        assert_eq!(host_from_info(info).unwrap(), "unix:///run/user/1000/podman/podman.sock");
        let prefixed = r#"{"host":{"remoteSocket":{"path":"unix:///run/user/7/podman/podman.sock","exists":true}}}"#;
        assert_eq!(host_from_info(prefixed).unwrap(), "unix:///run/user/7/podman/podman.sock");
        let down = r#"{"host":{"remoteSocket":{"path":"/run/user/1000/podman/podman.sock","exists":false}}}"#;
        assert!(host_from_info(down).unwrap_err().contains("not running"));
        assert!(host_from_info(r#"{"host":{}}"#).is_err());
        assert!(host_from_info("not json").is_err());

        // No default address anywhere in the code.
        let source = include_str!("compose.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        for guess in ["/run/user/", "podman-machine-default", "podman.sock\"", "tcp://"] {
            assert!(!code.contains(guess), "guessed address {guess}");
        }
    }

    #[test]
    fn compose_gets_duckys_environment_and_the_api_address() {
        let route = Route::Pc { binary: PathBuf::from("C:/tools/compose/docker-compose.exe"), docker_host: "npipe:////./pipe/podman-x".into() };
        let base = vec![("PATH".to_string(), "C:/bin".to_string()), ("docker_host".into(), "tcp://elsewhere:2375".into()), ("DOCKER_CONTEXT".into(), "other".into())];
        let run = compose(&route, &base, "", &strings(&["-p", "web", "up", "-d"]));
        assert_eq!(run.program, PathBuf::from("C:/tools/compose/docker-compose.exe"));
        assert_eq!(run.args, strings(&["-p", "web", "up", "-d"]));
        assert!(run.env.contains(&("PATH".into(), "C:/bin".into())));
        let hosts: Vec<&String> = run.env.iter().filter(|(key, _)| key.eq_ignore_ascii_case("DOCKER_HOST")).map(|(_, value)| value).collect();
        assert_eq!(hosts, vec!["npipe:////./pipe/podman-x"], "only Ducky's address, never an inherited one");
        assert!(!run.env.iter().any(|(key, _)| key == "DOCKER_CONTEXT"));
    }

    #[test]
    fn on_macos_compose_runs_inside_lima() {
        let base = vec![("PATH".to_string(), "/usr/bin".to_string())];
        let run = compose(&lima(), &base, "/Users/a/Library/UEFN-Ducky/sandboxes/c1/work/web", &strings(&["up", "-d"]));
        assert_eq!(run.program, PathBuf::from("/t/lima/bin/limactl"));
        assert_eq!(&run.args[..4], &strings(&["shell", "ducky", "env", "DOCKER_HOST=unix:///run/user/501/podman/podman.sock"]));
        assert_eq!(&run.args[4..6], &strings(&["sh", "-c"]));
        assert!(run.args[6].contains(GUEST_BINARY));
        assert_eq!(&run.args[7..], &strings(&["compose", "/Users/a/Library/UEFN-Ducky/sandboxes/c1/work/web", "up", "-d"]), "same folder path");
        assert!(run.env.contains(&("LIMA_HOME".into(), "/Users/a/.ducky-lima".into())));
        assert!(!run.env.iter().any(|(key, _)| key == "DOCKER_HOST"), "the address stays inside the VM");
    }

    #[test]
    fn a_silent_pipe_runs_compose_inside_the_machine() {
        assert_eq!(windows_side(false), Side::Machine);
        assert_eq!(windows_side(true), Side::Pc);
        let run = compose(&machine(), &[("SystemRoot".into(), r"C:\Windows".into())], "/mnt/ducky/c1/web", &strings(&["-f", "it's here.yml", "up"]));
        assert_eq!(run.program, PathBuf::from("podman.exe"));
        assert_eq!(&run.args[..3], &strings(&["machine", "ssh", "uefn-ducky-1234abcd"]));
        assert_eq!(run.args.len(), 4, "one quoted command for ssh");
        let command = &run.args[3];
        assert!(command.starts_with("'env' 'DOCKER_HOST=unix:///run/user/1000/podman/podman.sock' 'sh' '-c' "));
        assert!(command.ends_with(r"'compose' '/mnt/ducky/c1/web' '-f' 'it'\''s here.yml' 'up'"), "{command}");
        assert!(run.env.contains(&("HOME".into(), "C:/d/home".into())), "podman keeps its private profile");
        assert!(!run.env.iter().any(|(key, _)| key == "DOCKER_HOST"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_missing_pipe_does_not_answer() {
        assert!(!pipe_answers(r"\\.\pipe\uefn-ducky-no-such-pipe-7f3a").await);
    }

    #[test]
    fn each_guest_install_writes_its_own_part_file() {
        let script = guest_install();
        assert!(script.contains(r#"p="$f.$$.part""#) && script.contains(r#"mv -f "$p" "$f""#), "{script}");
        assert!(!script.contains(r#""$f.part""#), "one shared .part for every process: {script}");
    }

    /// Two installs at once into one HOME, as two backends on one VM run them: both succeed,
    /// the binary is whole and runnable, and no `.part` is left.
    #[cfg(unix)]
    #[test]
    fn two_guest_installs_at_once_both_succeed() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("ducky-compose-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let payload = home.join("payload");
        std::fs::write(&payload, vec![b'x'; 4 << 20]).unwrap();
        let installs: Vec<_> = (0..2)
            .map(|_| {
                std::process::Command::new("sh").args(["-c", &guest_install(), "compose", &(4 << 20).to_string()]).env("HOME", &home).stdin(std::fs::File::open(&payload).unwrap()).spawn().unwrap()
            })
            .collect();
        for mut install in installs {
            assert!(install.wait().unwrap().success());
        }
        let dir = home.join(".local/share/uefn-ducky");
        let binary = dir.join(GUEST_BINARY.rsplit('/').next().unwrap());
        assert_eq!(std::fs::metadata(&binary).unwrap().len(), 4 << 20);
        assert_eq!(std::fs::metadata(&binary).unwrap().permissions().mode() & 0o777, 0o755);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".part")).collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A connection that dropped while the binary was copied: the guest's `cat` saw the end of the
    /// file, half a binary was made runnable and stayed, and every stack failed from then on.
    #[cfg(unix)]
    #[test]
    fn half_a_binary_is_never_installed_and_one_that_is_there_is_replaced() {
        let home = std::env::temp_dir().join(format!("ducky-compose-half-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&home).unwrap();
        let (half, all) = (home.join("half"), home.join("all"));
        std::fs::write(&half, vec![b'x'; 1000]).unwrap();
        std::fs::write(&all, vec![b'x'; 4000]).unwrap();
        let sh = |script: String, size: &str, stdin: &Path| std::process::Command::new("sh").args(["-c", &script, "compose", size]).env("HOME", &home).stdin(std::fs::File::open(stdin).unwrap()).output().unwrap();
        let there = |size: &str| sh(guest_check(), size, &half).status.success();
        let dir = home.join(".local/share/uefn-ducky");
        let binary = dir.join(GUEST_BINARY.rsplit('/').next().unwrap());

        assert!(!there("4000") && !there(""), "nothing there yet");
        let refused = sh(guest_install(), "4000", &half);
        assert!(!refused.status.success());
        assert_eq!(String::from_utf8_lossy(&refused.stderr).trim(), "only a part of docker-compose arrived");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "neither the binary nor its part");

        // What an older Ducky left: runnable, but only half of it.
        assert!(sh(guest_install(), "1000", &half).status.success());
        assert!(!there("4000"), "it is copied again");
        assert!(there(""), "with no copy on this PC nobody can say");
        assert!(sh(guest_install(), "4000", &all).status.success());
        assert!(there("4000"));
        assert_eq!(std::fs::metadata(&binary).unwrap().len(), 4000);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn a_dropped_connection_is_made_again_and_a_real_answer_is_not_asked_twice() {
        let asked = std::cell::Cell::new(0);
        let nth = |good: usize, why: &'static str| {
            asked.set(asked.get() + 1);
            std::future::ready(if asked.get() == good { Ok(good) } else { Err(why.to_string()) })
        };
        let dropped = |why: &str| why.contains(SILENT);
        assert_eq!(once_more(Duration::ZERO, dropped, || nth(3, "limactl ended without a word (exit status: 255)")).await, Ok(3));
        asked.set(0);
        assert_eq!(once_more(Duration::ZERO, dropped, || nth(2, "limactl: no such machine")).await, Err("limactl: no such machine".to_string()));
        asked.set(0);
        assert!(once_more(Duration::ZERO, |_| true, || nth(9, "only a part arrived")).await.is_err());
        assert_eq!(asked.get(), GUEST_TRIES);
    }

    /// `sandbox_stack_up` answered "limactl: " and nobody could tell why.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_that_says_nothing_still_gets_a_reason() {
        let sh = |script: &'static str| async move { run(Path::new("sh"), &strings(&["-c", script]), &[], None, 20).await.unwrap_err() };
        assert_eq!(sh("exit 7").await, "sh ended without a word (exit status: 7)");
        assert!(sh("kill -9 $$").await.starts_with("sh ended without a word (signal: 9"));
        assert_eq!(sh("echo no such machine >&2; exit 1").await, "sh: no such machine");
    }

    #[test]
    fn config_runs_without_the_api_address() {
        let base = vec![("PATH".to_string(), "/usr/bin".to_string()), ("DOCKER_HOST".into(), "unix:///elsewhere.sock".into())];
        let pc = Route::Pc { binary: PathBuf::from("/tools/docker-compose"), docker_host: "unix:///x.sock".into() };
        for route in [pc, lima(), machine()] {
            let run = config(&route, &base, "/w", &strings(&["config", "--format", "json"]));
            assert!(!has_host(&run), "{route:?}: {run:?}");
            assert!(run.args.iter().any(|arg| arg.contains("config")));
        }
    }
}
