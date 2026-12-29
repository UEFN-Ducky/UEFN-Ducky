//! Lets VS Code and Cursor work inside a Linux sandbox, and opens a sandbox's folder in an
//! editor of this PC.
//!
//! An editor with remote SSH connects to a name such as `shop.ducky`. A marked block in the
//! person's SSH settings ([`block`]) makes the PC's `ssh` start `sandbox-connect <chat>`
//! ([`connect_main`]) instead of dialling: that program reaches the running Ducky through its
//! own local address (`engine_door::local`, this user only, never a walled program), and Ducky
//! starts `sshd -i` in the sandbox's box with the connection as its input and output. No port
//! is opened on the PC, in the VM or in the box.
//!
//! The editor's server, terminals, tasks and extensions then run in the box, as the box's own
//! user. Forwards reach ports inside the box only; the person's SSH agent, X11 and variables
//! are not passed. [`EDITOR_SETTINGS`] keeps the editors from lending the PC's Git sign-in; it
//! is a setting in the sandbox's own home, so it stops a leak by habit, not a program in the
//! sandbox that asks the editor for it.
#![allow(clippy::disallowed_methods)] // the file and engine calls run inside spawn_blocking or the command's own process

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::engine_door::{local, piped};
use super::panel::{refusal, unsupported};
use super::paths;
use super::vm::engine::{EngineCmd, Os};
use super::vm::{guest, shell};
use super::walls::level;
use crate::api::Api;

type Fields = Map<String, Value>;

/// The first word of the command `ssh` starts.
pub const WORD: &str = "sandbox-connect";
const NAME: &str = "ducky-ssh";
/// The box's login name; it stands for the box's own user.
const USER: &str = "ducky";
const IN_BOX: &str = "/etc/ducky-ssh";
const NOTE: &str = "The first connection may make this sandbox's box again: its files stay, programs installed in the box are gone.";

/// Off in a sandbox's editor server: each hands the PC's Git sign-in to `git` over there
/// (VS Code's `extensions/git/src/askpass.ts` and `extensions/github`; Cursor is built on it).
const EDITOR_SETTINGS: &str = r#"{"git.useIntegratedAskPass": false, "git.terminalAuthentication": false, "github.gitAuthentication": false}"#;

// ---------------------------------------------------------------- the person's SSH settings

fn marks(chat: &str) -> (String, String) {
    (format!("# >>> Ducky sandbox {chat} (made by Ducky; Remove in the Sandbox tab)"), format!("# <<< Ducky sandbox {chat}"))
}

/// The marked lines for one sandbox. `HostKeyAlias` ties the checked key to the sandbox, whatever its name.
fn block(chat: &str, host: &str, command: &str, folder: &Path) -> String {
    let (start, end) = marks(chat);
    // OpenSSH reads `/` on every OS; `%` starts one of its own words.
    let file = |name: &str| folder.join(name).to_string_lossy().replace('\\', "/").replace('%', "%%");
    [
        start,
        format!("Host {host}"),
        format!("  User {USER}"),
        format!("  ProxyCommand {command}"),
        format!("  IdentityFile \"{}\"", file("id_ed25519")),
        "  IdentitiesOnly yes".into(),
        "  IdentityAgent none".into(),
        format!("  HostKeyAlias ducky-{chat}"),
        format!("  UserKnownHostsFile \"{}\"", file(&format!("known-{chat}"))),
        "  StrictHostKeyChecking yes".into(),
        "  ForwardAgent no".into(),
        "  ForwardX11 no".into(),
        end,
    ]
    .join("\n")
}

/// Where `chat`'s block stands in `text`, its line end included. Err: only half of it is there.
fn find_block(text: &str, chat: &str) -> Result<Option<std::ops::Range<usize>>, String> {
    let (start, end) = marks(chat);
    // A byte order mark stands before the first line, not in it.
    let mut at = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    let (mut from, mut to) = (None, None);
    for line in text[at..].split_inclusive('\n') {
        let bare = line.trim_end();
        if from.is_none() && bare == start {
            from = Some(at);
        } else if from.is_some() && to.is_none() && bare == end {
            to = Some(at + line.len());
        }
        at += line.len();
    }
    match (from, to) {
        (None, _) => Ok(None),
        (Some(from), Some(to)) => Ok(Some(from..to)),
        (Some(_), None) => Err(format!("The end line of Ducky's block for this sandbox is missing in your SSH settings. Put back the line '{end}', or take the block out by hand.")),
    }
}

/// `text` with the block once, at the top: `ssh` takes the first value it finds, so a `Host *`
/// of the person can't put the agent back on for a sandbox.
fn with_block(text: &str, chat: &str, block: &str) -> Result<String, String> {
    let rest = without_block(text, chat)?;
    let (mark, rest) = rest.strip_prefix('\u{feff}').map_or(("", rest.as_str()), |rest| ("\u{feff}", rest));
    let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    Ok(format!("{mark}{}{end}{rest}", block.replace('\n', end)))
}

/// `text` without the block; every other byte as it was.
fn without_block(text: &str, chat: &str) -> Result<String, String> {
    Ok(match find_block(text, chat)? {
        Some(at) => format!("{}{}", &text[..at.start], &text[at.end..]),
        None => text.to_string(),
    })
}

/// Every name a `Host` line has.
fn hosts(text: &str) -> Vec<&str> {
    text.lines().map(str::trim).filter_map(|l| l.split_once(char::is_whitespace)).filter(|(key, _)| key.eq_ignore_ascii_case("host")).flat_map(|(_, names)| names.split_whitespace()).collect()
}

/// The sandbox's name: the one in its block, else its chat's title, free in the file.
fn host_for(text: &str, chat: &str, title: &str) -> String {
    if let Ok(Some(at)) = find_block(text, chat) {
        if let Some(host) = hosts(&text[at]).first() {
            return host.to_string();
        }
    }
    let mut slug = String::new();
    for c in title.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(30);
    let slug = slug.trim_end_matches('-');
    let slug = if slug.is_empty() { "sandbox" } else { slug };
    let taken = hosts(text);
    (1..).map(|n| if n == 1 { format!("{slug}.ducky") } else { format!("{slug}-{n}.ducky") }).find(|name| !taken.iter().any(|t| t.eq_ignore_ascii_case(name))).unwrap_or_default()
}

/// `ssh` runs this through the shell. The console program beside the backend when there is one
/// (Windows gives the windowless one no input), else this program in its backend role.
fn command_for(exe: &Path, console_there: bool, chat: &str) -> String {
    let console = exe.with_file_name(format!("Ducky-Sandbox-Exec{}", std::env::consts::EXE_SUFFIX));
    let own = exe.file_stem().is_some_and(|s| s.to_string_lossy().contains("Backend"));
    let (program, role) = if console_there { (console, "") } else { (exe.to_path_buf(), if own { "" } else { " --backend" }) };
    format!("\"{}\"{role} {WORD} {chat}", program.to_string_lossy().replace('%', "%%"))
}

fn command(chat: &str) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let console = exe.with_file_name(format!("Ducky-Sandbox-Exec{}", std::env::consts::EXE_SUFFIX));
    Ok(command_for(&exe, console.is_file(), chat))
}

fn settings_file() -> Result<PathBuf, String> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|h| !h.is_empty()).ok_or("This PC names no home folder.")?;
    Ok(PathBuf::from(home).join(".ssh").join("config"))
}

fn own_folder() -> PathBuf {
    crate::app_data_dir().join("ssh")
}

fn read_settings(file: &Path) -> Result<String, String> {
    match std::fs::read_to_string(file) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        // Never written over: a file that can't be read as text stays as it is.
        Err(e) => Err(format!("Your SSH settings ({}) can't be read: {e}", file.display())),
    }
}

/// Written beside and moved over, so a crash leaves the old file; a link is followed, not replaced.
fn write_settings(file: &Path, text: &str) -> Result<(), String> {
    let work = || -> std::io::Result<()> {
        if let Some(folder) = file.parent().filter(|f| !f.exists()) {
            std::fs::create_dir_all(folder)?;
            #[cfg(unix)]
            std::fs::set_permissions(folder, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        }
        let real = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        let next = real.with_file_name(format!("config.ducky-{}", std::process::id()));
        std::fs::write(&next, text)?;
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&real).map_or_else(|_| std::os::unix::fs::PermissionsExt::from_mode(0o600), |m| m.permissions());
            std::fs::set_permissions(&next, mode)?;
        }
        std::fs::rename(&next, &real).inspect_err(|_| drop(std::fs::remove_file(&next)))
    };
    work().map_err(|e| format!("Your SSH settings ({}) were not changed: {e}", file.display()))
}

// ---------------------------------------------------------------- in the box

/// `sshd`'s settings: one user, one key, no way out of the box.
fn server_settings() -> String {
    // The box's own variables, as its terminals have them; `sshd` sets PATH, HOME and TERM.
    let env: Vec<String> = shell::box_env(&[]).into_iter().filter(|(k, _)| !matches!(k.as_str(), "PATH" | "HOME" | "TERM")).map(|(k, v)| format!("{k}={v}")).collect();
    [
        format!("HostKey {IN_BOX}/host"),
        format!("AuthorizedKeysFile {IN_BOX}/keys"),
        format!("AllowUsers {USER}"),
        "AuthenticationMethods publickey".into(),
        "PasswordAuthentication no".into(),
        "KbdInteractiveAuthentication no".into(),
        "PermitRootLogin no".into(),
        "PermitEmptyPasswords no".into(),
        "AllowAgentForwarding no".into(),
        "AllowStreamLocalForwarding no".into(),
        "AllowTcpForwarding local".into(),
        "PermitOpen localhost:* 127.0.0.1:* [::1]:*".into(),
        "PermitListen none".into(),
        "GatewayPorts no".into(),
        "PermitTunnel no".into(),
        "X11Forwarding no".into(),
        "PermitUserEnvironment no".into(),
        "PidFile none".into(),
        "UseDNS no".into(),
        "MaxSessions 20".into(),
        format!("SetEnv {}", env.join(" ")),
        "Subsystem sftp internal-sftp".into(),
        String::new(),
    ]
    .join("\n")
}

/// What [`PREPARE`] says when the box has none.
const NO_SERVER: &str = "no ssh server";

/// As the box's root: the key, the settings and the login name, all where the sandbox's own
/// programs can't change them. `$1` the person's public key, `$2` the settings. Prints the
/// box's public host key.
const PREPARE: &str = r#"set -e
[ -x /usr/sbin/sshd ] || { echo 'no ssh server' >&2; exit 90; }
d=/etc/ducky-ssh
mkdir -p "$d" /run/sshd
chmod 755 "$d" /run/sshd
[ -f "$d/host" ] || ssh-keygen -q -t ed25519 -N '' -C ducky -f "$d/host"
printf '%s\n' "$1" > "$d/keys"
printf '%s' "$2" > "$d/config"
chmod 644 "$d/keys" "$d/config"
u=$(stat -c %u /proc/1); g=$(stat -c %g /proc/1)
[ "$u" != 0 ] || { echo 'the box runs as root' >&2; exit 91; }
grep -q '^ducky:' /etc/passwd || printf 'ducky:x:%s:%s::/sandbox/home:/bin/bash\n' "$u" "$g" >> /etc/passwd
cat "$d/host.pub""#;

/// As the box's user: the editors' machine settings, made once and then the person's own.
const EDITORS: &str = r#"for d in .vscode-server .cursor-server; do
f="/sandbox/home/$d/data/Machine/settings.json"
[ -e "$f" ] || { mkdir -p "${f%/*}" && printf '%s\n' "$1" > "$f"; }
done"#;

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|w| w.to_string()).collect()
}

/// `sshd` for one connection: `-i` serves its own input and output and listens nowhere.
fn server_args(container: &str) -> Vec<String> {
    words(&["exec", "-i", "-u", "0", container, "/usr/sbin/sshd", "-i", "-f", &format!("{IN_BOX}/config")])
}

fn quick(podman: &EngineCmd, args: &[String]) -> Result<String, String> {
    let out = super::vm::engine::run_limited(podman.command(args), Duration::from_secs(60)).map_err(|e| e.to_string())?;
    match out.stderr.trim() {
        _ if out.ok => Ok(out.stdout),
        said if said.contains(NO_SERVER) => Err("This sandbox's Linux box has no SSH server: it was made by an older Ducky. Choose its Linux system again, then connect.".into()),
        said => Err(format!("The sandbox's SSH server was not set up: {said}")),
    }
}

/// The person's key for sandboxes, made on this PC the first time; its public half.
fn own_key(folder: &Path) -> Result<String, String> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let key = folder.join("id_ed25519");
    let public = folder.join("id_ed25519.pub");
    if !key.is_file() || !public.is_file() {
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        for old in [&key, &public] {
            let _ = std::fs::remove_file(old);
        }
        let program = if cfg!(windows) { PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join(r"System32\OpenSSH\ssh-keygen.exe") } else { "ssh-keygen".into() };
        let mut command = std::process::Command::new(program);
        command.args(["-q", "-t", "ed25519", "-N", "", "-C", "ducky-sandboxes", "-f"]).arg(&key).stdin(std::process::Stdio::null());
        let made = super::vm::engine::no_window(&mut command).output().map_err(|e| format!("ssh-keygen did not start ({e}). Install the OpenSSH client."))?;
        if !made.status.success() {
            return Err(format!("The SSH key was not made: {}", String::from_utf8_lossy(&made.stderr).trim()));
        }
    }
    std::fs::read_to_string(&public).map(|k| k.trim().to_string()).map_err(|e| e.to_string())
}

/// A public key line as `known_hosts` has it; anything else the box printed is refused.
fn known_line(chat: &str, printed: &str) -> Result<String, String> {
    let line = printed.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or_default();
    let mut parts = line.split(' ');
    match (parts.next(), parts.next()) {
        (Some("ssh-ed25519"), Some(key)) if key.len() > 40 && key.chars().all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c)) => Ok(format!("ducky-{chat} ssh-ed25519 {key}\n")),
        _ => Err("The sandbox's SSH server gave no key.".into()),
    }
}

type Up = Option<Box<dyn std::any::Any + Send>>;

/// The box started and its server ready; the client and what keeps the VM up. Blocking.
fn prepare(chat: &str) -> Result<(EngineCmd, String, Up), String> {
    let root = paths::sandbox_dir(chat, false)?;
    let engine = super::vm::production_for(chat).ok_or(super::containers::NO_ENGINE)?;
    engine.wake().map_err(|e| e.to_string())?;
    let up = engine.hold();
    let until = std::time::Instant::now() + Duration::from_secs(10 * 60);
    let container = loop {
        match super::vm::start_box(chat, &root)? {
            guest::BoxReady::Ready(name) => break name,
            guest::BoxReady::SettingUp if std::time::Instant::now() < until => std::thread::sleep(Duration::from_secs(3)),
            guest::BoxReady::SettingUp => return Err(shell::SETTING_UP.into()),
        }
    };
    let podman = super::vm::box_podman(chat)?;
    let folder = own_folder();
    let key = own_key(&folder)?;
    let mut args = words(&["exec", "-u", "0", &container, "sh", "-c", PREPARE, "sh"]);
    args.extend([key, server_settings()]);
    let known = known_line(chat, &quick(&podman, &args)?)?;
    // Read over Ducky's own way into the box, so the first connection is checked too.
    std::fs::write(folder.join(format!("known-{chat}")), known).map_err(|e| e.to_string())?;
    // Only a convenience: the connection goes on without it.
    let _ = quick(&podman, &words(&["exec", &container, "sh", "-c", EDITORS, "sh", EDITOR_SETTINGS]));
    Ok((podman, container, up))
}

// ---------------------------------------------------------------- the connection

/// Is `chat` a sandbox the person set this up for?
fn set_up_for(chat: &str) -> Result<(), String> {
    paths::valid_conv(chat)?;
    let text = read_settings(&settings_file()?)?;
    if find_block(&text, chat)?.is_some() { Ok(()) } else { Err("SSH is not set up for this sandbox: do it in the Sandbox tab.".into()) }
}

/// One `ssh`: its line names the sandbox, `ok` or `no <why>` answers, then the bytes of both sides.
async fn serve_one(mut client: local::Stream) {
    let Ok(Ok(chat)) = tokio::time::timeout(Duration::from_secs(10), read_line(&mut client, 200)).await else { return };
    let ready = tokio::task::spawn_blocking(move || {
        set_up_for(&chat)?;
        let (podman, container, up) = prepare(&chat)?;
        Ok::<_, String>((podman, server_args(&container), up))
    });
    let ready = ready.await.unwrap_or_else(|e| Err(e.to_string()));
    match ready.and_then(|(podman, args, up)| piped(&podman, &args, up)) {
        Ok(mut server) => {
            if client.write_all(b"ok\n").await.is_ok() && client.flush().await.is_ok() {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            }
        }
        Err(why) => {
            let _ = client.write_all(format!("no {}\n", why.replace(['\r', '\n'], " ")).as_bytes()).await;
            let _ = client.flush().await;
        }
    }
}

/// One line, byte by byte: what follows it belongs to somebody else.
async fn read_line<R: tokio::io::AsyncRead + Unpin>(from: &mut R, most: usize) -> std::io::Result<String> {
    let mut line = Vec::new();
    loop {
        match from.read_u8().await? {
            b'\n' => return String::from_utf8(line).map_err(|_| std::io::ErrorKind::InvalidData.into()),
            _ if line.len() >= most => return Err(std::io::ErrorKind::InvalidData.into()),
            byte => line.push(byte),
        }
    }
}

/// `sandbox-connect <chat>`: what `ssh` starts. Standard output is the connection's alone, so
/// everything said goes to the error output.
pub fn connect_main(args: &[String]) -> u8 {
    let [chat] = args else {
        eprintln!("usage: {WORD} <sandbox>");
        return crate::cli::EXIT_USAGE;
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("ducky: {e}");
            return 1;
        }
    };
    let done = runtime.block_on(join(chat));
    // A read of standard input still waiting must not hold the program.
    runtime.shutdown_background();
    match done {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("ducky: {why}");
            1
        }
    }
}

async fn join(chat: &str) -> Result<(), String> {
    let mut ducky = local::connect(NAME).await.map_err(|e| format!("Ducky isn't running, or SSH is off in its Sandbox tab ({e})."))?;
    let lost = |e: std::io::Error| format!("Ducky closed the connection ({e}).");
    ducky.write_all(format!("{chat}\n").as_bytes()).await.map_err(lost)?;
    ducky.flush().await.map_err(lost)?;
    let answer = read_line(&mut ducky, 4000).await.map_err(lost)?;
    if answer != "ok" {
        return Err(answer.strip_prefix("no ").unwrap_or(&answer).to_string());
    }
    let (mut from, mut to) = tokio::io::split(ducky);
    let (mut input, mut output) = (tokio::io::stdin(), tokio::io::stdout());
    let send = async {
        let _ = tokio::io::copy(&mut input, &mut to).await;
        let _ = to.shutdown().await;
        std::future::pending::<()>().await;
    };
    tokio::select! {
        () = send => {}
        _ = copy_out(&mut from, &mut output) => {}
    }
    Ok(())
}

async fn copy_out<R: tokio::io::AsyncRead + Unpin, W: tokio::io::AsyncWrite + Unpin>(from: &mut R, to: &mut W) -> std::io::Result<()> {
    let mut buffer = vec![0u8; 32 * 1024];
    loop {
        let read = from.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        to.write_all(&buffer[..read]).await?;
        to.flush().await?;
    }
}

static OPEN: Mutex<Option<local::Serving>> = Mutex::new(None);

fn listen() -> Result<(), String> {
    let mut open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
    if !open.as_ref().is_some_and(local::Serving::alive) {
        *open = Some(local::serve(NAME, serve_one).map_err(|e| format!("Ducky's SSH address could not be opened: {e}"))?);
    }
    Ok(())
}

/// At Ducky's start: listen when the person set SSH up for any sandbox.
pub async fn at_start() {
    let any = tokio::task::spawn_blocking(|| settings_file().and_then(|f| read_settings(&f)).is_ok_and(|text| text.contains("# >>> Ducky sandbox ")));
    if any.await.unwrap_or(false) {
        let _ = listen();
    }
}

// ---------------------------------------------------------------- the editors on this PC

struct Editor {
    id: &'static str,
    name: &'static str,
    /// Under `%LOCALAPPDATA%\Programs` or `%ProgramFiles%`.
    windows: &'static str,
    linux: &'static str,
    /// Under `/Applications` or `~/Applications`: the app's own command, which opens a folder in
    /// the running app and ends.
    mac: &'static str,
}

static EDITORS_KNOWN: [Editor; 5] = [
    Editor { id: "vscode", name: "VS Code", windows: r"Microsoft VS Code\Code.exe", linux: "code", mac: "Visual Studio Code.app/Contents/Resources/app/bin/code" },
    Editor { id: "cursor", name: "Cursor", windows: r"cursor\Cursor.exe", linux: "cursor", mac: "Cursor.app/Contents/Resources/app/bin/cursor" },
    Editor { id: "windsurf", name: "Windsurf", windows: r"Windsurf\Windsurf.exe", linux: "windsurf", mac: "Windsurf.app/Contents/Resources/app/bin/windsurf" },
    Editor { id: "vscodium", name: "VSCodium", windows: r"VSCodium\VSCodium.exe", linux: "codium", mac: "VSCodium.app/Contents/Resources/app/bin/codium" },
    Editor { id: "zed", name: "Zed", windows: r"Zed\Zed.exe", linux: "zed", mac: "Zed.app/Contents/MacOS/cli" },
];

/// Each known editor found in `folders`, with its program. A Mac's folders hold apps and, from
/// PATH, the same commands as Linux: an app started from the Dock has a bare PATH.
fn editors_in(folders: &[PathBuf], os: Os) -> Vec<(&'static Editor, PathBuf)> {
    let names = |e: &'static Editor| match os {
        Os::Windows => vec![e.windows],
        Os::Linux => vec![e.linux],
        Os::MacOs => vec![e.mac, e.linux],
    };
    EDITORS_KNOWN.iter().filter_map(|e| names(e).iter().find_map(|name| folders.iter().map(|f| f.join(name)).find(|p| p.is_file())).map(|p| (e, p))).collect()
}

fn editors() -> Vec<(&'static Editor, PathBuf)> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let folders: Vec<PathBuf> = if cfg!(windows) {
        let programs = var("LOCALAPPDATA").map(|l| PathBuf::from(l).join("Programs"));
        programs.into_iter().chain(var("ProgramFiles").map(PathBuf::from)).collect()
    } else {
        let apps = cfg!(target_os = "macos").then(|| var("HOME").map(|home| PathBuf::from(home).join("Applications")).into_iter().chain([PathBuf::from("/Applications")]));
        let on_path = var("PATH").map(|p| std::env::split_paths(&p).filter(|f| f.is_absolute()).collect::<Vec<_>>()).unwrap_or_default();
        apps.into_iter().flatten().chain(on_path).collect()
    };
    editors_in(&folders, Os::current())
}

/// Start `program` on `folder` and leave it be: no shell reads the folder's name.
fn start(program: &Path, folder: &Path) -> Result<(), String> {
    use std::process::Stdio;
    let mut command = std::process::Command::new(program);
    command.arg(folder).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // Set by an app that runs inside another Electron or AppImage program; it breaks these.
    for name in ["ELECTRON_RUN_AS_NODE", "LD_LIBRARY_PATH"] {
        command.env_remove(name);
    }
    command.spawn().map(drop).map_err(|e| format!("{} did not start: {e}", program.display()))
}

// ---------------------------------------------------------------- the tab's calls

/// Does this sandbox run as a Linux box? One on the PC's own walls has no inside to connect to.
fn linux_box(chat: &str) -> bool {
    match level::level_for(chat) {
        level::Level::Vm => true,
        level::Level::Native(_) => !level::chosen_os(chat).is_empty(),
        _ => false,
    }
}

/// One change of the file at a time.
static CHANGE: Mutex<()> = Mutex::new(());

/// Blocking. `action` as in [`tab`].
fn answer(chat: &str, title: &str, action: &str) -> Result<Value, String> {
    let work = paths::sandbox_dir(chat, false)?.join("work");
    if !work.is_dir() {
        return Err("This chat has no sandbox yet.".into());
    }
    let found = editors();
    if action == "folder" {
        let opener = if cfg!(windows) { "explorer.exe" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        start(Path::new(opener), &work)?;
    } else if let Some(id) = action.strip_prefix("open:") {
        let (_, program) = found.iter().find(|(e, _)| e.id == id).ok_or_else(|| format!("The editor '{id}' was not found on this PC."))?;
        start(program, &work)?;
    }
    let mut out = json!({"ok": true, "path": work.to_string_lossy(), "editors": found.iter().map(|(e, _)| json!({"id": e.id, "name": e.name})).collect::<Vec<_>>(), "ssh": null});
    let boxed = linux_box(chat);
    let changes = matches!(action, "add" | "remove");
    // A block is always removable, also when the sandbox went back to the PC's own walls.
    if !boxed && action != "remove" {
        return if changes { Err("Only a sandbox that runs Linux can be opened over SSH. Choose a Linux system for it, or open its folder.".into()) } else { Ok(out) };
    }
    let file = settings_file()?;
    let _one = CHANGE.lock().unwrap_or_else(|p| p.into_inner());
    let mut text = read_settings(&file)?;
    let host = host_for(&text, chat, title);
    let lines = block(chat, &host, &command(chat)?, &own_folder());
    if changes {
        let next = if action == "add" { with_block(&text, chat, &lines)? } else { without_block(&text, chat)? };
        if next != text {
            write_settings(&file, &next)?;
        }
        text = next;
        if action == "remove" {
            let _ = std::fs::remove_file(own_folder().join(format!("known-{chat}")));
        }
    }
    if boxed {
        out["ssh"] = json!({"host": host, "added": find_block(&text, chat)?.is_some(), "block": lines, "file": file.to_string_lossy(), "note": NOTE});
    }
    Ok(out)
}

/// The tab's calls; `name` is the panel method. Actions: `status`, `open:<editor>`, `folder`,
/// `add` and `remove` (the block in the person's SSH settings).
pub async fn tab(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if name != "sandbox_ssh_door" {
        return unsupported(name);
    }
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let action = text("action");
    if !matches!(action.as_str(), "status" | "folder" | "add" | "remove") && !action.starts_with("open:") {
        return refusal("invalid", format!("'{action}' is not status, open:<editor>, folder, add or remove."), None);
    }
    let chat = match paths::valid_conv(&text("chat_id")) {
        Ok(chat) => chat,
        Err(error) => return refusal("invalid", error, None),
    };
    let title = super::chat_title(&api, &chat).await;
    let adds = action == "add";
    let done = tokio::task::spawn_blocking(move || answer(&chat, &title, &action)).await.unwrap_or_else(|e| Err(e.to_string()));
    match done {
        Ok(out) if adds => listen().map_or_else(|error| refusal("unknown", error, None), |()| out),
        Ok(out) => out,
        Err(error) => refusal("unknown", error, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(chat: &str) -> String {
        block(chat, "shop.ducky", &command_for(Path::new("/opt/ducky/Ducky-Backend"), false, chat), Path::new("/data/ssh"))
    }

    #[test]
    fn no_port_is_opened() {
        let args = server_args("ducky-c1");
        assert_eq!(args, ["exec", "-i", "-u", "0", "ducky-c1", "/usr/sbin/sshd", "-i", "-f", "/etc/ducky-ssh/config"]);
        let (server, client) = (server_settings(), lines("c1"));
        for word in ["\nPort ", "\nListenAddress", "PermitListen any"] {
            assert!(!server.contains(word), "{word}");
        }
        assert!(client.contains("ProxyCommand \"/opt/ducky/Ducky-Backend\" sandbox-connect c1"));
        assert!(!client.contains("HostName") && !client.contains("Port "));
        assert!(!PREPARE.contains("sshd -"), "no server is left running");
        assert!(PREPARE.contains(NO_SERVER));
    }

    #[test]
    fn another_user_is_refused() {
        use super::local::{allowed, Peer};
        assert!(allowed(Peer { same_user: Some(false), walled: Some(false) }).is_err());
        assert!(allowed(Peer { same_user: Some(true), walled: Some(true) }).is_err(), "nor a program in a sandbox");
        let server = server_settings();
        for line in ["AllowUsers ducky", "AuthenticationMethods publickey", "PasswordAuthentication no", "KbdInteractiveAuthentication no", "PermitRootLogin no", "AuthorizedKeysFile /etc/ducky-ssh/keys"] {
            assert!(server.lines().any(|l| l == line), "{line}");
        }
        let client = lines("c1");
        assert!(client.contains("StrictHostKeyChecking yes") && client.contains("HostKeyAlias ducky-c1") && client.contains("known-c1"));
    }

    #[test]
    fn the_block_is_added_once_and_removed_whole() {
        for theirs in ["", "Host *\n  ForwardAgent yes\n", "Host a\r\n  User b\r\n", "\u{feff}Host a\n", "Host a\n  User b"] {
            let once = with_block(theirs, "c1", &lines("c1")).unwrap();
            let twice = with_block(&once, "c1", &lines("c1")).unwrap();
            assert_eq!(once, twice, "{theirs:?}");
            assert_eq!(once.matches("Host shop.ducky").count(), 1);
            assert_eq!(without_block(&twice, "c1").unwrap(), theirs, "every other byte stays");
            // Another sandbox's block is left alone.
            let both = with_block(&once, "c2", &lines("c2")).unwrap();
            assert_eq!(without_block(&both, "c2").unwrap(), once);
        }
        let ours_first = with_block("Host *\n  ForwardAgent yes\n", "c1", &lines("c1")).unwrap();
        assert!(ours_first.find("ForwardAgent no") < ours_first.find("ForwardAgent yes"));
        let half = lines("c1").replace(&marks("c1").1, "") + "\nHost a\n";
        assert!(without_block(&half, "c1").is_err() && with_block(&half, "c1", &lines("c1")).is_err(), "a damaged block takes nothing with it");
    }

    #[test]
    fn a_forward_out_of_the_sandbox_is_refused() {
        let server = server_settings();
        for line in [
            "AllowTcpForwarding local",
            "PermitOpen localhost:* 127.0.0.1:* [::1]:*",
            "PermitListen none",
            "GatewayPorts no",
            "PermitTunnel no",
            "AllowAgentForwarding no",
            "AllowStreamLocalForwarding no",
            "X11Forwarding no",
        ] {
            assert!(server.lines().any(|l| l == line), "{line}");
        }
        assert!(lines("c1").contains("ForwardAgent no") && lines("c1").contains("IdentityAgent none"));
    }

    #[test]
    fn the_name_comes_from_the_title_and_stays() {
        assert_eq!(host_for("", "c1", "My Shop!"), "my-shop.ducky");
        assert_eq!(host_for("Host shop.ducky other\n", "c1", "Shop"), "shop-2.ducky");
        assert_eq!(host_for("", "c1", "店"), "sandbox.ducky");
        let text = with_block("", "c1", &lines("c1")).unwrap();
        assert_eq!(host_for(&text, "c1", "Renamed"), "shop.ducky", "a new title keeps the name the editor knows");
    }

    #[test]
    fn the_command_fits_each_program() {
        let exe = Path::new("/opt/100% ducky/UEFN-Ducky");
        assert_eq!(command_for(exe, false, "c1"), "\"/opt/100%% ducky/UEFN-Ducky\" --backend sandbox-connect c1");
        assert!(command_for(exe, true, "c1").contains("Ducky-Sandbox-Exec") && !command_for(exe, true, "c1").contains("--backend"));
    }

    #[test]
    fn only_a_real_host_key_is_kept() {
        // In two parts: the security check takes the whole text for a real key.
        let key = ["AAAAC3NzaC1lZDI1NTE5AAAA", "IB3qZkzXq0m2o1l2J8v3t4y5u6i7o8p9a0s1d2f3g4h5"].concat();
        assert_eq!(known_line("c1", &format!("ssh-ed25519 {key} ducky\n")).unwrap(), format!("ducky-c1 ssh-ed25519 {key}\n"));
        for bad in ["", "ssh-ed25519", "* ssh-ed25519 x", &format!("ssh-ed25519 {key}\\nother")] {
            assert!(known_line("c1", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn editors_never_lend_the_git_sign_in() {
        let settings: Value = serde_json::from_str(EDITOR_SETTINGS).unwrap();
        for key in ["git.useIntegratedAskPass", "git.terminalAuthentication", "github.gitAuthentication"] {
            assert_eq!(settings[key], false, "{key}");
        }
        assert!(EDITORS.contains(".vscode-server") && EDITORS.contains(".cursor-server"));
    }

    #[test]
    fn only_editors_that_are_there_are_offered() {
        let folder = std::env::temp_dir().join(format!("ducky-editors-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let found = |os: Os| editors_in(std::slice::from_ref(&folder), os).into_iter().map(|(e, at)| (e.name, at)).collect::<Vec<_>>();
        assert!([Os::Windows, Os::Linux, Os::MacOs].into_iter().all(|os| found(os).is_empty()));
        std::fs::write(folder.join("cursor"), "").unwrap();
        assert_eq!(found(Os::Linux), [("Cursor", folder.join("cursor"))]);
        assert_eq!(found(Os::MacOs), [("Cursor", folder.join("cursor"))], "a Mac's command on PATH counts too");
        // An app is found by its own command, and before the one on PATH.
        for e in &EDITORS_KNOWN {
            assert!(e.mac.contains(".app/Contents/"), "{}", e.name);
            std::fs::create_dir_all(folder.join(e.mac).parent().unwrap()).unwrap();
            std::fs::write(folder.join(e.mac), "").unwrap();
        }
        assert_eq!(found(Os::MacOs), EDITORS_KNOWN.iter().map(|e| (e.name, folder.join(e.mac))).collect::<Vec<_>>());
        assert_eq!(found(Os::Linux).len(), 1);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[tokio::test]
    async fn a_line_is_read_and_nothing_after_it() {
        let mut from = &b"c1\nSSH-2.0"[..];
        assert_eq!(read_line(&mut from, 10).await.unwrap(), "c1");
        assert_eq!(from, b"SSH-2.0");
        assert!(read_line(&mut &b"aaaaaaaaaaaaaaaa\n"[..], 4).await.is_err());
    }
}
