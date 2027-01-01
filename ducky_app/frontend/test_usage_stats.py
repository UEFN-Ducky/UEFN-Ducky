"""Anonymous usage stats: the allowlist, the queue, the switch."""

from __future__ import annotations

import time
from typing import Any

import pytest

from frontend import usage_events as ev
from frontend import usage_stats as us


@pytest.fixture(autouse=True)
def _fresh_module():
    us._enabled_cache = None
    us._run_meta.clear()
    us._conv_run.clear()
    us._last_failed.clear()
    us._mem_queue.clear()
    us._pending.clear()
    yield
    us._enabled_cache = None


def _rows() -> list[dict[str, Any]]:
    """The queued events, oldest first."""
    if us.queued() and us._use_db():
        from backend.store.repos import events

        return [row["payload"] for row in events.oldest(us.KIND, limit=100)]
    return list(us._mem_queue)


SAMPLES: dict[str, dict[str, Any]] = {
    "app.open": {"version": "1.2.401", "os": "win11", "install_age_s": 10},
    "app.heartbeat": {"uefn_up": True},
    "app.close": {"uptime_s": 5400},
    "update.installed": {"from": "1.2.400", "to": "1.2.401"},
    "update.check": {"status": "update_available", "channel": "installed", "pack": True},
    "setup.step": {"step": "connect_ai"},
    "setup.first_message": {"within": "later"},
    "setup.plugin": {"plugin_id": "anthropic", "ok": False},
    "setup.ai": {"provider": "gemini", "state": "not_logged_in"},
    "setup.source": {"source": "youtube"},
    "setup.rating": {"stars": "4"},
    "tour.end": {"tour": "app.shell", "how": "skipped", "at": "3"},
    "uefn.connect": {"ok": False, "reason": "port_busy"},
    "uefn.popup_watchdog": {"kind": "save"},
    "agent.login": {"provider": "codex", "ok": True, "reason": "other"},
    "chat.turn": {"provider": "claude", "model_family": "claude", "outcome": "ok", "duration_s": 70, "tool_calls_n": 3},
    "tool.call": {"tool": "spawn_actor", "ok": True, "duration_s": 3.4},
    "skill.used": {"skill": "verse"},
    "workflow.run": {"outcome": "ok", "nodes_n": 7},
    "plugin.install": {"plugin_id": "uefn-physics"},
    "plugin.remove": {"plugin_id": "uefn-physics"},
    "feature.open": {"tab": "workflows"},
    "error.code": {"code": "agent_timeout", "where": "agent"},
    "turn.wait": {"provider": "claude", "first_s": 4.2, "quiet_s": 58, "why": "compacting"},
    "app.ended": {"how": "running", "uptime_s": 5000},
    "agent.stuck": {"provider": "codex", "after_s": 90},
    "ui.crash": {"code": "render"},
    "perf.sample": {"startup_s": 3.2, "idle_cpu_pct": 0.4, "memory_mb": 700},
    "revision.op": {"op": "pull", "outcome": "blocked", "reason": "both_changed", "took_s": 4},
    "remote.connect": {"outcome": "timeout"},
    "remote.link": {"link": "live", "candidate": "relay", "connect_ms": 812},
    "remote.quality": {"fps_n": 24, "rtt_ms": 120, "loss_pct": 0.5, "client": "android_app", "net": "cell"},
    "remote.input": {"lag_ms": 90, "dropped_n": 0},
    "remote.load": {"first_frame_ms": 2500, "page_ms": 600},
    "remote.end": {"why": "network", "length_s": 400, "fail_stage": "none", "viewer_version": "1.4.2"},
    "epic.deadline": {"reason": "popup", "heavy": "y", "steps": "one", "uefn": "43.10"},
    "uefn.popup": {"kind": "verse_error", "during": "build", "uefn": "43.10"},
    "verse.build": {"result": "errors", "took_s": 45, "uefn": "43.10"},
    "uefn.memory": {"grown_gb": 94, "freed_gb": 7.6, "uefn": "43.10"},
    "epic.status": {"state": "port_taken"},
    "editor.lease": {"outcome": "gave_up", "waited_s": 90},
    "epic.describe": {"tool": "describe_toolset", "chars_n": 284817, "uefn": "43.10"},
    "epic.answer": {"kind": "verse_string", "uefn": "43.10"},
}


def test_every_listed_event_validates_and_buckets() -> None:
    for name, props in SAMPLES.items():
        cleaned = ev.validate(name, props)
        assert cleaned is not None and cleaned, name
        for v in cleaned.values():
            assert isinstance(v, str) and v
    assert ev.validate("app.close", {"uptime_s": 5400}) == {"uptime": "2h"}
    assert ev.validate("chat.turn", SAMPLES["chat.turn"])["tool_calls"] == "1-5"
    assert ev.validate("chat.turn", SAMPLES["chat.turn"])["duration"] == "5m"
    assert ev.validate("tool.call", SAMPLES["tool.call"]) == {"tool": "spawn_actor", "ok": "yes", "duration": "10s"}
    assert ev.validate("perf.sample", SAMPLES["perf.sample"]) == {"startup": "5s", "idle_cpu": "1pct", "memory": "1gb"}
    assert ev.validate("remote.quality", SAMPLES["remote.quality"]) == {
        "fps": "15-30", "rtt": "150ms", "loss": "1pct", "client": "android_app", "net": "cell"}
    assert ev.validate("remote.quality", {"fps_n": 14.5, "height_px": 1080, "freezes_n": 2, "jitter_ms": 5,
                                          "bitrate_kbps": 1500}) == {
        "fps": "under15", "res": "1080p", "freezes": "1-3", "jitter": "10ms", "bitrate": "2mbps"}
    assert ev.validate("remote.quality", {"fps": "30+", "res": "720p"}) == {"fps": "30+", "res": "720p"}
    assert ev.validate("remote.input", {"lag_ms": 500, "dropped_n": 3}) == {"lag": "more", "dropped": "1-5"}
    assert ev.validate("remote.load", SAMPLES["remote.load"]) == {"first_frame": "3s", "page": "1s"}
    assert ev.validate("remote.end", SAMPLES["remote.end"]) == {
        "why": "network", "length": "20m", "fail_stage": "none", "viewer_version": "1.4.2"}


def test_remote_events_drop_anything_identifying() -> None:
    leaky = {"ip": "10.0.0.4", "device_id": "a1b2c3", "reason": "No path from 10.0.0.4", "client": "Pixel 9 / Chrome",
             "net": "MyHomeWifi", "viewer_version": "1.4.2-dev+me", "why": "user closed it at 10.0.0.4",
             "fail_stage": "C:/Users/x", "res": "1920x1080", "fps": "lots"}
    for name in ("remote.connect", "remote.link", "remote.quality", "remote.input", "remote.load", "remote.end"):
        assert ev.validate(name, leaky) == {}, name


def test_free_text_and_unknown_names_never_pass() -> None:
    assert ev.validate("chat.text", {"text": "hello"}) is None
    cleaned = ev.validate("chat.turn", {"provider": "C:/Users/x", "outcome": "ok", "prompt": "secret"})
    assert cleaned == {"outcome": "ok"}
    assert ev.validate("error.code", {"code": "Traceback (most recent call last)", "where": "agent"}) == {"where": "agent"}
    assert ev.validate("tool.call", {"tool": "Has Space", "ok": "yes"}) == {"ok": "yes"}
    assert ev.validate("app.open", {"version": "1.2"}) == {}
    assert ev.validate("feature.open", {"tab": "my-secret-project"}) == {}


def test_error_source_becomes_a_code_never_a_message() -> None:
    assert ev.code_of("Agent stream") == "agent_stream"
    assert ev.where_of("uefn listener") == "bridge"
    assert ev.where_of("verse build") == "uefn"
    assert ev.where_of("plugin install") == "store"
    assert ev.where_of("") == "other"
    assert ev.provider_of("claude_code") == "claude"
    assert ev.provider_of("ducky", "anthropic") == "claude"
    assert ev.provider_of("ducky", "ollama") == "ollama"
    assert ev.model_family("gpt-6-luna", "openai") == "gpt"


def test_switched_off_nothing_is_queued() -> None:
    assert us.track("feature.open", tab="chat") and us.queued() == 1
    us._enabled_cache = (time.monotonic(), False)
    assert us.track("feature.open", tab="chat") is False and us.queued() == 1


def test_chat_turn_counts_its_tools_and_first_message_once() -> None:
    us.run_begin("run-1", "conv-1", coding_agent="codex", provider="openai", model="gpt-6-luna")
    us.tool_done("spawn_actor", ok=True, duration_ms=12, conv_id="conv-1", args={"label": "Cube"})
    us.tool_done("skill_read_subskill", ok=True, duration_ms=12, conv_id="conv-1", args={"pack_id": "verse", "subskill_id": "ui"})
    us.run_end("run-1", "done")
    us.run_begin("run-2", "conv-1", coding_agent="ducky", provider="anthropic", model="claude-opus-5-5")
    us.run_end("run-2", "error")
    rows = _rows()
    names = [r["name"] for r in rows]
    assert names.count("setup.first_message") == 1
    assert names.count("tool.call") == 2
    assert names.count("skill.used") == 1
    turns = [r["props"] for r in rows if r["name"] == "chat.turn"]
    v = {"v": us._app_version()} if ev.VERSION_RE.match(us._app_version()) else {}
    assert turns[0] == {"provider": "codex", "model_family": "gpt", "outcome": "ok", "duration": "10s", "tool_calls": "1-5",
                        "tool_fails": "0", **v}
    assert turns[1]["provider"] == "claude" and turns[1]["outcome"] == "error" and turns[1]["tool_calls"] == "0"
    assert not any("Cube" in str(r) for r in rows)


def test_revision_failures_get_their_reason_word() -> None:
    cases = (("check-in failed", "check_in"), ("Saving the dirty packages failed: X.umap", "save_failed"),
             ("UEFN didn't answer revision_check_in in 180s: a popup may be open", "timeout"))
    for error, _ in cases:
        us.revision("push", {"ok": False, "error": error}, 5)
    rows = _rows()
    assert [r["props"] for r in rows] == [{"op": "push", "outcome": "fail", "reason": w, "took": "10s"} for _, w in cases]


def test_source_control_and_remote_view_report_words_only() -> None:
    us.revision("push", {"ok": True, "checked_in": 3}, 42)
    us.revision("pull", {"ok": True, "up_to_date": True}, 0.5)
    us.revision("pull", {"ok": False, "both_changed": [{"rel": "Content/Secret.verse"}], "error": "C:/Users/x"}, 2)
    us.revision("push", {"ok": False, "error": "the remote has changes this island doesn't have: pull them first"}, 1)
    us.revision("push", {"ok": False, "error": "request timed out after 180 s"}, 200)
    us.remote_connect({"error": "desktop did not answer in time"})
    us.remote_connect({"answer": {"type": "answer", "sdp": "v=0"}})
    us.remote_link({"state": "failed", "reason": "No peer-to-peer path from 10.0.0.4", "at": 1.0})
    us.remote_link({"candidate": "relay", "connect_ms": 2400})
    rows = _rows()
    got = [(r["name"], r["props"]) for r in rows]
    assert got == [
        ("revision.op", {"op": "push", "outcome": "ok", "took": "1m"}),
        ("revision.op", {"op": "pull", "outcome": "up_to_date", "took": "10s"}),
        ("revision.op", {"op": "pull", "outcome": "blocked", "reason": "both_changed", "took": "10s"}),
        ("revision.op", {"op": "push", "outcome": "blocked", "reason": "behind", "took": "10s"}),
        ("revision.op", {"op": "push", "outcome": "fail", "reason": "timeout", "took": "more"}),
        ("remote.connect", {"outcome": "timeout"}),
        ("remote.connect", {"outcome": "ok"}),
        ("remote.link", {"link": "failed"}),
        ("remote.link", {"candidate": "relay", "connect": "3s"}),
    ]
    assert "Secret" not in str(rows) and "10.0.0.4" not in str(rows)


def test_remote_link_forwards_quality_input_load_and_end() -> None:
    tag = {"client": "android_app", "net": "cell", "viewer_version": "1.4.2"}
    us.remote_link({**tag, "quality": {"fps_n": 24, "rtt_ms": 120, "loss_pct": 0.5, "height_px": 720, "ip": "10.0.0.4"}})
    us.remote_link({**tag, "input": {"lag_ms": 90, "dropped_n": 7, "name": "x"}})
    us.remote_link({"client": "phone_web", "net": "wifi", "load": {"first_frame_ms": 2500, "page_ms": 600}})
    us.remote_link({**tag, "state": "failed", "reason": "No path from 10.0.0.4",
                    "end": {"why": "network", "length_s": 400, "fail_stage": "ice_check", "reason": "Pixel 9 at 10.0.0.4"}})
    us.remote_link({"client": "Pixel 9", "net": "MyHomeWifi", "end": {"why": "free text"}})
    rows = _rows()
    got = [(r["name"], r["props"]) for r in rows]
    assert got == [
        ("remote.quality", {"fps": "15-30", "rtt": "150ms", "loss": "1pct", "res": "720p", **tag}),
        ("remote.input", {"lag": "150ms", "dropped": "more", **tag}),
        ("remote.load", {"first_frame": "3s", "page": "1s", "client": "phone_web", "net": "wifi"}),
        ("remote.end", {"why": "network", "length": "20m", "fail_stage": "ice_check", **tag}),
        ("remote.link", {"link": "failed", **tag}),
        ("remote.end", {}),
    ]
    assert "10.0.0.4" not in str(rows) and "Pixel" not in str(rows)


def test_turn_outcome_tells_limits_logins_and_closed_apps_from_errors() -> None:
    cases = [("done", "", "ok"), ("error", "", "error"), ("error", "You've hit your session limit · resets 1pm", "limit"),
             ("error", "You've hit your weekly limit · resets Mon 9am", "limit"), ("error", "You've reached your Opus limit", "limit"),
             ("error", "no limit was set", "error"),
             ("needs_login", "", "login"), ("interrupted", "host exited", "interrupted"), ("weird", "", "other")]
    for i, (reason, detail, _) in enumerate(cases):
        us.run_begin(f"r{i}", f"c{i}", coding_agent="claude_code", provider="anthropic", model="claude-opus-5-5")
        us.run_end(f"r{i}", reason, detail)
    rows = _rows()
    outcomes = [r["props"]["outcome"] for r in rows if r["name"] == "chat.turn"]
    assert outcomes == [want for _, _, want in cases]


def test_a_failed_turn_says_what_kind_of_failure_and_nothing_else() -> None:
    cases = [("error", "codex exited with code 1", "crash"), ("error", "Error: not logged in", "auth"),
             ("error", "spawn C:/Users/x/codex.exe: file not found", "not_found"), ("done", "", None)]
    for i, (reason, detail, _) in enumerate(cases):
        us.run_begin(f"k{i}", f"ck{i}", coding_agent="codex", provider="openai", model="gpt-6-luna")
        us.run_end(f"k{i}", reason, detail)
    rows = _rows()
    turns = [r["props"] for r in rows if r["name"] == "chat.turn"]
    assert [t.get("kind") for t in turns] == [want for _, _, want in cases]
    assert not any("Users" in str(t) or "codex.exe" in str(t) for t in turns)


def test_a_failed_turn_carries_the_app_version_and_a_fixed_list_reason(monkeypatch) -> None:
    """ank4r8t2b6x9p: 198 Claude turns a day died as kind:other with no build to tell them apart."""
    monkeypatch.setattr(us, "_app_version", lambda: "1.2.488")
    cases = [("MCP server uefn failed to connect", "mcp_connect"),
             ("Claude Code exited unsuccessfully (code 1)", "cli_exit_1"),
             ("codex process exited with code 3221225477", "cli_exit_3221225477"),
             ("No conversation found with session ID: 1234-abcd", "session_resume"),
             ("prompt is too long: 210000 tokens", "context_full"),
             ("connection reset by peer", "network"),
             ("Error: not logged in", "auth"),
             ("claude_code finished with no captured reply.", "empty"),
             ("something odd at C:/Users/x", "other")]
    for i, (detail, _) in enumerate(cases):
        us.run_begin(f"t{i}", f"ct{i}", coding_agent="claude_code", provider="anthropic", model="claude-opus-5-5")
        us.run_end(f"t{i}", "error", detail)
    us.run_begin("ok", "c-ok", coding_agent="claude_code")
    us.run_end("ok", "done")
    rows = _rows()
    turns = [r["props"] for r in rows if r["name"] == "chat.turn"]
    assert [t.get("reason") for t in turns] == [want for _, want in cases] + [None]
    assert all(t["v"] == "1.2.488" for t in turns)
    assert turns[0]["kind"] == "offline" and turns[0]["outcome"] == "error"
    assert not any("Users" in str(t) or "1234" in str(t) for t in turns)


@pytest.mark.parametrize(("detail", "want"), [
    # What the Cursor gateway says when a turn dies at start (Nov 11 2026: 35 of them read "other").
    ("No Cursor model selected. Pick Auto or a concrete model (e.g. Composer 2.5) for this chat or Ducky profile.", "no_model"),
    ("Ducky tools unavailable: the Cursor SDK was not found and could not be set up. Ensure Node.js 22.13+ and npm are on PATH", "sdk_setup"),
    ("Ducky tools unavailable: Node.js 22.13+ and npm were not found on PATH. Install both, then retry", "sdk_setup"),
    ("Cursor SDK request failed: this Cursor plan does not include that model or has no usage left (402 payment required). Check", "plan"),
    ("Cursor SDK request failed: Cursor's rate or usage limit was hit (429 rate limit). Check the Cursor API key", "rate_limit"),
    ("Cursor SDK request failed: the model was not found for this account; pick Auto or another model. Check", "model_not_found"),
    ("Cursor SDK request failed: Cursor answered HTTP 409. Check the Cursor API key in Settings, then retry.", "http_409"),
    ("Cursor SDK request failed: network error reaching Cursor (connection refused or reset). Check", "network"),
    ("Cursor SDK request failed. Check SDK connectivity and the Cursor API key in Settings, then retry.", "sdk_request"),
    ("Ducky's tools didn't connect", "mcp_connect"),
    # Texts from one PC's agent-crash log that all read "other" (Nov 13 2026: 133 of 228 failed turns did).
    ("Ducky AI is busy (server) — retry in 5s", "busy"),
    ("You've used your Ducky AI for now. It's back in 4 h 34 min.", "plan"),
    ("LLM request timed out after 120s (still waiting on the first token)", "timeout"),
    ("400 INVALID_ARGUMENT. {'error': {'code': 400, 'message': 'property is not defined'}}", "bad_request"),
    ("IncompleteRead(0 bytes read)", "network"),
    ("API Error: 500 {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"Internal server error\"}}", "http_500"),
    # The CLI's bare fallback and an empty detail (Dec 16 2026: 77 of 79 read "other").
    ("claude_code error", "no_text"), ("", "no_text"), ("request failed with status code 502", "http_502"),
    ("Ducky stopped this turn: it was stuck on \"login check\" for 120s before the agent started. Send your message again.", "stuck_start"),
])
def test_a_gateways_own_start_up_failure_has_its_own_reason_word(detail, want) -> None:
    from frontend import usage_events as ev

    assert ev.turn_reason(detail) == want
    assert want.split("_")[0] in {r.split("_")[0] for r in ev.TURN_REASONS}


def test_a_failed_turn_no_rule_reads_names_its_exception_class() -> None:
    """ank4r8t2b6x9p: 87% of failed turns read reason:other. The class name is a safe word;
    the message never leaves."""
    import re

    from frontend import usage_events as ev

    cases = [("weird text at C:/Users/x", "KeyError", "exc_keyerror"),
             ("connection reset by peer", "ConnectionResetError", "network"),  # a rule still wins
             ("Agent errored before finishing its reply", "", "no_detail"),
             ("weird text", "", "other")]
    for i, (detail, cls, _) in enumerate(cases):
        us.run_begin(f"x{i}", f"cx{i}", coding_agent="claude_code", provider="anthropic", model="claude-opus-5-5")
        us.run_end(f"x{i}", "error", detail, error_class=cls)
    rows = _rows()
    turns = [r["props"] for r in rows if r["name"] == "chat.turn"]
    assert [t.get("reason") for t in turns] == [want for _, _, want in cases]
    assert not any("Users" in str(t) or "weird" in str(t) for t in turns)

    long = ev.error_word("PluginRuntimeUnavailableErrorWithAVeryLongName")
    assert len(long) <= 24 and re.fullmatch(r"[a-z0-9_]+", long) and long.startswith("exc_")
    assert ev.error_word("") == "" and ev.error_word("__") == ""


def test_a_stuck_report_carries_the_app_version(monkeypatch) -> None:
    monkeypatch.setattr(us, "_app_version", lambda: "1.2.488")
    us.stuck("claude_code", 300, tool="unreal__call_tool")
    rows = _rows()
    assert [r["props"] for r in rows if r["name"] == "agent.stuck"] == [
        {"provider": "claude", "after": "5m", "tool": "unreal__call_tool", "v": "1.2.488"}]


def test_overloaded_credit_and_rate_limit_stops_are_limits() -> None:
    assert us._turn_outcome("error", "Error code: 529 overloaded_error") == "limit"
    assert us._turn_outcome("error", "Your credit balance is too low") == "limit"
    assert us._turn_outcome("error", "rate_limit_error: slow down") == "limit"
    assert us._turn_outcome("error", "Error code: 400 invalid_request_error") == "error"
    # A throttle the rate_limit reason reads (a bare 429, "rate-limit") is a limit too.
    assert us._turn_outcome("error", "HTTP 429 Too Many Requests") == "limit"
    assert us._turn_outcome("error", "rate-limit exceeded, retry later") == "limit"


def test_setup_steps_and_connect_ai_values() -> None:
    assert ev.validate("setup.step", {"step": "defaults"}) == {"step": "defaults"}
    assert ev.validate("setup.step", {"step": "closed"}) == {"step": "closed"}
    assert ev.validate("setup.ai", {"provider": "claude", "state": "plan"}) == {"provider": "claude", "state": "plan"}
    assert ev.validate("setup.ai", {"provider": "claude", "state": "my key is sk-123"}) == {"provider": "claude"}
    assert ev.validate("tour.end", {"tour": "App Shell!", "how": "done", "at": "2"}) == {"how": "done", "at": "2"}


def test_setup_source_and_rating_come_from_the_ui() -> None:
    assert ev.validate("setup.source", {"source": "youtube"}) == {"source": "youtube"}
    assert ev.validate("setup.source", {"source": "my cousin Joe"}) == {}
    assert ev.validate("setup.rating", {"stars": "0"}) == {"stars": "0"}
    assert ev.validate("setup.rating", {"stars": "5"}) == {"stars": "5"}
    assert ev.validate("setup.rating", {"stars": "6"}) == {}


def test_a_coding_agent_turn_counts_the_tools_its_cli_ran() -> None:
    # Oct 22 2026: Claude Code / Codex calls are counted by the shared tool server, a process
    # with no turns, so 86% of turns (20-minute ones included) said "0 tool calls".
    us.run_begin("run-cli", "conv-cli", coding_agent="claude_code", model="claude-sonnet-5-5")
    for _ in range(7):
        us.turn_tool("run-cli")
    us.turn_tool("some-other-run")
    us.run_end("run-cli", "done")
    rows = _rows()
    turns = [r["props"] for r in rows if r["name"] == "chat.turn"]
    turns[0].pop("v", None)
    assert turns == [{"provider": "claude", "model_family": "claude", "outcome": "ok", "duration": "10s", "tool_calls": "6-20", "tool_fails": "0"}]
    assert not [r for r in rows if r["name"] == "tool.call"]  # the tool server counts those


def test_a_failed_tool_call_is_not_counted_again_as_an_error(monkeypatch, tmp_path) -> None:
    # Ducky's agent logged each failed call to Settings → Errors as "agent": the top error code
    # (511 in a week) was the same failures tool.call already counted.
    from frontend import error_log

    monkeypatch.setattr(error_log, "_use_db", lambda: False)
    monkeypatch.setattr(error_log, "_path", lambda name: tmp_path / name)
    monkeypatch.setattr(error_log, "_trim_file", lambda name: None)
    error_log.record_error("agent", "spawn_actor: no such class", count=False)
    error_log.record_error("agent", "turn crashed after 3.0s")
    rows = _rows()
    from frontend import __version__

    assert [r["props"] for r in rows if r["name"] == "error.code"] == [
        {"code": "agent", "where": "agent", "kind": "crash", "version": __version__}]
    assert ev.where_of("chat_slow") == ev.where_of("chat_timeout") == "ui"


def test_error_kind_comes_from_the_message_but_the_message_never_leaves(monkeypatch, tmp_path) -> None:
    from frontend import error_log

    assert ev.kind_of("Error code: 400 invalid_request_error") == "bad_request"
    assert ev.kind_of("Error code: 400 prompt is too long: 210000 tokens > 200000 maximum") == "too_long"
    assert ev.kind_of("Your input exceeds the context window of this model.") == "too_long"
    assert ev.kind_of("messages.3.content.1.image.source.base64: image exceeds 5 MB maximum") == "bad_picture"
    assert ev.kind_of("Invalid image format: application/octet-stream") == "bad_picture"
    assert set(ev.ERROR_KINDS) >= {"too_long", "bad_picture"}
    assert ev.kind_of("session unavailable") == "session_dead"
    assert ev.kind_of("timed out waiting for listener idle") == "busy"
    assert ev.kind_of("something odd") == "other"
    monkeypatch.setattr(error_log, "_use_db", lambda: False)
    monkeypatch.setattr(error_log, "_path", lambda name: tmp_path / name)
    monkeypatch.setattr(error_log, "_trim_file", lambda name: None)
    error_log.record_error("agent stream", "Error code: 400 invalid_request_error in my_secret_project")
    us.agent_crash("codex")
    rows = _rows()
    errors = [r["props"] for r in rows if r["name"] == "error.code"]
    assert errors[0]["kind"] == "bad_request" and errors[0]["code"] == "agent_stream"
    assert errors[1] == {"code": "agent_crash_codex", "where": "agent", "kind": "crash", "version": errors[0]["version"],
                         "at": "no_text"}  # a crash with no error text, as Rust words it
    # What is sent (names and props), not the timestamps: a ts like 1794003196.6567516 holds "400".
    sent = str([(r["name"], r["props"]) for r in rows])
    assert "secret" not in sent and "400" not in sent


def test_an_uncaught_thread_exception_is_one_error_code(monkeypatch, tmp_path) -> None:
    import sys
    import threading

    from frontend import error_log

    monkeypatch.setattr(error_log, "_use_db", lambda: False)
    monkeypatch.setattr(error_log, "_path", lambda name: tmp_path / name)
    monkeypatch.setattr(error_log, "_trim_file", lambda name: None)
    monkeypatch.setattr(error_log, "_crash_hooks_on", False)
    monkeypatch.setattr(sys, "excepthook", sys.excepthook)
    monkeypatch.setattr(threading, "excepthook", lambda args: None)  # the "previous" hook: stay quiet
    error_log.install_crash_hooks()
    ducky_mod: dict[str, Any] = {"__name__": "frontend.fake_panel"}  # a frame Ducky owns
    exec("def open_tab():\n    raise ValueError('C:/Users/someone/secret.txt is bad')", ducky_mod)
    t = threading.Thread(target=ducky_mod["open_tab"])
    t.start()
    t.join()
    rows = _rows()
    errors = [r["props"] for r in rows if r["name"] == "error.code"]
    assert len(errors) == 1
    assert errors[0]["code"] == "py.valueerror" and errors[0]["kind"] == "crash"
    assert errors[0]["at"] == "frontend.fake_panel.open_tab"
    assert "secret" not in str(rows)


def test_outside_agents_refusals_fail_and_ducky_call_tool_counts_as_its_tool(monkeypatch) -> None:
    from backend.bridge import shared_mcp

    def result(text: str) -> dict[str, Any]:
        return {"content": [{"type": "text", "text": text}], "isError": False}

    assert shared_mcp._refused(result('{"ok":false,"error":"cannot complete a Verify leaf"}'))
    assert shared_mcp._refused(result('ERROR: pack_id is required'))
    assert not shared_mcp._refused(result('{"ok":true,"plan":{}}'))
    assert not shared_mcp._refused(result('{"found": false, "known": []}'))
    seen: list[tuple[str, bool]] = []
    monkeypatch.setattr(us, "tool_done", lambda name, *, ok, **_: seen.append((name, ok)))
    shared_mcp._usage_tool_done("ducky_call_tool", False, 0.0, None, {"name": "set_actor_label", "arguments": {}})
    assert seen == [("set_actor_label", False)]


def test_cmd_kind_names_only_the_sort_of_command() -> None:
    assert ev.cmd_kind("py -3 -m pytest ducky_app/frontend -q") == "test"
    assert ev.cmd_kind("cargo test --test usage") == "test"
    assert ev.cmd_kind("npx tsc --noEmit") == "build"
    assert ev.cmd_kind("git status --short") == "git"
    assert ev.cmd_kind("pip install psutil") == "install"
    assert ev.cmd_kind("py -3 tools/check.py C:/Users/me/secret") == "script"
    assert ev.cmd_kind("Get-Process") == "other"
    assert ev.validate("tool.call", {"tool": "ducky_terminal_run", "cmd": "pytest -q"}) == {"tool": "ducky_terminal_run"}


def test_new_failure_fields(monkeypatch) -> None:
    us.run_begin("r1", "c1", coding_agent="ducky")
    us.tool_done("ducky_terminal_run", ok=False, duration_ms=10, conv_id="c1", args={"command": "pytest -q"}, fail="exit_nonzero")
    us.tool_done("ducky_terminal_run", ok=True, duration_ms=10, conv_id="c1", args={"command": "pytest -q"})
    us.tool_done("web_fetch", ok=False, duration_ms=10, conv_id="c1", fail="timeout")
    us.tool_done("web_fetch", ok=False, duration_ms=10, conv_id="c2", fail="timeout")  # another chat: no after_fail
    us.stuck("claude_code", 130, tool="unreal__call_tool")
    us.run_end("r1", "done")
    rows = _rows()
    calls = [r["props"] for r in rows if r["name"] == "tool.call"]
    assert calls[0]["cmd"] == "test" and "after_fail" not in calls[0]
    assert calls[1] == {"tool": "ducky_terminal_run", "ok": "yes", "duration": "1s", "cmd": "test", "after_fail": "yes"}
    assert "cmd" not in calls[2] and "after_fail" not in calls[3]
    stuck = next(r["props"] for r in rows if r["name"] == "agent.stuck")
    stuck.pop("v", None)
    assert stuck == {"provider": "claude", "after": "5m", "tool": "unreal__call_tool"}
    turn = next(r["props"] for r in rows if r["name"] == "chat.turn")
    assert turn["tool_calls"] == "1-5" and turn["tool_fails"] == "1-5", "the timeout counts, the non-zero exit does not"


def test_coding_agent_turn_counts_its_failed_calls() -> None:
    us.run_begin("r2", "c2", coding_agent="claude_code")
    us.turn_tool("r2")
    us.turn_tool("r2", failed=True)
    assert us._run_meta["r2"]["tools"] == 1 and us._run_meta["r2"]["fails"] == 1


def test_a_failed_tool_call_says_why(monkeypatch) -> None:
    # Oct 29 2026: a third of ducky_terminal_run calls counted as failed; most were a test's exit 1.
    from backend.bridge import shared_mcp

    assert ev.validate("tool.call", {"tool": "ducky_terminal_run", "ok": False, "fail": "exit_nonzero"})["fail"] == "exit_nonzero"
    assert "fail" not in ev.validate("tool.call", {"tool": "x", "ok": False, "fail": "Command failed (exit 1)"})
    seen: list[str] = []
    monkeypatch.setattr(us, "tool_done", lambda name, *, ok, fail="", **_: seen.append(fail))

    def call(text: str) -> None:
        result = {"content": [{"type": "text", "text": text}], "isError": False}
        shared_mcp._usage_tool_done("ducky_terminal_run", False, 0.0, None, {}, result)

    call('{"ok": false, "fail": "exit_nonzero", "exit_code": 1, "error": "Command failed (exit code 1)."}')
    call('{"ok": false, "error": "cannot complete a Verify leaf"}')
    call("ERROR: pack_id is required")
    call("Traceback (most recent call last)")
    assert seen == ["exit_nonzero", "refused", "refused", ""]
    monkeypatch.undo()
    us.tool_done("ducky_terminal_run", ok=False, duration_ms=4000, fail="exit_nonzero")
    us.tool_done("spawn_actor", ok=False, duration_ms=10)
    us.tool_done("spawn_actor", ok=True, duration_ms=10, fail="busy")
    rows = _rows()
    calls = [r["props"] for r in rows if r["name"] == "tool.call"]
    assert [c.get("fail") for c in calls[-3:]] == ["exit_nonzero", "error", None]
    assert calls[-3] == {"tool": "ducky_terminal_run", "ok": "no", "duration": "10s", "fail": "exit_nonzero", "why": "exit_code"}


@pytest.fixture
def db_queue(monkeypatch):
    """The ducky.db queue, empty, with stats on."""
    from backend.store.repos import events

    monkeypatch.setattr(us, "_use_db", lambda: True)
    monkeypatch.setattr(us, "enabled", lambda: True)
    events.clear(us.KIND)
    yield events
    us._write_pending()
    events.clear(us.KIND)


def _written(events, n: int) -> None:
    deadline = time.monotonic() + 10
    while (us._pending or events.count(us.KIND) < n) and time.monotonic() < deadline:
        time.sleep(0.05)
    assert not us._pending and events.count(us.KIND) == n


def test_tool_done_never_writes_on_the_calling_thread(db_queue, monkeypatch) -> None:
    import threading

    from backend.store import db

    writers: list[str] = []
    real = db.write_txn

    def recorded(*a, **k):
        writers.append(threading.current_thread().name)
        return real(*a, **k)

    monkeypatch.setattr(db, "write_txn", recorded)
    for _ in range(3):
        us.tool_done("spawn_actor", ok=True, duration_ms=5.0, conv_id="c1")
    me = threading.current_thread().name
    assert me not in writers
    _written(db_queue, 3)
    # Only who wrote the usage rows: another test's leftover thread (mcp-nested-proxy-retry on
    # Linux CI) may write its own rows to the shared database meanwhile.
    assert "usage-stats-writer" in writers and me not in writers


def test_queued_rows_are_written_in_one_batch(db_queue, monkeypatch) -> None:
    batches: list[int] = []
    real = db_queue.insert_many

    def counted(kind, rows):
        batches.append(len(rows))
        return real(kind, rows)

    monkeypatch.setattr(db_queue, "insert_many", counted)
    for i in range(300):
        us._enqueue({"name": "tool.call", "props": {"tool": "x"}, "ts": time.time()})
    _written(db_queue, 300)
    assert sum(batches) == 300 and len(batches) <= 3


def test_rows_are_flushed_at_exit(db_queue, monkeypatch) -> None:
    monkeypatch.setattr(us, "_writer", object())  # no writer thread: only the exit hook writes
    for _ in range(5):
        us._enqueue({"name": "tool.call", "props": {"tool": "x"}, "ts": time.time()})
    assert db_queue.count(us.KIND) == 0
    us._write_pending()  # what atexit runs
    assert db_queue.count(us.KIND) == 5


def test_a_turn_reports_what_it_waited_on() -> None:
    us.run_begin("run-w", "conv-w", coding_agent="claude_code", provider="anthropic", model="claude-opus-5-5")
    us.turn_waits("run-w", {"first_s": 4.2, "quiet_s": 58.0, "why": "compacting"})
    us.turn_waits("run-w", None)  # a turn end with nothing to say keeps what it has
    us.run_end("run-w", "done")
    us.run_begin("run-x", "conv-x", coding_agent="ducky", provider="anthropic", model="claude-opus-5-5")
    us.run_end("run-x", "done")  # Ducky's own agent has no such record: no row
    rows = _rows()
    waits = [r["props"] for r in rows if r["name"] == "turn.wait"]
    assert len(waits) == 1
    assert {k: waits[0][k] for k in ("provider", "first", "quiet", "why")} == {
        "provider": "claude", "first": "10s", "quiet": "2m", "why": "compacting"}
    assert ev.validate("turn.wait", {"why": "C:/Users/x"}) == {}  # only the listed words pass


def test_a_refused_or_failed_call_says_what_the_no_was_about() -> None:
    answers = {
        "Error executing tool workspace_search: Path is outside allowed workspace folders: 'x'.": "folder",
        'no step "3" in this plan': "missing",
        "Error executing tool execute_python: UEFN listener is not running. Start it in UEFN": "offline",
        "Error executing tool workspace_edit_file: old_text is not in the file.": "args",
        'Refused: "| tail" hides the output until the command ends': "rule",
        '{"ok": false, "error": "This file belongs to Mallard"}': "lane",
        "something nobody listed": "other",
    }
    for text, word in answers.items():
        assert ev.no_kind(text) == word, text
    us.tool_done("delete_asset", ok=False, duration_ms=10, fail="refused", said="BP_Secret was not found")
    us.tool_done("ducky_terminal_run", ok=False, duration_ms=10, fail="exit_nonzero", said="Command failed (exit code 1).")
    us.tool_done("spawn_actor", ok=True, duration_ms=10, said="not found")  # a call that worked says nothing
    rows = _rows()
    calls = {r["props"]["tool"]: r["props"] for r in rows if r["name"] == "tool.call"}
    assert calls["delete_asset"]["no"] == "missing"
    assert "no" not in calls["ducky_terminal_run"] and "no" not in calls["spawn_actor"]
    assert "secret" not in str(calls["delete_asset"]).lower()  # the answer itself never leaves
