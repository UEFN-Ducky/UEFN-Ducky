//! Which account an agent runs as: the agents' tools to see a provider's accounts
//! (`ducky_accounts`) and to put a chat or a whole team on one (`ducky_set_account`), and the
//! account a new chat takes (`account` on the tools that start one): a name, an id, a number
//! as the model picker counts them, or "auto" for the one with the most room left.
//!
//! The pick is the model picker's own ([`Accounts::set_chat_account`]): the chat's next turn
//! runs as it. No answer here holds a key, an e-mail address or a base URL, signing in and
//! out stays the person's, and an account billed per use is refused until the person opened
//! that provider's keys to agents.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::tools::{app, caller, field, resolve_group_hub_id, trimmed, Out};
use super::{seats, Fields};
use crate::agent::plans::team::{all_chats, chat};
use crate::agent::providers::accounts::{Accounts, Snapshot};
use crate::agent::turn::state::RUNS;
use crate::api::Api;
use crate::plugins::panel_methods::{forward, Route};
use crate::store::now;
use crate::store::pyjson::{pystr, repr, truthy};

const AUTO: &str = "auto";
/// How long one account's limits may take; without them it counts as half used.
const LIMITS_WAIT: Duration = Duration::from_secs(10);
const UNKNOWN_USED: f64 = 50.0;
/// A limit this far used is full, though no agent has run into it yet.
const FULL: f64 = 99.5;
/// What a working agent weighs against a limit's percent: ten agents on two equal accounts
/// go five and five, and a nearly full account gets none while another has room.
const AGENT_WEIGHT: f64 = 5.0;
/// A chat given an account counts as working on it this long, started or not.
const RECENT: Duration = Duration::from_secs(600);
const NEXT_MESSAGE: &str = "Each chat uses its account from its next message; a turn that runs now ends on the one it started with.";

/// Chat id → when it was given an account: seats made in a row each see the ones before.
static GIVEN: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The name accounts are kept under: the coding agent, else the gateway ("" = no model yet).
pub(crate) fn provider(coding_agent: &str, gateway: &str) -> String {
    let agent = coding_agent.trim().to_lowercase().replace('-', "_");
    if !agent.is_empty() && agent != "ducky" { agent } else { gateway.trim().to_lowercase() }
}

fn provider_of(conv: &Value) -> String {
    provider(&field(conv, "coding_agent"), &field(conv, "provider"))
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Limit {
    name: String,
    used: f64,
    resets: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Row {
    id: String,
    name: String,
    default: bool,
    full_until: Option<f64>,
    /// Signed in (a login) or holding a key; None while its program is still being asked.
    ready: Option<bool>,
    /// Agents may use it: a login, or a key the person opened to them.
    open: bool,
    /// The login's plan ("pro", "max"), "" when its program doesn't say.
    plan: String,
    limits: Vec<Limit>,
}

/// `list_gateway_accounts`' rows without what agents never see.
fn rows_in(listed: &Value, gate: &seats::Gate) -> Vec<Row> {
    let rows = listed["accounts"].as_array().into_iter().flatten();
    rows.map(|row| {
        // A coding agent's only row may not say its kind yet: it is that program's own login.
        let login = row["kind"] == "login" || (gate.agent && row["has_key"] != true);
        Row {
            id: field(row, "id"),
            name: field(row, "label"),
            default: row["active"] == true,
            full_until: row["exhausted_until"].as_f64(),
            ready: if login { row["status"]["loggedIn"].as_bool() } else { Some(row["has_key"] == true) },
            open: login || gate.keys_open,
            plan: field(&row["status"], "plan"),
            limits: Vec::new(),
        }
    })
    .collect()
}

/// `gateway_account_usage`'s windows in percent.
fn limits_in(answer: &Value) -> Vec<Limit> {
    let windows = answer["windows"].as_array().into_iter().flatten();
    windows
        .filter_map(|w| {
            let (used, limit) = (w["used"].as_f64()?, w["limit"].as_f64().filter(|l| *l > 0.0)?);
            Some(Limit { name: field(w, "label"), used: (used / limit * 100.0).clamp(0.0, 100.0), resets: field(w, "reset") })
        })
        .collect()
}

async fn limits_of(api: Arc<Api>, provider: String, id: String) -> (String, Vec<Limit>) {
    let ask = Fields::from_iter([("provider".to_string(), json!(provider)), ("account_id".into(), json!(id))]);
    let asked = tokio::time::timeout(LIMITS_WAIT, forward(api, "gateway_account_usage", Route::Shared, ask)).await;
    (id, asked.ok().and_then(Result::ok).map(|answer| limits_in(&answer)).unwrap_or_default())
}

/// The provider's accounts in the picker's order, with their limits when asked.
async fn read(api: &Arc<Api>, provider: &str, limits: bool) -> Result<Vec<Row>, String> {
    let ask = Fields::from_iter([("provider".to_string(), json!(provider))]);
    let listed = crate::port_models::list_gateway_accounts(Arc::clone(api), ask).await?;
    if listed["ok"] != true {
        return Err(field(&listed, "error"));
    }
    let gate = seats::account_gate(api, provider).await?;
    let mut rows = rows_in(&listed, &gate);
    if limits {
        let mut asks = tokio::task::JoinSet::new();
        for row in &rows {
            asks.spawn(limits_of(Arc::clone(api), provider.to_string(), row.id.clone()));
        }
        while let Some(done) = asks.join_next().await {
            let Ok((id, found)) = done else { continue };
            if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
                row.limits = found;
            }
        }
    }
    Ok(rows)
}

/// The account `wanted` names: its id or its name in any case, else its number in the
/// picker's order ("2", "Account 2").
fn named<'a>(rows: &'a [Row], wanted: &str) -> Result<&'a Row, String> {
    let low = wanted.trim().to_lowercase();
    if let Some(row) = rows.iter().find(|row| row.id.to_lowercase() == low) {
        return Ok(row);
    }
    let same: Vec<&Row> = rows.iter().filter(|row| row.name.to_lowercase() == low).collect();
    match same.as_slice() {
        [one] => return Ok(one),
        [] => {}
        _ => {
            let ids: Vec<&str> = same.iter().map(|row| row.id.as_str()).collect();
            return Err(format!("{} accounts are called {}: pass one of their ids instead ({}).", same.len(), repr(&json!(wanted.trim())), ids.join(", ")));
        }
    }
    let number = low.strip_prefix("account").unwrap_or(&low).trim().parse::<usize>().ok();
    number.and_then(|n| n.checked_sub(1)).and_then(|at| rows.get(at)).ok_or_else(|| {
        let known: Vec<String> = rows.iter().enumerate().map(|(i, row)| format!("{} {}", i + 1, row.name)).collect();
        format!("No account called {}. There are: {}.", repr(&json!(wanted.trim())), known.join(", "))
    })
}

fn minutes_left(until: f64, now: f64) -> i64 {
    ((until - now) / 60.0).ceil().max(1.0) as i64
}

/// Why no agent can run as this account now.
fn why_not(row: &Row, now: f64) -> Option<String> {
    if row.ready == Some(false) {
        return Some(format!("{} isn't signed in. Only the person can sign in, in Settings → LLMs.", row.name));
    }
    if !row.open {
        return Some(format!("{} is an API key billed per use, and agents may not use it. Only the person can allow that, in Settings → LLMs.", row.name));
    }
    let until = row.full_until.filter(|until| *until > now)?;
    Some(format!("{} has reached its limit; it is free again in about {} min.", row.name, minutes_left(until, now)))
}

/// The account with the most room: its fullest limit, plus the agents already on it.
fn roomiest<'a>(rows: &'a [Row], load: &HashMap<String, usize>, now: f64) -> Result<&'a Row, String> {
    let free: Vec<&Row> = rows.iter().filter(|row| why_not(row, now).is_none()).collect();
    let used = |row: &Row| row.limits.iter().map(|limit| limit.used).reduce(f64::max).unwrap_or(UNKNOWN_USED);
    let score = |row: &Row| used(row) + AGENT_WEIGHT * load.get(&row.id).copied().unwrap_or(0) as f64;
    let least = |rows: &[&'a Row]| rows.iter().copied().min_by(|a, b| score(a).total_cmp(&score(b)));
    let open: Vec<&Row> = free.iter().copied().filter(|row| used(row) < FULL).collect();
    least(&open).or_else(|| least(&free)).ok_or_else(|| {
        let why: Vec<String> = rows.iter().filter_map(|row| why_not(row, now)).collect();
        format!("No account can take an agent now. {}", why.join(" "))
    })
}

fn is_auto(wanted: &str) -> bool {
    wanted.trim().eq_ignore_ascii_case(AUTO)
}

fn pick<'a>(rows: &'a [Row], wanted: &str, load: &HashMap<String, usize>, now: f64) -> Result<&'a Row, String> {
    if is_auto(wanted) {
        return roomiest(rows, load, now);
    }
    let row = named(rows, wanted)?;
    why_not(row, now).map_or(Ok(row), Err)
}

fn snapshot_of(api: &Api) -> Accounts {
    Accounts::new(api.repos.data_dir())
}

/// How many agents each of the provider's accounts carries: chats that run now, and those
/// given an account moments ago. `but`: the chats about to move.
async fn load_of(api: &Api, provider: &str, but: &HashSet<String>) -> Result<HashMap<String, usize>, String> {
    let mut busy: HashSet<String> = RUNS.running().into_iter().collect();
    {
        let mut given = GIVEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        given.retain(|_, at| at.elapsed() < RECENT);
        busy.extend(given.keys().cloned());
    }
    let mut accounts = snapshot_of(api).snapshot().await.map_err(|e| e.0)?;
    let mut load = HashMap::new();
    for id in busy.difference(but) {
        if chat(api, id).await.is_none_or(|conv| truthy(&conv["is_group"]) || provider_of(&conv) != provider) {
            continue;
        }
        if let Some((account, _)) = accounts.of_chat(provider, id) {
            *load.entry(account.id).or_default() += 1;
        }
    }
    Ok(load)
}

/// The account a chat on `provider` takes for `wanted`, as `(id, name)`; None = it follows
/// the default. Refused before a chat is made: an unknown, signed-out, full or closed one.
pub(crate) async fn choose(provider: &str, wanted: &str) -> Result<Option<(String, String)>, String> {
    if wanted.trim().is_empty() {
        return Ok(None);
    }
    if provider.is_empty() {
        return Err("This chat has no model yet: pick its model first, then its account.".into());
    }
    let (api, auto) = (app()?, is_auto(wanted));
    let rows = read(&api, provider, auto).await?;
    if auto && rows.len() < 2 {
        return Ok(None);
    }
    let load = if auto { load_of(&api, provider, &HashSet::new()).await? } else { HashMap::new() };
    pick(&rows, wanted, &load, now()).map(|row| Some((row.id.clone(), row.name.clone())))
}

/// [`choose`] for a chat that is there, then [`assign`]: the account's name.
pub(crate) async fn choose_for(api: &Api, conv: &Value, wanted: &str) -> Result<Option<String>, String> {
    let provider = provider_of(conv);
    let Some((id, name)) = choose(&provider, wanted).await? else { return Ok(None) };
    assign(api, &provider, &field(conv, "id"), &id).await?;
    Ok(Some(name))
}

/// The chat runs as this account from its next turn on; "" follows the default again.
pub(crate) async fn assign(api: &Api, provider: &str, conv_id: &str, id: &str) -> Result<(), String> {
    snapshot_of(api).set_chat_account(provider, conv_id, id).await.map_err(|e| e.0)?;
    GIVEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(conv_id.to_string(), Instant::now());
    Ok(())
}

/// Each row's account, where its provider has two or more: the agent list's `account` and
/// `account_is_default` (it only follows the default).
pub(super) fn mark(rows: &mut [Value], every: &[Value], accounts: &mut Snapshot) {
    let chats: HashMap<String, &Value> = every.iter().filter(|conv| !truthy(&conv["is_group"])).map(|conv| (pystr(&conv["id"]), conv)).collect();
    let mut several: HashMap<String, bool> = HashMap::new();
    for row in rows {
        let id = pystr(&row["id"]);
        let Some(provider) = chats.get(&id).map(|conv| provider_of(conv)).filter(|p| !p.is_empty()) else { continue };
        if !*several.entry(provider.clone()).or_insert_with(|| accounts.accounts(&provider).len() > 1) {
            continue;
        }
        if let Some((account, follows)) = accounts.of_chat(&provider, &id) {
            row["account"] = json!(account.label);
            row["account_is_default"] = json!(follows);
        }
    }
}

fn shown(rows: &[Row], load: &HashMap<String, usize>, now: f64) -> Vec<Value> {
    let each = rows.iter().enumerate();
    each.map(|(i, row)| {
        let limits: Vec<Value> = row
            .limits
            .iter()
            .map(|limit| {
                let mut out = json!({"name": limit.name, "used_percent": limit.used.round() as i64});
                if !limit.resets.is_empty() {
                    out["resets"] = json!(limit.resets);
                }
                out
            })
            .collect();
        let mut out = json!({
            "id": row.id, "name": row.name, "number": i + 1, "default": row.default, "ready": row.ready, "limits": limits,
            "agents_on_it": load.get(&row.id).copied().unwrap_or(0),
        });
        if !row.plan.is_empty() {
            out["plan"] = json!(row.plan);
        }
        if let Some(why) = why_not(row, now) {
            out["not_usable"] = json!(why);
        }
        out
    })
    .collect()
}

/// `ducky_accounts`: the accounts of each provider that has several, and of the caller's own.
pub(super) async fn accounts(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let me = caller(who);
    let mine = if me.is_empty() { None } else { chat(&api, &me).await };
    let own = mine.as_ref().map(provider_of).unwrap_or_default();
    let asked = provider(&trimmed(args, "provider"), "");
    let mut saved = snapshot_of(&api).snapshot().await.map_err(|e| e.0)?;
    let mut wanted: Vec<String> = saved.providers();
    if asked.is_empty() {
        wanted.retain(|p| *p == own || saved.accounts(p).len() > 1);
        if !own.is_empty() && !wanted.contains(&own) {
            wanted.push(own.clone());
        }
    } else {
        if !wanted.contains(&asked) && !seats::account_gate(&api, &asked).await?.known {
            return Err(format!("No provider called {}. With no provider this lists the ones that have several accounts, and yours.", repr(&json!(asked))));
        }
        wanted = vec![asked];
    }
    wanted.sort();
    let mut out = Vec::new();
    for name in wanted {
        let rows = match read(&api, &name, true).await {
            Ok(rows) => rows,
            Err(why) => {
                out.push(json!({"provider": name, "error": why}));
                continue;
            }
        };
        let load = load_of(&api, &name, &HashSet::new()).await?;
        let auto_switch = snapshot_of(&api).auto_switch(&name).await.map_err(|e| e.0)?;
        let mut entry = json!({"provider": name, "auto_switch": auto_switch, "accounts": shown(&rows, &load, now())});
        if name == own {
            entry["your_account"] = json!(saved.of_chat(&name, &me).map(|(account, _)| account.label));
        }
        out.push(entry);
    }
    Ok(json!({"providers": out}))
}

/// The chats seated in a group and in the groups inside it, archived ones left out.
fn team_chats(every: &[Value], hub: &str) -> Vec<Value> {
    let (mut hubs, mut at, mut out) = (vec![hub.to_string()], 0, Vec::new());
    while at < hubs.len() {
        let parent = hubs[at].clone();
        at += 1;
        for conv in every.iter().filter(|c| field(c, "parent_conv_id") == parent && field(c, "folder_id") != "archive") {
            let id = field(conv, "id");
            if !truthy(&conv["is_group"]) {
                out.push(conv.clone());
            } else if !hubs.contains(&id) {
                hubs.push(id);
            }
        }
    }
    out
}

/// The chats a call names: one (`conv_id`, else the caller's), or everyone in a group.
pub(super) async fn targets(api: &Arc<Api>, args: &Value, who: &Value) -> Result<Vec<Value>, String> {
    let (conv_id, group_id) = (trimmed(args, "conv_id"), trimmed(args, "group_id"));
    if !conv_id.is_empty() && !group_id.is_empty() {
        return Err("Pass conv_id or group_id, not both.".into());
    }
    if !group_id.is_empty() {
        return Ok(team_chats(&all_chats(api).await, &resolve_group_hub_id(api, &group_id, "").await?));
    }
    let id = if conv_id.is_empty() { caller(who) } else { conv_id };
    let Some(conv) = chat(api, &id).await else { return Err(format!("Conversation not found: {}", repr(&json!(id)))) };
    Ok(if truthy(&conv["is_group"]) { team_chats(&all_chats(api).await, &id) } else { vec![conv] })
}

/// `ducky_set_account`: one chat (default: the caller) or everyone in a group on an account.
pub(super) async fn set_account(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let Some(wanted) = args.get("account").and_then(Value::as_str).map(str::trim) else {
        return Err("account is required: a name, a number, an id, \"auto\", or \"\" to follow the default again.".into());
    };
    let chats = targets(&api, args, who).await?;
    let moving: HashSet<String> = chats.iter().map(|conv| field(conv, "id")).collect();
    let mut known: HashMap<String, (Vec<Row>, HashMap<String, usize>)> = HashMap::new();
    let (mut changed, mut left, mut touched) = (Vec::new(), Vec::new(), HashSet::new());
    for conv in &chats {
        let (id, provider) = (field(conv, "id"), provider_of(conv));
        let row = |key: &str, said: &str| json!({"conv_id": id, "title": conv["title"], key: said});
        if provider.is_empty() {
            left.push(row("why", "It has no model yet."));
            continue;
        }
        if wanted.is_empty() {
            assign(&api, &provider, &id, "").await?;
            changed.push(row("account", "the default"));
            touched.insert(provider);
            continue;
        }
        if !known.contains_key(&provider) {
            let rows = match read(&api, &provider, is_auto(wanted)).await {
                Ok(rows) => rows,
                Err(why) => {
                    left.push(row("why", &why));
                    continue;
                }
            };
            let load = if is_auto(wanted) { load_of(&api, &provider, &moving).await? } else { HashMap::new() };
            known.insert(provider.clone(), (rows, load));
        }
        let (rows, load) = known.get_mut(&provider).expect("read above");
        if is_auto(wanted) && rows.len() < 2 {
            left.push(row("why", "Its provider has one account."));
            continue;
        }
        match pick(rows, wanted, load, now()) {
            Ok(account) => {
                assign(&api, &provider, &id, &account.id).await?;
                *load.entry(account.id.clone()).or_default() += 1;
                changed.push(row("account", &account.name));
                touched.insert(provider);
            }
            Err(why) => left.push(row("why", &why)),
        }
    }
    // An open chat's model picker shows the new account at once.
    api.publish(touched.into_iter().map(|p| json!({"type": "gateway_accounts_changed", "provider": p})).collect());
    if changed.is_empty() {
        return Err(left.first().map_or_else(|| "This group has no chats in it.".to_string(), |row| pystr(&row["why"])));
    }
    Ok(json!({"ok": true, "changed": changed, "not_changed": left, "note": NEXT_MESSAGE}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(agent: bool, keys_open: bool) -> seats::Gate {
        seats::Gate { agent, known: true, keys_open }
    }

    fn row(id: &str, name: &str, used: f64) -> Row {
        let limits = vec![Limit { name: "5-hour limit".into(), used, resets: String::new() }];
        Row { id: id.into(), name: name.into(), ready: Some(true), open: true, limits, ..Row::default() }
    }

    fn two(first: f64, second: f64) -> Vec<Row> {
        vec![row("default", "Account 1", first), row("ab12", "Account 2", second)]
    }

    #[test]
    fn a_row_never_holds_a_key_an_email_or_an_address() {
        let listed = json!({"ok": true, "accounts": [
            {"id": "default", "label": "Account 1", "kind": "login", "active": true, "exhausted_until": null, "base_url": "https://proxy.example",
             "status": {"loggedIn": true, "email": "someone@example.com", "plan": "max"}},
            {"id": "ab12", "label": "Account 2", "kind": "login", "active": false, "exhausted_until": 1600.0, "base_url": "", "status": null},
        ]});
        let mut rows = rows_in(&listed, &gate(true, false));
        assert_eq!((rows[0].ready, rows[0].open, rows[0].default), (Some(true), true, true));
        assert_eq!(rows[1].ready, None, "its program is still being asked");
        rows[0].limits = limits_in(&json!({"windows": [{"id": "5h", "label": "5-hour limit", "used": 14.0, "limit": 100.0, "reset": "3 hr"}, {"label": "junk", "used": 1.0, "limit": 0.0}]}));
        let out = shown(&rows, &HashMap::from([("default".to_string(), 3)]), 1000.0);
        assert_eq!(
            out[0],
            json!({"id": "default", "name": "Account 1", "number": 1, "default": true, "ready": true, "agents_on_it": 3, "plan": "max",
                   "limits": [{"name": "5-hour limit", "used_percent": 14, "resets": "3 hr"}]})
        );
        assert_eq!(out[1]["not_usable"], "Account 2 has reached its limit; it is free again in about 10 min.");
        let said = json!(out).to_string();
        assert!(!said.contains("example"), "{said}");
    }

    #[test]
    fn a_paid_key_stays_shut_until_the_person_opens_it() {
        let listed = json!({"accounts": [{"id": "default", "label": "Work", "kind": "key", "active": true, "has_key": true}, {"id": "k2", "label": "Empty", "kind": "key", "has_key": false}]});
        let shut = rows_in(&listed, &gate(false, false));
        assert!(pick(&shut, "Work", &HashMap::new(), 0.0).unwrap_err().contains("billed per use"));
        assert!(pick(&shut, "auto", &HashMap::new(), 0.0).unwrap_err().starts_with("No account can take an agent now."));
        let open = rows_in(&listed, &gate(false, true));
        assert_eq!(pick(&open, "auto", &HashMap::new(), 0.0).unwrap().id, "default");
        assert!(pick(&open, "Empty", &HashMap::new(), 0.0).unwrap_err().contains("isn't signed in"));
        // A coding agent's one row with no kind yet is its own login, not an empty key.
        let own = rows_in(&json!({"accounts": [{"id": "default", "label": "Default", "kind": "key", "active": true, "has_key": false}]}), &gate(true, false));
        assert_eq!((own[0].ready, own[0].open), (None, true));
    }

    #[test]
    fn an_account_is_found_by_id_name_or_number() {
        let mut rows = two(0.0, 0.0);
        assert_eq!(named(&rows, "AB12").unwrap().id, "ab12");
        assert_eq!(named(&rows, " account 2 ").unwrap().id, "ab12");
        rows[1].name = "Work".into();
        assert_eq!(named(&rows, "work").unwrap().id, "ab12");
        assert_eq!(named(&rows, "2").unwrap().id, "ab12");
        assert_eq!(named(&rows, "Account 2").unwrap().id, "ab12", "the picker's number still finds a renamed one");
        assert_eq!(named(&rows, "3").unwrap_err(), "No account called '3'. There are: 1 Account 1, 2 Work.");
        assert!(named(&rows, "0").is_err());
        rows[0].name = "Work".into();
        assert_eq!(named(&rows, "work").unwrap_err(), "2 accounts are called 'work': pass one of their ids instead (default, ab12).");
    }

    #[test]
    fn auto_spreads_agents_and_skips_a_full_account() {
        let spread = |rows: &[Row], n: usize| {
            let mut load: HashMap<String, usize> = HashMap::new();
            for _ in 0..n {
                let id = pick(rows, "Auto", &load, 1000.0).unwrap().id.clone();
                *load.entry(id).or_default() += 1;
            }
            (load.get("default").copied().unwrap_or(0), load.get("ab12").copied().unwrap_or(0))
        };
        assert_eq!(spread(&two(20.0, 20.0), 10), (5, 5));
        assert_eq!(spread(&two(60.0, 20.0), 4), (0, 4), "the emptier one first");
        assert_eq!(spread(&two(100.0, 90.0), 6), (0, 6), "a used-up limit gets no agent while the other has room");
        let mut full = two(0.0, 90.0);
        full[0].full_until = Some(1600.0);
        assert_eq!(spread(&full, 3), (0, 3));
        full[0].full_until = Some(900.0);
        assert_eq!(spread(&full, 1), (1, 0), "its limit is over");
        full[0].full_until = Some(1600.0);
        full[1].ready = Some(false);
        let why = pick(&full, "auto", &HashMap::new(), 1000.0).unwrap_err();
        assert!(why.contains("Account 1 has reached its limit") && why.contains("Account 2 isn't signed in"), "{why}");
        // No limits known counts as half used, not as empty.
        let mut unknown = two(0.0, 20.0);
        unknown[0].limits.clear();
        assert_eq!(spread(&unknown, 1), (0, 1));
    }

    #[test]
    fn a_team_is_everyone_in_the_group_and_the_groups_inside() {
        let every = vec![
            json!({"id": "g", "is_group": true}),
            json!({"id": "a", "parent_conv_id": "g"}),
            json!({"id": "sub", "is_group": true, "parent_conv_id": "g"}),
            json!({"id": "b", "parent_conv_id": "sub"}),
            json!({"id": "old", "parent_conv_id": "g", "folder_id": "archive"}),
            json!({"id": "else", "parent_conv_id": "h"}),
            json!({"id": "loop", "is_group": true, "parent_conv_id": "sub"}),
            json!({"id": "g2", "is_group": true, "parent_conv_id": "loop"}),
        ];
        let ids: Vec<String> = team_chats(&every, "g").iter().map(|c| field(c, "id")).collect();
        assert_eq!(ids, ["a", "b"]);
        assert!(team_chats(&every, "nobody").is_empty());
    }

    #[test]
    fn accounts_are_kept_under_the_coding_agent_else_the_gateway() {
        assert_eq!(provider("Claude-Code", "anthropic"), "claude_code");
        assert_eq!(provider("ducky", " OpenAI "), "openai");
        assert_eq!(provider("", ""), "");
    }

    #[tokio::test]
    async fn the_agent_list_names_an_account_only_where_there_is_a_choice() {
        let dir = std::env::temp_dir().join(format!("ducky-seat-accounts-{}", crate::api::uuid4()));
        let accounts = Accounts::new(&dir);
        let second = accounts.add("claude_code", "Account 2", "login").await.unwrap();
        accounts.set_chat_account("claude_code", "m1", &second).await.unwrap();
        let every = vec![
            json!({"id": "g", "is_group": true, "coding_agent": "claude_code"}),
            json!({"id": "m1", "coding_agent": "claude_code"}),
            json!({"id": "m2", "coding_agent": "claude_code"}),
            json!({"id": "m3", "coding_agent": "codex"}),
        ];
        let mut rows: Vec<Value> = every.iter().map(|c| json!({"id": c["id"]})).collect();
        mark(&mut rows, &every, &mut accounts.snapshot().await.unwrap());
        assert_eq!(rows[0], json!({"id": "g"}));
        assert_eq!(rows[1], json!({"id": "m1", "account": "Account 2", "account_is_default": false}));
        assert_eq!(rows[2], json!({"id": "m2", "account": "Default", "account_is_default": true}));
        assert_eq!(rows[3], json!({"id": "m3"}), "one account: nothing to tell");
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}
