//! Keep notes and the folder sweep: why a sandbox must stay, and what Ducky frees by itself.
//!
//! An agent whose sandbox must outlive the sweep's limits leaves a note
//! (`sandbox_disk(keep="why")`): the reason, its chat and until when, a week at most. The sweep
//! never touches a sandbox with a live note or one something works in. Every other one loses its
//! build folders once unused for [`Rules::builds_after_s`] (its code stays) and goes whole once
//! unused for [`Rules::remove_after_s`], unless it has a reason to stay ([`Stay`], `sweep`).
//! Under [`LOW_DISK_BYTES`] free, both are shorter. The shared build folder of the worktrees is
//! emptied once over [`SHARED_BUILD_MAX_BYTES`] while no build writes to it.
//!
//! Everything here touches the disk: call it from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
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
/// The end of a build folder's name while it is being deleted ([`take`]).
const ASIDE: &str = ".ducky-gone";
const UNREAD: &str = "it has a keep note that can't be read";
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

/// Why a sandbox stays although nobody used it and it has no keep note.
#[derive(Clone, Debug, PartialEq)]
pub struct Stay {
    pub why: String,
    /// Its build folders stay too: something may be using them.
    pub builds: bool,
}

// ── keep notes ──────────────────────────────────────────────────────────────

/// The sandbox's live note, `{reason, chat, set_s, until_s}`; `None` for an expired or missing
/// one. One that is there but can't be read (another program holds it, a crash cut it short)
/// counts for as long as a note may: the sweep must not delete what an agent asked to keep.
pub fn note(sandbox: &Path, now_s: f64) -> Option<Value> {
    let file = sandbox.join(NOTE);
    let read = match std::fs::read_to_string(&file) {
        Ok(text) => serde_json::from_str::<Value>(&text).ok().filter(|note| note["until_s"].is_number() && note["reason"].as_str().is_some_and(|why| !why.trim().is_empty())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => None,
    };
    let note = read.unwrap_or_else(|| json!({"reason": UNREAD, "chat": "", "until_s": modified_s(&file) + MAX_KEEP_HOURS * 3600.0}));
    note["until_s"].as_f64().is_some_and(|until| until > now_s).then_some(note)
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
    let part = sandbox.join(format!("{NOTE}.tmp"));
    std::fs::write(&part, note.to_string()).and_then(|()| std::fs::rename(&part, sandbox.join(NOTE))).map_err(|error| error.to_string())?;
    Ok(note)
}

/// Takes the note away: the sweep's limits apply again. Whether there was one.
pub fn release(sandbox: &Path) -> bool {
    std::fs::remove_file(sandbox.join(NOTE)).is_ok()
}

// ── build folders ───────────────────────────────────────────────────────────

/// Marked as a cache, and not a Python environment: uv and virtualenv mark those too, but no
/// build makes one again, somebody has to install into it.
fn is_cache(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("CACHEDIR.TAG")).is_ok_and(|text| text.starts_with(CACHE_SIGNATURE)) && !dir.join("pyvenv.cfg").is_file()
}

/// Folders in `dir` a delete was cut short in ([`take`]).
fn leftovers(dir: &Path) -> Vec<PathBuf> {
    let found = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path());
    found.filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().ends_with(ASIDE))).collect()
}

/// Deletes the build folder `folder` whole or not at all: it is moved into `aside` (same disk)
/// first, which Windows refuses while a program has a file in it open. Half a build folder is
/// worse than none: cargo takes what is left for a finished build.
fn take(folder: &Path, aside: &Path) -> bool {
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    let gone = aside.join(format!("{name}-{}{ASIDE}", crate::api::uuid4()));
    if std::fs::create_dir_all(aside).and_then(|()| std::fs::rename(folder, &gone)).is_err() {
        return false;
    }
    // What can't go now is a leftover for the next round.
    paths::remove_tree(&gone);
    true
}

/// An app launched from `sandbox` starts in `folder`: the person can start it again from its
/// record, so the folder is more than something to build again.
fn holds_an_app(sandbox: &Path, folder: &Path) -> bool {
    let folder = paths::norm(folder);
    paths::events(sandbox).iter().filter(|event| event["kind"] == "launch").any(|event| {
        let cwd = Path::new(event["cwd"].as_str().unwrap_or_default());
        [&event["command"][0], &event["program"], &event["cwd"]].into_iter().filter_map(Value::as_str).any(|program| paths::norm(&cwd.join(program)).starts_with(&folder))
    })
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
/// `rules.builds_after_s`, none with a live note or something at work in it (`busy`). The
/// sandbox itself, and when it was last used, stay. The ones before it can take minutes, so
/// each is looked at again when its turn comes.
pub fn sweep_builds(rows: &[Value], now_s: f64, rules: &Rules, busy: &dyn Fn(&str) -> bool) -> Swept {
    let mut out = Swept::default();
    for row in rows.iter().filter(|row| row["leftover"] != true) {
        let id = row["conv_id"].as_str().unwrap_or_default();
        let sandbox = Path::new(row["path"].as_str().unwrap_or_default());
        let old = || now_s - paths::last_used(sandbox) > rules.builds_after_s && idle_s(row, now_s) > rules.builds_after_s;
        if id.is_empty() || !old() || busy(id) {
            continue;
        }
        if let Some(kept) = note(sandbox, now_s) {
            out.kept.push((id.to_string(), kept["reason"].as_str().unwrap_or_default().to_string()));
            continue;
        }
        let aside = sandbox.join("temp");
        for left in leftovers(&aside) {
            paths::remove_tree(&left);
        }
        for folder in build_folders(sandbox) {
            if holds_an_app(sandbox, &folder) {
                continue;
            }
            let size = paths::dir_size(&folder, SIZE_CAP_FILES);
            // Measuring a big one takes a while too.
            if old() && !busy(id) && take(&folder, &aside) {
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
/// and its folders on every build). A build for another system lies one level deeper
/// (`<triple>/debug/.cargo-lock`): that folder is looked into as well.
fn newest_write(folder: &Path) -> f64 {
    let entries = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()).collect::<Vec<_>>();
    let mut newest = modified_s(folder);
    for child in entries(folder) {
        newest = newest.max(modified_s(&child));
        for grandchild in entries(&child) {
            newest = newest.max(modified_s(&grandchild));
            if grandchild.join(".cargo-lock").is_file() {
                newest = entries(&grandchild).iter().map(|path| modified_s(path)).fold(newest, f64::max);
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
/// [`SHARED_BUILD_MAX_BYTES`], when nothing works in any sandbox (`busy`: a test run can go on
/// for an hour and write nothing there) and nothing wrote to it for [`SHARED_QUIET_S`]. The
/// folder itself stays. The bytes it held (at least), or `None`.
pub fn sweep_shared(folder: &Path, now_s: f64, busy: &dyn Fn() -> bool) -> Option<u64> {
    sweep_shared_over(folder, now_s, busy, SHARED_BUILD_MAX_BYTES)
}

fn sweep_shared_over(folder: &Path, now_s: f64, busy: &dyn Fn() -> bool, limit: u64) -> Option<u64> {
    for left in leftovers(folder) {
        paths::remove_tree(&left);
    }
    if busy() || !folder.is_dir() || now_s - newest_write(folder) < SHARED_QUIET_S {
        return None;
    }
    let size = size_past(folder, limit);
    if size <= limit {
        return None;
    }
    let mut took = false;
    for child in std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()) {
        if busy() {
            break;
        }
        took |= if child.is_dir() { take(&child, folder) } else { paths::remove_tree(&child).is_empty() };
    }
    took.then_some(size)
}

// ── the report ──────────────────────────────────────────────────────────────

pub fn gb(bytes: u64) -> f64 {
    (bytes as f64 / GB as f64 * 100.0).round() / 100.0
}

/// What the next sweep does to one sandbox, in words an agent can pass on.
fn next_sweep(row: &Value, now_s: f64, rules: &Rules, stay: Option<&Stay>, kept: bool, builds: u64) -> String {
    let idle = idle_s(row, now_s);
    let builds = builds > 0 && idle > rules.builds_after_s;
    match stay {
        _ if kept => "kept: its note says why".into(),
        Some(stay) if stay.builds => format!("kept: {}", stay.why),
        Some(stay) if idle > rules.remove_after_s && builds => format!("its build folders are removed, the rest is kept: {}", stay.why),
        Some(stay) if idle > rules.remove_after_s => format!("kept: {}", stay.why),
        None if idle > rules.remove_after_s => "removed whole".into(),
        _ if builds => "its build folders are removed".into(),
        _ => "nothing yet".into(),
    }
}

/// The sandboxes in `rows` the next sweep would remove whole: no note, no reason in `stays`.
pub fn doomed(rows: &[Value], now_s: f64, rules: &Rules, stays: &HashMap<String, Stay>) -> Vec<String> {
    let ids = rows.iter().filter(|row| row["leftover"] != true && idle_s(row, now_s) > rules.remove_after_s);
    ids.filter(|row| note(Path::new(row["path"].as_str().unwrap_or_default()), now_s).is_none())
        .filter_map(|row| row["conv_id"].as_str())
        .filter(|id| !stays.contains_key(*id))
        .map(str::to_string)
        .collect()
}

/// Every sandbox in `rows` with its size, build folders, last use, programs, note and what the
/// next sweep does to it (`stays`: why it leaves one alone); the shared build folder; the disk
/// and the rules. Biggest first.
pub fn report(rows: &[Value], now_s: f64, rules: &Rules, busy: &dyn Fn(&str) -> bool, stays: &HashMap<String, Stay>, shared: &Path, free: u64) -> Value {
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
                "next_sweep": next_sweep(row, now_s, rules, stays.get(id), kept.is_some(), builds),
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
            "never": "a sandbox with a live keep note, one something runs in, one whose chat has containers, code saved nowhere else",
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

    /// A note cut short by a crash read as no note, and the sandbox it kept was deleted.
    #[test]
    fn a_note_that_can_not_be_read_still_keeps() {
        let dir = base("unread");
        let now = paths::now();
        sandbox(&dir, now);
        for broken in ["", "{\"reason\": \"rel", "{\"reason\": \"\", \"until_s\": 1}", "{\"reason\": \"a guard\"}"] {
            std::fs::write(dir.join(NOTE), broken).unwrap();
            assert_eq!(note(&dir, now).expect(broken)["reason"], UNREAD);
            assert!(note(&dir, now + (MAX_KEEP_HOURS + 1.0) * 3600.0).is_none(), "no longer than a note may");
        }
        write(&dir, "c1", "a guard", 1.0, now).unwrap();
        assert_eq!(note(&dir, now).unwrap()["reason"], "a guard");
        assert!(!dir.join(format!("{NOTE}.tmp")).exists());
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
        // uv and virtualenv mark an environment as a cache: what is installed there stays.
        std::fs::create_dir_all(dir.join("s/work/repo/.venv")).unwrap();
        std::fs::write(dir.join("s/work/repo/.venv/CACHEDIR.TAG"), CACHE_SIGNATURE).unwrap();
        std::fs::write(dir.join("s/work/repo/.venv/pyvenv.cfg"), "home = python").unwrap();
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

    /// The list is made once and a big folder takes minutes to go: a sandbox whose chat came back
    /// meanwhile keeps its build folder.
    #[test]
    fn a_sandbox_used_again_during_the_sweep_keeps_its_builds() {
        let dir = base("back");
        let now = paths::now();
        let rules = rules(u64::MAX);
        let old = now - rules.builds_after_s - 60.0;
        let rows = [sandbox(&dir.join("used"), old), sandbox(&dir.join("started"), old)];
        paths::touch(&dir.join("used"));
        // Free when its turn comes, at work once its folder is measured.
        let asked = std::cell::Cell::new(0);
        let swept = sweep_builds(&rows, now, &rules, &|id| {
            asked.set(asked.get() + usize::from(id == "started"));
            asked.get() > 1
        });
        assert_eq!(swept, Swept::default());
        for stays in ["used", "started"] {
            assert!(dir.join(stays).join("work/repo/target/debug/app.exe").is_file(), "{stays}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_folder_of_a_launched_app_stays_and_a_cut_short_delete_is_finished() {
        let dir = base("app");
        let now = paths::now();
        let rules = rules(u64::MAX);
        let app = dir.join("app");
        let row = sandbox(&app, now - rules.builds_after_s - 60.0);
        let exe = app.join("work/repo/target/debug/app.exe");
        paths::record(&app, "launch", json!({"name": "app", "command": [exe.to_string_lossy()], "program": "target/debug/app.exe", "cwd": app.join("work/repo").to_string_lossy()}));
        let left = app.join(format!("temp/target-1{ASIDE}"));
        std::fs::create_dir_all(left.join("debug")).unwrap();
        let swept = sweep_builds(&[row], now, &rules, &|_| false);
        assert_eq!(swept.folders, [app.join("temp").join("cargo-target").to_string_lossy().into_owned()], "only the one no app starts from");
        assert!(exe.is_file() && !left.exists());
        assert!(leftovers(&app.join("temp")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows refuses to move a folder with an open file in it, so a program's build folder is
    /// never deleted by half.
    #[cfg(windows)]
    #[test]
    fn a_build_folder_in_use_stays_whole() {
        let dir = base("held");
        let folder = dir.join("target");
        std::fs::create_dir_all(folder.join("debug")).unwrap();
        std::fs::write(folder.join("debug/a.rlib"), "a").unwrap();
        std::fs::write(folder.join("debug/app.exe"), "b").unwrap();
        // As Windows holds a running program's file: others may read it, none may delete it.
        use std::os::windows::fs::OpenOptionsExt;
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(folder.join("debug/app.exe")).unwrap();
        assert!(!take(&folder, &dir.join("temp")));
        assert!(folder.join("debug/a.rlib").is_file());
        drop(held);
        assert!(take(&folder, &dir.join("temp")) && !folder.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shared_folder_is_emptied_only_when_quiet_and_nothing_runs() {
        let dir = base("shared");
        std::fs::create_dir_all(dir.join("debug")).unwrap();
        std::fs::write(dir.join("debug/.cargo-lock"), "").unwrap();
        let now = paths::now();
        let later = now + SHARED_QUIET_S + 60.0;
        assert_eq!(sweep_shared(&dir, later, &|| false), None, "small: stays");
        assert!(dir.join("debug/.cargo-lock").is_file());
        assert_eq!(size_past(&dir, 0), 0);
        std::fs::write(dir.join("debug/x"), [1u8; 10]).unwrap();
        assert_eq!(size_past(&dir, 5), 10, "counting stops past the limit");
        assert_eq!(sweep_shared_over(&dir, later, &|| true, 5), None, "something works in a sandbox");
        assert_eq!(sweep_shared_over(&dir, now, &|| false, 5), None, "written just now");
        assert!(dir.join("debug/x").is_file());
        assert_eq!(sweep_shared_over(&dir, later, &|| false, 5), Some(10));
        assert!(dir.is_dir() && std::fs::read_dir(&dir).unwrap().next().is_none(), "emptied, the folder stays");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `cargo build --target <triple>` writes one level deeper, where nothing was looked at.
    #[test]
    fn a_build_for_another_system_counts_as_a_write() {
        let dir = base("triple");
        let deps = dir.join("x86_64-pc-windows-gnu/debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::write(dir.join("x86_64-pc-windows-gnu/debug/.cargo-lock"), "").unwrap();
        let before = newest_write(&dir);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(deps.join("a.rlib"), "a").unwrap();
        assert!(newest_write(&dir) > before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_report_says_what_the_next_sweep_does_and_why_one_stays() {
        let dir = base("report");
        let now = paths::now();
        let rules = rules(u64::MAX);
        let old = now - rules.remove_after_s - 60.0;
        let rows = [
            sandbox(&dir.join("gone"), old),
            sandbox(&dir.join("builds"), now - rules.builds_after_s - 60.0),
            sandbox(&dir.join("kept"), old),
            sandbox(&dir.join("new"), now),
            sandbox(&dir.join("stack"), old),
            sandbox(&dir.join("code"), old),
        ];
        write(&dir.join("kept"), "kept", "the person's release runs from here", 5.0, now).unwrap();
        let stays = HashMap::from([("stack".to_string(), Stay { why: "its chat has containers".into(), builds: true }), ("code".to_string(), Stay { why: "repo has changes that are not committed".into(), builds: false })]);
        assert_eq!(doomed(&rows, now, &rules, &stays), ["gone"]);
        let out = report(&rows, now, &rules, &|_| false, &stays, &dir.join("none"), u64::MAX);
        let said = |id: &str| out["sandboxes"].as_array().unwrap().iter().find(|row| row["conv_id"] == id).unwrap().clone();
        assert_eq!(said("gone")["next_sweep"], "removed whole");
        assert_eq!(said("builds")["next_sweep"], "its build folders are removed");
        assert_eq!(said("new")["next_sweep"], "nothing yet");
        assert_eq!(said("stack")["next_sweep"], "kept: its chat has containers");
        assert_eq!(said("code")["next_sweep"], "its build folders are removed, the rest is kept: repo has changes that are not committed");
        let kept = said("kept");
        assert_eq!((&kept["next_sweep"], &kept["keep"]["reason"]), (&json!("kept: its note says why"), &json!("the person's release runs from here")));
        assert!(out["free_gb"].is_null() && out["rules"]["low_disk"] == false);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
