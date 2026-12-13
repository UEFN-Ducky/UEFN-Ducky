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
const BLOCKED_ARGS: [&str; 7] = ["--output", "--open-files-in-pager", "--ext-diff", "--exec", "--no-index", "--contents", "-c"];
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

/// git's argv after the program: `-c core.quotepath=off --no-pager <cmd> <args>`.
fn git_argv(cmd: &str, args: &[String]) -> Vec<String> {
    let mut argv: Vec<String> = ["-c", "core.quotepath=off", "--no-pager", cmd].map(String::from).to_vec();
    argv.extend(args.iter().cloned());
    argv
}

/// Positions in [`git_argv`] holding an absolute PC path (an agent's pathspec): a VM sandbox's
/// box maps them to its own paths. The folder itself is the `cwd`, never an argument.
/// ponytail: `--opt=<path>` forms stay as written.
fn host_paths(git_args: &[String]) -> Vec<usize> {
    git_args.iter().enumerate().skip(4).filter(|(_, a)| std::path::Path::new(a.as_str()).is_absolute()).map(|(i, _)| i).collect()
}

/// Python's `s[:n]` on characters.
fn chars(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i])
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
    let resolved = tokio::task::spawn_blocking(move || {
        let cwd = access.resolve(&path)?;
        let cwd = if cwd.is_file() { cwd.parent().map(|p| p.to_path_buf()).unwrap_or(cwd) } else { cwd };
        crate::sandbox::walls::git_command::tokio_command("git", &git_args, &cwd, &host_paths(&git_args))
    });
    let mut command = resolved.await.map_err(|e| e.to_string())??;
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
            assert_eq!(argv[4..10], ["ducky-chat-1", "git", "-c", "core.quotepath=off", "--no-pager", "diff"]);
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
