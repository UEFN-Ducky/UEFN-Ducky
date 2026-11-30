//! Store version signatures and compiled-plugin licensing (`backend/uefn_plugins/signing.py`):
//! the signed record kept beside an installed plugin, the check before a Store zip is
//! installed, and the licence gate a compiled plugin runs at load. The message and the
//! Ed25519 check are `api::update::sign`'s, called, never copied.
//!
//! ponytail: `fetch_store_public_key`, `write_built_in_key` and `release_public_key` are
//! release-script steps (they load signing.py by path before freezing) and stay Python.
//! No panel method lives here, so there is no `methods()`.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use axum::extract::Path as UrlPath;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine;
use serde_json::{json, Map, Value};

use crate::api::update::sign;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

/// The record file written next to an installed plugin (plugin root).
pub const SIG_FILENAME: &str = ".ducky-sig.json";
/// The Store's signed record names a private item's audience in this field.
pub const AUDIENCE_FIELD: &str = "team_id";
/// The signed fields, sorted (the same list as `sign`'s message).
pub const SIGNED_FIELDS: [&str; 7] = ["compiled", "issued_at", "sha256", "slug", AUDIENCE_FIELD, "version", "visibility"];
pub const DEFAULT_STORE_BASE: &str = "https://uefnducky.org";
/// Every licence refusal but a paused space says only this.
pub const NOT_LICENSED: &str = "This copy isn't licensed for this PC";

/// `str(record.get(key) or "")`.
fn text_of(record: &Map<String, Value>, key: &str) -> String {
    record.get(key).filter(|value| truthy(value)).map(pystr).unwrap_or_default()
}

/// `verify_signature`: `key_b64` empty means this build's pinned key. A missing or
/// malformed key or signature is false, never an error. Blocking (reads the pinned key).
pub fn verify_signature(record: &Map<String, Value>, signature_b64: &str, key_b64: &str) -> bool {
    let key = if key_b64.trim().is_empty() { sign::pinned_key() } else { key_b64.trim().to_string() };
    !key.is_empty() && !signature_b64.trim().is_empty() && sign::verify(record, signature_b64, &key)
}

/// `store_base_url`: given, else DUCKYOS_BASE_URL, else uefnducky.org.
pub fn store_base_url(base_url: &str) -> String {
    let env = std::env::var("DUCKYOS_BASE_URL").unwrap_or_default();
    let base = if base_url.is_empty() { env.as_str() } else { base_url };
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() { DEFAULT_STORE_BASE.to_string() } else { base.to_string() }
}

/// `release_key_problem`: '' when this build carries the Store's public key (`pinned`).
pub fn release_key_problem(pinned: &str) -> &'static str {
    if !pinned.trim().is_empty() {
        return "";
    }
    "This build doesn't carry the Store's signing key, so its Store installs would go \
     unverified. Release builds fetch the key from the Store automatically before \
     building the app: build the release with release/publish_app.py or \
     release/build_all.ps1."
}

/// `record_from_download`: the signed record ({…fields, signature}) of a download response.
pub fn record_from_download(meta: &Value) -> Option<Map<String, Value>> {
    let meta = meta.as_object()?;
    let rec = match meta.get("signature") {
        Some(Value::Object(rec)) => rec,
        _ if meta.get("sig").is_some_and(truthy) => meta,
        _ => return None,
    };
    rec.get("signature").is_some_and(truthy).then(|| rec.clone())
}

/// `write_installed_record`: the signed fields and the signature beside the plugin.
/// Best-effort. Blocking.
#[allow(clippy::disallowed_methods)] // callers are off the async workers
pub fn write_installed_record(plugin_root: &Path, record: &Map<String, Value>) {
    let mut keep = Map::new();
    for key in SIGNED_FIELDS.iter().chain(["signature"].iter()) {
        keep.insert((*key).to_string(), record.get(*key).cloned().unwrap_or(Value::Null));
    }
    if let Ok(text) = serde_json::to_string_pretty(&Value::Object(keep)) {
        let _ = std::fs::write(plugin_root.join(SIG_FILENAME), text + "\n");
    }
}

/// `read_installed_record`: the record beside the plugin, if it is a JSON object. Blocking.
#[allow(clippy::disallowed_methods)] // callers are off the async workers
pub fn read_installed_record(plugin_root: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(plugin_root.join(SIG_FILENAME)).ok()?;
    match serde_json::from_str(&text).ok()? {
        Value::Object(record) => Some(record),
        _ => None,
    }
}

/// The record beside `plugin_root` is a valid Store signature for `plugin_id`.
fn signed_for(plugin_root: &Path, plugin_id: &str, key_b64: &str) -> Option<Map<String, Value>> {
    let record = read_installed_record(plugin_root)?;
    let ok = text_of(&record, "slug") == plugin_id && verify_signature(&record, &text_of(&record, "signature"), key_b64);
    ok.then_some(record)
}

/// `store_signed_slugs`: plugin folders under `plugins_root` whose record is a valid Store
/// signature for that folder. Blocking.
#[allow(clippy::disallowed_methods)] // callers are off the async workers
pub fn store_signed_slugs(plugins_root: &Path, key_b64: &str) -> BTreeSet<String> {
    let Ok(entries) = std::fs::read_dir(plugins_root) else { return BTreeSet::new() };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|root| root.is_dir())
        .filter_map(|root| {
            let name = root.file_name()?.to_string_lossy().into_owned();
            signed_for(&root, &name, key_b64).map(|_| name)
        })
        .collect()
}

/// `installed_record_ok(plugin_id)`, on the plugin's installed folder. Blocking.
pub fn installed_record_ok(plugin_root: &Path, plugin_id: &str, key_b64: &str) -> bool {
    signed_for(plugin_root, plugin_id, key_b64).is_some()
}

/// `verify_download`: (ok, reason) for a Store download before install. `pinned` is this
/// build's key ('' in a dev run: allowed with a note). An unsigned item still installs; a
/// bad signature or a sha256 that does not match the zip is refused.
pub fn verify_download(record: Option<&Map<String, Value>>, zip_sha256: &str, pinned: &str) -> (bool, &'static str) {
    if pinned.trim().is_empty() {
        return (true, "this build has no Store signing key (dev run): unverified install allowed");
    }
    let Some(record) = record.filter(|record| record.get("signature").is_some_and(truthy)) else {
        return (true, "unsigned item");
    };
    let want = text_of(record, "sha256").trim().to_lowercase();
    if !want.is_empty() && !zip_sha256.is_empty() && want != zip_sha256.trim().to_lowercase() {
        return (false, "This download does not match its signature (checksum mismatch).");
    }
    if !verify_signature(record, &text_of(record, "signature"), pinned) {
        return (false, "This download's signature is invalid — refusing to install.");
    }
    (true, "ok")
}

/// One compiled plugin's load, as `verify_installed_record` sees it.
pub struct License<'a> {
    pub plugin_root: &'a Path,
    pub plugin_id: &'a str,
    pub version: &'a str,
    pub visibility: &'a str,
    pub audience: &'a str,
    /// Baked into the compiled binary; '' (a dev build) skips the gate.
    pub key_b64: &'a str,
}

/// `verify_installed_record`: the licence gate. `space_access(audience)` is
/// `scopes.space_access`: (ok, label) for the space a private plugin was published to.
/// Blocking.
pub fn verify_installed_record(license: &License, space_access: impl FnOnce(&str) -> (bool, String)) -> Result<(), String> {
    if std::env::var("DUCKY_SKIP_LICENSE_GATE").as_deref() == Ok("1") || license.key_b64.trim().is_empty() {
        return Ok(());
    }
    let refused = || NOT_LICENSED.to_string();
    let record = read_installed_record(license.plugin_root).filter(|record| record.get("signature").is_some_and(truthy)).ok_or_else(refused)?;
    if !verify_signature(&record, &text_of(&record, "signature"), license.key_b64) {
        return Err(refused());
    }
    let compiled = record.get("compiled").is_some_and(truthy);
    if text_of(&record, "slug") != license.plugin_id || text_of(&record, "version") != license.version || !compiled {
        return Err(refused());
    }
    let visibility = if license.visibility.is_empty() { "public" } else { license.visibility };
    if visibility != "public" {
        let audience = if license.audience.is_empty() { text_of(&record, AUDIENCE_FIELD) } else { license.audience.to_string() };
        let (ok, label) = space_access(&audience);
        if !ok {
            return Err(format!("Paused: no access to {label}"));
        }
    }
    Ok(())
}

/// The parity tests' probes (`/__rs/signing/{what}`), only under the tests.
pub fn routes(_api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let probe = |UrlPath(what): UrlPath<String>, Json(body): Json<Value>| async move {
        Json(tokio::task::spawn_blocking(move || probe(&what, &body)).await.unwrap_or_else(|_| json!({"ok": false, "error": "probe panicked"})))
    };
    Router::new().route("/__rs/signing/{what}", post(probe))
}

/// `sign` (a test key's `seed` → a signature) exists only to check the other direction:
/// Rust signs, Python verifies. The seed is the test's own, never logged.
fn probe(what: &str, body: &Value) -> Value {
    let text = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    let record = body["record"].as_object().cloned().unwrap_or_default();
    let engine = base64::engine::general_purpose::STANDARD;
    let result = match what {
        "canonical" => String::from_utf8_lossy(&sign::canonical_message(&record)).into_owned().into(),
        "verify" => verify_signature(&record, &text("signature"), &text("key")).into(),
        "sign" => {
            use ed25519_dalek::{Signer, SigningKey};
            let Some(seed) = engine.decode(text("seed")).ok().and_then(|seed| <[u8; 32]>::try_from(seed).ok()) else {
                return json!({"ok": false, "error": "seed must be 32 bytes"});
            };
            engine.encode(SigningKey::from_bytes(&seed).sign(&sign::canonical_message(&record)).to_bytes()).into()
        }
        "record_from_download" => record_from_download(&body["meta"]).map(Value::Object).unwrap_or(Value::Null),
        "verify_download" => {
            let (ok, reason) = verify_download(body["record"].as_object(), &text("sha256"), &text("key"));
            json!([ok, reason])
        }
        "write_record" => {
            write_installed_record(Path::new(&text("root")), &record);
            Value::Null
        }
        "read_record" => read_installed_record(Path::new(&text("root"))).map(Value::Object).unwrap_or(Value::Null),
        "store_signed_slugs" => json!(store_signed_slugs(Path::new(&text("root")), &text("key"))),
        "installed_record_ok" => installed_record_ok(Path::new(&text("root")), &text("plugin_id"), &text("key")).into(),
        "license" => {
            let (root, plugin_id, version, visibility, audience, key) = (text("root"), text("plugin_id"), text("version"), text("visibility"), text("audience"), text("key"));
            let license = License { plugin_root: Path::new(&root), plugin_id: &plugin_id, version: &version, visibility: &visibility, audience: &audience, key_b64: &key };
            // `spaces`: the spaces this PC may reach, by id → label.
            let spaces = body["spaces"].as_object().cloned().unwrap_or_default();
            let access = |space: &str| match spaces.get(space) {
                Some(label) => (true, pystr(label)),
                None => (false, space.to_string()),
            };
            match verify_installed_record(&license, access) {
                Ok(()) => Value::Null,
                Err(error) => error.into(),
            }
        }
        "release_key_problem" => release_key_problem(&text("key")).into(),
        _ => return json!({"ok": false, "error": format!("unknown probe: {what}")}),
    };
    json!({"ok": true, "result": result})
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn signed(seed: u8, fields: Value) -> (Map<String, Value>, String) {
        let signer = SigningKey::from_bytes(&[seed; 32]);
        let engine = base64::engine::general_purpose::STANDARD;
        let mut record = fields.as_object().cloned().unwrap();
        record.insert("signature".into(), engine.encode(signer.sign(&sign::canonical_message(&record)).to_bytes()).into());
        (record, engine.encode(signer.verifying_key().to_bytes()))
    }

    #[test]
    fn a_download_record_is_found_where_the_store_puts_it() {
        assert_eq!(record_from_download(&json!({"signature": {"signature": "s", "slug": "a"}})).unwrap()["slug"], "a");
        assert_eq!(record_from_download(&json!({"sig": 1, "signature": "s"})).unwrap()["sig"], 1);
        for meta in [json!([]), json!({"signature": {"slug": "a"}}), json!({"signature": "s"}), json!({"sig": 0, "signature": "s"})] {
            assert!(record_from_download(&meta).is_none(), "{meta}");
        }
    }

    #[test]
    fn a_download_and_a_compiled_load_are_checked_like_python() {
        let (record, key) = signed(3, json!({"slug": "p", "version": "1.0.0", "sha256": "AB", "visibility": "private", "team_id": "t1", "compiled": true, "issued_at": 9}));
        assert_eq!(verify_download(Some(&record), "ab", ""), (true, "this build has no Store signing key (dev run): unverified install allowed"));
        assert_eq!(verify_download(None, "ab", &key), (true, "unsigned item"));
        assert_eq!(verify_download(Some(&record), " ab ", &key), (true, "ok"));
        assert!(!verify_download(Some(&record), "cd", &key).0);
        let mut tampered = record.clone();
        tampered.insert("version".into(), json!("1.0.1"));
        assert!(!verify_download(Some(&tampered), "", &key).0);

        let dir = std::env::temp_dir().join(format!("ducky-signing-{}", std::process::id()));
        let root = dir.join("p");
        std::fs::create_dir_all(&root).unwrap();
        write_installed_record(&root, &record);
        assert_eq!(read_installed_record(&root).unwrap(), record);
        assert_eq!(store_signed_slugs(&dir, &key).into_iter().collect::<Vec<_>>(), ["p"]);
        let license = License { plugin_root: &root, plugin_id: "p", version: "1.0.0", visibility: "private", audience: "", key_b64: &key };
        assert_eq!(verify_installed_record(&license, |space| (space == "t1", "Team".into())), Ok(()));
        assert_eq!(verify_installed_record(&license, |_| (false, "Team".into())), Err("Paused: no access to Team".into()));
        assert_eq!(verify_installed_record(&License { version: "2.0.0", ..license }, |_| (true, String::new())), Err(NOT_LICENSED.into()));
        assert_eq!(verify_installed_record(&License { key_b64: "", version: "x", ..license }, |_| (false, String::new())), Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
