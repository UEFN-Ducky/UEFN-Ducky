//! `reference_sources.py`: live @ / / rows plugins add (a Kanban plugin lists its boards).
//!
//! A plugin declares `contributes.chat.reference_sources = [{id, rpc, panel, label?, group?,
//! trigger?, icon?, refresh_on?}]` and registers that panel RPC; `refresh_on` names the
//! plugin's own push events (`kanban_changed`) that make Ducky ask again at once; it returns
//! `[{id, label, description?, icon?}]`. Each item becomes a reference
//! `plugin:<plugin>/<panel>:<item>` that opens the plugin's panel on that item. Ducky asks
//! again every time the catalog reloads.

use std::collections::BTreeSet;

use serde_json::{json, Value};

use super::text;
use crate::store::pyjson::{pystr, truthy};

/// Per source; a plugin with thousands of items lists the ones that matter.
const MAX_ROWS: usize = 200;

/// `[A-Za-z0-9_.-]+` plus, for event names, `extra`.
fn word(text: &str, extra: &[u8]) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-') || extra.contains(&b))
}

fn icon(raw: Option<&Value>, fallback: &str) -> String {
    let text = text(raw).trim().to_string();
    let web = |scheme: &str| text.get(..scheme.len()).is_some_and(|head| head.eq_ignore_ascii_case(scheme));
    if text.starts_with("data:image/") || web("http://") || web("https://") {
        return text;
    }
    if !text.is_empty() && text.chars().count() <= 4 {
        return text; // an emoji
    }
    fallback.to_string()
}

/// `_row`: one listed item as a reference of `source`; `None` drops it.
pub fn row(item: &Value, source: &Value) -> Option<Value> {
    let item = item.as_object()?;
    let item_id = text(item.get("id")).trim().to_string();
    let label = Some(text(item.get("label"))).filter(|label| !label.is_empty()).unwrap_or_else(|| text(item.get("name"))).trim().to_string();
    if label.is_empty() || !word(&item_id, b"") {
        return None;
    }
    let pid = pystr(&source["plugin_id"]);
    let panel = pystr(&source["panel"]).trim().to_lowercase();
    let group = [text(source.get("group")), text(source.get("label"))].into_iter().find(|g| !g.is_empty()).unwrap_or_else(|| pid.clone());
    let group = Some(group.trim().to_string()).filter(|g| !g.is_empty()).unwrap_or_else(|| "Plugins".to_string());
    let href = format!("plugin:{pid}/{panel}:{item_id}");
    let mut out = json!({
        "trigger": if source.get("trigger") == Some(&json!("@")) { "@" } else { "/" },
        "id": href.clone(),
        "label": label,
        "group": group,
        "href": href,
        "plugin_id": pid,
    });
    let description = text(item.get("description")).trim().to_string();
    if !description.is_empty() {
        out["description"] = description.chars().take(200).collect::<String>().into();
    }
    let icon = icon(item.get("icon"), &text(source.get("icon")));
    if !icon.is_empty() {
        out["icon_url"] = icon.into();
    }
    Some(out)
}

/// `refresh_events`: push event types after which the menu asks the plugins again.
pub fn refresh_events(sources: &[Value]) -> Vec<String> {
    let mut out = BTreeSet::new();
    for source in sources {
        let raw = source.get("refresh_on").unwrap_or(&Value::Null);
        let names: Vec<&Value> = match raw {
            Value::Array(list) => list.iter().collect(),
            one => vec![one],
        };
        for name in names {
            if let Value::String(name) = name {
                if word(name, b":") {
                    out.insert(name.clone());
                }
            }
        }
    }
    out.into_iter().collect()
}

/// `list_plugin_references` on each source's RPC answer (in the same order). A source that
/// failed adds nothing; the rest still list.
pub fn listing(sources: &[Value], replies: Vec<Result<Value, String>>) -> Vec<Value> {
    let mut rows = Vec::new();
    for (source, reply) in sources.iter().zip(replies) {
        let Ok(listed) = reply else { continue };
        let listed = match listed {
            Value::Object(map) => [map.get("items"), map.get("rows")].into_iter().flatten().find(|v| truthy(v)).cloned().unwrap_or_else(|| json!([])),
            other => other,
        };
        let Value::Array(items) = listed else { continue };
        rows.extend(items.iter().take(MAX_ROWS).filter_map(|item| row(item, source)));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_items_become_references() {
        let sources = [
            json!({"id": "boards", "rpc": "boards_for_chat", "panel": "Board", "label": "Kanban", "icon": "data:image/svg+xml;base64,AA", "plugin_id": "kanban", "refresh_on": ["kanban_changed", "bad event!"]}),
            json!({"id": "wrapped", "rpc": "wrapped", "panel": "main", "trigger": "@", "plugin_id": "people", "refresh_on": "notes_changed"}),
        ];
        let replies = vec![
            Ok(json!([{"id": "b123", "label": "Limo backlog", "description": "12 cards"}, {"id": "bad id!", "label": "Dropped"}, {"id": "b9", "name": "Art", "icon": "🎨"}])),
            Ok(json!({"items": [{"id": "p1", "label": "Mr Apple"}]})),
        ];
        let rows = listing(&sources, replies);
        let labels: Vec<&Value> = rows.iter().map(|r| &r["label"]).collect();
        assert_eq!(labels, [&json!("Limo backlog"), &json!("Art"), &json!("Mr Apple")]);
        assert_eq!((&rows[0]["href"], &rows[0]["group"], &rows[0]["trigger"]), (&json!("plugin:kanban/board:b123"), &json!("Kanban"), &json!("/")));
        assert_eq!(rows[1]["icon_url"], "🎨");
        assert_eq!((&rows[2]["trigger"], &rows[2]["group"]), (&json!("@"), &json!("people")));
        assert_eq!(refresh_events(&sources), ["kanban_changed", "notes_changed"]);
    }
}
