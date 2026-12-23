//! An agent's git commit never takes another live chat's files
//! (`frontend/ui_web/terminal/commit_guard.py`).
//!
//! Before an agent's command with `git commit` runs, the files it would commit (staged, plus
//! what a `git add` or `commit -a` in the same command takes) are looked up by their last
//! writer; a file another live chat wrote refuses the command. [`warn`] is softer: a vague
//! message or a commit across more than [`MAX_PACKAGES`] packages still runs, with a note.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

/// Ends the refusal: the agent means to commit the other chat's work (a lead integrating).
pub const OVERRIDE: &str = "ducky:commit-others";
pub const MAX_PACKAGES: usize = 3;

static SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&&|\|\||[;|\n]").expect("split"));
static GENERIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(general|misc(ellaneous)?|various)\b.*\b(fix(es)?|changes|improvements|updates|tweaks)\b",
        r"|^\s*(improvements|fixes|updates|changes|wip)\s*\.?\s*$",
    ))
    .expect("generic")
});
static ALL_SHORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-[a-zA-Z]*a[a-zA-Z]*$").expect("-a"));
static M_SHORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-[a-zA-Z]*m$").expect("-m"));

/// Python's `shlex.split(text)` (posix): quotes removed, `\` escapes outside single quotes.
/// `None` for an unclosed quote or a trailing escape.
pub fn shlex_posix(text: &str) -> Option<Vec<String>> {
    let (mut out, mut word, mut started) = (Vec::new(), String::new(), false);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\r' | '\n' => {
                if started {
                    out.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        other => word.push(other),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            next @ ('"' | '\\') => word.push(next),
                            next => {
                                word.push('\\');
                                word.push(next);
                            }
                        },
                        other => word.push(other),
                    }
                }
            }
            '\\' => {
                started = true;
                word.push(chars.next()?);
            }
            other => {
                started = true;
                word.push(other);
            }
        }
    }
    if started {
        out.push(word);
    }
    Some(out)
}

fn words(segment: &str) -> Vec<String> {
    shlex_posix(segment).unwrap_or_else(|| segment.split_whitespace().map(str::to_string).collect())
}

/// `os.path.normcase(os.path.normpath(path))`.
pub fn key(path: &Path) -> String {
    let mut parts: Vec<Component> = Vec::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if matches!(parts.last(), Some(Component::Normal(_))) => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined: PathBuf = parts.iter().collect();
    let text = joined.to_string_lossy().into_owned();
    if cfg!(windows) { text.replace('/', "\\").to_lowercase() } else { text }
}

/// (subcommand, its args, the folder it runs in) for a `git ...` segment.
fn git_call(words: &[String], cwd: &Path) -> (String, Vec<String>, PathBuf) {
    let program = words.first().map(|first| first.rsplit(['/', '\\']).next().unwrap_or_default().to_lowercase());
    if !matches!(program.as_deref(), Some("git" | "git.exe")) {
        return (String::new(), Vec::new(), cwd.to_path_buf());
    }
    let (mut rest, mut cwd) = (&words[1..], cwd.to_path_buf());
    while rest.len() > 1 && rest[0] == "-C" {
        cwd = cwd.join(&rest[1]);
        rest = &rest[2..];
    }
    match rest.split_first() {
        Some((sub, args)) => (sub.clone(), args.to_vec(), cwd),
        None => (String::new(), Vec::new(), cwd),
    }
}

/// A Git Bash path (`/c/Users/...`) as Windows reads it; other paths unchanged.
fn native(path: &str) -> PathBuf {
    let b = path.as_bytes();
    if cfg!(windows) && b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
        return PathBuf::from(format!("{}:/{}", (b[1] as char).to_ascii_uppercase(), &path[3..]));
    }
    PathBuf::from(path)
}

/// The folder a `git worktree add` or `git clone` in `args` creates, relative to `cwd`.
fn new_checkout(sub: &str, args: &[String], cwd: &Path) -> Option<PathBuf> {
    let valued = ["-b", "-B", "--reason", "--branch", "-o", "--origin", "--depth", "-c", "--config", "--reference", "--separate-git-dir", "-u", "--upload-pack", "-j", "--jobs", "--filter"];
    let positional = |from: &[String]| {
        let (mut out, mut skip) = (Vec::new(), false);
        for arg in from {
            if skip {
                skip = false;
            } else if valued.contains(&arg.as_str()) {
                skip = true;
            } else if !arg.starts_with('-') {
                out.push(arg.clone());
            }
        }
        out
    };
    let target = match sub {
        "worktree" if args.first().is_some_and(|a| a == "add") => positional(&args[1..]).into_iter().next()?,
        "clone" => {
            let rest = positional(args);
            match rest.get(1) {
                Some(dir) => dir.clone(),
                None => rest.first()?.trim_end_matches(['/', '\\']).rsplit(['/', '\\', ':']).next()?.trim_end_matches(".git").to_string(),
            }
        }
        _ => return None,
    };
    Some(cwd.join(native(&target)))
}

/// Why `command` would make a checkout outside Ducky's sandboxes ('' when it doesn't): agents
/// left worktrees and clones beside the person's repos. `cd` in the same command is followed.
pub fn scratch_refusal(command: &str, cwd: &Path, sandboxes: &Path) -> String {
    scratch_refusal_on(command, cwd, cwd, sandboxes)
}

/// `seen` (the shell's folder as it names it) and `real` (the same folder on the PC) with
/// the trailing parts they share removed: a walled Windows shell's `E:\work` and the
/// sandbox's real `...\work` give (`E:\`, the sandbox folder).
fn alias(seen: &Path, real: &Path) -> (PathBuf, PathBuf) {
    let (mut seen, mut real) = (seen.to_path_buf(), real.to_path_buf());
    while seen.file_name().is_some() && seen.file_name() == real.file_name() {
        seen.pop();
        real.pop();
    }
    (seen, real)
}

/// [`scratch_refusal`] for a shell that names its folder `seen` where the PC has `real`
/// (a walled terminal on Windows runs on its sandbox's drive letter).
pub fn scratch_refusal_on(command: &str, seen: &Path, real: &Path, sandboxes: &Path) -> String {
    let (letter, folder) = alias(seen, real);
    let on_the_pc = |path: PathBuf| match (seen != real).then(|| key(&path)).and_then(|path| path.strip_prefix(&key(&letter)).map(str::to_string)) {
        Some(rest) => folder.join(rest.trim_start_matches(['/', '\\'])),
        None => path,
    };
    let mut here = real.to_path_buf();
    for segment in SPLIT.split(command) {
        let w = words(segment.trim());
        if w.first().is_some_and(|c| c == "cd" || c == "Set-Location" || c == "pushd") {
            // `cd -- dir`, `Set-Location -LiteralPath dir`: the folder is the first word that is no option.
            if let Some(dir) = w.iter().skip(1).find(|word| !word.starts_with('-')) {
                here = on_the_pc(here.join(native(dir)));
            }
            continue;
        }
        let (sub, args, at) = git_call(&w, &here);
        let Some(target) = new_checkout(&sub, &args, &at).map(&on_the_pc) else { continue };
        let (target_key, base) = (key(&target), key(sandboxes));
        if !target_key.strip_prefix(&base).is_some_and(|rest| rest.starts_with(['/', '\\'])) {
            return format!(
                "Refused: `git {sub}` here makes a checkout at {} outside this chat's sandbox, and scratch never goes in the person's folders. Use sandbox_worktree (a worktree of one of their repos) or sandbox_clone instead: both land under {}.",
                target.display(),
                sandboxes.display()
            );
        }
    }
    String::new()
}

/// Where [`git_argv`] puts the `-C` folder: a PC path the VM box maps to its own.
const ROOT_AT: usize = 1;

fn git_argv(cwd: &Path, args: &[&str]) -> Vec<String> {
    ["-C".to_string(), cwd.to_string_lossy().into_owned()].into_iter().chain(args.iter().map(|a| a.to_string())).collect()
}

/// `git -C <cwd> <args>`'s output; '' when git fails, is missing, takes over 10 s, or is
/// refused because `cwd` is a sandbox folder with no walls (inside the walls otherwise).
async fn git(cwd: &Path, args: &[&str]) -> String {
    let (argv, at) = (git_argv(cwd, args), cwd.to_path_buf());
    let Ok(Ok(mut command)) = tokio::task::spawn_blocking(move || crate::sandbox::walls::git_command::tokio_command("git", &argv, &at, &[ROOT_AT])).await else {
        return String::new();
    };
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    match tokio::time::timeout(Duration::from_secs(10), command.output()).await {
        Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => String::new(),
    }
}

/// `fnmatch` with `*` and `?` (case folded on Windows as `key` folds).
/// ponytail: no `[...]` sets; a `git add` spec with one is matched literally.
fn glob(name: &str, pattern: &str) -> bool {
    let (name, pattern): (Vec<char>, Vec<char>) = (name.chars().collect(), pattern.chars().collect());
    let (mut n, mut p, mut star, mut mark) = (0, 0, None, 0);
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            n += 1;
            p += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            mark = n;
            p += 1;
        } else if let Some(at) = star {
            p = at + 1;
            mark += 1;
            n = mark;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// (repo top, files relative to it) the command's `git commit` would take; ('', []) when none.
pub async fn to_commit(command: &str, cwd: &Path) -> (String, Vec<String>) {
    let (mut commits, mut adds, mut everything, mut tracked) = (false, Vec::<String>::new(), false, false);
    let mut cwd = cwd.to_path_buf();
    let mut here: Option<PathBuf> = None;
    for segment in SPLIT.split(command) {
        let words = words(segment.trim());
        if words.len() > 1 && (words[0] == "cd" || words[0] == "Set-Location") {
            cwd = cwd.join(&words[1]);
            continue;
        }
        let (sub, args, at) = git_call(&words, &cwd);
        if sub == "add" {
            here = Some(at.clone());
            everything |= args.iter().any(|a| a == "-A" || a == "--all");
            tracked |= args.iter().any(|a| a == "-u" || a == "--update");
            adds.extend(args.iter().filter(|a| !a.starts_with('-')).map(|spec| key(&at.join(spec))));
        } else if sub == "commit" {
            commits = true;
            here = Some(at);
            tracked |= args.iter().any(|a| a == "-a" || a == "--all" || ALL_SHORT.is_match(a));
        }
    }
    if !commits {
        return (String::new(), Vec::new());
    }
    let top = git(here.as_deref().unwrap_or(&cwd), &["rev-parse", "--show-toplevel"]).await.trim().to_string();
    if top.is_empty() {
        return (String::new(), Vec::new());
    }
    let top_path = PathBuf::from(&top);
    let mut files: BTreeSet<String> = git(&top_path, &["diff", "--cached", "--name-only", "-z"]).await.split('\0').filter(|f| !f.is_empty()).map(str::to_string).collect();
    if everything || tracked || !adds.is_empty() {
        let sep = std::path::MAIN_SEPARATOR;
        for (flag, all_of_them) in [("-m", everything || tracked), ("-o", everything)] {
            for rel in git(&top_path, &["ls-files", flag, "--exclude-standard", "-z"]).await.split('\0').filter(|f| !f.is_empty()) {
                let full = key(&top_path.join(rel));
                let taken = all_of_them
                    || adds.iter().any(|a| full == *a || full.starts_with(&format!("{}{sep}", a.trim_end_matches(['\\', '/']))) || glob(&full, a));
                if taken {
                    files.insert(rel.to_string());
                }
            }
        }
    }
    (top, files.into_iter().collect())
}

/// The `-m` / `--message` texts of the command's `git commit`.
pub fn messages(command: &str) -> Vec<String> {
    let mut found = Vec::new();
    for segment in SPLIT.split(command) {
        let (sub, args, _) = git_call(&words(segment.trim()), Path::new(""));
        if sub != "commit" {
            continue;
        }
        for (i, arg) in args.iter().enumerate() {
            let next = args.get(i + 1);
            if (arg == "-m" || arg == "--message") && next.is_some() {
                found.push(next.cloned().unwrap_or_default());
            } else if let Some(text) = arg.strip_prefix("--message=") {
                found.push(text.to_string());
            } else if M_SHORT.is_match(arg) && next.is_some() {
                found.push(next.cloned().unwrap_or_default()); // -am "msg"
            } else if arg.len() > 2 && arg.starts_with("-m") {
                found.push(arg[2..].to_string());
            }
        }
    }
    found
}

/// The top-level packages under `ducky_app/` the files touch.
pub fn packages(files: &[String]) -> Vec<String> {
    let mut found = BTreeSet::new();
    for rel in files {
        let parts: Vec<&str> = rel.split(['/', '\\']).collect();
        let Some(at) = parts.iter().position(|part| *part == "ducky_app") else { continue };
        let under = &parts[at + 1..];
        let strip = |text: String| text.strip_suffix(".py").map(str::to_string).unwrap_or(text);
        if under.len() >= 2 && (under[0] == "backend" || under[0] == "frontend") {
            found.insert(strip(under[..2].join("/")));
        } else if let Some(first) = under.first() {
            found.insert(strip(first.to_string()));
        }
    }
    found.into_iter().collect()
}

/// '' for a commit that names its one change, else a note for the agent (it still runs).
pub fn warn_on(command: &str, conv_id: &str, files: &[String]) -> String {
    if conv_id.is_empty() || !command.contains("commit") {
        return String::new();
    }
    let mut notes = Vec::new();
    if messages(command).iter().any(|message| GENERIC.is_match(message)) {
        notes.push("commit_guard: name the one change this commit makes (not 'general fixes').".to_string());
    }
    let spread = packages(files);
    if spread.len() > MAX_PACKAGES {
        notes.push(format!(
            "commit_guard: this commit spans {} packages ({}); commit each change on its own so it can be reverted alone.",
            spread.len(),
            spread.join(", ")
        ));
    }
    notes.join(" ")
}

pub async fn warn(command: &str, cwd: &Path, conv_id: &str) -> String {
    if conv_id.is_empty() || !command.contains("commit") {
        return String::new();
    }
    let files = to_commit(command, cwd).await.1;
    warn_on(command, conv_id, &files)
}

/// The refusal for files another live chat wrote ('' when there are none).
/// `theirs`: "rel (name, chat 12345678)" per file.
pub fn refusal(theirs: &[String]) -> String {
    if theirs.is_empty() {
        return String::new();
    }
    let more = if theirs.len() > 8 { format!(" and {} more", theirs.len() - 8) } else { String::new() };
    format!(
        "Not run: this commit would take files another live chat wrote: {}{more}. Stage only your own files by name \
         (git add <file>; never git add -A, git add . or commit -a), unstage theirs with git restore --staged <file>, \
         and commit again. If you really mean to commit their work, add the comment `# {OVERRIDE}` to the command.",
        theirs[..theirs.len().min(8)].join("; ")
    )
}

/// '' when the command may run, else why not. `writer(path)`: (chat id, ducky name) of the
/// file's last journaled writer; `live(chat)`: that chat runs or is not archived.
pub async fn check(command: &str, cwd: &Path, conv_id: &str, writer: impl Fn(&str) -> (String, String), live: impl Fn(&str) -> bool) -> String {
    let (top, files) = guarded_files(command, cwd, conv_id).await;
    refuse_theirs(&top, &files, conv_id, writer, live)
}

/// What [`check`] looks up: the commit's (repo top, files), ('', []) when nothing is guarded
/// (no chat, no commit, or the override).
pub async fn guarded_files(command: &str, cwd: &Path, conv_id: &str) -> (String, Vec<String>) {
    if conv_id.is_empty() || command.contains(OVERRIDE) || !command.contains("commit") {
        return (String::new(), Vec::new());
    }
    to_commit(command, cwd).await
}

/// The full path [`check`] asks `writer` about.
pub fn full_path(top: &str, rel: &str) -> String {
    Path::new(top).join(rel).to_string_lossy().into_owned()
}

/// [`check`] once the files are known. A file with no known writer (the person's own, or
/// written outside Ducky) and the asking chat's own files never refuse.
pub fn refuse_theirs(top: &str, files: &[String], conv_id: &str, writer: impl Fn(&str) -> (String, String), live: impl Fn(&str) -> bool) -> String {
    if conv_id.is_empty() {
        return String::new();
    }
    let mut theirs = Vec::new();
    for rel in files {
        let (who, name) = writer(&full_path(top, rel));
        if !who.is_empty() && who != conv_id && live(&who) {
            let name = if name.is_empty() { "another chat".to_string() } else { name };
            theirs.push(format!("{rel} ({name}, chat {})", who.chars().take(8).collect::<String>()));
        }
    }
    refusal(&theirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    mod walled {
        use crate::sandbox::walls::{fixtures::policy, level::Level, wrapper};
        use std::path::Path;

        fn argv() -> Vec<String> {
            [vec!["git".to_string()], super::super::git_argv(Path::new("/sbx/work/repo"), &["diff", "--cached", "--name-only", "-z"])].concat()
        }

        #[test]
        fn git_for_a_sandbox_folder_is_wrapped() {
            let argv = argv();
            assert_eq!(argv[1..3], ["-C", "/sbx/work/repo"]);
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

    #[test]
    fn shlex_reads_quotes_and_escapes_as_python() {
        assert_eq!(shlex_posix(r#"git commit -m "a \"b\" c" 'd e' f\ g"#).unwrap(), ["git", "commit", "-m", "a \"b\" c", "d e", "f g"]);
        assert_eq!(shlex_posix("a ''").unwrap(), ["a", ""]);
        assert_eq!(shlex_posix("a 'b"), None);
        assert_eq!(words("a 'b"), ["a", "'b"]);
    }

    #[test]
    fn the_commit_messages_are_found_in_every_spelling() {
        let found = messages(r#"git add x && git commit -m "one" --message=two -am three -mfour; git -C r commit -m five"#);
        assert_eq!(found, ["one", "two", "three", "four", "five"]);
        assert!(messages("git status -m x").is_empty());
    }

    #[test]
    fn a_vague_or_sprawling_commit_gets_a_note() {
        assert_eq!(warn_on("git commit -m 'Fix the login retry'", "c1", &[]), "");
        assert!(warn_on("git commit -m 'General fixes and improvements'", "c1", &[]).contains("name the one change"));
        assert!(warn_on("git commit -m wip", "c1", &[]).contains("name the one change"));
        assert_eq!(warn_on("git commit -m wip", "", &[]), "");
        let files: Vec<String> = ["ducky_app/backend/a/x.py", "ducky_app/frontend/ui_web/y.py", "ducky_app/backend/tools/z.py", "ducky_app/tests/t.py", "ducky_app/frontend/x.py"]
            .map(str::to_string)
            .into();
        assert_eq!(packages(&files), ["backend/a", "backend/tools", "frontend/ui_web", "frontend/x", "tests"]);
        assert!(warn_on("git commit -m 'Add x'", "c1", &files).contains("spans 5 packages"));
    }

    #[test]
    fn checkouts_outside_the_sandbox_are_refused() {
        let sb = std::env::temp_dir().join("ducky-sb");
        let repo = std::env::temp_dir().join("GitHub").join("Repo");
        for bad in [
            "git worktree add ../ducky-test",
            "git worktree add -b x ../ducky-rel origin/main",
            "cd .. && git clone https://github.com/a/b.git",
            "git -C .. clone https://github.com/a/b.git copy",
        ] {
            assert!(scratch_refusal(bad, &repo, &sb).starts_with("Refused: `git "), "{bad}");
        }
        let inside = sb.join("chat-1").join("work").join("wt");
        assert_eq!(scratch_refusal(&format!("git worktree add \"{}\" HEAD", inside.display()), &repo, &sb), "");
        assert!(!scratch_refusal(&format!("git worktree add \"{}2/x\"", sb.display()), &repo, &sb).is_empty());
        for fine in ["git worktree list", "git worktree remove ../x", "git status && git log", "git clone"] {
            assert_eq!(scratch_refusal(fine, &repo, &sb), "", "{fine}");
        }
        // As sandbox_run sends it to a reused shell: back to work first, then the command.
        let work = sb.join("chat-1").join("work").to_string_lossy().replace('\\', "/");
        let clone = "git clone -q --depth 1 https://github.com/a/b.git copy";
        assert_eq!(scratch_refusal(&format!("cd -- '{work}' && {clone}"), &repo, &sb), "");
        assert_eq!(scratch_refusal(&format!("Set-Location -LiteralPath '{work}'; {clone}"), &repo, &sb), "");
        assert!(!scratch_refusal(&format!("cd -- .. && {clone}"), &repo, &sb).is_empty());
        if cfg!(windows) {
            // A walled terminal on Windows: the sandbox is a drive letter, `work` its folder.
            let (seen, real) = (Path::new(r"E:\work"), sb.join("chat-1").join("work"));
            for fine in [clone.to_string(), format!("cd -- 'E:/work' && {clone}"), "git clone https://github.com/a/b.git E:/work/sub/copy".to_string(), format!("cd -- '{work}' && {clone}")] {
                assert_eq!(scratch_refusal_on(&fine, seen, &real, &sb), "", "{fine}");
            }
            for bad in [format!("cd -- 'D:/Repos' && {clone}"), "git clone https://github.com/a/b.git C:/Users/x/copy".to_string(), format!("cd -- .. && cd .. && cd .. && {clone}")] {
                assert!(!scratch_refusal_on(&bad, seen, &real, &sb).is_empty(), "{bad}");
            }
        }
        if cfg!(windows) {
            assert_eq!(native("/c/Users/x"), PathBuf::from("C:/Users/x"));
        }
    }

    #[test]
    fn globs_and_keys_match_as_fnmatch_and_normpath() {
        assert!(glob("a/b/c.py", "a/*.py") && glob("x1", "x?") && !glob("x12", "x?") && glob("", "*"));
        assert_eq!(key(Path::new("a/./b/../c")), if cfg!(windows) { "a\\c" } else { "a/c" });
    }

    #[test]
    fn the_refusal_names_up_to_eight_files_and_the_override() {
        assert_eq!(refusal(&[]), "");
        let many: Vec<String> = (0..10).map(|n| format!("f{n} (x, chat 1234abcd)")).collect();
        let said = refusal(&many);
        assert!(said.starts_with("Not run: this commit would take files another live chat wrote: f0 (x, chat 1234abcd); "));
        assert!(said.contains("f7 (x, chat 1234abcd) and 2 more.") && said.contains(OVERRIDE) && !said.contains("f8 "));
    }

    #[tokio::test]
    async fn no_commit_or_the_override_never_looks() {
        let mine = |_: &str| ("other-chat-id".to_string(), "Other".to_string());
        assert_eq!(check("git status", Path::new("."), "me", mine, |_| true).await, "");
        assert_eq!(check(&format!("git commit -am x # {OVERRIDE}"), Path::new("."), "me", mine, |_| true).await, "");
        assert_eq!(check("git commit -m x", Path::new("."), "", mine, |_| true).await, "");
    }

    #[test]
    fn only_another_live_chats_file_refuses_and_is_named() {
        let files: Vec<String> = ["mine.rs", "theirs.rs", "persons.rs", "old.rs"].map(str::to_string).into();
        let writer = |full: &str| -> (String, String) {
            let name = Path::new(full).file_name().and_then(|n| n.to_str()).unwrap_or_default();
            match name {
                "mine.rs" => ("me-chat".into(), "Me".into()),
                "theirs.rs" => ("other-chat-1234".into(), "Verse ducky".into()),
                "old.rs" => ("gone-chat".into(), "Old".into()),
                _ => (String::new(), String::new()), // the person's own edit: no journaled writer
            }
        };
        let live = |chat: &str| chat == "other-chat-1234";
        let said = refuse_theirs("/repo", &files, "me-chat", writer, live);
        assert!(said.starts_with("Not run: this commit would take files another live chat wrote: theirs.rs (Verse ducky, chat other-ch)."), "{said}");
        assert!(!said.contains("mine.rs") && !said.contains("persons.rs") && !said.contains("old.rs"), "{said}");
        // Its own files, the person's and a finished chat's: never refused.
        let some: Vec<String> = ["mine.rs", "persons.rs", "old.rs"].map(str::to_string).into();
        assert_eq!(refuse_theirs("/repo", &some, "me-chat", writer, live), "");
        // The other chat committing: its own file is fine, the first chat's is refused.
        assert!(refuse_theirs("/repo", &files, "other-chat-1234", writer, |_| true).contains("mine.rs (Me, chat me-chat)"));
        assert_eq!(full_path("/repo", "a/b.rs"), Path::new("/repo").join("a/b.rs").to_string_lossy());
    }
}
