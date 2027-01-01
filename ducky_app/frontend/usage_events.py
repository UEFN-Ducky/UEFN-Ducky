"""The fixed list of anonymous usage events UEFN Ducky may report.

Every event is a name from ``EVENTS`` and props whose values are one of a short
enum or a bucket label. A prop that is not listed, a value outside its enum, or
free text of any kind is dropped here before it can be queued, and the Store
plugin checks the same list again on arrival. Nothing in this file can carry a
path, a project name, a message, an email or a hostname.
"""

from __future__ import annotations

import re
from typing import Any

# A bucket: (upper bound inclusive, label); the last entry's bound is None.
Buckets = tuple[tuple[float | None, str], ...]

VERSION_RE = re.compile(r"^\d+\.\d+\.\d+$")
# Catalog identifiers (tool, skill pack, plugin slug, error code): short slugs only.
SLUG_RE = re.compile(r"^[a-z0-9][a-z0-9_.-]{0,63}$")

DURATION_S: Buckets = ((10, "10s"), (60, "1m"), (300, "5m"), (1200, "20m"), (None, "more"))
TOOL_S: Buckets = ((1, "1s"), (10, "10s"), (60, "1m"), (None, "more"))
# How long a run lasted before it died (app_unclean_exit): a start-up crash is "1m".
DIED_AFTER_S: Buckets = ((60, "1m"), (300, "5m"), (1800, "30m"), (7200, "2h"), (28800, "8h"), (None, "more"))
UPTIME_S: Buckets = ((300, "5m"), (1800, "30m"), (7200, "2h"), (28800, "8h"), (None, "more"))
STUCK_S: Buckets = ((60, "60s"), (300, "5m"), (1200, "20m"), (None, "more"))
# turn.wait: seconds to a coding-agent turn's first output, and its longest silence.
WAIT_S: Buckets = ((3, "3s"), (10, "10s"), (30, "30s"), (120, "2m"), (None, "more"))
TOOL_CALLS: Buckets = ((0, "0"), (5, "1-5"), (20, "6-20"), (None, "more"))
NODES: Buckets = ((5, "1-5"), (20, "6-20"), (None, "more"))
STARTUP_S: Buckets = ((2, "2s"), (5, "5s"), (15, "15s"), (None, "more"))
IDLE_CPU_PCT: Buckets = ((1, "1pct"), (5, "5pct"), (None, "more"))
AGENTS_N: Buckets = ((0, "0"), (1, "1"), (4, "2-4"), (None, "more"))
MEMORY_MB: Buckets = ((500, "500mb"), (1024, "1gb"), (2048, "2gb"), (None, "more"))
INSTALL_AGE_S: Buckets = ((86400, "day0"), (7 * 86400, "week1"), (30 * 86400, "month1"), (None, "older"))
# A source-control push or pull (save, check-in, sync and map reload).
REVISION_S: Buckets = ((10, "10s"), (60, "1m"), (180, "3m"), (None, "more"))
# Remote View: offer to a live peer link.
CONNECT_MS: Buckets = ((1000, "1s"), (3000, "3s"), (10000, "10s"), (None, "more"))
# Remote View stream health, as the viewer measures it (getStats / input echo / page timing).
FPS: Buckets = ((14.99, "under15"), (29.99, "15-30"), (None, "30+"))
LAG_MS: Buckets = ((50, "50ms"), (150, "150ms"), (400, "400ms"), (None, "more"))
JITTER_MS: Buckets = ((10, "10ms"), (30, "30ms"), (100, "100ms"), (None, "more"))
LOSS_PCT: Buckets = ((0, "0"), (1, "1pct"), (5, "5pct"), (None, "more"))
FREEZES: Buckets = ((0, "0"), (3, "1-3"), (None, "more"))
BITRATE_KBPS: Buckets = ((500, "500kbps"), (2000, "2mbps"), (5000, "5mbps"), (None, "more"))
# Frame height to a resolution label: anything over 720 lines reads as 1080p.
RES_HEIGHT: Buckets = ((480, "480p"), (720, "720p"), (None, "1080p"))
DROPPED: Buckets = ((0, "0"), (5, "1-5"), (None, "more"))
# pc.gpu_full: the card's dedicated memory, and UEFN's / Ducky's share of it (GB).
GPU_TOTAL_GB: Buckets = ((4, "4gb"), (6, "6gb"), (8, "8gb"), (10, "10gb"), (12, "12gb"), (16, "16gb"), (None, "more"))
GPU_UEFN_GB: Buckets = ((1.99, "<2gb"), (3.99, "<4gb"), (5.99, "<6gb"), (7.99, "<8gb"), (None, "more"))
GPU_DUCKY_GB: Buckets = ((0.249, "<0.25gb"), (0.499, "<0.5gb"), (0.999, "<1gb"), (None, "more"))
# Ducky-Launcher.exe: page painted against the 1.1 s goal and
# its 1.3 s outer limit; the bare window shown against the 0.1 s goal.
VERSE_BUILD_S: Buckets = ((30, "30s"), (60, "1m"), (180, "3m"), (None, "more"))
# UEFN memory (GB): growth since its island loaded, or RAM given back.
UEFN_GB: Buckets = ((1, "1gb"), (4, "4gb"), (16, "16gb"), (64, "64gb"), (None, "more"))
LEASE_S: Buckets = ((5, "5s"), (30, "30s"), (90, "90s"), (None, "more"))
# Characters in one answer (Nov 16 2026: describe_toolset ran up to 284,817).
ANSWER_CHARS: Buckets = ((10000, "10k"), (50000, "50k"), (150000, "150k"), (None, "more"))
PAINTED_MS: Buckets = ((500, "500ms"), (1100, "1100ms"), (1300, "1300ms"), (2000, "2000ms"), (None, "more"))
WINDOW_MS: Buckets = ((100, "100ms"), (300, "300ms"), (1000, "1000ms"), (None, "more"))
# Why an older launch ran the Python window, "none" when it did not (old events still arrive).
LAUNCHER_FALLBACKS = (
    "none", "webview2", "protocol", "crash_loop", "no_hello", "start_error",
    "timeout", "spawn_error", "no_exe", "crash_loop_active", "launcher_fallback", "exit_other", "other",
    *(f"crash_loop.{s}" for s in ("port_blocked", "import_error", "permission", "memory", "other")),
)
# Every remote.* event: which viewer, on what network, which viewer build.
REMOTE_COMMON: dict[str, Any] = {
    "client": ("android_app", "phone_web", "tablet_web", "desktop_web"),
    "net": ("wifi", "cell", "ethernet", "unknown"),
    "viewer_version": ("version",),
}

PROVIDERS = ("claude", "codex", "cursor", "ollama", "ducky_ai", "other")
# The first-run setup's Connect AI step: which AI, and how it ended up connected (or not).
SETUP_AI_PROVIDERS = ("claude", "codex", "gemini", "cursor", "ollama", "ducky_ai", "other")
SETUP_AI_STATES = ("plan", "key", "account", "not_logged_in", "not_installed", "none")
# The first-run setup's "Where did you hear about us?": one event per box ticked.
SETUP_SOURCES = ("youtube", "tiktok", "discord", "x", "reddit", "google", "epic_forums", "friend", "other")
# The 0–5 star rating shown once the first-run setup is finished.
SETUP_STARS = ("0", "1", "2", "3", "4", "5")
# ...and why a low rating was low, when one was picked: stars alone never said what to fix.
SETUP_RATING_WHY = ("ai", "slow", "steps", "broke", "other")
# What the person answered the low-memory card at start, or "auto" when it went on by itself.
LOW_MEMORY_ANSWERS = ("retry", "continue", "cancel", "auto")
MODEL_FAMILIES = ("claude", "gpt", "gemini", "ollama", "ducky_ai", "other")
YES_NO = ("yes", "no")
GATEWAY_RESULTS = ("ok", "bad_key", "no_access", "network", "rate_limit", "plan", "other")
WHERE = ("agent", "ui", "bridge", "uefn", "store", "sync", "workflow", "other")
# What kind of failure an error was, read from its message on the PC (the message never leaves).
ERROR_KINDS = ("session_dead", "busy", "timeout", "offline", "rate_limit", "auth", "too_long", "bad_picture",
               "bad_request", "server_error", "memory", "permission", "not_found", "crash", "port_blocked",
               "other")
# boot_report stages (the old Python window's names; the Rust backend's are launch, hello and
# page_started, then the window's own: WebView2 up, the page loaded, failed or never there, or
# no window yet, in the tray); a run's furthest one is sent with app_unclean_exit.
BOOT_STAGES = ("launch", "handoff", "handoff_exit", "reclaim_claim", "webview_import_patches",
               "import_panel_api", "db_backup", "panel_api_init", "http_server", "hello", "create_window",
               "ready_for_webview_start", "window_shown", "page_started", "webview_ready", "page_loaded",
               "page_error", "page_missing", "in_tray", "other")
# Why a tool call failed: run_agent_command's "fail" word, refused = answered {"ok": false} / "ERROR".
TOOL_FAILS = ("exit_nonzero", "busy", "not_approved", "timeout", "not_found", "refused", "error")
# What a refused or failed call's answer was about (tool.call no; no_kind reads it on the PC,
# the answer never leaves). "refused" alone covered a path outside the project, a plan step
# that is not there and UEFN being closed alike (Nov 2026: 380 unreal__call_tool refusals).
# editor_error: Epic's tool ran and failed inside UEFN (epic_fail_word in mcp/nested.rs).
# script_error: UEFN ran the agent's Python and the script itself raised.
NO_KINDS = ("folder", "missing", "args", "offline", "busy", "big", "lane", "rule", "timeout", "editor_error",
            "script_error", "other")
# What a turn waited on during its longest silence (turn.wait why; StallNotice.waits).
WAIT_WHY = ("start", "model", "tool", "compacting", "compacting_idle", "other")
# How the launch before this one ended (app.ended how; boot_report.previous_how).
APP_ENDS = ("closed", "handoff", "stopped", "restart", "signout", "launcher", "running", "starting",
            "native", "fatal", "stuck", "alive")
# What a terminal command was, from its first words (cmd_kind); the command never leaves.
CMD_KINDS = ("test", "build", "git", "install", "script", "other")
# Tools whose tool.call carries cmd.
COMMAND_TOOLS = frozenset({"ducky_terminal_run", "sandbox_run"})
# Why a push or pull did not go through: what stopped it before trying, else ERROR_KINDS.
REVISION_BLOCKS = ("behind", "conflict_markers", "locked", "both_changed", "conflict_dialog", "needs_save",
                   "no_island", "repo_read")
# ...and why one that tried failed: the check-in itself, or the save before it.
REVISION_REASONS = (REVISION_BLOCKS + ("check_in", "save_failed")
                    + tuple(k for k in ERROR_KINDS if k not in REVISION_BLOCKS))
TABS = ("chat", "editor", "terminal", "plan", "usage", "settings", "discord", "plugin",
        "ducky-profile", "changes", "workflows", "store", "browser", "forge")

# Every batch's platform (usage_stats.platform_label): the Store splits PCs, errors, tool calls
# and turns by it, so a break reads as Windows, Linux or macOS.
PLATFORMS = ("windows-x64", "windows-arm64", "linux-x64", "linux-arm64", "macos-arm64", "macos-x64", "other")

# Which of the site's two storage hosts a download used: its usual one, or the second.
STORAGE_HOSTS = ("main", "alt")

# Sandbox walls, the VM and images (api/usage_events.rs sandbox_*): this PC's os and arch.
SANDBOX_OS = ("windows", "macos", "linux", "other")
SANDBOX_ARCH = ("x64", "arm64", "other")
# perf.sample: the sandbox apps' and the VM's memory, and the containers the meter last saw.
SANDBOX_MB: Buckets = ((500, "500mb"), (2048, "2gb"), (8192, "8gb"), (None, "more"))
SANDBOX_N: Buckets = ((0, "0"), (1, "1"), (4, "2-4"), (None, "more"))

# name -> {prop: enum tuple | ("bucket", Buckets, source numeric prop) | ("slug",) | ("version",)}
EVENTS: dict[str, dict[str, Any]] = {
    "app.open": {
        "version": ("version",),
        "os": ("win10", "win11", "linux", "macos", "other"),
        "install_age": ("bucket", INSTALL_AGE_S, "install_age_s"),
    },
    "app.heartbeat": {"uefn_up": YES_NO},
    "app.close": {"uptime": ("bucket", UPTIME_S, "uptime_s")},
    # Every start says how the launch before it ended, the clean ones too: app_unclean_exit
    # is one bucket, and nothing gave the share of launches it stands for.
    "app.ended": {"how": APP_ENDS, "uptime": ("bucket", DIED_AFTER_S, "uptime_s"), "v": ("version",)},
    # One per window launch with native_launcher on/auto: who drew it, how fast, why it fell back.
    "launcher.start": {
        "mode": ("native", "python"),
        "fallback": LAUNCHER_FALLBACKS,
        "painted_ms": ("bucket", PAINTED_MS, "painted_ms"),
        "window_ms": ("bucket", WINDOW_MS, "window_ms"),
    },
    "update.installed": {"from": ("version",), "to": ("version",)},
    # A download whose connection kept failing on one storage host (the other is tried next):
    # which host, where it failed, and for an update whether it was the pack or Setup.
    "update.download_fail": {"host": STORAGE_HOSTS, "stage": ("connect", "read", "http"), "what": ("pack", "setup")},
    "sync.download_fail": {"host": STORAGE_HOSTS, "stage": ("connect", "read")},
    # A check that worked after one failed this session (once a day): a blip, not a stuck PC.
    "update.check_recovered": {"v": ("version",)},
    "update.check": {
        "status": ("none", "no_release", "up_to_date", "update_available", "paused", "error"),
        "channel": ("installed", "portable", "dev"),
        "pack": YES_NO,
    },
    "setup.step": {"step": ("welcome", "plugins", "connect_ai", "defaults", "done", "closed", "skipped")},
    "setup.first_message": {"within": ("first_session", "later")},
    "setup.plugin": {"plugin_id": ("slug",), "ok": YES_NO},
    "setup.ai": {"provider": SETUP_AI_PROVIDERS, "state": SETUP_AI_STATES},
    "setup.source": {"source": SETUP_SOURCES},
    "setup.rating": {"stars": SETUP_STARS, "why": SETUP_RATING_WHY},
    "tour.end": {"tour": ("slug",), "how": ("done", "skipped"), "at": ("slug",)},
    "uefn.connect": {"ok": YES_NO, "reason": ("lost", "port_busy", "not_running", "listener_missing", "timeout", "other")},
    "uefn.popup_watchdog": {"kind": ("save", "lone_ok", "other")},
    "agent.login": {"provider": PROVIDERS, "ok": YES_NO, "reason": ("no_cli", "auth", "network", "other")},
    "chat.turn": {
        "provider": PROVIDERS,
        "model_family": MODEL_FAMILIES,
        "outcome": ("ok", "error", "stopped", "stuck", "timeout", "limit", "login", "interrupted", "other"),
        "duration": ("bucket", DURATION_S, "duration_s"),
        "tool_calls": ("bucket", TOOL_CALLS, "tool_calls_n"),
        "kind": ERROR_KINDS,  # failed turns only
        # Failed turns only: why, from a fixed list (turn_reason); cli_exit_<code> keeps the exit code.
        "reason": ("slug",),
        "v": ("version",),
        # Failed tool calls in the turn; a command that exited non-zero is not one.
        "tool_fails": ("bucket", TOOL_CALLS, "tool_fails_n"),
    },
    # fail: failed calls only. cmd: COMMAND_TOOLS only. after_fail: sent only as "yes" (this
    # chat's last call of the tool failed), so a retry that works reads as a recovery.
    "tool.call": {"tool": ("slug",), "ok": YES_NO, "duration": ("bucket", TOOL_S, "duration_s"),
                  "fail": TOOL_FAILS, "cmd": CMD_KINDS, "after_fail": ("yes",),
                  # Failed calls only: exit_code (ran, exited non-zero), refused (a rule said no), error.
                  "why": ("exit_code", "refused", "error"),
                  # Refused and failed calls only: what the tool's "no" was about.
                  "no": NO_KINDS,
                  # Failed unreal__call_tool calls only: Epic's tool that failed (addtoscenefromclass).
                  "inner": ("slug",)},
    # One per coding-agent turn: chat.turn has the turn's length, nothing said how long the
    # person looked at a chat doing nothing (Nov 21 2026: a minute of compacting, unseen).
    "turn.wait": {"provider": PROVIDERS, "first": ("bucket", WAIT_S, "first_s"),
                  "quiet": ("bucket", WAIT_S, "quiet_s"), "why": WAIT_WHY, "v": ("version",)},
    "skill.used": {"skill": ("slug",)},
    "workflow.run": {"outcome": ("ok", "error", "stopped"), "nodes": ("bucket", NODES, "nodes_n")},
    "plugin.install": {"plugin_id": ("slug",)},
    "plugin.remove": {"plugin_id": ("slug",)},
    "feature.open": {"tab": TABS},
    # at: the Ducky function an uncaught exception came from (backend.bridge.revive._run).
    # stage, uptime, how: app_unclean_exit only (the dead run's last boot stage, how long it ran
    # and how it ended).
    "error.code": {"code": ("slug",), "where": WHERE, "kind": ERROR_KINDS, "version": ("version",), "at": ("slug",),
                   "stage": BOOT_STAGES, "uptime": ("bucket", DIED_AFTER_S, "uptime_s"), "how": APP_ENDS,
                   # agent_crash only: whether the reply had started streaming, and the version of the
                   # plugin the provider comes from (Ducky Auto), when it is one.
                   "first_token": ("y", "n"), "plugin_v": ("version",),
                   # net_fail update_check only: the session's first check or a later one.
                   "attempt": ("first", "later"),
                   # app_unclean_exit: the dead run's app and WebView2 memory at its last heartbeat.
                   "memory": ("bucket", MEMORY_MB, "memory_mb"), "webview": ("bucket", MEMORY_MB, "webview_mb"),
                   # ...and every agent process Ducky started (boot.json heartbeat agents_mb), a bucket only.
                   "agents": ("bucket", MEMORY_MB, "agents_mb"),
                   # net_fail only: where the request to the site died (net_access.NET_STAGES) and how the PC routes.
                   "net_stage": ("dns", "connect", "tls", "proxy", "timeout", "http", "other"),
                   "proxy": ("none", "static", "pac"),
                   # usage_batch_refused: the Store's one-word reason (usage_stats.reason_token).
                   # net_fail with net_stage http: the site's answer, http_<status>.
                   "reason": ("slug",)},
    # tool: the call that hung (outside agents' calls; Ducky's own agent hangs as a whole turn).
    "agent.stuck": {"provider": PROVIDERS, "after": ("bucket", STUCK_S, "after_s"), "tool": ("slug",),
                    "v": ("version",), "where": ("lease", "connect", "call", "sequence")},
    "ui.crash": {"code": ("slug",)},
    # Source control (Unreal Revision Control): one per push or pull, never a path or a message.
    "revision.op": {"op": ("push", "pull"), "outcome": ("ok", "up_to_date", "blocked", "fail"),
                    "reason": REVISION_REASONS, "took": ("bucket", REVISION_S, "took_s")},
    # Remote View: the PC's answer to a viewer's offer, then the viewer's link reports.
    "remote.connect": {"outcome": ("ok", "timeout", "error", "bad_offer", "old_protocol"), **REMOTE_COMMON},
    "remote.link": {"link": ("connecting", "live", "reconnecting", "failed", "other"),
                    "candidate": ("host", "srflx", "prflx", "relay", "other"),
                    "connect": ("bucket", CONNECT_MS, "connect_ms"), **REMOTE_COMMON},
    # One sample of a live stream's health (the viewer sends one every so often while live).
    "remote.quality": {"fps": ("bucket", FPS, "fps_n"), "rtt": ("bucket", LAG_MS, "rtt_ms"),
                       "jitter": ("bucket", JITTER_MS, "jitter_ms"), "loss": ("bucket", LOSS_PCT, "loss_pct"),
                       "freezes": ("bucket", FREEZES, "freezes_n"),
                       "bitrate": ("bucket", BITRATE_KBPS, "bitrate_kbps"),
                       "res": ("bucket", RES_HEIGHT, "height_px"), **REMOTE_COMMON},
    # Remote control: tap/key to the PC's echo, and inputs that never arrived.
    "remote.input": {"lag": ("bucket", LAG_MS, "lag_ms"), "dropped": ("bucket", DROPPED, "dropped_n"),
                     **REMOTE_COMMON},
    # Open to first video frame, and the viewer page's own load.
    "remote.load": {"first_frame": ("bucket", CONNECT_MS, "first_frame_ms"),
                    "page": ("bucket", CONNECT_MS, "page_ms"), **REMOTE_COMMON},
    # A session's end: why, how long it lasted, and where a link that never came up died.
    "remote.end": {"why": ("user", "network", "pc_closed", "background", "crash", "other"),
                   "length": ("bucket", DURATION_S, "length_s"),
                   "fail_stage": ("signaling", "ice_gather", "ice_check", "dtls", "datachannel", "none"),
                   **REMOTE_COMMON},
    # One per graphics-memory spell (low_memory.check_gpu), also when its warnings are off:
    # the card's size, which kind of program filled it (usage_stats.gpu_full), never a name.
    "pc.gpu_full": {"total": ("bucket", GPU_TOTAL_GB, "total_gb"),
                    "top": ("uefn", "ducky", "browser", "game", "overlay", "other"),
                    "uefn": ("bucket", GPU_UEFN_GB, "uefn_gb"), "ducky": ("bucket", GPU_DUCKY_GB, "ducky_gb"),
                    "muted": ("y", "n")},
    # The low-memory card shown before the app starts: what the person chose.
    "pc.low_memory_start": {"answer": LOW_MEMORY_ANSWERS},
    # API gateways (providers._UsageTrackingProvider): a key test, a turn that failed, a reply
    # that stopped for a reason other than its end. plugin_v: the gateway plugin's version.
    "gateway.connect": {"provider": ("slug",), "result": GATEWAY_RESULTS, "plugin_v": ("version",)},
    "gateway.turn_fail": {"provider": ("slug",), "stage": ("before_output", "after_output"),
                          "reason": ("slug",), "retried": ("0", "1", "2", "3"), "switched": ("y", "n"),
                          "plugin_v": ("version",)},
    "gateway.response": {"provider": ("slug",), "stop": ("safety", "max_tokens", "recitation", "other"),
                         "plugin_v": ("version",)},
    # UEFN's own behaviour, for the Epic feedback report (frontend/uefn_events.py sends them).
    # uefn: the UEFN release ("43.10", from Engine/Build/Build.version), so a problem reads per release.
    # An Epic UEFN call hit its own deadline (client_pool): why it had not answered.
    "epic.deadline": {"reason": ("popup", "editor_busy", "no_answer"), "heavy": ("y", "n"),
                      "steps": ("one", "many"), "uefn": ("slug",)},
    # A UEFN window that held a call or a Verse build, by the kind its title reads as.
    "uefn.popup": {"kind": ("verse_error", "save", "checkout", "message", "crash", "other"),
                   "during": ("call", "build"), "uefn": ("slug",)},
    # One workspace_compile_verse: how it ended and how long it took.
    "verse.build": {"result": ("ok", "errors", "popup", "still_building", "offline"),
                    "took": ("bucket", VERSE_BUILD_S, "took_s"), "uefn": ("slug",)},
    # UEFN's growth since its island loaded, and what freeing its idle RAM gave back.
    "uefn.memory": {"grown": ("bucket", UEFN_GB, "grown_gb"), "freed": ("bucket", UEFN_GB, "freed_gb"),
                    "uefn": ("slug",)},
    # Epic's MCP port, once per UTC day per state.
    "epic.status": {"state": ("online", "unreachable", "disabled", "port_taken", "other_editor", "other"),
                    "uefn": ("slug",)},
    # A chat that waited for another chat's editor lease, and whether it got it.
    "editor.lease": {"outcome": ("waited", "gave_up"), "waited": ("bucket", LEASE_S, "waited_s")},
    # Learning Epic's tools: how big a list_toolsets / describe_toolset answer was.
    "epic.describe": {"tool": ("list_toolsets", "describe_toolset", "describe_toolsets", "describe_tools"),
                      "size": ("bucket", ANSWER_CHARS, "chars_n"), "uefn": ("slug",)},
    # Epic answers that read as success but are not: an empty property read, a Verse string
    # Python can't read.
    "epic.answer": {"kind": ("empty_props", "verse_string"), "uefn": ("slug",)},
    # The walls a chat's sandbox got (once per chat per run), why native walls were missing,
    # and who holds the memory caps.
    "sandbox.walls": {
        "level": ("native", "vm", "missing", "off"),
        "backend": ("slug",),
        "why": ("", "build", "wsl", "virtualization", "macos", "bwrap", "apparmor", "podman", "selftest"),
        "caps": ("total", "each", "watched", "other"),
        "os": SANDBOX_OS, "arch": SANDBOX_ARCH,
    },
    "sandbox.vm": {"what": ("setup", "start", "box", "image", "other"), "ok": YES_NO,
                   "time": ("<10s", "<1m", "<5m", "5m+"), "os": SANDBOX_OS, "arch": SANDBOX_ARCH},
    # An image, stack, kube, cluster or network tool call, or a row action.
    "sandbox.images": {"kind": ("run", "build", "stack", "kube", "k8s", "network", "start", "remove",
                                "image_remove", "other"),
                       "ok": YES_NO, "os": SANDBOX_OS, "arch": SANDBOX_ARCH},
    # A walls helper exited 125: MXC's error class as a slug (code_of).
    "sandbox.walls_failed": {"word": ("slug",), "os": SANDBOX_OS, "arch": SANDBOX_ARCH},
    "sandbox.cap_hit": {"kind": ("container", "app", "budget", "sockets", "other"),
                        "by": ("os", "watchdog", "other")},
    "sandbox.limits": {"what": ("row", "budget", "other"), "by": ("agent", "person", "other")},
    # One line of the PC check (sandbox::check): which line, whether it passed, the walls level.
    "sandbox.check": {"line": ("walls", "files", "local", "limits", "engine", "image", "cap", "stack", "kube",
                               "cluster", "other"),
                      "ok": YES_NO, "level": ("native", "vm", "missing", "off", "unknown", "other"),
                      "os": SANDBOX_OS, "arch": SANDBOX_ARCH},
    "perf.sample": {
        "startup": ("bucket", STARTUP_S, "startup_s"),
        "idle_cpu": ("bucket", IDLE_CPU_PCT, "idle_cpu_pct"),
        "memory": ("bucket", MEMORY_MB, "memory_mb"),
        "agents": ("bucket", AGENTS_N, "agents_running_n"),
        "sandbox_apps": ("bucket", SANDBOX_MB, "sandbox_apps_mb"),
        "sandbox_vm": ("bucket", SANDBOX_MB, "sandbox_vm_mb"),
        "sandbox_containers": ("bucket", SANDBOX_N, "sandbox_containers_n"),
        # Over 5% idle CPU only: the busiest thread's name as a slug (usage_stats.thread_slug).
        "hot": ("slug",),
    },
}

# Events the panel UI may report through ``usage_track`` (everything else is backend-only).
UI_EVENTS = frozenset({"feature.open", "setup.step", "setup.ai", "setup.source", "setup.rating", "tour.end"})

# Setup, the web installer and the uninstaller (release/installer/host) report setup.open,
# setup.install, setup.result, setup.close, setup.launch and uninstall.done under the same install id
# (kept in HKCU\Software\UEFN Ducky, see usage_stats); the Store's list in
# plugin-uefn-ducky-store src/usage.rs holds those too.


def bucket(value: Any, buckets: Buckets) -> str | None:
    try:
        n = float(value)
    except (TypeError, ValueError):
        return None
    if n != n:  # NaN
        return None
    for bound, label in buckets:
        if bound is None or n <= bound:
            return label
    return None


def yes_no(value: Any) -> str:
    if isinstance(value, str):
        return "yes" if value.strip().lower() in ("yes", "true", "1", "ok") else "no"
    return "yes" if value else "no"


def slug(value: Any) -> str | None:
    s = str(value or "").strip().lower()
    return s if SLUG_RE.match(s) else None


def validate(name: str, props: dict[str, Any] | None = None) -> dict[str, str] | None:
    """The cleaned props for ``name``, or None when the name is unknown.

    Unknown props are dropped; a listed prop with a value outside its enum or
    bucket is dropped too. Bucket props accept the raw number under their source
    name (``duration_s``) or the label itself under the prop name (``duration``).
    """
    spec = EVENTS.get(str(name or ""))
    if spec is None:
        return None
    raw = props if isinstance(props, dict) else {}
    out: dict[str, str] = {}
    for prop, rule in spec.items():
        if rule == YES_NO:
            if prop in raw:
                out[prop] = yes_no(raw[prop])
            continue
        kind = rule[0]
        if kind == "bucket":
            _, buckets, source = rule
            label: str | None = None
            if source in raw:
                label = bucket(raw[source], buckets)
            elif prop in raw and any(raw[prop] == lab for _, lab in buckets):
                label = str(raw[prop])
            if label is not None:
                out[prop] = label
            continue
        if kind == "slug":
            if prop in raw:
                s = slug(raw[prop])
                if s is not None:
                    out[prop] = s
            continue
        if kind == "version":
            v = str(raw.get(prop) or "").strip()
            if VERSION_RE.match(v):
                out[prop] = v
            continue
        # A plain enum.
        if prop in raw:
            v = str(raw[prop] or "").strip().lower()
            if v in rule:
                out[prop] = v
    return out


def provider_of(coding_agent: str = "", provider: str = "") -> str:
    """One of PROVIDERS for a chat's coding agent / model provider."""
    agent = (coding_agent or "").strip().lower()
    if agent in ("claude_code", "claude"):
        return "claude"
    if agent in ("codex", "cursor"):
        return agent
    p = (provider or "").strip().lower()
    if p in ("ollama",):
        return "ollama"
    if p in ("ducky_ai", "duckyai", "ducky-ai", "ducky"):
        return "ducky_ai"
    if agent and agent != "ducky":
        return "other"
    if p in ("anthropic",):
        return "claude"
    if p in ("openai",):
        return "codex"
    return "other" if p else "ducky_ai"


def model_family(model: str = "", provider: str = "") -> str:
    m = (model or "").strip().lower()
    if m.startswith("claude") or provider == "anthropic":
        return "claude"
    if m.startswith(("gpt", "o1", "o3", "o4")) or provider == "openai":
        return "gpt"
    if m.startswith("gemini") or provider == "google":
        return "gemini"
    if provider == "ollama":
        return "ollama"
    if provider in ("ducky_ai", "ducky"):
        return "ducky_ai"
    return "other"


def where_of(source: str) -> str:
    """Map an error log source tag to the ``where`` enum."""
    tokens = [t for t in re.split(r"[^a-z0-9]+", (source or "").strip().lower()) if t]

    def has(*starts: str) -> bool:
        return any(tok.startswith(starts) for tok in tokens)

    if has("bridge", "listener", "mcp", "daemon"):
        return "bridge"
    if has("agent", "model", "llm", "stream", "coding"):
        return "agent"
    if has("uefn", "verse", "fortnite", "toolset"):
        return "uefn"
    if has("store", "plugin", "install"):
        return "store"
    if has("sync", "account", "duckyos", "remote"):
        return "sync"
    if has("workflow", "automation"):
        return "workflow"
    if has("ui", "panel", "webview", "window", "chat"):
        return "ui"
    return "other"


# First match wins: "timed out waiting for listener idle" is busy, "503 overloaded" a rate limit.
_KIND_RULES: tuple[tuple[str, re.Pattern[str]], ...] = tuple(
    (kind, re.compile(pattern))
    for kind, pattern in (
        # WinError 10013 (a port Windows reserved or a firewall holds): first, because its English
        # text says "forbidden" (auth) and its French one "permission".
        ("port_blocked", r"winerror 10013|wsaeacces|\b10013\b"),
        ("session_dead", r"session unavailable|taskgroup|session (is )?closed"),
        ("busy", r"\bbusy\b|waiting for listener idle"),
        ("timeout", r"timed? ?out\b|timeout"),
        ("offline", r"not reachable|offline|connection (refused|reset|aborted)|winerror 100(54|61)"),
        ("rate_limit", r"\b429\b|rate.?limit|overloaded|usage limit"),
        ("auth", r"\b40[13]\b|unauthori[sz]ed|forbidden|not logged in|authentication|invalid api key"),
        # Two 400s told apart from the rest: the chat outgrew the model's window, a picture was refused.
        ("too_long", r"context.?(window|length)|prompt is too long|too many tokens|maximum context|string too long"),
        ("bad_picture", r"\bimage\b.{0,80}(exceed|too (big|large)|invalid|dimension|format|could not|unsupported)"
                        r"|invalid.?image|image_url|image\.source"),
        ("bad_request", r"\b400\b|invalid_request|bad request"),
        ("server_error", r"\b50[0-4]\b|internal server error|bad gateway"),
        ("memory", r"memoryerror|out of memory|\boom\b"),
        ("permission", r"permission denied|access is denied|permissionerror|winerror 5\b"),
        ("not_found", r"not found|no such file|filenotfounderror|does not exist"),
        # A turn that died before its first tool call: Ducky's MCP tools never connected, or the
        # CLI quit. The Store takes only ERROR_KINDS words, so these read as offline and crash.
        ("offline", r"tools didn.t connect|mcp (server )?(failed|error)|mcp server .{0,40}fail"
                    r"|could not connect to (ducky|mcp)"),
        ("crash", r"exited unsuccessfully|exited with code|process exited"),
        ("crash", r"traceback|crash|exit code|exited with"),
    )
)


def kind_of(message: str) -> str:
    """One of ERROR_KINDS for an error message; only this word is reported."""
    text = (message or "").lower()
    for kind, rule in _KIND_RULES:
        if rule.search(text):
            return kind
    return "other"


# What a tool's "no" was about (tool.call no): first match wins.
_NO_RULES: tuple[tuple[str, re.Pattern[str]], ...] = tuple(
    (word, re.compile(pattern))
    for word, pattern in (
        # The plan tools' own refusals first: they quote step and plan titles, which read as anything.
        ("busy", r"another seat is saving|database is locked"),
        ("offline", r"plugin checks on your files could not run"),
        ("rule", r"team works in one plan|team's plan “|open steps in \d+ plans|already has an open plan|can't rewrite chat"
                 r"|sub plan itself takes notes|within your own sub plan|nested subplans are unfinished|its own sub-steps"
                 r"|under itself or|waits for `|has no steps\. add|the person said no|can't tick: plugin checks|kept in files here"),
        ("big", r"exceeds maximum allowed tokens|too (large|big|long)"),
        ("folder", r"outside (the )?(allowed|open)|read-only here"),
        ("lane", r"belongs to|another ducky|locked by|is locked"),
        ("offline", r"listener is not running|not (running|connected|reachable)|unreachable|unavailable"
                    r"|connection (failed|refused)|is (closed|not open)"),
        ("args", r"missing required|required parameter|field required|validation error|invalid|parameter error"
                 r"|old_(text|string)|appears \d+ times|must (be|identify)"
                 r"|\b(\w*ids?|content|title|name|path|query|message|nodes) (is |are )?required|not an integer|pass one id"
                 r"|already on that chat"),
        ("busy", r"editor busy|is busy|still (running|building)|wait for the current|popup|dialog"),
        ("timeout", r"timed out|timeout"),
        ("missing", r"http 4(04|10)\b|page had no text|not found|no such|unknown tool|does not exist|no step|no section|has no plan\b"),
        ("rule", r"\brefused\b|\bnever\b|not allowed|not an allowed|was not in (the last|this chat's)|stop: this exact call|denied for this ducky"),
    )
)


def no_kind(answer: str) -> str:
    """One of NO_KINDS for a tool's refusal or error text; only this word is reported."""
    text = (answer or "")[:500].lower()
    for word, rule in _NO_RULES:
        if rule.search(text):
            return word
    return "other"


# Why a chat turn failed (chat.turn reason): first match wins; cli_exit gets the code appended.
_TURN_REASONS: tuple[tuple[str, re.Pattern[str]], ...] = tuple(
    (reason, re.compile(pattern))
    for reason, pattern in (
        # Ducky Auto kept to the person's logins. First: what it quotes reads as anything.
        ("logins_only", r"only use my logins is on"),
        # Gemini's 400 when a turn's tool answers do not match its tool calls.
        ("fc_mismatch", r"function response parts"),
        ("tool_restart", r"tool server restarted while this call"),
        ("mcp_connect", r"mcp server .{0,40}fail|mcp (server )?(failed|error)|tools didn.t connect"
                        r"|could not connect to (ducky|mcp)"),
        ("session_resume", r"no conversation found|resum(e|ing) (the )?session|session .{0,20}resume|--resume"),
        ("context_full", r"context.?(window|length)|prompt is too long|too many tokens|maximum context|longer than they can read"),
        ("cli_exit", r"exit(ed)? (unsuccessfully )?\(?(with )?code:? ?-?(?P<code>\d+)"),
        ("network", r"not reachable|offline|network|connection (refused|reset|aborted)|econnreset|getaddrinfo"
                    r"|winerror 100(54|61)|incompleteread"),
        ("auth", r"\b40[13]\b|unauthori[sz]ed|not logged in|authentication|invalid api key"),
        ("empty", r"no captured reply|empty (reply|response)|no output"),
        # A gateway's own start-up failures (Nov 11 2026: 35 Cursor turns failed within 10 s and
        # every one read "other"). The specific ones first; "sdk request failed" is what is left.
        # Ducky Auto with no other AI to pick from (its own words since 1.14.6, and before).
        ("no_model", r"no \w* ?model selected|no ai is connected|no gateway has models"),
        ("no_models", r"sent no list of models"),
        ("not_loaded", r"gateway is not loaded"),
        ("sdk_setup", r"sdk was not found|could not be set up|node\.js .{0,40}not found"),
        ("plan", r"payment required|plan does not include|no usage left|used your ducky ai"),
        ("rate_limit", r"\b429\b|rate.?limit|usage limit"),
        ("model_not_found", r"model was not found|model .{0,40}not (found|available)"),
        ("http", r"\b(?:http|api error:?|status(?: code)?:?) ?(?P<code>[1-5]\d\d)\b"),
        ("sdk_request", r"sdk request failed"),
        # runner.py: a setup step (login check, prompt build) that never finished.
        ("stuck_start", r"stuck on .{0,80}before the agent started"),
        # agent_turns.state._push_agent_stopped's own words when the turn gave no detail.
        ("no_detail", r"agent (errored|timed out) before finishing"),
        # The runner's fallback when the CLI ended without a word: `<agent_id> <reason>`.
        ("no_text", r"^\s*[a-z0-9_-]+ (error|timeout|failed)\s*$"),
    )
)
TURN_REASONS = ("fc_mismatch", "tool_restart", "mcp_connect", "cli_exit", "session_resume", "context_full", "network", "auth", "empty",
                "no_model", "sdk_setup", "plan", "rate_limit", "model_not_found", "http", "sdk_request",
                "stuck_start", "no_detail", "no_text", "logins_only", "no_models", "not_loaded", "no_answer", "model_failed", "exc", *(k for k in ERROR_KINDS if k not in ("auth", "rate_limit", "other")),
                "other")


# Read only when neither a reason nor a kind fits: Ducky Auto's own frame around a model's error
# says at least that much (Jan 1 2027: all its crashes read "other").
_FRAME_WORDS = (("no_answer", re.compile(r"no model answered|\bempty answer\b")),
                ("model_failed", re.compile(r"^ducky auto: .{1,200} failed: ")))
# A slip in code that names its class (KeyError: 'id'). A fixed list: any other word before a
# colon could be the person's.
_CLASS_NAMED = re.compile(r"\b((?:key|index|type|value|attribute|name|unboundlocal|assertion|zerodivision|import|modulenotfound"
                          r"|runtime|os|jsondecode|unicodedecode|unicodeencode|validation|recursion|notimplemented)error): ")


def error_word(class_name: str) -> str:
    """An exception's class name as a chat.turn reason, exc_<name>: lower case, [a-z0-9_] and
    at most 24 characters (the Store's word rule). Never the message, only the class."""
    name = re.sub(r"[^a-z0-9]+", "_", (class_name or "").lower()).strip("_")
    return f"exc_{name}"[:24].rstrip("_") if name else ""


def turn_reason(detail: str) -> str:
    """A failed turn's end detail as one TURN_REASONS word; cli_exit and http carry their number
    (cli_exit_<code>, http_<status>)."""
    text = (detail or "").lower()
    if not text.strip():
        return "no_text"
    for reason, rule in _TURN_REASONS:
        m = rule.search(text)
        if m:
            return f"{reason}_{m.group('code')[:12]}" if reason in ("cli_exit", "http") else reason
    # No rule: the error's kind is still a word (busy, timeout, server_error, bad_request...).
    # Nov 13 2026: 133 of 228 failed turns read "other", among them every "Ducky AI is busy",
    # "LLM request timed out" and "API Error: 500".
    kind = kind_of(text)
    if kind != "other":
        return kind
    if named := _CLASS_NAMED.search(text):
        return error_word(named.group(1))
    return next((word for word, rule in _FRAME_WORDS if rule.search(text)), "other")


def throttled(detail: str) -> bool:
    """The rate_limit reason's own rule names a throttle (a bare 429, "rate-limit"): such a turn
    is a limit, not a failure. Dec 10 2026: 18 throttles counted as failed turns."""
    text = (detail or "").lower()
    return any(reason == "rate_limit" and rule.search(text) for reason, rule in _TURN_REASONS)


_CMD_RULES: tuple[tuple[str, re.Pattern[str]], ...] = tuple(
    (kind, re.compile(pattern))
    for kind, pattern in (
        ("test", r"\b(pytest|vitest|jest|unittest|cargo (\+\S+ )?(test|nextest)|go test|(npm|pnpm|yarn|bun)( run)? test|dotnet test|ctest)\b"),
        ("build", r"\b(cargo (\+\S+ )?(build|check|clippy)|tsc|(npm|pnpm|yarn|bun) run build|vite build|msbuild|dotnet build|make|cmake|nuitka|pyinstaller)\b"),
        ("git", r"^\s*(git|gh)\b"),
        ("install", r"\b(pip install|uv (pip|add|sync)|(npm|pnpm|yarn|bun) (i|install|add|ci)|winget|choco|cargo install)\b"),
        ("script", r"^\s*(&\s*)?(py|python3?|node|deno|bun|pwsh|powershell|bash|sh|cmd)\b|\.(py|ps1|js|ts|sh|bat|cmd)\b"),
    )
)


def cmd_kind(command: Any) -> str:
    """One of CMD_KINDS for a terminal command; only this word is reported."""
    text = str(command or "").strip().lower()
    for kind, rule in _CMD_RULES:
        if rule.search(text):
            return kind
    return "other"


def code_of(source: str) -> str:
    """A slug for an error log source tag (never the message)."""
    s = re.sub(r"[^a-z0-9_.-]+", "_", (source or "").strip().lower()).strip("_")
    return (s or "unknown")[:48]
