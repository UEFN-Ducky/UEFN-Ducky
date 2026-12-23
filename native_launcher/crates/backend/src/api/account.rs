//! The Account tab's reads and the login row's writes (`frontend/duckyos_account.py`:
//! `refresh_status`, `get_status`, `list_account_pcs`, `revoke_account_pc`, `_save_blob`).
//!
//! Every write of the login row goes through [`save_login`], so a sign-out, an expired
//! session and an unpaired PC all drop the old account's data key copy and tell the
//! windows who is signed in now.
//! When this backend owns presence ([`owns_presence`]), a change of account or device
//! key also restarts the presence beat and the remote mailbox: stopped at once, started
//! again only while someone is signed in.
//! A new account's data key is fetched then ([`settle`]), and what it still has in
//! plaintext on this PC is sealed.
//! Plugins that listen for account changes, and their spaces, hear each change and each
//! Account → Refresh ([`crate::plugins::account_changed`]).
//! A website session with no device key keeps its data key in memory only, as Python
//! does; a start fetches it again ([`settle_at_start`]).

mod login;
pub mod tools;
#[path = "account_vault.rs"]
pub mod vault;

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Method, Url};
use serde_json::{json, Map, Value};

use super::chats::removed;
use super::settings::failed;
use super::site::{collect, network, resolve_base_url, send, session_cookies, text, Answer, Collect, Refused, DEFAULT_BASE_URL, USER_AGENT};
use super::Api;
use crate::store::pyjson::{dumps, int, pystr, truthy};
use crate::store::{account, account_rows, seal, seal_pending, sealed_file, secrets};

pub use login::{duckyos_cancel_login, duckyos_login, fetch_agent_caps};

type Fields = Map<String, Value>;

/// The login row as an object (`_load_blob`): empty signed out.
async fn stored(api: &Api) -> Result<Value, String> {
    let store = api.repos.store().await.map_err(failed)?;
    let login = account::login(store).await.map_err(failed)?;
    Ok(if login.is_object() { login } else { json!({}) })
}

/// `_save_blob` and `_clear_blob` (an empty `login`): the one place the login row is
/// written. Empty fields are not kept.
pub(super) async fn save_login(api: &Api, mut login: Value) -> Result<(), String> {
    let store = api.repos.store().await.map_err(failed)?;
    let before = account::login(store).await.map_err(failed)?;
    let fields = login.as_object_mut().ok_or("a login is an object")?;
    fields.retain(|_, value| !(value.is_null() || [json!(""), json!([]), json!({})].contains(value)));
    if fields.is_empty() {
        secrets::delete(store, secrets::LOGIN_NAME.to_string()).await.map_err(failed)?;
    } else {
        let text = login.to_string();
        let sealed = tokio::task::spawn_blocking(move || seal::protect_secret(&text)).await.map_err(|stopped| stopped.to_string())?.map_err(failed)?;
        secrets::set_blob(store, secrets::LOGIN_NAME.to_string(), sealed).await.map_err(failed)?;
    }
    let (was, now) = (account::key_of(&before), account::key_of(&login));
    if was != now || before["device_key"] != login["device_key"] {
        // The data key's copy is wrapped with the old device token.
        let copy = api.repos.data_dir().join(account::KEY_CACHE_NAME);
        #[allow(clippy::disallowed_methods)] // on a blocking thread
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(copy)).await;
        account::forget_data_keys_except(&account::account_id_for(&now));
        if owns_presence() {
            crate::panel_rest::presence::stop();
            if let Some(api) = api.handle() {
                tokio::spawn(async move { crate::panel_rest::presence::start(&api).await });
            }
        }
        // The tests start this themselves: it calls the site after the call has answered.
        let quiet = std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() && std::env::var_os("DUCKY_TESTS_ACCOUNT_SETTLE").is_none();
        if let Some(api) = api.handle().filter(|_| !quiet) {
            settle_later(api);
        }
        if new_device_key(&before, &login) {
            caps_gate().signed_in();
            if let Some(api) = api.handle() {
                send_tool_list(api);
            }
        }
    }
    if was != now {
        // The launcher first: the windows open the new account's Browser pages on the next line.
        tell_launcher(&account::account_id_for(&now));
        // The old account's sites must not reach the new account's pages.
        super::browser_sites::account_changed(api.handle());
        crate::plugins::account_changed(&was, &now);
        // Chats are the signed-in account's: every window drops the old account's at once.
        let (chats, folders) = account_rows::owned_ids(store, account::account_id_for(&was)).await.unwrap_or_default();
        api.publish(vec![json!({"type": "duckyos_account_changed", "account": now}), removed(&chats, &folders)]);
    }
    Ok(())
}

/// Whose Browser pages the launcher shows: each account's website logins are in a folder of
/// their own. From here, never from a page: a plugin there could name another account.
fn tell_launcher(id: &str) {
    crate::launcher_event("account", json!({"id": id}));
}

/// How long a data key the site did not give waits for the next try (`FETCH_RETRY_S`).
const KEY_RETRY: Duration = Duration::from_secs(60);

/// `data_crypto._fetch_adk` and `_write_cache`: the account's data key from the site,
/// kept for the run and, on a paired PC, on disk wrapped for this OS user and the
/// login's device token.
async fn fetch_data_key(api: &Api, who: &account::Account) -> Result<(), String> {
    let call = Collect { plugin: "uefn-ducky", event: "account-data-key", unavailable_code: "adk_unavailable", error_code: "adk_error", allow_anonymous: false, timeout: Duration::from_secs(10), retries: 0 };
    let answer = collect(api, call, &json!({})).await.map_err(|refused| refused.message)?;
    let said = |name: &str| answer.get(name).unwrap_or(&Value::Null);
    let key = BASE64.decode(text(said("key"))).ok().filter(|key| key.len() == 32 && int(said("version")) == 1).ok_or("unexpected account data key")?;
    let store = api.repos.store().await.map_err(failed)?;
    // Signed out or switched while the site answered: this key is nobody's here now.
    if account::current(store).await.map_err(failed)? != *who {
        return Err("the login changed".into());
    }
    let key: [u8; 32] = key.try_into().map_err(|_| "unexpected account data key")?;
    account::remember_data_key(&who.id, key);
    if who.device_token.is_empty() {
        return Ok(()); // a session-only login: memory only
    }
    let token = [b"device:", who.device_token.as_bytes()].concat();
    let (copy, id) = (api.repos.data_dir().join(account::KEY_CACHE_NAME), who.id.clone());
    let kept = tokio::task::spawn_blocking(move || {
        let wrapped = seal::protect(&key, Some(&token))?;
        sealed_file::write_whole(&copy, dumps(&json!({"account": id, "wrapped": BASE64.encode(wrapped)})).as_bytes())
    });
    kept.await.map_err(|stopped| stopped.to_string())?.map_err(failed)
}

/// A sign-in, or a new device key for this PC: the account's site has no tool list from it.
fn new_device_key(before: &Value, login: &Value) -> bool {
    truthy(&login["device_key"]) && before["device_key"] != login["device_key"]
}

static CAPS_GATE: Mutex<crate::mcp::catalog::CapsGate> = Mutex::new(crate::mcp::catalog::CapsGate::new());

/// When the site last got this PC's tool list.
fn caps_gate() -> std::sync::MutexGuard<'static, crate::mcp::catalog::CapsGate> {
    CAPS_GATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A send runs now; another change during it is sent by the same task after.
static CAPS_BUSY: AtomicBool = AtomicBool::new(false);
static CAPS_AGAIN: AtomicBool = AtomicBool::new(false);

/// `publish_agent_catalog`: this PC's tool list to the account's site, whose per-tool
/// switches for agents are made from it. After a sign-in and when the plugin host's
/// plugins change; only while signed in, only a changed list, a minute apart at most
/// ([`crate::mcp::catalog::CapsGate`]). Off the caller, and a site that is away changes
/// nothing here. Isolated tests opt in with `DUCKY_TESTS_ACCOUNT_SETTLE`: it calls the site.
pub fn send_tool_list(api: Arc<Api>) {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() && std::env::var_os("DUCKY_TESTS_ACCOUNT_SETTLE").is_none() {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    CAPS_AGAIN.store(true, SeqCst);
    if CAPS_BUSY.swap(true, SeqCst) {
        return;
    }
    runtime.spawn(async move {
        loop {
            while CAPS_AGAIN.swap(false, SeqCst) {
                send_tool_list_now(&api).await;
            }
            CAPS_BUSY.store(false, SeqCst);
            // A change that came between the last pass and the flag going down.
            if !CAPS_AGAIN.load(SeqCst) || CAPS_BUSY.swap(true, SeqCst) {
                return;
            }
        }
    });
}

async fn send_tool_list_now(api: &Arc<Api>) {
    use crate::mcp::catalog::CapsSend;
    loop {
        let Ok(login) = stored(api).await else { return };
        let signed_in = truthy(&login["device_key"]);
        if !signed_in {
            return;
        }
        let caps = local_tool_list(api).await;
        let decision = caps_gate().decide(signed_in, &caps, Instant::now());
        let print = match decision {
            CapsSend::Skip => return,
            CapsSend::After(wait) => {
                tokio::time::sleep(wait).await;
                continue; // the list, and who is signed in, may differ by then
            }
            CapsSend::Now(print) => print,
        };
        let call = Collect { plugin: "uefn-ducky", event: "agent-caps-catalog", unavailable_code: "auth_unavailable", error_code: "agent_caps_failed", allow_anonymous: false, timeout: Duration::from_secs(20), retries: 0 };
        let sent = collect(api, call, &json!({"catalog": caps, "appVersion": super::site::app_version()})).await;
        caps_gate().tried(print, sent.is_ok(), Instant::now());
        return;
    }
}

/// `build_caps_catalog` over what this process already has: the app's own tools, and the
/// plugin host's only while it runs (a host is never started for this). Nested MCP servers
/// are left out: listing them calls each one, and Epic's UEFN server can be one of them.
async fn local_tool_list(api: &Arc<Api>) -> Value {
    let mut tools = crate::tools::offered();
    let listed = crate::api::plugin_store::list_uefn_plugins(Arc::clone(api), Fields::new()).await.ok();
    let mut desktop = crate::port_mcp::Desktop { installed: listed.and_then(|v| v["plugins"].as_array().cloned()).unwrap_or_default(), ..Default::default() };
    if let Some(pool) = crate::plugins::pool().filter(|_| crate::plugins::host_running()) {
        let contrib = crate::plugins::panel_methods::contributions().await;
        desktop.ready = contrib["ok"] == true;
        desktop.agent_tools = contrib["agent_tools"].as_object().cloned().unwrap_or_default();
        for row in pool.list_tools().await {
            if let (Some(pid), Some(name)) = (row["plugin"].as_str().filter(|p| !p.is_empty()), row["name"].as_str()) {
                desktop.registered.entry(pid.to_string()).or_default().insert(name.to_string());
            }
            tools.push(row);
        }
    }
    let installed = desktop.tool_group_rows();
    let mut groups = desktop.agent_tool_rows(&api.repos.data_dir().join("uefn_plugins"));
    groups.extend(installed.iter().cloned());
    crate::mcp::catalog::caps_catalog(&crate::mcp::catalog::caps_full(&tools, groups), &installed)
}

/// One sealing pass for the account signed in now (`account_rows.seal_pending`).
async fn seal_now(api: &Api) -> crate::store::Result<()> {
    let repos = &api.repos;
    let pass = seal_pending::Pass {
        store: repos.store().await?,
        chats: repos.chats().await?,
        settings: repos.settings().await?,
        root: repos.data_dir(),
        batch: 40,
        pause: Duration::from_millis(50),
        settle_s: seal_pending::SETTLE_S,
    };
    pass.run().await.map(drop)
}

/// `data_crypto.prefetch`: after a sign-in, a sign-out or a switch, off the call's own
/// path: the new account's data key is fetched, then what the account still has in
/// plaintext here is sealed and chat attachments are arranged for it (the other
/// accounts' sealed). A key the site did not give is asked for again every minute
/// while that account stays signed in.
async fn settle(api: Arc<Api>) {
    let mut first = true;
    loop {
        let Ok(store) = api.repos.store().await else { return };
        let Ok(who) = account::current(store).await else { return };
        let have = account::entropy(store, api.repos.data_dir()).await.is_ok() || (who.id != account::LOCAL && fetch_data_key(&api, &who).await.is_ok());
        // Locked still seals the other accounts' attachments; the rest waits for the key.
        if have || first {
            let _ = seal_now(&api).await;
        }
        if have || who.id == account::LOCAL {
            return;
        }
        first = false;
        tokio::time::sleep(KEY_RETRY).await;
        // Someone else signed in meanwhile: that sign-in's own pass goes on.
        if account::current(store).await.ok().as_ref() != Some(&who) {
            return;
        }
    }
}

/// [`settle`] as its own task. Not `async`: a refused key signs this PC out, which
/// starts the next one from inside this one.
fn settle_later(api: Arc<Api>) {
    tokio::spawn(settle(api));
}

/// This backend runs the presence beat and reads the mailbox: the only backend since the
/// Python one went (nothing set `DUCKY_PRESENCE_OWNER`, so no PC showed online from
/// 1.2.534). Isolated tests opt in with `DUCKY_PRESENCE_OWNER=rust`: the beat calls the site.
fn owns_presence() -> bool {
    crate::owns_service("DUCKY_PRESENCE_OWNER")
}

/// The backend has started (Python: `appdata_maintenance` at boot): off the start-up
/// path, the signed-in account's data key is fetched if it is not here and one sealing
/// pass runs, and presence starts when signed in ([`owns_presence`]). Parity tests ask
/// for the pass with `DUCKY_TESTS_SEAL_AT_START`: it seals rows a test laid out meanwhile.
pub fn settle_at_start(api: Arc<Api>) {
    {
        let api = Arc::clone(&api);
        tokio::spawn(async move {
            let Ok(store) = api.repos.store().await else { return };
            // Not `repos.who()`: that one fails while the account's data key isn't here yet.
            if let Ok(who) = account::current(store).await {
                tell_launcher(&who.id);
            }
            super::browser_sites::tell_launcher(&api).await;
        });
    }
    if owns_presence() {
        let api = Arc::clone(&api);
        tokio::spawn(async move { crate::panel_rest::presence::start(&api).await });
    }
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() && std::env::var_os("DUCKY_TESTS_SEAL_AT_START").is_none() {
        return;
    }
    {
        // A turn the closed app left mid-way shows as interrupted, its finished calls kept.
        let api = Arc::clone(&api);
        tokio::spawn(async move {
            let since = crate::store::now() - 14.0 * 86_400.0;
            if let (Ok(chats), Ok(who)) = (api.repos.chats().await, api.repos.who().await) {
                let running = |id: &str| crate::agent::turn::state::RUNS.is_running(id);
                let _ = crate::panel_chats::saves::heal_at_boot(chats, &who, since, &running).await;
            }
        });
    }
    settle_later(api);
}

/// `_unpair_this_pc`: this PC's device key goes, a website session stays.
pub(super) async fn unpair(api: &Api) -> Result<(), String> {
    let mut login = stored(api).await?;
    if let Some(fields) = login.as_object_mut() {
        fields.shift_remove("device_key");
        fields.shift_remove("device_key_id");
        fields.shift_remove("device_key_error");
    }
    save_login(api, login).await
}

/// `_clear_expired_auth`: a dead website session and no device key is signed out.
pub(super) async fn sign_out(api: &Api) -> Result<(), String> {
    save_login(api, json!({})).await
}

/// `get_status`: what the windows may know of the login, never its secrets.
async fn status(api: &Api, login: &Value) -> Result<Value, String> {
    let base = match truthy(&login["base_url"]) {
        true => pystr(&login["base_url"]),
        false => resolve_base_url(api).await.map_err(|refused| refused.message)?,
    };
    let device = truthy(&login["device_key"]);
    let logged_in = device || truthy(&login["session_value"]);
    let said = |name: &str| if logged_in { text(&login[name]) } else { String::new() };
    // ponytail: a list saved as anything but a list reads as none (Python lists a string's letters).
    let list = |name: &str| if logged_in && login[name].is_array() { login[name].clone() } else { json!([]) };
    // The code of a sign-in that waits for the person to approve it in their browser.
    let user_code = login::pending_code();
    Ok(json!({
        "logged_in": logged_in,
        "needs_code": false,
        "browser_pending": !user_code.is_empty(),
        "user_code": user_code,
        "base_url": base,
        "default_base_url": DEFAULT_BASE_URL,
        "email": said("email"),
        "display_name": said("display_name"),
        "user_id": said("user_id"),
        "account": account::key_of(login),
        "roles": list("roles"),
        "permissions": list("permissions"),
        "device_key_active": device,
        "device_key_error": said("device_key_error"),
        "auth_mode": "browser",
        "agent_denied": list("agent_denied"),
        "agent_settings": if logged_in && login["agent_settings"].is_object() { login["agent_settings"].clone() } else { json!({}) },
    }))
}

/// `_request` as the website session: one call with its cookies, and its CSRF token
/// when `csrf`.
/// ponytail: cookies set on a redirect's way are not kept (Python's cookie jar keeps
/// them); the site's account pages answer without one.
async fn ask(login: &Value, method: Method, path: &str, csrf: bool, timeout: Duration) -> Result<Answer, Refused> {
    let url = Url::parse(&format!("{}{path}", text(&login["base_url"]).trim_end_matches('/'))).map_err(network)?;
    let mut headers = HeaderMap::new();
    let mut put = |name: &'static str, value: &str| HeaderValue::from_str(value).map(|value| drop(headers.insert(name, value))).map_err(network);
    put("accept", "application/json, text/html;q=0.9,*/*;q=0.8")?;
    put("user-agent", &USER_AGENT)?;
    let cookies = session_cookies(login);
    if !cookies.is_empty() {
        put("cookie", &cookies)?;
    }
    let token = text(&login["csrf_value"]);
    if csrf && !token.is_empty() {
        put("x-csrf-token", &token)?;
    }
    send(method, url, headers, None, timeout).await
}

/// `_parse_set_cookie`: name and value of each cookie an answer sets, a repeated name's
/// last value at its first place.
fn cookies_set(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut cookies: Vec<(String, String)> = Vec::new();
    let mut keep = |name: &str, value: &str, replace: bool| match cookies.iter_mut().find(|(kept, _)| kept == name) {
        Some(kept) if replace => kept.1 = value.to_string(),
        Some(_) => {}
        None => cookies.push((name.to_string(), value.to_string())),
    };
    for raw in headers.get_all("set-cookie") {
        let raw = String::from_utf8_lossy(raw.as_bytes());
        if let Some((name, value)) = raw.split(';').next().unwrap_or_default().trim().split_once('=') {
            keep(name.trim(), value.trim(), true);
        }
    }
    // The site also says the CSRF token in a header; a cookie of that name wins.
    if let Some(token) = headers.get("x-ducky-csrf-token").and_then(|value| value.to_str().ok()).filter(|token| !token.is_empty()) {
        keep("duckyos_csrf", token.trim(), false);
    }
    cookies
}

/// `_apply_session_cookies`: the session, CSRF and login challenge cookies an answer
/// set, kept under the names the site gave them (`duckyos_session`, `duckyos_session_<site>`).
fn apply_cookies(login: &mut Value, headers: &HeaderMap) {
    let cookies = cookies_set(headers);
    for (cookie, field) in [("duckyos_session", "session"), ("duckyos_csrf", "csrf"), ("duckyos_login_challenge", "challenge")] {
        let named = |name: &str| name.to_lowercase().strip_prefix(cookie).is_some_and(|rest| rest.is_empty() || rest.starts_with('_'));
        if let Some((name, value)) = cookies.iter().find(|(name, value)| named(name) && !value.is_empty()) {
            login[format!("{field}_name")] = json!(name);
            login[format!("{field}_value")] = json!(value);
        }
    }
}

/// `str(a or b or "")`.
fn first(values: &[&Value]) -> String {
    values.iter().find(|value| truthy(value)).map(|value| pystr(value)).unwrap_or_default()
}

fn strings(list: &[Value]) -> Value {
    list.iter().map(pystr).collect::<Vec<_>>().into()
}

/// `fetch_me` then `fetch_permissions`: who the website session is, and what they may do.
async fn identity(login: &mut Value) -> Result<(), Refused> {
    let wait = Duration::from_secs(20);
    let answer = ask(login, Method::GET, "/api/v1/auth/me", false, wait).await?;
    apply_cookies(login, &answer.headers);
    if answer.status == 401 {
        return Err(Refused::new("Session expired — log in again", "session_expired"));
    }
    let Some(me) = answer.parsed.filter(|_| answer.status == 200) else {
        return Err(Refused::new(format!("Could not load account (HTTP {})", answer.status), "me_failed"));
    };
    let of = |name: &str| me.get(name).unwrap_or(&Value::Null);
    login["email"] = first(&[of("email"), &login["email"]]).into();
    login["user_id"] = first(&[of("userId"), of("user_id")]).into();
    login["display_name"] = first(&[of("displayName"), of("display_name")]).into();
    if let Value::Array(roles) = of("roles") {
        login["roles"] = strings(roles);
    }
    let answer = ask(login, Method::GET, "/api/v1/acl/self", false, wait).await?;
    apply_cookies(login, &answer.headers);
    if let Some(Value::Array(permissions)) = answer.parsed.filter(|_| answer.status == 200).as_ref().and_then(|body| body.get("permissions")) {
        login["permissions"] = strings(permissions);
    }
    Ok(())
}

/// Who is signed in (`refresh_status`). A website session is asked who it is, so a role
/// granted since sign-in shows; a PC with only its device key answers from the login row.
pub async fn duckyos_get_status(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let login = stored(&api).await?;
    // The same key twice: plugins that keep per-account answers ask again.
    let key = account::key_of(&login);
    crate::plugins::account_changed(&key, &key);
    if !truthy(&login["session_value"]) {
        return status(&api, &login).await;
    }
    let mut fresh = login.clone();
    let refused = match identity(&mut fresh).await {
        Ok(()) => {
            save_login(&api, fresh).await?;
            return status(&api, &stored(&api).await?).await;
        }
        Err(refused) => refused,
    };
    if refused.code != "session_expired" {
        let mut status = status(&api, &login).await?;
        status["error"] = refused.message.into();
        return Ok(status);
    }
    // The session is dead: what pairs this PC stays, and who it was for the sign-in page.
    let mut kept = Map::new();
    for name in ["base_url", "email", "device_key", "device_key_id"].into_iter().filter(|name| truthy(&login[*name])) {
        kept.insert(name.to_string(), login[name].clone());
    }
    save_login(&api, kept.into()).await?;
    let mut status = status(&api, &stored(&api).await?).await?;
    if status["logged_in"] == false {
        status["session_expired"] = true.into();
        status["error"] = refused.message.into();
    }
    Ok(status)
}

/// `str(value or "").strip()`.
fn stripped(value: &Value) -> String {
    text(value).trim().to_string()
}

fn pcs_call<'a>(event: &'a str, error_code: &'a str) -> Collect<'a> {
    Collect { plugin: "uefn-ducky", event, unavailable_code: "rpc_unavailable", error_code, allow_anonymous: false, timeout: Duration::from_secs(20), retries: 0 }
}

/// The PCs linked to this account (`list_account_pcs`).
/// ponytail: a `last_seen` that is no number reads as 0 (Python refuses the whole list).
pub async fn duckyos_list_pcs(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let mine = stripped(&stored(&api).await?["device_key_id"]);
    let answer = match collect(&api, pcs_call("desktop-devices", "devices_failed"), &json!({})).await {
        Ok(answer) => answer,
        Err(refused) => return Ok(json!({"ok": false, "error": refused.message, "code": refused.code, "devices": []})),
    };
    let rows = answer.get("devices").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let pc = |row: &Value| {
        let key_id = first(&[&row["keyId"], &row["key_id"]]).trim().to_string();
        let name = if truthy(&row["name"]) { pystr(&row["name"]) } else { "UEFN Ducky".to_string() };
        json!({"keyId": key_id, "name": name, "live": truthy(&row["live"]), "last_seen": int(&row["last_seen"]), "mine": !mine.is_empty() && key_id == mine})
    };
    let devices: Vec<Value> = rows.iter().filter(|row| row.is_object()).map(pc).collect();
    Ok(json!({"ok": true, "devices": devices}))
}

/// Drop one linked PC (`revoke_account_pc`); this PC's own key is forgotten here too.
pub async fn duckyos_revoke_pc(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let refused = |message: &str, code: &str| -> Result<Value, String> { Ok(json!({"ok": false, "error": message, "code": code, "logged_in": false})) };
    let key_id = stripped(args.get("key_id").unwrap_or(&Value::Null));
    if key_id.is_empty() {
        return refused("No PC selected", "no_key");
    }
    let login = stored(&api).await?;
    if truthy(&login["base_url"]) && truthy(&login["session_value"]) {
        // The website's own key list; the plugin's answer below is the one that counts.
        let _ = ask(&login, Method::DELETE, &format!("/api/v1/auth/api-keys/{key_id}"), true, Duration::from_secs(12)).await;
    }
    if let Err(no) = collect(&api, pcs_call("desktop-device-revoke", "revoke_failed"), &json!({"keyId": key_id})).await {
        return refused(&no.message, &no.code);
    }
    if key_id == stripped(&login["device_key_id"]) {
        unpair(&api).await?;
    }
    let mut answer = json!({"ok": true});
    if let (Some(answer), Value::Object(status)) = (answer.as_object_mut(), status(&api, &stored(&api).await?).await?) {
        answer.extend(status);
    }
    Ok(answer)
}

/// Hand `url` to the person's browser. Only a secure web address goes to the OS, and
/// nothing opens under the tests (they mark their environment).
/// ponytail: a browser that did not open is not reported, as Python's `webbrowser.open`
/// is not asked; the opener holds one blocking thread until it returns.
fn open_in_browser(url: String) {
    if !url.starts_with("https://") || std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() {
        return;
    }
    let (program, first): (&str, &[&str]) = if cfg!(windows) {
        ("rundll32", &["url.dll,FileProtocolHandler"])
    } else if cfg!(target_os = "macos") {
        ("open", &[])
    } else {
        ("xdg-open", &[])
    };
    // Not waited for: some openers return only when the browser closes.
    #[allow(clippy::disallowed_methods)] // on a blocking thread
    tokio::task::spawn_blocking(move || Command::new(program).args(first).arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status());
}

/// A page of the account's website in the person's browser (`open_site_path`).
pub async fn duckyos_open_site(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let path = text(args.get("path").unwrap_or(&Value::Null));
    let login = stored(&api).await?;
    let base = match truthy(&login["base_url"]) {
        true => pystr(&login["base_url"]),
        false => match resolve_base_url(&api).await {
            Ok(base) => base,
            Err(refused) => return Ok(json!({"ok": false, "error": refused.message, "code": refused.code})),
        },
    };
    let url = match site_page(&base, &path) {
        Ok(url) => url,
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    open_in_browser(url.clone());
    Ok(json!({"ok": true, "url": url}))
}

/// A page of the account's own site: `path` stays on `base`'s scheme and host. A path
/// like `//evil.example/x` or one with `\\` (browsers read it as `/`) would leave it.
fn site_page(base: &str, path: &str) -> Result<String, String> {
    let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    if path.starts_with("//") || path.contains('\\') {
        return Err(format!("Not a page of this site: {path:?}"));
    }
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let (site, page) = (Url::parse(base).map_err(|e| e.to_string())?, Url::parse(&url).map_err(|e| e.to_string())?);
    if (page.scheme(), page.host_str(), page.port()) != (site.scheme(), site.host_str(), site.port()) || !page.username().is_empty() {
        return Err(format!("Not a page of this site: {path:?}"));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_opened_site_page_never_leaves_the_site() {
        let base = "https://uefnducky.org";
        assert_eq!(site_page(base, "/account").unwrap(), "https://uefnducky.org/account");
        assert_eq!(site_page(base, "account").unwrap(), "https://uefnducky.org/account");
        assert_eq!(site_page("https://uefnducky.org/", "/@me").unwrap(), "https://uefnducky.org/@me");
        for bad in ["//evil.example/x", "/\\evil.example", "\\\\evil"] {
            assert!(site_page(base, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_launcher_hears_the_sites_beside_the_account() {
        // Each place that names the account to the launcher names its agent sites too.
        let source = include_str!("account.rs");
        let body = |name: &str| {
            let from = source.find(name).unwrap();
            &source[from..from + source[from..].find("\n}\n").unwrap()]
        };
        let change = body("pub(super) async fn save_login(");
        let (told, sites) = (change.find("tell_launcher(&account::account_id_for(&now))").unwrap(), change.find("browser_sites::account_changed(api.handle())").unwrap());
        assert!(told < sites, "the account first, then its sites");
        assert!(body("pub fn settle_at_start(").contains("browser_sites::tell_launcher(&api).await"));
    }

    #[test]
    fn a_sign_in_or_a_new_device_key_sends_the_tool_list() {
        assert!(new_device_key(&json!({}), &json!({"device_key": "dky_v1_a"})));
        assert!(new_device_key(&json!({"device_key": "dky_v1_a"}), &json!({"device_key": "dky_v1_b"})));
        // The same key saved again (a refreshed name, new roles) sends nothing.
        assert!(!new_device_key(&json!({"device_key": "dky_v1_a"}), &json!({"device_key": "dky_v1_a", "email": "e"})));
        // Signed out, or a website session alone: the site's switches are not this PC's.
        assert!(!new_device_key(&json!({"device_key": "dky_v1_a"}), &json!({})));
        assert!(!new_device_key(&json!({}), &json!({"session_value": "s"})));
    }

    #[test]
    fn the_installed_backend_runs_the_presence_beat() {
        // No launcher sets DUCKY_PRESENCE_OWNER: an install must still show this PC online.
        assert!(std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() || owns_presence());
    }

    #[test]
    fn an_answers_cookies_land_in_the_login() {
        let mut headers = HeaderMap::new();
        for cookie in ["DuckyOS_Session_site = one ; Path=/; HttpOnly", "other=x", "duckyos_session_site=ignored-other-name", "duckyos_csrf_site=", "no-equals", "DuckyOS_Session_site=two"] {
            headers.append("set-cookie", HeaderValue::from_static(cookie));
        }
        headers.insert("x-ducky-csrf-token", HeaderValue::from_static(" from-header "));
        let mut login = json!({"csrf_value": "old"});
        apply_cookies(&mut login, &headers);
        // A name's last value counts, at its first place; an empty cookie is no cookie.
        assert_eq!((login["session_name"].as_str(), login["session_value"].as_str()), (Some("DuckyOS_Session_site"), Some("two")));
        assert_eq!((login["csrf_name"].as_str(), login["csrf_value"].as_str()), (Some("duckyos_csrf"), Some("from-header")));
        assert!(login.get("challenge_name").is_none());
        // Names that only start alike are not the site's.
        let mut login = json!({});
        let mut headers = HeaderMap::new();
        headers.append("set-cookie", HeaderValue::from_static("duckyos_sessionx=1; duckyos_session=inside"));
        headers.append("set-cookie", HeaderValue::from_static("duckyos_login_challenge=c"));
        apply_cookies(&mut login, &headers);
        assert_eq!(login, json!({"challenge_name": "duckyos_login_challenge", "challenge_value": "c"}));
    }
}
