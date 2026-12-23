//! UEFN Ducky to UEFN Ducky (`frontend/ducky_link.py`, the `ducky_link_*` methods of
//! `panel_api_store.py` and `panel_remote.py`): one signed-in UEFN Ducky asks another of
//! the same account to run an allowlisted panel call, through that Ducky's site mailbox.
//!
//! - Sealed end to end with a key only the two PCs have: ECDH between their PC keys
//!   ([`remote_trust`]), each approved in the other's window. The site hands out the
//!   account data key (ADK), so the ADK seals only the pairing messages ([`PAIRING`]),
//!   which the pairing code checked on both screens protects.
//! - Every message is bound to its request (account, both Duckies, method, id and
//!   direction), so the site can't swap, redirect or replay one.
//!
//! ponytail: the ADK is the one this run holds or its disk cache
//! (`store::account::entropy`); Python also fetches it from the server once a minute.
//! ponytail: an asked call runs through the method table built again here
//! ([`crate::api::methods`]); an `Api::run(name, args)` would share the window's table.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use hkdf::Hkdf;
use serde_json::{json, Map, Value};
use sha2::Sha256;

use crate::api::site::{collect, Collect};
use crate::api::{Api, Method, Reach};
use crate::panel_rest::{mailbox, remote_trust};
use crate::store::pyjson::{pystr, truthy};
use crate::store::{account, Store};

type Fields = Map<String, Value>;

/// ADK-sealed: pairing messages only.
pub const MAGIC: &[u8] = b"UDL1";
/// Sealed with the two PCs' ECDH key.
pub const MAGIC_PC: &[u8] = b"UDL2";
const INFO: &[u8] = b"uefn-ducky/ducky-link/v1";
const INFO_PC: &[u8] = b"uefn-ducky/ducky-link/v2";
pub const PAIRING: [&str; 2] = ["pair_request", "pair_status"];
/// The site takes at most this much sealed text per request or answer.
pub const SEALED_MAX: usize = 48_000;
pub const NOT_ANSWERING: &str = "That UEFN Ducky isn't answering. Open it, signed in, with Remote access on.";
const NOT_HERE: &str = "That UEFN Ducky can't do that yet.";

/// What one UEFN Ducky may ask another (`duckyos_account.RPC_ALLOWLIST`).
pub const RPC_ALLOWLIST: [&str; 25] = [
    "list_folders",
    "list_conversations",
    "list_all_conversations",
    "load_messages",
    "create_conversation",
    "rename_conversation",
    "move_conversation",
    "delete_conversation",
    "send_message",
    "cancel_agent",
    "group_create",
    "group_add_member",
    "group_set_leader",
    "group_invite",
    "group_members",
    "list_changesets",
    "get_changeset",
    "rtc_connect",
    "rtc_report",
    "pair_request",
    "pair_status",
    "ducky_sync_duckies",
    "ducky_sync_chats",
    "ducky_sync_rows",
    "uefn_ci_check",
];

/// Every panel method, for the calls another UEFN Ducky asks of this one.
static PANEL: LazyLock<HashMap<&'static str, Method>> = LazyLock::new(crate::api::methods);

/// `str(value or "")`.
fn text(value: &Value) -> String {
    if truthy(value) {
        pystr(value)
    } else {
        String::new()
    }
}

fn refuse(error: &str) -> Value {
    json!({"ok": false, "error": error})
}

fn plain_id(id: &str, most: usize, extra: &[u8]) -> bool {
    (1..=most).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

/// A UEFN Ducky's key id: `[A-Za-z0-9_-]{1,64}`.
pub fn key_id_ok(id: &str) -> bool {
    plain_id(id, 64, b"_-")
}

fn derive(ikm: &[u8], info: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(None, ikm).expand(info, &mut out).expect("32 bytes is a valid HKDF length");
    out
}

pub fn aad(parts: [&str; 6]) -> Vec<u8> {
    parts.join("|").into_bytes()
}

fn cipher(adk: &[u8], link: Option<&[u8; 32]>) -> (&'static [u8], Aes256Gcm) {
    let (magic, key) = match link {
        Some(key) => (MAGIC_PC, *key),
        None => (MAGIC, derive(adk, INFO)),
    };
    (magic, Aes256Gcm::new_from_slice(&key).expect("a 32-byte key"))
}

/// `{"sealed": base64(MAGIC + nonce + AES-256-GCM(zlib(json)))}`; `link` = a
/// [`link_key`] (`UDL2`), else the ADK (`UDL1`, pairing only).
pub fn seal(obj: &Value, adk: &[u8], link: Option<&[u8; 32]>, aad: &[u8]) -> Value {
    let (magic, aes) = cipher(adk, link);
    let mut zipped = ZlibEncoder::new(Vec::new(), Compression::new(6));
    let _ = zipped.write_all(obj.to_string().as_bytes());
    let plain = zipped.finish().unwrap_or_default();
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let boxed = aes.encrypt(&nonce, Payload { msg: &plain, aad }).unwrap_or_default();
    json!({"sealed": B64.encode([magic, nonce.as_slice(), &boxed].concat())})
}

/// The object inside [`seal`]'s envelope. An ADK envelope where a PC key is expected is
/// refused too: no downgrade.
pub fn open_sealed(env: &Value, adk: &[u8], link: Option<&[u8; 32]>, aad: &[u8]) -> Result<Value, String> {
    let (magic, aes) = cipher(adk, link);
    let not_sealed = || "not a sealed message".to_string();
    let boxed = B64.decode(text(env.get("sealed").unwrap_or(&Value::Null))).map_err(|_| not_sealed())?;
    if boxed.len() < magic.len() + 12 + 16 || !boxed.starts_with(magic) {
        return Err(not_sealed());
    }
    let (nonce, body) = boxed[magic.len()..].split_at(12);
    let plain = aes
        .decrypt(Nonce::from_slice(nonce), Payload { msg: body, aad })
        .map_err(|_| "This message wasn't sealed for this request by your account.".to_string())?;
    let mut json_text = String::new();
    ZlibDecoder::new(plain.as_slice()).read_to_string(&mut json_text).map_err(|e| e.to_string())?;
    serde_json::from_str(&json_text).map_err(|e| e.to_string())
}

/// The AES key this PC and that PC both derive; the site can't (no private key).
pub async fn link_key(store: &Store, peer_pub: &str) -> Result<[u8; 32], String> {
    let mine = remote_trust::pc_key(store).await?;
    let theirs = remote_trust::load_pub(peer_pub)?;
    let shared = p256::ecdh::diffie_hellman(mine.to_nonzero_scalar(), theirs.as_affine());
    Ok(derive(shared.raw_secret_bytes(), INFO_PC))
}

/// Who asks: the account id, this Ducky's key id, the account data key.
pub struct Context {
    pub account: String,
    pub own: String,
    pub adk: Vec<u8>,
}

async fn store_of(api: &Api) -> Result<&Store, String> {
    api.repos.store().await.map_err(|_| "the store did not open".to_string())
}

pub async fn context(api: &Api) -> Result<Context, String> {
    let store = store_of(api).await?;
    let login = account::login(store).await.unwrap_or(Value::Null);
    let who = account::current(store).await.map_err(|e| e.0)?;
    let own = text(&login["device_key_id"]).trim().to_string();
    if who.id == account::LOCAL || own.is_empty() {
        return Err("Sign in to your Ducky account on this UEFN Ducky first.".into());
    }
    let waiting = || "Waiting for your account's key. Try again in a minute.".to_string();
    let (_, entropy) = account::entropy(store, api.repos.data_dir()).await.map_err(|_| waiting())?;
    let adk = entropy.strip_prefix(b"adk:".as_slice()).ok_or_else(waiting)?.to_vec();
    Ok(Context { account: who.id, own, adk })
}

fn request_id() -> String {
    let mut raw = [0u8; 16];
    OsRng.fill_bytes(&mut raw);
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

fn link_call(event: &str) -> Collect<'_> {
    Collect { plugin: "uefn-ducky", event, unavailable_code: "link_unavailable", error_code: "link_failed", allow_anonymous: false, timeout: Duration::from_secs(15), retries: 0 }
}

/// Run `method` on the UEFN Ducky `to` (its key id): `{ok, result | error}`.
pub async fn call(api: &Api, to: &str, method: &str, args: &Value, timeout: f64) -> Value {
    let to = to.trim();
    if !key_id_ok(to) {
        return refuse("Pick one of your UEFN Duckies.");
    }
    if !RPC_ALLOWLIST.contains(&method) {
        return refuse("That call can't go to another UEFN Ducky.");
    }
    let cx = match context(api).await {
        Ok(cx) => cx,
        Err(error) => return refuse(&error),
    };
    if to == cx.own {
        return refuse("That's this UEFN Ducky.");
    }
    let store = match store_of(api).await {
        Ok(store) => store,
        Err(error) => return refuse(&error),
    };
    let mut link = None;
    if !PAIRING.contains(&method) {
        let peer = remote_trust::pinned_pc(store, to).await;
        if peer.is_empty() {
            return ask_to_pair(api, &cx, store, to).await;
        }
        link = match link_key(store, &peer).await {
            Ok(key) => Some(key),
            Err(error) => return refuse(&error),
        };
    }
    exchange(api, &cx, store, to, method, args, link, timeout).await
}

/// One sealed request through the site, and its opened answer.
#[allow(clippy::too_many_arguments)]
async fn exchange(api: &Api, cx: &Context, store: &Store, to: &str, method: &str, args: &Value, link: Option<[u8; 32]>, timeout: f64) -> Value {
    let rid = request_id();
    let mut sealed = seal(args, &cx.adk, link.as_ref(), &aad([&cx.account, &cx.own, to, method, &rid, "req"]));
    if link.is_some() {
        match remote_trust::pc_pub_b64(store).await {
            Ok(public) => sealed["pub"] = public.into(),
            Err(error) => return refuse(&error),
        }
    }
    if sealed["sealed"].as_str().map_or(0, str::len) > SEALED_MAX {
        return refuse("That request is too big to send.");
    }
    if let Err(refused) = collect(api, link_call("desktop-rpc"), &json!({"keyId": to, "id": rid, "method": method, "args": sealed})).await {
        return refuse(&refused.message);
    }
    let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(1.0));
    let mut pause = 0.3;
    let (row, status) = loop {
        let row = match collect(api, link_call("desktop-rpc-result"), &json!({"id": rid, "keyId": to})).await {
            Ok(row) => row,
            Err(refused) => return refuse(&refused.message),
        };
        let status = text(row.get("status").unwrap_or(&Value::Null));
        if !(status.is_empty() || status == "pending") {
            break (row, status);
        }
        if Instant::now() >= deadline {
            return refuse(NOT_ANSWERING);
        }
        tokio::time::sleep(Duration::from_secs_f64(pause)).await;
        pause = (pause * 1.5).min(1.0);
    };
    if status == "gone" {
        return refuse(NOT_ANSWERING);
    }
    if row.get("ok") == Some(&Value::Bool(false)) {
        let error = text(row.get("error").unwrap_or(&Value::Null));
        return refuse(if error.is_empty() { "That UEFN Ducky couldn't do it." } else { &error });
    }
    match row.get("result") {
        None | Some(Value::Null) => json!({"ok": true, "result": null}),
        Some(result) => match open_sealed(result, &cx.adk, link.as_ref(), &aad([&cx.account, &cx.own, to, method, &rid, "res"])) {
            Ok(opened) => json!({"ok": true, "result": opened}),
            Err(error) => refuse(&error),
        },
    }
}

/// First call to a PC: ask it to approve this one, pin its key, say what to do.
async fn ask_to_pair(api: &Api, cx: &Context, store: &Store, to: &str) -> Value {
    let public = match remote_trust::pc_pub_b64(store).await {
        Ok(public) => public,
        Err(error) => return refuse(&error),
    };
    let asked = exchange(api, cx, store, to, "pair_request", &json!({"pub": public, "label": "UEFN Ducky PC"}), None, 30.0).await;
    let got = if asked["result"].is_object() { asked["result"].clone() } else { json!({}) };
    if !(truthy(&asked["ok"]) && truthy(&got["pcPub"])) {
        let error = text(&asked["error"]);
        return refuse(if error.is_empty() { NOT_ANSWERING } else { &error });
    }
    if let Err(error) = remote_trust::pin_pc(store, to, &pystr(&got["pcPub"])).await {
        return refuse(&error);
    }
    let code = got.get("code").map(pystr).unwrap_or_default();
    json!({"ok": false, "pair": true, "error": format!("Approve this PC on the other UEFN Ducky (code {code}), then try again.")})
}

/// The mailbox's answer to another UEFN Ducky's sealed request: open it, run it like any
/// mailbox call, seal what goes back.
pub async fn answer(api: &Arc<Api>, rid: &str, sender: &str, method: &str, args: &Value) -> Value {
    let cx = match context(api).await {
        Ok(cx) => cx,
        Err(error) => return refuse(&error),
    };
    let store = match store_of(api).await {
        Ok(store) => store,
        Err(error) => return refuse(&error),
    };
    let mut link = None;
    if !PAIRING.contains(&method) {
        // Anything but pairing needs a PC approved in this window (the ADK is the site's too).
        let public = if args.is_object() { text(&args["pub"]) } else { String::new() };
        let approved = match remote_trust::pub_id(&public) {
            Ok(id) if !public.is_empty() => remote_trust::approved(store).await.contains_key(&id),
            _ => false,
        };
        if !approved {
            return refuse("Approve that PC in this UEFN Ducky's window first.");
        }
        link = match link_key(store, &public).await {
            Ok(key) => Some(key),
            Err(error) => return refuse(&error),
        };
    }
    let opened = match open_sealed(args, &cx.adk, link.as_ref(), &aad([&cx.account, sender, &cx.own, method, rid, "req"])) {
        Ok(opened) if opened.is_object() => opened,
        Ok(_) => json!({}),
        Err(error) => return refuse(&error),
    };
    let mut out = dispatch(api, method, &opened).await;
    if let Some(result) = out.get("result") {
        let sealed = seal(result, &cx.adk, link.as_ref(), &aad([&cx.account, sender, &cx.own, method, rid, "res"]));
        if sealed["sealed"].as_str().map_or(0, str::len) > SEALED_MAX {
            return refuse("The answer is too big to send back. Ask for less.");
        }
        out["result"] = sealed;
    }
    out
}

/// One allowlisted call (`dispatch_desktop_rpc`): the website's four as the mailbox runs
/// them, the rest through the panel's own methods.
async fn dispatch(api: &Arc<Api>, method: &str, args: &Value) -> Value {
    if !RPC_ALLOWLIST.contains(&method) {
        return refuse("method not allowed");
    }
    if mailbox::WEBSITE_RPC.contains(&method) {
        return mailbox::dispatch(api, method, args).await;
    }
    let answer = |out: Result<Value, String>| match out {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => refuse(&error),
    };
    if let Some(out) = crate::app_services::ducky_sync::answer(api, method, args).await {
        return answer(out);
    }
    // Not here yet: `uefn_ci_check` (a ping, a Verse build and a screenshot: Python's
    // `ci_probe.uefn_check`). Only the Mac test runner's `--remote-uefn-probe` asks it, through
    // this link, and no workflow runs that probe now; asked, this Ducky answers NOT_HERE.
    let Some(found) = PANEL.get(method) else { return refuse(NOT_HERE) };
    match (found.run)(Arc::clone(api), args.as_object().cloned().unwrap_or_default()).await {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => refuse(&error),
    }
}

// ------------------------------------------------------------------ panel methods

fn arg(args: &Fields, key: &str) -> String {
    text(args.get(key).unwrap_or(&Value::Null))
}

fn object(args: &Fields, key: &str) -> Value {
    args.get(key).filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}))
}

/// The account's UEFN Duckies (this one `mine`); `live` = reachable now.
pub async fn ducky_link_list(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let mut out = crate::api::account::duckyos_list_pcs(api, args).await?;
    if let Some(out) = out.as_object_mut() {
        out.remove("code");
    }
    Ok(out)
}

/// One allowlisted call on another of your UEFN Duckies.
pub async fn ducky_link_call(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(call(&api, &arg(&args, "to"), &arg(&args, "method"), &object(&args, "args"), 30.0).await)
}

/// A window showing another UEFN Ducky: the page's offer goes there signed and sealed,
/// its answer comes back checked against the PC key pinned for it.
pub async fn ducky_link_rtc_connect(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let raw = object(&args, "args");
    let to = text(&raw["to"]);
    let store = store_of(&api).await?;
    let picked: Fields = ["session", "offer", "ice", "protocol"].iter().map(|k| (k.to_string(), raw[*k].clone())).collect();
    let signed = Value::Object(remote_trust::sign_offer(store, &picked).await?);
    let out = call(&api, &to, "rtc_connect", &signed, 45.0).await;
    let result = if out["result"].is_object() { out["result"].clone() } else { json!({}) };
    if !truthy(&out["ok"]) {
        let error = text(&out["error"]);
        return Err(if error.is_empty() { "That UEFN Ducky didn't answer.".into() } else { error });
    }
    if !remote_trust::check_answer(&remote_trust::pinned_pc(store, &to).await, &signed, &result) {
        return Err("That UEFN Ducky's answer could not be verified. Pair it again.".into());
    }
    Ok(result)
}

/// `urllib.parse.quote(text, safe='')`, as `remote_ducky_window.remote_ducky_url` quotes.
fn quote(text: &str) -> String {
    let keep = |byte: u8| byte.is_ascii_alphanumeric() || b"_.-~".contains(&byte);
    text.bytes().map(|byte| if keep(byte) { (byte as char).to_string() } else { format!("%{byte:02X}") }).collect()
}

/// The window showing UEFN Ducky `key`: one per PC, so a second open brings the same one forward.
fn remote_wid(key: &str) -> String {
    format!("ducky-{key}")
}

/// That window's page: this build under `/remote-ducky/` (its Service Worker scope stays
/// there), told which Ducky to reach and, with `chat`, which of its chats to open.
fn remote_page(key: &str, name: &str, chat: &str) -> String {
    let mut page = format!("/remote-ducky/?direct=ducky&to={}&name={}", quote(key), quote(name));
    if !chat.is_empty() {
        page.push_str(&format!("&chat={}", quote(chat)));
    }
    page
}

/// What `ducky_link_open` asks: the Ducky's key, its name for the title (64 characters at
/// most) and the chat, or the refusal.
fn open_ask(args: &Fields) -> Result<(String, String, String), Value> {
    let key = arg(args, "key_id").trim().to_string();
    if !key_id_ok(&key) {
        return Err(refuse("Pick one of your UEFN Duckies."));
    }
    let chat = arg(args, "chat_id").trim().to_string();
    if !chat.is_empty() && !plain_id(&chat, 128, b"_.:-") {
        return Err(refuse("That isn't one of its chats."));
    }
    let name = arg(args, "name").trim().to_string();
    let label: String = (if name.is_empty() { "UEFN Ducky".to_string() } else { name }).chars().take(64).collect();
    Ok((key, label, chat))
}

/// The launcher events that open the window for `key`, or bring it forward when it is open.
/// With `chat` an open window is also sent there: the launcher only raises a window it has,
/// and the page reconnects on the new address. That address has no port: the window may be on
/// another one than `port` (`start::own_page` in the launcher).
fn open_events(port: u16, key: &str, name: &str, chat: &str) -> Vec<(&'static str, Value)> {
    let (wid, page) = (remote_wid(key), remote_page(key, name, chat));
    let url = format!("http://127.0.0.1:{port}{page}");
    let mut events = vec![
        ("window_open", json!({"wid": wid, "url": url, "title": format!("{name} · UEFN Ducky"), "w": 1280, "h": 820})),
        ("window_raise", json!({"wid": wid})),
    ];
    if !chat.is_empty() {
        let to = Value::String(page).to_string();
        events.push(("window_js", json!({"wid": wid, "js": format!("if(location.pathname+location.search!=={to})location.replace({to})")})));
    }
    events
}

/// Open another of your UEFN Duckies in its own window here (at `chat_id`).
pub async fn ducky_link_open(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (key, name, chat) = match open_ask(&args) {
        Ok(ask) => ask,
        Err(refused) => return Ok(refused),
    };
    let port = crate::api::project_files::panel_port(&crate::app_data_dir()) as u16;
    for (event, data) in open_events(port, &key, &name, &chat) {
        crate::launcher_event(event, data);
    }
    Ok(json!({"ok": true}))
}

/// This area's panel methods: this PC's windows only (`OFF_PC_DENY`).
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::ThisPc }),)*])
        };
    }
    table! {
        ducky_link_list,
        ducky_link_call,
        ducky_link_rtc_connect,
        ducky_link_open,
    }
}

fn key_arg(body: &Value, name: &str) -> Option<[u8; 32]> {
    B64.decode(text(&body[name])).ok().and_then(|raw| raw.try_into().ok())
}

/// Parity probe (`POST /__rs/ducky_link/{what}`).
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let adk = B64.decode(text(&body["adk"])).unwrap_or_default();
    let link = key_arg(body, "key");
    let aad = text(&body["aad"]).into_bytes();
    match what {
        "seal" => seal(&body["obj"], &adk, link.as_ref(), &aad),
        "open" => match open_sealed(&body["env"], &adk, link.as_ref(), &aad) {
            Ok(opened) => json!({"ok": true, "result": opened}),
            Err(error) => refuse(&error),
        },
        "link_key" => match store_of(api).await {
            Ok(store) => match link_key(store, &text(&body["peer"])).await {
                Ok(key) => json!({"ok": true, "result": B64.encode(key)}),
                Err(error) => refuse(&error),
            },
            Err(error) => refuse(&error),
        },
        "call" => call(api, &text(&body["to"]), &text(&body["method"]), &body["args"], body["timeout"].as_f64().unwrap_or(30.0)).await,
        "answer" => answer(api, &text(&body["rid"]), &text(&body["sender"]), &text(&body["method"]), &body["args"]).await,
        "rtc_connect" => match ducky_link_rtc_connect(Arc::clone(api), body.as_object().cloned().unwrap_or_default()).await {
            Ok(result) => json!({"ok": true, "result": result}),
            Err(error) => refuse(&error),
        },
        _ => refuse(&format!("unknown probe {what}")),
    }
}

/// `POST /__rs/ducky_link/{what}`.
pub fn routes(api: Arc<Api>) -> Router {
    let run = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&api, &what, &body).await) };
    Router::new().route("/__rs/ducky_link/{what}", post(run)).with_state(api)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_message_opens_only_for_its_request_and_key() {
        let adk = [7u8; 32];
        let ask = aad(["a_1", "me", "you", "pair_status", "r1", "req"]);
        let env = seal(&json!({"pub": "x", "n": [1, 2]}), &adk, None, &ask);
        assert_eq!(open_sealed(&env, &adk, None, &ask).unwrap(), json!({"pub": "x", "n": [1, 2]}));
        let other = aad(["a_1", "me", "you", "pair_status", "r1", "res"]);
        assert_eq!(open_sealed(&env, &adk, None, &other).unwrap_err(), "This message wasn't sealed for this request by your account.");
        // An ADK envelope where a PC key is expected: no downgrade.
        assert_eq!(open_sealed(&env, &adk, Some(&[1u8; 32]), &ask).unwrap_err(), "not a sealed message");
        let linked = seal(&json!(1), &[], Some(&[1u8; 32]), &ask);
        assert_eq!(open_sealed(&linked, &[], Some(&[1u8; 32]), &ask).unwrap(), json!(1));
        assert_eq!(open_sealed(&json!({"sealed": "%%"}), &adk, None, &ask).unwrap_err(), "not a sealed message");
        assert_eq!(open_sealed(&json!("x"), &adk, None, &ask).unwrap_err(), "not a sealed message");
    }

    #[test]
    fn the_window_address_quotes_names_with_spaces_and_accents() {
        let events = open_events(4199, "key-1", "Zoë's PC 2", "c:1");
        let (event, open) = &events[0];
        assert_eq!(*event, "window_open");
        assert_eq!(open["url"], "http://127.0.0.1:4199/remote-ducky/?direct=ducky&to=key-1&name=Zo%C3%AB%27s%20PC%202&chat=c%3A1");
        assert_eq!(open["title"], "Zoë's PC 2 · UEFN Ducky");
        assert_eq!((open["w"].as_i64(), open["h"].as_i64()), (Some(1280), Some(820)));
        assert_eq!(events[1], ("window_raise", json!({"wid": "ducky-key-1"})));
        // An open window is sent to that chat.
        let (event, js) = &events[2];
        assert_eq!(*event, "window_js");
        assert!(js["js"].as_str().is_some_and(|js| js.contains("location.replace(\"/remote-ducky/?direct=ducky&to=key-1&name=Zo%C3%AB%27s%20PC%202&chat=c%3A1\")")), "{js}");
        // Without a chat no chat in the address, and nothing sent to the page.
        let plain = open_events(4199, "key-1", "PC", "");
        assert_eq!(plain.len(), 2);
        assert_eq!(plain[0].1["url"], "http://127.0.0.1:4199/remote-ducky/?direct=ducky&to=key-1&name=PC");
    }

    #[test]
    fn the_same_pc_twice_is_one_window() {
        let wid = |key: &str| open_events(1, key, "PC", "")[0].1["wid"].clone();
        assert_eq!(wid("key-1"), "ducky-key-1");
        assert_eq!(wid("key-1"), open_events(1, "key-1", "Renamed", "c1")[0].1["wid"]);
        assert_ne!(wid("key-1"), wid("key-2"));
    }

    #[test]
    fn a_bad_key_or_chat_is_refused_and_opens_nothing() {
        let ask = |key: &str, chat: &str, name: &str| open_ask(&Fields::from_iter([("key_id".into(), json!(key)), ("chat_id".into(), json!(chat)), ("name".into(), json!(name))]));
        assert_eq!(ask("a b", "", "PC").unwrap_err()["error"], "Pick one of your UEFN Duckies.");
        assert_eq!(ask("", "", "PC").unwrap_err()["ok"], false);
        assert_eq!(ask("key-1", "c/1", "PC").unwrap_err()["error"], "That isn't one of its chats.");
        assert_eq!(ask("key-1", "", "").unwrap(), ("key-1".into(), "UEFN Ducky".into(), String::new()));
        assert_eq!(ask("key-1", "c:1", &"é".repeat(70)).unwrap().1.chars().count(), 64);
        // The method sends what it checked to the launcher, not a push nobody hears.
        let source = include_str!("mod.rs");
        let open = &source[source.find("pub async fn ducky_link_open").expect("the method")..];
        let open = &open[..open.find("\n}\n").expect("its end")];
        assert!(open.contains("open_ask(&args)") && open.contains("crate::launcher_event(event, data)") && !open.contains("publish"), "{open}");
    }

    #[test]
    fn ids_are_checked_as_python_checks_them() {
        assert!(key_id_ok("key-mine_1") && !key_id_ok("") && !key_id_ok("a b") && !key_id_ok(&"k".repeat(65)));
        assert!(plain_id("c:1.2-x_y", 128, b"_.:-") && !plain_id("c/1", 128, b"_.:-"));
        assert_eq!(request_id().len(), 32);
    }
}
