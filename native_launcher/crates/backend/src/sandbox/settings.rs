//! The sandbox's three budgets and its VM idle time, as Settings keeps them (S8.23).
//!
//! A budget of 0 is automatic; turning 0 into a number for this PC is the budget owners'
//! work (S6.13 containers and clusters, S8.32 apps and terminals). `sandbox_set_budget`
//! is the Agent tab's write: the person's click, so `allow_settings_write` does not hold it.

use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::tools::panel::settings_schema::{coerce, save, validate};

/// The seven fields `sandbox_set_budget` writes.
pub const FIELDS: [&str; 7] = [
    "sandbox_memory_budget_gb",
    "sandbox_cpu_budget",
    "sandbox_cluster_memory_gb",
    "sandbox_cluster_cpu_budget",
    "sandbox_apps_memory_gb",
    "sandbox_apps_cpu_budget",
    "sandbox_idle_stop_minutes",
];

/// One budget: memory in GB and cores, 0 = automatic.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Budget {
    pub memory_gb: f64,
    pub cores: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SandboxSettings {
    pub containers: Budget,
    pub clusters: Budget,
    pub apps: Budget,
    pub idle_stop: Duration,
}

impl SandboxSettings {
    /// From the loaded fields; a missing or bad value reads as its default.
    pub fn from_fields(get: impl Fn(&str) -> Value) -> Self {
        let gb = |key: &str| get(key).as_f64().unwrap_or(0.0).clamp(0.0, 64.0);
        let cores = |key: &str| get(key).as_f64().unwrap_or(0.0).clamp(0.0, 64.0) as u32;
        let minutes = get("sandbox_idle_stop_minutes").as_f64().unwrap_or(10.0).clamp(1.0, 240.0) as u64;
        Self {
            containers: Budget { memory_gb: gb("sandbox_memory_budget_gb"), cores: cores("sandbox_cpu_budget") },
            clusters: Budget { memory_gb: gb("sandbox_cluster_memory_gb"), cores: cores("sandbox_cluster_cpu_budget") },
            apps: Budget { memory_gb: gb("sandbox_apps_memory_gb"), cores: cores("sandbox_apps_cpu_budget") },
            idle_stop: Duration::from_secs(minutes * 60),
        }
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
}

/// [`take_effect`] for start-up's read, begun after `since` idle applies (`vm::idle::applied`):
/// an idle time applied while it read is newer and stays (`vm::idle::apply_setting_since`).
pub fn take_effect_since(saved: &SandboxSettings, since: u64) {
    super::project_services::set_containers_budget(saved.containers);
    super::project_services::set_clusters_budget(saved.clusters);
    super::vm::apply_containers_budget(saved.containers);
    super::vm::idle::apply_setting_since(since, saved.idle_stop);
}

/// The checked values of a `sandbox_set_budget` patch, or the refusal.
pub fn checked(patch: &Value) -> Result<Map<String, Value>, String> {
    let patch = patch.as_object().filter(|p| !p.is_empty()).ok_or("patch must be a non-empty object")?;
    let mut after = Map::new();
    for (key, value) in patch {
        if !FIELDS.contains(&key.as_str()) {
            return Err(format!("not a sandbox budget field: {key}"));
        }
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
    let loaded = crate::api::settings::load(api).await?;
    let before: Map<String, Value> = after.keys().map(|k| (k.clone(), loaded.get(k).clone())).collect();
    save(api, &after).await?;
    // Read back rather than trusting the patch: the other fields keep their saved values.
    if let Ok(saved) = load(api).await {
        take_effect(&saved);
    }
    Ok(json!({"before": before, "after": after}))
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
        ] {
            assert!(body.contains(call), "take_effect must call {call}");
        }
        let set = &source[source.find("pub async fn set_budget(").unwrap()..source.find("#[cfg(test)]").unwrap()];
        let saved = set.find("save(api, &after).await?").unwrap();
        assert!(set.find("take_effect(&saved)").is_some_and(|at| at > saved), "set_budget applies after its save");
    }

    #[test]
    fn set_budget_takes_only_the_sandbox_fields_in_range() {
        assert_eq!(checked(&json!({"sandbox_memory_budget_gb": 6})).unwrap()["sandbox_memory_budget_gb"], json!(6.0));
        assert!(checked(&json!({"tts_volume": 0.5})).is_err());
        assert!(checked(&json!({"sandbox_cpu_budget": 65})).is_err());
        assert!(checked(&json!({})).is_err());
    }
}
