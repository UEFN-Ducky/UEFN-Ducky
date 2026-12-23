//! The 7-day per-provider token ledger (`frontend/ui_web/provider_usage_log.py`): one row
//! per gateway or coding-agent call in `usage_calls`, and the usage pages' reports on it.
//!
//! ponytail: the old `provider_usage.jsonl` file is moved into the store by the Python
//! importer (`store/importers/phase4.import_usage`); the row store is the only ledger here.
//! The plugins' `llm_providers` / `llm_coding_agents` rows come from the plugin sidecar, so
//! the reports take them as an argument.

use std::collections::{HashMap, HashSet};
use std::future::Future;

use serde_json::{json, Map, Value};

use crate::agent::turn::pricing::{Gateways, Models};
use crate::api::Api;
use crate::store::pyjson::{float, int, pystr, truthy};
use crate::store::usage;

pub const RETENTION_DAYS: i64 = 7;
const TOKENS: [&str; 4] = ["input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens"];

/// Who a gateway call is billed to when its caller names nobody (`usage_*` contextvars).
/// A chat's turn sends it with each step, and the plugin host binds it around the call.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Attribution {
    pub agent: String,
    pub conv_id: String,
    pub ducky_label: String,
}

tokio::task_local! {
    static CONTEXT: Attribution;
}

/// `bind_usage_context` … `reset_usage_context`: `fut` runs with `attribution` as its default.
pub async fn with_context<F: Future>(attribution: Attribution, fut: F) -> F::Output {
    CONTEXT.scope(attribution, fut).await
}

fn current() -> Attribution {
    CONTEXT.try_with(Attribution::clone).unwrap_or_default()
}

/// `str(v or "")`.
fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

fn tokens(row: &Value) -> [i64; 4] {
    TOKENS.map(|name| int(&row[name]).max(0))
}

/// `log_call`'s row: None when it has no provider or no tokens at all.
pub fn entry(call: &Value, now: f64) -> Option<Value> {
    let provider = s(&call["provider"]).trim().to_lowercase();
    let counts = tokens(call);
    if provider.is_empty() || counts.iter().all(|n| *n == 0) {
        return None;
    }
    let ts = if call["ts"].is_null() { now } else { float(&call["ts"]).unwrap_or(now) };
    let mut row = json!({
        "ts": ts,
        "provider": provider,
        "model": s(&call["model"]).trim(),
        "conv_id": s(&call["conv_id"]),
        "agent": s(&call["agent"]).trim().to_lowercase(),
        "ducky_label": s(&call["ducky_label"]).trim(),
    });
    for (name, n) in TOKENS.iter().zip(counts) {
        row[*name] = json!(n);
    }
    if let Some(cost) = call.get("cost_usd").filter(|v| v.is_number()).and_then(Value::as_f64) {
        row["cost_usd"] = json!(cost);
    }
    Some(row)
}

/// `log_gateway_usage`'s call: an empty usage still counts (`estimate_chars // 4`, at least
/// 1 input token), and blank attribution comes from [`with_context`].
pub fn gateway_call(provider: &str, model: &str, usage: &Value, estimate_chars: i64, attribution: &Attribution, cost_usd: Option<f64>) -> Value {
    let mut counts = TOKENS.map(|name| int(&usage[name]));
    if counts.iter().all(|n| *n == 0) {
        let estimate = estimate_chars.max(0);
        counts[0] = if estimate > 0 { (estimate / 4).max(1) } else { 1 };
    }
    let context = current();
    let pick = |given: &str, fallback: String| if given.is_empty() { fallback } else { given.to_string() };
    let mut call = json!({
        "provider": provider,
        "model": model,
        "conv_id": pick(&attribution.conv_id, context.conv_id),
        "agent": pick(&attribution.agent, context.agent),
        "ducky_label": pick(&attribution.ducky_label, context.ducky_label),
        "cost_usd": cost_usd,
    });
    for (name, n) in TOKENS.iter().zip(counts) {
        call[*name] = json!(n);
    }
    call
}

/// `log_call`: one insert; rows older than the retention go in the same write.
pub async fn log_call(api: &Api, call: &Value) -> Result<(), String> {
    let Some(row) = entry(call, crate::store::now()) else { return Ok(()) };
    let store = api.repos.store().await.map_err(|err| err.to_string())?;
    usage::insert(store, row, Some((RETENTION_DAYS * 86400) as f64)).await.map_err(|err| err.to_string())
}

/// `log_gateway_usage`: fail-soft, the call never fails over its ledger row.
pub async fn log_gateway_usage(api: &Api, provider: &str, model: &str, usage: &Value, estimate_chars: i64, attribution: &Attribution, cost_usd: Option<f64>) {
    let _ = log_call(api, &gateway_call(provider, model, usage, estimate_chars, attribution, cost_usd)).await;
}

/// `days or 7`, kept to 1..=30.
pub fn clamp_days(days: i64) -> i64 {
    if days == 0 { RETENTION_DAYS } else { days.clamp(1, 30) }
}

/// `_provider_family`: the gateway and coding-agent ids of the plugin that owns `provider_id`
/// (Anthropic's page counts `claude_code`, OpenAI's `codex`).
pub fn provider_family(provider_id: &str, contributions: &[Value]) -> HashSet<String> {
    let key = provider_id.trim().to_lowercase();
    if key.is_empty() {
        return HashSet::new();
    }
    let key_agent = key.replace('-', "_");
    let lower = |row: &Value, name: &str| s(&row[name]).trim().to_lowercase();
    let rows: Vec<&Value> = contributions.iter().filter(|row| row.is_object()).collect();
    let plugin = rows.iter().find(|row| {
        let id = lower(row, "id");
        id == key || id.replace('-', "_") == key_agent
    });
    let plugin = plugin.map(|row| lower(row, "plugin_id")).unwrap_or_default();
    if plugin.is_empty() {
        return HashSet::from([key]);
    }
    let family: HashSet<String> = rows
        .iter()
        .filter(|row| lower(row, "plugin_id") == plugin)
        .map(|row| lower(row, "id"))
        .filter(|id| !id.is_empty())
        .flat_map(|id| [id.replace('-', "_"), id])
        .collect();
    if family.is_empty() { HashSet::from([key]) } else { family }
}

/// The day of a UNIX time, `YYYY-MM-DD` in UTC.
fn day_key(ts: f64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = (ts / 86400.0).floor() as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Python's `round(x, 1)`.
fn round1(x: f64) -> f64 {
    format!("{x:.1}").parse().unwrap_or(x)
}

fn ts_of(row: &Value) -> f64 {
    if truthy(&row["ts"]) { float(&row["ts"]).unwrap_or(0.0) } else { 0.0 }
}

/// Rows in first-seen order, each with the token sums and the call count.
#[derive(Default)]
struct Buckets {
    rows: Vec<Value>,
    index: HashMap<String, usize>,
}

impl Buckets {
    /// The row for `key`, made empty from `head` the first time.
    fn row(&mut self, key: &str, head: impl FnOnce() -> Map<String, Value>) -> &mut Value {
        let at = *self.index.entry(key.to_string()).or_insert_with(|| {
            let mut row = head();
            for name in TOKENS {
                row.insert(name.into(), json!(0));
            }
            row.insert("call_count".into(), json!(0));
            row.insert("cost_usd".into(), json!(0.0));
            self.rows.push(Value::Object(row));
            self.rows.len() - 1
        });
        &mut self.rows[at]
    }

    fn add(&mut self, key: &str, head: impl FnOnce() -> Map<String, Value>, counts: [i64; 4], cost: f64) {
        let row = self.row(key, head);
        for (name, n) in TOKENS.iter().zip(counts) {
            row[*name] = json!(int(&row[*name]) + n);
        }
        row["call_count"] = json!(int(&row["call_count"]) + 1);
        row["cost_usd"] = json!(row["cost_usd"].as_f64().unwrap_or(0.0) + cost);
    }

    /// Most tokens (input + output) first; ties keep their order.
    fn ranked(mut self) -> Vec<Value> {
        let rank = |row: &Value| int(&row["input_tokens"]) + int(&row["output_tokens"]);
        self.rows.sort_by_key(|row| std::cmp::Reverse(rank(row)));
        self.rows
    }
}

fn head(pairs: &[(&str, &str)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| (k.to_string(), json!(v))).collect()
}

/// The sums both reports start with.
fn totals(counts: [i64; 4]) -> Value {
    json!({
        "total_input": counts[0],
        "total_output": counts[1],
        "total_tokens": counts[0] + counts[1],
        "total_cache_read": counts[2],
        "total_cache_write": counts[3],
    })
}

/// `usage_report`: one provider's (its plugin's, see [`provider_family`]) calls in the last
/// `days`, by day (every day, oldest first), model, agent and chat. `chats` labels the
/// chats; `cost_usd` is None when no call has a price.
#[allow(clippy::too_many_arguments)]
pub fn usage_report(entries: &[Value], provider_id: &str, days: i64, now: f64, chats: &[Value], contributions: &[Value], models: &Models, gateways: &Gateways) -> Value {
    let days = clamp_days(days);
    let since = now - (days * 86400) as f64;
    let filter = provider_id.trim().to_lowercase();
    let family = provider_family(&filter, contributions);
    let entries: Vec<&Value> =
        entries.iter().filter(|e| ts_of(e) >= since).filter(|e| filter.is_empty() || family.contains(&s(&e["provider"]).trim().to_lowercase())).collect();
    let meta: HashMap<String, &Value> = chats.iter().map(|c| (s(&c["id"]), c)).filter(|(id, _)| !id.is_empty()).collect();

    let mut sums = [0i64; 4];
    let (mut cost_sum, mut cost_known) = (0.0, false);
    let (mut by_day, mut by_model, mut by_agent, mut by_ducky) = (Buckets::default(), Buckets::default(), Buckets::default(), Buckets::default());
    let today = (now / 86400.0).floor() * 86400.0;
    for back in (0..days).rev() {
        let key = day_key(today - (back * 86400) as f64);
        by_day.row(&key, || head(&[("date", key.as_str())]));
    }
    for e in &entries {
        let counts = tokens(e);
        for (sum, n) in sums.iter_mut().zip(counts) {
            *sum += n;
        }
        let provider = s(&e["provider"]);
        let cost = match models.call_cost(e, if provider.is_empty() { &filter } else { &provider }, &s(&e["model"]), gateways) {
            Some(cost) => {
                cost_known = true;
                cost_sum += cost;
                cost
            }
            None => 0.0,
        };
        let day = day_key(ts_of(e));
        by_day.add(&day, || head(&[("date", day.as_str())]), counts, cost);

        let model = Some(s(&e["model"]).trim().to_string()).filter(|m| !m.is_empty()).unwrap_or_else(|| "(unknown)".into());
        by_model.add(&model, || head(&[("model", model.as_str())]), counts, cost);

        let conv_id = s(&e["conv_id"]).trim().to_string();
        let chat = if conv_id.is_empty() { None } else { meta.get(&conv_id).copied() };
        let field = |name: &str| chat.map(|c| s(&c[name])).unwrap_or_default();
        let mut agent = s(&e["agent"]).trim().to_lowercase();
        if agent.is_empty() {
            agent = field("coding_agent").trim().to_lowercase();
        }
        if agent.is_empty() {
            agent = "(unknown)".into();
        }
        by_agent.add(&agent, || head(&[("agent", agent.as_str())]), counts, cost);

        let ducky_key = if conv_id.is_empty() { "(no chat)".to_string() } else { conv_id.clone() };
        by_ducky.add(
            &ducky_key,
            || {
                let mut label = s(&e["ducky_label"]).trim().to_string();
                if chat.is_some() {
                    label = [field("ducky_name"), field("title"), label].into_iter().find(|l| !l.is_empty()).unwrap_or_default();
                }
                if label.is_empty() {
                    label = if conv_id.is_empty() { "(no chat)".into() } else { conv_id.chars().take(8).collect() };
                }
                head(&[("conv_id", conv_id.as_str()), ("label", label.as_str())])
            },
            counts,
            cost,
        );
    }
    let cache_hit_rate = if sums[0] > 0 { round1(sums[2] as f64 / sums[0] as f64 * 100.0).min(100.0) } else { 0.0 };
    let mut by_day = by_day.rows;
    by_day.sort_by(|a, b| s(&a["date"]).cmp(&s(&b["date"])));
    let mut report = totals(sums);
    for (k, v) in [
        ("provider", json!(filter)),
        ("days", json!(days)),
        ("call_count", json!(entries.len())),
        ("cache_hit_rate", json!(cache_hit_rate)),
        ("cost_usd", if cost_known { json!(cost_sum) } else { Value::Null }),
        ("by_day", json!(by_day)),
        ("by_model", json!(by_model.ranked())),
        ("by_agent", json!(by_agent.ranked())),
        ("by_ducky", json!(by_ducky.ranked())),
    ] {
        report[k] = v;
    }
    report
}

/// `ducky_usage_report`: one agent profile's chats and calls in the last `days`. Chats match
/// by `profile_id` (the chat's own, or a group member's); by name only when no profile id
/// is given, so two same-named duckies stay apart. Calls match those chats or the label.
#[allow(clippy::too_many_arguments)]
pub fn ducky_usage_report(entries: &[Value], ducky_name: &str, profile_id: &str, days: i64, now: f64, chats: &[Value], models: &Models, gateways: &Gateways) -> Value {
    let name = ducky_name.trim();
    let name_key = name.to_lowercase();
    let pid = profile_id.trim();
    let days = clamp_days(days);
    let since = now - (days * 86400) as f64;

    let mut listed = Vec::new();
    let mut conv_ids = HashSet::new();
    for chat in chats {
        let id = s(&chat["id"]);
        if id.is_empty() {
            continue;
        }
        let ducky = s(&chat["ducky_name"]).trim().to_string();
        let mut matched = !pid.is_empty() && s(&chat["profile_id"]).trim() == pid;
        if !matched && !name_key.is_empty() && pid.is_empty() {
            matched = ducky.to_lowercase() == name_key;
        }
        if !matched && !pid.is_empty() {
            matched = chat["group_members"].as_array().into_iter().flatten().filter(|m| m.is_object()).any(|m| s(&m["profile_id"]).trim() == pid);
        }
        if !matched {
            continue;
        }
        let title = [s(&chat["title"]), ducky, id.chars().take(8).collect()].into_iter().find(|t| !t.is_empty()).unwrap_or_default();
        let updated = if truthy(&chat["updated"]) { float(&chat["updated"]).unwrap_or(0.0) } else { 0.0 };
        listed.push(json!({"conv_id": id, "title": title, "updated": updated}));
        conv_ids.insert(id);
    }

    let entries: Vec<&Value> = entries
        .iter()
        .filter(|e| ts_of(e) >= since)
        .filter(|e| conv_ids.contains(s(&e["conv_id"]).trim()) || (!name_key.is_empty() && s(&e["ducky_label"]).trim().to_lowercase() == name_key))
        .collect();
    let mut sums = [0i64; 4];
    let (mut cost_sum, mut cost_known) = (0.0, false);
    for e in &entries {
        let id = s(&e["conv_id"]).trim().to_string();
        if !id.is_empty() {
            conv_ids.insert(id);
        }
        for (sum, n) in sums.iter_mut().zip(tokens(e)) {
            *sum += n;
        }
        if let Some(cost) = models.call_cost(e, &s(&e["provider"]), &s(&e["model"]), gateways) {
            cost_known = true;
            cost_sum += cost;
        }
    }
    if listed.is_empty() && !conv_ids.is_empty() {
        let mut ids: Vec<&String> = conv_ids.iter().collect();
        ids.sort();
        listed = ids.into_iter().map(|id| json!({"conv_id": id, "title": id.chars().take(8).collect::<String>(), "updated": 0.0})).collect();
    }
    let updated = |row: &Value| row["updated"].as_f64().unwrap_or(0.0);
    listed.sort_by(|a, b| updated(b).total_cmp(&updated(a)));
    let chat_count = listed.len();
    listed.truncate(50);
    let mut report = totals(sums);
    for (k, v) in [
        ("ducky_name", json!(name)),
        ("profile_id", json!(pid)),
        ("days", json!(days)),
        ("chat_count", json!(chat_count)),
        ("call_count", json!(entries.len())),
        ("cost_usd", if cost_known { json!(cost_sum) } else { Value::Null }),
        ("chats", json!(listed)),
    ] {
        report[k] = v;
    }
    report
}

/// The ledger rows of the last `days` (`_entries_since`).
async fn recent(api: &Api, days: i64) -> Vec<Value> {
    let Ok(store) = api.repos.store().await else { return Vec::new() };
    usage::since(store, crate::store::now() - (clamp_days(days) * 86400) as f64).await.unwrap_or_default()
}

/// [`usage_report`] on the ledger and the chats of the account signed in.
pub async fn report(api: &Api, provider_id: &str, days: i64, contributions: &[Value]) -> Value {
    let entries = recent(api, days).await;
    let chats = crate::agent::plans::team::all_chats(api).await;
    usage_report(&entries, provider_id, days, crate::store::now(), &chats, contributions, &Models::load(api).await, &Gateways::default())
}

/// [`ducky_usage_report`] on the ledger and the chats of the account signed in.
pub async fn ducky_report(api: &Api, ducky_name: &str, profile_id: &str, days: i64) -> Value {
    let entries = recent(api, days).await;
    let chats = crate::agent::plans::team::all_chats(api).await;
    ducky_usage_report(&entries, ducky_name, profile_id, days, crate::store::now(), &chats, &Models::load(api).await, &Gateways::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_rounding() {
        assert_eq!(day_key(0.0), "1970-01-01");
        assert_eq!(day_key(951_782_400.0), "2000-02-29");
        assert_eq!(day_key(-1.0), "1969-12-31");
        assert_eq!(round1(33.333), 33.3);
        assert_eq!(clamp_days(0), 7);
        assert_eq!(clamp_days(99), 30);
    }
}
