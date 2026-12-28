//! A coding-agent CLI run in a panel terminal (`coding_agents/cli_pty.py`): the command
//! line it types, the reply read back from the terminal's output, and the run itself on
//! the terminals manager ([`crate::terminals::manager::MANAGER`]).

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::shared::LaunchResult;
use super::stall::Push;
use crate::api::Api;
use crate::terminals::manager::MANAGER;
use crate::terminals::session::sh_quote;

const OUTPUT_TAIL: usize = 16_000;

/// `str.splitlines()`: every line break Python knows, `\r\n` as one.
fn py_lines(text: &str) -> Vec<&str> {
    let breaks = ['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}'];
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(breaks) {
        out.push(&rest[..at]);
        let skip = if rest[at..].starts_with("\r\n") { 2 } else { rest[at..].chars().next().map_or(1, char::len_utf8) };
        rest = &rest[at + skip..];
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

/// `_shell_quote_windows`.
pub fn shell_quote_windows(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".into();
    }
    if arg.chars().all(|c| c.is_alphanumeric() || "@%_-+=:,./\\".contains(c)) {
        return arg.into();
    }
    format!("\"{}\"", arg.replace('"', "\\\""))
}

/// `build_shell_command`: bash quotes as `shlex.quote`, anything else as PowerShell.
pub fn build_shell_command(argv: &[String], shell: &str) -> String {
    let quote: fn(&str) -> String = if shell == "bash" { sh_quote } else { shell_quote_windows };
    argv.iter().map(|arg| quote(arg)).collect::<Vec<_>>().join(" ")
}

/// `extract_reply_from_output`: the output without shell prompts, its last `max_chars`.
pub fn extract_reply_from_output(output: &str, max_chars: usize) -> String {
    let text = output.trim();
    if text.is_empty() {
        return String::new();
    }
    let mut cleaned: Vec<&str> = Vec::new();
    for line in py_lines(text) {
        let line = line.trim_end();
        let s = line.trim();
        if s.is_empty() {
            cleaned.push("");
            continue;
        }
        if (s.ends_with('>') && s.chars().count() < 40) || (s.starts_with("PS ") && s.ends_with('>')) {
            continue;
        }
        cleaned.push(line);
    }
    let joined = cleaned.join("\n");
    let joined = joined.trim();
    let count = joined.chars().count();
    if count > max_chars {
        return joined.chars().skip(count - max_chars).collect();
    }
    joined.to_string()
}

/// The PowerShell line: `$env:K=V` for each variable, flattened to one line (a newline in
/// a value would split the command and run the rest as garbage), then the command.
pub fn full_command(argv: &[String], env: &[(String, String)]) -> String {
    let prefix: Vec<String> = env
        .iter()
        .filter(|(key, _)| !key.is_empty())
        .map(|(key, value)| format!("$env:{key}={}", shell_quote_windows(&py_lines(value).join(" "))))
        .collect();
    let cmd = build_shell_command(argv, "powershell");
    if prefix.is_empty() {
        cmd
    } else {
        format!("{}; {cmd}", prefix.join("; "))
    }
}

/// `run_cli_in_terminal`: open a panel terminal (in the header's list, not a tab), run
/// `argv` in it and wait; `skip_approval` runs it without the Allow/Deny card, as the
/// person chose this agent. `timeout_s <= 0`: no limit.
#[allow(clippy::too_many_arguments)]
pub async fn run_cli_in_terminal(
    api: &Arc<Api>,
    argv: &[String],
    cwd: &str,
    conv_id: &str,
    title: &str,
    env: &[(String, String)],
    push: Option<Push>,
    timeout_s: f64,
    skip_approval: bool,
) -> LaunchResult {
    let online = crate::terminals::package_guard::ONLINE;
    let spawn = MANAGER.spawn(api, "powershell", cwd, title, true, conv_id, false, false, true, &[(online.0.into(), online.1.into())]).await;
    if spawn["ok"] != true {
        let error = spawn["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("failed to open terminal");
        return LaunchResult { error: error.into(), ..Default::default() };
    }
    let session_id = spawn["session_id"].as_str().or_else(|| spawn["id"].as_str()).unwrap_or_default().trim().to_string();
    if session_id.is_empty() {
        let mut keys: Vec<&String> = spawn.as_object().map(|row| row.keys().collect()).unwrap_or_default();
        keys.sort();
        return LaunchResult { error: format!("terminal session missing id (spawn keys: {keys:?})"), ..Default::default() };
    }
    let full_cmd = full_command(argv, env);
    if let Some(push) = &push {
        push(json!({"type": "status", "text": format!("Launching {title}…"), "conv_id": conv_id}));
    }
    let done = |ok: bool, output: String, error: String| {
        let reply = extract_reply_from_output(&output, 12_000);
        let fine = ok || !reply.is_empty();
        LaunchResult {
            ok: fine,
            status: if fine { "done" } else { "error" }.into(),
            error: if fine { String::new() } else { error },
            terminal_session_id: session_id.clone(),
            reply_text: reply,
            output_tail: output,
            ..Default::default()
        }
    };
    if skip_approval {
        let Some(session) = MANAGER.get(&session_id) else {
            return LaunchResult { terminal_session_id: session_id, error: "terminal session disappeared".into(), ..Default::default() };
        };
        let run = session.run_command(&full_cmd, false, timeout_s);
        let ran = if timeout_s > 0.0 { tokio::time::timeout(Duration::from_secs_f64(timeout_s), run).await.ok() } else { Some(run.await) };
        let output = session.tail(OUTPUT_TAIL);
        let Some(info) = ran else {
            return LaunchResult {
                terminal_session_id: session_id,
                reply_text: extract_reply_from_output(&output, 12_000),
                output_tail: output,
                error: "coding agent timed out".into(),
                status: "timeout".into(),
                ..Default::default()
            };
        };
        let ok = info.get("ok").is_none_or(crate::store::pyjson::truthy);
        let error = info["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("agent exited with error").to_string();
        return done(ok, output, error);
    }
    let result = MANAGER.run_agent_command(api, &session_id, &full_cmd, "coding_agent", conv_id, false, true, 120.0, timeout_s, false, 0.0).await;
    let error = result["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("agent failed").to_string();
    done(crate::store::pyjson::truthy(&result["ok"]), result["output_tail"].as_str().unwrap_or_default().to_string(), error)
}

/// `/__rs/cli/pty`: `{commands: [{argv, shell}], replies: [{output, max}], full: [{argv, env}]}`.
pub fn probe(body: &Value) -> Value {
    let strings = |v: &Value| -> Vec<String> { v.as_array().into_iter().flatten().map(crate::store::pyjson::pystr).collect() };
    let rows = |name: &str| body[name].as_array().cloned().unwrap_or_default();
    let commands: Vec<String> = rows("commands").iter().map(|c| build_shell_command(&strings(&c["argv"]), c["shell"].as_str().unwrap_or("powershell"))).collect();
    let replies: Vec<String> = rows("replies").iter().map(|r| extract_reply_from_output(r["output"].as_str().unwrap_or_default(), r["max"].as_u64().unwrap_or(12_000) as usize)).collect();
    let full: Vec<String> = rows("full")
        .iter()
        .map(|f| {
            let env: Vec<(String, String)> = f["env"].as_array().into_iter().flatten().map(|pair| (crate::store::pyjson::pystr(&pair[0]), crate::store::pyjson::pystr(&pair[1]))).collect();
            full_command(&strings(&f["argv"]), &env)
        })
        .collect();
    json!({"ok": true, "commands": commands, "replies": replies, "full": full})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_quote_per_shell_and_prompts_drop_out() {
        let argv: Vec<String> = ["claude", "-p", "it's \"done\"", ""].map(String::from).to_vec();
        assert_eq!(build_shell_command(&argv, "powershell"), r#"claude -p "it's \"done\"" """#);
        assert_eq!(build_shell_command(&argv, "bash"), r#"claude -p 'it'"'"'s "done"' ''"#);
        assert_eq!(extract_reply_from_output("PS C:\\x>\nhello\n>\n\nworld  \n", 100), "hello\n\nworld");
        assert_eq!(extract_reply_from_output("abcdef", 3), "def");
        let env = [("A".to_string(), "two\nlines".to_string()), (String::new(), "skip".to_string())];
        assert_eq!(full_command(&["x".to_string()], &env), "$env:A=\"two lines\"; x");
    }
}
