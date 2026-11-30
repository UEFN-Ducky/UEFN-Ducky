//! The agent's skill index (`backend/skills/skill_index.py`): the index-only prompt and
//! `skill_read_subskill`. Bodies stay lazy. Blocking: call inside `spawn_blocking`, with
//! the call's one [`Pass`].

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::catalog::{read_subskill_body, subskills};
use super::discovery::{normalize_id, Pass, CORE_ID};
use super::selection::{subskill_allowed, Selection};
use crate::search::chunker::{clen, cut, slug, split_sections, splitlines, FENCE, HEADING};
use crate::store::pyjson::{pystr, repr, truthy};

type Fields = Map<String, Value>;
type Allow = Option<BTreeMap<String, Vec<String>>>;

const ALWAYS_ON_PROMPT_CAP: usize = 4000;
const WHOLE_READ_MAX: usize = 12_000;

fn text(v: Option<&Value>) -> String {
    v.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `_pack_origin_tag`: plugin / shipped / store / user.
pub fn pack_origin_tag(manifest: &Fields) -> String {
    let kind = text(manifest.get("kind"));
    match kind.as_str() {
        "plugin" => "plugin".into(),
        "bundled" => "shipped".into(),
        _ if kind == "store" || text(manifest.get("source")) == "store" => "store".into(),
        _ if text(manifest.get("origin")) == "user" || kind == "custom" || kind.is_empty() => "user".into(),
        _ => kind,
    }
}

/// `_subskill_origin_tag`: a ref stamped `user` wins over the pack's provenance.
pub fn subskill_origin_tag(sub: &Fields, pack_tag: &str) -> String {
    let origin = text(sub.get("origin")).trim().to_lowercase();
    if ["user", "store", "shipped", "plugin"].contains(&origin.as_str()) {
        return origin;
    }
    if text(sub.get("id")) == CORE_ID || pack_tag != "user" { pack_tag.into() } else { "shipped".into() }
}

/// `_index_tag_label`.
pub fn tag_label(tag: &str) -> String {
    match tag {
        "user" | "" => "yours".into(),
        other => other.into(),
    }
}

fn is_specialist(pack_id: &str) -> bool {
    let p = pack_id.trim().to_lowercase();
    ["-style", "-mood", "-worlds", "-artist"].iter().any(|s| p.ends_with(s)) || p.starts_with("genre-")
}

/// `_label_with_blurb`: `Label: the start of the description` on one line.
fn label_with_blurb(label: &str, manifest: &Fields, limit: usize) -> String {
    let mut desc = text(manifest.get("description")).split_whitespace().collect::<Vec<_>>().join(" ");
    if desc.is_empty() || [label, ">-", ">", "|"].contains(&desc.as_str()) {
        return label.into();
    }
    if desc.to_lowercase().starts_with(&label.to_lowercase()) {
        desc = desc.chars().skip(clen(label)).collect::<String>().trim_start_matches([' ', ':', '—', '–', '-']).to_string();
    }
    if clen(&desc) > limit {
        let head = cut(&desc, limit);
        let head = head.rsplit_once(' ').map_or(head, |(h, _)| h);
        desc = format!("{}…", head.trim_end_matches([',', ';', ':', '—', '–', '-', ' ']));
    }
    if desc.is_empty() { label.into() } else { format!("{label}: {desc}") }
}

fn collapsed_line(collapsed: &[String], full: bool) -> String {
    let listed = collapsed.iter().take(40).map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ");
    let extra = if collapsed.len() > 40 { format!(" +{} more", collapsed.len() - 40) } else { String::new() };
    if full {
        format!("- blender-styles [shipped] — {} style/mood/world/artist/genre packs: {listed}{extra}. Load one with skill_read_subskill when that look is needed.", collapsed.len())
    } else {
        format!("- blender-styles — {} packs: {listed}{extra}. Load one with skill_read_subskill when needed.", collapsed.len())
    }
}

/// `build_skill_prompt` (`compact` = `build_skill_prompt_compact`). `allow` is the running
/// agent's sub-skill allowlists (Python's `active_enabled_subskills`).
pub fn build_skill_prompt(pass: &Pass, sel: &Selection, allow: &Allow, compact: bool) -> String {
    let mut lines: Vec<String> = if compact {
        vec![
            "## Available skill packs (lazy-loaded)".into(),
            "Find the right file with skill_search(\"<what you need>\"). Call skill_read_subskill(\"<pack_id>\", \"core\") for SKILL.md; omit id to list refs.".into(),
            "Load only what the current task needs. Titles are not the skill — do not invent APIs or files from a title.".into(),
            "Never claim a file exists unless workspace_write_file returned that path this turn.".into(),
            String::new(),
        ]
    } else {
        vec![
            "## Available skill packs (lazy-loaded)".into(),
            "Tags: [yours]=you created, [store]=Store, [shipped]=bundled with app, [plugin]=desktop plugin.".into(),
            "Not sure which pack or file covers it? skill_search(\"<what you need, in plain words>\") returns the matching section and the exact skill_read_subskill call to read it.".into(),
            "Call skill_read_subskill(\"<pack_id>\", \"core\") to load a pack's SKILL.md.".into(),
            "Call skill_read_subskill(\"<pack_id>\") with no id to list its reference files, then load one by id.".into(),
            "Load only what the current task needs — do not fetch every pack.".into(),
            "Always-on rules below are already injected — follow them without re-fetching.".into(),
            String::new(),
        ]
    };
    let (mut any, mut always, mut budget, mut collapsed) = (false, Vec::<String>::new(), ALWAYS_ON_PROMPT_CAP, Vec::<String>::new());
    for pack_id in sel.enabled_packs(&pass.list_pack_ids()) {
        if is_specialist(&pack_id) && !sel.enabled_subskills.contains_key(&pack_id) {
            collapsed.push(pack_id);
            any = true;
            continue;
        }
        let Some(manifest) = pass.load_pack_manifest(&pack_id) else { continue };
        any = true;
        let pack_tag = pack_origin_tag(&manifest);
        let label = Some(text(manifest.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| pack_id.clone());
        lines.push(format!("- `{pack_id}` [{}] — {}", tag_label(&pack_tag), label_with_blurb(&label, &manifest, if compact { 60 } else { 100 })));
        for sub in subskills(&manifest) {
            let sid = text(sub.get("id"));
            if sid.is_empty() || !subskill_allowed(allow.as_ref(), &pack_id, sub) {
                continue;
            }
            if compact {
                lines.push(format!("  - `{sid}`"));
                continue;
            }
            // Non-core always_on bodies go in (capped): the agent gets hard rules up front.
            if sid != CORE_ID && sub.get("always_on").is_some_and(truthy) && budget > 0 {
                let body = read_subskill_body(pass, &pack_id, &sid).unwrap_or_default().trim().to_string();
                if !body.is_empty() {
                    let mut chunk = format!("### {pack_id}/{sid}\n\n{body}");
                    if clen(&chunk) > budget {
                        chunk = format!("{}…", cut(&chunk, budget - 1).trim_end());
                    }
                    budget = budget.saturating_sub(clen(&chunk));
                    always.push(chunk);
                }
            }
            lines.push(format!("  - `{sid}` [{}]", tag_label(&subskill_origin_tag(sub, &pack_tag))));
        }
    }
    if !collapsed.is_empty() {
        lines.push(collapsed_line(&collapsed, !compact));
    }
    if !any {
        return "(no skill packs available)".into();
    }
    if !always.is_empty() {
        lines.extend([String::new(), "## Always-on skill rules (injected)".into(), String::new()]);
        lines.extend(always);
    }
    lines.join("\n")
}

/// `f"{n:,}"`.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `_find_section`: the `##`/`###` section named `section`, case and punctuation ignored.
fn find_section(body: &str, section: &str) -> Option<(String, String)> {
    let want = slug(section);
    let (_, sections) = split_sections(body);
    sections.iter().find(|(h, _)| slug(h) == want).or_else(|| sections.iter().find(|(h, _)| !want.is_empty() && (want.contains(&slug(h)) || slug(h).contains(&want)))).cloned()
}

/// `_fit_whole_sections`: a file too big for one read gives its leading whole sections,
/// then the rest by name with the call that reads each one.
fn fit_whole_sections(body: &str, pid: &str, sid: &str) -> String {
    let lines = splitlines(body);
    let (mut size, mut last_heading, mut current, mut in_code) = (0usize, 0usize, String::new(), false);
    let mut cut_at = None;
    for (i, line) in lines.iter().enumerate() {
        if FENCE.is_match(line) {
            in_code = !in_code;
        } else if !in_code {
            if let Some(m) = HEADING.captures(line) {
                last_heading = i;
                current = m[2].trim().to_string();
            }
        }
        size += clen(line) + 1;
        if size > WHOLE_READ_MAX {
            cut_at = Some(if last_heading > 0 { last_heading } else { i });
            break;
        }
    }
    let Some(at) = cut_at else { return body.to_string() };
    let (intro, rest) = split_sections(&lines[at..].join("\n"));
    let mut names: Vec<String> = rest.iter().map(|(h, t)| format!("- {h} ({} chars)", grouped(clen(t)))).collect();
    if !intro.is_empty() && !current.is_empty() {
        names.insert(0, format!("- {current} (continues past this read)"));
    }
    let call = format!("skill_read_subskill(pack_id=\"{pid}\", subskill_id=\"{sid}\", section=\"<name>\")");
    format!(
        "{}\n\n…This file is {} chars, more than one read holds. Read each part below once, when you need it, with {call}:\n{}",
        lines[..at].join("\n").trim_end(),
        grouped(clen(body)),
        names.join("\n")
    )
}

/// `skill_read_subskill`: a pack's reference list (no `subskill_id`), one file, or one
/// section of it. `denied` and `allow` are the running agent's selection.
pub fn skill_read_subskill(pass: &Pass, pack_id: &str, subskill_id: &str, section: &str, denied: &[String], allow: &Allow) -> Result<String, String> {
    let pid = normalize_id(pack_id).ok_or("Pack id must be lowercase letters, numbers, _ or -")?;
    if denied.contains(&pid) {
        return Ok(format!("ERROR: pack denied for this ducky: {pid}"));
    }
    let Some(manifest) = pass.load_pack_manifest(&pid) else { return Ok(format!("ERROR: pack not found: {pid}")) };
    let pack_label = Some(text(manifest.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| pid.clone());
    if subskill_id.trim().is_empty() {
        let pack_tag = pack_origin_tag(&manifest);
        let mut lines = vec![format!("# {pack_label} reference files"), String::new()];
        for sub in subskills(&manifest).into_iter().filter(|s| s.get("parent_id").is_none_or(|p| p.is_null() || p.as_str() == Some(""))) {
            if !subskill_allowed(allow.as_ref(), &pid, sub) {
                continue;
            }
            let sid = sub.get("id").map(pystr).unwrap_or_default();
            let desc = [text(sub.get("description")), text(sub.get("label")), sid.clone()].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
            lines.push(format!("- `{sid}` [{}]: {desc}", tag_label(&subskill_origin_tag(sub, &pack_tag))));
        }
        return Ok(lines.join("\n"));
    }
    let sid = normalize_id(subskill_id).ok_or("Subskill id must be lowercase letters, numbers, _ or -")?;
    let sub = subskills(&manifest).into_iter().find(|s| s.get("id").map(pystr).as_deref() == Some(sid.as_str())).cloned();
    if let Some(sub) = &sub {
        if !subskill_allowed(allow.as_ref(), &pid, sub) {
            return Ok(format!("ERROR: subskill denied for this ducky: {pid}/{sid}"));
        }
    }
    let body = read_subskill_body(pass, &pid, &sid).unwrap_or_default();
    if body.is_empty() {
        return Ok(format!("ERROR: subskill not found: {pid}/{sid}"));
    }
    let sub_label = sub.as_ref().map(|s| text(s.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| sid.clone());
    let heading = if sid == CORE_ID { format!("## {pack_label}") } else { format!("## {pack_label} — {sub_label}") };
    if !section.trim().is_empty() {
        return Ok(match find_section(&body, section) {
            Some((title, found)) => format!("{heading} > {title}\n\n{}", found.trim()),
            None => {
                let names: Vec<String> = split_sections(&body).1.into_iter().map(|(h, _)| format!("- {h}")).collect();
                let listed = if names.is_empty() { "(this file has no ## sections; read it whole)".to_string() } else { names.join("\n") };
                format!("ERROR: no section {} in {pid}/{sid}. Sections:\n{listed}", repr(&Value::from(section)))
            }
        });
    }
    Ok(format!("{heading}\n\n{}", fit_whole_sections(body.trim(), &pid, &sid)))
}

/// `conversation_skill_text(mutate=False)`: the skill index a chat is made with (its
/// `skill_snapshot`). A snapshot given is kept; else the index of the installed packs minus
/// `disabled_packs`, with `enabled_subskills`' allowlists.
/// ponytail: no `_NEW_CHAT_SKILL_TEXT` cache; one index per new chat is cheap enough.
pub(crate) fn conversation_skill_text(pass: &Pass, disabled_packs: Option<&Value>, enabled_subskills: Option<&Value>, skill_snapshot: &str) -> String {
    if !skill_snapshot.trim().is_empty() {
        return skill_snapshot.to_string();
    }
    let sel = super::selection::merge(None, enabled_subskills, disabled_packs, &pass.list_pack_ids());
    build_skill_prompt(pass, &sel, &None, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blurbs_and_numbers() {
        let m = serde_json::json!({"description": "Niagara:  visual   effects for every emitter and more words here"}).as_object().unwrap().clone();
        assert_eq!(label_with_blurb("Niagara", &m, 20), "Niagara: visual effects for…");
        assert_eq!(grouped(1234567), "1,234,567");
        assert_eq!(grouped(999), "999");
        assert!(is_specialist("noir-style") && is_specialist("genre-rpg") && !is_specialist("verse"));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_new_chat_lists_its_packs_but_not_the_denied_ones() {
        let dir = std::env::temp_dir().join(format!("ducky-skilltext-{}", std::process::id()));
        for id in ["alpha", "beta"] {
            let pack = dir.join(super::super::discovery::SKILL_PACKS_DIR).join(id);
            std::fs::create_dir_all(&pack).unwrap();
            std::fs::write(pack.join(super::super::discovery::PACK_FILE), format!("---\nname: {id} pack\n---\nbody")).unwrap();
        }
        let pass = Pass::with_bundled(&dir, &Default::default(), None);
        let all = conversation_skill_text(&pass, None, None, "");
        assert!(all.contains("`alpha`") && all.contains("`beta`"), "{all}");
        let some = conversation_skill_text(&pass, Some(&serde_json::json!(["beta"])), None, "");
        assert!(some.contains("`alpha`") && !some.contains("`beta`"), "{some}");
        assert_eq!(conversation_skill_text(&pass, None, None, "frozen"), "frozen");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
