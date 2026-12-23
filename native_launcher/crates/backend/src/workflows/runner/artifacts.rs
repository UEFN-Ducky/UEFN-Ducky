//! A run's files (`automations/artifacts.py`): every chat has its own folder under
//! `<app data>/chats/<chat id>/`, and a run started from a chat one of its own inside it.
//! Never a folder two chats share. Folders are made with the first file.
#![allow(clippy::disallowed_methods)] // sync file work: the run's blocking thread, or `spawn_blocking`

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::store::pyjson::pystr;

/// Letters, digits, `-` and `_` kept, at most 80.
fn safe_id(raw: &str) -> String {
    let clean: String = raw.trim().chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(80).collect();
    if clean.is_empty() { "unknown".into() } else { clean }
}

/// The chat's folder: what its Agent step gets, and what it leaves there.
pub fn chat_dir(data_dir: &Path, conv_id: &str) -> PathBuf {
    data_dir.join("chats").join(safe_id(conv_id))
}

/// The folder of one run started from a chat.
pub fn run_dir(data_dir: &Path, conv_id: &str, run_id: &str) -> PathBuf {
    chat_dir(data_dir, conv_id).join(safe_id(run_id))
}

fn row(path: &Path) -> Value {
    json!({"path": path.to_string_lossy(), "name": path.file_name().unwrap_or_default().to_string_lossy()})
}

/// `{path, name}` of every file under `folder`, sorted.
pub fn list_files(folder: &Path) -> Vec<Value> {
    fn walk(folder: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => walk(&entry.path(), out),
                Ok(kind) if kind.is_file() => out.push(entry.path()),
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    walk(folder, &mut found);
    found.sort();
    found.iter().map(|path| row(path)).collect()
}

/// Copy the run's files (paths, or `{path}` rows) into `dest`; one that is gone is left out.
/// Gives the copies' rows.
pub fn copy_files_into(files: &[Value], dest: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    for file in files {
        let source = PathBuf::from(pystr(if file.is_object() { &file["path"] } else { file }));
        let Some(name) = source.file_name().filter(|_| source.is_file()) else { continue };
        let target = dest.join(name);
        let same = || matches!((source.canonicalize(), target.canonicalize()), (Ok(a), Ok(b)) if a == b);
        if same() || (std::fs::create_dir_all(dest).is_ok() && std::fs::copy(&source, &target).is_ok()) {
            out.push(row(&target));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runs_files_are_copied_once_and_listed_with_what_was_added() {
        let base = std::env::temp_dir().join(format!("ducky-artifacts-{}", crate::api::uuid4()));
        let (made, chat) = (base.join("made"), chat_dir(&base, "c 1/../x"));
        assert_eq!(chat, base.join("chats").join("c_1____x"), "an id never leaves the folder");
        std::fs::create_dir_all(&made).unwrap();
        std::fs::write(made.join("a.png"), "a").unwrap();
        let files = [json!({"path": made.join("a.png")}), json!(made.join("gone.png"))];
        assert!(copy_files_into(&[], &chat).is_empty() && !chat.exists(), "no files, no folder");
        let copies = copy_files_into(&files, &chat);
        assert_eq!(copies, [json!({"path": chat.join("a.png"), "name": "a.png"})]);
        assert_eq!(copy_files_into(&copies, &chat), copies, "onto itself: still there");
        std::fs::create_dir_all(chat.join("out")).unwrap();
        std::fs::write(chat.join("out/b.txt"), "b").unwrap();
        let names: Vec<Value> = list_files(&chat).iter().map(|file| file["name"].clone()).collect();
        assert_eq!(names, [json!("a.png"), json!("b.txt")]);
        assert_eq!(run_dir(&base, "", "r1"), base.join("chats").join("unknown").join("r1"));
        let _ = std::fs::remove_dir_all(base);
    }
}
