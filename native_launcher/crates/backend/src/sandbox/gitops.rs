//! Clean worktrees of the person's own repos in a sandbox (`backend/sandbox/gitops.py`).
//!
//! A worktree checks out one commit of one of the person's projects into the sandbox, so a
//! build or test sees exactly that commit. The sandbox remembers its worktrees and removes
//! them (`git worktree remove`) when cleared.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};

use super::paths;
use crate::api::Api;

static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]{1,80}$").expect("name"));
static NOT_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]+").expect("not name"));
const EOL_KEYS: [&str; 2] = ["core.autocrlf", "core.eol"];

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|error| error.to_string())
}

/// `git <args>` in `cwd` with the person's own git and config; its trimmed output, or what
/// it said when it failed.
pub async fn git(args: &[&str], cwd: &Path, timeout_s: u64) -> Result<String, String> {
    let Some(exe) = crate::terminals::shells::which("git") else {
        return Err("Git isn't installed. Call sandbox_setup(runtime='git') first.".into());
    };
    let mut command = tokio::process::Command::new(exe);
    command.args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let first = args.first().copied().unwrap_or("git");
    let out = match tokio::time::timeout(Duration::from_secs(timeout_s), command.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(error)) => return Err(error.to_string()),
        Err(_) => return Err(format!("git {first} took longer than {timeout_s} s")),
    };
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
    if !out.status.success() {
        let said = if !stderr.trim().is_empty() { stderr } else if !stdout.trim().is_empty() { stdout } else { format!("git {first} failed") };
        let said = said.trim();
        let mut said = said.chars().skip(said.chars().count().saturating_sub(1500)).collect::<String>();
        if said.contains("' too big") || said.contains("Filename too long") {
            said += &format!(
                "\nThe folder path is too long for git on Windows ({} characters before the repo's own folders). Give the clone a short name.",
                cwd.to_string_lossy().chars().count()
            );
        }
        return Err(said);
    }
    Ok(stdout.trim().to_string())
}

pub fn folder_name(raw: &str, fallback: &str) -> String {
    let name = NOT_NAME.replace_all(raw, "-").trim_matches(['-', '.']).to_string();
    if name.is_empty() || !NAME.is_match(&name) { fallback.to_string() } else { name }
}

/// One of the person's own project folders (open or known to Ducky), and a git repo.
async fn known_repo(api: &Arc<Api>, repo_path: &str) -> Result<PathBuf, String> {
    let roots = crate::api::project_files::lane_roots(api).await.unwrap_or_default();
    let asked = PathBuf::from(repo_path);
    let full = blocking(move || paths::norm(&asked)).await?;
    let probe = full.clone();
    let inside = blocking(move || roots.iter().any(|root| paths::is_inside(&probe, Path::new(root)))).await?;
    if !inside {
        return Err("A worktree comes from one of your projects (open, recent or configured in Ducky).".into());
    }
    match git(&["-C", &full.to_string_lossy(), "rev-parse", "--show-toplevel"], &full, 60).await {
        Ok(top) => Ok(PathBuf::from(top)),
        Err(_) => Err(format!("{} isn't a git repository (or git isn't installed).", full.to_string_lossy())),
    }
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn records(sandbox: &Path) -> Vec<Value> {
    let rows = std::fs::read_to_string(sandbox.join("worktrees.json")).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
    rows.and_then(|rows| rows.as_array().cloned()).unwrap_or_default().into_iter().filter(Value::is_object).collect()
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn save_records(sandbox: &Path, rows: &[Value]) {
    let _ = std::fs::write(sandbox.join("worktrees.json"), serde_json::to_string_pretty(rows).unwrap_or_default());
}

/// Pin the person's line-ending settings in the repo's own config, which its worktrees
/// share: sandbox terminals run git with their own profile, where a global setting is lost.
async fn keep_line_endings(repo: &Path) {
    for key in EOL_KEYS {
        let Ok(value) = git(&["config", "--get", key], repo, 30).await else { continue };
        if git(&["config", "--local", "--get", key], repo, 30).await.is_ok() {
            continue;
        }
        let _ = git(&["config", "--local", key, &value], repo, 30).await;
    }
}

/// A detached worktree of `commit`, plus ignored files listed in `copy` (relative to the
/// repo, or to `copy_from` when the inputs live in another checkout of it).
pub async fn worktree(api: &Arc<Api>, conv_id: &str, repo_path: &str, commit: &str, name: &str, copy: &[String], copy_from: &str) -> Result<Value, String> {
    let repo = known_repo(api, repo_path).await?;
    let cid = conv_id.to_string();
    let sandbox = blocking(move || paths::sandbox_dir(&cid, true)).await??;
    let repo_name = repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let short: String = commit.chars().take(12).collect();
    let target = sandbox.join("work").join(folder_name(if name.is_empty() { &format!("{repo_name}-{short}") } else { name }, "worktree"));
    let there = target.clone();
    if blocking(move || there.exists()).await? {
        return Err(format!("{} already exists in the sandbox; pass another name.", target.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
    }
    let sha = git(&["rev-parse", "--verify", &format!("{commit}^{{commit}}")], &repo, 600).await?;
    git(&["worktree", "add", "--detach", &target.to_string_lossy(), &sha], &repo, 600).await?;
    keep_line_endings(&repo).await;
    let source = if copy_from.is_empty() { repo.clone() } else { known_repo(api, copy_from).await? };
    let (box_dir, repo_text, target_text) = (sandbox.clone(), repo.to_string_lossy().into_owned(), target.to_string_lossy().into_owned());
    let (copy, sha_kept) = (copy.to_vec(), sha.clone());
    let (copied, missing) = blocking(move || {
        let mut rows = records(&box_dir);
        rows.push(json!({"repo": repo_text, "path": target_text}));
        save_records(&box_dir, &rows);
        let (copied, missing) = copy_inputs(&source, &target, &copy);
        paths::record(&box_dir, "worktree", json!({"repo": repo_text, "commit": sha_kept, "path": target_text, "copied": copied}));
        (copied, missing)
    })
    .await?;
    let path = sandbox.join("work").join(folder_name(if name.is_empty() { &format!("{repo_name}-{short}") } else { name }, "worktree"));
    Ok(json!({"ok": true, "path": path.to_string_lossy(), "commit": sha, "copied": copied, "missing": missing}))
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn copy_inputs(source: &Path, target: &Path, copy: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut copied, mut missing) = (Vec::new(), Vec::new());
    for rel in copy {
        let rel_path = PathBuf::from(rel.replace('\\', "/"));
        if rel_path.is_absolute() || rel_path.components().any(|part| matches!(part, std::path::Component::ParentDir | std::path::Component::Prefix(_))) {
            missing.push(format!("{rel} (must be relative, inside the repo)"));
            continue;
        }
        let (src, dst) = (source.join(&rel_path), target.join(&rel_path));
        if !src.exists() {
            missing.push(rel.clone());
            continue;
        }
        let done = if src.is_dir() { copy_tree(&src, &dst) } else { dst.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::copy(&src, &dst).map(drop)) };
        match done {
            Ok(()) => copied.push(rel.clone()),
            Err(error) => missing.push(format!("{rel} ({error})")),
        }
    }
    (copied, missing)
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

/// Every worktree this sandbox made, removed from its repo; the paths that went.
pub async fn remove_worktrees(conv_id: &str) -> Vec<String> {
    let Ok(sandbox) = paths::sandbox_dir(conv_id, false) else { return Vec::new() };
    let kept = sandbox.clone();
    let rows = blocking(move || records(&kept)).await.unwrap_or_default();
    let mut removed = Vec::new();
    for row in &rows {
        let (repo, path) = (row["repo"].as_str().unwrap_or_default(), row["path"].as_str().unwrap_or_default());
        if repo.is_empty() || path.is_empty() {
            continue;
        }
        if git(&["worktree", "remove", "--force", path], Path::new(repo), 120).await.is_ok() {
            removed.push(path.to_string());
        }
        let _ = git(&["worktree", "prune"], Path::new(repo), 60).await;
    }
    let _ = blocking(move || {
        if sandbox.join("worktrees.json").exists() {
            save_records(&sandbox, &[]);
        }
    })
    .await;
    removed
}

#[cfg(test)]
mod tests {
    use super::folder_name;

    #[test]
    fn folder_names_are_short_and_plain() {
        assert_eq!(folder_name("my repo!.git", "repo"), "my-repo-.git");
        assert_eq!(folder_name("..", "repo"), "repo");
        assert_eq!(folder_name(&"x".repeat(81), "repo"), "repo");
    }
}
