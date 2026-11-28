"""Model providers: both backends keep a gateway's accounts and keys the same way, and a
turn's recorded tries (text, a tool call, an error mid-stream, a rate limit then success)
come out of the turn wrapper as the same events. Nothing reaches a real provider: the
tries are replayed, and keys are made up."""

from __future__ import annotations

import asyncio
import dataclasses
import json
from typing import Any

import pytest

from .parity_harness import plain

P = "openai"


@pytest.fixture
def state(rust_store):
    """``state.reset()``: no accounts and no keys; ``state.snapshot()``: accounts.json and
    every key, as Python reads them from disk now."""
    from backend.agent import accounts, secrets

    class State:
        @staticmethod
        def reset() -> None:
            accounts._state_path().unlink(missing_ok=True)
            secrets.save_keys({})
            secrets.clear_memory_cache()

        @staticmethod
        def snapshot() -> tuple[dict, dict]:
            secrets.clear_memory_cache()
            path = accounts._state_path()
            data = json.loads(path.read_text(encoding="utf-8")) if path.is_file() else {}
            return data, secrets.load_keys(use_cache=False)

    State.reset()
    yield State
    State.reset()


def _named(value: Any, ids: dict[str, str]) -> Any:
    """``value`` with each made-up account id put as its name."""
    text = json.dumps(value)
    for real, name in ids.items():
        text = text.replace(real, name)
    return json.loads(text)


def test_account_calls_answer_and_store_the_same(python, rust_store, state) -> None:
    seen = []
    for call in (python.call, rust_store.call):
        state.reset()
        answers, ids = [], {}

        def step(*args: Any) -> Any:
            answer = plain(call(*_named(list(args), {v: k for k, v in ids.items()})))
            answers.append(answer)
            return answer

        ids[step("add_gateway_account", "OpenAI ", "Work", "key")[1]["result"]["id"]] = "<A>"
        ids[step("add_gateway_account", P)[1]["result"]["id"]] = "<B>"
        for args in (
            ("add_gateway_account", P, "x", "token"), ("add_gateway_account", ""), ("add_gateway_account", None),
            ("rename_gateway_account", P, "<A>", "  "), ("rename_gateway_account", P, "nope", "x"),
            ("reorder_gateway_accounts", P, ["<B>", "default"]), ("reorder_gateway_accounts", P),
            ("set_gateway_account", P, "<A>"), ("set_gateway_account", P, "gone"),
            ("set_chat_account", "c1", P, "default"), ("get_chat_account", "c1", P), ("get_chat_account", "c2", P),
            ("set_chat_account", "", P, "x"), ("set_chat_account", "c1", P, "nope"), ("set_chat_account", "c3", P, "<B>"),
            ("set_chat_account", "c3", P), ("get_chat_account", "c3", P), ("get_chat_account", "c1", "anthropic"),
            ("set_gateway_account_key", P, "<B>", "sk-made-up-1", " https://proxy.example/v1/ "),
            ("set_gateway_account_key", P, "<B>", "", "ftp://x"), ("set_gateway_account_key", P, "default", "  sk-made-up-0 "),
            ("set_gateway_account_key", P, "<A>", "", None), ("set_gateway_account_key", P, "nope", "k"),
            ("set_gateway_auto_switch", P, False), ("set_gateway_auto_switch", P),
        ):  # fmt: skip
            step(*args)
        seen.append((_named(answers, ids), _named(state.snapshot(), ids)))
    (ours_answers, ours_state), (theirs_answers, theirs_state) = seen[1], seen[0]
    assert ours_answers == theirs_answers
    assert ours_state == theirs_state
    data, keys = theirs_state
    assert keys == {P: "sk-made-up-0", f"{P}@<B>": "sk-made-up-1"}
    rows = data["providers"][P]["accounts"]
    assert [row["id"] for row in rows] == ["<B>", "default", "<A>"] and rows[2]["label"] == "<A>"
    assert rows[0]["base_url"] == "https://proxy.example/v1" and data["providers"][P]["auto_switch"] is True
    assert data["chat_accounts"] == {"c1": {P: "default"}}


# One turn's tries, each a list of events or ``{"raise": text}`` (the gateway raised).
def _text(t: str) -> dict:
    return {"kind": "text_delta", "text": t}


_DONE = {"kind": "done", "stop_reason": "end_turn", "usage": {"input_tokens": 12, "output_tokens": 3}}
_TOOL = {"kind": "tool_calls", "tool_calls": [{"id": "call_1", "name": "workspace_read_file", "arguments": {"path": "a.verse"}}]}
_THINK = {"kind": "thinking", "text": "Reading first.", "thinking_blocks": [{"type": "thinking", "thinking": "x", "signature": "s"}]}
_LIMIT = {"kind": "error", "error": "Error code: 429 rate_limit_exceeded"}
TURNS = {
    "text": [[{"kind": "status", "text": "Thinking…", "percent": 40.0}, _text("Hel"), _text("lo ü"), _DONE]],
    "tool call": [[_THINK, _TOOL, {**_DONE, "stop_reason": "tool_use"}]],
    "error mid-stream": [[_text("a"), {"raise": "KeyError: 'choices'"}]],
    "error event mid-stream": [[_text("a"), {"kind": "error", "error": "HTTP 503 overloaded"}]],
    "busy then success": [[{"kind": "error", "error": "HTTP 503 overloaded"}], [_text("ok"), _DONE]],
    "cut off then success": [[{"raise": "IncompleteRead(0 bytes read)"}], [_DONE]],
    "busy every time": [[{"kind": "error", "error": "too many streams, retry shortly"}]] * 3,
    "rate limit then success": [[_LIMIT], [_text("from the second key"), _DONE]],
    "rate limit raised then success": [[{"raise": "429 Too Many Requests"}], [_DONE]],
    "rate limit after output": [[_text("half"), {"kind": "error", "error": "insufficient_quota"}]],
    "every account full": [[_LIMIT], [_LIMIT], [_DONE]],
}


def _python_turn(key: str, tries: list, conv_id: str = "") -> dict:
    from backend.agent import providers
    from backend.agent.providers.base import StreamEvent, StreamEventKind, ToolCallRequest

    left, used, wrapped = list(tries), [], None

    def event(step: dict) -> StreamEvent:
        calls = [ToolCallRequest(**call) for call in step.get("tool_calls") or ()]
        rest = {name: value for name, value in step.items() if name not in ("kind", "tool_calls")}
        return StreamEvent(kind=StreamEventKind(step["kind"]), tool_calls=calls, **rest)

    class Replay:
        async def stream_turn(self, **_kwargs: Any):
            used.append(wrapped._account)
            for step in left.pop(0) if left else []:
                if "raise" in step:
                    raise RuntimeError(step["raise"])
                yield event(step)

    wrapped = providers._UsageTrackingProvider(
        Replay(), provider=P, model="m", account=providers._account_for_key(P, key), rebuild=lambda _key: Replay(), conv_id=conv_id
    )

    async def run() -> dict:
        events, raised = [], None
        try:
            async for one in wrapped.stream_turn(system="", messages=[], tools=[]):
                row = dataclasses.asdict(one)
                events.append({**row, "kind": one.kind.value})
        except Exception as exc:  # noqa: BLE001 - what the gateway raised reaches the runner
            raised = str(exc)
        return {"events": events, "raised": raised, "tries": used}

    return asyncio.run(run())


@pytest.mark.parametrize("name", list(TURNS))
@pytest.mark.parametrize("accounts_kept", [1, 2])
def test_a_turn_streams_the_same_events(rust_store, state, monkeypatch, name, accounts_kept) -> None:
    from backend.agent import accounts, providers, secrets

    monkeypatch.setattr(providers, "_RETRY_DELAYS", (0.0, 0.0, 0.0))
    monkeypatch.setattr(providers._UsageTrackingProvider, "_log", lambda *a, **k: None)
    monkeypatch.setattr(providers._UsageTrackingProvider, "_count", lambda *a, **k: None)
    secrets.set_key(P, "sk-made-up-0")
    accounts.set_auto_switch(P, True)  # accounts.json exists from the start
    second = None
    if accounts_kept == 2:
        second = accounts.add_account(P, "Second", "key")
        accounts.set_account_key(P, second, "sk-made-up-1")
    before = accounts._state_path().read_text(encoding="utf-8")

    def exhausted() -> list[str]:
        data = json.loads(accounts._state_path().read_text(encoding="utf-8"))
        return sorted(data["providers"][P].get("exhausted", {}))

    theirs = _python_turn("sk-made-up-0", TURNS[name], conv_id="c1")
    theirs_full = exhausted()
    accounts._state_path().write_text(before, encoding="utf-8")
    status, ours = rust_store.request(
        "/__rs/providers/replay", {"provider": P, "key": "sk-made-up-0", "conv_id": "c1", "tries": TURNS[name], "delays": [0.0, 0.0, 0.0]}
    )
    assert status == 200 and ours["ok"] is True, ours
    assert ours["events"] == plain(theirs["events"])
    assert (ours["raised"], ours["outcome"]["tries"]) == (theirs["raised"], theirs["tries"])
    assert exhausted() == theirs_full
    # No key ever comes back out.
    assert "sk-made-up" not in json.dumps(ours)
    if accounts_kept == 2 and name == "rate limit then success":
        assert ours["outcome"]["tries"] == ["default", second] and ours["outcome"]["switched"] is True
        assert ours["events"][0]["text"] == "from the second key" and theirs_full == ["default"]
    if name == "busy then success":
        assert [event["kind"] for event in ours["events"]] == ["status", "text_delta", "done"]
        assert ours["events"][0]["text"] == providers._RETRY_STATUS and ours["outcome"]["retried"] == 1
