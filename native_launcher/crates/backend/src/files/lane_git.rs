//! A lane's work in git, for the Finish team card (`tick_gate.lane_dirty_files`,
//! `ducky_finish_team._commits`): its uncommitted files and the commits since the team
//! started that touch it, across every repo the lane's globs reach. Read-only git
//! (`status`, `log`, `rev-parse`): never a commit, push or reset. A git that fails, is
//! missing or takes over 15 s lists nothing; a lane outside git has nothing.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use super::lanes::{self, Env};

const GIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Where [`git_argv`] puts the `-C` folder: a PC path the VM box maps to its own.
const ROOT_AT: usize = 8;

/// `--no-optional-locks`, the config a repo can't override (`tools::core::git::SAFE_CONFIG`:
/// its `core.fsmonitor` would run on this status), then `-C <folder>`.
fn git_argv(cwd: &Path, args: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = std::iter::once("--no-optional-locks").chain(crate::tools::core::git::SAFE_CONFIG).chain(["-C"]).map(String::from).collect();
    argv.push(cwd.to_string_lossy().into_owned());
    argv.extend(args.iter().map(|a| a.to_string()));
    argv
}

/// `_git`: stdout, None when git fails or is refused (a sandbox folder with no walls);
/// inside the walls in a sandbox folder.
async fn git(cwd: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let (argv, at) = (git_argv(cwd, args), cwd.to_path_buf());
    let mut command = tokio::task::spawn_blocking(move || crate::sandbox::walls::git_command::tokio_command("git", &argv, &at, &[ROOT_AT])).await.ok()?.ok()?;
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    match tokio::time::timeout(GIT_TIMEOUT, command.output()).await {
        Ok(Ok(out)) if out.status.success() => Some(out.stdout),
        _ => None,
    }
}

/// `_toplevel`: the repo holding `path` (its nearest existing folder).
#[allow(clippy::disallowed_methods)] // one stat per lane base
pub(super) async fn toplevel(mut path: PathBuf) -> Option<String> {
    while !path.is_dir() {
        path = path.parent()?.to_path_buf();
    }
    let out = git(&path, &["rev-parse", "--show-toplevel"]).await?;
    let top = String::from_utf8_lossy(&out).trim().replace('\\', "/");
    (!top.is_empty()).then_some(top)
}

/// `_bases`: the open project for relative globs, the literal prefix of full ones (a glob
/// whose project left the list covers nothing).
pub(super) fn bases(env: &Env, lane: &[String]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for glob in lane {
        let base = if lanes::is_abs(glob) {
            let prefix = lanes::literal_prefix(glob);
            env.roots.iter().any(|root| lanes::inside(&prefix, root)).then(|| PathBuf::from(prefix))
        } else {
            env.roots.first().map(PathBuf::from)
        };
        if let Some(base) = base.filter(|b| !out.contains(b)) {
            out.push(base);
        }
    }
    out
}

async fn tops(env: &Env, lane: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for base in bases(env, lane) {
        if let Some(top) = toplevel(base).await.filter(|t| !out.contains(t)) {
            out.push(top);
        }
    }
    out
}

/// `_shown`: project-relative inside the open project (what lane globs say), else full.
pub fn shown(env: &Env, full: &str) -> String {
    match env.roots.first() {
        Some(root) if lanes::inside(full, root) && full.len() > root.len() => full[root.len() + 1..].to_string(),
        _ => full.to_string(),
    }
}

pub(super) fn covers(env: &Env, lane: &[String], full: &str) -> bool {
    lanes::in_lane(env, lane, &shown(env, full), "", "")
}

/// `_repo_files`: full paths in the lane that the first git command that works lists, per repo.
pub(super) async fn repo_files(env: &Env, lane: &[String], commands: &[&[&str]], parse_status: bool) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for top in tops(env, lane).await {
        let mut out = None;
        for args in commands {
            out = git(Path::new(&top), args).await;
            if out.is_some() {
                break;
            }
        }
        let Some(out) = out else { continue };
        let mut parts = out.split(|b| *b == 0);
        while let Some(entry) = parts.next() {
            if entry.is_empty() {
                continue;
            }
            let mut rel = String::from_utf8_lossy(entry).into_owned();
            if parse_status {
                let code: String = rel.chars().take(2).collect();
                rel = rel.chars().skip(3).collect();
                if code.contains('R') || code.contains('C') {
                    parts.next(); // -z: the rename's old path follows as its own entry
                }
            }
            let full = format!("{}/{}", top.trim_end_matches('/'), rel.trim_end_matches('/'));
            if covers(env, lane, &full) && !seen.contains(&full) {
                seen.push(full);
            }
        }
    }
    seen
}

/// `lane_dirty_files`: uncommitted files (modified, staged, untracked, deleted) in the
/// lane, as [`shown`] names them.
pub async fn lane_dirty_files(env: &Env, lane: &[String]) -> Vec<String> {
    let status: &[&str] = &["status", "--porcelain=v1", "-z", "--untracked-files=all"];
    repo_files(env, lane, &[status], true).await.iter().map(|full| shown(env, full)).collect()
}

/// `_commits`: short hashes of the commits since `since` (epoch seconds, 0 = all) that
/// touch the lane, newest first; merges left out.
pub async fn lane_commits(env: &Env, lane: &[String], since: f64) -> Vec<String> {
    let since_arg = format!("--since=@{}", since as i64);
    let mut args = vec!["log", "--no-merges", "--name-only", "-z", "--format=%x01%h"];
    if since != 0.0 {
        args.push(&since_arg);
    }
    let mut hashes: Vec<String> = Vec::new();
    for top in tops(env, lane).await {
        let Some(out) = git(Path::new(&top), &args).await.filter(|o| !o.is_empty()) else { continue };
        let prefix = top.trim_end_matches('/');
        for chunk in String::from_utf8_lossy(&out).split('\x01').skip(1) {
            let flat = chunk.replace('\0', "\n");
            let tokens: Vec<&str> = flat.split('\n').filter(|t| !t.trim().is_empty()).collect();
            let Some((head, names)) = tokens.split_first() else { continue };
            let head = head.trim().to_string();
            if names.iter().any(|n| covers(env, lane, &format!("{prefix}/{}", n.trim()))) && !hashes.contains(&head) {
                hashes.push(head);
            }
        }
    }
    hashes
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    mod walled {
        use crate::sandbox::walls::{fixtures::policy, level::Level, wrapper};
        use std::path::Path;

        fn argv() -> Vec<String> {
            [vec!["git".to_string()], super::super::git_argv(Path::new("/sbx/work/repo"), &["status", "--porcelain=v1"])].concat()
        }

        #[test]
        fn git_for_a_sandbox_folder_is_wrapped() {
            let argv = argv();
            // After "git": the -C folder sits one later than in git's own argv.
            let at = super::super::ROOT_AT;
            assert_eq!(argv[at..at + 2], ["-C", "/sbx/work/repo"]);
            assert!(argv.contains(&"core.fsmonitor=false".to_string()), "the repo's fsmonitor never runs on a lane status");
            let w = wrapper::wrapped_for(Path::new("ducky"), &argv, "chat-1", &Level::Native("test"), |_| Ok(policy())).unwrap().expect("wrapped");
            assert_eq!(w.args[..2], ["sandbox-exec", "--"]);
            assert_eq!(w.args[2..], argv[..]);
        }

        #[test]
        fn git_for_a_project_folder_is_not() {
            assert_eq!(wrapper::wrapped_for(Path::new("ducky"), &argv(), "", &Level::Native("test"), |_| Ok(policy())), Ok(None));
            let cmd = wrapper::command("git", &argv()[1..], &std::env::temp_dir()).unwrap();
            assert_eq!(cmd.get_program(), "git");
        }

        #[test]
        fn the_dash_c_folder_is_a_host_path_the_box_maps() {
            let argv = super::super::git_argv(Path::new("/sbx/work/repo"), &["status"]);
            let at = super::super::ROOT_AT;
            assert_eq!((argv[at - 1].as_str(), argv[at].as_str()), ("-C", "/sbx/work/repo"));
        }
    }

    fn run(root: &Path, args: &[&str]) -> bool {
        let env = [("GIT_AUTHOR_NAME", "T"), ("GIT_AUTHOR_EMAIL", "t@example.invalid"), ("GIT_COMMITTER_NAME", "T"), ("GIT_COMMITTER_EMAIL", "t@example.invalid")];
        Command::new("git").arg("-C").arg(root).args(args).envs(env).output().is_ok_and(|o| o.status.success())
    }

    #[test]
    fn a_lanes_dirty_files_and_commits_come_from_its_repo() {
        let root = std::env::temp_dir().join(format!("ducky-lane-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();
        if !run(&root, &["init", "-q"]) {
            return; // no git on this PC
        }
        let root = super::super::paths::real_path(&root);
        fs::write(root.join("pkg/a.txt"), "one\n").unwrap();
        fs::write(root.join("other/b.txt"), "two\n").unwrap();
        assert!(run(&root, &["add", "pkg/a.txt"]) && run(&root, &["commit", "-q", "-m", "mine"]));
        assert!(run(&root, &["add", "other/b.txt"]) && run(&root, &["commit", "-q", "-m", "theirs"]));
        fs::write(root.join("pkg/a.txt"), "changed\n").unwrap();
        fs::write(root.join("pkg/new.txt"), "new\n").unwrap();
        fs::write(root.join("other/c.txt"), "not mine\n").unwrap();
        let env = Env::new([root.to_string_lossy().into_owned()], "");
        let lane = vec!["pkg/**".to_string()];
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (mut dirty, commits) = rt.block_on(async { (lane_dirty_files(&env, &lane).await, lane_commits(&env, &lane, 0.0).await) });
        dirty.sort();
        assert_eq!(dirty, ["pkg/a.txt", "pkg/new.txt"]);
        assert_eq!(commits.len(), 1, "{commits:?}");
        // An hour from now: nothing yet. (git reads a far-future `@epoch`, such as 2100, as no date.)
        let later = rt.block_on(lane_commits(&env, &lane, crate::store::now() + 3600.0));
        assert!(later.is_empty());
        let outside = Env::new(Vec::<String>::new(), "");
        assert!(rt.block_on(lane_dirty_files(&outside, &lane)).is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
