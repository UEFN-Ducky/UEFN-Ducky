//! The web tools (`backend/tools/core/web_lookup.py`, `web_http.py`, `web_video.py`,
//! `web_github.py`): `web_search`, `web_fetch`, `web_video` and `web_github`.
//!
//! Every one passes the same permission gate first: the `web_access` setting (off / ask /
//! on), then the chat's own answer (`web_access_allowed` / `web_access_denied`) or its
//! "Allow everything". With no answer yet the tool asks in the chat (the windows' question
//! broker), remembers "allow" or "deny", and runs once on "once".

pub mod browser;
pub mod github;
pub mod lookup;
pub mod media;
pub mod net;
pub mod pdf;
pub mod question;
pub mod reader;
pub mod seen;
pub mod text;
pub mod video;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method};
use crate::store::chat_messages::Save;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{arg_bool, arg_int, arg_str, text as tool_text, tool_json, REPOS};
use crate::tools::Run;

const ASK_HINT: &str = "Permission required before any web request. Call ducky_ask_user once with questions=[{id:'web_access', prompt:'Allow web search in this chat?', options:[{id:'once', label:'Allow once', description:'This search only. Ask again next time.'}, {id:'allow', label:'Allow web search in this chat', description:'Search and read public pages in this chat.'}, {id:'deny', label:\"Don't search\", description:'Continue without the web.'}]}]. If the user allows, call this tool again. Do not search until then.";
const QUESTION_ID: &str = "web_access";
const ASK_FAILED: &str = "Could not ask for web search permission.";
const NEEDS_PERMISSION: &str = "Web search needs permission in this chat.";
const OFF_HERE: &str = "Web search is off for this chat.";

/// The app this process serves: where a permission question is pushed to the windows.
static APP: OnceLock<Arc<Api>> = OnceLock::new();

/// The tools here, as `tools::table()` lists them.
pub fn table() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("web_search", (|args, who| Box::pin(call("web_search", args, who))) as Run),
        ("web_fetch", (|args, who| Box::pin(call("web_fetch", args, who))) as Run),
        ("web_video", (|args, who| Box::pin(call("web_video", args, who))) as Run),
        ("web_github", (|args, who| Box::pin(call("web_github", args, who))) as Run),
    ])
}

/// No panel calls of their own.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// Keeps the app for the permission questions.
pub fn keep_app(api: &Arc<Api>) {
    let _ = APP.set(Arc::clone(api));
}

/// The parity tests' `/__rs/web/{call,chat}`: it saves chats and runs any web tool for
/// whoever asks (`lib.rs` mounts it in their build only).
pub fn routes(api: Arc<Api>) -> Router {
    let probe = |State(_api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&what, body).await) };
    Router::new().route("/__rs/web/{what}", post(probe)).with_state(api)
}

/// `call` `{name, args, identity}` → the tool's answer; `chat` `{doc, project_id}` saves a
/// chat for the gate to read; `parse` `{kind, page}` → what a parser makes of a page.
async fn probe(what: &str, body: Value) -> Value {
    match what {
        "call" => call(&arg_str(&body, "name"), body["args"].clone(), body["identity"].clone()).await,
        "chat" => {
            let doc = body["doc"].as_object().cloned().unwrap_or_default();
            let saved = async {
                let who = REPOS.who().await?;
                let save = Save { project_id: arg_str(&body, "project_id"), doc, messages: body["messages"].as_array().cloned(), dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
                REPOS.chats().await?.conv_save(who, save).await
            };
            match saved.await {
                Ok(_) => json!({"ok": true}),
                Err(e) => json!({"ok": false, "error": e.0}),
            }
        }
        "read_chat" => match Ctx::load(&json!({"conv_id": arg_str(&body, "conv_id")})).await.conv {
            Some(doc) => json!({"ok": true, "doc": doc}),
            None => json!({"ok": false}),
        },
        "parse" => {
            let page = arg_str(&body, "page");
            match arg_str(&body, "kind").as_str() {
                "search" => json!({"ok": true, "rows": lookup::parse_search_results(&page).await}),
                "images" => json!({"ok": true, "rows": lookup::parse_image_results(&page).await}),
                "page" => json!({"ok": true, "page": lookup::extract_html_text(&page)}),
                // `page` is JSON: {query, pages}, {engine, status, page} or {html, base, find}.
                "merge" => {
                    let ask: Value = serde_json::from_str(&page).unwrap_or_default();
                    let query = arg_str(&ask, "query");
                    let mut lists = Vec::new();
                    for one in ask["pages"].as_array().into_iter().flatten() {
                        lists.push(lookup::parse_search_results(&pystr(one)).await);
                    }
                    let question = question::Question::read(&query);
                    let rows = lookup::merge_rows(&question, &query, &lists);
                    json!({"ok": true, "loose_note": lookup::loose_note(&query, &rows), "rows": rows, "note": lookup::nothing_note(&query, &["Bing"]), "words": question.words, "market": question::market(&query).1})
                }
                "refused" => {
                    let ask: Value = serde_json::from_str(&page).unwrap_or_default();
                    let engine = usize::from(arg_int(&ask, "engine").unwrap_or(0) == 1);
                    json!({"ok": true, "refused": lookup::engine_refused(engine, arg_int(&ask, "status").unwrap_or(200) as u16, &arg_str(&ask, "page"))})
                }
                "read" => {
                    let ask: Value = serde_json::from_str(&page).unwrap_or_default();
                    let read = reader::readable(&arg_str(&ask, "html"), &arg_str(&ask, "base"));
                    let (places, count, note) = reader::find_places(&read.lines, &arg_str(&ask, "find"));
                    json!({"ok": true, "title": read.title, "date": read.date, "text": reader::whole_text(&read.lines), "links": reader::links_text(&read.links, 30), "found": places, "count": count, "note": note})
                }
                "sanitize" => json!({"ok": true, "text": text::sanitize(&page)}),
                "video_id" => json!({"ok": true, "id": video::video_id(&page)}),
                "split_repo" => json!({"ok": true, "repo": github::split_repo(&page)}),
                _ => json!({"ok": false}),
            }
        }
        _ => json!({"ok": false, "error": format!("no probe {what}")}),
    }
}

/// One tool call: its arguments read as FastMCP would, the gate, then its JSON answer.
async fn call(name: &str, args: Value, identity: Value) -> Value {
    let request = match name {
        "web_search" => {
            let mut queries = vec![arg_str(&args, "query")];
            queries.extend(args["queries"].as_array().into_iter().flatten().map(pystr));
            Request::Search { queries, images: arg_bool(&args, "images") }
        }
        "web_fetch" => Request::Fetch { url: arg_str(&args, "url"), find: arg_str(&args, "find"), offset: arg_int(&args, "offset").unwrap_or(0).max(0) as usize },
        "web_video" => Request::Video(video::Ask {
            url: arg_str(&args, "url"),
            frames: args["frames"].as_array().cloned().unwrap_or_default(),
            overview: arg_int(&args, "overview").unwrap_or(0),
            lang: arg_str(&args, "lang"),
            transcribe: arg_bool(&args, "transcribe"),
        }),
        "web_github" => Request::Github(github::Ask {
            action: arg_str(&args, "action"),
            query: arg_str(&args, "query"),
            repo: arg_str(&args, "repo"),
            number: arg_int(&args, "number").unwrap_or(0),
            path: arg_str(&args, "path"),
            r#ref: arg_str(&args, "ref"),
            state: args.get("state").map_or_else(|| "all".to_string(), pystr),
        }),
        other => return crate::tools::core::error(other, "Unknown tool"),
    };
    let mut ctx = Ctx::load(&identity).await;
    let out = asking_first(&request, &mut ctx).await;
    tool_text(tool_json(&out, arg_bool(&args, "pretty")))
}

pub enum Request {
    Search { queries: Vec<String>, images: bool },
    Fetch { url: String, find: String, offset: usize },
    Video(video::Ask),
    Github(github::Ask),
}

async fn run(request: &Request, ctx: &mut Ctx, granted: bool) -> Value {
    match request {
        Request::Search { queries, images } => lookup::run_search(queries, *images, ctx, granted).await,
        Request::Fetch { url, find, offset } => lookup::run_fetch(url, find, *offset, ctx, granted).await,
        Request::Video(ask) => video::run_video(ask, ctx, granted).await,
        Request::Github(ask) => github::run_github(ask, ctx, granted).await,
    }
}

/// `_asking_first`: no web request until this chat allows it; ask, then run once.
async fn asking_first(request: &Request, ctx: &mut Ctx) -> Value {
    let out = run(request, ctx, false).await;
    if !truthy(&out["need_permission"]) {
        return out;
    }
    match ask_web_access(&ctx.conv_id).await.as_str() {
        "allow" | "once" => {
            // An "allow" was saved on the chat: read it again so the run sees it.
            *ctx = Ctx::load(&json!({"conv_id": ctx.conv_id})).await;
            let out = run(request, ctx, true).await;
            if truthy(&out["need_permission"]) {
                return json!({"ok": false, "error": NEEDS_PERMISSION});
            }
            out
        }
        "deny" => json!({"ok": false, "error": OFF_HERE}),
        other => json!({"ok": false, "error": other}),
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// The calling chat and the setting. Never its messages: this is held until the page is read, or
/// until the person answered, and a long chat's are 50 MB and more.
pub struct Ctx {
    pub conv_id: String,
    pub conv: Option<Map<String, Value>>,
    /// How many messages the person wrote: the turn [`Ctx::charge`] counts for.
    turn: usize,
    /// `web_access`: off, ask or on.
    pub mode: String,
}

impl Ctx {
    pub async fn load(identity: &Value) -> Ctx {
        let conv_id = arg_str(identity, "conv_id").trim().to_string();
        let mode = match REPOS.settings().await {
            Ok(settings) => settings.load_fields().await.ok().and_then(|f| f.get("web_access").map(pystr)).unwrap_or_default(),
            Err(_) => String::new(),
        };
        let mode = mode.trim().to_lowercase();
        let mode = if ["off", "ask", "on"].contains(&mode.as_str()) { mode } else { "ask".into() };
        let (conv, turn) = if conv_id.is_empty() {
            (None, 0)
        } else {
            let got = async {
                let (who, chats) = (REPOS.who().await?, REPOS.chats().await?);
                let doc = chats.conv_get(who.clone(), conv_id.clone(), None, false).await?;
                Ok::<_, crate::store::Error>((doc, chats.person_count(who, conv_id.clone()).await?))
            };
            let (doc, turn) = got.await.unwrap_or_default();
            (doc.and_then(|doc| doc.as_object().cloned()), turn)
        };
        Ctx { conv_id, conv, turn, mode }
    }

    pub fn field(&self, name: &str) -> Value {
        self.conv.as_ref().and_then(|c| c.get(name)).cloned().unwrap_or(Value::Null)
    }

    /// `_save_conv`: the chat document (not its transcript), stamped so a running turn's
    /// older copy keeps these fields.
    pub async fn save(&mut self) -> Result<(), String> {
        let Some(conv) = self.conv.as_mut() else { return Ok(()) };
        conv.insert("settings_edited".into(), json!(now()));
        let mut doc = conv.clone();
        doc.remove("messages");
        let id = self.conv_id.clone();
        let saved = async move {
            let who = REPOS.who().await?;
            let chats = REPOS.chats().await?;
            let project_id = chats.conv_project_id(who.id.clone(), id).await?.unwrap_or_default();
            chats.conv_save(who, Save { project_id, doc, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() }).await
        };
        saved.await.map(|_| ()).map_err(|e| e.0)
    }

    /// `_charge`: one more of `kind` this turn, or why not. A turn is the chat's newest
    /// message from the person; with no chat there is no count, as outside a Python turn.
    pub fn charge(&self, kind: &str, limit: u32) -> Option<String> {
        static SPENT: LazyLock<Mutex<HashMap<String, (usize, HashMap<String, u32>)>>> = LazyLock::new(Mutex::default);
        self.conv.as_ref()?;
        let turn = self.turn;
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        let entry = spent.entry(self.conv_id.clone()).or_default();
        if entry.0 != turn {
            *entry = (turn, HashMap::new());
        }
        let used = entry.1.entry(kind.to_string()).or_default();
        if *used >= limit {
            return Some("web lookup limit for this turn".into());
        }
        *used += 1;
        None
    }
}

async fn allows_everything(conv_id: &str) -> bool {
    use crate::tools::panel::permission::{allows_everything, Kv};
    let kv = Kv::open().await;
    let conv = conv_id.to_string();
    tokio::task::spawn_blocking(move || allows_everything(&kv, &conv)).await.unwrap_or(false)
}

/// `permission_block`: why this call may not reach the web, or None.
pub async fn permission_block(ctx: &Ctx, granted: bool) -> Option<Value> {
    match ctx.mode.as_str() {
        "off" => return Some(json!({"ok": false, "error": "Web search is turned off."})),
        "on" => return None,
        _ => {}
    }
    if granted && ctx.conv.is_some() {
        return None;
    }
    if ctx.conv.is_none() {
        return Some(json!({"ok": false, "error": "No chat is open for web search."}));
    }
    if truthy(&ctx.field("web_access_denied")) {
        return Some(json!({"ok": false, "error": OFF_HERE}));
    }
    if !truthy(&ctx.field("web_access_allowed")) && !allows_everything(&ctx.conv_id).await {
        return Some(json!({"ok": false, "need_permission": true, "error": NEEDS_PERMISSION, "hint": ASK_HINT}));
    }
    None
}

fn question() -> Value {
    json!({
        "id": QUESTION_ID,
        "prompt": "Allow web search in this chat?",
        "options": [
            {"id": "once", "label": "Allow once", "description": "This search only. Ask again next time."},
            {"id": "allow", "label": "Allow web search in this chat", "description": "Search and read public pages in this chat."},
            {"id": "deny", "label": "Don't search", "description": "Continue without the web."},
        ],
    })
}

fn selected(out: &Value) -> Vec<String> {
    out["answers"][QUESTION_ID]["selected"].as_array().into_iter().flatten().map(pystr).collect()
}

/// `_ask_web_access`: allow, once, deny, or a short error. Asked through `ducky_ask_user`'s
/// own path ([`crate::tools::panel::ask::ask`]): a team member's card also shows in its
/// lead's chat with the member's name, since a card in a member chat nobody has open stops
/// the team. That path waits for the real answer and keeps an allow or deny on the chat.
async fn ask_web_access(conv_id: &str) -> String {
    let Some(api) = APP.get().or_else(crate::bridge::island_host::app) else { return ASK_FAILED.into() };
    let out = crate::tools::panel::ask::ask(api, vec![question()], "", conv_id).await;
    web_answer(&out)
}

/// The web card's answer as allow, once, deny, or a short error.
fn web_answer(out: &Value) -> String {
    if !out.is_object() {
        return ASK_FAILED.into();
    }
    if truthy(&out["error"]) {
        return pystr(&out["error"]);
    }
    let picked = selected(out);
    for choice in ["allow", "once", "deny"] {
        if picked.iter().any(|s| s == choice) {
            return choice.into();
        }
    }
    NEEDS_PERMISSION.into()
}

/// `allow_web_for`: a workflow's Agent step with Allow web search never stops to ask.
pub async fn allow_web_for(conv_id: &str) {
    let mut ctx = Ctx::load(&json!({"conv_id": conv_id})).await;
    let Some(conv) = ctx.conv.as_mut() else { return };
    if conv.get("web_access_allowed").is_some_and(truthy) {
        return;
    }
    conv.insert("web_access_allowed".into(), json!(true));
    conv.insert("web_access_denied".into(), json!(false));
    let _ = ctx.save().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_web_card_is_asked_through_ducky_ask_user_so_a_members_card_reaches_its_lead() {
        // The lead copy, member badge and lead wake live in `ask::ask`; a direct
        // `ui_rpc::submit` here would show the card in the member's chat only.
        let source = include_str!("mod.rs");
        let body = source.split("async fn ask_web_access").nth(1).and_then(|rest| rest.split("\nfn web_answer").next()).unwrap_or_default();
        assert!(body.contains("crate::tools::panel::ask::ask(api, vec![question()]"), "ask_web_access must go through ducky_ask_user's path");
        assert!(!body.contains("ui_rpc::submit"));
    }

    #[test]
    fn a_limit_is_the_turns_and_a_new_message_of_the_person_starts_it_again() {
        let ctx = |turn: usize| Ctx { conv_id: "charge-test".into(), conv: Some(Map::new()), turn, mode: "on".into() };
        assert_eq!((ctx(3).charge("fetch", 2), ctx(3).charge("fetch", 2)), (None, None));
        assert_eq!(ctx(3).charge("fetch", 2).as_deref(), Some("web lookup limit for this turn"));
        assert_eq!(ctx(3).charge("search", 2), None, "each kind has its own");
        assert_eq!(ctx(4).charge("fetch", 2), None, "the fourth message");
        let nobody = Ctx { conv: None, ..ctx(3) };
        assert!((0..5).all(|_| nobody.charge("fetch", 2).is_none()), "no chat, no count");
    }

    #[test]
    fn the_web_cards_answer_reads_as_allow_once_deny_or_the_error() {
        let pick = |ids: &[&str]| json!({"answers": {QUESTION_ID: {"selected": ids}}});
        assert_eq!(web_answer(&pick(&["once"])), "once");
        assert_eq!(web_answer(&pick(&["deny"])), "deny");
        assert_eq!(web_answer(&pick(&["allow", "once"])), "allow");
        assert_eq!(web_answer(&pick(&[])), NEEDS_PERMISSION);
        assert_eq!(web_answer(&json!({"error": "No window is open"})), "No window is open");
        assert_eq!(web_answer(&Value::Null), ASK_FAILED);
    }
}
