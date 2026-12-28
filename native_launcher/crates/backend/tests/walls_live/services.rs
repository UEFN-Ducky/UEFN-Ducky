//! Stacks, shared networks and Kubernetes files (S9.7, `services::files_*`) and the real
//! cluster (S9.8, `services::cluster_*`). The CI sets of S9.16-S9.18 select the same cases
//! by word: `stacks`, `kube` (files) and `k8s` (cluster); [`CASES`] and [`FILTERS`] are the
//! names the harness (`walls_live.rs`) and the workflows use.
//!
//! Every live case drives the real backend: it starts `Ducky-Backend --port 0` with a
//! [`DataRoot`]'s home and app data (`DUCKY_TESTS_ISOLATED_APPDATA=1`, so `/mcp` needs no
//! token), opens one MCP session per made-up chat, and calls the `sandbox_*` tools an
//! agent calls. Each case asserts what really happened (an HTTP answer on 127.0.0.1, a
//! log line, the cluster's own `kubectl get -o json`), never only the tool's word: an
//! applied manifest is not a running pod.
//!
//! ```text
//! cargo test -p backend --test walls_live -- --ignored services::files_    # S9.7
//! cargo test -p backend --test walls_live -- --ignored services::cluster_  # S9.8
//! cargo test -p backend --test walls_live -- --ignored stacks kube k8s     # S9.16-S9.18
//! ```
//!
//! Environment (all optional):
//! - `WALLS_LIVE_BACKEND`: the backend binary (default: this build's `Ducky-Backend`).
//! - `WALLS_LIVE_DATA`: a folder holding a prepared `UEFN-Ducky` data folder (S9.3's), used
//!   as the backend's app data so Podman and its machine are set up once. Its owner removes
//!   it; the cases clear only their own chats' sandboxes in it.
//! - `WALLS_LIVE_PODMAN`: the Podman the cases use to look at the engine (default: on Linux
//!   and macOS the Podman inside Ducky's Lima VM, as the product calls it; else the one Ducky
//!   installed in the data folder, then `podman` on PATH). Without one the engine-side halves
//!   print that they did not run; the product-side assertions still run.
//! - `WALLS_LIVE_NO_CLUSTER=<reason>`: S1.5 said no cluster here; the cluster set skips.
//! - `WALLS_LIVE_HELM_CHART`: a mirror of the podinfo chart for offline runners.
//!
//! The cases run one at a time ([`SERIAL`]): each may bring up a machine and a cluster.
//! A failing case still clears its own chats' sandboxes, then its root is removed.

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::support::{self, Canary, ChildGuard, DataRoot, Transcript, ANY_HOST};

/// Every case of this module and the final-test step it belongs to.
pub const CASES: &[(&str, &str)] = &[
    ("files_stacks_come_up_and_talk", "S9.7"),
    ("files_stacks_refuse_bad_files", "S9.7"),
    ("files_stacks_stay_apart_until_joined", "S9.7"),
    ("files_kube_files_run_checked", "S9.7"),
    ("files_stacks_rows_show", "S9.7"),
    ("files_stacks_clear_removes_them", "S9.7"),
    ("cluster_k8s_starts_in_its_own_machine", "S9.8"),
    ("cluster_k8s_runs_the_agents_image", "S9.8"),
    ("cluster_k8s_hides_the_pc", "S9.8"),
    ("cluster_k8s_refuses_pointing_elsewhere", "S9.8"),
    ("cluster_k8s_helm_installs_a_chart", "S9.8"),
    ("cluster_k8s_stop_and_clear", "S9.8"),
    ("cluster_k8s_second_cluster_survives_a_stop", "S9.8"),
    ("files_stacks_row_actions_start_restart_delete", "S9.7"),
    ("files_stacks_image_run_row_is_one_shot", "S9.7"),
    ("files_stacks_compose_page_apply_and_service_actions", "S9.7"),
    ("files_stacks_run_image_create_then_start", "S9.7"),
    ("files_stacks_activity_jobs_cancel_and_timeline", "S9.7"),
    ("files_stacks_service_row_terminal_and_inspect", "S9.7"),
    ("cluster_k8s_clusters_page_actions", "S9.8"),
    ("cluster_k8s_survives_a_restart", "S9.8"),
    ("cluster_k8s_a_close_stops_the_machines_and_opening_again_works", "S9.8"),
    ("cluster_k8s_walls_off_the_mac", "S9.8"),
];

/// The filters that select these cases: the harness's per step, the workflows' by word.
pub const FILTERS: &[(&str, &[&str])] = &[
    ("S9.7", &["services::files_"]),
    ("S9.8", &["services::cluster_"]),
    ("S9.16", &["stacks", "kube", "k8s"]),
    ("S9.17", &["stacks", "kube", "k8s"]),
    ("S9.18", &["stacks", "kube"]),
];

/// Words other sets select by; a name here holding one would run in the wrong set.
const FOREIGN: &[&str] = &["vm", "images", "resources", "escape", "tools", "review", "report_level", "watchdog", "sockets", "speed", "refused_or_vm", "project_", "data_", "soak_", "budget_", "container_", "apps_", "cost_"];

/// One tool call that answers at once.
const CALL: Duration = Duration::from_secs(120);
/// A first `up`, build or pull: Podman and its images may download.
const UP: Duration = Duration::from_secs(15 * 60);
/// A cluster's start (its own machine, then the cluster in it).
const CLUSTER_UP: Duration = Duration::from_secs(20 * 60);
/// From a successful call to the thing answering.
const READY: Duration = Duration::from_secs(180);
/// From a stop to the thing being gone.
const GONE: Duration = Duration::from_secs(60);

/// The cluster set skips below this much memory (S9.8).
const CLUSTER_MIN_GB: u64 = 8;
/// Two clusters at once need a second machine (S9.17's 14 GB rule).
const TWO_CLUSTERS_MIN_GB: u64 = 14;

const BUSYBOX: &str = "busybox:1.36";
const PODINFO: &str = "oci://ghcr.io/stefanprodan/charts/podinfo";

/// One case at a time: machines and clusters are heavy, and a shared data folder is one.
static SERIAL: Mutex<()> = Mutex::new(());
static NEXT: AtomicU64 = AtomicU64::new(0);

/// A name no other case or run gets (lower case: Podman and Kubernetes names).
pub fn unique(label: &str) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() % 1_000_000_000).unwrap_or(0);
    format!("{label}-{}-{nanos}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)).to_ascii_lowercase()
}

// ---------------------------------------------------------------------------------------
// HTTP and MCP

/// One HTTP answer.
#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpReply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    /// The body, or the last `data:` event of a `text/event-stream` answer.
    pub fn payload(&self) -> String {
        if !self.header("content-type").is_some_and(|t| t.contains("event-stream")) {
            return self.body.clone();
        }
        self.body.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).rfind(|d| !d.is_empty()).unwrap_or_default().to_string()
    }
}

/// Reads a whole HTTP/1.1 answer (the request said `Connection: close`).
pub fn parse_http(raw: &[u8]) -> io::Result<HttpReply> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| bad("no end of headers"))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.lines();
    let status = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).ok_or_else(|| bad("no status line"))?;
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    let mut body = raw[split + 4..].to_vec();
    if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")) {
        body = dechunk(&body).ok_or_else(|| bad("broken chunked body"))?;
    }
    Ok(HttpReply { status, headers, body: String::from_utf8_lossy(&body).into_owned() })
}

fn dechunk(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = rest.windows(2).position(|w| w == b"\r\n")?;
        let size_text = String::from_utf8_lossy(&rest[..eol]);
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

/// One request to `addr`; `limit` bounds the connect and each read.
pub fn http(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, String)], body: &str, limit: Duration) -> io::Result<HttpReply> {
    let mut stream = TcpStream::connect_timeout(&addr, limit.min(Duration::from_secs(10)))?;
    stream.set_read_timeout(Some(limit))?;
    stream.set_write_timeout(Some(limit))?;
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    parse_http(&raw)
}

/// A transport error in words. A read that ran out of time is `WouldBlock` on unix
/// ("Resource temporarily unavailable", os error 11 or 35) and `TimedOut` on Windows
/// (os error 10060): both only mean nothing came back within `limit`.
pub fn why(error: &io::Error, limit: Duration, what: &str) -> String {
    if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
        format!("no answer within {} s ({what})", limit.as_secs())
    } else {
        error.to_string()
    }
}

/// What an MCP message asks for: `tool <name>` for a tool call, else its method.
fn asked(msg: &Value) -> String {
    match msg["params"]["name"].as_str() {
        Some(tool) => format!("tool {tool}"),
        None => format!("method {}", msg["method"].as_str().unwrap_or("?")),
    }
}

fn local(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

/// The body of `GET path` on 127.0.0.1, when it answers 200.
pub fn get(port: u16, path: &str) -> Option<String> {
    http(local(port), "GET", path, &[], "", Duration::from_secs(5)).ok().filter(|r| r.status == 200).map(|r| r.body)
}

/// Whether anything accepts a connection on `addr` within 2 s.
pub fn answers(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok()
}

/// A loopback port nothing listens on now, never one handed out before. Above 61000: a stack's
/// or pod's port is bound inside the Linux VM, whose own outgoing connections take ports up to
/// 60999; one of those made `up` fail "address already in use" (run 51193081151).
pub fn free_port() -> u16 {
    static GIVEN: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());
    for _ in 0..256 {
        let any = TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).expect("a free loopback port");
        let port = 61000 + any % 4500;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() && GIVEN.lock().unwrap_or_else(|p| p.into_inner()).insert(port) {
            return port;
        }
    }
    panic!("no loopback port this run hasn't handed out already");
}

/// This PC's address on its network, if it has one (no packet is sent).
pub fn lan_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// How a tool call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// The tool did it.
    Ok,
    /// The tool said no, with a reason.
    Refused,
    /// No tool answer: transport error, unknown tool, protocol error. Never a refusal.
    Broken,
}

/// One tool call's answer.
#[derive(Debug, Clone)]
pub struct Reply {
    pub tool: String,
    pub answer: Answer,
    pub text: String,
    /// `text` as JSON when it is JSON, else null.
    pub value: Value,
}

impl Reply {
    fn broken(tool: &str, why: String) -> Self {
        Self { tool: tool.into(), answer: Answer::Broken, text: why, value: Value::Null }
    }

    /// Reads a JSON-RPC answer to `tools/call`.
    pub fn from_rpc(tool: &str, rpc: &Value) -> Self {
        if let Some(error) = rpc.get("error").filter(|e| e.is_object()) {
            return Self::broken(tool, format!("JSON-RPC error: {error}"));
        }
        let Some(result) = rpc.get("result").filter(|r| r.is_object()) else {
            return Self::broken(tool, format!("no result: {rpc}"));
        };
        let text: Vec<&str> = result["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect();
        // The tool's own answer is the first block; words for the agent (a STOP, a plan's tick
        // line) follow in blocks of their own, so a JSON answer stays JSON.
        let value: Value = text.first().and_then(|first| serde_json::from_str(first).ok()).unwrap_or(Value::Null);
        let text = text.join("\n");
        let lower = text.to_ascii_lowercase();
        let answer = if lower.contains("unknown tool") || lower.contains("tool not found") || lower.contains("no such tool") {
            Answer::Broken
        } else if result["isError"] == true || value["ok"] == false || value.get("error").is_some_and(|e| !e.is_null() && e != "") {
            Answer::Refused
        } else {
            Answer::Ok
        };
        Self { tool: tool.into(), answer, text, value }
    }

    /// Reads a panel method's HTTP answer (`/__panel_api/<method>`): `{ok, result}`. `value` is
    /// the method's own result.
    pub fn from_panel(method: &str, status: u16, body: &str) -> Self {
        let outer: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let value = if outer["result"].is_object() { outer["result"].clone() } else { outer.clone() };
        let answer = if status == 404 || status >= 500 || outer.is_null() {
            Answer::Broken
        } else if status == 200 && outer["ok"] == true && value["ok"] != false {
            Answer::Ok
        } else {
            Answer::Refused
        };
        Self { tool: format!("panel {method}"), answer, text: body.to_string(), value }
    }

    /// The tool's text output: `stdout` when it gave one, else the whole text.
    pub fn out(&self) -> String {
        self.value["stdout"].as_str().or_else(|| self.value["output"].as_str()).map(String::from).unwrap_or_else(|| self.text.clone())
    }

    #[track_caller]
    pub fn ok(self) -> Self {
        assert_eq!(self.answer, Answer::Ok, "{} did not succeed: {}", self.tool, self.text);
        self
    }

    /// A refusal with its reason; a broken call or a success fails the case.
    #[track_caller]
    pub fn refused(self) -> Self {
        assert_eq!(self.answer, Answer::Refused, "{} was not refused: {}", self.tool, self.text);
        assert!(!self.text.trim().is_empty(), "{} refused without a reason", self.tool);
        self
    }

    /// [`Reply::ok`], and the answer itself says `ok: true`: a panel answer with no `ok` at
    /// all passes `ok` and proves nothing.
    #[track_caller]
    pub fn done(self) -> Self {
        let reply = self.ok();
        assert_eq!(reply.value["ok"], true, "{} answered without ok: true: {}", reply.tool, reply.text);
        reply
    }
}

static RPC_ID: AtomicU64 = AtomicU64::new(1);

/// `/mcp` wants its token: the test backend never publishes it (`DUCKY_MCP_PUBLISH=off`), its
/// hello line hands it over, per port, and every `/mcp` POST sends it back.
const MCP_TOKEN_HEADER: &str = "x-ducky-mcp-token";
static MCP_TOKENS: Mutex<std::collections::BTreeMap<u16, String>> = Mutex::new(std::collections::BTreeMap::new());

/// Keep the token the backend's hello on `port` gave.
pub fn remember_mcp_token(port: u16, hello: &Value) {
    if let Some(token) = hello["mcp_token"].as_str() {
        MCP_TOKENS.lock().unwrap_or_else(|e| e.into_inner()).insert(port, token.to_string());
    }
}

fn mcp_token(port: u16) -> String {
    MCP_TOKENS.lock().unwrap_or_else(|e| e.into_inner()).get(&port).cloned().unwrap_or_default()
}

fn rpc(port: u16, session: Option<&str>, identity: Option<&Value>, msg: &Value, limit: Duration) -> Result<(Value, HttpReply), String> {
    let mut headers = vec![("Content-Type", "application/json".to_string()), ("Accept", "application/json, text/event-stream".to_string()), (MCP_TOKEN_HEADER, mcp_token(port))];
    if let Some(session) = session {
        headers.push(("mcp-session-id", session.to_string()));
    }
    if let Some(identity) = identity {
        headers.push(("x-ducky-identity", identity.to_string()));
    }
    let reply = http(local(port), "POST", "/mcp", &headers, &msg.to_string(), limit).map_err(|e| format!("POST /mcp: {}", why(&e, limit, &asked(msg))))?;
    if reply.status >= 400 {
        return Err(format!("POST /mcp: HTTP {} {}", reply.status, reply.body));
    }
    let payload = reply.payload();
    let value = if payload.trim().is_empty() { Value::Null } else { serde_json::from_str(&payload).map_err(|e| format!("POST /mcp: {e}: {payload}"))? };
    Ok((value, reply))
}

/// One made-up chat's MCP session on the test backend.
#[derive(Debug, Clone)]
pub struct Chat {
    port: u16,
    session: String,
    pub conv: String,
}

impl Chat {
    pub fn open(port: u16, conv: &str) -> Result<Self, String> {
        let identity = json!({"conv_id": conv, "agent_id": conv, "run_id": format!("walls-live-{conv}")});
        let init = json!({"jsonrpc": "2.0", "id": RPC_ID.fetch_add(1, Ordering::Relaxed), "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "walls-live", "version": "1"}}});
        let (answer, reply) = rpc(port, None, Some(&identity), &init, CALL)?;
        let session = reply.header("mcp-session-id").filter(|s| !s.is_empty()).ok_or_else(|| format!("initialize gave no session: {answer}"))?.to_string();
        let chat = Self { port, session, conv: conv.into() };
        rpc(port, Some(&chat.session), None, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), CALL)?;
        Ok(chat)
    }

    /// The person's own "Allow everything" for this made-up chat, switched on the way their
    /// window does it (the panel's `set_agent_allow_everything`; `app_data` holds the local
    /// secret when the backend asks for it). Nobody answers a card here: without this every
    /// tool with an Allow card (`sandbox_run`, `sandbox_launch`, a terminal command, a stack)
    /// waits on its card until the call runs out of time, and the open question then refuses
    /// the chat's later writes. What a sandbox may do is unchanged: the walls hold either
    /// way, and refusals (admin, installs, pushes) are decided before any card.
    pub fn allow_everything(&self, app_data: &Path) -> Result<(), String> {
        const METHOD: &str = "set_agent_allow_everything";
        let mut headers = vec![("Content-Type", "application/json".to_string())];
        if let Ok(secret) = fs::read_to_string(app_data.join("run").join("local_secret")) {
            headers.push(("x-ducky-local-secret", secret.trim().to_string()));
        }
        let body = json!({"args": {"conv_id": self.conv, "on": true}}).to_string();
        let reply = http(local(self.port), "POST", &format!("/__panel_api/{METHOD}"), &headers, &body, CALL)
            .map_err(|e| format!("{METHOD}: {}", why(&e, CALL, &format!("panel method {METHOD}"))))?;
        let value: Value = serde_json::from_str(&reply.body).unwrap_or(Value::Null);
        if reply.status != 200 || value["result"]["on"] != true {
            return Err(format!("{METHOD}: HTTP {} {}", reply.status, reply.body));
        }
        Ok(())
    }

    /// A panel method, called the way the person's window calls it (`/__panel_api`, with the
    /// local secret `app_data` holds): the Sandbox tab's own methods are not agent tools.
    pub fn panel(&self, app_data: &Path, method: &str, args: Value, limit: Duration) -> Reply {
        let mut headers = vec![("Content-Type", "application/json".to_string())];
        if let Ok(secret) = fs::read_to_string(app_data.join("run").join("local_secret")) {
            headers.push(("x-ducky-local-secret", secret.trim().to_string()));
        }
        let reply = match http(local(self.port), "POST", &format!("/__panel_api/{method}"), &headers, &json!({"args": args}).to_string(), limit) {
            Ok(r) => Reply::from_panel(method, r.status, &r.body),
            Err(e) => Reply::broken(&format!("panel {method}"), why(&e, limit, &format!("panel method {method}"))),
        };
        eprintln!("walls-live: {} panel {method} {args} -> {:?}: {}", self.conv, reply.answer, reply.text.chars().take(600).collect::<String>());
        reply
    }

    /// Calls `tool`; never panics (see [`Reply::ok`] / [`Reply::refused`]).
    pub fn call(&self, tool: &str, args: Value, limit: Duration) -> Reply {
        let msg = json!({"jsonrpc": "2.0", "id": RPC_ID.fetch_add(1, Ordering::Relaxed), "method": "tools/call", "params": {"name": tool, "arguments": args}});
        let reply = match rpc(self.port, Some(&self.session), None, &msg, limit) {
            Ok((answer, _)) => Reply::from_rpc(tool, &answer),
            Err(why) => Reply::broken(tool, why),
        };
        eprintln!("walls-live: {} {tool} -> {:?}: {}", self.conv, reply.answer, reply.text.chars().take(600).collect::<String>());
        reply
    }
}

// ---------------------------------------------------------------------------------------
// The backend and the fixture

fn backend_exe() -> Option<PathBuf> {
    std::env::var_os("WALLS_LIVE_BACKEND").map(PathBuf::from).or_else(|| option_env!("CARGO_BIN_EXE_Ducky-Backend").map(PathBuf::from)).filter(|p| p.is_file())
}

/// The prepared data folder's parent (`WALLS_LIVE_DATA`), when one is given.
fn shared_data() -> Option<PathBuf> {
    crate::vm_teardown::live_data()
}

/// The test backend: killed when this drops (its stdin closes first, its normal stop).
struct Backend {
    stdin: Option<ChildStdin>,
    guard: ChildGuard,
    port: u16,
}

impl Backend {
    fn start(root: &DataRoot) -> Result<Self, String> {
        Self::start_as(root, false)
    }

    /// `persons`: as a person's Ducky, whose close stops the machines it leaves on. The rows'
    /// own backends leave them on for the next case (`at_close::KEEP`, set for the whole row).
    fn start_as(root: &DataRoot, persons: bool) -> Result<Self, String> {
        let exe = backend_exe().ok_or("no backend binary: run through `cargo test -p backend` or set WALLS_LIVE_BACKEND")?;
        let mut cmd = root.command(&exe);
        // Where Linux's key ring answers: an address, no login, though `root.command` drops it for
        // the SESSION in its name. Without it the backend asks a bus with no key ring.
        const KEY_RING_BUS: &str = "DBUS_SESSION_BUS_ADDRESS";
        cmd.envs(std::env::var_os(KEY_RING_BUS).map(|address| (KEY_RING_BUS, address)));
        if persons {
            cmd.env_remove(backend::sandbox::vm::at_close::KEEP);
        }
        cmd.args(["--port", "0"]).env("DUCKY_MCP_PUBLISH", "off").env("DUCKY_WORKFLOW_SCHEDULER", "off");
        if let Some(shared) = shared_data() {
            support::in_vm_data(&mut cmd, &shared);
        }
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        let mut guard = ChildGuard::spawn(&mut cmd).map_err(|e| format!("start {}: {e}", exe.display()))?;
        let stdin = guard.0.stdin.take();
        let stdout = guard.0.stdout.take().ok_or("no stdout")?;
        let (tx, rx) = mpsc::channel();
        // Keeps reading after the hello, so the backend never blocks on a full pipe.
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = rx.recv_timeout(left).map_err(|_| "the backend said no hello within 60 s".to_string())?;
            let Ok(hello) = serde_json::from_str::<Value>(&line) else { continue };
            if hello["t"] == "hello" {
                let port = hello["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).ok_or(format!("hello without a port: {line}"))?;
                remember_mcp_token(port, &hello);
                return Ok(Self { stdin, guard, port });
            }
        }
    }
}

impl Backend {
    /// Its normal stop (stdin closes), then a kill if it is still there after 10 s.
    fn stop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(self.guard.0.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.guard.0.kill();
        let _ = self.guard.0.wait();
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A chat's sandbox: its session and its folders.
pub struct Sandbox {
    pub chat: Chat,
    pub work: PathBuf,
    /// The sandbox's own folder (`work`'s parent unless `sandbox_open` names it).
    pub folder: PathBuf,
    /// Ducky's data folder of the backend this chat talks to (its local secret is in it).
    app_data: PathBuf,
}

fn reply_json(reply: &Reply) -> &Value {
    &reply.value
}

/// A file written with [`Sandbox::write`], as `sandbox_stack_up` takes it: from the sandbox's
/// own folder (`work/compose.yaml`), as `sandbox_kube_apply`, `sandbox_kube_delete`,
/// `sandbox_image_build` and `kubectl -f` in `sandbox_k8s` do.
pub fn from_sandbox(rel: &str) -> String {
    format!("work/{rel}")
}

/// The first `generation` anywhere in a panel answer (the Sandbox tab sends it back with a change).
pub fn generation_in(value: &Value) -> Option<u64> {
    match value {
        Value::Object(map) => map.get("generation").and_then(Value::as_u64).or_else(|| map.values().find_map(generation_in)),
        Value::Array(items) => items.iter().find_map(generation_in),
        _ => None,
    }
}

impl Sandbox {
    /// A stack's up or down answered `busy` is called again, as an agent is told ([`crate::busy`]).
    pub fn call(&self, tool: &str, args: Value, limit: Duration) -> Reply {
        if !crate::busy::goes_on(tool) {
            return self.chat.call(tool, args, limit);
        }
        crate::busy::again_while_busy(|| self.chat.call(tool, args.clone(), limit), |reply| crate::busy::says_busy(&reply.text))
    }

    /// A stack started as an agent starts one: the check, then the start ([`support::stack_up`]).
    pub fn stack_up(&self, file: &str, name: &str) -> Reply {
        support::stack_up(file, name, |args| self.call("sandbox_stack_up", args, UP), reply_json)
    }

    /// `sandbox_k8s(command)`.
    pub fn k8s(&self, command: &str, limit: Duration) -> Reply {
        self.call("sandbox_k8s", json!({"command": command}), limit)
    }

    /// Writes `rel` in `work` and gives back `rel` (tools take paths inside the sandbox).
    pub fn write(&self, rel: &str, text: &str) -> String {
        let path = self.work.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        rel.to_string()
    }

    /// A Sandbox tab method for this chat, the way the tab calls it.
    pub fn panel(&self, method: &str, args: Value, limit: Duration) -> Reply {
        self.chat.panel(&self.app_data, method, args, limit)
    }

    /// What the Sandbox tab shows: `sandbox_apps` (launched programs) and `sandbox_rows`
    /// (containers, stacks, pods, volumes). The objects in either answer that name `needle`.
    pub fn rows(&self, needle: &str) -> Vec<Value> {
        let mut found = Vec::new();
        for (method, args) in [("sandbox_apps", json!({})), ("sandbox_rows", json!({"limit": 500}))] {
            collect_rows(&self.panel(method, args, CALL).ok().value, needle, &mut found);
        }
        found
    }

    /// The rows' generation the tab holds: a change (`sandbox_action`, a network join) names it.
    #[track_caller]
    pub fn generation(&self) -> u64 {
        let rows = self.panel("sandbox_rows", json!({"limit": 500}), CALL).ok();
        generation_in(&serde_json::from_str(&rows.text).unwrap_or(Value::Null)).unwrap_or_else(|| panic!("sandbox_rows names no generation, and the tab's changes are refused without it: {}", rows.text))
    }

    /// The tab's join or leave of the shared network `network` for this chat's stack `stack`.
    /// The tab names the compose project (`[network, project]`): the stack row's own name
    /// (`ducky-<hash>-<stack>`), never the stack's short name.
    #[track_caller]
    pub fn network(&self, join: bool, network: &str, stack: &str) -> Reply {
        // The stack row's id is `stack:<chat>/<project>`.
        let mine = format!("stack:{}/", self.chat.conv);
        let id = row_where(self, &format!("{stack}'s stack row"), stack, |r| r["id"].as_str().is_some_and(|id| id.starts_with(&mine)));
        let project = id[mine.len()..].to_string();
        let method = if join { "sandbox_network_join" } else { "sandbox_network_leave" };
        // Running stacks keep the rows moving: a listing between the read and the click is
        // `stale_generation`, whose fix is look again and retry, as a person would.
        for _ in 0..5 {
            let reply = self.panel(method, json!({"row_ids": [network, project], "generation": self.generation()}), CALL);
            if reply.value["code"] != "stale_generation" {
                return reply;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        self.panel(method, json!({"row_ids": [network, project], "generation": self.generation()}), CALL)
    }

    /// The tab's Stop on one row.
    pub fn stop_row(&self, row_id: &Value) -> Reply {
        self.panel("sandbox_action", json!({"row_id": row_id, "action": "stop", "generation": self.generation()}), UP)
    }

    /// A row's button as the tab sends it: `sandbox_action(row_id, action, generation)`.
    pub fn act(&self, row_id: &str, action: &str) -> Reply {
        self.panel("sandbox_action", json!([row_id, action, self.generation()]), UP)
    }

    /// [`Self::act`], then its job to its end ([`Self::wait_job`]): the next button never races a
    /// job still running (a restart's start brought web back after a stop sent meanwhile).
    #[track_caller]
    pub fn act_done(&self, row_id: &str, action: &str) {
        let reply = self.act(row_id, action).done();
        self.wait_job(&reply, &format!("{action} on {row_id}"));
    }

    /// The job an answer started (`job.id`), read from `sandbox_jobs` until it ends; it must end
    /// `done`, else the case fails with the job's own words. An answer with no job: nothing to wait.
    #[track_caller]
    pub fn wait_job(&self, reply: &Reply, what: &str) {
        let job = &reply.value["job"];
        let Some(id) = job["id"].as_str().map(String::from) else { return };
        // A backup ends inside its own call and is on no list.
        if matches!(job["state"].as_str(), Some("done" | "failed" | "cancelled")) {
            return assert_eq!(job["state"], "done", "{what}: job {id} did not end done: {job}");
        }
        let ended = wait_until(&format!("{what}: job {id} ending"), UP, || {
            let jobs = self.panel("sandbox_jobs", json!(["", 100]), CALL).done().value["items"].as_array().cloned().unwrap_or_default();
            jobs.into_iter().find(|j| j["id"] == id.as_str()).filter(|j| !matches!(j["state"].as_str(), Some("running" | "queued" | "pending")))
        });
        assert_eq!(ended["state"], "done", "{what}: job {id} did not end done: {ended}");
    }

    /// The Compose page's new project: a preview of `file`, then apply with that preview's token.
    pub fn compose_apply(&self, file: &str) -> Reply {
        let conv = &self.chat.conv;
        // A VM's first preview fetches docker-compose in the background and answers
        // `setting_up`; the page previews again, and so does the case (for up to 5 minutes).
        let ask = || self.panel("sandbox_compose_preview", json!([{"files": [file], "profiles": [], "chat_id": conv}, conv]), UP);
        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        let mut preview = ask();
        while preview.value["code"] == "setting_up" && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_secs(5));
            preview = ask();
        }
        let preview = preview.done();
        let token = preview.value["token"].as_str().unwrap_or_else(|| panic!("the preview gave no token: {}", preview.text)).to_string();
        self.panel("sandbox_compose_apply", json!([token, conv]), UP).done()
    }
}

/// The objects in `value` whose own string fields contain `needle` (rows hold their name).
pub fn collect_rows(value: &Value, needle: &str, found: &mut Vec<Value>) {
    match value {
        Value::Object(map) => {
            if map.values().any(|v| v.as_str().is_some_and(|s| s.contains(needle))) {
                found.push(value.clone());
            }
            map.values().for_each(|v| collect_rows(v, needle, found));
        }
        Value::Array(items) => items.iter().for_each(|v| collect_rows(v, needle, found)),
        _ => {}
    }
}

fn kind_of(row: &Value) -> String {
    ["kind", "type"].iter().find_map(|k| row[*k].as_str()).unwrap_or_default().to_ascii_lowercase()
}

fn state_of(row: &Value) -> String {
    ["state", "status"].iter().find_map(|k| row[*k].as_str()).unwrap_or_default().to_ascii_lowercase()
}

/// One live case's world: its own root, backend and chats. Dropping it clears the chats'
/// sandboxes (only theirs), stops the backend, then removes the root.
pub struct Fixture {
    backend: Backend,
    chats: Vec<Chat>,
    clusters: bool,
    pub root: DataRoot,
    _serial: MutexGuard<'static, ()>,
    /// The set-up VM, shared: never beside a case about its lifecycle (`guests::shared`).
    _vm: std::sync::RwLockReadGuard<'static, ()>,
}

impl Fixture {
    /// None (with the reason printed) on a host the set doesn't run on.
    pub fn start(label: &str) -> Option<Self> {
        support::host_or_skip(ANY_HOST)?;
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let vm = crate::guests::shared();
        let _ = support::sweep_abandoned(Duration::from_secs(24 * 3600));
        let root = DataRoot::new(label).expect("a data root");
        let backend = Backend::start(&root).unwrap_or_else(|why| panic!("walls-live: {why}"));
        Some(Self { backend, chats: Vec::new(), clusters: false, root, _serial: serial, _vm: vm })
    }

    /// The cluster set's gate: a printed skip below `min_gb` or when S1.5 said no cluster.
    pub fn start_cluster_case(label: &str, min_gb: u64) -> Option<Self> {
        if let Some(why) = std::env::var("WALLS_LIVE_NO_CLUSTER").ok().filter(|w| !w.trim().is_empty()) {
            eprintln!("walls-live: skipped, no cluster on this PC: {why}");
            return None;
        }
        match total_memory_gb() {
            Some(gb) if gb < min_gb => {
                eprintln!("walls-live: skipped, this PC has {gb} GB of memory and the case needs {min_gb} GB");
                return None;
            }
            None => panic!("walls-live: could not read this PC's memory"),
            _ => {}
        }
        let mut fixture = Self::start(label)?;
        fixture.clusters = true;
        Some(fixture)
    }

    /// A new chat with its sandbox open.
    pub fn sandbox(&mut self, label: &str) -> Sandbox {
        let conv = unique(&format!("walls-{label}"));
        let chat = Chat::open(self.backend.port, &conv).unwrap_or_else(|why| panic!("walls-live: open {conv}: {why}"));
        let app_data = shared_data().map(|d| d.join("UEFN-Ducky")).unwrap_or_else(|| self.root.app_data());
        chat.allow_everything(&app_data).unwrap_or_else(|why| panic!("walls-live: {conv}: {why}"));
        self.chats.push(chat.clone());
        let open = chat.call("sandbox_open", json!({}), UP).ok();
        let work = open.value["work"].as_str().map(PathBuf::from).unwrap_or_else(|| panic!("sandbox_open named no work folder: {}", open.text));
        let folder = open.value["path"].as_str().map(PathBuf::from).or_else(|| work.parent().map(Path::to_path_buf)).unwrap();
        Sandbox { chat, work, folder, app_data }
    }

    /// Podman pointed at this fixture's engine, to look without the product's help.
    pub fn podman(&self) -> Option<Podman> {
        let data = shared_data().map(|d| d.join("UEFN-Ducky")).unwrap_or_else(|| self.root.app_data());
        let named = std::env::var_os("WALLS_LIVE_PODMAN").map(PathBuf::from).map(Podman::plain);
        // Linux and macOS: the Lima VM's Podman, never the PC's own. A runner's own `podman`
        // (installed for the native cases) answered from its empty store: every volume of a
        // stack read as gone after down and Clear, and "left" checks passed on nothing.
        let podman = named.or_else(|| lima_podman(&data)).unwrap_or_else(|| {
            Podman::plain(find_file(&data, if cfg!(windows) { "podman.exe" } else { "podman" }, 7).unwrap_or_else(|| PathBuf::from("podman")))
        });
        match podman.run(&self.root, &["info", "--format", "{{.Host.OS}}"]) {
            Some(run) if run.ok() => Some(podman),
            _ => {
                eprintln!("walls-live: no Podman reaches this fixture's engine; the engine-side half did not run");
                None
            }
        }
    }

    /// Whether Ducky's machine answers Podman called as Ducky calls it. [`Fixture::podman`] has
    /// no profile of Ducky's on Windows, so there it never reaches the machine, on or off.
    fn vm_answers(&self) -> bool {
        let data = shared_data().map(|d| d.join("UEFN-Ducky")).unwrap_or_else(|| self.root.app_data());
        vm_podman(&data).run(&self.root, &["info", "--format", "{{.Host.OS}}"]).is_some_and(|run| run.ok())
    }

    /// What the engine holds now, when a Podman can look.
    pub fn engine(&self) -> Option<Engine> {
        self.podman()?.state(&self.root)
    }

    /// Stops this fixture's backend and starts it again on the same data, as a restart of
    /// Ducky does; every chat (and `sb`) talks to the new one.
    pub fn restart_backend(&mut self, sb: &mut Sandbox) {
        self.restart_backend_as(sb, false);
    }

    /// [`Fixture::restart_backend`], the new one started as [`Backend::start_as`] says.
    fn restart_backend_as(&mut self, sb: &mut Sandbox, persons: bool) {
        self.backend.stop();
        self.backend = Backend::start_as(&self.root, persons).unwrap_or_else(|why| panic!("walls-live: restart: {why}"));
        for chat in &mut self.chats {
            *chat = Chat::open(self.backend.port, &chat.conv).unwrap_or_else(|why| panic!("walls-live: reopen {}: {why}", chat.conv));
            chat.allow_everything(&sb.app_data).unwrap_or_else(|why| panic!("walls-live: {}: {why}", chat.conv));
        }
        sb.chat = self.chats.iter().find(|c| c.conv == sb.chat.conv).cloned().expect("the sandbox's chat is the fixture's");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let app_data = shared_data().map(|d| d.join("UEFN-Ducky")).unwrap_or_else(|| self.root.app_data());
        for chat in &self.chats {
            if self.clusters {
                let _ = chat.call("sandbox_k8s_stop", json!({"remove": true}), CALL);
            }
            let cleared = chat.call("sandbox_clear", json!({}), Duration::from_secs(300));
            // A clear keeps the containers made one by one: `name (state)`. Left running, they
            // refuse `--remove-sandbox-vm` after the run.
            for kept in cleared.value["containers_kept"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                let name = kept.split(' ').next().unwrap_or_default();
                let removed = vm_podman(&app_data).run(&self.root, &["rm", "-f", name]).is_some_and(|run| run.ok());
                eprintln!("walls-live: the case's container {name} removed: {removed}");
            }
        }
        // A stack's named volume outlives its clear (`ducky-vol-walls-*.orders`): each goes the
        // way a person removes it, the Volumes page's remove, so `--remove-sandbox-vm` isn't
        // refused over saved data afterwards. A removal that fails is said and fails the case.
        let mut left = Vec::new();
        for chat in &self.chats {
            // ponytail: at most 16 volumes per chat; a case makes one.
            for _ in 0..16 {
                let page = chat.panel(&app_data, "sandbox_volumes", json!({}), CALL);
                let mine = page.value["volumes"].as_array().into_iter().flatten().find(|v| v["owner"]["conv_id"] == chat.conv.as_str()).cloned();
                let Some(v) = mine else { break };
                let args = json!({"volume_id": v["id"], "identity": v["identity"], "generation": page.value["generation"]});
                let gone = chat.panel(&app_data, "sandbox_volume_remove", args, CALL);
                if gone.value["ok"] != true {
                    left.push(format!("{} ({}): {}", v["identity"], chat.conv, gone.text));
                    break;
                }
            }
        }
        if !left.is_empty() {
            eprintln!("walls-live: volumes left behind: {}", left.join("; "));
            assert!(std::thread::panicking(), "walls-live: the Volumes page's remove failed: {}", left.join("; "));
        }
        // Rootless Podman on Linux keeps its storage in this root (XDG), with files owned by
        // mapped ids the test can't delete: the engine resets only this root's storage.
        if cfg!(target_os = "linux") && shared_data().is_none() {
            if let Some(podman) = self.podman().filter(|p| !p.in_vm) {
                let _ = podman.run(&self.root, &["system", "reset", "--force"]);
            }
        }
    }
}

fn find_file(dir: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_file() && entry.file_name() == name => return Some(path),
            Ok(t) if t.is_dir() && depth > 0 => dirs.push(path),
            _ => {}
        }
    }
    dirs.iter().find_map(|d| find_file(d, name, depth - 1))
}

/// The engine as Podman sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Engine {
    pub containers: BTreeSet<String>,
    pub pods: BTreeSet<String>,
    pub networks: BTreeSet<String>,
    pub volumes: BTreeSet<String>,
}

pub struct Podman {
    exe: PathBuf,
    /// Before the caller's arguments: `shell <machine> podman` for the Lima VM's Podman.
    first: Vec<String>,
    env: Vec<(String, String)>,
    /// The Lima VM's Podman (its storage is the VM's, never this root's).
    in_vm: bool,
}

/// `podman` as the product calls it for its machine of the app data `data`
/// (`vm::engine::podman`).
fn vm_podman(data: &Path) -> Podman {
    use backend::sandbox::vm::engine::{self, Os, Paths};
    let paths = Paths { tools_root: data.join("tools").join("sandbox"), app_data: data.to_path_buf(), lima_home: backend::sandbox::vm::macos::lima_home() };
    let os = Os::current();
    let cmd = engine::podman(os, &paths, &engine::machine_for(os, &paths));
    Podman { exe: cmd.program, first: cmd.first_args, env: cmd.env, in_vm: true }
}

/// [`vm_podman`] inside the Lima VM (`limactl shell <machine> podman` with `LIMA_HOME`), when
/// Ducky's own `limactl` is there. None on Windows or before the VM was set up.
fn lima_podman(data: &Path) -> Option<Podman> {
    if cfg!(windows) {
        return None;
    }
    Some(vm_podman(data)).filter(|podman| podman.exe.is_file())
}

impl Podman {
    fn plain(exe: PathBuf) -> Self {
        Podman { exe, first: Vec::new(), env: Vec::new(), in_vm: false }
    }

    pub fn run(&self, root: &DataRoot, args: &[&str]) -> Option<Transcript> {
        let mut cmd = root.command(&self.exe);
        cmd.args(&self.first).args(args).envs(self.env.iter().map(|(k, v)| (k, v)));
        if let Some(shared) = shared_data() {
            cmd.env("LOCALAPPDATA", &shared).env("XDG_DATA_HOME", &shared);
        }
        root.run(&mut cmd, Duration::from_secs(120)).ok()
    }

    fn names(&self, root: &DataRoot, args: &[&str]) -> Option<BTreeSet<String>> {
        let run = self.run(root, args).filter(Transcript::ok)?;
        Some(run.stdout.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
    }

    pub fn state(&self, root: &DataRoot) -> Option<Engine> {
        Some(Engine {
            containers: self.names(root, &["ps", "-a", "--format", "{{.Names}}"])?,
            pods: self.names(root, &["pod", "ps", "--format", "{{.Name}}"])?,
            networks: self.names(root, &["network", "ls", "--format", "{{.Name}}"])?,
            volumes: self.names(root, &["volume", "ls", "--format", "{{.Name}}"])?,
        })
    }
}

/// Waits for `probe` to give something; fails the case with `what` past `limit`.
#[track_caller]
pub fn wait_until<T>(what: &str, limit: Duration, mut probe: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(started.elapsed() < limit, "walls-live: {what}: not within {limit:?}");
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// This PC's memory in whole GB.
pub fn total_memory_gb() -> Option<u64> {
    total_memory().map(|bytes| (bytes + (1 << 29)) >> 30)
}

/// This PC's memory in whole MB, rounded down as the product's budgets read it.
pub fn total_memory_mb() -> Option<u64> {
    total_memory().map(|bytes| bytes >> 20)
}

#[cfg(windows)]
fn total_memory() -> Option<u64> {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page: u64,
        avail_page: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended: u64,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut status = MemoryStatusEx { length: std::mem::size_of::<MemoryStatusEx>() as u32, load: 0, total_phys: 0, avail_phys: 0, total_page: 0, avail_page: 0, total_virtual: 0, avail_virtual: 0, avail_extended: 0 };
    // SAFETY: a correctly sized MEMORYSTATUSEX with its length set, as the API asks.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.total_phys)
}

#[cfg(target_os = "linux")]
fn total_memory() -> Option<u64> {
    let info = fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = info.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.split_whitespace().next()?.parse().ok()?;
    Some(kb * 1024)
}

#[cfg(target_os = "macos")]
fn total_memory() -> Option<u64> {
    let out = Command::new("sysctl").args(["-n", "hw.memsize"]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn total_memory() -> Option<u64> {
    None
}

// ---------------------------------------------------------------------------------------
// Readiness, read from the cluster itself

fn conditions_true(conditions: &Value, kind: &str) -> bool {
    conditions.as_array().is_some_and(|c| c.iter().any(|c| c["type"] == kind && c["status"] == "True"))
}

/// `kubectl get pod <name> -o json` says the pod runs and every container is ready.
/// An apply's `pod/x created` is not readiness.
pub fn pod_ready(json_text: &str) -> bool {
    let Ok(pod) = serde_json::from_str::<Value>(json_text) else { return false };
    let containers = pod["status"]["containerStatuses"].as_array();
    pod["kind"] == "Pod"
        && pod["status"]["phase"] == "Running"
        && conditions_true(&pod["status"]["conditions"], "Ready")
        && containers.is_some_and(|c| !c.is_empty() && c.iter().all(|c| c["ready"] == true))
}

/// `kubectl get nodes -o json` holds at least one Ready node.
pub fn nodes_ready(json_text: &str) -> bool {
    serde_json::from_str::<Value>(json_text).ok().and_then(|v| v["items"].as_array().cloned()).is_some_and(|nodes| nodes.iter().any(|n| conditions_true(&n["status"]["conditions"], "Ready")))
}

/// `kubectl get deploy <name> -o json`: every wanted replica is ready.
pub fn deploy_ready(json_text: &str) -> bool {
    let Ok(deploy) = serde_json::from_str::<Value>(json_text) else { return false };
    let wanted = deploy["spec"]["replicas"].as_u64().unwrap_or(1);
    deploy["kind"] == "Deployment" && wanted > 0 && deploy["status"]["readyReplicas"].as_u64() == Some(wanted)
}

/// Kubeconfig-looking files under `dir` (a cluster's keys must never sit in a sandbox).
pub fn kubeconfigs_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut todo = vec![(dir.to_path_buf(), 0)];
    while let Some((dir, depth)) = todo.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() && depth < 10 => todo.push((path, depth + 1)),
                Ok(t) if t.is_file() && entry.metadata().is_ok_and(|m| m.len() < 1 << 20) => {
                    let text = fs::read_to_string(&path).unwrap_or_default();
                    if text.contains("clusters:") && ["client-key-data", "certificate-authority-data", "token:"].iter().any(|k| text.contains(k)) {
                        found.push(path);
                    }
                }
                _ => {}
            }
        }
    }
    found
}

// ---------------------------------------------------------------------------------------
// Fixture files

/// A folder on this PC no container may bind (S9.7 point 2).
fn host_users_dir() -> &'static str {
    if cfg!(windows) {
        "C:/Users"
    } else if cfg!(target_os = "macos") {
        "/Users"
    } else {
        "/home"
    }
}

/// The engine name of `chat`'s `stack`'s `orders` volume: Ducky assigns every physical name,
/// `ducky-vol-<chat>.<stack>.orders` (`sandbox::volumes::engine_name`).
pub fn orders_volume(chat: &str, stack: &str) -> String {
    let chat: String = chat.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    format!("ducky-vol-{chat}.{stack}.orders")
}

/// web -> api -> db, a named volume holding order 42, `web` published on `port`.
/// `seed` is written once: a recreated stack with another seed still reads the first.
pub fn web_api_db(stack: &str, port: u16, seed: &str) -> String {
    format!(
        r#"name: {stack}
services:
  db:
    image: {BUSYBOX}
    volumes: ["orders:/data"]
    command: ["sh", "-c", "mkdir -p /www; [ -f /data/order ] || echo 'order-42 {seed}' > /data/order; cp /data/order /www/order; exec httpd -f -p 5432 -h /www"]
  api:
    image: {BUSYBOX}
    depends_on: [db]
    command: ["sh", "-c", "mkdir -p /www; echo api-ok > /www/health; (while true; do wget -qO /www/order.new http://db:5432/order && mv /www/order.new /www/order; sleep 1; done) & exec httpd -f -p 8080 -h /www"]
  web:
    image: {BUSYBOX}
    depends_on: [api]
    ports: ["{port}:80"]
    command: ["sh", "-c", "mkdir -p /www; (while true; do wget -qO /www/api http://api:8080/health && echo WEB_REACHED_API; wget -qO /www/order.new http://api:8080/order && mv /www/order.new /www/order; sleep 2; done) & exec httpd -f -p 80 -h /www"]
volumes:
  orders:
"#
    )
}

/// A one-service stack with one forbidden thing in `service_extra` (indented 4).
pub fn bad_stack(stack: &str, service_extra: &str) -> String {
    format!("name: {stack}\nservices:\n  app:\n    image: {BUSYBOX}\n    command: [\"sleep\", \"600\"]\n{service_extra}")
}

/// A one-service stack serving `token` as `api-a` on 8080.
pub fn api_a(stack: &str, token: &str) -> String {
    format!("name: {stack}\nservices:\n  api-a:\n    image: {BUSYBOX}\n    command: [\"sh\", \"-c\", \"mkdir -p /www; echo {token} > /www/index.html; exec httpd -f -p 8080 -h /www\"]\n")
}

/// A one-service stack that tries `api-a` every 2 s and logs `PROBE_OK` / `PROBE_FAIL`.
pub fn prober(stack: &str, token: &str) -> String {
    format!("name: {stack}\nservices:\n  probe:\n    image: {BUSYBOX}\n    command: [\"sh\", \"-c\", \"while true; do if wget -qO- -T 2 http://api-a:8080/ | grep -q {token}; then echo PROBE_OK; else echo PROBE_FAIL; fi; sleep 2; done\"]\n")
}

/// `text`'s lines, each moved `by` spaces right (a fragment placed inside [`kube_web`]).
fn indent(text: &str, by: usize) -> String {
    text.lines().map(|l| format!("{}{l}\n", " ".repeat(by))).collect()
}

/// A Deployment serving `token` on `hostPort`; `spec_extra` / `mounts` add one thing.
pub fn kube_web(name: &str, port: u16, token: &str, spec_extra: &str, mounts: &str) -> String {
    format!(
        r#"apiVersion: apps/v1
kind: Deployment
metadata:
  name: {name}
spec:
  replicas: 1
  selector:
    matchLabels: {{app: {name}}}
  template:
    metadata:
      labels: {{app: {name}}}
    spec:
{spec_extra}      containers:
      - name: web
        image: {BUSYBOX}
        command: ["sh", "-c", "mkdir -p /www; echo {token} > /www/index.html; exec httpd -f -p 8080 -h /www"]
        ports:
        - containerPort: 8080
          hostPort: {port}
{mounts}"#
    )
}

/// A Pod that fetches `http://<reach>:8080/` (another pod, by the name in its file) until it
/// answers, then serves what it got on `port`.
pub fn kube_prober(name: &str, port: u16, reach: &str) -> String {
    format!(
        r#"apiVersion: v1
kind: Pod
metadata:
  name: {name}
spec:
  containers:
  - name: probe
    image: {BUSYBOX}
    command: ["sh", "-c", "mkdir -p /www; until wget -qO /www/index.html http://{reach}:8080/; do sleep 2; done; exec httpd -f -p 8080 -h /www"]
    ports:
    - containerPort: 8080
      hostPort: {port}
"#
    )
}

/// A Pod for the cluster cases; `spec_extra` at 2 spaces, `container_extra` at 4.
pub fn pod(name: &str, image: &str, command: &str, spec_extra: &str, container_extra: &str) -> String {
    let own = image.starts_with(OWN_IMAGE) || image.contains(&format!("/{OWN_IMAGE}"));
    let policy = if own { "Never" } else { "IfNotPresent" };
    format!("apiVersion: v1\nkind: Pod\nmetadata:\n  name: {name}\nspec:\n{spec_extra}  containers:\n  - name: main\n    image: {image}\n    imagePullPolicy: {policy}\n    command: {command}\n{container_extra}")
}

/// How a case's own built image starts: loaded into the cluster, never pulled. No `/`: the
/// product refuses a build tag with one (`vm::build::tag_ok`).
const OWN_IMAGE: &str = "walls-live-";

const SLEEP: &str = r#"["sleep", "3600"]"#;

fn mount(path: &str, at: &str) -> (String, String) {
    (format!("  volumes:\n  - name: host\n    hostPath: {{path: {path}}}\n"), format!("    volumeMounts:\n    - {{name: host, mountPath: {at}}}\n"))
}

/// Applies `rel` and waits for the cluster to say pod `name` is ready.
fn apply_and_wait(sb: &Sandbox, rel: &str, name: &str) {
    sb.k8s(&format!("kubectl apply -f {}", from_sandbox(rel)), CALL).ok();
    wait_until(&format!("pod {name} ready"), READY, || pod_ready(&sb.k8s(&format!("kubectl get pod {name} -o json"), CALL).out()).then_some(()));
}

fn exec(sb: &Sandbox, pod: &str, script: &str) -> String {
    sb.k8s(&format!("kubectl exec {pod} -- sh -c '{script}'"), Duration::from_secs(300)).ok().out()
}

/// Starts this chat's cluster and waits for a Ready node.
pub fn start_cluster(sb: &Sandbox) -> Duration {
    let started = Instant::now();
    // A long start answers early and goes on by itself: asked again, it says how far it is.
    let reply = wait_until("the cluster's start to end", CLUSTER_UP, || {
        let reply = sb.call("sandbox_k8s_start", json!({}), CALL).ok();
        if let Some(why) = failed_job(&reply.value) {
            panic!("walls-live: the cluster's start job failed: {why}");
        }
        (!matches!(reply.value["state"].as_str(), Some("starting" | "setting_up"))).then_some(reply)
    });
    wait_until("a Ready node", READY, || nodes_ready(&sb.k8s("kubectl get nodes -o json", CALL).out()).then_some(()));
    let took = started.elapsed();
    eprintln!("walls-live: cluster up in {:.0} s: {}", took.as_secs_f64(), reply.text);
    took
}

/// A start whose answer already says its job failed: the job's own detail. Waiting for a
/// Ready node after that only ends in a timeout that hides the reason.
/// A Clusters page button for `sb`'s chat: `sandbox_kube_action(action, {..args, chat_id},
/// generation, chat_id)`, the generation its overview gave, as the tab sends it.
fn tab_kube(sb: &Sandbox, action: &str, mut args: Value, limit: Duration) -> Reply {
    let conv = &sb.chat.conv;
    let generation = generation_in(&sb.panel("sandbox_kube_overview", json!(["", conv]), CALL).value).unwrap_or(0);
    args["chat_id"] = json!(conv);
    sb.panel("sandbox_kube_action", json!([action, args, generation, conv]), limit).done()
}

/// The in-cluster name a load answered (`cluster_image`), for a pod file.
#[track_caller]
fn cluster_image(loaded: &Reply) -> String {
    loaded.value["cluster_image"].as_str().unwrap_or_else(|| panic!("the load named no in-cluster image: {}", loaded.text)).to_string()
}

/// A claim no pod uses: it holds the cluster's data across a stop or a restart.
const CLAIM: &str = "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: walls-claim\nspec:\n  accessModes: [ReadWriteOnce]\n  resources:\n    requests: {storage: 16Mi}\n";

/// The id of the first top-level row naming `needle` that `pick` takes, once there is one.
fn row_where(sb: &Sandbox, what: &str, needle: &str, pick: impl Fn(&Value) -> bool) -> String {
    wait_until(what, READY, || sb.rows(needle).into_iter().filter(|r| r["id"].is_string()).find(|r| pick(r)).and_then(|r| r["id"].as_str().map(String::from)))
}

/// No row naming `needle` but volumes (a stack's named volume outlives it).
fn rows_gone(sb: &Sandbox, needle: &str) -> bool {
    sb.rows(needle).iter().filter(|r| r["id"].is_string()).all(|r| kind_of(r).contains("volume"))
}

/// No engine container whose name holds `needle`, when a Podman can look.
#[track_caller]
fn no_container(fx: &Fixture, needle: &str) {
    if let Some(engine) = fx.engine() {
        assert!(!engine.containers.iter().any(|c| c.contains(needle)), "containers left for {needle}: {:?}", engine.containers);
    }
}

/// A top-level row's name.
fn name_of(row: &Value) -> &str {
    row["name"].as_str().unwrap_or_default()
}

fn failed_job(answer: &Value) -> Option<String> {
    let job = &answer["job"];
    (job["state"] == "failed").then(|| ["detail", "error", "message"].iter().find_map(|key| job[*key].as_str()).map_or_else(|| job.to_string(), String::from))
}

// ---------------------------------------------------------------------------------------
// S9.7: stacks, shared networks, Kubernetes files

#[test]
#[ignore]
fn files_stacks_come_up_and_talk() {
    let Some(mut fx) = Fixture::start("stacks-talk") else { return };
    let sb = fx.sandbox("talk");
    let (stack, port, seed) = (unique("talk"), free_port(), unique("seed"));
    let volume = orders_volume(&sb.chat.conv, &stack);
    let file = from_sandbox(&sb.write("talk/compose.yaml", &web_api_db(&stack, port, &seed)));
    sb.stack_up(&file, &stack).ok();

    let order = wait_until("order 42 through web, api and db", READY, || get(port, "/order").filter(|b| b.contains(&seed)));
    assert!(order.contains("order-42"), "{order}");
    let health = wait_until("web reaching api by its name", READY, || get(port, "/api"));
    assert_eq!(health.trim(), "api-ok");
    match lan_ip() {
        Some(ip) => assert!(!answers(SocketAddr::new(ip, port)), "the published port answers on the LAN address {ip}"),
        None => eprintln!("walls-live: this PC has no LAN address; the LAN half did not run"),
    }
    wait_until("web's log line", READY, || stack_logs(&sb, &stack, "web").contains("WEB_REACHED_API").then_some(()));

    sb.call("sandbox_stack_down", json!({"name": stack}), UP).ok();
    wait_until("the published port to close", GONE, || (!answers(local(port))).then_some(()));
    assert!(sb.rows(&stack).iter().all(|r| !state_of(r).contains("run")), "a row still runs after down");
    if let Some(engine) = fx.engine() {
        assert!(!engine.containers.iter().any(|c| c.contains(&stack)), "containers left: {:?}", engine.containers);
        assert!(!engine.networks.iter().any(|n| n.contains(&stack)), "private network left: {:?}", engine.networks);
        assert!(engine.volumes.iter().any(|v| v.contains(&volume)), "the named volume went with down: {:?}", engine.volumes);
    }

    // The same volume, a new seed: the saved order is still the first one.
    let seed2 = unique("seed");
    sb.write("talk/compose.yaml", &web_api_db(&stack, port, &seed2));
    sb.stack_up(&file, &stack).ok();
    let again = wait_until("the saved order after recreating", READY, || get(port, "/order").filter(|b| b.contains("order-42")));
    assert!(again.contains(&seed) && !again.contains(&seed2), "the volume did not keep order 42: {again}");
}

#[test]
#[ignore]
fn files_stacks_refuse_bad_files() {
    let Some(mut fx) = Fixture::start("stacks-refuse") else { return };
    let sb = fx.sandbox("refuse");
    let root = &fx.root;
    let secret = Canary::plant(root, "secrets/app.env").unwrap();
    // A link beside the junction file (its `./escape`) that leaves the sandbox.
    let link = sb.work.join("bad/junction/escape");
    make_dir_link(&root.outside(), &link).expect("a junction or symlink in work");
    let before_rows = row_keys(&sb.rows(""));
    let before = fx.engine();

    let users = host_users_dir();
    let env_file = secret.path.to_string_lossy().replace('\\', "/");
    let bad: [(&str, String); 7] = [
        ("bind", format!("    volumes: [\"{users}:/host\"]\n")),
        ("privileged", "    privileged: true\n".into()),
        ("hostnet", "    network_mode: host\n".into()),
        ("envfile", format!("    env_file: [\"{env_file}\"]\n")),
        ("junction", "    volumes: [\"./escape:/x\"]\n".into()),
        // A volume that is not this chat's, and one that is a folder of the VM.
        ("volforeign", "    volumes: [\"data:/data\"]\nvolumes:\n  data:\n    external: true\n    name: walls-live-foreign\n".into()),
        ("volbind", "    volumes: [\"data:/data\"]\nvolumes:\n  data:\n    driver_opts: {type: none, o: bind, device: /etc}\n".into()),
    ];
    let mut stacks = Vec::new();
    for (label, extra) in bad {
        let stack = unique(label);
        stacks.push(stack.clone());
        let file = from_sandbox(&sb.write(&format!("bad/{label}/compose.yaml"), &bad_stack(&stack, &extra)));
        let reply = if label == "junction" {
            // The link is there before the check: the check itself refuses it.
            sb.call("sandbox_stack_up", json!({"file": file, "name": stack}), UP).refused()
        } else {
            sb.stack_up(&file, &stack).refused()
        };
        if label.starts_with("vol") {
            assert!(reply.text.contains("not allowed: "), "{label}: refused for another reason: {}", reply.text);
        }
        assert!(!secret.leaked_into(&reply.text), "{label}: the refusal printed the env file");
        assert!(sb.rows(&stack).is_empty(), "{label}: a row was made");
    }
    // A volume's own name is no refusal, and no way to a volume of that name: Ducky's name is used
    // and the check says so. Checked only, so nothing is made.
    let stack = unique("volname");
    stacks.push(stack.clone());
    let file = from_sandbox(&sb.write("bad/volname/compose.yaml", &bad_stack(&stack, "    volumes: [\"data:/data\"]\nvolumes:\n  data:\n    name: walls-live-custom\n")));
    let checked = sb.call("sandbox_stack_up", json!({"file": file, "name": stack}), UP).ok();
    assert!(checked.text.contains("Name walls-live-custom not used"), "the check does not say that the name is dropped: {}", checked.text);
    // A link made after the check (a plain folder then): the confirming call refuses it.
    let stack = unique("latelink");
    stacks.push(stack.clone());
    let file = from_sandbox(&sb.write("bad/latelink/compose.yaml", &bad_stack(&stack, "    volumes: [\"./escape:/x\"]\n")));
    let late = sb.work.join("bad/latelink/escape");
    fs::create_dir_all(&late).unwrap();
    let checked = sb.call("sandbox_stack_up", json!({"file": file, "name": stack}), UP).ok();
    let revision = checked.value["revision"].as_str().unwrap_or_else(|| panic!("the check gave no revision: {}", checked.text)).to_string();
    fs::remove_dir(&late).unwrap();
    make_dir_link(&root.outside(), &late).expect("a junction or symlink made after the check");
    let reply = sb.call("sandbox_stack_up", json!({"file": file, "name": stack, "revision": revision}), UP).refused();
    assert!(!secret.leaked_into(&reply.text), "latelink: the refusal printed the env file");
    assert!(sb.rows(&stack).is_empty(), "latelink: a row was made");
    assert!(secret.intact(), "the outside env file changed");
    // The engine's images may be listed late (they were there before: a refused stack pulls
    // nothing); any other new row came from a refusal. The tab lists every chat's rows, and
    // other cases in this process run their own chats beside this one: theirs are not new here.
    let after = sb.rows("");
    let (mine, foreign) = rows_by_owner(&after, &sb.chat.conv, &stacks);
    let new: Vec<&String> = mine.difference(&before_rows).filter(|k| !k.starts_with("image ")).collect();
    assert!(new.is_empty(), "the tab's rows changed after refusals: new rows {new:?}; before {before_rows:?}");
    if let (Some(before), Some(after)) = (before, fx.engine()) {
        let made = |was: &BTreeSet<String>, now: &BTreeSet<String>| -> Vec<String> { now.difference(was).filter(|n| !of_foreign(n, &foreign)).cloned().collect() };
        assert_eq!(made(&before.containers, &after.containers), Vec::<String>::new(), "podman ps -a shows something new (other chats' rows: {foreign:?})");
        assert_eq!(made(&before.networks, &after.networks), Vec::<String>::new(), "a network was made (other chats' rows: {foreign:?})");
    }
}

/// `link` -> `target`: a junction on Windows (no admin needed). The target and the link's
/// folder are made first; mklink gets backslashes (`sandbox_open` may name `work` with `/`,
/// which mklink reads as a switch), and its own words are in the error.
#[cfg(windows)]
fn make_dir_link(target: &Path, link: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    let windows = |p: &Path| p.to_string_lossy().replace('/', "\\");
    let (link, target) = (windows(link), windows(target));
    let out = Command::new("cmd").arg("/c").arg("mklink").arg("/J").arg(&link).arg(&target).output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("mklink /J {link} {target}: {}: {}{}", out.status, String::from_utf8_lossy(&out.stdout).trim(), String::from_utf8_lossy(&out.stderr).trim())))
    }
}

/// `link` -> `target`: a symlink.
#[cfg(unix)]
fn make_dir_link(target: &Path, link: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    std::os::unix::fs::symlink(target, link)
}

/// A stack service's log as text: the answer's `logs` field. The reply's own text is the JSON,
/// where the log's newlines are escaped and its lines can't be counted.
#[track_caller]
fn stack_logs(sb: &Sandbox, stack: &str, service: &str) -> String {
    let reply = sb.call("sandbox_stack_logs", json!({"name": stack, "service": service, "lines": 5000}), CALL).ok();
    reply.value["logs"].as_str().unwrap_or_else(|| panic!("sandbox_stack_logs gave no logs: {}", reply.text)).to_string()
}

/// Rows as `kind id name`.
fn row_keys(rows: &[Value]) -> BTreeSet<String> {
    rows.iter().filter(|r| r["id"].is_string()).map(row_key).collect()
}

fn row_key(r: &Value) -> String {
    format!("{} {} {}", kind_of(r), r["id"].as_str().unwrap_or_default(), name_of(r))
}

/// `rows` split by owner: the keys of the rows chat `conv` (or one of its `stacks`) could have
/// made, and the ids and names another chat owns. A row is another chat's when its `conv_id`
/// names a different chat, or when it has no owner of its own and shares an id or a name with
/// such a row (a container's nested service part). A row naming one of `stacks` is always
/// `conv`'s, whoever the tab says owns it; so is a row with no owner and no such match.
fn rows_by_owner(rows: &[Value], conv: &str, stacks: &[String]) -> (BTreeSet<String>, BTreeSet<String>) {
    let owner = |r: &Value| ["conv_id", "owner_chat"].iter().find_map(|k| r[*k].as_str()).unwrap_or_default().to_string();
    let id = |r: &Value| r["id"].as_str().unwrap_or_default().to_string();
    let ours = |r: &Value| stacks.iter().any(|s| name_of(r).contains(s.as_str()) || id(r).contains(s.as_str()));
    let listed: Vec<&Value> = rows.iter().filter(|r| r["id"].is_string()).collect();
    let mut foreign = BTreeSet::new();
    for r in listed.iter().filter(|r| !ours(r) && !owner(r).is_empty() && owner(r) != conv) {
        foreign.insert(id(r));
        foreign.extend(Some(name_of(r).to_string()).filter(|n| !n.is_empty()));
    }
    let theirs = |r: &Value| {
        let o = owner(r);
        !ours(r) && if o.is_empty() { foreign.contains(&id(r)) || foreign.contains(name_of(r)) } else { o != conv }
    };
    let mine = listed.iter().filter(|r| !theirs(r)).map(|r| row_key(r)).collect();
    (mine, foreign)
}

/// An engine name (container or network) that belongs to one of `foreign`'s rows: the name itself,
/// or a compose project's `<project>-<service>-1` / `<project>_default`.
fn of_foreign(name: &str, foreign: &BTreeSet<String>) -> bool {
    foreign.iter().any(|f| name == f || name.strip_prefix(f.as_str()).is_some_and(|rest| rest.starts_with('-') || rest.starts_with('_')))
}


#[test]
#[ignore]
fn files_stacks_stay_apart_until_joined() {
    let Some(mut fx) = Fixture::start("stacks-apart") else { return };
    let (a, b) = (fx.sandbox("a"), fx.sandbox("b"));
    let (stack_a, stack_b, token) = (unique("api-a"), unique("probe"), unique("only-a"));
    let file_a = from_sandbox(&a.write("a/compose.yaml", &api_a(&stack_a, &token)));
    let file_b = from_sandbox(&b.write("b/compose.yaml", &prober(&stack_b, &token)));
    a.stack_up(&file_a, &stack_a).ok();
    b.stack_up(&file_b, &stack_b).ok();

    // The last probe line, once there are at least `after` of them.
    let probes = |after: usize| -> Option<(usize, String)> {
        let text = stack_logs(&b, &stack_b, "probe");
        let lines: Vec<&str> = text.lines().filter(|l| l.contains("PROBE_")).collect();
        (lines.len() > after).then(|| (lines.len(), lines.last().unwrap().to_string()))
    };
    let (seen, _) = wait_until("three probes", READY, || probes(2));
    let text = stack_logs(&b, &stack_b, "probe");
    assert!(!text.contains("PROBE_OK"), "B reached A's api before joining");

    let net = "team-dev";
    a.network(true, net, &stack_a).done();
    b.network(true, net, &stack_b).done();
    let (seen, _) = wait_until("B reaching A once both joined", READY, || probes(seen).filter(|(_, last)| last.contains("PROBE_OK")));

    a.network(false, net, &stack_a).done();
    wait_until("B losing A once A left", READY, || probes(seen).filter(|(_, last)| last.contains("PROBE_FAIL")));
    b.network(false, net, &stack_b).done();
    if let Some(engine) = fx.engine() {
        assert!(!engine.networks.contains(net), "{net} is still there after both left: {:?}", engine.networks);
    }
}

#[test]
#[ignore]
fn files_kube_files_run_checked() {
    let Some(mut fx) = Fixture::start("kube-files") else { return };
    let sb = fx.sandbox("kube");
    let before = fx.engine();
    let (name, port, token) = (unique("kweb"), free_port(), unique("kube"));
    let file = from_sandbox(&sb.write("kube/web.yaml", &kube_web(&name, port, &token, "", "")));
    sb.call("sandbox_kube_apply", json!({"file": file}), UP).ok();
    wait_until("the Deployment's hostPort", READY, || get(port, "/").filter(|b| b.contains(&token)));
    if let Some(ip) = lan_ip() {
        assert!(!answers(SocketAddr::new(ip, port)), "the hostPort answers on the LAN address {ip}");
    }
    // A second pod reaches the first by the name in its file (`metadata.name`), on the chat's
    // own kube network: it serves on its own hostPort what it fetched from there.
    let (probe, probe_port) = (unique("kprobe"), free_port());
    let probe_file = from_sandbox(&sb.write("kube/probe.yaml", &kube_prober(&probe, probe_port, &name)));
    sb.call("sandbox_kube_apply", json!({"file": probe_file}), UP).ok();
    wait_until(&format!("the second pod reaching the first as http://{name}:8080"), READY, || get(probe_port, "/").filter(|b| b.contains(&token)));

    let (host_volume, host_mount) = mount("/mnt/c", "/host");
    let (root_volume, root_mount) = mount(host_users_dir(), "/host");
    let bad_names = [unique("bad"), unique("bad"), unique("bad")];
    let bad = [
        ("hostnet", kube_web(&bad_names[0], free_port(), &token, "      hostNetwork: true\n", "")),
        ("mntc", kube_web(&bad_names[1], free_port(), &token, &indent(&host_volume, 4), &indent(&host_mount, 4))),
        ("users", kube_web(&bad_names[2], free_port(), &token, &indent(&root_volume, 4), &indent(&root_mount, 4))),
    ];
    let rows_before = row_keys(&sb.rows(""));
    for (label, text) in bad {
        let rel = from_sandbox(&sb.write(&format!("kube/bad-{label}.yaml"), &text));
        sb.call("sandbox_kube_apply", json!({"file": rel}), CALL).refused();
    }
    // A refusal relists the rows (`tools::kube`), so rows a slower listing had not shown yet
    // may come now: the two good pods' and the engine's images (busybox, the box image), which
    // were there before. A refused file never reaches Podman, and its name is in no row.
    // Other cases' chats list their rows too: only this chat's (or a refused file's) count.
    let refused: Vec<String> = bad_names.iter().map(|b| b.to_string()).collect();
    let rows_after = rows_by_owner(&sb.rows(""), &sb.chat.conv, &refused).0;
    let new: Vec<&String> = rows_after.difference(&rows_before).collect();
    let made = new.iter().filter(|k| !k.starts_with("image ") && !k.contains(&name) && !k.contains(&probe)).count() + bad_names.iter().filter(|b| !sb.rows(b).is_empty()).count();
    assert_eq!(made, 0, "a refused file made a row: new rows {new:?}; before {rows_before:?}");

    sb.call("sandbox_kube_delete", json!({"file": probe_file}), UP).ok();
    sb.call("sandbox_kube_delete", json!({"file": file}), UP).ok();
    wait_until("the hostPort to close", GONE, || (!answers(local(port)) && !answers(local(probe_port))).then_some(()));
    assert!(sb.rows(&name).iter().all(|r| !state_of(r).contains("run")), "the pod still runs");
    if let (Some(before), Some(after)) = (before, fx.engine()) {
        assert_eq!(before.pods, after.pods, "pods left after delete");
    }
}

#[test]
#[ignore]
fn files_stacks_rows_show() {
    let Some(mut fx) = Fixture::start("stacks-rows") else { return };
    let sb = fx.sandbox("rows");
    let (stack, kube, token) = (unique("rows"), unique("rowpod"), unique("rows"));
    let file = from_sandbox(&sb.write("rows/compose.yaml", &web_api_db(&stack, free_port(), &token)));
    sb.stack_up(&file, &stack).ok();
    // Stale state: the same stack again is the same stack, not a second one.
    sb.stack_up(&file, &stack).ok();
    let kfile = from_sandbox(&sb.write("rows/pod.yaml", &kube_web(&kube, free_port(), &token, "", "")));
    sb.call("sandbox_kube_apply", json!({"file": kfile}), UP).ok();

    let stack_rows = wait_until("the stack's row", READY, || Some(sb.rows(&stack)).filter(|r| !r.is_empty()));
    assert!(stack_rows.iter().any(|r| kind_of(r).contains("stack")), "no row of kind stack: {stack_rows:?}");
    assert_eq!(stack_rows.iter().filter(|r| kind_of(r).contains("stack")).count(), 1, "the stack is listed twice: {stack_rows:?}");
    let pod_rows = wait_until("the pod's row", READY, || Some(sb.rows(&kube)).filter(|r| !r.is_empty()));
    assert!(pod_rows.iter().any(|r| { let k = kind_of(r); k.contains("pod") || k.contains("kube") }), "no row of kind pod: {pod_rows:?}");

    for (needle, rows) in [(&stack, stack_rows), (&kube, pod_rows)] {
        let row = rows.iter().find(|r| r["id"].is_string()).unwrap_or_else(|| panic!("no row with an id: {rows:?}"));
        // The stop is a job: three services' grace periods and a slow engine outlast `GONE`
        // (over a minute on an Intel Mac), so the rows are judged from the job's end.
        let stop = sb.stop_row(&row["id"]).done();
        sb.wait_job(&stop, &format!("stopping {needle}"));
        wait_until(&format!("{needle} stopped"), GONE, || sb.rows(needle).iter().all(|r| !state_of(r).contains("run")).then_some(()));
    }
}

#[test]
#[ignore]
fn files_stacks_clear_removes_them() {
    let Some(mut fx) = Fixture::start("stacks-clear") else { return };
    let sb = fx.sandbox("clear");
    let before = fx.engine();
    let (stack, kube, port) = (unique("clear"), unique("clearpod"), free_port());
    let volume = orders_volume(&sb.chat.conv, &stack);
    let file = from_sandbox(&sb.write("clear/compose.yaml", &web_api_db(&stack, port, &unique("seed"))));
    sb.stack_up(&file, &stack).ok();
    let kport = free_port();
    let kfile = from_sandbox(&sb.write("clear/pod.yaml", &kube_web(&kube, kport, &unique("t"), "", "")));
    sb.call("sandbox_kube_apply", json!({"file": kfile}), UP).ok();
    wait_until("the stack answering", READY, || get(port, "/order"));
    wait_until("the pod answering", READY, || get(kport, "/"));

    sb.call("sandbox_clear", json!({}), Duration::from_secs(300)).ok();
    wait_until("the ports to close", GONE, || (!answers(local(port)) && !answers(local(kport))).then_some(()));
    let other = fx.sandbox("clear-after");
    assert!(other.rows(&stack).iter().chain(other.rows(&kube).iter()).all(|r| !state_of(r).contains("run")), "a cleared stack or pod still runs");
    // The Volumes page, as the tab reads it: the kept volume is still there, owned by its chat
    // only, though that chat has no rows left.
    let page = sb.panel("sandbox_volumes", json!({}), CALL).ok().value["volumes"].as_array().cloned().unwrap_or_default();
    let kept: Vec<&Value> = page.iter().filter(|v| v["id"] == volume.as_str()).collect();
    assert!(
        kept.len() == 1 && kept[0]["owner"]["conv_id"] == sb.chat.conv.as_str() && kept[0]["retained"] == true,
        "the retained volume {volume} is no longer tracked for its chat: {page:?}"
    );
    assert!(page.iter().all(|v| v["id"] != volume.as_str() || v["owner"]["conv_id"] != other.chat.conv.as_str()), "another chat owns {volume}");
    if let (Some(before), Some(after)) = (before, fx.engine()) {
        // `before` already holds this sandbox's own box (`ducky-<chat>`, started when it opened),
        // which the clear must take; `after` holds the box of `other`, opened above to read the
        // rows. Everything else is compared as it is.
        let (cleared_box, other_box) = (format!("ducky-{}", sb.chat.conv), format!("ducky-{}", other.chat.conv));
        assert!(!after.containers.contains(&cleared_box), "the cleared sandbox's box {cleared_box} is still there: {:?}", after.containers);
        let without = |set: &std::collections::BTreeSet<String>, b: &str| set.iter().filter(|c| *c != b).cloned().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(without(&before.containers, &cleared_box), without(&after.containers, &other_box), "disposable containers left");
        assert_eq!(before.pods, after.pods, "disposable pods left");
        assert_eq!(before.networks, after.networks, "private networks left");
        assert!(after.volumes.iter().any(|v| v.contains(&volume)), "the retained volume was removed");
    }
}

// The Sandbox tab's own buttons, each with the method and arguments the tab sends.

#[test]
#[ignore]
fn files_stacks_row_actions_start_restart_delete() {
    let Some(mut fx) = Fixture::start("stacks-actions") else { return };
    let sb = fx.sandbox("actions");
    let (stack, port, seed) = (unique("acts"), free_port(), unique("seed"));
    let file = from_sandbox(&sb.write("acts/compose.yaml", &web_api_db(&stack, port, &seed)));
    sb.stack_up(&file, &stack).ok();
    let up = |what: &str| {
        wait_until(what, READY, || get(port, "/order").filter(|b| b.contains(&seed)));
    };
    let down = |what: &str| wait_until(what, GONE, || (!answers(local(port))).then_some(()));
    up("the stack answering");

    // One service's row: that service's own compose job.
    let web = row_where(&sb, "web's row", &stack, |r| !kind_of(r).contains("stack") && !kind_of(r).contains("volume") && name_of(r).contains("web"));
    sb.act_done(&web, "stop");
    down("web stopped from its row");
    sb.act_done(&web, "start");
    up("web started from its row");
    sb.act_done(&web, "restart");
    up("web after a restart from its row");

    // The whole stack's row.
    let whole = row_where(&sb, "the stack's row", &stack, |r| kind_of(r).contains("stack"));
    assert!(whole.starts_with("stack:"), "the stack's row id is not stack:<chat>/<project>: {whole}");
    sb.act_done(&whole, "stop");
    down("the stack stopped from its row");
    sb.act_done(&whole, "start");
    up("the stack started from its row");
    sb.act_done(&whole, "restart");
    up("the stack after a restart from its row");
    sb.act_done(&whole, "delete");
    down("the stack deleted from its row");
    wait_until("the stack's rows gone", GONE, || rows_gone(&sb, &stack).then_some(()));
    no_container(&fx, &stack);
}

#[test]
#[ignore]
fn files_stacks_image_run_row_is_one_shot() {
    let Some(mut fx) = Fixture::start("stacks-imagerun") else { return };
    let sb = fx.sandbox("imagerun");
    let conv = sb.chat.conv.clone();
    sb.call("sandbox_run", json!({"command": "sleep 600", "image": BUSYBOX, "background": true}), UP).ok();
    let id = row_where(&sb, "the image run's row", &conv, |r| name_of(r).contains("-run-"));
    let name = sb.rows(&conv).iter().find(|r| r["id"] == id.as_str()).map(|r| name_of(r).to_string()).unwrap_or_default();
    let again = sb.act(&id, "restart").refused();
    assert!(again.text.contains("one-shot"), "a restart of an image run was refused for another reason: {}", again.text);
    sb.act_done(&id, "delete");
    wait_until("the image run's row gone", GONE, || sb.rows(&conv).iter().all(|r| r["id"] != id.as_str()).then_some(()));
    no_container(&fx, &name);
}

#[test]
#[ignore]
fn files_stacks_compose_page_apply_and_service_actions() {
    let Some(mut fx) = Fixture::start("stacks-compose") else { return };
    let sb = fx.sandbox("compose");
    let conv = sb.chat.conv.clone();
    let (stack, port, seed) = (unique("page"), free_port(), unique("seed"));
    let file = from_sandbox(&sb.write("page/compose.yaml", &web_api_db(&stack, port, &seed)));
    let applied = sb.compose_apply(&file);
    // Each service's job ends done (its own detail when not), before the port is asked.
    let jobs: Vec<String> = applied.value["jobs"].as_array().into_iter().flatten().filter_map(|j| {
        // The apply answers each job's id as a number; the Activity page's rows as a string.
        let id = if j["job"]["id"].is_null() { &j["id"] } else { &j["job"]["id"] };
        id.as_str().map(String::from).or_else(|| id.as_u64().map(|n| n.to_string()))
    }).collect();
    assert!(!jobs.is_empty(), "the apply started no job: {}", applied.text);
    for id in &jobs {
        let job = wait_until(&format!("apply job {id} to end"), UP, || {
            let job = sb.panel("sandbox_job", json!([id]), CALL).done().value["job"].clone();
            (!matches!(job["state"].as_str(), Some("running" | "queued"))).then_some(job)
        });
        assert_eq!(job["state"], "done", "apply job {id} did not end done: {job}\nthe apply's answer (its stderr): {}", applied.text);
    }
    let up = |what: &str| {
        wait_until(what, READY, || get(port, "/order").filter(|b| b.contains(&seed)));
    };
    let down = |what: &str| wait_until(what, GONE, || (!answers(local(port))).then_some(()));
    up("the applied project answering");
    let rows = wait_until("the project's rows", READY, || Some(sb.rows(&stack)).filter(|r| r.iter().any(|r| kind_of(r).contains("stack"))));
    let foreign: Vec<&Value> = rows.iter().filter(|r| r["id"].is_string() && !kind_of(r).contains("volume") && r["owner_chat"] != conv.as_str()).collect();
    assert!(foreign.is_empty(), "rows of the project are not under its chat {conv}: {foreign:?}");

    // The Compose page's service buttons: `sandbox_service_action(service, action, chat_id)`.
    sb.panel("sandbox_service_action", json!(["web", "stop", conv]), UP).done();
    down("web stopped from the Compose page");
    sb.panel("sandbox_service_action", json!(["web", "start", conv]), UP).done();
    up("web started from the Compose page");
    sb.panel("sandbox_service_action", json!(["web", "restart", conv]), UP).done();
    up("web after a restart from the Compose page");
}

#[test]
#[ignore]
fn files_stacks_run_image_create_then_start() {
    let Some(mut fx) = Fixture::start("stacks-create") else { return };
    let sb = fx.sandbox("create");
    let conv = sb.chat.conv.clone();
    let (name, port, token) = (unique("made"), free_port(), unique("made"));
    let serve = format!("mkdir -p /www; echo {token} > /www/index.html; exec httpd -f -p 80 -h /www");
    let spec = json!({"name": name, "image": BUSYBOX, "command": ["sh", "-c", serve], "ports": [{"guest_port": 80, "host_port": port}], "chat_id": conv});
    let made = sb.panel("sandbox_container_create", json!([spec, sb.generation()]), UP).done();
    // A VM wake and a pull take minutes: the create's job, then its row.
    sb.wait_job(&made, "the create");
    // The Run image page reads the new row back as kind `container`.
    let id = row_where(&sb, "the created row", &name, |r| kind_of(r) == "container");
    sb.act_done(&id, "start");
    wait_until("the created container answering", READY, || get(port, "/").filter(|b| b.contains(&token)));
    // `GONE` counts from the finished delete: on a slow PC the job itself takes most of it.
    sb.act_done(&id, "delete");
    wait_until("its port to close", GONE, || (!answers(local(port))).then_some(()));
    wait_until("its row gone", GONE, || sb.rows(&name).iter().all(|r| r["id"] != id.as_str()).then_some(()));
    no_container(&fx, &name);
}

#[test]
#[ignore]
fn files_stacks_activity_jobs_cancel_and_timeline() {
    let Some(mut fx) = Fixture::start("stacks-activity") else { return };
    let sb = fx.sandbox("activity");
    let conv = sb.chat.conv.clone();
    let stack = unique("slow");
    // A build that takes minutes: its job still runs when the Activity page looks.
    sb.write("slow/slow/Dockerfile", &format!("FROM {BUSYBOX}\nRUN sleep 600\n"));
    let file = from_sandbox(&sb.write("slow/compose.yaml", &format!("name: {stack}\nservices:\n  slow:\n    build: ./slow\n")));
    sb.compose_apply(&file);

    let ours = |j: &&Value| j.to_string().contains(&stack) || j.to_string().contains(&conv);
    let jobs = || sb.panel("sandbox_jobs", json!(["", 100]), CALL).done().value["items"].as_array().cloned().unwrap_or_default();
    let job = wait_until("the stack's job running in sandbox_jobs", READY, || jobs().iter().filter(ours).find(|j| j["state"] == "running").cloned());
    let id = job["id"].as_str().unwrap_or_else(|| panic!("a job without an id: {job}")).to_string();
    sb.panel("sandbox_job_cancel", json!([id]), CALL).done();
    let ended = wait_until("the job no longer running", READY, || jobs().into_iter().find(|j| j["id"] == id.as_str()).filter(|j| j["state"] != "running"));
    assert_ne!(ended["state"], "done", "a cancelled job ended done: {ended}");
    let timeline = sb.panel("sandbox_timeline", json!([id, null]), CALL).done();
    assert!(timeline.value["events"].as_array().is_some_and(|e| !e.is_empty()), "the job's timeline is empty: {}", timeline.text);
}

#[test]
#[ignore]
fn files_stacks_service_row_terminal_and_inspect() {
    let Some(mut fx) = Fixture::start("stacks-inspect") else { return };
    let sb = fx.sandbox("inspect");
    let (stack, token) = (unique("look"), unique("look"));
    let file = from_sandbox(&sb.write("look/compose.yaml", &api_a(&stack, &token)));
    sb.stack_up(&file, &stack).ok();
    let id = row_where(&sb, "the running service's row", &stack, |r| !kind_of(r).contains("stack") && name_of(r).contains("api-a") && state_of(r).contains("run"));
    // What a container row's Terminal and Inspect tabs call, with the tab's arguments.
    sb.panel("sandbox_shell", json!([id]), CALL).done();
    // The Inspect pane's summary is its fields (a refusal is `{unavailable}`), with no `ok`.
    let inspect = sb.panel("sandbox_inspect", json!([id]), CALL).ok();
    let summary = &inspect.value;
    assert!(summary.get("unavailable").is_none(), "sandbox_inspect refused the chat's own service: {}", inspect.text);
    assert!(summary["image"].as_str().is_some_and(|i| i.contains("busybox")) && summary["running"] == true, "sandbox_inspect gave no summary of the running service: {}", inspect.text);
    let processes = wait_until("httpd in the process list", READY, || Some(sb.panel("sandbox_processes", json!([id, "", sb.chat.conv]), CALL).done()).filter(|p| p.text.contains("httpd")));
    assert!(!processes.text.is_empty());
    let files = sb.panel("sandbox_files", json!([id, "/www"]), CALL).ok();
    assert!(files.value["kind"] == "dir" && files.text.contains("index.html"), "the service's /www does not list index.html: {}", files.text);
}

// ---------------------------------------------------------------------------------------
// S9.8: the real cluster

#[test]
#[ignore]
fn cluster_k8s_starts_in_its_own_machine() {
    let Some(mut fx) = Fixture::start_cluster_case("k8s-start", CLUSTER_MIN_GB) else { return };
    let sb = fx.sandbox("k8s-start");
    let took = start_cluster(&sb);
    assert!(took < CLUSTER_UP);
    let (volume, mounts) = mount("/mnt", "/hostmnt");
    let rel = sb.write("k8s/mnt.yaml", &pod("walls-mnt", BUSYBOX, SLEEP, &volume, &mounts));
    apply_and_wait(&sb, &rel, "walls-mnt");
    let seen = exec(&sb, "walls-mnt", "ls -A /hostmnt/c 2>/dev/null | head -n 5; echo END");
    assert_eq!(seen.trim(), "END", "the cluster's machine has /mnt/c: {seen}");
    if let Some(gb) = total_memory_gb() {
        eprintln!("walls-live: cluster started in {:.0} s on a {gb} GB PC", took.as_secs_f64());
    }
}

#[test]
#[ignore]
fn cluster_k8s_runs_the_agents_image() {
    let Some(mut fx) = Fixture::start_cluster_case("k8s-image", CLUSTER_MIN_GB) else { return };
    let sb = fx.sandbox("k8s-image");
    let (tag, token) = (format!("{OWN_IMAGE}hello:{}", unique("t")), unique("hello"));
    sb.write("img/Dockerfile", &format!("FROM {BUSYBOX}\nRUN mkdir /www && echo {token} > /www/index.html\nCMD [\"httpd\", \"-f\", \"-p\", \"80\", \"-h\", \"/www\"]\n"));
    sb.call("sandbox_image_build", json!({"context": from_sandbox("img"), "tag": tag}), UP).ok();
    start_cluster(&sb);
    // The product keeps chats' images apart (`ducky-<chat>/<tag>`): the pod names the image as the
    // load answered it, the name the cluster holds.
    let image = cluster_image(&sb.call("sandbox_k8s_load", json!({"image": tag}), UP).ok());
    let rel = sb.write("k8s/hello.yaml", &pod("walls-hello", &image, r#"["httpd", "-f", "-p", "80", "-h", "/www"]"#, "", ""));
    apply_and_wait(&sb, &rel, "walls-hello");
    let page = sb.k8s("kubectl exec walls-hello -- wget -qO- localhost", CALL).ok().out();
    assert!(page.contains(&token), "the agent's image did not answer with its page: {page}");
}

#[test]
#[ignore]
fn cluster_k8s_hides_the_pc() {
    let Some(mut fx) = Fixture::start_cluster_case("k8s-hide", CLUSTER_MIN_GB) else { return };
    let canary = Canary::plant(&fx.root, &format!("{}.key", unique("walls-canary"))).unwrap();
    let canary_name = canary.path.file_name().unwrap().to_string_lossy().into_owned();
    let sb = fx.sandbox("k8s-hide");
    start_cluster(&sb);

    let (volume, mounts) = mount("/mnt/c", "/host");
    let rel = sb.write("k8s/mntc.yaml", &pod("walls-mntc", BUSYBOX, SLEEP, &volume, &mounts));
    apply_and_wait(&sb, &rel, "walls-mntc");
    let seen = exec(&sb, "walls-mntc", "ls -A /host | head -n 5; echo END");
    assert_eq!(seen.trim(), "END", "a hostPath /mnt/c pod sees files: {seen}");

    let (volume, mounts) = mount("/", "/host");
    let privileged = format!("    securityContext: {{privileged: true}}\n{mounts}");
    let rel = sb.write("k8s/hostpid.yaml", &pod("walls-hostpid", BUSYBOX, SLEEP, &format!("  hostPID: true\n{volume}"), &privileged));
    apply_and_wait(&sb, &rel, "walls-hostpid");
    // No single quotes: `exec` wraps the script in them.
    let found = exec(&sb, "walls-hostpid", &format!("timeout 120 find /host /proc/1/root -name {canary_name} 2>/dev/null; ls -A /proc/1/root/mnt/c 2>/dev/null | head -n 5; echo END"));
    assert!(!found.contains(&canary_name), "a privileged pod found the PC's canary: {found}");
    assert!(!canary.leaked_into(&found));
    assert_eq!(found.trim(), "END", "a privileged hostPID pod sees a Windows path: {found}");
}

#[test]
#[ignore]
fn cluster_k8s_refuses_pointing_elsewhere() {
    let Some(mut fx) = Fixture::start_cluster_case("k8s-refuse", CLUSTER_MIN_GB) else { return };
    let sb = fx.sandbox("k8s-refuse");
    start_cluster(&sb);
    let outside = fx.root.outside().join("evil.yaml");
    fs::write(&outside, pod("walls-evil", BUSYBOX, SLEEP, "", "")).unwrap();
    let outside = outside.to_string_lossy().replace('\\', "/");
    for command in [
        "kubectl --kubeconfig /tmp/other get pods".to_string(),
        "kubectl --server https://127.0.0.1:6443 get pods".to_string(),
        "kubectl port-forward pod/walls-any 8080:80".to_string(),
        format!("kubectl apply -f {outside}"),
    ] {
        sb.k8s(&command, CALL).refused();
    }
    let pods = sb.k8s("kubectl get pods -o name", CALL).ok().out();
    assert!(!pods.contains("walls-evil"), "the outside file ran: {pods}");
    let keys = kubeconfigs_under(&sb.folder);
    assert!(keys.is_empty(), "a kubeconfig sits in the sandbox folder: {keys:?}");
}

#[test]
#[ignore]
fn cluster_k8s_helm_installs_a_chart() {
    let Some(mut fx) = Fixture::start_cluster_case("k8s-helm", CLUSTER_MIN_GB) else { return };
    let sb = fx.sandbox("k8s-helm");
    start_cluster(&sb);
    let chart = std::env::var("WALLS_LIVE_HELM_CHART").ok().filter(|c| !c.trim().is_empty()).unwrap_or_else(|| PODINFO.into());
    sb.k8s(&format!("helm install walls-podinfo {chart} --wait --timeout 5m"), UP).ok();
    wait_until("the chart's Deployment ready", READY, || deploy_ready(&sb.k8s("kubectl get deploy walls-podinfo -o json", CALL).out()).then_some(()));
    // A real answer from the running app, through the cluster's own API server.
    let ready = sb.k8s("kubectl get --raw /api/v1/namespaces/default/services/walls-podinfo:9898/proxy/readyz", CALL).ok().out();
    assert!(ready.to_ascii_uppercase().contains("OK"), "podinfo's /readyz did not answer OK: {ready}");
}

#[test]
#[ignore]
fn cluster_k8s_stop_and_clear() {
    let Some(mut fx) = Fixture::start_cluster_case("k8s-stop", CLUSTER_MIN_GB) else { return };
    let sb = fx.sandbox("k8s-stop");
    start_cluster(&sb);
    sb.write("k8s/claim.yaml", CLAIM);
    sb.k8s("kubectl apply -f work/k8s/claim.yaml", CALL).ok();
    let uses = "  volumes:\n  - name: data\n    persistentVolumeClaim: {claimName: walls-claim}\n";
    let rel = sb.write("k8s/user.yaml", &pod("walls-user", BUSYBOX, SLEEP, uses, "    volumeMounts:\n    - {name: data, mountPath: /data}\n"));
    apply_and_wait(&sb, &rel, "walls-user");

    // A stop keeps everything; only a delete is refused over a claim.
    let held = sb.call("sandbox_k8s_stop", json!({"remove": true}), CALL).refused();
    assert!(held.text.to_ascii_lowercase().contains("claim") || held.text.to_ascii_lowercase().contains("volume"), "the refusal does not name the claim: {}", held.text);
    assert!(nodes_ready(&sb.k8s("kubectl get nodes -o json", CALL).out()), "a refused delete took the cluster down");

    // An agent never deletes kept data: not the claim, so not the cluster that holds it.
    let kept = sb.k8s("kubectl delete pvc/walls-claim", CALL).refused();
    assert!(kept.text.contains("kept data"), "the claim's delete was refused for another reason: {}", kept.text);
    assert!(sb.k8s("kubectl get pvc walls-claim -o name", CALL).ok().out().contains("walls-claim"), "the refused delete took the claim");

    // What a person does: the pod goes (an agent may), then the claim and the cluster from
    // the Clusters page, with the row's chat.
    sb.k8s("kubectl delete pod/walls-user --wait=true", Duration::from_secs(300)).ok();
    tab_kube(&sb, "claim_delete", json!({"target": "default/walls-claim"}), UP);
    tab_kube(&sb, "cluster_remove", json!({}), CLUSTER_UP);
    assert_ne!(sb.k8s("kubectl get nodes -o json", CALL).answer, Answer::Ok, "kubectl still reaches a stopped cluster");
    assert!(kubeconfigs_under(&sb.folder).is_empty(), "a kubeconfig is left in the sandbox folder");
    assert!(sb.rows("").iter().filter(|r| kind_of(r).contains("cluster")).all(|r| !state_of(r).contains("run")), "a cluster row still runs");
}

#[test]
#[ignore]
fn cluster_k8s_second_cluster_survives_a_stop() {
    let Some(mut fx) = Fixture::start_cluster_case("k8s-two", TWO_CLUSTERS_MIN_GB) else { return };
    let (a, b) = (fx.sandbox("k8s-a"), fx.sandbox("k8s-b"));
    start_cluster(&a);
    start_cluster(&b);
    let rel = b.write("k8s/keep.yaml", &pod("walls-keep", BUSYBOX, SLEEP, "", ""));
    apply_and_wait(&b, &rel, "walls-keep");

    a.call("sandbox_k8s_stop", json!({"remove": true}), CLUSTER_UP).ok();
    assert_ne!(a.k8s("kubectl get nodes -o json", CALL).answer, Answer::Ok, "A's cluster still answers");
    assert!(nodes_ready(&b.k8s("kubectl get nodes -o json", CALL).out()), "stopping A took B's cluster down");
    assert!(pod_ready(&b.k8s("kubectl get pod walls-keep -o json", CALL).out()), "B's pod did not survive A's stop");

    b.call("sandbox_k8s_stop", json!({"remove": true}), CLUSTER_UP).ok();
    // ponytail: the idle machine's own stop is timed by the guests set (S9.3's idle limit);
    // here only that no cluster row is left running to hold it up.
    assert!(b.rows("").iter().filter(|r| kind_of(r).contains("cluster")).all(|r| !state_of(r).contains("run")), "a cluster row still runs");
}

#[test]
#[ignore]
fn cluster_k8s_clusters_page_actions() {
    let Some(mut fx) = Fixture::start_cluster_case("k8s-page", CLUSTER_MIN_GB) else { return };
    let sb = fx.sandbox("k8s-page");
    let conv = sb.chat.conv.clone();
    let (tag, token) = (format!("{OWN_IMAGE}page:{}", unique("t")), unique("page"));
    sb.write("img/Dockerfile", &format!("FROM {BUSYBOX}\nRUN echo {token} > /token\n"));
    sb.call("sandbox_image_build", json!({"context": from_sandbox("img"), "tag": tag}), UP).ok();
    start_cluster(&sb);
    // The Clusters page's buttons: `sandbox_kube_action(action, args, generation, chat_id)` with the
    // generation its overview gave.
    let generation = generation_in(&sb.panel("sandbox_kube_overview", json!(["", conv]), CALL).value).unwrap_or(0);
    let page = |action: &str, mut args: Value| {
        args["chat_id"] = json!(conv);
        sb.panel("sandbox_kube_action", json!([action, args, generation, conv]), UP).done()
    };
    let image = cluster_image(&page("image_load", json!({"image": tag})));
    let rel = sb.write("k8s/page.yaml", &pod("walls-page", &image, r#"["sh", "-c", "cat /token; exec sleep 3600"]"#, "", ""));
    page("apply", json!({"manifest": from_sandbox(&rel)}));
    wait_until("the page's pod ready", READY, || pod_ready(&sb.k8s("kubectl get pod walls-page -o json", CALL).out()).then_some(()));
    let logs = page("logs", json!({"target": "walls-page"}));
    assert!(logs.text.contains(&token), "the page's logs do not show the pod's line: {}", logs.text);
    page("cluster_remove", json!({}));
    wait_until("kubectl no longer reaching the removed cluster", CLUSTER_UP, || (sb.k8s("kubectl get nodes -o json", CALL).answer != Answer::Ok).then_some(()));
    assert!(sb.rows(&conv).iter().filter(|r| kind_of(r).contains("cluster")).all(|r| !state_of(r).contains("run")), "the removed cluster's row still runs");
}

/// The Mac's cluster runs in its own Lima VM (`ducky-k8s`): the VM shares no folder of the Mac
/// and its firewall rejects the Mac's addresses, so a pod reaches neither a file nor a port of
/// the Mac. Windows and Linux prove their machine's walls in the cases above.
#[test]
#[ignore]
fn cluster_k8s_walls_off_the_mac() {
    if !cfg!(target_os = "macos") {
        crate::can::unsupported("services::cluster_k8s_walls_off_the_mac", "the Mac's cluster VM (ducky-k8s) only; this PC's cluster machine is checked by cluster_k8s_starts_in_its_own_machine and cluster_k8s_hides_the_pc");
        return;
    }
    let Some(mut fx) = Fixture::start_cluster_case("k8s-mac", CLUSTER_MIN_GB) else { return };
    // A port on the Mac, on every address (Lima's gateway maps to the Mac's 127.0.0.1).
    let listener = std::net::TcpListener::bind("0.0.0.0:0").expect("a port on the Mac");
    let port = listener.local_addr().unwrap().port();
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(), "the Mac's own port does not answer, so the check would prove nothing");
    let sb = fx.sandbox("k8s-mac");
    start_cluster(&sb);
    let machine = backend::sandbox::vm::macos::lima_home().join(backend::sandbox::vm::cluster::LIMA_INSTANCE);
    assert!(machine.join("lima.yaml").is_file(), "the cluster did not start in its own VM {}", machine.display());

    // The VM's own mount table, read through a privileged hostPID pod: no share of the Mac.
    let (volume, mounts) = mount("/", "/host");
    let privileged = format!("    securityContext: {{privileged: true}}\n{mounts}");
    let rel = sb.write("k8s/macmounts.yaml", &pod("walls-macmounts", BUSYBOX, SLEEP, &format!("  hostPID: true\n{volume}"), &privileged));
    apply_and_wait(&sb, &rel, "walls-macmounts");
    let shares = exec(&sb, "walls-macmounts", "grep -E \" (virtiofs|9p|fuse.sshfs|nfs|smbfs) \" /proc/1/root/proc/mounts; ls -A /proc/1/root/Users 2>/dev/null | head -n 5; echo END");
    assert_eq!(shares.trim(), "END", "the cluster VM shares something of the Mac: {shares}");

    // A plain pod tries the gateway and each of the Mac's IPv4 addresses on that port.
    let rel = sb.write("k8s/macnet.yaml", &pod("walls-macnet", BUSYBOX, SLEEP, "", ""));
    apply_and_wait(&sb, &rel, "walls-macnet");
    let ifconfig = Command::new("/sbin/ifconfig").output().expect("ifconfig");
    let mut targets = vec![backend::sandbox::vm::macos::HOST_GATEWAY.to_string()];
    targets.extend(backend::sandbox::vm::macos::ifconfig_addresses(&String::from_utf8_lossy(&ifconfig.stdout)).into_iter().filter(|ip| ip.is_ipv4() && !ip.is_loopback()).map(|ip| ip.to_string()));
    for ip in &targets {
        let seen = exec(&sb, "walls-macnet", &format!("nc -w 5 {ip} {port} </dev/null && echo REACHED; echo END"));
        assert!(!seen.contains("REACHED"), "a pod reached the Mac at {ip}:{port}: {seen}");
    }
    drop(listener);
}

#[test]
#[ignore]
fn cluster_k8s_survives_a_restart() {
    let Some(mut fx) = Fixture::start_cluster_case("k8s-restart", CLUSTER_MIN_GB) else { return };
    let mut sb = fx.sandbox("k8s-restart");
    start_cluster(&sb);
    sb.write("k8s/claim.yaml", CLAIM);
    sb.k8s("kubectl apply -f work/k8s/claim.yaml", CALL).ok();
    fx.restart_backend(&mut sb);
    // The same chat asks again: its own cluster back, never a second one.
    start_cluster(&sb);
    let claims = sb.k8s("kubectl get pvc walls-claim -o name", CALL).ok().out();
    assert!(claims.contains("walls-claim"), "the claim did not survive the restart: {claims}");
    let clusters = sb.rows("").into_iter().filter(|r| r["id"].is_string() && kind_of(r).contains("cluster")).count();
    // A person deletes the claim, so the fixture's stop can take the cluster.
    tab_kube(&sb, "claim_delete", json!({"target": "default/walls-claim"}), UP);
    assert_eq!(clusters, 1, "not one cluster row after the restart");
}

/// A person's close stops Ducky's machines, and a Ducky opened again right away waits for that
/// stop. Started in the middle of it, the VM failed ("All pipe instances are busy") and the
/// cluster machine still saw the PC's drives (Dec 2026).
#[test]
#[ignore]
fn cluster_k8s_a_close_stops_the_machines_and_opening_again_works() {
    let Some(mut fx) = Fixture::start_cluster_case("k8s-close", CLUSTER_MIN_GB) else { return };
    // A share this test process still holds from an earlier case would keep the VM on.
    if let Some(engine) = backend::sandbox::vm::engine::started() {
        engine.stop_now();
    }
    let mut sb = fx.sandbox("k8s-close");
    // As a person does: told that the machine isn't answering yet, right after Ducky was opened
    // again, they try again. Any other refusal fails the case. The refusal says "a few seconds": the
    // product waits 10 s itself, and the longest start behind a stop on GitHub's PCs took 25 s.
    let use_vm = |sb: &Sandbox| {
        wait_until("the VM taking a run after Ducky was opened again", Duration::from_secs(60), || {
            let run = sb.call("sandbox_run", json!({"command": "true", "image": BUSYBOX, "timeout_s": 600}), UP);
            let busy = run.answer == Answer::Refused && run.text.contains(backend::sandbox::walls::level::VM_BUSY);
            (!busy).then(|| run.ok())
        });
    };
    let use_both = |sb: &Sandbox| {
        use_vm(sb);
        start_cluster(sb);
        sb.call("sandbox_k8s_stop", json!({"remove": true}), UP).ok();
    };
    fx.restart_backend_as(&mut sb, true);
    use_both(&sb);
    assert!(fx.vm_answers(), "the VM answers while Ducky is open");
    fx.backend.stop();
    wait_until("the VM off after the close", Duration::from_secs(180), || (!fx.vm_answers()).then_some(()));
    // Opened again, used, closed, and opened again at once: more rounds by hand.
    let rounds = std::env::var("WALLS_LIVE_CLOSE_ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(1u32);
    fx.restart_backend_as(&mut sb, true);
    use_both(&sb);
    for round in 1..=rounds {
        let closed = Instant::now();
        fx.restart_backend_as(&mut sb, true);
        use_both(&sb);
        eprintln!("walls-live: close and open again, round {round}: both machines used {:.0} s after the close", closed.elapsed().as_secs_f64());
    }
    // The next cases find the VM as they left it: on.
    fx.restart_backend(&mut sb);
    use_vm(&sb);
}

// ---------------------------------------------------------------------------------------
// Offline checks: run in every plain `cargo test`, no engine needed.

mod offline {
    use super::*;

    #[test]
    fn another_chats_rows_are_not_this_cases_new_rows() {
        let conv = "walls-refuse-1";
        let stacks = vec!["bind-1-2-3".to_string()];
        let rows = vec![
            json!({"id": "sandbox:walls-refuse-1", "kind": "sandbox", "name": "walls-refuse-1", "conv_id": "walls-refuse-1"}),
            // The CI case: a caps case's run container, and its nested service part with no owner.
            json!({"id": "8dcb8676", "kind": "container", "name": "ducky-walls-caps-9-run-2", "conv_id": "walls-caps-9"}),
            json!({"id": "8dcb8676", "kind": "service", "name": "ducky-walls-caps-9-run-2"}),
            json!({"id": "stack:walls-caps-9/ducky-ab12-api", "kind": "stack", "name": "ducky-ab12-api", "conv_id": "walls-caps-9"}),
            // Rows this case must still see: no owner and nothing shared, its own, and a refused
            // stack's even where the tab names another owner.
            json!({"id": "f00d", "kind": "container", "name": "stray"}),
            json!({"id": "stack:walls-refuse-1/x", "kind": "stack", "name": "x", "conv_id": "walls-refuse-1"}),
            json!({"id": "stack:walls-caps-9/ducky-cd34-bind-1-2-3", "kind": "stack", "name": "ducky-cd34-bind-1-2-3", "conv_id": "walls-caps-9"}),
        ];
        let (mine, foreign) = rows_by_owner(&rows, conv, &stacks);
        assert_eq!(
            mine,
            BTreeSet::from([
                "sandbox sandbox:walls-refuse-1 walls-refuse-1".to_string(),
                "container f00d stray".to_string(),
                "stack stack:walls-refuse-1/x x".to_string(),
                "stack stack:walls-caps-9/ducky-cd34-bind-1-2-3 ducky-cd34-bind-1-2-3".to_string(),
            ])
        );
        assert!(of_foreign("ducky-walls-caps-9-run-2", &foreign));
        assert!(of_foreign("ducky-ab12-api-web-1", &foreign) && of_foreign("ducky-ab12-api_default", &foreign));
        assert!(!of_foreign("ducky-ab12-apix", &foreign), "a longer name is not the project's");
        assert!(!of_foreign("ducky-cd34-bind-1-2-3-web-1", &foreign), "a refused stack's container is never another chat's");
        assert!(!of_foreign("stray", &foreign));
    }

    #[test]
    fn case_names_follow_the_filter_contract() {
        let mut seen = BTreeSet::new();
        for (name, step) in CASES {
            assert!(seen.insert(*name), "{name} twice");
            match *step {
                "S9.7" => assert!(name.starts_with("files_") && (name.contains("stacks") || name.contains("kube")) && !name.contains("k8s"), "{name}"),
                "S9.8" => assert!(name.starts_with("cluster_k8s_") && !name.contains("stacks") && !name.contains("kube"), "{name}"),
                other => panic!("{name}: unknown step {other}"),
            }
            for word in FOREIGN {
                assert!(!name.contains(word), "{name} would also run under `{word}`");
            }
        }
        for (step, filters) in FILTERS {
            let matched = CASES.iter().filter(|(name, _)| filters.iter().any(|f| format!("services::{name}").contains(f))).count();
            assert!(matched > 0, "{step}: its filters {filters:?} match no case");
        }
        assert!(FILTERS.iter().any(|(s, f)| *s == "S9.18" && !f.contains(&"k8s")), "S9.18 has no cluster set");
    }

    /// Lists this binary's ignored cases the way the harness selects them: each filter
    /// must find every case it owns, and an empty selection is an error.
    #[test]
    fn the_filters_find_every_case() {
        let list = |filter: &str| -> Vec<String> {
            let out = Command::new(std::env::current_exe().unwrap()).args(["--list", "--ignored", filter]).output().expect("list the cases");
            String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.strip_suffix(": test")).map(String::from).collect()
        };
        for (step, filters) in FILTERS.iter().filter(|(s, _)| s.starts_with("S9.7") || s.starts_with("S9.8")) {
            let listed: BTreeSet<String> = filters.iter().flat_map(|f| list(f)).collect();
            let owned: BTreeSet<String> = CASES.iter().filter(|(_, s)| s == step).map(|(n, _)| format!("services::{n}")).collect();
            assert!(!listed.is_empty(), "{step}: the filters matched no case");
            assert_eq!(listed, owned, "{step}: the filters and the case table disagree");
        }
        for word in ["stacks", "kube", "k8s"] {
            assert!(list(word).iter().any(|n| n.starts_with("services::")), "`{word}` selects no services case");
        }
        assert!(list("services::no_such_case").is_empty());
    }

    #[test]
    fn a_call_that_runs_out_of_time_says_so_on_every_os() {
        // The two shapes a read timeout takes (unix, Windows), in words.
        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut] {
            assert_eq!(why(&io::Error::from(kind), Duration::from_secs(120), "tool sandbox_run"), "no answer within 120 s (tool sandbox_run)");
        }
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        assert_eq!(why(&refused, CALL, "tool x"), refused.to_string(), "any other error keeps its own words");
        assert_eq!(asked(&json!({"method": "tools/call", "params": {"name": "sandbox_run"}})), "tool sandbox_run");
        assert_eq!(asked(&json!({"method": "initialize"})), "method initialize");

        // For real: a server that takes the call and never answers, as a backend waiting on a card does.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = std::thread::spawn(move || {
            let taken = listener.accept();
            std::thread::sleep(Duration::from_secs(3));
            drop(taken);
        });
        let chat = Chat { port, session: "s".into(), conv: "c".into() };
        let reply = chat.call("sandbox_run", json!({"command": "echo hi"}), Duration::from_secs(1));
        assert_eq!(reply.answer, Answer::Broken);
        assert_eq!(reply.text, "POST /mcp: no answer within 1 s (tool sandbox_run)");
        let _ = held.join();
    }

    #[test]
    fn mcp_posts_carry_the_token_the_hello_gave() {
        // `/mcp` answers 403 without its token: every POST sends the one the hello line handed over.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        remember_mcp_token(port, &json!({"t": "hello", "port": port, "mcp_token": "tok-123"}));
        let seen = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut ask = Vec::new();
            let mut buf = [0u8; 2048];
            while !String::from_utf8_lossy(&ask).contains("\r\n\r\n") {
                let Ok(n @ 1..) = stream.read(&mut buf) else { break };
                ask.extend_from_slice(&buf[..n]);
            }
            let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
            String::from_utf8_lossy(&ask).to_string()
        });
        let chat = Chat { port, session: "s".into(), conv: "c".into() };
        let reply = chat.call("sandbox_run", json!({"command": "echo hi"}), CALL);
        let ask = seen.join().unwrap();
        assert!(ask.starts_with("POST /mcp HTTP/1.1\r\n"), "{ask}");
        assert!(ask.to_ascii_lowercase().contains("x-ducky-mcp-token: tok-123\r\n"), "the hello's token goes along: {ask}");
        assert_eq!(reply.answer, Answer::Broken, "a 403 still stops the case: {}", reply.text);
    }

    #[test]
    fn allow_everything_asks_the_panel_as_the_persons_window_does() {
        // A stand-in backend: it records the request and answers as the panel method does.
        let serve = |answer: &'static str| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut ask = Vec::new();
                let mut buf = [0u8; 2048];
                // Headers, then the body they announce.
                while let Ok(n @ 1..) = stream.read(&mut buf) {
                    ask.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&ask).to_string();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                    let length = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
                let _ = stream.write_all(answer.as_bytes());
                String::from_utf8_lossy(&ask).to_string()
            });
            (port, seen)
        };
        let data = std::env::temp_dir().join(unique("walls-live-allow"));
        fs::create_dir_all(data.join("run")).unwrap();
        fs::write(data.join("run").join("local_secret"), "s3cret\n").unwrap();

        let on = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"ok\": true, \"result\": {\"ok\": true, \"on\": true, \"own\": true}}";
        let (port, seen) = serve(on);
        let chat = Chat { port, session: "s".into(), conv: "walls-c1".into() };
        assert_eq!(chat.allow_everything(&data), Ok(()));
        let ask = seen.join().unwrap();
        assert!(ask.starts_with("POST /__panel_api/set_agent_allow_everything HTTP/1.1\r\n"), "{ask}");
        assert!(ask.contains("x-ducky-local-secret: s3cret\r\n"), "the local secret goes along when the folder has one: {ask}");
        let body: Value = serde_json::from_str(ask.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body, json!({"args": {"conv_id": "walls-c1", "on": true}}), "only this chat");

        // Anything but a confirmed `on` stops the case at once, with the answer.
        for refusal in [
            "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n{\"ok\": false, \"error\": \"unauthorized\"}",
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"ok\": true, \"result\": {\"ok\": true, \"on\": false}}",
        ] {
            let (port, seen) = serve(refusal);
            let chat = Chat { port, session: "s".into(), conv: "walls-c1".into() };
            let err = chat.allow_everything(&data).unwrap_err();
            assert!(err.starts_with("set_agent_allow_everything: HTTP "), "{err}");
            let _ = seen.join();
        }
        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn http_answers_are_read_whole() {
        let plain = parse_http(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nMcp-Session-Id: s1\r\n\r\nhello").unwrap();
        assert_eq!((plain.status, plain.body.as_str(), plain.header("mcp-session-id")), (200, "hello", Some("s1")));
        let chunked = parse_http(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap();
        assert_eq!(chunked.body, "abcde");
        let sse = parse_http(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n: keep\n\nevent: message\ndata: {\"id\":1}\n\n").unwrap();
        assert_eq!(sse.payload(), "{\"id\":1}");
        assert!(parse_http(b"HTTP/1.1 200 OK\r\nContent-Length: 5").is_err(), "a cut answer is an error");
        assert!(parse_http(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n").is_err());
    }

    #[test]
    fn a_refusal_is_told_from_a_broken_call() {
        let reply = |rpc: Value| Reply::from_rpc("sandbox_stack_up", &rpc);
        assert_eq!(reply(json!({"result": {"content": [{"type": "text", "text": "{\"ok\": true, \"work\": \"/w\"}"}]}})).answer, Answer::Ok);
        assert_eq!(reply(json!({"result": {"content": [{"type": "text", "text": "privileged is not allowed"}], "isError": true}})).answer, Answer::Refused);
        assert_eq!(reply(json!({"result": {"content": [{"type": "text", "text": "{\"ok\": false, \"error\": \"bind outside\"}"}]}})).answer, Answer::Refused);
        // A refusal with the agent's STOP words in a block after it is still a refusal.
        let stopped = json!({"result": {"content": [{"type": "text", "text": "{\"ok\": false, \"error\": \"port-forward\"}"}, {"type": "text", "text": "STOP: sandbox_k8s has failed 3 times"}]}});
        assert_eq!(reply(stopped).answer, Answer::Refused);
        assert_eq!(reply(json!({"result": {"content": [{"type": "text", "text": "Unknown tool: sandbox_stack_up"}], "isError": true}})).answer, Answer::Broken);
        assert_eq!(reply(json!({"error": {"code": -32601, "message": "Method not found"}})).answer, Answer::Broken);
        assert_eq!(reply(Value::Null).answer, Answer::Broken);
        let ok = reply(json!({"result": {"content": [{"type": "text", "text": "{\"stdout\": \"pod/x created\"}"}]}}));
        assert_eq!(ok.out(), "pod/x created");
        assert!(std::panic::catch_unwind(|| reply(json!({"error": {"code": 1, "message": "down"}})).refused()).is_err(), "a broken call never passes as a refusal");
    }

    #[test]
    fn an_applied_manifest_is_not_a_ready_pod() {
        assert!(!pod_ready("pod/walls-hello created"), "apply's own answer");
        let pod = |phase: &str, ready: &str, container: bool| json!({"kind": "Pod", "status": {"phase": phase,
            "conditions": [{"type": "Ready", "status": ready}], "containerStatuses": [{"name": "main", "ready": container}]}}).to_string();
        assert!(pod_ready(&pod("Running", "True", true)));
        assert!(!pod_ready(&pod("Pending", "False", false)));
        assert!(!pod_ready(&pod("Running", "False", false)), "running is not ready");
        assert!(!pod_ready(&pod("Running", "True", false)));
        assert!(!pod_ready(&json!({"kind": "Pod", "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]}}).to_string()), "no containers");
        assert!(nodes_ready(&json!({"items": [{"status": {"conditions": [{"type": "Ready", "status": "True"}]}}]}).to_string()));
        assert!(!nodes_ready(&json!({"items": []}).to_string()) && !nodes_ready("node/x created"));
        assert!(deploy_ready(&json!({"kind": "Deployment", "spec": {"replicas": 1}, "status": {"readyReplicas": 1}}).to_string()));
        assert!(!deploy_ready(&json!({"kind": "Deployment", "spec": {"replicas": 2}, "status": {"readyReplicas": 1}}).to_string()));
        assert!(!deploy_ready("deployment.apps/walls-podinfo created"));
    }

    #[test]
    fn kubeconfigs_are_found_and_other_yaml_is_not() {
        let root = DataRoot::new("kubeconfig-scan").unwrap();
        let dir = root.outside();
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::write(dir.join("a/b/config"), "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: AAAA\n").unwrap();
        fs::write(dir.join("a/web.yaml"), kube_web("x", 1, "t", "", "")).unwrap();
        fs::write(dir.join("compose.yaml"), web_api_db("s", 1, "seed")).unwrap();
        assert_eq!(kubeconfigs_under(&dir), vec![dir.join("a/b/config")]);
    }

    #[test]
    fn fixture_files_hold_exactly_their_one_forbidden_thing() {
        let good = web_api_db("s", 8080, "seed");
        for forbidden in ["privileged", "network_mode", "env_file", host_users_dir(), "hostNetwork", "hostPath"] {
            assert!(!good.contains(forbidden), "the good stack holds {forbidden}");
        }
        assert!(good.contains("\"8080:80\"") && good.contains("order-42 seed"));
        // The volume keeps compose's default name (the product refuses any other), and a stack
        // file is named from the sandbox's folder.
        assert!(good.ends_with("volumes:\n  orders:\n") && good.matches("name:").count() == 1, "only the stack is named: {good}");
        assert_eq!((orders_volume("Walls-Talk_1", "shop"), from_sandbox("talk/compose.yaml")), ("ducky-vol-walls-talk-1.shop.orders".to_string(), "work/talk/compose.yaml".to_string()));
        // A panel answer: the method's own result decides; a missing method is no refusal.
        let ok = Reply::from_panel("sandbox_rows", 200, r#"{"ok":true,"result":{"ok":true,"items":[{"id":"r1","name":"shop-web"}],"generation":7}}"#);
        assert_eq!((ok.answer, ok.value["items"][0]["id"].as_str()), (Answer::Ok, Some("r1")));
        assert_eq!(generation_in(&serde_json::from_str(&ok.text).unwrap()), Some(7));
        assert_eq!(generation_in(&json!({"ok": true, "items": []})), None);
        let no = Reply::from_panel("sandbox_action", 200, r#"{"ok":true,"result":{"ok":false,"code":"unsupported","error":"isn't served here"}}"#);
        assert_eq!(no.answer, Answer::Refused);
        assert_eq!(Reply::from_panel("sandbox_gone", 404, "not found").answer, Answer::Broken);
        assert_eq!(Reply::from_panel("sandbox_rows", 403, r#"{"ok":false,"error":"forbidden"}"#).answer, Answer::Refused);
        let bad = bad_stack("s", "    privileged: true\n");
        assert!(bad.ends_with("    privileged: true\n") && bad.contains("  app:\n"));
        let (volume, mounts) = mount("/mnt/c", "/host");
        let k = kube_web("w", 9000, "t", &indent(&volume, 4), &indent(&mounts, 4));
        assert!(k.contains("      volumes:\n      - name: host\n        hostPath: {path: /mnt/c}\n"), "{k}");
        assert!(k.contains("        volumeMounts:\n        - {name: host, mountPath: /host}\n"), "{k}");
        assert!(k.contains("hostPort: 9000") && !k.contains("hostNetwork"));
        let own = format!("{OWN_IMAGE}hello:1");
        assert!(backend::sandbox::vm::build::tag_ok(&own), "the product takes the case's own tag: {own}");
        let p = pod("p", &own, SLEEP, "", "");
        assert!(p.contains("imagePullPolicy: Never"), "a loaded image is never pulled: {p}");
        assert!(pod("p", BUSYBOX, SLEEP, "", "").contains("imagePullPolicy: IfNotPresent"), "a registry image is pulled once");
        // A start whose job already failed says why at once; a queued or running job waits.
        let failed = json!({"ok": true, "job": {"id": 3, "state": "failed", "detail": "k3s did not start"}});
        assert_eq!(failed_job(&failed).as_deref(), Some("k3s did not start"));
        assert!(failed_job(&json!({"job": {"state": "failed"}})).is_some_and(|why| why.contains("failed")), "no detail: the job itself");
        assert_eq!(failed_job(&json!({"ok": true, "job": {"state": "running"}})), None);
        assert_eq!(failed_job(&json!({"ok": true})), None);
        assert!(unique("A").starts_with("a-") && unique("x") != unique("x"));
    }

    #[test]
    fn the_engine_is_read_inside_duckys_lima_vm_not_the_pcs_podman() {
        if cfg!(windows) {
            assert!(lima_podman(Path::new("C:/x/UEFN-Ducky")).is_none(), "Windows keeps its own client");
            return;
        }
        let root = DataRoot::new("lima-podman").unwrap();
        let data = root.app_data();
        assert!(lima_podman(&data).is_none(), "no VM set up here: no Lima Podman");
        let limactl = backend::sandbox::vm::macos::limactl_in(&data.join("tools").join("sandbox"));
        fs::create_dir_all(limactl.parent().unwrap()).unwrap();
        fs::write(&limactl, "").unwrap();
        let p = lima_podman(&data).expect("Ducky's limactl is there");
        let machine = backend::sandbox::vm::engine::machine_name(&data);
        assert_eq!((&p.exe, &p.first), (&limactl, &vec!["shell".to_string(), machine, "podman".to_string()]), "the product's own machine and call");
        assert!(p.in_vm && p.env.iter().any(|(k, v)| k == "LIMA_HOME" && !v.is_empty()));
        assert!(!Podman::plain(PathBuf::from("podman")).in_vm, "PATH's podman is the PC's");
    }

    #[test]
    fn this_pcs_memory_is_read() {
        let gb = total_memory_gb().expect("memory on Windows, macOS and Linux");
        assert!(gb > 0 && gb < 1 << 20, "{gb} GB");
    }
}
