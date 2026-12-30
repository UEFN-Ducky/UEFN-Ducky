//! `ducky_token_audit` (`tools/core/token_audit.py` + `agent/usage_audit.py`): what a
//! project's Claude Code chats cost, from Claude Code's own session logs.
//!
//! One call counts once by (message.id, requestId) and one tool call once by its id: the
//! logs' `api-request-blob` rows copy earlier messages. A compaction starts a new read ledger.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::{arg_bool, arg_int, arg_str, error, text, tool_json, Access};
use crate::store::pyjson::{int, pystr, sorted, truthy};

/// $ per million tokens: input, output, cache read. Cache writes are 1.25x input (5 min
/// tier) or 2x input (1 h tier), from each call's own cache_creation split.
const PRICES: [(&str, (f64, f64, f64)); 5] = [
    ("claude-opus-5-6", (4.0, 20.0, 0.20)),
    ("claude-opus-5-5", (4.0, 20.0, 0.20)),
    ("claude-sonnet-5-6", (2.0, 10.0, 0.10)),
    ("claude-sonnet-5-5", (2.0, 10.0, 0.10)),
    ("claude-fable-5-2", (8.0, 40.0, 0.20)),
];
const BUCKETS: [(i64, &str); 4] = [(50_000, "<50K"), (100_000, "50-100K"), (200_000, "100-200K"), (400_000, "200-400K")];
const ORDER: [&str; 5] = ["<50K", "50-100K", "100-200K", "200-400K", "400K+"];
const READS: [&str; 10] = ["workspace_read_file", "workspace_read_files", "view_image", "skill_read_subskill", "unreal__describe_toolset", "unreal__describe_toolsets", "unreal__describe_tools", "ducky_read_tool_spill", "get_verse_api", "search_verse_digest"];

/// Claude Code keeps a project's sessions in `~/.claude/projects/<path, : \ / space as ->`.
pub fn claude_log_dir(project_root: &str, home: &Path) -> PathBuf {
    let slug: String = project_root.trim_end_matches(['\\', '/']).chars().map(|c| if matches!(c, ':' | '\\' | '/' | ' ') { '-' } else { c }).collect();
    home.join(".claude").join("projects").join(slug)
}

/// An island's Content folder stands for the island: Claude Code runs in the island's own folder.
#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn log_root<'a>(project_root: &'a str, home: &Path) -> &'a str {
    match project_root.trim_end_matches(['\\', '/']).rsplit_once(['\\', '/']) {
        Some((island, last)) if last.eq_ignore_ascii_case("content") && !claude_log_dir(project_root, home).is_dir() => island,
        _ => project_root,
    }
}

fn bucket(ctx: i64) -> &'static str {
    BUCKETS.iter().find(|(limit, _)| ctx < *limit).map_or("400K+", |(_, name)| name)
}

fn price(model: &str) -> Option<(f64, f64, f64)> {
    PRICES.iter().find(|(m, _)| *m == model).map(|(_, p)| *p)
}

fn call_cost((inp, out, read): (f64, f64, f64), usage: &Value) -> f64 {
    let n = |name: &str| int(&usage[name]) as f64;
    let one_hour = int(&usage["cache_creation"]["ephemeral_1h_input_tokens"]) as f64;
    (n("input_tokens") * inp + n("output_tokens") * out + one_hour * inp * 2.0 + (n("cache_creation_input_tokens") - one_hour) * inp * 1.25 + n("cache_read_input_tokens") * read) / 1e6
}

/// Python's `round(x, places)`. ponytail: rounds the scaled float, so a tie that Python
/// sees below .5 in binary can land one cent apart.
fn round(x: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (x * scale).round_ties_even() / scale
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// `datetime.fromisoformat(ts.replace("Z", "+00:00")).timestamp()`, 0 when it isn't one.
/// ponytail: a time with no offset is read as UTC (Python reads it as local time).
fn when(row: &Value) -> f64 {
    let ts = arg_str(row, "timestamp");
    let parse = || -> Option<f64> {
        let (date, rest) = ts.split_at_checked(10)?;
        let mut ymd = date.split('-').map(|p| p.parse::<i64>().ok());
        let (y, m, d) = (ymd.next()??, ymd.next()??, ymd.next()??);
        let mut secs = days_from_civil(y, m, d) as f64 * 86_400.0;
        if rest.is_empty() {
            return Some(secs);
        }
        let rest = rest.strip_prefix(['T', ' '])?;
        let (clock, offset) = match rest.find(['Z', '+', '-']) {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        let mut hms = clock.split(':');
        let h: f64 = hms.next()?.parse().ok()?;
        let mi: f64 = hms.next().unwrap_or("0").parse().ok()?;
        let s: f64 = hms.next().unwrap_or("0").parse().ok()?;
        secs += h * 3600.0 + mi * 60.0 + s;
        if let Some(off) = offset.strip_prefix(['+', '-']) {
            let (oh, om) = off.split_once(':').unwrap_or((off, "0"));
            let shift = oh.parse::<f64>().ok()? * 3600.0 + om.parse::<f64>().ok()? * 60.0;
            secs += if offset.starts_with('+') { -shift } else { shift };
        } else if !offset.is_empty() && offset != "Z" {
            return None;
        }
        Some(secs)
    };
    parse().unwrap_or(0.0)
}

#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn rows(path: &Path) -> Vec<Value> {
    let raw = std::fs::read(path).unwrap_or_default();
    String::from_utf8_lossy(&raw).lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(Value::is_object).collect()
}

fn stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().chars().take(8).collect()).unwrap_or_default()
}

/// Totals, cost by context size, repeat reads and the costliest chats for these logs.
/// `new_tokens` are the ones that weigh on a plan's limit: all but the cache reads. A model
/// without a price costs 0 here, and its chats are listed all the same.
pub fn audit_logs(files: &[PathBuf], since: f64) -> Value {
    let (mut cost_by, mut calls_by) = (BTreeMap::<&str, f64>::new(), BTreeMap::<&str, i64>::new());
    let mut chats: Vec<Value> = Vec::new();
    let (mut tokens, mut fresh, mut calls, mut reads, mut repeats) = (0i64, 0i64, 0i64, 0i64, 0i64);
    let mut unpriced: Vec<(String, i64)> = Vec::new();
    for path in files {
        let (mut seen, mut tool_ids, mut read_keys) = (HashSet::<(String, String)>::new(), HashSet::<String>::new(), HashSet::<String>::new());
        let (mut title, mut cost, mut peak, mut n, mut new) = (String::new(), 0.0f64, 0i64, 0i64, 0i64);
        for row in rows(path) {
            if truthy(&row["isCompactSummary"]) {
                read_keys.clear();
            }
            let message = &row["message"];
            if !message.is_object() || row["type"] == "api-request-blob" {
                continue;
            }
            for block in message["content"].as_array().into_iter().flatten() {
                if block["type"] != "tool_use" {
                    continue;
                }
                if truthy(&block["id"]) && !tool_ids.insert(pystr(&block["id"])) {
                    continue;
                }
                let full = arg_str(block, "name");
                let name = full.strip_prefix("mcp__uefn__").unwrap_or(&full);
                let args = if truthy(&block["input"]) { block["input"].clone() } else { json!({}) };
                if title.is_empty() && name.ends_with("rename_self") {
                    title = arg_str(&args, "title");
                }
                if READS.contains(&name) && when(&row) >= since {
                    let key = format!("{name}{}", sorted(&args));
                    reads += 1;
                    repeats += i64::from(!read_keys.insert(key));
                }
            }
            let usage = &message["usage"];
            if message["role"] != "assistant" || !usage.is_object() || when(&row) < since {
                continue;
            }
            if !seen.insert((arg_str(message, "id"), arg_str(&row, "requestId"))) {
                continue;
            }
            let ctx: i64 = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"].iter().map(|k| int(&usage[*k])).sum();
            tokens += ctx + int(&usage["output_tokens"]);
            new += ctx + int(&usage["output_tokens"]) - int(&usage["cache_read_input_tokens"]);
            peak = peak.max(ctx);
            n += 1;
            let model = arg_str(message, "model");
            let spent = match price(&model) {
                Some(prices) => call_cost(prices, usage),
                None => {
                    match unpriced.iter_mut().find(|(m, _)| *m == model) {
                        Some((_, count)) => *count += 1,
                        None => unpriced.push((model, 1)),
                    }
                    0.0
                }
            };
            cost += spent;
            *cost_by.entry(bucket(ctx)).or_default() += spent;
            *calls_by.entry(bucket(ctx)).or_default() += 1;
        }
        if n > 0 {
            calls += n;
            fresh += new;
            chats.push(json!({"chat": if title.is_empty() { stem(path) } else { title }, "calls": n, "cost_usd": round(cost, 2), "new_tokens": new, "peak_context": peak}));
        }
    }
    let total: f64 = ORDER.iter().map(|b| cost_by.get(b).copied().unwrap_or(0.0)).sum();
    let by_context: Map<String, Value> = ORDER
        .iter()
        .map(|b| {
            let spent = cost_by.get(b).copied().unwrap_or(0.0);
            // A `Counter` bucket nothing was added to is the int 0: `round(0, 2)` stays `0`.
            let cost = if cost_by.contains_key(b) { json!(round(spent, 2)) } else { json!(0) };
            ((*b).to_string(), json!({"calls": calls_by.get(b).copied().unwrap_or(0), "cost_usd": cost, "share": if total != 0.0 { round(spent / total, 3) } else { 0.0 }}))
        })
        .collect();
    // By cost, then by new tokens; a stable sort: equal chats keep their order.
    chats.sort_by(|a, b| b["cost_usd"].as_f64().unwrap_or(0.0).total_cmp(&a["cost_usd"].as_f64().unwrap_or(0.0)).then_with(|| int(&b["new_tokens"]).cmp(&int(&a["new_tokens"]))));
    let listed = chats.len();
    chats.truncate(10);
    let mut out = json!({
        "chats": listed,
        "calls": calls,
        "tokens": tokens,
        "new_tokens": fresh,
        "cost_usd": if cost_by.is_empty() { json!(0) } else { json!(round(total, 2)) },
        "cost_by_context": by_context,
        "repeat_reads": {"repeats": repeats, "reads": reads, "share": if reads != 0 { round(repeats as f64 / reads as f64, 3) } else { 0.0 }},
        "top_chats": chats,
    });
    if !unpriced.is_empty() {
        out["unpriced_calls"] = Value::Object(unpriced.into_iter().map(|(m, c)| (m, json!(c))).collect());
    }
    out
}

#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
pub fn audit_project(project_root: &str, days: i64, home: &Path, now: f64) -> Value {
    let project_root = log_root(project_root, home);
    let folder = claude_log_dir(project_root, home);
    let days = days.max(1);
    let since = now - (days * 86_400) as f64;
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
    let mut files: Vec<PathBuf> = std::fs::read_dir(&folder)
        .map(|entries| entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "jsonl") && p.is_file() && mtime(p) >= since).collect())
        .unwrap_or_default();
    files.sort();
    let mut out = audit_logs(&files, since);
    out["project"] = json!(project_root);
    out["days"] = json!(days);
    out["logs"] = json!(folder.to_string_lossy());
    if files.is_empty() {
        out["note"] = json!("No Claude Code session logs for this project in that window.");
    }
    out
}

fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).unwrap_or_default()
}

pub async fn ducky_token_audit(args: Value, identity: Value) -> Value {
    const TOOL: &str = "ducky_token_audit";
    let days = match args.get("days") {
        None | Some(Value::Null) => 7,
        _ => match arg_int(&args, "days") {
            Ok(days) => days,
            Err(err) => return error(TOOL, err),
        },
    };
    let mut root = arg_str(&args, "project").trim().to_string();
    if root.is_empty() {
        match Access::of(&identity).await {
            Ok(access) if !access.root().as_os_str().is_empty() => root = access.root().to_string_lossy().into_owned(),
            Ok(_) => return error(TOOL, "No project here: pass project=<the project folder>."),
            Err(err) => return error(TOOL, err),
        }
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let pretty = arg_bool(&args, "pretty");
    match tokio::task::spawn_blocking(move || audit_project(&root, days, &home(), now)).await {
        Ok(out) => text(tool_json(&out, pretty)),
        Err(err) => error(TOOL, err),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    const TS: &str = "2026-11-17T10:00:00Z";
    const NOW: f64 = 1_794_952_800.0; // 2026-11-17T22:00Z

    fn call(mid: &str, req: &str, read: i64, write: i64, one_hour: i64, model: &str, tools: Value) -> Value {
        let usage = json!({"input_tokens": 10, "output_tokens": 100, "cache_read_input_tokens": read, "cache_creation_input_tokens": write,
                           "cache_creation": {"ephemeral_1h_input_tokens": one_hour, "ephemeral_5m_input_tokens": write - one_hour}});
        json!({"timestamp": TS, "requestId": req, "message": {"id": mid, "role": "assistant", "model": model, "usage": usage, "content": tools}})
    }

    fn plain(mid: &str, req: &str, read: i64, tools: Value) -> Value {
        call(mid, req, read, 0, 0, "claude-opus-5-5", tools)
    }

    fn read_of(path: &str) -> Value {
        json!({"type": "tool_use", "name": "mcp__uefn__workspace_read_file", "input": {"path": path}})
    }

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir(name: &str) -> Dir {
        let path = std::env::temp_dir().join(format!("ducky-token-audit-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Dir(path)
    }

    fn log(folder: &Path, rows: &[Value]) -> PathBuf {
        let path = folder.join("chat.jsonl");
        let body: Vec<String> = rows.iter().map(Value::to_string).collect();
        std::fs::write(&path, format!("{}\nnot json\n", body.join("\n"))).unwrap();
        path
    }

    #[test]
    fn calls_are_counted_once_and_priced_by_cache_tier() {
        let d = dir("tier");
        let rename = json!({"type": "tool_use", "name": "mcp__uefn__ducky_rename_self", "input": {"title": "Road network"}});
        let first = call("m1", "r1", 0, 1000, 1000, "claude-opus-5-5", json!([rename]));
        let out = audit_logs(&[log(&d.0, &[first.clone(), first, plain("m2", "r2", 500_000, json!([]))])], 0.0);
        assert_eq!((out["calls"].clone(), out["chats"].clone()), (json!(2), json!(1)));
        let write_1h = (10.0 * 4.0 + 100.0 * 20.0 + 1000.0 * 8.0) / 1e6;
        let big = (10.0 * 4.0 + 100.0 * 20.0 + 500_000.0 * 0.20) / 1e6;
        assert_eq!(out["cost_usd"], json!(round(write_1h + big, 2)));
        assert_eq!(out["cost_by_context"]["400K+"]["calls"], 1);
        assert!(out["cost_by_context"]["400K+"]["share"].as_f64().unwrap() > 0.9);
        assert_eq!((out["top_chats"][0]["chat"].clone(), out["top_chats"][0]["peak_context"].clone()), (json!("Road network"), json!(500_010)));
    }

    #[test]
    fn repeat_reads_reset_at_a_compaction() {
        let d = dir("compact");
        let rows = [
            plain("m1", "r1", 10, json!([read_of("a.verse")])),
            plain("m2", "r2", 10, json!([read_of("a.verse"), read_of("b.verse")])),
            json!({"isCompactSummary": true, "message": {"role": "user", "content": "summary"}}),
            plain("m3", "r3", 10, json!([read_of("a.verse")])),
        ];
        assert_eq!(audit_logs(&[log(&d.0, &rows)], 0.0)["repeat_reads"], json!({"repeats": 1, "reads": 4, "share": 0.25}));
    }

    #[test]
    fn request_blob_copies_and_relogged_tool_calls_are_not_repeats() {
        let d = dir("blob");
        let mut used = read_of("a.verse");
        used["id"] = json!("toolu_1");
        let blob = json!({"type": "api-request-blob", "timestamp": TS, "message": {"role": "assistant", "content": [used.clone()]}});
        let rows = [plain("m1", "r1", 10, json!([used.clone()])), blob, plain("m1", "r1", 10, json!([used]))];
        assert_eq!(audit_logs(&[log(&d.0, &rows)], 0.0)["repeat_reads"], json!({"repeats": 0, "reads": 1, "share": 0.0}));
    }

    #[test]
    fn unknown_models_are_counted_and_listed_but_not_priced() {
        let d = dir("unpriced");
        let out = audit_logs(&[log(&d.0, &[call("m1", "r1", 10, 500, 0, "claude-future-9", json!([]))])], 0.0);
        assert_eq!(out["cost_usd"].as_f64(), Some(0.0));
        assert_eq!(out["unpriced_calls"], json!({"claude-future-9": 1}));
        // 10 input + 500 written + 100 output; the 10 read from the cache are no new tokens.
        let row = &out["top_chats"][0];
        assert_eq!((int(&row["calls"]), int(&row["new_tokens"]), int(&row["peak_context"]), int(&out["new_tokens"])), (1, 610, 520, 610));
    }

    #[test]
    fn the_newest_models_have_a_price() {
        for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
            assert!(price(model).is_some(), "{model}");
        }
    }

    #[test]
    fn an_islands_content_folder_reads_the_islands_logs() {
        let d = dir("content");
        let root = r"C:\Users\me\Documents\Fortnite Projects\MovieTheater";
        std::fs::create_dir_all(claude_log_dir(root, &d.0)).unwrap();
        assert_eq!(log_root(&format!(r"{root}\Content"), &d.0), root);
        assert_eq!(log_root(&format!("{root}/Content/"), &d.0), root);
        assert_eq!(log_root(root, &d.0), root);
    }

    #[test]
    fn project_logs_are_found_by_claudes_folder_name() {
        let d = dir("project");
        let root = r"C:\Users\me\Documents\Fortnite Projects\MovieTheater";
        let folder = claude_log_dir(root, &d.0);
        assert_eq!(folder.file_name().unwrap(), "C--Users-me-Documents-Fortnite-Projects-MovieTheater");
        std::fs::create_dir_all(&folder).unwrap();
        log(&folder, &[plain("m1", "r1", 10, json!([]))]);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        // The row is from TS; the window has to reach back to it.
        let days = ((now - NOW) / 86_400.0) as i64 + 2;
        let out = audit_project(root, days, &d.0, now);
        assert_eq!(out["calls"], 1);
        assert_eq!(out["days"], days);
        assert!(audit_project(r"C:\Nope", 7, &d.0, now)["note"].as_str().unwrap().starts_with("No Claude Code"));
    }

    #[test]
    fn context_buckets_and_timestamps() {
        for (ctx, name) in [(10, "<50K"), (150_000, "100-200K"), (399_999, "200-400K"), (400_000, "400K+")] {
            assert_eq!(bucket(ctx), name);
        }
        assert_eq!(when(&json!({"timestamp": "2026-11-17T22:00:00Z"})), NOW);
        assert_eq!(when(&json!({"timestamp": "2026-11-17T23:00:00.500+01:00"})), NOW + 0.5);
        assert_eq!(when(&json!({"timestamp": "nope"})), 0.0);
        assert_eq!(when(&json!({})), 0.0);
    }
}
