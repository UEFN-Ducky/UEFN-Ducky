//! `chat_tool_view(tool_names, paths)` (`plugin_host/chat_view.py`): a tool card's plugin
//! (its name and the panel to open) and signed links for the media files its result names.
//!
//! ponytail: a tool's plugin is the one whose `agent_tools` contribution lists it, as the
//! plugin hosts report them; Python's host also knew owners of tools registered at run
//! time only (`_PLUGIN_TOOL_OWNER`), which no host reports yet.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::workflows::nodes::files::{kind_of, media_url};

const MAX_MEDIA: usize = 12;
const MAX_TOOLS: usize = 64;

/// `bare_tool_name`: `mcp__uefn__imk_render_get` / `uefn.imk_render_get` → `imk_render_get`.
fn bare(name: &str) -> &str {
    let mut text = name.trim();
    for sep in ["__", "/", "."] {
        if let Some(cut) = text.rfind(sep) {
            text = &text[cut + sep.len()..];
        }
    }
    text
}

fn text(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `tool_owner`: `{plugin_id, label, panel_id, panel_title}`, `{}` for Ducky's own tools.
#[allow(clippy::disallowed_methods)] // on a blocking thread
fn owner(data_dir: &Path, contrib: &Value, tool: &str) -> Value {
    let name = bare(tool);
    let listed = |meta: &Value| meta["tools"].as_array().is_some_and(|tools| tools.iter().any(|t| t.as_str().map(str::trim) == Some(name)));
    let pid = contrib["agent_tools"].as_object().and_then(|tools| tools.iter().find(|(_, meta)| listed(meta))).map(|(pid, _)| pid.clone());
    let Some(pid) = pid.filter(|pid| !name.is_empty() && pid != "ducky") else { return json!({}) };
    let manifest: Value = std::fs::read(data_dir.join("uefn_plugins").join(&pid).join("plugin.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let label = Some(text(manifest.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| pid.clone());
    let mut panels = contrib["ui_panels"].as_array().into_iter().flatten();
    let first = panels.find(|row| row["plugin_id"] == pid.as_str() && truthy(&row["id"])).cloned().unwrap_or_default();
    let title = Some(text(first.get("title"))).filter(|t| !t.is_empty()).unwrap_or_else(|| label.clone());
    json!({"plugin_id": pid, "label": label, "panel_id": text(first.get("id")), "panel_title": title})
}

/// `os.path.expandvars(os.path.expanduser(...))` for the `%VAR%`, `$VAR` and `~` a result names.
fn expand(raw: &str) -> String {
    let mut out = raw.to_string();
    if out == "~" || out.starts_with("~/") || out.starts_with("~\\") {
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            out = format!("{}{}", home.to_string_lossy(), &out[1..]);
        }
    }
    let vars = regex::Regex::new(r"%([^%]+)%|\$\{([^}]+)\}|\$([A-Za-z_][A-Za-z0-9_]*)").expect("pattern");
    vars.replace_all(&out, |c: &regex::Captures| {
        let name = c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3)).map_or("", |m| m.as_str());
        std::env::var(name).unwrap_or_else(|_| c[0].to_string())
    })
    .into_owned()
}

/// `media_link`: `{path, url, kind, name}` for one media file on this PC, else None.
#[allow(clippy::disallowed_methods)] // on a blocking thread
fn media_link(data_dir: &Path, raw: &Value) -> Option<Value> {
    let path = expand(text(Some(raw)).trim());
    // `str(Path(...))`: Windows paths print with backslashes.
    let path = if cfg!(windows) { path.replace('/', "\\") } else { path };
    if path.is_empty() || path.chars().count() > 1024 || !Path::new(&path).is_absolute() || !Path::new(&path).is_file() {
        return None;
    }
    let url = media_url(data_dir, &path);
    if url.is_empty() {
        return None;
    }
    let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Some(json!({"path": path, "url": url, "kind": kind_of(&path, "file"), "name": name}))
}

pub(super) async fn chat_tool_view(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let names: Vec<String> = args.get("tool_names").and_then(Value::as_array).into_iter().flatten().take(MAX_TOOLS).map(|n| text(Some(n)).trim().to_string()).collect();
    let paths = args.get("paths").and_then(Value::as_array).cloned().unwrap_or_default();
    let contrib = match crate::plugins::pool() {
        Some(pool) if names.iter().any(|n| !n.is_empty()) => {
            let asked = json!({"method": "get_uefn_plugin_contributions", "args": {}});
            crate::plugins::panel_methods::merge_contributions(pool.broadcast("panel_method", asked, Duration::from_secs(10)).await)
        }
        _ => json!({}),
    };
    let data_dir = api.repos.data_dir().to_path_buf();
    let view = tokio::task::spawn_blocking(move || {
        let mut tools = Map::new();
        for name in names.into_iter().filter(|n| !n.is_empty()) {
            if !tools.contains_key(&name) {
                let row = owner(&data_dir, &contrib, &name);
                tools.insert(name, row);
            }
        }
        let mut media: Vec<Value> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for raw in &paths {
            if media.len() >= MAX_MEDIA {
                break;
            }
            if let Some(mut link) = media_link(&data_dir, raw) {
                if seen.insert(pystr(&link["path"]).to_lowercase()) {
                    link["asked"] = json!(pystr(raw));
                    media.push(link);
                }
            }
        }
        json!({"tools": tools, "media": media})
    });
    view.await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_name_is_its_last_part() {
        assert_eq!(bare("mcp__uefn__imk_render_get"), "imk_render_get");
        assert_eq!(bare(" uefn.imk_render_get "), "imk_render_get");
    }

    #[test]
    fn a_tool_belongs_to_the_plugin_that_lists_it() {
        let contrib = json!({"agent_tools": {"kit": {"tools": ["kit_go"]}}, "ui_panels": [{"plugin_id": "kit", "id": "main", "title": "Kit"}]});
        let dir = std::env::temp_dir();
        assert_eq!(owner(&dir, &contrib, "mcp__uefn__kit_go"), json!({"plugin_id": "kit", "label": "kit", "panel_id": "main", "panel_title": "Kit"}));
        assert_eq!(owner(&dir, &contrib, "workspace_read_file"), json!({}));
    }
}
