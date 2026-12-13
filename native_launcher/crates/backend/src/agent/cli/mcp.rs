//! The per-run MCP config and prompt file a CLI launches with (`coding_agents/mcp_inject.py`).
//!
//! The `uefn` server block comes from the caller (`mcp_block.build_uefn_server_block`, the
//! panel's settings); this stamps the run's identity on it and writes the file the CLI reads.
//! The file can hold the agent host's pipe token: it goes under Ducky's data folder only,
//! never into a log.
//! ponytail: the system prompt (`bootstrap_system_prompt`, skill packs, memory hint) is
//! built by the prompt and skills code; it reaches a CLI as the prompt file.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::store::{blocking, Error, Result};

/// `<data>/coding_agents/tmp`, where every run's config and prompt go.
pub fn tmp_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("coding_agents").join("tmp")
}

/// Put the run's identity on the `uefn` server's env *and* argv: Cursor and Codex reuse one
/// stdio process when command and args match and ignore env, so `--ducky-run-id` keeps each
/// run's tools its own.
pub fn stamp_identity(uefn: &mut Map<String, Value>, identity: Option<&Map<String, Value>>, conv_id: &str) {
    let mut env = uefn.get("env").and_then(Value::as_object).cloned().unwrap_or_default();
    for (key, value) in identity.into_iter().flatten() {
        if crate::store::pyjson::truthy(value) {
            env.insert(key.clone(), value.clone());
        }
    }
    if !conv_id.is_empty() {
        env.insert("DUCKY_CONV_ID".into(), json!(conv_id));
    }
    let run_id = env.get("DUCKY_RUN_ID").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    if !run_id.is_empty() {
        let flag = [json!("--ducky-run-id"), json!(run_id)];
        let mut args = uefn.get("args").and_then(Value::as_array).cloned().unwrap_or_default();
        args.extend(flag.clone());
        uefn.insert("args".into(), Value::Array(args));
        let inner = env.get("DUCKY_BRIDGE_ARGV").and_then(Value::as_str).and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        if let Some(Value::Array(mut inner)) = inner {
            inner.extend(flag);
            env.insert("DUCKY_BRIDGE_ARGV".into(), json!(crate::store::pyjson::dumps_ascii(&Value::Array(inner))));
        }
    }
    uefn.insert("env".into(), Value::Object(env));
}

/// Coding agents whose CLI speaks MCP over streamable HTTP with headers.
const HTTP_AGENTS: &[&str] = &["claude_code"];

/// How long Claude Code waits for one `uefn` call (the entry's `timeout`, ms). Without it
/// the CLI drops a call that "sent no response or progress for 300s", and the stream's `:`
/// lines count as neither: a question card or a long command outlives that. A week, which
/// a 32-bit timer still holds.
const CALL_TIMEOUT_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// A run of an [`HTTP_AGENTS`] agent reaches `origin/mcp/<run>` itself, no relay process.
/// Anything else keeps its stdio block: another agent, a config with no run (an IDE's
/// outlives every run and its token), or no `/mcp` served (`origin` None).
/// Python's runner asks for it through `POST /mcp/run` (`mcp::server`).
pub fn http_block(uefn: &Map<String, Value>, origin: Option<&str>) -> Option<Value> {
    let env = uefn.get("env").and_then(Value::as_object)?;
    let read = |key: &str| env.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default();
    if !HTTP_AGENTS.contains(&read("DUCKY_CODING_AGENT")) || read("DUCKY_RUN_ID").is_empty() {
        return None;
    }
    let origin = origin?;
    let identity: Map<String, Value> =
        crate::mcp::passthrough::IDENTITY_ENV.iter().filter(|(key, _)| !read(key).is_empty()).map(|(key, field)| ((*field).to_string(), json!(read(key)))).collect();
    let (run, token) = crate::mcp::server::open_run(Value::Object(identity));
    Some(json!({"type": "http", "url": format!("{}/mcp/{run}", origin.trim_end_matches('/')), "headers": {"Authorization": format!("Bearer {token}")}, "timeout": CALL_TIMEOUT_MS}))
}

/// `{"mcpServers": servers}` for one run: `uefn` stamped, `extra` added, then the agent
/// host's `host_env` on `uefn`'s env last; an HTTP-capable run gets `/mcp/<run>` instead.
pub fn config(servers: Map<String, Value>, conv_id: &str, identity: Option<&Map<String, Value>>, extra: Map<String, Value>, host_env: &Map<String, Value>) -> Value {
    let origin = crate::plugins::ORIGIN.get().filter(|_| crate::mcp::server::serving());
    config_at(origin.map(String::as_str), servers, conv_id, identity, extra, host_env)
}

fn config_at(origin: Option<&str>, mut servers: Map<String, Value>, conv_id: &str, identity: Option<&Map<String, Value>>, extra: Map<String, Value>, host_env: &Map<String, Value>) -> Value {
    if !conv_id.is_empty() || identity.is_some() {
        if let Some(Value::Object(uefn)) = servers.get_mut("uefn") {
            stamp_identity(uefn, identity, conv_id);
        }
    }
    servers.extend(extra);
    if !host_env.is_empty() {
        if let Some(Value::Object(uefn)) = servers.get_mut("uefn") {
            let mut env = uefn.get("env").and_then(Value::as_object).cloned().unwrap_or_default();
            env.extend(host_env.clone());
            uefn.insert("env".into(), Value::Object(env));
        }
    }
    let http = servers.get("uefn").and_then(Value::as_object).and_then(|uefn| http_block(uefn, origin));
    if let Some(block) = http {
        servers.insert("uefn".into(), block);
    }
    json!({"mcpServers": servers})
}

/// `launch_env`: what a CLI's process gets. Prompts ride in `prompt_file`, never in the
/// env (a big one makes Windows refuse to start the process).
pub fn launch_env(prompt_file: &Path, conv_id: &str, project_root: &str, identity: Option<&Map<String, Value>>, extra: &Map<String, Value>) -> Map<String, Value> {
    let mut env = Map::new();
    env.insert("DUCKY_PROMPT_TMP_FILE".into(), json!(prompt_file.to_string_lossy()));
    env.insert("DUCKY_CONV_ID".into(), json!(conv_id));
    env.insert("DUCKY_TASK_ID".into(), json!(conv_id));
    env.insert("DUCKY_PROJECT_ROOT".into(), json!(project_root));
    if let Some(identity) = identity {
        env.extend(identity.iter().filter(|(_, value)| crate::store::pyjson::truthy(value)).map(|(key, value)| (key.clone(), value.clone())));
        env.insert("DUCKY_CONV_ID".into(), json!(conv_id)); // the chat id always wins
    }
    env.extend(extra.clone());
    env
}

/// `_windows_hidden_bridge_block`: on Windows, the stdio bridge started through node's
/// `mcp_bridge_host.mjs` so no console window flashes. Off Windows, in an agent host (its
/// CLI's console is hidden already), with no node, or no host script: the block as it is.
pub fn hidden_bridge_block(base: &Map<String, Value>, node: Option<&str>, host_script: Option<&Path>) -> Map<String, Value> {
    let command = base.get("command").map(crate::store::pyjson::pystr).unwrap_or_default();
    let in_host = std::env::var("UEFN_DUCKY_SHARED_MCP_SLOT").is_ok_and(|slot| !slot.trim().is_empty() && slot.trim().bytes().all(|b| b.is_ascii_digit()));
    let is_node = Path::new(&command).file_stem().is_some_and(|stem| stem.to_string_lossy().eq_ignore_ascii_case("node"));
    let (Some(node), Some(host)) = (node, host_script) else { return base.clone() };
    if !cfg!(windows) || is_node || in_host || command.is_empty() {
        return base.clone();
    }
    let mut argv = vec![json!(command)];
    argv.extend(base.get("args").and_then(Value::as_array).cloned().unwrap_or_default());
    let mut env = base.get("env").and_then(Value::as_object).cloned().unwrap_or_default();
    env.insert("DUCKY_BRIDGE_ARGV".into(), json!(crate::store::pyjson::dumps_ascii(&Value::Array(argv))));
    json!({"type": "stdio", "command": node, "args": [host.to_string_lossy()], "env": env}).as_object().cloned().unwrap_or_default()
}

/// Write `text` as a new file `<prefix><conv_id[..12] or session>.<random><suffix>` in the
/// tmp folder; its path.
pub async fn write_new(data_dir: &Path, prefix: &str, conv_id: &str, suffix: &str, text: String) -> Result<PathBuf> {
    let short: String = if conv_id.is_empty() { "session".into() } else { conv_id.chars().take(12).collect() };
    let name = format!("{prefix}{short}.{}{suffix}", &crate::api::uuid4().replace('-', "")[..8]);
    let dir = tmp_dir(data_dir);
    blocking(move || {
        #[allow(clippy::disallowed_methods)] // on a blocking thread
        let wrote = std::fs::create_dir_all(&dir).and_then(|()| {
            let path = dir.join(name);
            std::fs::OpenOptions::new().write(true).create_new(true).open(&path).and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes())).map(|()| path)
        });
        wrote.map_err(|err| Error(err.to_string()))
    })
    .await
}

/// The run's MCP config file (`write_uefn_mcp_config`): compact with an agent host's env,
/// indented otherwise, as Python wrote it.
pub async fn write_config(data_dir: &Path, conv_id: &str, payload: &Value, host_env: bool) -> Result<PathBuf> {
    let text = if host_env { serde_json::to_string(payload) } else { serde_json::to_string_pretty(payload) };
    write_new(data_dir, "uefn-mcp-", conv_id, ".json", text.map_err(|err| Error(err.to_string()))?).await
}

/// The prompt as a file, for CLIs that read it from one.
pub async fn write_prompt(data_dir: &Path, conv_id: &str, prompt: &str) -> Result<PathBuf> {
    write_new(data_dir, "ducky-prompt-", conv_id, ".txt", prompt.to_string()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn the_run_id_goes_on_args_and_the_wrapped_argv() {
        let mut uefn = object(json!({"command": "node", "args": ["host.mjs"], "env": {"DUCKY_BRIDGE_ARGV": "[\"ducky.exe\", \"--mcp\"]"}}));
        let identity = object(json!({"DUCKY_RUN_ID": "r1", "DUCKY_GROUP_ID": ""}));
        stamp_identity(&mut uefn, Some(&identity), "c1");
        assert_eq!(uefn["args"], json!(["host.mjs", "--ducky-run-id", "r1"]));
        assert_eq!(uefn["env"]["DUCKY_CONV_ID"], "c1");
        assert!(uefn["env"].get("DUCKY_GROUP_ID").is_none(), "empty identity values stay off");
        let inner: Value = serde_json::from_str(uefn["env"]["DUCKY_BRIDGE_ARGV"].as_str().unwrap()).unwrap();
        assert_eq!(inner, json!(["ducky.exe", "--mcp", "--ducky-run-id", "r1"]));
    }

    #[test]
    fn launch_env_keeps_the_chat_id() {
        let identity = object(json!({"DUCKY_CONV_ID": "other", "DUCKY_RUN_ID": "r", "DUCKY_MODEL": ""}));
        let env = launch_env(Path::new("p.txt"), "c1", "", Some(&identity), &object(json!({"X": "1"})));
        assert_eq!((env["DUCKY_CONV_ID"].clone(), env["DUCKY_RUN_ID"].clone(), env.contains_key("DUCKY_MODEL")), (json!("c1"), json!("r"), false));
        assert_eq!(env["X"], "1");
    }

    #[test]
    fn the_bridge_hides_behind_node_on_windows_only() {
        let base = object(json!({"command": "C:/Ducky/ducky.exe", "args": ["--mcp"], "env": {"A": "1"}}));
        let host = Path::new("host.mjs");
        let wrapped = hidden_bridge_block(&base, Some("node.exe"), Some(host));
        if cfg!(windows) && std::env::var_os("UEFN_DUCKY_SHARED_MCP_SLOT").is_none() {
            assert_eq!(wrapped["command"], "node.exe");
            assert_eq!(wrapped["env"]["DUCKY_BRIDGE_ARGV"], "[\"C:/Ducky/ducky.exe\", \"--mcp\"]");
        } else {
            assert_eq!(wrapped, base);
        }
        assert_eq!(hidden_bridge_block(&base, None, Some(host)), base);
    }

    #[test]
    fn host_env_lands_last() {
        let servers = object(json!({"uefn": {"command": "x", "env": {"A": "1"}}}));
        let payload = config(servers, "", None, object(json!({"other": {"command": "y"}})), &object(json!({"A": "2"})));
        assert_eq!(payload["mcpServers"]["uefn"]["env"]["A"], "2");
        assert_eq!(payload["mcpServers"]["other"]["command"], "y");
    }

    #[test]
    fn a_claude_code_run_reaches_tools_over_http_and_others_keep_the_relay() {
        let servers = || object(json!({"uefn": {"command": "ducky.exe", "args": ["mcp"], "env": {}}}));
        let claude = object(json!({"DUCKY_CODING_AGENT": "claude_code", "DUCKY_RUN_ID": "r1"}));
        let origin = Some("http://127.0.0.1:4399");
        let uefn = config_at(origin, servers(), "c1", Some(&claude), Map::new(), &Map::new())["mcpServers"]["uefn"].clone();
        assert_eq!(uefn["type"], "http");
        assert!(uefn.get("command").is_none());
        assert!(uefn["url"].as_str().unwrap().starts_with("http://127.0.0.1:4399/mcp/r-"));
        assert!(uefn["headers"]["Authorization"].as_str().unwrap().starts_with("Bearer "));
        let timeout = uefn["timeout"].as_u64().unwrap();
        assert!(timeout > 24 * 60 * 60 * 1000 && timeout <= i32::MAX as u64, "a silent call outlives the CLI's 300 s, in a 32-bit timer");

        let codex = object(json!({"DUCKY_CODING_AGENT": "codex", "DUCKY_RUN_ID": "r2"}));
        let relay = |identity: &Map<String, Value>, origin: Option<&str>| config_at(origin, servers(), "c1", Some(identity), Map::new(), &Map::new())["mcpServers"]["uefn"]["command"].clone();
        assert_eq!(relay(&codex, origin), "ducky.exe", "no HTTP capability");
        assert_eq!(relay(&claude, None), "ducky.exe", "no /mcp served: the relay is the fallback");
        assert_eq!(relay(&object(json!({"DUCKY_CODING_AGENT": "claude_code"})), origin), "ducky.exe", "no run (an IDE's config)");
    }

    /// An agent may run walled: the local secret (S2.5) must reach neither its MCP config
    /// (`/mcp/<run>` has its own per-run token) nor its environment.
    #[test]
    fn a_sandbox_environment_never_holds_it() {
        let servers = object(json!({"uefn": {"command": "ducky.exe", "args": ["mcp"], "env": {}}}));
        let claude = object(json!({"DUCKY_CODING_AGENT": "claude_code", "DUCKY_RUN_ID": "r1"}));
        let payload = config_at(Some("http://127.0.0.1:4399"), servers, "c1", Some(&claude), Map::new(), &Map::new()).to_string();
        let env = Value::Object(launch_env(Path::new("p.txt"), "c1", "", Some(&claude), &Map::new())).to_string();
        for text in [&payload, &env] {
            let low = text.to_lowercase();
            assert!(!low.contains(crate::api::router::SECRET_HEADER) && !low.contains("local_secret") && !low.contains("ducky-secret."), "{text}");
            if let Some(secret) = crate::local_secret() {
                assert!(!text.contains(&secret));
            }
        }
    }

    #[tokio::test]
    async fn files_are_new_each_time() {
        let root = std::env::temp_dir().join(format!("ducky-cli-mcp-{}", crate::api::uuid4()));
        let one = write_prompt(&root, "conversation-123456", "hi").await.unwrap();
        let two = write_prompt(&root, "conversation-123456", "hi").await.unwrap();
        assert_ne!(one, two);
        assert!(one.file_name().unwrap().to_string_lossy().starts_with("ducky-prompt-conversation.")); // the id's first 12, as Python's
        #[allow(clippy::disallowed_methods)] // a test
        let _ = std::fs::remove_dir_all(root);
    }
}
