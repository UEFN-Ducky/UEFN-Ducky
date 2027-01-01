//! How long an MCP tool call may run before the agent hears why, as
//! `backend/bridge/call_limits.py` says (the numbers and their reasons live there).
//!
//! While calls pass through to Python, Python's own deadline answers first; this side
//! answers [`BACKSTOP_S`] later, with the same words, only when that answer never came.

use serde_json::Value;

pub const QUICK_TOOLS: &[&str] = &["ducky_get_tools", "ducky_find_tools", "skill_search", "skill_read_subskill"];
pub const QUICK_TOOL_LIMIT_S: f64 = 60.0;
pub const QUICK_READS: &[&str] = &[
    "ducky_get_plan", "ducky_health", "ducky_get_status", "ducky_agent_list", "ducky_agent_transcript",
    "ducky_agent_inbox", "ducky_list_chats", "ducky_read_chat", "ducky_terminal_read_output",
    "ducky_terminal_list", "ducky_get_errors", "workspace_read_file", "workspace_read_files",
    "workspace_search", "workspace_find", "workspace_file_outline", "workspace_list_dir", "workspace_tree",
    "workspace_git", "project_memory_list", "project_memory_get", "uefn_popups", "uefn_window_list",
];
pub const QUICK_READ_LIMIT_S: f64 = 30.0;
/// Every tool with no limit of its own that does not wait by design, called directly or through
/// `ducky_call_tool` (`call_limits.PLUGIN_CALL_LIMIT_S`).
pub const PLUGIN_CALL_LIMIT_S: f64 = 900.0;
pub const EPIC_HEAVY_LIMIT_S: f64 = 300.0;
/// A whole Verse build or push call (`call_limits.VERSE_CALL_LIMIT_S`): the tool answers
/// first (`verse.rs` `COMPILE_WHOLE`); this stops one that never does. With no limit 7
/// builds ran past 5 min on Dec 11 2026.
pub const VERSE_CALL_LIMIT_S: f64 = 240.0;
const VERSE_BUILD_TOOLS: &[&str] = &["workspace_compile_verse", "workspace_push_verse_changes"];
/// Saving one file (`call_limits.FILE_WRITE_LIMIT_S`): two writes and an edit had no limit and
/// ran past 5 and 20 min on Dec 31 2026.
pub const FILE_WRITE_LIMIT_S: f64 = 120.0;
pub const FILE_WRITES: &[&str] = &["workspace_write_file", "workspace_edit_file", "workspace_multi_edit", "workspace_replace_lines"];
/// Opening UEFN (`call_limits.UEFN_START_LIMIT_S`): 5 of these calls ran past 20 min on Dec 30
/// and 31 2026, with no word on what UEFN was showing.
pub const UEFN_START_LIMIT_S: f64 = 1200.0;
pub const UEFN_STARTS: &[&str] = &["ducky_restart_uefn", "ducky_launch_uefn"];
/// A web search (`call_limits.WEB_SEARCH_LIMIT_S`): it answers first with what it has
/// (`tools_web::lookup`'s `SEARCH_TIME`).
pub const WEB_SEARCH_LIMIT_S: f64 = 120.0;
/// Seating or starting chats (`call_limits.TEAM_START_LIMIT_S`): the work goes on past it
/// (`agent::teams::tools`), so a team is never left half built.
pub const TEAM_START_LIMIT_S: f64 = 300.0;
pub const TEAM_STARTS: &[&str] = &["ducky_swarm_create", "ducky_recycle_member", "ducky_send_chat_message", "ducky_spawn_chat"];
pub const EPIC_BACKSTOP_EXTRA_S: f64 = 150.0;
pub const EDITOR_HEAVY_TOOLS: &[&str] = &["import_asset", "execute_python", "take_high_res_screenshot"];
pub const WAITS_BY_DESIGN: &[&str] = &[
    "ducky_ask_user", "ducky_terminal_run", "sandbox_run", "run_workflow", "run_workflow_node",
    "ducky_wait_uefn_ready", "uefn_wait_window", "uefn_logs_wait", "fortnite_client_wait", "playtester_wait",
    "sandbox_image_build", "sandbox_stack_up", "sandbox_kube_apply", "sandbox_k8s_start", "sandbox_k8s_load",
    "sandbox_k8s", "sandbox_models",
    // The person's feedback card (`tools::panel::feedback_card`), and Claude Code's Allow card.
    "ducky_feedback_card", "ducky_permission_prompt",
    // They wait for the person's yes (`tools::panel::ask_first`).
    "gmail_send", "gmail_draft_send", "gmail_reply", "gmail_forward", "gmail_trash", "gdrive_trash", "gdrive_share",
    // And for their OK before their screen or mouse is taken (`tools::panel::takeover`).
    "ducky_ui_show", "ducky_walkthrough_run", "tour_workflow", "show_workflow", "uefn_window_click", "uefn_window_key",
    "uefn_popup_press", "dismiss_uefn_modal", "ducky_app_popup_press", "fortnite_client_move", "ducky_app_popups",
];
const WAITING_READS: &[&str] = &["sandbox_output", "ducky_terminal_read_output"];
pub const WAIT_LIMIT_S: f64 = crate::terminals::wait::LONGEST_S + 60.0;
/// How much later than Python this side gives up on a passed-through call.
pub const BACKSTOP_S: f64 = 5.0;

/// The tool a call runs: `ducky_call_tool(name=...)` counts as `name`
/// (`backend.agent.toolsets.effective_tool_name`).
pub fn inner_name<'a>(name: &'a str, arguments: &'a Value) -> &'a str {
    if name == "ducky_call_tool" {
        if let Some(inner) = arguments.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
            return inner;
        }
    }
    name
}

/// Seconds a call of the tool `inner` may take, called directly or through `ducky_call_tool`;
/// None = no limit (it waits by design). Time the person takes to answer a card does not count
/// (`bridge::stuck_watch::while_the_person_decides`).
/// `unreal_editor`: the last Epic port probe found Unreal Editor, not UEFN.
pub fn call_limit(inner: &str, unreal_editor: bool) -> Option<f64> {
    if QUICK_READS.contains(&inner) {
        return Some(QUICK_READ_LIMIT_S);
    }
    if QUICK_TOOLS.contains(&inner) {
        return Some(QUICK_TOOL_LIMIT_S);
    }
    if EDITOR_HEAVY_TOOLS.contains(&inner) {
        return Some(EPIC_HEAVY_LIMIT_S);
    }
    if VERSE_BUILD_TOOLS.contains(&inner) {
        return Some(VERSE_CALL_LIMIT_S);
    }
    if FILE_WRITES.contains(&inner) {
        return Some(FILE_WRITE_LIMIT_S);
    }
    if UEFN_STARTS.contains(&inner) {
        return Some(UEFN_START_LIMIT_S);
    }
    if TEAM_STARTS.contains(&inner) {
        return Some(TEAM_START_LIMIT_S);
    }
    if inner == "web_search" {
        return Some(WEB_SEARCH_LIMIT_S);
    }
    if inner.starts_with("unreal__") {
        return (!unreal_editor).then_some(EPIC_HEAVY_LIMIT_S + EPIC_BACKSTOP_EXTRA_S);
    }
    (!WAITS_BY_DESIGN.contains(&inner)).then_some(PLUGIN_CALL_LIMIT_S)
}

/// A read that was asked to wait (`wait_for`): its own `timeout_s` ends it, half an hour at most.
pub fn waits_for(inner: &str, arguments: &Value) -> bool {
    // ducky_call_tool(name, arguments)
    let args = if arguments["name"] == inner && arguments["arguments"].is_object() { &arguments["arguments"] } else { arguments };
    WAITING_READS.contains(&inner) && args["wait_for"].as_str().is_some_and(|what| !what.trim().is_empty())
}

/// [`call_limit`] of this call: a read that waits gets the longest wait and a minute more.
pub fn call_limit_of(inner: &str, arguments: &Value) -> Option<f64> {
    if waits_for(inner, arguments) { Some(WAIT_LIMIT_S) } else { call_limit(inner, false) }
}

/// `call_limits._no_answer`'s words.
pub fn no_answer_message(op: &str, limit: f64) -> String {
    format!(
        "{op} did not answer in {limit:.0} s: its work may go on. Call uefn_popups first. Then Check the result: \
         only if it did not happen, retry it ONCE; after a second miss use the Ducky fallback tool."
    )
}

/// `call_limits.canvas_billed_no_answer_message`: never suggests retrying a billed Canvas run.
pub fn canvas_billed_no_answer_message(op: &str, limit: f64) -> String {
    format!(
        "{op} did not answer in {limit:.0} s: Canvas generation continues in UEFN and may already be billed. \
         Call uefn_popups first (a sign-in or terms dialog may be waiting). Do NOT rerun the Card while it is \
         still running — check it with Canvas ListCards or GetItemResult instead."
    )
}

/// A call whose work runs in the editor, which goes on after nobody waits for it.
pub fn drives_the_editor(inner: &str) -> bool {
    EDITOR_HEAVY_TOOLS.contains(&inner) || inner.starts_with("unreal__")
}

/// What the agent hears when a call is stopped at its limit (`call_limits.timed_out_message`).
/// [`super::stall::timed_out_message`] also finds out what holds an editor call.
pub fn timed_out_message(inner: &str, limit: f64) -> String {
    if drives_the_editor(inner) {
        return no_answer_message(inner, limit);
    }
    if FILE_WRITES.contains(&inner) {
        return format!(
            "{inner} did not answer within {limit:.0} s: the file may still be saved. Read it first, and send the \
             change again only if it is not there."
        );
    }
    if UEFN_STARTS.contains(&inner) {
        return format!(
            "{inner} did not answer within {limit:.0} s: UEFN may still be opening. Call uefn_popups, then \
             ducky_wait_uefn_ready. Do not start it again while its window is there."
        );
    }
    if TEAM_STARTS.contains(&inner) {
        return format!(
            "{inner} did not answer within {limit:.0} s: the chats may still be starting. Look with \
             ducky_agent_list before you send it again, or they start twice."
        );
    }
    format!(
        "{inner} did not answer within {limit:.0} s and was stopped. If this chat asked the person a question, \
         tools wait for that answer first. Otherwise call it once more; if it stops again, carry on without it \
         and tell the person."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The limit of `tool` run through `ducky_call_tool`.
    fn wrapped(tool: &str) -> Option<f64> {
        call_limit(inner_name("ducky_call_tool", &json!({"name": tool, "arguments": {}})), false)
    }

    #[test]
    fn limits_follow_python() {
        assert_eq!(call_limit("workspace_read_file", false), Some(30.0));
        assert_eq!(call_limit("uefn_popups", false), Some(30.0));
        assert_eq!(call_limit("skill_search", false), Some(60.0));
        assert_eq!(call_limit("web_search", false), Some(120.0));
        assert_eq!(call_limit("execute_python", false), Some(300.0));
        assert_eq!(call_limit("workspace_compile_verse", false), Some(240.0));
        assert_eq!(wrapped("workspace_push_verse_changes"), Some(240.0));
        assert_eq!(call_limit("unreal__call_tool", false), Some(450.0));
        assert_eq!(call_limit("unreal__call_tool", true), None);
        assert_eq!((wrapped("blender_render"), call_limit("blender_render", false)), (Some(900.0), Some(900.0)));
        assert_eq!((wrapped("ducky_ask_user"), call_limit("ducky_ask_user", false)), (None, None));
        assert!(timed_out_message("workspace_find", 30.0).starts_with("workspace_find did not answer within 30 s"));
        assert!(timed_out_message("unreal__call_tool", 450.0).contains("Call uefn_popups first"));
        let billed = canvas_billed_no_answer_message("unreal__call_tool", 300.0);
        assert!(billed.contains("Do NOT rerun") && billed.contains("ListCards") && billed.contains("GetItemResult"));
    }

    #[test]
    fn a_file_write_a_uefn_start_and_a_team_start_end_with_the_next_step() {
        for tool in FILE_WRITES {
            assert_eq!(call_limit(tool, false), Some(120.0), "{tool}");
            assert!(timed_out_message(tool, 120.0).contains("Read it first"), "never: write it again blindly");
        }
        for tool in UEFN_STARTS {
            assert_eq!(call_limit(tool, false), Some(1200.0), "{tool}");
            assert!(timed_out_message(tool, 1200.0).contains("uefn_popups"), "{tool}");
        }
        for tool in TEAM_STARTS {
            assert_eq!(call_limit(tool, false), Some(300.0), "{tool}");
            assert!(timed_out_message(tool, 300.0).contains("ducky_agent_list before you send it again"), "{tool}");
        }
    }

    #[test]
    fn every_tool_ends_by_itself_or_waits_by_design() {
        let own = crate::tools::offered().into_iter().filter_map(|row| row["name"].as_str().map(str::to_string));
        let names: Vec<String> = own.chain(crate::tools::uefn_tools().into_keys().map(str::to_string)).collect();
        assert!(names.len() > 100, "the lists were read: {}", names.len());
        for tool in &names {
            assert_eq!(call_limit(tool, false).is_none(), WAITS_BY_DESIGN.contains(&tool.as_str()), "{tool}");
            // Called directly (Claude Code) and through ducky_call_tool (Codex): one limit.
            assert_eq!(wrapped(tool), call_limit(tool, false), "{tool}");
        }
        // A sandbox tool that may take longer than the limit of all others waits by design.
        for tool in crate::mcp::catalog::SANDBOX_TOOLS.iter().filter(|t| t.timeout_s as f64 > PLUGIN_CALL_LIMIT_S) {
            assert!(WAITS_BY_DESIGN.contains(&tool.name), "{} may take {} s", tool.name, tool.timeout_s);
        }
    }

    #[test]
    fn a_read_that_waits_is_not_cut_like_a_quick_one() {
        let read = "ducky_terminal_read_output";
        assert_eq!(call_limit_of(read, &json!({"session_id": "a"})), Some(30.0));
        assert_eq!(call_limit_of(read, &json!({"session_id": "a", "wait_for": " "})), Some(30.0));
        assert_eq!(call_limit_of(read, &json!({"session_id": "a", "wait_for": "end"})), Some(1860.0));
        let called = json!({"name": "sandbox_output", "arguments": {"wait_for": "port:5173"}});
        assert_eq!(call_limit_of(inner_name("ducky_call_tool", &called), &called), Some(1860.0));
        assert_eq!(call_limit_of("workspace_read_file", &json!({"wait_for": "end"})), Some(30.0));
    }

    #[test]
    fn a_long_sandbox_build_waits_by_design() {
        for tool in ["sandbox_image_build", "sandbox_stack_up", "sandbox_kube_apply", "sandbox_k8s_start", "sandbox_k8s_load", "sandbox_k8s", "sandbox_models"] {
            assert_eq!(wrapped(tool), None, "{tool}");
        }
    }

    #[test]
    fn a_service_job_or_stats_read_keeps_a_limit_and_says_retry_once() {
        // Jobs answer within seconds and are read back with sandbox_job_status, so none waits by design.
        for tool in ["sandbox_service_action", "sandbox_container_create", "sandbox_project_preview", "sandbox_job_cancel", "sandbox_events", "sandbox_stats", "sandbox_limits"] {
            assert_eq!(wrapped(tool), Some(PLUGIN_CALL_LIMIT_S), "{tool}");
        }
        // An interrupted log read hears it was stopped and may retry once.
        let said = timed_out_message("sandbox_events", PLUGIN_CALL_LIMIT_S);
        assert!(said.starts_with("sandbox_events did not answer within 900 s") && said.contains("call it once more"), "{said}");
    }

    // ponytail: lives here, not in bridge::stuck_watch, because that file is another lane's.
    #[test]
    fn an_image_build_is_not_reported_stuck() {
        let (_, _, counts) = crate::bridge::stuck_watch::stuck_row("sandbox_image_build", 1200.0, &json!({"conv_id": "c"}));
        assert!(!counts, "an image build waits by design");
    }
}
