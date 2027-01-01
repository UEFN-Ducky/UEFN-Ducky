//! `sandbox_overview` (S8.12): the small summary the menu and the Apps view show, read from
//! the shared [`Inventory`] cache. Never probes, so a closed menu polling it starts nothing.
//!
//! A kind never listed successfully counts `null` (unknown), never 0.
//!
//! S8.12: [`sandbox_overview`] answers the tab's one call: each sandbox (also one with only
//! a clone or worktree), its size from the 30 s [`Sizes`] store, its rows with process
//! figures, the VM's state and the permitted images.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Map, Value};

use super::inventory::{engine_word, system_clock, Clock, Inventory, Row};
use super::paths;
use super::rows::{chat_rows, merge_apps};
use super::vm::EngineState;

pub fn overview(inv: &Inventory) -> Value {
    let snaps = inv.snapshots();
    let mut counts = Map::new();
    for s in &snaps {
        counts.insert(s.kind.clone(), if s.known { json!(s.rows.len()) } else { Value::Null });
    }
    let service = snaps.iter().find(|s| s.kind == "service");
    let running: Vec<String> = service.filter(|s| s.live).map(|s| s.rows.iter().filter(|r| r.state == "running").map(|r| r.name.clone()).collect()).unwrap_or_default();
    let apps = match service {
        Some(s) if s.known => {
            let running = if s.live { s.rows.iter().filter(|r| r.state == "running").count() } else { 0 };
            json!({"total": s.rows.len(), "running": running, "saved": if s.live { 0 } else { s.rows.len() }})
        }
        _ => json!({"total": null, "running": null, "saved": null}),
    };
    let engine = engine_word(&inv.engine());
    let rows = snaps.iter().filter(|s| s.known).map(|s| s.rows.len()).sum();
    let wall = match super::walls::level::measured() {
        Some(super::walls::level::Level::Native(_)) => "native",
        Some(super::walls::level::Level::Vm) => "linux_vm",
        _ => "none",
    };
    let state = super::resource_control::now();
    let budgets = super::resource_control::budgets();
    let auto = |b: super::settings::Budget| b.memory_gb == 0.0 && b.cores == 0;
    let budgets = [
        ("containers", auto(state.settings.containers), budgets.containers),
        ("clusters", auto(state.settings.clusters), budgets.clusters),
        ("apps", auto(state.settings.apps), budgets.apps),
    ];
    let mut out = contract(engine, rows, wall, &budgets.map(|(kind, auto, b)| (kind, auto, b.memory_mb, b.cpus)));
    // The Limits dialog: each figure's own Automatic, and who holds the budget.
    let held = super::resource_control::held_by_os(state.level);
    let more = [(state.settings.containers, held.containers), (state.settings.clusters, held.clusters), (state.settings.apps, held.apps)];
    for (row, (set, by_os)) in out.get_mut("budgets").and_then(Value::as_array_mut).into_iter().flatten().zip(more) {
        row["auto_memory"] = json!(set.memory_gb == 0.0);
        row["auto_cpus"] = json!(set.cores == 0);
        row["enforced_by"] = json!(if by_os { "os" } else { "watchdog" });
    }
    out.insert("pc_memory_mb".into(), json!(state.pc_mb));
    out.extend([
        ("ok".to_string(), json!(true)),
        ("engine".to_string(), json!(engine)),
        ("counts".to_string(), Value::Object(counts)),
        ("apps".to_string(), apps),
        // The engine bar and its updates are the shared machine's.
        ("vm".to_string(), vm_info(&inv.engine(), running, super::vm::engine::started().and_then(|engine| engine.upgrade()))),
        ("stale".to_string(), json!(snaps.iter().any(|s| s.stale))),
        ("last_seen_ms".to_string(), json!(snaps.iter().filter_map(|s| s.last_seen_ms).min())),
        ("live".to_string(), json!(!snaps.is_empty() && snaps.iter().all(|s| s.live))),
    ]);
    Value::Object(out)
}

/// The tab's `vm` (EngineBar's `SandboxVmInfo`) from the engine's health read, which never
/// starts it; null ("not set up") only when it isn't installed. Without it a running VM read
/// "not set up" (S9.23 rerun 5).
/// `upgrade`: an engine update that waits or failed (`vm::upgrade::shown`), left out when none.
// ponytail: no machine_mb here, reading the disk image's size is the VM owner's figure.
fn vm_info(state: &EngineState, running: Vec<String>, upgrade: Option<Value>) -> Value {
    let mut info = match state {
        EngineState::Absent => Value::Null,
        EngineState::Ready => json!({"state": "running", "running": running}),
        EngineState::Starting => json!({"state": "starting", "running": running}),
        EngineState::Refused { reason, fix } => json!({"state": "unavailable", "reason": reason, "fix": fix}),
        _ => json!({"state": "stopped"}),
    };
    if let (true, Some(upgrade)) = (info.is_object(), upgrade) {
        info["upgrade"] = upgrade;
    }
    info
}

/// [`overview`]'s `apps` with this PC's running sandbox apps added: the `app` rows
/// `sandbox_rows` lists (`rows::native_rows`, one per running program). The engine's service
/// rows alone were counted, so a running app read `total:0, running:0` (S9.12). An engine
/// count never listed stays unknown (`null`).
pub fn add_native_apps(out: &mut Value, running_apps: usize) {
    let apps = &mut out["apps"];
    for key in ["total", "running"] {
        if let Some(n) = apps[key].as_u64() {
            apps[key] = json!(n as usize + running_apps);
        }
    }
}

/// The actions every row offers while the engine runs; a stopped one starts, deletes and inspects.
/// `pull` too: without it Run image said "This PC's container engine can't pull images" on an
/// engine that had just pulled two.
const SUPPORTS_RUNNING: [&str; 11] = ["start", "stop", "restart", "delete", "pull", "preview", "terminal", "inspect", "backup", "restore", "transfer"];
const SUPPORTS_STOPPED: [&str; 3] = ["start", "delete", "inspect"];
/// The panel is a local caller ([`super::panel`] refuses a remote one first): it may do all of it.
const PERMISSIONS: [&str; 8] = ["view", "act", "settings", "terminal", "transfer", "backup", "restore", "recover"];

/// The fields the tab's `SandboxOverview` contract reads beyond the counts. An answer without
/// `supports` crashed the Sandbox tab once it had a row ("reading 'includes'").
fn contract(engine: &str, rows: usize, wall: &str, budgets: &[(&str, bool, u64, u32)]) -> Map<String, Value> {
    let os = match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "macos",
        _ => "linux",
    };
    let supports: &[&str] = if engine == "ready" { &SUPPORTS_RUNNING } else { &SUPPORTS_STOPPED };
    let budgets: Vec<Value> = budgets.iter().map(|(kind, auto, memory_mb, cpus)| json!({"kind": kind, "auto": auto, "memory_mb": memory_mb, "cpus": cpus})).collect();
    let fields = json!({
        "os": os,
        "wall": wall,
        // ponytail: no version read here (it would ask the engine); '' is the contract's "not known".
        "engine_version": "",
        "budgets": budgets,
        "rows": rows,
        "supports": supports,
        "permissions": PERMISSIONS,
    });
    match fields {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

// ── S8.12: every sandbox and what is in it, for the tab ──────────────────────────────────

/// Sizes are fresh this long; older ones answer null and are measured again.
pub const SIZE_TTL_MS: u64 = 30_000;
/// A size the tab shows is measured again after this long.
pub const SHOWN_TTL_MS: u64 = 10 * 60_000;
const WARN_BYTES: u64 = 5 * 1024 * 1024 * 1024;

fn mb(bytes: u64) -> f64 {
    ((bytes as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0
}

#[derive(Default)]
struct SizeState {
    known: HashMap<String, (u64, u64)>,
    queue: VecDeque<String>,
    busy: bool,
}

/// The 30 s size store. Asking for a size it doesn't hold answers None and queues the
/// sandbox; one background thread measures the queue one sandbox at a time.
pub struct Sizes {
    state: Mutex<SizeState>,
    measure: Arc<dyn Fn(&str) -> u64 + Send + Sync>,
    clock: Clock,
}

impl Sizes {
    pub fn new(measure: Arc<dyn Fn(&str) -> u64 + Send + Sync>, clock: Clock) -> Arc<Self> {
        Arc::new(Self { state: Mutex::default(), measure, clock })
    }

    /// Sandbox folders on disk (`paths::dir_size`, the same 200 000-file cap as `size_of`).
    pub fn production() -> Arc<Self> {
        Self::new(Arc::new(|conv| paths::sandbox_dir(conv, false).map_or(0, |dir| paths::dir_size(&dir, 200_000))), system_clock())
    }

    fn lock(&self) -> MutexGuard<'_, SizeState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The size if measured in the last [`SIZE_TTL_MS`], else None (and it gets measured).
    pub fn get(self: &Arc<Self>, conv_id: &str) -> Option<u64> {
        let now = (self.clock)();
        let s = self.lock();
        if let Some((at, bytes)) = s.known.get(conv_id) {
            if now.saturating_sub(*at) < SIZE_TTL_MS {
                return Some(*bytes);
            }
        }
        self.measure_soon(s, conv_id);
        None
    }

    /// The last size measured, however old (None: never). One older than [`SHOWN_TTL_MS`] is
    /// measured again meanwhile: the tab lists every sandbox every few seconds, and a walk over
    /// each folder that often would keep the disk busy.
    pub fn shown(self: &Arc<Self>, conv_id: &str) -> Option<u64> {
        let now = (self.clock)();
        let s = self.lock();
        let last = s.known.get(conv_id).copied();
        if last.is_none_or(|(at, _)| now.saturating_sub(at) >= SHOWN_TTL_MS) {
            self.measure_soon(s, conv_id);
        }
        last.map(|(_, bytes)| bytes)
    }

    fn measure_soon(self: &Arc<Self>, mut s: MutexGuard<'_, SizeState>, conv_id: &str) {
        if !s.queue.iter().any(|q| q == conv_id) {
            s.queue.push_back(conv_id.to_string());
        }
        if !s.busy {
            s.busy = true;
            let me = self.clone();
            std::thread::spawn(move || me.drain());
        }
    }

    fn drain(&self) {
        loop {
            let Some(conv) = ({
                let mut s = self.lock();
                let next = s.queue.pop_front();
                s.busy = next.is_some();
                next
            }) else {
                return;
            };
            let bytes = (self.measure)(&conv);
            let at = (self.clock)();
            self.lock().known.insert(conv, (at, bytes));
        }
    }
}

/// `podman image ls --format json` as inventory rows (kind `image`); `detail` holds
/// `{size_mb, created, conv_id, own, names}`; `names` is every name the image has (a pull
/// by tag and by digest gives one image two). `platform` is there when Podman lists it.
/// Podman prints an image once per tag, each time with all its names: one row here. Every
/// image Ducky builds has two tags.
pub fn parse_images(text: &str) -> Result<Vec<Row>, String> {
    let list: Vec<Value> = serde_json::from_str(text).map_err(|e| format!("podman image ls answered something unreadable: {e}"))?;
    let mut seen = std::collections::HashSet::new();
    Ok(list
        .iter()
        .filter(|i| i["Id"].as_str().is_none_or(|id| seen.insert(id.to_string())))
        .map(|i| {
            let names: Vec<&str> = [&i["Names"], &i["RepoTags"]].into_iter().find_map(|v| v.as_array().filter(|a| !a.is_empty())).into_iter().flatten().filter_map(Value::as_str).collect();
            let name = names.first().copied().unwrap_or_default().to_string();
            let conv = i["Labels"]["ducky.chat"].as_str().unwrap_or_default().to_string();
            // Ducky's own box image, by its exact repo. The label `ducky.box` decides only where no
            // name is left (an old one a newer took the tag of): an image built on it has it too.
            let labelled = i["Labels"]["ducky.box"].as_str().is_some_and(|v| !v.is_empty());
            let own = names.iter().any(|n| super::vm::engine::is_box_repo(n)) || (labelled && names.is_empty() && conv.is_empty());
            let platform = match (i["Os"].as_str(), i["Arch"].as_str()) {
                (Some(os), Some(arch)) if !os.is_empty() && !arch.is_empty() => format!("{os}/{arch}"),
                _ => String::new(),
            };
            let detail = json!({
                "platform": platform,
                "size_mb": mb(i["Size"].as_u64().unwrap_or(0)), "created": i["Created"].as_f64().unwrap_or(0.0),
                "conv_id": conv, "own": own, "names": names,
            });
            Row { id: i["Id"].as_str().unwrap_or_default().to_string(), kind: "image".into(), name, owner_chat: conv, state: String::new(), detail: detail.to_string() }
        })
        .collect())
}

/// What the VM side knows that the inventory doesn't (all optional until its owner fills it).
#[derive(Clone, Debug, Default)]
pub struct VmFigures {
    pub why: String,
    pub progress: Option<f64>,
    pub machine_mb: Option<f64>,
    pub k8s_mb: Option<f64>,
}

/// What `sandbox_overview` is built from; the callers that own each part pass it in.
pub struct Inputs<'a> {
    /// `paths::list_sandboxes()` rows; `walls`, `walls_why`, `networks`, `worktrees` and
    /// `pictures` are copied when present.
    pub sandboxes: Vec<Value>,
    /// The Apps menu's own rows (`app_rows`), each with `conv_id` and, for a program,
    /// `pid`, `command`, `cwd` and `env`.
    pub apps: Vec<Value>,
    /// The shared S8.24 sampler: a pid's `(memory_mb, cpu_percent)`.
    pub figures: &'a dyn Fn(i64) -> (Option<f64>, Option<f64>),
    pub title: &'a dyn Fn(&str) -> String,
    pub vm: VmFigures,
}

/// One row for the tab: the Apps menu's fields plus process figures. `env` leaves as its
/// names only.
fn with_figures(mut row: Value, figures: &dyn Fn(i64) -> (Option<f64>, Option<f64>)) -> Value {
    let mut names: Vec<String> = match row.get("env") {
        Some(Value::Object(env)) => env.keys().cloned().collect(),
        Some(Value::Array(list)) => list.iter().filter_map(|e| e.as_str()).map(|e| e.split('=').next().unwrap_or_default().to_string()).collect(),
        _ => Vec::new(),
    };
    names.sort();
    if let Some(obj) = row.as_object_mut() {
        obj.remove("env");
    }
    let pid = row["pid"].as_i64().filter(|p| *p > 0);
    let (memory, cpu) = pid.map(figures).unwrap_or((None, None));
    row["pid"] = pid.map_or(Value::Null, |p| json!(p));
    for key in ["command", "cwd"] {
        if row[key].is_null() {
            row[key] = json!("");
        }
    }
    row["env_names"] = json!(names);
    row["memory_mb"] = json!(memory);
    row["cpu_percent"] = json!(cpu);
    row
}

/// `sandbox_overview()`: `{ok, vm, sandboxes, images, totals}` in one call. Reads the shared
/// inventory only: listing never starts the VM. While the VM's rows aren't current they
/// leave as `saved_rows` / `saved_images`, apart from the (empty) live lists.
pub fn sandbox_overview(inv: &Inventory, sizes: &Arc<Sizes>, input: Inputs) -> Value {
    inv.touch(); // the tab is reading: keep the timer loop running
    let live = inv.snapshot("service").is_some_and(|s| s.live);
    let containers = chat_rows(inv);
    let images_snap = inv.snapshot("image");
    let images_live = images_snap.as_ref().is_some_and(|s| s.live);
    let in_use: Vec<&str> = containers.iter().flat_map(|c| {
        let own = c["image"].as_str().into_iter();
        let svcs = c["services"].as_array().into_iter().flatten().filter_map(|s| s["image"].as_str());
        own.chain(svcs).collect::<Vec<_>>()
    }).collect();
    let images: Vec<Value> = images_snap
        .iter()
        .flat_map(|s| s.rows.iter())
        .filter_map(|r| {
            let d: Value = serde_json::from_str(&r.detail).ok()?;
            let own = d["own"] == true;
            // Only images a chat built (labelled) and Ducky's own box image are listed.
            (own || !r.owner_chat.is_empty()).then(|| {
                let short = r.name.rsplit('/').next().unwrap_or(&r.name).trim_end_matches(":latest");
                json!({
                    "id": r.id, "name": r.name, "size_mb": d["size_mb"], "platform": d["platform"], "created": d["created"], "conv_id": r.owner_chat,
                    "in_use": in_use.iter().any(|u| *u == r.name || *u == r.id || u.trim_end_matches(":latest") == short), "own": own,
                })
            })
        })
        .collect();

    let mut total_bytes = 0u64;
    let mut unmeasured = 0usize;
    let (mut row_count, mut running) = (0usize, 0usize);
    let sandboxes: Vec<Value> = input
        .sandboxes
        .iter()
        .map(|sb| {
            let conv = sb["conv_id"].as_str().unwrap_or_default();
            let size = sizes.get(conv);
            match size {
                Some(b) => total_bytes += b,
                None => unmeasured += 1,
            }
            let apps: Vec<Value> = input.apps.iter().filter(|a| a["conv_id"] == conv).cloned().collect();
            let mine: Vec<Value> = containers.iter().filter(|c| c["conv_id"] == conv).cloned().collect();
            let (now, saved) = if live { (mine, Vec::new()) } else { (Vec::new(), mine) };
            let rows: Vec<Value> = merge_apps(apps, now, input.title).into_iter().map(|r| with_figures(r, input.figures)).collect();
            let saved: Vec<Value> = saved.into_iter().map(|r| with_figures(r, input.figures)).collect();
            row_count += rows.len();
            running += rows.iter().filter(|r| r["running"] == true).count();
            let copy = |key: &str, empty: Value| if sb[key].is_null() { empty } else { sb[key].clone() };
            json!({
                "conv_id": conv, "chat": (input.title)(conv), "path": sb["path"], "work": copy("work", Value::Null),
                "size_mb": size.map(mb), "size_warning": size.is_some_and(|b| b > WARN_BYTES), "last_used": sb["last_used"],
                "walls": copy("walls", json!("")), "walls_why": copy("walls_why", json!("")), "networks": copy("networks", json!([])),
                "worktrees": copy("worktrees", json!([])), "pictures": copy("pictures", json!([])), "rows": rows, "saved_rows": saved,
            })
        })
        .collect();

    let images_mb: Option<f64> = images_snap.as_ref().filter(|s| s.known).map(|s| {
        s.rows.iter().filter_map(|r| serde_json::from_str::<Value>(&r.detail).ok()?["size_mb"].as_f64()).sum()
    });
    let engine = inv.engine();
    let (images, saved_images) = if images_live { (images, Vec::new()) } else { (Vec::new(), images) };
    json!({
        "ok": true,
        "vm": {
            "state": engine_word(&engine), "why": input.vm.why, "progress": input.vm.progress, "machine_mb": input.vm.machine_mb,
            "images_mb": images_mb, "k8s_mb": input.vm.k8s_mb, "containers": if live { json!(containers.len()) } else { Value::Null },
            "stale": inv.snapshots().iter().any(|s| s.stale), "last_seen_ms": inv.snapshot("service").and_then(|s| s.last_seen_ms),
        },
        "sandboxes": sandboxes,
        "images": images,
        "saved_images": saved_images,
        "totals": {
            "sandboxes": input.sandboxes.len(), "size_mb": mb(total_bytes), "unmeasured": unmeasured,
            "rows": row_count, "running": running,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::inventory::tests::{fake_clock, setup};
    use crate::sandbox::vm::EngineState;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn the_overview_answers_every_field_the_tabs_contract_requires() {
        let ts = include_str!("../../../../../ducky_app/frontend/ui_web/web/src/types/panel/sandbox.ts");
        let body = ts.split("export interface SandboxOverview {").nth(1).and_then(|rest| rest.split("\n}").next()).expect("the contract");
        let required: Vec<&str> = body
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('/') && !l.starts_with('*'))
            .filter_map(|l| l.split_once(':').map(|(name, _)| name))
            .filter(|name| !name.ends_with('?') && !name.is_empty())
            .collect();
        assert!(required.contains(&"supports") && required.contains(&"permissions"), "{required:?}");
        let mut answer = contract("ready", 2, "native", &[("containers", true, 4096, 4)]);
        answer.insert("engine".into(), json!("ready"));
        for key in &required {
            assert!(answer.contains_key(*key), "the overview lacks `{key}`: {answer:?}");
        }
        assert!(answer["supports"].as_array().unwrap().iter().any(|a| a == "terminal"));
        assert!(answer["supports"].as_array().unwrap().iter().any(|a| a == "pull"), "a running engine pulls");
        let stopped = contract("stopped", 0, "none", &[]);
        assert_eq!(stopped["supports"], json!(["start", "delete", "inspect"]), "a stopped engine still answers a list");
        assert_eq!(answer["budgets"][0], json!({"kind": "containers", "auto": true, "memory_mb": 4096, "cpus": 4}));
    }

    const PS: &str = r#"[
      {"Id":"a1","Names":["shop-web-1"],"Image":"localhost/shop:latest","State":"running","Created":1700000300,
       "Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"web"},
       "Ports":[{"host_port":5173,"range":1}],"Networks":["shop_default"]}
    ]"#;
    const IMAGES: &str = r#"[
      {"Id":"i1","Names":["localhost/shop:latest"],"Size":104857600,"Created":1700000000,"Labels":{"ducky.chat":"chat-a"}},
      {"Id":"i2","Names":["localhost/ducky-box:3"],"Size":209715200,"Created":1700000001},
      {"Id":"i3","Names":["docker.io/someone/private:1"],"Size":1,"Created":1}
    ]"#;

    fn sandboxes() -> Vec<Value> {
        vec![
            json!({"conv_id": "chat-a", "path": "C:/sb/chat-a", "last_used": 10.0, "walls": "native", "worktrees": []}),
            json!({"conv_id": "chat-b", "path": "C:/sb/chat-b", "last_used": 5.0, "worktrees": [{"repo": "r", "path": "p"}]}),
        ]
    }

    fn apps() -> Vec<Value> {
        vec![json!({"conv_id": "chat-a", "name": "vite", "running": true, "pid": 42, "ports": [5174], "launched": 9.0,
                    "command": "npm run dev", "cwd": "work", "env": {"API_KEY": "sk-secret-value", "PORT": "5174"}})]
    }

    fn sizes_now(bytes: u64) -> Arc<Sizes> {
        let s = Sizes::new(Arc::new(move |_| bytes), fake_clock().0);
        for conv in ["chat-a", "chat-b"] {
            s.lock().known.insert(conv.into(), (1_000_000, bytes));
        }
        s
    }

    fn loaded(engine: EngineState) -> (Arc<Inventory>, Arc<crate::sandbox::inventory::tests::FakeProbe>) {
        let (inv, probe, _) = setup(engine, 0);
        let mut rows = crate::sandbox::rows::parse_ps(PS).unwrap();
        rows.extend(parse_images(IMAGES).unwrap());
        *probe.rows.lock().unwrap() = rows;
        inv.refresh("service");
        inv.refresh("image");
        (inv, probe)
    }

    fn build(inv: &Inventory, sizes: &Arc<Sizes>) -> Value {
        let figures = |pid: i64| if pid == 42 { (Some(212.0), Some(3.5)) } else { (None, None) };
        let title = |c: &str| format!("Chat {c}");
        sandbox_overview(inv, sizes, Inputs { sandboxes: sandboxes(), apps: apps(), figures: &figures, title: &title, vm: VmFigures::default() })
    }

    #[test]
    fn a_sandbox_without_apps_is_listed() {
        let (inv, _) = loaded(EngineState::Ready);
        let out = build(&inv, &sizes_now(1_500 * 1024 * 1024));
        let b = &out["sandboxes"][1];
        assert_eq!(b["conv_id"], "chat-b");
        assert_eq!(b["rows"], json!([]));
        assert_eq!(b["worktrees"][0]["repo"], "r");
        assert_eq!(b["size_mb"], 1500.0);
        assert_eq!(b["chat"], "Chat chat-b");
        assert_eq!(out["totals"]["sandboxes"], 2);
    }

    #[test]
    fn rows_match_the_apps_menu_and_add_figures() {
        let (inv, _) = loaded(EngineState::Ready);
        let out = build(&inv, &sizes_now(1));
        let rows = out["sandboxes"][0]["rows"].as_array().unwrap();
        let menu = merge_apps(apps(), chat_rows(&inv), |c: &str| format!("Chat {c}"));
        let names = |list: &[Value]| list.iter().map(|r| r["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(names(rows), names(&menu));
        let vite = rows.iter().find(|r| r["name"] == "vite").unwrap();
        assert_eq!((vite["memory_mb"].as_f64(), vite["cpu_percent"].as_f64()), (Some(212.0), Some(3.5)));
        assert_eq!(vite["command"], "npm run dev");
        let shop = rows.iter().find(|r| r["name"] == "shop").unwrap();
        assert!(shop["pid"].is_null() && shop["memory_mb"].is_null());
        assert_eq!(shop["kind"], "stack");
        assert_eq!(out["vm"]["containers"], 1);
        assert_eq!(out["totals"]["running"], 2);
    }

    #[test]
    fn an_unmeasured_size_is_null_then_filled() {
        let active = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let (a, m) = (active.clone(), most.clone());
        let sizes = Sizes::new(
            Arc::new(move |_| {
                let now = a.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(30));
                a.fetch_sub(1, Ordering::SeqCst);
                7 * 1024 * 1024
            }),
            fake_clock().0,
        );
        let (inv, _) = loaded(EngineState::Ready);
        let out = build(&inv, &sizes);
        assert!(out["sandboxes"][0]["size_mb"].is_null());
        assert_eq!(out["totals"]["unmeasured"], 2);
        for _ in 0..200 {
            if sizes.lock().known.len() == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let out = build(&inv, &sizes);
        assert_eq!(out["sandboxes"][0]["size_mb"], 7.0);
        assert_eq!(out["totals"]["unmeasured"], 0);
        assert_eq!(most.load(Ordering::SeqCst), 1, "one at a time");
    }

    #[test]
    fn env_values_never_leave() {
        let (inv, _) = loaded(EngineState::Ready);
        let out = build(&inv, &sizes_now(1)).to_string();
        assert!(!out.contains("sk-secret-value"));
        assert!(out.contains(r#""env_names":["API_KEY","PORT"]"#), "{out}");
    }

    #[test]
    fn no_podman_call_while_the_machine_is_stopped() {
        let (inv, probe) = loaded(EngineState::Sleeping);
        for _ in 0..5 {
            build(&inv, &sizes_now(1));
        }
        assert_eq!(probe.calls(), 0);
        let out = build(&inv, &sizes_now(1));
        assert_eq!(out["vm"]["state"], "sleeping");
        assert!(out["vm"]["containers"].is_null());
        assert!(out["vm"]["images_mb"].is_null());
        assert_eq!(out["sandboxes"][0]["rows"].as_array().unwrap().len(), 1, "the host app still lists");
    }

    #[test]
    fn only_permitted_images_and_saved_rows_are_listed() {
        let (inv, probe) = loaded(EngineState::Ready);
        let out = build(&inv, &sizes_now(1));
        let names: Vec<&str> = out["images"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["localhost/shop:latest", "localhost/ducky-box:3"]);
        assert_eq!(out["images"][0]["in_use"], true);
        assert_eq!(out["images"][1]["own"], true);
        assert_eq!(out["vm"]["images_mb"], 300.0);
        *probe.engine.lock().unwrap() = EngineState::Sleeping;
        inv.set_engine(EngineState::Sleeping);
        let out = build(&inv, &sizes_now(1));
        assert_eq!(out["images"], json!([]));
        assert_eq!(out["saved_images"].as_array().unwrap().len(), 2);
        let a = &out["sandboxes"][0];
        assert_eq!(a["rows"].as_array().unwrap().len(), 1, "live list: the host app only");
        assert_eq!(a["saved_rows"][0]["name"], "shop");
        assert_eq!(a["saved_rows"][0]["state"], "saved");
    }

    #[test]
    fn a_persons_image_named_my_ducky_box_is_not_duckys() {
        let own = |names: &str, labels: &str| {
            let rows = parse_images(&format!(r#"[{{"Id":"i","Names":{names},"Labels":{labels}}}]"#)).unwrap();
            serde_json::from_str::<Value>(&rows[0].detail).unwrap()["own"] == true
        };
        for name in ["docker.io/me/my-ducky-box:1", "docker.io/me/ducky-box:1", "localhost/ducky-boxer:1", "localhost/tools:ducky-box"] {
            assert!(!own(&format!(r#"["{name}"]"#), "null"), "{name}");
        }
        // Made before the label, and since.
        assert!(own(r#"["localhost/ducky-box:d66450a12fa0"]"#, "null"));
        assert!(own(r#"["localhost/ducky-box:d66450a12fa0"]"#, r#"{"ducky.box":"1"}"#));
        // An old one that lost its name; and an image a person built on Ducky's.
        assert!(own("null", r#"{"ducky.box":"1"}"#));
        assert!(!own(r#"["localhost/tools:1"]"#, r#"{"ducky.box":"1"}"#));
    }

    #[test]
    fn an_image_with_two_tags_is_one_row() {
        let one = r#"{"Id":"a1","Names":["localhost/ducky-c1/plain:1","localhost/ducky-image-c1-t1:latest"],"Size":1,"Labels":{}}"#;
        let rows = parse_images(&format!(r#"[{one},{one},{{"Id":"b2","Names":["docker.io/library/alpine:3.20"],"Size":1,"Labels":{{}}}}]"#)).unwrap();
        assert_eq!(rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["a1", "b2"]);
        assert_eq!(super::super::inventory::image_names(&rows[0]).len(), 2, "both names stay");
    }

    #[test]
    fn running_sandbox_apps_count_with_the_services() {
        let (inv, _probe, _) = setup(EngineState::Ready, 5);
        inv.refresh("service");
        let mut out = overview(&inv);
        add_native_apps(&mut out, 1);
        assert_eq!(out["apps"], json!({"total": 6, "running": 6, "saved": 0}));
        let mut none = json!({"apps": {"total": 0, "running": 0, "saved": 0}});
        add_native_apps(&mut none, 1);
        assert_eq!(none["apps"], json!({"total": 1, "running": 1, "saved": 0}), "devapp alone");
        let mut unknown = json!({"apps": {"total": null, "running": null, "saved": null}});
        add_native_apps(&mut unknown, 2);
        assert!(unknown["apps"]["total"].is_null(), "an unlisted engine count stays unknown");
    }

    #[test]
    fn unknown_counts_are_null_and_reading_never_probes() {
        let (inv, probe, _) = setup(EngineState::Sleeping, 5);
        for _ in 0..20 {
            let out = overview(&inv);
            assert!(out["counts"]["service"].is_null());
            assert!(out["apps"]["total"].is_null());
        }
        assert_eq!(probe.calls(), 0);
    }

    #[test]
    fn apps_summary_after_a_refresh_and_after_sleep() {
        let (inv, probe, _) = setup(EngineState::Ready, 5);
        inv.refresh("service");
        let out = overview(&inv);
        assert_eq!(out["apps"], json!({"total": 5, "running": 5, "saved": 0}));
        assert_eq!(out["counts"]["service"], 5);
        // The Limits dialog: an Automatic for each figure, who holds it, and this PC's memory.
        for budget in out["budgets"].as_array().unwrap() {
            assert!(budget["auto_memory"].is_boolean() && budget["auto_cpus"].is_boolean(), "{budget}");
            assert!(matches!(budget["enforced_by"].as_str(), Some("os" | "watchdog")), "{budget}");
        }
        assert_eq!(out["budgets"][2]["enforced_by"], "watchdog", "no OS caps the sum of sandbox apps");
        assert!(out["pc_memory_mb"].as_u64().unwrap() > 0);
        assert_eq!(out["vm"]["state"], "running");
        assert_eq!(out["vm"]["running"].as_array().map(Vec::len), Some(5));
        inv.set_engine(EngineState::Sleeping);
        *probe.engine.lock().unwrap() = EngineState::Sleeping;
        let out = overview(&inv);
        assert_eq!(out["apps"], json!({"total": 5, "running": 0, "saved": 5}));
        assert_eq!(out["engine"], "sleeping");
        assert_eq!(out["stale"], true);
        assert_eq!(out["vm"], json!({"state": "stopped"}));
        assert!(vm_info(&EngineState::Absent, Vec::new(), None).is_null(), "only an absent VM is not set up");
    }

    #[test]
    fn each_outcome_has_its_words() {
        use crate::sandbox::vm::upgrade::{shown, Outcome};
        let kept = |reason: &str| Outcome::KeptOld { reason: reason.into(), recovery: "kept".into() };
        for (out, state, detail) in [
            (Outcome::Waiting("2 containers run.".into()), "waiting", "2 containers run"),
            (kept("podman info did not answer"), "failed", "podman info did not answer"),
            (kept("exit 125: incompatible machine config for this version of Podman"), "migration_offered", "exit 125: incompatible machine config for this version of Podman"),
        ] {
            let info = vm_info(&EngineState::Ready, vec!["web".into()], shown(&out, "6.2.1", "6.3.0"));
            assert_eq!(info["upgrade"], json!({"state": state, "from_version": "6.2.1", "to_version": "6.3.0", "detail": detail}));
            assert_eq!(info["state"], "running", "the rest of the bar stays");
        }
    }

    #[test]
    fn a_current_engine_sends_no_upgrade() {
        use crate::sandbox::vm::upgrade::{shown, Outcome};
        for out in [Outcome::Current, Outcome::Adopted, Outcome::Switched { from: "6.2.1".into(), to: "6.3.0".into() }] {
            let info = vm_info(&EngineState::Ready, Vec::new(), shown(&out, "6.2.1", "6.3.0"));
            assert!(info.get("upgrade").is_none(), "{out:?}: {info}");
        }
        let waits = shown(&Outcome::Waiting("x".into()), "1", "2");
        assert!(vm_info(&EngineState::Absent, Vec::new(), waits).is_null(), "no VM, nothing to update");
    }
}
