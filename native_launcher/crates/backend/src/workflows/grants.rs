//! What a tool call made by a running workflow may skip the approval card for
//! (`runner.typed_command_approved`, `runner.run_chat`, `runner.in_workflow`).
//!
//! Python keeps these in context variables. Here each workflow tool call holds a [`Held`]
//! grant while it runs, and the call's identity carries only the grant's random id under
//! [`IDENTITY_KEY`]. So the terminal and sandbox tools can read them back with
//! [`typed_command_approved`] and [`run_chat`]. An id nobody holds (a made-up one, or a
//! call that has finished) is not approved and has no chat.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::{json, Value};

use super::nodes::{template, Fields};

/// The identity field a workflow's tool call carries.
pub const IDENTITY_KEY: &str = "workflow_call";

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\{\s*([\w.\-]+)\s*\}\}").expect("placeholder"));
static HELD: LazyLock<Mutex<HashMap<String, Grant>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// What one workflow tool call may do without asking.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Grant {
    /// The `ducky_terminal_run` command typed into the Local workflow running it ('' for none).
    pub typed_command: String,
    /// The chat whose ducky started the run ('' when a person or a trigger did).
    pub run_chat: String,
    /// Display name of the workflow making the tool call ('' when none).
    pub workflow_name: String,
}

/// A grant held for one call; dropping it ends the grant.
pub struct Held {
    id: String,
}

impl Held {
    /// The identity to call the tool with.
    pub fn identity(&self) -> Value {
        json!({ IDENTITY_KEY: self.id })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Ok(mut held) = HELD.lock() {
            held.remove(&self.id);
        }
    }
}

/// Hold `grant` for the call about to be made.
pub fn hold(grant: Grant) -> Held {
    let id = crate::api::uuid4();
    if let Ok(mut held) = HELD.lock() {
        held.insert(id.clone(), grant);
    }
    Held { id }
}

fn lookup(identity: &Value) -> Option<Grant> {
    let id = identity.get(IDENTITY_KEY)?.as_str()?;
    HELD.lock().ok()?.get(id).cloned()
}

/// `in_workflow`: the call was made by a running workflow.
pub fn in_workflow(identity: &Value) -> bool {
    lookup(identity).is_some()
}

/// `typed_command_approved`: `ducky_terminal_run` with this exact command, typed into the
/// Local workflow that is running it.
pub fn typed_command_approved(identity: &Value, command: &str) -> bool {
    lookup(identity).is_some_and(|g| !g.typed_command.is_empty() && g.typed_command == command)
}

/// `run_chat`: the chat whose ducky started the workflow making this call ('' when none).
/// This is never a chat named in the call or in the run's fields.
pub fn run_chat(identity: &Value) -> String {
    lookup(identity).map(|g| g.run_chat).unwrap_or_default()
}

/// Who a plugin's tool hears a workflow's call is from: the agent of the chat whose ducky
/// started the run, so a workflow gives it no more than its own calls get; Null, the person,
/// when a person or a trigger did.
pub async fn caller(identity: &Value) -> Value {
    crate::panel_chats::send::caller(&run_chat(identity)).await
}

/// Name of the workflow making this call ('' when none).
pub fn workflow_name(identity: &Value) -> String {
    lookup(identity).map(|g| g.workflow_name).unwrap_or_default()
}

fn names(text: &str) -> Vec<String> {
    PLACEHOLDER.captures_iter(text).map(|c| c[1].to_string()).collect()
}

fn filled(text: &str, typed: &Fields) -> String {
    match template(&json!(text), typed) {
        Value::String(s) => s,
        other => crate::store::pyjson::pystr(&other),
    }
}

/// `_typed_command`: the command typed into this Call tool step of a Local workflow, else ''.
/// `raw`: the step's arguments before the run's fields fill them. `typed`: the values typed
/// into the Run workflow steps above it.
pub fn typed_command(name: &str, cfg: &Fields, raw: &Value, typed: &Fields, local: bool) -> String {
    if name != "ducky_terminal_run" || (cfg.get("arguments").is_none_or(Value::is_null) && !cfg.get("arguments_json").is_some_and(crate::store::pyjson::truthy)) {
        return String::new();
    }
    let Some(command) = raw.get("command").and_then(Value::as_str).filter(|c| !c.trim().is_empty()) else { return String::new() };
    let wanted = names(command);
    if !wanted.iter().all(|n| typed.contains_key(n)) || !local {
        return String::new(); // filled in while the run goes: it asks
    }
    if wanted.is_empty() {
        command.to_string()
    } else {
        filled(command, typed)
    }
}

/// `_typed_args`: this Run workflow step's inputs typed into its Local workflow, or passed on
/// whole from ones typed further up; a wired pin or a value filled in while the run goes never counts.
pub fn typed_args(args: &Fields, wired: &Fields, outer: &Fields, local: bool) -> Fields {
    if !local {
        return Fields::new();
    }
    let mut out = Fields::new();
    for (key, value) in args {
        let key = key.trim();
        let Some(value) = value.as_str() else { continue };
        if key.is_empty() || wired.contains_key(key) {
            continue;
        }
        if names(value).iter().all(|n| outer.contains_key(n)) {
            out.insert(key.to_string(), json!(filled(value, outer)));
        }
    }
    out
}

/// `literal_strings`: every plain string literal in the code ("…", '…', and `…` without
/// `${…}`), with comments skipped.
pub fn literal_strings(code: &str) -> HashSet<String> {
    let chars: Vec<char> = code.chars().collect();
    let n = chars.len();
    let at = |i: usize, s: &str| s.chars().enumerate().all(|(k, c)| chars.get(i + k) == Some(&c));
    let find = |from: usize, s: &str| (from..n).find(|&i| at(i, s));
    let mut out = HashSet::new();
    let mut i = 0;
    while i < n {
        let ch = chars[i];
        if at(i, "//") {
            i = find(i, "\n").unwrap_or(n);
        } else if at(i, "/*") {
            i = find(i + 2, "*/").map_or(n, |e| e + 2);
        } else if matches!(ch, '"' | '\'' | '`') {
            i += 1;
            let (mut text, mut plain) = (String::new(), true);
            while i < n && chars[i] != ch {
                let c = chars[i];
                if c == '\\' && i + 1 < n {
                    let next = chars[i + 1];
                    if next == 'u' && i + 6 <= n {
                        let hex: String = chars[i + 2..i + 6].iter().collect();
                        if hex.chars().all(char::is_alphanumeric) {
                            if let Some(c) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                                text.push(c);
                                i += 6;
                                continue;
                            }
                        }
                    }
                    if next == '\n' {
                        i += 2;
                        continue;
                    }
                    text.push(match next {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        'b' => '\u{8}',
                        'f' => '\u{c}',
                        'v' => '\u{b}',
                        '0' => '\0',
                        other => other,
                    });
                    i += 2;
                    continue;
                }
                if ch == '`' && at(i, "${") {
                    plain = false;
                }
                if ch != '`' && c == '\n' {
                    plain = false; // not a valid string: stop at the line end
                    break;
                }
                text.push(c);
                i += 1;
            }
            i += 1;
            if plain {
                out.insert(text);
            }
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(v: Value) -> Fields {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn only_the_held_typed_command_is_approved() {
        let held = hold(Grant { typed_command: "npm test".into(), run_chat: "chat-1".into(), workflow_name: "Release".into() });
        let who = held.identity();
        assert!(in_workflow(&who) && typed_command_approved(&who, "npm test"));
        assert!(!typed_command_approved(&who, "npm test && rm -rf /"));
        assert_eq!(run_chat(&who), "chat-1");
        assert_eq!(workflow_name(&who), "Release");
        let made_up = json!({ IDENTITY_KEY: "not-a-grant" });
        assert!(!typed_command_approved(&made_up, "npm test") && run_chat(&made_up).is_empty() && !in_workflow(&made_up));
        assert!(!typed_command_approved(&json!({}), "") && !typed_command_approved(&json!(null), "npm test"));
        drop(held);
        assert!(!typed_command_approved(&who, "npm test") && run_chat(&who).is_empty());
        let none = hold(Grant::default());
        assert!(!typed_command_approved(&none.identity(), ""));
    }

    #[tokio::test]
    async fn a_plugins_tool_hears_the_agent_whose_run_it_is() {
        let agents = hold(Grant { run_chat: "chat-1".into(), ..Default::default() });
        assert_eq!(caller(&agents.identity()).await["conv_id"], "chat-1");
        let persons = hold(Grant::default());
        for own in [persons.identity(), json!({}), Value::Null, json!({ IDENTITY_KEY: "not-a-grant" })] {
            assert_eq!(caller(&own).await, Value::Null, "{own}");
        }
    }

    #[test]
    fn typed_commands_like_python() {
        let cfg = fields(json!({"arguments": {"command": "x"}}));
        let typed = fields(json!({"dir": "src"}));
        assert_eq!(typed_command("ducky_terminal_run", &cfg, &json!({"command": "ls"}), &Fields::new(), true), "ls");
        assert_eq!(typed_command("ducky_terminal_run", &cfg, &json!({"command": "ls {{dir}}"}), &typed, true), "ls src");
        assert_eq!(typed_command("ducky_terminal_run", &cfg, &json!({"command": "ls {{other}}"}), &typed, true), "");
        assert_eq!(typed_command("ducky_terminal_run", &cfg, &json!({"command": "ls"}), &typed, false), "");
        assert_eq!(typed_command("other_tool", &cfg, &json!({"command": "ls"}), &typed, true), "");
        assert_eq!(typed_command("ducky_terminal_run", &Fields::new(), &json!({"command": "ls"}), &typed, true), "");
        let args = fields(json!({"a": "{{dir}}/x", "b": "{{late}}", "c": 3, "w": "wired"}));
        assert_eq!(typed_args(&args, &fields(json!({"w": 1})), &typed, true), fields(json!({"a": "src/x"})));
        assert!(typed_args(&args, &Fields::new(), &typed, false).is_empty());
    }

    #[test]
    fn literals_skip_comments_and_templates() {
        let found = literal_strings("// 'no'\nconst a = \"npm run build\"; /* \"nope\" */ const b = `x ${y}`; const c = 'a\\tb'; const d = \"\\u0041\";");
        let want: HashSet<String> = ["npm run build", "a\tb", "A"].iter().map(|s| s.to_string()).collect();
        assert_eq!(found, want);
    }
}
