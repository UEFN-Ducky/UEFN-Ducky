//! Image portability, build recovery and registry boundaries (S9.24): the `images_*` cases.
//!
//! Plain cases need no engine and no backend. Live cases (`#[ignore = "live: …"]`) run only
//! in the final test phase:
//!   cargo test -p backend --test desktop_cases -- --ignored images_live_
//!
//! **The Ducky driver (the default).** Each live case starts the real `Ducky-Backend --port 0`
//! with its run's own home and app data (`DUCKY_TESTS_ISOLATED_APPDATA=1`), opens made-up
//! chats over `/mcp` and calls what an agent calls (`sandbox_open`, `sandbox_image_build`,
//! `sandbox_run` with `image`, `sandbox_job_status`), and what the Sandbox tab calls over
//! `/__panel_api` (`sandbox_image_preview`, `sandbox_image_transfer`,
//! `sandbox_registry_connect` / `_revoke`, `sandbox_build_cancel`, `sandbox_build_history`,
//! `sandbox_image_remove`). A missing backend, an unknown tool or an `unsupported` method
//! fails naming it; only a capability this PC lacks (no Linux image platform, no image VM)
//! skips. Every case asserts what really happened: the output of the image that runs, its
//! id, the build history Ducky wrote, the requests the loopback registry saw.
//!
//! **The engine driver.** `DUCKY_FIXTURE_ENGINE=docker|podman` runs the shared cases through
//! that engine's CLI instead: the reference side S9.25 compares Ducky against. Cases only
//! Ducky has (restart, preview, history, the tab's cancel) skip there.
//!
//! Environment (optional): `DUCKY_IMAGES_BACKEND` (else `WALLS_LIVE_BACKEND`, else this
//! build's `Ducky-Backend`); `WALLS_LIVE_DATA`, a prepared data folder whose image VM is set
//! up once (the cases clear only their own chats in it).
//!
//! `CASES` is the harness's filter list; `images_cases_are_discoverable` fails when it and
//! the code drift apart, so the filter can never match zero cases and still pass. A skip
//! prints `DUCKY-SKIP <case>: <reason>`; the harness copies those lines into the matrix.
//! Cleanup takes only what the case made: its chats' sandboxes and registry grants (Ducky),
//! or the `localhost/<run ns>/…` tags (engine), then the run's folder.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::support::*;

/// The cargo test filter for this file.
pub const FILTER: &str = "images_";
/// Every case in this file, plain then live.
pub const CASES: &[&str] = &[
    "images_cases_are_discoverable",
    "images_target_architecture_picks_native_digest_and_refuses_others",
    "images_registry_grants_hold_scope_owner_and_time",
    "images_archive_checksum_refuses_damage_and_unknown_format",
    "images_engine_calls_time_out_and_report",
    "images_cleanup_takes_only_owned_tags",
    "images_driver_defaults_to_ducky",
    "images_unknown_tool_reads_as_broken",
    "images_live_registry_refusals_leave_no_image_and_no_canary",
    "images_live_public_pinned_pull_runs_offline",
    "images_live_build_cache_change_and_no_cache",
    "images_live_failed_and_cancelled_builds_keep_last_good",
    "images_live_archive_round_trip_runs_without_network",
    "images_live_damaged_archive_never_replaces_working_tag",
    "images_live_inspect_shared_layers_and_rollback_tag",
    "images_live_interrupt_before_reply_then_restart_keeps_one_outcome",
    "images_live_preview_matches_what_runs",
    "images_live_build_history_is_bounded",
    "images_live_build_cancel_from_the_tab_keeps_last_good",
];

const SHORT: Duration = Duration::from_secs(60);
const LONG: Duration = Duration::from_secs(900);
/// One Ducky call that answers at once.
const CALL: Duration = Duration::from_secs(120);
/// A first open, pull or build: the image VM and the base image may download.
const UP: Duration = Duration::from_secs(30 * 60);
const ENTRYPOINT: &str = r#"["python3", "-c", "print(open('/app/input.txt').read())"]"#;
/// `builds::KEEP_LOGS` / `builds::KEEP_BYTES`: the history bounds Ducky promises.
const KEEP_LOGS: usize = 10;
const KEEP_BYTES: u64 = 1 << 20;

fn sha(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn skip(case: &str, why: &str) {
    eprintln!("DUCKY-SKIP {case}: {why}");
}

/// The image `var` for a PC of `arch`, or why that PC gets none.
fn target(lock: &Value, var: &str, arch: &str) -> Result<String, String> {
    let platform = platform_for(arch).ok_or_else(|| format!("{arch} has no Linux image platform"))?;
    pinned(lock, var, Some(platform)).ok_or_else(|| format!("{var} is not in the lock for {platform}"))
}

fn other_platform(native: &str) -> &'static str {
    if native == "linux/amd64" { "linux/arm64" } else { "linux/amd64" }
}

#[derive(Debug, PartialEq)]
enum ArchiveError {
    Checksum { want: String, got: String },
    Format(String),
}

/// What import checks before an engine sees an archive: the checksum it was exported with,
/// then the format (tar, or gzip around it: what engines load).
fn verify_archive(bytes: &[u8], want: &str) -> Result<(), ArchiveError> {
    let got = sha(bytes);
    if got != want {
        return Err(ArchiveError::Checksum { want: want.into(), got });
    }
    let tar = bytes.len() >= 512 && bytes[257..262] == *b"ustar";
    if !tar && !bytes.starts_with(&[0x1f, 0x8b]) {
        return Err(ArchiveError::Format(format!("{:02x?}", &bytes[..bytes.len().min(4)])));
    }
    Ok(())
}

/// The three damaged copies of a good archive every import case offers.
fn damaged(good: &[u8]) -> Vec<(&'static str, Vec<u8>, String)> {
    let mid = good.len() / 2;
    let mut flipped = good.to_vec();
    flipped[mid..(mid + 64).min(good.len())].iter_mut().for_each(|b| *b ^= 0xff);
    let zip = b"PK\x03\x04 not an image".to_vec();
    let zip_sum = sha(&zip);
    vec![("flipped", flipped, sha(good)), ("truncated", good[..mid].to_vec(), sha(good)), ("zip", zip, zip_sum)]
}

/// Runs `program args`, killing it after `limit`: Err names the command and the limit.
fn run_for(program: &str, args: &[&str], limit: Duration) -> Result<Output, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    // Drained on threads so a chatty command can't fill its pipe and stall until the limit.
    let drain = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = r.read_to_end(&mut v);
            v
        })
    };
    let out = drain(Box::new(child.stdout.take().unwrap()));
    let err = drain(Box::new(child.stderr.take().unwrap()));
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(Output { status, stdout: out.join().unwrap(), stderr: err.join().unwrap() });
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{program} {} timed out after {limit:?}", args.join(" ")));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The image refs this run owns in an `images --format {{.Repository}}:{{.Tag}}` listing.
fn owned_refs<'a>(ns: &str, listing: &'a str) -> Vec<&'a str> {
    let prefix = format!("localhost/{ns}/");
    listing.lines().map(str::trim).filter(|r| r.starts_with(&prefix)).collect()
}

/// Files under `dir` (not following links, at most 8 MiB each) whose bytes hold `needle`.
fn files_holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let (mut found, mut stack) = (Vec::new(), vec![(dir.to_path_buf(), 0)]);
    while let Some((folder, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let (path, Ok(kind)) = (entry.path(), entry.file_type()) else { continue };
            if kind.is_dir() && depth < 12 {
                stack.push((path, depth + 1));
            } else if kind.is_file()
                && entry.metadata().is_ok_and(|m| m.len() <= 8 << 20)
                && std::fs::read(&path).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
            {
                found.push(path);
            }
        }
    }
    found
}

// ---- the loopback fixture registry ------------------------------------------------------

/// A temporary test grant: `token` (a bearer token, or the password of a basic login) may
/// read `repo` (`owner/name`) until `expires`.
struct Grant {
    token: String,
    owner: String,
    repo: String,
    expires: SystemTime,
    revoked: bool,
}

/// A loopback registry that answers only the v2 auth questions: who may read which repo.
/// Its `/token` endpoint trades a basic login for a bearer token. Its log keeps outcomes,
/// paths and whether credentials came, never a credential.
struct Registry {
    port: u16,
    grants: Arc<Mutex<Vec<Grant>>>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Registry {
    fn start() -> Registry {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (grants, log) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let (g, l) = (grants.clone(), log.clone());
        // ponytail: one connection at a time and the thread lives until the test process ends.
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let line = answer(conn, &g, port).unwrap_or_else(|e| format!("unreadable request: {e}"));
                l.lock().unwrap().push(line);
            }
        });
        Registry { port, grants, log }
    }

    fn grant(&self, g: Grant) {
        self.grants.lock().unwrap().push(g);
    }

    fn revoke(&self, token: &str) {
        self.grants.lock().unwrap().iter_mut().filter(|g| g.token == token).for_each(|g| g.revoked = true);
    }

    /// Moves `token`'s expiry into the past (`expired`) or an hour ahead.
    fn set_expired(&self, token: &str, expired: bool) {
        let at = if expired { SystemTime::now() - Duration::from_secs(1) } else { SystemTime::now() + Duration::from_secs(3600) };
        self.grants.lock().unwrap().iter_mut().filter(|g| g.token == token).for_each(|g| g.expires = at);
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// The status a GET of `path` gets with `auth` as its Authorization header.
    fn get(&self, path: &str, auth: Option<&str>) -> u16 {
        let logged = self.log.lock().unwrap().len();
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let auth = auth.map(|a| format!("Authorization: {a}\r\n")).unwrap_or_default();
        // One write: the request never reaches the registry in pieces.
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: close\r\n\r\n").as_bytes()).unwrap();
        let mut reply = Vec::new();
        let read = s.read_to_end(&mut reply);
        // A reset after the status line arrived (Windows, os error 10054) is still that answer;
        // no status is a failure that shows what the registry itself saw.
        let status = reply_status(&reply).unwrap_or_else(|| panic!("the registry answers in time: GET {path}: {read:?}, {} bytes; the registry's log: {:?}", reply.len(), self.log()));
        // The registry logs after its reply is out: wait for that line, so `log()` holds this request.
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.log.lock().unwrap().len() <= logged {
            assert!(Instant::now() < deadline, "the registry never logged GET {path}");
            std::thread::sleep(Duration::from_millis(5));
        }
        status
    }
}

/// The status of an HTTP reply whose status line arrived whole.
fn reply_status(reply: &[u8]) -> Option<u16> {
    let text = String::from_utf8_lossy(reply);
    let (line, _) = text.split_once("\r\n")?;
    line.strip_prefix("HTTP/1.1 ")?.split_whitespace().next()?.parse().ok()
}

fn basic(user: &str, secret: &str) -> String {
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{secret}")))
}

/// The grant an Authorization header carries: a bearer token, or a basic login's password.
fn credential(header: &str) -> Option<String> {
    let (kind, value) = header.trim().split_once(' ')?;
    match kind.to_ascii_lowercase().as_str() {
        "bearer" => Some(value.trim().to_string()),
        "basic" => {
            let raw = base64::engine::general_purpose::STANDARD.decode(value.trim()).ok()?;
            String::from_utf8(raw).ok()?.split_once(':').map(|(_, secret)| secret.to_string())
        }
        _ => None,
    }
}

fn answer(mut conn: TcpStream, grants: &Mutex<Vec<Grant>>, port: u16) -> std::io::Result<String> {
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
    let mut cred = None;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("authorization") {
                cred = credential(v);
            }
        }
    }
    let (status, why) = decide(&path, cred.as_deref(), &grants.lock().unwrap());
    let challenge = if status == 401 {
        format!("WWW-Authenticate: Bearer realm=\"http://127.0.0.1:{port}/token\",service=\"ducky-fixture\"\r\n")
    } else {
        String::new()
    };
    let body = match (status, why) {
        (200, "token issued") => json!({"token": cred, "access_token": cred}).to_string(),
        (200, _) => r#"{"schemaVersion":2}"#.to_string(),
        _ => r#"{"errors":[{"code":"DENIED"}]}"#.to_string(),
    };
    conn.write_all(format!("HTTP/1.1 {status} {why}\r\n{challenge}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())?;
    // Hang up gently: say the reply is done, then wait (briefly) for the client to close.
    // Closing first can reset the connection on Windows, and the client loses the reply.
    let _ = conn.shutdown(std::net::Shutdown::Write);
    let _ = conn.set_read_timeout(Some(Duration::from_secs(1)));
    let mut rest = [0u8; 256];
    while matches!(reader.read(&mut rest), Ok(n) if n > 0) {}
    Ok(format!("{status} {path} auth={} {why}", if cred.is_some() { "yes" } else { "no" }))
}

fn decide(path: &str, cred: Option<&str>, grants: &[Grant]) -> (u16, &'static str) {
    let token_endpoint = path.starts_with("/token");
    let rest = path.strip_prefix("/v2/");
    if !token_endpoint && rest.is_none() {
        return (404, "unknown path");
    }
    let Some(cred) = cred else { return (401, "missing grant") };
    let Some(g) = grants.iter().find(|g| g.token == cred) else { return (401, "unknown grant") };
    if g.revoked {
        return (401, "revoked");
    }
    if g.expires <= SystemTime::now() {
        return (401, "expired");
    }
    // ponytail: the token carries no scope of its own; the repo is checked when it is used.
    let Some(rest) = rest else { return (200, "token issued") };
    let repo = rest.split("/manifests/").next().unwrap_or_default().split("/blobs/").next().unwrap_or_default();
    match repo {
        "" => (200, "ping"),
        r if r == g.repo => (200, "granted"),
        r if r.split('/').next() != Some(g.owner.as_str()) => (403, "other owner"),
        _ => (403, "outside scope"),
    }
}

// ---- drivers ----------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Driver {
    /// The real backend and its tools: the default.
    Ducky,
    /// An engine's CLI (`DUCKY_FIXTURE_ENGINE`): the reference side.
    Engine(String),
}

fn driver_from(engine: Option<&str>) -> Driver {
    match engine.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => Driver::Engine(e.to_string()),
        None => Driver::Ducky,
    }
}

fn driver() -> Driver {
    driver_from(std::env::var("DUCKY_FIXTURE_ENGINE").ok().as_deref())
}

/// How a Ducky call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// It did it.
    Ok,
    /// It said no, with a reason.
    Refused,
    /// No answer: transport error, unknown tool or method, `unsupported`. Never a refusal.
    Broken,
}

#[derive(Debug, Clone)]
struct Reply {
    tool: String,
    answer: Answer,
    text: String,
    /// The answer as JSON (an MCP tool's text parsed, a panel method's `result`), else null.
    value: Value,
}

impl Reply {
    fn broken(tool: &str, why: String) -> Reply {
        Reply { tool: tool.into(), answer: Answer::Broken, text: why, value: Value::Null }
    }

    /// A JSON-RPC answer to `tools/call`.
    fn from_rpc(tool: &str, rpc: &Value) -> Reply {
        if let Some(error) = rpc.get("error").filter(|e| e.is_object()) {
            return Reply::broken(tool, format!("JSON-RPC error: {error}"));
        }
        let Some(result) = rpc.get("result").filter(|r| r.is_object()) else {
            return Reply::broken(tool, format!("no result: {rpc}"));
        };
        let text: Vec<&str> = result["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect();
        let text = text.join("\n");
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let lower = text.to_ascii_lowercase();
        let answer = if lower.contains("unknown tool") || lower.contains("tool not found") || lower.contains("no such tool") {
            Answer::Broken
        } else if result["isError"] == true || value["ok"] == false || value.get("error").is_some_and(|e| !e.is_null() && e != "") {
            Answer::Refused
        } else {
            Answer::Ok
        };
        Reply { tool: tool.into(), answer, text, value }
    }

    /// A `/__panel_api/<method>` answer: `{ok, result}` or `{ok: false, error}`.
    fn from_panel(method: &str, status: u16, body: &Value) -> Reply {
        let text = body.to_string();
        if status == 404 || status == 403 || body["error"] == "method not allowed" {
            return Reply::broken(method, format!("no panel method {method} (HTTP {status}): {text}"));
        }
        if status >= 400 || !body.is_object() {
            return Reply::broken(method, format!("HTTP {status}: {text}"));
        }
        if body["ok"] != true {
            return Reply { tool: method.into(), answer: Answer::Refused, text, value: body.clone() };
        }
        let result = body["result"].clone();
        let answer = if result["code"] == "unsupported" || result["unavailable"] == true {
            Answer::Broken
        } else if result["ok"] == false {
            Answer::Refused
        } else {
            Answer::Ok
        };
        Reply { tool: method.into(), answer, text: result.to_string(), value: result }
    }

    #[track_caller]
    fn ok(self) -> Reply {
        assert_eq!(self.answer, Answer::Ok, "{} did not succeed: {}", self.tool, self.text);
        self
    }

    /// A refusal with its reason; a broken call or a success fails the case.
    #[track_caller]
    fn refused(self) -> Reply {
        assert_eq!(self.answer, Answer::Refused, "{} was not refused: {}", self.tool, self.text);
        assert!(!self.text.trim().is_empty(), "{} refused without a reason", self.tool);
        self
    }

    /// Not done, for a reason Ducky gave: a refusal, or a run that exited non-zero.
    #[track_caller]
    fn not_done(self) -> Reply {
        assert_ne!(self.answer, Answer::Broken, "{} broke: {}", self.tool, self.text);
        let exited = self.value["exit_code"].as_i64().is_some_and(|c| c != 0);
        assert!(self.answer == Answer::Refused || exited, "{} went through: {}", self.tool, self.text);
        self
    }

    fn output(&self) -> String {
        self.value["output"].as_str().unwrap_or_default().trim().to_string()
    }
}

// ---- HTTP to the test backend -----------------------------------------------------------

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpReply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// The body, or the last `data:` event of a `text/event-stream` answer.
    fn payload(&self) -> String {
        if !self.header("content-type").is_some_and(|t| t.contains("event-stream")) {
            return self.body.clone();
        }
        self.body.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).rfind(|d| !d.is_empty()).unwrap_or_default().to_string()
    }
}

fn parse_http(raw: &[u8]) -> std::io::Result<HttpReply> {
    let bad = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string());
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
        let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..eol]).split(';').next()?.trim(), 16).ok()?;
        rest = &rest[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

/// One POST to 127.0.0.1:`port`; `limit` bounds the connect and each read.
fn post(port: u16, path: &str, headers: &[(&str, String)], body: &str, limit: Duration) -> std::io::Result<HttpReply> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, limit.min(Duration::from_secs(10)))?;
    stream.set_read_timeout(Some(limit))?;
    stream.set_write_timeout(Some(limit))?;
    let mut request = format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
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

static RPC_ID: AtomicU64 = AtomicU64::new(1);

fn rpc(port: u16, session: Option<&str>, identity: Option<&Value>, msg: &Value, limit: Duration) -> Result<(Value, HttpReply), String> {
    let mut headers = vec![("Content-Type", "application/json".to_string()), ("Accept", "application/json, text/event-stream".to_string()), (MCP_TOKEN_HEADER, mcp_token(port))];
    if let Some(session) = session {
        headers.push(("mcp-session-id", session.to_string()));
    }
    if let Some(identity) = identity {
        headers.push(("x-ducky-identity", identity.to_string()));
    }
    let reply = post(port, "/mcp", &headers, &msg.to_string(), limit).map_err(|e| format!("POST /mcp: {e}"))?;
    if reply.status >= 400 {
        return Err(format!("POST /mcp: HTTP {} {}", reply.status, reply.body));
    }
    let payload = reply.payload();
    let value = if payload.trim().is_empty() { Value::Null } else { serde_json::from_str(&payload).map_err(|e| format!("POST /mcp: {e}: {payload}"))? };
    Ok((value, reply))
}

/// One made-up chat's MCP session on the test backend.
#[derive(Debug, Clone)]
struct Chat {
    port: u16,
    session: String,
    conv: String,
}

impl Chat {
    fn open(port: u16, conv: &str) -> Result<Chat, String> {
        let identity = json!({"conv_id": conv, "agent_id": conv, "run_id": format!("desktop-images-{conv}")});
        let init = json!({"jsonrpc": "2.0", "id": RPC_ID.fetch_add(1, Ordering::Relaxed), "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "desktop-images", "version": "1"}}});
        let (answer, reply) = rpc(port, None, Some(&identity), &init, CALL)?;
        let session = reply.header("mcp-session-id").filter(|s| !s.is_empty()).ok_or_else(|| format!("initialize gave no session: {answer}"))?.to_string();
        let chat = Chat { port, session, conv: conv.into() };
        rpc(port, Some(&chat.session), None, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), CALL)?;
        Ok(chat)
    }

    /// Calls `tool`; never panics (see [`Reply::ok`] / [`Reply::refused`]).
    fn call(&self, tool: &str, args: Value, limit: Duration) -> Reply {
        let msg = json!({"jsonrpc": "2.0", "id": RPC_ID.fetch_add(1, Ordering::Relaxed), "method": "tools/call", "params": {"name": tool, "arguments": args}});
        let reply = match rpc(self.port, Some(&self.session), None, &msg, limit) {
            Ok((answer, _)) => Reply::from_rpc(tool, &answer),
            Err(why) => Reply::broken(tool, why),
        };
        eprintln!("images: {} {tool} -> {:?}: {}", self.conv, reply.answer, reply.text.chars().take(600).collect::<String>());
        reply
    }
}

// ---- the Ducky driver -------------------------------------------------------------------

fn backend_exe() -> Result<PathBuf, String> {
    ["DUCKY_IMAGES_BACKEND", "WALLS_LIVE_BACKEND"]
        .iter()
        .find_map(std::env::var_os)
        .map(PathBuf::from)
        .or_else(|| option_env!("CARGO_BIN_EXE_Ducky-Backend").map(PathBuf::from))
        .filter(|p| p.is_file())
        .ok_or_else(|| "no Ducky-Backend binary: run through `cargo test -p backend` or set DUCKY_IMAGES_BACKEND".to_string())
}

fn secret_name(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_uppercase();
    ["TOKEN", "SECRET", "PASSWORD", "API_KEY", "CREDENTIAL"].iter().any(|w| name.contains(w))
}

/// The test backend: stopped when this drops (stdin closes first, its normal stop).
struct Backend {
    child: Child,
    stdin: Option<ChildStdin>,
    port: u16,
}

impl Backend {
    /// `Ducky-Backend --port 0` with `root`'s home, app data and temp; no secrets inherited.
    fn start(root: &Path) -> Result<Backend, String> {
        let exe = backend_exe()?;
        let (home, roaming, tmp) = (root.join("home"), root.join("roaming"), root.join("tmp"));
        let local = local_data(shared_data(), root.join("local"));
        for dir in [&home, &roaming, &tmp, &local] {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let mut cmd = Command::new(&exe);
        for (name, _) in std::env::vars_os().filter(|(name, _)| secret_name(name)) {
            cmd.env_remove(name);
        }
        cmd.args(["--port", "0"])
            .env("DUCKY_TESTS_ISOLATED_APPDATA", "1")
            .env("DUCKY_MCP_PUBLISH", "off")
            .env("DUCKY_WORKFLOW_SCHEDULER", "off")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("LOCALAPPDATA", &local)
            .env("APPDATA", &roaming)
            .env("XDG_DATA_HOME", &local)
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
        let (tx, rx) = mpsc::channel();
        // Keeps reading after the hello, so the backend never blocks on a full pipe.
        std::thread::spawn(move || {
            for line in stdout.map(BufReader::new).into_iter().flat_map(|r| r.lines().map_while(Result::ok)) {
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + SHORT;
        let port = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(line) = rx.recv_timeout(left) else { break Err(format!("{} said no hello within {SHORT:?}", exe.display())) };
            let Ok(hello) = serde_json::from_str::<Value>(&line) else { continue };
            if hello["t"] == "hello" {
                let port = hello["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0);
                port.inspect(|p| remember_mcp_token(*p, &hello));
                break port.ok_or(format!("hello without a port: {line}"));
            }
        };
        match port {
            Ok(port) => Ok(Backend { child, stdin, port }),
            Err(why) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(why)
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

/// A chat's sandbox: its id and its work folder (absolute).
struct Sandbox {
    conv: String,
    work: PathBuf,
}

/// One case at a time: each brings up a backend and may set up the image VM.
static SERIAL: Mutex<()> = Mutex::new(());

/// One live case's Ducky: its backend, its chats and the registry grants it connected.
/// Dropping it revokes those grants, clears those chats' sandboxes (nothing else), stops
/// the backend, then removes the run's folder.
struct Ducky {
    backend: Option<Backend>,
    sessions: HashMap<String, Chat>,
    grants: Vec<(String, String)>,
    run: Run,
    _vm: VmShare,
    _serial: MutexGuard<'static, ()>,
}

impl Ducky {
    fn start(case: &str) -> Option<Ducky> {
        if native_platform().is_none() {
            skip(case, &format!("{} has no Linux image platform", std::env::consts::ARCH));
            return None;
        }
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let vm = vm_shared();
        let run = Run::new();
        let backend = Backend::start(&run.root).unwrap_or_else(|why| panic!("{case}: Ducky's backend: {why}"));
        Some(Ducky { backend: Some(backend), sessions: HashMap::new(), grants: Vec::new(), run, _vm: vm, _serial: serial })
    }

    fn port(&self) -> u16 {
        self.backend.as_ref().expect("a running backend").port
    }

    fn app_data(&self) -> PathBuf {
        shared_data().unwrap_or_else(|| self.run.root.join("local")).join("UEFN-Ducky")
    }

    fn base(&self) -> String {
        pinned(&lock(), "PYTHON_IMAGE", native_platform()).unwrap()
    }

    fn chat(&self, sb: &Sandbox) -> Chat {
        self.sessions[&sb.conv].clone()
    }

    fn call(&self, sb: &Sandbox, tool: &str, args: Value, limit: Duration) -> Reply {
        self.chat(sb).call(tool, args, limit)
    }

    /// A new chat with its sandbox open and images ready; None after a DUCKY-SKIP when this
    /// PC can't run images at all.
    fn sandbox(&mut self, case: &str, label: &str) -> Option<Sandbox> {
        let conv = format!("{}-{label}", self.run.ns).to_ascii_lowercase();
        let chat = Chat::open(self.port(), &conv).unwrap_or_else(|why| panic!("{case}: open chat {conv}: {why}"));
        // Nobody answers an Allow card here: without this a build or a run waits on its card.
        allow_everything(self.port(), &self.app_data(), &conv).unwrap_or_else(|why| panic!("{case}: {why}"));
        self.sessions.insert(conv.clone(), chat.clone());
        let mut open = chat.call("sandbox_open", json!({}), UP).ok();
        let deadline = Instant::now() + UP;
        while open.value["images"] != true {
            let why = open.value["images_why"].as_str().unwrap_or("no reason given").to_string();
            let setting_up = open.value["box"] == "setting_up" || why.to_ascii_lowercase().contains("setting up");
            if !setting_up {
                skip(case, &format!("Ducky can't run images on this PC: {why}"));
                return None;
            }
            assert!(Instant::now() < deadline, "{case}: the image VM was still setting up after {UP:?}: {why}");
            std::thread::sleep(Duration::from_secs(10));
            open = chat.call("sandbox_status", json!({}), CALL).ok();
        }
        // Images read as available from a VM any process set up; this run's backend starts it
        // itself once, so its builds, lookups and `/ducky/data` mount are this data folder's.
        let (port, data) = (self.port(), self.app_data());
        vm_up_once(|| panel_call(port, &data, "sandbox_vm_start", &json!({}), UP)).unwrap_or_else(|why| panic!("{case}: {why}"));
        let work = open.value["work"].as_str().map(PathBuf::from).or_else(|| self.sandbox_work(&chat)).unwrap_or_else(|| panic!("sandbox_open named no work folder: {}", open.text));
        Some(Sandbox { conv, work })
    }

    fn sandbox_work(&self, chat: &Chat) -> Option<PathBuf> {
        chat.call("sandbox_open", json!({}), CALL).value["work"].as_str().map(PathBuf::from)
    }

    /// A Sandbox tab call, as this PC's window makes it.
    fn panel(&self, method: &str, args: Value) -> Reply {
        let mut headers = vec![("Content-Type", "application/json".to_string())];
        if let Ok(secret) = std::fs::read_to_string(self.app_data().join("run").join("local_secret")) {
            headers.push(("x-ducky-local-secret", secret.trim().to_string()));
        }
        let reply = match post(self.port(), &format!("/__panel_api/{method}"), &headers, &json!({"args": args}).to_string(), CALL) {
            Err(e) => Reply::broken(method, format!("POST /__panel_api/{method}: {e}")),
            Ok(r) => Reply::from_panel(method, r.status, &serde_json::from_str(&r.body).unwrap_or(Value::Null)),
        };
        eprintln!("images: panel {method} -> {:?}: {}", reply.answer, reply.text.chars().take(600).collect::<String>());
        reply
    }

    /// Stops the backend (a crash before any reply), starts it again on the same data and
    /// reopens every chat's session.
    fn restart(&mut self) {
        self.backend = None;
        let backend = Backend::start(&self.run.root).unwrap_or_else(|why| panic!("restart Ducky's backend: {why}"));
        let port = backend.port;
        self.backend = Some(backend);
        for (conv, chat) in self.sessions.iter_mut() {
            *chat = Chat::open(port, conv).unwrap_or_else(|why| panic!("reopen chat {conv}: {why}"));
            chat.call("sandbox_open", json!({}), UP).ok();
        }
    }

    fn connect_registry(&mut self, sb: &Sandbox, registry: &str, user: &str, secret: &str) -> Reply {
        self.grants.push((sb.conv.clone(), registry.to_string()));
        self.panel("sandbox_registry_connect", json!({"req": {"project": sb.conv, "registry": registry, "username": user, "secret": secret}}))
    }

    fn revoke_registry(&self, project: &str, registry: &str) -> Reply {
        self.panel("sandbox_registry_revoke", json!({"project": project, "registry": registry}))
    }

    /// A build folder in the chat's sandbox: the pinned base, `input` copied in, an optional
    /// extra step. Answers its absolute path.
    fn context(&self, sb: &Sandbox, name: &str, input: &str, step: Option<&str>) -> String {
        let dir = sb.work.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.txt"), input).unwrap();
        let step = step.map(|s| format!("{s}\n")).unwrap_or_default();
        std::fs::write(dir.join("Dockerfile"), format!("FROM {}\nCOPY input.txt /app/input.txt\n{step}", self.base())).unwrap();
        dir.to_string_lossy().into_owned()
    }

    /// `sandbox_image_build(context, tag, …extra)`.
    fn build(&self, sb: &Sandbox, context: &str, tag: &str, extra: Value) -> Reply {
        let mut args = json!({"context": context, "tag": tag, "timeout_s": 1800});
        for (k, v) in extra.as_object().into_iter().flatten() {
            args[k] = v.clone();
        }
        self.call(sb, "sandbox_image_build", args, UP)
    }

    /// The built image's name from a build answer.
    fn image_of(reply: &Reply) -> String {
        reply.value["image"].as_str().filter(|i| !i.is_empty()).unwrap_or_else(|| panic!("the build named no image: {}", reply.text)).to_string()
    }

    /// What `image` holds and its id, as an agent's `sandbox_run` sees it.
    #[track_caller]
    fn content(&self, sb: &Sandbox, image: &str) -> (String, String) {
        let run = self.call(sb, "sandbox_run", json!({"command": "cat /app/input.txt", "image": image, "timeout_s": 900}), UP).ok();
        assert_eq!(run.value["exit_code"].as_i64(), Some(0), "{image}: {}", run.text);
        (run.output(), run.value["image_id"].as_str().unwrap_or_default().to_string())
    }

    /// The chat's build history as Ducky wrote it (`<app data>/sandbox-builds/<chat>.json`).
    fn history_file(&self, sb: &Sandbox) -> PathBuf {
        self.app_data().join("sandbox-builds").join(format!("{}.json", sb.conv))
    }

    fn history(&self, sb: &Sandbox) -> Vec<Value> {
        let read = std::fs::read(self.history_file(sb)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        read.and_then(|v| v["records"].as_array().cloned()).unwrap_or_default()
    }

    /// The running build of the context folder `name`, once Ducky has recorded it.
    fn wait_running(&self, sb: &Sandbox, name: &str) -> Value {
        let deadline = Instant::now() + UP;
        loop {
            let found = self.history(sb).into_iter().find(|r| r["result"] == "running" && r["context"].as_str().is_some_and(|c| c.replace('\\', "/").ends_with(&format!("/{name}"))));
            if let Some(record) = found {
                return record;
            }
            assert!(Instant::now() < deadline, "no running build of {name} after {UP:?}");
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    /// The tab's `sandbox_image_transfer`, then the job's end through `sandbox_job_status`.
    /// Err: the request was refused before a job was made.
    #[allow(clippy::result_large_err)] // a test helper: the whole reply is the error worth reading
    fn transfer(&self, sb: &Sandbox, mut req: Value) -> Result<Value, Reply> {
        req["chat_id"] = sb.conv.clone().into();
        req["project"] = sb.conv.clone().into();
        let made = self.panel("sandbox_image_transfer", json!({"req": req}));
        if made.answer == Answer::Refused {
            return Err(made);
        }
        let made = made.ok();
        let id = &made.value["job"]["id"];
        let id = id.as_str().map(String::from).unwrap_or_else(|| id.to_string());
        assert!(!id.is_empty() && id != "null", "sandbox_image_transfer made no job: {}", made.text);
        let deadline = Instant::now() + UP;
        loop {
            let status = self.call(sb, "sandbox_job_status", json!({"id": id}), CALL).ok();
            let state = status.value["state"].as_str().unwrap_or_default().to_string();
            if !["", "queued", "running"].contains(&state.as_str()) {
                return Ok(status.value);
            }
            assert!(Instant::now() < deadline, "transfer job {id} still {state:?} after {UP:?}");
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}

fn succeeded(job: &Value) -> bool {
    ["succeeded", "done", "completed"].contains(&job["state"].as_str().unwrap_or_default())
}

impl Drop for Ducky {
    fn drop(&mut self) {
        if self.backend.is_none() {
            return;
        }
        // A card this case left open is cancelled first (it would refuse the clear below), and
        // fails the case at the end.
        let convs: Vec<&str> = self.sessions.keys().map(String::as_str).collect();
        let left = close_questions(&convs, |method, args| panel_call(self.port(), &self.app_data(), method, &args, CALL));
        for (project, registry) in &self.grants {
            let _ = self.revoke_registry(project, registry);
        }
        for chat in self.sessions.values() {
            let _ = chat.call("sandbox_clear", json!({}), UP);
        }
        // The backend stops first; then a VM it made in this case's own folder goes too.
        let app_data = self.app_data();
        drop(self.backend.take());
        crate::vm_teardown::remove_own_vm(&app_data, shared_data().as_deref());
        fail_if_left(&left);
    }
}

// ---- the engine driver ------------------------------------------------------------------

/// One live case's engine: its own run namespace, the pinned base pulled for this PC, and
/// every image it tagged removed on drop (a pass, a failed assert, a timeout).
struct Engine {
    bin: String,
    platform: &'static str,
    base: String,
    kept: usize,
    run: Run,
}

impl Engine {
    /// `bin` ready for a case, or None after a DUCKY-SKIP line.
    fn new(case: &str, bin: &str) -> Option<Engine> {
        let Some(platform) = native_platform() else {
            skip(case, &format!("{} has no Linux image platform", std::env::consts::ARCH));
            return None;
        };
        let version = run_for(bin, &["version"], SHORT).unwrap_or_else(|e| panic!("{e}"));
        assert!(version.status.success(), "{bin} was named but does not answer: {}", text(&version.stderr));
        let base = pinned(&lock(), "PYTHON_IMAGE", Some(platform)).unwrap();
        let e = Engine { bin: bin.into(), platform, base, kept: 0, run: Run::new() };
        assert!(e.owned().is_empty(), "a fresh namespace already holds images: stale state");
        e.ok(&["pull", "--platform", platform, &e.base]);
        Some(e)
    }

    fn owned(&self) -> Vec<String> {
        let listing = self.ok(&["images", "--format", "{{.Repository}}:{{.Tag}}"]);
        owned_refs(&self.run.ns, &listing).into_iter().map(str::to_owned).collect()
    }

    fn attempt(&self, args: &[&str], limit: Duration) -> Result<Output, String> {
        run_for(&self.bin, args, limit)
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.attempt(args, LONG).unwrap_or_else(|e| panic!("{e}"));
        assert!(out.status.success(), "{} {}: {}", self.bin, args.join(" "), text(&out.stderr));
        text(&out.stdout)
    }

    fn tag(&self, name: &str) -> String {
        format!("localhost/{}/{name}", self.run.ns)
    }

    fn id(&self, image: &str) -> Option<String> {
        let out = self.attempt(&["image", "inspect", "--format", "{{.Id}}", image], SHORT).unwrap_or_else(|e| panic!("{e}"));
        out.status.success().then(|| text(&out.stdout))
    }

    fn inspect(&self, image: &str) -> Value {
        serde_json::from_str::<Value>(&self.ok(&["image", "inspect", image])).unwrap()[0].clone()
    }

    fn run_offline(&self, image: &str) -> String {
        self.ok(&["run", "--rm", "--network", "none", image])
    }

    /// A build folder: the pinned base, `input` copied in, an optional extra step.
    fn context(&self, name: &str, input: &str, step: Option<&str>) -> PathBuf {
        let dir = self.run.root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.txt"), input).unwrap();
        let step = step.map(|s| format!("{s}\n")).unwrap_or_default();
        let file = format!("FROM {}\nCOPY input.txt /app/input.txt\n{step}ENTRYPOINT {ENTRYPOINT}\n", self.base);
        std::fs::write(dir.join("Dockerfile"), file).unwrap();
        dir
    }

    fn build(&self, dir: &Path, tag: &str, extra: &[&str], limit: Duration) -> Result<Output, String> {
        let mut args = vec!["build"];
        args.extend(extra);
        args.extend(["-t", tag, dir.to_str().unwrap()]);
        self.attempt(&args, limit)
    }

    /// Builds, and keeps the result tagged in the run's namespace so a later build that moves
    /// `tag` can't leave an image nobody owns.
    fn build_ok(&mut self, dir: &Path, tag: &str, extra: &[&str]) -> String {
        let out = self.build(dir, tag, extra, LONG).unwrap_or_else(|e| panic!("{e}"));
        assert!(out.status.success(), "build {tag}: {}", text(&out.stderr));
        let id = self.id(tag).unwrap();
        self.kept += 1;
        self.ok(&["tag", tag, &self.tag(&format!("kept:{}", self.kept))]);
        id
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let Ok(out) = run_for(&self.bin, &["images", "--format", "{{.Repository}}:{{.Tag}}"], SHORT) else { return };
        let listing = text(&out.stdout);
        for r in owned_refs(&self.run.ns, &listing) {
            let _ = run_for(&self.bin, &["rmi", "-f", r], SHORT);
        }
    }
}

// ---- plain cases ------------------------------------------------------------------------

#[test]
fn images_cases_are_discoverable() {
    let src = include_str!("image.rs");
    let found: std::collections::BTreeSet<&str> = src
        .lines()
        .filter_map(|l| l.trim().strip_prefix("fn "))
        .filter(|l| l.starts_with(FILTER))
        .filter_map(|l| l.split('(').next())
        .collect();
    assert!(!found.is_empty(), "a filter that matches no case is a failure, not a pass");
    let listed: std::collections::BTreeSet<&str> = CASES.iter().copied().collect();
    assert_eq!(listed.len(), CASES.len(), "a case is listed twice");
    assert_eq!(found, listed, "CASES is the harness's filter list: keep it in step with the code");
    let attr = |a: &str| src.lines().filter(|l| l.trim_end().starts_with(a)).count();
    assert_eq!(attr("#[test]"), CASES.len(), "every case is a #[test]");
    let live = CASES.iter().filter(|c| c.starts_with("images_live_")).count();
    assert!(live > 0, "the live filter matches cases");
    assert_eq!(attr("#[ignore = \"live:"), live, "every live case waits for the final run");
}

#[test]
fn images_target_architecture_picks_native_digest_and_refuses_others() {
    let lock = lock();
    let native = native_platform().expect("Ducky builds only for x86_64 and aarch64");
    for var in lock["images"].as_object().unwrap().keys() {
        let mine = pinned(&lock, var, Some(native)).unwrap();
        assert_ne!(pinned(&lock, var, None).unwrap(), mine, "{var}: this PC gets a platform manifest, not the index");
        assert_eq!(target(&lock, var, std::env::consts::ARCH), Ok(mine), "{var}");
        assert_ne!(target(&lock, var, "x86_64"), target(&lock, var, "aarch64"), "{var}: one digest per architecture");
        assert!(pinned(&lock, var, Some("linux/riscv64")).is_none(), "{var}: no digest the lock never read");
    }
    assert_eq!(target(&lock, "PYTHON_IMAGE", "riscv64"), Err("riscv64 has no Linux image platform".into()));
    assert_eq!(target(&lock, "PYTHON_IMAGE", "s390x"), Err("s390x has no Linux image platform".into()));
    assert!(target(&lock, "MISSING_IMAGE", "x86_64").unwrap_err().contains("not in the lock"));
    assert_ne!(other_platform(native), native);
}

#[test]
fn images_registry_grants_hold_scope_owner_and_time() {
    let mut run = Run::new();
    let reg = Registry::start();
    let canary = format!("ducky-canary-{}", run.ns);
    let (ok, old, forged) = (format!("{canary}-ok"), format!("{canary}-old"), format!("{canary}-forged"));
    let now = SystemTime::now();
    let alice = |token: &str, expires| Grant { token: token.into(), owner: "alice".into(), repo: "alice/app".into(), expires, revoked: false };
    reg.grant(alice(&ok, now + Duration::from_secs(600)));
    reg.grant(alice(&old, now - Duration::from_secs(1)));
    let manifest = "/v2/alice/app/manifests/1";
    let token = "/token?scope=repository:alice/app:pull";
    let bearer = |t: &str| Some(format!("Bearer {t}"));
    let cases = [
        ("granted", bearer(&ok), manifest, 200),
        ("granted blob", bearer(&ok), "/v2/alice/app/blobs/sha256:00", 200),
        ("basic login", Some(basic("alice", &ok)), manifest, 200),
        ("token for a login", Some(basic("alice", &ok)), token, 200),
        ("token for an expired login", Some(basic("alice", &old)), token, 401),
        ("token without a login", None, token, 401),
        ("missing grant", None, manifest, 401),
        ("unknown grant", bearer(&forged), manifest, 401),
        ("expired grant", bearer(&old), manifest, 401),
        ("cross owner", bearer(&ok), "/v2/bob/app/manifests/1", 403),
        ("outside scope", bearer(&ok), "/v2/alice/other/manifests/1", 403),
        ("unknown path", None, "/", 404),
    ];
    let n = cases.len();
    for (name, auth, path, want) in cases {
        assert_eq!(reg.get(path, auth.as_deref()), want, "{name}");
        run.note("responses", name, want.into());
    }
    reg.revoke(&ok);
    assert_eq!(reg.get(manifest, bearer(&ok).as_deref()), 401, "a revoked grant stops at once, mid-use");
    reg.set_expired(&old, false);
    assert_eq!(reg.get(manifest, bearer(&old).as_deref()), 200, "a renewed grant works again");
    run.note("responses", "revoked", 401.into());

    let log = reg.log();
    assert_eq!(log.len(), n + 2, "every request answered and logged: {log:?}");
    assert!(log[n].ends_with("revoked") && log[n].contains("auth=yes"));
    assert!(log.iter().any(|l| l.contains("auth=no")));
    let exported = format!("{}\n{}", log.join("\n"), std::fs::read_to_string(run.save()).unwrap());
    assert!(!exported.contains("ducky-canary"), "a credential reached an export:\n{exported}");
    assert_eq!(credential(&basic("u", "p:with:colons")).as_deref(), Some("p:with:colons"));
    assert_eq!(credential("Digest x"), None);
    // A reply counts once its status line is whole, whatever happens to the connection after.
    assert_eq!(reply_status(b"HTTP/1.1 401 revoked\r\nContent-Length: 3\r\n"), Some(401));
    assert_eq!(reply_status(b"HTTP/1.1 200 granted\r\n\r\n{}"), Some(200));
    assert_eq!((reply_status(b""), reply_status(b"HTTP/1.1 20"), reply_status(b"garbage\r\n")), (None, None, None));
}

#[test]
fn images_archive_checksum_refuses_damage_and_unknown_format() {
    let mut tar = vec![0u8; 512];
    tar[..13].copy_from_slice(b"manifest.json");
    tar[257..263].copy_from_slice(b"ustar\0");
    tar.extend([0u8; 1024]);
    let sum = sha(&tar);
    assert_eq!(verify_archive(&tar, &sum), Ok(()));
    let mut gz = vec![0x1f, 0x8b, 8, 0];
    gz.extend([0u8; 20]);
    assert_eq!(verify_archive(&gz, &sha(&gz)), Ok(()), "gzip around a tar loads too");

    let mut flipped = tar.clone();
    flipped[600] ^= 0xff;
    let refused = [("flipped byte", flipped), ("truncated", tar[..700].to_vec()), ("empty", Vec::new())];
    for (name, bytes) in refused {
        match verify_archive(&bytes, &sum) {
            Err(ArchiveError::Checksum { want, got }) => assert!(want == sum && got != sum, "{name}"),
            other => panic!("{name}: {other:?}"),
        }
    }
    assert!(matches!(verify_archive(&tar, "md5:00"), Err(ArchiveError::Checksum { .. })), "only sha256 matches");
    // A matching checksum doesn't make an unknown format loadable.
    for (name, bytes, head) in [("zip", b"PK\x03\x04 not an image".to_vec(), "[50, 4b, 03, 04]"), ("empty", Vec::new(), "[]"), ("short tar", tar[..300].to_vec(), "[6d, 61, 6e, 69]")] {
        assert_eq!(verify_archive(&bytes, &sha(&bytes)), Err(ArchiveError::Format(head.into())), "{name}");
    }
    // Every damaged copy the live cases offer is refused before an engine sees it.
    for (name, bytes, want) in damaged(&tar) {
        assert!(verify_archive(&bytes, &want).is_err(), "{name}");
    }
}

#[test]
fn images_engine_calls_time_out_and_report() {
    type Call<'a> = (&'a str, &'a [&'a str]);
    let (slow, quick): (Call, Call) = if cfg!(windows) {
        (("ping", &["-n", "30", "127.0.0.1"]), ("cmd", &["/C", "echo ready"]))
    } else {
        (("sleep", &["30"]), ("echo", &["ready"]))
    };
    let start = Instant::now();
    let err = run_for(slow.0, slow.1, Duration::from_secs(1)).unwrap_err();
    assert!(err.contains("timed out after 1s"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(15), "the limit holds: {:?}", start.elapsed());
    let out = run_for(quick.0, quick.1, SHORT).unwrap();
    assert!(out.status.success());
    assert_eq!(text(&out.stdout), "ready");
    assert!(run_for("ducky-no-such-engine", &["version"], SHORT).unwrap_err().contains("ducky-no-such-engine"));
}

#[test]
fn images_cleanup_takes_only_owned_tags() {
    let run = Run::new();
    let ns = &run.ns;
    let listing = format!(
        "localhost/{ns}/app:current\n localhost/{ns}/kept:1 \nlocalhost/ducky-fx-1-0-dead/app:current\n\
         localhost/{ns}x/app:1\nlocalhost/app:{ns}\ndocker.io/library/python:3.12.8-alpine3.21\n<none>:<none>\n"
    );
    assert_eq!(owned_refs(ns, &listing), [format!("localhost/{ns}/app:current"), format!("localhost/{ns}/kept:1")]);
    assert!(owned_refs("ducky-fx-1-0-dead", &listing).iter().all(|r| !r.contains(ns.as_str())), "a stale run's cleanup never takes ours");
    assert!(owned_refs(ns, "").is_empty());
    // The canary scan finds a planted file and nothing in a clean folder.
    std::fs::write(run.root.join("data").join("leak.log"), format!("x {ns}-canary y")).unwrap();
    assert_eq!(files_holding(&run.root, &format!("{ns}-canary")), [run.root.join("data").join("leak.log")]);
    assert!(files_holding(&run.root, "ducky-canary-not-here").is_empty());
}

#[test]
fn images_driver_defaults_to_ducky() {
    assert_eq!(driver_from(None), Driver::Ducky);
    assert_eq!(driver_from(Some("")), Driver::Ducky);
    assert_eq!(driver_from(Some("  ")), Driver::Ducky);
    assert_eq!(driver_from(Some("podman")), Driver::Engine("podman".into()));
    assert_eq!(driver_from(Some(" docker ")), Driver::Engine("docker".into()));
    assert!(option_env!("CARGO_BIN_EXE_Ducky-Backend").is_some(), "cargo builds Ducky-Backend for this test crate");
}

#[test]
fn images_unknown_tool_reads_as_broken() {
    let said = |t: &str| json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": t}]}});
    let unknown = Reply::from_rpc("sandbox_nope", &said("Unknown tool: sandbox_nope"));
    assert_eq!(unknown.answer, Answer::Broken);
    assert!(std::panic::catch_unwind(move || unknown.refused()).is_err(), "a broken call is never taken for a refusal");
    assert_eq!(Reply::from_rpc("x", &json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "Method not found"}})).answer, Answer::Broken);
    assert_eq!(Reply::from_rpc("x", &json!({"id": 1})).answer, Answer::Broken);
    assert_eq!(Reply::from_rpc("x", &said(r#"{"ok": false, "error": "no"}"#)).answer, Answer::Refused);
    assert_eq!(Reply::from_rpc("x", &json!({"result": {"isError": true, "content": [{"text": "bad"}]}})).answer, Answer::Refused);
    assert_eq!(Reply::from_rpc("x", &said(r#"{"ok": true, "output": "42", "exit_code": 0}"#)).output(), "42");

    let panel = |status, body: Value| Reply::from_panel("sandbox_m", status, &body).answer;
    assert_eq!(panel(404, json!({"ok": false, "error": "method not allowed"})), Answer::Broken);
    assert_eq!(panel(200, json!({"ok": true, "result": {"ok": false, "code": "unsupported", "error": "not yet"}})), Answer::Broken);
    assert_eq!(panel(200, json!({"ok": true, "result": {"ok": false, "code": "invalid", "error": "no"}})), Answer::Refused);
    assert_eq!(panel(200, json!({"ok": false, "error": "no"})), Answer::Refused);
    assert_eq!(panel(200, json!({"ok": true, "result": {"ok": true}})), Answer::Ok);
    assert_eq!(panel(500, Value::Null), Answer::Broken);

    // A backend that isn't there is broken, naming the call.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let gone = Chat { port: closed, session: "s".into(), conv: "c".into() }.call("sandbox_open", json!({}), Duration::from_secs(2));
    assert_eq!(gone.answer, Answer::Broken);
    assert!(gone.text.contains("/mcp"), "{}", gone.text);
    let refusal = Reply { tool: "t".into(), answer: Answer::Ok, text: String::new(), value: json!({"exit_code": 1}) };
    assert_eq!(refusal.not_done().answer, Answer::Ok, "a non-zero exit is not done");
}

// ---- live cases: the final test phase only ----------------------------------------------

#[test]
#[ignore = "live: Ducky's backend and image VM, or DUCKY_FIXTURE_ENGINE"]
fn images_live_registry_refusals_leave_no_image_and_no_canary() {
    let case = "images_live_registry_refusals_leave_no_image_and_no_canary";
    crate::known::guard(&format!("image::{case}"), || match driver() {
        Driver::Ducky => ducky_registry(case),
        Driver::Engine(bin) => engine_registry(case, &bin),
    });
}

#[test]
#[ignore = "live: Ducky's backend and image VM, or DUCKY_FIXTURE_ENGINE, and the network"]
fn images_live_public_pinned_pull_runs_offline() {
    let case = "images_live_public_pinned_pull_runs_offline";
    match driver() {
        Driver::Ducky => ducky_public(case),
        Driver::Engine(bin) => engine_public(case, &bin),
    }
}

#[test]
#[ignore = "live: Ducky's backend and image VM, or DUCKY_FIXTURE_ENGINE"]
fn images_live_build_cache_change_and_no_cache() {
    let case = "images_live_build_cache_change_and_no_cache";
    match driver() {
        Driver::Ducky => ducky_build_cache(case),
        Driver::Engine(bin) => engine_build_cache(case, &bin),
    }
}

#[test]
#[ignore = "live: Ducky's backend and image VM, or DUCKY_FIXTURE_ENGINE"]
fn images_live_failed_and_cancelled_builds_keep_last_good() {
    let case = "images_live_failed_and_cancelled_builds_keep_last_good";
    match driver() {
        Driver::Ducky => ducky_failed_and_cancelled(case),
        Driver::Engine(bin) => engine_failed_and_cancelled(case, &bin),
    }
}

#[test]
#[ignore = "live: Ducky's backend and image VM, or DUCKY_FIXTURE_ENGINE"]
fn images_live_archive_round_trip_runs_without_network() {
    let case = "images_live_archive_round_trip_runs_without_network";
    crate::known::guard(&format!("image::{case}"), || match driver() {
        Driver::Ducky => ducky_round_trip(case),
        Driver::Engine(bin) => engine_round_trip(case, &bin),
    });
}

#[test]
#[ignore = "live: Ducky's backend and image VM, or DUCKY_FIXTURE_ENGINE"]
fn images_live_damaged_archive_never_replaces_working_tag() {
    let case = "images_live_damaged_archive_never_replaces_working_tag";
    crate::known::guard(&format!("image::{case}"), || match driver() {
        Driver::Ducky => ducky_damaged(case),
        Driver::Engine(bin) => engine_damaged(case, &bin),
    });
}

#[test]
#[ignore = "live: Ducky's backend and image VM, or DUCKY_FIXTURE_ENGINE"]
fn images_live_inspect_shared_layers_and_rollback_tag() {
    let case = "images_live_inspect_shared_layers_and_rollback_tag";
    match driver() {
        Driver::Ducky => ducky_rollback(case),
        Driver::Engine(bin) => engine_rollback(case, &bin),
    }
}

#[test]
#[ignore = "live: Ducky's backend and image VM"]
fn images_live_interrupt_before_reply_then_restart_keeps_one_outcome() {
    let case = "images_live_interrupt_before_reply_then_restart_keeps_one_outcome";
    match driver() {
        Driver::Ducky => ducky_interrupt_and_restart(case),
        Driver::Engine(_) => skip(case, "only Ducky has a backend to restart: unset DUCKY_FIXTURE_ENGINE"),
    }
}

#[test]
#[ignore = "live: Ducky's backend and image VM"]
fn images_live_preview_matches_what_runs() {
    let case = "images_live_preview_matches_what_runs";
    match driver() {
        Driver::Ducky => ducky_preview(case),
        Driver::Engine(_) => skip(case, "the preview is Ducky's: unset DUCKY_FIXTURE_ENGINE"),
    }
}

#[test]
#[ignore = "live: Ducky's backend and image VM"]
fn images_live_build_history_is_bounded() {
    let case = "images_live_build_history_is_bounded";
    match driver() {
        Driver::Ducky => ducky_history_bounded(case),
        Driver::Engine(_) => skip(case, "build history is Ducky's: unset DUCKY_FIXTURE_ENGINE"),
    }
}

#[test]
#[ignore = "live: Ducky's backend and image VM"]
fn images_live_build_cancel_from_the_tab_keeps_last_good() {
    let case = "images_live_build_cancel_from_the_tab_keeps_last_good";
    match driver() {
        Driver::Ducky => ducky_tab_cancel(case),
        Driver::Engine(_) => skip(case, "the Sandbox tab is Ducky's: unset DUCKY_FIXTURE_ENGINE"),
    }
}

// ---- the cases through Ducky ------------------------------------------------------------

/// S7.18: a private registry's grant is one project's, scoped, and stops when it expires or
/// is revoked; Ducky never hands a credential to an answer, a log or a file.
fn ducky_registry(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(a) = d.sandbox(case, "a") else { return };
    let Some(b) = d.sandbox(case, "b") else { return };
    let reg = Registry::start();
    let registry = format!("127.0.0.1:{}", reg.port);
    let canary = format!("ducky-canary-{}", d.run.ns);
    reg.grant(Grant { token: canary.clone(), owner: "alice".into(), repo: "alice/app".into(), expires: SystemTime::now() + LONG, revoked: false });
    let connected = d.connect_registry(&a, &registry, "alice", &canary).ok();
    let mut said = vec![connected.text.clone()];
    let image = format!("{registry}/alice/app:1");
    let pull = |d: &Ducky, sb: &Sandbox, image: &str| d.call(sb, "sandbox_run", json!({"command": "true", "image": image, "timeout_s": 300}), UP);
    let since = |n: usize| reg.log()[n..].to_vec();

    // Granted: Ducky presents a's grant for a's project. The fixture registry serves no real
    // image, so the run itself still fails after the grant was accepted.
    let n = reg.log().len();
    let granted = pull(&d, &a, &image).not_done();
    said.push(granted.text.clone());
    let seen = since(n);
    if seen.is_empty() {
        skip(case, "Ducky's pulls can't reach this PC's loopback, so the registry never saw them: boundaries unproven here");
        return;
    }
    assert!(seen.iter().any(|l| l.starts_with("200 /v2/alice/app/manifests/")), "Ducky didn't present a's grant for a's own image: {seen:?}");

    // Cross-owner: chat b's project has no grant, and a's is never lent to it.
    let n = reg.log().len();
    said.push(pull(&d, &b, &image).not_done().text);
    assert!(since(n).iter().all(|l| l.contains("auth=no") || !l.starts_with("200")), "b borrowed a's grant: {:?}", since(n));

    // Outside its scope: the same grant never opens another repository.
    let n = reg.log().len();
    said.push(pull(&d, &a, &format!("{registry}/alice/other:1")).not_done().text);
    assert!(!since(n).iter().any(|l| l.starts_with("200 /v2/alice/other")), "{:?}", since(n));

    // Expired at the registry: refused with a reason, nothing pulled.
    reg.set_expired(&canary, true);
    let n = reg.log().len();
    said.push(pull(&d, &a, &image).not_done().text);
    assert!(!since(n).iter().any(|l| l.starts_with("200 /v2/")), "an expired grant was served: {:?}", since(n));
    reg.set_expired(&canary, false);

    // Revoked in Ducky: the next pull carries no credential at all.
    said.push(d.revoke_registry(&a.conv, &registry).ok().text);
    let n = reg.log().len();
    said.push(pull(&d, &a, &image).not_done().text);
    assert!(since(n).iter().all(|l| l.contains("auth=no")), "a revoked grant was still sent: {:?}", since(n));
    let preview = d.panel("sandbox_image_preview", json!({"ref": image, "project": a.conv})).ok();
    assert_ne!(preview.value["preview"]["cached"], true, "a refused image is in the store: {}", preview.text);
    said.push(preview.text);

    // The canary: in no answer, no registry log line, no file of this run, no record.
    d.run.note("responses", "registry", json!(said));
    let record = std::fs::read_to_string(d.run.save()).unwrap();
    assert!(!said.iter().any(|s| s.contains(&canary)), "an answer carried the credential");
    assert!(!reg.log().iter().any(|l| l.contains(&canary)), "the registry log holds the credential");
    assert!(!record.contains(&canary), "record.json holds the credential");
    let mut leaks = files_holding(&d.run.root, &canary);
    leaks.extend(files_holding(&d.app_data(), &canary));
    assert!(leaks.is_empty(), "the credential is in plain text in: {leaks:?}");
}

/// S7.1, S7.11, S7.18: a pinned public image runs on this PC's platform, a short name finds
/// the same image, and an image for the other architecture never runs.
fn ducky_public(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(sb) = d.sandbox(case, "public") else { return };
    let lock = lock();
    let native = native_platform().unwrap();
    let full = d.base();
    let run = |image: &str| d.call(&sb, "sandbox_run", json!({"command": "python3 -c 'print(6 * 7)'", "image": image, "timeout_s": 1800}), UP);
    let pulled = run(&full).ok();
    assert_eq!(pulled.output(), "42", "{}", pulled.text);
    let id = pulled.value["image_id"].as_str().unwrap_or_default().to_string();
    assert!(!id.is_empty(), "the run named no image id: {}", pulled.text);
    let short = full.trim_start_matches("docker.io/").trim_start_matches("library/");
    let by_short = run(short).ok();
    assert_eq!(by_short.value["image_id"].as_str(), Some(id.as_str()), "the short name {short} found another image");
    let foreign = pinned(&lock, "PYTHON_IMAGE", Some(other_platform(native))).unwrap();
    let other = run(&foreign).not_done();
    assert_ne!(other.output(), "42", "an image for {} ran on {native}", other_platform(native));
    d.run.note("digests", "PYTHON_IMAGE", json!({"ref": full, "image_id": id}));
    d.run.save();
}

/// S7.2, S7.21: the same inputs come from cache, one changed input is named and rebuilt, a
/// no-cache retry is asked for and recorded.
fn ducky_build_cache(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(sb) = d.sandbox(case, "cache") else { return };
    let ctx = d.context(&sb, "app", "one", None);
    let first = d.build(&sb, &ctx, "app:current", json!({})).ok();
    let image = Ducky::image_of(&first);
    let (one, id1) = d.content(&sb, &image);
    assert_eq!(one, "one");
    let again = d.build(&sb, &ctx, "app:current", json!({})).ok();
    assert_eq!(again.value["changes"], json!([]), "nothing changed: {}", again.text);
    if let Some(cache) = again.value["cache"].as_object() {
        assert_eq!(cache["built"], 0, "the same inputs built again: {}", again.text);
    }
    std::fs::write(Path::new(&ctx).join("input.txt"), "two").unwrap();
    let changed = d.build(&sb, &ctx, "app:current", json!({})).ok();
    let named = changed.value["changes"].as_array().cloned().unwrap_or_default();
    assert!(named.iter().any(|c| c.as_str().is_some_and(|c| c.contains("input.txt"))), "the changed input isn't named: {}", changed.text);
    let (two, id2) = d.content(&sb, &image);
    assert_eq!(two, "two");
    assert_ne!(id1, id2);
    d.build(&sb, &ctx, "app:current", json!({"no_cache": true})).ok();
    assert_eq!(d.content(&sb, &image).0, "two", "a no-cache retry builds the same content");
    let history = d.history(&sb);
    assert_eq!(history.len(), 4, "every build is recorded: {history:?}");
    assert!(history.iter().all(|r| r["result"] == "succeeded"));
    assert_eq!(history[3]["no_cache"], true);
}

/// S7.2, S7.21 (the plan's example): a failed and a cancelled build keep the last good image
/// under its tag, and the retry succeeds.
fn ducky_failed_and_cancelled(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(sb) = d.sandbox(case, "lastgood") else { return };
    let good_ctx = d.context(&sb, "good", "good", None);
    let image = Ducky::image_of(&d.build(&sb, &good_ctx, "app:current", json!({})).ok());
    let good = d.content(&sb, &image);
    assert_eq!(good.0, "good");

    let bad = d.context(&sb, "bad", "bad", Some(r#"RUN ["python3", "-c", "raise SystemExit(3)"]"#));
    let failed = d.build(&sb, &bad, "app:current", json!({})).refused();
    assert!(failed.text.contains("failed"), "{}", failed.text);
    assert_eq!(d.content(&sb, &image), good, "a failed build leaves the tag on the last good image");

    let slow = d.context(&sb, "slow", "slow", Some(r#"RUN ["python3", "-c", "import time; time.sleep(300)"]"#));
    d.build(&sb, &slow, "app:current", json!({"timeout_s": 20})).refused();
    let last = d.history(&sb).last().cloned().unwrap_or_default();
    assert!(["cancelled", "failed"].contains(&last["result"].as_str().unwrap_or_default()), "the stopped build: {last}");
    assert_eq!(d.content(&sb, &image), good, "a stopped build leaves the tag on the last good image");

    d.build(&sb, &good_ctx, "app:current", json!({})).ok();
    assert_eq!(d.content(&sb, &image).0, "good", "the retry of the last good inputs works");
    std::fs::write(Path::new(&bad).join("Dockerfile"), format!("FROM {}\nCOPY input.txt /app/input.txt\n", d.base())).unwrap();
    std::fs::write(Path::new(&bad).join("input.txt"), "fixed").unwrap();
    let fixed = d.build(&sb, &bad, "app:current", json!({})).ok();
    assert_eq!(d.content(&sb, &image).0, "fixed");
    let rollback = fixed.value["previous_image"].as_str().unwrap_or_else(|| panic!("no rollback image named: {}", fixed.text)).to_string();
    assert_eq!(d.content(&sb, &rollback).0, "good", "the rollback image still runs");
}

/// S7.19: an exported image comes back from its archive with its identity, after the store
/// lost it.
fn ducky_round_trip(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(sb) = d.sandbox(case, "export") else { return };
    let ctx = d.context(&sb, "export", "exported", None);
    let image = Ducky::image_of(&d.build(&sb, &ctx, "app:export", json!({})).ok());
    let (out, id) = d.content(&sb, &image);
    assert_eq!(out, "exported");
    let file = d.run.root.join("app.tar");
    let done = d.transfer(&sb, json!({"direction": "export", "ref": image, "host_path": file})).unwrap_or_else(|r| panic!("export refused: {}", r.text));
    assert!(succeeded(&done), "export: {done}");
    let bytes = std::fs::read(&file).unwrap_or_else(|e| panic!("the export wrote no archive at {}: {e}", file.display()));
    let sum = sha(&bytes);
    assert_eq!(verify_archive(&bytes, &sum), Ok(()));

    d.panel("sandbox_image_remove", json!({"id": id, "force": true})).ok();
    d.call(&sb, "sandbox_run", json!({"command": "cat /app/input.txt", "image": image, "timeout_s": 300}), UP).not_done();
    let done = d.transfer(&sb, json!({"direction": "import", "host_path": file, "index": 0})).unwrap_or_else(|r| panic!("import refused: {}", r.text));
    assert!(succeeded(&done), "import: {done}");
    assert_eq!(d.content(&sb, &image), (out, id), "the imported image is the exported one");
    d.run.note("digests", "export", json!({"image": image, "archive": sum}));
    d.run.save();
}

/// S7.19 (the plan's example): a damaged, cut-off or foreign archive never replaces the
/// working image; the good archive does, so the check could fail.
fn ducky_damaged(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(sb) = d.sandbox(case, "damaged") else { return };
    let ctx = d.context(&sb, "app", "replacement", None);
    let image = Ducky::image_of(&d.build(&sb, &ctx, "app:current", json!({})).ok());
    let archive = d.run.root.join("replacement.tar");
    let exported = d.transfer(&sb, json!({"direction": "export", "ref": image, "host_path": archive})).unwrap_or_else(|r| panic!("export refused: {}", r.text));
    assert!(succeeded(&exported), "export: {exported}");
    std::fs::write(Path::new(&ctx).join("input.txt"), "working").unwrap();
    d.build(&sb, &ctx, "app:current", json!({})).ok();
    let working = d.content(&sb, &image);
    assert_eq!(working.0, "working");

    let good = std::fs::read(&archive).unwrap();
    for (name, bytes, want) in damaged(&good) {
        assert!(verify_archive(&bytes, &want).is_err(), "{name}");
        let path = d.run.root.join(format!("{name}.tar"));
        std::fs::write(&path, &bytes).unwrap();
        match d.transfer(&sb, json!({"direction": "import", "host_path": path, "index": 0})) {
            Err(refused) => drop(refused.refused()),
            Ok(job) => assert!(!succeeded(&job), "{name}: Ducky imported a damaged archive: {job}"),
        }
        assert_eq!(d.content(&sb, &image), working, "{name}: the working tag still names the working image");
    }
    let done = d.transfer(&sb, json!({"direction": "import", "host_path": archive, "index": 0})).unwrap_or_else(|r| panic!("import refused: {}", r.text));
    assert!(succeeded(&done), "the good archive: {done}");
    // An import never overwrites a tag: the good archive comes back as the exported image under
    // a fresh name of the chat's own (`<tag>-imported-N`), and the working tag is untouched.
    let got = outcome(&done);
    assert_eq!(got["id"], outcome(&exported)["id"], "the good archive brings back the exported image: {got}");
    let name = got["name"].as_str().unwrap_or_default();
    let fresh = name.strip_prefix(image.as_str()).and_then(|rest| rest.strip_prefix("-imported-")).is_some_and(|n| n.parse::<u32>().is_ok());
    assert!(fresh, "the import took a fresh name beside {image}: {got}");
    assert_eq!(d.content(&sb, &image), working, "the import moved no tag");
}

/// What a finished transfer job printed (`image_archive::run_transfer`'s JSON).
fn outcome(job: &Value) -> Value {
    serde_json::from_str(job["outcome"]["stdout"].as_str().unwrap_or_default()).unwrap_or_default()
}

/// S7.3, S7.17, S7.21: a rebuild keeps the previous image as its rollback tag, cleanup of
/// another image leaves it, and the preview inspects what is in the store.
fn ducky_rollback(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(sb) = d.sandbox(case, "rollback") else { return };
    let ctx = d.context(&sb, "app", "v1", None);
    let image = Ducky::image_of(&d.build(&sb, &ctx, "app:current", json!({})).ok());
    let v1 = d.content(&sb, &image);
    std::fs::write(Path::new(&ctx).join("input.txt"), "v2").unwrap();
    let rebuilt = d.build(&sb, &ctx, "app:current", json!({})).ok();
    let rollback = rebuilt.value["previous_image"].as_str().unwrap_or_else(|| panic!("no rollback image named: {}", rebuilt.text)).to_string();
    assert_eq!(d.content(&sb, &rollback), v1, "the rollback tag holds the previous image");
    assert_eq!(d.history(&sb).last().unwrap()["rollback"].as_str(), Some(rollback.as_str()), "history keeps the rollback for cleanup");

    let other_ctx = d.context(&sb, "other", "other", None);
    let other = Ducky::image_of(&d.build(&sb, &other_ctx, "other:1", json!({})).ok());
    let (_, other_id) = d.content(&sb, &other);
    d.panel("sandbox_image_remove", json!({"id": other_id, "force": true})).ok();
    d.call(&sb, "sandbox_run", json!({"command": "cat /app/input.txt", "image": other, "timeout_s": 300}), UP).not_done();
    assert_eq!(d.content(&sb, &rollback), v1, "removing another image left the rollback");
    assert_eq!(d.content(&sb, &image).0, "v2", "and the current one");

    let inspect = |r: &str| d.panel("sandbox_image_preview", json!({"ref": r, "project": sb.conv})).ok().value["preview"].clone();
    let (current, base) = (inspect(&image), inspect(&d.base()));
    assert!(!current["image"].is_null(), "sandbox_image_preview inspects nothing (preview.image is null): {current}");
    let layers = |v: &Value| v["image"]["layers"].as_array().cloned().unwrap_or_default();
    assert!(!layers(&base).is_empty() && layers(&current).starts_with(&layers(&base)), "the built image shares the base's layers: {current} / {base}");
}

/// A build interrupted before its reply (the backend dies), then a restart: exactly one
/// recorded outcome, the last good image still serves, the retry works.
fn ducky_interrupt_and_restart(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(sb) = d.sandbox(case, "restart") else { return };
    let good_ctx = d.context(&sb, "good", "good", None);
    let image = Ducky::image_of(&d.build(&sb, &good_ctx, "app:current", json!({})).ok());
    let good = d.content(&sb, &image);
    // A length no other case has: one that ran to its end would be this one's cached layer.
    let slow = d.context(&sb, "slow", "slow", Some(r#"RUN ["python3", "-c", "import time; time.sleep(302)"]"#));
    let (chat, args) = (d.chat(&sb), json!({"context": slow, "tag": "app:current", "timeout_s": 1800}));
    let waiting = std::thread::spawn(move || chat.call("sandbox_image_build", args, UP));
    let id = d.wait_running(&sb, "slow")["id"].clone();
    d.restart();
    let reply = waiting.join().unwrap();
    assert_ne!(reply.answer, Answer::Ok, "the interrupted build answered as done: {}", reply.text);

    let deadline = Instant::now() + Duration::from_secs(180);
    let record = loop {
        let records: Vec<Value> = d.history(&sb).into_iter().filter(|r| r["id"] == id).collect();
        assert_eq!(records.len(), 1, "build {id} recorded {} times", records.len());
        if records[0]["result"] != "running" {
            break records[0].clone();
        }
        assert!(Instant::now() < deadline, "build {id} still reads running 180 s after the restart: {}", records[0]);
        std::thread::sleep(Duration::from_secs(2));
    };
    assert!(["cancelled", "failed", "interrupted"].contains(&record["result"].as_str().unwrap_or_default()), "{record}");
    assert_eq!(d.content(&sb, &image), good, "the last good image still serves after the restart");
    // A started backend prunes sandboxes whose chat it has no record of, and a test chat has
    // none: the retry's inputs are written again, as the person's would still be there.
    let good_ctx = d.context(&sb, "good", "good", None);
    d.build(&sb, &good_ctx, "app:current", json!({})).ok();
    assert_eq!(d.content(&sb, &image).0, "good", "the retry works");
}

/// S7.18, S7.19: the preview names the platform, source and digest of the image that then
/// runs, and pulls nothing.
fn ducky_preview(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(sb) = d.sandbox(case, "preview") else { return };
    let lock = lock();
    let native = native_platform().unwrap();
    let preview = |r: &str| d.panel("sandbox_image_preview", json!({"ref": r, "project": sb.conv}));

    // An image no case ever runs: the data and project cases beside this one pull the web image
    // into the same store.
    let unused = pinned(&lock, "SHELLFREE_IMAGE", Some(native)).unwrap();
    let before = preview(&unused).ok();
    assert_eq!(before.value["preview"]["cached"], false, "{}", before.text);
    assert_eq!(preview(&unused).ok().value["preview"]["cached"], false, "a preview pulled the image");

    let ctx = d.context(&sb, "app", "previewed", None);
    let image = Ducky::image_of(&d.build(&sb, &ctx, "app:current", json!({})).ok());
    let (_, id) = d.content(&sb, &image);
    let built = preview(&image).ok().value["preview"].clone();
    assert_eq!(built["platform"], native, "{built}");
    assert_eq!(built["cached"], true, "{built}");
    assert_eq!(built["registry"], "local_only", "{built}");
    assert_eq!(built["digest"].as_str(), Some(id.as_str()), "the preview names another image than the one that runs: {built}");

    let base = d.base();
    let digest = lock["images"]["PYTHON_IMAGE"]["platforms"][native].as_str().unwrap();
    let pulled = preview(&base).ok().value["preview"].clone();
    assert_eq!(pulled["platform"], native, "{pulled}");
    assert!(pulled["source"].as_str().is_some_and(|s| s.contains(digest)), "the source isn't the pinned digest: {pulled}");
    let foreign = preview(&pinned(&lock, "PYTHON_IMAGE", Some(other_platform(native))).unwrap());
    // Not stored here, a foreign digest's platform is unknown until a run pulls it (the preview
    // pulls nothing): the preview must say it doesn't know, never that it runs.
    let p = &foreign.value["preview"];
    assert!(foreign.answer == Answer::Refused || p["platform_ok"] == false || p["platform_known"] == false, "an image for {} previews as runnable here: {}", other_platform(native), foreign.text);
    assert!(!built["image"].is_null(), "sandbox_image_preview inspects nothing (preview.image is null): {built}");
}

/// S7.21: history keeps every build's outcome, stage logs only for the newest
/// `KEEP_LOGS`, and stays under `KEEP_BYTES`; the tab reads it.
fn ducky_history_bounded(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(sb) = d.sandbox(case, "history") else { return };
    let ctx = d.context(&sb, "app", "v0", None);
    let builds = KEEP_LOGS + 2;
    for i in 0..builds {
        std::fs::write(Path::new(&ctx).join("input.txt"), format!("v{i}")).unwrap();
        d.build(&sb, &ctx, "app:current", json!({})).ok();
    }
    let history = d.history(&sb);
    assert_eq!(history.len(), builds, "every build is recorded");
    let ids: Vec<u64> = history.iter().filter_map(|r| r["id"].as_u64()).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]) && ids.len() == builds, "ids are unique and in order: {ids:?}");
    assert!(history.iter().all(|r| r["result"] == "succeeded" && !r["job"].as_str().unwrap_or_default().is_empty()));
    let logless = |r: &Value| r["stages"].as_array().into_iter().flatten().all(|s| s["log"].as_str().unwrap_or_default().is_empty());
    assert!(history[..builds - KEEP_LOGS].iter().all(logless), "stage logs kept past the newest {KEEP_LOGS}");
    assert!(history[..builds - 1].iter().all(|r| r["inputs"]["files"].as_object().is_none_or(|f| f.is_empty())), "per-file inputs kept on an old record");
    let size = std::fs::metadata(d.history_file(&sb)).unwrap().len();
    assert!(size <= KEEP_BYTES, "history is {size} bytes");
    let tab = d.panel("sandbox_build_history", json!({"limit": 5})).ok();
    let newest = history.last().unwrap()["job"].as_str().unwrap().to_string();
    assert!(tab.text.contains(&newest), "the tab's history misses the newest build {newest}: {}", tab.text);
}

/// The tab's cancel (the plan's example): a cancelled build answers so, is recorded
/// cancelled, leaves the last good image under its tag, and the retry succeeds.
fn ducky_tab_cancel(case: &str) {
    let Some(mut d) = Ducky::start(case) else { return };
    let Some(sb) = d.sandbox(case, "cancel") else { return };
    let good_ctx = d.context(&sb, "good", "good", None);
    let image = Ducky::image_of(&d.build(&sb, &good_ctx, "app:current", json!({})).ok());
    let good = d.content(&sb, &image);
    // A length no other case has: one that ran to its end would be this one's cached layer.
    let slow = d.context(&sb, "slow", "slow", Some(r#"RUN ["python3", "-c", "import time; time.sleep(301)"]"#));
    let (chat, args) = (d.chat(&sb), json!({"context": slow, "tag": "app:current", "timeout_s": 1800}));
    let waiting = std::thread::spawn(move || chat.call("sandbox_image_build", args, UP));
    let running = d.wait_running(&sb, "slow");
    let job = running["job"].as_str().unwrap_or_default().to_string();
    let started = Instant::now();
    d.panel("sandbox_build_cancel", json!({"job_id": job})).ok();
    let reply = waiting.join().unwrap().refused();
    assert!(started.elapsed() < Duration::from_secs(120), "the cancel took {:?}", started.elapsed());
    assert!(reply.text.contains("cancelled"), "{}", reply.text);
    let record = d.history(&sb).into_iter().find(|r| r["id"] == running["id"]).unwrap();
    assert_eq!(record["result"], "cancelled", "{record}");
    assert_eq!(d.content(&sb, &image), good, "a cancelled build keeps the last good tag");
    d.build(&sb, &good_ctx, "app:current", json!({})).ok();
    assert_eq!(d.content(&sb, &image).0, "good", "the retry succeeds");
}

// ---- the cases through an engine's CLI (the reference side) -----------------------------

fn engine_registry(case: &str, bin: &str) {
    let Some(mut e) = Engine::new(case, bin) else { return };
    let reg = Registry::start();
    let canary = format!("ducky-canary-{}", e.run.ns);
    reg.grant(Grant { token: canary.clone(), owner: "alice".into(), repo: "alice/app".into(), expires: SystemTime::now() + LONG, revoked: false });
    let tls = if e.bin.contains("podman") { vec!["--tls-verify=false"] } else { vec![] };
    for repo in ["alice/app", "bob/app"] {
        let image = format!("127.0.0.1:{}/{repo}:1", reg.port);
        let mut args = vec!["pull"];
        args.extend(&tls);
        args.push(&image);
        let out = e.attempt(&args, Duration::from_secs(120)).expect("a refusal answers, it doesn't hang");
        assert!(!out.status.success(), "{image}: pulled with no grant");
        assert!(e.id(&image).is_none(), "{image}: a refused pull left an image");
        let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
        assert!(!said.contains(&canary), "{image}: the engine echoed a credential");
        e.run.note("responses", repo, said.into());
    }
    let log = reg.log();
    if log.is_empty() {
        skip(case, "the engine runs in a VM that can't reach the host's loopback: refusals unproven here");
        return;
    }
    assert!(log.iter().any(|l| l.starts_with("401")), "the engine asked and was refused: {log:?}");
    let exported = format!("{}\n{}", log.join("\n"), std::fs::read_to_string(e.run.save()).unwrap());
    assert!(!exported.contains(&canary), "a credential reached an export");
}

fn engine_public(case: &str, bin: &str) {
    let Some(mut e) = Engine::new(case, bin) else { return };
    let lock = lock();
    let arch = e.platform.split('/').nth(1).unwrap();
    for var in lock["images"].as_object().unwrap().keys() {
        let image = pinned(&lock, var, Some(e.platform)).unwrap();
        e.ok(&["pull", "--platform", e.platform, &image]);
        let seen = e.inspect(&image);
        assert_eq!((seen["Os"].as_str(), seen["Architecture"].as_str()), (Some("linux"), Some(arch)), "{var}");
        e.run.note("digests", var, image.into());
    }
    let out = e.ok(&["run", "--rm", "--network", "none", &e.base, "python3", "-c", "print(6 * 7)"]);
    assert_eq!(out, "42", "the pinned image runs with no network");
    e.run.save();
}

fn engine_build_cache(case: &str, bin: &str) {
    let Some(mut e) = Engine::new(case, bin) else { return };
    let tag = e.tag("app:current");
    let ctx = e.context("app", "one", None);
    let first = e.build_ok(&ctx, &tag, &[]);
    let again = e.build_ok(&ctx, &tag, &[]);
    assert_eq!(first, again, "the same inputs, built again from cache, give the same image");
    std::fs::write(ctx.join("input.txt"), "two").unwrap();
    let changed = e.build_ok(&ctx, &tag, &[]);
    assert_ne!(changed, first, "one changed input makes a new image");
    assert_eq!(e.run_offline(&tag), "two");
    let fresh = e.build_ok(&ctx, &tag, &["--no-cache"]);
    assert_eq!(e.id(&tag), Some(fresh));
    assert_eq!(e.run_offline(&tag), "two", "a no-cache retry builds the same content");
    assert!(e.id(&e.tag("kept:1")) == Some(first), "the first image is still there, still ours");
}

fn engine_failed_and_cancelled(case: &str, bin: &str) {
    let Some(mut e) = Engine::new(case, bin) else { return };
    let tag = e.tag("app:current");
    let good = e.build_ok(&e.context("good", "good", None), &tag, &[]);

    let bad = e.context("bad", "bad", Some(r#"RUN ["python3", "-c", "raise SystemExit(3)"]"#));
    let out = e.build(&bad, &tag, &[], LONG).unwrap_or_else(|err| panic!("{err}"));
    assert!(!out.status.success(), "a failing step fails the build");
    assert_eq!(e.id(&tag), Some(good.clone()), "a failed build leaves the tag on the last good image");
    assert_eq!(e.run_offline(&tag), "good");

    let slow = e.context("slow", "slow", Some(r#"RUN ["python3", "-c", "import time; time.sleep(300)"]"#));
    let cut = e.build(&slow, &tag, &[], Duration::from_secs(20)).unwrap_err();
    assert!(cut.contains("timed out"), "{cut}");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(e.id(&tag), Some(good.clone()), "a cancelled build stays cancelled: the tag never moved");
    assert_eq!(e.run_offline(&tag), "good", "the old image still runs");

    // Retry: the last good inputs come back from cache, a fixed input moves the tag.
    assert_eq!(e.build_ok(&e.context("good", "good", None), &tag, &[]), good);
    let fixed = e.build_ok(&e.context("bad", "fixed", None), &tag, &[]);
    assert_ne!(fixed, good);
    assert_eq!(e.run_offline(&tag), "fixed");
    assert_eq!(e.id(&e.tag("kept:1")), Some(good), "the last good image is still kept");
}

fn engine_round_trip(case: &str, bin: &str) {
    let Some(mut e) = Engine::new(case, bin) else { return };
    let tag = e.tag("app:export");
    let id = e.build_ok(&e.context("export", "exported", None), &tag, &[]);
    let before = e.inspect(&tag);
    let archive = e.run.root.join("app.tar");
    // Only the export tag goes in the archive: drop the keeper so removing `tag` frees the image.
    e.ok(&["rmi", &e.tag("kept:1")]);
    e.ok(&["save", "-o", archive.to_str().unwrap(), &tag]);
    let bytes = std::fs::read(&archive).unwrap();
    let sum = sha(&bytes);
    assert_eq!(verify_archive(&bytes, &sum), Ok(()));
    e.ok(&["rmi", &tag]);
    assert!(e.id(&tag).is_none() && e.id(&id).is_none(), "the store no longer has it");

    e.ok(&["load", "-i", archive.to_str().unwrap()]);
    let after = e.inspect(&tag);
    for k in ["Id", "Os", "Architecture"] {
        assert_eq!(after[k], before[k], "{k} survives the round trip");
    }
    assert_eq!(after["Architecture"].as_str(), e.platform.split('/').nth(1));
    assert_eq!(after["Config"]["Entrypoint"], serde_json::from_str::<Value>(ENTRYPOINT).unwrap());
    assert_eq!(e.run_offline(&tag), "exported", "the imported image runs with no network");
    e.run.note("digests", "export", json!({"id": id, "archive": sum}));
    e.run.save();
}

fn engine_damaged(case: &str, bin: &str) {
    let Some(mut e) = Engine::new(case, bin) else { return };
    let tag = e.tag("app:current");
    // The archive carries the same tag, so a load that went through would move it.
    let replacement = e.build_ok(&e.context("replacement", "replacement", None), &tag, &[]);
    let archive = e.run.root.join("replacement.tar");
    e.ok(&["save", "-o", archive.to_str().unwrap(), &tag]);
    let working = e.build_ok(&e.context("working", "working", None), &tag, &[]);
    assert_ne!(working, replacement);

    let good = std::fs::read(&archive).unwrap();
    for (name, bytes, want) in damaged(&good) {
        assert!(verify_archive(&bytes, &want).is_err(), "{name}: import refuses it before the engine sees it");
        let path = e.run.root.join(format!("{name}.tar"));
        std::fs::write(&path, &bytes).unwrap();
        let out = e.attempt(&["load", "-i", path.to_str().unwrap()], LONG).unwrap_or_else(|err| panic!("{err}"));
        assert!(!out.status.success(), "{name}: the engine loaded a damaged archive");
        assert_eq!(e.id(&tag), Some(working.clone()), "{name}: the working tag still names the working image");
        assert_eq!(e.run_offline(&tag), "working");
    }
    // The control: the undamaged archive does move the tag, so the checks above could fail.
    e.ok(&["load", "-i", archive.to_str().unwrap()]);
    assert_eq!(e.id(&tag), Some(replacement));
}

fn engine_rollback(case: &str, bin: &str) {
    let Some(mut e) = Engine::new(case, bin) else { return };
    let (tag_a, tag_b, rollback) = (e.tag("app:a"), e.tag("app:b"), e.tag("app:rollback"));
    let a = e.build_ok(&e.context("a", "a", None), &tag_a, &[]);
    let b = e.build_ok(&e.context("b", "b", None), &tag_b, &[]);
    let layers = |v: &Value| -> Vec<Value> { v["RootFS"]["Layers"].as_array().cloned().unwrap_or_default() };
    let base = layers(&e.inspect(&e.base));
    let (la, lb) = (layers(&e.inspect(&tag_a)), layers(&e.inspect(&tag_b)));
    assert!(!base.is_empty() && la.starts_with(&base) && lb.starts_with(&base), "both images share the base layers");
    assert_ne!(la, lb, "and differ in their own");

    let seen = e.inspect(&tag_a);
    assert!(seen["Id"].as_str().is_some_and(|id| id.ends_with(a.trim_start_matches("sha256:"))));
    assert_eq!(seen["Os"], "linux");
    assert_eq!(seen["Architecture"].as_str(), e.platform.split('/').nth(1));
    assert_eq!(seen["Config"]["Entrypoint"], serde_json::from_str::<Value>(ENTRYPOINT).unwrap());

    // Partial cleanup: drop a's working tags, keep its rollback tag.
    e.ok(&["tag", &tag_a, &rollback]);
    e.ok(&["rmi", &tag_a]);
    e.ok(&["rmi", &e.tag("kept:1")]);
    assert!(e.id(&tag_a).is_none());
    assert_eq!(e.id(&rollback), Some(a), "the rollback tag holds the image");
    assert_eq!(e.run_offline(&rollback), "a");
    assert_eq!(e.id(&tag_b), Some(b), "an unrelated image is untouched");
    assert!(e.id(&e.base).is_some(), "the shared base is untouched");
}
