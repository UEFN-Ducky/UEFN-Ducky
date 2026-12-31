"""Who moves each panel method to Rust, and that every method Rust serves has a parity test.

``OWNERS`` names, per defining module of ``PanelApi``, the step that ports its methods;
``BY_METHOD`` the methods of a module that another step owns. A new contract method
fails ``test_every_contract_method_has_an_owner`` until it is placed here.
"""

from __future__ import annotations

import inspect
import json
import re
from pathlib import Path

_HERE = Path(__file__).resolve().parent
_CONTRACT = _HERE.parents[1] / "frontend" / "ui_web" / "api_contract.json"
_RUST_METHODS = _HERE.parents[2] / "native_launcher" / "crates" / "server" / "src" / "rust_methods.txt"

STEPS = {
    "R2.2", "R2.3", "R2.4", "R2.6a", "R2.6b", "R2.6c", "R2.6d", "R2.6e", "R2.6f", "R2.6g", "R2.6h",
    "R2.7a", "R2.7b", "R2.7d", "R2.7e", "R2.7f", "R2.7g", "R2.7h", "R2.8",
    "R3.1c", "R3.1d", "R3.2", "R3.4", "R3.5", "R4.2", "R4.3", "R4.6",
    "R5.1", "R5.1b", "R5.2", "R5.2b", "R5.3", "R5.4", "R5.5", "R5.5b", "R5.6", "R5.6b",
    "R6.1", "R6.2", "R6.3", "R6.4", "R7.2", "R7.2c", "R7.3",
}

# The defining module (below ``frontend.ui_web.`` / ``backend.``) -> the step that ports it.
OWNERS = {
    "panel_api": "R2.8",
    "panel_api_settings": "R2.2",
    "panel_api_store": "R7.2",
    # The Python window's own calls go with it; the launcher's window crate covers them.
    "panel_api_window": "R7.3",
    "panel_chats.conversations": "R2.3",
    "panel_chats.folders": "R2.3",
    "panel_chats.groups": "R5.5b",
    "panel_chats.messages": "R2.3",
    "panel_chats.send": "R5.6b",
    "panel_chats.voice": "R6.4",
}


def _each(step: str, names: str) -> dict[str, str]:
    return dict.fromkeys(names.split(), step)


BY_METHOD = {
    # panel_api
    **_each("R5.6b", "set_visible_chats answer_late_question"),
    **_each("R6.3", "set_visible_terminals"),
    # The window's crash reload goes with the window; the listener status with the bridge's fetch.
    **_each("R7.3", "report_open_tabs get_restore_tabs"),
    # Rust's window-only focus calls (the launcher's pipe; not in the HTTP method list).
    **_each(
        "R7.3",
        "open_focus_window open_focus_window_at_point open_focus_window_group adopt_tab_into_this_focus_window raise_focus_window "
        "prepare_focus_window",
    ),
    **_each("R4.3", "get_listener_status restart_listener"),
    # panel_api_automations: the runner
    **_each(
        "R6.2",
        "run_workflow run_workflow_node stop_workflow test_workflow_node workflow_run_snapshot "
        "emit_workflow_trigger dismiss_workflow_run clear_workflow_runs set_workflow_run_here",
    ),
    # panel_api_project
    **_each("R2.7a", "is_verse_editor_enabled set_project_root load_verse_diagnostics_cache save_verse_file_cache"),
    **_each(
        "R2.7d",
        "list_workspace_roots replace_workspace list_file_history read_file_history_entry "
        "snapshot_file_history record_external_file_change",
    ),
    **_each("R2.7e", "start_verse_lsp stop_verse_lsp get_verse_lsp_status"),
    **_each("R2.7f", "scan_verse_diagnostics stop_verse_diagnostics_scan"),
    **_each(
        "R2.7g",
        "connect_verse_workflow disconnect_verse_workflow get_verse_workflow_status compile_verse_project push_verse_changes",
    ),
    **_each("R2.7h", "get_urc_status urc_commit urc_push"),
    **_each(
        "R3.2",
        "archive_changesets clear_changesets delete_changeset_entries get_changeset "
        "get_changeset_entry_contents list_changesets revert_changeset revert_changeset_entry",
    ),
    **_each(
        "R3.1c",
        "copy_project_entry create_project_file create_project_folder create_project_verse_file "
        "delete_project_entry move_project_entry rename_project_entry restore_trashed_entry import_external_entries "
        "file_drop_import",
    ),
    **_each("R3.1d", "write_project_file"),
    **_each("R3.4", "search_workspace search_query search_rebuild search_status"),
    **_each(
        "R4.6",
        "tester_create_chat tester_list_devices tester_list_tests tester_results tester_run_tests "
        "tester_scaffold tester_simulate open_asset_in_uefn close_uefn launch_uefn launch_uefn_project "
        "restart_uefn_project",
    ),
    **_each(
        "R2.8",
        "apply_ide test_ide get_ide_statuses deploy move_to_linux consume_pending_deep_links "
        "consume_pending_open_files copy_text import_sound_file ducky_link_call ducky_link_list ducky_link_open "
        "remote_deny_methods rtc_event rtc_reply rtc_signal direct_rtc_answer direct_rtc_connect "
        "remote_status remote_set_enabled remote_sign_out_all remote_pair_decide remote_devices_list "
        "remote_device_remove ducky_link_rtc_connect "
        "get_editor_workspace save_editor_workspace get_workspace_dock save_workspace_dock get_header_visibility "
        "save_header_visibility report_editor_state open_external_url open_path_in_explorer "
        "open_project_path_in_explorer pick_project_path",
    ),
    # panel_api_window: the app's own parts
    **_each(
        "R2.6f",
        "appdata_children appdata_clear appdata_clear_caches appdata_delete appdata_delete_project "
        "appdata_open appdata_overview appdata_projects appdata_sweep open_appdata",
    ),
    **_each(
        "R2.6h",
        "apply_auto_update_now apply_update cancel_update check_auto_update_now get_app_update_status "
        "get_auto_update_status get_update_progress report_update_ui launch_uninstall open_download_page run_network_test",
    ),
    **_each("R2.6a", "get_app_patch_notes get_install_info get_version get_whats_new mark_whats_new_seen"),
    **_each(
        "R2.6g",
        "crash_report_delete crash_report_send crash_reports report_ui_crash report_ui_error "
        "clear_errors get_errors clear_log get_log get_log_counts submit_feedback",
    ),
    **_each(
        "R6.3",
        "terminal_approve_command terminal_busy terminal_busy_many terminal_hold terminal_kill terminal_let_go "
        "terminal_list terminal_pending_commands terminal_read_output terminal_reject_command "
        "terminal_request_command terminal_resize terminal_spawn",
    ),
    **_each("R7.2", "store_action store_overview store_table_preview report_plugin_panel"),
    # panel_api_settings
    **_each(
        "R5.1",
        "add_gateway_account gateway_account_status gateway_account_usage list_gateway_accounts "
        "login_gateway_account logout_gateway_account remove_gateway_account rename_gateway_account "
        "reorder_gateway_accounts set_gateway_account set_gateway_account_key set_gateway_auto_switch "
        "get_models get_models_catalog set_model adopt_default_model test_key get_key_status has_any_api_key "
        "get_provider_usage get_gateway_usage get_chat_account set_chat_account "
        "plugin_llm_cancel plugin_llm_complete plugin_llm_poll plugin_llm_start",
    ),
    **_each("R5.1b", "set_conversation_thinking_effort"),
    **_each(
        "R5.3",
        "coding_agent_login coding_agent_login_cancel coding_agent_login_status coding_agent_login_submit "
        "coding_agent_logout detect_coding_agent_cli list_coding_agents set_conversation_coding_agent",
    ),
    **_each(
        "R5.4",
        "copy_plan create_plan create_plan_template create_task delete_plan delete_plan_template get_plan "
        "get_plan_template instantiate_plan_template list_plan_templates list_plans list_tasks plan_add_node "
        "plan_delete_node plan_update_node save_plan_as_template update_plan update_plan_template",
    ),
    **_each(
        "R3.5",
        "delete_memory_entry get_memory_entry get_memory_settings list_memory_entries save_memory_entry "
        "set_memory_settings create_skill_node create_skill_pack create_subskill delete_skill_pack "
        "delete_subskill draft_skill_pack draft_subskill export_skill_pack get_skill_info get_skill_pack_files "
        "get_skill_pack_graph import_skill_pack import_skill_pack_bytes open_skill_pack_folder "
        "prompt_save_skill_pack_export reset_skill_pack save_pack_manifest save_skill_layout save_skill_node "
        "save_subskill set_skill_pack_enabled",
    ),
    **_each("R5.2b", "clear_chat_context_summary compress_chat_context get_chat_context_memory "
                      "get_context_usage reset_context restore_context"),
    **_each(
        "R6.4",
        "sandbox_apps sandbox_call sandbox_delete sandbox_open_folder sandbox_relaunch sandbox_status "
        "sandbox_stop_program plugin_tts_poll plugin_tts_start plugin_tts_voices_poll plugin_tts_voices_start "
        "plugin_translate_batch_poll plugin_translate_batch_start",
    ),
    **_each("R2.6d", "get_ducky_usage usage_track"),
    **_each("R2.6e", "ducky_health_snapshot ducky_self_care_run copy_support_dump memory_report"),
    **_each("R7.2", "discord_list_bots discord_list_channels discord_list_members team_keeper_status"),
    **_each("R4.3", "pull_editor_log bridge_job_poll bridge_job_start"),
    # panel_api_store
    **_each(
        "R4.2",
        "create_mcp_server delete_mcp_server get_mcp_config set_mcp_config get_mcp_diagnostics "
        "get_mcp_server_connection save_mcp_server_connection get_mcp_server_tools get_mcp_tools_catalog "
        "list_mcp_servers set_mcp_server_enabled test_mcp_server",
    ),
    **_each("R2.6b", "duckyos_get_status duckyos_list_pcs duckyos_revoke_pc"),
    **_each("R2.6c", "duckyos_login duckyos_cancel_login duckyos_open_site"),
    **_each("R7.2c", "duckyos_store_catalog duckyos_store_download duckyos_store_versions"),
    # panel_chats.messages
    **_each("R2.7b", "load_tool_file_edits"),
}


def _module_key(module: str) -> str:
    for prefix in ("frontend.ui_web.", "backend."):
        if module.startswith(prefix):
            return module[len(prefix):]
    return module


def owner_table() -> dict[str, str]:
    """Each contract method -> its owner step ("" when nothing owns it). A method R7.3
    deleted from Python is R7.3's once Rust's method list has it."""
    from frontend.ui_web.panel_api import PanelApi

    rust = set(_RUST_METHODS.read_text(encoding="utf-8").split())
    table = {}
    for name in json.loads(_CONTRACT.read_text(encoding="utf-8")):
        func = getattr(PanelApi, name, None)
        if func is None:
            table[name] = BY_METHOD.get(name) or ("R7.3" if name in rust else "")
            continue
        table[name] = BY_METHOD.get(name) or OWNERS.get(_module_key(inspect.unwrap(func).__module__), "")
    return table


def test_every_contract_method_has_an_owner():
    table = owner_table()
    unowned = sorted(name for name, step in table.items() if not step)
    assert unowned == [], f"no owner step: {unowned}"
    assert set(table.values()) <= STEPS, sorted(set(table.values()) - STEPS)
    assert set(BY_METHOD) <= set(table), sorted(set(BY_METHOD) - set(table))


# Served with no parity test, on purpose: a run does something real that two backends can't
# both do in a test (update, launch, uninstall, sound, a site, a live agent or terminal), or
# the call goes unchanged to the plugin host or the desktop shell, whose own tests cover it.
_NO_PARITY_TEST = set(
    "apply_auto_update_now apply_update cancel_update launch_uninstall move_to_linux "
    "close_uefn launch_uefn_project restart_uefn_project restart_listener get_listener_status reload_uefn_plugin "
    "sandbox_apps sandbox_open_folder sandbox_relaunch sandbox_stop_program test_ide search_rebuild "
    "copy_support_dump save_chat_file import_skill_pack prompt_save_skill_pack_export "
    "voice_create_realtime_token voice_whisper_install voice_whisper_transcribe voice_win_stt_cancel voice_win_stt_poll "
    "voice_win_stt_prewarm voice_win_stt_start voice_win_stt_stop voice_win_tts_voices_start "
    "ducky_link_call ducky_link_list ducky_link_open ducky_link_rtc_connect ducky_sync_now duckyos_store_download "
    "compress_chat_context resend_last_user_message terminal_approve_command terminal_hold terminal_let_go set_visible_terminals "
    "coding_agent_login coding_agent_login_cancel coding_agent_login_status coding_agent_login_submit coding_agent_logout "
    "detect_coding_agent_cli ensure_starter_llm_gateways gateway_account_status gateway_account_usage get_gateway_usage "
    "get_models get_models_catalog login_gateway_account logout_gateway_account "
    "plugin_call plugin_llm_cancel plugin_llm_complete plugin_llm_poll plugin_llm_start plugin_tts_poll plugin_tts_start "
    "plugin_tts_voices_poll plugin_tts_voices_start plugin_translate_batch_poll plugin_translate_batch_start "
    "plugin_scope_activity plugin_scope_ask plugin_scope_break plugin_scope_choices plugin_scope_history plugin_scope_lock "
    "plugin_scope_mode plugin_scope_pull plugin_scope_push plugin_scope_resolve plugin_scope_restore plugin_scope_save_unsent "
    "plugin_scope_status plugin_scope_sync plugin_scope_unlock plugin_team_overview plugin_data_copy_to_space "
    "plugin_data_open_web list_plugin_references space_reset_settle "
    # Ducky's own window alone may call these: Python refuses, `browser_sites.rs` has their tests.
    "browser_site_ask browser_site_remove browser_sites_list "
    # The launcher's own call with a drop's real paths: `app_info_drop.rs` and test_api_update_file_drop.py.
    "file_drop_import "
    # Dims the real screen around another program's window: `tools/panel/ui.rs` has its tests.
    "window_spotlight_replay "
    # Glows around the real monitor, Rust's alone: `tools/panel/takeover.rs` has its tests.
    "screen_glow".split()
)
# ponytail: pure reads and checks that could have a parity test and have none yet; each
# owner's next parity file names its method here out.
_PARITY_TEST_OWED = set(
    "approve_workflow_node_code check_workflow_expression check_workflow_node_code dismiss_workflow_run "
    "workflow_run_snapshot".split()
)


def test_every_method_rust_serves_has_a_parity_test(rust):
    status, served = rust.request("/__rs/api/methods")
    assert status == 200
    tests = "".join(p.read_text(encoding="utf-8") for p in _HERE.glob("test_*.py") if p.name != Path(__file__).name)
    named = set(re.findall(r"[\"']([a-z][a-z0-9_]*)[\"']", tests)) | _NO_PARITY_TEST | _PARITY_TEST_OWED
    missing = sorted(name for name in served if name in owner_table() and name not in named)
    assert missing == [], f"Rust serves these with no parity test: {missing}"
