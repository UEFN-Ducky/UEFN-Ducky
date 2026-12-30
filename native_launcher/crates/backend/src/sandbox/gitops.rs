//! Clean worktrees of the person's own repos in a sandbox (`backend/sandbox/gitops.py`).
//!
//! A worktree checks out one commit of one of the person's projects into the sandbox, so a
//! build or test sees exactly that commit. The sandbox remembers its worktrees and removes
//! them when cleared (their folders deleted here, then `git worktree prune`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};

use super::walls::git_command;
use super::walls::wrapper::{self, Wrapper};
use super::walls::Leases;
use super::{paths, policy};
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
    git_in(args, cwd, timeout_s, None).await
}

/// How git in a sandbox folder starts: inside the walls' helper keeping every sandbox variable
/// (already free of secrets, S2.7), as is where this machine runs no walls; refused with the
/// fix when the walls are missing or live in the VM, never Ducky's git on the PC instead.
#[derive(Debug, PartialEq)]
struct Launch {
    program: PathBuf,
    args: Vec<String>,
    /// The sandbox's variables, then the walls' (later wins: on Windows the letter spelling).
    env: Vec<(String, String)>,
    /// The folder on the sandbox's drive letter (Windows walls); `None` = the caller's.
    cwd: Option<PathBuf>,
    /// The drive letters: keep this until git has ended.
    held: Leases,
}

fn walled_git(exe: &Path, args: &[&str], env: &BTreeMap<String, String>, walls: Result<Option<Wrapper>, String>) -> Result<Launch, String> {
    let base: Vec<(String, String)> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    Ok(match walls? {
        None => Launch { program: exe.to_path_buf(), args, env: base, cwd: None, held: Leases::default() },
        Some(walls) => {
            let argv: Vec<String> = [exe.to_string_lossy().into_owned()].into_iter().chain(args).collect();
            let keep: Vec<String> = env.keys().cloned().collect();
            let wrap = walls.wrap(&argv, &keep, None, false);
            let cwd = wrap.cwd();
            Launch { program: wrap.program, args: wrap.args, env: base.into_iter().chain(wrap.env).collect(), cwd, held: wrap.held }
        }
    })
}

/// The walls live in Ducky's Linux VM: git runs in the chat's box ([`git_command`]), never here.
fn in_the_vm(walls: &Result<Option<Wrapper>, String>) -> bool {
    matches!(walls, Err(why) if why == wrapper::IN_THE_VM)
}

/// Positions of `args` that are PC paths inside a sandbox (a clone's target): the box maps them.
fn host_paths(args: &[&str]) -> Vec<usize> {
    args.iter().enumerate().filter(|(_, arg)| Path::new(arg).is_absolute() && paths::is_sandbox_path(Path::new(arg), "")).map(|(i, _)| i).collect()
}

/// What a failed sandbox git said, with the hint when it failed on a login: credentials never
/// reach the walls, so fetch and push belong in the project (S3.10).
fn with_login_hint(said: String) -> String {
    match policy::login_hint(&said) {
        "" => said,
        hint => format!("{said}\n{hint}"),
    }
}

/// `git` with the whole environment `env` (the sandbox's) when given, inside that sandbox's
/// walls; git is looked up on its PATH. Without `env` it is Ducky's own git in the person's repo.
async fn git_in(args: &[&str], cwd: &Path, timeout_s: u64, env: Option<&BTreeMap<String, String>>) -> Result<String, String> {
    // The first walls lookup measures the machine: off the async threads.
    let walls = match env {
        Some(_) => {
            let there = cwd.to_path_buf();
            Some(blocking(move || wrapper::for_path(&there)).await?)
        }
        None => None,
    };
    if walls.as_ref().is_some_and(in_the_vm) {
        // The box's own git and environment (S6.10): the PC's PATH and variables mean nothing
        // there. No box, or one still setting up, answers its refusal (NO_VM_BOX / SETTING_UP).
        let (there, owned): (PathBuf, Vec<String>) = (cwd.to_path_buf(), args.iter().map(|arg| arg.to_string()).collect());
        let positions = host_paths(args);
        let mut command = blocking(move || git_command::tokio_command("git", &owned, &there, &positions)).await??;
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        // A long clone prints nothing the idle stop could see.
        let _awake = super::vm::idle::awake_for(&paths::owner_of(cwd));
        // `command` holds the sandbox's drive letters until git has ended.
        return finish(&mut command, args, cwd, timeout_s, true).await;
    }
    let found = match env {
        Some(env) => crate::terminals::shells::which_in("git", std::ffi::OsStr::new(env.get("PATH").map_or("", String::as_str))),
        None => crate::terminals::shells::which("git"),
    };
    let Some(exe) = found else {
        return Err("Git isn't installed. Call sandbox_setup(runtime='git') first.".into());
    };
    // `_held` keeps the sandbox's drive letters until git has ended (end of this function).
    let (mut command, folder, _held) = match (env, walls) {
        (Some(env), Some(walls)) => {
            // A refusal (NO_LETTER, missing walls) comes back here: no git starts.
            let launch = walled_git(&exe, args, env, walls)?;
            let mut command = tokio::process::Command::new(&launch.program);
            command.env_clear().envs(launch.env.iter().map(|(k, v)| (k, v))).args(&launch.args);
            (command, launch.cwd.clone().unwrap_or_else(|| cwd.to_path_buf()), launch.held)
        }
        _ => {
            let mut command = tokio::process::Command::new(exe);
            command.args(args);
            (command, cwd.to_path_buf(), Leases::default())
        }
    };
    command.current_dir(folder).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    finish(&mut command, args, cwd, timeout_s, env.is_some()).await
}

/// Runs `command` (git `args` for `cwd`): its trimmed output, or what it said when it failed,
/// with the login hint for a sandbox's git.
async fn finish(command: &mut tokio::process::Command, args: &[&str], cwd: &Path, timeout_s: u64, sandbox: bool) -> Result<String, String> {
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    // The git command's own name, past any `-c key=value` in front of it.
    let first = args.iter().copied().find(|arg| !arg.starts_with('-') && !arg.contains('=')).unwrap_or("git");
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
        return Err(if sandbox { with_login_hint(said) } else { said });
    }
    Ok(stdout.trim().to_string())
}

static OWNER_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$").expect("owner/name"));
static SHA_LIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-fA-F]{7,40}$").expect("sha"));

/// Why a clone of `repo` is refused before anything runs, and its URL.
pub async fn clone_url(repo: &str) -> Result<String, String> {
    let mut url = repo.trim().to_string();
    if OWNER_NAME.is_match(&url) {
        url = format!("https://github.com/{url}.git");
    }
    if !url.starts_with("https://") {
        return Err("Clone public https repositories only (or owner/name for GitHub).".into());
    }
    let why = super::fetch::reject_url(&url).await;
    if !why.is_empty() {
        return Err(format!("{url}: {why}"));
    }
    Ok(url)
}

/// A shallow clone of a public https repo into the sandbox's work folder, at `git_ref`
/// (a branch, a tag or a commit) when given.
pub async fn clone(conv_id: &str, repo: &str, git_ref: &str, name: &str) -> Result<Value, String> {
    let url = clone_url(repo).await?;
    let cid = conv_id.to_string();
    let (sandbox, env) = blocking(move || paths::sandbox_dir(&cid, true).map(|dir| (dir.clone(), paths::sandbox_env(&dir, &serde_json::Map::new())))).await??;
    let last = url.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
    let target = sandbox.join("work").join(folder_name(if name.is_empty() { last.strip_suffix(".git").unwrap_or(last) } else { name }, "repo"));
    let there = target.clone();
    if blocking(move || there.exists()).await? {
        return Err(format!("{} already exists in the sandbox; pass another name.", target.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
    }
    let sha_like = SHA_LIKE.is_match(git_ref);
    let mut args = vec!["clone", "--depth", "1", "--no-tags"];
    if !git_ref.is_empty() && !sha_like {
        args.extend(["--branch", git_ref]);
    }
    let target_text = target.to_string_lossy().into_owned();
    args.extend([url.as_str(), target_text.as_str()]);
    git_in(&args, &sandbox.join("work"), 600, Some(&env)).await?;
    if sha_like {
        git_in(&["fetch", "--depth", "1", "origin", git_ref], &target, 600, Some(&env)).await?;
        git_in(&["checkout", "--detach", git_ref], &target, 600, Some(&env)).await?;
    }
    let head = git_in(&["rev-parse", "HEAD"], &target, 600, Some(&env)).await?;
    let (box_dir, fields) = (sandbox.clone(), json!({"repo": url, "ref": git_ref, "head": head, "path": target_text}));
    blocking(move || paths::record(&box_dir, "clone", fields)).await?;
    Ok(json!({"ok": true, "path": target_text, "head": head}))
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
pub(crate) fn records(sandbox: &Path) -> Vec<Value> {
    let rows = std::fs::read_to_string(sandbox.join("worktrees.json")).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
    rows.and_then(|rows| rows.as_array().cloned()).unwrap_or_default().into_iter().filter(Value::is_object).collect()
}

/// Folders of a repo's shared `.git` that a worktree's commits write (S3.2, S6.8). Missing
/// ones (`lfs` without git-lfs) are never granted or mounted.
pub(crate) const SHARED_RW: [&str; 4] = ["objects", "refs", "logs", "lfs"];

/// One recorded worktree that checks out: its folder, its repo's `.git` and its own `.git/worktrees/<name>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checked {
    pub tree: PathBuf,
    pub git_dir: PathBuf,
    pub entry: PathBuf,
}

/// The rows of `sandbox`'s `worktrees.json` that are real: the path is inside the sandbox
/// (not its root) and the repo has a worktree entry whose `gitdir` points at `<path>/.git`.
/// The record is a file in the sandbox root, so this is the second lock (S3.2, S3.11).
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub(crate) fn checked_worktrees(sandbox: &Path) -> Vec<Checked> {
    let within = paths::norm(sandbox);
    let mut out = Vec::new();
    for row in records(sandbox) {
        let (Some(repo), Some(path)) = (row["repo"].as_str(), row["path"].as_str()) else { continue };
        let tree = paths::norm(Path::new(path));
        if tree == within || !tree.starts_with(&within) || !trusted_repo(Path::new(repo)) {
            continue;
        }
        // ponytail: a repo whose `.git` is a file (itself a linked worktree or a submodule) never checks out; follow its commondir if someone needs it.
        let git_dir = paths::norm(&Path::new(repo).join(".git"));
        let want = paths::norm(&tree.join(".git"));
        let entry = std::fs::read_dir(git_dir.join("worktrees")).into_iter().flatten().flatten().map(|entry| paths::norm(&entry.path())).find(|entry| {
            entry.is_dir() && std::fs::read_to_string(entry.join("gitdir")).is_ok_and(|text| paths::norm(Path::new(text.trim())) == want)
        });
        if let Some(entry) = entry {
            out.push(Checked { tree, git_dir, entry });
        }
    }
    out
}

/// A recorded repo Ducky may run its own (unwalled) git in: never one a walled program could
/// have built, in any sandbox or the shared build folder. `worktrees.json` is a file in the
/// sandbox root, so its `repo` is only a claim (the CVE-2022-24765 class).
pub(crate) fn trusted_repo(repo: &Path) -> bool {
    !repo.as_os_str().is_empty() && !paths::is_inside(repo, &paths::root()) && !paths::is_inside(repo, &paths::cargo_target_root())
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn save_records(sandbox: &Path, rows: &[Value]) {
    let _ = std::fs::write(sandbox.join("worktrees.json"), serde_json::to_string_pretty(rows).unwrap_or_default());
}

/// Pin the person's line-ending settings in the sandbox worktree's own config: sandbox
/// terminals run git with their own profile, where a global setting is lost. Never in the
/// repo's shared config (the person's own checkout would follow it); the repo only gets
/// `extensions.worktreeConfig`, which by itself changes nothing.
async fn keep_line_endings(repo: &Path, tree: &Path) {
    let mut pairs = Vec::new();
    for key in EOL_KEYS {
        let Ok(value) = git(&["config", "--get", key], repo, 30).await else { continue };
        if git(&["config", "--local", "--get", key], repo, 30).await.is_err() {
            pairs.push((key, value));
        }
    }
    if pairs.is_empty() || git(&["config", "--local", "extensions.worktreeConfig", "true"], repo, 30).await.is_err() {
        return;
    }
    for (key, value) in pairs {
        let _ = git(&["config", "--worktree", key, &value], tree, 30).await;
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
    let default_name = format!("{repo_name}-{short}");
    let target = sandbox.join("work").join(folder_name(if name.is_empty() { &default_name } else { name }, "worktree"));
    let there = target.clone();
    if blocking(move || there.exists()).await? {
        return Err(format!("{} already exists in the sandbox; pass another name.", target.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
    }
    let sha = git(&["rev-parse", "--verify", &format!("{commit}^{{commit}}")], &repo, 600).await?;
    let target_arg = target.to_string_lossy().into_owned();
    git(&worktree_add_args(&target_arg, &sha), &repo, 600).await?;
    keep_line_endings(&repo, &target).await;
    let source = if copy_from.is_empty() { repo.clone() } else { known_repo(api, copy_from).await? };
    let (box_dir, repo_text, target_text) = (sandbox.clone(), repo.to_string_lossy().into_owned(), target.to_string_lossy().into_owned());
    // The copy closure below takes `target` and these texts; the answer needs its own.
    let (answer_repo, answer_path) = (repo_text.clone(), target_text.clone());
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
    blocking(move || worktree_answer(&sandbox, &answer_repo, &answer_path, &sha, copied, missing)).await
}

/// `git worktree add` for a sandbox worktree. Long paths on for this one command: the
/// worktree lies deep under the sandbox, and without it the checkout of a repo with deep
/// folders stops at Windows' 260 characters ("Filename too long"). Per command, so the
/// person's own git config is never written.
fn worktree_add_args<'a>(target: &'a str, sha: &'a str) -> [&'a str; 7] {
    ["-c", "core.longpaths=true", "worktree", "add", "--detach", target, sha]
}

/// How a walled worktree reaches newer commits and publishes its own (S3.10).
pub const FETCH: &str = "Commit in the worktree. For newer commits run git fetch in the project folder, then git rebase <commit> here: the worktree shares the project's objects.";

/// `sandbox_worktree`'s answer: the worktree, its repo, the fetch and push flow, the `.git`
/// paths its walls let git write and read (S3.2), and where it builds (S3.11: a sandbox's
/// first worktree moves its builds into the shared folder from its next command on).
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn worktree_answer(sandbox: &Path, repo: &str, path: &str, commit: &str, copied: Vec<String>, missing: Vec<String>) -> Value {
    let grants = super::walls::git::git_paths(sandbox);
    let list = |dirs: &[PathBuf]| dirs.iter().map(|dir| dir.to_string_lossy().into_owned()).collect::<Vec<_>>();
    json!({
        "ok": true,
        "path": path,
        "repo": repo,
        "commit": commit,
        "copied": copied,
        "missing": missing,
        "flow": format!("{FETCH} {}", policy::PUSH),
        "grants": {"rw": list(&grants.rw), "ro": list(&grants.ro)},
        "build_folder": paths::build_folder(sandbox).to_string_lossy(),
    })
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
    remove_worktrees_in(sandbox).await
}

/// Each worktree folder `sandbox` recorded is deleted here, then pruned from its repo. Never
/// `git worktree remove`: Git for Windows takes a junction inside (a linked `node_modules`)
/// for a folder and deletes what it points at (Dec 11 2026: half of the person's own
/// node_modules). `remove_tree` removes a link, never its target.
async fn remove_worktrees_in(sandbox: PathBuf) -> Vec<String> {
    let kept = sandbox.clone();
    let rows = blocking(move || records(&kept)).await.unwrap_or_default();
    let mut removed = Vec::new();
    for row in &rows {
        let (repo, path) = (row["repo"].as_str().unwrap_or_default(), row["path"].as_str().unwrap_or_default());
        if repo.is_empty() || path.is_empty() {
            continue;
        }
        let (folder, within) = (PathBuf::from(path), sandbox.clone());
        // Only a folder in this sandbox: the record is a file a sandbox command could rewrite.
        let gone = blocking(move || paths::is_inside(&folder, &within) && paths::remove_tree(&folder).is_empty()).await;
        if gone == Ok(true) {
            removed.push(path.to_string());
        }
        if trusted_repo(Path::new(repo)) {
            let _ = git(&["worktree", "prune"], Path::new(repo), 60).await;
        }
    }
    let _ = blocking(move || {
        if sandbox.join("worktrees.json").exists() {
            save_records(&sandbox, &[]);
        }
    })
    .await;
    removed
}

// ── code saved nowhere else ────────────────────────────────────────────────

/// How deep under `work` a repository is looked for.
const REPO_DEPTH: usize = 4;

/// A repository checked out in a sandbox.
#[derive(Debug, PartialEq)]
struct Repo {
    tree: PathBuf,
    /// Its commits lie in a repository outside the sandbox (a worktree of the person's project),
    /// so a branch there keeps them. A clone's own branches go with the clone.
    outside: bool,
    /// The commit `sandbox_clone` checked out: it came from the remote though no branch says so.
    cloned: Option<String>,
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn repos_in(sandbox: &Path) -> Vec<Repo> {
    let clones: Vec<Value> = paths::events(sandbox).into_iter().filter(|event| event["kind"] == "clone").collect();
    let (mut out, mut folders) = (Vec::new(), vec![(sandbox.join("work"), 0usize)]);
    while let Some((folder, depth)) = folders.pop() {
        let dot = folder.join(".git");
        if dot.exists() {
            // A worktree's (and a submodule's) `.git` is a file naming the real one.
            let named = std::fs::read_to_string(&dot).ok().and_then(|text| text.trim().strip_prefix("gitdir:").map(|dir| folder.join(dir.trim())));
            let cloned = clones.iter().rev().find(|event| event["path"].as_str().is_some_and(|path| paths::norm(Path::new(path)) == paths::norm(&folder)));
            out.push(Repo {
                outside: named.is_some_and(|dir| !paths::is_inside(&dir, sandbox)),
                cloned: cloned.and_then(|event| event["head"].as_str()).map(str::to_string),
                tree: folder.clone(),
            });
        }
        if depth == REPO_DEPTH {
            continue;
        }
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let name = entry.file_name();
            // A link is no folder here: what it points at stays anyway.
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) && name != ".git" && name != "node_modules" {
                folders.push((entry.path(), depth + 1));
            }
        }
    }
    out
}

/// Code in `sandbox` that would be lost with it, in words: changes not committed, or commits no
/// branch outside it has. A repository git can't answer for counts. Git runs inside the
/// sandbox's walls: the repository's own config may name programs.
pub(crate) async fn unsaved(sandbox: PathBuf) -> Option<String> {
    let there = sandbox.clone();
    let looked = blocking(move || (repos_in(&there), paths::sandbox_env(&there, &serde_json::Map::new()))).await;
    let Ok((repos, env)) = looked else { return Some("its code can't be read".into()) };
    unsaved_of(&repos, &env).await
}

async fn unsaved_of(repos: &[Repo], env: &BTreeMap<String, String>) -> Option<String> {
    for repo in repos {
        if let Some(why) = unsaved_in(repo, env).await {
            return Some(format!("{} {why}", repo.tree.file_name().unwrap_or_default().to_string_lossy()));
        }
    }
    None
}

async fn unsaved_in(repo: &Repo, env: &BTreeMap<String, String>) -> Option<&'static str> {
    let ask = |args: Vec<String>| async move {
        // A look writes nothing and starts no program the repository names.
        let all: Vec<&str> = ["--no-optional-locks", "-c", "core.fsmonitor=false"].into_iter().chain(args.iter().map(String::as_str)).collect();
        git_in(&all, &repo.tree, 120, Some(env)).await
    };
    let words = |text: &str| text.split(' ').map(str::to_string).collect::<Vec<_>>();
    const UNREADABLE: &str = "can't be read by git";
    match ask(words("status --porcelain --untracked-files=normal")).await {
        Ok(said) if said.is_empty() => {}
        Ok(_) => return Some("has changes that are not committed"),
        Err(_) => return Some(UNREADABLE),
    }
    if repo.outside {
        return match ask(words("for-each-ref --count=1 --contains HEAD")).await {
            Ok(said) if said.is_empty() => Some("has commits that are on no branch"),
            Ok(_) => None,
            Err(_) => Some(UNREADABLE),
        };
    }
    let log = words("log -n 1 --format=%H HEAD --branches --not --remotes");
    match ask(log.into_iter().chain(repo.cloned.clone()).collect()).await {
        Ok(said) if said.is_empty() => {}
        Ok(_) => return Some("has commits that were never pushed"),
        Err(_) => return Some(UNREADABLE),
    }
    match ask(words("stash list")).await {
        Ok(said) if said.is_empty() => None,
        _ => Some("has stashed changes"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn line_endings_go_to_the_worktree_never_the_repos_shared_config() {
        let source = include_str!("gitops.rs");
        let body = &source[source.find("async fn keep_line_endings(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("\"--worktree\", key, &value], tree"), "{body}");
        assert!(!body.contains("\"--local\", key, &value"), "never the person's own repo config: {body}");
    }

    #[test]
    fn a_repo_a_walled_program_could_build_is_never_run_in() {
        assert!(!trusted_repo(&paths::root().join("chat-x").join("work").join("evil")));
        assert!(!trusted_repo(&paths::cargo_target_root().join("evil")));
        assert!(!trusted_repo(Path::new("")));
        assert!(trusted_repo(&std::env::temp_dir().join("ducky-person-repo")));
    }

    #[test]
    fn a_sandbox_worktree_is_checked_out_with_long_paths_on() {
        let args = worktree_add_args("C:/sbx/work/wt", "abc123");
        assert_eq!(args[..2], ["-c", "core.longpaths=true"], "before the command, for this command only");
        assert_eq!(args[2..], ["worktree", "add", "--detach", "C:/sbx/work/wt", "abc123"]);
    }

    /// Under `base`: a repo with one commit, a sandbox (`box`), and a worktree of the repo in
    /// the sandbox's work folder. `(repo, sandbox, tree)`.
    pub(crate) fn repo_with_worktree(base: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let (repo, sandbox) = (base.join("repo"), base.join("box"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(sandbox.join("work")).unwrap();
        run_git(&["init", "-q"], &repo);
        run_git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"], &repo);
        let tree = sandbox.join("work").join("wt");
        run_git(&["worktree", "add", "-q", "--detach", &tree.to_string_lossy(), "HEAD"], &repo);
        (repo, sandbox, tree)
    }

    /// `sandbox`'s `worktrees.json` set to these `(repo, path)` rows.
    pub(crate) fn record_rows(sandbox: &Path, rows: &[(&Path, &Path)]) {
        let rows: Vec<Value> = rows.iter().map(|(repo, path)| json!({"repo": repo.to_string_lossy(), "path": path.to_string_lossy()})).collect();
        save_records(sandbox, &rows);
    }

    fn temp_base(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ducky-wt-{tag}-{}", crate::api::uuid4()))
    }

    fn answer_for(sandbox: &Path, repo: &Path, tree: &Path) -> Value {
        worktree_answer(sandbox, &repo.to_string_lossy(), &tree.to_string_lossy(), "abc123", vec![], vec![])
    }

    fn strings(value: &Value) -> Vec<PathBuf> {
        value.as_array().unwrap().iter().map(|dir| PathBuf::from(dir.as_str().unwrap())).collect()
    }

    #[test]
    fn a_worktree_answer_names_its_repo_and_the_flow() {
        let base = temp_base("answer");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        record_rows(&sandbox, &[(&repo, &tree)]);
        let answer = answer_for(&sandbox, &repo, &tree);
        assert_eq!(answer["repo"], repo.to_string_lossy().as_ref());
        let flow = answer["flow"].as_str().unwrap();
        assert!(flow.contains("git fetch") && flow.contains("git push origin <commit>:<branch>") && flow.contains("project folder"), "{flow}");
        assert_eq!(answer["build_folder"], paths::cargo_target_root().to_string_lossy().as_ref());
        assert!(!strings(&answer["grants"]["rw"]).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_foreign_worktree_row_gets_no_grants_and_no_shared_build_folder() {
        let base = temp_base("foreign");
        let (repo, sandbox, _) = repo_with_worktree(&base);
        let outside = base.join("outside");
        run_git(&["worktree", "add", "-q", "--detach", &outside.to_string_lossy(), "HEAD"], &repo);
        record_rows(&sandbox, &[(&repo, &outside)]);
        let answer = answer_for(&sandbox, &repo, &outside);
        assert_eq!(answer["grants"], json!({"rw": [], "ro": []}));
        assert_eq!(answer["build_folder"], sandbox.join("temp").join("cargo-target").to_string_lossy().as_ref());
        let _ = std::fs::remove_dir_all(&base);
    }

    // Walled code owns the worktree, so `.git/config` and hooks must never be writable from it.
    #[test]
    fn hooks_and_config_stay_read_only_in_the_answer() {
        let base = temp_base("config");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        record_rows(&sandbox, &[(&repo, &tree)]);
        let answer = answer_for(&sandbox, &repo, &tree);
        let (rw, ro) = (strings(&answer["grants"]["rw"]), strings(&answer["grants"]["ro"]));
        let git_dir = paths::norm(&repo.join(".git"));
        for part in ["config", "hooks/pre-commit", "info/attributes"] {
            assert!(!rw.iter().any(|dir| git_dir.join(part).starts_with(dir)), "{part} writable: {rw:?}");
        }
        assert_eq!(ro, vec![git_dir]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn two_worktrees_at_once_each_get_their_own_entry() {
        let base = temp_base("two");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        let second = sandbox.join("work").join("wt2");
        run_git(&["worktree", "add", "-q", "--detach", &second.to_string_lossy(), "HEAD"], &repo);
        record_rows(&sandbox, &[(&repo, &tree), (&repo, &second)]);
        let rw = strings(&answer_for(&sandbox, &repo, &second)["grants"]["rw"]);
        let worktrees = paths::norm(&repo.join(".git").join("worktrees"));
        assert_eq!(rw.iter().filter(|dir| dir.starts_with(&worktrees)).count(), 2, "{rw:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_login_failure_in_a_sandbox_git_gets_the_hint() {
        let said = with_login_hint("fatal: could not read Username for 'https://github.com'".into());
        assert!(said.ends_with(policy::LOGIN_HINT), "{said}");
        assert_eq!(with_login_hint("fatal: not a git repository".into()), "fatal: not a git repository");
    }

    fn sandbox_env() -> BTreeMap<String, String> {
        BTreeMap::from([("HOME".to_string(), "/sbx/home".to_string()), ("PATH".to_string(), "/usr/bin".to_string())])
    }

    #[test]
    fn sandbox_git_runs_inside_the_walls_keeping_the_sandbox_env() {
        let walls = Wrapper::plain("ducky".into(), crate::sandbox::walls::fixtures::policy());
        let Launch { program, args, env, .. } = walled_git(Path::new("/usr/bin/git"), &["clone", "x"], &sandbox_env(), Ok(Some(walls))).unwrap();
        assert_eq!(program, PathBuf::from("ducky"));
        assert_eq!(args, ["sandbox-exec", "--", "/usr/bin/git", "clone", "x"]);
        assert!(env.contains(&("HOME".into(), "/sbx/home".into())));
        let rules = &env.iter().find(|(k, _)| k == wrapper::POLICY_ENV).expect("the rules are passed").1;
        let rules: crate::sandbox::walls::Policy = serde_json::from_str(rules).unwrap();
        assert!(rules.env_keep.contains(&"HOME".to_string()), "the helper keeps the sandbox's variables");
    }

    #[test]
    fn sandbox_git_with_walls_in_the_vm_never_runs_on_the_pc() {
        // VM walls send git to the box (`git_command`: podman exec, or NO_VM_BOX / SETTING_UP).
        assert!(in_the_vm(&Err(wrapper::IN_THE_VM.into())));
        assert!(!in_the_vm(&Err("no walls on this PC".into())), "missing walls stay refused");
        assert!(!in_the_vm(&Ok(None)));
        let refused = walled_git(Path::new("git"), &["status"], &sandbox_env(), Err(wrapper::IN_THE_VM.into()));
        assert_eq!(refused, Err(wrapper::IN_THE_VM.to_string()), "the PC launch is never built for the VM");
        let argv = git_command::vm_argv("ducky-chat-vm", &paths::root().join("chat-vm"), &paths::root().join("chat-vm").join("work"), "git", &["status".into()], &[], &[]).unwrap();
        assert_eq!(argv[..2], ["podman", "exec"]);
        assert_eq!(argv[argv.len() - 3..], ["ducky-chat-vm", "git", "status"]);
        let Launch { program, args, .. } = walled_git(Path::new("git"), &["status"], &sandbox_env(), Ok(None)).unwrap();
        assert_eq!((program, args), (PathBuf::from("git"), vec!["status".to_string()]), "walls off: git as is");
    }

    // ---- S1.18t: the drive-letter lease lives as long as the git operation ----

    use crate::sandbox::walls::fixtures::{fake_drives, letter_sandbox};
    use crate::sandbox::walls::{hold_with, start_on, Os};

    #[test]
    fn a_sandbox_git_operation_keeps_its_letter_until_git_ends() {
        let drives = fake_drives(&[], &['S', 'T']);
        let take = |p: &Path, shared: bool| drives.lease(p, None, shared);
        let (a, b) = (letter_sandbox("gitops-letter-a"), letter_sandbox("gitops-letter-b"));
        let walls = start_on(Os::Windows, &a, "gitops-letter-a", &a.join("work"), &serde_json::Map::new(), |os, s| hold_with(os, s, take), |_, _| {
            Ok(crate::sandbox::walls::fixtures::policy())
        })
        .unwrap();
        let env = BTreeMap::from([("TEMP".to_string(), a.join("temp").display().to_string())]);
        let launch = walled_git(Path::new("git"), &["worktree", "add"], &env, Ok(Some(walls))).unwrap();
        let on_s = |p: &str| p.to_ascii_uppercase().starts_with("S:");
        assert!(on_s(&launch.cwd.as_ref().expect("the letter folder").to_string_lossy()), "{:?}", launch.cwd);
        let temp = launch.env.iter().rev().find(|(k, _)| k == "TEMP").map(|(_, v)| v.as_str()).unwrap();
        assert!(on_s(temp), "the walls' spelling wins over the real path: {temp}");
        assert!(hold_with(Os::Windows, &b, take).is_err(), "the letter is held while git runs");
        drop(launch);
        assert_eq!(hold_with(Os::Windows, &b, take).unwrap().letters().map(|l| l.sandbox), Some('S'), "git ended: the letter is free");
    }

    #[test]
    fn no_letter_starts_no_git() {
        let refusal = format!("{}: 3 sandboxes are running walled programs right now.", crate::sandbox::walls::drives::NO_LETTER);
        assert_eq!(walled_git(Path::new("git"), &["status"], &sandbox_env(), Err(refusal.clone())), Err(refusal), "the refusal is the answer");
        let source = include_str!("gitops.rs");
        let body = &source[source.find("async fn git_in(").unwrap()..source.find("async fn finish(").unwrap()];
        assert!(body.contains("walled_git(&exe, args, env, walls)?"), "an error returns before any git is built");
    }

    #[test]
    fn an_unwalled_git_operation_is_unchanged() {
        let launch = walled_git(Path::new("/usr/bin/git"), &["status"], &sandbox_env(), Ok(None)).unwrap();
        let base: Vec<(String, String)> = sandbox_env().into_iter().collect();
        assert_eq!(launch, Launch { program: "/usr/bin/git".into(), args: vec!["status".into()], env: base, cwd: None, held: Leases::default() });
        // Walls without letters (macOS, Linux): no folder of its own, no letters held.
        let plain = walled_git(Path::new("git"), &["status"], &sandbox_env(), Ok(Some(Wrapper::plain("ducky".into(), crate::sandbox::walls::fixtures::policy())))).unwrap();
        assert_eq!((plain.cwd, plain.held.letters()), (None, None));
    }

    #[test]
    fn a_clone_target_is_a_host_path_the_box_maps() {
        let sandbox = paths::root().join("chat-vm");
        let target = sandbox.join("work").join("repo").to_string_lossy().into_owned();
        let args = ["clone", "--depth", "1", "https://github.com/o/r.git", target.as_str()];
        assert_eq!(host_paths(&args), vec![4], "only the sandbox path, never the URL");
        let owned: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let argv = git_command::vm_argv("ducky-chat-vm", &sandbox, &sandbox.join("work"), "git", &owned, &host_paths(&args), &[]).unwrap();
        assert_eq!(argv.last().unwrap(), "/sandbox/work/repo");
        assert_eq!(host_paths(&["fetch", "origin", "main"]), Vec::<usize>::new());
    }

    #[test]
    fn folder_names_are_short_and_plain() {
        assert_eq!(folder_name("my repo!.git", "repo"), "my-repo-.git");
        assert_eq!(folder_name("..", "repo"), "repo");
        assert_eq!(folder_name(&"x".repeat(81), "repo"), "repo");
    }

    pub(crate) fn run_git(args: &[&str], cwd: &Path) -> String {
        let out = std::process::Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The sweep deleted a sandbox after two days whatever it held: work an agent had not
    /// committed, or committed on no branch, was gone with it.
    #[tokio::test]
    async fn code_saved_nowhere_else_is_found_and_pushed_code_is_not() {
        let base = temp_base("unsaved");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        // Windows spells it `Path`; a sandbox's variables always have `PATH`.
        let env: BTreeMap<String, String> = std::env::vars().map(|(name, value)| (if name.eq_ignore_ascii_case("path") { "PATH".into() } else { name }, value)).collect();
        let look = || async { unsaved_of(&repos_in(&sandbox), &env).await };
        let commit = |at: &Path| run_git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "y"], at);
        assert_eq!(repos_in(&sandbox), [Repo { tree: tree.clone(), outside: true, cloned: None }]);
        assert_eq!(look().await, None, "the project's own branch has this commit");
        std::fs::write(tree.join("new.txt"), "work").unwrap();
        assert_eq!(look().await.unwrap(), "wt has changes that are not committed");
        run_git(&["add", "new.txt"], &tree);
        commit(&tree);
        assert_eq!(look().await.unwrap(), "wt has commits that are on no branch");
        run_git(&["branch", "kept", run_git(&["rev-parse", "HEAD"], &tree).trim()], &repo);
        assert_eq!(look().await, None, "a branch in the project keeps it");

        // A clone: its own branches go with it, so only what the remote has is saved.
        let clone = sandbox.join("work").join("deep").join("clone");
        std::fs::create_dir_all(clone.parent().unwrap()).unwrap();
        run_git(&["clone", "-q", &repo.to_string_lossy(), &clone.to_string_lossy()], &base);
        assert_eq!(look().await, None);
        commit(&clone);
        assert_eq!(look().await.unwrap(), "clone has commits that were never pushed");
        run_git(&["push", "-q", "origin", "HEAD:refs/heads/theirs"], &clone);
        assert_eq!(look().await, None);
        std::fs::write(clone.join("new.txt"), "other work").unwrap();
        run_git(&["-c", "user.name=t", "-c", "user.email=t@t", "stash", "push", "-q", "-u"], &clone);
        assert_eq!(look().await.unwrap(), "clone has stashed changes");
        run_git(&["stash", "drop", "-q"], &clone);
        // `sandbox_clone` at a commit leaves it on no branch: its record says where it came from.
        commit(&clone);
        let head = run_git(&["rev-parse", "HEAD"], &clone).trim().to_string();
        paths::record(&sandbox, "clone", json!({"path": clone.to_string_lossy(), "head": head}));
        assert_eq!(look().await, None);
        // Not a repository any more: nobody can say what is in it.
        std::fs::write(clone.join(".git").join("HEAD"), "broken").unwrap();
        assert_eq!(look().await.unwrap(), "clone can't be read by git");
        let _ = std::fs::remove_dir_all(&base);
    }

    // Dec 11 2026: clearing a sandbox emptied half of the person's node_modules through the
    // worktree's linked one (`git worktree remove` followed the junction).
    #[tokio::test]
    async fn a_cleared_worktree_never_deletes_what_a_link_in_it_points_at() {
        let base = std::env::temp_dir().join(format!("ducky-wt-link-{}", crate::api::uuid4()));
        let (repo, theirs, sandbox) = (base.join("repo"), base.join("theirs"), base.join("box"));
        for dir in [&repo, &theirs, &sandbox.join("work")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(theirs.join("keep.txt"), "the person's").unwrap();
        run_git(&["init", "-q"], &repo);
        run_git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"], &repo);
        let tree = sandbox.join("work").join("wt");
        run_git(&["worktree", "add", "-q", "--detach", &tree.to_string_lossy(), "HEAD"], &repo);
        paths::tests::link_folder(&theirs, &tree.join("node_modules"));
        // One record from this sandbox, one a command could have written pointing outside it.
        let rows = [json!({"repo": repo.to_string_lossy(), "path": tree.to_string_lossy()}), json!({"repo": repo.to_string_lossy(), "path": theirs.to_string_lossy()})];
        save_records(&sandbox, &rows);

        assert_eq!(remove_worktrees_in(sandbox.clone()).await, vec![tree.to_string_lossy().into_owned()]);
        assert!(theirs.join("keep.txt").is_file(), "the link's target was deleted");
        assert!(!tree.exists());
        assert_eq!(run_git(&["worktree", "list", "--porcelain"], &repo).matches("worktree ").count(), 1, "the worktree is pruned from its repo");
        assert_eq!(records(&sandbox), Vec::<Value>::new());
        let _ = std::fs::remove_dir_all(&base);
    }
}
