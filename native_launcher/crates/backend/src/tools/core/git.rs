//! `workspace_git` (`tools/core/workspace_code.py`): read-only git in a project. Anything
//! that changes the repo stays in the shell, where it asks first.

use std::time::Duration;

use serde_json::{json, Map, Value};

use super::{answer, arg_bool, tool_json, Access};
use crate::store::pyjson::pystr;

const GIT_OUTPUT_CHARS: usize = 60_000;
const GIT_SECONDS: u64 = 30;

/// Sorted, as the refusal lists them.
const READ_COMMANDS: [&str; 12] = ["blame", "branch", "describe", "diff", "grep", "log", "ls-files", "rev-parse", "shortlog", "show", "status", "tag"];
/// Writes a file, runs a program, or reads a file outside the repo.
const BLOCKED_ARGS: [&str; 9] = ["--output", "--open-files-in-pager", "--ext-diff", "--textconv", "--show-signature", "--exec", "--no-index", "--contents", "-c"];

/// Config a repo can't override for Ducky's own git reads: `.git/config` is a file agents may
/// write, and git runs the programs it names on a read (`core.fsmonitor` on status, ls-files
/// and grep; `gpg.program` when `log.showSignature` is on).
pub const SAFE_CONFIG: [&str; 6] = ["-c", "core.quotepath=off", "-c", "core.fsmonitor=false", "-c", "log.showSignature=false"];

/// Per command: never an external diff helper (`diff.external`, a `.gitattributes` diff
/// driver) or textconv filter, which git runs on these by default.
fn no_helpers(cmd: &str) -> &'static [&'static str] {
    match cmd {
        "diff" | "show" | "log" => &["--no-ext-diff", "--no-textconv"],
        "blame" | "grep" => &["--no-textconv"],
        _ => &[],
    }
}

/// A repo whose config names a filter program: git runs `filter.<x>.clean` on a status or a
/// diff of a changed file, and no flag turns that off, so such a repo is read in the shell.
const FILTER_KEYS: &str = r"^filter\..*\.(clean|smudge|process)$";
const FILTERED: &str = "this repo's git config names filter programs (filter.*.clean / smudge / process), which git would run on this read. Use your shell for it (it asks first).";
/// branch / tag only list: these flags (or a bare name) would create, move or delete one.
const LIST_ONLY_FLAGS: [&str; 22] = [
    "-a", "--all", "-r", "--remotes", "-v", "-vv", "--verbose", "--list", "-l", "--show-current", "--merged", "--no-merged", "--contains",
    "--no-contains", "--points-at", "--sort", "-n", "--format", "--column", "--no-column", "--color", "--no-color",
];
const VALUE_FLAGS: [&str; 7] = ["--contains", "--no-contains", "--merged", "--no-merged", "--points-at", "--sort", "--format"];

/// `_git_args_refused`: why these arguments are not a read, or "".
pub fn args_refused(command: &str, args: &[String]) -> String {
    for arg in args {
        let name = arg.split('=').next().unwrap_or_default();
        // git takes any unambiguous abbreviation of a long option (--open-files, --out=...).
        let blocked = BLOCKED_ARGS.iter().any(|flag| name == *flag || (flag.starts_with("--") && name.len() > 2 && flag.starts_with(name)));
        if blocked || arg.starts_with("-O") {
            return format!("{arg} is not allowed here");
        }
    }
    if command == "branch" || command == "tag" {
        let mut expects_value = false;
        for arg in args {
            if expects_value {
                expects_value = false;
                continue;
            }
            let flag = arg.split('=').next().unwrap_or_default();
            if VALUE_FLAGS.contains(&flag) {
                expects_value = !arg.contains('=');
                continue;
            }
            if !LIST_ONLY_FLAGS.contains(&flag) {
                return format!("git {command} {arg} would change the repo: only listing is allowed here");
            }
        }
    }
    String::new()
}

/// git's argv after the program: [`SAFE_CONFIG`] `--no-pager <cmd>` [`no_helpers`] `<args>`.
fn git_argv(cmd: &str, args: &[String]) -> Vec<String> {
    let mut argv: Vec<String> = SAFE_CONFIG.iter().chain(&["--no-pager", cmd]).chain(no_helpers(cmd)).map(|a| a.to_string()).collect();
    argv.extend(args.iter().cloned());
    argv
}

/// Positions in [`git_argv`] holding an absolute PC path (an agent's pathspec): a VM sandbox's
/// box maps them to its own paths. The folder itself is the `cwd`, never an argument.
/// ponytail: `--opt=<path>` forms stay as written.
fn host_paths(git_args: &[String]) -> Vec<usize> {
    git_args.iter().enumerate().skip(4).filter(|(_, a)| std::path::Path::new(a.as_str()).is_absolute()).map(|(i, _)| i).collect()
}

/// Whether `args[at]` is text git looks for, no file: what follows log's `-S`, `-G`, `--grep` and
/// the like, or grep's `-e`; without `-e` or `-f`, grep's first argument that is no option.
/// `std::process` would read as a file's hidden stream (`.env::$DATA`), which is refused.
fn is_search_text(cmd: &str, args: &[String], at: usize) -> bool {
    let short = |arg: &str, flag: char| arg.starts_with('-') && !arg.starts_with("--") && arg.contains(flag);
    let before = at.checked_sub(1).map_or("", |i| args[i].as_str());
    match cmd {
        "grep" if args.iter().any(|a| short(a, 'e') || short(a, 'f')) => short(before, 'e') && before.ends_with('e'),
        "grep" => args.iter().position(|a| !a.starts_with('-')) == Some(at),
        "log" | "show" | "diff" | "shortlog" => ["-S", "-G", "--grep", "--author", "--committer"].contains(&before),
        _ => false,
    }
}

/// The file an argument names: `<rev>:<path>`'s path, else the argument itself when it is no
/// option. A drive letter (`C:`) is no revision.
fn named_path(arg: &str) -> Option<String> {
    if arg.starts_with('-') || arg.is_empty() {
        return None;
    }
    let path = match arg.split_once(':') {
        Some((rev, path)) if rev.len() > 1 => path,
        _ => arg,
    };
    let path = path.trim_start_matches("./");
    (!path.is_empty()).then(|| path.to_string())
}

/// Python's `s[:n]` on characters.
fn chars(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i])
}

/// Git runs inside a sandbox's walls there, which hold Ducky's own tools, never the PC's Git.
const NO_SANDBOX_GIT: &str = "Git isn't set up for sandboxes on this PC yet: call sandbox_setup(runtime='git') once, then try again.";

/// The walls' helper answered instead of git: it has no such program (`walls::helper`).
fn no_git_in_the_walls(code: i32, err: &str) -> bool {
    code == 125 && err.starts_with("sandbox walls: can't start") && err.contains("not found")
}

async fn git(access: Access, args: Value) -> Result<String, String> {
    // Git objects, history and external diff helpers bypass path rules.
    if access.strict() {
        return Err("AI_FILE_PROTECTION: git is blocked in strict protection mode.".into());
    }
    let cmd = args.get("command").map(pystr).unwrap_or_default().trim().to_lowercase();
    if !READ_COMMANDS.contains(&cmd.as_str()) {
        let shown = if cmd.is_empty() { "(none)" } else { &cmd };
        return Err(format!(
            "git {shown} is not a read: allowed are {}. Use your shell for commits, pushes and other changes (they ask first).",
            READ_COMMANDS.join(", ")
        ));
    }
    let argv: Vec<String> = args.get("args").and_then(Value::as_array).map(|items| items.iter().map(pystr).collect()).unwrap_or_default();
    let refused = args_refused(&cmd, &argv);
    if !refused.is_empty() {
        return Err(refused);
    }
    let path = args.get("path").filter(|v| crate::store::pyjson::truthy(v)).map(pystr).unwrap_or_else(|| ".".into());
    let git_args = git_argv(&cmd, &argv);
    // In a sandbox folder the walled code owns .git/config and the hooks: git runs inside the
    // walls there (a VM sandbox's in its box), or not at all (the fix is the answer).
    let cmd_name = cmd.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        let cwd = access.resolve(&path)?;
        let cwd = if cwd.is_file() { cwd.parent().map(|p| p.to_path_buf()).unwrap_or(cwd) } else { cwd };
        // The AI ignore rules hold for git too: `git show HEAD:<file>` or a pathspec naming an
        // ignored file is refused as the read tools refuse it.
        let mut files = (0..argv.len()).filter(|at| !is_search_text(&cmd_name, &argv, *at)).filter_map(|at| named_path(&argv[at]));
        if let Some(named) = files.find(|rel| access.writer.ignore.denied(&cwd.join(rel))) {
            return Err(format!("AI_FILE_PROTECTION: {named} is on the AI ignore list, so git may not read it either."));
        }
        let probe: Vec<String> = SAFE_CONFIG.iter().chain(&["config", "--local", "--includes", "--get-regexp", FILTER_KEYS]).map(|a| a.to_string()).collect();
        let probe = crate::sandbox::walls::git_command::tokio_command("git", &probe, &cwd, &[])?;
        Ok::<_, String>((crate::sandbox::walls::git_command::tokio_command("git", &git_args, &cwd, &host_paths(&git_args))?, probe))
    });
    let (mut command, mut probe) = resolved.await.map_err(|e| e.to_string())??;
    probe.stdin(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    probe.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    if let Ok(Ok(found)) = tokio::time::timeout(Duration::from_secs(GIT_SECONDS), probe.output()).await {
        if !found.stdout.trim_ascii().is_empty() {
            return Err(FILTERED.into());
        }
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let output = match tokio::time::timeout(Duration::from_secs(GIT_SECONDS), command.output()).await {
        Err(_) => return Err(format!("git {cmd} took over 30 s: narrow it (a path, -n, a range).")),
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => return Err("git is not installed on this PC (or not on PATH).".into()),
        Ok(Err(err)) => return Err(err.to_string()),
        Ok(Ok(output)) => output,
    };
    let out = String::from_utf8_lossy(&output.stdout).into_owned();
    let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let code = output.status.code().unwrap_or(-1);
    if no_git_in_the_walls(code, &err) {
        return Err(NO_SANDBOX_GIT.into());
    }
    let cut = if out.chars().count() > GIT_OUTPUT_CHARS { "Output cut at 60000 characters: narrow it (a path, -n, --stat)." } else { "" };
    if args.get("format").map(pystr).unwrap_or_else(|| "text".into()).trim().to_lowercase() == "json" {
        let mut payload = Map::new();
        payload.insert("exit_code".into(), json!(code));
        payload.insert("output".into(), json!(chars(&out, GIT_OUTPUT_CHARS)));
        if !cut.is_empty() {
            payload.insert("truncated".into(), json!(cut));
        }
        if !err.is_empty() {
            payload.insert("stderr".into(), json!(chars(&err, 4000)));
        }
        return Ok(tool_json(&Value::Object(payload), arg_bool(&args, "pretty")));
    }
    let mut text = chars(&out, GIT_OUTPUT_CHARS).trim_end_matches('\n').to_string();
    if code != 0 {
        let exit = format!("exit {code}");
        text = [exit.as_str(), chars(&err, 4000), text.as_str()].iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join("\n");
    } else if text.is_empty() {
        text = "(no output)".into();
    }
    if !cut.is_empty() {
        text.push_str(&format!("\n[{cut}]"));
    }
    Ok(text)
}

pub async fn workspace_git(args: Value, identity: Value) -> Value {
    let out = match Access::of(&identity).await {
        Ok(access) => git(access, args).await,
        Err(err) => Err(err),
    };
    answer("workspace_git", out)
}

#[cfg(test)]
mod tests {
    use super::args_refused;

    #[test]
    fn git_arguments_name_the_files_the_ignore_rules_check() {
        assert_eq!(super::named_path("HEAD:secrets/.env").as_deref(), Some("secrets/.env"));
        assert_eq!(super::named_path("./notes.txt").as_deref(), Some("notes.txt"));
        assert_eq!(super::named_path("C:/repo/a.txt").as_deref(), Some("C:/repo/a.txt"), "a drive letter is no revision");
        assert_eq!(super::named_path("--stat"), None);
        assert_eq!(super::named_path("HEAD:"), None);
    }

    #[test]
    fn the_text_git_looks_for_is_no_file_but_every_path_is() {
        let files = |cmd: &str, args: &[&str]| -> Vec<String> {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            (0..args.len()).filter(|at| !super::is_search_text(cmd, &args, *at)).filter_map(|at| super::named_path(&args[at])).collect()
        };
        assert_eq!(files("grep", &["-n", "std::process::Command", "--", ".env"]), [".env"]);
        assert_eq!(files("grep", &["-n", "-e", "a::b", "-ie", "c::d", ".env"]), [".env"]);
        assert_eq!(files("grep", &["-f", ".env", "src"]), [".env", "src"], "a file of patterns is a file");
        assert_eq!(files("grep", &["-C", "2", "text", ".env"]), ["text", ".env"]);
        assert_eq!(files("log", &["-S", "a::b::c", "--grep", "x::y", "--", ".env"]), [".env"]);
        assert_eq!(files("blame", &["-S", ".env", "a.rs"]), [".env", "a.rs"], "blame's -S is a file");
        assert_eq!(files("show", &["HEAD:.env"]), [".env"]);
    }

    #[test]
    fn a_sandbox_without_git_names_the_setup_that_brings_it() {
        assert!(super::no_git_in_the_walls(125, "sandbox walls: can't start git: program not found"));
        assert!(!super::no_git_in_the_walls(128, "fatal: not a git repository"));
        assert!(!super::no_git_in_the_walls(125, "sandbox walls: the rules file is gone"), "another reason stays as it is said");
        assert!(super::NO_SANDBOX_GIT.contains("sandbox_setup(runtime='git')"));
    }

    fn refused(command: &str, args: &[&str]) -> String {
        args_refused(command, &args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn options_that_write_or_run_are_refused_even_abbreviated() {
        assert_eq!(refused("diff", &["--output=x"]), "--output=x is not allowed here");
        assert_eq!(refused("diff", &["--out=x"]), "--out=x is not allowed here");
        assert_eq!(refused("grep", &["-Ovim"]), "-Ovim is not allowed here");
        assert_eq!(refused("log", &["-c", "x=y"]), "-c is not allowed here");
        assert_eq!(refused("log", &["--oneline", "-20"]), "");
        assert_eq!(refused("log", &["--show-signature"]), "--show-signature is not allowed here");
        assert_eq!(refused("grep", &["--textconv", "x"]), "--textconv is not allowed here");
    }

    #[test]
    fn the_repos_own_config_never_names_a_program_git_runs() {
        let diff = super::git_argv("diff", &["HEAD".to_string()]);
        assert_eq!(diff[..6], super::SAFE_CONFIG);
        assert_eq!(diff[6..], ["--no-pager", "diff", "--no-ext-diff", "--no-textconv", "HEAD"]);
        assert_eq!(super::git_argv("status", &[])[6..], ["--no-pager", "status"]);
        assert!(super::git_argv("blame", &[])[8..].contains(&"--no-textconv".to_string()));
    }

    /// A repo that names a program in `core.fsmonitor`, `diff.external` or a filter: reading it
    /// through Ducky never runs that program.
    #[test]
    fn a_repo_config_program_never_runs_on_a_read() {
        let run = |dir: &std::path::Path, args: &[&str]| std::process::Command::new("git").args(args).current_dir(dir).output();
        let dir = std::env::temp_dir().join(format!("ducky-git-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if run(&dir, &["init", "-q"]).is_err() {
            return; // no git on this PC
        }
        let marker = dir.join("ran.txt");
        let touch = format!("sh -c 'echo x > \"{}\"'", marker.to_string_lossy().replace('\\', "/"));
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(&dir, &["add", "a.txt"]).unwrap();
        run(&dir, &["-c", "user.email=t@example.invalid", "-c", "user.name=t", "commit", "-qm", "one"]).unwrap();
        // The programs go in after the setup's own git calls, which would run them.
        for key in ["core.fsmonitor", "diff.external"] {
            run(&dir, &["config", key, touch.as_str()]).unwrap();
        }
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        for cmd in ["status", "diff", "log", "show"] {
            let _ = run(&dir, &super::git_argv(cmd, &[]).iter().map(String::as_str).collect::<Vec<_>>());
            assert!(!marker.exists(), "git {cmd} ran the repo's program");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn branch_and_tag_only_list() {
        assert_eq!(refused("branch", &["-a", "--contains", "HEAD"]), "");
        assert_eq!(refused("branch", &["--sort=-committerdate"]), "");
        assert_eq!(refused("branch", &["new-branch"]), "git branch new-branch would change the repo: only listing is allowed here");
        assert_eq!(refused("tag", &["-d", "v1"]), "git tag -d would change the repo: only listing is allowed here");
    }

    mod walls {
        use crate::sandbox::walls::{fixtures::policy, level::Level, wrapper};
        use std::path::Path;

        fn git(args: &[&str]) -> Vec<String> {
            let mut argv = vec!["git".to_string()];
            argv.extend(super::super::git_argv("status", &args.iter().map(|a| a.to_string()).collect::<Vec<_>>()));
            argv
        }

        #[test]
        fn git_for_a_sandbox_folder_is_wrapped() {
            let argv = git(&["--short"]);
            let w = wrapper::wrapped_for(Path::new("ducky"), &argv, "chat-1", &Level::Native("test"), |_| Ok(policy())).unwrap().expect("wrapped");
            assert_eq!(w.args[..2], ["sandbox-exec", "--"]);
            assert_eq!(w.args[2..], argv[..]);
        }

        #[test]
        fn git_for_a_project_folder_is_not() {
            let argv = git(&[]);
            assert_eq!(wrapper::wrapped_for(Path::new("ducky"), &argv, "", &Level::Native("test"), |_| Ok(policy())), Ok(None));
            let cmd = wrapper::command("git", &argv[1..], &std::env::temp_dir()).unwrap();
            assert_eq!(cmd.get_program(), "git");
            assert_eq!(cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>(), argv[1..]);
        }

        #[test]
        fn workspace_git_in_a_vm_sandbox_runs_in_its_box() {
            use crate::sandbox::walls::git_command::vm_argv;
            let sandbox = Path::new("/data/sandboxes/chat-1");
            let cwd = sandbox.join("work").join("repo");
            let file = cwd.join("src").join("a.rs").to_string_lossy().into_owned();
            let args = super::super::git_argv("diff", &["--stat".to_string(), "--".into(), file.clone()]);
            let at = super::super::host_paths(&args);
            if Path::new(&file).is_absolute() {
                assert_eq!(at, [args.len() - 1], "only the agent's absolute pathspec");
            }
            let argv = vm_argv("ducky-chat-1", sandbox, &cwd, "git", &args, &at, &[]).unwrap();
            assert_eq!(argv[..4], ["podman", "exec", "-w", "/sandbox/work/repo"]);
            assert_eq!(argv[4..8], ["ducky-chat-1", "git", "-c", "core.quotepath=off"]);
            assert_eq!(argv[11..14], ["log.showSignature=false", "--no-pager", "diff"]);
            if !at.is_empty() {
                assert_eq!(argv.last().unwrap(), "/sandbox/work/repo/src/a.rs");
            }
        }

        #[test]
        fn outside_a_sandbox_the_launch_is_unchanged() {
            let args = super::super::git_argv("log", &["--oneline".to_string(), "-5".into()]);
            let cmd = crate::sandbox::walls::git_command::command("git", &args, &std::env::temp_dir(), &super::super::host_paths(&args)).unwrap();
            assert_eq!(cmd.get_program(), "git");
            assert_eq!(cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>(), args);
            assert_eq!(cmd.get_current_dir(), Some(std::env::temp_dir().as_path()));
            assert!(super::super::host_paths(&args).is_empty(), "no PC paths in these arguments");
        }

        #[test]
        fn with_no_walls_git_in_a_sandbox_folder_is_refused() {
            let fix = "sandbox walls are not available: no namespaces. To fix: install Ducky's Linux VM";
            let got = wrapper::wrapped_for(Path::new("ducky"), &git(&[]), "chat-1", &Level::Missing(fix.into()), |_| panic!("no rules without walls"));
            assert_eq!(got, Err(fix.to_string()));
        }
    }

    #[test]
    fn the_read_commands_are_sorted() {
        let mut sorted = super::READ_COMMANDS;
        sorted.sort_unstable();
        assert_eq!(sorted, super::READ_COMMANDS);
    }
}
