"""No panel method the UI port sends to Rust keeps a Python body: a twin can be answered by
the wrong backend or drift from Rust. ``ALLOWED`` holds the twins still waiting for their
deletion; it only shrinks."""

from __future__ import annotations

import re
from pathlib import Path

from frontend.ui_web.panel_api import PanelApi

_SERVER = Path(__file__).resolve().parents[3] / "native_launcher" / "crates" / "server" / "src"

ALLOWED = frozenset("""
add_gateway_account adopt_default_model adopt_local_chats answer_late_question appdata_children appdata_clear
appdata_clear_caches appdata_delete appdata_delete_project appdata_open appdata_overview appdata_projects appdata_sweep
apply_ducky_config apply_sidebar_layout bridge_job_poll
bridge_job_start cache_font cancel_agent chat_tool_view claim_tab
clear_chat_context_summary clear_errors clear_log
close_uefn coding_agent_login coding_agent_login_cancel coding_agent_login_status
coding_agent_login_submit coding_agent_logout compress_chat_context continue_interrupted copy_plan copy_support_dump
crash_report_delete crash_report_send crash_reports create_conversation create_folder
create_plan create_plan_template create_skill_node create_skill_pack create_subskill create_task
delete_conversation delete_custom_ducky delete_custom_verse_template delete_folder
delete_local_chats delete_memory_entry delete_plan delete_plan_template
delete_skill_pack delete_subskill detect_coding_agent_cli direct_rtc_answer direct_rtc_connect discord_list_bots
discord_list_channels discord_list_members draft_skill_pack draft_subskill
ducky_health_snapshot ducky_link_call ducky_link_list ducky_link_open ducky_self_care_run
ducky_sync_copy ducky_sync_forget ducky_sync_list ducky_sync_now duckyos_cancel_login duckyos_get_status duckyos_list_pcs
duckyos_login duckyos_open_site duckyos_revoke_pc duckyos_store_catalog duckyos_store_download duckyos_store_versions
ensure_starter_llm_gateways exit_all export_skill_pack finish_first_run_setup focus_tab
gateway_account_status gateway_account_usage get_chat_account get_chat_context_memory
get_context_usage get_conversation_skills get_custom_verse_template get_ducky_usage get_editor_workspace get_errors
get_gateway_usage get_install_info get_key_status get_listener_status get_log get_log_counts
get_memory_entry
get_models get_models_catalog get_plan get_plan_template get_provider_usage get_restore_tabs
get_session_files get_sidebar_only_saved_bounds get_skill_info get_skill_pack_files get_skill_pack_graph
get_tab_owner get_uefn_plugin_allowed_models get_uefn_plugin_contributions get_uefn_plugin_secret_labels
get_uefn_plugin_secret_status get_version get_workspace_dock group_add_member
group_check_lane group_create group_find_or_create group_get_lanes group_invite group_lane_authorities group_members
group_remove group_seat_profile group_set_leader group_set_member_lane group_set_member_model group_stop has_any_api_key
held_for_model import_skill_pack import_skill_pack_bytes import_sound_file install_uefn_plugin_bytes
instantiate_plan_template launch_uefn launch_uefn_project
list_all_conversations list_coding_agents list_conversations list_conversations_for_file list_custom_verse_templates
list_ducky_catalog list_folders list_gateway_accounts list_local_chats
list_memory_entries list_plan_templates list_plans list_running_agents
list_tasks list_uefn_plugins list_window_views live_overview live_team_invite live_team_join live_team_leave
load_messages load_tool_file_edits load_tool_result login_gateway_account logout_gateway_account
memory_report move_chats_to_project move_conversation notify_activity
open_appdata open_custom_duckies_folder open_external_url
open_path_in_explorer open_project_path_in_explorer open_skill_pack_folder open_uefn_plugins_folder plan_add_node
plan_delete_node plan_update_node plugin_cache_clear plugin_cache_get plugin_cache_set plugin_call plugin_data
plugin_data_copy_to_space plugin_data_open_web plugin_live_hold plugin_live_holds plugin_live_join plugin_live_leave
plugin_live_member_states plugin_live_send plugin_live_set_my_state plugin_live_share plugin_live_shared
plugin_live_status plugin_llm_cancel plugin_llm_complete plugin_llm_poll plugin_llm_start plugin_panel_error
plugin_prefs_get_all plugin_prefs_set plugin_scope_activity plugin_scope_ask plugin_scope_break plugin_scope_choices
plugin_scope_drop plugin_scope_history plugin_scope_lock plugin_scope_mode plugin_scope_pull plugin_scope_push
plugin_scope_resolve plugin_scope_restore plugin_scope_retry plugin_scope_save_unsent plugin_scope_set
plugin_scope_set_all plugin_scope_status plugin_scope_sync plugin_scope_unlock plugin_team_overview
plugin_translate_batch_poll plugin_translate_batch_start plugin_tts_poll plugin_tts_start plugin_tts_voices_poll
plugin_tts_voices_start post_team_message pull_editor_log reload_uefn_plugin remote_deny_methods
remove_gateway_account
rename_conversation rename_folder rename_gateway_account reorder_gateway_accounts
report_editor_state report_open_tabs report_plugin_panel report_ui_crash report_ui_error
report_ui_perf resend_last_user_message reset_context reset_skill_pack restart_listener
restart_uefn_project restore_context
rewind_to_message rtc_event rtc_reply run_held_messages sandbox_apps sandbox_call sandbox_delete
sandbox_open_folder sandbox_relaunch sandbox_status sandbox_stop_program
save_chat_file save_custom_verse_template
save_editor_workspace save_first_run_progress save_memory_entry
save_pack_manifest save_plan_as_template save_skill_layout save_skill_node save_subskill save_workspace_dock search_query
search_rebuild search_status send_message set_chat_account
set_conversation_coding_agent set_conversation_ducky_style set_conversation_skill_selection set_conversation_skills
set_conversation_thinking_effort set_default_enabled_skills set_default_skill_selection set_gateway_account
set_gateway_account_key set_gateway_auto_switch
set_model set_muted set_sidebar_only_layout set_skill_pack_enabled set_uefn_plugin_enabled set_visible_chats
set_visible_terminals space_reset_settle starter_llm_onboard_pending starter_setup_status steer_message
submit_feedback team_keeper_status terminal_approve_command terminal_busy
terminal_busy_many terminal_hold terminal_kill terminal_let_go terminal_list terminal_pending_commands
terminal_read_output terminal_reject_command terminal_request_command terminal_resize terminal_spawn
ui_rpc_ack ui_rpc_active ui_rpc_claim ui_rpc_pending_questions ui_rpc_respond
uninstall_uefn_plugin update_plan update_plan_template
upload_custom_ducky usage_track voice_create_realtime_token voice_summarize_reply voice_transcribe_audio
voice_whisper_install voice_whisper_installed voice_whisper_transcribe voice_win_tts_poll voice_win_tts_start
voice_win_tts_voices_start wait_for_agent_idle window_spotlight_replay window_text_focus
""".split())


def rust_routed() -> set[str]:
    """`rust_methods.txt` plus every `"/__panel_api/<name>"` the UI port's `lib.rs` names."""
    names = {line.strip() for line in (_SERVER / "rust_methods.txt").read_text(encoding="utf-8").splitlines() if line.strip()}
    return names | set(re.findall(r'"/__panel_api/([A-Za-z0-9_]+)"', (_SERVER / "lib.rs").read_text(encoding="utf-8")))


def python_twins(routed: set[str], panel: type, allowed: frozenset[str]) -> list[str]:
    return sorted(name for name in routed & {n for n in dir(panel) if not n.startswith("_")} if name not in allowed)


def test_no_rust_routed_method_keeps_a_python_body() -> None:
    twins = python_twins(rust_routed(), PanelApi, ALLOWED)
    assert not twins, f"Rust serves these, delete their Python PanelApi bodies: {twins}"


def test_a_new_twin_is_caught() -> None:
    class Panel:
        def list_folders(self) -> None: ...

    assert python_twins({"list_folders", "x"}, Panel, frozenset()) == ["list_folders"]
    assert python_twins({"list_folders"}, Panel, frozenset({"list_folders"})) == []
