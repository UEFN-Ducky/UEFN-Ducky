//! Files on data wires (`automations/files.py`): the ref that travels, the run folders a
//! node saves into, and the signed loopback link the editor shows a file through.
//!
//! A link is `/workflow-media/<sig>/<token>/<name>`: the token is the file's path (urlsafe
//! base64), the sig an HMAC-SHA256 of it with a key kept in AppData, so the page server
//! only hands out files this app linked, and only media types.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::Fields;

const RUNS_KEPT: usize = 100;
const DEFAULT_PANEL_LISTENER_PORT: i64 = 4200;
const FILTER_KINDS: [&str; 6] = ["image", "audio", "video", "mesh", "pdf", "svg"];
const NOT_SERVED: [&str; 7] = ["exr", "tga", "tif", "tiff", "usd", "usda", "ply"];

static KEY: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// `KIND_BY_EXT`: what a file is, by its extension.
pub fn kind_of(path: &str, fallback: &str) -> String {
    let ext = ext_of(path);
    let kind = match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tga" | "tif" | "tiff" | "exr" => "image",
        "glb" | "gltf" | "fbx" | "obj" | "usd" | "usda" | "usdz" | "stl" | "ply" => "mesh",
        "mp3" | "wav" | "ogg" | "m4a" | "flac" => "audio",
        "mp4" | "mov" | "webm" | "mkv" => "video",
        "pdf" => "pdf",
        "svg" => "svg",
        _ => fallback,
    };
    kind.to_string()
}

fn ext_of(path: &str) -> String {
    let name = name_of(path);
    match name.rfind('.') {
        Some(at) if at > 0 => name[at + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// `Path(text).name`.
pub fn name_of(path: &str) -> String {
    path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or_default().to_string()
}

/// `file_ref`.
pub fn file_ref(path: &str, kind: &str) -> Value {
    let kind = if FILTER_KINDS.contains(&kind) { kind } else { "file" };
    json!({"kind": kind, "path": path, "name": name_of(path)})
}

/// `is_file_ref`.
pub fn is_file_ref(value: &Value) -> bool {
    value.get("path").is_some_and(|p| super::super::expr::truthy(p)) && value.get("kind").is_some_and(Value::is_string)
}

/// The path a wired value names: a file ref's `path`, or the text itself.
pub fn path_of(value: &Value) -> String {
    match value {
        Value::Object(fields) => fields.get("path").and_then(Value::as_str).unwrap_or_default().trim().to_string(),
        Value::String(s) => s.trim().to_string(),
        _ => String::new(),
    }
}

fn safe(raw: &str) -> String {
    let cleaned: String = raw.trim().chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(80).collect();
    if cleaned.is_empty() { "run".into() } else { cleaned }
}

pub fn media_root(data_dir: &Path) -> PathBuf {
    data_dir.join("workflow_media")
}

/// `run_folder`: where one node of one run saves its files. A new run's folder drops the
/// workflow's oldest runs beyond the last 100.
#[allow(clippy::disallowed_methods)] // called on the run's blocking thread
pub fn run_folder(data_dir: &Path, workflow_id: &str, run_id: &str, node_id: &str) -> Result<PathBuf, String> {
    let wf_dir = media_root(data_dir).join(safe(workflow_id));
    let run_dir = wf_dir.join(safe(run_id));
    let fresh = !run_dir.exists();
    let path = run_dir.join(safe(node_id));
    std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
    if fresh {
        prune_runs(&wf_dir);
    }
    Ok(path)
}

#[allow(clippy::disallowed_methods)]
fn prune_runs(wf_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(wf_dir) else { return };
    let mut runs: Vec<(std::time::SystemTime, PathBuf)> =
        entries.flatten().filter(|e| e.path().is_dir()).map(|e| (e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), e.path())).collect();
    runs.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, old) in runs.into_iter().skip(RUNS_KEPT) {
        let _ = std::fs::remove_dir_all(old);
    }
}

/// The page server's port: one below the listener's (`panel_bind.panel_port`).
#[allow(clippy::disallowed_methods)]
pub fn page_port(data_dir: &Path) -> i64 {
    let pinned = std::env::var("UEFN_DUCKY_PANEL_PORT").ok().and_then(|port| port.trim().parse::<i64>().ok()).filter(|port| *port != 0);
    let saved = || {
        let file: Value = std::fs::read(data_dir.join("panel_port.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok())?;
        file["port"].as_i64().filter(|port| (1026..65535).contains(port))
    };
    pinned.or_else(saved).unwrap_or(DEFAULT_PANEL_LISTENER_PORT) - 1
}

/// `_key`: 32 random bytes in `workflow_media/.key`, made once (another process may win).
#[allow(clippy::disallowed_methods)]
fn key(data_dir: &Path) -> Vec<u8> {
    let mut kept = KEY.lock().unwrap_or_else(|p| p.into_inner());
    if !kept.is_empty() {
        return kept.clone();
    }
    let root = media_root(data_dir);
    let _ = std::fs::create_dir_all(&root);
    let path = root.join(".key");
    let mut data = std::fs::read(&path).unwrap_or_default();
    if data.len() < 32 {
        use aes_gcm::aead::rand_core::RngCore;
        let mut fresh = vec![0u8; 32];
        aes_gcm::aead::OsRng.fill_bytes(&mut fresh);
        let made = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).and_then(|mut f| std::io::Write::write_all(&mut f, &fresh));
        data = match made {
            Ok(()) => fresh,
            Err(_) => std::fs::read(&path).unwrap_or(fresh),
        };
    }
    *kept = data.clone();
    data
}

/// HMAC-SHA256 (RFC 2104) on `sha2`.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.iter().map(|b| b ^ byte).collect::<Vec<u8>>();
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(message).finalize();
    Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

fn sign(data_dir: &Path, text: &str) -> String {
    hmac_sha256(&key(data_dir), text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>()[..32].to_string()
}

/// `urllib.parse.quote` (safe `/`).
pub fn quote(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"_.-~/".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn served(path: &str) -> bool {
    let ext = ext_of(path);
    kind_of(path, "") != "" && !NOT_SERVED.contains(&ext.as_str())
}

/// `media_url`: the loopback link the editor shows this file through ("" when it can't be shown).
pub fn media_url(data_dir: &Path, path: &str) -> String {
    if path.is_empty() || !served(path) {
        return String::new();
    }
    let token = URL_SAFE_NO_PAD.encode(path.as_bytes());
    format!("http://127.0.0.1:{}/workflow-media/{}/{token}/{}", page_port(data_dir), sign(data_dir, path), quote(&name_of(path)))
}

/// `resolve_media`: the file a link points at; Err when it was not signed here or isn't media.
#[allow(clippy::disallowed_methods)]
pub fn resolve_media(data_dir: &Path, sig: &str, token: &str) -> Result<PathBuf, String> {
    let bytes = URL_SAFE_NO_PAD.decode(token.trim_end_matches('=')).map_err(|_| "bad link")?;
    let text = String::from_utf8(bytes).map_err(|_| "bad link")?;
    let want = sign(data_dir, &text);
    // constant-time compare
    if want.len() != sig.len() || want.bytes().zip(sig.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) != 0 {
        return Err("bad link".into());
    }
    let target = PathBuf::from(&text);
    if !served(&text) || !target.is_file() {
        return Err("not a file".into());
    }
    Ok(target)
}

/// `with_url`: a file ref with its link added (refreshed: the port or key may have changed).
pub fn with_url(data_dir: &Path, value: &Value) -> Value {
    let Value::Object(fields) = value else { return value.clone() };
    let path = fields.get("path").and_then(Value::as_str).unwrap_or_default();
    if path.is_empty() {
        return value.clone();
    }
    let mut out: Fields = fields.clone();
    match media_url(data_dir, path) {
        url if url.is_empty() => {
            out.remove("url");
        }
        url => {
            out.insert("url".into(), json!(url));
        }
    }
    Value::Object(out)
}

/// `refs_with_urls`: every file ref inside a value gets a fresh link.
pub fn refs_with_urls(data_dir: &Path, value: &Value, depth: usize) -> Value {
    if depth > 4 {
        return value.clone();
    }
    if is_file_ref(value) {
        return with_url(data_dir, value);
    }
    match value {
        Value::Array(items) => Value::Array(items.iter().map(|i| refs_with_urls(data_dir, i, depth + 1)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), refs_with_urls(data_dir, v, depth + 1))).collect()),
        _ => value.clone(),
    }
}

/// `refresh_links`: links for every file a workflow shows, picked files and what its runs made.
pub fn refresh_links(data_dir: &Path, mut wf: Value) -> Value {
    for node in wf["graph"]["nodes"].as_array_mut().into_iter().flatten() {
        if let Some(cfg) = node.get_mut("config").and_then(Value::as_object_mut) {
            for key in ["value", "inputs"] {
                if let Some(v) = cfg.get_mut(key) {
                    *v = refs_with_urls(data_dir, v, 0);
                }
            }
        }
    }
    for run in wf["runs"].as_array_mut().into_iter().flatten() {
        if let Some(outs) = run.get_mut("node_outputs").filter(|o| o.is_object()) {
            *outs = refs_with_urls(data_dir, outs, 0);
        }
    }
    wf
}

/// The content type a served file goes out with.
pub fn content_type(path: &Path) -> &'static str {
    match ext_of(&path.to_string_lossy()).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "glb" => "model/gltf-binary",
        "gltf" => "model/gltf+json",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// `_save_file_node`: copy what is wired in into the folder picked in the details.
#[allow(clippy::disallowed_methods)] // the run's blocking thread
pub fn save_file(cfg: &Fields, inputs: &Fields, data_dir: &Path) -> Result<Fields, String> {
    let text = |v: Option<&Value>| v.map(super::py_text).unwrap_or_default().trim().to_string();
    let folder = Some(text(inputs.get("folder"))).filter(|f| !f.is_empty()).unwrap_or_else(|| text(cfg.get("folder")));
    if folder.is_empty() {
        return Err("Choose the folder to save into in this node's details.".into());
    }
    let items: Vec<Value> = match inputs.get("file") {
        Some(Value::Array(items)) => items.clone(),
        Some(one) => vec![one.clone()],
        None => Vec::new(),
    }
    .into_iter()
    .filter(|i| !path_of(i).is_empty())
    .collect();
    if items.is_empty() {
        return Err("Nothing in File: wire a file in.".into());
    }
    let dest = match folder.strip_prefix("~") {
        Some(rest) => std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).map(|h| PathBuf::from(h).join(rest.trim_start_matches(['/', '\\']))).unwrap_or_else(|_| PathBuf::from(&folder)),
        None => PathBuf::from(&folder),
    };
    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    let name = text(cfg.get("name"));
    let mut saved: Vec<Value> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let source = PathBuf::from(path_of(item));
        if !source.is_file() {
            return Err(format!("{} isn't on this PC any more.", name_of(&source.to_string_lossy())));
        }
        let suffix = source.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        let stem_of = |s: &str| Path::new(s).file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let stem = if name.is_empty() { stem_of(&source.to_string_lossy()) } else if items.len() == 1 { stem_of(&name) } else { stem_of(&format!("{name}-{}", index + 1)) };
        let mut target = dest.join(format!("{stem}{suffix}"));
        if cfg.get("overwrite") != Some(&Value::Bool(true)) {
            let mut n = 2;
            while target.exists() && !same_file(&target, &source) {
                target = dest.join(format!("{stem} ({n}){suffix}"));
                n += 1;
            }
        }
        if !same_file(&target, &source) {
            std::fs::copy(&source, &target).map_err(|e| e.to_string())?;
        }
        let shown = target.to_string_lossy().to_string();
        saved.push(with_url(data_dir, &file_ref(&shown, &kind_of(&shown, "file"))));
    }
    let paths: Vec<Value> = saved.iter().map(|r| r["path"].clone()).collect();
    let file = if saved.len() == 1 { saved[0].clone() } else { Value::Array(saved.clone()) };
    Ok([
        ("ok".to_string(), json!(true)),
        ("outputs".to_string(), json!({"file": file, "path": saved[0]["path"]})),
        ("result".to_string(), json!({"saved": paths})),
    ]
    .into_iter()
    .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn refs_and_kinds() {
        assert_eq!(file_ref("C:/a/b.png", "image"), json!({"kind": "image", "path": "C:/a/b.png", "name": "b.png"}));
        assert_eq!(file_ref("x.bin", "any")["kind"], "file");
        assert_eq!(kind_of("m.GLB", "file"), "mesh");
        assert_eq!(quote("a b#.png"), "a%20b%23.png");
        assert!(!served("x.exr") && served("x.png"));
    }
}
