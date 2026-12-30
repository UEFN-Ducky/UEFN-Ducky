"""What a coding-agent turn start writes and what a failed edit record leaves behind."""

from __future__ import annotations

import json
import logging
from pathlib import Path
from types import SimpleNamespace

import pytest

from backend.agent.coding_agents import mcp_inject, runner
from backend.workspace.identity import RunContext

HOST_ENV = {"DUCKY_AGENT_HOST_PIPE": "pipe", "DUCKY_AGENT_HOST_KEY": "key"}


def _servers(settings=None):
    return {"uefn": {"type": "stdio", "command": "node", "args": ["bridge.mjs"],
                     "env": {"DUCKY_BRIDGE_ARGV": json.dumps(["py", "-m", "bridge"]), "PORT": "4200"}}}


@pytest.fixture
def config_dir(tmp_path, monkeypatch):
    monkeypatch.setattr(mcp_inject, "build_uefn_mcp_servers", _servers)
    monkeypatch.setattr(mcp_inject, "coding_agents_tmp_dir", lambda: tmp_path)
    return tmp_path


@pytest.fixture
def turn(tmp_path, monkeypatch, config_dir):
    """One turn of a fake CLI; returns (run it, what the CLI saw)."""
    from backend.agent.coding_agents import file_changes, readiness
    from backend.agent.coding_agents.base import CodingAgentLaunchResult
    from backend.uefn_plugins.plugin_host.testing import patch_host
    from frontend.ui_web import live_agent_runs, workspace_bootstrap

    seen: dict = {}

    def launch(**kwargs):
        seen["mcp"] = Path(kwargs["mcp_config_path"]).read_bytes()
        seen["prompt"] = kwargs["prompt"]
        for event in seen.get("events", ()):
            kwargs["push"](event)
        return CodingAgentLaunchResult(ok=True, effective_mode="agent", reply_text="done",
                                       blocks=[{"type": "tool_call", "id": "c", "name": "Edit"}])

    class Changes:
        def __init__(self, *a):
            pass

        def wrap(self, push):
            return push

        def enrich_blocks(self, blocks):
            pass

        def close(self, status):
            pass

    adapter = SimpleNamespace(label="Test CLI", detect=lambda _: SimpleNamespace(available=True),
                              capabilities=SimpleNamespace(resume=False), launch=launch)
    monkeypatch.setattr(runner, "normalize_coding_agent", lambda _: "codex")
    monkeypatch.setattr(runner, "get_adapter", lambda _: adapter)
    monkeypatch.setattr(runner, "coding_mode_launch_kwargs", lambda *a: {})
    monkeypatch.setattr(runner.PanelSettings, "load", lambda: SimpleNamespace(uefn_project_root=str(tmp_path)))
    monkeypatch.setattr(runner, "apply_workspace_env", lambda *a: None)
    monkeypatch.setattr(runner, "coding_agent_cfg", lambda *a: {})
    monkeypatch.setattr(runner, "bootstrap_system_prompt", lambda **kw: (seen.__setitem__("system", kw), "")[1])
    monkeypatch.setattr(runner, "memory_hint", lambda *a: "")
    monkeypatch.setattr(runner, "launch_env", lambda **kw: {})
    monkeypatch.setattr(runner, "_normalize_launch_model", lambda *a: "model")
    monkeypatch.setattr(runner, "record_coding_agent_usage", lambda *a, **kw: None)
    monkeypatch.setattr(runner, "checkpoint_coding_turn", lambda *a, **kw: None)
    monkeypatch.setattr(runner, "_emit_assistant", lambda *a, **kw: kw)
    monkeypatch.setattr(runner, "_agent_host_env", lambda: {})
    patch_host(monkeypatch, "get_coding_agent_registration", lambda *a: {})
    monkeypatch.setattr(mcp_inject, "deployed_skill_packs", lambda *a: ("", []))
    monkeypatch.setattr(workspace_bootstrap, "build_run_context",
                        lambda *a, **kw: RunContext(run_id="turn", conv_id="chat", coding_agent="codex"))
    monkeypatch.setattr(workspace_bootstrap, "build_journal", lambda: None)
    monkeypatch.setattr(workspace_bootstrap, "record_external_edits", lambda *a: [])
    monkeypatch.setattr(file_changes, "TurnFileChanges", Changes)
    monkeypatch.setattr(live_agent_runs, "set_live_writer", lambda *a: None)
    monkeypatch.setattr(readiness, "launch_with_ready_tools", lambda adapter, **kw: adapter.launch(**kw))

    def run(text="edit", push=lambda e: None):
        conv = SimpleNamespace(id="chat", coding_agent="codex", messages=[], ducky_name="",
                               ducky_personality="", coding_agent_stats={}, model="model")
        return runner._run_coding_agent_message(conv, text, model="model", push=push, run_id="turn")

    return run, seen


def test_a_finished_turn_frees_its_chat_without_a_gc_pass(turn, monkeypatch) -> None:
    import gc
    import weakref

    from backend.workspace import ai_ignore

    monkeypatch.setattr(ai_ignore, "current_policy", lambda: SimpleNamespace(strict=False))

    class Chat(SimpleNamespace):
        pass

    run, _ = turn
    run()  # imports and first-call caches outside the measured turn
    conv = Chat(id="chat", coding_agent="codex", messages=[], ducky_name="", ducky_personality="",
                coding_agent_stats={}, model="model")
    gone = weakref.ref(conv)
    gc.collect()
    gc.disable()
    try:
        outcome = runner.run_coding_agent_message(conv, "edit", model="model", push=lambda e: None, run_id="turn")
        assert outcome.get("ok") is not False, outcome
        del conv, outcome
        alive = gone()
        held = [type(r).__name__ for r in gc.get_referrers(alive)] if alive is not None else []
        assert alive is None, f"the chat outlived its turn, held by {held}"
    finally:
        gc.enable()


def test_an_adapters_quicker_look_is_used_before_a_turn(turn, monkeypatch) -> None:
    run, seen = turn
    adapter = runner.get_adapter("codex")
    adapter.detect_for_turn = lambda _: SimpleNamespace(available=False, status="gone")
    assert run()["error"] == "gone" and "prompt" not in seen
    del adapter.detect_for_turn
    assert run()["ok"] is True


def test_a_big_edit_reaches_the_window_without_its_texts(turn, monkeypatch) -> None:
    run, seen = turn
    checkpoints: list = []
    wrap = runner._TurnCheckpoint.wrap
    monkeypatch.setattr(runner._TurnCheckpoint, "wrap", lambda self, push: (checkpoints.append(self), wrap(self, push))[1])
    big = {"path": "a.verse", "before": "a" * 3000, "after": "b" * 3000, "linesAdded": 1, "linesRemoved": 1}
    small = {"path": "b.verse", "before": "", "after": "x"}
    seen["events"] = [
        {"type": "tool", "tool": {"id": "c", "name": "Edit", "arguments": {}}},
        {"type": "tool_done", "tool": {"id": "c", "name": "Edit", "status": "success",
                                       "fileEdit": big, "fileEdits": [big, small]}},
    ]
    pushed: list = []
    run(push=pushed.append)
    done = [event["tool"] for event in pushed if event.get("type") == "tool_done"]
    assert len(done) == 1, pushed
    assert done[0]["fileEdit"] == {**big, "before": "", "after": "", "contentOmitted": True}
    assert done[0]["fileEdits"] == [done[0]["fileEdit"], small]
    # The adapter's own event and the stored row keep the texts.
    assert seen["events"][1]["tool"]["fileEdit"]["before"] == "a" * 3000
    stored = [b for b in checkpoints[0].blocks if b.get("id") == "c"]
    assert stored[0]["file_edits"][0]["after"] == stored[0]["file_edit"]["after"] == "b" * 3000


def test_a_failed_edit_record_is_logged(turn, monkeypatch, caplog) -> None:
    from frontend.ui_web import workspace_bootstrap

    run, _ = turn
    clean = run()

    def locked(*a):
        raise OSError("ledger locked")

    monkeypatch.setattr(workspace_bootstrap, "record_external_edits", locked)
    with caplog.at_level(logging.WARNING, logger=runner.__name__):
        failed = run()
    def stable(outcome):
        return {k: v for k, v in outcome.items() if k not in ("push", "images_since", "live")}

    assert stable(failed) == stable(clean)  # the turn's answer does not change
    warnings = [r for r in caplog.records if "could not record the agent's edits" in r.getMessage()]
    assert len(warnings) == 1 and "turn" in warnings[0].getMessage() and warnings[0].exc_info


def test_matched_entries_are_named_in_the_user_prompt(turn, monkeypatch) -> None:
    run, seen = turn
    asked: list = []

    def hint(root, conv_id, task):
        asked.append((conv_id, task))
        return "Memory entries that fit this message: zz-release" if "release" in task else ""

    monkeypatch.setattr(runner, "memory_hint", hint)
    run("release the app")
    assert "[Memory entries that fit this message: zz-release]" in seen["prompt"]
    assert "release the app" in seen["prompt"]
    assert "task" not in seen["system"]  # the system prompt never gets the message
    run("fix the roads")
    assert "Memory entries" not in seen["prompt"]
    assert asked == [("chat", "release the app"), ("chat", "fix the roads")]


def test_a_turn_leaves_no_config_or_prompt_file_behind(turn, config_dir) -> None:
    # Both carry the run's identity and prompt; only a daily sweep removed them before.
    run, seen = turn
    run()
    assert seen["mcp"], "the turn did write its config"
    left = [p.name for p in config_dir.iterdir() if p.name.startswith(("uefn-mcp-", "ducky-prompt-"))]
    assert left == []


def test_a_failed_setup_step_ends_the_turn_cleanly(turn, config_dir, monkeypatch) -> None:
    # launch_env raising used to leave steer bound, the config on disk and no agent_stopped.
    from frontend.ui_web import steer

    run, _ = turn
    ended: list = []
    monkeypatch.setattr(steer, "end_run", lambda cid: ended.append(cid))

    def broken(**_kw):
        raise OSError("env broke")

    monkeypatch.setattr(runner, "launch_env", broken)
    pushed: list = []
    out = run(push=pushed.append)
    assert out["ok"] is False and "env broke" in out["error"]
    assert ended == ["chat"]
    assert any(e.get("type") == "agent_stopped" for e in pushed)
    left = [p.name for p in config_dir.iterdir() if p.name.startswith(("uefn-mcp-", "ducky-prompt-"))]
    assert left == []


def test_a_plugins_model_names_and_thinking_env_reach_its_cli(monkeypatch) -> None:
    from backend.uefn_plugins.plugin_host.testing import patch_host

    mine = {"normalize_model": lambda m: "auto" if m == "default" else m,
            "thinking_env": lambda effort: {"CLI_THINKING": effort.upper(), "CLI_TOKENS": 4}}
    patch_host(monkeypatch, "get_coding_agent_registration", lambda aid: mine if aid == "mine" else {})
    assert [runner._normalize_launch_model("mine", m) for m in (" default ", "opus")] == ["auto", "opus"]
    assert runner._normalize_launch_model("other", "default") == ""  # the CLI's own default
    assert runner._thinking_env("mine", "high") == {"DUCKY_THINKING_EFFORT": "high", "CLI_THINKING": "HIGH", "CLI_TOKENS": "4"}
    assert runner._thinking_env("other", "") == {"DUCKY_THINKING_EFFORT": "off"}


def test_a_signed_out_cli_goes_to_its_plugin_once(turn, monkeypatch) -> None:
    from backend.agent.coding_agents import readiness
    from backend.agent.coding_agents.base import CodingAgentLaunchResult
    from backend.uefn_plugins.plugin_host.testing import patch_host

    run, _ = turn
    asked: list = []

    def on_needs_login(**kw):
        asked.append((kw["agent_id"], kw["reply"], kw["result"].status))
        return {"ok": False, "error": "sign in first"}

    def ends_with(status):
        result = CodingAgentLaunchResult(ok=False, status=status, effective_mode="agent", reply_text="Not logged in")
        monkeypatch.setattr(readiness, "launch_with_ready_tools", lambda adapter, **kw: result)

    patch_host(monkeypatch, "get_coding_agent_registration", lambda *a: {"on_needs_login": on_needs_login})
    ends_with("needs_login")
    assert run()["error"] == "sign in first"
    ends_with("error")  # any other failure is the turn's own
    assert run().get("error") != "sign in first"
    assert asked == [("codex", "Not logged in", "needs_login")]


def test_attached_pictures_stay_inside_the_chat_folder(tmp_path, monkeypatch) -> None:
    from frontend.ui_web.chats import store

    monkeypatch.setattr(store, "get_conversations_dir", lambda _root=None: tmp_path / "convs")
    (tmp_path / "convs" / "chat" / "attachments").mkdir(parents=True)
    (tmp_path / "convs" / "chat" / "attachments" / "a.png").write_bytes(b"png")
    (tmp_path / "secret.png").write_bytes(b"png")
    conv = SimpleNamespace(id="chat", messages=[{"role": "user", "attachments": [
        {"kind": "image", "path": "attachments/a.png"},
        {"kind": "image", "path": "../../secret.png"},
    ]}])
    got = runner.collect_image_paths(conv, str(tmp_path))
    assert [Path(p).name for p in got] == ["a.png"]


@pytest.mark.parametrize("host", [False, True], ids=["app", "host"])
def test_the_config_is_written_once(turn, monkeypatch, host) -> None:
    run, seen = turn
    monkeypatch.setattr(runner, "_agent_host_env", lambda: HOST_ENV if host else {})
    dumps, writes, reads = [], [], []
    real_dump, real_write, real_read = json.dump, Path.write_text, Path.read_text
    monkeypatch.setattr(mcp_inject.json, "dump", lambda *a, **k: (dumps.append(1), real_dump(*a, **k))[1])
    monkeypatch.setattr(Path, "write_text", lambda self, *a, **k: (writes.append(self.name), real_write(self, *a, **k))[1])
    monkeypatch.setattr(Path, "read_text", lambda self, *a, **k: (reads.append(self.name), real_read(self, *a, **k))[1])
    run()
    mcp_writes = [n for n in writes if n.startswith("uefn-mcp-")]
    assert len(dumps) + len(mcp_writes) == 1
    assert not [n for n in reads if n.startswith("uefn-mcp-")]
    env = json.loads(seen["mcp"])["mcpServers"]["uefn"]["env"]
    assert (env.get("DUCKY_AGENT_HOST_PIPE") == "pipe") is host


@pytest.mark.parametrize("host", [False, True], ids=["app", "host"])
def test_the_config_equals_the_old_two_step_result(config_dir, monkeypatch, host) -> None:
    from frontend.agent_host import steer_host

    identity = RunContext(run_id="r1", conv_id="c1", coding_agent="claude")
    monkeypatch.setattr(steer_host, "mcp_env", lambda: HOST_ENV if host else {})
    old = mcp_inject.write_uefn_mcp_config(conv_id="c1", settings=object(), identity=identity)
    runner._add_agent_host_env(old)  # what a turn did before: write, read back, write again
    new = mcp_inject.write_uefn_mcp_config(conv_id="c1", settings=object(), identity=identity,
                                           uefn_env=runner._agent_host_env())
    assert new.read_bytes() == old.read_bytes()
