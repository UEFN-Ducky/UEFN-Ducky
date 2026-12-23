//! `workspace_search`, `workspace_find` and `workspace_tree` (`tools/core/workspace_code.py`).
//!
//! In a git work tree they ask git (`git grep`, `git ls-files`), so results stay what git
//! gives; elsewhere, and when git can't run, they walk the folder. Each call returns what
//! it has after 20 s. Everything here blocks: it runs inside spawn_blocking.
#![allow(clippy::disallowed_methods)] // every function here runs inside spawn_blocking

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::{answer, arg_bool, arg_int, arg_str, tool_json, Access};
use crate::files::ignore::IgnorePolicy;
use crate::files::paths::normcase;

/// Never walked into: VCS internals, dependencies, build output, UEFN's heavy folders.
const SKIP_DIRS: [&str; 22] = [
    ".git", ".hg", ".svn", "node_modules", "__pycache__", ".venv", "venv", ".tox", ".pytest_cache", ".mypy_cache", ".ruff_cache", ".cache", ".next",
    ".turbo", "dist", "build", "target", "out", ".vs", ".idea", "Saved", "Intermediate",
];
const SKIP_DIRS_MORE: [&str; 2] = ["DerivedDataCache", "Binaries"];
const BINARY_SUFFIXES: [&str; 31] = [
    ".uasset", ".umap", ".dll", ".exe", ".pdb", ".so", ".dylib", ".bin", ".zip", ".7z", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".avif", ".ico",
    ".pdf", ".fbx", ".glb", ".wav", ".mp3", ".mp4", ".ogg", ".ttf", ".otf", ".woff", ".woff2", ".pyc", ".sqlite", ".db",
];
/// A folder's search skips a file over this.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// A file named by itself is searched up to this: the read of a big file sends the agent here.
pub const NAMED_FILE_BYTES: u64 = 64 * 1024 * 1024;
pub const SEARCH_SECONDS: u64 = 20;
const LINE_CHARS: usize = 300;

fn skip_dir(name: &str) -> bool {
    SKIP_DIRS.contains(&name) || SKIP_DIRS_MORE.contains(&name)
}

fn binary(path: &str) -> bool {
    let lower = path.to_lowercase();
    BINARY_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}

fn posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn is_abs(path: &str) -> bool {
    Path::new(path).is_absolute() || (cfg!(windows) && path.len() > 2 && path.as_bytes()[1] == b':')
}

/// `os.path.normpath` of a path that is already absolute: `.` and `..` folded.
fn normpath(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `_relto`: `full` relative to `base` with / separators, "." for `base` itself, and the
/// full path when it is not under it. Lexical, as `os.path.relpath` is.
pub fn relto(full: &Path, base: &Path) -> String {
    let names = |p: &Path| normpath(p).components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>();
    let (f, b) = (names(full), names(base));
    if b.len() > f.len() || f.iter().zip(&b).any(|(x, y)| normcase(x) != normcase(y)) {
        return posix(full);
    }
    let rest = &f[b.len()..];
    if rest.is_empty() { ".".into() } else { rest.join("/") }
}

/// `_rel` with the open project: relative inside it, full elsewhere.
fn rel(full: &Path, root: &Path) -> String {
    if root.as_os_str().is_empty() { posix(full) } else { relto(full, root) }
}

thread_local! {
    static COMPILED: RefCell<HashMap<(bool, String), Regex>> = RefCell::new(HashMap::new());
}

fn cached(folder_glob: bool, pat: &str) -> Regex {
    COMPILED.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() > 256 {
            cache.clear();
        }
        cache
            .entry((folder_glob, pat.to_string()))
            .or_insert_with(|| {
                let source = if folder_glob { glob_source(pat) } else { fnmatch_source(pat) };
                Regex::new(&source).unwrap_or_else(|_| Regex::new(&format!("^{}\\z", regex::escape(pat))).expect("an escaped pattern"))
            })
            .clone()
    })
}

/// A set's body as a Rust class: `!` negates, `[` and `\` are literal.
fn class(body: &str) -> String {
    let (neg, rest) = match body.strip_prefix('!') {
        Some(rest) => ("^", rest),
        None => ("", body),
    };
    let rest = if neg.is_empty() && rest.starts_with('^') { format!("\\{rest}") } else { rest.to_string() };
    format!("[{neg}{}]", rest.replace('\\', "\\\\").replace('[', "\\[").replace("&&", "&\\&").replace("--", "-\\-").replace("~~", "~\\~"))
}

/// `_glob_regex`: a lower-case folder glob read the way git reads one.
fn glob_source(pat: &str) -> String {
    let chars: Vec<char> = pat.chars().collect();
    let at = |i: usize, s: &str| chars[i..].iter().collect::<String>().starts_with(s);
    let mut out = String::from("^");
    let mut i = 0;
    while i < chars.len() {
        if at(i, "**/") {
            out.push_str("(?:.*/)?");
            i += 3;
        } else if at(i, "/**") && i + 3 == chars.len() {
            out.push_str("(?:/.*)?");
            i += 3;
        } else if at(i, "**") {
            out.push_str(".*");
            i += 2;
        } else if chars[i] == '*' || chars[i] == '?' {
            out.push_str(if chars[i] == '*' { "[^/]*" } else { "[^/]" });
            i += 1;
        } else if let Some(end) = (chars[i] == '[').then(|| chars.iter().skip(i + 2).position(|c| *c == ']').map(|p| p + i + 2)).flatten() {
            out.push_str(&class(&chars[i + 1..end].iter().collect::<String>()));
            i = end + 1;
        } else {
            out.push_str(&regex::escape(&chars[i].to_string()));
            i += 1;
        }
    }
    out.push_str("\\z");
    out
}

/// `fnmatch.translate`: `*` crosses folders too, the whole name must match.
fn fnmatch_source(pat: &str) -> String {
    let chars: Vec<char> = pat.chars().collect();
    let mut out = String::from("(?s)^");
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '*' => {
                if !out.ends_with(".*") {
                    out.push_str(".*");
                }
            }
            '?' => out.push('.'),
            '[' => {
                let mut j = i;
                if j < chars.len() && chars[j] == '!' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == ']' {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    out.push_str("\\[");
                } else {
                    out.push_str(&class(&chars[i..j].iter().collect::<String>()));
                    i = j + 1;
                }
            }
            other => out.push_str(&regex::escape(&other.to_string())),
        }
    }
    out.push_str("\\z");
    out
}

fn fnmatchcase(name: &str, pat: &str) -> bool {
    cached(false, pat).is_match(name)
}

fn wild(pat: &str) -> bool {
    pat.contains(['*', '?', '['])
}

/// `_globs`.
fn globs(spec: &str) -> Vec<String> {
    spec.split(',').map(str::trim).filter(|g| !g.is_empty()).map(|g| g.replace('\\', "/")).collect()
}

/// `_path_matches`: a folder glob on the path, a name glob on the name, or a plain word.
pub fn path_matches(rel: &str, pattern: &str) -> bool {
    let pat = pattern.replace('\\', "/");
    let (low_rel, low_pat) = (rel.to_lowercase(), pat.to_lowercase());
    if !wild(&pat) {
        return low_rel.contains(&low_pat);
    }
    if !pat.contains('/') {
        return fnmatchcase(low_rel.rsplit('/').next().unwrap_or_default(), &low_pat);
    }
    cached(true, low_pat.trim_start_matches('/')).is_match(&low_rel)
}

/// `_folder_may_hold`: false when no glob can match a file under `rel_dir`.
fn folder_may_hold(rel_dir: &str, globs: &[String]) -> bool {
    if globs.is_empty() || rel_dir.is_empty() || rel_dir == "." || is_abs(rel_dir) || rel_dir.starts_with("..") {
        return true;
    }
    let lower = rel_dir.to_lowercase();
    let parts: Vec<&str> = lower.split('/').collect();
    for g in globs {
        let pat = g.to_lowercase();
        let pat = pat.trim_start_matches('/');
        if !pat.contains('/') || !wild(pat) {
            return true;
        }
        let folders: Vec<&str> = pat.split('/').collect();
        let folders = &folders[..folders.len() - 1];
        let mut broke = false;
        for (i, part) in parts.iter().enumerate() {
            if i >= folders.len() || (!folders[i].contains("**") && !fnmatchcase(part, folders[i])) {
                broke = true;
                break;
            }
            if folders[i].contains("**") {
                return true;
            }
        }
        if !broke {
            return true;
        }
    }
    false
}

/// One folder's `.gitignore`; `!` re-includes are skipped, so it can only hide more.
struct GitIgnore {
    folder: PathBuf,
    rules: Vec<(String, bool, bool)>,
}

impl GitIgnore {
    fn new(folder: &Path) -> GitIgnore {
        let mut rules = Vec::new();
        if let Ok(raw) = std::fs::read(folder.join(".gitignore")) {
            for line in crate::files::diff::splitlines(&String::from_utf8_lossy(&raw)) {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                    continue;
                }
                let dir_only = line.ends_with('/');
                let line = line.trim_end_matches('/');
                if !line.is_empty() {
                    rules.push((line.trim_start_matches('/').to_lowercase(), line.contains('/'), dir_only));
                }
            }
        }
        GitIgnore { folder: folder.to_path_buf(), rules }
    }

    fn ignored(&self, full: &Path, is_dir: bool) -> bool {
        let rel = relto(full, &self.folder);
        if is_abs(&rel) || rel == "." {
            return false;
        }
        let low = rel.to_lowercase();
        let name = low.rsplit('/').next().unwrap_or_default();
        self.rules.iter().any(|(pat, anchored, dir_only)| (!dir_only || is_dir) && if *anchored { cached(true, pat).is_match(&low) } else { fnmatchcase(name, pat) })
    }
}

struct TimeUp;

/// `_walk_files`: files under `start` that `globs` (relative to `base`) can match, in
/// Python's order; `take` returns false to stop.
fn walk_files(start: &Path, base: &Path, globs: &[String], policy: &IgnorePolicy, deadline: Instant, mut take: impl FnMut(PathBuf) -> bool) -> Result<Result<(), TimeUp>, String> {
    policy.require(start)?;
    if start.is_file() {
        take(start.to_path_buf());
        return Ok(Ok(()));
    }
    let mut ignores = vec![GitIgnore::new(base)];
    if normcase(&normpath(start).to_string_lossy()) != normcase(&normpath(base).to_string_lossy()) {
        ignores.push(GitIgnore::new(start));
    }
    ignores.retain(|ig| !ig.rules.is_empty());
    let mut stack = vec![start.to_path_buf()];
    while let Some(folder) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&folder) else { continue };
        let mut entries: Vec<(String, PathBuf)> = read.flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut subdirs = Vec::new();
        for (name, full) in entries {
            if Instant::now() > deadline {
                return Ok(Err(TimeUp));
            }
            if full.is_dir() {
                if skip_dir(&name) || ignores.iter().any(|ig| ig.ignored(&full, true)) || !folder_may_hold(&relto(&full, base), globs) || policy.denied(&full) {
                    continue;
                }
                subdirs.push(full);
            } else if !binary(&name) && !ignores.iter().any(|ig| ig.ignored(&full, false)) && (globs.is_empty() || globs.iter().any(|g| path_matches(&relto(&full, base), g))) && !take(full) {
                return Ok(Ok(()));
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }
    Ok(Ok(()))
}

/// What one git run gave.
struct GitRun {
    code: Option<i32>,
    stderr: String,
    read_any: bool,
    timed_out: bool,
}

/// [`super::git::SAFE_CONFIG`]: the repo's `core.fsmonitor` would run on ls-files and grep.
fn git_argv(args: &[&str]) -> Vec<String> {
    super::git::SAFE_CONFIG.iter().chain(&["--no-pager"]).chain(args).map(|a| a.to_string()).collect()
}

/// git in `cwd`, inside the walls when `cwd` is a sandbox folder (in its box for a VM
/// sandbox); Err = refused with the fix. Keep the guard until git exits (it holds the sandbox's
/// drive letters on Windows).
fn git_command(args: &[&str], cwd: &Path) -> Result<crate::sandbox::walls::wrapper::Walled<Command>, String> {
    let mut command = crate::sandbox::walls::git_command::command("git", &git_argv(args), cwd, &[])?;
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut *command, 0x0800_0000); // CREATE_NO_WINDOW
    Ok(command)
}

/// `_kill_git`: Git for Windows' cmd\git.exe is a launcher, so the whole tree goes.
fn kill_tree(pid: u32) {
    let mut kill = if cfg!(windows) { Command::new("taskkill") } else { Command::new("kill") };
    if cfg!(windows) {
        kill.args(["/T", "/F", "/PID", &pid.to_string()]);
    } else {
        kill.args(["-KILL", &pid.to_string()]);
    }
    kill.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut kill, 0x0800_0000);
    let _ = kill.status();
}

/// Run git, handing each stdout line (without its "\n") to `each` until it returns false,
/// killed at `deadline`. None when git can't start.
fn git_lines(args: &[&str], cwd: &Path, deadline: Instant, mut each: impl FnMut(&[u8]) -> bool) -> Option<GitRun> {
    // `walled` lives until this function returns, after the child is waited for.
    let mut walled = git_command(args, cwd).ok()?;
    let mut child = walled.spawn().ok()?;
    let pid = child.id();
    let mut stderr = child.stderr.take()?;
    let errors = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    let (done, wait) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        let left = deadline.saturating_duration_since(Instant::now());
        let fired = matches!(wait.recv_timeout(left), Err(mpsc::RecvTimeoutError::Timeout));
        if fired {
            kill_tree(pid);
        }
        fired
    });
    let mut read_any = false;
    let mut stopped = false;
    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
            read_any = true;
            if line.ends_with(b"\n") {
                line.pop();
            }
            if !each(&line) {
                stopped = true;
                kill_tree(pid);
                let _ = child.kill();
                break;
            }
            line.clear();
        }
    }
    let code = child.wait().ok().and_then(|status| status.code());
    let _ = done.send(());
    let timed_out = watchdog.join().unwrap_or(false) && !stopped;
    Some(GitRun { code, stderr: errors.join().unwrap_or_default(), read_any, timed_out })
}

fn git_ok(args: &[&str], cwd: &Path, timeout: Duration) -> Option<(i32, Vec<u8>)> {
    let mut out = Vec::new();
    let run = git_lines(args, cwd, Instant::now() + timeout, |line| {
        out.extend_from_slice(line);
        out.push(b'\n');
        true
    })?;
    if run.timed_out {
        return None;
    }
    Some((run.code.unwrap_or(-1), out))
}

/// `_git_scope`: (work tree root, `start` relative to it) when git can list `start`.
fn git_scope(start: &Path, policy: &IgnorePolicy) -> Option<(PathBuf, String)> {
    git_scope_in(start, policy, crate::sandbox::walls::git_command::skips_git_at)
}

/// [`git_scope`] with `skips_git` deciding a VM sandbox folder: the file walker reads its
/// mounted folder directly, git never starts there.
fn git_scope_in(start: &Path, policy: &IgnorePolicy, skips_git: impl Fn(&Path) -> bool) -> Option<(PathBuf, String)> {
    if policy.strict || skips_git(start) {
        return None;
    }
    let mut top = normpath(if start.is_dir() { start } else { start.parent()? });
    while !top.join(".git").exists() {
        top = top.parent()?.to_path_buf();
    }
    let srel = relto(start, &top);
    if is_abs(&srel) {
        return None;
    }
    let srel = if srel == "." { String::new() } else { srel };
    if !srel.is_empty() {
        if srel.to_lowercase().split('/').any(|part| part == ".git") {
            return None;
        }
        match git_ok(&["check-ignore", "-q", "--", &srel], &top, Duration::from_secs(10)) {
            Some((code, _)) if code != 0 => {}
            _ => return None,
        }
    }
    Some((top, srel))
}

/// What a search found: rows per file (line -> (text, is_match)) and hits per file, each
/// in the order Python's dicts keep, and why it stopped early.
#[derive(Default)]
struct Found {
    rows: Vec<(String, BTreeMap<i64, (String, bool)>)>,
    counts: Vec<(String, i64)>,
    note: String,
    files_searched: Option<i64>,
    timed_out: bool,
}

impl Found {
    fn row(&mut self, path: &str, line: i64, text: &str, is_match: bool) {
        let at = match self.rows.iter().position(|(p, _)| p == path) {
            Some(at) => at,
            None => {
                self.rows.push((path.to_string(), BTreeMap::new()));
                self.rows.len() - 1
            }
        };
        let rows = &mut self.rows[at].1;
        let before = rows.get(&line).is_some_and(|prev| prev.1);
        rows.insert(line, (text.chars().take(LINE_CHARS).collect(), is_match || before));
    }

    fn hit(&mut self, path: &str, n: i64) {
        match self.counts.iter_mut().find(|(p, _)| p == path) {
            Some(count) => count.1 += n,
            None => self.counts.push((path.to_string(), n)),
        }
    }

    fn total(&self) -> i64 {
        self.counts.iter().map(|c| c.1).sum()
    }
}

/// `_glob_escape`.
fn glob_escape(path: &str) -> String {
    let mut out = String::new();
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[') {
            out.push('[');
            out.push(c);
            out.push(']');
        } else {
            out.push(c);
        }
    }
    out
}

/// `_git_pathspecs`.
fn git_pathspecs(top: &Path, srel: &str, start: &Path, base: &Path, globs: &[String]) -> Vec<String> {
    let scope = vec![if srel.is_empty() { ".".to_string() } else { format!(":(literal){srel}") }];
    if globs.is_empty() || start.is_file() {
        return scope;
    }
    let base_rel = relto(base, top);
    let mut specs = Vec::new();
    for g in globs {
        let pat = g.trim_start_matches('/');
        if !wild(pat) {
            return scope;
        }
        if !pat.contains('/') {
            let prefix = if srel.is_empty() { String::new() } else { format!("{}/", glob_escape(srel)) };
            specs.push(format!(":(glob,icase){prefix}**/{pat}"));
        } else if is_abs(&base_rel) || base_rel.starts_with("..") {
            return scope;
        } else {
            let prefix = if base_rel.is_empty() || base_rel == "." { String::new() } else { format!("{}/", glob_escape(&base_rel)) };
            specs.push(format!(":(glob,icase){prefix}{pat}"));
        }
    }
    specs
}

struct Ask<'a> {
    start: &'a Path,
    base: &'a Path,
    root: &'a Path,
    globs: &'a [String],
    mode: &'a str,
    limit: i64,
    policy: &'a IgnorePolicy,
    deadline: Instant,
}

/// One `--heading` row: (line, is a match, text).
fn git_row(line: &str) -> Option<(i64, bool, &str)> {
    let digits = line.find(|c: char| !c.is_ascii_digit())?;
    if digits == 0 {
        return None;
    }
    let sep = line[digits..].chars().next()?;
    if !matches!(sep, ':' | '=' | '-') {
        return None;
    }
    Some((line[..digits].parse().ok()?, sep == ':', &line[digits + 1..]))
}

/// `_git_search`: None when git can't run it (the caller walks instead).
fn git_search(ask: &Ask, top: &Path, srel: &str, pattern: &str, regex: bool, case_sensitive: bool, context: i64) -> Option<Found> {
    let mut flags: Vec<String> = ["-I", "--untracked", "--no-color", "-n"].map(String::from).to_vec();
    if !case_sensitive {
        flags.push("-i".into());
    }
    if ask.mode == "content" {
        flags.extend(["--heading".into(), "--break".into()]);
        if context > 0 {
            flags.extend(["-C".into(), context.to_string()]);
        }
    } else {
        flags.extend(["-c".into(), "--null".into()]);
    }
    let specs = git_pathspecs(top, srel, ask.start, ask.base, ask.globs);
    let scope = normcase(&normpath(ask.start).to_string_lossy());
    let sep = std::path::MAIN_SEPARATOR;
    let syntaxes: &[&str] = if regex { &["-P", "-E"] } else { &["-F"] };
    // A Windows file's lines end in "\r\n": `$` has to match before the "\r" too.
    let perl = format!("(*ANYCRLF){pattern}");
    for syntax in syntaxes {
        let mut args: Vec<&str> = vec!["grep"];
        args.extend(flags.iter().map(String::as_str));
        args.extend([*syntax, "-e", if *syntax == "-P" { &perl } else { pattern }, "--"]);
        args.extend(specs.iter().map(String::as_str));
        let mut found = Found::default();
        let mut allowed: HashMap<String, Option<String>> = HashMap::new();
        let mut shown = |path: &str| -> Option<String> {
            allowed
                .entry(path.to_string())
                .or_insert_with(|| {
                    let full = normpath(&top.join(path));
                    let folded = normcase(&full.to_string_lossy());
                    let inside = folded == scope || folded.starts_with(&format!("{}{sep}", scope.trim_end_matches(['\\', '/'])));
                    let ok = inside && !binary(&full.to_string_lossy()) && (ask.globs.is_empty() || ask.globs.iter().any(|g| path_matches(&relto(&full, ask.base), g)));
                    (ok && !ask.policy.denied(&full)).then(|| rel(&full, ask.root))
                })
                .clone()
        };
        let (mut current, mut expect_heading): (Option<String>, bool) = (None, true);
        let run = git_lines(&args, top, ask.deadline, |raw| {
            let text = String::from_utf8_lossy(raw);
            let line = text.trim_end_matches('\n').trim_end_matches('\r');
            if ask.mode != "content" {
                let (path, count) = line.split_once('\0').unwrap_or((line, ""));
                let Some(rel) = shown(path) else { return true };
                if count.is_empty() || !count.chars().all(|c| c.is_ascii_digit()) {
                    return true;
                }
                if ask.mode == "files" && found.counts.len() as i64 >= ask.limit {
                    found.note = format!("INCOMPLETE: stopped at {} files — narrow path or glob, or raise max_results.", ask.limit);
                    return false;
                }
                found.hit(&rel, count.parse().unwrap_or(0));
                return true;
            }
            if line.is_empty() {
                expect_heading = true;
                return true;
            }
            if expect_heading {
                current = shown(line);
                expect_heading = false;
                return true;
            }
            let Some(path) = current.clone().filter(|_| line != "--") else { return true };
            let Some((n, is_match, row)) = git_row(line) else { return true };
            if is_match {
                if found.total() >= ask.limit {
                    found.note = format!("INCOMPLETE: stopped at {} matches — narrow path or glob, or raise max_results.", ask.limit);
                    return false;
                }
                found.hit(&path, 1);
            }
            found.row(&path, n, row, is_match);
            true
        })?;
        if !found.note.is_empty() {
            return Some(found);
        }
        if run.timed_out {
            found.timed_out = true;
            found.note = format!("INCOMPLETE: time limit {SEARCH_SECONDS} s, git grep was stopped — narrow path or pattern.");
            return Some(found);
        }
        match run.code {
            Some(0 | 1) => return Some(found),
            code if run.read_any => {
                found.note = format!("INCOMPLETE: git grep failed part way (exit {}) — narrow path or glob.", code.unwrap_or(-1));
                return Some(found);
            }
            _ => {}
        }
        // -P needs git built with PCRE; anything else wrong with git: walk instead.
        let lower = run.stderr.to_lowercase();
        if !(regex && *syntax == "-P" && (lower.contains("perl") || lower.contains("pcre"))) {
            return None;
        }
    }
    None
}

/// `_read_text` for a file the caller already checked: None for binary or over `limit` bytes.
fn read_text(full: &Path, limit: u64) -> Option<String> {
    if std::fs::metadata(full).ok()?.len() > limit {
        return None;
    }
    let raw = std::fs::read(full).ok()?;
    if raw[..raw.len().min(8192)].contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

/// `_walk_search`.
fn walk_search(ask: &Ask, rx: &Regex, context: i64) -> Result<Found, String> {
    let mut found = Found { files_searched: Some(0), ..Found::default() };
    let named = ask.start.is_file();
    let limit = if named { NAMED_FILE_BYTES } else { MAX_FILE_BYTES };
    let walked = walk_files(ask.start, ask.base, ask.globs, ask.policy, ask.deadline, |full| {
        if Instant::now() > ask.deadline {
            found.timed_out = true;
            return false;
        }
        if ask.policy.denied(&full) {
            return true;
        }
        let Some(text) = read_text(&full, limit) else { return true };
        found.files_searched = found.files_searched.map(|n| n + 1);
        // Line by line, as git grep does: in the whole file `^` is only its first character.
        let lines = crate::files::diff::splitlines(&text);
        if !lines.iter().any(|line| rx.is_match(line)) {
            return true;
        }
        let shown = rel(&full, ask.root);
        if ask.mode == "files" && found.counts.len() as i64 >= ask.limit {
            found.note = format!("INCOMPLETE: stopped at {} files — narrow path or glob, or raise max_results.", ask.limit);
            return false;
        }
        for (i, line) in lines.iter().enumerate() {
            if !rx.is_match(line) {
                continue;
            }
            if ask.mode == "content" && found.total() >= ask.limit {
                found.note = format!("INCOMPLETE: stopped at {} matches — narrow path or glob, or raise max_results.", ask.limit);
                break;
            }
            found.hit(&shown, 1);
            if ask.mode != "content" {
                continue;
            }
            let (from, to) = ((i as i64 - context).max(0) as usize, (i + context as usize + 1).min(lines.len()));
            for (j, row) in lines.iter().enumerate().take(to).skip(from) {
                found.row(&shown, j as i64 + 1, row, j == i);
            }
        }
        found.note.is_empty()
    })?;
    if matches!(walked, Err(TimeUp)) || found.timed_out {
        found.timed_out = true;
        found.note = format!("INCOMPLETE: time limit {SEARCH_SECONDS} s, searched {} files — narrow path or pattern.", found.files_searched.unwrap_or(0));
    }
    if named && found.files_searched == Some(0) && found.note.is_empty() {
        found.note = format!("INCOMPLETE: {} was not searched: it is not text, or over 64 MB.", rel(ask.start, ask.root));
    }
    Ok(found)
}

/// `_time_limit`.
fn time_limit(out: &mut Map<String, Value>, searched: Option<i64>) {
    out.insert("truncated".into(), json!(true));
    out.insert("reason".into(), json!(format!("time limit {SEARCH_SECONDS} s")));
    if let Some(searched) = searched {
        out.insert("searched_files".into(), json!(searched));
    }
    out.insert("hint".into(), json!("narrow path or pattern"));
}

/// `_plural`.
fn plural(n: i64, word: &str) -> String {
    let ending = if n == 1 { "" } else if word.ends_with("ch") { "es" } else { "s" };
    format!("{n} {word}{ending}")
}

/// `_search_output`.
fn search_output(found: &Found, mode: &str, context: i64, json_out: bool, pretty: bool, under: &str) -> String {
    let (total, nfiles) = (found.total(), found.counts.len() as i64);
    if json_out {
        let mut out = Map::new();
        out.insert("complete".into(), json!(found.note.is_empty()));
        if !found.note.is_empty() {
            out.insert("note".into(), json!(found.note));
        }
        if let Some(searched) = found.files_searched {
            out.insert("files_searched".into(), json!(searched));
        }
        if found.timed_out {
            time_limit(&mut out, found.files_searched);
        }
        if mode == "content" {
            let mut matches = Vec::new();
            for (path, rows) in &found.rows {
                for (n, (text, is_match)) in rows {
                    if !is_match {
                        continue;
                    }
                    let mut hit = Map::new();
                    hit.insert("path".into(), json!(path));
                    hit.insert("line".into(), json!(n));
                    hit.insert("text".into(), json!(text));
                    if context > 0 {
                        hit.insert("before".into(), json!(((n - context)..*n).filter_map(|k| rows.get(&k).map(|r| r.0.clone())).collect::<Vec<_>>()));
                        hit.insert("after".into(), json!(((n + 1)..(n + 1 + context)).filter_map(|k| rows.get(&k).map(|r| r.0.clone())).collect::<Vec<_>>()));
                    }
                    matches.push(Value::Object(hit));
                }
            }
            out.insert("matches".into(), Value::Array(matches));
        } else if mode == "files" {
            out.insert("files".into(), json!(found.counts.iter().map(|(p, c)| json!({"path": p, "hits": c})).collect::<Vec<_>>()));
        }
        out.insert("total_hits".into(), json!(total));
        out.insert("files_with_hits".into(), json!(nfiles));
        return tool_json(&Value::Object(out), pretty);
    }
    let what = if total > 0 { format!("{} in {}", plural(total, "match"), plural(nfiles, "file")) } else { "no matches".into() };
    let searched = found.files_searched.map(|n| format!(" ({n} files searched)")).unwrap_or_default();
    let mut head = if found.note.is_empty() { format!("complete: {what}{searched}") } else { format!("{} Found so far: {what}.", found.note) };
    if !under.is_empty() {
        head.push_str(&format!(" Paths are relative to {under}/"));
    }
    let prefix = format!("{under}/");
    let show = |path: &str| -> String { if !under.is_empty() && path.starts_with(&prefix) { path[prefix.len()..].to_string() } else { path.to_string() } };
    let mut lines = vec![head];
    if mode == "files" {
        lines.extend(found.counts.iter().map(|(p, c)| format!("{}  {c}", show(p))));
    } else if mode == "content" {
        for (path, rows) in &found.rows {
            let mut prev: Option<i64> = None;
            for (n, (text, is_match)) in rows {
                if context > 0 && prev.is_some_and(|p| *n != p + 1) {
                    lines.push("--".into());
                }
                lines.push(if *is_match { format!("{}:{n}: {text}", show(path)) } else { format!("{}-{n}- {text}", show(path)) });
                prev = Some(*n);
            }
        }
    }
    lines.join("\n")
}

/// `_match_base`: what a folder glob is relative to. A path that isn't there is an error:
/// "no matches" would read as an answer.
fn match_base(start: &Path, root: &Path) -> Result<PathBuf, String> {
    if !start.exists() {
        return Err(format!("No such file or folder: {}", rel(start, root)));
    }
    if !root.as_os_str().is_empty() && !is_abs(&relto(start, root)) {
        return Ok(root.to_path_buf());
    }
    Ok(if start.is_dir() { start.to_path_buf() } else { start.parent().unwrap_or(start).to_path_buf() })
}

fn clamp(value: i64, default: i64, low: i64, high: i64) -> i64 {
    (if value == 0 { default } else { value }).clamp(low, high)
}

fn search(access: &Access, args: &Value) -> Result<String, String> {
    let pattern = arg_str(args, "pattern");
    if pattern.trim().is_empty() {
        return Err("pattern is required".into());
    }
    let mode = Some(arg_str(args, "output_mode")).filter(|m| !m.is_empty()).unwrap_or_else(|| "content".into()).trim().to_lowercase();
    if !matches!(mode.as_str(), "content" | "files" | "count") {
        return Err("output_mode is \"content\", \"files\" or \"count\"".into());
    }
    let (regex, case_sensitive) = (arg_bool(args, "regex"), arg_bool(args, "case_sensitive"));
    let source = if regex { pattern.clone() } else { regex::escape(&pattern) };
    // ponytail: Rust's regex has no lookaround or backreferences; git grep -P still runs
    // them in a repo, and only the folder walk refuses them.
    let rx = regex::RegexBuilder::new(&source)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|err| format!("Not a valid regular expression: {err}. Pass regex=false to search the plain text."));
    let root = access.resolve(".")?;
    let path = arg_str(args, "path");
    let start = access.resolve(if path.is_empty() { "." } else { &path })?;
    let base = match_base(&start, &root)?;
    let globs = globs(&arg_str(args, "glob"));
    let context = arg_int(args, "context")?.clamp(0, 10);
    let limit = clamp(arg_int(args, "max_results")?, 100, 1, 1000);
    let policy = &access.writer.ignore;
    policy.require(&start)?;
    let ask = Ask { start: &start, base: &base, root: &root, globs: &globs, mode: &mode, limit, policy, deadline: Instant::now() + Duration::from_secs(SEARCH_SECONDS) };
    let found = match git_scope(&start, policy).and_then(|(top, srel)| git_search(&ask, &top, &srel, &pattern, regex, case_sensitive, context)) {
        Some(found) => found,
        None => walk_search(&ask, &rx?, context)?,
    };
    let json_out = arg_str(args, "format").trim().to_lowercase() == "json";
    // Outside the open project every path is full: name the folder once, not on every line.
    let shown = rel(&start, &root);
    let under = if !is_abs(&shown) {
        String::new()
    } else if start.is_dir() {
        shown
    } else {
        shown.rsplit_once('/').map(|(dir, _)| dir.to_string()).unwrap_or_default()
    };
    let text = search_output(&found, &mode, context, json_out, arg_bool(args, "pretty"), under.trim_end_matches('/'));
    Ok(if json_out { text } else { super::spill::inline_or_spill("workspace_search", text, super::read::INLINE_RESULT_CHARS) })
}

/// `_git_list`: tracked and untracked, not-ignored files under `start`, or None outside git.
fn git_list(start: &Path, policy: &IgnorePolicy, deadline: Instant) -> Option<Vec<PathBuf>> {
    let (top, srel) = git_scope(start, policy)?;
    let spec = if srel.is_empty() { ".".to_string() } else { format!(":(literal){srel}") };
    let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(100));
    let (code, out) = git_ok(&["ls-files", "-co", "--exclude-standard", "-z", "--", &spec], &top, left)?;
    if code != 0 {
        return None;
    }
    let text = String::from_utf8_lossy(&out);
    let mut names: Vec<&str> = text.trim_end_matches('\n').split('\0').filter(|n| !n.is_empty()).collect();
    names.sort_unstable();
    names.dedup();
    Some(names.into_iter().map(|n| normpath(&top.join(n))).collect())
}

fn find(access: &Access, args: &Value) -> Result<String, String> {
    let root = access.resolve(".")?;
    let path = arg_str(args, "path");
    let start = access.resolve(if path.is_empty() { "." } else { &path })?;
    let base = match_base(&start, &root)?;
    let limit = clamp(arg_int(args, "max_results")?, 200, 1, 2000);
    let pat = { let p = arg_str(args, "pattern"); if p.is_empty() { "*".to_string() } else { p } };
    let policy = &access.writer.ignore;
    policy.require(&start)?;
    let deadline = Instant::now() + Duration::from_secs(SEARCH_SECONDS);
    let (mut found, mut note, mut seen, mut timed_out): (Vec<String>, String, Option<i64>, bool) = (Vec::new(), String::new(), None, false);
    let take = |full: &Path, found: &mut Vec<String>, note: &mut String| -> bool {
        if policy.denied(full) {
            return true;
        }
        if found.len() as i64 >= limit {
            *note = format!("INCOMPLETE: stopped at {limit} files — narrow path or pattern, or raise max_results.");
            return false;
        }
        found.push(rel(full, &root));
        true
    };
    if let Some(listed) = git_list(&start, policy, deadline) {
        for full in listed {
            if Instant::now() > deadline {
                timed_out = true;
                break;
            }
            if binary(&full.to_string_lossy()) || !path_matches(&relto(&full, &base), &pat) || !full.is_file() {
                continue;
            }
            if !take(&full, &mut found, &mut note) {
                break;
            }
        }
    } else {
        let mut count = 0;
        let walked = walk_files(&start, &base, std::slice::from_ref(&pat), policy, deadline, |full| {
            count += 1;
            take(&full, &mut found, &mut note)
        })?;
        seen = Some(count);
        timed_out = matches!(walked, Err(TimeUp));
    }
    if timed_out {
        note = format!("INCOMPLETE: time limit {SEARCH_SECONDS} s — narrow path or pattern.");
    }
    let mut out = Map::new();
    out.insert("complete".into(), json!(note.is_empty()));
    if !note.is_empty() {
        out.insert("note".into(), json!(note));
    }
    if timed_out {
        time_limit(&mut out, seen);
    }
    let count = found.len();
    out.insert("files".into(), json!(found));
    out.insert("count".into(), json!(count));
    Ok(tool_json(&Value::Object(out), arg_bool(args, "pretty")))
}

fn tree(access: &Access, args: &Value) -> Result<String, String> {
    let path = Some(arg_str(args, "path")).filter(|p| !p.is_empty()).unwrap_or_else(|| ".".into());
    let start = access.resolve(&path)?;
    if !start.is_dir() {
        return Err(format!("Not a folder: {path}"));
    }
    let depth = clamp(arg_int(args, "depth")?, 3, 1, 8);
    let limit = clamp(arg_int(args, "max_entries")?, 400, 10, 3000) as usize;
    let policy = &access.writer.ignore;
    let mut rows: Vec<String> = Vec::new();
    let mut truncated = false;
    fn walk(folder: &Path, level: i64, depth: i64, limit: usize, policy: &IgnorePolicy, rows: &mut Vec<String>, truncated: &mut bool) {
        let Ok(read) = std::fs::read_dir(folder) else { return };
        let mut names: Vec<(bool, String)> = read.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).map(|n| (folder.join(&n).is_dir(), n)).collect();
        names.sort_by_key(|(is_dir, n)| (!is_dir, n.to_lowercase()));
        for (is_dir, name) in names {
            if rows.len() >= limit {
                *truncated = true;
                return;
            }
            let full = folder.join(&name);
            if policy.denied(&full) {
                continue;
            }
            let pad = "  ".repeat(level as usize);
            if is_dir {
                if skip_dir(&name) {
                    continue;
                }
                if level + 1 >= depth {
                    let count = std::fs::read_dir(&full).map(|r| r.flatten().filter(|e| !policy.denied(&e.path())).count()).unwrap_or(0);
                    rows.push(format!("{pad}{name}/ ({count} entries)"));
                } else {
                    rows.push(format!("{pad}{name}/"));
                    walk(&full, level + 1, depth, limit, policy, rows, truncated);
                }
            } else if !binary(&name) || level == 0 {
                rows.push(format!("{pad}{name}"));
            }
        }
    }
    walk(&start, 0, depth, limit, policy, &mut rows, &mut truncated);
    let mut out = Map::new();
    out.insert("path".into(), json!(rel(&start, access.root())));
    out.insert("tree".into(), json!(rows.join("\n")));
    if truncated {
        out.insert("truncated".into(), json!(format!("Stopped at {limit} entries: list a subfolder or lower depth.")));
    }
    Ok(tool_json(&Value::Object(out), arg_bool(args, "pretty")))
}

async fn blocking(tool: &'static str, identity: Value, args: Value, work: fn(&Access, &Value) -> Result<String, String>) -> Value {
    let out = match Access::of(&identity).await {
        Ok(access) => tokio::task::spawn_blocking(move || work(&access, &args)).await.unwrap_or_else(|e| Err(e.to_string())),
        Err(err) => Err(err),
    };
    answer(tool, out)
}

pub async fn workspace_search(args: Value, identity: Value) -> Value {
    blocking("workspace_search", identity, args, search).await
}

pub async fn workspace_find(args: Value, identity: Value) -> Value {
    blocking("workspace_find", identity, args, find).await
}

pub async fn workspace_tree(args: Value, identity: Value) -> Value {
    blocking("workspace_tree", identity, args, tree).await
}

#[cfg(test)]
mod tests {
    use super::*;

    mod walled {
        use crate::sandbox::walls::{fixtures::policy, level::Level, wrapper};
        use std::path::Path;

        fn argv() -> Vec<String> {
            [vec!["git".to_string()], super::super::git_argv(&["ls-files", "-z"])].concat()
        }

        #[test]
        fn git_for_a_sandbox_folder_is_wrapped() {
            let argv = argv();
            let w = wrapper::wrapped_for(Path::new("ducky"), &argv, "chat-1", &Level::Native("test"), |_| Ok(policy())).unwrap().expect("wrapped");
            assert_eq!(w.args[..2], ["sandbox-exec", "--"]);
            assert_eq!(w.args[2..], argv[..]);
        }

        #[test]
        fn git_for_a_project_folder_is_not() {
            assert_eq!(wrapper::wrapped_for(Path::new("ducky"), &argv(), "", &Level::Native("test"), |_| Ok(policy())), Ok(None));
            let cmd = super::super::git_command(&["ls-files"], &std::env::temp_dir()).unwrap();
            assert_eq!(cmd.get_program(), "git");
        }

        #[test]
        fn search_in_a_vm_sandbox_uses_the_file_walker() {
            let top = std::env::temp_dir().join(format!("ducky-search-vm-{}", std::process::id()));
            std::fs::create_dir_all(top.join(".git")).unwrap();
            let policy = crate::files::ignore::IgnorePolicy::default();
            assert_eq!(super::super::git_scope_in(&top, &policy, |_| true), None, "a VM sandbox folder never starts git");
            let (found, rel) = super::super::git_scope_in(&top, &policy, |_| false).expect("a repo elsewhere keeps git");
            assert_eq!((found.file_name(), rel.as_str()), (top.file_name(), ""));
            let _ = std::fs::remove_dir_all(&top);
        }
    }

    fn ask<'a>(start: &'a Path, top: &'a Path, policy: &'a IgnorePolicy) -> Ask<'a> {
        Ask { start, base: top, root: top, globs: &[], mode: "content", limit: 10, policy, deadline: Instant::now() + Duration::from_secs(SEARCH_SECONDS) }
    }

    #[test]
    fn a_file_named_by_itself_is_searched_whatever_a_folder_skips() {
        let top = std::env::temp_dir().join(format!("ducky-search-named-{}", std::process::id()));
        std::fs::create_dir_all(&top).unwrap();
        let (log, asset, policy) = (top.join("big.log"), top.join("a.uasset"), IgnorePolicy::default());
        std::fs::write(&log, format!("{}needle\n", "filler line\n".repeat(200_000))).unwrap();
        std::fs::write(&asset, b"needle\0").unwrap();
        assert!(std::fs::metadata(&log).unwrap().len() > MAX_FILE_BYTES);
        let look = |start: &Path| walk_search(&ask(start, &top, &policy), &Regex::new("^needle").unwrap(), 0).unwrap();
        let found = look(&log);
        assert_eq!((found.rows[0].1.keys().copied().collect::<Vec<_>>(), found.note.as_str()), (vec![200_001], ""));
        assert_eq!(look(&asset).note, "INCOMPLETE: a.uasset was not searched: it is not text, or over 64 MB.");
        assert_eq!((look(&top).total(), look(&top).files_searched), (0, Some(0)), "a folder's search skips both");
        let _ = std::fs::remove_dir_all(&top);
    }

    /// The lines a pattern finds in a file with Windows line ends, by the folder walk and by git
    /// (None without git on this PC).
    fn lines_found(name: &str, pattern: &str) -> (Vec<i64>, Option<Vec<i64>>) {
        let top = std::env::temp_dir().join(format!("ducky-search-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&top).unwrap();
        std::fs::write(top.join("a.verse"), "using { /Verse.org }\r\nmy_device := class:\r\n    Health:int = 3\r\n").unwrap();
        let policy = IgnorePolicy::default();
        let ask = ask(&top, &top, &policy);
        let lines = |found: Found| -> Vec<i64> { found.rows.iter().flat_map(|(_, rows)| rows.keys().copied()).collect() };
        let walked = lines(walk_search(&ask, &Regex::new(pattern).unwrap(), 0).unwrap());
        let has_git = Command::new("git").args(["init", "-q"]).current_dir(&top).status().is_ok();
        let git = has_git.then(|| lines(git_search(&ask, &top, "", pattern, true, true, 0).expect("git grep runs")));
        let _ = std::fs::remove_dir_all(&top);
        (walked, git)
    }

    #[test]
    fn line_starts_and_ends_match_on_every_line() {
        for (name, pattern, lines) in [("start", "^my_device", vec![2]), ("end", "class:$", vec![2]), ("both", r"^\s+Health:int = \d$", vec![3]), ("none", "^device", vec![])] {
            let (walked, git) = lines_found(name, pattern);
            assert_eq!(walked, lines, "the folder walk, {pattern}");
            assert_eq!(git.unwrap_or_else(|| lines.clone()), lines, "git grep, {pattern}");
        }
    }

    #[test]
    fn folder_globs_read_as_git_reads_them() {
        assert!(path_matches("src/a.py", "src/**/*.py"));
        assert!(path_matches("src/x/y/a.py", "src/**/*.py"));
        assert!(!path_matches("lib/a.py", "src/**/*.py"));
        assert!(path_matches("deep/dir/a.PY", "*.py"));
        assert!(path_matches("src/mcp_server.rs", "src/**/mcp*"));
        assert!(path_matches("a/server/b.txt", "server"));
        assert!(path_matches("src/a1.py", "src/a[0-9].py"));
        assert!(!path_matches("src/ab.py", "src/a[!b].py"));
    }

    #[test]
    fn fnmatch_star_crosses_folders_and_sets_work() {
        assert!(fnmatchcase("a/b.py", "*.py"));
        assert!(fnmatchcase("x", "[!y]"));
        assert!(!fnmatchcase("y", "[!y]"));
        assert!(fnmatchcase("[", "["));
    }

    #[test]
    fn a_folder_no_glob_reaches_is_skipped() {
        let globs = vec!["src/**/*.py".to_string()];
        assert!(folder_may_hold("src", &globs));
        assert!(folder_may_hold("src/deep", &globs));
        assert!(!folder_may_hold("docs", &globs));
        assert!(folder_may_hold("docs", &["*.py".to_string()]));
    }

    #[test]
    fn grep_rows_and_output_read_as_python_wrote_them() {
        assert_eq!(git_row("12:hit"), Some((12, true, "hit")));
        assert_eq!(git_row("3-ctx: x"), Some((3, false, "ctx: x")));
        assert_eq!(git_row("--"), None);
        let mut found = Found::default();
        found.row("a.py", 1, "before", false);
        found.hit("a.py", 1);
        found.row("a.py", 2, "match", true);
        found.row("a.py", 5, "far", true);
        found.hit("a.py", 1);
        assert_eq!(search_output(&found, "content", 1, false, false, ""), "complete: 2 matches in 1 file\na.py-1- before\na.py:2: match\n--\na.py:5: far");
        assert_eq!(search_output(&found, "files", 0, false, false, ""), "complete: 2 matches in 1 file\na.py  2");
        assert_eq!(plural(1, "match"), "1 match");
    }

    #[test]
    fn a_path_that_is_not_there_is_an_error() {
        let root = std::env::temp_dir();
        assert_eq!(match_base(&root.join("no-such-folder").join("a.py"), &root), Err("No such file or folder: no-such-folder/a.py".into()));
        assert_eq!(match_base(&root, &root), Ok(root.clone()));
    }

    #[test]
    fn relto_is_lexical() {
        let base = std::env::temp_dir().join("p");
        assert_eq!(relto(&base.join("a").join("b.txt"), &base), "a/b.txt");
        assert_eq!(relto(&base, &base), ".");
        assert_eq!(glob_escape("a[1]*"), "a[[]1][*]");
    }
}
