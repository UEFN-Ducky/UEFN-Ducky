//! Image portability, build recovery and registry boundaries (S9.24): the `images_*` cases.
//!
//! Wired from `desktop_cases.rs` with `#[path = "desktop_cases/image.rs"] mod image;`.
//! Plain cases need no engine. `#[ignore]` cases drive a real engine through its CLI
//! (`DUCKY_FIXTURE_ENGINE=docker|podman`) and run only in the final test phase:
//!   cargo test -p backend --test desktop_cases -- --include-ignored images_
//! `CASES` is the filter list for the harness; `images_cases_are_discoverable` fails when it
//! and the code drift apart, so the filter can never match zero cases and still pass.
//! A capability the PC lacks prints `DUCKY-SKIP <case>: <reason>` and returns; the harness
//! copies those lines into the platform matrix.
//! Every image a case makes is tagged `localhost/<run ns>/…` and removed when the case ends,
//! failed or not; nothing else in the engine's store is touched.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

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
    "images_live_registry_refusals_leave_no_image_and_no_canary",
    "images_live_public_pinned_pull_runs_offline",
    "images_live_build_cache_change_and_no_cache",
    "images_live_failed_and_cancelled_builds_keep_last_good",
    "images_live_archive_round_trip_runs_without_network",
    "images_live_damaged_archive_never_replaces_working_tag",
    "images_live_inspect_shared_layers_and_rollback_tag",
];

const SHORT: Duration = Duration::from_secs(60);
const LONG: Duration = Duration::from_secs(900);
const ENTRYPOINT: &str = r#"["python3", "-c", "print(open('/app/input.txt').read())"]"#;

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

// ---- the loopback fixture registry ------------------------------------------------------

/// A temporary test grant: `token` may read `repo` (`owner/name`) until `expires`.
struct Grant {
    token: String,
    owner: String,
    repo: String,
    expires: SystemTime,
    revoked: bool,
}

/// A loopback registry that answers only the v2 auth questions: who may read which repo.
/// Its log keeps outcomes and paths, never a token.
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

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// The status a GET of `path` with `token` gets.
    fn get(&self, path: &str, token: Option<&str>) -> u16 {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        write!(s, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: close\r\n\r\n").unwrap();
        let mut reply = String::new();
        s.read_to_string(&mut reply).expect("the registry answers in time");
        reply.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0)
    }
}

fn answer(mut conn: TcpStream, grants: &Mutex<Vec<Grant>>, port: u16) -> std::io::Result<String> {
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
    let mut token = None;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("authorization") {
                token = v.trim().strip_prefix("Bearer ").map(str::to_owned);
            }
        }
    }
    let (status, why) = decide(&path, token.as_deref(), &grants.lock().unwrap());
    let challenge = if status == 401 {
        format!("WWW-Authenticate: Bearer realm=\"http://127.0.0.1:{port}/token\",service=\"ducky-fixture\"\r\n")
    } else {
        String::new()
    };
    let body = if status == 200 { r#"{"schemaVersion":2}"# } else { r#"{"errors":[{"code":"DENIED"}]}"# };
    write!(conn, "HTTP/1.1 {status} {why}\r\n{challenge}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
    Ok(format!("{status} {path} {why}"))
}

fn decide(path: &str, token: Option<&str>, grants: &[Grant]) -> (u16, &'static str) {
    let Some(rest) = path.strip_prefix("/v2/") else { return (401, "no credentials are issued") };
    let Some(token) = token else { return (401, "missing grant") };
    let Some(g) = grants.iter().find(|g| g.token == token) else { return (401, "unknown grant") };
    if g.revoked {
        return (401, "revoked");
    }
    if g.expires <= SystemTime::now() {
        return (401, "expired");
    }
    let repo = rest.split("/manifests/").next().unwrap_or_default().split("/blobs/").next().unwrap_or_default();
    match repo {
        "" => (200, "ping"),
        r if r == g.repo => (200, "granted"),
        r if r.split('/').next() != Some(g.owner.as_str()) => (403, "other owner"),
        _ => (403, "outside scope"),
    }
}

// ---- a real engine, for the live cases --------------------------------------------------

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
    /// The engine named by DUCKY_FIXTURE_ENGINE, or None after a DUCKY-SKIP line.
    fn new(case: &str) -> Option<Engine> {
        let Ok(bin) = std::env::var("DUCKY_FIXTURE_ENGINE") else {
            skip(case, "DUCKY_FIXTURE_ENGINE is not set: no container engine on this PC");
            return None;
        };
        let Some(platform) = native_platform() else {
            skip(case, &format!("{} has no Linux image platform", std::env::consts::ARCH));
            return None;
        };
        let version = run_for(&bin, &["version"], SHORT).unwrap_or_else(|e| panic!("{e}"));
        assert!(version.status.success(), "{bin} was named but does not answer: {}", text(&version.stderr));
        let base = pinned(&lock(), "PYTHON_IMAGE", Some(platform)).unwrap();
        let e = Engine { bin, platform, base, kept: 0, run: Run::new() };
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

    fn build(&self, dir: &std::path::Path, tag: &str, extra: &[&str], limit: Duration) -> Result<Output, String> {
        let mut args = vec!["build"];
        args.extend(extra);
        args.extend(["-t", tag, dir.to_str().unwrap()]);
        self.attempt(&args, limit)
    }

    /// Builds, and keeps the result tagged in the run's namespace so a later build that moves
    /// `tag` can't leave an image nobody owns.
    fn build_ok(&mut self, dir: &std::path::Path, tag: &str, extra: &[&str]) -> String {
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
    let cases = [
        ("granted", Some(ok.as_str()), manifest, 200),
        ("granted blob", Some(ok.as_str()), "/v2/alice/app/blobs/sha256:00", 200),
        ("missing grant", None, manifest, 401),
        ("unknown grant", Some(forged.as_str()), manifest, 401),
        ("expired grant", Some(old.as_str()), manifest, 401),
        ("cross owner", Some(ok.as_str()), "/v2/bob/app/manifests/1", 403),
        ("outside scope", Some(ok.as_str()), "/v2/alice/other/manifests/1", 403),
        ("token endpoint", None, "/token?scope=repository:alice/app:pull", 401),
    ];
    for (name, token, path, want) in cases {
        assert_eq!(reg.get(path, token), want, "{name}");
        run.note("responses", name, want.into());
    }
    reg.revoke(&ok);
    assert_eq!(reg.get(manifest, Some(&ok)), 401, "a revoked grant stops at once, mid-use");
    run.note("responses", "revoked", 401.into());

    let log = reg.log();
    assert_eq!(log.len(), cases.len() + 1, "every request answered and logged: {log:?}");
    assert!(log.last().unwrap().ends_with("revoked"));
    let exported = format!("{}\n{}", log.join("\n"), std::fs::read_to_string(run.save()).unwrap());
    assert!(!exported.contains("ducky-canary"), "a credential reached an export:\n{exported}");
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
}

#[test]
fn images_engine_calls_time_out_and_report() {
    let (slow, quick): ((&str, &[&str]), (&str, &[&str])) = if cfg!(windows) {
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
}

// ---- live cases: a real engine, the final test phase only -------------------------------

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn images_live_registry_refusals_leave_no_image_and_no_canary() {
    let case = "images_live_registry_refusals_leave_no_image_and_no_canary";
    let Some(mut e) = Engine::new(case) else { return };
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

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE and the network"]
fn images_live_public_pinned_pull_runs_offline() {
    let Some(mut e) = Engine::new("images_live_public_pinned_pull_runs_offline") else { return };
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

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn images_live_build_cache_change_and_no_cache() {
    let Some(mut e) = Engine::new("images_live_build_cache_change_and_no_cache") else { return };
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

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn images_live_failed_and_cancelled_builds_keep_last_good() {
    let case = "images_live_failed_and_cancelled_builds_keep_last_good";
    let Some(mut e) = Engine::new(case) else { return };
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
    skip(case, "interrupt-before-reply and backend restart need the image job API, not connected yet");
}

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn images_live_archive_round_trip_runs_without_network() {
    let case = "images_live_archive_round_trip_runs_without_network";
    let Some(mut e) = Engine::new(case) else { return };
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
    skip(case, "an empty second store: the base layers stay shared with the engine's store");
}

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn images_live_damaged_archive_never_replaces_working_tag() {
    let Some(mut e) = Engine::new("images_live_damaged_archive_never_replaces_working_tag") else { return };
    let tag = e.tag("app:current");
    // The archive carries the same tag, so a load that went through would move it.
    let replacement = e.build_ok(&e.context("replacement", "replacement", None), &tag, &[]);
    let archive = e.run.root.join("replacement.tar");
    e.ok(&["save", "-o", archive.to_str().unwrap(), &tag]);
    let working = e.build_ok(&e.context("working", "working", None), &tag, &[]);
    assert_ne!(working, replacement);

    let good = std::fs::read(&archive).unwrap();
    let sum = sha(&good);
    let mid = good.len() / 2;
    let mut flipped = good.clone();
    flipped[mid..mid + 64].iter_mut().for_each(|b| *b ^= 0xff);
    let zip = b"PK\x03\x04 not an image".to_vec();
    let zip_sum = sha(&zip);
    for (name, bytes, want) in [("flipped", flipped, &sum), ("truncated", good[..mid].to_vec(), &sum), ("zip", zip, &zip_sum)] {
        assert!(verify_archive(&bytes, want).is_err(), "{name}: import refuses it before the engine sees it");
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

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn images_live_inspect_shared_layers_and_rollback_tag() {
    let case = "images_live_inspect_shared_layers_and_rollback_tag";
    let Some(mut e) = Engine::new(case) else { return };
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
    skip(case, "preview accuracy and bounded build history need the image API, not connected yet");
}
