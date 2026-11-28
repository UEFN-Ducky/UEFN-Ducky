//! The per-run MCP config and prompt file a CLI launches with (`coding_agents/mcp_inject.py`).
//!
//! The `uefn` server block comes from the caller (`mcp_block.build_uefn_server_block`, the
//! panel's settings); this stamps the run's identity on it and writes the file the CLI reads.
//! The file can hold the agent host's pipe token: it goes under Ducky's data folder only,
//! never into a log.
//! ponytail: the node wrapper that hides the bridge's console (`_windows_hidden_bridge_block`)
//! and the system prompt stay with the settings and skills code that build them.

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

/// `{"mcpServers": servers}` for one run: `uefn` stamped, `extra` added, then the agent
/// host's `host_env` on `uefn`'s env last.
pub fn config(mut servers: Map<String, Value>, conv_id: &str, identity: Option<&Map<String, Value>>, extra: Map<String, Value>, host_env: &Map<String, Value>) -> Value {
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
    json!({"mcpServers": servers})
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
    fn host_env_lands_last() {
        let servers = object(json!({"uefn": {"command": "x", "env": {"A": "1"}}}));
        let payload = config(servers, "", None, object(json!({"other": {"command": "y"}})), &object(json!({"A": "2"})));
        assert_eq!(payload["mcpServers"]["uefn"]["env"]["A"], "2");
        assert_eq!(payload["mcpServers"]["other"]["command"], "y");
    }

    #[tokio::test]
    async fn files_are_new_each_time() {
        let root = std::env::temp_dir().join(format!("ducky-cli-mcp-{}", crate::api::uuid4()));
        let one = write_prompt(&root, "conversation-123456", "hi").await.unwrap();
        let two = write_prompt(&root, "conversation-123456", "hi").await.unwrap();
        assert_ne!(one, two);
        assert!(one.file_name().unwrap().to_string_lossy().starts_with("ducky-prompt-conversation-."));
        #[allow(clippy::disallowed_methods)] // a test
        let _ = std::fs::remove_dir_all(root);
    }
}
