//! What a chat's engine things take on disk (S7.3 point 4): the last measured size of
//! its images, with when it was measured, or unknown. Measured while the engine runs,
//! read without it: `status` and `open_sandbox` never wake an engine to show a size.
//! Layers shared by several images count once.
//!
//! Disk work: call from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

use super::paths::SIZE_WARN_BYTES;

pub const VERSION: u64 = 1;

/// Measured sizes, one file per Ducky install, outside every sandbox.
pub fn store_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-storage.json")
}

/// One chat's last measurement: layer digest -> bytes, and when.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Measured {
    pub layers: BTreeMap<String, u64>,
    pub at: f64,
}

impl Measured {
    /// Each layer once, however many of the chat's images share it.
    pub fn unique_bytes(&self) -> u64 {
        self.layers.values().sum()
    }
}

/// Layers of the chat's images as the engine reported them, `(digest, bytes)` per
/// image; a digest seen twice is one layer.
pub fn measure(images: &[Vec<(String, u64)>], at: f64) -> Measured {
    let mut layers = BTreeMap::new();
    for (digest, bytes) in images.iter().flatten() {
        layers.insert(digest.clone(), *bytes);
    }
    Measured { layers, at }
}

// ponytail: one process lock for the sizes file.
static FILE: Mutex<()> = Mutex::new(());

fn load(path: &Path) -> BTreeMap<String, Measured> {
    // ponytail: a damaged or newer file reads as "unknown"; the next measurement rewrites it.
    let Ok(text) = std::fs::read_to_string(path) else { return BTreeMap::new() };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return BTreeMap::new() };
    if v.get("version").and_then(Value::as_u64) != Some(VERSION) {
        return BTreeMap::new();
    }
    let Some(chats) = v.get("chats").and_then(Value::as_object) else { return BTreeMap::new() };
    chats
        .iter()
        .filter_map(|(chat, m)| {
            let layers = m.get("layers")?.as_object()?.iter().filter_map(|(d, b)| Some((d.clone(), b.as_u64()?))).collect();
            Some((chat.clone(), Measured { layers, at: m.get("at")?.as_f64()? }))
        })
        .collect()
}

fn write(path: &Path, all: &BTreeMap<String, Measured>) -> Result<(), String> {
    let chats: serde_json::Map<String, Value> = all.iter().map(|(c, m)| (c.clone(), json!({"layers": m.layers, "at": m.at}))).collect();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&json!({"version": VERSION, "chats": chats})).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Save one chat's measurement (write-then-rename).
pub fn record(path: &Path, chat: &str, m: &Measured) -> Result<(), String> {
    let _g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let mut all = load(path);
    all.insert(chat.into(), m.clone());
    write(path, &all)
}

/// Forget a chat's measurement (its images were cleared): unknown again, not "0 MB".
pub fn forget(path: &Path, chat: &str) -> Result<(), String> {
    let _g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let mut all = load(path);
    if all.remove(chat).is_none() {
        return Ok(());
    }
    write(path, &all)
}

pub fn last(path: &Path, chat: &str) -> Option<Measured> {
    let _g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    load(path).remove(chat)
}

fn mb(bytes: u64) -> f64 {
    (bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0
}

/// Fields for `status` and `open_sandbox`: `images_mb` and `images_measured_at` (null
/// when never measured), and `size_warning` over the work folder plus the images'
/// unique bytes.
pub fn fields(path: &Path, chat: &str, work_bytes: u64) -> Value {
    let m = last(path, chat);
    let images = m.as_ref().map(Measured::unique_bytes);
    json!({
        "images_mb": images.map(mb),
        "images_measured_at": m.as_ref().map(|m| m.at),
        "size_warning": work_bytes.saturating_add(images.unwrap_or(0)) > SIZE_WARN_BYTES,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-storage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("sizes.json")
    }

    #[test]
    fn shared_layers_count_once() {
        let m = measure(&[vec![("base".into(), 100), ("web".into(), 10)], vec![("base".into(), 100), ("api".into(), 5)]], 1.0);
        assert_eq!(m.unique_bytes(), 115);
    }

    #[test]
    fn unknown_until_measured_then_last_value_and_time() {
        let path = tmp("unknown");
        let f = fields(&path, "chat-a", 0);
        assert!(f["images_mb"].is_null() && f["images_measured_at"].is_null());
        assert_eq!(f["size_warning"], false);
        record(&path, "chat-a", &measure(&[vec![("l".into(), 2 * 1_048_576)]], 42.0)).unwrap();
        let f = fields(&path, "chat-a", 0);
        assert_eq!(f["images_mb"], 2.0);
        assert_eq!(f["images_measured_at"], 42.0);
        assert!(fields(&path, "chat-b", 0)["images_mb"].is_null(), "chats stay apart");
        forget(&path, "chat-a").unwrap();
        assert!(fields(&path, "chat-a", 0)["images_mb"].is_null());
    }

    #[test]
    fn images_count_toward_the_size_warning() {
        let path = tmp("warn");
        let half = SIZE_WARN_BYTES / 2 + 1;
        record(&path, "chat-a", &measure(&[vec![("big".into(), half)], vec![("big".into(), half)]], 1.0)).unwrap();
        assert_eq!(fields(&path, "chat-a", 0)["size_warning"], false, "a shared layer is not counted twice");
        assert_eq!(fields(&path, "chat-a", half)["size_warning"], true);
    }

    #[test]
    fn a_damaged_file_reads_as_unknown() {
        let path = tmp("damaged");
        std::fs::write(&path, "{nope").unwrap();
        assert!(fields(&path, "chat-a", 0)["images_mb"].is_null());
        record(&path, "chat-a", &measure(&[], 3.0)).unwrap();
        assert_eq!(fields(&path, "chat-a", 0)["images_mb"], 0.0);
    }
}
