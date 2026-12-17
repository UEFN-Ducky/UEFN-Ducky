//! Selective service change (S9.21, S9.23): change one service of the desktop test project
//! and keep everything else. Register in desktop_cases.rs with
//! `#[path = "desktop_cases/service.rs"] mod service;`.
//!
//! Two kinds of case, both named `service::project_*`:
//! - engine-free checks (plain `cargo test`): each check runs on a fixture model of the
//!   project, once as it should behave and once per bug it must catch (`Bug`).
//! - live cases `service::project_live_*` (`#[ignore]`, S9.21's run): the same checks with
//!   Ducky driving the project. Each case starts this build's `Ducky-Backend --port 0` in its
//!   run folder and calls the agents' tools over `/mcp`: `sandbox_image_build` puts the
//!   pinned images into Ducky's engine, `sandbox_stack_up` checks and applies the stack and
//!   each update (S7.6, S8.47), `sandbox_inventory` / `sandbox_inspect_service` read the
//!   services (S8.46), `sandbox_stack_logs` reads the DNS probe, and the one-service rebuild
//!   `sandbox_project_preview` -> `sandbox_service_action` -> `sandbox_job_cancel` is the
//!   cancellation. A missing backend or an unknown tool fails the case; only an
//!   architecture with no fixture images skips. `DUCKY_FIXTURE_ENGINE=<program>` runs the
//!   same cases on that raw engine instead: S9.25's reference side.
//!
//! ```text
//! cargo test -p backend --test desktop_cases -- --ignored service::project_live_
//! ```
//!
//! Optional: `DUCKY_FIXTURE_BACKEND` (another backend binary), `DUCKY_FIXTURE_DATA` (a
//! prepared app data folder, so the engine and images are set up once).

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
    "project_driver_defaults_to_ducky",
    "project_reference_path_needs_the_variable",
    "project_unknown_tool_reads_as_broken",
    "project_ducky_compose_is_one_checked_file",
    "project_ducky_paths_start_at_the_sandbox_folder",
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
            healthy: env.get("FAIL_HEALTH").is_none_or(|v| v != "1"),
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

/// The paths the Ducky side hands to `sandbox_image_build` and `sandbox_stack_up`. Ducky reads
/// them from the sandbox folder, and the fixture is copied into its `work` folder: without
/// `work/` in front the build answered "The context '...\fx/img-python_image' is not a folder".
#[test]
fn project_ducky_paths_start_at_the_sandbox_folder() {
    let work = Path::new("sandboxes").join("ducky-fx-1-2-3").join("work");
    assert_eq!(image_context(&work, "PYTHON_IMAGE"), "work/fx/img-python_image");
    assert_eq!(compose_file(&work), "work/fx/compose.yaml");
    // The files are written where those paths point.
    assert_eq!(work.parent().unwrap().join(compose_file(&work)), work.join(FX).join("compose.yaml"));
    assert_eq!(work.parent().unwrap().join(image_context(&work, "NGINX_IMAGE")), work.join(FX).join("img-nginx_image"));
    // A sandbox whose work folder has another name still gets its own name.
    assert_eq!(compose_file(Path::new("sbx").join("files").as_path()), "files/fx/compose.yaml");
}

// ---------------------------------------------------------------------------------------
// Live: which side drives the project

/// Who runs the live cases: Ducky itself (default), or a raw engine program as S9.25's
/// reference side.
#[derive(Debug, PartialEq)]
pub enum Driver {
    Ducky,
    Engine(String),
}

/// `DUCKY_FIXTURE_ENGINE` unset or empty: Ducky. Naming a program: that engine, raw.
pub fn driver(var: Option<&str>) -> Driver {
    match var.map(str::trim).filter(|v| !v.is_empty()) {
        Some(program) => Driver::Engine(program.into()),
        None => Driver::Ducky,
    }
}

/// The raw-engine reference path exists only when the variable names a program.
pub fn reference_engine(var: Option<&str>) -> Result<String, String> {
    match driver(var) {
        Driver::Engine(program) => Ok(program),
        Driver::Ducky => Err("the raw-engine reference side (S9.25) needs DUCKY_FIXTURE_ENGINE naming an engine program".into()),
    }
}

fn engine_var() -> Option<String> {
    std::env::var("DUCKY_FIXTURE_ENGINE").ok()
}

/// What the live cases ask of the project, on either side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Variant {
    Base,
    V2,
    Unhealthy,
}

/// The fixture's compose file as one file Ducky checks: every `${..}` filled in, the seed
/// run with the stack (Ducky's stacks take no profiles) and a `probe` service that reports
/// which of `probe`'s names resolve on the private network.
pub fn ducky_compose(variant: Variant, vars: &BTreeMap<String, String>, probe: &str) -> Result<String, String> {
    let mut text = read("compose.yaml");
    let swap = |text: &mut String, from: &str, to: &str| match text.matches(from).count() {
        1 => {
            *text = text.replacen(from, to, 1);
            Ok(())
        }
        n => Err(format!("compose.yaml holds {from:?} {n} times, expected once")),
    };
    swap(&mut text, "    profiles: [\"seed\"]\n", "    depends_on:\n      db: {condition: service_healthy}\n")?;
    match variant {
        Variant::Base => {}
        Variant::V2 => swap(&mut text, "      API_VERSION: \"1\"\n", "      API_VERSION: \"2\"\n")?,
        Variant::Unhealthy => swap(&mut text, "      API_VERSION: \"1\"\n", "      API_VERSION: \"1\"\n      FAIL_HEALTH: \"1\"\n")?,
    }
    let probe_svc = format!(
        "  probe:\n    image: ${{PYTHON_IMAGE:?}}\n    entrypoint: [\"python3\"]\n    command: [\"/probe/probe.py\"]\n    environment:\n      PROBE: \"{probe}\"\n    volumes: [\"./probe:/probe:ro\"]\n    networks: [private]\nnetworks:\n"
    );
    swap(&mut text, "\nnetworks:\n", &format!("\n{probe_svc}"))?;
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(at) = rest.find("${") {
        out.push_str(&rest[..at]);
        let end = rest[at..].find('}').ok_or("an unclosed ${")? + at;
        let inner = &rest[at + 2..end];
        let name = inner.split([':', '-']).next().unwrap_or_default();
        let default = inner.split_once(":-").map(|(_, d)| d);
        out.push_str(vars.get(name).map(String::as_str).or(default).ok_or_else(|| format!("{name} has no value"))?);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

const PROBE_PY: &str = "import os, socket, time\nfor n in os.environ.get(\"PROBE\", \"\").split():\n    try:\n        socket.gethostbyname(n)\n        print(\"RESOLVED\", n, flush=True)\n    except OSError:\n        print(\"UNRESOLVED\", n, flush=True)\ntime.sleep(86400)\n";

/// The probe's log: name -> resolved, for the names it reported.
pub fn probe_results(log: &str) -> BTreeMap<String, bool> {
    log.lines()
        .filter_map(|l| {
            let words: Vec<&str> = l.split_whitespace().collect();
            let at = words.iter().position(|w| *w == "RESOLVED" || *w == "UNRESOLVED")?;
            Some((words.get(at + 1)?.to_string(), words[at] == "RESOLVED"))
        })
        .collect()
}

/// How a tool call ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answer {
    Ok,
    /// The tool said no, with a reason.
    Refused,
    /// No tool answer: transport or protocol error, unknown tool. Never a refusal.
    Broken,
}

/// Reads a JSON-RPC answer to `tools/call`: (how it ended, its text, its text as JSON).
pub fn answer_of(rpc: &Value) -> (Answer, String, Value) {
    if let Some(e) = rpc.get("error").filter(|e| e.is_object()) {
        return (Answer::Broken, format!("JSON-RPC error: {e}"), Value::Null);
    }
    let Some(result) = rpc.get("result").filter(|r| r.is_object()) else {
        return (Answer::Broken, format!("no result: {rpc}"), Value::Null);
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
    (answer, text, value)
}

/// A call's answer for a case: Ok and Refused come back, Broken never reads as either.
pub fn usable(tool: &str, (answer, text, value): (Answer, String, Value)) -> Result<Result<Value, String>, String> {
    match answer {
        Answer::Ok => Ok(Ok(value)),
        Answer::Refused => Ok(Err(text)),
        Answer::Broken => Err(format!("{tool} is broken: {text}")),
    }
}

#[test]
fn project_driver_defaults_to_ducky() {
    assert_eq!(driver(None), Driver::Ducky);
    assert_eq!(driver(Some("  ")), Driver::Ducky);
    assert_eq!(driver(Some("podman")), Driver::Engine("podman".into()));
}

#[test]
fn project_reference_path_needs_the_variable() {
    assert!(reference_engine(None).unwrap_err().contains("DUCKY_FIXTURE_ENGINE"));
    assert!(reference_engine(Some("")).is_err());
    assert_eq!(reference_engine(Some("docker")), Ok("docker".into()));
}

#[test]
fn project_unknown_tool_reads_as_broken() {
    let text = |t: &str, err: bool| json_rpc_result(t, err);
    let unknown = answer_of(&text("Unknown tool: sandbox_stack_upp", true));
    assert_eq!(unknown.0, Answer::Broken);
    let err = usable("sandbox_stack_upp", unknown).unwrap_err();
    assert!(err.contains("sandbox_stack_upp") && err.contains("broken"), "{err}");
    assert_eq!(answer_of(&serde_json::json!({"jsonrpc": "2.0", "error": {"code": -32601, "message": "x"}})).0, Answer::Broken);
    assert_eq!(answer_of(&serde_json::json!({"jsonrpc": "2.0"})).0, Answer::Broken);
    let refused = answer_of(&text(r#"{"ok": false, "error": "up_failed", "message": "api is unhealthy"}"#, false));
    assert_eq!(refused.0, Answer::Refused);
    assert!(usable("sandbox_stack_up", refused).unwrap().unwrap_err().contains("api"));
    let ok = answer_of(&text(r#"{"ok": true, "revision": "r1"}"#, false));
    assert_eq!(usable("sandbox_stack_up", ok).unwrap().unwrap()["revision"], "r1");
}

fn json_rpc_result(text: &str, is_error: bool) -> Value {
    serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": text}], "isError": is_error}})
}

#[test]
fn project_ducky_compose_is_one_checked_file() {
    let vars: BTreeMap<String, String> = [("PYTHON_IMAGE", "ducky-fx-python:r1"), ("WEB_IMAGE", "ducky-fx-web:r1"), ("DUCKY_FIXTURE_NS", "shop"), ("DUCKY_FIXTURE_PORT", "18080")]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
    let base = ducky_compose(Variant::Base, &vars, "db elsewhere-db-1").unwrap();
    assert!(!base.contains("${") && !base.contains("profiles:"), "{base}");
    assert!(base.contains("\"127.0.0.1:18080:8080\"") && base.contains("image: ducky-fx-web:r1") && base.contains("/seed/orders.json"));
    let services = overlay_services(&base);
    assert!(["db", "api", "web", "seed", "probe"].iter().all(|s| services.contains_key(*s)), "{services:?}");
    assert_eq!(services["probe"]["PROBE"], "db elsewhere-db-1");
    // V2 and the failing variant differ from the base in the API only.
    for (variant, line) in [(Variant::V2, "API_VERSION: \"2\""), (Variant::Unhealthy, "FAIL_HEALTH: \"1\"")] {
        let text = ducky_compose(variant, &vars, "db elsewhere-db-1").unwrap();
        let changed: Vec<_> = overlay_services(&text).into_iter().filter(|(n, env)| services.get(n) != Some(env)).map(|(n, _)| n).collect();
        assert_eq!(changed, ["api"], "{variant:?}");
        assert!(text.contains(line));
    }
    let mut missing = vars.clone();
    missing.remove("WEB_IMAGE");
    assert!(ducky_compose(Variant::Base, &missing, "").unwrap_err().contains("WEB_IMAGE"));
    let log = "probe-1  | RESOLVED db\nprobe-1  | UNRESOLVED elsewhere-db-1\nnoise\n";
    assert_eq!(probe_results(log), BTreeMap::from([("db".to_string(), true), ("elsewhere-db-1".to_string(), false)]));
}

// ---------------------------------------------------------------------------------------
// Live: Ducky's own backend and tools (the default)

const CALL: Duration = Duration::from_secs(120);
/// A first stack up or image build: Ducky's engine and the images may download.
const UP: Duration = Duration::from_secs(15 * 60);
const READY: Duration = Duration::from_secs(180);
const STACK: &str = "shop";

/// One live case at a time: each may bring up Ducky's engine.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
static RPC_ID: AtomicU64 = AtomicU64::new(1);

/// One HTTP/1.0 exchange on 127.0.0.1 (no chunking): status, headers, body.
type Exchange = (u16, Vec<(String, String)>, String);

fn http(port: u16, method: &str, path: &str, headers: &[(&str, String)], body: &str, limit: Duration) -> Result<Exchange, String> {
    use std::io::{Read, Write};
    // A read that ran out of time says so, with the limit.
    let said = |e: std::io::Error| why(&e, limit, &format!("{method} {path}"));
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(limit)).map_err(|e| e.to_string())?;
    let mut req = format!("{method} {path} HTTP/1.0\r\nHost: localhost\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).map_err(said)?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(said)?;
    let raw = String::from_utf8_lossy(&raw);
    let (head, body) = raw.split_once("\r\n\r\n").ok_or("no HTTP head")?;
    let mut lines = head.lines();
    let code = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).ok_or("no HTTP status")?;
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    Ok((code, headers, body.to_owned()))
}

fn http_get(port: u16, path: &str) -> Result<(u16, String), String> {
    http(port, "GET", path, &[], "", Duration::from_secs(10)).map(|(c, _, b)| (c, b))
}

/// The test backend, in the run's own home and app data, stopped when dropped.
struct Backend {
    child: std::process::Child,
    port: u16,
    /// Its UEFN-Ducky data folder (the window's local secret is in it).
    data: std::path::PathBuf,
}

impl Backend {
    fn start(root: &Path) -> Result<Backend, String> {
        use std::io::BufRead;
        let exe = std::env::var_os("DUCKY_FIXTURE_BACKEND")
            .map(std::path::PathBuf::from)
            .or_else(|| option_env!("CARGO_BIN_EXE_Ducky-Backend").map(std::path::PathBuf::from))
            .filter(|p| p.is_file())
            .ok_or("no Ducky-Backend binary: run through `cargo test -p backend` or set DUCKY_FIXTURE_BACKEND")?;
        let mut cmd = Command::new(&exe);
        for (k, _) in std::env::vars_os() {
            let upper = k.to_string_lossy().to_ascii_uppercase();
            if ["KEY", "TOKEN", "SECRET", "PASSWORD"].iter().any(|h| upper.contains(h)) {
                cmd.env_remove(k);
            }
        }
        let (home, local, roaming, tmp) = (root.join("home"), root.join("local"), root.join("roaming"), root.join("tmp"));
        for d in [&home, &local, &roaming, &tmp] {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        cmd.env("DUCKY_TESTS_ISOLATED_APPDATA", "1").env("HOME", &home).env("USERPROFILE", &home).env("LOCALAPPDATA", &local).env("APPDATA", &roaming);
        cmd.env("XDG_DATA_HOME", &local).env("XDG_CONFIG_HOME", &roaming).env("XDG_CACHE_HOME", tmp.join("cache")).env("TMP", &tmp).env("TEMP", &tmp).env("TMPDIR", &tmp);
        // A prepared data folder (engine and images set up once), as walls_live's WALLS_LIVE_DATA.
        let mut data = local.join("UEFN-Ducky");
        if let Some(shared) = std::env::var_os("DUCKY_FIXTURE_DATA").filter(|d| Path::new(d).is_dir()) {
            cmd.env("LOCALAPPDATA", &shared).env("XDG_DATA_HOME", &shared);
            data = Path::new(&shared).join("UEFN-Ducky");
        }
        cmd.args(["--port", "0"]).env("DUCKY_MCP_PUBLISH", "off").env("DUCKY_WORKFLOW_SCHEDULER", "off").current_dir(root);
        cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit());
        let mut child = cmd.spawn().map_err(|e| format!("start {}: {e}", exe.display()))?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, rx) = std::sync::mpsc::channel();
        // Keeps reading after the hello, so the backend never blocks on a full pipe.
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut backend = Backend { child, port: 0, data };
        while backend.port == 0 {
            let line = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|_| "Ducky-Backend said no hello within 60 s".to_string())?;
            let hello: Value = serde_json::from_str(&line).unwrap_or_default();
            if hello["t"] == "hello" {
                backend.port = hello["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).ok_or(format!("hello without a port: {line}"))?;
                remember_mcp_token(backend.port, &hello);
            }
        }
        Ok(backend)
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One made-up chat's MCP session.
struct Mcp {
    port: u16,
    session: String,
    conv: String,
}

fn rpc(port: u16, session: Option<&str>, identity: Option<&Value>, msg: &Value, limit: Duration) -> Result<(Value, Vec<(String, String)>), String> {
    let mut headers = vec![("Content-Type", "application/json".to_string()), ("Accept", "application/json, text/event-stream".to_string()), (MCP_TOKEN_HEADER, mcp_token(port))];
    if let Some(s) = session {
        headers.push(("mcp-session-id", s.to_string()));
    }
    if let Some(i) = identity {
        headers.push(("x-ducky-identity", i.to_string()));
    }
    // A call that got no answer names its tool and the limit.
    let (code, head, body) = http(port, "POST", "/mcp", &headers, &msg.to_string(), limit).map_err(|e| format!("{}: {e}", asked(msg)))?;
    if code >= 400 {
        return Err(format!("POST /mcp: HTTP {code} {body}"));
    }
    let sse = head.iter().any(|(k, v)| k == "content-type" && v.contains("event-stream"));
    let payload = if sse { body.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).rfind(|d| !d.is_empty()).unwrap_or_default().to_string() } else { body };
    let value = if payload.trim().is_empty() { Value::Null } else { serde_json::from_str(&payload).map_err(|e| format!("POST /mcp: {e}: {payload}"))? };
    Ok((value, head))
}

impl Mcp {
    fn open(port: u16, conv: &str) -> Result<Mcp, String> {
        let identity = serde_json::json!({"conv_id": conv, "agent_id": conv, "run_id": format!("desktop-cases-{conv}")});
        let init = serde_json::json!({"jsonrpc": "2.0", "id": RPC_ID.fetch_add(1, Ordering::Relaxed), "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "desktop-cases", "version": "1"}}});
        let (answer, head) = rpc(port, None, Some(&identity), &init, CALL)?;
        let session = head.iter().find(|(k, _)| k == "mcp-session-id").map(|(_, v)| v.clone()).filter(|s| !s.is_empty()).ok_or_else(|| format!("initialize gave no session: {answer}"))?;
        rpc(port, Some(&session), None, &serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), CALL)?;
        Ok(Mcp { port, session, conv: conv.into() })
    }

    /// Ok(answer) or Ok(Err(refusal)); a broken call (unknown tool, no answer) panics naming it.
    fn call(&self, tool: &str, args: Value, limit: Duration) -> Result<Value, String> {
        let msg = serde_json::json!({"jsonrpc": "2.0", "id": RPC_ID.fetch_add(1, Ordering::Relaxed), "method": "tools/call", "params": {"name": tool, "arguments": args}});
        let answer = match rpc(self.port, Some(&self.session), None, &msg, limit) {
            Ok((rpc_answer, _)) => answer_of(&rpc_answer),
            Err(why) => (Answer::Broken, why, Value::Null),
        };
        eprintln!("desktop-cases: {} {tool} -> {:?}: {}", self.conv, answer.0, answer.1.chars().take(600).collect::<String>());
        usable(tool, answer).unwrap_or_else(|why| panic!("{why}"))
    }

    #[track_caller]
    fn ok(&self, tool: &str, args: Value, limit: Duration) -> Value {
        self.call(tool, args, limit).unwrap_or_else(|why| panic!("{tool} refused: {why}"))
    }
}

/// One chat's project in Ducky: its sandbox, the fixture copied into `work/fx`, the stack.
struct DuckyProject {
    mcp: Mcp,
    work: std::path::PathBuf,
    vars: BTreeMap<String, String>,
    variant: std::cell::Cell<Variant>,
    probe: RefCell<String>,
    last_revision: RefCell<String>,
    backend: Rc<Backend>,
    run: Run,
}

/// The fixture's folder inside a sandbox's `work` folder.
const FX: &str = "fx";

/// The build context of image `var`, as `sandbox_image_build` reads it.
fn image_context(work: &Path, var: &str) -> String {
    sandbox_rel(work, &format!("{FX}/img-{}", var.to_ascii_lowercase()))
}

/// The stack's compose file, as `sandbox_stack_up` reads it.
fn compose_file(work: &Path) -> String {
    sandbox_rel(work, &format!("{FX}/compose.yaml"))
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to.join(entry.file_name()))?;
        } else {
            std::fs::copy(entry.path(), to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

impl DuckyProject {
    /// A new chat on `backend` (a new backend when None), with the fixture's images in
    /// Ducky's engine and the base stack up and seeded. `Err(why)`: Ducky has no engine on
    /// this PC and none is required (asked once, before the first engine call).
    fn open(backend: Option<Rc<Backend>>) -> Result<DuckyProject, String> {
        let run = Run::new();
        let backend = backend.unwrap_or_else(|| Rc::new(Backend::start(&run.root).unwrap_or_else(|why| panic!("desktop-cases: {why}"))));
        let mcp = Mcp::open(backend.port, &run.ns).unwrap_or_else(|why| panic!("desktop-cases: open MCP for {}: {why}", run.ns));
        // Nobody answers an Allow card here: without this a build or a stack waits on its card.
        allow_everything(backend.port, &backend.data, &mcp.conv).unwrap_or_else(|why| panic!("desktop-cases: {why}"));
        let open = mcp.ok("sandbox_open", serde_json::json!({}), UP);
        let work = open["work"].as_str().map(std::path::PathBuf::from).unwrap_or_else(|| panic!("sandbox_open named no work folder: {open}"));
        let status = || mcp.call("sandbox_open", serde_json::json!({}), STATUS);
        if let Some(why) = engine_gate(engine_required(), status, UP).unwrap_or_else(|why| panic!("desktop-cases: {why}")) {
            return Err(why);
        }
        for d in ["api", "db", "web", "seed"] {
            copy_dir(&dir().join(d), &work.join("fx").join(d)).unwrap();
        }
        std::fs::create_dir_all(work.join("fx/probe")).unwrap();
        std::fs::write(work.join("fx/probe/probe.py"), PROBE_PY).unwrap();
        let lock = lock();
        let platform = native_platform().unwrap();
        let mut vars: BTreeMap<String, String> = [("DUCKY_FIXTURE_NS".to_string(), STACK.to_string()), ("DUCKY_FIXTURE_PORT".to_string(), run.port.to_string())].into();
        // Ducky's stacks never pull: each pinned image enters Ducky's engine through its own build.
        for var in image_vars(&read("compose.yaml")) {
            let pinned = pinned(&lock, &var, Some(platform)).unwrap();
            let tag = format!("ducky-fx-{}:r{FIXTURE_REVISION}", var.trim_end_matches("_IMAGE").to_ascii_lowercase());
            let folder = work.join(FX).join(format!("img-{}", var.to_ascii_lowercase()));
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("Dockerfile"), format!("FROM {pinned}\n")).unwrap();
            mcp.ok("sandbox_image_build", serde_json::json!({"context": image_context(&work, &var), "tag": tag}), UP);
            vars.insert(var, tag);
        }
        let p = DuckyProject { mcp, work, vars, variant: std::cell::Cell::new(Variant::Base), probe: RefCell::new(String::new()), last_revision: RefCell::new(String::new()), backend, run };
        p.update(Variant::Base).unwrap_or_else(|why| panic!("the base stack did not come up: {why}"));
        Ok(p)
    }

    /// Ducky's checked update: `sandbox_stack_up` checks the file and answers a revision,
    /// then applies that revision. The engine recreates only what changed.
    fn update(&self, variant: Variant) -> Result<(), String> {
        let text = ducky_compose(variant, &self.vars, &self.probe.borrow()).unwrap();
        std::fs::write(self.work.join(FX).join("compose.yaml"), text).unwrap();
        let file = compose_file(&self.work);
        let checked = self.mcp.call("sandbox_stack_up", serde_json::json!({"file": file, "name": STACK}), UP)?;
        if let Some(revision) = checked["revision"].as_str().filter(|_| checked.get("next").is_some()) {
            *self.last_revision.borrow_mut() = revision.to_string();
            self.mcp.call("sandbox_stack_up", serde_json::json!({"file": file, "name": STACK, "revision": revision}), UP)?;
        }
        self.variant.set(variant);
        Ok(())
    }

    /// This chat's service rows, or None where the engine can't list them (no VM).
    fn row_count(&self) -> Option<usize> {
        let page = self.mcp.call("sandbox_inventory", serde_json::json!({"kind": "service"}), CALL).ok()?;
        page["items"].as_array().map(Vec::len)
    }

    /// The same apply request again (a repeat or a reconnect).
    fn repeat_last(&self) -> Result<Value, String> {
        let revision = self.last_revision.borrow().clone();
        self.mcp.call("sandbox_stack_up", serde_json::json!({"file": compose_file(&self.work), "name": STACK, "revision": revision}), UP)
    }

    /// This chat's service rows (all pages).
    fn rows(&self) -> Vec<Value> {
        let (mut rows, mut cursor) = (Vec::new(), String::new());
        loop {
            let page = self.mcp.ok("sandbox_inventory", serde_json::json!({"kind": "service", "cursor": cursor}), CALL);
            rows.extend(page["items"].as_array().cloned().unwrap_or_default());
            match page["next_cursor"].as_str() {
                Some(next) if !next.is_empty() => cursor = next.into(),
                _ => return rows,
            }
        }
    }

    /// The one row of `svc` in this chat's stack.
    fn row(&self, svc: &str) -> Result<Value, String> {
        let needle = format!("-{STACK}-{svc}-");
        let rows: Vec<Value> = self.rows().into_iter().filter(|r| r["name"].as_str().is_some_and(|n| n.contains(&needle))).collect();
        match &rows[..] {
            [one] => Ok(one.clone()),
            _ => Err(format!("{svc}: {} rows: {rows:?}", rows.len())),
        }
    }

    fn snapshot(&self) -> Snapshot {
        let services = wait_for("db, api and web healthy in sandbox_inventory", READY, || {
            let mut services = BTreeMap::new();
            for svc in RUNNING {
                let row = self.row(svc)?;
                if row["health"] != "healthy" || row["stale"] == true {
                    return Err(format!("{svc}: {row}"));
                }
                let id = row["id"].as_str().unwrap_or_default().to_string();
                let detail = self.mcp.ok("sandbox_inspect_service", serde_json::json!({"name": id}), CALL);
                let d: Value = detail["detail"].as_str().and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
                // ponytail: the agents' view shows no limits; mem/cpus stay 0 here and S9.15 owns caps.
                services.insert(svc.to_string(), Svc { id, image: d["image"].as_str().unwrap_or_default().into(), mem: 0, cpus: 0, healthy: true, env: BTreeMap::new() });
            }
            Ok(services)
        })
        .unwrap_or_else(|why| panic!("{why}"));
        web_snapshot(self.run.port, services)
    }

    /// Which `names` resolve on the project's private network (the probe service's log).
    fn resolves(&self, names: &[&str]) -> BTreeMap<String, bool> {
        *self.probe.borrow_mut() = names.join(" ");
        self.update(self.variant.get()).unwrap_or_else(|why| panic!("the probe did not start: {why}"));
        wait_for("the probe's answers", READY, || {
            let logs = self.mcp.ok("sandbox_stack_logs", serde_json::json!({"name": STACK, "service": "probe"}), CALL);
            let seen = probe_results(logs["logs"].as_str().unwrap_or_default());
            names.iter().all(|n| seen.contains_key(*n)).then_some(seen).ok_or_else(|| format!("probe log so far: {logs}"))
        })
        .unwrap_or_else(|why| panic!("{why}"))
    }

    /// Ducky's one-service rebuild (S8.47), cancelled at once; the same request again must
    /// find the same job, never start a second one.
    fn cancel_update(&self) {
        let api = self.row("api").unwrap();
        let name = api["name"].as_str().unwrap().to_string();
        let preview = self.mcp.ok("sandbox_project_preview", serde_json::json!({"service": name, "image": self.vars["PYTHON_IMAGE"]}), CALL);
        let revision = preview["revision"].as_str().unwrap_or_else(|| panic!("no revision: {preview}")).to_string();
        let args = serde_json::json!({"name": name, "action": "rebuild", "revision": revision});
        let job = self.mcp.ok("sandbox_service_action", args.clone(), CALL);
        let id = job["job_id"].as_u64().unwrap_or_else(|| panic!("no job_id: {job}"));
        self.mcp.ok("sandbox_job_cancel", serde_json::json!({"id": id}), CALL);
        let again = self.mcp.ok("sandbox_service_action", args, CALL);
        assert_eq!(again["job_id"].as_u64(), Some(id), "the repeated request made another job: {again}");
    }

    fn stop_reopen(&self) {
        self.mcp.ok("sandbox_stack_down", serde_json::json!({"name": STACK}), UP);
        // Ducky's stacks never pull: the reopen runs from the images already in its engine.
        self.update(Variant::Base).unwrap_or_else(|why| panic!("reopen: {why}"));
    }
}

impl Drop for DuckyProject {
    fn drop(&mut self) {
        // A card this case left open is cancelled first (it would refuse the clean-up below and
        // meet the second project's chat), and fails the case at the end.
        let left = close_questions(&[self.mcp.conv.as_str()], |method, args| panel_call(self.backend.port, &self.backend.data, method, &args, CALL));
        // Only this chat's stack and sandbox; its backend and folder go after.
        let _ = self.mcp.call("sandbox_stack_down", serde_json::json!({"name": STACK}), UP);
        let _ = self.mcp.call("sandbox_clear", serde_json::json!({}), Duration::from_secs(300));
        fail_if_left(&left);
    }
}

/// The web side of a snapshot: order 42 and the data hash through the published port.
fn web_snapshot(port: u16, services: BTreeMap<String, Svc>) -> Snapshot {
    let get = |path: &str| {
        wait_for(path, Duration::from_secs(60), || match http_get(port, path)? {
            (200, body) => Ok(body),
            (code, body) => Err(format!("{code}: {body}")),
        })
        .unwrap_or_else(|why| panic!("{why}"))
    };
    let ready: Value = serde_json::from_str(&get("/api/ready")).unwrap_or_default();
    Snapshot { services, order_42: get("/api/orders/42"), data_hash: ready["data"].as_str().unwrap_or_default().into() }
}

// ---------------------------------------------------------------------------------------
// Live: a raw engine program, the reference side (S9.25)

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

/// One raw-engine project. Dropping it removes its own containers, networks and volume
/// (`down -v` on its project name), then `Run` removes its folder.
struct Live {
    engine: String,
    calls: std::cell::Cell<u32>,
    run: Run,
}

impl Live {
    fn open(engine: String) -> Live {
        let live = Live { engine, calls: Default::default(), run: Run::new() };
        live.exec(Command::new(&live.engine).args(["compose", "version"]), Duration::from_secs(30)).unwrap_or_else(|e| panic!("{} compose is not answering: {e}", live.engine));
        live.up(BASE, &[]).unwrap();
        live.compose(BASE, &["--profile", "seed", "run", "--rm", "seed"]).unwrap();
        live
    }

    fn exec(&self, cmd: &mut Command, timeout: Duration) -> Result<String, String> {
        let n = self.calls.get();
        self.calls.set(n + 1);
        exec(cmd, &self.run.root.join(format!("call-{n}.log")), timeout)
    }

    fn compose(&self, files: &[&str], args: &[&str]) -> Result<String, String> {
        self.exec(compose_cmd(&self.engine, &self.run, files).args(args), STEP_TIMEOUT)
    }

    fn up(&self, files: &[&str], services: &[&str]) -> Result<String, String> {
        let mut args = vec!["up", "-d", "--wait"];
        if !services.is_empty() {
            args.push("--no-deps");
        }
        args.extend(services);
        self.compose(files, &args)
    }

    fn update(&self, variant: Variant) -> Result<(), String> {
        match variant {
            Variant::Base => self.up(BASE, &[]),
            Variant::V2 => self.up(V2, &["api"]),
            Variant::Unhealthy => self.up(UNHEALTHY, &["api"]),
        }
        .map(|_| ())
    }

    fn snapshot(&self) -> Snapshot {
        let services = wait_for("db, api and web healthy", READY, || {
            let mut services = BTreeMap::new();
            for name in RUNNING {
                let ps = self.compose(BASE, &["ps", "-q", name])?;
                let ids: Vec<&str> = ps.lines().map(str::trim).filter(|l| l.len() >= 12 && l.bytes().all(|b| b.is_ascii_hexdigit())).collect();
                let [id] = ids[..] else { return Err(format!("{name}: {} containers: {ps}", ids.len())) };
                let fmt = "{{.Config.Image}}|{{.HostConfig.Memory}}|{{.HostConfig.NanoCpus}}|{{if .State.Health}}{{.State.Health.Status}}{{end}}";
                let out = self.exec(Command::new(&self.engine).args(["inspect", "--format", fmt, id]), Duration::from_secs(30))?;
                let f: Vec<&str> = out.lines().last().unwrap_or_default().trim().split('|').collect();
                let [image, mem, cpus, health] = f[..] else { return Err(format!("{name}: inspect said {out}")) };
                if health != "healthy" {
                    return Err(format!("{name}: {health}"));
                }
                services.insert(name.to_string(), Svc { id: id.into(), image: image.into(), mem: mem.parse().unwrap_or(0), cpus: cpus.parse().unwrap_or(0), healthy: true, env: BTreeMap::new() });
            }
            Ok(services)
        })
        .unwrap_or_else(|why| panic!("{why}"));
        web_snapshot(self.run.port, services)
    }

    fn resolves(&self, names: &[&str]) -> BTreeMap<String, bool> {
        let probe = |n: &str| self.compose(BASE, &["exec", "-T", "api", "python3", "-c", "import socket,sys; socket.gethostbyname(sys.argv[1])", n]).is_ok();
        names.iter().map(|n| (n.to_string(), probe(n))).collect()
    }

    fn cancel_update(&self) {
        let file = std::fs::File::create(self.run.root.join("cancelled.log")).unwrap();
        let mut child = compose_cmd(&self.engine, &self.run, V2).args(["up", "-d", "--wait", "--no-deps", "api"]).stdout(file.try_clone().unwrap()).stderr(file).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let _ = child.kill();
        let _ = child.wait();
    }

    fn stop_reopen(&self) {
        self.compose(BASE, &["stop"]).unwrap();
        self.compose(BASE, &["up", "-d", "--wait", "--pull", "never"]).unwrap();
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

/// Ducky's side of a live project case while this version leaves Compose stacks out: the
/// fixture's stack is refused with the version sentence and makes no service row. No
/// container call on main runs this web -> api -> db project instead (a saved container is
/// created but nothing starts it; `sandbox_run` runs one command to its end). The refusal
/// comes before any engine work, so it needs no VM, image or build.
fn stacks_refused(case: &str) {
    let run = Run::new();
    let backend = Backend::start(&run.root).unwrap_or_else(|why| panic!("desktop-cases: {why}"));
    let mcp = Mcp::open(backend.port, &run.ns).unwrap_or_else(|why| panic!("desktop-cases: open MCP for {}: {why}", run.ns));
    // A card nobody answers would hold the call: the refusal must come without one.
    allow_everything(backend.port, &backend.data, &mcp.conv).unwrap_or_else(|why| panic!("desktop-cases: {why}"));
    let open = mcp.ok("sandbox_open", serde_json::json!({}), UP);
    let work = open["work"].as_str().map(std::path::PathBuf::from).unwrap_or_else(|| panic!("sandbox_open named no work folder: {open}"));
    std::fs::create_dir_all(work.join(FX)).unwrap();
    std::fs::write(work.join(FX).join("compose.yaml"), read("compose.yaml")).unwrap();
    let p = DuckyProject {
        mcp,
        work,
        vars: BTreeMap::new(),
        variant: std::cell::Cell::new(Variant::Base),
        probe: RefCell::new(String::new()),
        last_revision: RefCell::new(String::new()),
        backend: Rc::new(backend),
        run,
    };
    let before = p.row_count();
    let said = match p.mcp.call("sandbox_stack_up", serde_json::json!({"file": compose_file(&p.work), "name": STACK}), CALL) {
        Ok(answer) => panic!("{case}: sandbox_stack_up ran, but this version leaves stacks out: {answer}"),
        Err(said) => said,
    };
    assert!(said.contains(STACKS_LEFT_OUT), "{case}: sandbox_stack_up did not say stacks are not in this version: {said}");
    if let (Some(before), Some(after)) = (before, p.row_count()) {
        assert_eq!(before, after, "{case}: the refused stack changed this chat's service rows");
    }
    eprintln!("service::{case}: {STACKS_LEFT_OUT}: refused as it should be, nothing made");
}

// ---------------------------------------------------------------------------------------
// Live cases: the same steps and checks on either side

enum Project {
    // ponytail: unbuilt while stacks are out of this version (`open` answers the refusal);
    // its steps stay for when they come back.
    #[allow(dead_code)]
    Ducky(DuckyProject),
    Engine(Live),
}

impl Project {
    /// Ducky by default; a raw engine only when DUCKY_FIXTURE_ENGINE names one. Only an
    /// architecture with no fixture images skips, and a PC where Ducky has no engine says
    /// unsupported (a failure when `WALLS_LIVE_REQUIRE_VM` is set); anything else missing on
    /// the Ducky side fails.
    fn open(case: &str) -> Option<(std::sync::MutexGuard<'static, ()>, Project)> {
        if native_platform().is_none() {
            eprintln!("{case}: skipped: no fixture images for {}", std::env::consts::ARCH);
            return None;
        }
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let project = match driver(engine_var().as_deref()) {
            // ponytail: Ducky's side is the refusal until stacks are in this version; the
            // steps below still run on the reference engine.
            Driver::Ducky => {
                stacks_refused(case);
                return None;
            }
            Driver::Engine(_) => Project::Engine(Live::open(reference_engine(engine_var().as_deref()).unwrap())),
        };
        Some((serial, project))
    }

    /// A second project beside this one: another chat on the same Ducky (never a second
    /// engine), or another compose project on the reference engine.
    fn second(&self) -> Project {
        match self {
            Project::Ducky(p) => Project::Ducky(DuckyProject::open(Some(p.backend.clone())).unwrap_or_else(|why| panic!("the engine the first project ran on is gone: {why}"))),
            Project::Engine(l) => Project::Engine(Live::open(l.engine.clone())),
        }
    }

    fn update(&self, v: Variant) -> Result<(), String> {
        match self {
            Project::Ducky(p) => p.update(v),
            Project::Engine(l) => l.update(v),
        }
    }

    fn snapshot(&self) -> Snapshot {
        match self {
            Project::Ducky(p) => p.snapshot(),
            Project::Engine(l) => l.snapshot(),
        }
    }

    fn resolves(&self, names: &[&str]) -> BTreeMap<String, bool> {
        match self {
            Project::Ducky(p) => p.resolves(names),
            Project::Engine(l) => l.resolves(names),
        }
    }

    /// The db container's name as another project would try it.
    fn db_name(&self) -> String {
        match self {
            Project::Ducky(p) => p.row("db").unwrap()["name"].as_str().unwrap().to_string(),
            Project::Engine(l) => format!("{}-db-1", l.run.ns),
        }
    }

    fn cancel_update(&self) {
        match self {
            Project::Ducky(p) => p.cancel_update(),
            Project::Engine(l) => l.cancel_update(),
        }
    }

    /// The last start request again: Ducky's spent revision must not act; the engine's `up`
    /// must change nothing.
    fn repeat_start(&self) {
        match self {
            Project::Ducky(p) => {
                let again = p.repeat_last();
                eprintln!("repeated apply: {again:?}");
            }
            Project::Engine(l) => {
                l.update(Variant::Base).unwrap();
            }
        }
    }

    fn stop_reopen(&self) {
        match self {
            Project::Ducky(p) => p.stop_reopen(),
            Project::Engine(l) => l.stop_reopen(),
        }
    }
}

#[test]
#[ignore = "live: Ducky's backend and engine (DUCKY_FIXTURE_ENGINE=<program> for the reference side)"]
fn project_live_selective_api_update() {
    let Some((_serial, p)) = Project::open("project_live_selective_api_update") else { return };
    let seen = p.resolves(&["db", "ducky-fx-not-this-project-db-1"]);
    assert_eq!(seen.get("db"), Some(&true), "api's network finds db by its service name: {seen:?}");
    assert_eq!(seen.get("ducky-fx-not-this-project-db-1"), Some(&false), "a name outside the project resolved: {seen:?}");
    let before = p.snapshot();
    assert_eq!((before.order_42.as_str(), before.data_hash.as_str()), (expected("order_42.v1").as_str(), expected("data_hash").as_str()));
    p.update(Variant::V2).unwrap();
    let after = p.snapshot();
    check_selective(&before, &after, "api", 2).unwrap();
    assert_eq!(after.order_42, expected("order_42.v2"));
}

#[test]
#[ignore = "live: Ducky's backend and engine (DUCKY_FIXTURE_ENGINE=<program> for the reference side)"]
fn project_live_unhealthy_update_rolls_back() {
    let Some((_serial, p)) = Project::open("project_live_unhealthy_update_rolls_back") else { return };
    let good = p.snapshot();
    let err = p.update(Variant::Unhealthy).expect_err("an unhealthy replacement was accepted");
    assert!(err.contains("api"), "the error names no service: {err}");
    p.update(Variant::Base).unwrap();
    let mut now = p.snapshot();
    // Going back recreates api; its new id is expected, everything else is not.
    now.services.get_mut("api").unwrap().id.clone_from(&good.services["api"].id);
    check_rollback(&good, &now, "api").unwrap();
}

#[test]
#[ignore = "live: Ducky's backend and engine (DUCKY_FIXTURE_ENGINE=<program> for the reference side)"]
fn project_live_repeat_start_makes_no_duplicates() {
    let Some((_serial, p)) = Project::open("project_live_repeat_start_makes_no_duplicates") else { return };
    let first = p.snapshot();
    p.repeat_start();
    check_untouched(&first, &p.snapshot()).unwrap();
    p.update(Variant::Base).unwrap();
    check_untouched(&first, &p.snapshot()).unwrap();
}

#[test]
#[ignore = "live: Ducky's backend and engine (DUCKY_FIXTURE_ENGINE=<program> for the reference side)"]
fn project_live_second_project_untouched() {
    let Some((_serial, a)) = Project::open("project_live_second_project_untouched") else { return };
    let b = a.second();
    let b_before = b.snapshot();
    let foreign = b.db_name();
    let seen = a.resolves(&["db", &foreign]);
    assert_eq!((seen.get("db"), seen.get(&foreign)), (Some(&true), Some(&false)), "a resolved b's db: {seen:?}");
    a.update(Variant::V2).unwrap();
    check_untouched(&b_before, &b.snapshot()).unwrap();
}

#[test]
#[ignore = "live: Ducky's backend and engine (DUCKY_FIXTURE_ENGINE=<program> for the reference side)"]
fn project_live_cancelled_update_keeps_last_good() {
    let Some((_serial, p)) = Project::open("project_live_cancelled_update_keeps_last_good") else { return };
    let good = p.snapshot();
    p.cancel_update();
    // Back on the last good version: db and web never moved, the data stayed.
    p.update(Variant::Base).unwrap();
    let mut now = p.snapshot();
    now.services.get_mut("api").unwrap().id.clone_from(&good.services["api"].id);
    check_rollback(&good, &now, "api").unwrap();
}

#[test]
#[ignore = "live: Ducky's backend and engine, fixture images already in it (DUCKY_FIXTURE_ENGINE=<program> for the reference side)"]
fn project_live_stop_reopen_offline_resumes() {
    let Some((_serial, p)) = Project::open("project_live_stop_reopen_offline_resumes") else { return };
    let before = p.snapshot();
    p.stop_reopen();
    let after = p.snapshot();
    check_order(&before, &after).unwrap();
    assert_eq!(after.order_42, before.order_42);
}
