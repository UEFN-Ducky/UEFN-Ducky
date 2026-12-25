//! Which websites Ducky's agents and plugins may act on in the Browser tab.
//!
//! The list is this backend's own: one document per account, `{all_until, sites: [{host, at,
//! chat}]}`, in the `secrets` table and sealed with that account's data key. No plugin call
//! writes there, so neither a plugin setting nor a page script can allow a site: only the
//! person's answer to the question [`browser_site_ask`] puts up in a chat, or the "Allow
//! everything" they gave that chat before.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use reqwest::Url;
use serde_json::{json, Map, Value};

use super::{Api, Method, Reach};
use crate::store::pyjson::pystr;
use crate::store::{account, seal, secrets, Store};
use crate::terminals::tools::chat_allows_everything;
use crate::tools_web::text::unquote;

type Fields = Map<String, Value>;

/// The row name before the account id: the app's own table, never a plugin's.
const DOC_PREFIX: &str = "browser_sites:";
/// How long "every site" lasts.
const DAY: f64 = 86_400.0;
const QUESTION_ID: &str = "browser_site";
/// The plugin whose `agentSites` setting held the list before.
const PLUGIN_ID: &str = "browser";
const SIGNED_OUT: &str = "Sign in to Ducky to let agents use sites.";

/// Account, payment, bank and password pages: a host with its subdomains, some with the start
/// of a path. One file for every part of Ducky that asks (`browser_overlay.py` reads it too).
static NEVER: LazyLock<Vec<String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../../ducky_app/frontend/ui_web/browser_never_hosts.json")).expect("browser_never_hosts.json")
});

/// Only the person uses this page, even with every site allowed: there an agent fooled by a page
/// could change a password, a recovery address or a card.
pub fn never(url: &str) -> bool {
    let Ok(url) = Url::parse(url.trim()) else { return false };
    let host = url.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    let path = unquote(url.path()).to_lowercase();
    let path: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    NEVER.iter().any(|entry| {
        let mut parts = entry.split('/');
        let site = parts.next().unwrap_or_default();
        let same = host == site || host.strip_suffix(site).is_some_and(|above| above.ends_with('.'));
        same && parts.enumerate().all(|(i, part)| path.get(i) == Some(&part))
    })
}

// ------------------------------------------------------------------ hosts and the document

/// `www.example.com.` and `Example.com` are one site.
fn normal(raw: &str) -> String {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    host.strip_prefix("www.").map(str::to_string).unwrap_or(host)
}

/// A site the person can be asked about: a bare host, not on the never-list, not this PC.
pub fn bare_host(raw: &str) -> Result<String, &'static str> {
    let host = normal(raw);
    let label = |l: &str| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if host.len() > 253 || !host.contains('.') || !host.split('.').all(label) {
        return Err("Give a site's name, like example.com.");
    }
    if host.ends_with(".localhost") || host.starts_with("127.") || host == "0.0.0.0" {
        return Err("Pages on this PC can't be given to agents.");
    }
    if never(&format!("https://{host}/")) {
        return Err("Only you can use this site: it handles accounts, passwords or payments.");
    }
    Ok(host)
}

fn empty_doc() -> Value {
    json!({"all_until": 0.0, "sites": []})
}

/// The document as it stands at `now`: an "every site" that ended reads as none.
fn live(doc: Value, now: f64) -> Value {
    let mut doc = if doc.is_object() { doc } else { empty_doc() };
    let until = doc["all_until"].as_f64().unwrap_or(0.0);
    doc["all_until"] = json!(if until > now { until } else { 0.0 });
    if !doc["sites"].is_array() {
        doc["sites"] = json!([]);
    }
    doc
}

fn hosts(doc: &Value) -> Vec<String> {
    doc["sites"].as_array().into_iter().flatten().filter_map(|site| site["host"].as_str()).map(str::to_string).collect()
}

/// `host` is `site` or below it, as the launcher checks a page (`browser_guard.rs`).
fn within(host: &str, site: &str) -> bool {
    host == site || host.strip_suffix(site).is_some_and(|above| above.ends_with('.'))
}

fn allowed(doc: &Value, host: &str, now: f64) -> bool {
    live(doc.clone(), now)["all_until"].as_f64().unwrap_or(0.0) > 0.0 || hosts(doc).iter().any(|site| within(host, site))
}

/// The words of the old `agentSites` setting: a list, or text split at commas and spaces.
fn setting_words(setting: &Value) -> Vec<String> {
    match setting {
        Value::Array(list) => list.iter().map(pystr).collect(),
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(list @ Value::Array(_)) => setting_words(&list),
            _ => text.split(|c: char| c == ',' || c == ';' || c.is_whitespace()).map(str::to_string).collect(),
        },
        _ => Vec::new(),
    }
}

/// The old setting as an account's first document: `*` is every site for a day, the rest each
/// a site; the never-list and this PC are left out.
fn taken_over(setting: &Value, now: f64) -> Value {
    let mut doc = empty_doc();
    let mut seen = HashSet::new();
    let mut sites = Vec::new();
    for word in setting_words(setting) {
        let word = word.trim();
        if word == "*" {
            doc["all_until"] = json!(now + DAY);
            continue;
        }
        let host = match Url::parse(word) {
            Ok(url) if word.contains("://") => url.host_str().unwrap_or_default().to_string(),
            _ => word.to_string(),
        };
        if let Ok(host) = bare_host(&host) {
            if seen.insert(host.clone()) {
                sites.push(json!({"host": host, "at": now, "chat": ""}));
            }
        }
    }
    doc["sites"] = Value::Array(sites);
    doc
}

/// What a read finds: `(document, keep it)`. A stored document wins whatever the setting says
/// now; with none yet, the old setting's (`None`: it could not be read, so nothing is kept and
/// the next read tries again).
fn found(stored: Option<Value>, setting: Option<Value>, now: f64) -> (Value, bool) {
    match (stored, setting) {
        (Some(doc), _) => (doc, false),
        (None, Some(setting)) => (taken_over(&setting, now), true),
        (None, None) => (empty_doc(), false),
    }
}

fn picked(out: &Value) -> Vec<String> {
    out["answers"][QUESTION_ID]["selected"].as_array().into_iter().flatten().map(pystr).collect()
}

/// The person's answer: this site, every site for a day, or (anything else) nothing.
fn answered(mut doc: Value, host: &str, chat: &str, picked: &[String], now: f64) -> Value {
    if picked.iter().any(|p| p == "all") {
        doc["all_until"] = json!(now + DAY);
    } else if picked.iter().any(|p| p == "allow") && !hosts(&doc).iter().any(|h| h == host) {
        if let Some(sites) = doc["sites"].as_array_mut() {
            sites.push(json!({"host": host, "at": now, "chat": chat}));
        }
    }
    doc
}

/// The document when nobody has to be asked: agents may use `host` already, or the chat may do
/// everything, which allows this one site and never every site. `None`: the person is asked.
fn settled(doc: &Value, host: &str, chat: &str, everything: bool, now: f64) -> Option<Value> {
    if allowed(doc, host, now) {
        return Some(doc.clone());
    }
    everything.then(|| answered(doc.clone(), host, chat, &["allow".into()], now))
}

/// A page on this PC: no site to keep, and what of it a chat may use is checked by its port.
fn on_this_pc(raw: &str) -> bool {
    matches!(normal(raw).as_str(), "localhost" | "127.0.0.1" | "::1")
}

fn question(host: &str) -> Value {
    json!({
        "id": QUESTION_ID,
        "prompt": format!("Let agents use {host} in the Browser?"),
        "person_only": true,
        "options": [
            {"id": "allow", "label": format!("Allow {host}"), "description": "Agents can open and use this site in the Browser."},
            {"id": "all", "label": "Allow every site for 24 hours", "description": "Account, password and payment pages stay yours only."},
            {"id": "deny", "label": "Don't allow", "description": "Agents keep away from this site."},
        ],
    })
}

// ------------------------------------------------------------------ one question per host

/// `account|host` of every question still up.
static ASKING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

fn asking<T>(with: impl FnOnce(&mut HashSet<String>) -> T) -> T {
    with(&mut ASKING.lock().unwrap_or_else(PoisonError::into_inner))
}

/// True for the first ask of a host; false while its question is still up.
fn claim(account: &str, host: &str) -> bool {
    asking(|up| up.insert(format!("{account}|{host}")))
}

fn release(account: &str, host: &str) {
    asking(|up| up.remove(&format!("{account}|{host}")));
}

fn pending(account: &str) -> Vec<String> {
    let mine = format!("{account}|");
    let mut hosts: Vec<String> = asking(|up| up.iter().filter_map(|key| key.strip_prefix(&mine)).map(str::to_string).collect());
    hosts.sort();
    hosts
}

// ------------------------------------------------------------------ the stored document

/// One change of a document at a time, so two answers never lose one another.
static EDIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The signed-in account and its entropy; `None` signed out or while its data is locked.
async fn whose(api: &Api) -> Option<(&Store, String, Vec<u8>)> {
    let store = api.repos.store().await.ok()?;
    let (who, entropy) = account::entropy(store, api.repos.data_dir()).await.ok()?;
    (who.id != account::LOCAL).then_some((store, who.id, entropy))
}

async fn read(store: &Store, id: &str, entropy: &[u8]) -> Result<Option<Value>, String> {
    let Some(raw) = secrets::get_blob(store, format!("{DOC_PREFIX}{id}")).await.map_err(|e| e.to_string())? else { return Ok(None) };
    let entropy = entropy.to_vec();
    let opened = tokio::task::spawn_blocking(move || seal::open_bytes(&raw, &entropy)).await.map_err(|stopped| stopped.to_string())?;
    // One that doesn't open allows nothing, and the old setting never takes its place.
    Ok(Some(opened.ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).filter(Value::is_object).unwrap_or_else(empty_doc)))
}

async fn write(store: &Store, id: &str, entropy: &[u8], doc: &Value) -> Result<(), String> {
    let (text, entropy) = (doc.to_string(), entropy.to_vec());
    let sealed = tokio::task::spawn_blocking(move || seal::seal_bytes(text.as_bytes(), &entropy)).await.map_err(|stopped| stopped.to_string())?.map_err(|e| e.to_string())?;
    secrets::set_blob(store, format!("{DOC_PREFIX}{id}"), sealed).await.map_err(|e| e.to_string())
}

/// The Browser plugin's old `agentSites` setting, read only while an account has no document.
async fn old_setting(api: &Arc<Api>) -> Option<Value> {
    let read = crate::plugins::host_cache::methods().remove("plugin_prefs_get_all")?;
    let out = (read.run)(Arc::clone(api), Map::new()).await.ok()?;
    (out["ok"] == true).then(|| out["prefs"][PLUGIN_ID]["agentSites"].clone())
}

/// The account's document, taking the old setting over on its first read. Hold [`EDIT`].
async fn load(api: &Arc<Api>, store: &Store, id: &str, entropy: &[u8]) -> Result<Value, String> {
    let stored = read(store, id, entropy).await?;
    let setting = if stored.is_none() { old_setting(api).await } else { None };
    let (doc, keep) = found(stored, setting, crate::store::now());
    if keep {
        write(store, id, entropy, &doc).await?;
    }
    Ok(live(doc, crate::store::now()))
}

// ------------------------------------------------------------------ the launcher's copy

/// Each telling's number: a timer set by an older one stays quiet.
static TOLD: AtomicU64 = AtomicU64::new(0);

fn tell(all_until: f64, hosts: &[String]) {
    crate::launcher_event("browser_sites", json!({"all_until": all_until, "hosts": hosts}));
}

/// The launcher's copy of the list, which it checks each agent page against. Empty signed out
/// or while the account's data is locked; when "every site" ends it hears that too.
pub async fn tell_launcher(api: &Arc<Api>) {
    let turn = TOLD.fetch_add(1, Ordering::SeqCst) + 1;
    let doc = match whose(api).await {
        Some((store, id, entropy)) => {
            let _one = EDIT.lock().await;
            load(api, store, &id, &entropy).await.unwrap_or_else(|_| empty_doc())
        }
        None => empty_doc(),
    };
    let (until, hosts) = (doc["all_until"].as_f64().unwrap_or(0.0), hosts(&doc));
    tell(until, &hosts);
    if until > 0.0 {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64((until - crate::store::now()).max(0.0) + 1.0)).await;
            if TOLD.load(Ordering::SeqCst) == turn {
                tell(0.0, &hosts);
            }
        });
    }
}

/// Another account (or none) is signed in: the old account's sites go at once, then the new
/// account's list follows.
pub fn account_changed(api: Option<Arc<Api>>) {
    TOLD.fetch_add(1, Ordering::SeqCst);
    tell(0.0, &[]);
    if let Some(api) = api {
        tokio::spawn(async move { tell_launcher(&api).await });
    }
}

// ------------------------------------------------------------------ the methods

fn text(args: &Fields, name: &str) -> String {
    args.get(name).filter(|value| !value.is_null()).map(pystr).unwrap_or_default().trim().to_string()
}

fn refused(error: &str) -> Result<Value, String> {
    Ok(json!({"ok": false, "error": error}))
}

/// `{ok, all_until, sites, pending}`.
async fn browser_sites_list(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let Some((store, id, entropy)) = whose(&api).await else { return Ok(json!({"ok": true, "all_until": 0.0, "sites": [], "pending": []})) };
    let doc = {
        let _one = EDIT.lock().await;
        load(&api, store, &id, &entropy).await
    };
    match doc {
        Ok(doc) => Ok(json!({"ok": true, "all_until": doc["all_until"], "sites": doc["sites"], "pending": pending(&id)})),
        Err(error) => refused(&error),
    }
}

/// Puts the question up in the chat and answers at once; the answer is kept when it comes. A chat
/// the person set to "Allow everything" isn't asked, and the answer says so (`everything`): that
/// is read from the chat's own record here, never from the call.
async fn browser_site_ask(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let chat = text(&args, "conv_id");
    let everything = chat_allows_everything(&chat).await;
    ask_for(api, &text(&args, "host"), chat, everything).await
}

async fn ask_for(api: Arc<Api>, raw: &str, chat: String, everything: bool) -> Result<Value, String> {
    if everything && on_this_pc(raw) {
        return Ok(json!({"ok": true, "pending": false, "everything": true}));
    }
    let host = match bare_host(raw) {
        Ok(host) => host,
        Err(why) => return refused(why),
    };
    if chat.is_empty() {
        return refused("Name the chat to ask in.");
    }
    let Some((store, id, entropy)) = whose(&api).await else { return refused(SIGNED_OUT) };
    let kept = {
        let _one = EDIT.lock().await;
        match load(&api, store, &id, &entropy).await {
            Ok(doc) => match settled(&doc, &host, &chat, everything, crate::store::now()) {
                Some(after) if after != doc => write(store, &id, &entropy, &after).await.map(|()| Some(true)),
                Some(_) => Ok(Some(false)),
                None => Ok(None),
            },
            Err(error) => Err(error),
        }
    };
    match kept {
        Ok(Some(added)) => {
            if added {
                tell_launcher(&api).await; // it checks the page itself, so it hears this first
            }
            return Ok(json!({"ok": true, "pending": false, "everything": everything}));
        }
        Ok(None) => {}
        Err(error) => return refused(&error),
    }
    if claim(&id, &host) {
        let api = Arc::clone(&api);
        tokio::spawn(async move {
            let _ = ask_and_keep(&api, &id, &host, &chat).await;
            release(&id, &host);
            tell_launcher(&api).await;
        });
    }
    Ok(json!({"ok": true, "pending": true}))
}

/// The question in `chat`, then its answer kept for the account that was asked.
async fn ask_and_keep(api: &Arc<Api>, id: &str, host: &str, chat: &str) -> Result<(), String> {
    let mut params = Map::new();
    params.insert("questions".into(), json!([question(host)]));
    params.insert("conv_id".into(), json!(chat));
    let (rid, event) = crate::panel_rest::ui_rpc::submit(api, "ask_user", &params).await?;
    api.publish(vec![event]);
    // As `ducky_ask_user`: it ends with an answer, Stop, or the chat moving past it.
    let out = loop {
        if let Some(out) = crate::panel_rest::ui_rpc::wait(&rid, Duration::from_secs(30)).await {
            break out;
        }
    };
    let picked = picked(&out);
    let _one = EDIT.lock().await;
    // Signed out or switched while the question was up: it was another account's.
    let Some((store, now_id, entropy)) = whose(api).await else { return Ok(()) };
    if now_id != id {
        return Ok(());
    }
    let doc = load(api, store, id, &entropy).await?;
    let after = answered(doc.clone(), host, chat, &picked, crate::store::now());
    if after != doc {
        write(store, id, &entropy, &after).await?;
    }
    Ok(())
}

/// One site, or `*` to end "every site" now.
async fn browser_site_remove(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let host = normal(&text(&args, "host"));
    if host.is_empty() {
        return refused("Name the site to remove.");
    }
    let Some((store, id, entropy)) = whose(&api).await else { return refused(SIGNED_OUT) };
    let changed = {
        let _one = EDIT.lock().await;
        match load(&api, store, &id, &entropy).await {
            Ok(mut doc) => {
                if host == "*" {
                    doc["all_until"] = json!(0.0);
                } else if let Some(sites) = doc["sites"].as_array_mut() {
                    sites.retain(|site| site["host"].as_str() != Some(host.as_str()));
                }
                write(store, &id, &entropy, &doc).await
            }
            Err(error) => Err(error),
        }
    };
    if let Err(error) = changed {
        return refused(&error);
    }
    tell_launcher(&api).await;
    Ok(json!({"ok": true}))
}

/// Ducky's own window only: a phone, a remote viewer or a page never grants a site.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([
        ("browser_sites_list", Method { run: |api, args| Box::pin(browser_sites_list(api, args)), reach: Reach::Window }),
        ("browser_site_ask", Method { run: |api, args| Box::pin(browser_site_ask(api, args)), reach: Reach::Window }),
        ("browser_site_remove", Method { run: |api, args| Box::pin(browser_site_remove(api, args)), reach: Reach::Window }),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_800_000_000.0;

    #[test]
    fn account_and_payment_pages_are_the_persons_only() {
        // test_browser_overlay.py runs the same table.
        let table = include_str!("../../../../../ducky_app/frontend/ui_web/test_browser_never_hosts.json");
        let table: serde_json::Map<String, serde_json::Value> = serde_json::from_str(table).unwrap();
        for (url, want) in &table {
            assert_eq!(never(url), want == true, "{url}");
        }
    }

    #[test]
    fn a_site_is_a_bare_lowercase_host_without_www() {
        assert_eq!(bare_host(" WWW.Example.COM. "), Ok("example.com".to_string()));
        assert_eq!(bare_host("docs.example.com"), Ok("docs.example.com".to_string()));
        for wrong in ["", "*", "example", "https://example.com", "example.com/path", "example.com:8080", "a b.com", "-x.com", "localhost", "app.localhost", "127.0.0.1", "0.0.0.0"] {
            assert!(bare_host(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_never_list_host_is_refused_even_from_the_old_setting() {
        let site = NEVER.iter().find(|entry| !entry.contains('/')).expect("a host-only entry");
        assert!(bare_host(site).is_err(), "{site}");
        assert!(bare_host(&format!("deep.{site}")).is_err(), "{site}");
        let doc = taken_over(&json!(format!("{site}, example.com")), NOW);
        assert_eq!(hosts(&doc), ["example.com"]);
    }

    #[test]
    fn every_site_ends_after_a_day() {
        let doc = answered(empty_doc(), "example.com", "c1", &["all".into()], NOW);
        assert!(allowed(&doc, "anything.org", NOW + DAY - 1.0));
        assert_eq!(live(doc.clone(), NOW + DAY - 1.0)["all_until"], json!(NOW + DAY));
        assert!(!allowed(&doc, "anything.org", NOW + DAY));
        assert_eq!(live(doc, NOW + DAY + 1.0)["all_until"], json!(0.0));
    }

    #[test]
    fn the_old_setting_is_taken_over_once() {
        // The first read: `*` becomes a day, hosts become sites, and the document is kept.
        let (doc, keep) = found(None, Some(json!("*, www.Example.com, https://news.example.org/x")), NOW);
        assert!(keep);
        assert_eq!(doc["all_until"], json!(NOW + DAY));
        assert_eq!(hosts(&doc), ["example.com", "news.example.org"]);
        // Every later read: the stored document wins, whatever the setting says now.
        let (again, keep) = found(Some(doc.clone()), Some(json!("other.com")), NOW);
        assert!(!keep);
        assert_eq!(again, doc);
        // The setting could not be read: nothing is kept, so the next read tries again.
        assert_eq!(found(None, None, NOW), (empty_doc(), false));
        assert_eq!(hosts(&taken_over(&json!(["a.com", "a.com", "b.com"]), NOW)), ["a.com", "b.com"]);
        assert_eq!(hosts(&taken_over(&json!("[\"c.com\"]"), NOW)), ["c.com"]);
    }

    #[test]
    fn writing_the_plugin_setting_changes_nothing() {
        // A plugin writes `agentSites="*"` after the account has its document: agents still ask.
        let stored = answered(empty_doc(), "example.com", "c1", &["allow".into()], NOW);
        let (doc, keep) = found(Some(stored), Some(json!("*")), NOW);
        assert!(!keep);
        assert!(!allowed(&doc, "evil.com", NOW) && !allowed(&doc, "notexample.com", NOW));
        assert!(allowed(&doc, "example.com", NOW) && allowed(&doc, "docs.example.com", NOW));
        assert_eq!(doc["all_until"], json!(0.0));
    }

    #[test]
    fn one_question_per_host() {
        let account = "a_test_one_question";
        assert!(claim(account, "example.com"));
        assert!(!claim(account, "example.com"));
        assert!(claim(account, "other.com"));
        assert!(claim("a_test_someone_else", "example.com"));
        assert_eq!(pending(account), ["example.com", "other.com"]);
        release(account, "example.com");
        assert!(claim(account, "example.com"));
        for (who, host) in [(account, "example.com"), (account, "other.com"), ("a_test_someone_else", "example.com")] {
            release(who, host);
        }
        assert!(pending(account).is_empty());
    }

    #[test]
    fn an_unlisted_answer_allows_nothing() {
        let start = empty_doc();
        for picked in [vec![], vec!["deny".to_string()], vec!["once".into()], vec!["Allow example.com".into()], vec!["*".into()]] {
            assert_eq!(answered(start.clone(), "example.com", "c1", &picked, NOW), start, "{picked:?}");
        }
        let out = json!({"answers": {QUESTION_ID: {"selected": ["allow"]}}, "text": "allow every site"});
        let doc = answered(start.clone(), "example.com", "c1", &picked(&out), NOW);
        assert_eq!(doc["sites"], json!([{"host": "example.com", "at": NOW, "chat": "c1"}]));
        assert_eq!(doc["all_until"], json!(0.0));
        // Another question's answer is not this one's.
        let other = json!({"answers": {"web_access": {"selected": ["all"]}}});
        assert_eq!(answered(start.clone(), "example.com", "c1", &picked(&other), NOW), start);
    }

    #[test]
    fn a_chat_that_may_do_everything_gets_the_one_site_without_a_question() {
        let doc = settled(&empty_doc(), "example.com", "c1", true, NOW).expect("nobody is asked");
        assert_eq!(doc["sites"], json!([{"host": "example.com", "at": NOW, "chat": "c1"}]));
        assert_eq!(doc["all_until"], json!(0.0), "never every site");
        assert!(!allowed(&doc, "other.com", NOW));
        // Allowed before: the document stays as it is.
        assert_eq!(settled(&doc, "docs.example.com", "c2", true, NOW), Some(doc.clone()));
        // A normal chat is asked, unless agents may use the site already.
        assert_eq!(settled(&empty_doc(), "example.com", "c1", false, NOW), None);
        assert_eq!(settled(&doc, "example.com", "c2", false, NOW), Some(doc));
    }

    #[tokio::test]
    async fn everything_gives_no_bank_page_and_nothing_signed_out() {
        let dir = std::env::temp_dir().join(format!("ducky-sites-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let ask = |host: &'static str, everything| ask_for(Arc::clone(&api), host, "c1".into(), everything);
        let bank = NEVER.iter().find(|entry| !entry.contains('/')).expect("a host-only entry").as_str();
        for everything in [true, false] {
            let out = ask(bank, everything).await.unwrap();
            assert_eq!(out["ok"], false, "{bank}");
            assert!(out["error"].as_str().unwrap().starts_with("Only you can use this site"), "{out}");
            assert_eq!(ask("example.com", everything).await.unwrap(), json!({"ok": false, "error": SIGNED_OUT}));
        }
        // A page on this PC is never kept as a site: only a chat that may do everything passes.
        assert_eq!(ask("localhost", true).await.unwrap(), json!({"ok": true, "pending": false, "everything": true}));
        assert_eq!(ask("localhost", false).await.unwrap()["ok"], false);
        // The call can't say it for the chat.
        let args = json!({"host": "localhost", "conv_id": "", "everything": true});
        assert_eq!(browser_site_ask(Arc::clone(&api), args.as_object().unwrap().clone()).await.unwrap()["ok"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_question_is_the_persons_own() {
        let q = question("example.com");
        assert_eq!(q["prompt"], "Let agents use example.com in the Browser?");
        assert_eq!(q["person_only"], true);
        let labels: Vec<&str> = q["options"].as_array().unwrap().iter().map(|o| o["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["Allow example.com", "Allow every site for 24 hours", "Don't allow"]);
    }

    #[test]
    fn a_damaged_document_reads_as_an_empty_list() {
        assert_eq!(live(json!("not a doc"), NOW), empty_doc());
        assert_eq!(live(json!({"all_until": "soon", "sites": 4}), NOW), empty_doc());
    }
}
