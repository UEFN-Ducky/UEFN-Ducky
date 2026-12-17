//! Git lock files a forced kill left behind (`coding_agents/git_lock_cleanup.py`).
//!
//! A `git commit` killed mid-write leaves `.git/index.lock` (or `HEAD.lock`, a branch ref
//! lock) and every later commit there fails. After Stop kills a tree that had a git in it,
//! the locks of the CLI's repo go, but only once no git process runs anywhere: one still
//! running might be using them.
//! ponytail: Python asked each killed git for its folder (psutil); reading another
//! process's folder takes its memory here, so the CLI's own folder is the repo looked at,
//! and any live git anywhere keeps the locks (Python kept them whenever it could not tell).
//!
//! Everything here blocks: callers run it in `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

pub fn is_git(name: &str) -> bool {
    let lower = name.to_lowercase();
    Path::new(&lower).file_stem().is_some_and(|stem| stem == "git")
}

/// The folder holding `.git` at or above `start`.
pub fn repo_top(start: &Path) -> Option<PathBuf> {
    // Resolved as Python's `Path.resolve()`: no `\\?\` prefix.
    std::fs::metadata(start).ok()?;
    let start = crate::skills::discovery::resolved(start);
    start.ancestors().find(|folder| folder.join(".git").exists()).map(Path::to_path_buf)
}

/// The repo's git folder, plus the common one for a worktree (`.git` is a file there).
fn git_dirs(repo: &Path) -> Vec<PathBuf> {
    let dot = repo.join(".git");
    if dot.is_dir() {
        return vec![dot];
    }
    let Ok(text) = std::fs::read_to_string(&dot) else { return Vec::new() };
    let Some(gitdir) = text.trim().strip_prefix("gitdir:") else { return Vec::new() };
    let mut gitdir = PathBuf::from(gitdir.trim());
    if !gitdir.is_absolute() {
        gitdir = std::fs::canonicalize(repo.join(&gitdir)).unwrap_or_else(|_| repo.join(gitdir));
    }
    let mut dirs = vec![gitdir.clone()];
    if let Ok(common) = std::fs::read_to_string(gitdir.join("commondir")) {
        let common = gitdir.join(common.trim());
        dirs.push(std::fs::canonicalize(&common).unwrap_or(common));
    }
    dirs
}

fn locks_under(folder: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => locks_under(&path, out),
            Ok(kind) if kind.is_file() && path.extension().is_some_and(|ext| ext == "lock") => out.push(path),
            _ => {}
        }
    }
}

/// `index.lock`, `HEAD.lock` and every branch ref lock of `repo`.
pub fn lock_files(repo: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for dir in git_dirs(repo) {
        for name in ["index.lock", "HEAD.lock"] {
            if dir.join(name).is_file() {
                found.push(dir.join(name));
            }
        }
        locks_under(&dir.join("refs").join("heads"), &mut found);
    }
    found
}

fn git_running() -> bool {
    crate::proc::table().values().any(|proc| is_git(&proc.name))
}

/// Remove `lock` only if no process still has it open for writing: on Windows it is opened
/// letting nobody else write, which fails while a git that just took it holds it, and is
/// deleted through that handle. Elsewhere the caller's "no git runs" check is all there is.
/// ponytail: no such check off Windows (no mandatory locks); add flock probing if it bites.
fn remove_unused(lock: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_DELETE: u32 = 0x4;
        let Ok(held) = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_DELETE).open(lock) else { return false };
        let removed = std::fs::remove_file(lock).is_ok();
        drop(held);
        removed
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_file(lock).is_ok()
    }
}

/// Remove the locks of `repos` once no git runs (waiting up to `wait` for a just-killed one
/// to go); what was removed, as `{repo, lock, age_s}`.
pub fn clean(repos: &[PathBuf], wait: Duration) -> Vec<Value> {
    let mut removed = Vec::new();
    for repo in repos {
        let locks = lock_files(repo);
        if locks.is_empty() {
            continue;
        }
        let deadline = Instant::now() + wait;
        let mut busy = git_running();
        while busy && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            busy = git_running();
        }
        if busy {
            continue;
        }
        for lock in locks {
            // A git that started since the check above owns its lock now: leave them all.
            if git_running() {
                break;
            }
            let age = std::fs::metadata(&lock).and_then(|meta| meta.modified()).ok().and_then(|at| SystemTime::now().duration_since(at).ok()).map_or(0.0, |age| age.as_secs_f64());
            if remove_unused(&lock) {
                removed.push(json!({"repo": repo.to_string_lossy(), "lock": lock.to_string_lossy(), "age_s": (age * 10.0).round() / 10.0}));
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_of_a_repo_and_a_worktree() {
        let root = std::env::temp_dir().join(format!("ducky-git-locks-{}", crate::api::uuid4()));
        let main = root.join("main");
        std::fs::create_dir_all(main.join(".git/refs/heads/feature")).unwrap();
        std::fs::write(main.join(".git/index.lock"), "").unwrap();
        std::fs::write(main.join(".git/refs/heads/feature/x.lock"), "").unwrap();
        let tree = root.join("tree");
        std::fs::create_dir_all(main.join(".git/worktrees/tree")).unwrap();
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::write(tree.join(".git"), format!("gitdir: {}\n", main.join(".git/worktrees/tree").display())).unwrap();
        std::fs::write(main.join(".git/worktrees/tree/commondir"), "../..\n").unwrap();
        std::fs::write(main.join(".git/worktrees/tree/index.lock"), "").unwrap();

        assert_eq!(repo_top(&tree.join("src")).unwrap(), crate::skills::discovery::resolved(&tree));
        assert_eq!(lock_files(&main).len(), 2);
        assert_eq!(lock_files(&tree).len(), 3, "its own index lock and the common dir's two");
        assert!(is_git("git.exe") && is_git("GIT") && !is_git("gitk.exe"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_lock_someone_still_writes_is_left_alone() {
        let dir = std::env::temp_dir().join(format!("ducky-git-lock-held-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("index.lock");
        let writer = std::fs::File::create(&lock).unwrap();
        if cfg!(windows) {
            assert!(!remove_unused(&lock) && lock.exists(), "a git still writing keeps its lock");
        }
        drop(writer);
        assert!(remove_unused(&lock) && !lock.exists(), "a left-over lock goes");
        let _ = std::fs::remove_dir_all(dir);
    }
}
