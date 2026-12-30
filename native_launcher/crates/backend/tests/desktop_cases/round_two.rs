//! Live: the second round of features. `smoke_*` is the first case of each group, `next_*` the
//! rest; all run only with `--ignored`:
//!   cargo test -p backend --test desktop_cases -- --ignored round_two:: --test-threads=1
//!
//! Each case starts the real `Ducky-Backend` in its own data folder (or `WALLS_LIVE_DATA`),
//! opens a made-up chat, and calls what the Sandbox tab and an agent call. It then looks at what
//! really happened through [`SERVER`], a small program that runs inside the containers: what the
//! kernel says, what a file holds, which boot answers. A reply's own words are read only where a
//! feature's answer is the feature. A PC with no engine prints `DUCKY-SKIP`.
//!
//! Clean-up is [`Duck`]'s `Drop`, so it runs after a failed assert too: settings a case turned
//! on go back first ([`Duck::later`]), then its stacks, containers, volumes and sandboxes.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::next_builds::{look_again, no_cluster};
use crate::support::*;
use crate::this_pc::{self, SLOWER};

type R<T> = Result<T, String>;

/// A call that answers at once.
const CALL: Duration = Duration::from_secs(120 * SLOWER);
/// The first open, pull or build of a run: the VM and the base image may download.
const UP: Duration = Duration::from_secs(30 * 60 * SLOWER);
/// A change to show: a row's new state, a container that answers.
const SOON: Duration = Duration::from_secs(90 * SLOWER);
/// A job: a copy, a build from cached layers, a stack start.
const JOB: Duration = Duration::from_secs(240 * SLOWER);
/// What one case may take once its image is there; a longer one says so.
const CASE: Duration = Duration::from_secs(5 * 60);

/// Runs in the containers, on 8080: `/up` its boot id, `/bump` counts in memory, `/sh` runs a
/// command, `/say` and `/many` write to the log.
const SERVER: &str = r#"
import http.server, os, subprocess, threading
boot, count, lock = os.urandom(4).hex(), 0, threading.Lock()

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def answer(self, text, code=200):
        body = text.encode()
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        global count
        if self.path == "/up":
            self.answer(boot)
        elif self.path == "/bump":
            with lock:
                count += 1
                now = count
            self.answer(f"{boot} {now}")
        else:
            self.answer("no such page", 404)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0))).decode()
        if self.path == "/sh":
            ran = subprocess.run(["sh", "-c", body], capture_output=True, text=True)
            self.answer(ran.stdout + ran.stderr, 200 if ran.returncode == 0 else 500)
        elif self.path == "/say":
            print(body, flush=True)
            self.answer("said")
        elif self.path == "/many":
            print("\n".join(f"line {i} of {body}" for i in range(1, int(body) + 1)), flush=True)
            self.answer("said")
        else:
            self.answer("no such page", 404)

http.server.ThreadingHTTPServer(("0.0.0.0", 8080), Handler).serve_forever()
"#;

// ---- HTTP, the test backend and a chat's tools --------------------------------------------

struct Http {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

/// One HTTP/1.0 request (never answered in chunks) to 127.0.0.1:`port`.
fn http(port: u16, method: &str, path: &str, headers: &[(&str, String)], body: &str, limit: Duration) -> R<Http> {
    let what = format!("{method} 127.0.0.1:{port}{path}");
    let said = |e: std::io::Error| why(&e, limit, &what);
    let mut stream = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), limit.min(Duration::from_secs(10))).map_err(said)?;
    stream.set_read_timeout(Some(limit)).map_err(said)?;
    stream.set_write_timeout(Some(limit)).map_err(said)?;
    let mut request = format!("{method} {path} HTTP/1.0\r\nContent-Length: {}\r\n", body.len());
    if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host")) {
        request.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    stream.write_all(format!("{request}\r\n{body}").as_bytes()).map_err(said)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(said)?;
    parse_http(&raw).ok_or_else(|| format!("{what}: no HTTP answer ({} bytes)", raw.len()))
}

fn parse_http(raw: &[u8]) -> Option<Http> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut lines = head.lines();
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    Some(Http { status, headers, body: body.to_string() })
}

/// A GET that must answer 200.
fn get(port: u16, path: &str) -> R<String> {
    let answer = http(port, "GET", path, &[], "", Duration::from_secs(10))?;
    if answer.status == 200 { Ok(answer.body) } else { Err(format!("GET :{port}{path}: HTTP {} {}", answer.status, answer.body)) }
}

/// `command` in the container that publishes `port`: what it printed, or its failure.
fn sh(port: u16, command: &str) -> R<String> {
    let answer = http(port, "POST", "/sh", &[], command, SOON)?;
    if answer.status == 200 { Ok(answer.body.trim().to_string()) } else { Err(format!("`{command}`: {}", answer.body.trim())) }
}

/// The counter in the memory of the container at `port`: (its boot, the new count).
fn bump(port: u16) -> R<(String, u64)> {
    let text = get(port, "/bump")?;
    let (boot, count) = text.split_once(' ').ok_or_else(|| format!("an odd count: {text}"))?;
    Ok((boot.to_string(), count.trim().parse::<u64>().map_err(|e| format!("{text}: {e}"))?))
}

static RPC: AtomicU64 = AtomicU64::new(1);

/// One made-up chat's tools, over `/mcp`.
#[derive(Clone)]
struct Chat {
    port: u16,
    session: String,
    conv: String,
    /// The chat's `work` folder on this PC.
    work: PathBuf,
}

impl Chat {
    fn rpc(&self, mut message: Value, identity: Option<String>, limit: Duration) -> R<(Value, Http)> {
        message["jsonrpc"] = "2.0".into();
        let mut headers = vec![("Content-Type", "application/json".to_string()), ("Accept", "application/json, text/event-stream".to_string()), (MCP_TOKEN_HEADER, mcp_token(self.port))];
        if !self.session.is_empty() {
            headers.push(("mcp-session-id", self.session.clone()));
        }
        headers.extend(identity.map(|who| ("x-ducky-identity", who)));
        let answer = http(self.port, "POST", "/mcp", &headers, &message.to_string(), limit).map_err(|e| format!("{}: {e}", asked(&message)))?;
        if answer.status >= 400 {
            return Err(format!("{}: HTTP {} {}", asked(&message), answer.status, answer.body));
        }
        let body = answer.body.trim();
        // An event stream's answer is its last `data:` line.
        let data = if body.starts_with('{') { body } else { body.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).rfind(|d| !d.is_empty()).unwrap_or_default() };
        let value = if data.is_empty() { Value::Null } else { serde_json::from_str(data).map_err(|e| format!("{}: {e}: {data}", asked(&message)))? };
        Ok((value, answer))
    }

    fn open(port: u16, conv: &str) -> R<Chat> {
        let mut chat = Chat { port, session: String::new(), conv: conv.into(), work: PathBuf::new() };
        let who = json!({"conv_id": conv, "agent_id": conv, "run_id": format!("round-two-{conv}")}).to_string();
        let hello = json!({"id": RPC.fetch_add(1, Ordering::Relaxed), "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "round-two", "version": "1"}}});
        let (value, answer) = chat.rpc(hello, Some(who), CALL)?;
        chat.session = answer.headers.iter().find(|(k, _)| k == "mcp-session-id").map(|(_, v)| v.clone()).ok_or_else(|| format!("initialize gave no session: {value}"))?;
        chat.rpc(json!({"method": "notifications/initialized"}), None, CALL)?;
        Ok(chat)
    }

    /// An agent's call: its answer as JSON (plain text as a string), a refusal as `Err`.
    fn tool(&self, name: &str, args: Value, limit: Duration) -> R<Value> {
        let call = json!({"id": RPC.fetch_add(1, Ordering::Relaxed), "method": "tools/call", "params": {"name": name, "arguments": args}});
        let (answer, _) = self.rpc(call, None, limit)?;
        let text: Vec<&str> = answer["result"]["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect();
        let text = text.join("\n");
        eprintln!("round two: {name} -> {}", text.chars().take(500).collect::<String>());
        if !answer["result"].is_object() {
            return Err(format!("{name}: {answer}"));
        }
        let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| text.clone().into());
        if answer["result"]["isError"] == true || value["ok"] == false {
            return Err(format!("{name}: {text}"));
        }
        Ok(value)
    }

    #[track_caller]
    fn ok(&self, name: &str, args: Value, limit: Duration) -> Value {
        self.tool(name, args, limit).unwrap_or_else(|why| panic!("{why}"))
    }

    /// Writes `text` to `work/<rel>`; answers the path as Ducky's tools read it.
    fn write(&self, rel: &str, text: &str) -> String {
        let path = self.work.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        sandbox_rel(&self.work, rel)
    }
}

/// The test backend, stopped when this drops (stdin closes first: its normal stop).
struct Backend {
    child: Child,
    stdin: Stdin,
    /// What this stand-in for Ducky's window picks in the next file box.
    pick: Arc<Mutex<Option<String>>>,
    port: u16,
}

type Stdin = Arc<Mutex<Option<ChildStdin>>>;

/// One call of the window to the backend, a line on its stdin.
fn window_says(stdin: &Stdin, id: &Value, name: &str, args: Value) {
    if let Some(stdin) = stdin.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = writeln!(stdin, "{}", json!({"t": "call", "id": id, "name": name, "args": args})).and_then(|()| stdin.flush());
    }
}

impl Backend {
    fn start(root: &Path) -> R<Backend> {
        let exe = ["DUCKY_IMAGES_BACKEND", "WALLS_LIVE_BACKEND"].iter().find_map(std::env::var_os).map(PathBuf::from).or_else(|| option_env!("CARGO_BIN_EXE_Ducky-Backend").map(PathBuf::from)).filter(|p| p.is_file()).ok_or("no Ducky-Backend binary: run through `cargo test -p backend`")?;
        let (home, roaming, tmp, local) = (root.join("home"), root.join("roaming"), root.join("tmp"), local_data(shared_data(), root.join("local")));
        for dir in [&home, &roaming, &tmp, &local] {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        this_pc::keychain(&home);
        let mut cmd = Command::new(&exe);
        // No secret of the person who runs the tests reaches the backend.
        for (name, _) in std::env::vars_os() {
            let upper = name.to_string_lossy().to_ascii_uppercase();
            if ["TOKEN", "SECRET", "PASSWORD", "API_KEY", "CREDENTIAL"].iter().any(|w| upper.contains(w)) {
                cmd.env_remove(name);
            }
        }
        cmd.args(["--port", "0"]).env("DUCKY_TESTS_ISOLATED_APPDATA", "1").env("DUCKY_MCP_PUBLISH", "off").env("DUCKY_WORKFLOW_SCHEDULER", "off");
        for (name, dir) in [("HOME", &home), ("USERPROFILE", &home), ("LOCALAPPDATA", &local), ("XDG_DATA_HOME", &local), ("APPDATA", &roaming), ("XDG_CONFIG_HOME", &roaming), ("XDG_CACHE_HOME", &tmp), ("TMP", &tmp), ("TEMP", &tmp), ("TMPDIR", &tmp)] {
            cmd.env(name, dir);
        }
        let mut child = cmd.current_dir(root).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().map_err(|e| format!("start {}: {e}", exe.display()))?;
        let (stdin, stdout) = (Arc::new(Mutex::new(child.stdin.take())), child.stdout.take());
        let pick = Arc::new(Mutex::new(None));
        let mut backend = Backend { child, stdin: Arc::clone(&stdin), pick: Arc::clone(&pick), port: 0 };
        let (tx, rx) = mpsc::channel();
        // Reads on after the hello, so the backend never blocks on a full pipe; a file box is
        // answered as the window does, with the next pick or a cancel.
        std::thread::spawn(move || {
            for line in stdout.map(BufReader::new).into_iter().flat_map(|r| r.lines().map_while(Result::ok)) {
                let event: Value = serde_json::from_str(&line).unwrap_or_default();
                if event["t"] == "event" && event["name"] == "dialog" {
                    let picked: Option<String> = pick.lock().unwrap_or_else(|e| e.into_inner()).take();
                    window_says(&stdin, &event["data"]["id"], "__dialog_result", json!([picked]));
                }
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        while backend.port == 0 {
            let line = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|_| "Ducky-Backend said no hello within 60 s")?;
            let Some(hello) = serde_json::from_str::<Value>(&line).ok().filter(|h| h["t"] == "hello") else { continue };
            backend.port = hello["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).ok_or_else(|| format!("hello without a port: {line}"))?;
            remember_mcp_token(backend.port, &hello);
        }
        Ok(backend)
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        drop(self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- one case's Ducky ---------------------------------------------------------------------

/// Asks `look` once a second until it answers, or fails with its last reason. Each look is a
/// call on the engine: asked faster, the waiting itself keeps a small VM busy.
fn wait_for<T>(what: &str, limit: Duration, mut look: impl FnMut() -> R<T>) -> R<T> {
    let deadline = Instant::now() + limit;
    loop {
        match look() {
            Ok(seen) => return Ok(seen),
            Err(why) if Instant::now() >= deadline => return Err(format!("{what}: not within {} s: {why}", limit.as_secs())),
            Err(_) => std::thread::sleep(Duration::from_secs(1)),
        }
    }
}

/// The first value under one of `keys`, however deep: a reply nests its answer where it likes.
fn find<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    match value {
        Value::Object(map) => keys.iter().find_map(|k| map.get(*k).filter(|v| !v.is_null())).or_else(|| map.values().find_map(|v| find(v, keys))),
        Value::Array(list) => list.iter().find_map(|v| find(v, keys)),
        _ => None,
    }
}

fn find_text(value: &Value, keys: &[&str]) -> Option<String> {
    find(value, keys).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from)
}

/// The first object, however deep, whose `key` is `is`: one entry of a list, wherever it nests.
fn entry<'a>(value: &'a Value, key: &str, is: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) if map.get(key).is_some_and(|v| v == is) => Some(value),
        Value::Object(map) => map.values().find_map(|v| entry(v, key, is)),
        Value::Array(list) => list.iter().find_map(|v| entry(v, key, is)),
        _ => None,
    }
}

fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Every file under `dir` by its own name, with its text: where a copy put the folder itself
/// is the copy's business, what is in it is not.
fn files_under(dir: &Path) -> BTreeMap<String, String> {
    let (mut out, mut dirs) = (BTreeMap::new(), vec![dir.to_path_buf()]);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.path().is_dir() {
                dirs.push(entry.path());
            } else {
                out.insert(entry.file_name().to_string_lossy().into_owned(), std::fs::read_to_string(entry.path()).unwrap_or_default());
            }
        }
    }
    out
}

/// One case at a time in this file: each brings up a backend, and some change the whole VM.
static SERIAL: Mutex<()> = Mutex::new(());

struct Duck {
    case: &'static str,
    backend: Option<Backend>,
    chats: Vec<Chat>,
    stacks: RefCell<Vec<(Chat, String)>>,
    undo: RefCell<Vec<(&'static str, Value)>>,
    began: Cell<Instant>,
    run: Run,
    _vm: VmShare,
    _serial: MutexGuard<'static, ()>,
}

impl Duck {
    /// A Ducky with one chat, its sandbox and the engine ready. `vm`: [`vm_shared`], or
    /// [`vm_alone`] for a case that changes the VM under everybody. None: no engine here.
    fn start(case: &'static str, vm: fn() -> VmShare) -> Option<Duck> {
        if native_platform().is_none() {
            eprintln!("DUCKY-SKIP {case}: {} has no Linux image platform", std::env::consts::ARCH);
            return None;
        }
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let vm = vm();
        let run = Run::new();
        let backend = Backend::start(&run.root).unwrap_or_else(|why| panic!("{case}: {why}"));
        let mut duck = Duck { case, backend: Some(backend), chats: Vec::new(), stacks: RefCell::default(), undo: RefCell::default(), began: Cell::new(Instant::now()), run, _vm: vm, _serial: serial };
        let me = duck.chat("one");
        let ready = vm_up_once(|| panel_call(duck.port(), &duck.data(), "sandbox_vm_start", &json!({}), UP)).map(|()| engine_gate(engine_required(), || me.tool("sandbox_open", json!({}), STATUS), VM_UP).unwrap_or_else(|why| panic!("{case}: {why}")));
        if let Some(why) = ready.unwrap_or_else(Some) {
            assert!(!engine_required(), "{case}: {REQUIRE_ENGINE} is set and {why}");
            eprintln!("DUCKY-SKIP {case}: {why}");
            return None;
        }
        Some(duck)
    }

    fn port(&self) -> u16 {
        self.backend.as_ref().expect("a running backend").port
    }

    fn data(&self) -> PathBuf {
        shared_data().unwrap_or_else(|| self.run.root.join("local")).join("UEFN-Ducky")
    }

    /// One more chat with its own sandbox, allowed everything (nobody answers a card here).
    fn chat(&mut self, label: &str) -> Chat {
        self.chat_from(label, json!({}))
    }

    /// [`Duck::chat`], its sandbox opened with `open`'s arguments.
    fn chat_from(&mut self, label: &str, open: Value) -> Chat {
        let conv = format!("{}-{label}", self.run.ns).to_ascii_lowercase();
        let mut chat = Chat::open(self.port(), &conv).unwrap_or_else(|why| panic!("{}: {why}", self.case));
        self.chats.push(chat.clone());
        allow_everything(self.port(), &self.data(), &conv).unwrap_or_else(|why| panic!("{}: {why}", self.case));
        let open = chat.ok("sandbox_open", open, UP);
        chat.work = open["work"].as_str().map(PathBuf::from).unwrap_or_else(|| panic!("sandbox_open named no work folder: {open}"));
        *self.chats.last_mut().unwrap() = chat.clone();
        chat
    }

    fn me(&self) -> Chat {
        self.chats[0].clone()
    }

    /// The person's click in the Sandbox tab: the answer, a refusal as `Err`.
    fn click(&self, method: &str, args: Value) -> R<Value> {
        let answer = look_again(method, &args, || panel_call(self.port(), &self.data(), method, &args, CALL))?;
        eprintln!("round two: {method} -> {}", answer.to_string().chars().take(500).collect::<String>());
        if answer["ok"] == false {
            return Err(format!("{method} ({}): {}", answer["code"].as_str().unwrap_or("no code"), answer["error"].as_str().unwrap_or("no reason")));
        }
        Ok(answer)
    }

    /// A click that must work; one that started a job is followed to the job's end. Answers
    /// `{answer, job}`, to be read with [`find`].
    #[track_caller]
    fn done(&self, method: &str, args: Value) -> Value {
        self.done_in(JOB, method, args)
    }

    #[track_caller]
    fn done_in(&self, limit: Duration, method: &str, args: Value) -> Value {
        self.try_in(limit, method, args).unwrap_or_else(|why| panic!("{why}"))
    }

    /// [`Duck::done_in`], a refusal and a job that failed as `Err`.
    fn try_in(&self, limit: Duration, method: &str, args: Value) -> R<Value> {
        let answer = self.click(method, args)?;
        let word = |v: &Value| v.as_str().map(String::from).or_else(|| v.as_u64().map(|n| n.to_string()));
        let Some(id) = [&answer["job"]["id"], &answer["job"], &answer["job_id"]].into_iter().find_map(word) else { return Ok(json!({"answer": answer})) };
        let job = wait_for(&format!("{method}'s job {id}"), limit, || {
            let job = self.click("sandbox_job", json!({"job_id": id}))?["job"].clone();
            if ["queued", "running"].contains(&job["state"].as_str().unwrap_or("running")) { Err(job.to_string()) } else { Ok(job) }
        })?;
        if !["done", "succeeded", "completed"].contains(&job["state"].as_str().unwrap_or_default()) {
            return Err(format!("{method}: {job}"));
        }
        Ok(json!({"answer": answer, "job": job}))
    }

    /// A folder copy as the tab does it: counted, confirmed, followed to its end.
    #[track_caller]
    fn copy_folder(&self, row: &Value, direction: &str, host: &Path, guest: &str) {
        let call = |direction: &str, confirm: &Value| {
            let args = json!({"row_id": row, "direction": direction, "host_path": path_text(host), "guest_path": guest, "confirm": confirm});
            self.click("sandbox_folder_copy", args)
        };
        let counted = call(direction, &json!("")).unwrap_or_else(|why| panic!("{why}"));
        let started = call(direction, &counted["confirm"]).unwrap_or_else(|why| panic!("{why}"));
        let job = wait_for("the folder copy", JOB, || {
            let job = call("status", &started["job"]["id"])?["job"].clone();
            if job["state"] == "running" { Err(job.to_string()) } else { Ok(job) }
        });
        let job = job.unwrap_or_else(|why| panic!("{why}"));
        assert_eq!(job["result"]["ok"], true, "the copy {direction}: {job}");
    }

    /// A click Ducky must refuse with a reason; a call it doesn't know is no refusal.
    #[track_caller]
    fn refused(&self, method: &str, args: Value) -> String {
        let why = self.click(method, args).err().unwrap_or_else(|| panic!("{method} was not refused"));
        assert!(why.starts_with(&format!("{method} (")) && !why.contains("(unsupported)"), "{method} broke instead of refusing: {why}");
        why
    }

    /// A click for the clean-up, newest first: puts back what the case turned on.
    fn later(&self, method: &'static str, args: Value) {
        self.undo.borrow_mut().push((method, args));
    }

    /// The tab's rows of this case's chats, and the page's generation.
    fn rows(&self) -> R<(Vec<Value>, Value)> {
        let (mut rows, mut cursor) = (Vec::new(), String::new());
        loop {
            let page = self.click("sandbox_rows", json!({"cursor": cursor, "kind": "service"}))?;
            rows.extend(page["items"].as_array().into_iter().flatten().filter(|r| self.chats.iter().any(|c| r["conv_id"] == c.conv.as_str())).cloned());
            match page["next_cursor"].as_str().filter(|c| !c.is_empty()) {
                Some(next) => cursor = next.into(),
                None => return Ok((rows, page["generation"].clone())),
            }
        }
    }

    /// The row of the container or service `name`, once the engine says it is in `state`.
    #[track_caller]
    fn row(&self, name: &str, state: &str) -> Value {
        let found = wait_for(&format!("{name} {state}"), SOON, || {
            let rows = self.rows()?.0;
            rows.iter().find(|r| named(r, name) && r["engine_state"] == state).cloned().ok_or_else(|| format!("{rows:?}"))
        });
        found.unwrap_or_else(|why| panic!("{why}"))
    }

    /// The image with [`SERVER`] in it, built by this case's chat: its full name. A stack
    /// names it by its tag, `server:1`.
    fn image(&self) -> String {
        self.build("server", "server:1", "", &[])
    }

    /// Builds `tag` from the pinned base, [`SERVER`], `files` (copied to `/`) and `steps`. The
    /// base may download here, so the case's own time starts when it is done.
    fn build(&self, folder: &str, tag: &str, steps: &str, files: &[(&str, &str)]) -> String {
        let me = self.me();
        me.write(&format!("{folder}/server.py"), SERVER);
        let mut copies = String::from("COPY server.py /server.py\n");
        for (name, text) in files {
            me.write(&format!("{folder}/{name}"), text);
            copies.push_str(&format!("COPY {name} /{name}\n"));
        }
        me.write(&format!("{folder}/Dockerfile"), &format!("FROM {}\n{copies}{steps}\nCMD [\"python3\", \"-u\", \"/server.py\"]\n", base()));
        let built = me.ok("sandbox_image_build", json!({"context": sandbox_rel(&me.work, folder), "tag": tag}), UP);
        self.began.set(Instant::now());
        let image = built["image"].as_str().unwrap_or_else(|| panic!("the build named no image: {built}"));
        // The store's own name: without it a container create asks Docker Hub.
        if image.starts_with("localhost/") { image.to_string() } else { format!("localhost/{image}") }
    }

    /// Presses Start on the made container `name`: a create leaves it stopped.
    #[track_caller]
    fn press_start(&self, name: &str) {
        let running = wait_for(&format!("the start of {name}"), SOON, || {
            let (rows, generation) = self.rows()?;
            let row = rows.iter().find(|r| named(r, name)).ok_or_else(|| format!("no row yet: {rows:?}"))?;
            if row["engine_state"] != "running" {
                self.click("sandbox_action", json!({"row_id": row["id"], "action": "start", "generation": generation}))?;
                return Err(format!("started, not running yet: {row}"));
            }
            Ok(())
        });
        running.unwrap_or_else(|why| panic!("{why}"));
    }

    /// Makes the container `name` from `image` as the run form does, starts it and waits until it answers;
    /// `more` adds to its spec. Answers its port on this PC.
    #[track_caller]
    fn container(&self, name: &str, image: &str, more: Value) -> u16 {
        let port = stack_port().unwrap();
        let mut spec = json!({"chat_id": self.me().conv, "name": name, "image": image, "ports": [{"guest_port": 8080, "host_port": port}], "limits": {"memory_mb": 256, "cpus": 0.5}});
        for (key, value) in more.as_object().into_iter().flatten() {
            spec[key] = value.clone();
        }
        self.done("sandbox_container_create", json!({"spec": spec, "generation": 0}));
        self.press_start(name);
        self.answers(port);
        port
    }

    /// Waits until the container at `port` answers; its boot id.
    #[track_caller]
    fn answers(&self, port: u16) -> String {
        wait_for(&format!("an answer on port {port}"), SOON, || get(port, "/up")).unwrap_or_else(|why| panic!("{why}"))
    }

    /// Starts the stack `name` from `text` as an agent does: checked first, then that revision.
    #[track_caller]
    fn stack(&self, name: &str, text: &str) {
        let me = self.me();
        let file = me.write(&format!("{name}/compose.yaml"), text);
        self.stacks.borrow_mut().push((me.clone(), name.into()));
        let deadline = Instant::now() + JOB;
        let up = || {
            let checked = me.tool("sandbox_stack_up", json!({"file": file, "name": name}), CALL)?;
            let revision = checked["revision"].as_str().ok_or_else(|| format!("no revision: {checked}"))?;
            me.tool("sandbox_stack_up", json!({"file": file, "name": name, "revision": revision}), CALL)
        };
        // docker-compose may still download, and another case's change makes a check stale.
        while let Err(why) = up() {
            let again = ["still running", "stale", "preview again", "downloading", "again in a"].iter().any(|w| why.contains(w));
            assert!(again && Instant::now() < deadline, "the stack {name} did not start: {why}");
            std::thread::sleep(Duration::from_secs(5));
        }
    }

    /// The newest build of `tag` after build number `after`, as the Builds page lists it.
    fn newest_build(&self, tag: &str, after: u64) -> R<Value> {
        let page = self.click("sandbox_build_history", json!({"chat_id": self.me().conv}))?;
        let found = page["items"].as_array().into_iter().flatten().find(|b| b["request"]["tag"].as_str().is_some_and(|t| t.ends_with(tag)) && b["build"].as_u64() > Some(after));
        found.cloned().ok_or_else(|| format!("no build of {tag} after {after} yet"))
    }

    /// This case's saved volume `name`, as the Volumes page lists it.
    #[track_caller]
    fn volume(&self, name: &str) -> Value {
        let found = wait_for(&format!("the volume {name}"), SOON, || {
            let page = self.click("sandbox_volumes", json!({}))?;
            page["volumes"].as_array().into_iter().flatten().find(|v| v["name"] == name && v["owner"]["conv_id"] == self.me().conv.as_str()).cloned().ok_or_else(|| page.to_string())
        });
        found.unwrap_or_else(|why| panic!("{why}"))
    }

    /// Picks `path` in the backend's next file box, as the person does in Ducky's window. A
    /// backend shows its boxes only to a window that spoke once: the empty answer is that word.
    fn pick(&self, path: &Path) {
        let backend = self.backend.as_ref().expect("a running backend");
        window_says(&backend.stdin, &json!("no such box"), "__dialog_result", json!([null]));
        *backend.pick.lock().unwrap_or_else(|e| e.into_inner()) = Some(path_text(path));
        std::thread::sleep(Duration::from_millis(300));
    }

    /// Puts a stopwatch line under the case; over [`CASE`] it says so, a slow PC is no failure.
    fn finish(&self) {
        let took = self.began.get().elapsed();
        eprintln!("round two: {} took {} s{}", self.case, took.as_secs(), if took > CASE { ", longer than its 5 minutes" } else { "" });
    }
}

impl Drop for Duck {
    fn drop(&mut self) {
        let convs: Vec<String> = self.chats.iter().map(|c| c.conv.clone()).collect();
        let convs: Vec<&str> = convs.iter().map(String::as_str).collect();
        let panel = |method: &str, args: Value| panel_call(self.port(), &self.data(), method, &args, CALL);
        // An open card would refuse the clean-up below.
        let left = close_questions(&convs, panel);
        let undo: Vec<_> = self.undo.borrow_mut().drain(..).rev().collect();
        // A template goes only once the sandboxes made from it are cleared: tried again below.
        let refused: Vec<_> = undo.into_iter().filter(|(method, args)| self.click(method, args.clone()).is_err()).collect();
        for (chat, name) in self.stacks.borrow().iter() {
            let _ = chat.tool("sandbox_stack_down", json!({"name": name}), CALL);
        }
        // A saved container outlives its sandbox's clear: deleted as the person does. One that
        // ignores the stop takes the engine's 10 s, and holds its volumes until then.
        let gone = wait_for("the containers' delete", SOON, || {
            let (rows, generation) = self.rows()?;
            for row in rows.iter().filter(|r| r["engine_state"] != "stopping") {
                let _ = self.click("sandbox_action", json!({"row_id": row["id"], "action": "delete", "generation": generation}));
            }
            if rows.is_empty() { Ok(()) } else { Err(format!("{} left", rows.len())) }
        });
        if let Err(why) = gone {
            eprintln!("round two: clean-up: {why}");
        }
        let volumes = remove_volumes(&convs, |method, args| self.click(method, args));
        for chat in &self.chats {
            let _ = chat.tool("sandbox_clear", json!({}), CALL);
        }
        for (method, args) in refused {
            if let Err(why) = self.click(method, args) {
                eprintln!("round two: clean-up: {why}");
            }
        }
        let data = self.data();
        drop(self.backend.take());
        crate::vm_teardown::remove_own_vm(&data, shared_data().as_deref());
        fail_if_left(&left);
        fail_if_volumes_left(&volumes);
    }
}

/// The pinned Python image, for this PC.
fn base() -> String {
    pinned(&lock(), "PYTHON_IMAGE", native_platform()).unwrap()
}

fn detail(row: &Value) -> Value {
    serde_json::from_str(row["detail"].as_str().unwrap_or_default()).unwrap_or_default()
}

/// Is this the row of the lone container or the stack service `name`?
fn named(row: &Value, name: &str) -> bool {
    let (engine, detail) = (row["name"].as_str().unwrap_or_default(), detail(row));
    engine == name || engine.ends_with(&format!("-{name}")) || engine.contains(&format!("-{name}-")) || detail["service"] == name || detail["given"] == name
}

/// The id of the stack a service's row belongs to, as the tab's buttons name it.
fn stack_id(row: &Value) -> String {
    format!("stack:{}/{}", row["conv_id"].as_str().unwrap_or_default(), detail(row)["project"].as_str().unwrap_or_default())
}

/// A stack of [`Duck::image`]'s servers: each service with its port on this PC.
fn servers(services: &[(&str, u16)]) -> String {
    services.iter().fold(String::from("services:\n"), |text, (name, port)| text + &format!("  {name}:\n    image: server:1\n    ports: [\"127.0.0.1:{port}:8080\"]\n"))
}

/// The case names of this file, live ones only, read from its own source.
fn live_cases() -> Vec<&'static str> {
    let source = include_str!("round_two.rs");
    source.split("#[ignore = \"live: ").skip(1).filter_map(|rest| rest.split_once("\nfn ")?.1.split('(').next()).collect()
}

/// The runs pick cases by a piece of their name: each of these must be a smoke or a next one,
/// and none may slip into another suite's run.
#[test]
fn round_two_cases_are_named_for_their_run() {
    let cases = live_cases();
    assert!(!cases.is_empty());
    for case in &cases {
        assert!(case.starts_with("smoke_") || case.starts_with("next_"), "{case}");
        for other in ["fixture_", "project_", "data_", "images_", "soak_"] {
            assert!(!case.contains(other), "{case} would run with {other}");
        }
    }
    assert_eq!(cases.iter().collect::<BTreeSet<_>>().len(), cases.len(), "{cases:?}");
}

#[test]
fn round_two_reads_a_nested_answer_and_an_http_reply() {
    let answer = json!({"answer": {"ok": true, "image": null}, "job": {"result": [{"image": "a:1"}]}});
    assert_eq!(find_text(&answer, &["image"]).as_deref(), Some("a:1"), "an empty field is passed over");
    assert_eq!(find(&answer, &["nothing"]), None);
    assert_eq!(entry(&answer, "image", "a:1"), Some(&json!({"image": "a:1"})));
    let reply = parse_http(b"HTTP/1.0 404 Not Found\r\nX-One: 1\r\n\r\nno such page").unwrap();
    assert_eq!((reply.status, reply.body.as_str(), reply.headers[0].0.as_str()), (404, "no such page", "x-one"));
    assert!(parse_http(b"").is_none(), "a connection closed without a word is no answer");
}

// ---- containers, files, run line, images, logs --------------------------------------------

/// A paused stack holds still as a whole and goes on where it was: 41 before, 42 after.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn smoke_a_paused_stack_goes_on_with_its_memory() {
    let Some(d) = Duck::start("smoke_a_paused_stack_goes_on_with_its_memory", vm_shared) else { return };
    let (web, side) = (stack_port().unwrap(), stack_port().unwrap());
    d.image();
    d.stack("shop", &servers(&[("web", web), ("side", side)]));
    let boots = (d.answers(web), d.answers(side));
    for n in 1..=41 {
        assert_eq!(bump(web).unwrap(), (boots.0.clone(), n));
    }

    let id = stack_id(&d.row("web", "running"));
    d.done("sandbox_container_state", json!({"row_id": id, "action": "pause"}));
    d.row("web", "paused");
    d.row("side", "paused");
    // `/up` counts nothing: a request answered only after the resume doesn't move the counter.
    let held = http(web, "GET", "/up", &[], "", Duration::from_secs(4));
    assert!(held.is_err(), "a paused service answered");

    d.done("sandbox_container_state", json!({"row_id": id, "action": "resume"}));
    d.row("web", "running");
    d.row("side", "running");
    let after = wait_for("the counter after the resume", SOON, || bump(web)).unwrap();
    assert_eq!(after, (boots.0, 42), "the same process counts on from 41");
    assert_eq!(d.answers(side), boots.1, "the other service was not started again");
    d.finish();
}

/// A new name changes nothing else: the caps hold now and after a restart.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_renamed_container_keeps_its_caps() {
    let Some(d) = Duck::start("next_a_renamed_container_keeps_its_caps", vm_shared) else { return };
    let port = d.container("before", &d.image(), json!({}));
    let caps = || sh(port, "cat /sys/fs/cgroup/memory.max /sys/fs/cgroup/cpu.max").unwrap();
    // What Ducky itself holds for the row: the caps it would set again.
    let held = |name: &str| {
        let limits = d.me().ok("sandbox_limits", json!({}), CALL).to_string();
        assert!(limits.contains(name) && limits.contains("256"), "{name} without its 256 MB: {limits}");
    };
    let (kernel, boot) = (caps(), d.answers(port));
    held("before");

    let row = d.row("before", "running");
    d.done("sandbox_container_rename", json!({"row_id": row["id"], "name": "after"}));
    let row = d.row("after", "running");
    assert!(!d.rows().unwrap().0.iter().any(|r| named(r, "before")), "the old name is gone");
    assert_eq!((caps(), d.answers(port)), (kernel.clone(), boot.clone()), "a rename restarts nothing");
    held("after");

    let generation = d.rows().unwrap().1;
    d.done("sandbox_action", json!({"row_id": row["id"], "action": "restart", "generation": generation}));
    let again = wait_for("the restarted container", SOON, || get(port, "/up").and_then(|b| if b == boot { Err("still the old one".into()) } else { Ok(b) }));
    again.unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(caps(), kernel, "the caps came back with the restart");
    d.finish();
}

/// What was changed by hand is in the saved image, and the container it came from runs on.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_container_saved_as_an_image_runs() {
    let Some(d) = Duck::start("next_a_container_saved_as_an_image_runs", vm_shared) else { return };
    let port = d.container("source", &d.image(), json!({}));
    let (boot, _) = bump(port).unwrap();
    sh(port, "echo made by hand > /made.txt").unwrap();

    let row = d.row("source", "running");
    let saved = d.done("sandbox_container_save_image", json!({"row_id": row["id"], "tag": "saved:1"}));
    let after = wait_for("the source after the save", SOON, || bump(port)).unwrap();
    assert_eq!(after, (boot, 2), "the source was only paused");

    let image = find_text(&saved, &["image", "tag"]).unwrap_or_else(|| "saved:1".into());
    let run = d.me().ok("sandbox_run", json!({"command": "cat /made.txt", "image": image}), JOB);
    assert_eq!((run["exit_code"].as_i64(), run["output"].as_str().map(str::trim)), (Some(0), Some("made by hand")), "{run}");
    d.finish();
}

/// A config file is changed in a running container with its owner and mode kept, a stale edit
/// is refused, and a folder goes in and comes back the same.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_config_file_is_edited_and_a_folder_goes_in_and_out() {
    let Some(d) = Duck::start("next_a_config_file_is_edited_and_a_folder_goes_in_and_out", vm_shared) else { return };
    let port = d.container("files", &d.image(), json!({}));
    sh(port, "echo level=info > /etc/app.conf && chown 1000:1000 /etc/app.conf && chmod 640 /etc/app.conf && mkdir /in").unwrap();
    let row = d.row("files", "running")["id"].clone();
    let owner = || sh(port, "stat -c '%u:%g %a' /etc/app.conf").unwrap();
    assert_eq!(owner(), "1000:1000 640");

    let shown = d.click("sandbox_files", json!({"row_id": row, "path": "/etc/app.conf"})).unwrap();
    assert_eq!(shown["text"], "level=info\n", "{shown}");
    // The mark of the text that was read: Ducky's own when it gives one.
    let seen = find_text(&shown, &["seen", "hash", "sha256"]).unwrap_or_else(|| hash("level=info\n"));
    let edit = |text: &str| json!({"row_id": row, "path": "/etc/app.conf", "text": text, "seen": seen});
    d.done("sandbox_file_write", edit("level=debug\n"));
    assert_eq!(sh(port, "cat /etc/app.conf").unwrap(), "level=debug");
    assert_eq!(owner(), "1000:1000 640", "owner and mode stay");
    d.refused("sandbox_file_write", edit("level=lost\n"));
    assert_eq!(sh(port, "cat /etc/app.conf").unwrap(), "level=debug", "a file changed since it was read stays");

    let (from, to) = (d.run.root.join("tree"), d.run.root.join("back"));
    std::fs::create_dir_all(from.join("sub")).unwrap();
    std::fs::create_dir_all(&to).unwrap();
    std::fs::write(from.join("top.txt"), "top\n").unwrap();
    std::fs::write(from.join("sub/deep name.txt"), "deep\n").unwrap();
    d.copy_folder(&row, "in", &from, "/in");
    assert_eq!(sh(port, "find /in -type f -exec cat {} + | sort").unwrap(), "deep\ntop");
    d.copy_folder(&row, "out", &to, "/in");
    assert_eq!(files_under(&to), files_under(&from));

    // Stopped, no program in it can tell the owner: it stays all the same.
    let generation = d.rows().unwrap().1;
    d.done("sandbox_action", json!({"row_id": row, "action": "stop", "generation": generation}));
    d.row("files", "exited");
    d.done("sandbox_file_write", json!({"row_id": row, "path": "/etc/app.conf", "text": "level=warn\n", "seen": hash("level=debug\n")}));
    d.press_start("files");
    d.answers(port);
    assert_eq!((sh(port, "cat /etc/app.conf").unwrap().as_str(), owner().as_str()), ("level=warn", "1000:1000 640"));
    d.finish();
}

/// A line from a readme becomes a running container, on this PC's own address only.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_pasted_docker_run_line_starts() {
    let Some(d) = Duck::start("next_a_pasted_docker_run_line_starts", vm_shared) else { return };
    let (image, port) = (d.image(), stack_port().unwrap());
    let read = d.click("sandbox_run_line", json!({"line": format!("docker run -d --name pasted \\\n  -p {port}:8080 -e WORD=duck {image}")})).unwrap();
    let form = &read["reading"];
    assert_eq!((&form["name"], &form["image"], &form["env"]["WORD"]), (&json!("pasted"), &json!(image), &json!("duck")), "{read}");
    let open = &form["ports"][0];
    assert_eq!((&open["host_ip"], &open["host_port"], &open["guest_port"]), (&json!("127.0.0.1"), &json!(port), &json!(8080)), "{read}");
    // What the run form sends once its fields are filled from the line.
    let ports = json!([{"guest_port": open["guest_port"], "host_port": open["host_port"]}]);
    let spec = json!({"chat_id": d.me().conv, "name": form["name"], "image": form["image"], "env": form["env"], "ports": ports});
    d.done("sandbox_container_create", json!({"spec": spec, "generation": 0}));
    d.press_start("pasted");
    d.answers(port);
    assert_eq!(sh(port, "echo $WORD").unwrap(), "duck");

    let open = d.click("sandbox_run_line", json!({"line": format!("docker run --privileged {image}")}));
    let said = open.map_or_else(|why| why, |v| v.to_string());
    assert!(said.contains("privileged"), "what is left out is named: {said}");
    d.finish();
}

/// Two names, one image; one name goes and the image stays. The layers explain its size.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_second_tag_and_the_layers_add_up() {
    let Some(d) = Duck::start("next_a_second_tag_and_the_layers_add_up", vm_shared) else { return };
    let image = d.build("app", "app:1", "RUN head -c 3000000 /dev/urandom > /three-megabytes", &[]);
    // A name of the person's own: `localhost/ducky-…` is Ducky's, and refused.
    let second = format!("localhost/round-two/second-{}:7", d.run.port);
    let own = d.refused("sandbox_image_tag", json!({"action": "add", "image": image, "tag": image.replace("app:1", "second:7")}));
    assert!(own.contains("Ducky keeps"), "{own}");
    d.done("sandbox_image_tag", json!({"action": "add", "image": image, "tag": second}));
    let detail = |name: &str| d.click("sandbox_image_detail", json!({"image": name})).unwrap_or_else(|why| panic!("{why}"));
    let (one, two) = (detail(&image), detail(&second));
    let id = |v: &Value| find_text(v, &["id", "digest"]).unwrap_or_else(|| panic!("no id: {v}"));
    assert_eq!(id(&one), id(&two), "two tags, one image");

    let bytes = |v: &Value| ["size_bytes", "bytes", "size"].iter().find_map(|k| v[*k].as_u64());
    let layers = find(&one, &["layers"]).and_then(Value::as_array).cloned().unwrap_or_default();
    let sum: u64 = layers.iter().map(|l| bytes(l).unwrap_or_else(|| panic!("a layer without its size: {l}"))).sum();
    let whole = bytes(&one).or_else(|| find(&one, &["size_bytes", "total_bytes", "size"]).and_then(Value::as_u64)).unwrap_or_else(|| panic!("no size: {one}"));
    assert!(layers.iter().any(|l| l.to_string().contains("three-megabytes") && bytes(l) >= Some(3_000_000)), "the big step is not named: {layers:?}");
    assert!(sum.abs_diff(whole) <= whole / 100, "the layers are {sum} bytes, the image {whole}");

    d.done("sandbox_image_tag", json!({"action": "remove", "image": image, "tag": second}));
    let run = |name: &str| d.me().tool("sandbox_run", json!({"command": "echo here", "image": name}), JOB);
    assert_eq!(run(&image).unwrap()["output"].as_str().map(str::trim), Some("here"));
    assert!(!run(&second).is_ok_and(|v| v["exit_code"] == 0), "the removed tag still runs");
    d.finish();
}

/// One search finds a line in two services, in the order they said it; a long log is saved whole.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_line_is_found_across_logs_and_a_log_is_saved_whole() {
    let Some(d) = Duck::start("next_a_line_is_found_across_logs_and_a_log_is_saved_whole", vm_shared) else { return };
    let (web, side) = (stack_port().unwrap(), stack_port().unwrap());
    d.image();
    d.stack("talk", &servers(&[("web", web), ("side", side)]));
    d.answers(web);
    d.answers(side);
    let needle = format!("order-{}", d.run.ns);
    let say = |port: u16, path: &str, text: &str| assert_eq!(http(port, "POST", path, &[], text, SOON).unwrap().status, 200);
    say(web, "/say", &format!("{needle} asked"));
    std::thread::sleep(Duration::from_millis(1200));
    say(side, "/say", &format!("{needle} answered"));
    say(side, "/say", "something else");

    let lines = wait_for("both lines in the combined logs", SOON, || {
        let page = d.click("sandbox_all_logs", json!({"filter": {"text": needle}}))?;
        let lines: Vec<Value> = find(&page, &["items", "lines"]).and_then(Value::as_array).into_iter().flatten().filter(|l| l.to_string().contains(&needle)).cloned().collect();
        if lines.len() == 2 { Ok(lines) } else { Err(page.to_string()) }
    });
    let lines = lines.unwrap_or_else(|why| panic!("{why}"));
    let (first, then) = (lines[0].to_string(), lines[1].to_string());
    assert!(first.contains("asked") && first.contains("web"), "{first}");
    assert!(then.contains("answered") && then.contains("side"), "{then}");

    // More than the 5,000 lines a pane holds.
    say(side, "/many", "7000");
    let file = d.run.root.join("side.log");
    let row = d.row("side", "running");
    let whole = wait_for("the whole log in the file", SOON, || {
        let _ = std::fs::remove_file(&file);
        d.pick(&file);
        // A save keeps its own jobs: it is asked how it goes with the same call, not `sandbox_job`.
        let save = |options: Value| d.click("sandbox_log_save", json!({"row_id": row["id"], "options": options}));
        let started = save(json!({"times": false}))?;
        let id = started["job"]["id"].as_str().ok_or_else(|| format!("no job: {started}"))?.to_string();
        let job = wait_for(&format!("the save {id}"), JOB, || {
            let job = save(json!({"job": id}))?["job"].clone();
            if job["state"] == "running" { Err(job.to_string()) } else { Ok(job) }
        })?;
        assert_eq!((&job["state"], &job["path"]), (&json!("done"), &json!(path_text(&file))), "{job}");
        let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        // What the save says it wrote is what stands in the file.
        assert_eq!(job["lines"], json!(text.lines().count()), "{job}");
        assert_eq!(job["bytes"], json!(text.len()), "{job}");
        let many: Vec<&str> = text.lines().filter(|l| l.ends_with(" of 7000")).collect();
        if many.len() < 7000 { Err(format!("{} of 7000 lines so far", many.len())) } else { Ok(text) }
    });
    let whole = whole.unwrap_or_else(|why| panic!("{why}"));
    assert!(whole.contains(&needle), "the start of the log is in it too");
    // All 7,000, each once and in order.
    let many: Vec<&str> = whole.lines().filter(|l| l.ends_with(" of 7000")).collect();
    assert_eq!(many.len(), 7000);
    assert_eq!((many[0], many[6999]), ("line 1 of 7000", "line 7000 of 7000"));
    assert!(many.iter().enumerate().all(|(i, l)| *l == format!("line {} of 7000", i + 1)), "a line is missing, twice there or out of order");
    d.finish();
}

// ---- builds, Compose, Kubernetes, volumes, templates --------------------------------------

/// A build's lines are there while it runs, and the next one names the step and the file that
/// missed the cache.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn smoke_a_build_shows_its_lines_and_names_the_cache_miss() {
    let Some(d) = Duck::start("smoke_a_build_shows_its_lines_and_names_the_cache_miss", vm_shared) else { return };
    d.image();
    let me = d.me();
    me.write("tick/input.txt", "one");
    // A slow PC needs longer for one look: more ticks, so one of them falls into the build.
    let ticks = 12 * SLOWER;
    me.write("tick/Dockerfile", &format!("FROM {}\nRUN echo ready > /ready\nCOPY input.txt /input.txt\nRUN for i in $(seq 1 {ticks}); do echo \"tick $i\"; sleep 1; done\n", base()));
    let args = json!({"context": sandbox_rel(&me.work, "tick"), "tag": "tick:1"});
    let building = {
        let (me, args) = (me.clone(), args.clone());
        std::thread::spawn(move || me.tool("sandbox_image_build", args, JOB))
    };
    let first = wait_for("the running build", SOON, || d.newest_build("tick:1", 0)).unwrap_or_else(|why| panic!("{why}"));
    let mut live = false;
    while !building.is_finished() && !live {
        let seen = d.click("sandbox_build_watch", json!({"job_id": first["id"]})).unwrap_or_else(|why| panic!("{why}"));
        let text = seen.to_string();
        live = seen["build"]["status"] == "running" && text.contains("tick 1") && !text.contains(&format!("tick {ticks}"));
        std::thread::sleep(Duration::from_millis(500));
    }
    building.join().unwrap().unwrap_or_else(|why| panic!("{why}"));
    assert!(live, "no line of the build was shown while it ran");

    me.write("tick/input.txt", "two");
    me.ok("sandbox_image_build", args, JOB);
    let second = d.newest_build("tick:1", first["build"].as_u64().unwrap()).unwrap();
    let insight = d.click("sandbox_build_insight", json!({"job_id": second["id"]})).unwrap();
    let miss = &insight["insight"]["miss"];
    assert!(miss["text"].as_str().is_some_and(|t| t.contains("COPY input.txt")), "{insight}");
    assert!(miss["files"].to_string().contains("input.txt"), "the changed file is not named: {miss}");
    assert!(insight["insight"]["steps"].as_array().unwrap().iter().any(|s| s["cached"] == true), "the step before it came from the cache: {insight}");
    d.finish();
}

/// A build whose result is a file, not an image: it lies in the sandbox's folder.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_build_goes_into_a_folder() {
    let Some(d) = Duck::start("next_a_build_goes_into_a_folder", vm_shared) else { return };
    d.image();
    let me = d.me();
    let build = |word: &str| {
        me.write("tool/Dockerfile", &format!("FROM {} AS made\nRUN mkdir /out && echo {word} > /out/server\nFROM scratch\nCOPY --from=made /out/ /\n", base()));
        let before = d.newest_build("tool:1", 0).ok().and_then(|b| b["build"].as_u64()).unwrap_or(0);
        d.click("sandbox_build_start", json!({"request": {"chat_id": me.conv, "context": sandbox_rel(&me.work, "tool"), "tag": "tool:1", "output": "folder:work/dist"}})).unwrap_or_else(|why| panic!("{why}"));
        let ended = wait_for("the end of the build", JOB, || d.newest_build("tool:1", before).and_then(|b| if b["status"] == "running" { Err(b.to_string()) } else { Ok(b) }));
        let ended = ended.unwrap_or_else(|why| panic!("{why}"));
        assert_eq!(ended["status"], "succeeded", "{ended}");
        files_under(&me.work.join("dist"))
    };
    assert_eq!(build("first").get("server").map(String::as_str), Some("first\n"));
    // The folder Ducky made is swapped whole: a file of the last build doesn't stay.
    me.write("dist/left-over", "old");
    let again = build("second");
    assert_eq!((again.get("server").map(String::as_str), again.contains_key("left-over")), (Some("second\n"), false), "{again:?}");
    d.finish();
}

/// One bake file, its default group: three images, each with its own argument.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_bake_group_makes_three() {
    let Some(d) = Duck::start("next_a_bake_group_makes_three", vm_shared) else { return };
    d.image();
    let me = d.me();
    me.write("bake/Dockerfile", &format!("FROM {}\nARG WHO=nobody\nRUN echo $WHO > /who\n", base()));
    let mut targets = json!({"common": {"context": ".", "dockerfile": "Dockerfile"}});
    let names = ["api", "web", "worker"];
    for name in names {
        targets[name] = json!({"inherits": ["common"], "tags": [format!("{name}:1")], "args": {"WHO": name}});
    }
    let file = me.write("bake/docker-bake.json", &json!({"group": {"default": {"targets": names}}, "target": targets}).to_string());
    // What is built is what was seen: the list first, then its token.
    let mut request = json!({"chat_id": me.conv, "files": [file]});
    let shown = d.click("sandbox_bake", json!({"action": "show", "request": request})).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(shown["builds"].as_array().map(Vec::len), Some(3), "{shown}");
    request["token"] = shown["token"].clone();
    d.done("sandbox_bake", json!({"action": "build", "request": request}));
    for name in names {
        let who = wait_for(&format!("the image {name}:1"), JOB, || {
            let run = me.tool("sandbox_run", json!({"command": "cat /who", "image": format!("{name}:1")}), CALL)?;
            if run["exit_code"] == 0 { Ok(run["output"].as_str().unwrap_or_default().trim().to_string()) } else { Err(run.to_string()) }
        });
        assert_eq!(who.as_deref(), Ok(name));
    }
    d.finish();
}

/// A one-off job finds the database by its name and leaves nothing behind; a job with a clock
/// runs at its minute once the person said yes.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_job_reaches_the_database_and_a_clock_job_runs() {
    let Some(d) = Duck::start("next_a_job_reaches_the_database_and_a_clock_job_runs", vm_shared) else { return };
    d.image();
    let (me, db) = (d.me(), stack_port().unwrap());
    let stack = format!("{}  api:\n    image: server:1\n", servers(&[("db", db)]));
    d.stack("jobs", &stack);
    let boot = d.answers(db);
    d.row("api", "running");
    let count = d.rows().unwrap().0.len();

    let visit = ["python3", "-c", "import urllib.request as u; print(u.urlopen('http://db:8080/bump').read().decode())"];
    let started = d.click("sandbox_stack_job", json!({"project": "jobs", "service": "api", "command": visit, "chat_id": me.conv})).unwrap_or_else(|why| panic!("{why}"));
    let run = wait_for("the job's end", JOB, || {
        let run = d.click("sandbox_stack_jobs", json!({"action": "result", "project": "jobs", "job": started["run"]["id"], "chat_id": me.conv}))?["run"].clone();
        if run["state"] == "running" { Err(run.to_string()) } else { Ok(run) }
    });
    let run = run.unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(run["exit_code"], 0, "{run}");
    assert!(run["output"].to_string().contains(&boot), "the job shows what the database said: {run}");
    assert_eq!(bump(db).unwrap(), (boot, 2), "the job counted in the database");
    let gone = wait_for("the job's container to go", SOON, || d.rows().and_then(|(rows, _)| if rows.len() == count { Ok(()) } else { Err(format!("{rows:?}")) }));
    gone.unwrap_or_else(|why| panic!("{why}"));

    let clock = json!({"tick": {"service": "api", "command": visit, "triggers": {"schedule": "* * * * *"}}});
    d.stack("jobs", &format!("{stack}jobs: {clock}\n"));
    d.answers(db);
    let start = bump(db).unwrap().1;
    d.done("sandbox_stack_jobs", json!({"action": "on", "project": "jobs", "job": "tick", "chat_id": me.conv}));
    // Each look counts one itself; one more than that is the clock's.
    let mut looks = 0;
    let ran = wait_for("the clock's run", Duration::from_secs(150 * SLOWER), || {
        looks += 1;
        let now = bump(db)?.1;
        if now > start + looks { Ok(()) } else { Err(format!("{now} after {looks} looks from {start}")) }
    });
    ran.unwrap_or_else(|why| panic!("{why}"));
    let listed = d.click("sandbox_stack_jobs", json!({"action": "list", "project": "jobs", "chat_id": me.conv})).unwrap();
    assert!(listed.to_string().contains("tick"), "{listed}");
    d.finish();
}

/// Three copies of a service share its name; one with a fixed port of this PC has one copy.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_three_copies_share_one_name() {
    let Some(d) = Duck::start("next_three_copies_share_one_name", vm_shared) else { return };
    d.image();
    let (me, web) = (d.me(), stack_port().unwrap());
    d.stack("scale", &format!("{}  worker:\n    image: server:1\n", servers(&[("web", web)])));
    d.answers(web);
    d.done("sandbox_stack_scale", json!({"project": "scale", "service": "worker", "copies": 3, "chat_id": me.conv}));
    let look = "python3 -c \"import socket, urllib.request as u; print(len({u.urlopen('http://%s:8080/up' % a[4][0]).read() for a in socket.getaddrinfo('worker', 8080, type=socket.SOCK_STREAM)}))\"";
    let three = wait_for("three workers behind one name", SOON, || sh(web, look).and_then(|n| if n == "3" { Ok(()) } else { Err(format!("{n} answered")) }));
    three.unwrap_or_else(|why| panic!("{why}"));
    let copies = |name: &str| d.rows().unwrap().0.iter().filter(|r| named(r, name) && r["engine_state"] == "running").count();
    wait_for("three rows", SOON, || if copies("worker") == 3 { Ok(()) } else { Err(copies("worker").to_string()) }).unwrap_or_else(|why| panic!("{why}"));

    d.refused("sandbox_stack_scale", json!({"project": "scale", "service": "web", "copies": 2, "chat_id": me.conv}));
    assert_eq!(copies("web"), 1);
    d.finish();
}

/// What the preview shows for two files is what runs: the override's value, named as its.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_an_override_file_wins_in_preview_and_run() {
    let Some(d) = Duck::start("next_an_override_file_wins_in_preview_and_run", vm_shared) else { return };
    d.image();
    let (me, port) = (d.me(), stack_port().unwrap());
    let one = me.write("over/compose.yaml", &format!("name: over\n{}    environment: {{WORD: from-the-base, KEPT: kept}}\n", servers(&[("web", port)])));
    let two = me.write("over/compose.override.yaml", "services:\n  web:\n    environment: {WORD: from-the-override}\n");
    d.stacks.borrow_mut().push((me.clone(), "over".into()));
    // docker-compose may still download: the page then says to preview again.
    let preview = wait_for("the preview", JOB, || d.click("sandbox_compose_preview", json!({"inputs": {"files": [one, two], "profiles": []}, "chat_id": me.conv})));
    let preview = preview.unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(preview["errors"], json!([]), "{preview}");
    assert!(preview.to_string().contains("compose.override.yaml"), "the file that set the value is not named: {preview}");
    let token = preview["token"].as_str().filter(|t| !t.is_empty()).unwrap_or_else(|| panic!("no token: {preview}"));
    d.done("sandbox_compose_apply", json!({"token": token, "chat_id": me.conv}));
    wait_for("the service", JOB, || get(port, "/up")).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(sh(port, "echo $WORD $KEPT").unwrap(), "from-the-override kept");
    d.finish();
}

/// A cluster of two nodes stops for the night and comes back with its work; a service of it
/// answers on this PC's own address.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_cluster_of_two_nodes_stops_and_comes_back() {
    if no_cluster("next_a_cluster_of_two_nodes_stops_and_comes_back") {
        return;
    }
    let Some(d) = Duck::start("next_a_cluster_of_two_nodes_stops_and_comes_back", vm_shared) else { return };
    d.image();
    let me = d.me();
    let kube = |action: &str| json!({"action": action, "args": {}, "generation": 0, "chat_id": me.conv});
    let ctl = |line: &str| me.tool("sandbox_k8s", json!({"command": line}), CALL).map(|v| v["output"].as_str().unwrap_or_default().to_string());
    d.click("sandbox_cluster_options", json!({"action": "set", "options": {"nodes": 2}, "chat_id": me.conv})).unwrap();
    d.later("sandbox_kube_action", kube("cluster_remove"));
    // The node image downloads the first time: not the case's own time.
    d.done_in(UP, "sandbox_kube_action", kube("cluster_start"));
    d.began.set(Instant::now());
    let ready = |what: &str| {
        let nodes = wait_for(what, JOB, || {
            let nodes = ctl("kubectl get nodes")?;
            if nodes.lines().filter(|l| l.contains(" Ready")).count() == 2 { Ok(()) } else { Err(nodes) }
        });
        nodes.unwrap_or_else(|why| panic!("{why}"));
    };
    ready("two nodes");

    let built = me.ok("sandbox_image_build", json!({"context": sandbox_rel(&me.work, "server"), "tag": "server:1"}), JOB);
    me.ok("sandbox_k8s_load", json!({"tag": "server:1"}), JOB);
    let labels = json!({"app": "web"});
    let deployment = json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": "web"}, "spec": {"replicas": 2, "selector": {"matchLabels": labels}, "template": {"metadata": {"labels": labels}, "spec": {"containers": [
        {"name": "web", "image": built["cluster_image"], "imagePullPolicy": "Never", "ports": [{"containerPort": 8080}]}]}}}});
    let service = json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": "web"}, "spec": {"selector": labels, "ports": [{"port": 80, "targetPort": 8080}]}});
    let file = me.write("k8s/web.yaml", &format!("{deployment}\n---\n{service}\n"));
    ctl(&format!("kubectl apply -f {file}")).unwrap_or_else(|why| panic!("{why}"));
    let pods = |what: &str| {
        let up = wait_for(what, JOB, || {
            let pods = ctl("kubectl get pods")?;
            if pods.lines().filter(|l| l.starts_with("web-") && l.contains("1/1") && l.contains("Running")).count() == 2 { Ok(()) } else { Err(pods) }
        });
        up.unwrap_or_else(|why| panic!("{why}"));
    };
    pods("two pods");

    d.done("sandbox_kube_action", kube("cluster_stop"));
    let state = d.click("sandbox_kube_overview", json!({"chat_id": me.conv})).unwrap();
    assert_eq!(state["state"], "stopped", "Stop keeps the cluster: {state}");
    d.done("sandbox_kube_action", kube("cluster_start"));
    ready("the two nodes again");
    pods("the same work without applying it again");

    let open = d.done("sandbox_cluster_forward", json!({"action": "open", "target": "default/Service/web:80", "chat_id": me.conv}));
    let port = find(&open, &["local"]).and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).unwrap_or_else(|| panic!("no port: {open}"));
    assert_eq!(d.answers(port).len(), 8, "the boot id of a pod");
    d.finish();
}

/// 42 orders survive a clone, an emptied copy and a trip through a file, with the same hash.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_volume_is_cloned_emptied_exported_and_imported() {
    let Some(d) = Duck::start("next_a_volume_is_cloned_emptied_exported_and_imported", vm_shared) else { return };
    let image = d.image();
    let first = d.container("db", &image, json!({"volumes": [{"name": "orders", "guest": "/data"}]}));
    sh(first, "for i in $(seq 42); do echo \"$i|item $i|$((i * 7))\"; done > /data/orders.txt").unwrap();
    let sum = |port: u16| sh(port, "sha256sum /data/orders.txt");
    let orders = sum(first).unwrap();
    // The first look into a volume on this PC makes Ducky's helper image: not the case's time.
    let look = wait_for("Ducky's helper image", UP, || d.click("sandbox_volume_files", json!({"volume_id": d.volume("orders")["id"], "path": "/"})));
    assert!(look.unwrap_or_else(|why| panic!("{why}")).to_string().contains("orders.txt"));
    d.began.set(Instant::now());

    d.done("sandbox_volume_clone", json!({"volume_id": d.volume("orders")["id"], "name": "orders-copy"}));
    d.answers(first);
    let second = d.container("db-copy", &image, json!({"volumes": [{"name": "orders-copy", "guest": "/data"}]}));
    assert_eq!(sum(second).unwrap(), orders, "the clone holds the same");

    let copy = d.volume("orders-copy");
    let which = json!({"volume_id": copy["id"], "identity": copy["identity"]});
    d.done("sandbox_volume_empty", which.clone());
    d.answers(second);
    assert_eq!(sh(second, "ls -A /data").unwrap(), "", "emptied, and still mounted");
    assert_eq!(sum(first).unwrap(), orders, "the source is not touched");

    let file = d.run.root.join("orders.tar");
    d.pick(&file);
    d.done("sandbox_volume_export", json!({"volume_id": d.volume("orders")["id"]}));
    assert!(std::fs::metadata(&file).unwrap().len() > 500, "the picked file is empty");
    d.pick(&file);
    d.done("sandbox_volume_import", which);
    d.answers(second);
    assert_eq!(sum(second).unwrap(), orders, "the same 42 orders came back from the file");
    d.finish();
}

/// A new chat starts with a template's tool in place, and the whole VM goes back to its
/// snapshot. Its name keeps it last: it has the VM to itself.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_zz_a_template_starts_a_chat_and_a_vm_snapshot_comes_back() {
    let Some(mut d) = Duck::start("next_zz_a_template_starts_a_chat_and_a_vm_snapshot_comes_back", vm_alone) else { return };
    let me = d.me();
    let name = format!("round-two-{}", d.run.port);
    me.write("tools/greet.txt", "hello from the template");
    d.later("sandbox_templates", json!({"action": "delete", "args": {"name": name}, "chat_id": me.conv}));
    d.done("sandbox_templates", json!({"action": "save", "args": {"name": name, "folders": ["work/tools"]}, "chat_id": me.conv}));
    // The person's Use in a new chat, with their yes: opening its sandbox made a box already.
    let new = d.chat("two");
    d.done("sandbox_templates", json!({"action": "use", "args": {"name": name, "again": true}, "chat_id": new.conv}));
    assert_eq!(files_under(&new.work).get("greet.txt").map(String::as_str), Some("hello from the template"));

    let port = d.container("keeper", &d.image(), json!({"volumes": [{"name": "keep", "guest": "/data"}]}));
    sh(port, "echo before > /data/word && sync").unwrap();
    // The person's yes is to the list of what the save stops.
    let stops = d.click("sandbox_snapshots", json!({"action": "list"})).unwrap();
    assert!(stops["stops"].to_string().contains("keeper"), "what a save stops is named: {stops}");
    d.done_in(UP, "sandbox_snapshots", json!({"action": "save", "label": name, "id": stops["stops_token"]}));
    let list = d.click("sandbox_snapshots", json!({"action": "list"})).unwrap();
    let id = entry(&list, "label", &name).map(|s| s["id"].clone()).unwrap_or_else(|| panic!("{name} is not listed: {list}"));
    d.later("sandbox_snapshots", json!({"action": "delete", "id": id}));

    // A stop of the VM stops its containers: started again as the person does.
    let word = || {
        wait_for("the keeper", JOB, || {
            get(port, "/up").or_else(|down| {
                let (rows, generation) = d.rows()?;
                let row = rows.iter().find(|r| named(r, "keeper")).ok_or_else(|| down.clone())?;
                if row["engine_state"] != "running" {
                    d.click("sandbox_action", json!({"row_id": row["id"], "action": "start", "generation": generation}))?;
                }
                Err(down)
            })?;
            sh(port, "cat /data/word")
        })
        .unwrap_or_else(|why| panic!("{why}"))
    };
    assert_eq!(word(), "before");
    sh(port, "echo after > /data/word && sync").unwrap();
    // A restore names the other WSL distros that hold the disk and asks the person to close them.
    // GitHub's own agent starts one: closed here as the person would, and only there.
    let on_github = cfg!(windows) && std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted");
    let wsl = |args: &[&str]| Command::new("wsl.exe").args(args).env("WSL_UTF8", "1").stdin(Stdio::null()).output().map(|out| String::from_utf8_lossy(&out.stdout).into_owned()).unwrap_or_default();
    if on_github {
        for other in wsl(&["--list", "--running", "--quiet"]).lines().map(str::trim).filter(|name| !name.is_empty() && !name.starts_with("podman-")) {
            eprintln!("closing the runner's own distro {other}: {}", wsl(&["--terminate", other]));
        }
    }
    let back = json!({"action": "restore", "id": id});
    if let Err(why) = d.try_in(UP, "sandbox_snapshots", back.clone()) {
        // WSL lets go of a stopped distro's disk a minute after the last one ended, and the agent
        // starts its own every half minute: that minute never comes. The restore says who holds
        // the disk and changes nothing. With Ducky's VM off all of WSL ends, then it goes through.
        let held = ["your other Linux distros run", "being used by another process", "os error 32"].iter().any(|said| why.contains(said));
        assert!(on_github && held, "{why}");
        assert_eq!(word(), "after", "a refused restore changes nothing");
        d.done_in(UP, "sandbox_vm_stop", json!({}));
        eprintln!("closing WSL after the refusal: {}", wsl(&["--shutdown"]));
        d.done_in(UP, "sandbox_snapshots", back);
    }
    assert_eq!(word(), "before", "the VM is as it was when it was saved");
    d.finish();
}

// ---- network, keys, languages, tools, faults ----------------------------------------------

/// A company's proxy, small: it opens HTTPS with its own certificate and answers for
/// `example.com` and its names itself, so nothing here reaches the real ones. `/seen` lists
/// what came through. `registry.example.com` serves one image made of this container's busybox.
const PROXY: &str = r#"
import glob, gzip, hashlib, http.server, io, json, os, platform, ssl, tarfile

seen = []
tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
tls.load_cert_chain("/site.pem")

def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()

def image():
    plain = io.BytesIO()
    with tarfile.open(fileobj=plain, mode="w") as tar:
        for path in ["/bin/busybox", *glob.glob("/lib/ld-musl-*"), *glob.glob("/lib/libc.musl-*")]:
            tar.add(path, path[1:])
        for name in ["sh", "echo"]:
            link = tarfile.TarInfo("bin/" + name)
            link.type, link.linkname = tarfile.SYMTYPE, "busybox"
            tar.addfile(link)
    layer = gzip.compress(plain.getvalue(), mtime=0)
    arch = {"x86_64": "amd64", "aarch64": "arm64"}[platform.machine()]
    config = json.dumps({"architecture": arch, "os": "linux", "config": {"Env": ["PATH=/bin"], "Cmd": ["sh"]}, "rootfs": {"type": "layers", "diff_ids": [digest(plain.getvalue())]}}).encode()
    kind = "application/vnd.oci.image."
    manifest = json.dumps({"schemaVersion": 2, "mediaType": kind + "manifest.v1+json",
        "config": {"mediaType": kind + "config.v1+json", "digest": digest(config), "size": len(config)},
        "layers": [{"mediaType": kind + "layer.v1.tar+gzip", "digest": digest(layer), "size": len(layer)}]}).encode()
    return kind + "manifest.v1+json", manifest, {digest(blob): blob for blob in (config, layer)}

manifest_type, manifest, blobs = image()

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def answer(self, body, code=200, kind="text/plain", **headers):
        self.send_response(code)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        for name, value in headers.items():
            self.send_header(name.replace("_", "-"), value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

class Site(Handler):
    def do_GET(self):
        host, key = self.headers.get("Host", "").split(":")[0], self.headers.get("Authorization", "")
        seen.append({"host": host, "path": self.path, "authorization": key})
        if host != "registry.example.com":
            self.answer(f"hello from {host}, you sent [{key}]".encode())
        elif self.path.rstrip("/") == "/v2":
            self.answer(b"{}", kind="application/json")
        elif self.path in ("/v2/duck/pulled/manifests/1", "/v2/duck/pulled/manifests/" + digest(manifest)):
            self.answer(manifest, kind=manifest_type, Docker_Content_Digest=digest(manifest))
        elif self.path.rsplit("/", 1)[-1] in blobs:
            self.answer(blobs[self.path.rsplit("/", 1)[-1]], kind="application/octet-stream")
        else:
            self.answer(b"{}", 404, "application/json")

    do_HEAD = do_GET

class Proxy(Handler):
    def do_CONNECT(self):
        seen.append({"connect": self.path})
        self.close_connection = True
        self.wfile.write(b"HTTP/1.1 200 Connection established\r\n\r\n")
        try:
            Site(tls.wrap_socket(self.connection, server_side=True), self.client_address, self.server)
        except OSError as error:
            seen.append({"connect": self.path, "refused": str(error)})

    def do_GET(self):
        if self.path == "/up":
            self.close_connection = True
            self.answer(b"up")
        elif self.path == "/seen":
            self.close_connection = True
            self.answer(json.dumps(seen).encode())
        else:
            seen.append({"plain": self.path, "authorization": self.headers.get("Authorization", "")})
            self.answer(b"plain")

http.server.ThreadingHTTPServer(("0.0.0.0", 8080), Proxy).serve_forever()
"#;

/// Asks each host given with the key it was handed, and prints all it can see.
const ASK: &str = r#"
import os, sys, urllib.request
key = os.environ.get("TEST_KEY", "")
print(f"the key I have: [{key}]")
for host in sys.argv[1:]:
    ask = urllib.request.Request(f"https://{host}/", headers={"Authorization": "Bearer " + key})
    try:
        print(host, "answered:", urllib.request.urlopen(ask, timeout=20).read().decode())
    except Exception as error:
        print(host, "failed:", error)
"#;

/// One DER value: its tag, its length and `parts` one after the other.
fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let body = parts.concat();
    let mut out = vec![tag];
    if body.len() < 0x80 {
        out.push(body.len() as u8);
    } else {
        let length: Vec<u8> = body.len().to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
        out.push(0x80 | length.len() as u8);
        out.extend(length);
    }
    out.extend(body);
    out
}

fn pem(what: &str, der: &[u8]) -> String {
    use base64::Engine as _;
    let text = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = text.as_bytes().chunks(64).map(|line| std::str::from_utf8(line).unwrap()).collect();
    format!("-----BEGIN {what}-----\n{}\n-----END {what}-----\n", lines.join("\n"))
}

/// A throwaway authority and one certificate of it for `example.com` and its names:
/// (the authority as a PEM file, the site's certificate and key as one). Nothing on this PC
/// trusts it, and its key dies with the case.
fn certificates() -> (String, String) {
    use p256::ecdsa::{signature::Signer, Signature, SigningKey};
    use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
    use p256::SecretKey;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let key = |who: &str| SecretKey::from_slice(Sha256::digest(format!("{who} {now} {}", std::process::id())).as_slice()).unwrap();
    let (root, site) = (key("root"), key("site"));
    let public = |key: &SecretKey| key.public_key().to_public_key_der().unwrap().as_bytes().to_vec();
    let mark = |key: &SecretKey| Sha256::digest(public(key))[..20].to_vec();
    // SEQUENCE 30, SET 31, OID 06, OCTET STRING 04, BIT STRING 03, UTF8String 0c.
    let oid = |bytes: &[u8]| der(0x06, &[bytes]);
    let name = |text: &str| der(0x30, &[&der(0x31, &[&der(0x30, &[&oid(&[0x55, 4, 3]), &der(0x0c, &[text.as_bytes()])])])]);
    let ecdsa_sha256 = der(0x30, &[&oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 3, 2])]);
    let extension = |id: u8, critical: bool, value: &[u8]| {
        let flag: &[u8] = if critical { &[1, 1, 0xff] } else { &[] };
        der(0x30, &[&oid(&[0x55, 0x1d, id]), flag, &der(0x04, &[value])])
    };
    let sign = |serial: u8, subject: &str, of: &SecretKey, extensions: &[Vec<u8>]| {
        let extensions = der(0x30, &[&extensions.concat()]);
        let body = der(0x30, &[
            &[0xa0, 3, 2, 1, 2],
            &[2, 1, serial],
            &ecdsa_sha256,
            &name("Round Two Test CA"),
            &der(0x30, &[&der(0x17, &[b"260101000000Z"]), &der(0x17, &[b"491231235959Z"])]),
            &name(subject),
            &public(of),
            &der(0xa3, &[&extensions]),
        ]);
        let signature: Signature = SigningKey::from(root.clone()).sign(&body);
        pem("CERTIFICATE", &der(0x30, &[&body, &ecdsa_sha256, &der(0x03, &[&[0], signature.to_der().as_bytes()])]))
    };
    let authority = sign(1, "Round Two Test CA", &root, &[
        extension(19, true, &der(0x30, &[&[1, 1, 0xff]])), // it may sign others
        extension(15, true, &[3, 2, 2, 4]),
        extension(14, false, &der(0x04, &[&mark(&root)])),
    ]);
    let names = der(0x30, &[&der(0x82, &[b"example.com"]), &der(0x82, &[b"*.example.com"])]);
    let leaf = sign(2, "example.com", &site, &[
        extension(17, false, &names),
        extension(15, true, &[3, 2, 7, 0x80]),
        extension(37, false, &der(0x30, &[&oid(&[0x2b, 6, 1, 5, 5, 7, 3, 1])])), // a web server's
        extension(35, false, &der(0x30, &[&der(0x80, &[&mark(&root)])])),
    ]);
    (authority, leaf + &site.to_pkcs8_pem(LineEnding::LF).unwrap())
}

#[test]
fn round_two_makes_well_formed_certificates() {
    assert_eq!(der(0x30, &[&[1, 2], &[3]]), [0x30, 3, 1, 2, 3]);
    assert_eq!(der(0x04, &[&[7; 200]])[..3], [0x04, 0x81, 200]);
    assert_eq!(der(0x04, &[&[7; 300]])[..4], [0x04, 0x82, 1, 44]);
    let (authority, site) = certificates();
    assert_eq!(authority.matches("BEGIN CERTIFICATE").count(), 1);
    assert!(!authority.contains("PRIVATE KEY"), "Ducky refuses a file with a key in it");
    assert!(site.contains("BEGIN CERTIFICATE") && site.contains("BEGIN PRIVATE KEY"));
}

/// The proxy of [`PROXY`] in a container, and its authority's file on this PC. The VM reaches it
/// on itself, written 0.0.0.0: Ducky reads 127.0.0.1 as this PC, which the VM may not reach.
/// From here on Ducky uses it for what its VM does, until the case ends.
struct Front {
    port: u16,
    authority: PathBuf,
}

impl Front {
    fn start(d: &Duck) -> Front {
        let (authority, site) = certificates();
        let image = d.build("front", "front:1", "", &[("proxy.py", PROXY), ("site.pem", &site)]);
        let port = d.container("front", &image, json!({"command": ["python3", "-u", "/proxy.py"]}));
        let file = d.run.root.join("round-two-ca.pem");
        std::fs::write(&file, authority).unwrap();
        d.later("sandbox_proxy", json!({"action": "save", "values": {"place": "vm", "mode": "same"}}));
        d.done("sandbox_proxy", json!({"action": "save", "values": {"place": "vm", "mode": "typed", "url": format!("http://0.0.0.0:{port}")}}));
        Front { port, authority: file }
    }

    /// The person adds the authority's certificate and switches it on.
    fn trust(&self, d: &Duck) {
        let added = d.done("sandbox_certs", json!({"action": "add", "id": path_text(&self.authority)}));
        let list = d.click("sandbox_certs", json!({"action": "list"})).unwrap();
        let id = entry(&list, "name", "Round Two Test CA").map(|c| c["id"].clone()).unwrap_or_else(|| panic!("the certificate is not listed: {added} {list}"));
        d.later("sandbox_certs", json!({"action": "remove", "id": id}));
        d.done("sandbox_certs", json!({"action": "on", "id": id}));
    }

    fn seen(&self) -> Vec<Value> {
        serde_json::from_str(&get(self.port, "/seen").unwrap()).unwrap()
    }
}

/// Opens Ducky's rule for the case's chat to `names` only; open again when the case ends.
fn only(d: &Duck, names: &[&str]) {
    let rule = |mode: &str, allow: &[&str]| json!({"action": "set", "rules": {"mode": mode, "allow": allow, "block": []}, "chat_id": d.me().conv});
    d.later("sandbox_net_rules", rule("open", &[]));
    d.done("sandbox_net_rules", rule("listed", names));
}

/// A service opens by its name, and only names Ducky knows are answered.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn smoke_a_service_answers_to_its_name() {
    let Some(d) = Duck::start("smoke_a_service_answers_to_its_name", vm_shared) else { return };
    d.image();
    let web = stack_port().unwrap();
    d.stack("shop", &servers(&[("web", web)]));
    let boot = d.answers(web);
    let row = d.row("web", "running");
    let link = wait_for("the service's name", SOON, || {
        let ports = d.click("sandbox_open_port", json!({"action": "list", "row_id": row["id"]}))?;
        ports["ports"].as_array().into_iter().flatten().find(|p| p["port"] == 8080).and_then(|p| p["name"].as_str()).map(String::from).ok_or_else(|| ports.to_string())
    });
    let link = link.unwrap_or_else(|why| panic!("{why}"));
    let host = link.trim_start_matches("http://").trim_end_matches('/').to_string();
    assert!(host.starts_with("web.shop") && host.contains(".localhost"), "{link}");
    // Port 80 when it was free, else the one the link shows.
    let port = host.split_once(':').map_or(80, |(_, port)| port.parse::<u16>().unwrap());
    let ask = |host: &str| http(port, "GET", "/up", &[("Host", host.to_string())], "", Duration::from_secs(10));
    let named = wait_for("an answer to the name", SOON, || ask(&host)).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!((named.status, named.body), (200, boot.clone()), "{link}");
    // A made-up name, and a stranger's name that points at this PC.
    for stranger in ["nobody.shop.localhost", "shop.example.com"] {
        let reached = ask(stranger).is_ok_and(|a| a.status == 200 || a.body.contains(&boot));
        assert!(!reached, "{stranger} reached a service");
    }
    assert_eq!(d.answers(web), boot, "the number keeps working");
    d.finish();
}

/// Behind a proxy that opens HTTPS, a pull fails until its certificate is trusted, then works.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_pull_goes_through_a_proxy_with_its_own_certificate() {
    // The proxy holds for the whole VM: no other case may pull meanwhile.
    let Some(d) = Duck::start("next_a_pull_goes_through_a_proxy_with_its_own_certificate", vm_alone) else { return };
    let front = Front::start(&d);
    let pull = || d.me().tool("sandbox_run", json!({"command": "echo pulled", "image": "registry.example.com/duck/pulled:1"}), JOB);
    let without = pull();
    assert!(!without.is_ok_and(|v| v["exit_code"] == 0), "a certificate nobody trusts was taken");
    assert!(front.seen().iter().any(|s| s["connect"].as_str().is_some_and(|c| c.starts_with("registry.example.com"))), "the pull went past the proxy: {:?}", front.seen());

    front.trust(&d);
    let run = pull().unwrap_or_else(|why| panic!("{why}"));
    assert_eq!((run["exit_code"].as_i64(), run["output"].as_str().map(str::trim)), (Some(0), Some("pulled")), "{run}");
    assert!(front.seen().iter().any(|s| s["path"].as_str().is_some_and(|p| p.contains("/blobs/"))), "the layers came another way");
    d.finish();
}

/// Hidden keys come later (the lead's decision for this version): a program starts without the
/// saved key, the answer says so, and the key is nowhere in the container and goes nowhere.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_program_uses_a_key_it_can_not_read() {
    let Some(d) = Duck::start("next_a_program_uses_a_key_it_can_not_read", vm_alone) else { return };
    let front = Front::start(&d);
    front.trust(&d);
    // Made before the rule: a closed project pulls no base.
    let image = d.build("ask", "ask:1", "", &[("ask.py", ASK)]);
    only(&d, &["example.com", "other.example.com"]);
    let key = format!("real-{}", hash(&d.run.ns));
    let chat = d.me().conv;
    let saved = d.done("sandbox_keys", json!({"action": "save", "args": {"name": "TEST_KEY", "value": key, "hosts": ["example.com"], "header": "Authorization"}, "chat_id": chat}));
    let id = entry(&saved, "name", "TEST_KEY").map(|k| k["id"].clone()).unwrap_or_else(|| panic!("the key is not listed: {saved}"));
    d.later("sandbox_keys", json!({"action": "remove", "args": {"id": id}, "chat_id": chat}));

    // Nowhere in the container: its variables, the first process's own, its folders.
    // `rea[l]`: the command itself must not carry the key in.
    let look = format!("python3 /ask.py example.com other.example.com; env; tr '\\0' '\\n' < /proc/1/environ; grep -r 'rea[l]-{}' /etc /home /root /run /tmp /work 2>/dev/null; echo LOOKED", key.trim_start_matches("real-"));
    let run = d.me().ok("sandbox_run", json!({"command": look, "image": image}), JOB);
    let said = run["output"].as_str().unwrap_or_default();
    assert!(said.contains("LOOKED") && said.contains("the key I have: []"), "{said}");
    assert!(!run.to_string().contains(&key), "the program saw the real key");
    assert_eq!(run["note"], "Started without TEST_KEY: hidden keys come later. See the Sandbox tab, Connections.", "{run}");
    let listed = d.click("sandbox_keys", json!({"action": "list", "chat_id": chat})).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(listed["gate"], false, "the switch says comes later: {listed}");
    assert!(!listed.to_string().contains(&key), "the list shows a value");
    let seen = front.seen();
    assert!(!seen.iter().any(|s| s.to_string().contains(&key)), "the key left this PC: {seen:?}");
    d.finish();
}

/// The connection log names what a sandbox reached and what was blocked, never a path.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_the_connection_log_names_allowed_and_blocked() {
    let Some(d) = Duck::start("next_the_connection_log_names_allowed_and_blocked", vm_shared) else { return };
    let image = d.build("ask", "ask:1", "", &[("ask.py", ASK)]);
    only(&d, &["example.com"]);
    // `example.com` and `.org` are kept free for tests like this one.
    let run = d.me().ok("sandbox_run", json!({"command": "python3 /ask.py example.com example.org", "image": image}), JOB);
    let said = run["output"].as_str().unwrap_or_default();
    assert!(said.contains("example.com answered") && said.contains("example.org failed"), "{said}");

    let passed = |row: &Value| row["allowed"].as_bool().or_else(|| find_text(row, &["verdict", "state", "result"]).map(|word| word == "allowed"));
    let log = wait_for("both addresses in the log", SOON, || {
        let page = d.click("sandbox_connections", json!({"chat_id": d.me().conv}))?;
        let rows = find(&page, &["items", "connections", "rows"]).and_then(Value::as_array).cloned().unwrap_or_default();
        let verdict = |host: &str| rows.iter().find(|r| r.to_string().contains(host)).and_then(passed);
        if (verdict("example.com"), verdict("example.org")) == (Some(true), Some(false)) { Ok(page) } else { Err(page.to_string()) }
    });
    let log = log.unwrap_or_else(|why| panic!("{why}"));
    assert!(!log.to_string().contains("https://example.com/"), "the log keeps addresses, no paths: {log}");
    d.finish();
}

/// Each new language is set up once and says hello from inside the walls.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_five_languages_say_hello_inside_the_walls() {
    let Some(d) = Duck::start("next_five_languages_say_hello_inside_the_walls", vm_shared) else { return };
    let me = d.me();
    me.write("hello.go", "package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(\"hello\") }\n");
    me.write("Hello.java", "public class Hello { public static void main(String[] a) { System.out.println(\"hello\"); } }\n");
    me.write("hello.ts", "console.log(\"hello\");\n");
    let languages: [(&str, &[&str]); 5] = [
        ("go", &["go run hello.go"]),
        ("java", &["java Hello.java"]),
        ("dotnet", &["dotnet new console -o cs", "dotnet run --project cs"]),
        ("bun", &["bun hello.ts"]),
        ("deno", &["deno run hello.ts"]),
    ];
    // Outside a VM on Windows .NET waits for the person's yes to Microsoft's terms; elsewhere
    // there are none and this is refused.
    let _ = d.click("sandbox_runtimes", json!({"action": "agree", "language": "dotnet"}));
    // Every language is tried: one that fails doesn't hide the next.
    let mut wrong = Vec::new();
    for (runtime, commands) in languages {
        if let Err(why) = me.tool("sandbox_setup", json!({"runtime": runtime}), UP) {
            wrong.push(why);
            continue;
        }
        let mut last = Err(String::new());
        for command in commands {
            // Go's first run compiles its whole standard library: over ten minutes on GitHub's
            // Mac, whose VM has one core.
            last = me.tool("sandbox_run", json!({"command": command, "timeout_s": 600 * SLOWER}), UP);
        }
        match last {
            // A run in the sandbox's own box answers as the terminal does: `output_tail`.
            Ok(run) if run["exit_code"] == 0 && run["output_tail"].as_str().unwrap_or_default().to_ascii_lowercase().contains("hello") => {}
            other => wrong.push(format!("{runtime}: {other:?}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    d.finish();
}

/// A repo opens by its devcontainer file: its command ran inside, and what Ducky won't do is
/// named before the yes.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_repo_opens_by_its_devcontainer_file() {
    let Some(d) = Duck::start("next_a_repo_opens_by_its_devcontainer_file", vm_shared) else { return };
    d.image();
    let me = d.me();
    let file = json!({"name": "Hello", "image": base(), "containerEnv": {"WORD": "duck"}, "runArgs": ["--privileged"], "postCreateCommand": "echo $WORD > /tmp/made.txt"});
    me.write("repo/.devcontainer/devcontainer.json", &format!("// a comment, as these files have\n{file}\n"));
    let call = |action: &str, token: &str| json!({"action": action, "args": {"folder": "work/repo", "token": token}, "chat_id": me.conv});
    let plan = d.click("sandbox_devcontainer", call("plan", "")).unwrap_or_else(|why| panic!("{why}"));
    assert!(plan["refused"].to_string().contains("privileged"), "{plan}");
    assert!(plan["commands"].to_string().contains("made.txt"), "the person sees what will run: {plan}");
    d.refused("sandbox_devcontainer", call("open", "not-the-token"));

    d.done("sandbox_devcontainer", call("open", plan["token"].as_str().unwrap()));
    let row = d.row(plan["name"].as_str().unwrap(), "running");
    let made = d.click("sandbox_files", json!({"row_id": row["id"], "path": "/tmp/made.txt"})).unwrap();
    assert_eq!(made["text"], "duck\n", "{made}");
    d.finish();
}

trait Door: Read + Write + Send {}
impl<T: Read + Write + Send> Door for T {}

/// One request at the engine's own address (`npipe:////./pipe/…` or `unix:///…`), as `docker`
/// sends it.
fn knock(address: &str, method: &str, path: &str, body: &Value) -> R<Http> {
    #[cfg(windows)]
    let door = std::fs::OpenOptions::new().read(true).write(true).open(address.trim_start_matches("npipe://").replace('/', "\\"));
    #[cfg(unix)]
    let door = std::os::unix::net::UnixStream::connect(address.trim_start_matches("unix://"));
    let mut door: Box<dyn Door> = Box::new(door.map_err(|e| format!("{address}: {e}"))?);
    let body = if body.is_null() { String::new() } else { body.to_string() };
    // 1.0: never answered in chunks.
    let request = format!("{method} {path} HTTP/1.0\r\nHost: ducky\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    let (tx, rx) = mpsc::channel();
    // A pipe has no read limit of its own: the wait below is the limit.
    std::thread::spawn(move || {
        let mut raw = Vec::new();
        let mut part = [0; 4096];
        let sent = door.write_all(request.as_bytes()).and_then(|()| door.flush());
        while sent.is_ok() {
            match door.read(&mut part) {
                Ok(n) if n > 0 => raw.extend_from_slice(&part[..n]),
                _ => break,
            }
            let whole = parse_http(&raw).is_some_and(|a| a.headers.iter().find(|(k, _)| k == "content-length").is_some_and(|(_, n)| n.parse::<usize>().is_ok_and(|n| a.body.len() >= n)));
            if whole {
                break;
            }
        }
        let _ = tx.send(raw);
    });
    let limit = 30 * SLOWER;
    let raw = rx.recv_timeout(Duration::from_secs(limit)).map_err(|_| format!("{method} {path}: no answer at {address} within {limit} s"))?;
    parse_http(&raw).ok_or_else(|| format!("{method} {path}: no HTTP answer at {address}"))
}

/// The person's own tools reach the engine through a door that keeps Ducky's rules.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_the_engine_door_refuses_privileged() {
    let Some(d) = Duck::start("next_the_engine_door_refuses_privileged", vm_shared) else { return };
    // The build brings the public image into the VM; what it built is the chat's own.
    let (of_a_chat, public) = (d.image(), base());
    d.later("sandbox_engine_door", json!({"action": "off"}));
    let on = d.done("sandbox_engine_door", json!({"action": "on"})).to_string();
    let address = on.split('"').find(|word| word.starts_with("npipe:") || word.starts_with("unix:")).unwrap_or_else(|| panic!("no address: {on}")).to_string();
    let ping = wait_for("the engine's answer", SOON, || knock(&address, "GET", "/_ping", &Value::Null)).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!((ping.status, ping.body.trim()), (200, "OK"), "the door leads to the engine");

    let ask = |method: &str, path: &str, body: Value| knock(&address, method, &format!("/v1.41/containers/{path}"), &body).unwrap_or_else(|why| panic!("{why}"));
    let create = |name: &str, image: &str, wish: &Value| ask("POST", &format!("create?name={name}"), json!({"Image": image, "Cmd": ["sleep", "300"], "HostConfig": wish}));

    // Without a wish the same request makes a container that runs: what is refused below is
    // refused for its wish and nothing else.
    let plain = format!("{}-plain", d.run.ns);
    let made = create(&plain, &public, &json!({}));
    assert_eq!(made.status, 201, "a plain container: {}", made.body);
    let started = ask("POST", &format!("{plain}/start"), Value::Null);
    assert_eq!(started.status, 204, "its start: {}", started.body);
    let seen = ask("GET", &format!("{plain}/json"), Value::Null);
    assert!(seen.status == 200 && seen.body.contains("\"Running\":true"), "it runs: {} {}", seen.status, seen.body);
    let gone = ask("DELETE", &format!("{plain}?force=true"), Value::Null);
    assert!(gone.status < 300, "its removal: {} {}", gone.status, gone.body);

    // No name holds a word of a reason: a refusal that only repeats the name must not pass.
    let refused = [
        (&public, json!({"Privileged": true}), "HostConfig.Privileged"),
        (&public, json!({"CapAdd": ["SYS_ADMIN"]}), "HostConfig.CapAdd"),
        (&public, json!({"NetworkMode": "host"}), "the VM's own network"),
        (&public, json!({"Binds": ["/etc:/pc"]}), "only a sandbox's work or downloads folder"),
        (&of_a_chat, json!({}), "one of Ducky's chats"),
    ];
    for (n, (image, wish, why)) in refused.iter().enumerate() {
        let name = format!("{}-no-{n}", d.run.ns);
        let made = create(&name, image, wish);
        assert_eq!(made.status, 403, "{wish} went through: {}", made.body);
        assert!(made.body.contains(why), "{wish}: the refusal does not say why: {}", made.body);
        assert_eq!(ask("GET", &format!("{name}/json"), Value::Null).status, 404, "{wish}: a container was made");
    }
    d.finish();
}

/// After a sleep the VM's clock is set. The sleep is played: the VM's clock goes back seven
/// hours, and the backend is held still until its next look at the time comes far too late.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_a_clock_jump_sets_the_vms_clock() {
    use backend::sandbox::vm::{engine, macos};
    const CASE_NAME: &str = "next_a_clock_jump_sets_the_vms_clock";
    if cfg!(windows) {
        // Every WSL distro on a PC shares one clock, the person's own too: never turned here.
        eprintln!("DUCKY-SKIP {CASE_NAME}: on Windows Ducky's VM has no clock of its own to turn back");
        return;
    }
    let Some(d) = Duck::start(CASE_NAME, vm_alone) else { return };
    let port = d.container("clock", &d.image(), json!({}));
    let off = || -> R<i64> {
        let vm: i64 = sh(port, "date +%s")?.parse::<i64>().map_err(|e| e.to_string())?;
        let pc = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        Ok(vm - pc)
    };
    assert!(off().unwrap().abs() < 30, "the clocks agree at first");

    let data = d.data();
    let paths = engine::Paths { tools_root: data.join("tools").join("sandbox"), lima_home: macos::lima_home(), app_data: data.clone() };
    let machine = engine::machine_name(&data);
    let tool = engine::podman(engine::Os::current(), &paths, &machine);
    let root = |script: &str| {
        let ran = Command::new(&tool.program).envs(tool.env.iter().cloned()).args(["shell", &machine, "sudo", "sh", "-c", script]).stdin(Stdio::null()).output();
        assert!(ran.as_ref().is_ok_and(|r| r.status.success()), "{script}: {ran:?}");
    };
    // The VM's own time service would set it too, and the case would prove nothing.
    root("timedatectl set-ntp false; date -s @$(($(date +%s) - 25200))");
    let turned = off();
    let pid = d.backend.as_ref().unwrap().child.id().to_string();
    let signal = |name: &str| Command::new("kill").args([name, &pid]).status().is_ok_and(|s| s.success());
    let held = signal("-STOP");
    std::thread::sleep(Duration::from_secs(110));
    let on = signal("-CONT");
    let set = wait_for("the VM's clock to be set", SOON, || off().and_then(|off| if off.abs() < 30 { Ok(()) } else { Err(format!("{off} s off")) }));
    // The VM may be shared with the next case: right again before anything can fail.
    root(&format!("timedatectl set-ntp true; date -s @{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()));
    assert!(turned.as_ref().is_ok_and(|off| *off < -25_000), "the VM's clock did not go back: {turned:?}");
    assert!(held && on, "the backend could not be held still");
    set.unwrap_or_else(|why| panic!("{why}"));
    d.finish();
}

/// Clean takes images and stopped things; every volume stays with its data.
#[test]
#[ignore = "live: needs Ducky's Linux VM"]
fn next_clean_keeps_every_volume() {
    // It cleans the whole VM: no other case may be on it.
    let Some(d) = Duck::start("next_clean_keeps_every_volume", vm_alone) else { return };
    let volume = json!({"volumes": [{"name": "keep", "guest": "/data"}]});
    let port = d.container("before", &d.image(), volume.clone());
    sh(port, "echo 42 orders > /data/orders.txt").unwrap();
    let row = d.row("before", "running");
    let generation = d.rows().unwrap().1;
    d.done("sandbox_action", json!({"row_id": row["id"], "action": "stop", "generation": generation}));
    let kept = d.volume("keep")["id"].clone();

    d.done_in(UP, "sandbox_reset", json!({"action": "clean"}));
    let gone = wait_for("the stopped container to go", SOON, || d.rows().and_then(|(rows, _)| if rows.iter().any(|r| named(r, "before")) { Err(format!("{rows:?}")) } else { Ok(()) }));
    gone.unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(d.volume("keep")["id"], kept);
    let port = d.container("after", &d.image(), volume);
    assert_eq!(sh(port, "cat /data/orders.txt").unwrap(), "42 orders");
    d.finish();
}
