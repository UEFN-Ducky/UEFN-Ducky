//! The sandbox's three budgets and its VM idle time, as Settings keeps them (S8.23).
//!
//! A budget of 0 is automatic; turning 0 into a number for this PC is the budget owners'
//! work (S6.13 containers and clusters, S8.32 apps and terminals). `sandbox_set_budget`
//! is the Agent tab's write: the person's click, so `allow_settings_write` does not hold it.
//!
//! Every other field is off at 0, empty or false, so an older settings file behaves as before.
//! No field holds a password: the saved secrets do ([`no_password`]).
//!
//! The tab's Settings page reads them together ([`page`]) and saves them together
//! ([`save_page`]); the generation is a digest of the values, so an older window's save is
//! refused instead of winning silently.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::panel::{refusal, unsupported};
use crate::api::Api;
use crate::tools::panel::settings_schema::{coerce, save, validate};

/// The fields `sandbox_set_budget` writes.
pub const FIELDS: [&str; 8] = [
    "sandbox_memory_budget_gb",
    "sandbox_cpu_budget",
    "sandbox_cluster_memory_gb",
    "sandbox_cluster_cpu_budget",
    "sandbox_apps_memory_gb",
    "sandbox_apps_cpu_budget",
    "sandbox_idle_stop_minutes",
    "sandbox_project_budgets",
];

/// What the Settings page saves itself, besides [`FIELDS`].
const PAGE_FIELDS: [&str; 4] = ["sandbox_cleanup_days", "sandbox_cleanup_gb", "sandbox_autostart", "sandbox_notices"];

/// What the page shows but another dialog saves: each moves data, needs a restart, holds a
/// secret or opens the sandbox further, so it has its own question.
const OWN_DIALOG: [(&str, &str); 9] = [
    ("sandbox_data_dir", "Location"),
    ("sandbox_vm_disk_gb", "Disk size"),
    ("sandbox_slow_vm", "Slow VM"),
    ("sandbox_proxy", "Proxy"),
    ("sandbox_certs", "Certificates"),
    ("sandbox_mirrors", "Mirrors"),
    ("sandbox_home_ports", "Ports"),
    ("sandbox_own_kubectl", "Own kubectl"),
    ("sandbox_engine_door", "Own tools"),
];

/// Two of [`OWN_DIALOG`] are one switch each: the tab asks the person, then saves it here.
const ASKED_SWITCHES: [&str; 2] = ["sandbox_home_ports", "sandbox_own_kubectl"];

/// One save at a time: the generation is checked against the rows this save then replaces.
static SAVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One budget: memory in GB and cores, 0 = automatic.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Budget {
    pub memory_gb: f64,
    pub cores: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SandboxSettings {
    pub containers: Budget,
    pub clusters: Budget,
    pub apps: Budget,
    pub idle_stop: Duration,
    /// Where the VM's data lives; empty = Ducky's own folder.
    pub data_dir: String,
    /// 0 = the disk as it was made.
    pub vm_disk_gb: u32,
    /// 0 = never.
    pub cleanup_days: u32,
    /// 0 = never.
    pub cleanup_gb: u32,
    pub autostart: Vec<Value>,
    pub slow_vm: bool,
    /// By project; a figure of 0 has no limit of its own.
    pub projects: BTreeMap<String, Budget>,
    pub proxy: Map<String, Value>,
    pub certs: Vec<Value>,
    pub mirrors: Map<String, Value>,
    pub home_ports: bool,
    pub own_kubectl: bool,
    pub engine_door: bool,
    pub notices: Map<String, Value>,
}

impl SandboxSettings {
    /// From the loaded fields; a missing or bad value reads as its default.
    pub fn from_fields(get: impl Fn(&str) -> Value) -> Self {
        let gb = |key: &str| get(key).as_f64().unwrap_or(0.0).clamp(0.0, 64.0);
        let cores = |key: &str| get(key).as_f64().unwrap_or(0.0).clamp(0.0, 64.0) as u32;
        let minutes = get("sandbox_idle_stop_minutes").as_f64().unwrap_or(10.0).clamp(1.0, 240.0) as u64;
        let whole = |key: &str, most: f64| get(key).as_f64().unwrap_or(0.0).clamp(0.0, most) as u32;
        let on = |key: &str| get(key) == Value::Bool(true);
        let list = |key: &str| get(key).as_array().cloned().unwrap_or_default();
        let map = |key: &str| get(key).as_object().cloned().unwrap_or_default();
        Self {
            containers: Budget { memory_gb: gb("sandbox_memory_budget_gb"), cores: cores("sandbox_cpu_budget") },
            clusters: Budget { memory_gb: gb("sandbox_cluster_memory_gb"), cores: cores("sandbox_cluster_cpu_budget") },
            apps: Budget { memory_gb: gb("sandbox_apps_memory_gb"), cores: cores("sandbox_apps_cpu_budget") },
            idle_stop: Duration::from_secs(minutes * 60),
            data_dir: get("sandbox_data_dir").as_str().unwrap_or_default().trim().to_string(),
            vm_disk_gb: whole("sandbox_vm_disk_gb", 2048.0),
            cleanup_days: whole("sandbox_cleanup_days", 365.0),
            cleanup_gb: whole("sandbox_cleanup_gb", 2048.0),
            autostart: list("sandbox_autostart"),
            slow_vm: on("sandbox_slow_vm"),
            projects: map("sandbox_project_budgets").iter().filter_map(|(name, row)| project_budget(name, row).ok().flatten()).collect(),
            proxy: map("sandbox_proxy"),
            certs: list("sandbox_certs"),
            mirrors: map("sandbox_mirrors"),
            home_ports: on("sandbox_home_ports"),
            own_kubectl: on("sandbox_own_kubectl"),
            engine_door: on("sandbox_engine_door"),
            notices: map("sandbox_notices"),
        }
    }
}

/// One `sandbox_project_budgets` row; `None` when it sets no limit.
fn project_budget(name: &str, row: &Value) -> Result<Option<(String, Budget)>, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("sandbox_project_budgets: a project needs a name".into());
    }
    let row = row.as_object().ok_or(format!("sandbox_project_budgets: {name} must be {{memory_gb, cores}}"))?;
    let figure = |key: &str| match row.get(key) {
        None | Some(Value::Null) => Ok(0.0),
        Some(v) => v.as_f64().filter(|x| (0.0..=64.0).contains(x)).ok_or(format!("sandbox_project_budgets: {name}'s {key} must be 0–64")),
    };
    let budget = Budget { memory_gb: figure("memory_gb")?, cores: figure("cores")? as u32 };
    Ok((budget.memory_gb > 0.0 || budget.cores > 0).then(|| (name.to_string(), budget)))
}

/// `sandbox_project_budgets` as it is saved: rows without a limit are left out.
pub fn checked_projects(value: &Value) -> Result<Value, String> {
    let rows = value.as_object().ok_or("sandbox_project_budgets: expected an object")?;
    let mut out = Map::new();
    for (name, row) in rows {
        if let Some((name, b)) = project_budget(name, row)? {
            out.insert(name, json!({"memory_gb": b.memory_gb, "cores": b.cores}));
        }
    }
    Ok(Value::Object(out))
}

/// Refuses a password anywhere in `value`: a key named so, or a login inside an address.
pub fn no_password(field: &str, value: &Value) -> Result<(), String> {
    let refused = || Err(format!("{field}: a password doesn't go in the settings; save it as a secret"));
    match value {
        Value::Object(map) => {
            if map.iter().any(|(key, v)| key.to_lowercase().contains("password") && v.as_str().is_some_and(|s| !s.is_empty())) {
                return refused();
            }
            map.values().try_for_each(|v| no_password(field, v))
        }
        Value::Array(list) => list.iter().try_for_each(|v| no_password(field, v)),
        Value::String(s) => {
            let rest = s.split_once("://").map_or(s.as_str(), |(_, rest)| rest);
            let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
            if host.rsplit_once('@').is_some_and(|(login, _)| login.contains(':')) {
                return refused();
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The sandbox settings as saved now (`api::settings::load`).
pub async fn load(api: &Api) -> Result<SandboxSettings, String> {
    let loaded = crate::api::settings::load(api).await?;
    Ok(SandboxSettings::from_fields(|key| loaded.get(key).clone()))
}

/// The saved values count from now: at start-up and after each save. The heavy-job slots
/// keep the row they opened with (`project_services::set_containers_budget`).
pub fn take_effect(saved: &SandboxSettings) {
    super::project_services::set_containers_budget(saved.containers);
    super::project_services::set_clusters_budget(saved.clusters);
    super::vm::apply_containers_budget(saved.containers);
    super::vm::idle::apply_setting(saved.idle_stop);
    super::notices::set_switches(&saved.notices);
}

/// [`take_effect`] for start-up's read, begun after `since` idle applies (`vm::idle::applied`):
/// an idle time applied while it read is newer and stays (`vm::idle::apply_setting_since`).
pub fn take_effect_since(saved: &SandboxSettings, since: u64) {
    super::project_services::set_containers_budget(saved.containers);
    super::project_services::set_clusters_budget(saved.clusters);
    super::vm::apply_containers_budget(saved.containers);
    super::vm::idle::apply_setting_since(since, saved.idle_stop);
    super::notices::set_switches(&saved.notices);
}

/// The checked values of a `sandbox_set_budget` patch, or the refusal.
pub fn checked(patch: &Value) -> Result<Map<String, Value>, String> {
    checked_in(patch, |key| if FIELDS.contains(&key) { Ok(()) } else { Err(format!("not a sandbox budget field: {key}")) })
}

fn checked_in(patch: &Value, allowed: impl Fn(&str) -> Result<(), String>) -> Result<Map<String, Value>, String> {
    let patch = patch.as_object().filter(|p| !p.is_empty()).ok_or("patch must be a non-empty object")?;
    let mut after = Map::new();
    for (key, value) in patch {
        allowed(key)?;
        after.insert(key.clone(), coerce(key, value)?);
    }
    validate(&mut after)?;
    Ok(after)
}

/// Panel method `sandbox_set_budget(patch)`: `{before, after}`, or `{error}`.
pub async fn set_budget(api: &Api, patch: &Value) -> Result<Value, String> {
    let after = match checked(patch) {
        Ok(after) => after,
        Err(message) => return Ok(json!({"error": message})),
    };
    let _one = SAVING.lock().await;
    let loaded = crate::api::settings::load(api).await?;
    let before: Map<String, Value> = after.keys().map(|k| (k.clone(), loaded.get(k).clone())).collect();
    save(api, &after).await?;
    // Read back rather than trusting the patch: the other fields keep their saved values.
    if let Ok(saved) = load(api).await {
        take_effect(&saved);
    }
    Ok(json!({"before": before, "after": after}))
}

/// The tab's `sandbox_settings_get` and `sandbox_settings_set`.
pub async fn tab(api: Arc<Api>, name: &'static str, args: Map<String, Value>) -> Value {
    let arg = |key: &str| args.get(key).cloned().unwrap_or(Value::Null);
    match name {
        "sandbox_settings_get" => page(&api).await,
        "sandbox_settings_set" => save_page(&api, &arg("settings"), &arg("generation")).await,
        _ => unsupported(name),
    }
}

fn unreadable(why: String) -> Value {
    refusal("invalid", format!("The settings can't be read: {why}"), Some("Try again; nothing was changed."))
}

/// Every field the page shows, as it is saved now.
async fn values(api: &Api) -> Result<Map<String, Value>, String> {
    let loaded = crate::api::settings::load(api).await?;
    let own = OWN_DIALOG.iter().map(|(key, _)| *key);
    Ok(FIELDS.into_iter().chain(PAGE_FIELDS).chain(own).map(|key| (key.to_string(), loaded.get(key).clone())).collect())
}

/// A digest of the values: 53 bits, so a page keeps it as a whole number.
fn generation(values: &Map<String, Value>) -> u64 {
    let text = Value::Object(values.clone()).to_string();
    // FNV-1a: the same in every process and version, which the std hasher doesn't promise.
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    hash & ((1 << 53) - 1)
}

/// What automatic (0) means on a PC with `pc_mb` and `threads`, by field.
fn automatic(pc_mb: u64, threads: u32, apps: super::vm::Budget) -> Value {
    const AUTO: Budget = Budget { memory_gb: 0.0, cores: 0 };
    let gb = |mb: u64| (mb as f64 / 1024.0 * 10.0).round() / 10.0;
    let containers = super::vm::budget::budget(AUTO, pc_mb, threads).budget;
    let clusters = super::vm::budget::cluster_budget(AUTO).budget;
    json!({
        "sandbox_memory_budget_gb": gb(containers.memory_mb),
        "sandbox_cpu_budget": containers.cpus,
        "sandbox_cluster_memory_gb": gb(clusters.memory_mb),
        "sandbox_cluster_cpu_budget": clusters.cpus,
        "sandbox_apps_memory_gb": gb(apps.memory_mb),
        "sandbox_apps_cpu_budget": apps.cpus,
    })
}

/// `{ok, generation, settings, automatic, dialogs, projects_use}`: `dialogs` names the dialog
/// that saves a field, `projects_use` is each running project's memory now in MB.
fn page_of(values: Map<String, Value>, automatic: Value, projects_use: BTreeMap<String, u64>) -> Value {
    json!({
        "ok": true,
        "generation": generation(&values),
        "settings": values,
        "automatic": automatic,
        "dialogs": OWN_DIALOG.iter().map(|(key, dialog)| (key.to_string(), json!(dialog))).collect::<Map<String, Value>>(),
        "projects_use": projects_use,
    })
}

/// The sandbox settings as one page.
pub async fn page(api: &Api) -> Value {
    let values = match values(api).await {
        Ok(values) => values,
        Err(why) => return unreadable(why),
    };
    let pc = super::resource_control::now();
    let apps = super::programs::apps_budget(Budget { memory_gb: 0.0, cores: 0 });
    let mut out = page_of(values, automatic(pc.pc_mb, pc.threads, apps), super::resource_control::projects_in_use());
    // On a Mac or Windows on ARM: which features come later, said once for the whole tab.
    out["later_line"] = json!(super::platform_notice::settings_line());
    out
}

/// The checked values of a page's save, or why nothing is saved.
fn checked_page(settings: &Value) -> Result<Map<String, Value>, String> {
    checked_in(settings, |key| match OWN_DIALOG.iter().find(|(field, _)| *field == key) {
        Some((field, dialog)) if !ASKED_SWITCHES.contains(field) => Err(format!("{key} is changed in its own dialog: {dialog}. Nothing was saved.")),
        Some(_) => Ok(()),
        None if FIELDS.contains(&key) || PAGE_FIELDS.contains(&key) => Ok(()),
        None => Err(format!("not a sandbox setting: {key}")),
    })
}

/// Saves the page's changed fields together, or none of them. `held` is the generation the
/// page read; when the values changed since, the save is refused with the current one.
pub async fn save_page(api: &Api, settings: &Value, held: &Value) -> Value {
    let after = match checked_page(settings) {
        Ok(after) => after,
        Err(why) => return refusal("invalid", why, None),
    };
    {
        let _one = SAVING.lock().await;
        let current = match values(api).await {
            Ok(values) => generation(&values),
            Err(why) => return unreadable(why),
        };
        if held.as_u64() != Some(current) {
            let mut out = refusal("stale_generation", "Settings changed; load again. Nothing was saved.".into(), Some("Load again, then make your change."));
            out["generation"] = current.into();
            return out;
        }
        // The save itself puts the values to work (`resource_control::budget_changed`).
        if let Err(why) = save(api, &after).await {
            return refusal("invalid", format!("The settings weren't saved: {why}"), Some("Try again."));
        }
    }
    page(api).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(fields: Value) -> SandboxSettings {
        SandboxSettings::from_fields(|key| fields.get(key).cloned().unwrap_or(Value::Null))
    }

    #[test]
    fn the_idle_time_follows_the_setting() {
        assert_eq!(read(json!({})).idle_stop, Duration::from_secs(600));
        assert_eq!(read(json!({"sandbox_idle_stop_minutes": 30})).idle_stop, Duration::from_secs(1800));
        assert_eq!(read(json!({"sandbox_idle_stop_minutes": 0})).idle_stop, Duration::from_secs(60));
    }

    #[test]
    fn the_budgets_read_per_row_and_zero_is_automatic() {
        let s = read(json!({"sandbox_memory_budget_gb": 6.0, "sandbox_cluster_cpu_budget": 3, "sandbox_apps_memory_gb": 99}));
        assert_eq!(s.containers, Budget { memory_gb: 6.0, cores: 0 });
        assert_eq!(s.clusters, Budget { memory_gb: 0.0, cores: 3 });
        assert_eq!(s.apps.memory_gb, 64.0);
        let s = read(json!({"sandbox_project_budgets": {"shop": {"memory_gb": 2, "cores": 1}, "api": {"cores": 2}, "off": {"memory_gb": 0}, "bad": 5}}));
        assert_eq!(s.projects.len(), 2, "a row without a limit and a bad row are left out");
        assert_eq!(s.projects["shop"], Budget { memory_gb: 2.0, cores: 1 });
        assert_eq!(s.projects["api"], Budget { memory_gb: 0.0, cores: 2 });
    }

    #[test]
    fn a_missing_field_is_off() {
        let s = read(json!({}));
        assert_eq!((s.data_dir.as_str(), s.vm_disk_gb, s.cleanup_days, s.cleanup_gb), ("", 0, 0, 0));
        assert!(s.autostart.is_empty() && s.certs.is_empty());
        assert!(s.projects.is_empty() && s.proxy.is_empty() && s.mirrors.is_empty() && s.notices.is_empty());
        let wrong = read(json!({"sandbox_vm_disk_gb": "x", "sandbox_autostart": {}, "sandbox_project_budgets": [], "sandbox_data_dir": 4}));
        assert_eq!(wrong, s, "a bad value reads as off");
    }

    #[test]
    fn each_switch_is_off_by_default() {
        let s = read(json!({}));
        assert!(!s.slow_vm && !s.home_ports && !s.own_kubectl && !s.engine_door);
        let s = read(json!({"sandbox_home_ports": 1, "sandbox_own_kubectl": "true", "sandbox_engine_door": true}));
        assert!(!s.home_ports && !s.own_kubectl, "only a saved true turns one on");
        assert!(s.engine_door);
    }

    #[test]
    fn project_budgets_are_checked_before_they_are_saved() {
        let ok = checked(&json!({"sandbox_project_budgets": {" shop ": {"memory_gb": 2}, "off": {"memory_gb": 0, "cores": 0}}})).unwrap();
        assert_eq!(ok["sandbox_project_budgets"], json!({"shop": {"memory_gb": 2.0, "cores": 0}}));
        for bad in [json!([]), json!({"shop": 2}), json!({"shop": {"memory_gb": 65}}), json!({"": {"cores": 1}})] {
            assert!(checked(&json!({"sandbox_project_budgets": bad})).is_err());
        }
    }

    #[test]
    fn a_save_puts_the_idle_time_and_both_budgets_to_work() {
        let source = include_str!("settings.rs");
        let body = &source[source.find("pub fn take_effect(").unwrap()..source.find("/// The checked values").unwrap()];
        for call in [
            "project_services::set_containers_budget(saved.containers)",
            "project_services::set_clusters_budget(saved.clusters)",
            "vm::apply_containers_budget(saved.containers)",
            "vm::idle::apply_setting(saved.idle_stop)",
            "notices::set_switches(&saved.notices)",
        ] {
            assert!(body.contains(call), "take_effect must call {call}");
        }
        let set = &source[source.find("pub async fn set_budget(").unwrap()..source.find("#[cfg(test)]").unwrap()];
        let saved = set.find("save(api, &after).await?").unwrap();
        assert!(set.find("take_effect(&saved)").is_some_and(|at| at > saved), "set_budget applies after its save");
    }

    #[test]
    fn the_page_carries_values_and_what_automatic_means() {
        let auto = automatic(32 * 1024, 16, super::super::vm::Budget { memory_mb: 8192, cpus: 8 });
        let values = Map::from_iter([("sandbox_memory_budget_gb".to_string(), json!(0.0))]);
        let page = page_of(values, auto, BTreeMap::from([("shop".to_string(), 1126)]));
        assert_eq!(page["ok"], true);
        assert_eq!(page["settings"]["sandbox_memory_budget_gb"], json!(0.0));
        assert_eq!(page["automatic"]["sandbox_memory_budget_gb"], json!(8.0));
        assert_eq!((&page["automatic"]["sandbox_cpu_budget"], &page["automatic"]["sandbox_cluster_cpu_budget"]), (&json!(8), &json!(2)));
        assert_eq!(page["dialogs"]["sandbox_data_dir"], "Location");
        assert_eq!(page["projects_use"]["shop"], 1126);
        assert!(page["generation"].as_u64().is_some_and(|g| g < 1 << 53));
    }

    #[test]
    fn the_generation_changes_with_a_value() {
        let with = |minutes: i64| Map::from_iter([("sandbox_idle_stop_minutes".to_string(), json!(minutes)), ("sandbox_slow_vm".to_string(), json!(false))]);
        assert_eq!(generation(&with(10)), generation(&with(10)));
        assert_ne!(generation(&with(10)), generation(&with(30)));
    }

    fn api(name: &str) -> (Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-{name}-{}", crate::api::uuid4()));
        (Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new()), dir)
    }

    #[tokio::test]
    async fn a_stale_save_changes_nothing() {
        let (api, dir) = api("stale-page");
        let before = values(&api).await.unwrap();
        let current = generation(&before);
        for held in [json!(current + 1), Value::Null] {
            let out = save_page(&api, &json!({"sandbox_idle_stop_minutes": 30}), &held).await;
            assert_eq!((&out["ok"], &out["code"]), (&json!(false), &json!("stale_generation")), "{out}");
            assert_eq!(out["generation"].as_u64(), Some(current), "the current one, to load again");
        }
        assert_eq!(values(&api).await.unwrap(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn one_bad_field_saves_none() {
        let (api, dir) = api("bad-page");
        let before = values(&api).await.unwrap();
        let held = json!(generation(&before));
        for bad in [json!({"sandbox_cpu_budget": 65}), json!({"tts_volume": 0.5}), json!({"sandbox_data_dir": "D:/x"}), json!({"sandbox_engine_door": true})] {
            let mut patch = bad.clone();
            patch["sandbox_idle_stop_minutes"] = json!(30);
            let out = save_page(&api, &patch, &held).await;
            assert_eq!(out["code"], "invalid", "{bad}: {out}");
        }
        let own = save_page(&api, &json!({"sandbox_data_dir": "D:/x"}), &held).await;
        assert!(own["error"].as_str().unwrap().contains("its own dialog: Location"), "{own}");
        assert_eq!(values(&api).await.unwrap(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_two_asked_switches_are_saved_and_no_other_door() {
        for field in ASKED_SWITCHES {
            assert_eq!(checked_page(&json!({ field: true })).unwrap()[field], json!(true));
            assert!(checked(&json!({ field: true })).is_err(), "never through the budgets' call");
        }
        for own in ["sandbox_engine_door", "sandbox_slow_vm", "sandbox_proxy"] {
            assert!(checked_page(&json!({ own: true })).unwrap_err().contains("its own dialog"), "{own}");
        }
    }

    #[test]
    fn set_budget_takes_only_the_sandbox_fields_in_range() {
        assert_eq!(checked(&json!({"sandbox_memory_budget_gb": 6})).unwrap()["sandbox_memory_budget_gb"], json!(6.0));
        assert!(checked(&json!({"tts_volume": 0.5})).is_err());
        assert!(checked(&json!({"sandbox_cpu_budget": 65})).is_err());
        assert!(checked(&json!({})).is_err());
    }
}
