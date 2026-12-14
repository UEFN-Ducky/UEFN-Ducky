//! Project path rules shared by every write (`backend/workspace/paths.py`).
//!
//! A write may go anywhere inside its project, any file type: only a path outside the
//! project is refused.

use std::path::{Component, Path, PathBuf};

pub const WRITE_OUTSIDE_PROJECT_FORBIDDEN: &str = "That path is outside the project. Writes go anywhere inside the open project (or a \
folder the step lends); open the other project first to write there.";

/// `content_hash`: the first 16 hex characters of the text's SHA-256 (the journal's and
/// the editor history's id).
pub use crate::store::ledger::hash as content_hash;

/// Forward slashes, no leading `./` or `/`, no surrounding whitespace.
pub fn normalize_rel(path: &str) -> String {
    let mut p = path.trim().replace('\\', "/");
    while let Some(rest) = p.strip_prefix("./") {
        p = rest.to_string();
    }
    p.trim_start_matches('/').to_string()
}

/// Python's `repr` of a plain string, as the refusals quote a path.
pub fn pyrepr(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{}\"", text.replace('\\', "\\\\"))
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// POSIX only: `path` when it is a real full path (its top folder exists), else "".
pub fn posix_full_path(path: &str) -> String {
    if cfg!(windows) {
        return String::new();
    }
    let p = path.trim();
    if !p.starts_with('/') || p.starts_with("//") {
        return String::new();
    }
    let top = p[1..].split('/').next().unwrap_or_default();
    if !top.is_empty() && Path::new("/").join(top).is_dir() { p.to_string() } else { String::new() }
}

/// `os.path.isabs` as the lanes and the writer read a path written either way.
pub fn looks_absolute(path: &str) -> bool {
    path.starts_with('/') || path.starts_with('\\') || (path.len() > 1 && path.as_bytes()[1] == b':')
}

/// `os.path.abspath`: joined to the working folder and `.` / `..` folded, no disk lookups.
pub fn abs_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(out.components().next_back(), Some(Component::RootDir | Component::Prefix(_)) | None) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A canonical path without the `\\?\` prefix Windows adds.
fn plain(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

/// `real_path`: `os.path.realpath`, which also holds for a path that does not exist yet
/// (its longest existing parent is resolved, the rest kept), and never names the copy
/// Windows is replacing (`\$Extend\$Deleted\`).
#[allow(clippy::disallowed_methods)]
pub fn real_path(path: &Path) -> PathBuf {
    let full = abs_path(path);
    let mut head = full.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(found) = std::fs::canonicalize(&head) {
            let mut got = plain(found);
            for name in rest.iter().rev() {
                got.push(name);
            }
            if got.to_string_lossy().to_lowercase().contains(r"\$extend\$deleted\") {
                if let (Some(parent), Some(name)) = (full.parent(), full.file_name()) {
                    return real_path(parent).join(name);
                }
            }
            return got;
        }
        match (head.file_name().map(ToOwned::to_owned), head.parent().map(Path::to_path_buf)) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                head = parent;
            }
            _ => return full,
        }
    }
}

/// `os.path.normcase` for comparing: case-folded with backslashes on Windows.
pub fn normcase(path: &str) -> String {
    if cfg!(windows) { path.replace('/', "\\").to_lowercase() } else { path.to_string() }
}

/// `full` below `base` (both already resolved), compared as the OS compares names.
fn below(full: &Path, base: &Path) -> Option<Vec<String>> {
    let parts = |p: &Path| p.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>();
    let (full, base) = (parts(full), parts(base));
    if base.len() > full.len() || full.iter().zip(&base).any(|(a, b)| normcase(a) != normcase(b)) {
        return None;
    }
    Some(full[base.len()..].to_vec())
}

/// `full_path` relative to `root` with forward slashes (`.` for the root itself), or
/// None when it is outside.
pub fn rel_from_root(full_path: &Path, root: &Path) -> Option<String> {
    let rest = below(&real_path(full_path), &real_path(root))?;
    Some(if rest.is_empty() { ".".to_string() } else { rest.join("/") })
}

/// The island folder: the writer is often handed `…/<Project>/Content`.
pub fn island_root(path: &Path) -> PathBuf {
    let full = real_path(path);
    if full.file_name().is_some_and(|name| name.to_string_lossy().to_lowercase() == "content") {
        if let Some(parent) = full.parent() {
            return parent.to_path_buf();
        }
    }
    full
}

/// True when `root`'s own folder is named Content.
pub fn is_content_root(root: &Path) -> bool {
    !root.as_os_str().is_empty() && real_path(root).file_name().is_some_and(|name| name.to_string_lossy().to_lowercase() == "content")
}

/// Anywhere under `root`, any file type.
pub fn require_inside_project(file_path: &Path, root: &Path) -> Result<(), String> {
    match rel_from_root(file_path, root) {
        Some(rel) if rel != "." && rel.split('/').next().is_none_or(|top| top != "..") => Ok(()),
        _ => Err(WRITE_OUTSIDE_PROJECT_FORBIDDEN.into()),
    }
}

/// The folder holding every chat's sandbox: the sandbox service's own root, which on Windows
/// is outside Ducky's app data (S1.18).
pub fn sandboxes_root() -> PathBuf {
    crate::sandbox::paths::root()
}

/// `is_sandbox_path`: inside a chat's sandbox (`conv_id`'s, or any chat's when empty).
pub fn is_sandbox_path(path: &Path, conv_id: &str) -> bool {
    let base = if conv_id.is_empty() { sandboxes_root() } else { sandboxes_root().join(conv_id) };
    rel_from_root(path, &base).is_some_and(|rel| rel != ".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_are_normalized() {
        assert_eq!(normalize_rel("  ./.\\Content\\a.verse "), "Content/a.verse");
        assert_eq!(normalize_rel("/Content/x"), "Content/x");
        assert_eq!(normalize_rel(""), "");
    }

    #[test]
    fn a_path_outside_the_project_is_refused() {
        let root = std::env::temp_dir().join(format!("ducky-paths-{}", std::process::id()));
        assert_eq!(require_inside_project(&root.join("../outside.txt"), &root), Err(WRITE_OUTSIDE_PROJECT_FORBIDDEN.into()));
        assert_eq!(require_inside_project(&root, &root), Err(WRITE_OUTSIDE_PROJECT_FORBIDDEN.into()));
        assert_eq!(require_inside_project(&root.join("Content/a.verse"), &root), Ok(()));
        assert_eq!(rel_from_root(&root.join("Content/./x/../a.verse"), &root).as_deref(), Some("Content/a.verse"));
    }

    #[test]
    fn hashes_are_sixteen_hex_characters() {
        assert_eq!(content_hash("").len(), 16);
        assert_eq!(content_hash("a"), "ca978112ca1bbdca");
    }
}
