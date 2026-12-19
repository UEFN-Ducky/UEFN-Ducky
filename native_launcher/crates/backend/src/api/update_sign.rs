//! The Store's signature over a version record (`backend/uefn_plugins/signing.py`:
//! `canonical_message`, `verify_signature`, `built_in_public_key`): Ed25519 over the
//! record's signed fields, one `key=value` line each, sorted by key.

use std::path::{Path, PathBuf};

use base64::Engine;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::{Map, Value};

use crate::store::pyjson::{pystr, truthy};

/// Written by the release from the Store and shipped with the app; never in git.
pub const BUILT_IN_KEY_FILE: &str = "store_signing_key.json";
/// The signed fields, in the order the canonical message sorts them.
const SIGNED_FIELDS: [&str; 7] = ["compiled", "issued_at", "sha256", "slug", "team_id", "version", "visibility"];

/// Python's `int(raw)`, or 0 where it raises.
fn int(raw: Option<&Value>) -> i64 {
    match raw {
        Some(Value::Bool(on)) => i64::from(*on),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)).unwrap_or(0),
        Some(Value::String(text)) => text.trim().replace('_', "").parse().unwrap_or(0),
        _ => 0,
    }
}

fn norm(key: &str, record: &Map<String, Value>) -> String {
    let raw = record.get(key);
    match key {
        "compiled" => if raw.is_some_and(truthy) { "true" } else { "false" }.to_string(),
        "issued_at" => int(raw).to_string(),
        "sha256" => raw.filter(|raw| truthy(raw)).map(pystr).unwrap_or_default().trim().to_lowercase(),
        _ => raw.filter(|raw| !raw.is_null()).map(pystr).unwrap_or_default(),
    }
}

/// The bytes the Store signs for `record` (matches the server).
pub fn canonical_message(record: &Map<String, Value>) -> Vec<u8> {
    SIGNED_FIELDS.iter().map(|key| format!("{key}={}", norm(key, record))).collect::<Vec<_>>().join("\n").into_bytes()
}

fn b64(text: &str) -> Option<Vec<u8>> {
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

/// A base64 Ed25519 public key (32 bytes).
pub fn valid_public_key(key: &str) -> bool {
    b64(key).is_some_and(|bytes| bytes.len() == 32)
}

/// True only when `signature_b64` is a valid signature over `record` by `key_b64`. A
/// missing or malformed key or signature is false, never an error.
pub fn verify(record: &Map<String, Value>, signature_b64: &str, key_b64: &str) -> bool {
    let (Some(key), Some(signature)) = (b64(key_b64.trim()), b64(signature_b64.trim())) else { return false };
    let Ok(key) = <[u8; 32]>::try_from(key.as_slice()) else { return false };
    let (Ok(key), Ok(signature)) = (VerifyingKey::from_bytes(&key), Signature::from_slice(&signature)) else { return false };
    key.verify(&canonical_message(record), &signature).is_ok()
}

/// Where a release ships the key, beside this program: the Python app's own folder
/// (`_internal/backend/uefn_plugins`), or next to the EXE.
fn key_paths(exe_dir: &Path) -> [PathBuf; 3] {
    [
        crate::bundle_dir(exe_dir).join("backend").join("uefn_plugins").join(BUILT_IN_KEY_FILE),
        exe_dir.join("backend").join("uefn_plugins").join(BUILT_IN_KEY_FILE),
        exe_dir.join(BUILT_IN_KEY_FILE),
    ]
}

/// `built_in_public_key` of the build in `exe_dir`: '' when it carries none (a dev run).
/// Blocking: call it from `spawn_blocking`.
pub fn built_in_key(exe_dir: &Path) -> String {
    for path in key_paths(exe_dir) {
        #[allow(clippy::disallowed_methods)] // the caller is off the async workers
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let key = serde_json::from_str::<Value>(&text).ok().map(|data| pystr(&data["public_key"]).trim().to_string()).unwrap_or_default();
        if valid_public_key(&key) {
            return key;
        }
    }
    String::new()
}

/// The key this running build verifies updates with ('' when it carries none). Blocking.
pub fn pinned_key() -> String {
    let exe = std::env::current_exe().ok();
    exe.as_deref().and_then(Path::parent).map(built_in_key).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;

    fn record(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn the_message_is_each_signed_field_as_python_writes_it() {
        let rec = record(json!({"slug": "uefn-ducky-app", "version": "1.2.3", "sha256": " ABC ", "visibility": "public", "team_id": "", "compiled": 0, "issued_at": "17", "extra": 1}));
        assert_eq!(String::from_utf8(canonical_message(&rec)).unwrap(), "compiled=false\nissued_at=17\nsha256=abc\nslug=uefn-ducky-app\nteam_id=\nversion=1.2.3\nvisibility=public");
        let odd = record(json!({"compiled": "x", "issued_at": 12.9, "sha256": null, "slug": null, "version": 3, "visibility": true}));
        assert_eq!(String::from_utf8(canonical_message(&odd)).unwrap(), "compiled=true\nissued_at=12\nsha256=\nslug=\nteam_id=\nversion=3\nvisibility=True");
        assert_eq!(int(Some(&json!("1.5"))), 0);
    }

    /// Bytes ed25519-dalek 2 produced for a fixed key: signatures stay the same across
    /// crate updates.
    #[test]
    fn a_fixed_key_signs_as_before() {
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let signer = SigningKey::from_bytes(&[7; 32]);
        assert_eq!(hex(&signer.verifying_key().to_bytes()), "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c");
        let signature = signer.sign(b"ducky").to_bytes();
        assert_eq!(hex(&signature), "1e6cf3e1a37eb2018aed066f201376dc7e8b010075b42345eb358c2a4c88cffb670dd4ab5ddc1cc5856f218353055b5d5ae72d1844323dbde9db03433cf33f0e");
        assert!(signer.verifying_key().verify(b"ducky", &Signature::from_bytes(&signature)).is_ok());
    }

    #[test]
    fn a_signature_checks_out_only_for_its_record_and_key() {
        let signer = SigningKey::from_bytes(&[7; 32]);
        let key = base64::engine::general_purpose::STANDARD.encode(signer.verifying_key().to_bytes());
        let rec = record(json!({"slug": "uefn-ducky-app", "version": "2.0.0", "sha256": "ab", "visibility": "public", "team_id": "", "compiled": false, "issued_at": 5}));
        let signature = base64::engine::general_purpose::STANDARD.encode(signer.sign(&canonical_message(&rec)).to_bytes());
        assert!(valid_public_key(&key) && verify(&rec, &signature, &format!(" {key}\n")));
        let mut changed = rec.clone();
        changed.insert("version".into(), json!("2.0.1"));
        assert!(!verify(&changed, &signature, &key));
        let other = base64::engine::general_purpose::STANDARD.encode(SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes());
        assert!(!verify(&rec, &signature, &other));
        for (signature, key) in [(signature.as_str(), ""), ("", key.as_str()), ("not base64!", key.as_str()), (signature.as_str(), "AAAA")] {
            assert!(!verify(&rec, signature, key));
        }
    }

    #[test]
    fn the_built_in_key_is_read_from_the_apps_folder() {
        let dir = std::env::temp_dir().join(format!("ducky-sign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(built_in_key(&dir), "");
        let folder = dir.join("_internal").join("backend").join("uefn_plugins");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(BUILT_IN_KEY_FILE), r#"{"public_key": "short"}"#).unwrap();
        assert_eq!(built_in_key(&dir), "");
        let key = base64::engine::general_purpose::STANDARD.encode([1u8; 32]);
        std::fs::write(dir.join(BUILT_IN_KEY_FILE), format!(r#"{{"public_key": " {key} "}}"#)).unwrap();
        assert_eq!(built_in_key(&dir), key);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
