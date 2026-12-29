//! Lets the person's own WSL distros use Ducky's engine (off until turned on).
//!
//! A link is one small relay ([`RELAY`]) that Ducky runs inside the chosen distro, as that
//! distro's own user. It listens on a socket in the user's home folder: each distro has its own
//! disk, so no other distro sees it (`/mnt/wsl` and `/run/user` can be shared between distros
//! and are never used). Every connection comes back to Ducky over the relay's stdin and stdout,
//! and Ducky passes it to its engine's pipe on this PC, or through Podman's own connection when
//! that pipe is not there. A link is only called one after the engine answered. It lasts until the person unlinks
//! it, the distro stops or Ducky closes; the relay then removes its socket.
//!
//! Ducky reads the first request of each connection and asks both ends to close after it, so
//! every request is looked at: what a distro makes is labelled as the person's, and a folder
//! the engine can't see is answered with a sentence instead of an empty mount.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Mutex, OnceCell, Semaphore};

use super::panel::refusal;
use super::vm::{compose, engine, paths as vm_paths, windows};
use super::{platform_notice, wsl};
use crate::api::Api;

type Fields = Map<String, Value>;

/// On everything a linked distro makes; its value is the distro's name. Never `ducky.chat`:
/// the chats' lists and budgets go by that one.
const PERSON_LABEL: &str = "ducky.person";

// ---- the person's distros ----

/// Lists every distro with its WSL version; starts none.
const LIST_ARGS: [&str; 2] = ["--list", "--verbose"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Distro {
    name: String,
    running: bool,
}

/// Ducky's own machines, Docker Desktop's: not the person's distros.
fn not_the_persons(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("podman-uefn-ducky") || name.starts_with("docker-desktop")
}

/// The person's WSL 2 distros in a `wsl -l -v` answer. The header and the state column are in
/// Windows' language, so a row is known by its version number, and `running` (the names from
/// `wsl -l --running`) says which ones run.
fn distros_from(said: &str, running: &[String]) -> Vec<Distro> {
    said.lines()
        .filter_map(|line| {
            let words: Vec<&str> = line.trim().trim_start_matches('*').split_whitespace().collect();
            let (name, version) = (words.first()?, words.last()?);
            if words.len() < 3 || *version != "2" || not_the_persons(name) {
                return None;
            }
            Some(Distro { name: name.to_string(), running: running.iter().any(|one| one == name) })
        })
        .collect()
}

/// `sh` in one distro: this starts a stopped one, so only [`to_ask`] picks who gets it.
fn shell_args(distro: &str) -> [&str; 5] {
    ["--distribution", distro, "--exec", "sh", "-s"]
}

/// The distros that may be asked for their programs: running ones only.
fn to_ask(distros: &[Distro]) -> Vec<&str> {
    distros.iter().filter(|distro| distro.running).map(|distro| distro.name.as_str()).collect()
}

const WHICH_TOOLS: &str = "for t in docker podman; do command -v \"$t\" >/dev/null 2>&1 && echo \"$t\"; done; true\n";

fn wsl_command<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(wsl::wsl_exe());
    engine::no_window(command.as_std_mut());
    command.args(args).env("WSL_UTF8", "1").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    command
}

/// `wsl <args>` with `input` on its stdin: its stdout, None when it failed or took over 20 s.
async fn wsl_says(args: &[&str], input: &str) -> Option<String> {
    let run = async {
        let mut child = wsl_command(args).spawn().ok()?;
        let mut stdin = child.stdin.take()?;
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.shutdown().await;
        drop(stdin);
        let out = child.wait_with_output().await.ok()?;
        // Where WSL_UTF8 didn't take, wsl.exe writes UTF-16LE: without its NULs it reads.
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).replace(['\0', '\u{feff}'], ""))
    };
    tokio::time::timeout(Duration::from_secs(20), run).await.ok().flatten()
}

async fn distros() -> Vec<Distro> {
    let Some(said) = wsl_says(&LIST_ARGS, "").await else { return Vec::new() };
    distros_from(&said, &wsl::running_distros().await)
}

async fn list() -> Value {
    let found = distros().await;
    let mut tools: HashMap<String, Vec<String>> = HashMap::new();
    for name in to_ask(&found) {
        if let Some(said) = wsl_says(&shell_args(name), WHICH_TOOLS).await {
            tools.insert(name.to_string(), said.split_whitespace().map(String::from).collect());
        }
    }
    let mut links = LINKS.lock().await;
    // A relay that ended (its distro was stopped) is no link any more.
    links.retain(|_, link| !link.task.is_finished());
    let rows: Vec<Value> = found
        .iter()
        .map(|distro| {
            let link = links.get(&distro.name);
            json!({
                "name": distro.name,
                "running": distro.running,
                // null: not running, so not asked.
                "tools": tools.get(&distro.name),
                "linked": link.is_some(),
                "line": link.map(|link| shell_line(&link.socket)),
            })
        })
        .collect();
    json!({"ok": true, "distros": rows})
}

// ---- the relay inside the distro ----

/// Runs in the distro as its own user, on the Python every Ubuntu and Debian brings. One frame:
/// connection id (4 bytes), kind, length (4 bytes), data. `R`: ready, the socket's path; `O`: a
/// program connected; `D`: data; `A`: one `D` was taken; `E`: that side ended. At most
/// [`WINDOW`] `D` frames of a connection are under way, so a program that stops reading
/// (`docker logs | less`) holds up only itself.
const RELAY: &str = r#"
import os,queue,signal,socket,stat,struct,sys,threading
I=sys.stdin.buffer;O=sys.stdout.buffer;L=threading.Lock();C={}
signal.signal(signal.SIGHUP,signal.SIG_IGN)
def send(i,k,d=b''):
    with L:
        O.write(struct.pack('>IcI',i,k,len(d))+d);O.flush()
def want(n):
    d=I.read(n)
    if len(d)<n: raise EOFError
    return d
os.umask(0o077)
home=os.path.join(os.path.expanduser('~'),'.uefn-ducky')
path=os.path.join(home,'@NAME@.sock')
def clean():
    try:
        if stat.S_ISSOCK(os.lstat(path).st_mode): os.unlink(path)
    except OSError: pass
    try: os.rmdir(home)
    except OSError: pass
os.makedirs(home,0o700,exist_ok=True)
if os.path.islink(home) or os.stat(home).st_uid!=os.getuid(): sys.exit(home+' is not your own folder')
os.chmod(home,0o700)
clean();os.makedirs(home,0o700,exist_ok=True)
s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
s.bind(path);os.chmod(path,0o600);s.listen(64)
def up(i,c,q,w):
    try:
        while True:
            w.acquire()
            d=c.recv(32768)
            if not d: break
            send(i,b'D',d)
    except OSError: pass
    send(i,b'E')
def down(i,c,q,w):
    while True:
        d=q.get()
        if d is None: break
        try: c.sendall(d)
        except OSError: pass
        send(i,b'A')
    C.pop(i,None)
    try: c.shutdown(socket.SHUT_RDWR)
    except OSError: pass
    w.release()
def accept():
    i=0
    while True:
        c,_=s.accept();i+=1
        t=(i,c,queue.Queue(),threading.Semaphore(16));C[i]=t
        send(i,b'O')
        for f in (up,down): threading.Thread(target=f,args=t,daemon=True).start()
send(0,b'R',path.encode())
threading.Thread(target=accept,daemon=True).start()
try:
    while True:
        i,k,n=struct.unpack('>IcI',want(9));d=want(n);t=C.get(i)
        if not t: continue
        if k==b'D': t[2].put(d)
        elif k==b'E': t[2].put(None)
        elif k==b'A': t[3].release()
except EOFError: pass
finally:
    clean();os._exit(0)
"#;

/// `D` frames under way per connection and direction; the relay's semaphore has the same number.
const WINDOW: usize = 16;
const CHUNK: usize = 32 * 1024;
const LARGEST_FRAME: u32 = 1024 * 1024;

fn relay_script(machine: &str) -> String {
    RELAY.replace("@NAME@", machine)
}

/// Python reads its program from stdin (`length` bytes), so nothing of it is quoted twice on
/// the way through wsl.exe; the frames follow on the same stdin.
fn loader(length: usize) -> String {
    format!("import sys;exec(sys.stdin.buffer.read({length}))")
}

fn relay_args(distro: &str, length: usize) -> Vec<String> {
    ["--distribution", distro, "--cd", "~", "--exec", "python3", "-u", "-c"].map(String::from).into_iter().chain([loader(length)]).collect()
}

fn frame(id: u32, kind: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(9 + data.len());
    out.extend(id.to_be_bytes());
    out.push(kind);
    out.extend((data.len() as u32).to_be_bytes());
    out.extend(data);
    out
}

async fn read_frame(from: &mut (impl AsyncRead + Unpin)) -> Option<(u32, u8, Vec<u8>)> {
    let mut head = [0u8; 9];
    from.read_exact(&mut head).await.ok()?;
    let id = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let length = u32::from_be_bytes([head[5], head[6], head[7], head[8]]);
    if length > LARGEST_FRAME {
        return None;
    }
    let mut data = vec![0u8; length as usize];
    from.read_exact(&mut data).await.ok()?;
    Some((id, head[4], data))
}

/// The line a shell in the distro needs. Shown to copy: Ducky writes it into no file.
fn shell_line(socket: &str) -> String {
    let host = format!("unix://{socket}");
    let plain = host.chars().all(|c| c.is_ascii_alphanumeric() || "/:._-".contains(c));
    format!("export DOCKER_HOST={}", if plain { host } else { wsl::quote(&host) })
}

/// Why the relay didn't start, in the person's words.
fn relay_error(distro: &str, said: &str) -> (String, &'static str) {
    let low = said.to_lowercase();
    if low.contains("python3") && (low.contains("not found") || low.contains("no such file")) {
        return (format!("{distro} has no python3, which the link needs."), "Install it there (Ubuntu and Debian: sudo apt install python3), then link again.");
    }
    let last = said.lines().rev().map(str::trim).find(|line| !line.is_empty()).unwrap_or("it gave no reason");
    (format!("The link could not start in {distro}: {last}"), "Open the distro once to check that it starts, then link again.")
}

// ---- the engine ----

/// Where a distro's connections go; a fake in tests.
trait Engine: Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + Send + Unpin;
    /// The engine's API, started when it sleeps, and what keeps it up meanwhile.
    fn open(&self) -> impl Future<Output = Result<(Self::Stream, Option<Hold>), String>> + Send;
    /// Is this path there in the engine's machine?
    fn sees(&self, path: &str) -> impl Future<Output = Result<bool, String>> + Send;
}

/// Keeps the engine's machine up while it lives.
type Hold = Box<dyn std::any::Any + Send>;

/// Ducky's own machine, through its pipe on this PC.
#[derive(Default)]
struct DuckysEngine {
    pipe: OnceCell<String>,
}

trait Both: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Both for T {}
/// The machine's pipe, or Podman's connection ([`windows::api_stdio`]).
type EngineStream = Box<dyn Both>;

#[cfg(windows)]
async fn open_pipe(pipe: &str) -> Result<EngineStream, String> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let mut tries = 0;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(pipe) {
            Ok(stream) => return Ok(Box::new(stream)),
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && tries < 100 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(format!("Ducky's container engine does not answer ({error}).")),
        }
    }
}

#[cfg(not(windows))]
async fn open_pipe(_pipe: &str) -> Result<EngineStream, String> {
    Err(wsl::NOT_WINDOWS.into())
}

impl Engine for DuckysEngine {
    type Stream = EngineStream;

    async fn open(&self) -> Result<(EngineStream, Option<Hold>), String> {
        // The person's distro is no chat's: it talks to the shared machine.
        let vm = engine::global();
        let hold: Hold = Box::new(vm.hold());
        let ready = Arc::clone(vm);
        tokio::task::spawn_blocking(move || ready.ensure_ready_for_job(Duration::from_secs(90), &|| true))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let pipe = self
            .pipe
            .get_or_try_init(|| async { compose::pipe_from_machine_inspect(&windows::podman_cmd(&["machine", "inspect", vm.machine()]).await?) })
            .await?;
        let no_pipe = match open_pipe(pipe).await {
            Ok(stream) => return Ok((stream, Some(hold))),
            Err(why) => why,
        };
        // The pipe is a helper's beside the machine: gone, the machine still answers Podman.
        let mut podman = windows::api_stdio().await.map_err(|why| format!("{no_pipe} {why}"))?;
        let (Some(read), Some(write)) = (podman.stdout.take(), podman.stdin.take()) else { return Err(no_pipe) };
        let hold: Hold = Box::new((hold, podman));
        Ok((Box::new(tokio::io::join(read, write)), Some(hold)))
    }

    async fn sees(&self, path: &str) -> Result<bool, String> {
        // `podman machine ssh` joins its arguments into one remote command line: quoted once more.
        let script = wsl::quote(&format!("if [ -e {} ]; then echo ducky-there; else echo ducky-absent; fi", wsl::quote(path)));
        let said = windows::podman_cmd(&["machine", "ssh", engine::global().machine(), "sh", "-c", &script]).await?;
        Ok(said.contains("ducky-there"))
    }
}

/// The engine answered one `_ping`; else why not.
async fn pinged(engine: &impl Engine) -> Result<(), String> {
    let ask = async {
        let (mut stream, _hold) = engine.open().await?;
        stream.write_all(b"GET /_ping HTTP/1.1\r\nHost: d\r\nConnection: close\r\n\r\n").await.map_err(|error| error.to_string())?;
        let (mut head, mut part) = (Vec::new(), [0u8; 256]);
        while !head.windows(2).any(|two| two == b"\r\n") {
            match stream.read(&mut part).await {
                Ok(length @ 1..) => head.extend(&part[..length]),
                _ => break,
            }
        }
        let line = String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_string();
        if line.starts_with("HTTP/1.") && line.split(' ').nth(1) == Some("200") { Ok(()) } else { Err("Ducky's container engine did not answer.".to_string()) }
    };
    tokio::time::timeout(Duration::from_secs(120), ask).await.unwrap_or_else(|_| Err("Ducky's container engine did not answer in time.".into()))
}

// ---- one request ----

const LARGEST_HEAD: usize = 64 * 1024;
const LARGEST_CREATE: usize = 4 * 1024 * 1024;

struct Head {
    /// `POST /v1.47/containers/create?name=web HTTP/1.1`
    line: String,
    headers: Vec<(String, String)>,
    /// Where the body starts.
    end: usize,
}

impl Head {
    /// None: not all here yet. Err: not HTTP.
    fn read(bytes: &[u8]) -> Result<Option<Head>, String> {
        let Some(at) = bytes.windows(4).position(|four| four == b"\r\n\r\n") else {
            return if bytes.len() > LARGEST_HEAD { Err("The request's headers are too long.".into()) } else { Ok(None) };
        };
        let text = std::str::from_utf8(&bytes[..at]).map_err(|_| "This is not an HTTP request.".to_string())?;
        let mut lines = text.split("\r\n");
        let line = lines.next().unwrap_or_default().to_string();
        if line.split(' ').count() != 3 {
            return Err("This is not an HTTP request.".into());
        }
        let headers = lines.filter_map(|line| line.split_once(':')).map(|(key, value)| (key.trim().to_string(), value.trim().to_string())).collect();
        Ok(Some(Head { line, headers, end: at + 4 }))
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.headers.iter().find(|(have, _)| have.eq_ignore_ascii_case(key)).map(|(_, value)| value.as_str())
    }

    /// Makes a container, a volume or a network: Docker's calls and Podman's own (`/libpod/…`).
    fn makes(&self) -> bool {
        let mut words = self.line.split(' ');
        let post = words.next() == Some("POST");
        let path = words.next().unwrap_or_default().split('?').next().unwrap_or_default();
        post && ["/containers/create", "/volumes/create", "/networks/create"].iter().any(|end| path.ends_with(end))
    }

    /// The head as the engine gets it: one request per connection, unless the connection turns
    /// into a stream (`attach`, `exec`). `body`: the new body's length.
    fn write(&self, body: Option<usize>) -> Vec<u8> {
        let stream = self.get("Upgrade").is_some();
        let mut out = format!("{}\r\n", self.line);
        for (key, value) in &self.headers {
            let is = |name: &str| key.eq_ignore_ascii_case(name);
            if (is("Connection") && !stream) || (body.is_some() && (is("Content-Length") || is("Transfer-Encoding") || is("Expect"))) {
                continue;
            }
            out.push_str(&format!("{key}: {value}\r\n"));
        }
        if !stream {
            out.push_str("Connection: close\r\n");
        }
        if let Some(length) = body {
            out.push_str(&format!("Content-Length: {length}\r\n"));
        }
        out.push_str("\r\n");
        out.into_bytes()
    }
}

/// A chunked body once all of it is here.
fn unchunked(mut bytes: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::new();
    loop {
        let Some(at) = bytes.windows(2).position(|two| two == b"\r\n") else { return Ok(None) };
        let size = std::str::from_utf8(&bytes[..at]).ok().and_then(|line| usize::from_str_radix(line.split(';').next()?.trim(), 16).ok());
        let size = size.filter(|size| *size <= LARGEST_CREATE).ok_or("The request's body can't be read.")?;
        if size == 0 {
            return Ok(Some(out));
        }
        let (start, end) = (at + 2, at + 2 + size);
        if bytes.len() < end + 2 {
            return Ok(None);
        }
        out.extend(&bytes[start..end]);
        bytes = &bytes[end + 2..];
    }
}

/// The body after `head` in `bytes` once all of it is here.
fn whole_body(head: &Head, bytes: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let bytes = &bytes[head.end..];
    let body = if head.get("Transfer-Encoding").is_some_and(|how| how.eq_ignore_ascii_case("chunked")) {
        unchunked(bytes)?
    } else {
        let length: usize = head.get("Content-Length").unwrap_or("0").parse().map_err(|_| "The request's length can't be read.")?;
        if length > LARGEST_CREATE {
            return Err("The request is too large.".into());
        }
        bytes.get(..length).map(<[u8]>::to_vec)
    };
    if body.is_none() && bytes.len() > 2 * LARGEST_CREATE {
        return Err("The request is too large.".into());
    }
    Ok(body)
}

/// Where the engine finds a mount's source: a volume's name stays, a Windows drive's folder
/// gets its place in Ducky's machine, and a folder inside the distro has none.
fn source_in_machine(source: &str, distro: &str) -> Result<String, String> {
    if !source.starts_with('/') {
        return Ok(source.to_string());
    }
    let drive = source.strip_prefix("/mnt/").filter(|rest| {
        let bytes = rest.as_bytes();
        bytes.first().is_some_and(u8::is_ascii_alphabetic) && matches!(bytes.get(1), None | Some(b'/')) && !rest.split('/').any(|part| part == "..")
    });
    drive.and_then(|rest| vm_paths::machine_path(&format!("{}:{}", &rest[..1], &rest[1..]))).ok_or_else(|| {
        format!("Ducky's machine can't see {source}: that folder lies inside {distro}. Keep the project on a Windows drive (/mnt/c/...) or use a named volume.")
    })
}

/// Every bind mount's source in a create request goes through `place`: Docker's `Binds` and
/// `Mounts`, and Podman's own `mounts`.
fn place_sources(body: &mut Value, mut place: impl FnMut(&str) -> Result<String, String>) -> Result<(), String> {
    for bind in body.pointer_mut("/HostConfig/Binds").and_then(Value::as_array_mut).into_iter().flatten() {
        let Some((source, rest)) = bind.as_str().and_then(|text| text.split_once(':')) else { continue };
        let placed = format!("{}:{rest}", place(source)?);
        *bind = placed.into();
    }
    for (list, kind, key) in [("/HostConfig/Mounts", "Type", "Source"), ("/mounts", "type", "source")] {
        for mount in body.pointer_mut(list).and_then(Value::as_array_mut).into_iter().flatten() {
            if mount[kind] == "bind" {
                if let Some(source) = mount[key].as_str() {
                    let placed = place(source)?;
                    mount[key] = placed.into();
                }
            }
        }
    }
    Ok(())
}

/// Labelled as the person's, and with none of Ducky's own labels: a distro can't pass its
/// containers off as a chat's. The engine reads names without case, so every spelling counts.
fn label(body: &mut Value, distro: &str) {
    let Some(fields) = body.as_object_mut() else { return };
    let spelled: Vec<String> = fields.keys().filter(|key| key.eq_ignore_ascii_case("labels")).cloned().collect();
    let mut labels = Map::new();
    for key in &spelled {
        if let Some(Value::Object(had)) = fields.remove(key) {
            labels.extend(had.into_iter().filter(|(name, _)| !name.to_ascii_lowercase().starts_with("ducky.")));
        }
    }
    labels.insert(PERSON_LABEL.into(), distro.into());
    fields.insert(spelled.into_iter().next().unwrap_or_else(|| "Labels".into()), labels.into());
}

/// A create request as the engine gets it, or the sentence the program gets instead.
async fn checked_create(engine: &impl Engine, distro: &str, body: &[u8]) -> Result<Vec<u8>, String> {
    let mut body: Value = if body.is_empty() { json!({}) } else { serde_json::from_slice(body).map_err(|error| format!("The request can't be read: {error}"))? };
    let mut folders: Vec<(String, String)> = Vec::new();
    place_sources(&mut body, |source| {
        let placed = source_in_machine(source, distro)?;
        if placed.starts_with('/') {
            folders.push((source.to_string(), placed.clone()));
        }
        Ok(placed)
    })?;
    // Docker's call makes a missing folder, empty: said here, before the program finds nothing.
    for (source, placed) in folders {
        if !engine.sees(&placed).await? {
            return Err(format!("Ducky's machine can't see {source}: it is not there, or this PC's drives are hidden from the machine. Copy the files into a named volume instead."));
        }
    }
    label(&mut body, distro);
    serde_json::to_vec(&body).map_err(|error| error.to_string())
}

/// An error as both Docker's and Podman's programs print it.
fn error_answer(status: &str, message: &str) -> Vec<u8> {
    let code: u32 = status.split(' ').next().and_then(|code| code.parse().ok()).unwrap_or(500);
    let body = json!({"message": message, "cause": message, "response": code}).to_string();
    format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
}

// ---- one connection ----

/// The program's end of one connection, over the relay's frames.
struct Client {
    id: u32,
    from: mpsc::UnboundedReceiver<Option<Vec<u8>>>,
    to: mpsc::Sender<Vec<u8>>,
    credit: Arc<Semaphore>,
}

impl Client {
    /// What the program sent next; None when it ended.
    async fn next(&mut self) -> Option<Vec<u8>> {
        let data = self.from.recv().await??;
        self.to.send(frame(self.id, b'A', &[])).await.ok()?;
        Some(data)
    }
}

/// To the program; None when the link is gone.
async fn give(id: u32, to: &mpsc::Sender<Vec<u8>>, credit: &Semaphore, data: &[u8]) -> Option<()> {
    for part in data.chunks(CHUNK) {
        credit.acquire().await.ok()?.forget();
        to.send(frame(id, b'D', part)).await.ok()?;
    }
    Some(())
}

/// One connection of a program in the distro, from its first byte to the end.
async fn serve<E: Engine>(engine: Arc<E>, distro: String, mut client: Client) {
    let (id, to, credit) = (client.id, client.to.clone(), Arc::clone(&client.credit));
    if let Err((status, message)) = pass(&*engine, &distro, &mut client).await {
        let _ = give(id, &to, &credit, &error_answer(status, &message)).await;
    }
    let _ = to.send(frame(id, b'E', &[])).await;
}

async fn pass<E: Engine>(engine: &E, distro: &str, client: &mut Client) -> Result<(), (&'static str, String)> {
    const BAD: &str = "400 Bad Request";
    let bad = |message: String| (BAD, message);
    let mut bytes = Vec::new();
    let head = loop {
        if let Some(head) = Head::read(&bytes).map_err(bad)? {
            break head;
        }
        match client.next().await {
            Some(more) => bytes.extend(more),
            None => return Ok(()),
        }
    };
    let (stream, _hold) = engine.open().await.map_err(|why| ("503 Service Unavailable", why))?;
    let first = if head.makes() {
        let body = loop {
            if let Some(body) = whole_body(&head, &bytes).map_err(bad)? {
                break body;
            }
            match client.next().await {
                Some(more) => bytes.extend(more),
                None => return Ok(()),
            }
        };
        let body = checked_create(engine, distro, &body).await.map_err(bad)?;
        let mut first = head.write(Some(body.len()));
        first.extend(body);
        first
    } else {
        let mut first = head.write(None);
        first.extend(&bytes[head.end..]);
        first
    };
    let (mut read, mut write) = tokio::io::split(stream);
    let (id, to, credit) = (client.id, client.to.clone(), Arc::clone(&client.credit));
    let up = async {
        if write.write_all(&first).await.is_ok() {
            while let Some(data) = client.next().await {
                if write.write_all(&data).await.is_err() {
                    break;
                }
            }
        }
        // The program is done sending. A pipe has no half close: Podman's reads an empty
        // message as one.
        let _ = write.write(&[]).await;
        let _ = write.shutdown().await;
        std::future::pending::<()>().await;
    };
    let down = async {
        let mut part = vec![0u8; CHUNK];
        while let Ok(length @ 1..) = read.read(&mut part).await {
            if give(id, &to, &credit, &part[..length]).await.is_none() {
                break;
            }
        }
    };
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
    Ok(())
}

// ---- a link ----

struct Link {
    socket: String,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

/// The links of this run of Ducky, by distro. Never saved: starting Ducky starts no distro.
static LINKS: Mutex<BTreeMap<String, Link>> = Mutex::const_new(BTreeMap::new());

/// Hands each frame of the relay to its connection until the relay ends.
async fn connections<E: Engine>(engine: Arc<E>, distro: String, mut from: impl AsyncRead + Unpin, to: mpsc::Sender<Vec<u8>>) {
    let mut open: HashMap<u32, (mpsc::UnboundedSender<Option<Vec<u8>>>, Arc<Semaphore>)> = HashMap::new();
    // Dropped with this future: every connection ends with its link.
    let mut tasks = tokio::task::JoinSet::new();
    while let Some((id, kind, data)) = read_frame(&mut from).await {
        match (kind, open.get(&id)) {
            (b'O', _) => {
                while tasks.try_join_next().is_some() {}
                open.retain(|_, (sender, _)| !sender.is_closed());
                let (sender, receiver) = mpsc::unbounded_channel();
                let credit = Arc::new(Semaphore::new(WINDOW));
                let client = Client { id, from: receiver, to: to.clone(), credit: Arc::clone(&credit) };
                tasks.spawn(serve(Arc::clone(&engine), distro.clone(), client));
                open.insert(id, (sender, credit));
            }
            (b'D', Some((sender, _))) => drop(sender.send(Some(data))),
            (b'E', Some((sender, _))) => drop(sender.send(None)),
            (b'A', Some((_, credit))) => credit.add_permits(1),
            _ => {}
        }
    }
}

/// Starts the relay with `command` (its script goes over stdin) and serves it. Err: what the
/// relay said.
async fn start<E: Engine>(mut command: tokio::process::Command, script: String, engine: Arc<E>, distro: String) -> Result<Link, String> {
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let (Some(mut stdin), Some(mut stdout), Some(mut stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
        return Err("its pipes are missing".into());
    };
    let ready = async {
        stdin.write_all(script.as_bytes()).await.ok()?;
        stdin.flush().await.ok()?;
        match read_frame(&mut stdout).await? {
            (0, b'R', path) => String::from_utf8(path).ok(),
            _ => None,
        }
    };
    let Some(socket) = tokio::time::timeout(Duration::from_secs(60), ready).await.ok().flatten() else {
        let _ = child.start_kill();
        let mut said = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stderr.read_to_end(&mut said)).await;
        return Err(String::from_utf8_lossy(&said).replace('\0', ""));
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await });
        let (to, mut frames) = mpsc::channel::<Vec<u8>>(64);
        let writer = async move {
            while let Some(frame) = frames.recv().await {
                if stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            _ = stopped => {}
            _ = writer => {}
            _ = connections(engine, distro, stdout, to) => {}
        }
        // Its stdin is closed now: the relay removes its socket and ends.
        if tokio::time::timeout(Duration::from_secs(5), child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    });
    Ok(Link { socket, stop, task })
}

async fn stop(link: Link) {
    let _ = link.stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(10), link.task).await;
}

async fn link(name: &str) -> Value {
    if !distros().await.iter().any(|distro| distro.name == name) {
        return refusal("invalid", format!("'{name}' is not one of your WSL 2 distros."), Some("Refresh the list and choose again."));
    }
    let set_up = tokio::task::spawn_blocking(windows::machine_exists).await.unwrap_or(false);
    if !set_up {
        return refusal("disconnected", "Ducky's sandbox VM is not set up yet.".into(), Some("Start it in the Sandbox tab first, then link the distro."));
    }
    let mut links = LINKS.lock().await;
    if let Some(link) = links.get(name).filter(|link| !link.task.is_finished()) {
        return json!({"ok": true, "linked": true, "line": shell_line(&link.socket)});
    }
    let ducky = DuckysEngine::default();
    if let Err(why) = pinged(&ducky).await {
        return refusal("disconnected", format!("{name} was not linked: {why}"), Some("Stop the sandbox VM in the Sandbox tab, start it again, then link the distro."));
    }
    let script = relay_script(engine::global().machine());
    let command = wsl_command(&relay_args(name, script.len()));
    match start(command, script, Arc::new(ducky), name.to_string()).await {
        Ok(link) => {
            let line = shell_line(&link.socket);
            links.insert(name.to_string(), link);
            json!({"ok": true, "linked": true, "line": line})
        }
        Err(said) => {
            let (error, fix) = relay_error(name, &said);
            refusal("disconnected", error, Some(fix))
        }
    }
}

async fn unlink(name: &str) -> Value {
    let link = LINKS.lock().await.remove(name);
    if let Some(link) = link {
        stop(link).await;
    }
    json!({"ok": true, "linked": false})
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(off) = platform_notice::later_here("own_distro") {
        return off;
    }
    if !cfg!(windows) {
        return refusal("unsupported", wsl::NOT_WINDOWS.into(), None);
    }
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let distro = text("distro");
    match text("action").as_str() {
        "list" => list().await,
        "link" => link(&distro).await,
        "unlink" => unlink(&distro).await,
        other => refusal("invalid", format!("unknown action '{other}': list, link or unlink"), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "  NAME                       STATE           VERSION\n\
        * Ubuntu-24.04               Stopped         2\n  \
          Debian                     Running         2\n  \
          Old                        Stopped         1\n  \
          docker-desktop             Running         2\n  \
          docker-desktop-data        Stopped         2\n  \
          podman-uefn-ducky-1a2b     Running         2\n  \
          podman-uefn-ducky-1a2b-k8s Stopped         2\n";

    fn found() -> Vec<Distro> {
        distros_from(LIST, &["Debian".into(), "podman-uefn-ducky-1a2b".into()])
    }

    #[test]
    fn duckys_machines_are_left_out() {
        let want = [("Ubuntu-24.04", false), ("Debian", true)];
        assert_eq!(found(), want.map(|(name, running)| Distro { name: name.into(), running }));
        // Another Windows language: the header and the states read differently, the rows don't.
        let german = "  NAME            STATUS             VERSION\n* Ubuntu          Wird ausgeführt    2\n";
        assert_eq!(distros_from(german, &["Ubuntu".into()]), [Distro { name: "Ubuntu".into(), running: true }]);
        assert!(distros_from("Windows Subsystem for Linux has no installed distributions.\n", &[]).is_empty());
    }

    #[test]
    fn no_distro_is_started() {
        assert_eq!(LIST_ARGS, ["--list", "--verbose"]);
        // Only a running distro is asked for its programs.
        assert_eq!(to_ask(&found()), ["Debian"]);
        assert_eq!(shell_args("Debian"), ["--distribution", "Debian", "--exec", "sh", "-s"]);
    }

    #[test]
    fn a_folder_inside_the_distro_is_named() {
        for inside in ["/home/me/shop", "/", "/tmp/x", "/mnt/wsl/x", "/mnt/c/../../home/me", "/var/run/docker.sock"] {
            let said = source_in_machine(inside, "Ubuntu").unwrap_err();
            assert!(said.contains(inside) && said.contains("inside Ubuntu") && said.contains("/mnt/c/"), "{said}");
        }
        for mut body in [
            json!({"HostConfig": {"Binds": ["/home/me/shop:/app:ro"]}}),
            json!({"HostConfig": {"Mounts": [{"Type": "bind", "Source": "/home/me/shop", "Target": "/app"}]}}),
            json!({"mounts": [{"type": "bind", "source": "/home/me/shop", "destination": "/app"}]}),
        ] {
            assert!(place_sources(&mut body, |source| source_in_machine(source, "Ubuntu")).is_err(), "{body}");
        }
    }

    #[test]
    fn a_windows_drive_folder_passes() {
        assert_eq!(source_in_machine("/mnt/d/Work/shop", "Ubuntu").unwrap(), "/mnt/d/Work/shop");
        assert_eq!(source_in_machine("/mnt/c", "Ubuntu").unwrap(), "/mnt/c");
        assert_eq!(source_in_machine("shop-data", "Ubuntu").unwrap(), "shop-data", "a named volume");
        let mut body = json!({"HostConfig": {"Binds": ["/mnt/d/Work/shop:/app:ro", "data:/data"]}});
        place_sources(&mut body, |source| source_in_machine(source, "Ubuntu")).unwrap();
        assert_eq!(body["HostConfig"]["Binds"], json!(["/mnt/d/Work/shop:/app:ro", "data:/data"]));
        #[cfg(windows)]
        {
            // Ducky's own folder has its place in the machine.
            let work = super::super::paths::root().join("chat-1").to_string_lossy().replace('\\', "/");
            let in_distro = format!("/mnt/{}{}", work[..1].to_ascii_lowercase(), &work[2..]);
            assert_eq!(source_in_machine(&in_distro, "Ubuntu").unwrap(), "/ducky/data/chat-1");
        }
    }

    #[test]
    fn what_a_distro_makes_is_the_persons_and_never_a_chats() {
        let mut body = json!({"Image": "nginx", "Labels": {"app": "shop", "ducky.chat": "chat-1"}, "labels": {"Ducky.Box": "1", "b": "2"}});
        label(&mut body, "Ubuntu");
        assert_eq!(body, json!({"Image": "nginx", "Labels": {"app": "shop", "b": "2", "ducky.person": "Ubuntu"}}));
        let mut none = json!({"Image": "nginx", "Labels": null});
        label(&mut none, "Ubuntu");
        assert_eq!(none["Labels"], json!({"ducky.person": "Ubuntu"}));
    }

    #[test]
    fn every_request_ends_its_connection_but_a_stream() {
        let read = |text: &str| Head::read(text.as_bytes()).unwrap().unwrap();
        let plain = read("GET /_ping HTTP/1.1\r\nHost: docker\r\nConnection: keep-alive\r\n\r\n");
        assert!(!plain.makes());
        assert_eq!(plain.write(None), b"GET /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n");
        let attach = "POST /v1.47/containers/a/attach?stream=1 HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n";
        assert_eq!(read(attach).write(None), attach.as_bytes());
        let create = read("POST /v1.47/containers/create?name=web HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert!(create.makes());
        assert_eq!(create.write(Some(2)), b"POST /v1.47/containers/create?name=web HTTP/1.1\r\nConnection: close\r\nContent-Length: 2\r\n\r\n");
        assert!(read("POST /v5.0.0/libpod/containers/create HTTP/1.1\r\n\r\n").makes());
        assert!(!read("GET /v1.47/containers/create HTTP/1.1\r\n\r\n").makes());
        assert!(Head::read(b"GET /_ping HT").unwrap().is_none());
        assert!(Head::read(b"nonsense\r\n\r\n").is_err());
    }

    #[test]
    fn a_body_is_read_whole_by_length_or_in_chunks() {
        let body = |text: &str| {
            let head = Head::read(text.as_bytes()).unwrap().unwrap();
            whole_body(&head, text.as_bytes())
        };
        assert_eq!(body("POST /a HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}").unwrap().unwrap(), b"{}");
        assert_eq!(body("POST /a HTTP/1.1\r\nContent-Length: 3\r\n\r\n{}").unwrap(), None);
        assert_eq!(body("POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\n1;x=y\r\n}\r\n0\r\n\r\n").unwrap().unwrap(), b"{}");
        assert_eq!(body("POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{").unwrap(), None);
        assert!(body("POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n").is_err());
        assert!(body("POST /a HTTP/1.1\r\nContent-Length: 99999999999\r\n\r\n").is_err());
    }

    #[test]
    fn the_shell_line_and_a_missing_python_are_plain() {
        assert_eq!(shell_line("/home/me/.uefn-ducky/m.sock"), "export DOCKER_HOST=unix:///home/me/.uefn-ducky/m.sock");
        assert_eq!(shell_line("/home/a b/m.sock"), "export DOCKER_HOST='unix:///home/a b/m.sock'");
        assert!(relay_error("Alpine", "execvpe(python3) failed: No such file or directory").0.contains("has no python3"));
        assert!(relay_error("Alpine", "").0.contains("no reason"));
    }

    #[test]
    fn a_second_distro_gets_nothing() {
        // The relay runs in the chosen distro only, as its own user (no `--user root`).
        let args = relay_args("Ubuntu", 10);
        assert_eq!(args[..2], ["--distribution", "Ubuntu"]);
        assert!(!args.iter().any(|arg| arg == "--user"), "{args:?}");
        // Its socket is on that distro's own disk, for its user; never where distros share.
        let script = relay_script("uefn-ducky-1a2b");
        assert!(script.contains("os.path.expanduser('~')") && script.contains("'uefn-ducky-1a2b.sock'") && !script.contains("@NAME@"));
        assert!(script.contains("os.chmod(home,0o700)") && script.contains("os.chmod(path,0o600)"));
        for shared in ["/mnt/wsl", "/run", "/tmp", "AF_INET"] {
            assert!(!script.contains(shared), "{shared}");
        }
    }

    #[test]
    fn the_walls_still_deny_wsl_paths() {
        use std::path::{Path, PathBuf};
        let sandbox = super::super::paths::root().join("chat-1");
        let rules = super::super::walls::windows::win_rules(&sandbox, Path::new(r"C:\Users\person"), &[], "c", false);
        let spelled = |path: &PathBuf| path.to_string_lossy().replace('\\', "/").to_lowercase();
        for grant in rules.rw.iter().chain(&rules.ro).chain(&rules.list) {
            assert!(!spelled(grant).starts_with("//wsl"), "{grant:?} opens a distro");
        }
        // A distro's files have no place in the machine either, so no container mounts them.
        for path in [r"\\wsl.localhost\Ubuntu\home\me\.uefn-ducky", r"\\wsl$\Ubuntu\home\me\.uefn-ducky", "//wsl.localhost/Ubuntu/home/me"] {
            assert_eq!(vm_paths::machine_path(path), None, "{path}");
        }
    }

    /// An engine that sees only `/mnt/c/shop` and answers with the request it got.
    struct Echo;

    impl Engine for Echo {
        type Stream = tokio::io::DuplexStream;
        async fn open(&self) -> Result<(Self::Stream, Option<Hold>), String> {
            let (ours, mut theirs) = tokio::io::duplex(1024);
            tokio::spawn(async move {
                let mut got = Vec::new();
                let _ = theirs.read_to_end(&mut got).await;
                let _ = theirs.write_all(&got).await;
            });
            Ok((ours, None))
        }
        async fn sees(&self, path: &str) -> Result<bool, String> {
            Ok(path == "/mnt/c/shop")
        }
    }

    /// Answers every request with `0`; None: its pipe is not there.
    struct Says(Option<&'static str>);

    impl Engine for Says {
        type Stream = tokio::io::DuplexStream;
        async fn open(&self) -> Result<(Self::Stream, Option<Hold>), String> {
            let answer = self.0.ok_or("Ducky's container engine does not answer (os error 2).")?;
            let (ours, mut theirs) = tokio::io::duplex(1024);
            tokio::spawn(async move {
                let mut part = [0u8; 256];
                let _ = theirs.read(&mut part).await;
                let _ = theirs.write_all(answer.as_bytes()).await;
            });
            Ok((ours, None))
        }
        async fn sees(&self, _: &str) -> Result<bool, String> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn a_distro_is_linked_only_after_the_engine_answered() {
        assert_eq!(pinged(&Says(Some("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK"))).await, Ok(()));
        assert!(pinged(&Says(None)).await.unwrap_err().contains("os error 2"), "the missing pipe's own words");
        for wrong in ["HTTP/1.1 503 Service Unavailable\r\n\r\n", "", "nonsense\r\n"] {
            assert!(pinged(&Says(Some(wrong))).await.is_err(), "{wrong}");
        }
        // Asked before the relay starts, so nothing is put into the distro for a dead link; and
        // without the pipe the machine is reached through Podman's own connection.
        let source = include_str!("own_distro.rs");
        let body = |head: &str| {
            let body = &source[source.find(head).unwrap()..];
            &body[..body.find("\n}\n").unwrap()]
        };
        let link = body("async fn link(");
        assert!(link.find("pinged(&ducky)").unwrap() < link.find("start(command").unwrap());
        let open = body("impl Engine for DuckysEngine");
        assert!(open.find("open_pipe(pipe)").unwrap() < open.find("windows::api_stdio()").unwrap());
    }

    /// One request through [`connections`], as the relay would send it: what the program reads.
    async fn ask(request: &str) -> String {
        let (mut relay, from) = tokio::io::duplex(1 << 20);
        let (to, mut frames) = mpsc::channel(64);
        let task = tokio::spawn(connections(Arc::new(Echo), "Ubuntu".into(), from, to));
        for frame in [frame(1, b'O', &[]), frame(1, b'D', request.as_bytes()), frame(1, b'E', &[])] {
            relay.write_all(&frame).await.unwrap();
        }
        let mut said = Vec::new();
        while let Some(frame) = frames.recv().await {
            let (id, kind, data) = read_frame(&mut frame.as_slice()).await.unwrap();
            assert_eq!(id, 1);
            match kind {
                b'D' => {
                    said.extend(data);
                    relay.write_all(&super::frame(1, b'A', &[])).await.unwrap();
                }
                b'E' => break,
                _ => {}
            }
        }
        drop(relay);
        task.await.unwrap();
        String::from_utf8(said).unwrap()
    }

    #[tokio::test]
    async fn a_request_goes_through_checked() {
        let create = |source: &str| {
            let body = json!({"Image": "nginx", "HostConfig": {"Binds": [format!("{source}:/app")]}}).to_string();
            format!("POST /v1.47/containers/create HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        };
        assert_eq!(ask("GET /_ping HTTP/1.1\r\n\r\n").await, "GET /_ping HTTP/1.1\r\nConnection: close\r\n\r\n");
        let made = ask(&create("/mnt/c/shop")).await;
        assert!(made.starts_with("POST ") && made.contains(r#""ducky.person":"Ubuntu""#), "{made}");
        let hidden = ask(&create("/mnt/c/other")).await;
        assert!(hidden.starts_with("HTTP/1.1 400 ") && hidden.contains("can't see /mnt/c/other"), "{hidden}");
        let inside = ask(&create("/home/me/shop")).await;
        assert!(inside.starts_with("HTTP/1.1 400 ") && inside.contains("inside Ubuntu"), "{inside}");
        // More than the window of frames, so the acknowledgements count.
        let long = format!("POST /build HTTP/1.1\r\n\r\n{}", "x".repeat(CHUNK * (WINDOW + 4)));
        assert!(ask(&long).await.ends_with(&"x".repeat(CHUNK)));
    }

    #[tokio::test]
    async fn unlink_leaves_nothing() {
        // Nothing linked: the same answer, and no link kept.
        assert_eq!(unlink("Ubuntu").await, json!({"ok": true, "linked": false}));
        assert!(!LINKS.lock().await.contains_key("Ubuntu"));
        // The real relay on this Linux, as in a WSL distro: a program reaches the engine through its
        // socket, and after the stop neither the socket nor its folder is there.
        #[cfg(target_os = "linux")]
        tokio::time::timeout(Duration::from_secs(120), async {
            use std::os::unix::fs::PermissionsExt;
            let home = std::path::PathBuf::from("/tmp").join(format!("ducky-own-{}", &crate::api::uuid4()[..8]));
            tokio::fs::create_dir_all(&home).await.unwrap();
            let script = relay_script("m");
            let mut command = tokio::process::Command::new("python3");
            command.args(["-u", "-c", &loader(script.len())]).env("HOME", &home);
            command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
            let link = start(command, script, Arc::new(Echo), "Ubuntu".into()).await.unwrap();
            let socket = std::path::PathBuf::from(&link.socket);
            assert_eq!(socket, home.join(".uefn-ducky").join("m.sock"));
            assert_eq!(tokio::fs::metadata(&socket).await.unwrap().permissions().mode() & 0o777, 0o600);
            let mut program = tokio::net::UnixStream::connect(&socket).await.unwrap();
            program.write_all(b"GET /_ping HTTP/1.1\r\n\r\n").await.unwrap();
            program.shutdown().await.unwrap();
            let mut said = String::new();
            program.read_to_string(&mut said).await.unwrap();
            assert_eq!(said, "GET /_ping HTTP/1.1\r\nConnection: close\r\n\r\n");
            stop(link).await;
            assert!(tokio::fs::metadata(home.join(".uefn-ducky")).await.is_err(), "the relay's folder is still there");
            tokio::fs::remove_dir_all(&home).await.unwrap();
        })
        .await
        .expect("the relay never answered");
    }
}
