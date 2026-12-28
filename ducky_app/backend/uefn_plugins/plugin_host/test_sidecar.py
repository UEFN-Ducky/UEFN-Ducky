"""The plugin sidecar's JSON-lines loop: answers by id, slow calls don't hold others."""

from __future__ import annotations

import asyncio
import io
import json
import threading
import time

from backend.uefn_plugins.plugin_host import sidecar


class _Out(io.StringIO):
    def lines(self) -> list[dict]:
        return [json.loads(line) for line in self.getvalue().splitlines()]


def _wait(out: _Out, count: int) -> list[dict]:
    deadline = time.monotonic() + 5
    while len(out.lines()) < count and time.monotonic() < deadline:
        time.sleep(0.01)
    return out.lines()


def test_answers_by_id_and_a_failure_is_the_callers_answer() -> None:
    out = _Out()
    host = sidecar.Host(out, {"echo": lambda req: req["x"], "boom": lambda req: 1 / 0})
    host.serve(io.StringIO('{"id": 1, "op": "echo", "x": [1]}\n{"id": 2, "op": "boom"}\nnot json\n{"id": 3, "op": "nope"}\n'))
    rows = {row["id"]: row for row in _wait(out, 4)}
    assert rows[1] == {"id": 1, "ok": True, "result": [1]}
    assert rows[2]["ok"] is False and "division" in rows[2]["error"]
    assert rows[None]["ok"] is False and rows[None]["error"].startswith("bad request")
    assert rows[3] == {"id": 3, "ok": False, "error": "unknown op: 'nope'"}


def test_a_slow_call_never_holds_the_next() -> None:
    out, gate = _Out(), threading.Event()
    host = sidecar.Host(out, {"slow": lambda req: gate.wait(5), "fast": lambda req: "done"})
    host.serve(io.StringIO('{"id": 1, "op": "slow"}\n{"id": 2, "op": "fast"}\n'))
    assert _wait(out, 1)[0] == {"id": 2, "ok": True, "result": "done"}
    gate.set()
    assert {row["id"] for row in _wait(out, 2)} == {1, 2}


def test_only_and_skip_filter_what_loads(monkeypatch) -> None:
    from backend.uefn_plugins import store
    from backend.uefn_plugins.plugin_host import boot, testing

    fake = lambda: ["a", "b", "c"]  # noqa: E731
    monkeypatch.setattr(store, "get_enabled_plugin_ids", fake)
    for mod in testing.MODULES:  # recorded, so the filter is undone after the test
        if "get_enabled_plugin_ids" in vars(mod):
            monkeypatch.setattr(mod, "get_enabled_plugin_ids", fake)
    sidecar._only_these(set(), {"b"})
    assert boot.get_enabled_plugin_ids() == ["a", "c"] == store.get_enabled_plugin_ids()
    assert sidecar._ids(["--plugin-host", "--only", "Blender, unity"], "--only") == {"blender", "unity"}


def test_a_tool_call_runs_as_the_agent_that_made_it() -> None:
    # Dec 24 2026: a picture a plugin's tool took had no chat to go to ("no active chat").
    from backend.server import mcp
    from backend.workspace import identity

    seen: list = []

    def sidecar_who_calls(note: str) -> str:
        ctx = identity.current()
        seen.append((ctx.conv_id, ctx.ducky_name, ctx.model, identity.is_shared_call()) if ctx else None)
        return note

    def call(**who) -> str:
        return sidecar._call_tool({"name": "sidecar_who_calls", "arguments": {"note": "hi"}, **who})

    mcp._tool_manager.add_tool(sidecar_who_calls)
    try:
        assert call(identity={"conv_id": "c1", "ducky_name": "Builder", "model": "m1"}) == "hi"
        assert call(identity=None) == call() == "hi"
    finally:
        mcp._tool_manager._tools.pop("sidecar_who_calls", None)
    assert seen == [("c1", "Builder", "m1", True), None, None], "the app's own calls are the person's"
    assert identity.current() is None and not identity.is_shared_call(), "bound only around its own call"


def test_plugin_connections_answers_the_rows_and_people_of_services(monkeypatch) -> None:
    from backend.uefn_plugins.plugin_host import services

    # Cleared for this test and filled back after it.
    saved = [dict(kept) for kept in (services._CONNECTION_PROBES, services._CONNECTION_CACHE, services._PEOPLE_PROVIDERS, services._PEOPLE_CACHE)]
    monkeypatch.setattr(services, "is_plugin_enabled", lambda pid: True)
    try:
        for kept in (services._CONNECTION_PROBES, services._CONNECTION_CACHE, services._PEOPLE_PROVIDERS, services._PEOPLE_CACHE):
            kept.clear()
        services.register_connection_probe("blender", lambda: {"online": True, "detail": "Connected · localhost:9876"}, label="Blender MCP")
        services.register_people_provider("team", lambda: [{"id": "u1", "name": "Ana", "online": True}], label="Team")
        got = sidecar.handlers(set(), set())["plugin_connections"]({})
        assert got == {
            "plugin_connections": services.plugin_connection_rows(),
            "plugin_people": services.plugin_people_sections(),
        }
        assert got["plugin_connections"][0]["detail"] == "Connected · localhost:9876"
        assert got["plugin_people"] == [{"id": "team", "label": "Team", "people": [{"id": "u1", "name": "Ana", "detail": "", "online": True}]}]
    finally:
        for kept, was in zip((services._CONNECTION_PROBES, services._CONNECTION_CACHE, services._PEOPLE_PROVIDERS, services._PEOPLE_CACHE), saved):
            kept.clear()
            kept.update(was)


def test_skills_dirs_are_the_gateways_registered_folders(monkeypatch) -> None:
    from backend.uefn_plugins.plugin_host import gateways

    def broken() -> str:
        raise OSError("no home")

    monkeypatch.setattr(gateways, "_CODING_AGENT_FACTORIES", {
        "claude": {"skills_dir": lambda: "/h/.claude/skills"},
        "gemini": {"skills_dir": "/h/.claude/skills"},
        "codex": {"skills_dir": "/h/.codex/skills"},
        "bad": {"skills_dir": broken},
        "none": {"skills_dir": None},
    })
    got = sidecar.handlers(set(), set())["skills_dirs"]({})
    assert got == {"dirs": ["/h/.claude/skills", "/h/.codex/skills"]}


def test_gateway_connected_is_the_routing_pre_check(monkeypatch) -> None:
    from backend.uefn_plugins.plugin_host import gateways

    monkeypatch.setattr(gateways, "resolve_gateway_credential", lambda name, **_k: "sk" if name == "openai" else "")
    monkeypatch.setattr(gateways, "get_llm_provider_registration", lambda name: {} if name == "openai" else None)
    ask = sidecar.handlers(set(), set())["gateway_connected"]
    assert ask({"provider": " OpenAI "}) == {"connected": True, "registered": True}
    assert ask({"provider": "google"}) == {"connected": False, "registered": False}
    assert ask({}) == {"connected": False, "registered": False}


def test_prompt_extras_are_the_plugins_rows_manifests_and_slim_flag(monkeypatch) -> None:
    from backend.agent.toolsets import mcp_plugins
    from backend.uefn_plugins.plugin_host import gateways, tool_registry

    monkeypatch.setattr(tool_registry, "uefn_agent_tool_rows", lambda: [{"id": "blender", "tool_names": ["blender_x"]}])
    monkeypatch.setattr(mcp_plugins, "enabled_manifests", lambda: [{"id": "unity", "tool_prefix": "unity"}])
    monkeypatch.setattr(gateways, "get_llm_provider_registration",
                        lambda name: {"slim_prompt": True, "cache_mode": "local", "factory": object()} if name == "ducky" else None)
    ask = sidecar.handlers(set(), set())["prompt_extras"]
    got = ask({"provider": " Ducky "})
    assert got["desktop_rows"] == [{"id": "blender", "tool_names": ["blender_x"]}]
    assert got["mcp_manifests"] == [{"id": "unity", "tool_prefix": "unity"}]
    assert got["registration"] == {"slim_prompt": True, "cache_mode": "local"}
    json.dumps(got)  # the answer crosses the pipe as JSON
    assert ask({"provider": "openai"})["registration"] is None


def _fake_gateway(monkeypatch, *, hold: threading.Event | None = None, takes_cache: bool = True) -> dict:
    from backend.agent import providers
    from backend.agent.providers.base import StreamEvent, StreamEventKind, ToolCallRequest
    from backend.uefn_plugins.plugin_host import gateways
    from frontend.ui_web import provider_usage_log as usage

    seen: dict = {}

    class Fake:
        async def stream_turn(self, *, system, messages, tools, cancel_event=None, cache=None):
            seen.update(system=system, messages=messages, tools=tools, cache=cache,
                        billed=(usage.usage_agent.get(), usage.usage_conv_id.get(), usage.usage_ducky.get()))
            yield StreamEvent(kind=StreamEventKind.TEXT_DELTA, text="hi")
            if hold is not None:
                while not cancel_event.is_set():
                    await asyncio.sleep(0.01)
                hold.set()
                return
            yield StreamEvent(kind=StreamEventKind.TOOL_CALLS, tool_calls=[ToolCallRequest(id="t1", name="read", arguments={"p": 1})])
            yield StreamEvent(kind=StreamEventKind.DONE, usage={"input_tokens": 3})

    class Older:  # a gateway built before prompt caching: its stream_turn has no cache
        async def stream_turn(self, *, system, messages, tools, cancel_event=None):
            seen.update(system=system, older=True)
            yield StreamEvent(kind=StreamEventKind.TEXT_DELTA, text="hi")
            yield StreamEvent(kind=StreamEventKind.DONE, usage={"input_tokens": 3})

    def make(name, key, model="", **kw):
        if name != "fake":
            raise ValueError(f"Unknown provider {name!r} — install a gateway from Settings → Store → Gateways")
        seen.update(key=key, model=model, **kw)
        return Fake() if takes_cache else Older()

    monkeypatch.setattr(providers, "make_provider", make)
    monkeypatch.setattr(gateways, "resolve_gateway_credential", lambda name, **_k: "sk-secret")
    return seen


def test_gateway_stream_sends_each_event_then_its_answer(monkeypatch) -> None:
    seen = _fake_gateway(monkeypatch)
    out = _Out()
    host = sidecar.Host(out, sidecar.handlers(set(), set()))
    req = {"id": 5, "op": "gateway_stream", "provider": "Fake", "model": "m1", "conv_id": "c1", "system": "be brief",
           "messages": [{"role": "assistant", "content": "", "tool_calls": [{"id": "a", "name": "x", "arguments": {}}]},
                        {"role": "tool", "content": "ok", "tool_call_id": "a", "attachments": [{"kind": "image", "name": "p.png"}]}],
           "tools": [{"name": "read"}]}
    host.serve(io.StringIO(json.dumps(req) + "\n"))
    rows = _wait(out, 4)
    assert [r.get("t") for r in rows] == ["stream", "stream", "stream", None]
    kinds = [r["event"]["kind"] for r in rows[:3]]
    assert kinds == ["text_delta", "tool_calls", "done"] and rows[0]["event"]["text"] == "hi"
    assert rows[1]["event"]["tool_calls"] == [{"id": "t1", "name": "read", "arguments": {"p": 1}}]
    assert rows[3] == {"id": 5, "ok": True, "result": {"streamed": 3}}
    assert seen["model"] == "m1" and seen["conv_id"] == "c1" and seen["system"] == "be brief"
    assert seen["messages"][0].tool_calls[0].name == "x" and seen["messages"][1].attachments[0].name == "p.png"
    assert "sk-secret" not in out.getvalue()


def _markers(monkeypatch, on: bool) -> None:
    from backend.agent.providers import cache_utils

    monkeypatch.setattr(cache_utils, "provider_cache_markers_enabled", lambda name, fallback=True: on and fallback)
    monkeypatch.setattr(cache_utils, "anthropic_extended_cache_ttl_enabled", lambda fallback=False: True)


_CACHED_STEP = {"op": "gateway_stream", "provider": "fake", "model": "m", "conv_id": "c9", "system": "FROZEN",
                "cache": {"frozen_system": "FROZEN", "dynamic_system": "", "enable_cache": True, "prompt_cache_key": "c9",
                          "anthropic_extended_ttl": False},
                "usage": {"agent": "anthropic", "conv_id": "c9", "ducky_label": "Builder"}}


def _step(req: dict) -> list[dict]:
    """One gateway step's rows, its answer last."""
    out = _Out()
    sidecar.Host(out, sidecar.handlers(set(), set())).serve(io.StringIO(json.dumps({"id": 1, **req}) + "\n"))
    deadline = time.monotonic() + 5
    while not any(r.get("id") == 1 for r in out.lines()) and time.monotonic() < deadline:
        time.sleep(0.01)
    return out.lines()


def test_a_chats_step_hands_the_gateway_its_cache_and_bills_its_chat(monkeypatch) -> None:
    seen = _fake_gateway(monkeypatch)
    _markers(monkeypatch, True)
    rows = _step(_CACHED_STEP)
    assert rows[-1]["result"] == {"streamed": 3}
    cache = seen["cache"]
    assert (cache.frozen_system, cache.dynamic_system, cache.prompt_cache_key) == ("FROZEN", "", "c9")
    assert cache.enable_cache is True and cache.anthropic_extended_ttl is True
    assert seen["billed"] == ("anthropic", "c9", "Builder")
    from frontend.ui_web import provider_usage_log as usage

    assert usage.usage_conv_id.get() == "", "the chat is bound only around its own call"


def test_a_gateway_without_a_cache_argument_still_answers(monkeypatch) -> None:
    seen = _fake_gateway(monkeypatch, takes_cache=False)
    _markers(monkeypatch, True)
    rows = _step(_CACHED_STEP)
    assert [r["event"]["kind"] for r in rows if r.get("t") == "stream"] == ["text_delta", "done"]
    assert seen["older"] is True and rows[-1]["ok"] is True


def test_prompt_caching_off_sends_the_gateway_no_cache(monkeypatch) -> None:
    seen = _fake_gateway(monkeypatch)
    _markers(monkeypatch, False)
    _step(_CACHED_STEP)
    assert seen["cache"] is None and seen["billed"][1] == "c9"
    seen.clear()
    _markers(monkeypatch, True)
    _step({**_CACHED_STEP, "cache": {**_CACHED_STEP["cache"], "enable_cache": False}})
    assert seen["cache"] is None, "the person's prompt caching setting off"


def test_gateway_stream_missing_gateway_is_one_error_and_cancel_ends_it(monkeypatch) -> None:
    held = threading.Event()
    _fake_gateway(monkeypatch, hold=held)
    out = _Out()
    host = sidecar.Host(out, sidecar.handlers(set(), set()))
    host.serve(io.StringIO('{"id": 1, "op": "gateway_stream", "provider": "nope", "model": "m"}\n'))
    rows = _wait(out, 2)
    assert rows[0]["event"]["kind"] == "error" and "nope" in rows[0]["event"]["error"]
    out2 = _Out()
    host2 = sidecar.Host(out2, sidecar.handlers(set(), set()))
    host2.serve(io.StringIO('{"id": 2, "op": "gateway_stream", "provider": "fake", "model": "m"}\n'))
    assert _wait(out2, 1)[0]["event"]["text"] == "hi"
    host2.serve(io.StringIO('{"id": 3, "op": "cancel", "target": 2}\n'))
    assert held.wait(5)
    rows = {r.get("id"): r for r in _wait(out2, 3) if "id" in r}
    assert rows[3]["result"] == {"cancelled": True} and rows[2]["result"] == {"streamed": 1}


def test_hello_names_the_protocol() -> None:
    hello = sidecar.handlers({"x"}, set())["hello"]({})
    assert hello["protocol"] == sidecar.PROTOCOL and hello["only"] == ["x"]


def test_memory_report_is_this_hosts_python_report() -> None:
    out = _Out()
    host = sidecar.Host(out, sidecar.handlers(set(), set()))
    host.serve(io.StringIO('{"id": 1, "op": "memory_report", "collect": false, "top": 5}\n'))
    deadline = time.monotonic() + 60
    while not out.lines() and time.monotonic() < deadline:
        time.sleep(0.05)
    row = out.lines()[0]
    assert row["ok"] is True, row
    assert {"process", "gc", "containers"} <= set(row["result"])


def test_catalog_fields_come_from_the_provider_and_a_failing_one_is_public(monkeypatch) -> None:
    from backend.uefn_plugins import spaces
    from backend.uefn_plugins.plugin_host import tool_registry

    class Provider(spaces.Provider):
        def catalog_item(self, raw):
            if raw["slug"] == "bad":
                raise RuntimeError("down")
            return {"audience_id": "t1", "mine": True}

        def catalog_extras(self, payload):
            return {"audiences": payload.get("shared") is True}

    monkeypatch.setattr(spaces, "has_provider", lambda: True)
    monkeypatch.setattr(spaces, "provider", lambda: Provider())
    monkeypatch.setattr(tool_registry, "is_uefn_agent_tool_plugin", lambda pid: pid == "tools")
    got = sidecar._store_catalog_fields({"items": [{"slug": "a"}, {"slug": "bad"}, "junk"], "payload": {"shared": True}, "plugins": ["tools", "x"]})
    assert got == {"has_provider": True, "items": [{"audience_id": "t1", "mine": True}, {}], "extras": {"audiences": True}, "tool_plugins": ["tools"]}
    monkeypatch.setattr(spaces, "has_provider", lambda: False)
    assert sidecar._store_catalog_fields({"items": [{"slug": "a"}]})["items"] == [{}]


def test_model_catalog_is_what_the_rust_resolver_reads(monkeypatch) -> None:
    from backend.uefn_plugins.plugin_host import gateways
    from frontend import favorite_models as fm
    from frontend.settings import PanelSettings

    def agents(_settings, backend="", signed_in_only=False):
        return {"claude_code": {"claude-opus-5-5", "auto"}} | ({} if signed_in_only else {"codex": {"gpt-6"}})

    monkeypatch.setattr(PanelSettings, "load", classmethod(lambda cls: cls()))
    monkeypatch.setattr(fm, "_available_agent_models", agents)
    monkeypatch.setattr(fm, "coding_agent_backends", lambda: frozenset({"claude_code", "codex"}))
    monkeypatch.setattr(fm, "api_backends", lambda: frozenset({"openai"}))
    monkeypatch.setattr(fm, "_available_api_models", lambda: {"openai": {"gpt-6-mini"}})
    monkeypatch.setattr(gateways, "registered_coding_agent_ids", lambda: ["claude_code", "codex"])
    monkeypatch.setattr(gateways, "get_coding_agent_registration", lambda aid: {"normalize_model": lambda m: "auto" if m == "default" else m} if aid == "claude_code" else {})
    monkeypatch.setattr(gateways, "registered_providers", lambda: ["openai"])
    monkeypatch.setattr(gateways, "provider_option", lambda p, key: {"fallback_model": "gpt-6-mini", "billing": "api_key"}.get(key))
    monkeypatch.setattr(gateways, "provider_visible", lambda p: True)
    assert sidecar.handlers(set(), set())["model_catalog"]({}) == {"catalog": {
        "coding_agents": ["claude_code", "codex"],
        "api_backends": ["openai"],
        "agents": {"claude_code": {"models": ["auto", "claude-opus-5-5"], "logged_in": True}, "codex": {"models": ["gpt-6"], "logged_in": False}},
        "api_models": {"openai": ["gpt-6-mini"]},
        "aliases": {"claude_code": {"default": "auto"}},
        "fallbacks": [{"provider": "openai", "model": "gpt-6-mini", "visible": True}],
        "billing": {"openai": "api_key"},
    }}


def test_status_says_how_long_the_tool_server_is_idle_and_whether_a_call_runs(monkeypatch) -> None:
    from backend.bridge import shared_mcp

    monkeypatch.setattr(shared_mcp, "_shared_serving", False)
    assert sidecar._status({})["tools_idle_s"] >= 1e9  # no tool server here (an isolated host)
    monkeypatch.setattr(shared_mcp, "_shared_serving", True)
    monkeypatch.setattr(shared_mcp, "_last_traffic", time.monotonic() - 700)
    monkeypatch.setattr(shared_mcp, "_inflight", {})
    status = sidecar._status({})
    assert 690 < status["tools_idle_s"] < 800 and status["busy"] is False and status["working"] is False
    monkeypatch.setattr(shared_mcp, "_inflight", {(1, "7"): object()})
    status = sidecar._status({})
    assert status["busy"] is True and status["working"] is True


def test_a_plugins_keep_alive_makes_the_host_busy_until_it_releases(monkeypatch) -> None:
    from backend.bridge import shared_mcp
    from backend.uefn_plugins.plugin_host.api import _PluginApi

    monkeypatch.setattr(shared_mcp, "_shared_serving", False)
    bot = _PluginApi("fakebot")
    bot.keep_alive("gateway connected")
    try:
        status = sidecar._status({})
        assert status["busy"] is True and status["working"] is False
        [row] = [row for row in status["keep_alive"] if row["plugin"] == "fakebot"]
        assert row["reason"] == "gateway connected"
        assert row["restartable"] is False, "a plugin that asked to be kept is never restarted"
    finally:
        bot.release()
    status = sidecar._status({})
    assert status["busy"] is False and not any(row["plugin"] == "fakebot" for row in status["keep_alive"])


def test_a_holding_plugins_idle_time_starts_over_with_each_call_to_it(monkeypatch) -> None:
    from backend.bridge import shared_mcp
    from backend.uefn_plugins.plugin_host import keep_alive, tool_registry

    monkeypatch.setattr(shared_mcp, "_shared_serving", False)
    monkeypatch.setitem(keep_alive._USED, "fakewatch", time.monotonic() - 2400)
    keep_alive.hold("fakewatch", "background: true in plugin.json", restartable=True)
    try:
        [row] = [row for row in sidecar._status({})["keep_alive"] if row["plugin"] == "fakewatch"]
        assert row["restartable"] is True and row["idle_s"] >= 2400
        with tool_registry.plugin_tool_slot("fakewatch"):
            pass
        [row] = [row for row in sidecar._status({})["keep_alive"] if row["plugin"] == "fakewatch"]
        assert row["idle_s"] < 60, "a tool call is use"
    finally:
        keep_alive.release("fakewatch")


def test_the_persons_messages_go_to_the_running_agent_until_it_refuses_one() -> None:
    from backend.agent.coding_agents import proc_exec, runner

    class Adapter:
        def send_user_message(self, conv_id: str, steer_id: str, text: str) -> bool:
            got.append((conv_id, steer_id, text))
            return text != "refuse"

    got: list[tuple[str, str, str]] = []
    steer = sidecar.handlers(set(), set())["steer"]
    messages = [{"steer_id": "s1", "text": "how long?"}, {"steer_id": "s2", "text": "refuse"}, {"steer_id": "s3", "text": "later"}]
    runner._register_messages(object(), "steer-c")  # an adapter without it: the tool result carries them
    assert steer({"conv_id": "steer-c", "messages": messages}) == {"sent": []}
    runner._register_messages(Adapter(), "steer-c")
    try:
        assert steer({"conv_id": "steer-c", "messages": messages}) == {"sent": ["s1"]}
        assert got == [("steer-c", "s1", "how long?"), ("steer-c", "s2", "refuse")]
        # Ducky's word beside a message is for the agent; the chat shows only what the person wrote.
        note = "[Ducky: answer it in the chat now.]"
        assert steer({"conv_id": "steer-c", "messages": [{"steer_id": "s4", "text": "eta?", "note": note}]}) == {"sent": ["s4"]}
        sent = got[-1][2]
        assert sent == f"eta?\n\n{note}"
        event = {"type": "user_steered", "steer_id": "s4", "text": sent}
        assert proc_exec.own_words("steer-c", event) == {**event, "text": "eta?"}
        assert proc_exec.own_words("steer-c", {"type": "user", "text": sent, "after": "t1"}) == {"type": "user", "text": "eta?", "after": "t1"}
        for other in ({"type": "text", "text": sent}, {"type": "user_steered", "text": "how long?"}):
            assert proc_exec.own_words("steer-c", other) is other
        assert proc_exec.own_words("another chat", event) is event
        # What Ducky says next goes out once the agent read the message, and shows nowhere.
        ask = {"steer_id": "s5", "text": "eta?", "note": note, "then": "[Ducky: go on.]"}
        assert steer({"conv_id": "steer-c", "messages": [ask]}) == {"sent": ["s5"]} and got[-1][1] == "s5"
        assert proc_exec.own_words("steer-c", event) == {**event, "text": "eta?"}
        assert got[-1] == ("steer-c", "", "[Ducky: go on.]")
        proc_exec.own_words("steer-c", {"type": "user", "text": sent})
        assert got[-2][1] == "s5", "said once, and not again for the saved block"
        for kind in ("user_steered", "user"):
            assert proc_exec.own_words("steer-c", {"type": kind, "text": "[Ducky: go on.]"}) is None
    finally:
        proc_exec.set_message_sender("steer-c", None)
    assert steer({"conv_id": "steer-c", "messages": messages}) == {"sent": []}


def test_a_message_a_tool_result_took_is_shown_by_the_running_turn() -> None:
    from frontend.ui_web import steer

    steered = sidecar.handlers(set(), set())["steered"]
    request = {"conv_id": "steered-c", "messages": [{"type": "user_steered", "steer_id": "s1", "text": "eta?"}]}
    assert steered(request) == {"shown": False}, "no turn here: the app shows it"
    got: list[dict] = []
    steer.bind_run("steered-c", got.append)
    try:
        assert steered(request) == {"shown": True}
    finally:
        steer.end_run("steered-c")
    assert got == [{"type": "user_steered", "conv_id": "steered-c", "steer_id": "s1", "text": "eta?"}]


def test_the_person_ends_one_quick_helper_of_the_running_agent() -> None:
    from backend.agent.coding_agents import proc_exec, runner

    class Adapter:
        def stop_helper(self, conv_id: str, helper_id: str) -> bool:
            got.append((conv_id, helper_id))
            return helper_id == "h1"

    got: list[tuple[str, str]] = []
    stop = sidecar.handlers(set(), set())["stop_helper"]
    runner._register_helpers(object(), "helper-c")  # an adapter without helpers
    assert stop({"conv_id": "helper-c", "helper_id": "h1"}) == {"stopped": False}
    runner._register_helpers(Adapter(), "helper-c")
    try:
        assert stop({"conv_id": "helper-c", "helper_id": "h1"}) == {"stopped": True}
        assert stop({"conv_id": "helper-c", "helper_id": "gone"}) == {"stopped": False}
        assert stop({"conv_id": "another", "helper_id": "h1"}) == {"stopped": False}
        assert got == [("helper-c", "h1"), ("helper-c", "gone")]
    finally:
        proc_exec.set_helper_stopper("helper-c", None)
    assert stop({"conv_id": "helper-c", "helper_id": "h1"}) == {"stopped": False}


def test_a_chats_next_turn_loads_the_chat_once_its_stopped_turn_has_ended(monkeypatch) -> None:
    # Dec 10 2026: a turn sent right after a Stop loaded the chat before the stopped turn
    # stored its session id, and ran in a new Claude Code session with no context.
    from types import SimpleNamespace

    from backend.agent.coding_agents import runner
    from backend.uefn_plugins.plugin_host import events
    from frontend import settings
    from frontend.ui_web.chats import conversations

    order: list[str] = []
    pushed: list[dict] = []
    first_may_end = threading.Event()

    def run(conv, text, **kw):
        order.append(f"run {text}")
        if text == "first":
            first_may_end.wait(5)
        order.append(f"end {text}")
        return {"ok": True}

    monkeypatch.setattr(runner, "run_coding_agent_message", run)
    monkeypatch.setattr(events, "push_ui_event", pushed.append)
    monkeypatch.setattr(settings, "apply_workspace_env", lambda root: None)
    monkeypatch.setattr(settings, "PanelSettings", SimpleNamespace(load=lambda: SimpleNamespace(uefn_project_root="")))
    monkeypatch.setattr(conversations, "load_conversation", lambda conv_id: order.append(f"load {conv_id}") or SimpleNamespace(messages=[]))

    def turn(text: str, conv_id: str = "c", cancel: threading.Event | None = None) -> threading.Thread:
        req = {"conv_id": conv_id, "run_id": text, "text": text, "cancel_event": cancel or threading.Event()}
        thread = threading.Thread(target=sidecar._coding_agent_turn, args=(req,))
        thread.start()
        return thread

    def until(seen) -> None:
        deadline = time.monotonic() + 5
        while not seen() and time.monotonic() < deadline:
            time.sleep(0.01)

    first = turn("first")
    until(lambda: "run first" in order)
    second = turn("second")  # the backend starts it as soon as it asked the first to stop
    until(lambda: any(row.get("run_id") == "second" for row in pushed))
    turn("other", "d").join(5)  # another chat's turn is never held
    assert order == ["load c", "run first", "load d", "run other", "end other"]
    assert pushed == [{"conv_id": "c", "run_id": "second", "type": "status", "text": "Waiting for the stopped turn to finish…"}]
    first_may_end.set()
    first.join(5)
    second.join(5)
    assert order[5:] == ["end first", "load c", "run second", "end second"]
    assert sidecar._turn_ended == {}

    # A turn stopped while it waits starts anyway, and ends as a stopped turn does.
    order.clear()
    first_may_end.clear()
    first = turn("first")
    until(lambda: "run first" in order)
    stop = threading.Event()
    second = turn("second", cancel=stop)
    stop.set()
    second.join(5)
    assert order == ["load c", "run first", "load c", "run second", "end second"]
    first_may_end.set()
    first.join(5)
    assert sidecar._turn_ended == {}
