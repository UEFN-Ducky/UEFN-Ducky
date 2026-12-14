//! Every `sandbox_*` call the skill's `sandbox_projects.md` shows is a real tool, and the
//! scoped service tools (S8.46, S8.47) are shown with their shipped arguments and actions.

use serde_json::Value;

use super::agent_actions::{self, SERVICE_ACTIONS};
use super::agent_reads;

const SKILL: &str = include_str!("../../../../../ducky_app/frontend/skill_packs/ducky/references/sandbox_projects.md");
const CODE: &str = concat!(include_str!("agent_actions.rs"), include_str!("agent_reads.rs"));

/// Sandbox tools the skill may name whose schemas live elsewhere (S7.x stacks and clusters).
const OTHER_TOOLS: &[&str] = &[
    "sandbox_stack_up", "sandbox_stack_logs", "sandbox_stack_down", "sandbox_network_join", "sandbox_kube_apply",
    "sandbox_k8s_start", "sandbox_k8s", "sandbox_k8s_load", "sandbox_k8s_stop", "sandbox_image_build", "sandbox_stats",
    // What the skill points to while stacks, Kubernetes files and clusters are not in this version.
    "sandbox_run",
];

/// Every `sandbox_name` or `sandbox_name(args)` in `text`: (name, args when called).
fn calls(text: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(at) = text[i..].find("sandbox_").map(|k| k + i) {
        let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let mut end = at + "sandbox_".len();
        while end < bytes.len() && ident(bytes[end]) {
            end += 1;
        }
        if at > 0 && ident(bytes[at - 1]) {
            i = end;
            continue;
        }
        let name = text[at..end].to_string();
        let mut args = None;
        if bytes.get(end) == Some(&b'(') {
            let (mut depth, mut quote, mut j) = (0, None, end);
            while j < bytes.len() {
                let c = bytes[j];
                match quote {
                    Some(q) if c == q => quote = None,
                    Some(_) => {}
                    None if c == b'"' || c == b'\'' => quote = Some(c),
                    None if c == b'(' || c == b'[' => depth += 1,
                    None if c == b')' || c == b']' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    None => {}
                }
                j += 1;
            }
            args = Some(text[end + 1..j.min(bytes.len())].to_string());
            end = j;
        }
        out.push((name, args));
        i = end.max(at + 1);
    }
    out
}

/// `key=value, key2=[a, b]` (or a bare `key`) split at top-level commas: (key, value).
fn args(text: &str) -> Vec<(String, String)> {
    let (mut parts, mut cur, mut depth, mut quote) = (Vec::new(), String::new(), 0, None);
    for c in text.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '[' || c == '(' => depth += 1,
            None if c == ']' || c == ')' => depth -= 1,
            None if c == ',' && depth == 0 => {
                parts.push(std::mem::take(&mut cur));
                continue;
            }
            None => {}
        }
        cur.push(c);
    }
    parts.push(cur);
    parts
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (k.trim().to_string(), v.trim().trim_matches(['"', '\'']).to_string()),
            None => (p, String::new()),
        })
        .collect()
}

/// Why one shown call doesn't match the shipped tools, or `None` when it does.
fn wrong(name: &str, given: Option<&str>, schemas: &Value) -> Option<String> {
    let Some(schema) = schemas.get(name) else {
        return (!OTHER_TOOLS.contains(&name)).then(|| format!("{name} is not a sandbox tool"));
    };
    let given = args(given?);
    let props = &schema["properties"];
    for (key, _) in &given {
        if props.get(key).is_none() {
            return Some(format!("{name} has no argument {key}"));
        }
    }
    let has = |key: &str| given.iter().any(|(k, _)| k == key);
    for key in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if !has(key) {
            return Some(format!("{name} needs {key}"));
        }
    }
    if has("image") && has("files") {
        return Some(format!("{name} takes image or files, not both"));
    }
    if let Some((_, action)) = given.iter().find(|(k, _)| k == "action").filter(|(_, v)| !v.is_empty()) {
        if !SERVICE_ACTIONS.contains(&action.as_str()) {
            return Some(format!("{name} has no action {action}"));
        }
        if action == "rebuild" && !has("revision") {
            return Some(format!("{name} rebuild needs a revision"));
        }
    }
    None
}

fn schemas() -> Value {
    let mut all = agent_reads::schemas();
    for (k, v) in agent_actions::schemas().as_object().unwrap() {
        all[k] = v.clone();
    }
    all
}

#[test]
fn every_call_the_skill_shows_matches_the_shipped_tools() {
    let schemas = schemas();
    let shown = calls(SKILL);
    let bad: Vec<String> = shown.iter().filter_map(|(n, a)| wrong(n, a.as_deref(), &schemas)).collect();
    assert!(bad.is_empty(), "sandbox_projects.md: {bad:?}");
    for tool in schemas.as_object().unwrap().keys() {
        assert!(shown.iter().any(|(n, _)| n == tool), "sandbox_projects.md never shows {tool}");
    }
    for action in SERVICE_ACTIONS {
        assert!(SKILL.contains(&format!("`{action}`")), "the skill never names the {action} action");
    }
}

#[test]
fn unregistered_tools_actions_and_arguments_are_caught() {
    let schemas = schemas();
    for (call, why) in [
        ("`sandbox_service_action(name=\"db\", action=\"down -v\")`", "has no action"),
        ("`sandbox_service_action(name=\"api\", action=\"rebuild\")`", "needs a revision"),
        ("`sandbox_service_action(action=\"stop\")`", "needs name"),
        ("`sandbox_container_create(preview_id=\"pv-1\")`", "has no argument preview_id"),
        ("`sandbox_project_preview(service=\"api\", image=\"a:1\", files=[\"x\"])`", "not both"),
        ("`sandbox_docker(\"compose up\")`", "not a sandbox tool"),
    ] {
        let (name, given) = calls(call).remove(0);
        let got = wrong(&name, given.as_deref(), &schemas).unwrap_or_default();
        assert!(got.contains(why), "{call}: {got:?}");
    }
}

#[test]
fn scope_stop_and_failure_codes_say_what_the_code_does() {
    assert!(SKILL.contains("another chat's name or job answers `not_found`"));
    assert!(SKILL.contains("action=\"stop\")` keeps the container and its"), "stop keeps data");
    assert!(SKILL.contains("Nothing an agent calls deletes data"));
    for code in ["not_found", "not_ready", "preview_stale", "preview_expired", "needs_preview", "bad_action", "failed", "interrupted", "uncertain"] {
        assert!(SKILL.contains(&format!("`{code}`")), "the skill never explains {code}");
        assert!(CODE.contains(&format!("\"{code}\"")), "{code} is not a code the tools answer");
    }
    for secret in ["ghp_", "sk-", "password=", "token=", "Bearer "] {
        assert!(!SKILL.contains(secret), "no real credentials in the skill: {secret}");
    }
}
