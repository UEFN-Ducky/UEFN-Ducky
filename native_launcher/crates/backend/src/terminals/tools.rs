//! The `ducky_terminal_*` agent tools (`backend/tools/panel/ducky_panel_terminal.py`): open,
//! run, read, list and close the window's terminals, in this process's [`MANAGER`].
//!
//! No card ([`auto_approved`]) when the chat allows everything, the command was typed into
//! the Local workflow running it, or the chat that started that workflow allows everything
//! (`workflows::grants`). A plugin release script (`release.py` / `release.sh`) checks
//! Python's release lock: [`runs_here`] passes it on.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::{json, Value};

use super::known;
use super::manager::MANAGER;
use super::output::plain_terminal_text;
use super::wait;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{arg_bool, arg_int, arg_str, text, tool_json};
use crate::tools::panel::permission::{allows_everything, Kv};
use crate::tools::Run;

/// Pipes that hold every line back until the command ends.
static HIDING_PIPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\|\s*(?:select(?:-object)?\s+-(?:last|first)\b|tail\b|head\b|out-null\b|out-string\b|more\b)").expect("hiding pipe")
});
static RELEASE_SCRIPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)([^\s"'&|;]*?)[\\/]?\brelease\.(?:py|sh)\b"#).expect("release script"));

/// The agent tools here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("ducky_terminal_open", (|args, who| Box::pin(ducky_terminal_open(args, who))) as Run),
        ("ducky_terminal_run", |args, who| Box::pin(ducky_terminal_run(args, who))),
        ("ducky_terminal_read_output", |args, who| Box::pin(ducky_terminal_read_output(args, who))),
        ("ducky_terminal_list", |args, who| Box::pin(ducky_terminal_list(args, who))),
        ("ducky_terminal_close", |args, who| Box::pin(ducky_terminal_close(args, who))),
    ])
}

/// False for a call Python still answers: a plugin release script (its release lock).
pub fn runs_here(name: &str, args: &Value) -> bool {
    name != "ducky_terminal_run" || !RELEASE_SCRIPT.is_match(&arg_str(args, "command"))
}

/// Why `command` would keep its output from the person while it runs ('' when it doesn't).
pub fn hides_output(command: &str) -> String {
    match HIDING_PIPE.find(command) {
        Some(m) => format!(
            "Refused: `{}` hides the output until the command ends, and the person watches it live. Run the command without that pipe; for a long run use background=true and ducky_terminal_read_output.",
            m.as_str().trim()
        ),
        None => String::new(),
    }
}

/// `cwd` is `root` or a folder inside it (separators and, on Windows, case ignored).
fn inside(cwd: &str, root: &std::path::Path) -> bool {
    let norm = |path: &str| {
        let path = path.trim().replace('\\', "/").trim_end_matches('/').to_string();
        if cfg!(windows) { path.to_lowercase() } else { path }
    };
    let (cwd, root) = (norm(cwd), norm(&root.to_string_lossy()));
    !root.is_empty() && (cwd == root || cwd.starts_with(&format!("{root}/")))
}

/// What a sandbox refuses, refused the same in a terminal opened in a sandbox folder ('' elsewhere).
pub fn sandbox_refusal(cwd: &str, root: &std::path::Path, command: &str) -> &'static str {
    if inside(cwd, root) {
        crate::sandbox::policy::refusal(command)
    } else {
        ""
    }
}

/// A run that came back early keeps the manager's answer, plus the call that reads the rest.
pub fn early_return_hint(mut result: Value) -> Value {
    if result.is_object() && (result.get("still_running").is_some_and(truthy) || result.get("waiting_for_approval").is_some_and(truthy)) && result.get("read_with").is_none() {
        let session = result.get("session_id").map(pystr).unwrap_or_default();
        result["read_with"] = json!(format!("ducky_terminal_read_output(session_id=\"{session}\")"));
    }
    result
}

/// `_terminal_chat`: the call's own chat, else the one it named.
fn chat(args: &Value, who: &Value) -> String {
    let bound = who["conv_id"].as_str().map(str::trim).unwrap_or_default();
    if bound.is_empty() {
        arg_str(args, "conv_id").trim().to_string()
    } else {
        bound.to_string()
    }
}

fn arg_f64(args: &Value, name: &str, default: f64) -> f64 {
    match args.get(name) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        _ => default,
    }
}

fn reply(args: &Value, out: &Value) -> Value {
    text(tool_json(out, arg_bool(args, "pretty")))
}

fn app() -> Result<&'static Arc<Api>, Value> {
    crate::bridge::island_host::app().ok_or_else(|| json!({"ok": false, "error": "Ducky window terminal unavailable: this is not the app process"}))
}

/// The chat's own "Allow everything" (read in a blocking thread: the rows block on the store).
pub async fn chat_allows_everything(conv: &str) -> bool {
    if conv.is_empty() {
        return false;
    }
    let (kv, conv) = (Kv::open().await, conv.to_string());
    tokio::task::spawn_blocking(move || allows_everything(&kv, &conv)).await.unwrap_or(false)
}

/// The chat, or the lead that started it, said "Always allow" for this command
/// (`terminal_approval.allows`; [`super::approval::always_allows`]).
pub async fn chat_always_allows(conv: &str, command: &str) -> bool {
    let rule = super::approval::rule_for(command);
    if conv.is_empty() || rule.is_empty() {
        return false;
    }
    let (kv, conv) = (Kv::open().await, conv.to_string());
    tokio::task::spawn_blocking(move || super::approval::always_allows(&kv, &conv, &rule)).await.unwrap_or(false)
}

/// `auto` in `ducky_terminal_run`: the run needs no card. An unknown or finished grant
/// approves nothing.
pub async fn auto_approved(who: &Value, chat: &str, command: &str) -> bool {
    use crate::workflows::grants;
    if grants::typed_command_approved(who, command) || chat_allows_everything(chat).await || chat_always_allows(chat, command).await {
        return true;
    }
    grants::in_workflow(who) && chat_allows_everything(&grants::run_chat(who)).await
}

async fn ducky_terminal_open(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let shell = Some(arg_str(&args, "shell")).filter(|s| !s.is_empty()).unwrap_or_else(|| "bash".into());
    let conv_id = chat(&args, &who);
    let owner_hint = if conv_id.is_empty() && crate::workflows::grants::in_workflow(&who) {
        let run_chat = crate::workflows::grants::run_chat(&who);
        let chat_title = if !run_chat.is_empty() {
            crate::agent::plans::team::chat(api, &run_chat)
                .await
                .and_then(|c| c.get("title").and_then(Value::as_str).map(|t| t.trim().to_string()))
                .filter(|t| !t.is_empty())
        } else {
            None
        };
        chat_title.unwrap_or_else(|| {
            let wf = crate::workflows::grants::workflow_name(&who);
            if wf.trim().is_empty() { "Workflow".into() } else { format!("Workflow: {}", wf.trim()) }
        })
    } else {
        String::new()
    };
    let mut out = MANAGER.spawn_with_owner(api, &shell, &arg_str(&args, "cwd"), &arg_str(&args, "title"), true, &conv_id, true, false, true, &owner_hint, &[]).await;
    if shell.trim().eq_ignore_ascii_case("cmd") && out["shell"] == "bash" {
        out["shell_note"] = json!("There is no cmd terminal: this one is bash.");
    }
    if conv_id.is_empty() {
        MANAGER.set_run_chat(out["session_id"].as_str().unwrap_or_default(), &crate::workflows::grants::run_chat(&who));
    }
    keep(api, &out, &conv_id, &arg_str(&args, "cwd")).await;
    reply(&args, &out)
}

/// The terminal `out` answers, kept for its chat's next command after a restart ([`known`]).
/// `folder`: as it was asked for. The shell's own can be a sandbox's drive letter.
async fn keep(api: &Api, out: &Value, chat: &str, folder: &str) {
    let said = |key: &str| out[key].as_str().unwrap_or_default().to_string();
    let folder = Some(folder.trim().to_string()).filter(|folder| !folder.is_empty()).unwrap_or_else(|| said("cwd"));
    known::opened(api, &said("session_id"), chat, &said("shell"), &folder).await;
}

/// A new terminal for a command sent to one Ducky closed by itself, or that ended when Ducky
/// restarted: the same chat, shell and folder. None: it is open, was closed by someone, belongs to another chat, or its folder is
/// gone.
async fn reopen(api: &Arc<Api>, session_id: &str, chat: &str) -> Option<String> {
    if MANAGER.get(session_id).is_some() {
        return None;
    }
    let (shell, folder) = match MANAGER.closed_by_ducky(session_id, chat) {
        Some(was) => was,
        None => known::ended_with_ducky(api, session_id, chat).await?,
    };
    if !tokio::fs::metadata(&folder).await.is_ok_and(|at| at.is_dir()) {
        return None;
    }
    let opened = MANAGER.spawn_with_owner(api, &shell, &folder, "", true, chat, true, false, true, "", &[]).await;
    keep(api, &opened, chat, &folder).await;
    opened["session_id"].as_str().filter(|id| !id.is_empty()).map(String::from)
}

async fn ducky_terminal_run(args: Value, who: Value) -> Value {
    let mut session_id = arg_str(&args, "session_id").trim().to_string();
    let command = arg_str(&args, "command");
    let hidden = hides_output(&command);
    if !hidden.is_empty() {
        return reply(&args, &json!({"ok": false, "error": hidden, "session_id": session_id}));
    }
    let chat = chat(&args, &who);
    let closed_id = match app() {
        Ok(api) => reopen(api, &session_id, &chat).await.map(|new| std::mem::replace(&mut session_id, new)),
        Err(_) => None,
    };
    let cwd = MANAGER.get(&session_id).map(|session| session.cwd.clone()).unwrap_or_default();
    let sandboxes = crate::sandbox::paths::root();
    let refused = sandbox_refusal(&cwd, &sandboxes, &command);
    if !refused.is_empty() {
        return reply(&args, &json!({"ok": false, "error": refused, "session_id": session_id}));
    }
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let auto = auto_approved(&who, &chat, &command).await;
    let background = arg_bool(&args, "background");
    let wait = args.get("wait").is_none_or(|_| arg_bool(&args, "wait"));
    let approval = arg_f64(&args, "approval_timeout_s", 120.0).clamp(5.0, 600.0);
    let timeout = arg_f64(&args, "command_timeout_s", 300.0).clamp(5.0, 3600.0);
    let expect_minutes = arg_f64(&args, "expect_minutes", 0.0).max(0.0);
    // A workflow step waits for its end: the next step runs in the same terminal.
    let steer = if crate::workflows::grants::in_workflow(&who) { None } else { super::manager::Steer::for_chat(&chat) };
    let mut out = MANAGER.run_agent_command_as(api, &session_id, &command, "ducky_terminal_run", &chat, background, wait, approval, timeout, auto, expect_minutes, steer).await;
    if !auto && pystr(&out["error"]).contains("not approved") {
        out["asked_in_chat"] = json!(if chat.is_empty() { "(no chat: the call carried no chat identity)".to_string() } else { chat.clone() });
        out["chat_allows_everything"] = json!(chat_allows_everything(&chat).await);
    }
    if out["error"] == "session not found" {
        out["hint"] = json!("That terminal is closed: an agent's empty terminal closes by itself after two minutes. Open one with ducky_terminal_open and run it there.");
    }
    if out["hint"].is_null() {
        if let Some(hint) = wait::hint(&chat, "ducky_terminal_read_output", &command) {
            out["hint"] = json!(hint);
        }
    }
    if inside(&cwd, &sandboxes) {
        let hint = crate::sandbox::policy::login_hint(&format!("{} {}", pystr(&out["output_tail"]), pystr(&out["output"])));
        if !hint.is_empty() {
            out["hint"] = json!(hint);
        }
    }
    if let Some(closed_id) = closed_id {
        out["session_id"] = json!(session_id);
        out["reopened"] = json!(format!(
            "Terminal {closed_id} had closed by itself, so this ran in a new one in the same folder: use session_id {session_id} from now on. Variables and an activated environment from before are gone."
        ));
    }
    if background && !chat.is_empty() && out.get("ok").is_some_and(truthy) {
        out["when_done"] = json!("Ducky messages this chat when it ends and starts you again: go on with other work or end the turn; no waiting loop.");
    }
    reply(&args, &early_return_hint(out))
}

async fn ducky_terminal_read_output(args: Value, who: Value) -> Value {
    let max_chars = if args.get("max_chars").is_some() { arg_int(&args, "max_chars").unwrap_or(8000) } else { 8000 };
    let session_id = arg_str(&args, "session_id").trim().to_string();
    let wait_for = arg_str(&args, "wait_for");
    let waited = if wait_for.trim().is_empty() {
        None
    } else {
        match wait_in(&chat(&args, &who), &session_id, &wait_for, arg_f64(&args, "timeout_s", wait::DEFAULT_S)).await {
            Ok(waited) => Some(waited),
            Err(why) => return reply(&args, &json!({"ok": false, "error": why, "session_id": session_id})),
        }
    };
    let mut out = MANAGER.read_output(&session_id, max_chars.clamp(500, 32000));
    if let Some(raw) = out.get("output").and_then(Value::as_str) {
        out["output"] = json!(plain_terminal_text(raw));
    }
    if let Some(waited) = waited {
        // An idle terminal closes by itself during a wait: what came is the answer all the same.
        if out["ok"] != true {
            out = json!({"ok": true, "session_id": session_id, "closed": true});
        }
        waited.add_to(&mut out);
    }
    reply(&args, &out)
}

/// Wait for `wait_for` ([`wait`]) beside the terminal `session_id`: a file is one in its folder.
async fn wait_in(chat: &str, session_id: &str, wait_for: &str, timeout_s: f64) -> Result<wait::Waited, String> {
    use wait::{For, Look};
    let what = wait::parse(wait_for)?;
    let (real, shown) = MANAGER.folders(session_id).ok_or("session not found")?;
    Ok(match what {
        For::File(ref path) | For::Changed(ref path) => {
            let path = file_in(&real, &shown, path).ok_or("A file to wait for must be in the terminal's folder: open a terminal there, or give its path from that folder.")?;
            wait::for_file(chat, timeout_s, &path, matches!(what, For::Changed(_))).await
        }
        For::Port(port) => wait::until(chat, timeout_s, wait::EVERY, || async { if wait::port_answers(port).await { Look::Met } else { Look::NotYet } }).await,
        For::Pid(pid) => {
            let look = || async {
                let procs = tokio::task::spawn_blocking(crate::proc::recent).await.unwrap_or_default();
                if procs.contains_key(&i64::from(pid)) { Look::NotYet } else { Look::Met }
            };
            wait::until(chat, timeout_s, wait::EVERY, look).await
        }
        For::End => wait::until(chat, timeout_s, wait::EVERY, || async { if ended(session_id).await { Look::Met } else { Look::NotYet } }).await,
        For::Line(line) => {
            let line = &line;
            let look = || async move {
                // Asked first: what it printed last is in the text read after it.
                let over = ended(session_id).await;
                let text = MANAGER.get(session_id).map(|session| plain_terminal_text(&session.tail(64_000))).unwrap_or_default();
                match wait::has_line(&text, line) {
                    true => Look::Met,
                    false if over => Look::Never("Nothing runs in the terminal any more, and that line is not in its output."),
                    false => Look::NotYet,
                }
            };
            wait::until(chat, timeout_s, wait::EVERY, look).await
        }
    })
}

/// Nothing an agent typed runs in the terminal any more (or it is closed).
async fn ended(session_id: &str) -> bool {
    let Some(session) = MANAGER.get(session_id).filter(|session| session.is_alive()) else { return true };
    if session.is_busy() {
        return false;
    }
    let procs = tokio::task::spawn_blocking(crate::proc::recent).await.unwrap_or_default();
    session.background_alive(&procs) == Some(false)
}

/// `path` in the terminal's `real` folder; one spelled on the folder its shell shows (a drive
/// letter) is the same file. None: it is somewhere else.
fn file_in(real: &std::path::Path, shown: &std::path::Path, path: &str) -> Option<std::path::PathBuf> {
    let path = std::path::Path::new(path);
    let full = real.join(path.strip_prefix(shown).unwrap_or(path));
    crate::sandbox::paths::is_inside(&full, real).then_some(full)
}

async fn ducky_terminal_list(args: Value, _who: Value) -> Value {
    reply(&args, &json!({"sessions": MANAGER.list()}))
}

async fn ducky_terminal_close(args: Value, who: Value) -> Value {
    let session_id = arg_str(&args, "session_id").trim().to_string();
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let chat = chat(&args, &who);
    let gone = MANAGER.closed_by_ducky(&session_id, &chat).is_some() || known::ended_with_ducky(api, &session_id, &chat).await.is_some();
    known::closed(api, &session_id).await;
    let mut out = MANAGER.kill(api, &session_id, true);
    if out["ok"] != true && gone {
        out = json!({"ok": true, "session_id": session_id, "note": "It had closed by itself already."});
    }
    reply(&args, &out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn every_terminal_tool_is_in_the_contract() {
        for name in super::tools().keys() {
            assert!(crate::tools::listing(name).is_some(), "{name} is not in tool_contract.json");
        }
    }

    #[test]
    fn pipes_that_hide_output_are_refused() {
        assert!(super::hides_output("pytest -q | Select-Object -Last 15").contains("`| Select-Object -Last`"));
        assert!(!super::hides_output("cargo test | tee log").contains("Refused"));
        assert_eq!(super::hides_output("git log --oneline"), "");
    }

    #[test]
    fn a_file_to_wait_for_is_in_the_terminals_folder() {
        let real = std::env::temp_dir().join("ducky-wait-folder");
        let letter = std::path::Path::new(if cfg!(windows) { r"S:\work" } else { "/s/work" });
        let find = |path: &str| super::file_in(&real, letter, path);
        assert_eq!(find("out/done.txt"), Some(real.join("out/done.txt")));
        assert_eq!(find(&letter.join("done.txt").to_string_lossy()), Some(real.join("done.txt")));
        assert_eq!(find(&real.join("done.txt").to_string_lossy()), Some(real.join("done.txt")));
        assert_eq!((find("../other.txt"), find(if cfg!(windows) { r"C:\Windows\win.ini" } else { "/etc/passwd" })), (None, None));
    }

    #[tokio::test]
    async fn a_wait_beside_a_closed_terminal_is_refused() {
        assert_eq!(super::wait_in("", "no-such", "end", 1.0).await.unwrap_err(), "session not found");
        assert!(super::wait_in("", "no-such", "soon", 1.0).await.unwrap_err().starts_with("wait_for is one of"));
        assert!(super::ended("no-such").await);
    }

    #[test]
    fn an_early_return_says_how_to_read_the_rest() {
        let out = super::early_return_hint(json!({"still_running": true, "session_id": "ab"}));
        assert_eq!(out["read_with"], "ducky_terminal_read_output(session_id=\"ab\")");
        assert!(super::early_return_hint(json!({"ok": true})).get("read_with").is_none());
    }

    #[tokio::test]
    async fn only_the_typed_command_of_a_held_grant_skips_the_card() {
        use crate::workflows::grants::{hold, Grant};
        let held = hold(Grant { typed_command: "npm test".into(), ..Default::default() });
        assert!(super::auto_approved(&held.identity(), "", "npm test").await);
        assert!(!super::auto_approved(&held.identity(), "", "npm run build").await);
        let who = held.identity();
        drop(held);
        assert!(!super::auto_approved(&who, "", "npm test").await);
    }

    #[test]
    fn a_terminal_in_a_sandbox_folder_refuses_what_a_sandbox_refuses() {
        let root = std::path::Path::new("C:/data/sandboxes");
        let inside = if cfg!(windows) { "c:\\Data\\Sandboxes\\chat-1\\work\\s86" } else { "C:/data/sandboxes/chat-1/work/s86" };
        assert_eq!(super::sandbox_refusal(inside, root, "git push origin HEAD:main"), crate::sandbox::policy::PUSH);
        assert_eq!(super::sandbox_refusal(inside, root, "docker ps"), crate::sandbox::policy::CONTAINERS);
        assert_eq!(super::sandbox_refusal(inside, root, "git commit -m x"), "");
        for outside in ["C:/repo", "C:/data/sandboxes-old/x", ""] {
            assert_eq!(super::sandbox_refusal(outside, root, "git push"), "", "{outside}");
        }
    }

    #[test]
    fn a_release_script_goes_to_python() {
        assert!(!super::runs_here("ducky_terminal_run", &json!({"command": "py scripts/release.py"})));
        assert!(super::runs_here("ducky_terminal_run", &json!({"command": "git status"})));
        assert!(super::runs_here("ducky_terminal_list", &json!({})));
    }
}
