//! The chat side of the panel that had no Rust port yet (`frontend/ui_web/panel_chats/`,
//! `context_limit.py`, `file_range.py`, `live_agent_runs.py`): see each module.
//!
//! The parity tests reach the helpers through `/__rs/panel_chats/{function}`.

pub mod agent_settings;
pub mod context_checkpoint;
pub mod context_limit;
pub mod conversations;
pub mod errors;
pub mod file_range;
pub mod helpers;
pub mod live_runs;
pub mod permissions;
pub mod profiles;
pub mod saves;
pub mod seat_queue;
pub mod send;
pub mod steer;
pub mod tool_view;
pub mod visible;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::store::pyjson::{int, pystr, truthy};

/// The panel calls this area answers.
pub fn methods() -> HashMap<&'static str, Method> {
    // A library write: the kept `list_agent_profiles` answer goes (`call_pools._WRITES_DROP`).
    macro_rules! write {
        ($function:path) => {
            Method {
                run: |api, args| {
                    Box::pin(async move {
                        let out = $function(Arc::clone(&api), args).await;
                        api.shared.on_push("uefn_plugins_changed");
                        out
                    })
                },
                reach: Reach::Anyone,
            }
        };
    }
    HashMap::from([
        // Turning approval cards off is this PC's call: never a phone's or the website's.
        ("set_agent_allow_everything", Method { run: |api, args| Box::pin(permissions::set_agent_allow_everything(api, args)), reach: Reach::ThisPc }),
        ("get_agent_permissions", Method { run: |api, args| Box::pin(permissions::get_agent_permissions(api, args)), reach: Reach::Anyone }),
        ("set_agent_permission_mode", Method { run: |api, args| Box::pin(permissions::set_agent_permission_mode(api, args)), reach: Reach::ThisPc }),
        ("remove_agent_permission_rule", Method { run: |api, args| Box::pin(permissions::remove_agent_permission_rule(api, args)), reach: Reach::Anyone }),
        ("clear_agent_permission_rules", Method { run: |api, args| Box::pin(permissions::clear_agent_permission_rules(api, args)), reach: Reach::Anyone }),
        ("list_saved_agent_permissions", Method { run: |api, args| Box::pin(permissions::list_saved_agent_permissions(api, args)), reach: Reach::Anyone }),
        ("revoke_saved_agent_permission", Method { run: |api, args| Box::pin(permissions::revoke_saved_agent_permission(api, args)), reach: Reach::Anyone }),
        ("list_agent_profiles", Method { run: |api, args| Box::pin(profiles::list_agent_profiles(api, args)), reach: Reach::Anyone }),
        ("archive_agent_profile", write!(profiles::archive_agent_profile)),
        ("unarchive_agent_profile", write!(profiles::unarchive_agent_profile)),
        ("save_agent_profile", write!(profiles::save_agent_profile)),
        ("save_agent_profile_override", write!(profiles::save_agent_profile_override)),
        ("delete_agent_profile", write!(profiles::delete_agent_profile)),
        ("duplicate_agent_profile", write!(profiles::duplicate_agent_profile)),
        ("save_chat_file", Method { run: |api, args| Box::pin(conversations::save_chat_file(api, args)), reach: Reach::Anyone }),
        ("create_conversation", Method { run: |api, args| Box::pin(conversations::create_conversation(api, args)), reach: Reach::Anyone }),
        ("finish_first_run_setup", Method { run: |api, args| Box::pin(conversations::finish_first_run_setup(api, args)), reach: Reach::Anyone }),
        ("apply_ducky_config", Method { run: |api, args| Box::pin(conversations::apply_ducky_config(api, args)), reach: Reach::Anyone }),
        ("get_conversation_skills", Method { run: |api, args| Box::pin(conversations::get_conversation_skills(api, args)), reach: Reach::Anyone }),
        ("set_conversation_skills", Method { run: |api, args| Box::pin(conversations::set_conversation_skills(api, args)), reach: Reach::Anyone }),
        ("set_conversation_skill_selection", Method { run: |api, args| Box::pin(conversations::set_conversation_skill_selection(api, args)), reach: Reach::Anyone }),
        ("set_default_skill_selection", Method { run: |api, args| Box::pin(conversations::set_default_skill_selection(api, args)), reach: Reach::Anyone }),
        ("set_default_enabled_skills", Method { run: |api, args| Box::pin(conversations::set_default_enabled_skills(api, args)), reach: Reach::Anyone }),
        ("set_conversation_ducky_style", Method { run: |api, args| Box::pin(conversations::set_conversation_ducky_style(api, args)), reach: Reach::Anyone }),
        ("chat_tool_view", Method { run: |api, args| Box::pin(tool_view::chat_tool_view(api, args)), reach: Reach::ThisPc }),
        ("set_visible_chats", Method { run: |api, args| Box::pin(visible::set_visible_chats(api, args)), reach: Reach::Anyone }),
        ("save_agent_settings", Method { run: |api, args| Box::pin(agent_settings::save_agent_settings(api, args)), reach: Reach::Anyone }),
        ("set_conversation_thinking_effort", Method { run: |api, args| Box::pin(conversations::set_conversation_thinking_effort(api, args)), reach: Reach::Anyone }),
        ("list_ducky_catalog", Method { run: |api, args| Box::pin(conversations::list_ducky_catalog(api, args)), reach: Reach::Anyone }),
        ("upload_custom_ducky", Method { run: |api, args| Box::pin(conversations::upload_custom_ducky(api, args)), reach: Reach::Anyone }),
        ("delete_custom_ducky", Method { run: |api, args| Box::pin(conversations::delete_custom_ducky(api, args)), reach: Reach::Anyone }),
        ("list_custom_verse_templates", Method { run: |api, args| Box::pin(conversations::list_custom_verse_templates(api, args)), reach: Reach::Anyone }),
        ("get_custom_verse_template", Method { run: |api, args| Box::pin(conversations::get_custom_verse_template(api, args)), reach: Reach::Anyone }),
        ("save_custom_verse_template", Method { run: |api, args| Box::pin(conversations::save_custom_verse_template(api, args)), reach: Reach::Anyone }),
        ("delete_custom_verse_template", Method { run: |api, args| Box::pin(conversations::delete_custom_verse_template(api, args)), reach: Reach::Anyone }),
        ("send_message", Method { run: |api, args| Box::pin(send::send_message(api, args)), reach: Reach::Anyone }),
        ("cancel_agent", Method { run: |api, args| Box::pin(send::cancel_agent(api, args)), reach: Reach::Anyone }),
        ("steer_message", Method { run: |api, args| Box::pin(send::steer_message(api, args)), reach: Reach::Anyone }),
        ("list_running_agents", Method { run: |api, args| Box::pin(send::list_running_agents(api, args)), reach: Reach::Anyone }),
        ("wait_for_agent_idle", Method { run: |api, args| Box::pin(send::wait_for_agent_idle(api, args)), reach: Reach::Anyone }),
        ("continue_interrupted", Method { run: |api, args| Box::pin(send::continue_interrupted(api, args)), reach: Reach::Anyone }),
        ("resend_last_user_message", Method { run: |api, args| Box::pin(send::resend_last_user_message(api, args)), reach: Reach::Anyone }),
        ("run_held_messages", Method { run: |api, args| Box::pin(send::run_held_messages(api, args)), reach: Reach::Anyone }),
        ("held_for_model", Method { run: |api, args| Box::pin(send::held_for_model(api, args)), reach: Reach::Anyone }),
        ("rewind_to_message", Method { run: |api, args| Box::pin(send::rewind_to_message(api, args)), reach: Reach::Anyone }),
        // A turn's quick helpers: who works, and Stop for one.
        ("list_helpers", Method { run: |api, args| Box::pin(helpers::list_helpers(api, args)), reach: Reach::Anyone }),
        ("stop_helper", Method { run: |api, args| Box::pin(helpers::stop_helper(api, args)), reach: Reach::Anyone }),
        // The line a team's seats wait in; the card's "Run at once" sets its cap with the team's edits.
        ("seat_queue_status", Method { run: |api, args| Box::pin(seat_queue::status_method(api, args)), reach: Reach::Anyone }),
    ])
}

/// Under the parity tests only: one function on the given body.
pub async fn probe(api: &Api, function: &str, body: &Value) -> Value {
    let s = |name: &str| body.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let n = |name: &str| int(&body[name]);
    let store = || async { api.repos.store().await.map_err(|e| e.0) };
    let result = match function {
        "plan_file_range" => {
            let (status, headers, start, length) = file_range::plan(n("size").max(0) as u64, body["range"].as_str());
            let headers: Map<String, Value> = headers.into_iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
            json!([status, headers, start, length])
        }
        "parse_tokens" => json!(context_limit::parse_tokens(&s("value"))),
        "step_limit" => json!(context_limit::step_limit(&body["step"])),
        "resolve_limit" => {
            let window = n("model_window");
            json!(context_limit::resolve_limit(&body["conv"], &body["step"], n("settings_limit"), |_, _, _| window))
        }
        "handoff_prompt" => json!(context_limit::handoff_prompt(n("limit"))),
        "over_limit" | "requested_handoff" | "clear_request" | "measure_base_next" => {
            let store = match store().await {
                Ok(store) => store,
                Err(error) => return json!({"ok": false, "error": error}),
            };
            let conv_id = s("conv_id");
            match function {
                "over_limit" => json!(context_limit::over_limit(store, &conv_id, n("used"), n("limit")).await),
                "requested_handoff" => json!(context_limit::requested_handoff(store, &conv_id).await),
                "clear_request" => json!(context_limit::clear_request(store, &conv_id).await),
                _ => json!(context_limit::measure_base_next(store, &conv_id).await),
            }
        }
        "live_writer" => json!(live_runs::replay(&body["steps"])),
        "steer" => json!(steer::replay(&body["steps"])),
        "auto_resume" => json!(errors::replay(&body["steps"])),
        "still_due" => json!(errors::still_due(&body["doc"], &s("error"))),
        "heal_orphans" | "heal_killed" => {
            let healed = async {
                let (who, chats) = (api.repos.who().await?, api.repos.chats().await?);
                Ok::<Value, crate::store::Error>(match function {
                    "heal_orphans" => json!(saves::heal_usage_orphaned_turns_for_project(chats, &who, &s("project_id"), body["sent_before"].as_f64()).await?),
                    _ => json!(saves::heal_killed_coding_turn(chats, &who, &s("conv_id"), &s("run_id")).await?),
                })
            };
            match healed.await {
                Ok(result) => result,
                Err(error) => return json!({"ok": false, "error": error.0}),
            }
        }
        "fake_provider" => {
            send::set_fake_provider(&s("url"));
            json!(true)
        }
        "fake_catalog" => {
            conversations::set_fake_catalog(&body["catalog"]);
            json!(true)
        }
        "rewind" => send::probe_rewind(body),
        "seat_queue" => json!(seat_queue::replay(&body["steps"], &body["fail"], n("pc_limit"))),
        "chat_permissions" => match permissions::probe(body).await {
            Ok(state) => state,
            Err(error) => return json!({"ok": false, "error": error}),
        },
        _ => return json!({"ok": false, "error": format!("unknown function: {function}")}),
    };
    json!({"ok": true, "result": result})
}

/// The parity tests' path into [`probe`].
pub fn routes(api: Arc<Api>) -> Router {
    let call = |State(api): State<Arc<Api>>, Path(function): Path<String>, Json(body): Json<Value>| async move { Json(probe(&api, &function, &body).await) };
    Router::new().route("/__rs/panel_chats/{function}", post(call)).with_state(api)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_answers_the_approval_methods() {
        assert!(methods().contains_key("get_agent_permissions"));
        assert!(methods().contains_key("seat_queue_status"));
        assert!(!methods().contains_key("update_agent_plugin"));
    }
}
