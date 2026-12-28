//! The agent's turn: the loop, what it sends the model and what it saves.
//!
//! `run` is the loop, `history` replays a saved chat for a provider, `format` and `toon`
//! are what the model reads of a tool result, `guard` stops a looping model. `state` is
//! which chats run a turn and what waits for them, `questions` the ask_user cards that
//! outlive a restart, `push` what the panel is sent for each event.
//!
//! Every chat's turn started here (`agents::chat_turn`) runs in `chat`: there is no
//! Python runner to hand it to.

pub mod agents;
pub mod blocks;
pub mod capabilities;
pub mod categories;
pub mod chat;
pub mod chat_tools;
pub mod context;
pub mod evidence;
pub mod external;
pub mod extras;
pub mod format;
pub mod guard;
pub mod guards;
pub mod history;
pub mod keeper;
pub mod lanes;
pub mod media;
pub mod meter;
pub mod pricing;
pub mod prompt;
pub mod prompt_text;
pub mod push;
pub mod questions;
pub mod run;
pub mod state;
pub mod toolsets;
pub mod toon;
pub mod usage;
pub mod video;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use crate::api::{Api, Method};
use format::Fmt;
use run::{BoxFuture, Cancel, Gate, Model, StepRequest, StreamEvent, ToolRecord, ToolResult, Tools, TurnConfig, TurnInput};

/// The turn's panel methods: none yet (see the switch above).
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([(
        "compress_chat_context",
        Method { run: |api, args| Box::pin(chat_tools::compress_chat(api, args)), reach: crate::api::Reach::Anyone },
    )])
}

/// The parity tests' probe (`/__rs/agent/turn/{what}`), only under the tests.
pub fn routes(api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let probe = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&what, &body).await) };
    let chats = {
        let api = Arc::clone(&api);
        move |Json(body): Json<Value>| {
            let api = Arc::clone(&api);
            async move { Json(chat::probe(api, &body).await) }
        }
    };
    let context_tools = {
        let api = Arc::clone(&api);
        move |Path(name): Path<String>, Json(body): Json<Value>| {
            let api = Arc::clone(&api);
            async move { Json(chat_tools::call(api, &name, &body["args"], &body["identity"]).await) }
        }
    };
    let asks = move |Path(what): Path<String>, Json(body): Json<Value>| {
        let api = Arc::clone(&api);
        async move { Json(question_probe(&api, &what, body).await) }
    };
    Router::new()
        .route("/__rs/agent/turn/{what}", post(probe))
        .route("/__rs/agent/turn/questions/{what}", post(asks))
        .route("/__rs/agent/turn/chat/rust_turn", post(chats))
        .route("/__rs/agent/turn/chat_tools/{name}", post(context_tools))
}

/// The questions probe: `ask`, `respond`, `list`, `pending`, `drop`, and `restart` (forget
/// what was loaded, as a fresh backend would).
async fn question_probe(api: &Api, what: &str, body: Value) -> Value {
    let store = match api.repos.store().await {
        Ok(store) => store,
        Err(e) => return json!({"error": format!("{e:?}")}),
    };
    let dir = api.repos.data_dir();
    let conv_id = text(&body["conv_id"]);
    let answer = match what {
        "ask" => questions::ask(store, dir, body["params"].as_object().cloned().unwrap_or_default()).await.map(|(rid, event, _)| json!({"request_id": rid, "event": event})),
        "respond" => questions::respond(store, dir, &text(&body["request_id"]), body["payload"].clone(), &text(&body["free_text"])).await.map(|ok| json!({"ok": ok})),
        "list" => questions::pending_questions(store, dir).await.map(|q| json!({"questions": q})),
        "pending" => match questions::pending_question(store, dir, &conv_id).await {
            Ok(q) => questions::has_open(store, dir, &conv_id).await.map(|open| json!({"question": q, "open": open})),
            Err(e) => Err(e),
        },
        "drop" => questions::drop_for_conv(store, dir, &conv_id).await.map(|rids| json!({"dropped": rids})),
        "restart" => {
            questions::forget().await;
            Ok(json!({"ok": true}))
        }
        // One Yes/No card: shown or not, then answered with `payload` or stopped.
        "confirm" => confirm_probe(store, dir, &conv_id, &body).await,
        _ => Ok(json!({"error": format!("no probe {what}")})),
    };
    answer.unwrap_or_else(|e| json!({"error": format!("{e:?}")}))
}

async fn confirm_probe(store: &crate::store::Store, dir: &std::path::Path, conv_id: &str, body: &Value) -> crate::store::Result<Value> {
    let (stop, cancel) = Cancel::new();
    let shown = body["shown"] != false;
    let asking = {
        let (store, dir, conv_id) = (store.clone(), dir.to_path_buf(), conv_id.to_string());
        tokio::spawn(async move { agents::confirm(&store, &dir, &conv_id, "Archive the team?", "Finish team", &cancel, |_| shown).await })
    };
    if shown {
        let mut asked = None;
        for _ in 0..200 {
            asked = questions::pending_question(store, dir, conv_id).await?;
            if asked.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        match asked {
            Some(q) if body["stop"] != true => {
                questions::respond(store, dir, &text(&q["request_id"]), body["payload"].clone(), "").await?;
            }
            _ => {
                let _ = stop.send(true);
            }
        }
    }
    let yes = asking.await.map_err(|e| crate::store::Error(e.to_string()))??;
    Ok(json!({"yes": yes, "open": questions::has_open(store, dir, conv_id).await?}))
}

fn fmt_of(body: &Value) -> Fmt {
    Fmt::parse(body["fmt"].as_str().unwrap_or("toon"))
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// One probe: `format`, `block`, `history` or `run`.
pub async fn probe(what: &str, body: &Value) -> Value {
    match what {
        "format" => json!({"text": format::tool_result(&text(&body["tool"]), &text(&body["payload"]), fmt_of(body))}),
        "block" => json!({"text": format::tool_block(&body["block"], fmt_of(body))}),
        "history" => {
            let messages = body["messages"].as_array().cloned().unwrap_or_default();
            let stubs: Vec<String> = body["stub_tools"].as_array().map(|s| s.iter().map(text).collect()).unwrap_or_default();
            let stubs: Vec<&str> = stubs.iter().map(String::as_str).collect();
            let mut cleared = messages.clone();
            let changed = history::clear_last_interrupt(&mut cleared);
            json!({"messages": history::to_provider(&messages, &stubs, fmt_of(body)), "cleared": [changed, cleared],
                   "last_user": history::last_user_payload(&messages)})
        }
        "run" => scripted_turn(body).await,
        "keeper" => keeper::probe(body),
        "agents" => agents::probe(body),
        "chat_turn" => agents::chat_probe(body).await,
        "member_hub" => agents::member_hub_probe(body).await,
        "extras" => extras::probe(body),
        "lanes" => lanes::probe(body),
        "media" => media::probe(body),
        "categories" => categories::probe(body),
        "blocks" => blocks::probe(body),
        "capabilities" => capabilities::probe(body),
        "guards" => {
            let message = &body["message"];
            let strings = |key: &str| -> Vec<String> { body[key].as_array().map(|a| a.iter().map(text).collect()).unwrap_or_default() };
            let toolsets = body["toolsets"].is_array().then(|| strings("toolsets"));
            let details = guards::profile_details(&text(&body["personality"]), &text(&body["when_to_use"]));
            let delegator = guards::is_delegator(&details, toolsets.as_deref());
            let called = strings("tools_called").into_iter().collect();
            let writes = guards::Writes { written: strings("written").into_iter().collect(), failures: strings("failures") };
            let delegation = guards::fake_delegation_warning(delegator, message, &called);
            let write = guards::fake_write_warning(message, &writes);
            let verify = guards::fake_verify_warning(message, body["has_evidence"] == json!(true));
            let handoff = guards::handoff_warning(message, body["asked_user"] == json!(true));
            let mut banner = message.clone();
            if let Some(w) = delegation {
                banner = guards::append_delegation_warning(&banner, w);
            }
            if let Some(w) = &write {
                banner = guards::append_write_claim_warning(&banner, w);
            }
            if let Some(w) = verify {
                banner = guards::append_verify_warning(&banner, w, "Not verified");
            }
            if let Some(w) = handoff {
                banner = guards::append_verify_warning(&banner, w, "Hand-off");
            }
            let turn = guards::TurnGuards { delegation_tools: called, writes, asked_user: body["asked_user"] == json!(true), tools_run: 0 };
            let undone = body["undone"].as_str().map(str::to_string);
            let (looped, pushes) = turn.finish(message, delegator, body["has_evidence"] == json!(true), |_| undone);
            json!({"delegation": delegation, "write": write, "verify": verify, "handoff": handoff, "message": banner,
                   "claimed": guards::claimed_paths(&text(&message["content"])), "loop": {"message": looped, "pushes": pushes}})
        }
        "evidence" => {
            let raw = &body["raw"];
            let (failed, payloads) = evidence::result_payloads(raw);
            json!({"failed": failed, "payloads": payloads, "check": evidence::is_check_tool(&text(&body["name"]), &body["arguments"])})
        }
        "prompt" => {
            let s = |key: &str| text(&body[key]);
            let beta = body["beta"].as_array().map(|b| (b[0] == json!(true), b[1] == json!(true), text(&b[2])));
            let memory = body["memory"].as_array().map(|m| (text(&m[0]), text(&m[1])));
            let input = prompt::PromptInputs {
                listener_port: body["listener_port"].as_u64().unwrap_or(4200) as u16,
                project_root: s("project_root"),
                folder_project: body["folder_project"] == json!(true),
                beta,
                skill_text: s("skill_text"),
                compact_skill_text: body["compact_skill_text"].as_str().map(String::from),
                mode_suffix: s("mode_suffix"),
                ducky_name: s("ducky_name"),
                ducky_personality: s("ducky_personality"),
                local_slim: body["local_slim"] == json!(true),
                memory,
                plan_block: s("plan_block"),
                plan_protocol: s("plan_protocol"),
                mcp_instructions: s("mcp_instructions"),
                desktop_plugins_block: s("desktop_plugins_block"),
                mcp_plugins_block: s("mcp_plugins_block"),
                needs_name: body["needs_name"] == json!(true),
                tool_index_block: s("tool_index_block"),
                strict_protection: body["strict_protection"] == json!(true),
                toon: body["toon"] == json!(true),
            };
            let platform = match body["platform"].as_str() {
                Some("linux") => prompt::Platform::Linux,
                Some("mac") => prompt::Platform::Mac,
                _ => prompt::Platform::Windows,
            };
            let parts = prompt::system_prompt_parts(&input, platform);
            let omit: Vec<String> = body["omit"].as_array().map(|o| o.iter().map(text).collect()).unwrap_or_default();
            let omit: Vec<&str> = omit.iter().map(String::as_str).collect();
            let assembled = prompt::assemble_system_prompt(&parts, &omit, platform);
            json!({"parts": parts, "prompt": assembled})
        }
        // The meter of a chat on an external coding agent, on the models and chat given.
        "external" => {
            let (id, provider) = (text(&body["agent"]), text(&body["token_provider"]));
            let agent = external::Agent { id: &id, token_provider: if provider.is_empty() { &id } else { &provider }, enabled: body["enabled"] != false, permission_mode: body["permission_mode"].as_str().map(String::from) };
            let doc = body["doc"].as_object().cloned().unwrap_or_default();
            let models = pricing::Models::from_doc(&body["models"]);
            let tools = body["tools"].as_array().cloned().unwrap_or_default();
            Value::Object(external::report(&doc, &agent, &text(&body["model"]), &models, &pricing::Gateways::default(), &text(&body["agent_provider"]), fmt_of(body), &tools))
        }
        "tokens" => {
            let (model, provider) = (text(&body["model"]), text(&body["provider"]));
            let counts: Vec<i64> = body["texts"].as_array().into_iter().flatten().map(|t| context::count_tokens(&text(t), &model, &provider)).collect();
            json!({"counts": counts})
        }
        "context" => {
            let messages = body["messages"].as_array().cloned().unwrap_or_default();
            let rows: Vec<Value> = messages
                .iter()
                .enumerate()
                .map(|(n, m)| {
                    let said = context::message_text(m, fmt_of(body));
                    let tokens = context::count_tokens(&said, "", "");
                    json!({"text": said, "images": context::message_image_tokens(m), "item": context::message_item(m, n, tokens)})
                })
                .collect();
            let sections = context::split_sections(&text(&body["markdown"]), "", "", "Preamble");
            json!({"rows": rows, "sections": sections, "last_user": context::last_user_message(&messages)})
        }
        "meter" => {
            let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
            let omits: Vec<Value> = list(&body["omits"])
                .iter()
                .map(|stored| {
                    let omit = context::context_omit_set(stored);
                    let rows: Vec<bool> = list(&body["ids"]).iter().map(|id| context::breakdown_item_omitted(&text(id), &omit)).collect();
                    json!({"omit": omit, "rows": rows})
                })
                .collect();
            let cache: Vec<Value> = list(&body["cache"]).iter().map(|c| json!(context::cache_mode(c[0] == true, &text(&c[1]), c[2] == true))).collect();
            let keep: Vec<i64> = list(&body["keep"]).iter().map(context::keep_last_messages).collect();
            json!({"omits": omits, "cache": cache, "keep": keep})
        }
        "video" => {
            let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
            let limits: Vec<Value> = list(&body["limits"])
                .iter()
                .map(|l| {
                    let cap = video::request_image_max(&text(&l[3]), l[4].as_i64());
                    json!([cap, video::media_limits(&l[0], &l[1], &l[2], cap)])
                })
                .collect();
            let mimes: Vec<Value> = list(&body["mimes"]).iter().map(|m| json!([video::gemini_inline_mime(&text(&m[0]), m[1].as_i64().unwrap_or(0)), video::normalize_video_mime(&text(&m[0]), &text(&m[2]))])).collect();
            let mut per_message: Vec<Vec<Value>> = list(&body["budget"]).iter().map(list).collect();
            video::apply_media_budget(&mut per_message, body["gemini"] == true, body["image_budget"].as_i64().unwrap_or(0));
            let (stage, resolve, safe) = (list(&body["stage"]), list(&body["resolve"]), list(&body["safe"]));
            let disk = tokio::task::spawn_blocking(move || {
                let app = crate::app_data_dir();
                let policy = crate::files::ignore::IgnorePolicy::new(crate::files::ignore::BUILTIN_RULES.iter().map(|r| r.to_string()).collect(), Vec::new(), false);
                let staged: Vec<Value> = stage
                    .iter()
                    .map(|s| match video::stage_video(&app, &policy, &text(&s[0]), &text(&s[1]), &text(&s[2]), s[3].as_i64().unwrap_or(0)) {
                        Ok(v) => v,
                        Err(e) => json!({"error": e}),
                    })
                    .collect();
                let resolved: Vec<Value> = resolve.iter().map(|id| json!(video::resolve_staged(&app, &policy, &text(id)).map(|p| p.to_string_lossy().into_owned()))).collect();
                let safe: Vec<Value> = safe
                    .iter()
                    .map(|s| {
                        let suffixes: Vec<String> = s[1].as_array().into_iter().flatten().map(text).collect();
                        let suffixes: Vec<&str> = suffixes.iter().map(String::as_str).collect();
                        json!(video::safe_media_path(&app, &policy, &text(&s[0]), &suffixes).map(|p| p.map(|p| p.to_string_lossy().into_owned())))
                    })
                    .collect();
                json!({"stage": staged, "resolve": resolved, "safe": safe})
            })
            .await
            .unwrap_or_else(|e| json!({"error": e.to_string()}));
            json!({"limits": limits, "mimes": mimes, "budget": per_message, "disk": disk})
        }
        "usage" => {
            let mut log = usage::normalize(&body["stored"]);
            for c in body["calls"].as_array().into_iter().flatten() {
                let n = |k: &str| c[k].as_i64().unwrap_or(0);
                let call = usage::Call {
                    input_tokens: n("input_tokens"), output_tokens: n("output_tokens"), step: n("step"),
                    cache_read_tokens: n("cache_read_tokens"), cache_write_tokens: n("cache_write_tokens"),
                    provider: text(&c["provider"]), model: text(&c["model"]), cost_usd: c["cost_usd"].as_f64(),
                };
                log = usage::record_api_call(&log, &call, body["ts"].as_f64().unwrap_or(0.0));
            }
            let messages = body["messages"].as_array().cloned().unwrap_or_default();
            let report = usage::report(&log, &messages);
            let p = &body["push"];
            let event = usage::usage_event(&text(&body["conv_id"]), &report, p[0].as_i64().unwrap_or(0), p[1].as_i64().unwrap_or(0), p[2].as_i64().unwrap_or(0), &p[3]);
            json!({"normalized": usage::normalize(&body["stored"]), "log": log, "report": report, "event": event})
        }
        "toolsets" => {
            let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
            let set = |v: &Value| list(v).iter().map(text).collect::<std::collections::BTreeSet<String>>();
            let tools = list(&body["tools"]);
            let names = |plan| toolsets::select_tools(&tools, plan).iter().map(|t| text(&t["name"])).collect::<Vec<_>>();
            let (plugin_plan, plugin_destructive) = (set(&body["plugin_plan"]), set(&body["plugin_destructive"]));
            let safe: Vec<bool> = list(&body["names"]).iter().map(|n| toolsets::is_plan_safe_tool(&text(n), &plugin_plan, &plugin_destructive)).collect();
            let catalog = body["catalog"].as_object().cloned().unwrap_or_default();
            let gate: Vec<Value> = list(&body["calls"])
                .iter()
                .map(|c| {
                    let (mode, name, args, discovery) = (text(&c[0]), text(&c[1]), &c[2], c[3] == true);
                    json!([toolsets::mode_tool_block_reason(&mode, &name, args, &catalog, discovery), toolsets::mode_permission_answer(&mode, &name, args, &catalog)])
                })
                .collect();
            let history = list(&body["history"]);
            json!({
                "core": names(false), "plan": names(true), "plan_safe": safe, "gate": gate,
                "context": toolsets::selection_context_text(&text(&body["user_message"]), &history, 8),
                "used": toolsets::tools_used_in_history(&history),
            })
        }
        _ => json!({"error": format!("no probe {what}")}),
    }
}

/// A model that streams the steps it was given, in order, and keeps what it was sent.
pub struct ScriptedModel {
    steps: Mutex<VecDeque<Vec<StreamEvent>>>,
    pub requests: Mutex<Vec<StepRequest>>,
}

impl ScriptedModel {
    pub fn new(steps: Vec<Vec<StreamEvent>>) -> ScriptedModel {
        ScriptedModel { steps: Mutex::new(steps.into()), requests: Mutex::new(Vec::new()) }
    }

    /// Steps as lists of `StreamEvent`s in their Python JSON form (short forms allowed:
    /// `{"kind": "text_delta", "text": "hi"}`); one that does not read is an empty `done`.
    pub fn from_json(steps: &Value) -> ScriptedModel {
        let event = |e: &Value| serde_json::from_value(e.clone()).unwrap_or_else(|_| StreamEvent::new(run::Kind::Done));
        let steps = steps.as_array().map(|steps| steps.iter().map(|s| s.as_array().map(|s| s.iter().map(event).collect()).unwrap_or_default()).collect());
        ScriptedModel::new(steps.unwrap_or_default())
    }
}

impl Model for ScriptedModel {
    fn stream(&self, request: StepRequest, _cancel: Cancel) -> mpsc::Receiver<StreamEvent> {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).push(request);
        let step = self.steps.lock().unwrap_or_else(|e| e.into_inner()).pop_front().unwrap_or_default();
        let (send, events) = mpsc::channel(step.len() + 1);
        for event in step {
            let _ = send.try_send(event);
        }
        events
    }
}

/// Tools that answer from a script: each name's results in turn (ok with no data once
/// they run out), its gate, and the person's answers to the approval cards.
#[derive(Default)]
pub struct ScriptedTools {
    results: Mutex<HashMap<String, VecDeque<ToolResult>>>,
    gates: HashMap<String, Gate>,
    blocked: HashMap<String, String>,
    approvals: Option<Mutex<VecDeque<bool>>>,
    pub ran: Mutex<Vec<(String, Value)>>,
}

impl ScriptedTools {
    pub fn from_json(body: &Value) -> ScriptedTools {
        let result = |r: &Value| ToolResult {
            ok: r["ok"].as_bool().unwrap_or(true),
            data: text(&r["data"]),
            error: text(&r["error"]),
            hint: text(&r["hint"]),
            duration_ms: r["duration_ms"].as_i64().unwrap_or(0),
        };
        let map = |v: &Value| v.as_object().cloned().unwrap_or_default();
        ScriptedTools {
            results: Mutex::new(map(&body["results"]).iter().map(|(k, v)| (k.clone(), v.as_array().map(|r| r.iter().map(result).collect()).unwrap_or_default())).collect()),
            gates: map(&body["gates"])
                .iter()
                .map(|(k, v)| (k.clone(), match v.as_str() { Some("ask") => Gate::Ask, Some("refuse") => Gate::Refuse, _ => Gate::Run }))
                .collect(),
            blocked: map(&body["blocked"]).iter().map(|(k, v)| (k.clone(), text(v))).collect(),
            approvals: body["approvals"].as_array().map(|a| Mutex::new(a.iter().map(|v| v.as_bool().unwrap_or(false)).collect())),
            ran: Mutex::new(Vec::new()),
        }
    }
}

impl Tools for ScriptedTools {
    fn execute<'a>(&'a self, name: &'a str, arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
        self.ran.lock().unwrap_or_else(|e| e.into_inner()).push((name.to_string(), arguments.clone()));
        let next = self.results.lock().unwrap_or_else(|e| e.into_inner()).get_mut(name).and_then(VecDeque::pop_front);
        let result = next.unwrap_or(ToolResult { ok: true, ..Default::default() });
        Box::pin(async move { result })
    }

    fn gate(&self, name: &str) -> Gate {
        self.gates.get(name).copied().unwrap_or(Gate::Run)
    }

    fn blocked(&self, name: &str, _arguments: &Value) -> String {
        self.blocked.get(name).cloned().unwrap_or_default()
    }

    fn approve<'a>(&'a self, _record: &'a ToolRecord) -> Option<BoxFuture<'a, bool>> {
        let answers = self.approvals.as_ref()?;
        let ok = answers.lock().unwrap_or_else(|e| e.into_inner()).pop_front().unwrap_or(false);
        Some(Box::pin(async move { ok }))
    }
}

fn input_of(body: &Value) -> TurnInput {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    TurnInput {
        user_text: text(&body["user_text"]),
        user_content: text(&body["user_content"]),
        user_attachments: list(&body["user_attachments"]),
        history: list(&body["history"]),
        system: text(&body["system"]),
        dynamic: text(&body["dynamic"]),
        naming_rule: text(&body["naming_rule"]),
        tools: list(&body["tools"]),
        stub_tools: list(&body["stub_tools"]).iter().map(text).collect(),
        resume: body["resume"].as_bool().unwrap_or(false),
    }
}

/// A whole turn on the scripted model and tools: its events and what each step sent.
async fn scripted_turn(body: &Value) -> Value {
    let cfg = TurnConfig { provider: text(&body["provider"]), model: text(&body["model"]), fmt: Some(fmt_of(body)) };
    let model = ScriptedModel::from_json(&body["steps"]);
    let tools = ScriptedTools::from_json(body);
    let (events, ran) = turn_events(&cfg, input_of(body), &model, &tools).await;
    let requests = model.requests.lock().unwrap_or_else(|e| e.into_inner()).clone();
    json!({"events": events, "requests": requests, "ran": ran.into_iter().map(|(name, args)| json!([name, args])).collect::<Vec<_>>()})
}

async fn turn_events(cfg: &TurnConfig, input: TurnInput, model: &ScriptedModel, tools: &ScriptedTools) -> (Vec<Value>, Vec<(String, Value)>) {
    let (out, mut events) = mpsc::channel(64);
    let (_stop, cancel) = Cancel::new();
    let mut seen = Vec::new();
    let turn = run::run_turn(cfg, input, model, tools, cancel, out);
    let collect = async {
        while let Some(event) = events.recv().await {
            seen.push(serde_json::to_value(&event).unwrap_or_default());
        }
    };
    tokio::join!(turn, collect);
    let ran = std::mem::take(&mut *tools.ran.lock().unwrap_or_else(|e| e.into_inner()));
    (seen, ran)
}

/// The fields of an event the tests compare (the times differ by run).
pub fn plain(event: &Value) -> Value {
    fn strip(value: &Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(map.iter().filter(|(k, _)| !matches!(k.as_str(), "ts" | "started")).map(|(k, v)| (k.clone(), strip(v))).collect::<Map<_, _>>()),
            Value::Array(items) => Value::Array(items.iter().map(strip).collect()),
            other => other.clone(),
        }
    }
    strip(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, name: &str, args: Value) -> Value {
        json!({"id": id, "name": name, "arguments": args})
    }

    async fn turn(body: Value) -> (Vec<Value>, Value) {
        let out = scripted_turn(&body).await;
        let events = out["events"].as_array().cloned().unwrap_or_default();
        (events.iter().map(plain).collect(), out)
    }

    #[tokio::test]
    async fn a_turn_runs_its_tools_and_saves_them_in_order() {
        let body = json!({
            "model": "m", "fmt": "json", "user_text": "hi", "system": "SYS",
            "steps": [
                [{"kind": "thinking", "text": "plan"}, {"kind": "text_delta", "text": "Looking."},
                 {"kind": "tool_calls", "tool_calls": [call("a", "ping", json!({})), call("b", "spawn_actor", json!({"n": 1})), call("c", "spawn_actor", json!({"n": 2}))],
                  "usage": {"input_tokens": 10, "output_tokens": 2}}],
                [{"kind": "text_delta", "text": "Done."}, {"kind": "done", "usage": {"input_tokens": 5, "output_tokens": 1}}],
            ],
            "results": {"ping": [{"ok": true, "data": "{\"online\": true}", "duration_ms": 3}]},
        });
        let (events, out) = turn(body).await;
        let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap_or_default()).collect();
        assert_eq!(kinds, ["status", "thinking", "text_delta", "usage_step", "tool_start", "tool_end", "tool_start", "tool_end", "tool_end", "status", "text_delta", "usage_step", "done"]);
        let done = &events[12]["assistant_message"];
        assert_eq!(done["content"], "Done.");
        assert_eq!(done["usage"], json!({"input_tokens": 15, "output_tokens": 3, "cache_read_tokens": 0, "cache_write_tokens": 0}));
        let blocks = done["blocks"].as_array().cloned().unwrap_or_default();
        assert_eq!(blocks[0], json!({"type": "thinking", "text": "plan"}));
        assert_eq!(blocks[2]["llm_content"], r#"{"ok":true,"tool":"ping","data":"{\"online\":true}"}"#);
        assert_eq!(blocks[2]["result"], json!({"ok": true, "data": "{\"online\": true}", "hint": ""}));
        // One heavy editor tool a step: the second spawn is refused.
        assert_eq!(blocks[4]["status"], "error");
        assert!(blocks[4]["result"]["data"].as_str().unwrap_or_default().starts_with("Skipped — only one heavy editor tool per step (spawn_actor)."));
        // The second step sent the calls and their answers back.
        let second = &out["requests"][1]["messages"];
        assert_eq!(second.as_array().map(Vec::len), Some(5));
        assert_eq!(second[1]["tool_calls"].as_array().map(Vec::len), Some(3));
        assert_eq!(second[2]["tool_call_id"], "a");
    }

    #[tokio::test]
    async fn the_same_call_with_the_same_answer_is_blocked_then_the_turn_stops() {
        let step = || json!([{"kind": "tool_calls", "tool_calls": [call("x", "ducky_get_status", json!({}))]}]);
        let body = json!({"model": "m", "fmt": "json", "user_text": "go", "steps": [step(), step(), step(), step(), step()]});
        let (events, out) = turn(body).await;
        assert_eq!(out["ran"].as_array().map(Vec::len), Some(2));
        let done = events.last().cloned().unwrap_or_default();
        assert_eq!(done["kind"], "done");
        assert!(done["assistant_message"]["content"].as_str().unwrap_or_default().starts_with("I stopped here: I kept repeating `ducky_get_status`"));
        // Drawn once: the reply is not a block of the message as well.
        assert!(done["assistant_message"]["blocks"].as_array().is_some_and(|all| !all.is_empty() && all.iter().all(|b| b["text"] != done["assistant_message"]["content"])));
    }

    #[tokio::test]
    async fn a_call_the_person_rejects_is_answered_as_rejected() {
        let body = json!({
            "model": "m", "fmt": "json", "user_text": "go", "gates": {"delete_asset": "ask", "rm": "refuse"}, "approvals": [false],
            "steps": [[{"kind": "tool_calls", "tool_calls": [call("d", "delete_asset", json!({})), call("r", "rm", json!({}))]}], [{"kind": "done", "text": "ok"}]],
        });
        let (events, out) = turn(body).await;
        assert!(events.iter().any(|e| e["kind"] == "approval_needed"));
        assert_eq!(out["ran"], json!([]));
        let blocks = events.last().map(|e| e["assistant_message"]["blocks"].clone()).unwrap_or_default();
        assert_eq!(blocks[0]["status"], "rejected");
        assert_eq!(blocks[0]["llm_content"], r#"{"ok":false,"error":"User rejected destructive action"}"#);
        // A refusal by the chat's permissions says so; it is not the person's no.
        assert_eq!(blocks[1]["status"], "error");
        assert!(blocks[1]["llm_content"].as_str().unwrap_or_default().contains(guard::REFUSED_BY_SETTING), "{}", blocks[1]);
    }

    #[tokio::test]
    async fn an_ask_with_no_card_and_a_retried_refusal_end_the_turn() {
        let step = || json!([{"kind": "tool_calls", "tool_calls": [call("r", "rm", json!({})), call("a", "save_asset", json!({}))]}]);
        let body = json!({"model": "m", "fmt": "json", "user_text": "go", "gates": {"rm": "refuse", "save_asset": "ask"}, "steps": [step(), step(), step(), step(), step()]});
        let (events, out) = turn(body).await;
        assert_eq!(out["ran"], json!([]));
        assert_eq!(out["requests"].as_array().map(Vec::len), Some(guard::MAX_BLOCKED_STEPS));
        let done = events.last().cloned().unwrap_or_default();
        assert_eq!(done["kind"], "done");
        let blocks = done["assistant_message"]["blocks"].as_array().cloned().unwrap_or_default();
        assert!(blocks[1]["llm_content"].as_str().unwrap_or_default().contains(guard::NO_APPROVAL_CARD), "{}", blocks[1]);
        assert!(done["assistant_message"]["content"].as_str().unwrap_or_default().starts_with("I stopped here: I kept repeating"));
    }

    #[tokio::test]
    async fn two_tool_call_batches_in_one_step_both_run() {
        let body = json!({
            "model": "m", "fmt": "json", "user_text": "go",
            "steps": [[{"kind": "tool_calls", "tool_calls": [call("a", "ping", json!({}))]}, {"kind": "tool_calls", "tool_calls": [call("a", "ping", json!({})), call("b", "workspace_read_file", json!({"path": "x"}))]}], [{"kind": "done", "text": "ok"}]],
        });
        let (_events, out) = turn(body).await;
        let ran: Vec<&str> = out["ran"].as_array().into_iter().flatten().filter_map(|r| r[0].as_str()).collect();
        assert_eq!(ran, ["ping", "workspace_read_file"]);
    }

    #[tokio::test]
    async fn a_turn_ends_at_its_step_limit() {
        let steps: Vec<Value> = (0..guard::MAX_STEPS + 5).map(|n| json!([{"kind": "tool_calls", "tool_calls": [call(&format!("c{n}"), "workspace_read_file", json!({"path": format!("f{n}")}))]}])).collect();
        let body = json!({"model": "m", "fmt": "json", "user_text": "go", "steps": steps});
        let (events, out) = turn(body).await;
        assert_eq!(out["requests"].as_array().map(Vec::len), Some(guard::MAX_STEPS as usize));
        let done = events.last().cloned().unwrap_or_default();
        assert_eq!(done["assistant_message"]["content"], guard::step_cap_message());
    }

    /// A tool that never answers within the test.
    struct Hung;
    impl Tools for Hung {
        fn execute<'a>(&'a self, _name: &'a str, _arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                ToolResult { ok: true, ..Default::default() }
            })
        }
    }

    #[tokio::test]
    async fn stop_ends_a_running_tool_and_the_turn() {
        let model = ScriptedModel::from_json(&json!([[{"kind": "tool_calls", "tool_calls": [call("s", "workspace_compile_verse", json!({}))]}]]));
        let cfg = TurnConfig { provider: String::new(), model: "m".into(), fmt: Some(fmt_of(&json!({"fmt": "json"}))) };
        let input = TurnInput { user_text: "go".into(), ..TurnInput::default() };
        let (out, mut events) = mpsc::channel(64);
        let (stop, cancel) = Cancel::new();
        let started = std::time::Instant::now();
        let turn = run::run_turn(&cfg, input, &model, &Hung, cancel, out);
        let press = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            stop.send(true).unwrap();
        };
        let mut seen = Vec::new();
        let collect = async {
            while let Some(event) = events.recv().await {
                seen.push(serde_json::to_value(&event).unwrap_or_default());
            }
        };
        tokio::join!(turn, press, collect);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "Stop must not wait for the tool");
        let end = seen.iter().find(|e| e["kind"] == "tool_end").cloned().unwrap_or_default();
        assert_eq!(end["tool"]["status"], "error", "{end}");
        assert_eq!(end["tool"]["result"]["data"], run::TOOL_STOPPED);
        let last = seen.last().cloned().unwrap_or_default();
        assert_eq!((last["kind"].as_str(), last["text"].as_str()), (Some("error"), Some("Cancelled")));
    }

    #[tokio::test]
    async fn a_provider_error_keeps_what_streamed() {
        let body = json!({"model": "m", "user_text": "go", "steps": [[{"kind": "text_delta", "text": "half"}, {"kind": "error", "error": "boom"}]]});
        let (events, _out) = turn(body).await;
        let last = events.last().cloned().unwrap_or_default();
        assert_eq!((last["kind"].as_str(), last["text"].as_str()), (Some("error"), Some("boom")));
        assert_eq!(last["partial_message"]["content"], "half");
        assert_eq!(last["partial_message"]["incomplete"], true);
        let (events, _out) = turn(json!({"user_text": "go"})).await;
        assert_eq!(events[0]["text"], run::NO_MODEL);
    }

    #[tokio::test]
    async fn the_live_tail_rides_after_the_history() {
        let body = json!({"model": "m", "user_text": "make  it\nblue", "dynamic": "Plan: x", "naming_rule": "Name this Ducky first.", "steps": [[{"kind": "done", "text": "ok"}]]});
        let (_events, out) = turn(body).await;
        let sent = &out["requests"][0]["messages"];
        assert_eq!(sent[0]["content"], "make  it\nblue");
        assert_eq!(sent[1]["content"], format!("{}\nName this Ducky first.\n\nPlan: x\n\nReply to the user's request: make it blue", run::LIVE_CONTEXT_PREFIX));
    }
}
