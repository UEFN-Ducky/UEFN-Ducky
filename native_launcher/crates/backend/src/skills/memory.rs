//! Project memory (`backend/memory/project.py`): named entries (`entry` or `entry/sub`)
//! shared by a project's duckies, stored in `ducky.db` (`store::memory`).
//!
//! ponytail: the database form only. Python's flat-file form (`memory/projects/<slug>/*.md`)
//! is what its importer moves into the database; read those files here if a PC still
//! runs with `DUCKY_STORE_BACKEND_MEMORY` off.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::api::project_paths::project_slug;
use crate::store::memory::{self as repo, Entry};
use crate::store::pyjson::{pystr, repr};
use crate::store::Store;

const MAX_ENTRY_CHARS: usize = 16_000;
const MAX_DESCRIPTION_CHARS: usize = 140;
const MAX_SLUG_CHARS: usize = 60;
/// The database has no private column: a private entry's author carries this prefix.
const PRIVATE_PREFIX: &str = "private:";

pub type Fields = Map<String, Value>;

/// The rows of one project: `project_slug(project_root)`.
/// ponytail: an empty root is `_no_project`; Python first asks the bridge for the
/// project the calling chat works in, which a panel call never has.
pub fn project_id(project_root: &str) -> String {
    project_slug(project_root)
}

fn decode_author(raw: &str) -> (String, bool) {
    match raw.strip_prefix(PRIVATE_PREFIX) {
        Some(author) => (author.to_string(), true),
        None => (raw.to_string(), false),
    }
}

fn stored_author(author: &str, private: bool) -> String {
    if private { format!("{PRIVATE_PREFIX}{author}") } else { author.to_string() }
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

fn first(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn last(text: &str, n: usize) -> String {
    let skip = chars(text).saturating_sub(n);
    text.chars().skip(skip).collect()
}

fn slugify_part(part: &str) -> Result<String, String> {
    let raw = part.trim().to_lowercase();
    let mut slug: String = raw.chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = first(slug.trim_matches('-'), MAX_SLUG_CHARS).trim_matches('-').to_string();
    if slug.is_empty() {
        return Err(format!("Invalid entry name: {} (needs at least one letter or digit)", repr(&Value::from(part))));
    }
    Ok(slug)
}

/// `entry` or `entry/sub`, each part slugged; deeper nesting is refused.
pub fn slugify_entry_name(name: &str) -> Result<String, String> {
    let spelled = name.replace('\\', "/");
    let parts: Vec<&str> = spelled.split('/').filter(|p| !p.trim().is_empty()).collect();
    if parts.is_empty() {
        return Err(format!("Invalid entry name: {}", repr(&Value::from(name))));
    }
    if parts.len() > 2 {
        return Err(format!("Invalid entry name: {} — one nesting level only (entry or entry/sub, like skills)", repr(&Value::from(name))));
    }
    Ok(parts.into_iter().map(slugify_part).collect::<Result<Vec<_>, _>>()?.join("/"))
}

fn split_slug(slug: &str) -> (&str, &str) {
    slug.split_once('/').unwrap_or((slug, ""))
}

fn civil(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// `%Y-%m-%d %H:%M UTC` for `secs` after the epoch.
fn stamp_at(secs: i64) -> String {
    let (y, m, d) = civil(secs.div_euclid(86_400));
    let rest = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rest / 3600, rest % 3600 / 60)
}

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn now_stamp() -> String {
    stamp_at(now_secs())
}

/// `%Y-%m-%dT%H:%M:%SZ` now.
pub fn iso_now() -> String {
    let secs = now_secs();
    let (y, m, d) = civil(secs.div_euclid(86_400));
    let rest = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// The first non-empty line without its `#`/`-` marks, cut to a description.
fn default_description(content: &str) -> String {
    for line in content.lines() {
        let stripped = line.trim().trim_start_matches(['#', '-', ' ']).trim();
        if !stripped.is_empty() {
            return first(stripped, MAX_DESCRIPTION_CHARS);
        }
    }
    String::new()
}

fn sub_item(name: Value, description: Value, author: &str, private: bool) -> Value {
    let mut item = json!({"name": name, "description": description});
    if private {
        item["private"] = true.into();
        item["author"] = author.into();
    }
    item
}

/// `list_entries`: each entry with its sub index, newest-updated first; no bodies.
pub async fn list_entries(store: &Store, project_root: &str) -> Result<Vec<Value>, String> {
    let mut rows = repo::index(store, project_id(project_root)).await.map_err(|e| e.0)?;
    for row in &mut rows {
        let (author, private) = decode_author(row["author"].as_str().unwrap_or_default());
        row["author"] = author.into();
        row["private"] = private.into();
        let subs: Vec<Value> = row["subs"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|s| {
                let (author, private) = decode_author(s["author"].as_str().unwrap_or_default());
                sub_item(s["name"].clone(), s["description"].clone(), &author, private)
            })
            .collect();
        row["subs"] = subs.into();
    }
    Ok(rows)
}

/// `read_entry`: `entry` (its body and sub index) or `entry/sub` (that sub's body).
pub async fn read_entry(store: &Store, name: &str, project_root: &str) -> Result<Option<Fields>, String> {
    let slug = slugify_entry_name(name)?;
    let (entry, sub) = split_slug(&slug);
    let id = project_id(project_root);
    let Some(row) = repo::get(store, id.clone(), slug.clone()).await.map_err(|e| e.0)? else { return Ok(None) };
    let (author, private) = decode_author(row["author"].as_str().unwrap_or_default());
    let body = pystr(&row["body"]);
    let description = Some(pystr(&row["description"])).filter(|d| !d.is_empty()).unwrap_or_else(|| default_description(&body));
    let mut out = json!({
        "name": slug, "description": description, "author": author, "private": private,
        "updated": row.get("updated").filter(|u| !u.is_null()).map(pystr).unwrap_or_default(), "content": body, "path": "",
    });
    if sub.is_empty() {
        out["subs"] = repo::subs_of(store, id, entry.to_string()).await.map_err(|e| e.0)?.into();
    }
    Ok(out.as_object().cloned())
}

/// `save_entry`: create or replace `entry` or `entry/sub`. `private: None` keeps the
/// entry's flag. A sub of a missing entry first makes that entry an index stub.
pub async fn save_entry(store: &Store, name: &str, content: &str, description: &str, author: &str, project_root: &str, private: Option<bool>) -> Result<Value, String> {
    let slug = slugify_entry_name(name)?;
    let (entry, sub) = split_slug(&slug);
    let mut body = content.trim().to_string();
    if body.is_empty() {
        return Err("content is required".into());
    }
    if chars(&body) > MAX_ENTRY_CHARS {
        body = last(&body, MAX_ENTRY_CHARS);
    }
    let existing = read_entry(store, &slug, project_root).await?;
    let had = |key: &str| existing.as_ref().and_then(|e| e.get(key)).map(pystr).filter(|v| !v.is_empty());
    let description = Some(first(description.trim(), MAX_DESCRIPTION_CHARS)).filter(|d| !d.is_empty()).or_else(|| had("description")).unwrap_or_else(|| default_description(&body));
    let author = Some(author.trim().to_string()).filter(|a| !a.is_empty()).or_else(|| had("author")).unwrap_or_default();
    let updated = now_stamp();
    let is_private = private.unwrap_or_else(|| existing.as_ref().is_some_and(|e| e.get("private") == Some(&Value::Bool(true))));

    let id = project_id(project_root);
    if !sub.is_empty() && repo::get(store, id.clone(), entry.to_string()).await.map_err(|e| e.0)?.is_none() {
        let stub = Entry {
            name: entry.to_string(),
            description: format!("Split memory topic — see its sub-entries (e.g. {slug})"),
            author: author.clone(),
            updated: updated.clone(),
            body: format!("Index topic for `{entry}` — content lives in its sub-entries."),
        };
        repo::put(store, id.clone(), stub).await.map_err(|e| e.0)?;
    }
    let row = Entry { name: slug.clone(), description: description.clone(), author: stored_author(&author, is_private), updated: updated.clone(), body: body.clone() };
    repo::put(store, id, row).await.map_err(|e| e.0)?;
    let mut out = json!({"name": slug, "description": description, "author": author, "updated": updated});
    if is_private {
        out["private"] = "true".into();
    }
    out["chars"] = chars(&body).into();
    out["path"] = "".into();
    Ok(out)
}

/// `append_entry`: an attributed block at the end of `entry` or `entry/sub`, made if
/// missing. A full entry rolls over to `entry/2` (a sub to `entry/sub-2`) and says so.
pub async fn append_entry(store: &Store, name: &str, text: &str, author: &str, description: &str, project_root: &str) -> Result<Value, String> {
    let slug = slugify_entry_name(name)?;
    let note = text.trim();
    if note.is_empty() {
        return Err("text is required".into());
    }
    if chars(note) > MAX_ENTRY_CHARS {
        let error = format!("note too long ({} chars, cap {MAX_ENTRY_CHARS}): split it into sub-entries", chars(note));
        return Ok(json!({"ok": false, "name": slug, "appended_chars": 0, "error": error}));
    }
    let who = author.trim();
    let suffix = if who.is_empty() { String::new() } else { format!(" — {who}") };
    let block = format!("## {}{suffix}\n{note}", now_stamp());
    let (entry, sub) = split_slug(&slug);
    let mut target = slug.clone();
    let mut saved = None;
    for n in 2..1000 {
        let Some(existing) = read_entry(store, &target, project_root).await? else {
            let body = if target == slug { note } else { &block };
            saved = Some(save_entry(store, &target, body, description, author, project_root, None).await?);
            break;
        };
        let body = format!("{}\n\n{block}", pystr(&existing["content"]).trim());
        if chars(&body) <= MAX_ENTRY_CHARS {
            let description = if description.is_empty() { pystr(&existing["description"]) } else { description.to_string() };
            let author = if who.is_empty() { pystr(&existing["author"]) } else { who.to_string() };
            saved = Some(save_entry(store, &target, &body, &description, &author, project_root, None).await?);
            break;
        }
        target = if sub.is_empty() { format!("{entry}/{n}") } else { format!("{entry}/{sub}-{n}") };
    }
    let Some(Value::Object(mut out)) = saved else {
        return Ok(json!({"ok": false, "name": slug, "appended_chars": 0, "error": format!("entry full ({MAX_ENTRY_CHARS} chars): save a sub-entry")}));
    };
    out.insert("ok".into(), true.into());
    out.insert("appended_chars".into(), chars(note).into());
    if target != slug {
        out.insert("note".into(), format!("{slug} is full ({MAX_ENTRY_CHARS} chars); this note was stored in {target}.").into());
        out.insert("rolled_over".into(), target.into());
    }
    Ok(Value::Object(out))
}

/// `delete_entry`: `entry` with all its subs, or one `entry/sub`.
pub async fn delete_entry(store: &Store, name: &str, project_root: &str) -> Result<bool, String> {
    let slug = slugify_entry_name(name)?;
    let with_subs = split_slug(&slug).1.is_empty();
    Ok(repo::delete(store, project_id(project_root), slug, with_subs).await.map_err(|e| e.0)? > 0)
}

/// Entries whose names start with these lead the index, in this order.
pub const CORE_PREFIXES: [&str; 6] = ["team-workflow", "decision", "architecture", "bug", "git", "testing"];
const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "that", "this", "into", "when", "then", "than", "what", "your", "you", "are", "was", "were", "has", "have",
    "not", "but", "all", "any", "its", "his", "her", "our", "out", "use", "one", "two", "can", "will", "via", "per",
];

/// `_words`: the lowercase words of 3+ letters that are not stop words, a plural `s` dropped.
fn words(text: &str) -> std::collections::HashSet<String> {
    let lower = text.to_lowercase();
    lower
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|w| w.len() >= 3 && !STOPWORDS.contains(w))
        .map(|w| if w.len() > 4 && w.ends_with('s') && !w.ends_with("ss") { w[..w.len() - 1].to_string() } else { w.to_string() })
        .collect()
}

fn score(task: &std::collections::HashSet<String>, name: &str, description: &str) -> usize {
    if task.is_empty() {
        return 0;
    }
    task.intersection(&words(&format!("{} {description}", name.replace('/', " ")))).count()
}

fn core_rank(name: &str) -> Option<usize> {
    let top = name.split('/').next().unwrap_or_default();
    CORE_PREFIXES.iter().position(|p| top == *p || top.starts_with(&format!("{p}-")))
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// `index_markdown`: one line per entry (subs indented beneath), never bodies. Private
/// entries show only to their author (`private_author`). Core prefixes first, then
/// entries matching `task`, then the rest newest first.
pub fn index_markdown(entries: &[Value], max_entries: usize, max_chars: usize, task: &str, private_author: &str) -> String {
    let me = private_author.trim().to_lowercase();
    let visible = |item: &Value| item.get("private") != Some(&Value::Bool(true)) || (!me.is_empty() && s(&item["author"]).trim().to_lowercase() == me);
    let task_words = words(task);
    let mut ranked: Vec<((u8, i64, usize, usize), &Value, Vec<&Value>)> = Vec::new();
    for (pos, e) in entries.iter().filter(|e| visible(e)).enumerate() {
        let mut subs: Vec<(usize, &Value)> = e["subs"].as_array().into_iter().flatten().filter(|s| visible(s)).map(|sub| (score(&task_words, &s(&sub["name"]), &s(&sub["description"])), sub)).collect();
        subs.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
        let best = subs.iter().map(|(n, _)| *n).chain([score(&task_words, &s(&e["name"]), &s(&e["description"]))]).max().unwrap_or(0) as i64;
        let key = match core_rank(&s(&e["name"])) {
            Some(core) => (0, -best, core, pos),
            None if best > 0 => (1, -best, 0, pos),
            None => (2, 0, 0, pos),
        };
        ranked.push((key, e, subs.into_iter().map(|(_, sub)| sub).collect()));
    }
    ranked.sort_by_key(|(key, _, _)| *key);
    let total: usize = ranked.iter().map(|(_, _, subs)| 1 + subs.len()).sum();
    // Room for the trailer line, so the whole index stays within max_chars.
    let budget = max_chars.saturating_sub(70);
    let (mut lines, mut used, mut shown) = (Vec::new(), 0usize, 0usize);
    'entries: for (_, e, subs) in ranked.iter().take(max_entries) {
        let mut own = vec![format!("- {} — {}", s(&e["name"]), s(&e["description"]))];
        own.extend(subs.iter().map(|sub| format!("  - {} — {}", s(&sub["name"]), s(&sub["description"]))));
        for line in own {
            if used + chars(&line) > budget {
                break 'entries;
            }
            used += chars(&line) + 1;
            lines.push(line);
            shown += 1;
        }
    }
    if shown < total {
        lines.push(format!("- …{} more entries left out — project_memory_list has them all", total - shown));
    }
    lines.join("\n")
}

/// `suggest_entries`: the names (subs too) whose name and description share the most of
/// `text`'s words, two at least (one when the text has only one).
pub fn suggest_entries(entries: &[Value], text: &str, limit: usize) -> Vec<String> {
    let task = words(text);
    if task.is_empty() || limit == 0 {
        return Vec::new();
    }
    let need = task.len().min(2);
    let mut scored: Vec<(std::cmp::Reverse<usize>, usize, String)> = Vec::new();
    let mut pos = 0;
    for e in entries.iter().filter(|e| e.get("private") != Some(&Value::Bool(true))) {
        for item in std::iter::once(e).chain(e["subs"].as_array().into_iter().flatten()) {
            if item.get("private") == Some(&Value::Bool(true)) {
                continue;
            }
            let n = score(&task, &s(&item["name"]), &s(&item["description"]));
            if n >= need {
                scored.push((std::cmp::Reverse(n), pos, s(&item["name"])));
            }
            pos += 1;
        }
    }
    scored.sort();
    scored.into_iter().take(limit).map(|(_, _, name)| name).collect()
}

/// How many best-fitting notes a member's task names (`suggest_entries`' default).
pub const TEAM_SUGGESTED: usize = 3;
const TEAM_WORKFLOW: &str = "team-workflow/";

/// The notes a team member's task names (`team_keeper._read_first`): the ones that fit
/// its work, then every shared `team-workflow/` note, each once, so a member starts from
/// what the team already learned. Private notes stay out.
pub fn team_memory_names(entries: &[Value], text: &str) -> Vec<String> {
    let mut out = suggest_entries(entries, text, TEAM_SUGGESTED);
    for e in entries.iter().filter(|e| e.get("private") != Some(&Value::Bool(true))) {
        for item in std::iter::once(e).chain(e["subs"].as_array().into_iter().flatten()) {
            let name = s(&item["name"]);
            if item.get("private") != Some(&Value::Bool(true)) && name.starts_with(TEAM_WORKFLOW) && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// `estimate_tokens`: about four characters a token.
pub fn estimate_tokens(text: &str) -> usize {
    chars(text).div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_ranks_core_then_task() {
        let entries = vec![
            json!({"name": "misc", "description": "Shop prices", "private": false, "author": "", "subs": []}),
            json!({"name": "bug", "description": "Bugs", "private": false, "author": "", "subs": [{"name": "bug/stat", "description": "stat loop"}]}),
            json!({"name": "mine", "description": "secret", "private": true, "author": "Ann", "subs": []}),
            json!({"name": "spawns", "description": "Spawn pads and teams", "private": false, "author": "", "subs": []}),
        ];
        assert_eq!(index_markdown(&entries, 60, 3000, "spawn pads", ""), "- bug — Bugs\n  - bug/stat — stat loop\n- spawns — Spawn pads and teams\n- misc — Shop prices");
        assert!(index_markdown(&entries, 60, 3000, "", "ann").contains("- mine — secret"));
        assert_eq!(index_markdown(&entries, 60, 90, "", ""), "- bug — Bugs\n- …3 more entries left out — project_memory_list has them all");
        assert_eq!(suggest_entries(&entries, "spawn pads please", 3), vec!["spawns"]);
        assert_eq!(words("Spawns the class glass"), ["spawn", "class", "glass"].map(String::from).into_iter().collect());
    }

    #[test]
    fn a_members_task_names_the_notes_that_fit_it_then_the_team_workflow_ones() {
        let entries = vec![
            json!({"name": "shop", "description": "Shop prices", "private": false, "author": "", "subs": []}),
            json!({"name": "team-workflow", "description": "How the team works", "private": false, "author": "", "subs": [
                {"name": "team-workflow/git-and-worktrees", "description": "No branches, own worktree"},
                {"name": "team-workflow/mine", "description": "secret", "private": true, "author": "Ann"}]}),
            json!({"name": "signing", "description": "Plugin signing keys and the release signature", "private": false, "author": "", "subs": []}),
        ];
        let task = "Check the plugin signing before release";
        assert_eq!(team_memory_names(&entries, task), ["signing", "team-workflow/git-and-worktrees"]);
        // A project without notes names none.
        assert!(team_memory_names(&[], task).is_empty());
    }

    #[test]
    fn slugs_like_python() {
        assert_eq!(slugify_entry_name("Team Workflow/Git & Worktrees").unwrap(), "team-workflow/git-worktrees");
        assert_eq!(slugify_entry_name("  a\\b ").unwrap(), "a/b");
        assert_eq!(slugify_entry_name("x/y/z").unwrap_err(), "Invalid entry name: 'x/y/z' — one nesting level only (entry or entry/sub, like skills)");
        assert_eq!(slugify_entry_name("!!!").unwrap_err(), "Invalid entry name: '!!!' (needs at least one letter or digit)");
        assert_eq!(chars(&slugify_entry_name(&"a".repeat(80)).unwrap()), MAX_SLUG_CHARS);
    }

    #[test]
    fn stamps_and_descriptions() {
        assert_eq!(stamp_at(0), "1970-01-01 00:00 UTC");
        assert_eq!(stamp_at(1_795_000_000), "2026-11-18 11:06 UTC");
        assert_eq!(default_description("\n\n## - Heading here\nbody"), "Heading here");
        assert_eq!(decode_author("private:Ann"), ("Ann".into(), true));
        assert_eq!(stored_author("Ann", false), "Ann");
    }
}
