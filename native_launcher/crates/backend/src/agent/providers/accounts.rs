//! Any number of accounts (API keys or CLI logins) per provider (`backend/agent/accounts.py`),
//! in the same `accounts.json` under Ducky's data folder, so both backends read one state.
//!
//! Account `default` is the key saved as plain `provider` (or the CLI's own login); every
//! other account keeps its key as `provider@<id>`.
//! ponytail: an in-process lock, as Python's: the other backend writing at the same instant
//! can lose one edit (atomic replace, never a torn file). Move to the ducky.db kv if it bites.
//! ponytail: a row with no kind reads as "key" (Python asks the plugin whether the provider
//! is a coding agent with logins); only `with_keys_first` looks, and login rows hold no key.
//! ponytail: removing an account and the CLI login hooks call the plugin; they stay Python's
//! until the plugin host moves.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Map, Value};

use super::secrets as keys;
use crate::store::pyjson::{repr, truthy};
use crate::store::{blocking, now, Error, Result, Store};

pub const DEFAULT: &str = "default";
/// How long an account that hit its limit is skipped.
pub const EXHAUSTED_S: f64 = 15.0 * 60.0;

static LOCK: Mutex<()> = Mutex::new(());

fn state_path(root: &Path) -> PathBuf {
    root.join("accounts.json")
}

#[allow(clippy::disallowed_methods)] // on a blocking thread
fn load(root: &Path) -> Value {
    let text = std::fs::read_to_string(state_path(root)).unwrap_or_default();
    serde_json::from_str::<Value>(&text).ok().filter(Value::is_object).unwrap_or_else(|| json!({}))
}

#[allow(clippy::disallowed_methods)] // on a blocking thread
fn save(root: &Path, data: &Value) -> Result<()> {
    std::fs::create_dir_all(root)?;
    let tmp = root.join(format!("accounts.json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(data).unwrap_or_default())?;
    std::fs::rename(&tmp, state_path(root))?;
    Ok(())
}

fn obj(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = json!({});
    }
    value.as_object_mut().expect("an object")
}

fn id_of(row: &Value) -> &str {
    row["id"].as_str().unwrap_or_default()
}

fn no_account(id: &str) -> Error {
    Error(format!("no account {}", repr(&json!(id))))
}

/// One provider's state, with the `default` row back unless it was removed (`_provider`).
fn provider<'a>(data: &'a mut Value, name: &str) -> &'a mut Map<String, Value> {
    let providers = obj(obj(data).entry("providers").or_insert_with(|| json!({})));
    let p = obj(providers.entry(name).or_insert_with(|| json!({})));
    let no_default = truthy(p.get("no_default").unwrap_or(&Value::Null));
    let accounts = p.entry("accounts").or_insert_with(|| json!([]));
    if !accounts.is_array() {
        *accounts = json!([]);
    }
    let rows = accounts.as_array_mut().expect("a list");
    if !no_default && !rows.iter().any(|row| id_of(row) == DEFAULT) {
        rows.insert(0, json!({"id": DEFAULT, "label": "Default", "kind": ""}));
    }
    p
}

fn rows(p: &Map<String, Value>) -> &Vec<Value> {
    p["accounts"].as_array().expect("a list")
}

fn rows_mut(p: &mut Map<String, Value>) -> &mut Vec<Value> {
    p.get_mut("accounts").and_then(Value::as_array_mut).expect("a list")
}

fn find<'a>(p: &'a mut Map<String, Value>, id: &str) -> Result<&'a mut Value> {
    rows_mut(p).iter_mut().find(|row| id_of(row) == id).ok_or_else(|| no_account(id))
}

fn until(p: &Map<String, Value>, id: &str, now: f64) -> Option<f64> {
    p.get("exhausted").and_then(|e| e.get(id)).and_then(Value::as_f64).filter(|t| *t != 0.0 && *t > now)
}

/// The account new chats run as in one provider's state (`active_account_in`).
fn active_in(p: &Map<String, Value>) -> String {
    let ids: Vec<&str> = rows(p).iter().map(id_of).collect();
    let active = p.get("active").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or(DEFAULT);
    if ids.contains(&active) { active } else { ids.first().copied().unwrap_or(DEFAULT) }.to_string()
}

/// One account as `list_accounts` lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub active: bool,
    pub exhausted_until: Option<f64>,
    pub base_url: String,
}

impl Account {
    pub fn to_json(&self) -> Value {
        json!({"id": self.id, "label": self.label, "kind": self.kind, "active": self.active,
               "exhausted_until": self.exhausted_until, "base_url": self.base_url})
    }
}

fn listed(p: &Map<String, Value>) -> Vec<Account> {
    let (active, now) = (active_in(p), now());
    let text = |row: &Value, name: &str| row.get(name).and_then(Value::as_str).unwrap_or_default().to_string();
    let blank = if rows(p).iter().all(|row| !text(row, "kind").is_empty()) { "" } else { "key" };
    rows(p)
        .iter()
        .map(|row| {
            let (id, label, kind) = (id_of(row).to_string(), text(row, "label"), text(row, "kind"));
            Account {
                label: if label.is_empty() { id.clone() } else { label },
                kind: if kind.is_empty() { blank.to_string() } else { kind },
                active: id == active,
                exhausted_until: until(p, &id, now),
                base_url: text(row, "base_url"),
                id,
            }
        })
        .collect()
}

/// The secret a key account keeps its key under.
pub fn secret_name(provider: &str, id: &str) -> String {
    if id == DEFAULT { provider.to_string() } else { format!("{provider}@{id}") }
}

/// The account a chat picked for itself, as stored (it may be gone since).
fn picked_in(data: &Value, provider: &str, conv_id: &str) -> Option<String> {
    data.pointer(&format!("/chat_accounts/{}/{}", escape(conv_id), escape(provider))).and_then(Value::as_str).map(str::to_string)
}

/// Every provider's accounts and every chat's pick, read once: a list of all chats asks for each.
pub struct Snapshot(Value);

impl Snapshot {
    /// The providers with saved accounts.
    pub fn providers(&self) -> Vec<String> {
        self.0["providers"].as_object().into_iter().flatten().map(|(name, _)| name.clone()).collect()
    }

    pub fn accounts(&mut self, provider: &str) -> Vec<Account> {
        listed(provider_ref(&mut self.0, provider))
    }

    /// The account this chat runs as, and whether it only follows the default.
    pub fn of_chat(&mut self, provider: &str, conv_id: &str) -> Option<(Account, bool)> {
        let picked = picked_in(&self.0, provider, conv_id);
        let rows = self.accounts(provider);
        let own = rows.iter().find(|a| picked.as_ref() == Some(&a.id));
        let follows = own.is_none();
        own.or_else(|| rows.iter().find(|a| a.active)).map(|a| (a.clone(), follows))
    }

    /// When an account this chat may run as is free again, as [`Accounts::pick`] chooses: any of
    /// the provider's, or only its own with auto-switch off. None when one is free now.
    pub fn full_until(&mut self, provider: &str, conv_id: &str) -> Option<f64> {
        let switches = provider_ref(&mut self.0, provider).get("auto_switch") != Some(&json!(false));
        let may: Vec<Account> = if switches { self.accounts(provider) } else { self.of_chat(provider, conv_id).map(|(account, _)| account).into_iter().collect() };
        let full: Option<Vec<f64>> = may.iter().map(|account| account.exhausted_until).collect();
        full?.into_iter().reduce(f64::min)
    }
}

/// The accounts kept under one data folder.
#[derive(Clone)]
pub struct Accounts {
    root: PathBuf,
}

impl Accounts {
    pub fn new(data_dir: &Path) -> Accounts {
        Accounts { root: data_dir.to_path_buf() }
    }

    /// `work` on the state; `keep` writes it back.
    async fn with<T: Send + 'static>(&self, keep: bool, work: impl FnOnce(&mut Value) -> Result<T> + Send + 'static) -> Result<T> {
        let root = self.root.clone();
        blocking(move || {
            let _held = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut data = load(&root);
            let out = work(&mut data)?;
            if keep {
                save(&root, &data)?;
            }
            Ok(out)
        })
        .await
    }

    pub async fn snapshot(&self) -> Result<Snapshot> {
        self.with(false, |data| Ok(Snapshot(data.take()))).await
    }

    pub async fn list(&self, provider: &str) -> Result<Vec<Account>> {
        let provider = provider.to_string();
        self.with(false, move |data| Ok(listed(provider_ref(data, &provider)))).await
    }

    pub async fn add(&self, provider: &str, label: &str, kind: &str) -> Result<String> {
        if kind != "key" && kind != "login" {
            return Err(Error("kind must be 'key' or 'login'".into()));
        }
        let (provider, label, kind) = (provider.to_string(), label.trim().to_string(), kind.to_string());
        self.with(true, move |data| {
            let p = provider_mut(data, &provider);
            if rows(p).is_empty() {
                // Every account was removed: the first new one is default again.
                p.remove("no_default");
                p.remove("active");
                let label = if label.is_empty() { "Default".to_string() } else { label };
                rows_mut(p).push(json!({"id": DEFAULT, "label": label, "kind": kind}));
                return Ok(DEFAULT.to_string());
            }
            let taken: HashSet<String> = rows(p).iter().map(|row| id_of(row).to_string()).collect();
            let mut new_id = crate::api::uuid4().replace('-', "")[..4].to_string();
            while taken.contains(&new_id) {
                new_id = crate::api::uuid4().replace('-', "")[..4].to_string();
            }
            for row in rows_mut(p).iter_mut() {
                if row.get("kind").and_then(Value::as_str).unwrap_or_default().is_empty() {
                    row["kind"] = json!(kind); // a provider's accounts are all keys or all logins
                }
            }
            let label = if label.is_empty() { format!("Account {}", taken.len() + 1) } else { label };
            rows_mut(p).push(json!({"id": new_id, "label": label, "kind": kind}));
            Ok(new_id)
        })
        .await
    }

    pub async fn rename(&self, provider: &str, id: &str, label: &str) -> Result<()> {
        let (provider, id, label) = (provider.to_string(), id.to_string(), label.trim().to_string());
        self.with(true, move |data| {
            let row = find(provider_mut(data, &provider), &id)?;
            row["label"] = json!(if label.is_empty() { id.clone() } else { label });
            Ok(())
        })
        .await
    }

    /// Accounts in `ids` order; the ones not named keep their order after them.
    pub async fn reorder(&self, provider: &str, ids: Vec<String>) -> Result<()> {
        let provider = provider.to_string();
        self.with(true, move |data| {
            let rank = |row: &Value| ids.iter().position(|id| id == id_of(row)).unwrap_or(ids.len());
            rows_mut(provider_mut(data, &provider)).sort_by_key(rank); // stable
            Ok(())
        })
        .await
    }

    pub async fn active(&self, provider: &str) -> Result<String> {
        Ok(self.list(provider).await?.into_iter().find(|a| a.active).map_or_else(|| DEFAULT.to_string(), |a| a.id))
    }

    pub async fn set_active(&self, provider: &str, id: &str) -> Result<()> {
        let (provider, id) = (provider.to_string(), id.to_string());
        self.with(true, move |data| {
            let p = provider_mut(data, &provider);
            find(p, &id)?;
            p.insert("active".into(), json!(id));
            Ok(())
        })
        .await
    }

    /// The account this chat picked, `None` when it follows the default.
    pub async fn chat_account(&self, provider: &str, conv_id: &str) -> Result<Option<String>> {
        if conv_id.is_empty() {
            return Ok(None);
        }
        let (provider, conv_id) = (provider.to_string(), conv_id.to_string());
        self.with(false, move |data| {
            let picked = picked_in(data, &provider, &conv_id);
            let p = provider_ref(data, &provider);
            Ok(picked.filter(|id| rows(p).iter().any(|row| id_of(row) == id)))
        })
        .await
    }

    /// This chat runs as `id` from now on; "" follows the default again.
    pub async fn set_chat_account(&self, provider: &str, conv_id: &str, id: &str) -> Result<()> {
        if conv_id.is_empty() {
            return Err(Error("conv_id required".into()));
        }
        let (provider, conv_id, id) = (provider.to_string(), conv_id.to_string(), id.to_string());
        self.with(true, move |data| {
            if !id.is_empty() {
                find(provider_mut(data, &provider), &id)?;
            }
            let chats = obj(obj(data).entry("chat_accounts").or_insert_with(|| json!({})));
            if !id.is_empty() {
                obj(chats.entry(conv_id).or_insert_with(|| json!({}))).insert(provider, json!(id));
            } else {
                if let Some(picked) = chats.get_mut(&conv_id).and_then(Value::as_object_mut) {
                    picked.remove(&provider);
                }
                if !chats.get(&conv_id).is_some_and(truthy) {
                    chats.remove(&conv_id);
                }
            }
            Ok(())
        })
        .await
    }

    pub async fn auto_switch(&self, provider: &str) -> Result<bool> {
        let provider = provider.to_string();
        self.with(false, move |data| Ok(provider_ref(data, &provider).get("auto_switch") != Some(&json!(false)))).await
    }

    pub async fn set_auto_switch(&self, provider: &str, on: bool) -> Result<()> {
        let provider = provider.to_string();
        self.with(true, move |data| {
            provider_mut(data, &provider).insert("auto_switch".into(), json!(on));
            Ok(())
        })
        .await
    }

    /// This account hit its limit until `until` (epoch seconds; default 15 minutes).
    pub async fn mark_exhausted(&self, provider: &str, id: &str, until: Option<f64>) -> Result<()> {
        let (provider, id) = (provider.to_string(), id.to_string());
        self.with(true, move |data| {
            let p = provider_mut(data, &provider);
            if find(p, &id).is_err() {
                return Ok(()); // removed meanwhile: nothing to mark
            }
            let at = until.filter(|t| *t != 0.0).unwrap_or_else(|| now() + EXHAUSTED_S);
            obj(p.entry("exhausted").or_insert_with(|| json!({}))).insert(id, json!(at));
            Ok(())
        })
        .await
    }

    /// A turn of this chat went through though every account it may run as was marked full: the
    /// one it ran as, the soonest free, is not (its limit was lifted early). True when a mark went.
    pub async fn works_again(&self, provider: &str, conv_id: &str) -> Result<bool> {
        let Some(at) = self.snapshot().await?.full_until(provider, conv_id) else { return Ok(false) };
        let provider = provider.to_string();
        self.with(true, move |data| {
            if let Some(full) = provider_mut(data, &provider).get_mut("exhausted").and_then(Value::as_object_mut) {
                full.retain(|_, until| until.as_f64() != Some(at));
            }
            Ok(true)
        })
        .await
    }

    pub async fn base_url(&self, provider: &str, id: &str) -> Result<String> {
        Ok(self.list(provider).await?.into_iter().find(|a| a.id == id).map(|a| a.base_url).unwrap_or_default())
    }

    /// Save the account's base URL (http or https only); "" clears it.
    pub async fn set_base_url(&self, provider: &str, id: &str, url: &str) -> Result<()> {
        let url = url.trim().trim_end_matches('/').to_string();
        let lower = url.to_lowercase();
        if !url.is_empty() && !(lower.starts_with("https://") || lower.starts_with("http://")) {
            return Err(Error("Base URL must start with https:// or http://".into()));
        }
        let (provider, id) = (provider.to_string(), id.to_string());
        self.with(true, move |data| {
            let row = obj(find(provider_mut(data, &provider), &id)?);
            if url.is_empty() {
                row.remove("base_url");
            } else {
                row.insert("base_url".into(), json!(url));
            }
            Ok(())
        })
        .await
    }

    async fn must_exist(&self, provider: &str, id: &str) -> Result<()> {
        let (provider, id) = (provider.to_string(), id.to_string());
        self.with(false, move |data| find(provider_mut(data, &provider), &id).map(drop)).await
    }

    pub async fn key(&self, store: &Store, provider: &str, id: &str) -> Result<Option<String>> {
        keys::get_key(store, &secret_name(provider, id)).await
    }

    pub async fn set_key(&self, store: &Store, provider: &str, id: &str, value: &str) -> Result<()> {
        self.must_exist(provider, id).await?;
        keys::set_key(store, &secret_name(provider, id), value).await
    }

    /// The Accounts table's save: a key ("" keeps the saved one) and/or a base URL
    /// (`None` keeps it, "" clears it).
    pub async fn save_key_account(&self, store: &Store, provider: &str, id: &str, key: &str, base_url: Option<&str>) -> Result<()> {
        if let Some(url) = base_url {
            self.set_base_url(provider, id, url).await?;
        }
        if !key.is_empty() {
            self.set_key(store, provider, id, key).await?;
        }
        Ok(())
    }

    /// The ids of `accounts` that hold a key.
    pub async fn keyed(&self, store: &Store, provider: &str, accounts: &[Account]) -> Result<HashSet<String>> {
        let mut out = HashSet::new();
        for account in accounts {
            if self.key(store, provider, &account.id).await?.is_some() {
                out.insert(account.id.clone());
            }
        }
        Ok(out)
    }

    /// Key accounts that hold a key, when any does; logins, and a provider with no key at
    /// all, as they are (`with_keys_first`).
    pub fn with_keys_first(accounts: Vec<Account>, keyed: &HashSet<String>) -> Vec<Account> {
        if accounts.is_empty() || accounts.iter().any(|a| a.kind == "login") {
            return accounts;
        }
        let with_key: Vec<Account> = accounts.iter().filter(|a| keyed.contains(&a.id)).cloned().collect();
        if with_key.is_empty() { accounts } else { with_key }
    }

    /// The account to run as now (`pick_account`): the chat's own (else the default), unless
    /// it is full and auto-switch is on; then the next one in order that isn't; all full →
    /// the one whose limit resets first. `is_full(id)` adds a live check.
    pub async fn pick(&self, store: &Store, provider: &str, conv_id: &str, is_full: impl Fn(&str, &HashSet<String>) -> bool) -> Result<String> {
        let all = self.list(provider).await?;
        let keyed = self.keyed(store, provider, &all).await?;
        let accounts = Accounts::with_keys_first(all, &keyed);
        if accounts.is_empty() {
            return Ok(DEFAULT.to_string());
        }
        let mine = self.chat_account(provider, conv_id).await?;
        let start = accounts.iter().position(|a| mine.as_ref().map_or(a.active, |id| &a.id == id)).unwrap_or(0);
        if !self.auto_switch(provider).await? {
            return Ok(accounts[start].id.clone());
        }
        let ring: Vec<&Account> = accounts[start..].iter().chain(&accounts[..start]).collect();
        if let Some(free) = ring.iter().find(|a| a.exhausted_until.is_none() && !is_full(&a.id, &keyed)) {
            return Ok(free.id.clone());
        }
        let soonest = ring.iter().fold(ring[0], |best, a| if a.exhausted_until.unwrap_or(f64::INFINITY) < best.exhausted_until.unwrap_or(f64::INFINITY) { a } else { best });
        Ok(soonest.id.clone())
    }

    /// The account whose saved key `api_key` is, when the provider has 2+ accounts.
    pub async fn account_for_key(&self, store: &Store, provider: &str, api_key: &str) -> Result<Option<String>> {
        let rows = self.list(provider).await?;
        if rows.len() < 2 || api_key.is_empty() {
            return Ok(None);
        }
        for row in rows {
            if self.key(store, provider, &row.id).await?.as_deref() == Some(api_key) {
                return Ok(Some(row.id));
            }
        }
        Ok(None)
    }

    /// The base URL of the account that holds `api_key` ("" when none or unset).
    pub async fn base_url_for_key(&self, store: &Store, provider: &str, api_key: &str) -> Result<String> {
        if api_key.is_empty() {
            return Ok(String::new());
        }
        for row in self.list(provider).await? {
            if !row.base_url.is_empty() && self.key(store, provider, &row.id).await?.as_deref() == Some(api_key) {
                return Ok(row.base_url);
            }
        }
        Ok(String::new())
    }
}

/// A JSON pointer's escaping of one name.
fn escape(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

/// The provider's state with its default row, for reading (Python reads through
/// `_provider` too; a read never saves what it filled in).
fn provider_ref<'a>(data: &'a mut Value, name: &str) -> &'a Map<String, Value> {
    provider(data, name)
}

fn provider_mut<'a>(data: &'a mut Value, name: &str) -> &'a mut Map<String, Value> {
    provider(data, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-accounts-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn accounts_are_added_ordered_and_picked_like_python() {
        let dir = temp();
        let accounts = Accounts::new(&dir);
        assert_eq!(accounts.list("openai").await.unwrap().iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["default"]);
        let second = accounts.add("openai", "  ", "key").await.unwrap();
        assert_eq!(second.len(), 4);
        let rows = accounts.list("openai").await.unwrap();
        assert_eq!((rows[0].kind.as_str(), rows[1].label.as_str()), ("key", "Account 2"));
        assert!(accounts.add("openai", "x", "token").await.unwrap_err().0.contains("kind must be"));
        assert_eq!(accounts.rename("openai", "nope", "x").await.unwrap_err().0, "no account 'nope'");
        accounts.reorder("openai", vec![second.clone()]).await.unwrap();
        assert_eq!(accounts.list("openai").await.unwrap()[0].id, second);
        // The default stays the active one until another is picked.
        assert_eq!(accounts.active("openai").await.unwrap(), DEFAULT);
        accounts.set_active("openai", &second).await.unwrap();
        assert_eq!(accounts.active("openai").await.unwrap(), second);
        // A chat's own pick, and back to the default.
        accounts.set_chat_account("openai", "c1", DEFAULT).await.unwrap();
        assert_eq!(accounts.chat_account("openai", "c1").await.unwrap().as_deref(), Some(DEFAULT));
        // The same, read once for every chat.
        let mut all = accounts.snapshot().await.unwrap();
        assert_eq!(all.providers(), ["openai"]);
        assert_eq!(all.of_chat("openai", "c1").map(|(a, follows)| (a.id, follows)), Some((DEFAULT.to_string(), false)));
        assert_eq!(all.of_chat("openai", "c2").map(|(a, follows)| (a.id, follows)), Some((second.clone(), true)));
        accounts.set_chat_account("openai", "c1", "").await.unwrap();
        assert_eq!(accounts.chat_account("openai", "c1").await.unwrap(), None);
        assert!(load(&dir).get("chat_accounts").unwrap().as_object().unwrap().is_empty());
        // Exhausted until later; a past time is no limit.
        accounts.mark_exhausted("openai", &second, Some(now() + 60.0)).await.unwrap();
        accounts.mark_exhausted("openai", DEFAULT, Some(now() - 1.0)).await.unwrap();
        let rows = accounts.list("openai").await.unwrap();
        assert!(rows.iter().find(|a| a.id == second).unwrap().exhausted_until.is_some());
        assert!(rows.iter().find(|a| a.id == DEFAULT).unwrap().exhausted_until.is_none());
        // One is free: no chat waits. With auto-switch off a chat waits for its own.
        assert_eq!(accounts.snapshot().await.unwrap().full_until("openai", "c1"), None);
        accounts.set_auto_switch("openai", false).await.unwrap();
        assert!(accounts.snapshot().await.unwrap().full_until("openai", "c1").is_some(), "it follows the default, which is full");
        accounts.set_auto_switch("openai", true).await.unwrap();
        // Both full: until the first is free; a turn that goes through clears that one.
        let soon = now() + 30.0;
        accounts.mark_exhausted("openai", DEFAULT, Some(soon)).await.unwrap();
        assert!(accounts.snapshot().await.unwrap().full_until("openai", "c1").is_some_and(|at| (at - soon).abs() < 0.01));
        assert!(accounts.works_again("openai", "c1").await.unwrap() && !accounts.works_again("openai", "c1").await.unwrap());
        let rows = accounts.list("openai").await.unwrap();
        assert_eq!(rows.iter().filter(|a| a.exhausted_until.is_some()).map(|a| a.id.clone()).collect::<Vec<_>>(), [second.clone()]);
        assert!(accounts.set_base_url("openai", DEFAULT, "ftp://x").await.is_err());
        accounts.set_base_url("openai", DEFAULT, " https://proxy.example/v1/ ").await.unwrap();
        assert_eq!(accounts.base_url("openai", DEFAULT).await.unwrap(), "https://proxy.example/v1");
        assert!(accounts.auto_switch("openai").await.unwrap());
        accounts.set_auto_switch("openai", false).await.unwrap();
        assert!(!accounts.auto_switch("openai").await.unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keys_first_skips_an_empty_default() {
        let row = |id: &str, kind: &str| Account { id: id.into(), label: id.into(), kind: kind.into(), active: false, exhausted_until: None, base_url: String::new() };
        let keyed = HashSet::from(["k2".to_string()]);
        let picked = Accounts::with_keys_first(vec![row("default", "key"), row("k2", "key")], &keyed);
        assert_eq!(picked.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["k2"]);
        let logins = Accounts::with_keys_first(vec![row("default", "login"), row("k2", "login")], &keyed);
        assert_eq!(logins.len(), 2);
        assert_eq!(Accounts::with_keys_first(vec![row("default", "key")], &HashSet::new()).len(), 1);
        assert_eq!(secret_name("openai", "default"), "openai");
        assert_eq!(secret_name("openai", "ab12"), "openai@ab12");
    }
}
