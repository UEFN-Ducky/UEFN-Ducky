//! Local servers for one Windows sandbox, by the person's own Allow (S3.13).
//!
//! Windows walls keep loopback closed: nothing can connect to a walled server, not even the
//! program itself (S1.16). A sandbox that must serve gets its loopback opened, for that sandbox
//! only and shown as weaker walls ([`WHY_OPEN`]). Default off. Only the person switches it on
//! (the panel method calls [`set`]); an agent's call gets [`request`], never an Allow card, so
//! "Allow everything" can't answer it.
//!
//! Kept in one file under `app_data_dir()`, outside every sandbox (the walls deny that folder),
//! written atomically.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

/// The badge and the rules answer for a sandbox with local servers allowed.
pub const WHY_OPEN: &str = "Local ports open: programs in this sandbox can reach every local port on this PC.";
/// What an agent's call gets.
pub const ONLY_YOU: &str = "Only you can allow local servers for this sandbox: Sandbox tab, Walls, Allow local servers.";

/// Runs before the first Allow is stored (S2.5g registers the local secret guard's switch).
pub type FirstAllow = fn() -> Result<(), String>;

static FIRST_ALLOW: OnceLock<FirstAllow> = OnceLock::new();
/// One writer at a time: read, change, replace.
static LOCK: Mutex<()> = Mutex::new(());

/// S2.5g connects the hook once at startup.
pub fn set_first_allow_hook(hook: FirstAllow) {
    let _ = FIRST_ALLOW.set(hook);
}

fn file() -> PathBuf {
    crate::app_data_dir().join("sandbox-local-servers.json")
}

/// The chats with local servers allowed, as stored at `path` (missing or unreadable = none).
fn read(path: &Path) -> BTreeSet<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    value["allowed"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

/// Replace `path` with `allowed`: a temp file beside it, then a rename.
fn write(path: &Path, allowed: &BTreeSet<String>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("could not save local servers: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json!({"v": 1, "allowed": allowed}).to_string()).map_err(|e| format!("could not save local servers: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not save local servers: {e}")
    })
}

fn guard() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether `conv_id`'s sandbox may serve on its loopback.
pub fn allowed(conv_id: &str) -> bool {
    allowed_at(&file(), conv_id)
}

fn allowed_at(path: &Path, conv_id: &str) -> bool {
    !conv_id.is_empty() && read(path).contains(conv_id)
}

/// Whether any sandbox has local servers allowed.
pub fn any_allowed() -> bool {
    !read(&file()).is_empty()
}

/// The person's switch (the panel method only). On: the first-allow hook runs first; a failed
/// hook stores nothing and its error is the answer. Holds for programs started after it.
pub fn set(conv_id: &str, on: bool) -> Result<Value, String> {
    let restart: Vec<String> = super::programs::of(conv_id).iter().map(|p| p.name.clone()).collect();
    set_at(&file(), conv_id, on, FIRST_ALLOW.get().copied(), restart)
}

fn set_at(path: &Path, conv_id: &str, on: bool, hook: Option<FirstAllow>, restart: Vec<String>) -> Result<Value, String> {
    if conv_id.is_empty() {
        return Err("conv_id required".to_string());
    }
    let _lock = guard();
    let mut allowed = read(path);
    if on {
        if let Some(hook) = hook {
            hook()?;
        }
        allowed.insert(conv_id.to_string());
    } else {
        allowed.remove(conv_id);
    }
    write(path, &allowed)?;
    Ok(json!({"ok": true, "local_servers": on, "restart": restart}))
}

/// What an agent's call gets: never a switch, never a card.
pub fn request(_conv_id: &str) -> Value {
    json!({"ok": false, "needs": "person", "error": ONLY_YOU})
}

/// The sandbox is gone: drop its entry.
pub fn forget(conv_id: &str) {
    let _ = forget_at(&file(), conv_id);
}

fn forget_at(path: &Path, conv_id: &str) -> Result<(), String> {
    let _lock = guard();
    let mut allowed = read(path);
    if allowed.remove(conv_id) {
        write(path, &allowed)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-local-servers-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("sandbox-local-servers.json")
    }

    #[test]
    fn local_servers_are_off_until_the_person_allows() {
        let path = scratch("off");
        assert!(!allowed_at(&path, "x") && read(&path).is_empty(), "default off");
        let out = set_at(&path, "x", true, None, vec!["vite".into()]).unwrap();
        assert_eq!(out, json!({"ok": true, "local_servers": true, "restart": ["vite"]}));
        assert!(allowed_at(&path, "x"));
        assert!(!allowed_at(&path, "y"), "only that sandbox");
        set_at(&path, "x", false, None, vec![]).unwrap();
        assert!(!allowed_at(&path, "x"));
        assert!(WHY_OPEN.starts_with("Local ports open"));
    }

    #[test]
    fn an_agents_request_never_switches_it_on() {
        let path = scratch("agent");
        let out = request("x");
        assert_eq!((out["ok"].clone(), out["needs"].clone(), out["error"].clone()), (json!(false), json!("person"), json!(ONLY_YOU)));
        assert!(!allowed_at(&path, "x"));
        assert!(!path.exists(), "nothing written");
    }

    static RAN: AtomicUsize = AtomicUsize::new(0);
    static SEEN_STORED: AtomicUsize = AtomicUsize::new(0);
    static HOOK_FILE: OnceLock<PathBuf> = OnceLock::new();

    #[test]
    fn the_guard_hook_runs_before_the_flag_is_stored() {
        let path = HOOK_FILE.get_or_init(|| scratch("hook")).clone();
        fn hook() -> Result<(), String> {
            RAN.fetch_add(1, Ordering::SeqCst);
            if read(HOOK_FILE.get().unwrap()).contains("x") {
                SEEN_STORED.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
        set_at(&path, "x", true, Some(hook), vec![]).unwrap();
        assert_eq!(RAN.load(Ordering::SeqCst), 1);
        assert_eq!(SEEN_STORED.load(Ordering::SeqCst), 0, "the flag was not stored yet when the hook ran");
        assert!(allowed_at(&path, "x"));
        set_at(&path, "x", false, Some(hook), vec![]).unwrap();
        assert_eq!(RAN.load(Ordering::SeqCst), 1, "switching off runs no hook");
    }

    #[test]
    fn a_failed_hook_stores_nothing() {
        let path = scratch("fail");
        fn broken() -> Result<(), String> {
            Err("the local secret guard could not start".into())
        }
        assert_eq!(set_at(&path, "x", true, Some(broken), vec![]).unwrap_err(), "the local secret guard could not start");
        assert!(!allowed_at(&path, "x"));
        assert!(!path.exists());
    }

    #[test]
    fn forgetting_a_sandbox_removes_its_entry() {
        let path = scratch("forget");
        set_at(&path, "x", true, None, vec![]).unwrap();
        set_at(&path, "y", true, None, vec![]).unwrap();
        forget_at(&path, "x").unwrap();
        assert_eq!(read(&path), BTreeSet::from(["y".to_string()]));
        forget_at(&path, "nope").unwrap();
        assert!(!path.with_extension("json.tmp").exists(), "no temp file left");
    }
}
