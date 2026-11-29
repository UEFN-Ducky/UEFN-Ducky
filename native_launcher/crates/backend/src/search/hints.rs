//! Skill hints for a user turn (`backend/search/hints.py`): the few sections that best
//! match what the person asked, for the turn's live context (never the system prompt, so
//! the cached prompt prefix stays byte-identical). A hint is only given when the top
//! match is clearly relevant; chit-chat ("continue", "did you finish?") gets none.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value};

use super::{embedder, indexer, query};
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::store::search::title_words;

const MAX_CHARS: usize = 400;
const MIN_TEXT: usize = 8;
const QUERY_CHARS: usize = 600;
// A hit counts when its meaning score is high, or when keywords and meaning agree.
// Calibrated on backend/search/eval (agent questions vs everyday chat lines).
const MEANING_ALONE: f64 = 0.52;
const MEANING_WITH_KEYWORD: f64 = 0.40;
const KEYWORD_RANK: i64 = 5;
const LEAD: &str = "Skill sections that may help with this request (read one only if you need it): ";

static TEAMWORK: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"\b(teams?|group|lead|leads|leader|swarm|together|parallel|same time|delegate|split)\b").case_insensitive(true).build().expect("teamwork")
});

fn relevant(row: &Value, has_model: bool) -> bool {
    let kw = row["match"]["keyword_rank"].as_i64();
    match row["match"]["meaning"].as_f64() {
        // Not even among the 50 closest by meaning: with the model loaded that is a stray word.
        None => kw.is_some_and(|k| k <= 3) && !has_model,
        Some(meaning) => meaning >= MEANING_ALONE || (kw.is_some_and(|k| k <= KEYWORD_RANK) && meaning >= MEANING_WITH_KEYWORD),
    }
}

fn label(row: &Value) -> String {
    let pack = pystr(&row["pack"]);
    if row["kind"] == "pack" {
        return pack;
    }
    let name = format!("{pack}/{}", pystr(&row["subskill"]));
    match row["section"].as_str().filter(|s| !s.is_empty()) {
        Some(section) => format!("{name} > {section}"),
        None => name,
    }
}

/// `re.split(r"(?<=[.?!])\s+", text)`.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut prev, mut chars) = (0, '\0', text.char_indices().peekable());
    while let Some((at, c)) = chars.next() {
        if c.is_whitespace() && matches!(prev, '.' | '?' | '!') {
            let mut end = at + c.len_utf8();
            while let Some(&(next_at, next)) = chars.peek().filter(|(_, n)| n.is_whitespace()) {
                end = next_at + next.len_utf8();
                chars.next();
            }
            out.push(&text[start..at]);
            start = end;
            prev = ' ';
            continue;
        }
        prev = c;
    }
    out.push(&text[start..]);
    out
}

/// The sentence the request is about: the first with three or more content words.
/// Later sentences are often about the answer ("reply in three lines"), and searched with
/// the rest they pulled the hint toward Ducky's own how-to sections.
fn focus(text: &str) -> String {
    sentences(text).into_iter().find(|s| title_words(s).split_whitespace().count() >= 3).map_or_else(|| text.to_string(), |s| s.trim().to_string())
}

/// A request about working together names ducky roles as duckies: "a team of 2 Verse
/// Coders" is a team of duckies, not Verse's game teams.
fn duckies_named(text: &str, names: &[String]) -> String {
    if !TEAMWORK.is_match(text) {
        return text.to_string();
    }
    let mut names: Vec<&String> = names.iter().collect::<HashSet<_>>().into_iter().collect();
    if names.is_empty() {
        return text.to_string();
    }
    names.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()).then(a.cmp(b)));
    let roles: Vec<String> = names.iter().map(|n| regex::escape(n)).collect();
    let Ok(pattern) = RegexBuilder::new(&format!(r"\b(?:{})s?\b", roles.join("|"))).case_insensitive(true).build() else { return text.to_string() };
    pattern.replace_all(text, |c: &regex::Captures| format!("ducky {}", &c[0])).into_owned()
}

/// The search context: the chat's own skill selection when there is a chat.
/// ponytail: without one, Python reads the running turn's selection; the Rust turn loop
/// passes its chat, so only the plugin switches apply here.
async fn context(api: &Arc<Api>, conv: Option<&Map<String, Value>>) -> query::Context {
    let mut ctx = query::Context { enabled_plugins: Some(indexer::enabled_plugins(&api.repos).await), ..query::Context::default() };
    let Some(conv) = conv.cloned() else { return ctx };
    let Ok(settings) = async { api.repos.settings().await?.load_fields().await }.await else { return ctx };
    let Ok(sel) = crate::skills::on_pass(api, move |pass| crate::skills::selection::for_conversation(&conv, &settings, &pass.list_pack_ids())).await else { return ctx };
    ctx.disabled_packs.extend(sel.disabled_packs);
    if !sel.enabled_subskills.is_empty() {
        ctx.enabled_subskills = Some(sel.enabled_subskills.into_iter().map(|(k, v)| (k, v.into_iter().collect())).collect::<HashMap<_, _>>());
    }
    ctx
}

/// One short block naming the best sections for `user_text`, or "" when none is clear.
/// Only for the person's own requests: never for a message Ducky sends (`[Ducky] …`, or
/// any prompt of a workflow step: `from_workflow`).
pub async fn skill_hint(api: &Arc<Api>, user_text: &str, conv: Option<&Map<String, Value>>, from_workflow: bool, limit: usize) -> String {
    let text = user_text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() < MIN_TEXT || text.starts_with("[Ducky]") || from_workflow {
        return String::new();
    }
    let names: Vec<String> = match TEAMWORK.is_match(&text) {
        true => crate::api::chats::for_teams::list_agent_profiles_available(api).await.unwrap_or_default().iter().filter(|p| truthy(&p["name"])).map(|p| pystr(&p["name"]).trim().to_string()).filter(|n| !n.is_empty()).collect(),
        false => Vec::new(),
    };
    let text = duckies_named(&text, &names);
    indexer::maybe_refresh(&api.repos, Duration::ZERO).await;
    let ctx = context(api, conv).await;
    let Ok(store) = api.repos.store().await else { return String::new() };
    let has_model = tokio::task::spawn_blocking(|| embedder::get().is_some()).await.unwrap_or(false);
    let first = |s: &str| s.chars().take(QUERY_CHARS).collect::<String>();
    let focused = focus(&text);
    let search = |q: String| {
        let ctx = ctx.clone();
        async move { query::search(store, query::Ask::skills(&q, limit), &ctx).await.map(|rows| rows.into_iter().filter(|r| relevant(r, has_model)).collect::<Vec<_>>()) }
    };
    let Ok(mut rows) = search(first(&focused)).await else { return String::new() };
    if rows.is_empty() && focused != text {
        let Ok(again) = search(first(&text)).await else { return String::new() };
        rows = again;
    }
    if rows.is_empty() {
        return String::new();
    }
    let (mut parts, mut used) = (Vec::new(), 0);
    for row in &rows {
        let piece = format!("{} — {}", label(row), row["read"].as_str().unwrap_or_default());
        let size = piece.chars().count();
        if used + size > MAX_CHARS && !parts.is_empty() {
            break;
        }
        parts.push(piece);
        used += size;
    }
    format!("{LEAD}{}", parts.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences_split_after_stops() {
        assert_eq!(sentences("Make a pad.  Then stop! ok? end"), vec!["Make a pad.", "Then stop!", "ok?", "end"]);
        assert_eq!(sentences("no stop here"), vec!["no stop here"]);
    }

    #[test]
    fn roles_become_duckies_only_in_teamwork() {
        let names = vec!["Verse Coder".to_string(), "Coder".to_string()];
        assert_eq!(duckies_named("a team of 2 verse coders", &names), "a team of 2 ducky verse coders");
        assert_eq!(duckies_named("as a verse coder", &names), "as a verse coder");
    }

    #[test]
    fn relevance_needs_meaning_or_agreement() {
        let row = |kw: Value, meaning: Value| serde_json::json!({"match": {"keyword_rank": kw, "meaning": meaning}});
        assert!(relevant(&row(Value::Null, 0.6.into()), true));
        assert!(relevant(&row(4.into(), 0.45.into()), true));
        assert!(!relevant(&row(6.into(), 0.45.into()), true));
        assert!(relevant(&row(2.into(), Value::Null), false) && !relevant(&row(2.into(), Value::Null), true));
    }
}
