//! Live: secret, SSH key, cache and two platforms (`builds_live_*`), and [`Bench`], the live
//! setup the `next_*` modules share.
//!
//!   cargo test -p backend --test desktop_cases -- --ignored next_builds::
//!
//! A case drives the real backend as an agent (`/mcp`) and as the person's window
//! (`/__panel_api`), then looks at the result in the engine itself: Ducky's own answer is
//! never the only proof. A PC with no engine prints `unsupported` (or fails when
//! `WALLS_LIVE_REQUIRE_VM` is set); a call this build doesn't serve fails, naming it.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use backend::sandbox::vm::engine::{self, Os, Paths};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::support::*;
use crate::this_pc::{self, SLOWER};

pub type R<T> = Result<T, String>;

/// One call that answers at once.
pub const CALL: Duration = Duration::from_secs(120 * SLOWER);
/// A first open, pull or build: the VM and a base image may download.
pub const UP: Duration = Duration::from_secs(30 * 60 * SLOWER);
/// A service that was started answers within this.
pub const READY: Duration = Duration::from_secs(5 * 60 * SLOWER);
/// A VM's own set-up, or its start again.
const SET_UP: Duration = Duration::from_secs(10 * 60 * SLOWER);

// ---- small helpers -----------------------------------------------------------------------

/// Asks `probe` every 2 s until it is Ok; past `limit` the last reason fails the case.
#[track_caller]
pub fn wait_for<T>(what: &str, limit: Duration, mut probe: impl FnMut() -> R<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        match probe() {
            Ok(found) => return found,
            Err(why) if Instant::now() >= deadline => panic!("{what}: not within {} s: {why}", limit.as_secs()),
            Err(_) => std::thread::sleep(Duration::from_secs(2)),
        }
    }
}

/// `call`, asked again while the backend cuts it at its own 30 s: only for a look, which changes
/// nothing. In a Mac's one-processor VM a page can take longer than that while the engine works.
pub fn look_again(method: &str, args: &Value, call: impl FnMut() -> R<Value>) -> R<Value> {
    look_again_after(method, args, call, Duration::from_secs(20))
}

fn look_again_after(method: &str, args: &Value, mut call: impl FnMut() -> R<Value>, pause: Duration) -> R<Value> {
    const LOOKS: [&str; 7] = ["sandbox_rows", "sandbox_volumes", "sandbox_job", "sandbox_build_history", "sandbox_build_watch", "sandbox_image_detail", "sandbox_kube_overview"];
    let looks = LOOKS.contains(&method) || matches!(args["action"].as_str(), Some("list" | "status" | "state" | "read" | "get"));
    let mut out = call();
    for _ in 0..8 {
        if !looks || !out.as_ref().err().is_some_and(|why| why.contains("timed out after ")) {
            break;
        }
        std::thread::sleep(pause);
        out = call();
    }
    out
}

/// Whether `case` needs a cluster where none can start; its reason (`WALLS_LIVE_NO_CLUSTER`, as
/// the walls cases read it) is printed.
pub fn no_cluster(case: &str) -> bool {
    let why = std::env::var("WALLS_LIVE_NO_CLUSTER").ok().filter(|why| !why.trim().is_empty());
    if let Some(why) = &why {
        unsupported(case, why);
    }
    why.is_some()
}

/// Every value stored under `key`, anywhere in `v`.
pub fn under<'a>(v: &'a Value, key: &str) -> Vec<&'a Value> {
    let mut out = Vec::new();
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                if k == key {
                    out.push(x);
                }
                out.extend(under(x, key));
            }
        }
        Value::Array(a) => a.iter().for_each(|x| out.extend(under(x, key))),
        _ => {}
    }
    out
}

/// The smallest objects in `v` whose own JSON names `needle`.
pub fn rows_naming<'a>(v: &'a Value, needle: &str) -> Vec<&'a Value> {
    let children: Vec<&Value> = match v {
        Value::Object(m) => m.values().collect(),
        Value::Array(a) => a.iter().collect(),
        _ => return Vec::new(),
    };
    let deeper: Vec<&Value> = children.into_iter().flat_map(|c| rows_naming(c, needle)).collect();
    if deeper.is_empty() && v.is_object() && v.to_string().contains(needle) {
        return vec![v];
    }
    deeper
}

/// GET `path` on this PC's `port`: the status and the body.
pub fn http_get(port: u16, path: &str) -> R<(u16, String)> {
    let limit = Duration::from_secs(10);
    let said = |e: std::io::Error| why(&e, limit, &format!("GET 127.0.0.1:{port}{path}"));
    let mut s = std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), limit).map_err(said)?;
    s.set_read_timeout(Some(limit)).map_err(said)?;
    s.write_all(format!("GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").as_bytes()).map_err(said)?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(said)?;
    let (status, _, body) = split_http(&raw)?;
    Ok((status, body))
}

/// An HTTP/1.0 answer (never chunked): status, head, body.
fn split_http(raw: &[u8]) -> R<(u16, String, String)> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text.split_once("\r\n\r\n").ok_or_else(|| format!("no HTTP head in {} bytes", raw.len()))?;
    let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or("no status line")?;
    Ok((status, head.to_string(), body.to_string()))
}

/// Runs `cmd` to its end, or kills it at `limit`; its stdout when it succeeded.
pub fn run_limited(cmd: &mut Command, limit: Duration) -> R<String> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
        });
        rx
    };
    let out = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("not done within {} s", limit.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    // A process the engine's client left behind can hold the pipes open: never wait on it for good.
    let text = |rx: mpsc::Receiver<String>| rx.recv_timeout(Duration::from_secs(10)).unwrap_or_default();
    let (out, err) = (text(out), text(err));
    if status.success() {
        Ok(out)
    } else {
        Err(format!("{status}: {} {}", out.trim(), err.trim()))
    }
}

/// `text` as one single-quoted word of a POSIX shell.
pub fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

// ---- the test backend --------------------------------------------------------------------

fn backend_exe() -> R<PathBuf> {
    ["DUCKY_IMAGES_BACKEND", "WALLS_LIVE_BACKEND"]
        .iter()
        .find_map(std::env::var_os)
        .map(PathBuf::from)
        .or_else(|| option_env!("CARGO_BIN_EXE_Ducky-Backend").map(PathBuf::from))
        .filter(|p| p.is_file())
        .ok_or_else(|| "no Ducky-Backend binary: run through `cargo test -p backend` or set WALLS_LIVE_BACKEND".into())
}

/// The backend's child process; dropping it closes its stdin (its normal stop), then kills it.
struct Backend {
    child: Child,
    stdin: Option<ChildStdin>,
    port: u16,
}

impl Backend {
    /// `Ducky-Backend --port 0` with `root`'s own home and temp, and `local` as its app data.
    fn start(root: &Path, local: &Path) -> R<Backend> {
        let exe = backend_exe()?;
        let (home, roaming, tmp) = (root.join("home"), root.join("roaming"), root.join("tmp"));
        for dir in [home.as_path(), roaming.as_path(), tmp.as_path(), local] {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        this_pc::keychain(&home);
        let mut cmd = Command::new(&exe);
        cmd.args(["--port", "0"])
            .env("DUCKY_TESTS_ISOLATED_APPDATA", "1")
            .env("DUCKY_MCP_PUBLISH", "off")
            .env("DUCKY_WORKFLOW_SCHEDULER", "off")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("LOCALAPPDATA", local)
            .env("APPDATA", &roaming)
            .env("XDG_DATA_HOME", local)
            .env("XDG_CONFIG_HOME", &roaming)
            .env("XDG_CACHE_HOME", tmp.join("cache"))
            .env("TMP", &tmp)
            .env("TEMP", &tmp)
            .env("TMPDIR", &tmp)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().map_err(|e| format!("start {}: {e}", exe.display()))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let mut backend = Backend { child, stdin, port: 0 };
        let (tx, rx) = mpsc::channel();
        // Keeps reading after the hello, so the backend never blocks on a full pipe.
        std::thread::spawn(move || {
            for line in stdout.map(BufReader::new).into_iter().flat_map(|r| r.lines().map_while(Result::ok)) {
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let line = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|_| "the backend said no hello within 60 s".to_string())?;
            let Ok(hello) = serde_json::from_str::<Value>(&line) else { continue };
            if hello["t"] == "hello" {
                backend.port = hello["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).ok_or(format!("hello without a port: {line}"))?;
                remember_mcp_token(backend.port, &hello);
                return Ok(backend);
            }
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- one agent's MCP session -------------------------------------------------------------

static RPC_ID: AtomicU64 = AtomicU64::new(1);

/// One POST to `/mcp`: the answer's JSON and the session id its head names.
fn rpc(port: u16, session: &str, identity: Option<&Value>, msg: &Value, limit: Duration) -> R<(Value, String)> {
    let what = asked(msg);
    let said = |e: std::io::Error| why(&e, limit, &what);
    let body = msg.to_string();
    let mut head = format!(
        "POST /mcp HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{MCP_TOKEN_HEADER}: {}\r\nContent-Length: {}\r\n",
        mcp_token(port),
        body.len()
    );
    if !session.is_empty() {
        head.push_str(&format!("mcp-session-id: {session}\r\n"));
    }
    if let Some(identity) = identity {
        head.push_str(&format!("x-ducky-identity: {identity}\r\n"));
    }
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).map_err(said)?;
    s.set_read_timeout(Some(limit)).map_err(said)?;
    s.write_all(format!("{head}\r\n{body}").as_bytes()).map_err(said)?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(said)?;
    let (status, head, body) = split_http(&raw)?;
    if status >= 400 {
        return Err(format!("{what}: HTTP {status} {body}"));
    }
    let session = head.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.eq_ignore_ascii_case("mcp-session-id")).map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    // A `text/event-stream` answer: its last `data:` event.
    let payload = if body.trim_start().starts_with('{') { body } else { body.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).rfind(|d| !d.is_empty()).unwrap_or_default().to_string() };
    let value = if payload.trim().is_empty() { Value::Null } else { serde_json::from_str(&payload).map_err(|e| format!("{what}: {e}: {payload}"))? };
    Ok((value, session))
}

/// A tool's answer: Ok with its JSON, Err with its own words when it refused or broke.
fn tool_answer(tool: &str, rpc: &Value) -> R<Value> {
    if rpc["error"].is_object() {
        return Err(format!("{tool}: {}", rpc["error"]));
    }
    let text = rpc["result"]["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n");
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"text": text}));
    let failed = rpc["result"]["isError"] == true || value["ok"] == false || value.get("error").is_some_and(|e| !e.is_null() && e != "");
    if failed || !rpc["result"].is_object() {
        return Err(format!("{tool} refused: {}", if text.is_empty() { rpc.to_string() } else { text }));
    }
    Ok(value)
}

fn open_session(port: u16, conv: &str) -> R<String> {
    let identity = json!({"conv_id": conv, "agent_id": conv, "run_id": format!("desktop-next-{conv}")});
    let init = json!({"jsonrpc": "2.0", "id": RPC_ID.fetch_add(1, Ordering::Relaxed), "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "desktop-next", "version": "1"}}});
    let (answer, session) = rpc(port, "", Some(&identity), &init, CALL)?;
    if session.is_empty() {
        return Err(format!("initialize gave no session: {answer}"));
    }
    rpc(port, &session, None, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), CALL)?;
    Ok(session)
}

// ---- the bench ---------------------------------------------------------------------------

/// One of these cases at a time: each brings up a backend and builds, pulls or starts things.
static SERIAL: Mutex<()> = Mutex::new(());

/// One live case: its backend, one chat with an open sandbox, and the engine behind it.
/// Dropping it undoes what the case registered, clears the chat, removes the chat's volumes
/// and stops the backend; then the run's folder goes.
pub struct Bench {
    case: String,
    backend: Option<Backend>,
    session: String,
    pub conv: String,
    /// The chat's `work` folder.
    pub work: PathBuf,
    root: PathBuf,
    /// The backend's LOCALAPPDATA.
    local: PathBuf,
    /// This bench has a data root, and so a VM, of its own.
    own_root: bool,
    /// The engine is up: only then is there anything in it to clean.
    ready: bool,
    cluster: bool,
    undo_vm: Vec<String>,
    undo_panel: Vec<(String, Value)>,
    pub run: Run,
    _locks: Option<(VmShare, MutexGuard<'static, ()>)>,
}

impl Bench {
    /// The case's backend with its sandbox open and the engine up. None, after the
    /// `unsupported` line, on a PC that can't run Linux images.
    pub fn start(case: &str) -> Option<Bench> {
        if native_platform().is_none() {
            unsupported(case, &format!("{} has no Linux image platform", std::env::consts::ARCH));
            return None;
        }
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let locks = (vm_shared(), serial);
        let run = Run::new();
        let local = local_data(shared_data(), run.root.join("local"));
        Bench::open(case, run, local, false, Some(locks)).unwrap_or_else(|why| panic!("{case}: {why}"))
    }

    /// A second Ducky beside this one, with a data root and a VM of its own (set up now).
    /// It takes no lock: this bench holds them.
    pub fn second_root(&self) -> Bench {
        let case = format!("{} (second data root)", self.case);
        let run = Run::new();
        let local = run.root.join("local");
        Bench::open(&case, run, local, true, None).unwrap_or_else(|why| panic!("{case}: {why}")).unwrap_or_else(|| panic!("{case}: the first root has an engine, the second has none"))
    }

    fn open(case: &str, run: Run, local: PathBuf, own_root: bool, locks: Option<(VmShare, MutexGuard<'static, ()>)>) -> R<Option<Bench>> {
        let root = run.root.join("ducky");
        let backend = Backend::start(&root, &local)?;
        let conv = format!("{}-next", run.ns);
        let session = open_session(backend.port, &conv)?;
        let mut b = Bench { case: case.into(), backend: Some(backend), session, conv, work: PathBuf::new(), root, local, own_root, ready: false, cluster: false, undo_vm: Vec::new(), undo_panel: Vec::new(), run, _locks: locks };
        // Nobody answers an Allow card here: without this a build waits on its card.
        allow_everything(b.port(), &b.app_data(), &b.conv)?;
        let opened = b.tool("sandbox_open", json!({}))?;
        b.work = opened["work"].as_str().map(PathBuf::from).ok_or_else(|| format!("sandbox_open named no work folder: {opened}"))?;
        let up = {
            let start = || panel_call(b.port(), &b.app_data(), "sandbox_vm_start", &json!({}), UP);
            if own_root { bring_up_vm(start, SET_UP, Duration::from_secs(10)) } else { vm_up_once(start) }
        };
        let none = match up {
            Err(why) if engine_required() => return Err(format!("{REQUIRE_ENGINE} is set and {why}")),
            Err(why) => Some(why),
            Ok(()) => engine_gate(engine_required(), || b.tool("sandbox_open", json!({})), UP)?,
        };
        if let Some(why) = none {
            unsupported(case, &why);
            return Ok(None);
        }
        b.ready = true;
        Ok(Some(b))
    }

    pub fn port(&self) -> u16 {
        self.backend.as_ref().expect("a running backend").port
    }

    pub fn app_data(&self) -> PathBuf {
        self.local.join("UEFN-Ducky")
    }

    /// The fixture's pinned image `var` for this PC.
    pub fn image(&self, var: &str) -> String {
        pinned(&lock(), var, native_platform()).unwrap_or_else(|| panic!("{var} is not in the lock"))
    }

    /// Stops the backend, lets `between` change its data folder, and starts it again on it.
    pub fn restart(&mut self, between: impl FnOnce(&Path)) {
        self.backend = None;
        between(&self.app_data());
        let backend = Backend::start(&self.root, &self.local).unwrap_or_else(|why| panic!("{}: restart: {why}", self.case));
        self.session = open_session(backend.port, &self.conv).unwrap_or_else(|why| panic!("{}: reopen the chat: {why}", self.case));
        self.backend = Some(backend);
        allow_everything(self.port(), &self.app_data(), &self.conv).unwrap_or_else(|why| panic!("{}: {why}", self.case));
    }

    /// Starts the VM as the Sandbox tab's button does: the end of a backend switches it off.
    pub fn wake(&self) {
        let start = || panel_call(self.port(), &self.app_data(), "sandbox_vm_start", &json!({}), UP);
        bring_up_vm(start, SET_UP, Duration::from_secs(10)).unwrap_or_else(|why| panic!("{}: {why}", self.case));
    }

    /// One agent tool call; a stack's up or down answered `busy` is called again ([`crate::busy`]).
    pub fn tool(&self, tool: &str, args: Value) -> R<Value> {
        let once = || {
            let msg = json!({"jsonrpc": "2.0", "id": RPC_ID.fetch_add(1, Ordering::Relaxed), "method": "tools/call", "params": {"name": tool, "arguments": args}});
            rpc(self.port(), &self.session, None, &msg, UP).and_then(|(answer, _)| tool_answer(tool, &answer))
        };
        let out = if crate::busy::goes_on(tool) { crate::busy::again_while_busy(once, |out| out.as_ref().err().is_some_and(|why| crate::busy::says_busy(why))) } else { once() };
        self.log(tool, &out);
        out
    }

    /// One call of the person's window. A method's own `ok: false` is an Err with its answer.
    pub fn panel(&self, method: &str, args: Value) -> R<Value> {
        let out = look_again(method, &args, || panel_call(self.port(), &self.app_data(), method, &args, UP)).and_then(|v| if v["ok"] == false { Err(format!("{method} refused: {v}")) } else { Ok(v) });
        self.log(method, &out);
        out
    }

    fn log(&self, what: &str, out: &R<Value>) {
        let text = match out {
            Ok(v) => v.to_string(),
            Err(why) => why.clone(),
        };
        eprintln!("desktop-next: {what} -> {}", text.chars().take(500).collect::<String>());
    }

    /// Waits for the job an answer names (`job`, or `job_id`) to end `done`; an answer without
    /// one ended inside its call.
    pub fn settled(&self, what: &str, answer: &Value) -> R<Value> {
        let mut job = if answer["job"].is_object() { answer["job"].clone() } else { json!({}) };
        let name = |v: &Value| v.as_str().map(String::from).or_else(|| v.as_u64().map(|n| n.to_string()));
        let Some(id) = name(&job["id"]).or_else(|| name(&answer["job_id"])) else { return Ok(answer.clone()) };
        let deadline = Instant::now() + UP;
        loop {
            match job["state"].as_str().unwrap_or("queued") {
                "done" | "succeeded" => return Ok(job),
                state @ ("failed" | "cancelled") => return Err(format!("{what}: the job ended {state}: {job}")),
                _ if Instant::now() >= deadline => return Err(format!("{what}: the job didn't end within {} s: {job}", UP.as_secs())),
                _ => std::thread::sleep(Duration::from_secs(2)),
            }
            job = self.panel("sandbox_job", json!({"job_id": id}))?["job"].clone();
        }
    }

    /// A panel change with its job waited for.
    pub fn change(&self, method: &str, args: Value) -> R<Value> {
        self.panel(method, args).and_then(|answer| self.settled(method, &answer))
    }

    // -- the engine itself

    fn engine_paths(&self) -> (Os, Paths, String) {
        let data = self.app_data();
        let paths = Paths { tools_root: data.join("tools").join("sandbox"), app_data: data, lima_home: backend::sandbox::vm::macos::lima_home() };
        let os = Os::current();
        let machine = engine::machine_for(os, &paths);
        (os, paths, machine)
    }

    /// Podman on this bench's own machine, without the product's help.
    pub fn podman(&self, args: &[&str]) -> R<String> {
        let (os, paths, machine) = self.engine_paths();
        run_limited(&mut engine::podman(os, &paths, &machine).command(args), UP).map_err(|why| format!("podman {}: {why}", args.join(" ")))
    }

    fn vm_command(&self, script: &str) -> Command {
        let (os, paths, machine) = self.engine_paths();
        match os {
            Os::Windows => engine::podman(os, &paths, &machine).command(&["machine", "ssh", machine.as_str(), script]),
            _ => engine::limactl(&paths).command(&["shell", machine.as_str(), "sh", "-c", script]),
        }
    }

    /// A shell script inside the VM, as the user whose image store Ducky uses.
    pub fn vm(&self, script: &str) -> R<String> {
        run_limited(&mut self.vm_command(script), UP).map_err(|why| format!("in the VM: {script}: {why}"))
    }

    /// A script that goes on in the VM while the case works; its output comes with `wait_with_output`.
    pub fn vm_background(&self, script: &str) -> R<Child> {
        self.vm_command(script).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())
    }

    /// `script` runs in the VM when the case ends, passed or failed.
    pub fn undo_in_vm(&mut self, script: impl Into<String>) {
        self.undo_vm.push(script.into());
    }

    /// The window's call that takes a saved choice back when the case ends.
    pub fn undo_in_panel(&mut self, method: &str, args: Value) {
        self.undo_panel.push((method.into(), args));
    }

    // -- images

    /// Writes `files` into the folder `name` of the sandbox; gives its path as a tool reads it.
    pub fn folder(&self, name: &str, files: &[(&str, &str)]) -> String {
        for (rel, text) in files {
            let path = self.work.join(name).join(rel);
            std::fs::create_dir_all(path.parent().expect("a file in a folder")).unwrap();
            std::fs::write(&path, text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        }
        sandbox_rel(&self.work, name)
    }

    /// `sandbox_image_build` of `dockerfile` alone, with `extra` arguments.
    pub fn build(&self, tag: &str, dockerfile: &str, extra: Value) -> R<Value> {
        let context = self.folder(&tag.replace(':', "-"), &[("Dockerfile", dockerfile)]);
        let mut args = json!({"context": context, "tag": tag, "timeout_s": 1800});
        for (k, v) in extra.as_object().into_iter().flatten() {
            args[k] = v.clone();
        }
        self.tool("sandbox_image_build", args)
    }

    /// What `command` prints inside `image`, through an agent's `sandbox_run`.
    pub fn run_in(&self, image: &str, command: &str) -> R<String> {
        let out = self.tool("sandbox_run", json!({"command": command, "image": image, "timeout_s": 900}))?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(format!("{image}: {command}: {out}"));
        }
        Ok(out["output"].as_str().unwrap_or_default().trim().to_string())
    }

    // -- stacks

    /// `sandbox_stack_up` twice: check the file, then start the checked revision.
    pub fn stack_up(&self, name: &str, file: &str) -> R<()> {
        let checked = self.tool("sandbox_stack_up", json!({"file": file, "name": name}))?;
        let revision = checked["revision"].as_str().ok_or_else(|| format!("sandbox_stack_up gave no revision: {checked}"))?;
        self.tool("sandbox_stack_up", json!({"file": file, "name": name, "revision": revision})).map(drop)
    }

    pub fn stack_down(&self, name: &str) -> R<()> {
        self.tool("sandbox_stack_down", json!({"name": name})).map(drop)
    }

    /// The compose project Ducky runs this chat's `stack` as (`stacks::project_name`).
    pub fn compose_project(&self, stack: &str) -> String {
        let hash: String = Sha256::digest(self.conv.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        format!("ducky-{}-{stack}", &hash[..8])
    }

    /// The engine's own id and start time of one running service of `stack`.
    pub fn service(&self, stack: &str, service: &str) -> R<(String, String)> {
        let (project, of) = (format!("label=com.docker.compose.project={}", self.compose_project(stack)), format!("label=com.docker.compose.service={service}"));
        let ids = self.podman(&["ps", "-q", "--filter", &project, "--filter", &of])?;
        let id = ids.split_whitespace().next().ok_or_else(|| format!("{stack}/{service} is not running"))?.to_string();
        let started = self.podman(&["inspect", "--format", "{{.State.StartedAt}}", &id])?.trim().to_string();
        Ok((id, started))
    }

    /// Starts this chat's cluster (removed with the bench) and waits for a Ready node.
    pub fn start_cluster(&mut self) {
        self.cluster = true;
        let started = self.tool("sandbox_k8s_start", json!({})).unwrap_or_else(|why| panic!("{}: {why}", self.case));
        self.settled("sandbox_k8s_start", &started).unwrap_or_else(|why| panic!("{why}"));
        wait_for("a Ready node", READY, || {
            let nodes: Value = serde_json::from_str(&self.k8s("kubectl get nodes -o json")?).map_err(|e| e.to_string())?;
            let ready = under(&nodes, "conditions").into_iter().flat_map(|c| c.as_array().into_iter().flatten()).any(|c| c["type"] == "Ready" && c["status"] == "True");
            ready.then_some(()).ok_or_else(|| "no node is Ready".to_string())
        });
    }

    /// One checked kubectl or helm command: what it printed.
    pub fn k8s(&self, command: &str) -> R<String> {
        let out = self.tool("sandbox_k8s", json!({"command": command}))?;
        Ok(["stdout", "output", "text"].iter().find_map(|k| out[*k].as_str()).map_or_else(|| out.to_string(), String::from))
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        if self.backend.is_some() {
            let panel = |method: &str, args: Value| panel_call(self.port(), &self.app_data(), method, &args, UP);
            // A card left open would refuse the clear below, and fails the case at the end.
            let cards = close_questions(&[&self.conv], panel);
            let mut failed = Vec::new();
            for (method, args) in self.undo_panel.iter().rev() {
                failed.extend(self.change(method, args.clone()).err());
            }
            if self.cluster {
                let _ = self.tool("sandbox_k8s_stop", json!({"remove": true}));
            }
            let _ = self.tool("sandbox_clear", json!({}));
            for script in self.undo_vm.iter().rev() {
                failed.extend(self.vm(script).err());
            }
            let volumes = if self.ready { remove_volumes(&[&self.conv], panel) } else { Vec::new() };
            let (os, paths, machine) = self.engine_paths();
            drop(self.backend.take());
            let shared = if self.own_root { None } else { shared_data() };
            crate::vm_teardown::remove_own_vm(&self.app_data(), shared.as_deref());
            // The second root's Lima VM is this case's own; `remove_own_vm` is Windows only.
            if self.own_root && self.ready && os != Os::Windows {
                failed.extend(run_limited(&mut engine::limactl(&paths).command(&["delete", "--force", machine.as_str()]), Duration::from_secs(300)).err());
            }
            for why in &failed {
                eprintln!("{}: clean-up: {why}", self.case);
            }
            fail_if_left(&cards);
            if !std::thread::panicking() {
                fail_if_volumes_left(&volumes);
                assert!(failed.is_empty(), "{}: the clean-up failed: {}", self.case, failed.join("; "));
            }
        }
    }
}

/// The live cases a module declares: `prefix_live_*`, each marked `#[ignore]` so a plain run
/// never needs an engine. Fails when their number isn't `want`.
#[track_caller]
pub fn check_cases(source: &str, prefix: &str, want: usize) {
    let lines: Vec<&str> = source.lines().map(str::trim).collect();
    let live: Vec<usize> = (0..lines.len()).filter(|i| lines[*i].starts_with(&format!("fn {prefix}live_"))).collect();
    assert_eq!(live.len(), want, "live cases starting with {prefix}live_");
    for i in live {
        assert!(i >= 2 && lines[i - 1].starts_with("#[ignore = \"live: ") && lines[i - 2] == "#[test]", "{} is not an ignored test", lines[i]);
    }
}

// ---- the cases ---------------------------------------------------------------------------

#[test]
fn builds_cases_are_discoverable() {
    check_cases(include_str!("next_builds.rs"), "builds_", 4);
    let answer = json!({"a": [{"name": "web", "ready": 1}, {"name": "db"}], "b": {"name": "x"}});
    assert_eq!(under(&answer, "name").len(), 3);
    assert_eq!(rows_naming(&answer, "web"), [&json!({"name": "web", "ready": 1})], "the row, not what holds it");
    assert_eq!(quoted("it's"), r"'it'\''s'");
    assert!(tool_answer("t", &json!({"result": {"content": [{"text": "{\"ok\": false, \"error\": \"no\"}"}]}})).unwrap_err().contains("no"));
    assert_eq!(tool_answer("t", &json!({"result": {"content": [{"text": "{\"ok\": true, \"image\": \"a\"}"}]}})).unwrap()["image"], "a");
}

#[test]
fn builds_a_cut_look_is_asked_again_and_a_cut_change_never() {
    let calls = |method: &str, args: Value, says: &str| {
        let mut calls = 0;
        let out = look_again_after(method, &args, || { calls += 1; if calls < 3 { Err(says.to_string()) } else { Ok(json!({})) } }, Duration::ZERO);
        (calls, out.is_ok())
    };
    let cut = "sandbox_rows: timed out after 30000 ms";
    assert_eq!(calls("sandbox_rows", json!({}), cut), (3, true));
    assert_eq!(calls("sandbox_schedule", json!({"action": "get"}), cut), (3, true));
    assert_eq!(calls("sandbox_schedule", json!({"action": "set"}), cut), (1, false), "it may have been done");
    assert_eq!(calls("sandbox_restore", json!({}), cut), (1, false));
    assert_eq!(calls("sandbox_rows", json!({}), "sandbox_rows refused: no"), (1, false), "a refusal is the answer");
}

/// How often `needle` stands in any layer or the config of `image`, saved uncompressed.
fn times_in_image(b: &Bench, image: &str, needle: &str) -> u64 {
    let script = format!("podman save --format docker-archive {} 2>/dev/null | grep -a -c -F -e {} || true", quoted(image), quoted(needle));
    let said = b.vm(&script).unwrap();
    said.trim().parse().unwrap_or_else(|_| panic!("grep gave no count: {said:?}"))
}

#[test]
#[ignore = "live: Ducky's backend and image VM"]
fn builds_live_a_secret_is_read_in_its_step_and_kept_nowhere() {
    let Some(mut b) = Bench::start("builds_live_a_secret_is_read_in_its_step_and_kept_nowhere") else { return };
    let nanos = b.run.ns.clone();
    let (name, value, marker) = (format!("fx{}", std::process::id()), format!("canary-secret-{nanos}"), format!("proof-{nanos}"));
    b.panel("sandbox_build_secrets", json!({"action": "add", "name": name, "value": value})).unwrap();
    b.undo_in_panel("sandbox_build_secrets", json!({"action": "remove", "name": name}));

    // The step only passes when it reads exactly the saved value; the next one must not see it.
    let hash = format!("{:x}", Sha256::digest(value.as_bytes()));
    let dockerfile = format!(
        "FROM {}\nRUN --mount=type=secret,id={name} test \"$(cat /run/secrets/{name} | tr -d '\\n' | sha256sum | cut -d' ' -f1)\" = {hash} && echo {marker} > /proof\nRUN test ! -s /run/secrets/{name}\n",
        b.image("PYTHON_IMAGE")
    );
    let built = b.build("fx-secret:1", &dockerfile, json!({"secrets": [name]})).unwrap();
    let image = built["image"].as_str().expect("the built image's name").to_string();
    assert_eq!(b.run_in(&image, "cat /proof").unwrap(), marker, "the secret's step ran");

    // The search finds what is there (the marker), so finding no secret means something.
    assert!(times_in_image(&b, &image, &marker) > 0, "the search can't see into the image's layers");
    assert_eq!(times_in_image(&b, &image, &value), 0, "the secret is in the saved image");
    let history = b.podman(&["history", "--no-trunc", "--format", "{{.CreatedBy}}", &image]).unwrap();
    assert!(history.contains(&marker) && !history.contains(&value), "the image's history: {history}");
    assert!(!built.to_string().contains(&value), "the build's answer holds the secret");
    let records = std::fs::read_to_string(b.app_data().join("sandbox-builds").join(format!("{}.json", b.conv))).unwrap();
    assert!(records.contains("fx-secret") && !records.contains(&value), "Ducky's build record holds the secret");
    // Its file left the VM's memory folder with the build.
    let left = b.vm(&format!("grep -rlsF -e {} \"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\" 2>/dev/null || true", quoted(&value))).unwrap();
    assert_eq!(left.trim(), "", "the secret's file stayed in the VM");
}

#[test]
#[ignore = "live: Ducky's backend and image VM, and the network"]
fn builds_live_an_ssh_mount_lists_the_saved_key() {
    let Some(mut b) = Bench::start("builds_live_an_ssh_mount_lists_the_saved_key") else { return };
    let base = b.image("PYTHON_IMAGE");
    let tools = b.build("fx-ssh-tools:1", &format!("FROM {base}\nRUN apk add --no-cache openssh-client openssh-keygen\n"), json!({})).unwrap();
    let tools = tools["image"].as_str().expect("the built image's name").to_string();
    // A key made for this case, never one of the person's.
    let comment = format!("key-of-{}", b.run.ns);
    let print = b.run_in(&tools, &format!("ssh-keygen -q -t ed25519 -N '' -C {comment} -f /work/fx_key && ssh-keygen -lf /work/fx_key.pub")).unwrap();
    let print = print.split_whitespace().find(|w| w.starts_with("SHA256:")).unwrap_or_else(|| panic!("no fingerprint: {print}")).to_string();
    let key = b.run.root.join("fx_key");
    std::fs::copy(b.work.join("fx_key"), &key).unwrap();
    std::fs::remove_file(b.work.join("fx_key")).unwrap();
    let secret_line = std::fs::read_to_string(&key).unwrap().lines().nth(1).expect("the key's body").to_string();

    let saved = b.panel("sandbox_build_ssh", json!({"action": "add", "path": key})).unwrap();
    // Taken back by the name Ducky gave it; the key file itself goes with the run's folder.
    b.undo_in_panel("sandbox_build_ssh", json!({"action": "remove", "path": saved["name"]}));
    let dockerfile = format!("FROM {base}\nRUN apk add --no-cache openssh-client\nRUN --mount=type=ssh ssh-add -l > /keys.txt\nRUN test -z \"$SSH_AUTH_SOCK\"\n");
    let built = b.build("fx-ssh:1", &dockerfile, json!({"ssh": true})).unwrap();
    let image = built["image"].as_str().expect("the built image's name").to_string();
    let keys = b.run_in(&image, "cat /keys.txt").unwrap();
    assert!(keys.contains(&print), "the mount listed another key: {keys}");
    assert_eq!(keys.lines().count(), 1, "only the picked key is offered: {keys}");
    assert_eq!(times_in_image(&b, &image, &secret_line), 0, "the private key is in the image");
    let left = b.vm(&format!("grep -rlsF -e {} \"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\" 2>/dev/null || true", quoted(&secret_line))).unwrap();
    assert_eq!(left.trim(), "", "the key's file stayed in the VM");
}

/// "Another PC" built these steps first and wrote them to a registry; this PC's store has
/// none of them. The first step's output is random, so the same bytes can only be that layer.
#[test]
#[ignore = "live: Ducky's backend and image VM"]
fn builds_live_a_second_build_reuses_the_registrys_layers() {
    let Some(mut b) = Bench::start("builds_live_a_second_build_reuses_the_registrys_layers") else { return };
    let port = stack_port().unwrap();
    let (registry, repo) = (format!("{}-registry", b.run.ns), format!("localhost:{port}/ducky-cache"));
    // The registry has no certificate: only this test VM trusts it, by its exact address, for
    // as long as the case runs. A running Podman service reads its registries again on HUP.
    let conf = format!("$HOME/.config/containers/registries.conf.d/{registry}.conf");
    let reread = "pkill -HUP -f 'podman .*[s]ystem service' || true";
    b.undo_in_vm(format!("podman rm -f -t 0 {registry} >/dev/null; rm -f \"{conf}\"; {reread}"));
    b.vm(&format!("mkdir -p \"${{HOME}}/.config/containers/registries.conf.d\"; printf '[[registry]]\\nlocation = \"localhost:{port}\"\\ninsecure = true\\n' > \"{conf}\"; {reread}")).unwrap();
    b.vm(&format!("podman run -d --name {registry} -p 127.0.0.1:{port}:5000 docker.io/library/registry:2.8.3 >/dev/null")).unwrap();
    wait_for("the registry", READY, || b.vm(&format!("curl -fsS http://localhost:{port}/v2/")).map(drop));

    let base = b.image("PYTHON_IMAGE");
    let steps = ["RUN head -c 24 /dev/urandom | base64 > /stamp", "RUN cp /stamp /stamp-copy"];
    let seed = format!("localhost/{}-seed:1", b.run.ns);
    let stamp = b
        .vm(&format!(
            "set -e; podman pull -q {base} >/dev/null; d=$(mktemp -d); printf '%s\\n' {} {} {} > $d/Dockerfile; podman build --layers --pull=never --tls-verify=false --cache-to {repo} -t {seed} $d >&2; rm -r $d; podman run --rm {seed} cat /stamp; podman rmi -f {seed} >&2",
            quoted(&format!("FROM {base}")),
            quoted(steps[0]),
            quoted(steps[1])
        ))
        .unwrap();
    let stamp = stamp.lines().last().unwrap_or_default().trim().to_string();
    assert!(stamp.len() >= 24, "the first build left no stamp: {stamp:?}");
    let served = |b: &Bench| b.vm(&format!("podman logs {registry} 2>&1 | grep -c 'GET /v2/ducky-cache/blobs/' || true")).unwrap().trim().parse::<u64>().unwrap();
    let before = served(&b);

    let built = b.build("fx-cache:1", &format!("FROM {base}\n{}\n{}\n", steps[0], steps[1]), json!({"cache_repo": repo})).unwrap();
    let image = built["image"].as_str().expect("the built image's name").to_string();
    assert_eq!(b.run_in(&image, "cat /stamp").unwrap(), stamp, "the step ran again instead of coming from the cache: {built}");
    assert!(served(&b) > before, "no layer was read from the registry: they were still on this PC");
}

#[test]
#[ignore = "live: Ducky's backend and image VM"]
fn builds_live_one_image_holds_x64_and_arm64() {
    let Some(b) = Bench::start("builds_live_one_image_holds_x64_and_arm64") else { return };
    // The index, not one platform's digest: each half of the build picks its own base.
    let base = pinned(&lock(), "PYTHON_IMAGE", None).unwrap();
    let built = b.build("fx-both:1", &format!("FROM {base}\nRUN uname -m > /machine\n"), json!({"platforms": ["linux/amd64", "linux/arm64"]})).unwrap();
    let image = built["image"].as_str().expect("the built image's name").to_string();
    let list: Value = serde_json::from_str(&b.podman(&["manifest", "inspect", &image]).unwrap()).unwrap();
    let mut has: Vec<&str> = under(&list, "architecture").into_iter().filter_map(Value::as_str).collect();
    has.sort_unstable();
    assert_eq!(has, ["amd64", "arm64"], "{list}");
    for (platform, machine) in [("linux/amd64", "x86_64"), ("linux/arm64", "aarch64")] {
        let said = b.podman(&["run", "--rm", "--network", "none", "--platform", platform, &image, "cat", "/machine"]).unwrap();
        assert_eq!(said.trim(), machine, "{platform}: its RUN step ran on another machine");
    }
}
