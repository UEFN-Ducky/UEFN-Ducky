//! The desktop test project (tests/fixtures/desktop): its pinned images, one run's owned
//! namespace, port, record and cleanup, and the preflight refusals. No container engine is
//! touched here: engine owners start the project with `Run::env()` and note what they saw.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::this_pc::SLOWER;

/// Bumped with every change to the fixture's images, sources or seed.
pub const FIXTURE_REVISION: u64 = 1;

// ---- the test backend's `/mcp` token (it never publishes; its hello line hands it over)

pub const MCP_TOKEN_HEADER: &str = "x-ducky-mcp-token";
static MCP_TOKENS: std::sync::Mutex<BTreeMap<u16, String>> = std::sync::Mutex::new(BTreeMap::new());

/// Keep the token a backend's hello on `port` gave.
pub fn remember_mcp_token(port: u16, hello: &Value) {
    if let Some(token) = hello["mcp_token"].as_str() {
        MCP_TOKENS.lock().unwrap_or_else(|e| e.into_inner()).insert(port, token.to_string());
    }
}

/// The token for the backend on `port` (empty when its hello gave none).
pub fn mcp_token(port: u16) -> String {
    MCP_TOKENS.lock().unwrap_or_else(|e| e.into_inner()).get(&port).cloned().unwrap_or_default()
}
/// Written into every run folder; cleanup removes only folders holding its own namespace.
pub const OWNER_FILE: &str = ".ducky-fixture-owner";
/// The pinned images plus the seeded volume, with room to spare.
pub const NEED_BYTES: u64 = 512 << 20;
/// Compose options a walled project may not use.
pub const UNSUPPORTED: &[&str] = &["privileged: true", "network_mode: host", "pid: host", "\"/:/"];

pub fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/desktop")
}

pub fn read(rel: &str) -> String {
    // A Windows checkout may hold the fixture with CRLF; the engines and checks see LF.
    std::fs::read_to_string(dir().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}")).replace("\r\n", "\n")
}

pub fn json_file(rel: &str) -> Value {
    serde_json::from_str(&read(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

pub fn lock() -> Value {
    json_file("images.lock.json")
}

/// The lockfile's own hash: the results say which pins a run used.
pub fn lock_hash() -> String {
    format!("sha256:{:x}", Sha256::digest(read("images.lock.json").replace("\r\n", "\n")))
}

/// The engine a live run drives (`DUCKY_FIXTURE_ENGINE`), or `none` for the plain run.
pub fn engine_tag() -> String {
    std::env::var("DUCKY_FIXTURE_ENGINE").unwrap_or_else(|_| "none".into())
}

// ---- is there an engine? (asked before a live case's first engine call)

/// The walls cases' variable: set, this PC must have an engine, and a live case that finds
/// none fails instead of saying unsupported.
pub const REQUIRE_ENGINE: &str = "WALLS_LIVE_REQUIRE_VM";
/// One engine question (`sandbox_open` on an open sandbox). The product sets it no limit, and
/// asked right after the VM came up (`vm_up_once`) it waits on that machine: on the Intel
/// Mac's 1-CPU VM all 16 data cases ended at 30 s ("no answer within 30 s"), so a slow answer
/// is waited for; one that never comes still fails, named.
/// Never `sandbox_status`: that is a panel method, and `/mcp` hands unknown names to the
/// Python tool server, which a bare backend (CI) does not have (`server::DOWN`).
pub const STATUS: Duration = Duration::from_secs(5 * 60 * SLOWER);

pub fn engine_required() -> bool {
    std::env::var_os(REQUIRE_ENGINE).is_some()
}

#[derive(Debug, PartialEq)]
pub enum EngineState {
    Ready,
    /// Ducky is still setting its engine up: ask again.
    SettingUp(String),
    /// No engine on this PC, with the product's reason.
    Missing(String),
}

/// Reads the product's `sandbox_open` answer: `images`, `images_why`, `box`.
pub fn engine_state(status: &Value) -> EngineState {
    if status["images"] == true {
        return EngineState::Ready;
    }
    let why = status["images_why"].as_str().filter(|w| !w.trim().is_empty()).unwrap_or("the status answer has no `images`").to_string();
    if status["box"] == "setting_up" || why.to_ascii_lowercase().contains("setting up") {
        EngineState::SettingUp(why)
    } else {
        EngineState::Missing(why)
    }
}

/// Asks `status` (the agent tool `sandbox_open`) whether an engine is ready, waiting up to
/// `wait` while it is being set up. `Ok(None)`: ready, the case goes on. `Ok(Some(why))`: none
/// here and none required: say [`unsupported`] and return. `Err`: the failure (an engine is
/// required, the status call broke, or set-up never ended).
pub fn engine_gate(required: bool, mut status: impl FnMut() -> Result<Value, String>, wait: Duration) -> Result<Option<String>, String> {
    let deadline = Instant::now() + wait;
    loop {
        match engine_state(&status().map_err(|e| format!("sandbox_open: {e}"))?) {
            EngineState::Ready => return Ok(None),
            EngineState::SettingUp(_) if Instant::now() < deadline => std::thread::sleep(wait.min(Duration::from_secs(10))),
            EngineState::SettingUp(why) => return Err(format!("Ducky's engine was still setting up after {} s: {why}", wait.as_secs())),
            EngineState::Missing(why) if required => return Err(format!("{REQUIRE_ENGINE} is set and no engine is ready: {why}")),
            EngineState::Missing(why) => return Ok(Some(why)),
        }
    }
}

/// The line a live case prints when this PC has no engine and none is required.
pub fn unsupported_line(case: &str, why: &str) -> String {
    format!("{case} ... unsupported here: {why}")
}

pub fn unsupported(case: &str, why: &str) {
    eprintln!("{}", unsupported_line(case, why));
}

/// A prepared data folder (`WALLS_LIVE_DATA`, shared with `walls_live`, whose
/// `setup_vm_on_a_fresh_machine` sets its VM up once): an absolute folder that exists. A
/// person's own data folder stops the run.
pub fn shared_data() -> Option<PathBuf> {
    crate::vm_teardown::live_data()
}

/// A test backend's LOCALAPPDATA: the prepared folder when there is one, else the case's `own`.
pub fn local_data(shared: Option<PathBuf>, own: PathBuf) -> PathBuf {
    shared.unwrap_or(own)
}

/// Ducky's Linux VM brought up as the Sandbox tab's click does (`start`: the panel method
/// `sandbox_vm_start`; the first time it downloads and sets up, about 6 minutes). A
/// `setting_up` answer is asked again every `pause` until `limit`; any other refusal is the why.
/// How long a live case waits for Ducky's VM to come up: a first set-up takes about 345 s.
pub const VM_UP: Duration = Duration::from_secs(10 * 60 * SLOWER);

/// Whether a `sandbox_vm_start` answer means the VM is still on its way: setting up, or the
/// backend's 30 s route limit (`guard.rs`) answered while the set-up goes on (the panel runs it
/// on its own thread, so a dropped call does not stop it).
pub fn vm_still_coming(answer: &Value) -> bool {
    answer["code"] == "setting_up" || answer["error"].as_str().is_some_and(|e| e.starts_with("timed out after "))
}

pub fn bring_up_vm(mut start: impl FnMut() -> Result<Value, String>, limit: Duration, pause: Duration) -> Result<(), String> {
    let deadline = Instant::now() + limit;
    loop {
        let answer = match start() {
            Ok(answer) => answer,
            // The 30 s route limit can also come back as the call's error (`panel_call` on an
            // HTTP error status): the set-up goes on, so it is "still coming", as the Ok form.
            Err(e) if e.contains("timed out after ") => json!({"ok": false, "error": e[e.find("timed out after ").unwrap_or(0)..]}),
            Err(e) => return Err(format!("sandbox_vm_start: {e}")),
        };
        if answer["ok"] == true {
            return Ok(());
        }
        let why = answer["error"].as_str().unwrap_or("no reason given").to_string();
        if !vm_still_coming(&answer) || Instant::now() >= deadline {
            return Err(format!("Ducky's Linux VM did not come up: {why}"));
        }
        std::thread::sleep(pause);
    }
}

/// Once per test run, this run's own backend brings the VM up (`sandbox_vm_start`, waiting as
/// [`bring_up_vm`]). A VM another process set up (CI's `walls_live` set-up step runs in its own
/// process and data folder) has that process's sandboxes folder at `/ducky/data`: a run here
/// then failed `statfs /ducky/data/<sandbox>/work`, and an image a build here had just
/// verified was "not on this PC". The start mounts this backend's folder and writes this data
/// folder's machine files. Once is enough with a prepared data folder (`WALLS_LIVE_DATA`),
/// which every case's backend shares; without one each case has its own folder and starts it.
pub fn vm_up_once(start: impl FnMut() -> Result<Value, String>) -> Result<(), String> {
    static HERE: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    if shared_data().is_none() {
        return bring_up_vm(start, VM_UP, Duration::from_secs(10));
    }
    once(&HERE, start)
}

/// On a shared data root (`WALLS_LIVE_DATA`) every live case of every file runs on one VM, and a
/// case that removes the VM (`--remove-sandbox-vm`) is rightly refused while the others' work
/// runs on it ("Sandbox work is running (12 running …)", fixtures-x64): it takes the VM alone,
/// each other live case shares it for as long as it runs. One share a case: a second one beside
/// a waiting removal would wait for it forever.
static ONE_VM: std::sync::RwLock<()> = std::sync::RwLock::new(());

pub enum VmShare {
    Alone(#[allow(dead_code)] std::sync::RwLockWriteGuard<'static, ()>),
    Shared(#[allow(dead_code)] std::sync::RwLockReadGuard<'static, ()>),
}

pub fn vm_shared() -> VmShare {
    VmShare::Shared(ONE_VM.read().unwrap_or_else(|p| p.into_inner()))
}

pub fn vm_alone() -> VmShare {
    VmShare::Alone(ONE_VM.write().unwrap_or_else(|p| p.into_inner()))
}

#[test]
fn a_case_that_removes_the_vm_waits_for_every_case_on_it_and_they_for_it() {
    let shared = vm_shared();
    assert!(ONE_VM.try_write().is_err(), "the VM's removal waits for a case on it");
    drop(shared);
    let alone = vm_alone();
    assert!(ONE_VM.try_read().is_err(), "a case on the VM waits for its removal");
    drop(alone);
}

/// [`vm_up_once`] over its cell: the first caller brings the VM up, the others wait for and
/// get the same answer, never a second start.
fn once(cell: &std::sync::OnceLock<Result<(), String>>, start: impl FnMut() -> Result<Value, String>) -> Result<(), String> {
    cell.get_or_init(|| bring_up_vm(start, VM_UP, Duration::from_secs(10))).clone()
}

#[test]
fn the_vm_is_brought_up_once_per_run() {
    let cell = std::sync::OnceLock::new();
    let mut asked = 0;
    assert_eq!(once(&cell, || { asked += 1; Ok(json!({"ok": true})) }), Ok(()));
    assert_eq!(once(&cell, || panic!("a second case never starts it again")), Ok(()));
    assert_eq!(asked, 1);
    // A refusal is kept too: every later case reads the same reason, none retries.
    let refused = std::sync::OnceLock::new();
    let why = once(&refused, || Ok(json!({"ok": false, "code": "unsupported", "error": "no WSL"}))).unwrap_err();
    assert!(why.ends_with("no WSL"), "{why}");
    assert_eq!(once(&refused, || panic!("not asked again")), Err(why));
}

#[test]
fn a_prepared_data_folder_wins_over_the_cases_own() {
    let own = PathBuf::from("/run/ducky/local");
    assert_eq!(local_data(None, own.clone()), own);
    assert_eq!(local_data(Some(PathBuf::from("/prepared")), own), PathBuf::from("/prepared"));
}

#[test]
fn the_vm_comes_up_or_says_why() {
    let no_wait = Duration::ZERO;
    assert_eq!(bring_up_vm(|| Ok(json!({"ok": true})), no_wait, no_wait), Ok(()));
    // Still setting up: asked again until it is up.
    let mut answers = vec![json!({"ok": true}), json!({"ok": false, "code": "setting_up", "error": "downloading"})];
    assert_eq!(bring_up_vm(|| Ok(answers.pop().unwrap()), Duration::from_secs(60), no_wait), Ok(()));
    assert!(answers.is_empty(), "asked twice");
    // A PC that can't run it: its reason, asked once.
    let mut asked = 0;
    let why = bring_up_vm(|| { asked += 1; Ok(json!({"ok": false, "code": "unsupported", "error": "This PC needs WSL"})) }, Duration::from_secs(60), no_wait);
    assert_eq!((why, asked), (Err("Ducky's Linux VM did not come up: This PC needs WSL".to_string()), 1));
    // Setting up past the limit, and a broken call, are failures with their words.
    assert!(bring_up_vm(|| Ok(json!({"ok": false, "code": "setting_up", "error": "still"})), no_wait, no_wait).unwrap_err().ends_with("still"));
    assert_eq!(bring_up_vm(|| Err("HTTP 500".into()), no_wait, no_wait), Err("sandbox_vm_start: HTTP 500".to_string()));
    // The backend's 30 s route limit ended a call while the set-up goes on: asked again.
    let cut = json!({"ok": false, "error": "timed out after 30000 ms", "path": "/__panel_api/sandbox_vm_start"});
    let mut answers = vec![json!({"ok": true}), cut.clone()];
    assert_eq!(bring_up_vm(|| Ok(answers.pop().unwrap()), VM_UP, no_wait), Ok(()));
    assert!(answers.is_empty(), "asked again after the cut call");
    assert!(bring_up_vm(|| Ok(cut.clone()), no_wait, no_wait).unwrap_err().ends_with("timed out after 30000 ms"));
    assert!(!vm_still_coming(&json!({"ok": false, "code": "unsupported", "error": "This PC needs WSL"})));
    // The same cut as the call's error (S9.26): asked again, not given up.
    let mut answers: Vec<Result<Value, String>> = vec![Ok(json!({"ok": true})), Err("HTTP 504: timed out after 30000 ms".into())];
    assert_eq!(bring_up_vm(|| answers.pop().unwrap(), VM_UP, no_wait), Ok(()));
    assert!(answers.is_empty(), "asked again after the cut call");
    let why = bring_up_vm(|| Err("HTTP 504: timed out after 30000 ms".into()), no_wait, no_wait).unwrap_err();
    assert!(why.ends_with("timed out after 30000 ms"), "past the limit it fails with its words: {why}");
}

/// A transport error in words (as `walls_live`'s `why`). A read that ran out of time is
/// `WouldBlock` on unix and `TimedOut` on Windows (os error 10060): both only mean nothing
/// came back within `limit`.
pub fn why(error: &std::io::Error, limit: Duration, what: &str) -> String {
    if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) {
        format!("no answer within {} s ({what})", limit.as_secs())
    } else {
        format!("{what}: {error}")
    }
}

/// What an MCP message asks for: `tool <name>` for a tool call, else its method.
pub fn asked(msg: &Value) -> String {
    match msg["params"]["name"].as_str() {
        Some(tool) => format!("tool {tool}"),
        None => format!("method {}", msg["method"].as_str().unwrap_or("?")),
    }
}

// ---- the person's side of a test backend: paths, Allow everything, no card left open

/// `rel` (inside the sandbox's `work` folder) as Ducky's tools read a path: from the sandbox
/// folder, so with the work folder's own name in front (`work/fx/compose.yaml`).
pub fn sandbox_rel(work: &Path, rel: &str) -> String {
    let folder = work.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| "work".into());
    format!("{folder}/{rel}")
}

/// One call of the window's panel API on the test backend, as the person's window makes it
/// (`app_data`: the backend's UEFN-Ducky data folder, which holds the local secret): the
/// method's reply.
pub fn panel_call(port: u16, app_data: &Path, method: &str, args: &Value, limit: Duration) -> Result<Value, String> {
    use std::io::{Read, Write};
    let what = format!("panel method {method}");
    let said = |e: std::io::Error| why(&e, limit, &what);
    let secret = std::fs::read_to_string(app_data.join("run").join("local_secret")).map(|s| format!("x-ducky-local-secret: {}\r\n", s.trim())).unwrap_or_default();
    let body = json!({"args": args}).to_string();
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).map_err(said)?;
    s.set_read_timeout(Some(limit)).map_err(said)?;
    // HTTP/1.0: the answer is never chunked.
    let request = format!("POST /__panel_api/{method} HTTP/1.0\r\nHost: localhost\r\nContent-Type: application/json\r\n{secret}Content-Length: {}\r\n\r\n{body}", body.len());
    s.write_all(request.as_bytes()).map_err(said)?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(said)?;
    let raw = String::from_utf8_lossy(&raw);
    let (head, body) = raw.split_once("\r\n\r\n").ok_or_else(|| format!("{method}: no HTTP head"))?;
    let answer: Value = serde_json::from_str(body).map_err(|e| format!("{method}: {e}: {} {body}", head.lines().next().unwrap_or_default()))?;
    if answer["ok"] != true {
        return Err(format!("{method}: {}", answer["error"].as_str().unwrap_or(body)));
    }
    Ok(answer["result"].clone())
}

/// The person's own "Allow everything" for a made-up chat, switched on the way their window
/// does it (as `walls_live` does). Nobody answers a card in a test: without this a tool with
/// an Allow card (a stack, an image build, a run) waits on its card until the call runs out
/// of time, and the open question then refuses the chat's later writes. What a sandbox may do
/// is unchanged: the walls hold either way.
pub fn allow_everything(port: u16, app_data: &Path, conv: &str) -> Result<(), String> {
    let out = panel_call(port, app_data, "set_agent_allow_everything", &json!({"conv_id": conv, "on": true}), Duration::from_secs(120))?;
    if out["on"] == true {
        Ok(())
    } else {
        Err(format!("set_agent_allow_everything did not switch on for {conv}: {out}"))
    }
}

/// A case's own clean-up rule: every question card its chats (`convs`) left open is cancelled,
/// so the next case never meets it, and named, so the case that left it fails
/// ([`fail_if_left`]). `panel(method, args)` is the window's call ([`panel_call`]).
pub fn close_questions(convs: &[&str], mut panel: impl FnMut(&str, Value) -> Result<Value, String>) -> Vec<String> {
    let Ok(pending) = panel("ui_rpc_pending_questions", json!({})) else { return Vec::new() };
    let mut left = Vec::new();
    for asked in pending.as_array().into_iter().flatten() {
        let conv = asked["params"]["conv_id"].as_str().unwrap_or_default();
        let Some(rid) = asked["request_id"].as_str().filter(|_| convs.contains(&conv)) else { continue };
        // The window's own Cancel: it ends the question, and its ask call is told no.
        let cancel = json!({"ok": true, "answers": {}, "skipped_all": true, "cancelled": true});
        let closed = panel("ui_rpc_respond", json!({"request_id": rid, "payload": cancel}));
        let text = [&asked["params"]["questions"][0]["prompt"], &asked["params"]["title"]].into_iter().find_map(Value::as_str).unwrap_or("a card with no text");
        left.push(format!("{conv}: {text}{}", if closed.is_ok() { "" } else { " (and it could not be cancelled)" }));
    }
    left
}

/// The failure of a case whose clean-up found cards open, or `None`.
pub fn left_open_failure(left: &[String]) -> Option<String> {
    (!left.is_empty()).then(|| format!("this case left {} question card(s) open, cancelled in its clean-up: {}", left.len(), left.join("; ")))
}

/// Fails the case that left a card open. A case that is failing already only prints it: a
/// second panic while one unwinds would end the whole run.
pub fn fail_if_left(left: &[String]) {
    if let Some(failure) = left_open_failure(left) {
        if std::thread::panicking() {
            eprintln!("{failure}");
        } else {
            panic!("{failure}");
        }
    }
}

/// How many times one case's clean-up looks at the Volumes page again after a stale remove.
pub const STALE_LOOKS: usize = 5;

/// A page load (a read) the backend cut at its 30 s (`HTTP 504`) is loaded again after a
/// pause, as a person reloads it: in the one-CPU Mac test VM a load ran past the cut for
/// minutes while the engine was busy, and an immediate reload only queued behind the first.
pub fn page_again(load: impl FnMut() -> Result<Value, String>) -> Result<Value, String> {
    page_again_after(load, std::time::Duration::from_secs(20))
}

fn page_again_after(mut load: impl FnMut() -> Result<Value, String>, pause: std::time::Duration) -> Result<Value, String> {
    let mut out = load();
    for _ in 0..8 {
        if !out.as_ref().err().is_some_and(|why| why.contains("HTTP 504")) {
            break;
        }
        std::thread::sleep(pause);
        out = load();
    }
    out
}

#[test]
fn a_cut_page_load_is_loaded_again_and_any_other_answer_stands() {
    let none = std::time::Duration::ZERO;
    let mut cut = 2;
    let page = page_again_after(|| if cut > 0 { cut -= 1; Err("sandbox_volumes: HTTP 504: timed out after 30000 ms".into()) } else { Ok(json!({"generation": 4})) }, none);
    assert_eq!(page.unwrap()["generation"], 4);
    let mut loads = 0;
    let refused = page_again_after(|| { loads += 1; Err("sandbox_volumes refused (invalid): no".into()) }, none);
    assert!(refused.is_err() && loads == 1, "a refusal is the answer: {loads} loads");
    let mut loads = 0;
    assert!(page_again_after(|| { loads += 1; Err("HTTP 504".into()) }, none).is_err() && loads == 9, "{loads}");
}

/// A case's other clean-up rule: every volume its chats (`convs`) own is removed through the
/// Volumes page, as the person removes one; what stays is named, so the case fails
/// ([`fail_if_volumes_left`]). A page that doesn't answer is a leftover too, never "none".
pub fn remove_volumes(convs: &[&str], mut panel: impl FnMut(&str, Value) -> Result<Value, String>) -> Vec<String> {
    let mut left: Vec<String> = Vec::new();
    let mut refused: Vec<String> = Vec::new();
    // The page's generation covers every listed volume, other cases' on a shared data root
    // too: their changes make a remove stale, and the refusal says to look again, as the
    // person does. Only a volume that stays stale after that many looks is left.
    let mut stale = 0;
    // ponytail: at most 32 removals per case; a case makes a handful.
    for _ in 0..32 + STALE_LOOKS {
        let page = match page_again(|| panel("sandbox_volumes", json!({}))) {
            Ok(page) => page,
            Err(why) => return [left, vec![format!("the Volumes page didn't answer: {why}")]].concat(),
        };
        let mine = page["volumes"].as_array().into_iter().flatten().filter(|v| convs.iter().any(|c| v["owner"]["conv_id"] == *c));
        // The refused ones are in `left` already.
        let Some(v) = mine.into_iter().find(|v| !refused.iter().any(|r| v["id"] == r.as_str())) else { return left };
        if let Err(why) = panel("sandbox_volume_remove", json!({"volume_id": v["id"], "identity": v["identity"], "generation": page["generation"]})) {
            if why.contains("stale_generation") && stale < STALE_LOOKS {
                stale += 1;
                continue;
            }
            let id = v["id"].as_str().unwrap_or_default().to_string();
            left.push(format!("{id} ({}): {why}", v["owner"]["conv_id"]));
            refused.push(id);
        }
    }
    [left, vec!["more than 32 volumes; the rest were not removed".into()]].concat()
}

/// Fails the case whose clean-up left a volume ([`remove_volumes`]); a case already failing
/// only prints it.
pub fn fail_if_volumes_left(left: &[String]) {
    if left.is_empty() {
        return;
    }
    let failure = format!("this case left {} saved volume(s) its clean-up couldn't remove: {}", left.len(), left.join("; "));
    if std::thread::panicking() {
        eprintln!("{failure}");
    } else {
        panic!("{failure}");
    }
}

pub fn platform_for(arch: &str) -> Option<&'static str> {
    match arch {
        "x86_64" => Some("linux/amd64"),
        "aarch64" => Some("linux/arm64"),
        _ => None,
    }
}

/// The Linux image platform this PC runs natively (in its VM on Windows and macOS).
pub fn native_platform() -> Option<&'static str> {
    platform_for(std::env::consts::ARCH)
}

/// `repo:tag@digest` for `platform`, or the multi-platform index when `platform` is None.
pub fn pinned(lock: &Value, var: &str, platform: Option<&str>) -> Option<String> {
    let e = &lock["images"][var];
    let digest = match platform {
        Some(p) => e["platforms"][p].as_str()?,
        None => e["index"].as_str()?,
    };
    Some(format!("{}@{digest}", e["ref"].as_str()?))
}

/// The `${..._IMAGE}` variables a compose file uses.
pub fn image_vars(compose: &str) -> BTreeSet<String> {
    compose
        .split("${")
        .skip(1)
        .filter_map(|s| s.split([':', '}', '-']).next())
        .filter(|v| v.ends_with("_IMAGE"))
        .map(str::to_owned)
        .collect()
}

/// The hash db.py's `/hash` answers: "id|item|qty|unit_cents\n" per order, ordered by id.
pub fn data_hash(rows: &[Value]) -> String {
    let mut rows: Vec<&Value> = rows.iter().collect();
    rows.sort_by_key(|r| r["id"].as_i64());
    let mut h = Sha256::new();
    for r in rows {
        h.update(format!("{}|{}|{}|{}\n", r["id"], r["item"].as_str().unwrap_or_default(), r["qty"], r["unit_cents"]));
    }
    format!("sha256:{:x}", h.finalize())
}

/// The body app.py's `/orders/<id>` answers for `row` (keys sorted, compact).
pub fn order_json(row: &Value, api: u8) -> String {
    let total = row["qty"].as_i64().unwrap_or_default() * row["unit_cents"].as_i64().unwrap_or_default();
    // preserve_order is on: keys go in sorted order by hand.
    let mut out = serde_json::Map::new();
    out.insert("api".into(), api.into());
    if api >= 2 {
        out.insert("currency".into(), "USD".into());
    }
    for k in ["id", "item", "qty"] {
        out.insert(k.into(), row[k].clone());
    }
    out.insert("total_cents".into(), total.into());
    Value::Object(out).to_string()
}

#[derive(Debug, PartialEq)]
pub enum Refusal {
    Unsupported(String),
    PortTaken(u16),
    RegistryUnavailable(String),
    ImageChanged { var: String, locked: String, seen: String },
    DiskLow { need: u64, free: u64 },
}

/// What the PC offers, as test data: no engine or registry is asked.
#[derive(Default)]
pub struct Host {
    pub registry_up: bool,
    /// Images already on the PC (the preloaded offline path): var -> `repo:tag@digest`.
    pub preloaded: BTreeMap<String, String>,
    pub free_bytes: u64,
}

impl Host {
    /// Every locked image already on the PC for `platform`, no registry, plenty of disk.
    pub fn offline(lock: &Value, platform: &str) -> Host {
        let preloaded = lock["images"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
            .filter_map(|v| Some((v.clone(), pinned(lock, v, Some(platform))?)))
            .collect();
        Host { registry_up: false, preloaded, free_bytes: NEED_BYTES * 4 }
    }
}

/// Refuses, before anything starts, what would make the run fail half way.
pub fn preflight(compose: &str, port: u16, lock: &Value, platform: &str, host: &Host) -> Result<(), Refusal> {
    for line in compose.lines().map(str::trim) {
        if let Some(bad) = UNSUPPORTED.iter().find(|u| line.contains(**u)) {
            return Err(Refusal::Unsupported(bad.trim_matches('"').to_string()));
        }
    }
    if std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
        return Err(Refusal::PortTaken(port));
    }
    for var in image_vars(compose) {
        let locked = pinned(lock, &var, Some(platform)).ok_or_else(|| Refusal::Unsupported(format!("{var} is not in the lock")))?;
        match host.preloaded.get(&var) {
            Some(seen) if *seen != locked => return Err(Refusal::ImageChanged { var, locked, seen: seen.clone() }),
            Some(_) => {}
            None if !host.registry_up => {
                return Err(Refusal::RegistryUnavailable(locked.split('/').next().unwrap_or_default().to_string()))
            }
            None => {}
        }
    }
    if host.free_bytes < NEED_BYTES {
        return Err(Refusal::DiskLow { need: NEED_BYTES, free: host.free_bytes });
    }
    Ok(())
}

/// Removes `root` only when its owner file names `ns`; a foreign or unmarked folder stays.
pub fn remove_owned(root: &Path, ns: &str) -> Result<(), String> {
    if !root.exists() {
        return Ok(());
    }
    match std::fs::read_to_string(root.join(OWNER_FILE)) {
        Ok(owner) if owner == ns => std::fs::remove_dir_all(root).map_err(|e| e.to_string()),
        Ok(owner) => Err(format!("{} belongs to {owner}, not {ns}", root.display())),
        Err(_) => Err(format!("{} has no {OWNER_FILE}", root.display())),
    }
}

/// Where [`stack_port`] puts a port: above 61000. A stack's port is bound inside the Linux VM,
/// whose own outgoing connections take ports up to 60999; the PC's ephemeral range (49152 on)
/// overlaps that, and one of those made `up` fail "rootlessport listen tcp 127.0.0.1:56290:
/// bind: address already in use" (run 51193081151, project_live_repeat_start_makes_no_duplicates).
pub fn vm_safe_port(any: u16) -> u16 {
    61000 + any % 4500
}

/// A port for a stack to publish: nothing listens on it now, the VM's own connections never
/// take it ([`vm_safe_port`]), and this process never handed it out before: the cases run side
/// by side, and the OS gives a just-freed port out again, so two stacks got the same one.
pub fn stack_port() -> Result<u16, String> {
    static GIVEN: std::sync::Mutex<BTreeSet<u16>> = std::sync::Mutex::new(BTreeSet::new());
    for _ in 0..256 {
        let any = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).map_err(|e| e.to_string())?;
        let port = vm_safe_port(any);
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() && GIVEN.lock().unwrap_or_else(|p| p.into_inner()).insert(port) {
            return Ok(port);
        }
    }
    Err("no loopback port this run hasn't handed out already".into())
}

#[test]
fn a_stack_port_is_never_one_the_vm_dials_out_from() {
    for any in [0, 1024, 32768, 49152, 56290, 60999, 61000, 65535] {
        let port = vm_safe_port(any);
        assert!((61000..65500).contains(&port), "{any} -> {port}");
    }
    let (a, b) = (stack_port().unwrap(), stack_port().unwrap());
    assert!(a > 60999 && b > 60999 && a != b, "{a} {b}");
    let run = Run::new();
    assert!(run.port > 60999, "the fixture's own port {}", run.port);
}

static RUNS: AtomicU32 = AtomicU32::new(0);

/// A run's name, also its chat's id. It starts with what no other run has, as a real chat's id
/// does: Ducky names a chat's images by its first eight characters. With `ducky-fx` there for
/// all of them, two cases side by side shared `ducky-ducky-fx/staging-2`, and one build found the
/// other's image under its own name.
fn run_name(pid: u32, run: u32, nanos: u32) -> String {
    let own = (nanos ^ pid.rotate_left(16)).wrapping_add(run.wrapping_mul(0x9e37_79b1));
    format!("{own:08x}-fx-{run}-{nanos:x}")
}

#[test]
fn two_runs_never_share_the_start_of_their_names() {
    let starts: BTreeSet<String> = (0..500).map(|run| run_name(7360, run, 9)[..8].to_string()).collect();
    assert_eq!(starts.len(), 500, "also at one moment");
    assert!(!run_name(1, 0, 0).starts_with("ducky"));
}

/// One run of the project: its own namespace, localhost port and folder. Dropping it (a
/// passing test, a failed assert, an early return) cleans up its folder and nothing else.
pub struct Run {
    pub ns: String,
    pub port: u16,
    pub root: PathBuf,
    pub record: Value,
}

impl Run {
    pub fn new() -> Run {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let ns = run_name(std::process::id(), RUNS.fetch_add(1, Ordering::Relaxed), nanos);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("desktop-fixture").join(&ns);
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(root.join(OWNER_FILE), &ns).unwrap();
        // ponytail: the port is free when picked, not held; the engine binding it later can race.
        let port = stack_port().unwrap();
        let record = json!({"ns": ns, "revision": FIXTURE_REVISION, "lock": lock_hash(), "engine": engine_tag(),
            "platform": native_platform(), "port": port, "volume": format!("{ns}_data"),
            "service_ids": {}, "digests": {}, "restarts": {}, "profiles": [], "responses": {}, "data_hashes": {}});
        Run { ns, port, root, record }
    }

    /// The variables compose.yaml needs, images pinned for `platform`.
    pub fn env(&self, lock: &Value, platform: &str) -> Vec<(String, String)> {
        let mut env = vec![("DUCKY_FIXTURE_NS".into(), self.ns.clone()), ("DUCKY_FIXTURE_PORT".into(), self.port.to_string())];
        for var in lock["images"].as_object().into_iter().flat_map(|m| m.keys()) {
            env.extend(pinned(lock, var, Some(platform)).map(|p| (var.clone(), p)));
        }
        env
    }

    /// Notes one observation: `field` is service_ids, digests, restarts, responses or data_hashes.
    pub fn note(&mut self, field: &str, key: &str, value: Value) {
        self.record[field][key] = value;
    }

    pub fn select_profile(&mut self, profile: &str) {
        self.record["profiles"].as_array_mut().unwrap().push(profile.into());
    }

    /// Writes record.json into the run folder and returns its path.
    pub fn save(&self) -> PathBuf {
        let path = self.root.join("record.json");
        std::fs::write(&path, serde_json::to_string_pretty(&self.record).unwrap()).unwrap();
        path
    }

    /// Test-only: removes the run's data for good, and only when told exactly which run.
    pub fn purge_data(&self, confirm: &str) -> Result<(), String> {
        if confirm != format!("delete fixture data {}", self.ns) {
            return Err(format!("say `delete fixture data {}` to remove it", self.ns));
        }
        std::fs::remove_dir_all(self.root.join("data")).map_err(|e| e.to_string())
    }

    pub fn cleanup(&self) -> Result<(), String> {
        remove_owned(&self.root, &self.ns)
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}
