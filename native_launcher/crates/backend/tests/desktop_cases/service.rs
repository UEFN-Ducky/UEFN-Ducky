//! Selective service change (S9.21, S9.23): change one service of the desktop test project
//! and keep everything else. Register in desktop_cases.rs with
//! `#[path = "desktop_cases/service.rs"] mod service;`.
//!
//! Two kinds of case, both named `service::project_*`:
//! - engine-free checks (plain `cargo test`): each check runs on a fixture model of the
//!   project, once as it should behave and once per bug it must catch (`Bug`).
//! - live cases `service::project_live_*` (`#[ignore]`, S9.21's run): the same checks on a
//!   real engine. `DUCKY_FIXTURE_ENGINE` names its CLI (one that has `compose`); unset or not
//!   answering, each case prints why it skipped. Until the Ducky engine owner connects its
//!   API, that CLI is the interface.
//!
//! ```text
//! DUCKY_FIXTURE_ENGINE=podman cargo test -p backend --test desktop_cases -- --ignored service::project_live_
//! ```

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::support::*;

/// Harness filters: (step, libtest filter). S9.21 adds `--ignored`; the plain run covers both.
pub const FILTERS: &[(&str, &str)] = &[("S9.21", "service::project_live_"), ("plain", "service::project_")];
/// Every case in this file; `project_filters_match_cases` rejects a filter matching none.
pub const CASES: &[&str] = &[
    "project_api_change_rebuilds_only_api",
    "project_order_42_survives_the_update",
    "project_unhealthy_update_names_api_and_rolls_back",
    "project_refusals_name_the_service",
    "project_cancelled_update_keeps_last_good",
    "project_stale_retry_never_acts",
    "project_repeat_start_makes_no_duplicates",
    "project_dns_resolves_only_own_services",
    "project_second_project_untouched",
    "project_wait_times_out_naming_what",
    "project_filters_match_cases",
    "project_cleanup_is_scoped_to_its_project",
    "project_live_selective_api_update",
    "project_live_unhealthy_update_rolls_back",
    "project_live_repeat_start_makes_no_duplicates",
    "project_live_second_project_untouched",
    "project_live_cancelled_update_keeps_last_good",
    "project_live_stop_reopen_offline_resumes",
];

const BASE: &[&str] = &["compose.yaml"];
const V2: &[&str] = &["compose.yaml", "compose.api-v2.yaml"];
const UNHEALTHY: &[&str] = &["compose.yaml", "compose.unhealthy.yaml"];
/// The services that run without `--profile seed`.
const RUNNING: &[&str] = &["db", "api", "web"];
const STEP_TIMEOUT: Duration = Duration::from_secs(300);

// ---------------------------------------------------------------------------------------
// Compose files as data

/// The services a compose file names, each with its `image` and `environment` values.
pub fn overlay_services(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let (mut in_services, mut in_env, mut cur) = (false, false, None::<String>);
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        match line.len() - line.trim_start().len() {
            0 => (in_services, cur) = (t == "services:", None),
            2 if in_services => {
                cur = t.strip_suffix(':').map(str::to_owned);
                in_env = false;
                if let Some(c) = &cur {
                    out.entry(c.clone()).or_default();
                }
            }
            4 => {
                in_env = t == "environment:";
                if let (Some(c), Some(image)) = (&cur, t.strip_prefix("image:")) {
                    out.get_mut(c).unwrap().insert("image".into(), image.trim().into());
                }
            }
            _ if in_env => {
                if let (Some(c), Some((k, v))) = (&cur, t.split_once(':')) {
                    out.get_mut(c).unwrap().insert(k.trim().into(), v.trim().trim_matches('"').into());
                }
            }
            _ => {}
        }
    }
    out
}

/// The service whose block holds the first line containing `needle`; None outside `services:`.
pub fn owning_service(text: &str, needle: &str) -> Option<String> {
    let (mut in_services, mut cur) = (false, None::<String>);
    for line in text.lines() {
        let t = line.trim();
        match line.len() - line.trim_start().len() {
            _ if t.is_empty() || t.starts_with('#') => continue,
            0 => (in_services, cur) = (t == "services:", None),
            2 if in_services => cur = t.strip_suffix(':').map(str::to_owned),
            _ => {}
        }
        if line.contains(needle) {
            return cur;
        }
    }
    None
}

// ---------------------------------------------------------------------------------------
// What a run saw, and the checks on it (shared by the model and the live cases)

#[derive(Clone, Debug, PartialEq)]
pub struct Svc {
    /// The process identity: a new id means the service was recreated.
    pub id: String,
    pub image: String,
    pub mem: u64,
    pub cpus: u64,
    pub healthy: bool,
    /// Model only; empty in live snapshots.
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub services: BTreeMap<String, Svc>,
    /// The body of `/api/orders/42`, or the status when it did not answer 200.
    pub order_42: String,
    pub data_hash: String,
}

fn order_core(body: &str) -> Result<(u64, Value), String> {
    let mut v: Value = serde_json::from_str(body).map_err(|_| format!("order 42 did not answer: {body}"))?;
    let m = v.as_object_mut().ok_or("order 42 is not an object")?;
    let api = m.remove("api").and_then(|a| a.as_u64()).ok_or("order 42 names no API version")?;
    m.remove("currency");
    Ok((api, v))
}

/// Order 42 and every row stay the same.
pub fn check_order(before: &Snapshot, after: &Snapshot) -> Result<(), String> {
    if before.data_hash != after.data_hash {
        return Err(format!("data changed: {} -> {}", before.data_hash, after.data_hash));
    }
    if order_core(&before.order_42)?.1 != order_core(&after.order_42)?.1 {
        return Err(format!("order 42 changed: {} -> {}", before.order_42, after.order_42));
    }
    Ok(())
}

/// Only `changed` was recreated, every limit stayed, the data stayed and the API answers `api`.
pub fn check_selective(before: &Snapshot, after: &Snapshot, changed: &str, api: u64) -> Result<(), String> {
    if !before.services.keys().eq(after.services.keys()) {
        return Err(format!("services {:?} became {:?}", before.services.keys(), after.services.keys()));
    }
    for (name, b) in &before.services {
        let a = &after.services[name];
        if (b.mem, b.cpus) != (a.mem, a.cpus) {
            return Err(format!("{name}: limits {}/{} became {}/{}", b.mem, b.cpus, a.mem, a.cpus));
        }
        match (name == changed, a.id == b.id) {
            (true, true) => return Err(format!("{name}: not rebuilt")),
            (false, false) => return Err(format!("{name}: recreated, but only {changed} changed")),
            _ => {}
        }
        if !a.healthy {
            return Err(format!("{name}: unhealthy after the update"));
        }
    }
    check_order(before, after)?;
    match order_core(&after.order_42)?.0 {
        v if v == api => Ok(()),
        v => Err(format!("API answers v{v}, expected v{api}")),
    }
}

/// Back on the last good version: every service but `changed` untouched, `changed` on the
/// good image and healthy, and the same answers.
pub fn check_rollback(good: &Snapshot, now: &Snapshot, changed: &str) -> Result<(), String> {
    for (name, g) in &good.services {
        let n = now.services.get(name).ok_or_else(|| format!("{name}: gone after the rollback"))?;
        if name != changed && n.id != g.id {
            return Err(format!("{name}: recreated by a failed update of {changed}"));
        }
        if (&n.image, &n.env, n.mem, n.cpus, n.healthy) != (&g.image, &g.env, g.mem, g.cpus, true) {
            return Err(format!("{name}: not back on its last good version: {n:?}"));
        }
    }
    if now.order_42 != good.order_42 {
        return Err(format!("order 42 answers {} instead of {}", now.order_42, good.order_42));
    }
    check_order(good, now)
}

/// Nothing about this project changed.
pub fn check_untouched(before: &Snapshot, after: &Snapshot) -> Result<(), String> {
    if before == after {
        return Ok(());
    }
    for (name, b) in &before.services {
        if after.services.get(name) != Some(b) {
            return Err(format!("{name} changed: {b:?} -> {:?}", after.services.get(name)));
        }
    }
    check_order(before, after)?;
    Err(format!("changed: {before:?} -> {after:?}"))
}

/// Polls `f` until it answers or `timeout` passes; the error names `what` and the last failure.
pub fn wait_for<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if Instant::now() >= deadline => return Err(format!("{what}: timed out after {:?}: {e}", timeout)),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

// ---------------------------------------------------------------------------------------
// The fixture model: the project as Ducky should run it, with bugs the checks must catch

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bug {
    None,
    RestartsAll,
    DropsLimits,
    LosesRow,
    KeepsBadImage,
    AnonymousError,
    CancelLeavesHalf,
    StaleRetryActs,
    DuplicateStart,
    LeaksDns,
    SharedVolume,
}

/// Named volumes on the PC, shared by every model project.
type Volumes = Rc<RefCell<BTreeMap<String, Vec<Value>>>>;
static IDS: AtomicU64 = AtomicU64::new(1);

pub struct Model {
    ns: String,
    bug: Bug,
    vols: Volumes,
    svcs: BTreeMap<String, Svc>,
    last_good: BTreeMap<String, Svc>,
    starts: BTreeMap<String, u64>,
    pub generation: u64,
    pub jobs: u64,
}

impl Model {
    pub fn new(ns: &str, bug: Bug, vols: &Volumes) -> Model {
        Model { ns: ns.into(), bug, vols: vols.clone(), svcs: BTreeMap::new(), last_good: BTreeMap::new(), starts: BTreeMap::new(), generation: 0, jobs: 0 }
    }

    fn volume(&self) -> String {
        if self.bug == Bug::SharedVolume { "data".into() } else { format!("{}-data", self.ns) }
    }

    fn fresh(&self, name: &str, env: BTreeMap<String, String>) -> Svc {
        let n = IDS.fetch_add(1, Ordering::Relaxed);
        Svc {
            id: format!("{}-{name}-{n}", self.ns),
            image: env.get("image").cloned().unwrap_or_default(),
            mem: 256 << 20,
            cpus: 1_000_000_000,
            healthy: env.get("FAIL_HEALTH").map_or(true, |v| v != "1"),
            env,
        }
    }

    /// Starts the project for `request`; the same request again is the same job.
    pub fn start(&mut self, request: &str) -> u64 {
        if let Some(job) = self.starts.get(request).filter(|_| self.bug != Bug::DuplicateStart) {
            return *job;
        }
        self.jobs += 1;
        self.svcs = overlay_services(&read("compose.yaml")).into_iter().filter(|(n, _)| RUNNING.contains(&n.as_str())).map(|(n, env)| (n.clone(), self.fresh(&n, env))).collect();
        self.last_good = self.svcs.clone();
        let seeded = json_file("seed/orders.json").as_array().unwrap().clone();
        self.vols.borrow_mut().entry(self.volume()).or_insert(seeded);
        self.starts.insert(request.into(), self.jobs);
        self.jobs
    }

    pub fn write_qty(&self, id: i64, qty: i64) {
        let mut vols = self.vols.borrow_mut();
        let row = vols.get_mut(&self.volume()).unwrap().iter_mut().find(|r| r["id"].as_i64() == Some(id)).unwrap();
        row["qty"] = qty.into();
    }

    pub fn snapshot(&self) -> Snapshot {
        let rows = self.vols.borrow()[&self.volume()].clone();
        let api = &self.svcs["api"];
        let order_42 = match rows.iter().find(|r| r["id"].as_i64() == Some(42)) {
            Some(row) if api.healthy => order_json(row, api.env.get("API_VERSION").and_then(|v| v.parse().ok()).unwrap_or(1)),
            _ => "503".into(),
        };
        Snapshot { services: self.svcs.clone(), order_42, data_hash: data_hash(&rows) }
    }

    /// Applies a compose overlay to the services it names. `cancel_at` cancels right after
    /// that many services were rebuilt. Answers the new generation.
    pub fn apply(&mut self, overlay: &str, cancel_at: Option<usize>) -> Result<u64, String> {
        let changes = overlay_services(overlay);
        let mut next = self.svcs.clone();
        for (i, (name, set)) in changes.iter().enumerate() {
            let old = next.get(name).ok_or_else(|| format!("{name}: no such service in {}", self.ns))?;
            let mut env = old.env.clone();
            env.extend(set.clone());
            let mut svc = self.fresh(name, env);
            (svc.mem, svc.cpus) = if self.bug == Bug::DropsLimits { (0, 0) } else { (old.mem, old.cpus) };
            next.insert(name.clone(), svc);
            if cancel_at == Some(i) {
                if self.bug == Bug::CancelLeavesHalf {
                    self.svcs = next;
                }
                return Err(format!("cancelled while updating {name}"));
            }
        }
        if self.bug == Bug::RestartsAll {
            for (name, svc) in next.iter_mut().filter(|(n, _)| !changes.contains_key(*n)) {
                *svc = Svc { id: format!("{}-{name}-{}", self.ns, IDS.fetch_add(1, Ordering::Relaxed)), ..svc.clone() };
            }
        }
        if self.bug == Bug::LosesRow {
            self.vols.borrow_mut().get_mut(&self.volume()).unwrap().retain(|r| r["id"].as_i64() != Some(42));
        }
        if let Some(name) = next.iter().find(|(_, s)| !s.healthy).map(|(n, _)| n.clone()) {
            let why = if self.bug == Bug::AnonymousError { "update failed: a health check failed".into() } else { format!("{name}: health check failed; kept its last good version") };
            if self.bug == Bug::KeepsBadImage {
                self.svcs = next;
            }
            return Err(why);
        }
        self.svcs = next;
        self.last_good = self.svcs.clone();
        self.generation += 1;
        Ok(self.generation)
    }

    /// A retry made while the project was at `generation`; a stale one never acts.
    pub fn retry(&mut self, generation: u64, overlay: &str) -> Result<u64, String> {
        if generation != self.generation && self.bug != Bug::StaleRetryActs {
            return Err(format!("stale: made at generation {generation}, the project is at {}", self.generation));
        }
        self.apply(overlay, None)
    }

    /// What `name` resolves to from inside this project.
    pub fn resolve(&self, name: &str) -> Option<String> {
        match self.svcs.get(name) {
            Some(s) => Some(s.id.clone()),
            None if self.bug == Bug::LeaksDns && name.contains('-') => Some(name.into()),
            None => None,
        }
    }
}

/// `scenario` passes as written and fails with each of `bugs`.
fn passes_and_catches(scenario: fn(Bug) -> Result<(), String>, bugs: &[Bug]) {
    assert_eq!(scenario(Bug::None), Ok(()));
    for bug in bugs {
        assert!(scenario(*bug).is_err(), "{bug:?} slipped through");
    }
}

fn started(ns: &str, bug: Bug, vols: &Volumes) -> Model {
    let mut m = Model::new(ns, bug, vols);
    m.start("open");
    m
}

fn expected(path: &str) -> String {
    let e = json_file("expected.json");
    path.split('.').fold(&e, |v, k| &v[k]).as_str().unwrap().to_owned()
}

fn api_change(bug: Bug) -> Result<(), String> {
    let mut m = started("a", bug, &Volumes::default());
    let before = m.snapshot();
    m.apply(&read("compose.api-v2.yaml"), None)?;
    let after = m.snapshot();
    check_selective(&before, &after, "api", 2)?;
    (after.order_42 == expected("order_42.v2")).then_some(()).ok_or(format!("order 42: {}", after.order_42))
}

#[test]
fn project_api_change_rebuilds_only_api() {
    passes_and_catches(api_change, &[Bug::RestartsAll, Bug::DropsLimits, Bug::LosesRow]);
}

fn order_kept(bug: Bug) -> Result<(), String> {
    let mut m = started("a", bug, &Volumes::default());
    let before = m.snapshot();
    if before.data_hash != expected("data_hash") || before.order_42 != expected("order_42.v1") {
        return Err(format!("seeded project is off: {before:?}"));
    }
    m.apply(&read("compose.api-v2.yaml"), None)?;
    check_order(&before, &m.snapshot())
}

#[test]
fn project_order_42_survives_the_update() {
    passes_and_catches(order_kept, &[Bug::LosesRow]);
}

fn unhealthy(bug: Bug) -> Result<(), String> {
    let mut m = started("a", bug, &Volumes::default());
    let good = m.snapshot();
    let err = m.apply(&read("compose.unhealthy.yaml"), None).err().ok_or("an unhealthy replacement was accepted")?;
    if !err.contains("api") {
        return Err(format!("the error names no service: {err}"));
    }
    check_rollback(&good, &m.snapshot(), "api")?;
    // The last good version still takes a healthy update.
    m.apply(&read("compose.api-v2.yaml"), None)?;
    check_selective(&good, &m.snapshot(), "api", 2)
}

#[test]
fn project_unhealthy_update_names_api_and_rolls_back() {
    passes_and_catches(unhealthy, &[Bug::AnonymousError, Bug::KeepsBadImage]);
}

#[test]
fn project_refusals_name_the_service() {
    let lock = lock();
    let platform = native_platform().unwrap();
    let ok = Host { registry_up: true, free_bytes: NEED_BYTES, ..Host::default() };
    let compose = read("compose.yaml");

    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();
    assert_eq!(preflight(&compose, port, &lock, platform, &ok), Err(Refusal::PortTaken(port)));
    assert_eq!(owning_service(&compose, "ports:").as_deref(), Some("web"), "the port belongs to web");

    let unsupported = read("unsupported/compose.yaml");
    let Err(Refusal::Unsupported(key)) = preflight(&unsupported, Run::new().port, &lock, platform, &ok) else { panic!("unsupported key accepted") };
    assert_eq!(owning_service(&unsupported, &key).as_deref(), Some("api"), "{key}");
    // A network key is no service's.
    assert_eq!(owning_service(&compose, "internal: true"), None);

    let mut m = started("a", Bug::None, &Volumes::default());
    let before = m.snapshot();
    let err = m.apply("services:\n  nope:\n    environment:\n      X: \"1\"\n", None).unwrap_err();
    assert!(err.contains("nope"), "{err}");
    assert_eq!(check_untouched(&before, &m.snapshot()), Ok(()));
}

fn cancelled(bug: Bug) -> Result<(), String> {
    let mut m = started("a", bug, &Volumes::default());
    let before = m.snapshot();
    let err = m.apply(&read("compose.api-v2.yaml"), Some(0)).err().ok_or("the cancelled update finished")?;
    if !err.contains("cancelled") || !err.contains("api") {
        return Err(format!("unclear cancellation: {err}"));
    }
    check_untouched(&before, &m.snapshot())?;
    if m.generation != 0 {
        return Err("a cancelled update moved the generation".into());
    }
    m.apply(&read("compose.api-v2.yaml"), None)?;
    check_selective(&before, &m.snapshot(), "api", 2)
}

#[test]
fn project_cancelled_update_keeps_last_good() {
    passes_and_catches(cancelled, &[Bug::CancelLeavesHalf]);
}

fn stale_retry(bug: Bug) -> Result<(), String> {
    let mut m = started("a", bug, &Volumes::default());
    let old = m.generation;
    m.apply(&read("compose.api-v2.yaml"), None)?;
    let now = m.snapshot();
    let err = m.retry(old, &read("compose.api-v2.yaml")).err().ok_or("a stale retry acted on the next generation")?;
    if !err.contains("stale") {
        return Err(format!("unclear refusal: {err}"));
    }
    check_untouched(&now, &m.snapshot())?;
    m.retry(m.generation, &read("compose.api-v2.yaml")).map(|_| ())
}

#[test]
fn project_stale_retry_never_acts() {
    passes_and_catches(stale_retry, &[Bug::StaleRetryActs]);
}

fn repeat_start(bug: Bug) -> Result<(), String> {
    let mut m = started("a", bug, &Volumes::default());
    let first = m.snapshot();
    let job = m.start("open");
    if (job, m.jobs) != (1, 1) {
        return Err(format!("the same start made job {job} ({} jobs)", m.jobs));
    }
    check_untouched(&first, &m.snapshot())
}

#[test]
fn project_repeat_start_makes_no_duplicates() {
    passes_and_catches(repeat_start, &[Bug::DuplicateStart]);
}

fn dns(bug: Bug) -> Result<(), String> {
    let vols = Volumes::default();
    let (a, b) = (started("a", bug, &vols), started("b", bug, &vols));
    let (sa, sb) = (a.snapshot(), b.snapshot());
    if a.resolve("db") != Some(sa.services["db"].id.clone()) {
        return Err("db does not resolve to this project's db".into());
    }
    if a.resolve("api") == Some(sb.services["api"].id.clone()) {
        return Err("api resolves to the other project".into());
    }
    match a.resolve(&sb.services["db"].id) {
        Some(x) => Err(format!("the other project's db resolves: {x}")),
        None => Ok(()),
    }
}

#[test]
fn project_dns_resolves_only_own_services() {
    passes_and_catches(dns, &[Bug::LeaksDns]);
}

fn second_project(bug: Bug) -> Result<(), String> {
    let vols = Volumes::default();
    let (mut a, b) = (started("a", bug, &vols), started("b", bug, &vols));
    let b_before = b.snapshot();
    a.apply(&read("compose.api-v2.yaml"), None)?;
    a.write_qty(42, 7);
    check_untouched(&b_before, &b.snapshot())
}

#[test]
fn project_second_project_untouched() {
    passes_and_catches(second_project, &[Bug::SharedVolume]);
}

#[test]
fn project_wait_times_out_naming_what() {
    let t = Instant::now();
    let err = wait_for("api health", Duration::from_millis(300), || Err::<(), _>("503".into())).unwrap_err();
    assert!(err.contains("api health") && err.contains("timed out") && err.contains("503"), "{err}");
    assert!(t.elapsed() >= Duration::from_millis(300) && t.elapsed() < Duration::from_secs(5));
    let mut tries = 0;
    assert_eq!(wait_for("x", Duration::from_secs(5), || { tries += 1; if tries < 3 { Err("not yet".into()) } else { Ok(tries) } }), Ok(3));
}

#[test]
fn project_filters_match_cases() {
    assert!(!CASES.is_empty());
    for (step, filter) in FILTERS {
        let f = filter.strip_prefix("service::").unwrap();
        let n = CASES.iter().filter(|c| c.starts_with(f)).count();
        assert!(n > 0, "{step}: {filter} matches no case");
    }
    assert!(CASES.iter().all(|c| c.starts_with("project_")));
}

// ---------------------------------------------------------------------------------------
// Live: the same checks on a real engine

/// `<engine> compose` for `run`'s own project, files and pinned images.
fn compose_cmd(engine: &str, run: &Run, files: &[&str]) -> Command {
    let mut c = Command::new(engine);
    c.arg("compose").args(["-p", &run.ns, "--project-directory"]).arg(dir());
    for f in files {
        c.arg("-f").arg(dir().join(f));
    }
    c.envs(run.env(&lock(), native_platform().unwrap()));
    c
}

/// Runs `cmd` to its end or `timeout`; stdout and stderr go to `log` (no pipe to fill).
fn exec(cmd: &mut Command, log: &Path, timeout: Duration) -> Result<String, String> {
    let file = std::fs::File::create(log).map_err(|e| e.to_string())?;
    cmd.stdout(file.try_clone().map_err(|e| e.to_string())?).stderr(file);
    let mut child = cmd.spawn().map_err(|e| format!("{cmd:?}: {e}"))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("timed out after {timeout:?}: {cmd:?}"));
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let text = std::fs::read_to_string(log).unwrap_or_default();
    if status.success() { Ok(text) } else { Err(format!("{cmd:?} failed ({status}): {text}")) }
}

fn http_get(port: u16, path: &str) -> Result<(u16, String), String> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(10))).map_err(|e| e.to_string())?;
    write!(s, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").map_err(|e| e.to_string())?;
    let mut raw = String::new();
    s.read_to_string(&mut raw).map_err(|e| e.to_string())?;
    let (head, body) = raw.split_once("\r\n\r\n").ok_or("no HTTP head")?;
    let code = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or("no HTTP status")?;
    Ok((code, body.to_owned()))
}

/// One live project. Dropping it (pass, failed assert) removes its own containers,
/// networks and volume (`down -v` on its project name), then `Run` removes its folder.
struct Live {
    engine: String,
    calls: std::cell::Cell<u32>,
    run: Run,
}

impl Live {
    fn open_or_skip(case: &str) -> Option<Live> {
        let skip = |why: String| {
            eprintln!("{case}: skipped: {why}");
            None
        };
        let Some(engine) = std::env::var("DUCKY_FIXTURE_ENGINE").ok().filter(|e| !e.trim().is_empty()) else {
            return skip("DUCKY_FIXTURE_ENGINE is not set (an engine CLI with `compose`)".into());
        };
        if native_platform().is_none() {
            return skip(format!("no fixture images for {}", std::env::consts::ARCH));
        }
        let run = Run::new();
        if let Err(e) = exec(Command::new(&engine).args(["compose", "version"]), &run.root.join("probe.log"), Duration::from_secs(30)) {
            return skip(format!("{engine} compose is not answering: {e}"));
        }
        Some(Live { engine, calls: Default::default(), run })
    }

    fn exec(&self, cmd: &mut Command, timeout: Duration) -> Result<String, String> {
        let n = self.calls.get();
        self.calls.set(n + 1);
        exec(cmd, &self.run.root.join(format!("call-{n}.log")), timeout)
    }

    fn compose(&self, files: &[&str], args: &[&str]) -> Result<String, String> {
        self.exec(compose_cmd(&self.engine, &self.run, files).args(args), STEP_TIMEOUT)
    }

    /// Starts `services` (all when empty, the rest untouched otherwise) and waits for health.
    fn up(&self, files: &[&str], services: &[&str]) -> Result<String, String> {
        let mut args = vec!["up", "-d", "--wait"];
        if !services.is_empty() {
            args.push("--no-deps");
        }
        args.extend(services);
        self.compose(files, &args)
    }

    /// Loads the seed, order 42 among it.
    fn seed(&self) -> Result<String, String> {
        self.compose(BASE, &["--profile", "seed", "run", "--rm", "seed"])
    }

    fn get(&self, path: &str) -> Result<String, String> {
        wait_for(path, Duration::from_secs(60), || match http_get(self.run.port, path)? {
            (200, body) => Ok(body),
            (code, body) => Err(format!("{code}: {body}")),
        })
    }

    fn snapshot(&self) -> Result<Snapshot, String> {
        let mut services = BTreeMap::new();
        for name in RUNNING {
            let ps = self.compose(BASE, &["ps", "-q", name])?;
            let ids: Vec<&str> = ps.lines().map(str::trim).filter(|l| l.len() >= 12 && l.bytes().all(|b| b.is_ascii_hexdigit())).collect();
            let [id] = ids[..] else { return Err(format!("{name}: {} containers: {ps}", ids.len())) };
            let fmt = "{{.Config.Image}}|{{.HostConfig.Memory}}|{{.HostConfig.NanoCpus}}|{{if .State.Health}}{{.State.Health.Status}}{{end}}";
            let out = self.exec(Command::new(&self.engine).args(["inspect", "--format", fmt, id]), Duration::from_secs(30))?;
            let f: Vec<&str> = out.lines().last().unwrap_or_default().trim().split('|').collect();
            let [image, mem, cpus, health] = f[..] else { return Err(format!("{name}: inspect said {out}")) };
            services.insert(name.to_string(), Svc { id: id.into(), image: image.into(), mem: mem.parse().unwrap_or(0), cpus: cpus.parse().unwrap_or(0), healthy: health == "healthy", env: BTreeMap::new() });
        }
        let ready: Value = serde_json::from_str(&self.get("/api/ready")?).map_err(|e| e.to_string())?;
        Ok(Snapshot { services, order_42: self.get("/api/orders/42")?, data_hash: ready["data"].as_str().unwrap_or_default().into() })
    }

    /// Whether `name` resolves from inside `service`.
    fn resolves(&self, service: &str, name: &str) -> bool {
        let probe = ["exec", "-T", service, "python3", "-c", "import socket,sys; socket.gethostbyname(sys.argv[1])", name];
        self.compose(BASE, &probe).is_ok()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Err(e) = self.compose(BASE, &["down", "-v", "--remove-orphans", "--timeout", "5"]) {
            eprintln!("{}: cleanup failed: {e}", self.run.ns);
        }
    }
}

#[test]
fn project_cleanup_is_scoped_to_its_project() {
    let run = Run::new();
    let mut cmd = compose_cmd("docker", &run, BASE);
    cmd.args(["down", "-v", "--remove-orphans"]);
    let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    let p = args.iter().position(|a| a == "-p").unwrap();
    assert_eq!(args[p + 1], run.ns, "cleanup names this run's project");
    assert!(!args.iter().any(|a| a.contains("prune") || a == "--rmi" || a == "--all"), "{args:?}");
    let env: Vec<_> = cmd.get_envs().filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned()))).collect();
    assert!(env.contains(&("DUCKY_FIXTURE_NS".into(), run.ns.clone())));
}

fn opened(case: &str) -> Option<Live> {
    let live = Live::open_or_skip(case)?;
    live.up(BASE, &[]).unwrap();
    live.seed().unwrap();
    Some(live)
}

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn project_live_selective_api_update() {
    let Some(p) = opened("project_live_selective_api_update") else { return };
    let before = p.snapshot().unwrap();
    assert_eq!((before.order_42.as_str(), before.data_hash.as_str()), (expected("order_42.v1").as_str(), expected("data_hash").as_str()));
    assert!(p.resolves("api", "db"), "api finds db by its service name");
    assert!(!p.resolves("api", "ducky-fx-not-this-project-db-1"), "a name outside the project resolved");
    p.up(V2, &["api"]).unwrap();
    let after = p.snapshot().unwrap();
    check_selective(&before, &after, "api", 2).unwrap();
    assert_eq!(after.order_42, expected("order_42.v2"));
}

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn project_live_unhealthy_update_rolls_back() {
    let Some(p) = opened("project_live_unhealthy_update_rolls_back") else { return };
    let good = p.snapshot().unwrap();
    let err = p.up(UNHEALTHY, &["api"]).expect_err("an unhealthy replacement was accepted");
    assert!(err.contains("api"), "the error names no service: {err}");
    p.up(BASE, &["api"]).unwrap();
    let mut now = p.snapshot().unwrap();
    // Going back recreates api; its new id is expected, everything else is not.
    now.services.get_mut("api").unwrap().id.clone_from(&good.services["api"].id);
    check_rollback(&good, &now, "api").unwrap();
}

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn project_live_repeat_start_makes_no_duplicates() {
    let Some(p) = opened("project_live_repeat_start_makes_no_duplicates") else { return };
    let first = p.snapshot().unwrap();
    p.up(BASE, &[]).unwrap();
    check_untouched(&first, &p.snapshot().unwrap()).unwrap();
}

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn project_live_second_project_untouched() {
    let Some(a) = opened("project_live_second_project_untouched") else { return };
    let Some(b) = opened("project_live_second_project_untouched") else { return };
    let b_before = b.snapshot().unwrap();
    assert!(!a.resolves("api", &b_before.services["db"].id), "a's api resolved b's db container");
    assert!(!a.resolves("api", &format!("{}-db-1", b.run.ns)), "a's api resolved b's db by name");
    a.up(V2, &["api"]).unwrap();
    check_untouched(&b_before, &b.snapshot().unwrap()).unwrap();
}

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE"]
fn project_live_cancelled_update_keeps_last_good() {
    let Some(p) = opened("project_live_cancelled_update_keeps_last_good") else { return };
    let good = p.snapshot().unwrap();
    let log = p.run.root.join("cancelled.log");
    let file = std::fs::File::create(&log).unwrap();
    let mut child = compose_cmd(&p.engine, &p.run, V2).args(["up", "-d", "--wait", "--no-deps", "api"]).stdout(file.try_clone().unwrap()).stderr(file).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let _ = child.kill();
    let _ = child.wait();
    // Back to the last good version: db and web never moved, the data stayed.
    p.up(BASE, &["api"]).unwrap();
    let mut now = p.snapshot().unwrap();
    now.services.get_mut("api").unwrap().id.clone_from(&good.services["api"].id);
    check_rollback(&good, &now, "api").unwrap();
}

#[test]
#[ignore = "live: needs DUCKY_FIXTURE_ENGINE and the fixture images already on the PC"]
fn project_live_stop_reopen_offline_resumes() {
    let Some(p) = opened("project_live_stop_reopen_offline_resumes") else { return };
    let before = p.snapshot().unwrap();
    p.compose(BASE, &["stop"]).unwrap();
    // Reopen from the local cache only: no registry.
    p.compose(BASE, &["up", "-d", "--wait", "--pull", "never"]).unwrap();
    check_untouched(&before, &p.snapshot().unwrap()).unwrap();
}
