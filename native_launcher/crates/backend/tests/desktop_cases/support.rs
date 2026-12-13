//! The desktop test project (tests/fixtures/desktop): its pinned images, one run's owned
//! namespace, port, record and cleanup, and the preflight refusals. No container engine is
//! touched here: engine owners start the project with `Run::env()` and note what they saw.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Bumped with every change to the fixture's images, sources or seed.
pub const FIXTURE_REVISION: u64 = 1;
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

static RUNS: AtomicU32 = AtomicU32::new(0);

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
        let ns = format!("ducky-fx-{}-{}-{nanos:x}", std::process::id(), RUNS.fetch_add(1, Ordering::Relaxed));
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("desktop-fixture").join(&ns);
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(root.join(OWNER_FILE), &ns).unwrap();
        // ponytail: the port is free when picked, not held; the engine binding it later can race.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let record = json!({"ns": ns, "revision": FIXTURE_REVISION, "lock": lock_hash(), "engine": engine_tag(),
            "platform": native_platform(), "port": port, "volume": format!("{ns}-data"),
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
