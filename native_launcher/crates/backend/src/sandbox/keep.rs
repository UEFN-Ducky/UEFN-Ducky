//! Keep notes and the folder sweep: why a sandbox must stay, and what Ducky frees by itself.
//!
//! An agent whose sandbox must outlive the sweep's limits leaves a note
//! (`sandbox_disk(keep="why")`): the reason, its chat and until when, a week at most. The sweep
//! never touches a sandbox with a live note or a running program. Every other one loses its
//! build folders once unused for [`Rules::builds_after_s`] (its code stays) and goes whole once
//! unused for [`Rules::remove_after_s`]. Under [`LOW_DISK_BYTES`] free, both are shorter. The
//! shared build folder of the worktrees is emptied once over [`SHARED_BUILD_MAX_BYTES`] while
//! no build writes to it.
//!
//! Everything here touches the disk: call it from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};

use super::paths;

pub const NOTE: &str = ".ducky-keep.json";
pub const DEFAULT_KEEP_HOURS: f64 = 24.0;
pub const MAX_KEEP_HOURS: f64 = 7.0 * 24.0;
const GB: u64 = 1 << 30;
/// Less free than this on the sandboxes' disk and the sweep's limits shorten.
pub const LOW_DISK_BYTES: u64 = 50 * GB;
pub const SHARED_BUILD_MAX_BYTES: u64 = 40 * GB;
/// A build that wrote to the shared build folder this recently may still run.
const SHARED_QUIET_S: f64 = 1800.0;
/// The cache folder mark (bford.info/cachedir): cargo writes it in every target folder, and
/// anything carrying it can be made again.
const CACHE_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
/// How deep under `work` a build folder is looked for (`work/<repo>/<crate>/target`).
const MAX_DEPTH: usize = 4;
const SIZE_CAP_FILES: usize = 2_000_000;
const MAX_REASON: usize = 400;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rules {
    /// Unused this long: the sandbox's build folders go.
    pub builds_after_s: f64,
    /// Unused this long: the whole sandbox goes.
    pub remove_after_s: f64,
    pub low_disk: bool,
}

/// The limits for `free_bytes` free on the sandboxes' disk.
pub fn rules(free_bytes: u64) -> Rules {
    if free_bytes < LOW_DISK_BYTES {
        Rules { builds_after_s: 3600.0, remove_after_s: 12.0 * 3600.0, low_disk: true }
    } else {
        Rules { builds_after_s: 6.0 * 3600.0, remove_after_s: paths::PRUNE_AFTER_S, low_disk: false }
    }
}

/// Free bytes on the sandboxes' disk; unknown is `u64::MAX` (the normal limits).
pub fn free_now() -> u64 {
    super::image_archive::disk_free(&paths::root())
}

pub fn rules_now() -> Rules {
    rules(free_now())
}

// ── keep notes ──────────────────────────────────────────────────────────────

/// The sandbox's live note, `{reason, chat, set_s, until_s}`; an expired, empty, unreadable or
/// missing one is `None`.
pub fn note(sandbox: &Path, now_s: f64) -> Option<Value> {
    let note: Value = serde_json::from_str(&std::fs::read_to_string(sandbox.join(NOTE)).ok()?).ok()?;
    let live = note["until_s"].as_f64().is_some_and(|until| until > now_s) && note["reason"].as_str().is_some_and(|why| !why.trim().is_empty());
    live.then_some(note)
}

/// Leaves (or replaces) the note: kept for `hours` (a day when not given, a week at most).
pub fn write(sandbox: &Path, chat: &str, reason: &str, hours: f64, now_s: f64) -> Result<Value, String> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("Say why this sandbox must stay: keep=\"<the reason>\".".into());
    }
    if !paths::is_chat_sandbox(sandbox) {
        return Err("This chat has no sandbox yet, so there is nothing to keep.".into());
    }
    let hours = if hours.is_finite() && hours > 0.0 { hours.min(MAX_KEEP_HOURS) } else { DEFAULT_KEEP_HOURS };
    let reason: String = reason.chars().take(MAX_REASON).collect();
    let note = json!({"reason": reason, "chat": chat, "set_s": now_s.floor(), "until_s": (now_s + hours * 3600.0).floor()});
    std::fs::write(sandbox.join(NOTE), note.to_string()).map_err(|error| error.to_string())?;
    Ok(note)
}

/// Takes the note away: the sweep's limits apply again. Whether there was one.
pub fn release(sandbox: &Path) -> bool {
    std::fs::remove_file(sandbox.join(NOTE)).is_ok()
}

// ── build folders ───────────────────────────────────────────────────────────

fn is_cache(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("CACHEDIR.TAG")).is_ok_and(|text| text.starts_with(CACHE_SIGNATURE))
}

/// The folders in `sandbox` a build makes again: its own `temp/cargo-target`, and every folder
/// under `work` marked as a cache (cargo's `target`). Links are never followed; `.git` and
/// `node_modules` are not looked into.
pub fn build_folders(sandbox: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let own = sandbox.join("temp").join("cargo-target");
    if own.is_dir() {
        out.push(own);
    }
    let mut folders = vec![(sandbox.join("work"), 0usize)];
    while let Some((folder, depth)) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name();
            if is_cache(&path) {
                out.push(path);
            } else if depth < MAX_DEPTH && name != ".git" && name != "node_modules" {
                folders.push((path, depth + 1));
            }
        }
    }
    out
}

/// Bytes in the build folders of `sandbox`.
pub fn build_bytes(sandbox: &Path) -> u64 {
    build_folders(sandbox).iter().map(|dir| paths::dir_size(dir, SIZE_CAP_FILES)).sum()
}

/// What one sweep freed.
#[derive(Debug, Default, PartialEq)]
pub struct Swept {
    /// The build folders deleted.
    pub folders: Vec<String>,
    pub bytes: u64,
    /// The sandboxes a note kept, and why.
    pub kept: Vec<(String, String)>,
}

fn idle_s(row: &Value, now_s: f64) -> f64 {
    now_s - row["last_used"].as_f64().unwrap_or_default()
}

/// Deletes the build folders of every sandbox in `rows` (`paths::list_sandboxes`) unused past
/// `rules.builds_after_s`, none with a live note or a program (`busy`). The sandbox itself, and
/// when it was last used, stay.
pub fn sweep_builds(rows: &[Value], now_s: f64, rules: &Rules, busy: &dyn Fn(&str) -> bool) -> Swept {
    let mut out = Swept::default();
    for row in rows.iter().filter(|row| row["leftover"] != true) {
        let id = row["conv_id"].as_str().unwrap_or_default();
        let sandbox = Path::new(row["path"].as_str().unwrap_or_default());
        if id.is_empty() || idle_s(row, now_s) <= rules.builds_after_s || busy(id) {
            continue;
        }
        if let Some(kept) = note(sandbox, now_s) {
            out.kept.push((id.to_string(), kept["reason"].as_str().unwrap_or_default().to_string()));
            continue;
        }
        for folder in build_folders(sandbox) {
            let size = paths::dir_size(&folder, SIZE_CAP_FILES);
            if paths::remove_tree(&folder).is_empty() {
                out.bytes += size;
                out.folders.push(folder.to_string_lossy().into_owned());
            }
        }
    }
    out
}

fn modified_s(path: &Path) -> f64 {
    std::fs::symlink_metadata(path).and_then(|meta| meta.modified()).ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |at| at.as_secs_f64())
}

/// The newest write in `folder` and the two levels under it (cargo touches `debug/.cargo-lock`
/// and its folders on every build).
fn newest_write(folder: &Path) -> f64 {
    let mut newest = modified_s(folder);
    for child in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        newest = newest.max(modified_s(&child.path()));
        if child.file_type().is_ok_and(|kind| kind.is_dir()) {
            for grandchild in std::fs::read_dir(child.path()).into_iter().flatten().flatten() {
                newest = newest.max(modified_s(&grandchild.path()));
            }
        }
    }
    newest
}

/// Bytes under `folder`, counted only until they pass `limit`.
fn size_past(folder: &Path, limit: u64) -> u64 {
    let (mut total, mut folders) = (0u64, vec![folder.to_path_buf()]);
    while let Some(dir) = folders.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            if meta.is_dir() {
                folders.push(entry.path());
            } else {
                total += meta.len();
                if total > limit {
                    return total;
                }
            }
        }
    }
    total
}

/// Empties the shared build folder (`paths::cargo_target_root`) once it holds more than
/// [`SHARED_BUILD_MAX_BYTES`], when no sandbox program runs (`busy_any`) and nothing wrote to it
/// for [`SHARED_QUIET_S`]. The folder itself stays. The bytes it held (at least), or `None`.
pub fn sweep_shared(folder: &Path, now_s: f64, busy_any: bool) -> Option<u64> {
    if busy_any || !folder.is_dir() || now_s - newest_write(folder) < SHARED_QUIET_S {
        return None;
    }
    let size = size_past(folder, SHARED_BUILD_MAX_BYTES);
    if size <= SHARED_BUILD_MAX_BYTES {
        return None;
    }
    for child in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        paths::remove_tree(&child.path());
    }
    Some(size)
}

// ── the report ──────────────────────────────────────────────────────────────

pub fn gb(bytes: u64) -> f64 {
    (bytes as f64 / GB as f64 * 100.0).round() / 100.0
}

/// What the next sweep does to one sandbox, in words an agent can pass on.
fn next_sweep(row: &Value, now_s: f64, rules: &Rules, busy: bool, kept: bool, builds: u64) -> &'static str {
    let idle = idle_s(row, now_s);
    if kept {
        "kept: its note says why"
    } else if busy {
        "kept: a program of it runs"
    } else if idle > rules.remove_after_s {
        "removed whole"
    } else if builds > 0 && idle > rules.builds_after_s {
        "its build folders are removed"
    } else {
        "nothing yet"
    }
}

/// Every sandbox in `rows` with its size, build folders, last use, programs, note and what the
/// next sweep does to it; the shared build folder; the disk and the rules. Biggest first.
pub fn report(rows: &[Value], now_s: f64, rules: &Rules, busy: &dyn Fn(&str) -> bool, shared: &Path, free: u64) -> Value {
    let mut out: Vec<(u64, Value)> = rows
        .iter()
        .filter_map(|row| {
            let id = row["conv_id"].as_str()?;
            let sandbox = Path::new(row["path"].as_str()?);
            let (size, builds) = (paths::dir_size(sandbox, SIZE_CAP_FILES), build_bytes(sandbox));
            let kept = note(sandbox, now_s);
            let mut line = json!({
                "conv_id": id, "path": sandbox.to_string_lossy(), "size_gb": gb(size), "build_folders_gb": gb(builds),
                "unused_hours": (idle_s(row, now_s) / 360.0).round() / 10.0, "programs": busy(id),
                "next_sweep": next_sweep(row, now_s, rules, busy(id), kept.is_some(), builds),
            });
            if let Some(kept) = kept {
                line["keep"] = json!({"reason": kept["reason"], "chat": kept["chat"], "until_hours": ((kept["until_s"].as_f64().unwrap_or(now_s) - now_s) / 360.0).round() / 10.0});
            }
            if row["leftover"] == true {
                line["next_sweep"] = json!("removed: an old copy of a moved sandbox");
            }
            Some((size, line))
        })
        .collect();
    out.sort_by(|a, b| b.0.cmp(&a.0));
    let total: u64 = out.iter().map(|(size, _)| size).sum();
    json!({
        "ok": true,
        "sandboxes": out.into_iter().map(|(_, line)| line).collect::<Vec<_>>(),
        "sandboxes_gb": gb(total),
        "shared_build_folder": {"path": shared.to_string_lossy(), "gb": gb(paths::dir_size(shared, SIZE_CAP_FILES)), "emptied_over_gb": gb(SHARED_BUILD_MAX_BYTES)},
        "free_gb": if free == u64::MAX { Value::Null } else { json!(gb(free)) },
        "rules": {
            "build_folders_after_hours": rules.builds_after_s / 3600.0,
            "sandbox_after_hours": rules.remove_after_s / 3600.0,
            "low_disk": rules.low_disk,
            "never": "a sandbox with a live keep note or a running program",
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-keep-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A sandbox last used `at`, with a cargo target under work and its own build folder.
    fn sandbox(dir: &Path, at: f64) -> Value {
        for sub in ["work/repo/src", "work/repo/target/debug", "home", "logs", "temp/cargo-target/debug"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("work/repo/src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("work/repo/target/CACHEDIR.TAG"), format!("{CACHE_SIGNATURE}\n# cargo")).unwrap();
        std::fs::write(dir.join("work/repo/target/debug/app.exe"), vec![0u8; 4096]).unwrap();
        std::fs::write(dir.join("temp/cargo-target/debug/lib.rlib"), vec![0u8; 1024]).unwrap();
        std::fs::write(dir.join(".last_used"), format!("{}", at as i64)).unwrap();
        json!({"conv_id": dir.file_name().unwrap().to_string_lossy(), "path": dir.to_string_lossy(), "last_used": at})
    }

    #[test]
    fn low_disk_shortens_the_limits() {
        let (normal, low) = (rules(LOW_DISK_BYTES), rules(LOW_DISK_BYTES - 1));
        assert_eq!((normal.builds_after_s, normal.remove_after_s, normal.low_disk), (6.0 * 3600.0, paths::PRUNE_AFTER_S, false));
        assert_eq!((low.builds_after_s, low.remove_after_s, low.low_disk), (3600.0, 12.0 * 3600.0, true));
        assert!(!rules(u64::MAX).low_disk, "unknown free space keeps the normal limits");
    }

    #[test]
    fn a_note_lives_until_it_expires_and_a_week_at_most() {
        let dir = base("note");
        let now = paths::now();
        assert!(write(&dir, "c1", "release guard", 2.0, now).unwrap_err().contains("no sandbox"));
        sandbox(&dir, now);
        assert!(write(&dir, "c1", "  ", 2.0, now).unwrap_err().contains("why"));
        let kept = write(&dir, "c1", "release guard runs until the deploy ends", 2.0, now).unwrap();
        assert_eq!(note(&dir, now).unwrap()["reason"], kept["reason"]);
        assert!(note(&dir, now + 2.0 * 3600.0 + 1.0).is_none(), "expired");
        write(&dir, "c1", "long", 10_000.0, now).unwrap();
        assert!(note(&dir, now + MAX_KEEP_HOURS * 3600.0 - 5.0).is_some() && note(&dir, now + MAX_KEEP_HOURS * 3600.0 + 1.0).is_none());
        write(&dir, "c1", "no hours", 0.0, now).unwrap();
        assert!(note(&dir, now + DEFAULT_KEEP_HOURS * 3600.0 + 1.0).is_none());
        assert!(release(&dir) && note(&dir, now).is_none() && !release(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_cache_marked_folders_are_build_folders() {
        let dir = base("folders");
        sandbox(&dir.join("s"), paths::now());
        // A `target` folder without the mark is somebody's code.
        std::fs::create_dir_all(dir.join("s/work/other/target")).unwrap();
        std::fs::create_dir_all(dir.join("s/work/repo/.git/target")).unwrap();
        std::fs::write(dir.join("s/work/repo/.git/target/CACHEDIR.TAG"), CACHE_SIGNATURE).unwrap();
        let mut found = build_folders(&dir.join("s"));
        found.sort();
        assert_eq!(found, [dir.join("s/temp/cargo-target"), dir.join("s/work/repo/target")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sweep_takes_build_folders_of_idle_sandboxes_and_spares_kept_and_busy_ones() {
        let dir = base("sweep");
        let now = paths::now();
        let rules = rules(u64::MAX);
        let old = now - rules.builds_after_s - 60.0;
        let rows = [sandbox(&dir.join("idle"), old), sandbox(&dir.join("fresh"), now - 60.0), sandbox(&dir.join("kept"), old), sandbox(&dir.join("busy"), old)];
        write(&dir.join("kept"), "kept", "a deploy watches this folder", 3.0, now).unwrap();
        let swept = sweep_builds(&rows, now, &rules, &|id| id == "busy");
        assert_eq!(swept.folders.len(), 2, "{swept:?}");
        assert!(swept.bytes >= 4096 + 1024);
        assert_eq!(swept.kept, [("kept".to_string(), "a deploy watches this folder".to_string())]);
        assert!(!dir.join("idle/work/repo/target").exists() && !dir.join("idle/temp/cargo-target").exists());
        assert!(dir.join("idle/work/repo/src/main.rs").is_file(), "the code stays");
        assert_eq!(paths::last_used(&dir.join("idle")) as i64, old as i64, "and it keeps aging");
        for stays in ["fresh", "kept", "busy"] {
            assert!(dir.join(stays).join("work/repo/target").is_dir(), "{stays}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shared_folder_is_emptied_only_when_quiet_and_nothing_runs() {
        let dir = base("shared");
        std::fs::create_dir_all(dir.join("debug")).unwrap();
        std::fs::write(dir.join("debug/.cargo-lock"), "").unwrap();
        let now = paths::now();
        assert_eq!(sweep_shared(&dir, now + SHARED_QUIET_S + 60.0, true), None, "a program runs");
        assert_eq!(sweep_shared(&dir, now, false), None, "written just now");
        assert_eq!(sweep_shared(&dir, now + SHARED_QUIET_S + 60.0, false), None, "small: stays");
        assert!(dir.join("debug/.cargo-lock").is_file());
        assert_eq!(size_past(&dir, 0), 0);
        std::fs::write(dir.join("debug/x"), [1u8; 10]).unwrap();
        assert_eq!(size_past(&dir, 5), 10, "counting stops past the limit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_report_says_what_the_next_sweep_does_and_why_one_stays() {
        let dir = base("report");
        let now = paths::now();
        let rules = rules(u64::MAX);
        let rows = [
            sandbox(&dir.join("gone"), now - rules.remove_after_s - 60.0),
            sandbox(&dir.join("builds"), now - rules.builds_after_s - 60.0),
            sandbox(&dir.join("kept"), now - rules.remove_after_s - 60.0),
            sandbox(&dir.join("new"), now),
        ];
        write(&dir.join("kept"), "kept", "the person's release runs from here", 5.0, now).unwrap();
        let out = report(&rows, now, &rules, &|_| false, &dir.join("none"), u64::MAX);
        let said = |id: &str| out["sandboxes"].as_array().unwrap().iter().find(|row| row["conv_id"] == id).unwrap().clone();
        assert_eq!(said("gone")["next_sweep"], "removed whole");
        assert_eq!(said("builds")["next_sweep"], "its build folders are removed");
        assert_eq!(said("new")["next_sweep"], "nothing yet");
        let kept = said("kept");
        assert_eq!((&kept["next_sweep"], &kept["keep"]["reason"]), (&json!("kept: its note says why"), &json!("the person's release runs from here")));
        assert!(out["free_gb"].is_null() && out["rules"]["low_disk"] == false);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
