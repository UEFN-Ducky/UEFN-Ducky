"""The app API Store plugins import from: one stable name per function, class or module.
Plugins write ``from backend.plugin_api import reply_etag``; the app may move or delete the
module behind a name as long as this table still points at it. Names load on first use, so
importing this module pulls in nothing (some targets are platform-only).

An entry ``name: (module, attr)`` re-exports ``module.attr``; ``attr`` None re-exports the module.

Deprecated: the names starting with ``_`` (``_gateway``, ``_cache_put``, …) are private helpers
that plugins came to import. They stay so those plugins keep working, but no new one is added
(``backend/test_plugin_api_names.py`` fails on it): give the helper a public name here instead,
and move plugins onto it.
"""

from __future__ import annotations

import importlib
from typing import Any

_NAMES: dict[str, tuple[str, str | None]] = {
    # backend.agent
    "agent": ("backend.agent", None),
    # backend.agent.a2a_format
    "wrap_untrusted": ("backend.agent.a2a_format", "wrap_untrusted"),
    # backend.agent.accounts
    "account_key": ("backend.agent.accounts", "account_key"),
    "accounts": ("backend.agent.accounts", None),
    "list_accounts": ("backend.agent.accounts", "list_accounts"),
    "mark_exhausted": ("backend.agent.accounts", "mark_exhausted"),
    "share_config": ("backend.agent.accounts", "share_config"),
    # backend.agent.coding_agents
    "detect_all": ("backend.agent.coding_agents", "detect_all"),
    # backend.agent.coding_agents.base
    "CodingAgentCapabilities": ("backend.agent.coding_agents.base", "CodingAgentCapabilities"),
    "CodingAgentInfo": ("backend.agent.coding_agents.base", "CodingAgentInfo"),
    "CodingAgentLaunchResult": ("backend.agent.coding_agents.base", "CodingAgentLaunchResult"),
    "base": ("backend.agent.coding_agents.base", None),
    "get_adapter": ("backend.agent.coding_agents.base", "get_adapter"),
    "invalidate_detect_cache": ("backend.agent.coding_agents.base", "invalidate_detect_cache"),
    "kick_detect_refresh": ("backend.agent.coding_agents.base", "kick_detect_refresh"),
    "listed_external_coding_agents": ("backend.agent.coding_agents.base", "listed_external_coding_agents"),
    "normalize_coding_agent": ("backend.agent.coding_agents.base", "normalize_coding_agent"),
    "which_cli": ("backend.agent.coding_agents.base", "which_cli"),
    # backend.agent.coding_agents.cli_shared
    "cli_shared": ("backend.agent.coding_agents.cli_shared", None),
    "exit_detail": ("backend.agent.coding_agents.cli_shared", "exit_detail"),
    "finalize_cli_turn": ("backend.agent.coding_agents.cli_shared", "finalize_cli_turn"),
    "truncate_tool_result": ("backend.agent.coding_agents.cli_shared", "truncate_tool_result"),
    # backend.agent.coding_agents.core_tools
    "CORE_TOOLS": ("backend.agent.coding_agents.core_tools", "CORE_TOOLS"),
    # backend.agent.coding_agents.mcp_inject
    "coding_agents_tmp_dir": ("backend.agent.coding_agents.mcp_inject", "coding_agents_tmp_dir"),
    "write_prompt_file": ("backend.agent.coding_agents.mcp_inject", "write_prompt_file"),
    # backend.agent.coding_agents.proc_exec
    "ProcResult": ("backend.agent.coding_agents.proc_exec", "ProcResult"),
    "proc_exec": ("backend.agent.coding_agents.proc_exec", None),
    "register_process": ("backend.agent.coding_agents.proc_exec", "register_process"),
    "run_streaming_process": ("backend.agent.coding_agents.proc_exec", "run_streaming_process"),
    "unregister_process": ("backend.agent.coding_agents.proc_exec", "unregister_process"),
    # backend.agent.coding_agents.readiness
    "readiness": ("backend.agent.coding_agents.readiness", None),
    # backend.agent.coding_agents.settings_helpers
    "coding_agent_cfg": ("backend.agent.coding_agents.settings_helpers", "coding_agent_cfg"),
    # backend.agent.context_memory
    "epoch_num_ctx": ("backend.agent.context_memory", "epoch_num_ctx"),
    # backend.agent.hammer_guard
    "current_conversation": ("backend.agent.hammer_guard", "current_conversation"),
    # backend.agent.model_fetch
    "ModelInfo": ("backend.agent.model_fetch", "ModelInfo"),
    "_PricingRow": ("backend.agent.model_fetch", "_PricingRow"),
    "_cache_provider_models": ("backend.agent.model_fetch", "_cache_provider_models"),
    "_cache_put": ("backend.agent.model_fetch", "_cache_put"),
    "_float_from_record": ("backend.agent.model_fetch", "_float_from_record"),
    "_int_from_record": ("backend.agent.model_fetch", "_int_from_record"),
    "_merge_prices": ("backend.agent.model_fetch", "_merge_prices"),
    "_parse_price_cell": ("backend.agent.model_fetch", "_parse_price_cell"),
    "_per_million_from_token_rate": ("backend.agent.model_fetch", "_per_million_from_token_rate"),
    "clear_model_cache": ("backend.agent.model_fetch", "clear_model_cache"),
    "fetch_models": ("backend.agent.model_fetch", "fetch_models"),
    "get_model_info": ("backend.agent.model_fetch", "get_model_info"),
    # backend.agent.model_pricing
    "infer_provider": ("backend.agent.model_pricing", "infer_provider"),
    # backend.agent.multimodal_content
    "build_anthropic_user_content": ("backend.agent.multimodal_content", "build_anthropic_user_content"),
    "build_gemini_user_parts": ("backend.agent.multimodal_content", "build_gemini_user_parts"),
    "build_openai_user_content": ("backend.agent.multimodal_content", "build_openai_user_content"),
    # backend.agent.prompt_cache
    "PromptCachePayload": ("backend.agent.prompt_cache", "PromptCachePayload"),
    # backend.agent.providers
    "_QUOTA_RE": ("backend.agent.providers", "_QUOTA_RE"),
    "gateway_providers": ("backend.agent.providers", "gateway_providers"),
    # backend.agent.providers.base
    "ProviderMessage": ("backend.agent.providers.base", "ProviderMessage"),
    "StreamEvent": ("backend.agent.providers.base", "StreamEvent"),
    "StreamEventKind": ("backend.agent.providers.base", "StreamEventKind"),
    "ToolCallRequest": ("backend.agent.providers.base", "ToolCallRequest"),
    # backend.agent.providers.cache_utils
    "anthropic_messages_with_cache": ("backend.agent.providers.cache_utils", "anthropic_messages_with_cache"),
    "anthropic_system_blocks": ("backend.agent.providers.cache_utils", "anthropic_system_blocks"),
    "anthropic_tools_with_cache": ("backend.agent.providers.cache_utils", "anthropic_tools_with_cache"),
    "openai_system_messages": ("backend.agent.providers.cache_utils", "openai_system_messages"),
    "parse_anthropic_usage": ("backend.agent.providers.cache_utils", "parse_anthropic_usage"),
    "parse_gemini_usage": ("backend.agent.providers.cache_utils", "parse_gemini_usage"),
    "parse_openai_usage": ("backend.agent.providers.cache_utils", "parse_openai_usage"),
    # backend.agent.providers.thinking
    "ThinkSplitter": ("backend.agent.providers.thinking", "ThinkSplitter"),
    "reasoning_from_delta": ("backend.agent.providers.thinking", "reasoning_from_delta"),
    # backend.agent.providers.wait_status
    "clamp_percent": ("backend.agent.providers.wait_status", "clamp_percent"),
    "format_wait_status": ("backend.agent.providers.wait_status", "format_wait_status"),
    # backend.agent.run_context
    "current_mode": ("backend.agent.run_context", "current_mode"),
    # backend.agent.secrets
    "clear_key": ("backend.agent.secrets", "clear_key"),
    "get_key": ("backend.agent.secrets", "get_key"),
    "get_key_fresh": ("backend.agent.secrets", "get_key_fresh"),
    "has_key": ("backend.agent.secrets", "has_key"),
    "load_keys": ("backend.agent.secrets", "load_keys"),
    "protect_bytes": ("backend.agent.secrets", "protect_bytes"),
    "secrets": ("backend.agent.secrets", None),
    "set_key": ("backend.agent.secrets", "set_key"),
    "unprotect_bytes": ("backend.agent.secrets", "unprotect_bytes"),
    # backend.agent.thinking_effort
    "ensure_thinking_menu": ("backend.agent.thinking_effort", "ensure_thinking_menu"),
    "normalize_thinking_effort": ("backend.agent.thinking_effort", "normalize_thinking_effort"),
    # backend.agent.video.encoder
    "pick_encoder": ("backend.agent.video.encoder", "pick_encoder"),
    # backend.agent.video.ffmpeg_install
    "binaries": ("backend.agent.video.ffmpeg_install", "binaries"),
    "ensure_installed": ("backend.agent.video.ffmpeg_install", "ensure_installed"),
    "ffmpeg_install": ("backend.agent.video.ffmpeg_install", None),
    "start_install": ("backend.agent.video.ffmpeg_install", "start_install"),
    "status": ("backend.agent.video.ffmpeg_install", "status"),
    # backend.automations.bundles
    "bundles": ("backend.automations.bundles", None),
    "clean_bundle": ("backend.automations.bundles", "clean_bundle"),
    # backend.automations.catalog
    "catalog": ("backend.automations.catalog", None),
    # backend.automations.expr
    "compile_expr": ("backend.automations.expr", "compile_expr"),
    "evaluate": ("backend.automations.expr", "evaluate"),
    # backend.automations.llm_complete
    "complete_prompt": ("backend.automations.llm_complete", "complete_prompt"),
    # backend.automations.media
    "_gateway": ("backend.automations.media", "_gateway"),
    "gateway_image_nodes": ("backend.automations.media", "gateway_image_nodes"),
    "node_fn": ("backend.automations.media", "node_fn"),
    # backend.automations.owned
    "archive_before_adopt": ("backend.automations.owned", "archive_before_adopt"),
    "owned": ("backend.automations.owned", None),
    # backend.automations.pins
    "pins": ("backend.automations.pins", None),
    # backend.automations.runner
    "run_workflow": ("backend.automations.runner", "run_workflow"),
    # backend.automations.scheduler
    "scheduler": ("backend.automations.scheduler", None),
    # backend.automations.shared
    "shared": ("backend.automations.shared", None),
    # backend.automations.store
    "list_workflows": ("backend.automations.store", "list_workflows"),
    "save_workflow": ("backend.automations.store", "save_workflow"),
    "store": ("backend.automations.store", None),
    # backend.automations.templates
    "bundle_of": ("backend.automations.templates", "bundle_of"),
    "find_template": ("backend.automations.templates", "find_template"),
    # backend.automations.versions
    "versions": ("backend.automations.versions", None),
    # backend.bridge
    "listener_get_health": ("backend.bridge", "listener_get_health"),
    "post_command_to_listener": ("backend.bridge", "post_command_to_listener"),
    "resolve_workspace_path": ("backend.bridge", "resolve_workspace_path"),
    # backend.bridge.shared_mcp
    "_calling_mode": ("backend.bridge.shared_mcp", "_calling_mode"),
    "shared_mcp": ("backend.bridge.shared_mcp", None),
    # backend.mcp_plugins.client_pool
    "get_plugin_pool": ("backend.mcp_plugins.client_pool", "get_plugin_pool"),
    # backend.mcp_plugins.store
    "delete_mcp_server": ("backend.mcp_plugins.store", "delete_mcp_server"),
    "load_plugin_manifest": ("backend.mcp_plugins.store", "load_plugin_manifest"),
    # backend.panel.rpc
    "panel_rpc": ("backend.panel.rpc", "panel_rpc"),
    "rpc": ("backend.panel.rpc", None),
    # backend.process_role
    "role": ("backend.process_role", "role"),
    # backend.sandbox.paths
    "paths": ("backend.sandbox.paths", None),
    # backend.sandbox.runtimes
    "setup": ("backend.sandbox.runtimes", "setup"),
    # backend.sandbox.service
    "owned_ports": ("backend.sandbox.service", "owned_ports"),
    # backend.skills.discovery
    "appdata_dir": ("backend.skills.discovery", "appdata_dir"),
    # backend.store.db
    "db": ("backend.store.db", None),
    # backend.store.repos.automations
    "automations": ("backend.store.repos.automations", None),
    # backend.store.repos.folder_files
    "folder_files": ("backend.store.repos.folder_files", None),
    # backend.store.repos.kv
    "kv": ("backend.store.repos.kv", None),
    # backend.store.repos.plugin_data
    "plugin_data": ("backend.store.repos.plugin_data", None),
    # backend.store.repos.space_vcs
    "space_vcs": ("backend.store.repos.space_vcs", None),
    # backend.store.repos.workflows
    "workflows": ("backend.store.repos.workflows", None),
    # backend.store.switch
    "use_db": ("backend.store.switch", "use_db"),
    # backend.tools.core.model_picture
    "model_picture": ("backend.tools.core.model_picture", "model_picture"),
    # backend.tools.core.web_lookup
    "_access_mode": ("backend.tools.core.web_lookup", "_access_mode"),
    "_asking_first": ("backend.tools.core.web_lookup", "_asking_first"),
    "_conversation": ("backend.tools.core.web_lookup", "_conversation_settings"),
    "permission_block": ("backend.tools.core.web_lookup", "permission_block"),
    # backend.tools.core.web_video
    "clock": ("backend.tools.core.web_video", "clock"),
    "contact_sheet": ("backend.tools.core.web_video", "contact_sheet"),
    "parse_time": ("backend.tools.core.web_video", "parse_time"),
    "video_id": ("backend.tools.core.web_video", "video_id"),
    # backend.tools.integrations.translation_tools
    "translation_tools": ("backend.tools.integrations.translation_tools", None),
    # backend.tools.modeling.modeling
    "modeling": ("backend.tools.modeling.modeling", None),
    # backend.tools.panel.ducky_panel
    "_profile_spawn_kwargs": ("backend.tools.panel.ducky_panel", "_profile_spawn_kwargs"),
    # backend.tools.panel.panel_ai_plugins
    "list_ai_plugin_drafts": ("backend.tools.panel.panel_ai_plugins", "list_ai_plugin_drafts"),
    "panel_ai_plugins": ("backend.tools.panel.panel_ai_plugins", None),
    "release_busy": ("backend.tools.panel.panel_ai_plugins", "release_busy"),
    "validate_ai_plugin": ("backend.tools.panel.panel_ai_plugins", "validate_ai_plugin"),
    # backend.tools.panel.panel_automations
    "_reveal_graph": ("backend.tools.panel.panel_automations", "_reveal_graph"),
    # backend.tools.panel.panel_plugin_check
    "panel_plugin_check": ("backend.tools.panel.panel_plugin_check", None),
    "record": ("backend.tools.panel.panel_plugin_check", "record"),
    "test_plugin": ("backend.tools.panel.panel_plugin_check", "test_plugin"),
    # backend.tools.panel.panel_plugin_data
    "ducky_plugin_data_scope": ("backend.tools.panel.panel_plugin_data", "ducky_plugin_data_scope"),
    "ducky_team_lock": ("backend.tools.panel.panel_plugin_data", "ducky_team_lock"),
    "ducky_team_status": ("backend.tools.panel.panel_plugin_data", "ducky_team_status"),
    "panel_plugin_data": ("backend.tools.panel.panel_plugin_data", None),
    # backend.tools.panel.panel_ui
    "_navigate": ("backend.tools.panel.panel_ui", "_navigate"),
    "_resolve_ask_user_conv_id": ("backend.tools.panel.panel_ui", "_resolve_ask_user_conv_id"),
    "ducky_ask_user": ("backend.tools.panel.panel_ui", "ducky_ask_user"),
    # backend.tools.panel.permission_prompt
    "claude_permission_mode": ("backend.tools.panel.permission_prompt", "claude_permission_mode"),
    "decide": ("backend.tools.panel.permission_prompt", "decide"),
    "permission_mode": ("backend.tools.panel.permission_prompt", "permission_mode"),
    "permission_prompt": ("backend.tools.panel.permission_prompt", None),
    # backend.tools.scene.scene_graph
    "scene_graph": ("backend.tools.scene.scene_graph", None),
    # backend.tools.tester.session_play
    "expect_log": ("backend.tools.tester.session_play", "expect_log"),
    "start_game": ("backend.tools.tester.session_play", "start_game"),
    "teleport_player": ("backend.tools.tester.session_play", "teleport_player"),
    "wait_for_player": ("backend.tools.tester.session_play", "wait_for_player"),
    # backend.tools.tester.suite
    "suite": ("backend.tools.tester.suite", None),
    # backend.tools.uefn.actors
    "actors": ("backend.tools.uefn.actors", None),
    # backend.tools.uefn.ai
    "ai": ("backend.tools.uefn.ai", None),
    # backend.tools.uefn.assets
    "assets": ("backend.tools.uefn.assets", None),
    # backend.tools.uefn.assets_pipeline
    "assets_pipeline": ("backend.tools.uefn.assets_pipeline", None),
    # backend.tools.uefn.data_tables
    "data_tables": ("backend.tools.uefn.data_tables", None),
    # backend.tools.uefn.editor
    "editor": ("backend.tools.uefn.editor", None),
    # backend.tools.uefn.fortnite_client
    "client_status": ("backend.tools.uefn.fortnite_client", "client_status"),
    "fortnite_client": ("backend.tools.uefn.fortnite_client", None),
    # backend.tools.uefn.introspection
    "introspection": ("backend.tools.uefn.introspection", None),
    # backend.tools.uefn.level
    "level": ("backend.tools.uefn.level", None),
    # backend.tools.uefn.level_viewport
    "level_viewport": ("backend.tools.uefn.level_viewport", None),
    # backend.tools.uefn.memory
    "memory": ("backend.tools.uefn.memory", None),
    # backend.tools.uefn.proton
    "find_prefix": ("backend.tools.uefn.proton", "find_prefix"),
    "local_appdata_dirs": ("backend.tools.uefn.proton", "local_appdata_dirs"),
    # backend.tools.verse.skill_tool
    "skill_tool": ("backend.tools.verse.skill_tool", None),
    # backend.tools.verse.template_verify
    "template_verify": ("backend.tools.verse.template_verify", None),
    # backend.tools.verse.umg
    "umg": ("backend.tools.verse.umg", None),
    # backend.tools.verse.verse
    "verse": ("backend.tools.verse.verse", None),
    # backend.tools.verse.verse_diagnostics
    "verse_diagnostics": ("backend.tools.verse.verse_diagnostics", None),
    # backend.tools.verse.verse_editable
    "verse_editable": ("backend.tools.verse.verse_editable", None),
    # backend.tools.verse.verse_focused
    "verse_focused": ("backend.tools.verse.verse_focused", None),
    # backend.tools.vfx.niagara
    "niagara": ("backend.tools.vfx.niagara", None),
    # backend.tools.world.blockout_areas
    "blockout_areas": ("backend.tools.world.blockout_areas", None),
    # backend.tools.world.fort
    "fort": ("backend.tools.world.fort", None),
    # backend.tools.world.level_design
    "level_design": ("backend.tools.world.level_design", None),
    # backend.tools.world.pcg
    "pcg": ("backend.tools.world.pcg", None),
    # backend.tools.world.worldgen
    "worldgen": ("backend.tools.world.worldgen", None),
    # backend.uefn_plugins.compile
    "compile": ("backend.uefn_plugins.compile", None),
    "store_version": ("backend.uefn_plugins.compile", "store_version"),
    # backend.uefn_plugins.data_crypto
    "Locked": ("backend.uefn_plugins.data_crypto", "Locked"),
    "available": ("backend.uefn_plugins.data_crypto", "available"),
    "data_crypto": ("backend.uefn_plugins.data_crypto", None),
    "open_bytes": ("backend.uefn_plugins.data_crypto", "open_bytes"),
    "open_text": ("backend.uefn_plugins.data_crypto", "open_text"),
    "seal_bytes": ("backend.uefn_plugins.data_crypto", "seal_bytes"),
    "seal_text": ("backend.uefn_plugins.data_crypto", "seal_text"),
    # backend.uefn_plugins.general_storage
    "general_storage": ("backend.uefn_plugins.general_storage", None),
    # backend.uefn_plugins.host
    "_notify_uefn_plugins_changed": ("backend.uefn_plugins.host", "_notify_uefn_plugins_changed"),
    "get_contributions": ("backend.uefn_plugins.host", "get_contributions"),
    "get_llm_provider_registration": ("backend.uefn_plugins.host", "get_llm_provider_registration"),
    "get_tts_synthesizer": ("backend.uefn_plugins.host", "get_tts_synthesizer"),
    "get_tts_voices_lister": ("backend.uefn_plugins.host", "get_tts_voices_lister"),
    "host": ("backend.uefn_plugins.host", None),
    "is_plugin_enabled": ("backend.uefn_plugins.host", "is_plugin_enabled"),
    "media_generators": ("backend.uefn_plugins.host", "media_generators"),
    "provider_visible": ("backend.uefn_plugins.host", "provider_visible"),
    "reload_single_plugin": ("backend.uefn_plugins.host", "reload_single_plugin"),
    "resolve_gateway_credential": ("backend.uefn_plugins.host", "resolve_gateway_credential"),
    # backend.uefn_plugins.json_merge
    "json_merge": ("backend.uefn_plugins.json_merge", None),
    # backend.uefn_plugins.ledger
    "Behind": ("backend.uefn_plugins.ledger", "Behind"),
    "CAPABILITIES": ("backend.uefn_plugins.ledger", "CAPABILITIES"),
    "Committed": ("backend.uefn_plugins.ledger", "Committed"),
    "Conflict": ("backend.uefn_plugins.ledger", "Conflict"),
    "ConflictItem": ("backend.uefn_plugins.ledger", "ConflictItem"),
    "Denied": ("backend.uefn_plugins.ledger", "Denied"),
    "Done": ("backend.uefn_plugins.ledger", "Done"),
    "Error": ("backend.uefn_plugins.ledger", "Error"),
    "Granted": ("backend.uefn_plugins.ledger", "Granted"),
    "Heads": ("backend.uefn_plugins.ledger", "Heads"),
    "Held": ("backend.uefn_plugins.ledger", "Held"),
    "History": ("backend.uefn_plugins.ledger", "History"),
    "HistoryEntry": ("backend.uefn_plugins.ledger", "HistoryEntry"),
    "Importing": ("backend.uefn_plugins.ledger", "Importing"),
    "IncomingChangeset": ("backend.uefn_plugins.ledger", "IncomingChangeset"),
    "IncomingItem": ("backend.uefn_plugins.ledger", "IncomingItem"),
    "ItemId": ("backend.uefn_plugins.ledger", "ItemId"),
    "LockInfo": ("backend.uefn_plugins.ledger", "LockInfo"),
    "LockUnit": ("backend.uefn_plugins.ledger", "LockUnit"),
    "Missing": ("backend.uefn_plugins.ledger", "Missing"),
    "Offline": ("backend.uefn_plugins.ledger", "Offline"),
    "OutgoingChangeset": ("backend.uefn_plugins.ledger", "OutgoingChangeset"),
    "OutgoingItem": ("backend.uefn_plugins.ledger", "OutgoingItem"),
    "Paused": ("backend.uefn_plugins.ledger", "Paused"),
    "PullPage": ("backend.uefn_plugins.ledger", "PullPage"),
    "Refused": ("backend.uefn_plugins.ledger", "Refused"),
    "RefusedItem": ("backend.uefn_plugins.ledger", "RefusedItem"),
    "Replay": ("backend.uefn_plugins.ledger", "Replay"),
    "Retry": ("backend.uefn_plugins.ledger", "Retry"),
    "Roster": ("backend.uefn_plugins.ledger", "Roster"),
    "failed": ("backend.uefn_plugins.ledger", "failed"),
    "ledger": ("backend.uefn_plugins.ledger", None),
    "ledger_Locked": ("backend.uefn_plugins.ledger", "Locked"),
    "person": ("backend.uefn_plugins.ledger", "person"),
    "reason_of": ("backend.uefn_plugins.ledger", "reason_of"),
    "unit_of": ("backend.uefn_plugins.ledger", "unit_of"),
    # backend.uefn_plugins.ledger_conformance
    "FakeLedgerServer": ("backend.uefn_plugins.ledger_conformance", "FakeLedgerServer"),
    "ledger_conformance": ("backend.uefn_plugins.ledger_conformance", None),
    # backend.uefn_plugins.live
    "live": ("backend.uefn_plugins.live", None),
    # backend.uefn_plugins.model_gate
    "allowed_models": ("backend.uefn_plugins.model_gate", "allowed_models"),
    # backend.uefn_plugins.panel_presence
    "note_panel": ("backend.uefn_plugins.panel_presence", "note_panel"),
    "panel_presence": ("backend.uefn_plugins.panel_presence", None),
    "panel_state": ("backend.uefn_plugins.panel_presence", "panel_state"),
    "plugin_local_dir": ("backend.uefn_plugins.panel_presence", "plugin_local_dir"),
    # backend.uefn_plugins.plugin_host.auto_storage
    "after_plugin_tool": ("backend.uefn_plugins.plugin_host.auto_storage", "after_plugin_tool"),
    # backend.uefn_plugins.plugin_host.backends
    "backends": ("backend.uefn_plugins.plugin_host.backends", None),
    # backend.uefn_plugins.plugin_host.gateways
    "get_coding_agent_registration": ("backend.uefn_plugins.plugin_host.gateways", "get_coding_agent_registration"),
    # backend.uefn_plugins.plugin_host.llm
    "tts_voices_work": ("backend.uefn_plugins.plugin_host.llm", "tts_voices_work"),
    "tts_work": ("backend.uefn_plugins.plugin_host.llm", "tts_work"),
    # backend.uefn_plugins.plugin_host.rust (a panel method of Ducky-Backend, by name)
    "backend_call": ("backend.uefn_plugins.plugin_host.rust", "call"),
    # backend.uefn_plugins.plugin_host.testing
    "patch_host": ("backend.uefn_plugins.plugin_host.testing", "patch_host"),
    # backend.uefn_plugins.plugin_version
    "parse_plugin_version": ("backend.uefn_plugins.plugin_version", "parse_plugin_version"),
    # backend.uefn_plugins.rtc
    "rtc": ("backend.uefn_plugins.rtc", None),
    # backend.uefn_plugins.scopes
    "LOCAL": ("backend.uefn_plugins.scopes", "LOCAL"),
    "PluginData": ("backend.uefn_plugins.scopes", "PluginData"),
    "account_id": ("backend.uefn_plugins.scopes", "account_id"),
    "caller": ("backend.uefn_plugins.scopes", "caller"),
    "scopes": ("backend.uefn_plugins.scopes", None),
    "write_group": ("backend.uefn_plugins.scopes", "write_group"),
    # backend.uefn_plugins.spaces
    "Provider": ("backend.uefn_plugins.spaces", "Provider"),
    "ledger_for": ("backend.uefn_plugins.spaces", "ledger_for"),
    "plugin_label": ("backend.uefn_plugins.spaces", "plugin_label"),
    "provider_plugin": ("backend.uefn_plugins.spaces", "provider_plugin"),
    "spaces": ("backend.uefn_plugins.spaces", None),
    # backend.uefn_plugins.store
    "PLUGIN_MANIFEST": ("backend.uefn_plugins.store", "PLUGIN_MANIFEST"),
    "appdata_ai_plugins_dir": ("backend.uefn_plugins.store", "appdata_ai_plugins_dir"),
    "appdata_uefn_plugins_dir": ("backend.uefn_plugins.store", "appdata_uefn_plugins_dir"),
    "backend_uefn_plugins_store": ("backend.uefn_plugins.store", None),
    "data_live": ("backend.uefn_plugins.store", "data_live"),
    "get_enabled_plugin_ids": ("backend.uefn_plugins.store", "get_enabled_plugin_ids"),
    "list_uefn_plugins": ("backend.uefn_plugins.store", "list_uefn_plugins"),
    "manifest_data_errors": ("backend.uefn_plugins.store", "manifest_data_errors"),
    "normalize_plugin_id": ("backend.uefn_plugins.store", "normalize_plugin_id"),
    "plugin_dir": ("backend.uefn_plugins.store", "plugin_dir"),
    "store_load_plugin_manifest": ("backend.uefn_plugins.store", "load_plugin_manifest"),
    # backend.uefn_plugins.sync_scheduler
    "IDLE_EVERY_S": ("backend.uefn_plugins.sync_scheduler", "IDLE_EVERY_S"),
    "sync_scheduler": ("backend.uefn_plugins.sync_scheduler", None),
    "synced_event": ("backend.uefn_plugins.sync_scheduler", "synced_event"),
    # backend.uefn_plugins.team_engine
    "team_engine": ("backend.uefn_plugins.team_engine", None),
    # backend.uefn_plugins.team_folders
    "current_project_root": ("backend.uefn_plugins.team_folders", "current_project_root"),
    "project_id_for": ("backend.uefn_plugins.team_folders", "project_id_for"),
    "team_folders": ("backend.uefn_plugins.team_folders", None),
    # backend.uefn_plugins.ui_kit
    "LIVE_PRESENCE_SCRIPT": ("backend.uefn_plugins.ui_kit", "LIVE_PRESENCE_SCRIPT"),
    # backend.uefn_plugins.vcs_engine
    "vcs_engine": ("backend.uefn_plugins.vcs_engine", None),
    # backend.uefn_plugins.webview
    "with_panel_error_script": ("backend.uefn_plugins.webview", "with_panel_error_script"),
    # backend.util.file_lock
    "held_file_lock": ("backend.util.file_lock", "held_file_lock"),
    # backend.util.http
    "HttpError": ("backend.util.http", "HttpError"),
    "encode_image": ("backend.util.http", "encode_image"),
    "http_json": ("backend.util.http", "http_json"),
    "poll": ("backend.util.http", "poll"),
    "resolve_image": ("backend.util.http", "resolve_image"),
    # backend.util.json_util
    "tool_json": ("backend.util.json_util", "tool_json"),
    # backend.voice.lane
    "run_voice_lane": ("backend.voice.lane", "run_voice_lane"),
    # backend.voice.summary
    "summarize_for_speech": ("backend.voice.summary", "summarize_for_speech"),
    # backend.voice.transcription
    "transcribe_audio": ("backend.voice.transcription", "transcribe_audio"),
    # backend.voice.windows_tts
    "_run": ("backend.voice.windows_tts", "_run"),
    # backend.workspace.identity
    "identity": ("backend.workspace.identity", None),
    "resolve_context": ("backend.workspace.identity", "resolve_context"),
    # frontend.agent_profiles
    "list_agent_profiles_available": ("frontend.agent_profiles", "list_agent_profiles_available"),
    # frontend.app_paths
    "local_app_data_base": ("frontend.app_paths", "local_app_data_base"),
    "resolve_app_data_dir": ("frontend.app_paths", "resolve_app_data_dir"),
    # frontend.atomic_json
    "read_json_object": ("frontend.atomic_json", "read_json_object"),
    "write_json_atomic": ("frontend.atomic_json", "write_json_atomic"),
    # frontend.ducky_link
    "ducky_link": ("frontend.ducky_link", None),
    # frontend.duckyos_account
    "DuckyOSAccountError": ("frontend.duckyos_account", "DuckyOSAccountError"),
    "_USER_AGENT": ("frontend.duckyos_account", "_USER_AGENT"),
    "_collect_payload": ("frontend.duckyos_account", "_collect_payload"),
    "_load_blob": ("frontend.duckyos_account", "_load_blob"),
    "_store_collect": ("frontend.duckyos_account", "_store_collect"),
    "add_account_listener": ("frontend.duckyos_account", "add_account_listener"),
    "api_request": ("frontend.duckyos_account", "api_request"),
    "duckyos_account": ("frontend.duckyos_account", None),
    "duckyos_account_account_key": ("frontend.duckyos_account", "account_key"),
    "get_status": ("frontend.duckyos_account", "get_status"),
    "open_site_path": ("frontend.duckyos_account", "open_site_path"),
    "resolve_base_url": ("frontend.duckyos_account", "resolve_base_url"),
    "store_zip_bytes": ("frontend.duckyos_account", "store_zip_bytes"),
    # frontend.ide_apply
    "auto_apply_skip_reason": ("frontend.ide_apply", "auto_apply_skip_reason"),
    # frontend.install_info
    "_read_uninstall_entry": ("frontend.install_info", "_read_uninstall_entry"),
    # frontend.native_capture
    "PortalBus": ("frontend.native_capture", "PortalBus"),
    # frontend.net_access
    "Answer": ("frontend.net_access", "Answer"),
    # frontend.notifications
    "alert": ("frontend.notifications", "alert"),
    "notifications": ("frontend.notifications", None),
    # frontend.open_files
    "dispatch_open_files": ("frontend.open_files", "dispatch_open_files"),
    # frontend.project_kind
    "island_mount_name": ("frontend.project_kind", "island_mount_name"),
    # frontend.settings
    "PANEL_LISTENER_PORT": ("frontend.settings", "PANEL_LISTENER_PORT"),
    "PanelSettings": ("frontend.settings", "PanelSettings"),
    "default_app_data_dir": ("frontend.settings", "default_app_data_dir"),
    # frontend.ssl_boot
    "https_context": ("frontend.ssl_boot", "https_context"),
    # frontend.ui_web.agent_modes
    "agent_modes": ("frontend.ui_web.agent_modes", None),
    # frontend.ui_web.agent_turns.push
    "push": ("frontend.ui_web.agent_turns.push", None),
    "push_ui_event": ("frontend.ui_web.agent_turns.push", "push_ui_event"),
    # frontend.ui_web.agent_turns.routing
    "run_message": ("frontend.ui_web.agent_turns.routing", "run_message"),
    # frontend.ui_web.agent_turns.state
    "is_agent_running": ("frontend.ui_web.agent_turns.state", "is_agent_running"),
    # frontend.ui_web.browser_overlay
    "browser_overlay": ("frontend.ui_web.browser_overlay", None),
    # frontend.ui_web.chats.conversations
    "load_conversation": ("frontend.ui_web.chats.conversations", "load_conversation"),
    # frontend.ui_web.chats.saves
    "save_conversation": ("frontend.ui_web.chats.saves", "save_conversation"),
    # frontend.ui_web.conversation_attachments
    "build_chat_attachment_url": ("frontend.ui_web.conversation_attachments", "build_chat_attachment_url"),
    "chat_attachments_dir": ("frontend.ui_web.conversation_attachments", "chat_attachments_dir"),
    "conversation_attachments": ("frontend.ui_web.conversation_attachments", None),
    "save_chat_screenshot": ("frontend.ui_web.conversation_attachments", "save_chat_screenshot"),
    # frontend.ui_web.generated_images
    "attachment_from_path": ("frontend.ui_web.generated_images", "attachment_from_path"),
    "generated_images": ("frontend.ui_web.generated_images", None),
    "generated_images_dir": ("frontend.ui_web.generated_images", "generated_images_dir"),
    "note_image_file": ("frontend.ui_web.generated_images", "note_image_file"),
    "resolve_generated_image_path": ("frontend.ui_web.generated_images", "resolve_generated_image_path"),
    "save_generated_image": ("frontend.ui_web.generated_images", "save_generated_image"),
    # frontend.ui_web.panel_api
    "PanelApi": ("frontend.ui_web.panel_api", "PanelApi"),
    "_save_panel_settings": ("frontend.ui_web.panel_api", "_save_panel_settings"),
    "kick_model_refresh": ("frontend.ui_web.panel_api", "kick_model_refresh"),
    "panel_api": ("frontend.ui_web.panel_api", None),
    "shared_panel_api": ("frontend.ui_web.panel_api", "shared_panel_api"),
    # frontend.ui_web.panel_api_store
    "PanelApiStoreMixin": ("frontend.ui_web.panel_api_store", "PanelApiStoreMixin"),
    "panel_api_store": ("frontend.ui_web.panel_api_store", None),
    # frontend.ui_web.panel_api_window
    "PanelApiWindowMixin": ("frontend.ui_web.panel_api_window", "PanelApiWindowMixin"),
    # frontend.ui_web.panel_httpd
    "kick_all_remote": ("frontend.ui_web.panel_httpd", "kick_all_remote"),
    # frontend.ui_web.plugin_host_api
    "cache_get": ("frontend.ui_web.plugin_host_api", "cache_get"),
    "cache_set": ("frontend.ui_web.plugin_host_api", "cache_set"),
    "plugin_host_api": ("frontend.ui_web.plugin_host_api", None),
    "prefs_all_get": ("frontend.ui_web.plugin_host_api", "prefs_all_get"),
    "prefs_plugin_get": ("frontend.ui_web.plugin_host_api", "prefs_plugin_get"),
    "prefs_plugin_set": ("frontend.ui_web.plugin_host_api", "prefs_plugin_set"),
    # frontend.ui_web.project_chats
    "load_conversation_meta": ("frontend.ui_web.project_chats", "load_conversation_meta"),
    "project_slug": ("frontend.ui_web.project_chats", "project_slug"),
    # frontend.ui_web.project_files
    "create_project_folder": ("frontend.ui_web.project_files", "create_project_folder"),
    "create_project_verse_file": ("frontend.ui_web.project_files", "create_project_verse_file"),
    "project_files": ("frontend.ui_web.project_files", None),
    "read_project_file": ("frontend.ui_web.project_files", "read_project_file"),
    # frontend.ui_web.project_media
    "build_model_media_urls": ("frontend.ui_web.project_media", "build_model_media_urls"),
    "build_project_media_url": ("frontend.ui_web.project_media", "build_project_media_url"),
    # frontend.ui_web.project_switch
    "project_switch": ("frontend.ui_web.project_switch", None),
    # frontend.ui_web.recent_projects
    "load_recent_projects": ("frontend.ui_web.recent_projects", "load_recent_projects"),
    "recent_projects": ("frontend.ui_web.recent_projects", None),
    # frontend.ui_web.shutdown
    "shutdown": ("frontend.ui_web.shutdown", None),
    # frontend.ui_web.terminal
    "get_terminal_manager": ("frontend.ui_web.terminal", "get_terminal_manager"),
    # frontend.ui_web.terminal.path_env
    "env_with_fresh_path": ("frontend.ui_web.terminal.path_env", "env_with_fresh_path"),
    "refresh_process_path": ("frontend.ui_web.terminal.path_env", "refresh_process_path"),
    # frontend.ui_web.token_usage
    "estimate_context_window_tokens": ("frontend.ui_web.token_usage", "estimate_context_window_tokens"),
    # frontend.ui_web.tool_captures
    "save_capture_for_agents": ("frontend.ui_web.tool_captures", "save_capture_for_agents"),
    # frontend.ui_web.verse_editor.agent_sync
    "file_edit_meta_for_stream": ("frontend.ui_web.verse_editor.agent_sync", "file_edit_meta_for_stream"),
    "seed_before_edit": ("frontend.ui_web.verse_editor.agent_sync", "seed_before_edit"),
    # backend.uefn_plugins.plugin_host.editor_state (the window reports to Ducky-Backend)
    "get_state": ("backend.uefn_plugins.plugin_host.editor_state", "get_state"),
    # frontend.ui_web.verse_editor.panel_events
    "push_agent_event": ("frontend.ui_web.verse_editor.panel_events", "push_agent_event"),
    # frontend.update_network
    "download_resumable": ("frontend.update_network", "download_resumable"),
    # frontend.usage_events
    "kind_of": ("frontend.usage_events", "kind_of"),
    # frontend.usage_stats
    "track_usage": ("frontend.usage_stats", "track"),
}

__all__ = sorted(_NAMES)


def __getattr__(name: str) -> Any:
    try:
        module, attr = _NAMES[name]
    except KeyError:
        raise AttributeError(f"backend.plugin_api has no {name!r}") from None
    value = importlib.import_module(module)
    if attr is not None:
        value = getattr(value, attr)
    return value  # ponytail: no caching, so a test's monkeypatch on module.attr is seen here too


def __dir__() -> list[str]:
    return __all__
