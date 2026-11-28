//! Plugin data scopes (`uefn_plugins/scopes.py`): the ids, the account id, a scope's row
//! and where its files live.
//!
//! ponytail: what follows one plugin call (`write_group`, `caller`, test sandboxes,
//! `PluginData`) is per call of plugin code and stays in the sidecar with it.

use std::path::PathBuf;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const LOCAL: &str = "_local";
pub const PERSONAL: &str = "personal";
pub const DOC_MAX_BYTES: usize = 1024 * 1024;
pub const ASSET_MAX_BYTES: usize = 100 * 1024 * 1024;
pub const SHARED_SEAL_OVERHEAD: usize = 33;

fn all_of(text: &str, max: usize, ok: impl Fn(char) -> bool) -> bool {
    !text.is_empty() && text.len() <= max && text.chars().all(ok)
}

fn lower_id(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
}

/// `^[a-z0-9._-]{1,64}$`, no leading dot, never `..`.
pub fn valid_plugin_id(pid: &str) -> bool {
    all_of(pid, 64, lower_id) && !pid.starts_with('.') && !pid.contains("..")
}

/// `^[a-z0-9._-]{1,128}$`, no leading dot, never `..`.
pub fn valid_doc_key(key: &str) -> bool {
    all_of(key, 128, lower_id) && !key.starts_with('.') && !key.contains("..")
}

/// `[a-z0-9._/-]` ≤256, every segment non-empty, none starting with a dot, never `..`.
pub fn valid_asset_path(path: &str) -> bool {
    all_of(path, 256, |c| lower_id(c) || c == '/') && !path.contains("..") && path.split('/').all(|seg| !seg.is_empty() && !seg.starts_with('.'))
}

/// `^[A-Za-z0-9_-]{1,64}$`, and neither `personal` nor `_local`.
pub fn valid_space_id(space: &str) -> bool {
    all_of(space, 64, |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')) && space != PERSONAL && space != LOCAL
}

/// Row/folder id of an account key (`site|email`); `_local` when signed out.
pub fn account_id_for(key: &str) -> String {
    if key.is_empty() {
        return LOCAL.into();
    }
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("a_{}", &hex[..16])
}

/// `personal_scope(account)`: `locked` is "this account's data key is not on this PC".
pub fn personal_scope(account: &str, locked: bool) -> Value {
    json!({"account": account, "id": PERSONAL, "kind": "personal", "label": "Local",
           "spaceId": "", "readOnly": locked, "state": if locked { "locked" } else { "ok" }})
}

/// `scopes_root(account)`: `<data>/scopes/<account>`, on Windows extended-length (`\\?\`).
pub fn scopes_root(data_dir: &std::path::Path, account: &str) -> PathBuf {
    let path = data_dir.join("scopes").join(account);
    if cfg!(windows) {
        let text = path.to_string_lossy();
        if !text.starts_with(r"\\?\") && path.is_absolute() {
            return PathBuf::from(if let Some(share) = text.strip_prefix(r"\\") { format!(r"\\?\UNC\{share}") } else { format!(r"\\?\{text}") });
        }
    }
    path
}

/// `plugin_dir(scope, plugin)`: `<scopes_root>/<personal|space>/<plugin>`.
pub fn plugin_dir(data_dir: &std::path::Path, account: &str, scope_id: &str, plugin: &str) -> Result<PathBuf, String> {
    if !valid_plugin_id(plugin) {
        return Err("invalid plugin id".into());
    }
    Ok(scopes_root(data_dir, account).join(scope_id).join(plugin))
}

/// `asset_file(scope, plugin, path)`: under the plugin's `files/`.
pub fn asset_file(data_dir: &std::path::Path, account: &str, scope_id: &str, plugin: &str, path: &str) -> Result<PathBuf, String> {
    if !valid_asset_path(path) {
        return Err("invalid file path".into());
    }
    Ok(path.split('/').fold(plugin_dir(data_dir, account, scope_id, plugin)?.join("files"), |dir, seg| dir.join(seg)))
}

/// `encode_doc`: compact, key-sorted, UTF-8 JSON (what is hashed, pushed and stored).
pub fn encode_doc(value: &Value) -> Vec<u8> {
    super::encode_reply(value).into_bytes()
}

/// The pure functions by name, for the parity tests (`/__rs/plugins/scopes`).
pub fn probe(function: &str, body: &Value) -> Value {
    let text = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    match function {
        "valid_plugin_id" => valid_plugin_id(&text("value")).into(),
        "valid_doc_key" => valid_doc_key(&text("value")).into(),
        "valid_asset_path" => valid_asset_path(&text("value")).into(),
        "valid_space_id" => valid_space_id(&text("value")).into(),
        "account_id_for" => account_id_for(&text("value")).into(),
        "personal_scope" => personal_scope(&text("account"), body["locked"] == Value::Bool(true)),
        "encode_doc" => String::from_utf8_lossy(&encode_doc(&body["value"])).into_owned().into(),
        _ => json!({"error": format!("unknown function: {function}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_checked_as_python_checks_them() {
        assert!(valid_plugin_id("blender-mcp.v2") && !valid_plugin_id(".x") && !valid_plugin_id("a..b") && !valid_plugin_id("A"));
        assert!(valid_doc_key(&"k".repeat(128)) && !valid_doc_key(&"k".repeat(129)));
        assert!(valid_asset_path("img/a.png") && !valid_asset_path("img//a.png") && !valid_asset_path("img/.a") && !valid_asset_path("/a"));
        assert!(valid_space_id("Team_1") && !valid_space_id("personal") && !valid_space_id("_local") && !valid_space_id("a b"));
    }

    #[test]
    fn the_account_id_is_a_hash_of_the_key() {
        assert_eq!(account_id_for(""), "_local");
        // hashlib.sha256(b"https://uefnducky.org|alice@example.com").hexdigest()[:16]
        let id = account_id_for("https://uefnducky.org|alice@example.com");
        assert!(id.starts_with("a_") && id.len() == 18);
        assert_eq!(encode_doc(&json!({"b": [1, 2.5], "a": "é"})), r#"{"a":"é","b":[1,2.5]}"#.as_bytes());
        assert_eq!(personal_scope("_local", true)["state"], "locked");
    }

    #[test]
    fn files_live_under_the_plugins_scope_folder() {
        let data = std::path::Path::new(if cfg!(windows) { r"C:\data" } else { "/data" });
        let file = asset_file(data, "_local", "personal", "demo", "img/a.png").unwrap();
        assert!(file.ends_with(std::path::Path::new("scopes/_local/personal/demo/files/img/a.png")));
        assert_eq!(asset_file(data, "_local", "personal", "demo", "../x"), Err("invalid file path".to_string()));
        assert_eq!(plugin_dir(data, "_local", "personal", "Demo"), Err("invalid plugin id".to_string()));
    }
}
