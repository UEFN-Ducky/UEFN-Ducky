//! Every `sandbox_*` call the skill's sandbox pages show is a tool in the contract, with its
//! arguments, and every number on the limits page is the one in the code.

use serde_json::Value;

use super::agent_actions::{self, SERVICE_ACTIONS};
use super::agent_reads;
use crate::mcp::catalog::CONTAINER_ACTIONS;
use crate::tools::CONTRACT;

const SKILL: &str = include_str!("../../../../../ducky_app/frontend/skill_packs/ducky/references/sandbox_projects.md");
const LIMITS: &str = include_str!("../../../../../ducky_app/frontend/skill_packs/ducky/references/sandbox_limits.md");
const FROM_DOCKER: &str = include_str!("../../../../../ducky_app/frontend/skill_packs/ducky/references/sandbox_from_docker.md");
const PAGES: [(&str, &str); 3] = [("sandbox_projects", SKILL), ("sandbox_limits", LIMITS), ("sandbox_from_docker", FROM_DOCKER)];
const CODE: &str = concat!(include_str!("agent_actions.rs"), include_str!("agent_reads.rs"));

/// Tools `sandbox_projects.md` must show, besides the service tools: a tool that isn't in the
/// skill isn't used.
const TAUGHT: &[&str] = &[
    "sandbox_run", "sandbox_stats", "sandbox_stack_up", "sandbox_stack_logs", "sandbox_stack_down", "sandbox_stack_job",
    "sandbox_stack_watch", "sandbox_kube_apply", "sandbox_k8s_start", "sandbox_k8s", "sandbox_k8s_load", "sandbox_k8s_port",
    "sandbox_k8s_stop", "sandbox_image_build", "sandbox_image_search", "sandbox_image_report", "sandbox_image_save",
    "sandbox_copy_in", "sandbox_publish", "sandbox_debug", "sandbox_connections", "sandbox_revisions", "sandbox_template",
    "sandbox_models",
];

/// (row on the limits page, source, constant, what one unit of the page is in the code).
const NUMBERS: &[(&str, &str, &str, u64)] = &[
    ("Services in one stack", include_str!("stack_check/limits.rs"), "MAX_SERVICES", 1),
    ("Copies of one service", include_str!("stack_check/scale.rs"), "MOST_COPIES", 1),
    ("Published ports in one stack", include_str!("stack_check/limits.rs"), "MAX_PORTS", 1),
    ("Stacks of one chat", include_str!("vm/stacks.rs"), "MAX_STACKS", 1),
    ("Shared networks of one chat", include_str!("vm/networks.rs"), "MAX_NETWORKS", 1),
    ("Clusters on this PC", include_str!("vm/cluster/config.rs"), "MAX_CLUSTERS", 1),
    ("Nodes in one cluster", include_str!("cluster_options.rs"), "MAX_NODES", 1),
    ("Documents in one Kubernetes file", include_str!("kube_check.rs"), "MAX_DOCUMENTS", 1),
    ("Size of one Kubernetes file, MB", include_str!("vm/kube_play.rs"), "MAX_FILE_BYTES", 1024 * 1024),
    ("Programs started in one chat", include_str!("programs.rs"), "MAX_PROGRAMS_PER_CHAT", 1),
    ("Log lines in one answer", include_str!("vm/stacks.rs"), "MAX_LINES", 1),
    ("Seconds one stats call measures", include_str!("stats_tool.rs"), "MAX_SECONDS", 1),
    ("Days the use history is kept", include_str!("stats.rs"), "WEEK", 24 * 60 * 60),
    ("Hours one build may take", include_str!("vm/contracts.rs"), "MAX_JOB_TIMEOUT", 60 * 60),
    ("File copied out of a container, MB", include_str!("inspect.rs"), "COPY_LIMIT", 1024 * 1024),
    ("File the person edits in a container, MB", include_str!("file_edit.rs"), "TEXT_MAX", 1024 * 1024),
    ("Files in one copied or deleted folder", include_str!("file_edit.rs"), "MAX_FILES", 1),
    ("Size of one copied folder, GB", include_str!("file_edit.rs"), "MAX_BYTES", 1024 * 1024 * 1024),
    ("Connections at once through one opened port", include_str!("relay.rs"), "MAX_LIVE_PER_FORWARD", 1),
    ("Network sockets of one program", include_str!("programs.rs"), "SOCKET_CAP", 1),
    ("Least memory cap, MB", include_str!("vm/limits.rs"), "MIN_MB", 1),
];

/// `const NAME: … = 6 * 60 * 60;` as a number, also inside `Duration::from_secs(…)`.
fn constant(source: &str, name: &str) -> Option<u64> {
    let line = source.lines().find(|line| line.contains(&format!("const {name}:")))?;
    let value = line.split_once('=')?.1.split(';').next()?.trim();
    let value = value.trim_start_matches("Duration::from_secs(").trim_end_matches(')');
    value.split('*').map(|factor| factor.trim().replace('_', "").parse::<u64>().ok()).product()
}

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

/// `key=value, key2=[a, b]` (or a bare `key`) split at top-level commas: (key, value). A quoted
/// value without a key has the key "".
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
            _ if p.starts_with(['"', '\'']) => (String::new(), p),
            Some((k, v)) => (k.trim().to_string(), v.trim().trim_matches(['"', '\'']).to_string()),
            None => (p, String::new()),
        })
        .collect()
}

/// Why one shown call doesn't match the shipped tools, or `None` when it does.
fn wrong(name: &str, given: Option<&str>) -> Option<String> {
    let Some(tool) = CONTRACT.get(name) else {
        // `skill_read_subskill("ducky", "sandbox_from_docker")` names a page, not a tool.
        return (!PAGES.iter().any(|(page, _)| *page == name)).then(|| format!("{name} is not a sandbox tool"));
    };
    let schema = &tool["input"];
    let given = args(given?);
    let props = &schema["properties"];
    let in_order = given.iter().any(|(key, _)| key.is_empty());
    for (key, _) in given.iter().filter(|(key, _)| !key.is_empty()) {
        if props.get(key).is_none() {
            return Some(format!("{name} has no argument {key}"));
        }
    }
    let has = |key: &str| given.iter().any(|(k, _)| k == key);
    for key in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if !in_order && !has(key) {
            return Some(format!("{name} needs {key}"));
        }
    }
    if has("image") && has("files") {
        return Some(format!("{name} takes image or files, not both"));
    }
    // Other tools have actions of their own (`sandbox_models`).
    let service_action = given.iter().find(|(k, _)| name == "sandbox_service_action" && k == "action");
    if let Some((_, action)) = service_action.filter(|(_, v)| !v.is_empty()) {
        if !SERVICE_ACTIONS.iter().chain(CONTAINER_ACTIONS).any(|known| known == action) {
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
fn the_skill_names_only_tools_that_exist() {
    let mut bad = Vec::new();
    for (page, text) in PAGES {
        bad.extend(calls(text).iter().filter_map(|(n, a)| wrong(n, a.as_deref())).map(|why| format!("{page}.md: {why}")));
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

#[test]
fn the_skill_teaches_every_tool_it_should() {
    let shown = calls(SKILL);
    let schemas = schemas();
    for tool in schemas.as_object().unwrap().keys().map(String::as_str).chain(TAUGHT.iter().copied()) {
        assert!(shown.iter().any(|(n, _)| n == tool), "sandbox_projects.md never shows {tool}");
    }
    for action in SERVICE_ACTIONS.iter().chain(CONTAINER_ACTIONS) {
        assert!(SKILL.contains(&format!("`{action}`")), "the skill never names the {action} action");
    }
}

#[test]
fn the_written_limits_match_the_code() {
    let mut bad = Vec::new();
    for (row, source, name, unit) in NUMBERS {
        let Some(code) = constant(source, name) else {
            bad.push(format!("'{row}': no constant {name} where it was; point NUMBERS at its new place"));
            continue;
        };
        let start = format!("| {row} | ");
        let written = LIMITS.lines().find_map(|line| line.strip_prefix(&start)?.split(' ').next()?.parse::<u64>().ok());
        if written.map(|n| n * unit) != Some(code) {
            bad.push(format!("'{row}': the page says {written:?}, {name} is {}", code / unit));
        }
    }
    assert!(bad.is_empty(), "sandbox_limits.md: {bad:#?}");
    let rows = LIMITS.lines().filter(|line| line.starts_with("| ")).count() - 1;
    assert_eq!(rows, NUMBERS.len(), "a number on the page that nothing checks");
}

#[test]
fn a_constant_is_read_as_written() {
    assert_eq!(constant("const A: usize = 12;", "A"), Some(12));
    assert_eq!(constant("pub const B: u32 = 5_000;", "B"), Some(5000));
    assert_eq!(constant("pub const C: Duration = Duration::from_secs(6 * 60 * 60);", "C"), Some(21_600));
    assert_eq!(constant("const AB: usize = 1;", "A"), None);
}

#[test]
fn no_sentence_about_an_ended_limit_is_left() {
    for (page, text) in PAGES {
        for gone in ["Not in this version", "left out of this version", "no container runs yet", "sandbox_network_join"] {
            assert!(!text.contains(gone), "{page}.md still says '{gone}'");
        }
    }
    assert!(LIMITS.contains("on this PC only, never on the network"));
    assert!(LIMITS.contains("Off on a Mac: the graphics card") && LIMITS.contains("Off on Windows on ARM: Kubernetes clusters"));
    assert!(PAGES.iter().all(|(_, text)| !text.contains("comes later")));
}

#[test]
fn unregistered_tools_actions_and_arguments_are_caught() {
    for (call, why) in [
        ("`sandbox_service_action(name=\"db\", action=\"down -v\")`", "has no action"),
        ("`sandbox_service_action(name=\"api\", action=\"rebuild\")`", "needs a revision"),
        ("`sandbox_service_action(action=\"stop\")`", "needs name"),
        ("`sandbox_container_create(preview_id=\"pv-1\")`", "has no argument preview_id"),
        ("`sandbox_project_preview(service=\"api\", image=\"a:1\", files=[\"x\"])`", "not both"),
        ("`sandbox_docker(\"compose up\")`", "not a sandbox tool"),
        ("`sandbox_stack_down()`", "needs name"),
        ("`sandbox_k8s(\"kubectl get pods\", cluster=\"a\")`", "has no argument"),
    ] {
        let (name, given) = calls(call).remove(0);
        let got = wrong(&name, given.as_deref()).unwrap_or_default();
        assert!(got.contains(why), "{call}: {got:?}");
    }
    let (name, given) = calls("`sandbox_k8s('kubectl get pods -l app=web')`").remove(0);
    assert_eq!(wrong(&name, given.as_deref()), None, "a command given without its key");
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
        assert!(PAGES.iter().all(|(_, text)| !text.contains(secret)), "no real credentials in the skill: {secret}");
    }
}
