//! Settings > Move to Linux (`backend/store/migrate_export.py`, `move_to_linux`): one
//! passphrase-locked zip that carries a Ducky from one PC to another.
//!
//! `ducky-move-<date>.zip` holds `manifest.json` (format, app version, OS, KDF salt,
//! nonce, counts; readable without the passphrase) and `payload.bin`: chats (with their
//! folders), settings, plans, workflows and API keys as JSON, zlib-compressed and sealed
//! with AES-256-GCM under a scrypt key from the passphrase. The manifest bytes are the
//! associated data, so an edited manifest fails like a wrong passphrase.
//!
//! Rows go through the repos, so this PC's sealing is opened on export and applied again
//! on import. Import never overwrites: a chat, plan or key already here is skipped.
//!
//! ponytail: scrypt is written out here (RFC 7914) as no crate of this build has it; the
//! parity test holds it to Python's `hashlib.scrypt`. Swap in the `scrypt` crate when it
//! is added. The archive's date is UTC (Python names it by the local date).
//! ponytail: the whole history is held in memory, as in Python; stream per chat if
//! exports pass a few hundred MB.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::{Aead, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rusqlite::params;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::agent::providers::secrets as keys;
use crate::api::site::app_version;
use crate::api::Api;
use crate::store::chat_messages::Save;
use crate::store::pyjson::{pystr, truthy};
use crate::store::{blocking, plans, seal, secrets};
use crate::workflows::bundles;

type Fields = Map<String, Value>;

pub const FORMAT: i64 = 1;
const MANIFEST: &str = "manifest.json";
const PAYLOAD: &str = "payload.bin";
/// scrypt cost: ~0.1 s and 32 MB per try, so a guessed passphrase costs the same.
const N: u64 = 1 << 15;
const R: u32 = 8;
const P: u32 = 1;
const MAX_MEM: u64 = 256 * 1024 * 1024;
pub const MIN_PASSPHRASE: usize = 8;
const DAMAGED: &str = "This archive is damaged.";
/// This PC's Remote identity and the devices it trusts: never exported, never imported
/// over this PC's own (an archive could otherwise hand its maker this PC's trust).
const STAYS_HERE: [&str; 3] = [super::remote_trust::PC_KEY, super::remote_trust::VIEWERS_KEY, super::remote_trust::PINNED_KEY];
const NOT_ONE: &str = "This file isn't a Ducky move archive.";

// ------------------------------------------------------------------ scrypt (RFC 7914)

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    for part in parts {
        inner.update(part);
    }
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// PBKDF2-HMAC-SHA256 with one round, as scrypt uses it.
fn pbkdf2_once(pass: &[u8], salt: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 32);
    let mut index: u32 = 1;
    while out.len() < len {
        out.extend_from_slice(&hmac(pass, &[salt, &index.to_be_bytes()]));
        index += 1;
    }
    out.truncate(len);
    out
}

fn salsa20_8(b: &mut [u32; 16]) {
    let mut x = *b;
    let step = |x: &mut [u32; 16], a: usize, p: usize, q: usize, k: u32| x[a] ^= x[p].wrapping_add(x[q]).rotate_left(k);
    for _ in 0..4 {
        for (a, p, q, k) in [
            (4, 0, 12, 7), (8, 4, 0, 9), (12, 8, 4, 13), (0, 12, 8, 18),
            (9, 5, 1, 7), (13, 9, 5, 9), (1, 13, 9, 13), (5, 1, 13, 18),
            (14, 10, 6, 7), (2, 14, 10, 9), (6, 2, 14, 13), (10, 6, 2, 18),
            (3, 15, 11, 7), (7, 3, 15, 9), (11, 7, 3, 13), (15, 11, 7, 18),
            (1, 0, 3, 7), (2, 1, 0, 9), (3, 2, 1, 13), (0, 3, 2, 18),
            (6, 5, 4, 7), (7, 6, 5, 9), (4, 7, 6, 13), (5, 4, 7, 18),
            (11, 10, 9, 7), (8, 11, 10, 9), (9, 8, 11, 13), (10, 9, 8, 18),
            (12, 15, 14, 7), (13, 12, 15, 9), (14, 13, 12, 13), (15, 14, 13, 18),
        ] {
            step(&mut x, a, p, q, k);
        }
    }
    for (word, mixed) in b.iter_mut().zip(x) {
        *word = word.wrapping_add(mixed);
    }
}

/// BlockMix over `2r` 16-word blocks.
fn block_mix(input: &[u32], out: &mut [u32], r: usize) {
    let mut x: [u32; 16] = input[(2 * r - 1) * 16..].try_into().expect("a 16-word block");
    for i in 0..2 * r {
        for (word, given) in x.iter_mut().zip(&input[i * 16..(i + 1) * 16]) {
            *word ^= given;
        }
        salsa20_8(&mut x);
        // Even blocks first, then odd ones.
        let at = if i % 2 == 0 { i / 2 } else { r + i / 2 };
        out[at * 16..(at + 1) * 16].copy_from_slice(&x);
    }
}

fn ro_mix(block: &mut [u32], n: usize, r: usize) {
    let words = 32 * r;
    let mut v = vec![0u32; n * words];
    let mut x = block.to_vec();
    let mut y = vec![0u32; words];
    for i in 0..n {
        v[i * words..(i + 1) * words].copy_from_slice(&x);
        block_mix(&x, &mut y, r);
        std::mem::swap(&mut x, &mut y);
    }
    for _ in 0..n {
        let tail = (2 * r - 1) * 16;
        let j = ((u64::from(x[tail + 1]) << 32 | u64::from(x[tail])) % n as u64) as usize;
        for (word, kept) in x.iter_mut().zip(&v[j * words..(j + 1) * words]) {
            *word ^= kept;
        }
        block_mix(&x, &mut y, r);
        std::mem::swap(&mut x, &mut y);
    }
    block.copy_from_slice(&x);
}

/// `hashlib.scrypt(..., maxmem=256 MB, dklen=32)`; Err for parameters Python refuses.
pub fn scrypt(pass: &[u8], salt: &[u8], n: u64, r: u32, p: u32) -> Result<[u8; 32], String> {
    let memory = 128u64.saturating_mul(u64::from(r)).saturating_mul(n.saturating_add(u64::from(p)).saturating_add(2));
    if n < 2 || !n.is_power_of_two() || r == 0 || p == 0 || u64::from(r) * u64::from(p) >= 1 << 30 || memory > MAX_MEM {
        return Err("invalid scrypt parameters".into());
    }
    let (n, r, p) = (n as usize, r as usize, p as usize);
    let bytes = pbkdf2_once(pass, salt, p * 128 * r);
    let mut words: Vec<u32> = bytes.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
    for block in words.chunks_exact_mut(32 * r) {
        ro_mix(block, n, r);
    }
    let mixed: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    Ok(pbkdf2_once(pass, &mixed, 32).try_into().expect("32 bytes"))
}

// ------------------------------------------------------------------ the archive

fn os_name() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

fn now_s() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `ducky-move-YYYY-MM-DD.zip`.
pub fn default_name() -> String {
    let days = (now_s() / 86_400.0).floor() as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("ducky-move-{year:04}-{month:02}-{day:02}.zip")
}

fn failed(error: crate::store::Error) -> String {
    error.0
}

/// Everything that moves, read through the repos.
async fn collect(api: &Api) -> Result<Value, String> {
    let store = api.repos.store().await.map_err(failed)?;
    let chats = api.repos.chats().await.map_err(failed)?;
    let who = api.repos.who().await.map_err(failed)?;
    let plan_rows = store
        .readers
        .read(|conn| {
            conn.prepare("SELECT project_id, key, kind, doc FROM plans ORDER BY project_id, key")?
                .query_map(params![], |r| {
                    let doc: String = r.get(3)?;
                    let kind: Option<String> = r.get(2)?;
                    Ok(json!({"project_id": r.get::<_, String>(0)?, "key": r.get::<_, String>(1)?, "kind": kind, "doc": serde_json::from_str::<Value>(&doc).unwrap_or(Value::Null)}))
                })?
                .collect::<rusqlite::Result<Vec<Value>>>()
        })
        .await
        .map_err(failed)?;
    let convs: Vec<Value> = chats.conv_list_all_projects(who.clone(), true).await.map_err(failed)?.into_iter().map(|(p, doc)| json!({"project_id": p, "doc": doc})).collect();
    let folders: Vec<Value> = chats.folders_list_all_projects(who).await.map_err(failed)?.into_iter().map(|(p, f)| json!({"project_id": p, "folders": f})).collect();
    let settings = api.repos.settings().await.map_err(failed)?.load_fields().await.map_err(failed)?;
    let workflows = bundles::export_folder(api, "", "").await?.unwrap_or_else(|| json!({"workflows": []}));
    let keys: Fields = all_keys(api).await?.into_iter().filter(|(name, _)| !STAYS_HERE.contains(&name.as_str())).collect();
    Ok(json!({"chats": convs, "folders": folders, "settings": settings, "plans": plan_rows, "workflows": workflows, "keys": keys}))
}

/// Every key that opens on this PC (`secrets.load_keys`).
async fn all_keys(api: &Api) -> Result<Fields, String> {
    let blobs = secrets::all_blobs(api.repos.store().await.map_err(failed)?).await.map_err(failed)?;
    blocking(move || Ok(blobs.into_iter().filter_map(|(name, blob)| seal::unprotect_secret(&blob).ok().filter(|v| !v.is_empty()).map(|v| (name, Value::from(v)))).collect()))
        .await
        .map_err(failed)
}

fn counts(data: &Value) -> Value {
    let many = |key: &str| data[key].as_array().map_or(0, Vec::len);
    json!({
        "chats": many("chats"),
        "settings": data["settings"].as_object().map_or(0, Map::len),
        "plans": many("plans"),
        "workflows": data["workflows"]["workflows"].as_array().map_or(0, Vec::len),
        "keys": data["keys"].as_object().map_or(0, Map::len),
    })
}

/// Write the archive to `dest` (a folder gets [`default_name`]): `{path, counts}`.
pub async fn export_archive(api: &Api, dest: &str, passphrase: &str) -> Result<Value, String> {
    if passphrase.chars().count() < MIN_PASSPHRASE {
        return Err(format!("Use a passphrase of at least {MIN_PASSPHRASE} characters."));
    }
    let data = collect(api).await?;
    let (dest, passphrase) = (dest.to_string(), passphrase.to_string());
    tokio::task::spawn_blocking(move || write_archive(&dest, &passphrase, &data)).await.map_err(|e| e.to_string())?
}

#[allow(clippy::disallowed_methods)] // runs on a blocking thread
fn write_archive(dest: &str, passphrase: &str, data: &Value) -> Result<Value, String> {
    let mut path = PathBuf::from(dest);
    if path.as_os_str().is_empty() || path.is_dir() {
        path = path.join(default_name());
    }
    // The rename below replaces what is there: only an older move archive may be.
    if path.exists() && entry(&path, MANIFEST).is_err() {
        return Err(format!("{} already exists and isn't a Ducky move archive: pick a folder or a new name.", path.display()));
    }
    let (mut salt, mut nonce) = ([0u8; 16], [0u8; 12]);
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce);
    let manifest = json!({
        "format": FORMAT,
        "app_version": app_version(),
        "os": os_name(),
        "created": now_s(),
        "kdf": {"name": "scrypt", "n": N, "r": R, "p": P, "salt": B64.encode(salt)},
        "cipher": {"name": "AES-256-GCM", "nonce": B64.encode(nonce)},
        "counts": counts(data),
    });
    let head = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    let mut zipped = ZlibEncoder::new(Vec::new(), Compression::new(6));
    zipped.write_all(data.to_string().as_bytes()).map_err(|e| e.to_string())?;
    let body = zipped.finish().map_err(|e| e.to_string())?;
    let key = scrypt(passphrase.as_bytes(), &salt, N, R, P)?;
    let aes = Aes256Gcm::new_from_slice(&key).expect("a 32-byte key");
    let sealed = aes.encrypt(Nonce::from_slice(&nonce), Payload { msg: &body, aad: &head }).map_err(|_| "could not seal the archive".to_string())?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    let written = (|| -> zip::result::ZipResult<()> {
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&tmp)?);
        zip.start_file(MANIFEST, stored)?;
        zip.write_all(&head)?;
        zip.start_file(PAYLOAD, stored)?;
        zip.write_all(&sealed)?;
        zip.finish()?;
        Ok(())
    })();
    if let Err(error) = written.map_err(|e| e.to_string()).and_then(|()| std::fs::rename(&tmp, &path).map_err(|e| e.to_string())) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(json!({"path": path.to_string_lossy(), "counts": manifest["counts"]}))
}

fn entry(src: &Path, name: &str) -> Result<Vec<u8>, String> {
    #[allow(clippy::disallowed_methods)] // runs on a blocking thread
    let file = std::fs::File::open(src).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    let mut found = zip.by_name(name).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    found.read_to_end(&mut out).map_err(|e| e.to_string())?;
    Ok(out)
}

/// The archive's manifest and its bytes (no passphrase needed).
pub fn read_manifest(src: &Path) -> Result<(Map<String, Value>, Vec<u8>), String> {
    let head = entry(src, MANIFEST).map_err(|_| NOT_ONE.to_string())?;
    let manifest: Map<String, Value> = serde_json::from_slice(&head).map_err(|_| NOT_ONE.to_string())?;
    let Some(format) = manifest.get("format").and_then(Value::as_i64) else { return Err(NOT_ONE.into()) };
    if format > FORMAT {
        return Err(format!("This archive is format {format}; update Ducky to import it."));
    }
    Ok((manifest, head))
}

/// `int(value)`: a whole number, or a float cut to one.
fn int(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64))
}

/// `(manifest, data)`; a wrong passphrase or a damaged file is its own message.
pub fn open_archive(src: &Path, passphrase: &str) -> Result<(Map<String, Value>, Value), String> {
    let (manifest, head) = read_manifest(src)?;
    let sealed = entry(src, PAYLOAD).map_err(|_| DAMAGED.to_string())?;
    let kdf = manifest.get("kdf").cloned().unwrap_or_default();
    let cipher = manifest.get("cipher").cloned().unwrap_or_default();
    if !kdf.is_object() || !cipher.is_object() {
        return Err(DAMAGED.into());
    }
    if kdf["name"] != "scrypt" {
        return Err("Unknown key format in this archive.".into());
    }
    let salt = kdf["salt"].as_str().and_then(|s| B64.decode(s).ok()).ok_or(DAMAGED)?;
    let nonce = cipher["nonce"].as_str().and_then(|s| B64.decode(s).ok()).filter(|n| n.len() == 12).ok_or(DAMAGED)?;
    let cost = |key: &str| int(&kdf[key]).filter(|v| *v > 0).ok_or(DAMAGED);
    let (n, r, p) = (cost("n")?, cost("r")?, cost("p")?);
    let key = scrypt(passphrase.as_bytes(), &salt, n as u64, u32::try_from(r).map_err(|_| DAMAGED)?, u32::try_from(p).map_err(|_| DAMAGED)?).map_err(|_| DAMAGED.to_string())?;
    let aes = Aes256Gcm::new_from_slice(&key).expect("a 32-byte key");
    let body = aes.decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed, aad: &head }).map_err(|_| "Wrong passphrase, or the archive was changed.".to_string())?;
    let mut json_text = String::new();
    ZlibDecoder::new(body.as_slice()).read_to_string(&mut json_text).map_err(|e| e.to_string())?;
    Ok((manifest, serde_json::from_str(&json_text).map_err(|e| e.to_string())?))
}

/// `str.title()`: each word's first letter upper, the rest lower.
fn title(said: &str) -> String {
    let mut out = String::new();
    let mut after_letter = false;
    for c in said.chars() {
        if c.is_alphabetic() {
            if after_letter {
                out.extend(c.to_lowercase());
            } else {
                out.extend(c.to_uppercase());
            }
            after_letter = true;
        } else {
            out.push(c);
            after_letter = false;
        }
    }
    out
}

fn list(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

/// Restore the archive into this PC's store: `{imported, skipped, skipped_chats,
/// source_os, summary}`. Rows already here are never overwritten.
pub async fn import_archive(api: &Api, src: &str, passphrase: &str) -> Result<Value, String> {
    let (src, given) = (PathBuf::from(src), passphrase.to_string());
    let (manifest, data) = tokio::task::spawn_blocking(move || open_archive(&src, &given)).await.map_err(|e| e.to_string())??;
    let store = api.repos.store().await.map_err(failed)?;
    let chats = api.repos.chats().await.map_err(failed)?;
    let who = api.repos.who().await.map_err(failed)?;
    let (mut imported_chats, mut imported_plans, mut imported_workflows) = (0usize, 0usize, 0usize);
    let (mut skipped_chats_n, mut skipped_plans) = (0usize, 0usize);
    let mut skipped_chats: Vec<String> = Vec::new();

    for row in list(&data["folders"]) {
        let pid = pystr(&row["project_id"]);
        let have = chats.folders_get(who.clone(), pid.clone()).await.map_err(failed)?;
        let known: HashSet<String> = have.iter().map(|f| pystr(&f["id"])).collect();
        let new: Vec<Value> = list(&row["folders"]).into_iter().filter(|f| !known.contains(&pystr(&f["id"]))).collect();
        if !new.is_empty() {
            chats.folders_replace(who.clone(), pid, have.into_iter().chain(new).collect()).await.map_err(failed)?;
        }
    }

    for row in list(&data["chats"]) {
        let mut doc = row["doc"].as_object().cloned().unwrap_or_default();
        let cid = doc.get("id").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        if cid.is_empty() || chats.conv_account(cid.clone()).await.map_err(failed)?.is_some() {
            skipped_chats_n += 1;
            skipped_chats.push(cid);
            continue;
        }
        let messages = doc.remove("messages").and_then(|m| m.as_array().cloned()).unwrap_or_default();
        let save = Save { project_id: pystr(&row["project_id"]), doc, messages: Some(messages), dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        chats.conv_save(who.clone(), save).await.map_err(failed)?;
        imported_chats += 1;
    }

    let values = data["settings"].as_object().cloned().unwrap_or_default();
    let imported_settings = if values.is_empty() { 0 } else { api.repos.settings().await.map_err(failed)?.save_fields(values, Fields::new(), None).await.map_err(failed)?.len() };

    for row in list(&data["plans"]) {
        let (pid, key) = (pystr(&row["project_id"]), pystr(&row["key"]));
        if plans::plan_get(store, pid.clone(), key.clone()).await.map_err(failed)?.is_some() {
            skipped_plans += 1;
            continue;
        }
        plans::plan_put(store, pid, key, if truthy(&row["kind"]) { pystr(&row["kind"]) } else { String::new() }, row["doc"].clone()).await.map_err(failed)?;
        imported_plans += 1;
    }

    let bundle = &data["workflows"];
    if truthy(&bundle["workflows"]) {
        let from = manifest.get("os").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| "old PC".into());
        let made = bundles::import_bundle(api, bundle, "", "", Some(format!("From {}", title(&from)).as_str())).await?;
        imported_workflows = made["workflows"].as_array().map_or(0, Vec::len);
    }

    let given: Vec<(String, String)> =
        data["keys"].as_object().into_iter().flatten().filter(|(k, v)| truthy(v) && !STAYS_HERE.contains(&k.as_str())).map(|(k, v)| (k.clone(), pystr(v))).collect();
    let have = all_keys(api).await?;
    let new: Vec<&(String, String)> = given.iter().filter(|(k, _)| !have.contains_key(k)).collect();
    for (name, value) in &new {
        keys::set_key(store, name, value).await.map_err(failed)?; // sealed for this PC
    }
    let skipped_keys = given.len() - new.len();

    let skipped_total = skipped_chats_n + skipped_plans + skipped_keys;
    Ok(json!({
        "imported": {"chats": imported_chats, "settings": imported_settings, "plans": imported_plans, "workflows": imported_workflows, "keys": new.len()},
        "skipped": {"chats": skipped_chats_n, "plans": skipped_plans, "keys": skipped_keys},
        "skipped_chats": skipped_chats,
        "source_os": manifest.get("os").cloned().unwrap_or_else(|| json!("")),
        "summary": format!("{imported_chats} chats, {} keys imported, {skipped_total} skipped", new.len()),
    }))
}

/// `move_to_linux(action, path, passphrase)`: `export` writes the archive into folder
/// `path`; `import` restores archive `path` here.
pub async fn move_to_linux(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let arg = |key: &str| args.get(key).map(pystr).unwrap_or_default();
    let (action, path, passphrase) = (arg("action"), arg("path"), arg("passphrase"));
    let out = match action.as_str() {
        "export" => export_archive(&api, &path, &passphrase).await,
        "import" => import_archive(&api, &path, &passphrase).await,
        _ => return Ok(json!({"ok": false, "error": format!("unknown action: {action}")})),
    };
    Ok(match out {
        Ok(Value::Object(fields)) => Value::Object([("ok".to_string(), Value::Bool(true))].into_iter().chain(fields).collect()),
        Ok(_) => json!({"ok": true}),
        Err(error) => json!({"ok": false, "error": error}),
    })
}

/// Parity probe (`POST /__rs/move_pc/{what}`).
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    match what {
        "scrypt" => {
            let salt = B64.decode(pystr(&body["salt"])).unwrap_or_default();
            let cost = |key: &str| body[key].as_u64().unwrap_or(0);
            match scrypt(pystr(&body["pass"]).as_bytes(), &salt, cost("n"), cost("r") as u32, cost("p") as u32) {
                Ok(key) => json!({"ok": true, "result": B64.encode(key)}),
                Err(error) => json!({"ok": false, "error": error}),
            }
        }
        "move" => move_to_linux(Arc::clone(api), body.as_object().cloned().unwrap_or_default()).await.unwrap_or(Value::Null),
        _ => json!({"ok": false, "error": format!("unknown probe {what}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_and_name_read_as_python_writes_them() {
        assert_eq!(title("linux"), "Linux");
        assert_eq!(title("old PC"), "Old Pc");
        let name = default_name();
        assert!(name.starts_with("ducky-move-20") && name.ends_with(".zip") && name.len() == "ducky-move-2026-11-28.zip".len());
    }

    #[test]
    fn an_export_never_replaces_a_file_that_is_not_an_archive() {
        let dir = std::env::temp_dir().join(format!("ducky-move-dest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("notes.txt");
        std::fs::write(&notes, "mine").unwrap();
        let error = write_archive(&notes.to_string_lossy(), "correct horse", &json!({})).unwrap_err();
        assert!(error.contains("isn't a Ducky move archive"), "{error}");
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), "mine");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_remote_identity_stays_on_this_pc() {
        assert_eq!(STAYS_HERE, ["remote_pc_key", "remote_viewers", "remote_pinned_pcs"]);
    }

    #[test]
    fn scrypt_refuses_what_python_refuses_and_is_stable() {
        assert!(scrypt(b"p", b"s", 3, 1, 1).is_err());
        assert!(scrypt(b"p", b"s", 1 << 20, 8, 1).is_err(), "over 256 MB");
        assert_eq!(scrypt(b"p", b"s", 16, 1, 1).unwrap(), scrypt(b"p", b"s", 16, 1, 1).unwrap());
        assert_ne!(scrypt(b"p", b"s", 16, 1, 1).unwrap(), scrypt(b"q", b"s", 16, 1, 1).unwrap());
    }
}
