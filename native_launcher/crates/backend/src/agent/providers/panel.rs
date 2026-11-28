//! Settings' and the model picker's account calls (`frontend/ui_web/panel_api_settings.py`,
//! "Accounts per gateway"): `{ok: true, ...}`, or `{ok: false, error}` when refused.
//!
//! A call that changed accounts tells every window (`gateway_accounts_changed`), as Python's
//! `accounts_changed` does.
//! ponytail: Python also fetches the model lists again then (`kick_model_refresh`); that
//! stays Python's until the model lists move with the plugin host.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::accounts::Accounts;
use crate::api::settings::failed;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

/// `str(value or "")`.
fn arg(args: &Fields, name: &str) -> String {
    args.get(name).filter(|value| truthy(value)).map(pystr).unwrap_or_default()
}

/// An argument with a default in the contract: the default when it was not given at all.
fn arg_or(args: &Fields, name: &str, default: &str) -> String {
    if args.contains_key(name) { arg(args, name) } else { default.to_string() }
}

fn accounts(api: &Api) -> Accounts {
    Accounts::new(api.repos.data_dir())
}

/// `_accounts_call`: the provider named, then `work`; `changed` tells the windows.
async fn call<F, Fut>(api: &Api, args: &Fields, changed: bool, work: F) -> Result<Value, String>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = crate::store::Result<Value>>,
{
    let provider = arg(args, "provider").trim().to_lowercase();
    if provider.is_empty() {
        return Ok(json!({"ok": false, "error": "provider required"}));
    }
    let out = match work(provider.clone()).await {
        Ok(out) => out,
        Err(refused) => return Ok(json!({"ok": false, "error": failed(refused)})),
    };
    let mut done = json!({"ok": true});
    if let Value::Object(fields) = out {
        done.as_object_mut().expect("an object").extend(fields);
    }
    if changed {
        api.publish(vec![json!({"type": "gateway_accounts_changed", "provider": provider})]);
    }
    Ok(done)
}

pub async fn add_gateway_account(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (label, kind) = (arg(&args, "label"), arg_or(&args, "kind", "key"));
    let accounts = accounts(&api);
    call(&api, &args, true, |p| async move { Ok(json!({"id": accounts.add(&p, &label, &kind).await?})) }).await
}

pub async fn rename_gateway_account(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (account, label) = (arg(&args, "account"), arg(&args, "label"));
    let accounts = accounts(&api);
    call(&api, &args, true, |p| async move { accounts.rename(&p, &account, &label).await.map(|()| Value::Null) }).await
}

pub async fn reorder_gateway_accounts(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let ids: Vec<String> = args.get("ids").and_then(Value::as_array).map(|ids| ids.iter().map(pystr).collect()).unwrap_or_default();
    let accounts = accounts(&api);
    call(&api, &args, true, |p| async move { accounts.reorder(&p, ids).await.map(|()| Value::Null) }).await
}

/// The model picker's account switch: later turns run as this account.
pub async fn set_gateway_account(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let account = arg(&args, "account");
    let accounts = accounts(&api);
    call(&api, &args, true, |p| async move { accounts.set_active(&p, &account).await.map(|()| Value::Null) }).await
}

/// The model picker in a chat: this chat runs as `account_id` ("" = the default).
pub async fn set_chat_account(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (conv_id, account) = (arg(&args, "conv_id"), arg(&args, "account_id"));
    let accounts = accounts(&api);
    call(&api, &args, false, |p| async move { accounts.set_chat_account(&p, &conv_id, &account).await.map(|()| Value::Null) }).await
}

/// `{account, label, follows_default}`: the account this chat runs as.
pub async fn get_chat_account(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let conv_id = arg(&args, "conv_id");
    let accounts = accounts(&api);
    call(&api, &args, false, |p| async move {
        let mine = accounts.chat_account(&p, &conv_id).await?;
        let account = match &mine {
            Some(id) => id.clone(),
            None => accounts.active(&p).await?,
        };
        let label = accounts.list(&p).await?.into_iter().find(|a| a.id == account).map_or_else(|| "No account".to_string(), |a| a.label);
        Ok(json!({"account": account, "label": label, "follows_default": mine.is_none()}))
    })
    .await
}

/// `key` "" keeps the saved key; `base_url` null (or not given) keeps the saved URL, "" clears it.
pub async fn set_gateway_account_key(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (account, key) = (arg(&args, "account"), arg(&args, "key"));
    let base_url = args.get("base_url").filter(|url| !url.is_null()).map(pystr);
    let store = api.repos.store().await.map_err(failed)?;
    let accounts = accounts(&api);
    call(&api, &args, true, |p| async move {
        accounts.save_key_account(store, &p, &account, &key, base_url.as_deref()).await.map(|()| Value::Null)
    })
    .await
}

pub async fn set_gateway_auto_switch(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let on = args.get("on").is_none_or(truthy);
    let accounts = accounts(&api);
    call(&api, &args, false, |p| async move { accounts.set_auto_switch(&p, on).await.map(|()| Value::Null) }).await
}
