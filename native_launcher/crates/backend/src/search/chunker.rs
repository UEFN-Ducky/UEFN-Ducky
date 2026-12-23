//! Skill packs and tools into search rows (`backend/search/chunker.py`): one `pack` row,
//! one `subskill` row per file, one `section` row per `##`/`###` heading and one `tool`
//! row per tool.
//!
//! The rows and their `content_hash` are byte for byte Python's, so an index either
//! backend wrote stays valid for the other. Pure functions over strings and folders.
//! ponytail: record rows are not built here; the plugin record API lives in the Python
//! sidecar, which keeps writing those rows.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};

use crate::skills::discovery::{CORE_ID, PACK_FILE};
use crate::skills::frontmatter::{self, is_space, meta_map, strip, text_or_empty};
use crate::store::pyjson::{dumps, pystr, sorted, truthy};

/// Bump when the rows built from the same files change shape (Python's too).
pub const CHUNKER_VERSION: &str = "4";
pub const SECTION_MAX: usize = 1200;
pub const CODE_BLOCK_MAX: usize = 2400;
pub const SUBSKILL_INTRO: usize = 600;
pub const TOOL_DESC_MAX: usize = 2000;
pub const SNIPPET_MAX: usize = 240;
pub const SEP: &str = " > ";

pub static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(#{2,3})\s+(.+?)\s*#*\s*$").expect("heading"));
pub static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(```|~~~)").expect("fence"));
static SLUG_DROP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9]+").expect("slug"));
static FENCE_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"```[a-zA-Z0-9]*").expect("tag"));
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("spaces"));
static NAME_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[_\-.]+").expect("name separators"));

/// One search row: the fields of Python's `Doc`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Doc {
    pub doc_key: String,
    pub source_key: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub path: String,
    pub summary: String,
    pub origin: String,
    pub plugin_id: String,
    pub pack_id: String,
    pub subskill_id: String,
    pub section: String,
    pub tool_name: String,
    pub scope: String,
    pub meta: Map<String, Value>,
    pub content_hash: String,
}

impl Doc {
    /// The JSON object the store's search repo takes.
    pub fn to_value(&self) -> Value {
        json!({
            "doc_key": self.doc_key, "source_key": self.source_key, "kind": self.kind, "title": self.title,
            "body": self.body, "path": self.path, "summary": self.summary, "origin": self.origin,
            "plugin_id": self.plugin_id, "pack_id": self.pack_id, "subskill_id": self.subskill_id,
            "section": self.section, "tool_name": self.tool_name, "scope": self.scope,
            "meta": self.meta, "content_hash": self.content_hash,
        })
    }

    /// A doc the store gave back (`missing_vectors`).
    pub fn from_value(v: &Value) -> Doc {
        let s = |name: &str| v[name].as_str().unwrap_or_default().to_string();
        Doc {
            doc_key: s("doc_key"), source_key: s("source_key"), kind: s("kind"), title: s("title"), body: s("body"),
            path: s("path"), summary: s("summary"), origin: s("origin"), plugin_id: s("plugin_id"), pack_id: s("pack_id"),
            subskill_id: s("subskill_id"), section: s("section"), tool_name: s("tool_name"), scope: s("scope"),
            meta: v["meta"].as_object().cloned().unwrap_or_default(), content_hash: s("content_hash"),
        }
    }
}

/// Characters, as Python's `len` counts them.
pub fn clen(text: &str) -> usize {
    text.chars().count()
}

/// `text[:n]`.
pub fn cut(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(at, _)| &text[..at])
}

/// Python's `str.splitlines()`.
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if matches!(ch, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&text[start..at]);
            let mut end = at + ch.len_utf8();
            if ch == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
                chars.next();
                end += 1;
            }
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

pub fn slug(text: &str) -> String {
    let out = SLUG_DROP.replace_all(&text.to_lowercase(), "-").trim_matches('-').to_string();
    let out = cut(&out, 60).to_string();
    if out.is_empty() { "section".into() } else { out }
}

/// `sha1` over each part's `json.dumps(part, sort_keys=True, ensure_ascii=False)` and a NUL.
pub fn content_hash(parts: &[Value]) -> String {
    let mut hash = Sha1::new();
    for part in parts {
        hash.update(dumps(&sorted(part)).as_bytes());
        hash.update([0u8]);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// `wire_verse_device_ref` -> `wire verse device ref`.
pub fn words(name: &str) -> String {
    strip(&NAME_SEP.replace_all(name, " ")).to_string()
}

fn finish(mut doc: Doc) -> Doc {
    doc.content_hash = content_hash(&[
        json!(CHUNKER_VERSION), json!(doc.kind), json!(doc.title), json!(doc.path), json!(doc.body),
        json!(doc.summary), Value::Object(doc.meta.clone()), json!(doc.origin), json!(doc.plugin_id),
    ]);
    doc
}

/// What the meaning model reads for one row.
pub fn embed_text(doc: &Doc) -> String {
    if doc.kind == "tool" {
        let lead = text_or_empty(doc.meta.get("description"));
        return strip(&format!("{}\n{lead}", doc.title)).to_string();
    }
    let mut head = if doc.path.is_empty() { doc.title.clone() } else { doc.path.clone() };
    if !doc.title.is_empty() && !head.contains(&doc.title) {
        head = format!("{head}{SEP}{}", doc.title);
    }
    strip(&format!("{head}\n{}", doc.body)).to_string()
}

/// `(intro, [(heading, text)])`; headings inside code blocks are text.
pub fn split_sections(body: &str) -> (String, Vec<(String, String)>) {
    let mut intro: Vec<&str> = Vec::new();
    let mut sections: Vec<(String, Vec<&str>)> = Vec::new();
    let mut in_code = false;
    for line in splitlines(body) {
        if FENCE.is_match(line) {
            in_code = !in_code;
        }
        if !in_code {
            if let Some(m) = HEADING.captures(line) {
                let heading = strip(strip(&m[2]).trim_matches(|c: char| "`*_ ".contains(c))).to_string();
                sections.push((heading, Vec::new()));
                continue;
            }
        }
        match sections.last_mut() {
            Some((_, lines)) => lines.push(line),
            None => intro.push(line),
        }
    }
    let sections = sections.into_iter().map(|(h, lines)| (h, strip(&lines.join("\n")).to_string())).collect();
    (strip(&intro.join("\n")).to_string(), sections)
}

/// Paragraphs, each fenced code block one block.
fn blocks(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut buf: Vec<&str> = Vec::new();
    let mut in_code = false;
    fn flush(buf: &mut Vec<&str>, out: &mut Vec<String>) {
        if !buf.is_empty() {
            out.push(strip(&buf.join("\n")).to_string());
            buf.clear();
        }
    }
    for line in splitlines(text) {
        if FENCE.is_match(line) {
            if !in_code {
                flush(&mut buf, &mut out);
            }
            buf.push(line);
            in_code = !in_code;
            if !in_code {
                flush(&mut buf, &mut out);
            }
            continue;
        }
        if !in_code && strip(line).is_empty() {
            flush(&mut buf, &mut out);
            continue;
        }
        buf.push(line);
    }
    flush(&mut buf, &mut out);
    out.retain(|b| !b.is_empty());
    out
}

/// Pieces of at most SECTION_MAX characters on paragraph boundaries (code up to CODE_BLOCK_MAX).
pub fn split_long(text: &str) -> Vec<String> {
    if clen(text) <= SECTION_MAX {
        return if strip(text).is_empty() { vec![] } else { vec![text.to_string()] };
    }
    let mut pieces = Vec::new();
    let mut cur = String::new();
    for block in blocks(text) {
        let trimmed = block.trim_start_matches(is_space);
        let limit = if trimmed.starts_with("```") || trimmed.starts_with("~~~") { CODE_BLOCK_MAX } else { SECTION_MAX };
        let block = cut(&block, limit).to_string();
        if !cur.is_empty() && clen(&cur) + 2 + clen(&block) > SECTION_MAX {
            pieces.push(std::mem::replace(&mut cur, block));
        } else if cur.is_empty() {
            cur = block;
        } else {
            cur = format!("{cur}\n\n{block}");
        }
    }
    if !cur.is_empty() {
        pieces.push(cur);
    }
    pieces
}

pub fn snippet(text: &str) -> String {
    let one = FENCE_TAG.replace_all(text, " ");
    let one = SPACES.replace_all(&one, " ");
    let one = strip(&one);
    if clen(one) <= SNIPPET_MAX {
        return one.to_string();
    }
    format!("{}…", cut(one, SNIPPET_MAX - 1).trim_end_matches(is_space))
}

fn keywords(meta: &Map<String, Value>) -> String {
    let md = meta_map(meta);
    let raw = [meta.get("keywords"), md.get("keywords")].into_iter().flatten().find(|v| truthy(v)).map(pystr).unwrap_or_default();
    raw.trim_matches(|c| "[] ".contains(c)).to_string()
}

/// Rows for one pack folder (SKILL.md + references/*.md) described by `manifest`.
pub fn pack_docs(pack_id: &str, root: &Path, manifest: &Map<String, Value>, origin: &str, plugin_id: &str) -> Vec<Doc> {
    let source_key = format!("pack:{pack_id}");
    let label = [manifest.get("label")].into_iter().flatten().find(|v| truthy(v)).map(pystr).unwrap_or_else(|| pack_id.to_string());
    let common = |doc: Doc| Doc { source_key: source_key.clone(), origin: origin.into(), plugin_id: plugin_id.into(), pack_id: pack_id.into(), ..doc };
    let description = text_or_empty(manifest.get("description"));
    let mut pack_text = vec![description.clone()];
    let mut sub_labels = Vec::new();
    let mut docs = Vec::new();
    let subs = manifest.get("subskills").and_then(Value::as_array).cloned().unwrap_or_default();
    for sub in subs.iter().filter_map(Value::as_object).filter(|s| s.get("id").is_some_and(truthy)) {
        let sid = pystr(&sub["id"]);
        let rel = sub.get("file").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| if sid == CORE_ID { PACK_FILE.into() } else { format!("references/{sid}.md") });
        let Some(raw) = frontmatter::read(&root.join(&rel)) else { continue };
        let (meta, body) = frontmatter::parse(&raw);
        let sub_label = sub.get("label").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| sid.clone());
        let always_on = sub.get("always_on").is_some_and(truthy) || sid == CORE_ID;
        if sid != CORE_ID {
            sub_labels.push(if sub_label == sid { sub_label.clone() } else { format!("{sub_label} ({sid})") });
        }
        let desc_raw = [sub.get("description"), meta.get("description")].into_iter().flatten().find(|v| truthy(v)).map(pystr).unwrap_or_default();
        let desc = strip(&desc_raw).to_string();
        let kw = keywords(&meta);
        if sid == CORE_ID && !kw.is_empty() {
            pack_text.push(kw.clone());
        }
        let (intro, mut sections) = split_sections(&body);
        let sub_path = if sid != CORE_ID { format!("{label}{SEP}{sub_label}") } else { label.clone() };
        let lead = if !intro.is_empty() {
            intro.clone()
        } else if !sections.is_empty() {
            format!("Sections: {}", sections.iter().map(|(h, _)| h.as_str()).collect::<Vec<_>>().join("; "))
        } else {
            body.clone()
        };
        let lead_cut = strip(cut(&lead, SUBSKILL_INTRO)).to_string();
        let load = text_or_empty(sub.get("load_condition"));
        let sub_body = [desc.as_str(), load.as_str(), kw.as_str(), lead_cut.as_str()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join("\n");
        let mut meta_sub = Map::new();
        meta_sub.insert("file".into(), json!(rel));
        meta_sub.insert("description".into(), json!(desc));
        meta_sub.insert("always_on".into(), json!(always_on));
        docs.push(finish(common(Doc {
            doc_key: format!("skill:{pack_id}/{sid}"), kind: "subskill".into(), title: sub_label.clone(), path: sub_path.clone(),
            body: sub_body, subskill_id: sid.clone(), meta: meta_sub, ..Doc::default()
        })));
        if sections.is_empty() {
            sections = if clen(strip(&body)) > clen(&lead_cut) { vec![(sub_label.clone(), body.clone())] } else { vec![] };
        }
        let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (heading, text) in &sections {
            let base = slug(heading);
            let n = seen.entry(base.clone()).or_insert(0);
            *n += 1;
            let key = if *n == 1 { base } else { format!("{base}-{n}") };
            let mut pieces = split_long(text);
            if pieces.is_empty() && !heading.is_empty() {
                pieces = vec![heading.clone()];
            }
            for (i, piece) in pieces.into_iter().enumerate() {
                let (part_key, title) = if i == 0 { (key.clone(), heading.clone()) } else { (format!("{key}~{}", i + 1), format!("{heading} ({})", i + 1)) };
                let mut meta_sec = Map::new();
                meta_sec.insert("file".into(), json!(rel));
                meta_sec.insert("always_on".into(), json!(always_on));
                docs.push(finish(common(Doc {
                    doc_key: format!("skill:{pack_id}/{sid}#{part_key}"), kind: "section".into(), title,
                    path: format!("{sub_path}{SEP}{heading}"), body: piece, subskill_id: sid.clone(), section: heading.clone(),
                    meta: meta_sec, ..Doc::default()
                })));
            }
        }
    }
    if !sub_labels.is_empty() {
        pack_text.push(format!("Sub-skills: {}", sub_labels.join(", ")));
    }
    let mut meta_pack = Map::new();
    meta_pack.insert("description".into(), json!(description));
    let body = pack_text.into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
    docs.insert(0, finish(common(Doc { doc_key: format!("skill:{pack_id}"), kind: "pack".into(), title: label.clone(), path: label, body, meta: meta_pack, ..Doc::default() })));
    docs
}

fn schema_params(schema: &Value) -> Vec<String> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else { return vec![] };
    props
        .iter()
        .map(|(name, spec)| {
            let desc = spec.get("description").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
            let desc = strip(&desc);
            if desc.is_empty() { name.clone() } else { format!("{name} ({})", cut(desc, 80)) }
        })
        .collect()
}

/// One row per tool. Each input row: name, description, inputSchema, aliases, owner_label
/// (who provides it), owner_about and plugin_id (a desktop plugin owner, if any).
pub fn tool_docs(rows: &[Value]) -> Vec<Doc> {
    let mut docs = Vec::new();
    for row in rows {
        let field = |key: &str| row.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        let name = strip(&field("name")).to_string();
        if name.is_empty() {
            continue;
        }
        let desc = cut(strip(&field("description")), TOOL_DESC_MAX).to_string();
        let (lead, rest) = desc.split_once('\n').unwrap_or((desc.as_str(), ""));
        let aliases: Vec<String> = row["aliases"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
        let (owner, about, plugin_id) = (field("owner_label"), field("owner_about"), field("plugin_id"));
        let params = schema_params(&row["inputSchema"]);
        let title = words(name.split_once("__").map_or(name.as_str(), |(_, tool)| tool));
        let owned = if about.is_empty() { String::new() } else { format!("{}: {about}", owner.strip_prefix("Plugin: ").unwrap_or(&owner)) };
        let also = if aliases.is_empty() { String::new() } else { format!("Also called: {}", aliases.join(", ")) };
        let takes = if params.is_empty() { String::new() } else { format!("Parameters: {}", params.join(", ")) };
        let body = [title.as_str(), strip(rest), owned.as_str(), also.as_str(), takes.as_str()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join("\n");
        let origin = if !plugin_id.is_empty() { "plugin" } else if name.contains("__") { "mcp" } else { "core" };
        let mut meta = Map::new();
        meta.insert("aliases".into(), json!(aliases));
        meta.insert("owner".into(), json!(&owner));
        meta.insert("description".into(), json!(cut(lead, 300)));
        // The first description line is its own keyword column, weighted above the body:
        // inside a long docstring it counted no more than a usage note did.
        docs.push(finish(Doc {
            doc_key: format!("tool:{name}"), source_key: "tools".into(), kind: "tool".into(), title, path: owner, body,
            summary: lead.to_string(), origin: origin.into(), plugin_id, tool_name: name.clone(), meta, ..Doc::default()
        }));
    }
    docs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_is_one_row_named_by_its_words_and_its_first_line() {
        let rows = [
            json!({"name": "workspace_compile_verse", "description": "Build the island's Verse.\nWaits for UEFN.", "aliases": ["build_verse"], "owner_label": "UEFN Ducky",
                   "inputSchema": {"properties": {"wait": {"description": "Seconds to wait"}}}}),
            json!({"name": "epic__spawn_actor", "description": "Place one actor.", "owner_label": "MCP server: epic"}),
            json!({"name": "media_kit_find", "description": "Find a clip.", "plugin_id": "media-kit", "owner_label": "Plugin: Media Kit", "owner_about": "Trailers and clips."}),
            json!({"name": "  ", "description": "no name"}),
        ];
        let docs = tool_docs(&rows);
        assert_eq!(docs.len(), 3, "a row without a name is skipped");
        let verse = &docs[0];
        assert_eq!((verse.doc_key.as_str(), verse.kind.as_str(), verse.title.as_str(), verse.summary.as_str()), ("tool:workspace_compile_verse", "tool", "workspace compile verse", "Build the island's Verse."));
        assert_eq!(verse.body, "workspace compile verse\nWaits for UEFN.\nAlso called: build_verse\nParameters: wait (Seconds to wait)");
        assert_eq!((verse.origin.as_str(), verse.source_key.as_str(), verse.tool_name.as_str()), ("core", "tools", "workspace_compile_verse"));
        assert_eq!(embed_text(verse), "workspace compile verse\nBuild the island's Verse.");
        assert_eq!((docs[1].title.as_str(), docs[1].origin.as_str()), ("spawn actor", "mcp"));
        assert_eq!((docs[2].origin.as_str(), docs[2].plugin_id.as_str()), ("plugin", "media-kit"));
        assert!(docs[2].body.contains("Media Kit: Trailers and clips."), "{}", docs[2].body);
        assert_eq!(docs[0].content_hash.len(), 40);
    }

    #[test]
    fn strings_cut_as_python_cuts_them() {
        assert_eq!(splitlines("a\r\nb\rc\n\nd\n"), vec!["a", "b", "c", "", "d"]);
        assert_eq!(slug("Spawn Pad: Setup!"), "spawn-pad-setup");
        assert_eq!(slug("!!!"), "section");
        assert_eq!(snippet("```verse\nx := 1\n```  y"), "x := 1 y");
        let (intro, sections) = split_sections("intro\n## A ##\ntext\n```\n## not\n```\n### B\nmore");
        assert_eq!(intro, "intro");
        assert_eq!(sections, vec![("A".into(), "text\n```\n## not\n```".into()), ("B".into(), "more".into())]);
        let long = format!("{}\n\n{}", "a".repeat(800), "b".repeat(800));
        assert_eq!(split_long(&long), vec!["a".repeat(800), "b".repeat(800)]);
    }

    #[test]
    fn content_hash_is_pythons() {
        // Python's own hashes are checked by tests/parity/test_search.py.
        assert_eq!(content_hash(&[json!("4")]).len(), 40);
        assert_ne!(content_hash(&[json!({"b": 1, "a": 2})]), content_hash(&[json!("x")]));
        assert_eq!(content_hash(&[json!({"b": 1, "a": 2})]), content_hash(&[json!({"a": 2, "b": 1})]));
    }
}
