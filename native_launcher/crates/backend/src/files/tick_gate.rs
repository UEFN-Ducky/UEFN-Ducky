//! The tick gate (`tick_gate.check_tick`): a group member can't complete a plan step while
//! its lane's changed plugin files fail the static plugin checks. No lane (the lead, a solo
//! chat) always passes, and uncommitted files never refuse on their own. The lane's work is
//! its unpushed commits (or the last commit without an upstream), its uncommitted files,
//! and every file under a lane folder that isn't in git (a plugin draft).
//!
//! ponytail: the hidden-character rule runs here; a plugin's `backend/*.py` (Python's AST
//! scan) or its `plugin.json` (the manifest rules) answers [`Tick::Python`], so the caller
//! asks Python's gate for that tick. Port `plugin_lint._Backend` and `manifest_data_errors`
//! to drop it.

use std::path::{Path, PathBuf};

use super::diff::splitlines;
use super::lane_git::{bases, covers, repo_files, toplevel};
use super::lanes::Env;

pub const MAX_SHOWN: usize = 20;
const MAX_WALK: usize = 5000;
const SKIP_DIRS: [&str; 5] = [".git", "node_modules", "__pycache__", ".venv", "vendor"];
const TEXT_SUFFIXES: [&str; 13] = [".py", ".js", ".mjs", ".ts", ".tsx", ".html", ".htm", ".css", ".json", ".md", ".toml", ".yml", ".yaml"];

/// What the gate says about one tick.
#[derive(Debug, PartialEq, Eq)]
pub enum Tick {
    Pass,
    /// The refusal text, as Python words it.
    Refuse(String),
    /// Checks only Python has: send this tick to Python's gate.
    Python,
}

/// Zero-width, bidi-control and other invisible characters that change how code reads.
fn hidden(c: char) -> bool {
    matches!(c as u32, 0x200B..=0x200F | 0x202A..=0x202E | 0x2066..=0x2069 | 0x00AD | 0x2060 | 0xFEFF)
}

fn suffix(path: &Path) -> String {
    path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default()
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
fn plugin_root(path: &Path) -> Option<PathBuf> {
    path.ancestors().skip(1).find(|dir| dir.join("plugin.json").is_file()).map(Path::to_path_buf)
}

/// `_file_issues` without the backend scan (the caller sends those files to Python).
#[allow(clippy::disallowed_methods)]
fn file_issues(rel: &str, path: &Path) -> Vec<String> {
    if !TEXT_SUFFIXES.contains(&suffix(path).as_str()) || !path.is_file() {
        return Vec::new();
    }
    let Ok(text) = std::fs::read(path).map(String::from_utf8) else { return Vec::new() };
    let Ok(text) = text else { return Vec::new() };
    let mut issues = Vec::new();
    for (n, line) in splitlines(&text).iter().enumerate() {
        let mut found: Vec<String> = line.chars().enumerate().filter(|&(i, c)| hidden(c) && !(n == 0 && i == 0)).map(|(_, c)| format!("U+{:04X}", c as u32)).collect();
        found.sort();
        found.dedup();
        if !found.is_empty() {
            issues.push(format!("{rel}:{}: hidden character {}; delete it (it changes how the code reads).", n + 1, found.join(", ")));
        }
    }
    issues
}

/// `check_tick`: may a member with this lane (None or empty: no lane) complete a step now?
pub async fn check_tick(env: &Env, lane: Option<&[String]>) -> Tick {
    let Some(lane) = lane.filter(|l| !l.is_empty()) else { return Tick::Pass };
    let mut issues: Vec<String> = Vec::new();
    for full in changed_files(env, lane).await {
        let path = PathBuf::from(&full);
        let Some(root) = plugin_root(&path) else { continue };
        let rel = path.strip_prefix(&root).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_default();
        let manifest = path.file_name().is_some_and(|n| n == "plugin.json") && path.parent() == Some(root.as_path());
        if manifest || (suffix(&path) == ".py" && rel.starts_with("backend/") && path.is_file()) {
            return Tick::Python;
        }
        for issue in file_issues(&rel, &path) {
            if !issues.contains(&issue) {
                issues.push(issue);
            }
        }
    }
    if issues.is_empty() {
        return Tick::Pass;
    }
    let more = if issues.len() > MAX_SHOWN { format!(" …and {} more.", issues.len() - MAX_SHOWN) } else { String::new() };
    let shown: Vec<&str> = issues.iter().take(MAX_SHOWN).map(String::as_str).collect();
    Tick::Refuse(format!("Can't tick: plugin checks failed on your files:\n- {}{more}", shown.join("\n- ")))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_plugin_draft_with_a_hidden_character_refuses_and_backend_python_goes_to_python() {
        let root = super::super::paths::real_path(&std::env::temp_dir().join(format!("ducky-tick-gate-{}", std::process::id())));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("plug/ui")).unwrap();
        fs::write(root.join("plug/plugin.json"), "{}").unwrap();
        fs::write(root.join("plug/ui/app.js"), "\u{FEFF}ok\nlet a\u{200B} = 1;\n").unwrap();
        fs::write(root.join("notes.md"), "x\u{200B}\n").unwrap();
        let env = Env::new([root.to_string_lossy().into_owned()], "");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let gate = |lane: &[&str]| rt.block_on(check_tick(&env, Some(&lane.iter().map(|g| g.to_string()).collect::<Vec<_>>())));
        assert_eq!(gate(&["plug/ui/**"]), Tick::Refuse("Can't tick: plugin checks failed on your files:\n- ui/app.js:2: hidden character U+200B; delete it (it changes how the code reads).".into()));
        assert_eq!(gate(&["notes.md"]), Tick::Pass); // not in a plugin
        assert_eq!(gate(&["plug/**"]), Tick::Python); // its plugin.json
        assert_eq!(rt.block_on(check_tick(&env, None)), Tick::Pass);
        assert_eq!(rt.block_on(check_tick(&env, Some(&[]))), Tick::Pass);
        fs::create_dir_all(root.join("plug/backend")).unwrap();
        fs::write(root.join("plug/backend/main.py"), "x = 1\n").unwrap();
        assert_eq!(gate(&["plug/backend/**"]), Tick::Python);
        let _ = fs::remove_dir_all(&root);
    }
}
