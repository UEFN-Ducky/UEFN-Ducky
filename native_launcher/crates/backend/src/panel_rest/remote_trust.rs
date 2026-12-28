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

/// This PC's key, made and saved the first time. A saved one that doesn't open now is an
/// error: a new key would make this PC a stranger to every paired device.
pub async fn pc_key(store: &Store) -> Result<SecretKey> {
    let _one = WRITE.lock().await;
    if let Some(pem) = secrets::stored_key(store, PC_KEY).await.map_err(|e| e.0)? {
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

fn parsed(text: Option<String>) -> Map<String, Value> {
    match serde_json::from_str(&text.unwrap_or_default()) {
        Ok(Value::Object(rows)) => rows,
        _ => Map::new(),
    }
}

/// A list to look something up in: one that doesn't open lets nobody in.
async fn rows(store: &Store, name: &str) -> Map<String, Value> {
    parsed(secrets::get_key(store, name).await.ok().flatten())
}

/// A list to change and save: one that doesn't open now is an error, or the save would drop
/// every other device.
async fn rows_to_change(store: &Store, name: &str) -> Result<Map<String, Value>> {
    secrets::stored_key(store, name).await.map(parsed).map_err(|e| e.0)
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

fn viewer(pub_b64: &str, label: &str) -> Value {
    // `str(label or "Device").strip()[:40]`
    let label: String = if label.is_empty() { "Device" } else { label }.trim().chars().take(40).collect();
    json!({"pub": pub_b64, "label": label, "added": now_s() as i64})
}

/// Pin a viewer key (only from this PC's own window). Its id.
pub async fn approve(store: &Store, pub_b64: &str, label: &str) -> Result<String> {
    let id = pub_id(pub_b64)?;
    let _one = WRITE.lock().await;
    let mut rows = rows_to_change(store, VIEWERS_KEY).await?;
    rows.insert(id.clone(), viewer(pub_b64, label));
    save(store, &rows).await?;
    Ok(id)
}

pub async fn revoke(store: &Store, viewer_id: &str) -> Result<bool> {
    let _one = WRITE.lock().await;
    let mut rows = rows_to_change(store, VIEWERS_KEY).await?;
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
    let mut pinned = rows_to_change(store, PINNED_KEY).await?;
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

/// A new request: a `remote_pair_request` push to this PC's windows, and a notification
/// for a window hidden in the tray (never on the site or the phone).
pub fn announce(api: &crate::api::Api, id: &str, row: &Pending) {
    api.publish(vec![json!({"type": "remote_pair_request", "id": id, "label": row.label, "code": row.code})]);
    crate::notify::local_alert("A device wants to connect", &format!("{} · code {} · approve it in UEFN Ducky", row.label, row.code));
}

/// `[{id, label, code}]`, oldest first.
pub fn pending_requests() -> Value {
    pending().iter().map(|(id, row)| json!({"id": id, "label": row.label, "code": row.code})).collect()
}

/// This PC's window answers one request. False when it is gone (expired). One that can't be
/// saved now keeps waiting, so Allow can be pressed again.
pub async fn decide(store: &Store, viewer_id: &str, allow: bool) -> Result<bool> {
    let row = pending().iter().find(|(vid, _)| vid == viewer_id).map(|(_, row)| row.clone());
    let Some(row) = row else { return Ok(false) };
    if allow {
        return allow_waiting(store, viewer_id, &row, rows_to_change(store, VIEWERS_KEY)).await;
    }
    Ok(answered(viewer_id, &row))
}

/// Is it this very request, not a later one of the same device?
fn is_request(entry: &(String, Pending), viewer_id: &str, row: &Pending) -> bool {
    entry.0 == viewer_id && entry.1.at == row.at
}

/// Take one request off the list. False when it was gone already.
fn answered(viewer_id: &str, row: &Pending) -> bool {
    let mut rows = pending();
    let before = rows.len();
    rows.retain(|entry| !is_request(entry, viewer_id, row));
    rows.len() < before
}

/// Approve the device of a request that still waits once the list was `read` (a locked keyring
/// can hold that for minutes). Denied or expired meanwhile: false, and the device stays out.
async fn allow_waiting(store: &Store, viewer_id: &str, row: &Pending, read: impl std::future::Future<Output = Result<Map<String, Value>>>) -> Result<bool> {
    let _one = WRITE.lock().await;
    let before = read.await?;
    if !pending().iter().any(|entry| is_request(entry, viewer_id, row)) {
        return Ok(false);
    }
    let mut rows = before.clone();
    rows.insert(viewer_id.into(), viewer(&row.public, &row.label));
    save(store, &rows).await?;
    if answered(viewer_id, row) {
        return Ok(true);
    }
    // Denied during the save itself: the last word counts.
    save(store, &before).await?;
    Ok(false)
}

/// Tests: forget the waiting requests and the used signatures.
pub fn reset() {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).clear();
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The waiting requests are one list per process, three at most: such tests take turns.
    static REQUESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

    /// The keyring is locked when the person allows a new phone: nothing is written over, and
    /// after unlocking this PC is the same, with every device.
    #[tokio::test]
    async fn a_seal_that_refuses_changes_no_identity_and_drops_no_device() {
        use crate::agent::providers::secrets::tests::{new_store, refuse};
        let _alone = REQUESTS.lock().await;
        let (root, store) = new_store("trust-refuses");
        let blobs = || async { crate::store::secrets::all_blobs(&store).await.unwrap() };
        let me = pc_pub_b64(&store).await.unwrap();
        let (phone, old) = key();
        let (_, new) = key();
        let id = approve(&store, &old, "Old phone").await.unwrap();
        pin_pc(&store, "k1", &old).await.unwrap();
        let signature: Signature = SigningKey::from(phone).sign(b"hello");
        let signature = B64.encode(signature.to_bytes());
        assert!(verify(&store, &id, b"hello", &signature).await);
        let (asked, _) = pair_request(&store, &json!({"pub": new, "label": "New phone"})).await;
        assert_eq!(asked["result"]["pending"], true);
        let before = blobs().await;

        refuse(&store, true);
        let new_id = pub_id(&new).unwrap();
        for refused in [
            pc_pub_b64(&store).await.map(drop),
            approve(&store, &new, "New phone").await.map(drop),
            decide(&store, &new_id, true).await.map(drop),
            revoke(&store, &id).await.map(drop),
            pin_pc(&store, "k2", &new).await,
        ] {
            assert!(refused.as_ref().is_err_and(|why| why.contains("then try again.")), "{refused:?}");
        }
        assert!(!verify(&store, &id, b"hello", &signature).await, "nobody gets in while it refuses");
        assert_eq!(pinned_pc(&store, "k1").await, "");
        assert_eq!(blobs().await, before, "not one byte written");

        refuse(&store, false);
        assert!(decide(&store, &new_id, true).await.unwrap(), "the request still waits");
        assert!(!decide(&store, &new_id, true).await.unwrap(), "answered once");
        assert_eq!(pc_pub_b64(&store).await.unwrap(), me);
        assert_eq!(approved(&store).await.keys().collect::<Vec<_>>(), [&id, &new_id]);
        assert!(verify(&store, &id, b"hello", &signature).await);
        pin_pc(&store, "k2", &new).await.unwrap();
        assert_eq!((pinned_pc(&store, "k1").await, pinned_pc(&store, "k2").await), (old, new));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A request that waits, put there by hand: `(id, its public key)`.
    fn waiting(label: &str) -> (String, String) {
        let (_, public) = key();
        let id = pub_id(&public).unwrap();
        pending().push((id.clone(), Pending { public: public.clone(), label: label.into(), code: "ABCDEF".into(), at: Instant::now() }));
        (id, public)
    }

    /// Deny is pressed while Allow waits for the keyring to give out the list.
    #[tokio::test]
    async fn a_deny_while_allow_still_reads_the_list_keeps_the_device_out() {
        use crate::agent::providers::secrets::tests::new_store;
        let _alone = REQUESTS.lock().await;
        let (root, store) = new_store("trust-deny");
        let (_, old) = key();
        let old_id = approve(&store, &old, "Old phone").await.unwrap();
        let before = crate::store::secrets::all_blobs(&store).await.unwrap();
        for asks_again in [false, true] {
            let (id, public) = waiting("Phone");
            let row = pending().iter().find(|(vid, _)| *vid == id).unwrap().1.clone();
            let (reads, reading) = tokio::sync::oneshot::channel();
            let (open, opened) = tokio::sync::oneshot::channel::<()>();
            let read = async {
                reads.send(()).unwrap();
                opened.await.unwrap();
                rows_to_change(&store, VIEWERS_KEY).await
            };
            let deny = async {
                reading.await.unwrap();
                assert!(decide(&store, &id, false).await.unwrap(), "Deny doesn't wait");
                if asks_again {
                    let at = row.at + Duration::from_millis(1);
                    pending().push((id.clone(), Pending { public, label: "Phone".into(), code: "ABCDEF".into(), at }));
                }
                open.send(()).unwrap();
            };
            let (allowed, ()) = tokio::join!(allow_waiting(&store, &id, &row, read), deny);
            assert_eq!(allowed, Ok(false));
            assert_eq!(crate::store::secrets::all_blobs(&store).await.unwrap(), before, "not one byte written");
            assert_eq!(approved(&store).await.keys().collect::<Vec<_>>(), [&old_id]);
            assert_eq!(pending().iter().any(|(vid, _)| *vid == id), asks_again, "a later request still waits");
        }
        reset();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_deny_during_the_save_counts_and_an_expired_request_saves_nothing() {
        use crate::agent::providers::secrets::tests::new_store;
        let _alone = REQUESTS.lock().await;
        let (root, store) = new_store("trust-deny-save");
        // The one writer is busy, so the save waits.
        let (free, busy) = std::sync::mpsc::channel::<()>();
        let holds = tokio::spawn({
            let store = store.clone();
            async move { store.writer.write("test::hold", move |_| { let _ = busy.recv(); Ok(()) }).await }
        });
        let (id, _) = waiting("Phone");
        let deny = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(decide(&store, &id, false).await.unwrap());
            free.send(()).unwrap();
        };
        let (allowed, ()) = tokio::join!(decide(&store, &id, true), deny);
        assert_eq!(allowed, Ok(false));
        assert!(approved(&store).await.is_empty());
        holds.await.unwrap().unwrap();

        let (late, _) = waiting("Late");
        pending().iter_mut().find(|(vid, _)| *vid == late).unwrap().1.at = Instant::now().checked_sub(PENDING_TTL + Duration::from_secs(1)).unwrap();
        assert_eq!(decide(&store, &late, true).await, Ok(false));
        assert!(approved(&store).await.is_empty());

        let (kept, _) = waiting("Kept");
        assert_eq!(decide(&store, &kept, true).await, Ok(true));
        assert_eq!(approved(&store).await.keys().collect::<Vec<_>>(), [&kept]);
        assert_eq!(decide(&store, &kept, true).await, Ok(false), "answered once");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A copied profile: the rows were sealed for somebody else, the seal itself works.
    #[tokio::test]
    async fn rows_of_another_user_give_way_to_a_new_identity() {
        use crate::agent::providers::secrets::tests::{new_store, ANOTHER_USERS};
        let (root, store) = new_store("trust-copied");
        for name in [PC_KEY, VIEWERS_KEY, PINNED_KEY] {
            crate::store::secrets::set_blob(&store, name.into(), ANOTHER_USERS.into()).await.unwrap();
        }
        let me = pc_pub_b64(&store).await.unwrap();
        assert_eq!(pc_pub_b64(&store).await.unwrap(), me, "saved");
        let (_, phone) = key();
        let id = approve(&store, &phone, "Phone").await.unwrap();
        assert!(approved(&store).await.contains_key(&id));
        pin_pc(&store, "k1", &phone).await.unwrap();
        assert_eq!(pinned_pc(&store, "k1").await, phone);
        let _ = std::fs::remove_dir_all(root);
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
