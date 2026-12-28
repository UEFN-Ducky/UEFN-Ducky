"""Validated panel settings (dataclass + JSON persistence)."""

from __future__ import annotations

import json
import logging
import os
import re
import tempfile
import threading
import time
from dataclasses import asdict, dataclass, field, replace
from pathlib import Path
from typing import Any

# Serialize settings writes within this process. The file is also written by other
# processes (a second panel/MCP instance), so save() additionally uses a per-writer temp
# file + retry so concurrent saves can't corrupt each other or raise WinError 5.
_SAVE_LOCK = threading.Lock()
_log = logging.getLogger(__name__)


# Who makes pictures, 3D models, videos and music when nothing else is picked: the plugin ids
# Settings > LLMs > Default models saves, one setting per kind.
DEFAULT_MAKER_SETTINGS = ("default_image_provider", "default_mesh_provider", "default_video_provider", "default_music_provider")


def default_app_data_dir() -> Path:
    from frontend.app_paths import resolve_app_data_dir
    from frontend.platform_info import IS_LINUX

    if IS_LINUX:
        return resolve_app_data_dir()
    base = os.environ.get("LOCALAPPDATA") or os.environ.get("APPDATA")
    if base:
        return resolve_app_data_dir()
    return Path.home() / ".uefn-ducky"


# Listener / bridge port for the packaged panel — not user-configurable in the UI.
# UEFN_DUCKY_PANEL_PORT exists for test sessions (conftest.py), which must never
# reach the running app at 4199/4200.
DEFAULT_PANEL_LISTENER_PORT = 4200
# Written only when Windows reserved the default pair (Hyper-V / WSL / Docker port
# exclusions answer bind with WinError 10013): every process then reads the same moved port.
PANEL_PORT_FILE = "panel_port.json"
_WSAEACCES = 10013
_WSAEADDRINUSE = 10048
_PORT_PIN_ENV = "UEFN_DUCKY_PANEL_PORT"


def _saved_panel_port() -> int:
    try:
        port = int(json.loads((default_app_data_dir() / PANEL_PORT_FILE).read_text(encoding="utf-8"))["port"])
    except (OSError, ValueError, KeyError, TypeError):
        return 0
    return port if 1025 < port < 65535 else 0


PANEL_LISTENER_PORT = int(os.environ.get("UEFN_DUCKY_PANEL_PORT") or _saved_panel_port() or DEFAULT_PANEL_LISTENER_PORT)

# The UEFN listener's own port. The island boot file (Content/Python/init_unreal.py) always
# starts it here, so it never follows the panel pair when that moves off a busy or reserved
# range: a moved pair sent every editor tool to 4300 while UEFN answered on 4200 (Nov 11 2026).
UEFN_LISTENER_PORT = int(os.environ.get("UEFN_DUCKY_LISTENER_PORT") or DEFAULT_PANEL_LISTENER_PORT)


def _port_reserved(port: int) -> bool:
    """True when Windows refuses this loopback port outright (10013); in use (10048) is not reserved."""
    import socket

    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.bind(("127.0.0.1", port))
    except OSError as exc:
        return bind_refused(exc)
    finally:
        sock.close()
    return False


def bind_refused(exc: OSError) -> bool:
    """WinError 10013 in any Windows language: the number, never the text."""
    return getattr(exc, "winerror", None) == _WSAEACCES or exc.errno == 13


def _bind_in_use(exc: OSError) -> bool:
    import errno

    return getattr(exc, "winerror", None) == _WSAEADDRINUSE or exc.errno == errno.EADDRINUSE


def _save_panel_port(port: int) -> None:
    try:
        path = default_app_data_dir() / PANEL_PORT_FILE
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps({"port": port}), encoding="utf-8")
    except OSError:
        pass


def bind_with_fallback(make_server: Any, ui_port: int) -> Any:
    """``make_server(ui_port)``; when Windows refuses it (10013, even with the env pin: the probe
    in pick_panel_port can pass and the real bind still fail) or it is in use (10048, unpinned
    only), take the next free pair by pick_panel_port's rule and return that server.

    Only a refused port is saved for every process (PANEL_PORT_FILE). A busy one is nearly always
    the running Ducky: a second copy (a test run, a double launch) moves itself and its children
    (the env pin) and leaves the file alone. Saving it sent every tool server the running app
    started afterwards to the second copy's port: plugin reloads, agent events and panel calls
    went nowhere until a restart (Nov 11 2026)."""
    global PANEL_LISTENER_PORT
    try:
        return make_server(ui_port)
    except OSError as exc:
        movable = bind_refused(exc) or (_bind_in_use(exc) and not os.environ.get(_PORT_PIN_ENV))
        if not movable or not ui_port:
            raise
        first = exc
    shared = bind_refused(first)
    for listener in range(4300, 8300, 100):
        if listener - 1 == ui_port or _port_reserved(listener):
            continue
        try:
            server = make_server(listener - 1)
        except OSError as again:
            if bind_refused(again) or _bind_in_use(again):
                continue
            raise
        PANEL_LISTENER_PORT = listener
        os.environ[_PORT_PIN_ENV] = str(listener)
        if shared:
            _save_panel_port(listener)
        return server
    raise first


def app_listener_ports() -> list[int]:
    """Listener ports a process outside the app should try to reach the running app on, best
    first: its own idea (env pin, saved file, default), then the saved and default ones (a
    stale file must not cut a tool server off from the app). A pinned process (a test session)
    only ever gets its pin: tests must never reach the running app."""
    if os.environ.get(_PORT_PIN_ENV):
        return [PANEL_LISTENER_PORT]
    return list(dict.fromkeys(p for p in (PANEL_LISTENER_PORT, _saved_panel_port(), DEFAULT_PANEL_LISTENER_PORT) if p))


def pick_panel_port() -> int:
    """Move the UI + listener pair (port - 1, port) off a range Windows reserved, once, before
    anything binds. The panel launch calls this; children inherit UEFN_DUCKY_PANEL_PORT and other
    processes read PANEL_PORT_FILE. Test sessions (env set) keep their port."""
    global PANEL_LISTENER_PORT
    if os.environ.get("UEFN_DUCKY_PANEL_PORT"):
        return PANEL_LISTENER_PORT
    port = PANEL_LISTENER_PORT
    if _port_reserved(port - 1) or _port_reserved(port):
        # ponytail: fixed candidate list (stable across launches so WebView2 storage keeps one
        # origin); 40 pairs well below the dynamic range clear any one exclusion block.
        port = next((p for p in range(4300, 8300, 100) if not (_port_reserved(p - 1) or _port_reserved(p))), port)
        if port != PANEL_LISTENER_PORT:
            _save_panel_port(port)
    PANEL_LISTENER_PORT = port
    if port != DEFAULT_PANEL_LISTENER_PORT:
        os.environ["UEFN_DUCKY_PANEL_PORT"] = str(port)
    return port


def _settings_use_db() -> bool:
    from backend.store.switch import use_db

    return use_db("settings")


# Errors that mean "fall back to the file", not "hide a bug": the store package
# raises StoreError for refusals; sqlite3 errors surface as OSError subclasses.
_StoreUnavailable = (OSError, RuntimeError)

MEMORY_INDEX_DEFAULT_CHARS = 8_000

_OLD_MEMORY_INDEX_DEFAULT_CHARS = 2_500


@dataclass
class PanelSettings:
    """User preferences persisted under %LOCALAPPDATA%\\UEFN-Ducky\\panel_settings.json (Windows)."""

    port: int = PANEL_LISTENER_PORT
    """Always :data:`PANEL_LISTENER_PORT` when using this panel (Apply / Save rewrite disk)."""

    antigravity_config_path: str = ""
    """Override path to Antigravity mcp_config.json if non-default."""

    agent_provider: str = ""
    """LLM provider id from an installed gateway (anthropic/openai/gemini/ollama)."""

    agent_model: str = ""
    """Model id; empty uses provider default."""

    default_model: str = ""
    """Qualified default model ("backend:model_id", e.g. "anthropic:claude-sonnet-4").

    Every chat and Ducky that has no model of its own resolves to this at
    create/spawn time. A model set on a Ducky profile or picked in a chat
    composer always overrides it.
    """

    agent_api_keys: list[str] = field(default_factory=list)
    """Providers whose API key an agent may start chats on (billed per token). Empty: chats
    an agent seats or spawns run on subscriptions or local models only. Set by the person in
    Settings → LLMs, never by an agent."""

    uefn_project_root: str = ""
    """UEFN project folder for workspace file tools."""

    ai_ignore_patterns: list[str] = field(default_factory=list)
    """User-owned AI file deny patterns. .env and .env.* are always denied."""

    ai_ignore_strict: bool = False
    """Opt-in refusal of unsandboxed AI execution. Only the user may change this setting."""

    verse_editor_enabled: bool = True
    """When false, file tabs use read-only preview (legacy behavior)."""

    verse_diagnostics_cache_enabled: bool = True
    """When true, store scan results under AppData (verse_diagnostics/<project-slug>/) per project."""

    verse_diagnostics_auto_check: bool = True
    """When true, re-check Verse files on open, edit, and after AI writes (incremental when cache on)."""

    changeset_journal_enabled: bool = True
    """When true, every project write is ledgered per run (AppData/changesets) so runs can be reverted."""

    write_lanes_mode: str = "enforce"
    """Group write lanes: off | shadow (flag out-of-lane writes) | enforce (refuse them)."""

    editor_tracking_enabled: bool = True
    """When true, editor changes (actors, assets, devices, Verse wiring) are recorded per run
    alongside file writes. Off means the listener does no capture work at all."""

    show_hidden_project_files: bool = False
    """When true, show engine folders and binary assets hidden from the sidebar by default."""

    terminals_enabled: bool = True
    """When false, hide terminal UI and block opening new terminal tabs."""

    auto_continue_plans: bool = True
    """When true, a chat whose own plan still has startable steps goes on by itself at turn end."""

    auto_continue_budget: int = 12
    """Automatic turns a plan may take with no step finished before it is paused (0 = no limit)."""

    appearance_foundation: dict[str, str] = field(default_factory=dict)
    """Foundation colors: accent, bg, surface, text, border."""

    appearance_overrides: dict[str, str] = field(default_factory=dict)
    """Custom CSS token overrides (token id without --)."""

    appearance_status_overrides: dict[str, dict[str, str]] = field(default_factory=dict)
    """Per-status color overrides (error, success, info, warn)."""

    appearance_profiles: list[dict[str, Any]] = field(default_factory=list)
    """Named appearance snapshots: id, name, foundation, overrides, status_overrides."""

    appearance_active_profile_id: str = ""
    """Id of the profile currently applied (empty = unsaved custom look)."""

    appearance_effect_id: str = ""
    """Background effect id: empty = none, ``matrix`` = built-in, or ``plugin:<id>:<effect>``."""

    appearance_effects_enabled: bool = True
    """When False, keep the selected effect_id but do not mount the background animation."""

    appearance_skin_id: str = ""
    """Full chrome skin id: empty = none, or ``plugin:<pluginId>:<skinId>``."""

    appearance_sounds: dict[str, Any] = field(default_factory=dict)
    """Sound effects: {enabled, volume, mapping: {hookId: soundRef}}."""

    appearance_profile_patches: dict[str, dict[str, Any]] = field(default_factory=dict)
    """Per plugin-profile customizations (foundation/overrides/effect/skin) keyed by profile id."""

    agent_profiles: list[dict[str, Any]] = field(default_factory=list)
    """User-created agent profile templates: id, name, ducky_style, ducky_personality, disabled_packs, disabled_tool_ids."""

    agent_profile_overrides: dict[str, dict[str, Any]] = field(default_factory=dict)
    """Per-bundled-profile user overrides keyed by bundled id."""

    hidden_bundled_agent_profile_ids: list[str] | None = None
    """Bundled profile ids hidden from the settings library. None = hide all built-ins (default)."""

    agent_profile_visibility_explicit: bool = False
    """Visibility edited by current code; legacy repair must respect these choices."""

    archived_agent_profile_ids: list[str] = field(default_factory=list)
    """Library profile ids moved to Archive. Empty = none archived."""

    default_enabled_skills: list[str] = field(default_factory=list)
    """Legacy flat skill list — ignored (all packs available by default)."""

    default_enabled_packs: list[str] = field(default_factory=list)
    """Legacy allowlist — ignored. Prefer default_disabled_packs."""

    default_enabled_subskills: dict[str, list[str]] = field(default_factory=dict)
    """Legacy per-pack subskill allowlist — ignored (lazy-loaded)."""

    default_disabled_packs: list[str] = field(default_factory=list)
    """Skill pack ids denied by default for new duckies. Empty = all packs available."""

    enabled_mcp_plugins: list[str] = field(default_factory=list)
    """MCP plugin pack ids enabled for embedded Ducky agents."""

    enabled_uefn_plugins: list[str] | None = None
    """In-process desktop plugin ids (Store/local). None = migrate from each plugin's default_enabled."""

    trusted_local_uefn_plugins: list[str] = field(default_factory=list)
    """Local sideloaded plugin ids the user has accepted the unofficial-plugin warning for."""

    disabled_builtin_toolsets: list[str] = field(default_factory=list)
    """Built-in tool group ids disabled by default (builtin_ducky). Empty = all on."""

    memory_auto_compress: bool = True
    """Auto-compress older chat turns into a rolling summary when over threshold."""

    prompt_dedupe_exact_blocks: bool = False
    """Strip exact duplicate paste-sized blocks from the user message before send/resend."""

    memory_keep_last_messages: int = 20
    """Live messages always sent to the model after compression."""

    memory_compress_messages: int = 40
    """Auto-compress when conversation message count reaches this."""

    memory_compress_tokens: int = 80_000
    """Auto-compress when estimated context tokens reach this."""

    context_limit_tokens: int = 0
    """Past this many context tokens an agent starts a fresh session between turns
    (handoff, then a new session in the same chat). 0 = 95% of the model's window."""

    context_checkpoints: bool = True
    """Ask agents to compact or start fresh at the checkpoint shares of their window."""

    context_checkpoint_shares: str = "30,50,70"
    """Where the context checkpoints sit, as percents of the window."""

    memory_index_max_chars: int = MEMORY_INDEX_DEFAULT_CHARS
    """Max chars for the filtered project-memory index in the system prompt."""

    memory_summary_model: str = ""
    """Cheap API model for chat summaries (empty = Voice / Default model fallback)."""

    chat_auto_title: bool = True
    """Rename a new ducky after the role its first message asks for."""

    chat_mentions_enabled: bool = True
    """Composer @ menu. Missing on an existing install stays on."""

    chat_slash_references_enabled: bool = True
    """Composer / reference rows under the command list. Missing stays on."""

    chat_title_model: str = ""
    """Cheap API model that refines the auto role title (empty = keyword names only)."""

    default_image_provider: str = ""
    """Plugin id that makes pictures when nothing else is picked (empty = first one set up).
    One of DEFAULT_MAKER_SETTINGS, with the three below."""

    default_mesh_provider: str = ""
    """Plugin id that makes 3D models when nothing else is picked (empty = first one set up)."""

    default_video_provider: str = ""
    """Plugin id that makes videos when nothing else is picked (empty = first one set up)."""

    default_music_provider: str = ""
    """Plugin id that makes music when nothing else is picked (empty = first one set up)."""

    video_max_mb: int = 100
    """Largest video a chat message may carry (Settings → Videos, 10–200)."""

    video_frames_per_video: int = 0
    """Frames extracted per video for non-Gemini models (1–40, 0 = Auto from the model)."""

    max_images_per_message: int = 0
    """Images per message, video frames included (1–100, 0 = Auto from the model)."""

    web_access: str = "ask"
    """Public web lookup: off, ask once per chat, or on."""

    team_send_delay_s: int = 10
    """Team data: seconds of quiet before a batch of changes goes out (0–60)."""

    team_poll_s: int = 60
    """Team data: seconds between checks for teammates' changes (30–600)."""

    uefn_memory_growth_limit_gb: float = 4.0
    """Editor gateway: GB UEFN may grow since its island loaded before heavy calls are refused (0.1–64)."""

    sandbox_memory_budget_gb: float = 0.0
    """Sandbox containers: GB of memory they may share (0–64, 0 = automatic)."""

    sandbox_cpu_budget: int = 0
    """Sandbox containers: cores they may share (0–64, 0 = automatic)."""

    sandbox_cluster_memory_gb: float = 0.0
    """Sandbox Kubernetes clusters: GB of memory (0–64, 0 = automatic)."""

    sandbox_cluster_cpu_budget: int = 0
    """Sandbox Kubernetes clusters: cores (0–64, 0 = automatic)."""

    sandbox_apps_memory_gb: float = 0.0
    """Sandbox apps and terminals: GB of memory (0–64, 0 = automatic)."""

    sandbox_apps_cpu_budget: int = 0
    """Sandbox apps and terminals: cores (0–64, 0 = automatic)."""

    sandbox_idle_stop_minutes: int = 10
    """Minutes an idle sandbox VM stays up before it stops (1–240)."""

    sandbox_data_dir: str = ""
    """Folder the sandbox's Linux VM keeps its data in (empty = Ducky's own)."""

    sandbox_vm_disk_gb: int = 0
    """Largest size of the sandbox VM's disk in GB (0–2048, 0 = as it was made)."""

    sandbox_cleanup_days: int = 0
    """Clean up sandbox data unused for this many days (0–365, 0 = never)."""

    sandbox_cleanup_gb: int = 0
    """Clean up sandbox data past this many GB (0–2048, 0 = never)."""

    sandbox_autostart: list[Any] = field(default_factory=list)
    """Sandbox projects that start with Ducky."""

    sandbox_slow_vm: bool = False
    """Run sandboxes in a slow, emulated VM on a PC without hardware virtualization."""

    sandbox_project_budgets: dict[str, Any] = field(default_factory=dict)
    """Sandbox budget per project: {project: {memory_gb, cores}}, 0 = no limit of its own."""

    sandbox_proxy: dict[str, Any] = field(default_factory=dict)
    """Proxy the sandbox uses. Never a password: the saved secrets hold it."""

    sandbox_certs: list[Any] = field(default_factory=list)
    """Certificates the sandbox trusts besides the usual ones."""

    sandbox_mirrors: dict[str, Any] = field(default_factory=dict)
    """Registry mirrors the sandbox pulls images from."""

    sandbox_home_ports: bool = False
    """Let a sandbox port be opened to the home network. Only the person turns it on."""

    sandbox_own_kubectl: bool = False
    """Let the person's own kubectl reach the sandbox cluster. Only the person turns it on."""

    sandbox_engine_door: bool = False
    """Let the person's own tools reach the sandbox engine. Only the person turns it on."""

    sandbox_notices: dict[str, Any] = field(default_factory=dict)
    """Which sandbox events send a notification."""

    prompt_caching_enabled: bool = True
    """Legacy fallback when Anthropic/OpenAI plugin prefs omit promptCaching."""

    freeze_prompt_prefix: bool = True
    """Freeze skills/rules/MCP on turn 1 for every provider (Ducky-owned stable prefix)."""

    anthropic_extended_cache_ttl: bool = True
    """Legacy fallback when Anthropic plugin prefs omit extendedCacheTtl.

    Defaults ON: agent turns are minutes apart (tool loops, PIE tests, human
    replies), so the 5-minute window expires between turns and the whole
    prefix re-bills at full price. A 1h write costs ~2x base vs ~1.25x, but a
    read costs ~0.1x — one re-read pays for it, and agent chats re-read many.
    """

    tool_result_format: str = "toon"
    """Tool results sent to the LLM: toon (default) or json."""

    coding_agents: dict[str, Any] = field(default_factory=dict)
    """BYOA coding-agent config: claude_code / codex / cursor → enabled, cli_path, default_args."""

    swarm_job_models: dict[str, str] = field(default_factory=dict)
    """Swarm job kind → model ("backend:model_id" or a bare id) for the seats that job gets.
    A kind with no entry uses its template profile's own model (frontend.swarm_routing)."""

    default_coding_agent: str = "ducky"
    """Default coding-agent path for new chats: ducky | claude_code | codex | cursor."""

    duckyos_base_url: str = ""
    """DuckyOS tenant URL (empty = default https://uefnducky.org). Non-secret."""

    remote_access: bool = False
    """When true, your phone or another browser can open this panel through uefnducky.org (peer to peer)."""

    usage_stats: bool = True
    """Send anonymous usage counts (features used, errors by code, time open) to the UEFN Ducky Store."""

    keep_plugin_outputs: bool = True
    """Keep the files plugin and nested MCP tools make (renders, exports, pictures, video, 3D) in
    Storage under that plugin's folder, in Local or the team the app is on."""

    allow_settings_write: bool = True
    """When false, ducky_settings_set (agent-driven Ducky Settings writes) is refused."""

    allow_agent_clicks: bool = False
    """When true, the AI may press highlighted panel controls. Off = highlight and wait for you."""

    allow_everything_all_chats: bool = False
    """When true, every chat and every agent it starts runs as "Allow everything": no permission
    card ever (commands, sandbox, web, files, tools); questions still come to the person.
    The person's own switch (Settings → Permissions), never an AI-settable field."""

    allow_see_uefn: bool = True
    """When false, hide UEFN viewport / screenshot tools from the AI."""

    allow_see_other_programs: bool = True
    """When false, hide Blender / Unity / Roblox / screen-snip tools from the AI."""

    voice_enabled: bool = False
    """When true, speak assistant replies (summary or speak-along)."""

    voice_spoken_style: str = "summary"
    """How replies are spoken: summary | speak_along."""

    voice_summary_model: str = ""
    """Qualified cheap model for spoken summaries ("backend:model_id"). Empty = default_model."""

    voice_default_voice: str = ""
    voice_default_speed: float = 1.0
    """Default TTS voice id (builtin:<name> or plugin:<pid>:<id>). Empty = browser default."""

    voice_live_auto_send: bool = False
    """Live voice: send each spoken turn when you pause. Off = speech fills the chat box; you press Send."""

    voice_process_talk: float = 0.7
    """How much live voice narrates tools/thinking (0 = mute process chatter, 1 = full)."""

    voice_live_model: str = ""
    """Live voice quick-reply model ("backend:model_id"). Empty = the chat's model."""

    voice_reply_length: str = "short"
    """How long live voice's quick replies are: short | normal | detailed."""

    voice_stt_provider: str = ""
    """Live/dictation listen backend: empty = system default (Windows speech in the app, browser speech
    on a phone), openai = OpenAI Realtime when a key is saved, whisper = offline Windows
    dictation with Parakeet Ultra or Whisper, by language (live voice keeps system speech)."""

    mic_permission: str = "ask"
    """App-level mic consent: ask | allow | block (before getUserMedia)."""

    mic_device_id: str = ""
    """Preferred audioinput deviceId from enumerateDevices. Empty = default."""

    output_device_id: str = ""
    """Preferred audiooutput deviceId from enumerateDevices. Empty = default."""

    tts_volume: float = 1.0
    """Spoken-reply volume 0..1."""

    audio_muted: bool = False
    """Master mute for SFX + TTS playback."""

    walkthrough_completed: dict[str, bool] = field(default_factory=dict)
    """Product tour completion flags keyed by tour id (app.shell, settings.store, plugin.*)."""

    first_open_tours: bool = True
    """Show a tour the first time a view opens (Workflows, …). Off: never start one on its own."""

    show_me_autoplay: bool = True
    """Ducky's Show me plays right away. Off: it only leaves the Show me button in chat."""

    start_with_windows: bool = True
    """Open hidden in the tray at Windows sign-in (frontend/autostart.py), so opening is instant."""

    pc_memory_warnings: bool = True
    """Warn when the PC is low on RAM or graphics memory while Ducky runs (frontend/low_memory.py).
    Off: no such notification; the low-memory message at launch still shows."""

    starter_llm_gateways_seeded: bool = False
    """First-run Store install of every starter gateway already attempted."""

    welcome_ducky_offered: bool = False
    """The first start decided on the welcome ducky (made on a fresh install): never again."""

    first_run_setup: str = ""
    """First-run setup: "" never needed, "open" / "open:<step>" a fresh install's setup on that
    step until Finish (a restart reopens that step), "tour:<n>:<chat id>" its first-run tour on
    step n in the welcome ducky (a restart resumes it), "done" finished."""

    shared_mcp: bool = True
    """One FastMCP daemon for every IDE adapter; env UEFN_DUCKY_SHARED_MCP wins. On by default: Nov 4 2026
    a fresh install with it off gave each running agent its own tool server (~0.6 GB commit each), and a
    300-seat burst took the PC to 103.5 of 104.2 GB commit."""

    follow_code_enabled: bool = False
    """Play the agent's file walkthrough in the editor (content sync always happens). Off unless the user turns it on."""

    follow_code_off_migrated: bool = False
    """One-shot: old default was True, so every install persisted on. Flip once."""

    follow_code_speed: str = "normal"
    """Walkthrough delay scale: slow | normal | fast | instant."""

    follow_code_split_beside_chat: bool = True
    # ADR 0003: data_version the rows behind this object were read at (-1 = not from
    # the database). save() diffs against exactly those rows, so two objects that
    # change different fields never overwrite each other. Not persisted.
    _origin_version: int = field(default=-1, repr=False, compare=False)
    """Agent-opened files land in a tab group beside the chat."""

    native_launcher: str = "auto"
    """Not read: every launch starts Ducky-Launcher.exe. Kept so old rows still load."""

    def validate(self) -> None:
        from backend.workspace.ai_ignore import normalize_rules

        self.ai_ignore_patterns = normalize_rules(self.ai_ignore_patterns)
        if not isinstance(self.ai_ignore_strict, bool):
            raise ValueError("ai_ignore_strict must be a boolean")
        if self.port < 1 or self.port > 65535:
            raise ValueError("port must be 1-65535")
        # Builtins + contributed gateway ids. A plugin's gateway may not be loaded or shown
        # yet (a hidden gateway, an early boot), so any gateway-shaped id is kept: a saved
        # pick must never fail every settings save.
        if self.agent_provider:
            allowed = {"anthropic", "gemini", "openai", "ollama"}
            try:
                from frontend.favorite_models import api_backends

                allowed |= {str(p).strip().lower() for p in api_backends() if str(p).strip()}
            except Exception:
                pass
            if self.agent_provider not in allowed and not re.fullmatch(r"[a-z][a-z0-9_]{1,47}", self.agent_provider):
                raise ValueError("agent_provider must be empty or a gateway id")
        if self.tool_result_format not in ("toon", "json"):
            raise ValueError("tool_result_format must be toon or json")
        if self.voice_spoken_style not in ("summary", "speak_along"):
            self.voice_spoken_style = "summary"
        if self.follow_code_speed not in ("slow", "normal", "fast", "instant"):
            self.follow_code_speed = "normal"
        if self.mic_permission not in ("ask", "allow", "block"):
            self.mic_permission = "ask"
        if self.web_access not in ("off", "ask", "on"):
            self.web_access = "ask"
        try:
            self.tts_volume = max(0.0, min(1.0, float(self.tts_volume)))
        except (TypeError, ValueError):
            self.tts_volume = 1.0
        try:
            self.uefn_memory_growth_limit_gb = max(0.1, min(64.0, float(self.uefn_memory_growth_limit_gb)))
        except (TypeError, ValueError):
            self.uefn_memory_growth_limit_gb = 4.0
        for name, low, high, cast, fallback in (
            ("sandbox_memory_budget_gb", 0.0, 64.0, float, 0.0),
            ("sandbox_cpu_budget", 0, 64, int, 0),
            ("sandbox_cluster_memory_gb", 0.0, 64.0, float, 0.0),
            ("sandbox_cluster_cpu_budget", 0, 64, int, 0),
            ("sandbox_apps_memory_gb", 0.0, 64.0, float, 0.0),
            ("sandbox_apps_cpu_budget", 0, 64, int, 0),
            ("sandbox_idle_stop_minutes", 1, 240, int, 10),
            ("sandbox_vm_disk_gb", 0, 2048, int, 0),
            ("sandbox_cleanup_days", 0, 365, int, 0),
            ("sandbox_cleanup_gb", 0, 2048, int, 0),
        ):
            try:
                setattr(self, name, max(low, min(high, cast(getattr(self, name)))))
            except (TypeError, ValueError):
                setattr(self, name, fallback)
        self.sandbox_data_dir = str(self.sandbox_data_dir or "").strip()
        for name in ("sandbox_slow_vm", "sandbox_home_ports", "sandbox_own_kubectl", "sandbox_engine_door"):
            setattr(self, name, getattr(self, name) is True)
        for name in ("sandbox_autostart", "sandbox_certs"):
            if not isinstance(getattr(self, name), list):
                setattr(self, name, [])
        for name in ("sandbox_project_budgets", "sandbox_proxy", "sandbox_mirrors", "sandbox_notices"):
            if not isinstance(getattr(self, name), dict):
                setattr(self, name, {})
        try:
            self.voice_process_talk = max(0.0, min(1.0, float(self.voice_process_talk)))
        except (TypeError, ValueError):
            self.voice_process_talk = 0.7
        self.voice_live_model = str(self.voice_live_model or "").strip()
        if self.voice_reply_length not in ("short", "normal", "detailed"):
            self.voice_reply_length = "short"
        stt = str(self.voice_stt_provider or "").strip().lower()
        self.voice_stt_provider = stt if stt in ("openai", "webspeech", "whisper") else ""
        self.mic_device_id = str(self.mic_device_id or "").strip()
        self.output_device_id = str(self.output_device_id or "").strip()
        from backend.agent.coding_agents.base import (
            contributed_coding_agents,
            normalize_coding_agent,
        )

        # Only clamp against a complete catalog. A plugin register() that saves
        # settings mid-load would otherwise persist a silent reset to "ducky"
        # just because the gateway owning the choice had not registered yet.
        from backend.uefn_plugins.plugin_host.boot import plugins_ready

        raw_agent = str(self.default_coding_agent or "ducky").strip()
        if plugins_ready():
            normalized = normalize_coding_agent(raw_agent)
            allowed = {"ducky", *contributed_coding_agents()}
            if normalized in allowed and (normalized != "ducky" or raw_agent.lower() in ("", "ducky")):
                self.default_coding_agent = normalized
            else:
                # The gateway that owns this choice is not registered *right now*
                # (plugin reload, bridge process, a disabled-then-re-enabled plugin).
                # Keep the stored id: every consumer falls back per use, whereas a
                # reset here used to be saved and silently switched the user to Ducky.
                self.default_coding_agent = raw_agent or "ducky"
        else:
            self.default_coding_agent = raw_agent or "ducky"
        if self.coding_agents is None or not isinstance(self.coding_agents, dict):
            self.coding_agents = {}
        if not isinstance(self.swarm_job_models, dict):
            self.swarm_job_models = {}
        else:
            self.swarm_job_models = {
                str(k).strip().lower(): str(v).strip()
                for k, v in self.swarm_job_models.items()
                if str(k).strip() and isinstance(v, str) and v.strip()
            }
        if not isinstance(self.walkthrough_completed, dict):
            self.walkthrough_completed = {}
        else:
            self.walkthrough_completed = {
                str(k): True for k, v in self.walkthrough_completed.items() if v
            }

    def settings_path(self) -> Path:
        return default_app_data_dir() / "panel_settings.json"

    def to_json_dict(self) -> dict[str, Any]:
        return {k: v for k, v in asdict(self).items() if not k.startswith("_")}

    @classmethod
    def from_json_dict(cls, data: dict[str, Any]) -> PanelSettings:
        from backend.agent.secrets import reject_api_key_fields

        data = reject_api_key_fields(data)
        known = {f.name for f in cls.__dataclass_fields__.values()}  # type: ignore[attr-defined]
        # Drop null-valued keys so the dataclass default applies — a persisted
        # `null` (older schema, manual edit) must not override a field default
        # with None and break callers that expect a list/dict.
        kwargs = {k: v for k, v in data.items() if k in known and v is not None}
        return cls(**kwargs)

    def _hidden_bundled_counts_as_override(self) -> bool:
        hidden = self.hidden_bundled_agent_profile_ids
        if hidden is None:
            return False
        from frontend.agent_profiles import bundled_profile_ids

        return frozenset(hidden) != bundled_profile_ids()

    def _has_overrides(self) -> bool:
        return bool(
            self.antigravity_config_path.strip()
            or self.uefn_project_root.strip()
            or self.agent_provider != ""
            or self.agent_model.strip()
            or self.default_model.strip()
            or self.appearance_foundation
            or self.appearance_overrides
            or self.appearance_status_overrides
            or self.appearance_profiles
            or self.appearance_active_profile_id.strip()
            or self.appearance_effect_id.strip()
            or not self.appearance_effects_enabled
            or self.appearance_skin_id.strip()
            or self.appearance_sounds
            or self.appearance_profile_patches
            or self.agent_profiles
            or self.agent_profile_overrides
            or self.agent_profile_visibility_explicit
            or self.archived_agent_profile_ids
            or self._hidden_bundled_counts_as_override()
            or not self.verse_diagnostics_cache_enabled
            or not self.verse_diagnostics_auto_check
            or not self.changeset_journal_enabled
            or not self.auto_continue_plans
            or self.auto_continue_budget != 12
            or not self.context_checkpoints
            or self.context_checkpoint_shares != "30,50,70"
            or self.write_lanes_mode != "enforce"
            or not self.editor_tracking_enabled
            or self.ai_ignore_patterns
            or self.ai_ignore_strict
            or self.show_hidden_project_files
            or not self.terminals_enabled
            or self.default_disabled_packs
            or self.default_enabled_packs
            or self.default_enabled_subskills
            or self.default_enabled_skills
            or self.enabled_mcp_plugins
            # None = migrate from default_enabled; [] = user disabled every plugin
            # (must persist — bool([]) is False and used to wipe the settings file).
            or self.enabled_uefn_plugins is not None
            or self.trusted_local_uefn_plugins
            or self.disabled_builtin_toolsets
            or not self.memory_auto_compress
            or self.prompt_dedupe_exact_blocks
            or self.memory_keep_last_messages != 20
            or self.memory_compress_messages != 40
            or self.memory_compress_tokens != 80_000
            or self.memory_index_max_chars != MEMORY_INDEX_DEFAULT_CHARS
            or self.video_max_mb != 100
            or self.video_frames_per_video != 0
            or self.max_images_per_message != 0
            or self.memory_summary_model.strip()
            or not self.chat_auto_title
            or not self.first_open_tours
            or not self.show_me_autoplay
            or not self.start_with_windows
            or not self.pc_memory_warnings
            or not self.chat_mentions_enabled
            or not self.chat_slash_references_enabled
            or self.chat_title_model.strip()
            or self.default_image_provider.strip()
            or self.default_mesh_provider.strip()
            or self.default_video_provider.strip()
            or self.default_music_provider.strip()
            or self.web_access != "ask"
            or not self.prompt_caching_enabled
            or not self.freeze_prompt_prefix
            or self.anthropic_extended_cache_ttl
            or self.tool_result_format != "toon"
            or self.coding_agents
            or self.default_coding_agent != "ducky"
            or self.duckyos_base_url.strip()
            or self.remote_access
            or not self.allow_settings_write
            or self.allow_agent_clicks
            or not self.allow_see_uefn
            or not self.allow_see_other_programs
            or bool(self.walkthrough_completed)
            or self.starter_llm_gateways_seeded
            or self.welcome_ducky_offered
            or self.first_run_setup
            or not self.shared_mcp
            or self.follow_code_enabled
            or self.follow_code_off_migrated
            or self.follow_code_speed != "normal"
            or not self.follow_code_split_beside_chat
        )

    def save(self) -> None:
        to_store = replace(self, port=PANEL_LISTENER_PORT)
        to_store.validate()
        if _settings_use_db():
            try:
                from backend.store.importers import phase1
                from backend.store.repos import settings as repo

                phase1.ensure("settings")
                origin = self._origin_version if self._origin_version >= 0 else None
                repo.save_fields(
                    to_store.to_json_dict(), type(self)().to_json_dict(), origin_version=origin
                )
                return  # rows are the only copy; panel_settings.json is the files-backend fallback
            except _StoreUnavailable:
                pass
        path = to_store.settings_path()
        # Don't litter %LOCALAPPDATA% with a settings file that holds only defaults.
        if not to_store._has_overrides():
            with _SAVE_LOCK:
                try:
                    if path.is_file():
                        path.unlink()
                except OSError:
                    pass
            return
        path.parent.mkdir(parents=True, exist_ok=True)
        payload = json.dumps(to_store.to_json_dict(), indent=2)
        with _SAVE_LOCK:
            # Unique temp per writer: a concurrent save (another thread, or a second panel
            # process) must not clobber the temp we're about to rename. A shared
            # "<name>.tmp" made two saves race and the loser hit WinError 5.
            fd, tmp_name = tempfile.mkstemp(
                dir=str(path.parent), prefix=path.name + ".", suffix=".tmp"
            )
            tmp = Path(tmp_name)
            try:
                with os.fdopen(fd, "w", encoding="utf-8") as handle:
                    handle.write(payload)
                # os.replace is atomic, but on Windows it can transiently fail with
                # PermissionError if another process holds the destination open (a reader,
                # or antivirus). Retry briefly before giving up.
                for attempt in range(5):
                    try:
                        os.replace(tmp, path)
                        return
                    except PermissionError:
                        if attempt == 4:
                            raise
                        time.sleep(0.05 * (attempt + 1))
            finally:
                try:
                    if tmp.exists():
                        tmp.unlink()
                except OSError:
                    pass

    @classmethod
    def _finish_load(cls, data: dict[str, Any]) -> PanelSettings:
        """Shared post-load fixups for the file and the database paths."""
        raw = cls.from_json_dict(data)
        # builtin_uefn removed — domain tools are Store plugins now.
        disabled = [
            g
            for g in (getattr(raw, "disabled_builtin_toolsets", None) or [])
            if str(g).strip() != "builtin_uefn"
        ]
        hidden = (
            []
            if "hidden_bundled_agent_profile_ids" not in data
            else list(getattr(raw, "hidden_bundled_agent_profile_ids", None) or [])
        )
        off = not bool(getattr(raw, "follow_code_off_migrated", False))
        return replace(
            raw,
            port=PANEL_LISTENER_PORT,
            disabled_builtin_toolsets=disabled,
            hidden_bundled_agent_profile_ids=hidden,
            follow_code_enabled=False if off else raw.follow_code_enabled,
            # The old default (2,500) held about 6 entries: a saved 2,500 counts as unset.
            memory_index_max_chars=(
                MEMORY_INDEX_DEFAULT_CHARS
                if raw.memory_index_max_chars == _OLD_MEMORY_INDEX_DEFAULT_CHARS
                else raw.memory_index_max_chars
            ),
            # The migrated flag rides along on the next real save(). Saving here made
            # load() a writer: a background thread loading a stale file could then
            # overwrite a newer save from another thread (lost update; seen with
            # enabled_uefn_plugins). ADR 0003 replaces this with per-key updates.
            follow_code_off_migrated=True,
        )

    @staticmethod
    def _validate_ai_fields(data: dict[str, Any]) -> None:
        from backend.workspace.ai_ignore import normalize_rules
        normalize_rules(data.get("ai_ignore_patterns", []))
        if not isinstance(data.get("ai_ignore_strict", False), bool):
            raise ValueError("Invalid AI file protection mode")

    @classmethod
    def _load_from_file(cls, *, fail_closed: bool = False) -> PanelSettings:
        path = default_app_data_dir() / "panel_settings.json"
        if not path.is_file():
            return cls()
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
            if not isinstance(data, dict):
                raise ValueError("Settings must be an object")
            from backend.agent.secrets import reject_api_key_fields

            if fail_closed:
                cls._validate_ai_fields(data)
            return cls._finish_load(reject_api_key_fields(data))
        except (json.JSONDecodeError, TypeError, ValueError):
            if fail_closed:
                raise
            return cls()

    @classmethod
    def load(cls, *, fail_closed: bool = False) -> PanelSettings:
        """Read settings. ADR 0003: rows in ducky.db, cached per process and
        revalidated with PRAGMA data_version; the legacy file is the rollback
        path (``DUCKY_STORE_BACKEND=files``)."""
        if not _settings_use_db():
            return cls._load_from_file(fail_closed=fail_closed)
        try:
            from backend.store.importers import phase1
            from backend.store.repos import settings as repo

            if fail_closed:
                from backend.store.repos import kv
                if kv.meta_get("imported:settings") is None:
                    cls._load_from_file(fail_closed=True)
            phase1.ensure("settings")
            rows, version = repo.load_fields_versioned()
            if fail_closed:
                cls._validate_ai_fields(rows)
            return replace(cls._finish_load(rows), _origin_version=version)
        except _StoreUnavailable:
            if fail_closed:
                raise
            return cls._load_from_file()


def panel_exe_dir() -> Path:
    """Directory containing the running panel (frozen) or repo when running as script."""
    import sys

    if getattr(sys, "frozen", False):
        return Path(sys.executable).resolve().parent
    return Path(__file__).resolve().parent.parent


_WORKSPACE_FOLDERS_TTL_S = 10.0
_workspace_folders_memo: dict[str, tuple[float, list[str]]] = {}


def workspace_folders(project_root: str) -> list[str]:
    """The folders Ducky's file tools reach for a project: its own root for a folder project
    (a repo's *.code-workspace or content/ dir must not reroute writes); an island's Verse
    workspace (Content, its digests, vproject). Kept for a few seconds: tool calls come in bursts."""
    root = (project_root or "").strip()
    if not root:
        return []
    import time as _time

    from frontend.project_kind import is_folder_project

    if is_folder_project(root):
        return [root]
    hit = _workspace_folders_memo.get(root)
    if hit and _time.monotonic() - hit[0] < _WORKSPACE_FOLDERS_TTL_S:
        return list(hit[1])
    from frontend.ui_web.verse_editor.lsp.verse_workspace import discover_verse_workspace

    ws = discover_verse_workspace(root, include_watch_files=False)
    paths = [f["path"] for f in (ws.get("workspace_folders") or []) if isinstance(f, dict) and f.get("path")]
    _workspace_folders_memo[root] = (_time.monotonic(), paths or [root])
    return list(paths or [root])


def apply_workspace_env(project_root: str) -> None:
    """Set UEFN_VSCODE_WORKSPACE_FOLDERS and project root for MCP + UEFN listener."""
    root = (project_root or "").strip()
    if not root:
        return
    import json as _json

    from frontend.project_kind import is_folder_project

    os.environ["UEFN_VSCODE_WORKSPACE_FOLDERS"] = _json.dumps(workspace_folders(root))
    os.environ["UEFN_DUCKY_PROJECT_ROOT"] = root
    if is_folder_project(root):
        return  # the island listener's config.json keeps the last island
    try:
        from frontend.atomic_json import write_json_atomic

        cfg_path = default_app_data_dir() / "config.json"
        existing: dict = {}
        if cfg_path.is_file():
            try:
                existing = _json.loads(cfg_path.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                existing = {}
        desired = dict(existing)
        desired["project_root"] = root
        desired.setdefault("port", PANEL_LISTENER_PORT)
        # config.json is the listener's projection of settings. Skip the write when
        # nothing changed: this used to fire (with a backup copy and an fsync) on
        # every 500 ms context-usage estimate while the user typed.
        if desired != existing:
            write_json_atomic(cfg_path, desired)
    except Exception:
        # The listener then keeps the previous project root: say so.
        _log.warning("listener config not written", exc_info=True)

