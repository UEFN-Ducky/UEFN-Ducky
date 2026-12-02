//! The running build's bits pushed everywhere at start (`frontend/ship_newest.py`), in
//! Python's order: the listener tree into AppData (and a stale running listener reloaded),
//! Ducky's init on every island, the skill packs into AppData, beside every IDE config and
//! into the gateway plugins' skills folders, then every IDE's `uefn` entry re-pointed.
//! Deduped across processes by `ship_stamp.json`.
//!
//! ponytail: no conversation-cache wipe on a new version (Rust keeps no frozen prompt
//! snapshots), and the listener reload runs with its copy, just before the init refresh.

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
#[allow(clippy::disallowed_methods)] // one tiny stamp file
pub fn stamp_fresh(data_dir: &Path, version: &str, exe: &str, at: f64) -> bool {
    let Some(stamp) = std::fs::read_to_string(data_dir.join(STAMP_FILE)).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) else { return false };
    pystr(&stamp["version"]) == version && pystr(&stamp["exe"]) == exe && at - stamp.get("at").and_then(float).unwrap_or(0.0) < STAMP_FRESH_S
}

/// `_write_ship_stamp`.
#[allow(clippy::disallowed_methods)] // one tiny stamp file
pub fn write_stamp(data_dir: &Path, version: &str, exe: &str, at: f64) {
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(data_dir.join(STAMP_FILE), json!({"version": version, "exe": exe, "at": at}).to_string());
}

/// The shell's path for a known folder ("" when it has none).
#[cfg(windows)]
fn known_folder(id: &windows_sys::core::GUID) -> String {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY};
    let mut out: *mut u16 = std::ptr::null_mut();
    // SAFETY: `id` is a valid GUID, no token (this user), and `out` receives a
    // CoTaskMem string that is read up to its NUL and then freed.
    unsafe {
        let hr = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as _, std::ptr::null_mut(), &mut out);
        let text = if hr == 0 && !out.is_null() {
            let len = (0..).take_while(|&i| *out.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(out, len))
        } else {
            String::new()
        };
        CoTaskMemFree(out as *const _);
        text
    }
}

/// `_same_path`: equal after `normcase(normpath(...))`, else the same file on disk.
#[cfg(any(windows, test))]
fn same_path(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let norm = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    norm(a) == norm(b) || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// `foreign_profile_reason` (`auto_apply_skip_reason`): why this copy is not on the Windows
/// user's own profile folders, so it leaves the person's IDE configs and skills alone
/// ("" = it may write them). A sandboxed build or a test points LOCALAPPDATA (and often
/// USERPROFILE) at a scratch folder; the shell answers from the logon token.
pub fn skip_reason() -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, FOLDERID_Profile};
        let env = |key: &str| std::env::var(key).unwrap_or_default();
        let profile = known_folder(&FOLDERID_Profile);
        if profile.is_empty() {
            return String::new();
        }
        if !same_path(&env("USERPROFILE"), &profile) {
            return "USERPROFILE is not this Windows user's own profile folder".into();
        }
        let local = known_folder(&FOLDERID_LocalAppData);
        if !local.is_empty() && !same_path(&env("LOCALAPPDATA"), &local) {
            return "LOCALAPPDATA is not this Windows user's own AppData\\Local".into();
        }
    }
    String::new()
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
    let fresh = {
        let (dir, version, exe) = (data_dir.clone(), version.to_string(), exe.clone());
        skip_if_recent && !force_skills && tokio::task::spawn_blocking(move || stamp_fresh(&dir, &version, &exe, now())).await.unwrap_or(false)
    };
    if fresh {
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
    match crate::bridge::deploy::ship_listener(api).await {
        Ok(true) => out.push(format!("listener → {}", crate::app_data_dir().join("listener").display())),
        Ok(false) => out.push("listener sync skipped".into()),
        Err(e) => out.push(e),
    }
    refresh_inits(api, root, &mut out).await;
    let keep = skip_reason();
    if !keep.is_empty() {
        out.push(format!("IDE configs and skills left alone: {keep}"));
    }
    let gateway_dirs = if keep.is_empty() { crate::plugins::gateway_skills_dirs(api).await } else { Vec::new() };
    let pass = crate::search::indexer::pass(&api.repos).await;
    let (version_owned, leave) = (version.to_string(), !keep.is_empty());
    let skills = tokio::task::spawn_blocking(move || {
        let (mut logs, changed) = seeding::seed_skill_packs(&pass, force_skills, &version_owned);
        if !leave {
            if pass.packs_dir().is_dir() {
                let installed = pass.list_pack_ids();
                let sel = selection::merge(None, None, Some(&json!([])), &installed);
                let combined = skill_index::build_skill_prompt(&pass, &sel, &None, false);
                let configs: Vec<PathBuf> = crate::mcp::ide::KINDS.iter().map(|k| crate::mcp::ide::path_for_ide(k, &antigravity)).collect();
                logs.extend(skill_deploy::sync_for_configs(&pass, &configs, &gateway_dirs, &combined));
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
    if keep.is_empty() {
        out.extend(crate::mcp::ide::repoint_ides(api).await.into_iter().map(|kind| format!("Bridge → {kind}")));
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

    #[test]
    fn same_path_ignores_case_slashes_and_a_trailing_separator() {
        assert!(same_path("C:/Users/Me/", r"c:\users\me"));
        assert!(!same_path("", r"c:\users\me"));
        assert!(!same_path(r"C:\Users\Me\scratch", r"C:\Users\Me"));
    }
}
