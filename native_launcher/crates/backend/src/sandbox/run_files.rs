//! Names the changed files that run by themselves (hooks, tasks, scripts).
//!
//! Work leaves a sandbox as commits. Some files run on the PC, outside the walls, as soon as
//! someone commits, opens the folder or installs. A hint, never a block.
//! `.git/hooks` and `.git/config` need no line: the walls keep them read-only.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{json, Map, Value};

use super::gitops::{self, git};
use super::panel::refusal;
use super::{paths, platform_notice};
use crate::api::Api;

type Fields = Map<String, Value>;

const GIT_S: u64 = 60;
const SHOWN: usize = 8;

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    answer(args.get("chat_id").and_then(Value::as_str).unwrap_or_default()).await
}

/// An agent's call; `who` says which chat asks.
pub async fn agent(_args: Value, who: Value) -> Value {
    answer(who["conv_id"].as_str().unwrap_or_default()).await
}

async fn answer(chat: &str) -> Value {
    if let Some(later) = platform_notice::later_here("run_files") {
        return later;
    }
    if let Err(why) = paths::valid_conv(chat) {
        return refusal("invalid", why, None);
    }
    let mut rows = Vec::new();
    for tree in trees(chat).await {
        match changed(&tree).await {
            Ok(files) => rows.push(json!({
                "path": tree.path.to_string_lossy(),
                "repo": tree.repo.to_string_lossy(),
                "files": files.iter().map(|f| json!({"path": f.path, "when": f.when, "scripts": f.scripts})).collect::<Vec<_>>(),
                "text": sentence(&files),
            })),
            Err(why) => rows.push(json!({"path": tree.path.to_string_lossy(), "error": why})),
        }
    }
    json!({"ok": true, "worktrees": rows})
}

/// For the end of a run's answer: the changed files not named to this chat before; None when
/// there is nothing new. Each change is said once.
pub async fn hint(chat: &str) -> Option<String> {
    static SAID: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    let mut fresh = Vec::new();
    for tree in trees(chat).await {
        let files = changed(&tree).await.unwrap_or_default();
        let mut said = SAID.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        fresh.extend(files.into_iter().filter(|f| said.insert(format!("{chat}\n{}\n{}\n{}", tree.path.display(), f.path, f.blob))));
    }
    sentence(&fresh)
}

/// One of a sandbox's worktrees: the person's repo, the commit it started from and where it is.
pub(super) struct Tree {
    pub repo: PathBuf,
    pub path: PathBuf,
    pub base: String,
    pub head: String,
}

fn is_sha(text: &str) -> bool {
    (40..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The chat's checked worktrees. Git only ever runs in the person's repo, by commit id: the
/// worktree and its own git folder are the sandbox's to write, settings that start a program
/// among them.
pub(super) async fn trees(chat: &str) -> Vec<Tree> {
    let Ok(sandbox) = paths::sandbox_dir(chat, false) else { return Vec::new() };
    trees_in(sandbox).await
}

pub(super) async fn trees_in(sandbox: PathBuf) -> Vec<Tree> {
    let found = tokio::task::spawn_blocking(move || {
        let events = paths::events(&sandbox);
        let read = |tree: gitops::Checked| Some((tree.git_dir.parent()?.to_path_buf(), start_of(&events, &tree)?, first_line(&tree.entry.join("HEAD"))?, tree.tree));
        gitops::checked_worktrees(&sandbox).into_iter().filter_map(read).collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    let mut out = Vec::new();
    for (repo, base, head, path) in found {
        let head = match head.strip_prefix("ref: ") {
            Some(branch) if branch.starts_with("refs/heads/") => git(&["rev-parse", "--verify", &format!("{branch}^{{commit}}")], &repo, GIT_S).await.unwrap_or_default(),
            _ => head,
        };
        if is_sha(&head) {
            out.push(Tree { repo, path, base, head });
        }
    }
    out
}

/// The commit a worktree started from: its record, or the first line of its own log.
fn start_of(events: &[Value], tree: &gitops::Checked) -> Option<String> {
    let recorded = events.iter().rev().find(|e| e["kind"] == "worktree" && e["path"].as_str().is_some_and(|path| paths::norm(Path::new(path)) == tree.tree));
    let recorded = recorded.and_then(|e| e["commit"].as_str()).map(str::to_string);
    let logged = || first_line(&tree.entry.join("logs").join("HEAD"))?.split_whitespace().nth(1).map(str::to_string);
    recorded.filter(|sha| is_sha(sha)).or_else(logged).filter(|sha| is_sha(sha))
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn first_line(file: &Path) -> Option<String> {
    Some(std::fs::read_to_string(file).ok()?.lines().next()?.trim().to_string())
}

/// A changed file that runs something on the PC, and when it does.
pub(super) struct RunFile {
    pub path: String,
    pub when: &'static str,
    /// `package.json`: its changed scripts.
    pub scripts: Vec<String>,
    blob: String,
}

/// The files between a worktree's start and its last commit that run something.
// ponytail: a worktree rebased onto newer commits names those commits' files too; compare from
// the merge base with the project's branch if that gets noisy.
pub(super) async fn changed(tree: &Tree) -> Result<Vec<RunFile>, String> {
    let raw = git(&["diff-tree", "-r", "-z", "--raw", "--no-abbrev", "--no-renames", "--diff-filter=ACMT", &tree.base, &tree.head], &tree.repo, GIT_S).await?;
    let hooks = git(&["config", "--get", "core.hooksPath"], &tree.repo, GIT_S).await.unwrap_or_default();
    let parts: Vec<&str> = raw.split('\0').collect();
    let mut out = Vec::new();
    for &[ids, path] in parts.as_chunks::<2>().0 {
        let ids: Vec<&str> = ids.split_whitespace().collect();
        let (Some(when), [_, _, old, new, ..]) = (runs_when(path, &hooks), ids.as_slice()) else { continue };
        let mut scripts = Vec::new();
        if name_of(path) == "package.json" {
            let before = git(&["cat-file", "blob", old], &tree.repo, GIT_S).await.unwrap_or_default();
            let after = git(&["cat-file", "blob", new], &tree.repo, GIT_S).await.unwrap_or_default();
            match changed_scripts(&before, &after) {
                Some(names) => scripts = names,
                None => continue,
            }
        }
        out.push(RunFile { path: path.to_string(), when, scripts, blob: new.to_string() });
    }
    Ok(out)
}

fn name_of(path: &str) -> String {
    path.rsplit('/').next().unwrap_or_default().to_ascii_lowercase()
}

/// When the file at `path` (git's spelling, from the repo's root) runs something, or None.
/// `hooks` is the repo's `core.hooksPath`. Case doesn't matter: it doesn't on Windows either.
fn runs_when(path: &str, hooks: &str) -> Option<&'static str> {
    let path = path.to_ascii_lowercase();
    let hooks = hooks.replace('\\', "/").to_ascii_lowercase();
    let hooks = hooks.trim_start_matches("./").trim_end_matches('/');
    // `folder` at the repo's root or in any folder below it.
    let within = |folder: &str| path.starts_with(folder) || path.contains(&format!("/{folder}"));
    let is = |file: &str| path == file || path.ends_with(&format!("/{file}"));
    if (!hooks.is_empty() && path.starts_with(&format!("{hooks}/"))) || [".husky/", ".githooks/", ".git-hooks/"].iter().any(|folder| within(folder)) {
        return Some("on a commit");
    }
    if path.starts_with(".github/workflows/") {
        return Some("on GitHub");
    }
    if is(".vscode/tasks.json") || within(".idea/runconfigurations/") || is(".idea/workspace.xml") {
        return Some("in the editor");
    }
    if [".claude/settings.json", ".claude/settings.local.json", ".codex/config.toml", ".codex/hooks.json"].iter().any(|file| is(file)) || within(".claude/hooks/") {
        return Some("in a coding agent");
    }
    match name_of(&path).as_str() {
        "package.json" => Some("on an install or a script run"),
        "makefile" | "gnumakefile" => Some("on make"),
        "build.rs" => Some("on a Rust build"),
        _ => None,
    }
}

/// The scripts of a `package.json` that are new or say something else; None when none are.
/// One that can't be read is named without them: nobody knows what it runs.
fn changed_scripts(before: &str, after: &str) -> Option<Vec<String>> {
    let scripts = |text: &str| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok().map(|v| v["scripts"].as_object().cloned().unwrap_or_default());
    let (old, Some(new)) = (scripts(before).unwrap_or_default(), scripts(after)) else { return Some(Vec::new()) };
    let names: Vec<String> = new.into_iter().filter(|(name, line)| old.get(name) != Some(line)).map(|(name, _)| name).collect();
    (!names.is_empty()).then_some(names)
}

/// `2 changed files run by themselves: package.json (postinstall), .vscode/tasks.json`.
fn sentence(files: &[RunFile]) -> Option<String> {
    let listed = |names: Vec<String>| {
        let more = names.len().saturating_sub(SHOWN);
        let shown = names.into_iter().take(SHOWN).collect::<Vec<_>>().join(", ");
        if more == 0 { shown } else { format!("{shown} and {more} more") }
    };
    let one = |f: &RunFile| if f.scripts.is_empty() { f.path.clone() } else { format!("{} ({})", f.path, listed(f.scripts.clone())) };
    let start = match files.len() {
        0 => return None,
        1 => "1 changed file runs by itself".to_string(),
        n => format!("{n} changed files run by themselves"),
    };
    // A name is the sandbox's own text: no line breaks or control characters in the sentence.
    Some(format!("{start}: {}", listed(files.iter().map(one).collect())).replace(char::is_control, " "))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::sandbox::gitops::tests::{record_rows, repo_with_worktree, run_git};

    /// A repo whose first commit holds `before`, and a sandbox worktree that commits `after`.
    async fn found(before: &[(&str, &str)], after: &[(&str, &str)]) -> Vec<RunFile> {
        let base = std::env::temp_dir().join(format!("ducky-runs-{}", crate::api::uuid4()));
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        record_rows(&sandbox, &[(&repo, &tree)]);
        commit(&tree, before);
        let start = run_git(&["rev-parse", "HEAD"], &tree).trim().to_string();
        paths::record(&sandbox, "worktree", json!({"commit": start, "path": tree.to_string_lossy()}));
        commit(&tree, after);
        let trees = trees_in(sandbox).await;
        assert_eq!(trees.len(), 1);
        let files = changed(&trees[0]).await.unwrap();
        let _ = std::fs::remove_dir_all(&base);
        files
    }

    fn commit(tree: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            std::fs::create_dir_all(tree.join(path).parent().unwrap()).unwrap();
            std::fs::write(tree.join(path), text).unwrap();
        }
        run_git(&["add", "-A", "-f"], tree);
        run_git(&["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "x"], tree);
    }

    #[tokio::test]
    async fn a_changed_install_script_is_named() {
        let before = [("package.json", r#"{"scripts":{"test":"vitest"}}"#), ("src/a.ts", "1")];
        let after = [("package.json", r#"{"scripts":{"test":"vitest","postinstall":"node x.js"}}"#), ("src/a.ts", "2"), (".vscode/tasks.json", "{}")];
        let mut files = found(&before, &after).await;
        files.sort_by(|a, b| b.path.cmp(&a.path));
        assert_eq!(sentence(&files).unwrap(), "2 changed files run by themselves: package.json (postinstall), .vscode/tasks.json");
    }

    #[tokio::test]
    async fn a_new_dependency_alone_is_not() {
        let before = [("package.json", r#"{"scripts":{"test":"vitest"}}"#)];
        let after = [("package.json", r#"{"scripts":{"test":"vitest"},"dependencies":{"a":"1"}}"#)];
        assert!(sentence(&found(&before, &after).await).is_none());
    }

    #[tokio::test]
    async fn a_changed_workflow_is_named() {
        let files = found(&[(".github/workflows/ci.yml", "on: push")], &[(".github/workflows/ci.yml", "on: [push]")]).await;
        assert_eq!(sentence(&files).unwrap(), "1 changed file runs by itself: .github/workflows/ci.yml");
    }

    #[test]
    fn files_that_run_are_told_from_those_that_do_not() {
        for path in ["Makefile", "crates/a/build.rs", ".husky/pre-commit", "web/.vscode/tasks.json", ".idea/runConfigurations/a.xml", ".claude/settings.json", ".codex/config.toml", "tools/hooks/pre-push"] {
            assert!(runs_when(path, "./tools/hooks/").is_some(), "{path}");
        }
        for path in ["src/main.rs", "docs/Makefile.md", ".vscode/settings.json", "tools/hooks/pre-push", "a/.github/workflows/x.yml", "rebuild.rs"] {
            assert_eq!(runs_when(path, ""), None, "{path}");
        }
    }

    #[test]
    fn an_unreadable_package_file_is_named_and_a_removed_script_is_not() {
        assert_eq!(changed_scripts("{}", "{half"), Some(vec![]));
        assert_eq!(changed_scripts(r#"{"scripts":{"a":"1"}}"#, "{}"), None);
        assert_eq!(changed_scripts("", r#"{"scripts":{"a":"1"}}"#), Some(vec!["a".into()]), "a new file");
    }
}
