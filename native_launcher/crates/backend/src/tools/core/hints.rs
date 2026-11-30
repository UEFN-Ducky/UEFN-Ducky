//! `uefn_editor_python_hints` (`hints.py`): the notes in `editor_api_hints.py`, read from
//! that file at build time so the two backends never drift apart.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::Value;

use super::{arg_str, text};

const SOURCE: &str = include_str!("../../../../../../ducky_app/backend/tools/core/editor_api_hints.py");

/// The source as Python reads it: a Windows checkout's `\r\n` is `\n` in its strings.
static NORMALIZED: LazyLock<String> = LazyLock::new(|| SOURCE.replace("\r\n", "\n"));

/// `NAME = """..."""` blocks of the Python file, each `.strip()`ped.
static HINTS: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut out = HashMap::new();
    let mut rest: &'static str = NORMALIZED.as_str();
    while let Some(at) = rest.find(" = \"\"\"") {
        let name = rest[..at].rsplit('\n').next().unwrap_or_default().trim();
        let body = &rest[at + 6..];
        let Some(end) = body.find("\"\"\"") else { break };
        out.insert(name, body[..end].trim());
        rest = &body[end + 3..];
    }
    out
});

/// `hints_for_topic`: which notes a topic picks, in Python's order.
const TOPICS: &[(&[&str], &[&str])] = &[
    (&["all", "general", ""], &["HINTS_GENERAL"]),
    (&["all", "materials", "material"], &["HINTS_MATERIALS", "HINTS_MATERIAL_END_TO_END"]),
    (&["all", "materials_rainbow", "rainbow"], &["HINTS_MATERIALS_RAINBOW"]),
    (&["all", "actors", "actor"], &["HINTS_ACTORS"]),
    (&["all", "save", "saving", "disk", "uasset", "persist", "assets"], &["HINTS_SAVE_ASSETS"]),
    (&["all", "fort_device_scan", "fort", "verse", "devices"], &["HINTS_FORT_DEVICE_SCAN"]),
    (&["all", "pcg_regenerate", "pcg"], &["HINTS_PCG_REGENERATE"]),
    (&["all", "level_design", "layout", "placement", "spatial"], &["HINTS_LEVEL_DESIGN"]),
    (&["all", "niagara", "vfx", "particles"], &["HINTS_NIAGARA"]),
    (&["all", "data_tables", "datatable", "datatables", "table"], &["HINTS_DATA_TABLES"]),
    (&["all", "scene_graph", "scenegraph", "entity", "entities", "prefab", "prefabs"], &["HINTS_SCENE_GRAPH"]),
    (&["all", "worldgen", "landscape", "terrain", "foliage", "vegetation", "biome", "forest"], &["HINTS_WORLDGEN"]),
    (&["all", "umg", "widget", "widgets", "userwidget", "viewmodel", "view_binding", "viewbinding"], &["HINTS_UMG"]),
];
const FALLBACK: &[&str] = &["HINTS_GENERAL", "HINTS_MATERIALS", "HINTS_ACTORS", "HINTS_SAVE_ASSETS"];

pub fn hints_for_topic(topic: &str) -> String {
    let topic = if topic.is_empty() { "all".to_string() } else { topic.trim().to_lowercase() };
    let mut names: Vec<&str> = TOPICS.iter().filter(|(words, _)| words.contains(&topic.as_str())).flat_map(|(_, names)| names.iter().copied()).collect();
    if names.is_empty() {
        names = FALLBACK.to_vec();
    }
    names.iter().map(|name| HINTS.get(name).copied().unwrap_or_default()).collect::<Vec<_>>().join("\n\n")
}

pub async fn uefn_editor_python_hints(args: Value, _identity: Value) -> Value {
    text(hints_for_topic(&arg_str(&args, "topic")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_topic_note_is_in_the_python_file() {
        for (_, names) in TOPICS {
            for name in *names {
                assert!(HINTS.get(name).is_some_and(|t| !t.is_empty()), "{name}");
            }
        }
        assert_eq!(HINTS.len(), 14);
        assert_eq!(hints_for_topic(" PCG "), HINTS["HINTS_PCG_REGENERATE"]);
        assert_eq!(hints_for_topic("  "), HINTS["HINTS_GENERAL"]);
        assert_eq!(hints_for_topic("nope"), FALLBACK.iter().map(|n| HINTS[n]).collect::<Vec<_>>().join("\n\n"));
        assert!(hints_for_topic("").starts_with(HINTS["HINTS_GENERAL"]) && hints_for_topic("").ends_with(HINTS["HINTS_UMG"]));
    }
}
