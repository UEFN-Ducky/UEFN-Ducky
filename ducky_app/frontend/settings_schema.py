"""Machine-readable schema for :class:`~frontend.settings.PanelSettings`.

Powers the ``ducky_settings_*`` MCP tools: it names every setting, says which UI
tab owns it, whether an agent may write it with ``ducky_settings_set``, and (for
enums) the allowed values. Type and default are derived from the dataclass so
they can't drift; the human metadata below is hand-maintained.

``test_settings_schema.py`` asserts every dataclass field has a ``FIELD_META``
entry, so adding a field to ``PanelSettings`` without describing it here fails
the test rather than silently producing an undocumented setting.
"""

from __future__ import annotations

from typing import Any

from frontend.settings import PanelSettings


class FieldMeta:
    __slots__ = ("label", "tab", "settable", "enum", "restart_required", "description", "value_range")

    def __init__(
        self,
        label: str,
        tab: str,
        *,
        settable: bool = False,
        enum: tuple[str, ...] | None = None,
        restart_required: bool = False,
        description: str = "",
        value_range: tuple[float, float] | None = None,
    ) -> None:
        self.label = label
        self.tab = tab
        self.settable = settable
        self.enum = enum
        self.restart_required = restart_required
        self.description = description
        self.value_range = value_range


# One entry per PanelSettings field. `settable` marks fields ducky_settings_set
# may write; structured fields (appearance, profiles, plugin lists) are False —
# they have dedicated tools (appearance: ducky_appearance_get / _set / _profile). `port` and the legacy list are internal/not settable.
FIELD_META: dict[str, FieldMeta] = {
    "port": FieldMeta("Listener port", "internal", description="Fixed panel port; not user-editable."),
    "antigravity_config_path": FieldMeta(
        "Antigravity config path", "General", settable=True,
        description="Override path to Antigravity mcp_config.json.",
    ),
    "agent_provider": FieldMeta(
        "LLM provider", "LLMs", settable=True,
        description="Any Store-registered gateway provider id.",
    ),
    "agent_model": FieldMeta("Agent model id", "LLMs", settable=True),
    "default_model": FieldMeta(
        "Default model", "LLMs", settable=True,
        description='Qualified "backend:model_id" default for chats/duckies.',
    ),
    "swarm_job_models": FieldMeta(
        "Swarm model per job", "LLMs", settable=False,
        description="Swarm job kind → model; a kind with none uses its template ducky's model.",
    ),
    "agent_api_keys": FieldMeta(
        "API keys agents may use", "LLMs", settable=False,
        description="Providers whose per-token API key agents may start chats on. User-only setting.",
    ),
    "uefn_project_root": FieldMeta(
        "UEFN project root", "General", settable=True,
        description="Prefer ducky_set_project, which also updates recents + deploy.",
    ),
    "ai_ignore_patterns": FieldMeta(
        "AI ignore list", "General", settable=False,
        description="User-owned file deny patterns. AI tools cannot modify these rules.",
    ),
    "ai_ignore_strict": FieldMeta(
        "Strict AI file protection", "General", settable=False,
        description="Block unsandboxed agents and tools. User-only setting.",
    ),
    "verse_editor_enabled": FieldMeta("Verse editor enabled", "General", settable=True),
    "verse_diagnostics_cache_enabled": FieldMeta("Cache Verse diagnostics", "General", settable=True),
    "verse_diagnostics_auto_check": FieldMeta("Auto-check Verse on edit", "General", settable=True),
    "changeset_journal_enabled": FieldMeta(
        "Change journal (revert runs)", "Agent", settable=False,
        description="Ledger every project write per run under AppData/changesets so a run can be reverted.",
    ),
    "write_lanes_mode": FieldMeta(
        "Write lanes", "Agent", settable=False, enum=("off", "shadow", "enforce"),
        description="Group members' write lanes: shadow flags out-of-lane writes, enforce refuses them, off disables.",
    ),
    "editor_tracking_enabled": FieldMeta(
        "Track editor changes", "Agent", settable=False,
        description="Record what agents change inside the UEFN editor (actors, assets, devices, Verse wiring) so it can be reviewed and reverted.",
    ),
    "show_hidden_project_files": FieldMeta("Show hidden project files", "General", settable=True),
    "terminals_enabled": FieldMeta("Terminals enabled", "General", settable=False),
    "auto_continue_plans": FieldMeta(
        "Keep going until the plan is done", "Agent", settable=True,
        description="A chat whose own plan still has startable steps continues by itself when its turn ends.",
    ),
    "auto_continue_budget": FieldMeta(
        "Automatic turns without progress", "Agent", settable=True,
        description="Automatic turns a plan may take with no step finished before Ducky pauses it and tells you. 0 = no limit.",
        value_range=(0, 200),
    ),
    "appearance_foundation": FieldMeta("Appearance foundation colors", "Appearance"),
    "appearance_overrides": FieldMeta("Appearance token overrides", "Appearance"),
    "appearance_status_overrides": FieldMeta("Appearance status colors", "Appearance"),
    "appearance_profiles": FieldMeta("Appearance profiles", "Appearance"),
    "appearance_active_profile_id": FieldMeta("Active appearance profile", "Appearance"),
    "appearance_effect_id": FieldMeta("Appearance effect", "Appearance"),
    "appearance_effects_enabled": FieldMeta("Appearance effects enabled", "Appearance"),
    "appearance_skin_id": FieldMeta("Appearance skin", "Appearance"),
    "appearance_sounds": FieldMeta("Appearance sounds", "Appearance"),
    "appearance_profile_patches": FieldMeta("Appearance profile patches", "Appearance"),
    # Pre-0014 copies of the duckies. Duckies live in their own table now (ducky_profile_* tools);
    # these rows are kept for older builds and are never settable, so no settings write can touch duckies.
    "agent_profiles": FieldMeta("Legacy ducky profiles", "internal"),
    "agent_profile_overrides": FieldMeta("Legacy bundled profile overrides", "internal"),
    "hidden_bundled_agent_profile_ids": FieldMeta("Legacy hidden bundled profiles", "internal"),
    "agent_profile_visibility_explicit": FieldMeta("Legacy explicit profile visibility", "internal"),
    "archived_agent_profile_ids": FieldMeta("Legacy archived agent profiles", "internal"),
    "default_enabled_skills": FieldMeta("Legacy enabled skills", "internal"),
    "default_enabled_packs": FieldMeta("Default skill packs", "Skills & MCP"),
    "default_disabled_packs": FieldMeta("Disabled skill packs", "Skills & MCP"),
    "default_enabled_subskills": FieldMeta("Default subskills", "Skills & MCP"),
    "enabled_mcp_plugins": FieldMeta("Enabled MCP plugins", "Skills & MCP"),
    "enabled_uefn_plugins": FieldMeta("Enabled desktop plugins", "Store"),
    "trusted_local_uefn_plugins": FieldMeta("Trusted local plugins", "Store"),
    "disabled_builtin_toolsets": FieldMeta("Disabled built-in tool groups", "Skills & MCP"),
    "memory_auto_compress": FieldMeta(
        "Auto-compress chat context",
        "Memory",
        settable=True,
        description="When history grows past the thresholds, summarize older turns into a rolling cache.",
    ),
    "prompt_dedupe_exact_blocks": FieldMeta(
        "Strip exact duplicate paste blocks",
        "Memory",
        settable=True,
        description=(
            "Before send/resend, drop exact duplicate multi-line paste blocks (80+ chars). "
            "Short repeats like 'ok' are left alone. Not fuzzy / word-level."
        ),
    ),
    "memory_keep_last_messages": FieldMeta(
        "Keep last messages live",
        "Memory",
        settable=True,
        description="Number of recent messages always sent in full after compression (1-100).",
    ),
    "memory_compress_messages": FieldMeta(
        "Compress at message count",
        "Memory",
        settable=True,
        description="Auto-compress when the chat has at least this many messages.",
    ),
    "memory_compress_tokens": FieldMeta(
        "Compress at token estimate",
        "Memory",
        settable=True,
        description="Auto-compress when estimated context tokens reach this.",
    ),
    "context_limit_tokens": FieldMeta(
        "Start fresh past (tokens)",
        "Memory",
        settable=True,
        description="An agent past this many context tokens writes a handoff and starts a fresh "
        "session in the same chat between turns. 0 = 95% of the model's window.",
    ),
    "context_checkpoints": FieldMeta(
        "Context checkpoints", "Memory", settable=True,
        description="Ask agents to compact or start fresh at 30/50/70% of their context window. "
        "With no answer at the last one, Ducky compacts; at 95% the session compacts by itself.",
    ),
    "context_checkpoint_shares": FieldMeta(
        "Checkpoint shares (%)", "Memory", settable=True,
        description="Where the checkpoints sit, as percents of the window, e.g. 30,50,70. Bad input uses 30,50,70.",
    ),
    "memory_index_max_chars": FieldMeta(
        "Memory index max chars",
        "Memory",
        settable=True,
        description="Cap for the project-memory index injected into the system prompt.",
    ),
    "memory_summary_model": FieldMeta(
        "Summary model",
        "Memory",
        settable=True,
        description="Cheap API model for rolling summaries (empty = Voice / Default model).",
    ),
    "chat_auto_title": FieldMeta(
        "Auto-name new duckies",
        "LLMs",
        settable=True,
        description="Rename a new ducky after the role its first message asks for.",
    ),
    "chat_mentions_enabled": FieldMeta(
        "Chat @ mentions",
        "Appearance",
        settable=True,
        description="Show the @ menu in the composer.",
    ),
    "chat_slash_references_enabled": FieldMeta(
        "Chat / references",
        "Appearance",
        settable=True,
        description="Show skills, MCPs, and plugins under the / command menu.",
    ),
    "chat_title_model": FieldMeta(
        "Chat title model",
        "LLMs",
        settable=True,
        description="Cheap API model that refines the auto role title (empty = keyword names only).",
    ),
    "default_image_provider": FieldMeta(
        "Default picture maker",
        "LLMs",
        settable=True,
        description="Plugin id that makes pictures when nothing else is picked (account, openai, google…; empty = first one set up).",
    ),
    "default_mesh_provider": FieldMeta(
        "Default 3D maker",
        "LLMs",
        settable=True,
        description="Plugin id that makes 3D models when nothing else is picked (meshy, studio3d, tripo…; empty = first one set up).",
    ),
    "default_video_provider": FieldMeta(
        "Default video maker",
        "LLMs",
        settable=True,
        description="Plugin id that makes videos when nothing else is picked (higgsfield…; empty = first one set up).",
    ),
    "default_music_provider": FieldMeta(
        "Default music maker",
        "LLMs",
        settable=True,
        description="Plugin id that makes music when nothing else is picked (empty = first one set up).",
    ),
    "video_max_mb": FieldMeta(
        "Max video size (MB)", "Videos", settable=True,
        description="Largest video a chat message may carry (10–200).",
    ),
    "video_frames_per_video": FieldMeta(
        "Frames per video", "Videos", settable=True,
        description="Frames extracted per video for models without native video (1–40, 0 = Auto).",
    ),
    "max_images_per_message": FieldMeta(
        "Max images per message", "Videos", settable=True,
        description="Images per chat message, video frames included (1–100, 0 = Auto).",
    ),
    "web_access": FieldMeta(
        "Web search",
        "LLMs",
        settable=True,
        enum=("off", "ask", "on"),
        description="Whether duckies may search the public web. ask = confirm once per chat.",
    ),
    "team_send_delay_s": FieldMeta(
        "Team send delay (s)", "Team", settable=True,
        description="Seconds of quiet before a batch of team changes goes out (0–60).",
    ),
    "team_poll_s": FieldMeta(
        "Team sync interval (s)", "Team", settable=True,
        description="Seconds between checks for teammates' changes (30–600).",
    ),
    "uefn_memory_growth_limit_gb": FieldMeta(
        "UEFN memory growth limit (GB)", "Agent", settable=True, value_range=(0.1, 64.0),
        description="Heavy UEFN calls (Verse build, play, import) are refused once UEFN grew this many GB since its island loaded (0.1–64).",
    ),
    "sandbox_memory_budget_gb": FieldMeta(
        "Sandbox containers memory (GB)", "Agent", settable=True, value_range=(0.0, 64.0),
        description="Memory every sandbox container shares (0–64 GB). 0 = automatic: a quarter of the PC's memory, 2–8 GB.",
    ),
    "sandbox_cpu_budget": FieldMeta(
        "Sandbox containers cores", "Agent", settable=True, value_range=(0, 64),
        description="Cores every sandbox container shares (0–64). 0 = automatic: half the PC's threads.",
    ),
    "sandbox_cluster_memory_gb": FieldMeta(
        "Sandbox clusters memory (GB)", "Agent", settable=True, value_range=(0.0, 64.0),
        description="Memory a sandbox Kubernetes cluster may take (0–64 GB). 0 = automatic: 4 GB.",
    ),
    "sandbox_cluster_cpu_budget": FieldMeta(
        "Sandbox clusters cores", "Agent", settable=True, value_range=(0, 64),
        description="Cores a sandbox Kubernetes cluster may take (0–64). 0 = automatic: 2 cores.",
    ),
    "sandbox_apps_memory_gb": FieldMeta(
        "Sandbox apps memory (GB)", "Agent", settable=True, value_range=(0.0, 64.0),
        description="Memory sandbox apps and terminals share (0–64 GB). 0 = automatic: a quarter of the PC's memory, 2–8 GB.",
    ),
    "sandbox_apps_cpu_budget": FieldMeta(
        "Sandbox apps cores", "Agent", settable=True, value_range=(0, 64),
        description="Cores sandbox apps and terminals share (0–64). 0 = automatic: half the PC's threads.",
    ),
    "sandbox_idle_stop_minutes": FieldMeta(
        "Sandbox VM idle stop (minutes)", "Agent", settable=True, value_range=(1, 240),
        description="Minutes an idle sandbox VM stays up before Ducky stops it (1–240).",
    ),
    # Never settable: these open the sandbox further, delete or move data. Only the person's
    # own click in the Sandbox tab writes them, never ducky_settings_set.
    "sandbox_data_dir": FieldMeta(
        "Sandbox data folder", "Agent",
        description="Folder the sandbox's Linux VM keeps its data in. Empty = Ducky's own.",
    ),
    "sandbox_vm_disk_gb": FieldMeta(
        "Sandbox VM disk (GB)", "Agent", value_range=(0, 2048),
        description="Largest size of the sandbox VM's disk (0–2048 GB). 0 = as it was made.",
    ),
    "sandbox_cleanup_days": FieldMeta(
        "Sandbox cleanup after (days)", "Agent", value_range=(0, 365),
        description="Clean up sandbox data unused for this many days (0–365). 0 = never.",
    ),
    "sandbox_cleanup_gb": FieldMeta(
        "Sandbox cleanup past (GB)", "Agent", value_range=(0, 2048),
        description="Clean up sandbox data past this many GB (0–2048). 0 = never.",
    ),
    "sandbox_autostart": FieldMeta(
        "Sandbox projects that start with Ducky", "Agent",
        description="Sandbox projects Ducky starts when it opens.",
    ),
    "sandbox_slow_vm": FieldMeta(
        "Sandbox slow VM", "Agent",
        description="Run sandboxes in a slow, emulated VM on a PC without hardware virtualization.",
    ),
    "sandbox_project_budgets": FieldMeta(
        "Sandbox budgets per project", "Agent",
        description="Memory (GB) and cores per sandbox project, inside the containers budget. 0 = no limit of its own.",
    ),
    "sandbox_proxy": FieldMeta(
        "Sandbox proxy", "Agent",
        description="Proxy the sandbox uses. Never a password: the saved secrets hold it.",
    ),
    "sandbox_certs": FieldMeta(
        "Sandbox certificates", "Agent",
        description="Certificates the sandbox trusts besides the usual ones.",
    ),
    "sandbox_mirrors": FieldMeta(
        "Sandbox registry mirrors", "Agent",
        description="Registry mirrors the sandbox pulls images from.",
    ),
    "sandbox_home_ports": FieldMeta(
        "Sandbox ports on the home network", "Agent",
        description="Let a sandbox port be opened to the home network. User-only setting.",
    ),
    "sandbox_own_kubectl": FieldMeta(
        "Own kubectl on the sandbox cluster", "Agent",
        description="Let your own kubectl reach the sandbox cluster. User-only setting.",
    ),
    "sandbox_engine_door": FieldMeta(
        "Own tools on the sandbox engine", "Agent",
        description="Let your own tools reach the sandbox engine. User-only setting.",
    ),
    "sandbox_notices": FieldMeta(
        "Sandbox notifications", "Agent",
        description="Which sandbox events send a notification.",
    ),
    "prompt_caching_enabled": FieldMeta(
        "Legacy provider cache markers fallback", "LLMs", settable=True
    ),
    "freeze_prompt_prefix": FieldMeta("Freeze prompt prefix (all providers)", "LLMs", settable=True),
    "follow_code_enabled": FieldMeta(
        "Follow agent edits in the editor",
        "LLMs",
        settable=True,
        description="Play the agent's file walkthrough in the editor.",
    ),
    "_origin_version": FieldMeta(
        "Settings origin version",
        "internal",
        description="Database snapshot version this object was loaded from; never persisted.",
    ),
    "follow_code_off_migrated": FieldMeta(
        "Follow Code default-off migration done",
        "internal",
        description="One-shot marker set by PanelSettings.load(); not user-editable.",
    ),
    "follow_code_speed": FieldMeta(
        "Follow Code walkthrough speed",
        "LLMs",
        settable=True,
        enum=("slow", "normal", "fast", "instant"),
    ),
    "follow_code_split_beside_chat": FieldMeta(
        "Open Follow Code files beside chat",
        "LLMs",
        settable=True,
    ),
    "anthropic_extended_cache_ttl": FieldMeta(
        "Legacy Anthropic 1h cache TTL fallback", "LLMs", settable=True
    ),
    "tool_result_format": FieldMeta(
        "Tool result format", "LLMs", settable=True, enum=("toon", "json"),
    ),
    "coding_agents": FieldMeta("BYOA coding agents", "LLMs"),
    "default_coding_agent": FieldMeta(
        "Default coding agent", "LLMs", settable=True,
        description="ducky or any Store-contributed coding-agent id.",
    ),
    "duckyos_base_url": FieldMeta(
        "DuckyOS base URL", "internal",
        description="Pinned to uefnducky.org; not shown in Settings.",
    ),
    "remote_access": FieldMeta(
        "UEFN Ducky in the browser",
        "Account",
        settable=True,
        description="Serve this PC's UEFN Ducky in the browser at /ducky.",
    ),
    "usage_stats": FieldMeta(
        "Send anonymous usage stats",
        "General",
        settable=True,
        description="Counts which features you use, whether you are signed in (yes or no) and which errors happen, by code. Never your chats, files or project names.",
    ),
    "keep_plugin_outputs": FieldMeta(
        "Keep what plugins make in Storage",
        "General",
        settable=True,
        description="Renders, exports, pictures, video and 3D files that plugin and MCP tools make are kept in Storage under the plugin's folder, in Local or your team.",
    ),
    "allow_settings_write": FieldMeta(
        "Change Ducky Settings", "Account", settable=True,
        description="Let the AI save Appearance, models, voice, and layout in this app.",
    ),
    "allow_agent_clicks": FieldMeta(
        "Click Ducky controls", "Account", settable=True,
        description="On: the AI presses the highlighted control. Off: it highlights and waits for you.",
    ),
    "allow_everything_all_chats": FieldMeta(
        "Allow everything in every chat", "Account",
        description="No chat or agent asks for permission; questions still come to you. Only you can turn it on.",
    ),
    "allow_see_uefn": FieldMeta(
        "See UEFN", "Account", settable=True,
        description="Let the AI look at the UEFN viewport and screenshots when this PC is connected.",
    ),
    "allow_see_other_programs": FieldMeta(
        "See other programs", "Account", settable=True,
        description="Let the AI look at Blender, Unity, Roblox, and screen snips outside UEFN and Ducky.",
    ),
    "voice_enabled": FieldMeta(
        "Spoken replies", "Audio", settable=True,
        description="Auto-speak after normal (typed) chat replies. Live voice ignores this.",
    ),
    "voice_spoken_style": FieldMeta(
        "Spoken style", "Audio", settable=True, enum=("summary", "speak_along"),
    ),
    "voice_summary_model": FieldMeta(
        "Spoken summary model", "Audio", settable=True,
        description='Qualified cheap model for spoken summaries ("backend:model_id").',
    ),
    "voice_default_voice": FieldMeta("Default TTS voice", "Audio", settable=True),
    "voice_default_speed": FieldMeta("Default TTS speed", "Audio", settable=True),
    "voice_live_auto_send": FieldMeta(
        "Live voice auto-send", "Audio", settable=True,
        description="In live voice, send each spoken turn when you pause. Off = speech fills the chat box until you press Send.",
    ),
    "voice_process_talk": FieldMeta(
        "Process talk", "Audio", settable=True,
        description="How much live voice narrates tools/thinking (0 = mute, 1 = full).",
    ),
    "voice_live_model": FieldMeta(
        "Live voice model", "Audio", settable=True,
        description='Qualified model for live voice quick replies ("backend:model_id"). Empty = the chat\'s model.',
    ),
    "voice_reply_length": FieldMeta(
        "Spoken reply length", "Audio", settable=True, enum=("short", "normal", "detailed"),
        description="Sentence cap for live voice quick replies: short = 1-2, normal = 3-4, detailed = up to 6.",
    ),
    "voice_stt_provider": FieldMeta(
        "Listen backend", "Audio", settable=True, enum=("", "openai", "webspeech", "whisper"),
        description="Empty = system speech (Windows speech in the app, browser speech on a phone). openai = OpenAI Realtime when a key is saved. whisper = offline Windows dictation: Whisper for 100 languages (a 583 MB download) or Parakeet Ultra, faster, for 25 European languages (486 MB), each downloaded once and picked by language; live voice keeps system speech.",
    ),
    "mic_permission": FieldMeta(
        "Microphone permission", "Audio", settable=True, enum=("ask", "allow", "block"),
        description="App-level mic consent before getUserMedia.",
    ),
    "mic_device_id": FieldMeta("Microphone device id", "Audio", settable=True),
    "output_device_id": FieldMeta("Output device id", "Audio", settable=True),
    "tts_volume": FieldMeta("TTS volume", "Audio", settable=True, description="Spoken-reply volume 0..1."),
    "audio_muted": FieldMeta(
        "Mute all audio", "Audio", settable=True,
        description="Master mute for SFX and spoken replies.",
    ),
    "walkthrough_completed": FieldMeta(
        "Walkthrough completions", "General",
        description="Per-tour completion map for the product walkthrough service.",
    ),
    "first_open_tours": FieldMeta(
        "Show a tour the first time I open something", "General", settable=True,
        description="Workflows and other views start their tour once, the first time they open.",
    ),
    "show_me_autoplay": FieldMeta(
        "Let Ducky show me things", "General", settable=True,
        description="Ducky's Show me takes you there and highlights it right away. Off: it only leaves a Show me button in chat.",
    ),
    "start_with_windows": FieldMeta(
        "Start with Windows", "General", settable=True,
        description="Ducky opens hidden in the tray when you sign in, so opening it is instant.",
    ),
    "pc_memory_warnings": FieldMeta(
        "PC memory warnings", "General", settable=True,
        description="Notify when the PC is low on RAM or graphics memory while Ducky runs. The low-memory message at launch always shows.",
    ),
    "starter_llm_gateways_seeded": FieldMeta(
        "Starter LLM gateways seeded", "internal",
        description="First-run Store install of every starter gateway already ran once.",
    ),
    "welcome_ducky_offered": FieldMeta(
        "Welcome ducky offered", "internal",
        description="The first start already decided on the welcome ducky that offers the walkthroughs.",
    ),
    "first_run_setup": FieldMeta(
        "First-run setup", "internal",
        description='"open[:step]" while a fresh install\'s setup is not finished, "tour:<n>:<chat>" during its first tour, "done" after.',
    ),
    "shared_mcp": FieldMeta(
        "Shared MCP backend",
        "internal",
        settable=True,
        description="One FastMCP daemon for every IDE adapter. On by default. UEFN_DUCKY_SHARED_MCP overrides.",
    ),
    "native_launcher": FieldMeta(
        "Fast native window", "General", settable=False,
        enum=("off", "on", "auto"), restart_required=True,
        description="No longer read: every launch starts Ducky-Launcher.exe and falls back to the "
        "Python window on a launcher error. Kept so old settings load.",
    ),
}


def _type_name(annotation: Any) -> str:
    raw = str(annotation)
    if raw.startswith("bool"):
        return "bool"
    if raw.startswith("int"):
        return "int"
    if raw.startswith("float"):
        return "float"
    if raw.startswith("str"):
        return "str"
    if raw.startswith("list") or raw.startswith("List"):
        return "list"
    if raw.startswith("dict") or raw.startswith("Dict"):
        return "dict"
    return "object"


def known_field_names() -> set[str]:
    return {f.name for f in PanelSettings.__dataclass_fields__.values()}  # type: ignore[attr-defined]


def missing_meta_fields() -> set[str]:
    """Dataclass fields lacking a FIELD_META entry (should be empty)."""
    return known_field_names() - set(FIELD_META)


def settings_schema() -> dict[str, Any]:
    """Full schema: one entry per field with type, default, and UI metadata."""
    defaults = PanelSettings()
    fields: dict[str, Any] = {}
    for name, dc_field in PanelSettings.__dataclass_fields__.items():  # type: ignore[attr-defined]
        meta = FIELD_META.get(name)
        entry: dict[str, Any] = {
            "type": _type_name(dc_field.type),
            "default": getattr(defaults, name),
            "label": meta.label if meta else name,
            "tab": meta.tab if meta else "unknown",
            "settable": bool(meta.settable) if meta else False,
            "restart_required": bool(meta.restart_required) if meta else False,
        }
        if meta and meta.enum:
            entry["enum"] = list(meta.enum)
        if meta and meta.value_range:
            entry["min"], entry["max"] = meta.value_range
        if meta and meta.description:
            entry["description"] = meta.description
        fields[name] = entry
    return {"fields": fields}


def settable_keys() -> set[str]:
    return {name for name, meta in FIELD_META.items() if meta.settable}
