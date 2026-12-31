"""Every panel method Rust serves has a parity test. That each method of the contract is served
at all is test_no_orphan_methods.py's."""

from __future__ import annotations

import json
import re
from pathlib import Path

_HERE = Path(__file__).resolve().parent
_CONTRACT = _HERE.parents[1] / "frontend" / "ui_web" / "api_contract.json"
_RUST_METHODS = _HERE.parents[2] / "native_launcher" / "crates" / "server" / "src" / "rust_methods.txt"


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
    contract = json.loads(_CONTRACT.read_text(encoding="utf-8"))
    missing = sorted(name for name in served if name in contract and name not in named)
    assert missing == [], f"Rust serves these with no parity test: {missing}"
