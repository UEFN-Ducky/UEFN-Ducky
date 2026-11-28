//! The tick gate (`tick_gate.check_tick`): a group member can't complete a plan step while
//! its lane's changed plugin files fail the static plugin checks. No lane (the lead, a solo
//! chat) always passes, and uncommitted files never refuse on their own. The lane's work is
//! its unpushed commits (or the last commit without an upstream), its uncommitted files,
//! and every file under a lane folder that isn't in git (a plugin draft).
//!
//! The checks themselves (hidden characters, the `backend/*.py` import scan, the
//! `plugin.json` rules and refs) run in the plugin host
//! ([`crate::plugins::panel_methods::tick_plugin_checks`]), on the lane's files that sit in
//! a plugin; a lane with none never asks it. A host that can't answer refuses the tick.

use std::future::Future;
use std::path::{Path, PathBuf};

use super::lane_git::{bases, covers, repo_files, toplevel};
use super::lanes::Env;

pub const MAX_SHOWN: usize = 20;
const MAX_WALK: usize = 5000;
const SKIP_DIRS: [&str; 5] = [".git", "node_modules", "__pycache__", ".venv", "vendor"];

/// What the gate says about one tick.
#[derive(Debug, PartialEq, Eq)]
pub enum Tick {
    Pass,
    /// The refusal text, as Python words it.
    Refuse(String),
}

/// `_changed_files`: full paths of the lane's work, git first, then loose drafts.
#[allow(clippy::disallowed_methods)]
async fn changed_files(env: &Env, lane: &[String]) -> Vec<String> {
    let committed: [&[&str]; 2] = [&["diff", "--name-only", "-z", "@{u}...HEAD"], &["show", "--name-only", "-z", "--format=", "HEAD"]];
    let status: &[&str] = &["status", "--porcelain=v1", "-z", "--untracked-files=all"];
    let mut out = repo_files(env, lane, &committed, false).await;
    out.extend(repo_files(env, lane, &[status], true).await);
    let mut loose = 0usize; // across every base, as Python's one list
    for base in bases(env, lane) {
        if !base.is_dir() || toplevel(base.clone()).await.is_some() {
            continue;
        }
        let mut stack = vec![base];
        while let Some(dir) = stack.pop().filter(|_| loose < MAX_WALK) {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if !SKIP_DIRS.contains(&entry.file_name().to_string_lossy().as_ref()) {
                        stack.push(path);
                    }
                } else {
                    let full = path.to_string_lossy().replace('\\', "/");
                    if covers(env, lane, &full) {
                        out.push(full);
                        loose += 1;
                    }
                }
            }
        }
    }
    let mut seen = Vec::new();
    for full in out {
        if !seen.contains(&full) {
            seen.push(full);
        }
    }
    seen
}

#[allow(clippy::disallowed_methods)]
fn in_a_plugin(path: &Path) -> bool {
    path.ancestors().skip(1).any(|dir| dir.join("plugin.json").is_file())
}

/// `check_tick` with the plugin host's checks as `checks` (the probe stands one in).
pub async fn check_with<F, Fut>(env: &Env, lane: Option<&[String]>, checks: F) -> Tick
where
    F: FnOnce(Vec<PathBuf>) -> Fut,
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    let Some(lane) = lane.filter(|l| !l.is_empty()) else { return Tick::Pass };
    let files: Vec<PathBuf> = changed_files(env, lane).await.into_iter().map(PathBuf::from).filter(|p| in_a_plugin(p)).collect();
    if files.is_empty() {
        return Tick::Pass;
    }
    let mut issues: Vec<String> = Vec::new();
    match checks(files).await {
        Ok(lines) => lines.into_iter().for_each(|line| if !issues.contains(&line) { issues.push(line) }),
        Err(err) => return Tick::Refuse(format!("Can't tick: the plugin checks on your files could not run ({err}). Try the tick again in a moment.")),
    }
    if issues.is_empty() {
        return Tick::Pass;
    }
    let more = if issues.len() > MAX_SHOWN { format!(" …and {} more.", issues.len() - MAX_SHOWN) } else { String::new() };
    let shown: Vec<&str> = issues.iter().take(MAX_SHOWN).map(String::as_str).collect();
    Tick::Refuse(format!("Can't tick: plugin checks failed on your files:\n- {}{more}", shown.join("\n- ")))
}

/// `check_tick`: may a member with this lane (None or empty: no lane) complete a step now?
pub async fn check_tick(env: &Env, lane: Option<&[String]>) -> Tick {
    check_with(env, lane, |files| async move { crate::plugins::panel_methods::tick_plugin_checks(&files).await }).await
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    #[test]
    fn only_plugin_files_go_to_the_checks_and_their_lines_refuse() {
        let root = super::super::paths::real_path(&std::env::temp_dir().join(format!("ducky-tick-gate-{}", std::process::id())));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("plug/backend")).unwrap();
        fs::write(root.join("plug/plugin.json"), "{}").unwrap();
        fs::write(root.join("plug/backend/main.py"), "x = 1\n").unwrap();
        fs::write(root.join("notes.md"), "x\n").unwrap();
        let env = Env::new([root.to_string_lossy().into_owned()], "");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let asked: Mutex<Vec<PathBuf>> = Mutex::default();
        let lane = |globs: &[&str]| globs.iter().map(|g| g.to_string()).collect::<Vec<_>>();
        let gate = |globs: &[&str], answer: Result<Vec<String>, String>| {
            rt.block_on(check_with(&env, Some(&lane(globs)), |files| {
                asked.lock().unwrap().extend(files);
                async move { answer }
            }))
        };
        assert_eq!(gate(&["notes.md"], Err("never asked".into())), Tick::Pass); // not in a plugin
        assert!(asked.lock().unwrap().is_empty());
        assert_eq!(gate(&["plug/backend/**"], Ok(vec![])), Tick::Pass);
        assert_eq!(*asked.lock().unwrap(), [root.join("plug/backend/main.py").to_string_lossy().replace('\\', "/")].map(PathBuf::from));
        let lines: Vec<String> = (0..22).map(|n| format!("backend/main.py:{n}: bad")).collect();
        let Tick::Refuse(text) = gate(&["plug/**"], Ok(lines)) else { panic!("refused") };
        assert!(text.starts_with("Can't tick: plugin checks failed on your files:\n- backend/main.py:0: bad\n- "));
        assert!(text.ends_with("backend/main.py:19: bad …and 2 more."));
        let Tick::Refuse(down) = gate(&["plug/**"], Err("plugins are not running".into())) else { panic!("an error never passes") };
        assert!(down.contains("plugins are not running"));
        assert_eq!(rt.block_on(check_with(&env, None, |_| async { Err("never asked".to_string()) })), Tick::Pass);
        assert_eq!(rt.block_on(check_with(&env, Some(&[]), |_| async { Err("never asked".to_string()) })), Tick::Pass);
        let _ = fs::remove_dir_all(&root);
    }
}
