//! The running build's bits pushed everywhere at start (`frontend/ship_newest.py`): Ducky's
//! init on every island, the skill packs into AppData and into each IDE's skills folder,
//! deduped across processes by `ship_stamp.json`.
//!
//! ponytail: three Python steps stay with their owners: the listener tree copy to AppData
//! and its auto-reload (bridge/deploy has no forced copy yet), re-pointing the IDE MCP
//! configs (`mcp::ide`'s; Codex's "only when hooked up" rule is not ported) and the
//! conversation-cache wipe on a new version (Rust keeps no frozen prompt snapshots).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::skill_deploy;
use crate::api::Api;
use crate::skills::{seeding, selection, skill_index};
use crate::store::pyjson::{float, pystr};

pub const STAMP_FILE: &str = "ship_stamp.json";
/// Same exe and version shipped within this window: a second process skips its ship.
const STAMP_FRESH_S: f64 = 10.0 * 60.0;
const MIN_SHIP_INTERVAL_S: f64 = 5.0;

/// When this process last shipped (`_last_ship_at`).
static LAST_SHIP: Mutex<f64> = Mutex::new(0.0);

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn exe() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()
}

/// `_recent_ship_stamp`: the stamp names this version and exe, and is under ten minutes old.
pub fn stamp_fresh(data_dir: &Path, version: &str, exe: &str, at: f64) -> bool {
    let Some(stamp) = std::fs::read_to_string(data_dir.join(STAMP_FILE)).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) else { return false };
    pystr(&stamp["version"]) == version && pystr(&stamp["exe"]) == exe && at - stamp.get("at").and_then(float).unwrap_or(0.0) < STAMP_FRESH_S
}

/// `_write_ship_stamp`.
pub fn write_stamp(data_dir: &Path, version: &str, exe: &str, at: f64) {
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(data_dir.join(STAMP_FILE), json!({"version": version, "exe": exe, "at": at}).to_string());
}

/// `auto_apply_skip_reason`: why this copy must leave the person's IDE skill folders alone
/// ("" = it may write them).
/// ponytail: Python compares USERPROFILE / LOCALAPPDATA with the shell's own folders; this
/// uses the rule `usage_events::registry::on` uses (a dev build, a test or a sandbox).
pub fn skip_reason() -> String {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if cfg!(debug_assertions) {
        "a development build".into()
    } else if set("DUCKY_SANDBOX") {
        "a sandboxed copy".into()
    } else if set("PYTEST_CURRENT_TEST") || set("PYTEST_VERSION") {
        "a test run".into()
    } else {
        String::new()
    }
}

async fn refresh_inits(api: &Api, root: String, out: &mut Vec<String>) {
    let known = crate::bridge::deploy::known_roots(api).await;
    match tokio::task::spawn_blocking(move || crate::bridge::deploy::refresh_inits(&PathBuf::from(root), &known)).await {
        Ok(lines) => out.extend(lines),
        Err(e) => out.push(format!("init refresh failed: {e}")),
    }
}

/// `ship_newest_everywhere`: the log lines. Never fails.
pub async fn ship(api: &Arc<Api>, force_skills: bool, skip_if_recent: bool) -> Vec<String> {
    let mut out = Vec::new();
    let settings = match api.repos.settings().await {
        Ok(s) => s.load_fields().await.unwrap_or_default(),
        Err(_) => Default::default(),
    };
    let field = |key: &str| settings.get(key).filter(|v| !v.is_null()).map(pystr).unwrap_or_default();
    let (root, antigravity) = (field("uefn_project_root").trim().to_string(), field("antigravity_config_path"));
    let (data_dir, version, exe) = (api.repos.data_dir().to_path_buf(), crate::api::site::app_version(), exe());
    if skip_if_recent && !force_skills && stamp_fresh(&data_dir, version, &exe, now()) {
        out.push("ship_newest: skipped (same exe/version shipped recently)".into());
        refresh_inits(api, root, &mut out).await; // Fortnite updates wipe the Engine hook
        return out;
    }
    let recent = {
        let mut last = LAST_SHIP.lock().unwrap_or_else(|e| e.into_inner());
        let at = now();
        let recent = at - *last < MIN_SHIP_INTERVAL_S;
        if !recent {
            *last = at;
        }
        recent
    };
    if recent {
        out.push("ship_newest: skipped (recent)".into());
        refresh_inits(api, root, &mut out).await;
        return out;
    }
    refresh_inits(api, root, &mut out).await;
    let keep = skip_reason();
    if !keep.is_empty() {
        out.push(format!("IDE configs and skills left alone: {keep}"));
    }
    let pass = crate::search::indexer::pass(&api.repos).await;
    let version_owned = version.to_string();
    let skills = tokio::task::spawn_blocking(move || {
        let (mut logs, changed) = seeding::seed_skill_packs(&pass, force_skills, &version_owned);
        if keep.is_empty() {
            if pass.packs_dir().is_dir() {
                let installed = pass.list_pack_ids();
                let sel = selection::merge(None, None, Some(&json!([])), &installed);
                let combined = skill_index::build_skill_prompt(&pass, &sel, &None, false);
                let configs: Vec<PathBuf> = crate::mcp::ide::KINDS.iter().map(|k| crate::mcp::ide::path_for_ide(k, &antigravity)).collect();
                logs.extend(skill_deploy::sync_for_configs(&pass, &configs, &combined));
            } else {
                logs.push("AppData skill_packs/ not written (bundled packs missing)".into());
            }
        }
        (logs, changed)
    })
    .await;
    match skills {
        Ok((logs, changed)) => {
            out.extend(logs);
            if changed {
                crate::search::indexer::request_refresh(&api.repos);
            }
        }
        Err(e) => out.push(format!("skill sync failed: {e}")),
    }
    write_stamp(&data_dir, version, &exe, now());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_is_fresh_only_for_this_exe_and_version_within_ten_minutes() {
        let dir = std::env::temp_dir().join(format!("ducky-ship-{}", std::process::id()));
        assert!(!stamp_fresh(&dir, "1.0", "a.exe", 100.0));
        write_stamp(&dir, "1.0", "a.exe", 100.0);
        assert!(stamp_fresh(&dir, "1.0", "a.exe", 100.0 + 599.0));
        assert!(!stamp_fresh(&dir, "1.0", "a.exe", 100.0 + 601.0));
        assert!(!stamp_fresh(&dir, "1.1", "a.exe", 101.0));
        assert!(!stamp_fresh(&dir, "1.0", "b.exe", 101.0));
        let _ = std::fs::remove_dir_all(dir);
    }
}
