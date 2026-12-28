//! Panel methods that had no Rust version and belong to no other port area: the logs, the
//! UEFN process, recent projects, a chat's context, remote access, plugin calls, tasks and
//! the tester panel. Each answers as its `PanelApi` method does (`api_contract.json` names).
//!
//! Declared from `api/mod.rs` (`api::port_more`), registered as the `port_more` area of
//! `api::methods()`.

mod calls;
pub(crate) mod context;
mod memory;
mod panels;
mod profiles;
mod projects;
mod remote;
pub mod rtc;
mod shell;
mod tasks;
mod tester;
mod uefn;

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::api::router::Answer;
use crate::api::{reports, Api, Method, Reach};
use crate::store::pyjson::{pystr, truthy};

pub(crate) type Fields = Map<String, Value>;
pub(crate) type Out = Result<Value, String>;

/// Every method here, by its name in `api_contract.json`. All are `Anyone`, as Python's
/// deny lists leave them, but `inspect_project_folder` (this PC only: it reads its disk)
/// and `rtc_signal` (only this PC's window answers a Remote View viewer).
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($path:path => $name:literal,)*) => {
            HashMap::from([$(($name, Method { run: |api, args| -> Answer { Box::pin($path(api, args)) }, reach: Reach::Anyone }),)*])
        };
    }
    let mut methods = table! {
        // Settings → Errors / Log: written in `api::reports`, never registered until now.
        reports::get_errors => "get_errors",
        reports::get_log => "get_log",
        reports::clear_errors => "clear_errors",
        reports::clear_log => "clear_log",
        reports::get_log_counts => "get_log_counts",
        uefn::launch_uefn => "launch_uefn",
        uefn::launch_uefn_project => "launch_uefn_project",
        uefn::close_uefn => "close_uefn",
        uefn::restart_uefn_project => "restart_uefn_project",
        list_generated_images => "list_generated_images",
        projects::list_recent_projects => "list_recent_projects",
        context::get_context_usage => "get_context_usage",
        context::reset_context => "reset_context",
        context::restore_context => "restore_context",
        context::get_session_files => "get_session_files",
        memory::get_chat_context_memory => "get_chat_context_memory",
        memory::clear_chat_context_summary => "clear_chat_context_summary",
        memory::team_keeper_status => "team_keeper_status",
        panels::plugin_panel_error => "plugin_panel_error",
        panels::report_plugin_panel => "report_plugin_panel",
        panels::pull_editor_log => "pull_editor_log",
        context::answer_late_question => "answer_late_question",
        remote::remote_status => "remote_status",
        remote::remote_set_enabled => "remote_set_enabled",
        remote::remote_sign_out_all => "remote_sign_out_all",
        rtc::direct_rtc_answer => "direct_rtc_answer",
        rtc::direct_rtc_connect => "direct_rtc_connect",
        calls::discord_list_bots => "discord_list_bots",
        calls::discord_list_channels => "discord_list_channels",
        calls::discord_list_members => "discord_list_members",
        calls::list_media_makers => "list_media_makers",
        calls::bridge_job_start => "bridge_job_start",
        calls::bridge_job_poll => "bridge_job_poll",
        calls::set_skill_pack_enabled => "set_skill_pack_enabled",
        calls::import_skill_pack => "import_skill_pack",
        calls::memory_report => "memory_report",
        tasks::list_tasks => "list_tasks",
        tasks::create_task => "create_task",
        tester::tester_list_devices => "tester_list_devices",
        tester::tester_list_tests => "tester_list_tests",
        tester::tester_simulate => "tester_simulate",
        tester::tester_scaffold => "tester_scaffold",
        tester::tester_run_tests => "tester_run_tests",
        tester::tester_results => "tester_results",
        tester::tester_create_chat => "tester_create_chat",
        projects::set_project_root => "set_project_root",
        projects::delete_recent_project => "delete_recent_project",
        memory::set_memory_settings => "set_memory_settings",
        crate::api::chats::move_chats_to_project => "move_chats_to_project",
        shell::open_appdata => "open_appdata",
        shell::open_custom_duckies_folder => "open_custom_duckies_folder",
        shell::open_skill_pack_folder => "open_skill_pack_folder",
        shell::open_uefn_plugins_folder => "open_uefn_plugins_folder",
        shell::open_mcp_plugins_folder => "open_mcp_plugins_folder",
        shell::open_project_path_in_explorer => "open_project_path_in_explorer",
        shell::open_download_page => "open_download_page",
        shell::open_asset_in_uefn => "open_asset_in_uefn",
        shell::get_project_info => "get_project_info",
        shell::set_import_drop_target => "set_import_drop_target",
        shell::read_import_drop_target => "read_import_drop_target",
        shell::starter_llm_onboard_pending => "starter_llm_onboard_pending",
        shell::open_project_file => "open_project_file",
        profiles::get_agent_profile_editor_catalog => "get_agent_profile_editor_catalog",
        calls::prompt_save_skill_pack_export => "prompt_save_skill_pack_export",
    };
    let inspect = Method { run: |api, args| -> Answer { Box::pin(projects::inspect_project_folder(api, args)) }, reach: Reach::ThisPc };
    methods.insert("inspect_project_folder", inspect);
    let signal = Method { run: |api, args| -> Answer { Box::pin(remote::rtc_signal(api, args)) }, reach: Reach::ThisPc };
    methods.insert("rtc_signal", signal);
    methods
}

/// `str(args[name] or "")`.
pub(crate) fn text(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `bool(args[name])`.
pub(crate) fn flag(args: &Fields, name: &str) -> bool {
    args.get(name).is_some_and(truthy)
}

/// The selected project in Settings (`uefn_project_root`), trimmed.
pub(crate) async fn project_root(api: &Api) -> String {
    match crate::api::settings::load(api).await {
        Ok(s) => s.fields.get("uefn_project_root").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string(),
        Err(_) => String::new(),
    }
}

/// `is_plugin_enabled(plugin_id)`: switched on in Settings and installed.
pub(crate) async fn plugin_on(api: &Api, plugin_id: &str) -> bool {
    let setting = crate::api::settings::load(api).await.ok().and_then(|s| s.fields.get("enabled_uefn_plugins").cloned());
    let (data, id) = (api.repos.data_dir().to_path_buf(), plugin_id.to_string());
    tokio::task::spawn_blocking(move || crate::skills::discovery::enabled_plugins(&data, setting.as_ref()).contains(&id)).await.unwrap_or(false)
}

/// A Rust tool's answer as JSON; its error text as Err.
pub(crate) async fn tool(name: &str, args: Value) -> Out {
    let result = crate::workflows::services::tool(name, args, Value::Null, std::time::Duration::from_secs(120)).await?;
    let said = match crate::workflows::services::tool_value(&result) {
        Value::String(text) => text,
        other => return Ok(other),
    };
    if result["isError"] == true {
        let prefix = format!("Error executing tool {name}: ");
        return Err(said.strip_prefix(&prefix).unwrap_or(&said).to_string());
    }
    serde_json::from_str(&said).map_err(|e| format!("{name}: {e}"))
}

/// `list_generated_images`: the index rows whose file is still there.
async fn list_generated_images(_api: Arc<Api>, _args: Fields) -> Out {
    let images = tokio::task::spawn_blocking(crate::files::generated_media::list).await.map_err(|e| e.to_string())?;
    Ok(json!({"ok": true, "images": images}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_method_is_in_the_contract() {
        for name in super::methods().keys() {
            assert!(crate::api::router::in_contract(name), "{name} is not in api_contract.json");
        }
    }
}
