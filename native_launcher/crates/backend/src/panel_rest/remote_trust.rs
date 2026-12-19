//! Who may reach this PC remotely, decided on this PC (`frontend/remote_trust.py`).
//!
//! This PC has one P-256 identity key, sealed in the `secrets` table under
//! `remote_pc_key` (PKCS#8 PEM, as Python writes it). A phone, browser or other PC is a
//! viewer key the person approved in this PC's window after both screens showed the same
//! [`sas`] code. Signatures are raw `r||s` (64 bytes, base64), WebCrypto's format.
//!
//! The waiting requests are memory only, as in Python: a restart asks again.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use p256::{PublicKey, SecretKey};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::agent::providers::secrets;
use crate::store::Store;

pub const PC_KEY: &str = "remote_pc_key";
pub const VIEWERS_KEY: &str = "remote_viewers";
pub const PINNED_KEY: &str = "remote_pinned_pcs";
const CROCKFORD: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
pub const OFFER_SKEW_S: f64 = 120.0;
pub const PENDING_TTL: Duration = Duration::from_secs(600);
pub const PENDING_MAX: usize = 3;

type Result<T> = std::result::Result<T, String>;

/// One device waiting for this PC's window to answer.
#[derive(Clone)]
pub struct Pending {
    pub public: String,
    pub label: String,
    pub code: String,
    at: Instant,
}

static PENDING: LazyLock<Mutex<Vec<(String, Pending)>>> = LazyLock::new(Mutex::default);
/// Offer signatures already used (a signature works once), with when they were seen.
static SEEN: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);
/// The writes to the viewers / pinned rows, one at a time (Python's `_LOCK`).
static WRITE: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

fn now_s() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

// ------------------------------------------------------------------ this PC

/// This PC's key, made and saved the first time.
pub async fn pc_key(store: &Store) -> Result<SecretKey> {
    let _one = WRITE.lock().await;
    if let Some(pem) = secrets::get_key(store, PC_KEY).await.map_err(|e| e.0)? {
        if let Ok(key) = SecretKey::from_pkcs8_pem(&pem) {
            return Ok(key);
        }
    }
    let key = new_key();
    let pem = key.to_pkcs8_pem(LineEnding::LF).map_err(|e| e.to_string())?;
    secrets::set_key(store, PC_KEY, &pem).await.map_err(|e| e.0)?;
    Ok(key)
}

/// A fresh random P-256 key. A 32-byte draw is a valid scalar unless it is zero or past
/// the curve order (about 1 in 2^32): draw again then.
fn new_key() -> SecretKey {
    use aes_gcm::aead::rand_core::RngCore;
    loop {
        let mut raw = [0u8; 32];
        aes_gcm::aead::OsRng.fill_bytes(&mut raw);
        if let Ok(key) = SecretKey::from_slice(&raw) {
            return key;
        }
    }
}

fn spki(public: &PublicKey) -> Vec<u8> {
    public.to_public_key_der().map(|der| der.as_bytes().to_vec()).unwrap_or_default()
}

pub async fn pc_pub_b64(store: &Store) -> Result<String> {
    Ok(B64.encode(spki(&pc_key(store).await?.public_key())))
}

/// How the PC key is kept: `dpapi` (Windows), `file` (a master key file), `keychain`
/// (macOS) or `keyring` (Linux Secret Service).
pub fn key_protection() -> &'static str {
    if cfg!(windows) {
        "dpapi"
    } else if crate::app_data_dir().join("master.key").is_file() {
        "file"
    } else if cfg!(target_os = "macos") {
        "keychain"
    } else {
        "keyring"
    }
}

// ------------------------------------------------------------------ keys

/// A P-256 SPKI public key from base64.
pub fn load_pub(pub_b64: &str) -> Result<PublicKey> {
    let raw = B64.decode(pub_b64).map_err(|_| "not a public key".to_string())?;
    PublicKey::from_public_key_der(&raw).map_err(|_| {
        // Another kind of key (RSA, P-384, Ed25519) loads in Python, then fails its check.
        // ponytail: an algorithm `cryptography` can't load reads "not a P-256 key" here.
        use p256::pkcs8::spki::SubjectPublicKeyInfoRef;
        use p256::pkcs8::AssociatedOid;
        let other = SubjectPublicKeyInfoRef::try_from(raw.as_slice())
            .is_ok_and(|info| info.algorithm.parameters_oid().ok() != Some(p256::NistP256::OID) || info.algorithm.oid != p256::pkcs8::ObjectIdentifier::new_unwrap("1.2.840.10045.2.1"));
        if other { "not a P-256 key".to_string() } else { "not a public key".to_string() }
    })
}

pub fn pub_id(pub_b64: &str) -> Result<String> {
    let digest = Sha256::digest(spki(&load_pub(pub_b64)?));
    Ok(digest.iter().take(8).map(|b| format!("{b:02x}")).collect())
}

/// 6 Crockford base32 chars from sha256(pc SPKI || viewer SPKI): both screens show it.
pub fn sas(pc_pub: &str, viewer_pub: &str) -> Result<String> {
    let digest = Sha256::digest([spki(&load_pub(pc_pub)?), spki(&load_pub(viewer_pub)?)].concat());
    let bits = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) >> 2;
    Ok((0..6).map(|i| CROCKFORD[((bits >> (25 - 5 * i)) & 31) as usize] as char).collect())
}

// ------------------------------------------------------------------ signatures

pub async fn sign(store: &Store, msg: &[u8]) -> Result<String> {
    let signature: Signature = SigningKey::from(pc_key(store).await?).sign(msg);
    Ok(B64.encode(signature.to_bytes()))
}

pub fn verify_with(pub_b64: &str, msg: &[u8], sig_b64: &str) -> bool {
    let Ok(raw) = B64.decode(sig_b64) else { return false };
    if raw.len() != 64 {
        return false; // DER or anything else: only WebCrypto's raw r||s
    }
    let (Ok(public), Ok(signature)) = (load_pub(pub_b64), Signature::from_slice(&raw)) else { return false };
    VerifyingKey::from(&public).verify(msg, &signature).is_ok()
}

/// True only for a currently approved viewer's valid signature.
pub async fn verify(store: &Store, viewer_id: &str, msg: &[u8], sig_b64: &str) -> bool {
    let rows = approved(store).await;
    let public = rows.get(viewer_id).and_then(|row| row.get("pub")).and_then(Value::as_str);
    public.is_some_and(|public| verify_with(public, msg, sig_b64))
}

// ------------------------------------------------------------------ approved viewers

async fn rows(store: &Store, name: &str) -> Map<String, Value> {
    let text = secrets::get_key(store, name).await.ok().flatten().unwrap_or_default();
    match serde_json::from_str(&text) {
        Ok(Value::Object(rows)) => rows,
        _ => Map::new(),
    }
}

/// `{viewer id: {pub, label, added}}`.
pub async fn approved(store: &Store) -> Map<String, Value> {
    rows(store, VIEWERS_KEY).await
}

async fn save(store: &Store, rows: &Map<String, Value>) -> Result<()> {
    if rows.is_empty() {
        return secrets::clear_key(store, VIEWERS_KEY).await.map_err(|e| e.0);
    }
    let text = serde_json::to_string(rows).map_err(|e| e.to_string())?;
    secrets::set_key(store, VIEWERS_KEY, &text).await.map_err(|e| e.0)
}

/// Pin a viewer key (only from this PC's own window). Its id.
pub async fn approve(store: &Store, pub_b64: &str, label: &str) -> Result<String> {
    let id = pub_id(pub_b64)?;
    // `str(label or "Device").strip()[:40]`
    let label: String = if label.is_empty() { "Device" } else { label }.trim().chars().take(40).collect();
    let _one = WRITE.lock().await;
    let mut rows = approved(store).await;
    rows.insert(id.clone(), json!({"pub": pub_b64, "label": label, "added": now_s() as i64}));
    save(store, &rows).await?;
    Ok(id)
}

pub async fn revoke(store: &Store, viewer_id: &str) -> Result<bool> {
    let _one = WRITE.lock().await;
    let mut rows = approved(store).await;
    let gone = rows.shift_remove(viewer_id).is_some();
    if gone {
        save(store, &rows).await?;
    }
    Ok(gone)
}

// ------------------------------------------------------------------ signed signaling

fn h(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn offer_message(session: &str, ts: i64, offer_sdp: &str) -> Vec<u8> {
    format!("rtc1|{session}|{ts}|{}", h(offer_sdp)).into_bytes()
}

pub fn answer_message(session: &str, offer_sdp: &str, answer_sdp: &str) -> Vec<u8> {
    format!("rtc1a|{session}|{}|{}", h(offer_sdp), h(answer_sdp)).into_bytes()
}

fn text(value: &Value) -> String {
    crate::store::pyjson::pystr(value)
}

fn sdp(args: &Value, key: &str) -> String {
    args.get(key).filter(|v| v.is_object()).map(|v| text(&v["sdp"])).unwrap_or_default()
}

fn or_empty(value: &Value) -> String {
    if crate::store::pyjson::truthy(value) { text(value) } else { String::new() }
}

/// `""` when an approved device signed this offer just now; else why not.
pub async fn check_offer(store: &Store, args: &Value) -> String {
    let sig = or_empty(&args["sig"]);
    let ts = crate::store::pyjson::int(&args["ts"]);
    if sig.is_empty() || !crate::store::pyjson::truthy(&args["viewer"]) {
        return "This device isn't paired with this PC yet.".into();
    }
    if (now_s() - ts as f64).abs() > OFFER_SKEW_S {
        return "The connection request is too old. Check this device's clock.".into();
    }
    let msg = offer_message(&or_empty(&args["session"]), ts, &sdp(args, "offer"));
    if !verify(store, &text(&args["viewer"]), &msg, &sig).await {
        return "This device isn't approved on this PC.".into();
    }
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    seen.retain(|_, at| now.duration_since(*at).as_secs_f64() <= 2.0 * OFFER_SKEW_S);
    if seen.contains_key(&sig) {
        return "That connection request was already used.".into();
    }
    seen.insert(sig, now);
    String::new()
}

/// This PC signs its own offer to another PC (it is that PC's approved device).
pub async fn sign_offer(store: &Store, args: &Map<String, Value>) -> Result<Map<String, Value>> {
    let ts = now_s() as i64;
    let whole = Value::Object(args.clone());
    let msg = offer_message(&or_empty(&whole["session"]), ts, &sdp(&whole, "offer"));
    let mut out = args.clone();
    out.insert("viewer".into(), pub_id(&pc_pub_b64(store).await?)?.into());
    out.insert("ts".into(), ts.into());
    out.insert("sig".into(), sign(store, &msg).await?.into());
    Ok(out)
}

/// The other PC's pinned key (base64), `""` when none.
pub async fn pinned_pc(store: &Store, key_id: &str) -> String {
    rows(store, PINNED_KEY).await.get(key_id).filter(|v| crate::store::pyjson::truthy(v)).map(text).unwrap_or_default()
}

/// Remember the other PC's key the first time it answers our pair request.
pub async fn pin_pc(store: &Store, key_id: &str, pub_b64: &str) -> Result<()> {
    load_pub(pub_b64)?;
    let _one = WRITE.lock().await;
    let mut pinned = rows(store, PINNED_KEY).await;
    pinned.insert(key_id.into(), pub_b64.into());
    let text = serde_json::to_string(&pinned).map_err(|e| e.to_string())?;
    secrets::set_key(store, PINNED_KEY, &text).await.map_err(|e| e.0)
}

/// The answer to our offer was signed by the PC key we pinned.
pub fn check_answer(pc_pub: &str, args: &Value, result: &Value) -> bool {
    let msg = answer_message(&or_empty(&args["session"]), &sdp(args, "offer"), &sdp(result, "answer"));
    !pc_pub.is_empty() && result["pcPub"].as_str() == Some(pc_pub) && verify_with(pc_pub, &msg, &or_empty(&result["pcSig"]))
}

// ------------------------------------------------------------------ pairing

fn pending() -> std::sync::MutexGuard<'static, Vec<(String, Pending)>> {
    let mut rows = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    rows.retain(|(_, row)| row.at.elapsed() <= PENDING_TTL);
    rows
}

/// A viewer asks to be approved. Never approves anything: only [`decide`] does, from this
/// PC's window. `{ok, result: {pcPub, code, pending|approved}}`, and the request when it
/// is new (the caller announces it: [`announce`]).
pub async fn pair_request(store: &Store, args: &Value) -> (Value, Option<(String, Pending)>) {
    let public = or_empty(&args["pub"]);
    let label: String = or_empty(&args["label"]).split_whitespace().collect::<Vec<_>>().join(" ");
    let label: String = if label.is_empty() { "Device".into() } else { label.chars().take(40).collect() };
    let id = match pub_id(&public) {
        Ok(id) => id,
        Err(error) => return (json!({"ok": false, "error": error}), None),
    };
    let pc = match pc_pub_b64(store).await {
        Ok(pc) => pc,
        Err(error) => return (json!({"ok": false, "error": error}), None),
    };
    let code = sas(&pc, &public).unwrap_or_default();
    if approved(store).await.contains_key(&id) {
        return (json!({"ok": true, "result": {"pcPub": pc, "code": code, "approved": true}}), None);
    }
    let mut rows = pending();
    let fresh = !rows.iter().any(|(vid, _)| *vid == id);
    if fresh && rows.len() >= PENDING_MAX {
        // The oldest waiting request makes room (rows are in arrival order): refusing let
        // anyone who reaches the mailbox keep every slot full, so a real device never got in.
        rows.remove(0);
    }
    let mut news = None;
    if fresh {
        let row = Pending { public, label, code: code.clone(), at: Instant::now() };
        rows.push((id.clone(), row.clone()));
        news = Some((id, row));
    }
    (json!({"ok": true, "result": {"pcPub": pc, "code": code, "pending": true}}), news)
}

pub async fn pair_status(store: &Store, args: &Value) -> Value {
    let id = match pub_id(&or_empty(&args["pub"])) {
        Ok(id) => id,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let waiting = pending().iter().any(|(vid, _)| *vid == id);
    json!({"ok": true, "result": {"approved": approved(store).await.contains_key(&id), "pending": waiting}})
}

/// A new request: a `remote_pair_request` push to this PC's windows, and a tray alert
/// for a window hidden in the tray (never on the site or the phone).
pub fn announce(api: &crate::api::Api, id: &str, row: &Pending) {
    api.publish(vec![json!({"type": "remote_pair_request", "id": id, "label": row.label, "code": row.code})]);
    crate::notify::local_alert(api, "A device wants to connect", &format!("{} · code {} · approve it in UEFN Ducky", row.label, row.code));
}

/// `[{id, label, code}]`, oldest first.
pub fn pending_requests() -> Value {
    pending().iter().map(|(id, row)| json!({"id": id, "label": row.label, "code": row.code})).collect()
}

/// This PC's window answers one request. False when it is gone (expired).
pub async fn decide(store: &Store, viewer_id: &str, allow: bool) -> Result<bool> {
    let row = {
        let mut rows = pending();
        let at = rows.iter().position(|(vid, _)| vid == viewer_id);
        at.map(|at| rows.remove(at).1)
    };
    let Some(row) = row else { return Ok(false) };
    if allow {
        approve(store, &row.public, &row.label).await?;
    }
    Ok(true)
}

/// Tests: forget the waiting requests and the used signatures.
pub fn reset() {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).clear();
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> (SecretKey, String) {
        let key = new_key();
        let public = B64.encode(spki(&key.public_key()));
        (key, public)
    }

    /// Bytes p256 0.13 produced for a fixed key: the key file, the public key, the
    /// signature and the link key stay the same across crate updates.
    #[test]
    fn a_fixed_key_signs_and_agrees_as_before() {
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let (mine, theirs) = (SecretKey::from_slice(&[7; 32]).unwrap(), SecretKey::from_slice(&[9; 32]).unwrap());
        assert_eq!(
            mine.to_pkcs8_pem(LineEnding::LF).unwrap().as_str(),
            "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgBwcHBwcHBwcHBwcH\nBwcHBwcHBwcHBwcHBwcHBwcHBwehRANCAAQeGFMv1HVMAvMEHZx1zrM7g//YGsfO\nT+iCzLHJi8WJbqRsMRxOL/QN2Wo2U+bkVEXTLf5Ibs7XXHqQxqGIgcCj\n-----END PRIVATE KEY-----\n"
        );
        assert_eq!(hex(&spki(&mine.public_key())), "3059301306072a8648ce3d020106082a8648ce3d030107034200041e18532fd4754c02f3041d9c75ceb33b83ffd81ac7ce4fe882ccb1c98bc5896ea46c311c4e2ff40dd96a3653e6e45445d32dfe486eced75c7a90c6a18881c0a3");
        let signature: Signature = SigningKey::from(mine.clone()).sign(b"ducky");
        assert_eq!(hex(&signature.to_bytes()), "2ae10991251cd34507a0b412f8376e051cbabd3d7609edb092cb60afb6b0d77803b91ae30ff277038e7af9d1c7ee910c6f9f13cca6f0e5905eb7faed57adc1ca");
        let shared = p256::ecdh::diffie_hellman(mine.to_nonzero_scalar(), theirs.public_key().as_affine());
        assert_eq!(hex(shared.raw_secret_bytes()), "69d220c6ab7e6194927a8ca5da112e573c08dfccb743d3f7f76900484511feb5");
        assert_eq!(SecretKey::from_pkcs8_pem(&mine.to_pkcs8_pem(LineEnding::LF).unwrap()).unwrap(), mine);
    }

    #[test]
    fn a_raw_signature_verifies_and_der_does_not() {
        let (secret, public) = key();
        let signature: Signature = SigningKey::from(secret).sign(b"hello");
        assert!(verify_with(&public, b"hello", &B64.encode(signature.to_bytes())));
        assert!(!verify_with(&public, b"hellO", &B64.encode(signature.to_bytes())));
        assert!(!verify_with(&public, b"hello", &B64.encode(signature.to_der().as_bytes())));
    }

    #[test]
    fn the_code_is_six_crockford_chars_and_ids_are_16_hex() {
        let ((_, a), (_, b)) = (key(), key());
        let code = sas(&a, &b).unwrap();
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|c| CROCKFORD.contains(&c)));
        assert_ne!(code, sas(&b, &a).unwrap());
        assert_eq!(pub_id(&a).unwrap().len(), 16);
        assert!(load_pub("AAAA").is_err());
    }
}
