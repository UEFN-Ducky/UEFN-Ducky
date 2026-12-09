"""A failed workflow run tells its chat which step failed and how that step's output ended."""

from __future__ import annotations

from backend.tools.panel import panel_automations as pa


def test_the_notice_names_the_failed_step_and_its_last_output(monkeypatch) -> None:
    sent: list[str] = []
    monkeypatch.setattr("backend.automations.store.get_workflow", lambda wid: {"name": "UEFN Ducky Release"})
    monkeypatch.setattr("backend.agent.a2a_client.send_notice", lambda **kw: sent.append(kw["body"]))
    tail = "\n".join(f"line {n}" for n in range(30)) + "\nFAILED test_x.py::test_y\nRELEASE_TESTS_RC_1"
    out = {"ok": False, "error": "Command failed (exit code 1).", "run": "r1", "steps": [
        {"ok": True, "id": "a", "label": "Worktree"},
        {"ok": False, "id": "b", "label": "Tests", "result": {"data": {"ok": False, "output_tail": tail}}},
    ]}

    pa._tell_caller("lead", "wf", out)

    body = sent[0]
    assert "finished: failed: Command failed (exit code 1)." in body
    assert "Failed step: Tests" in body
    assert "FAILED test_x.py::test_y" in body and "RELEASE_TESTS_RC_1" in body
    assert "line 0\n" not in body  # only the end of the output


def test_a_passing_run_adds_no_failure_lines() -> None:
    assert pa._failed_step_lines([{"ok": True, "label": "Tests"}]) == []


def test_a_run_that_went_fine_wakes_only_a_ducky_waiting_for_it(monkeypatch) -> None:
    from types import SimpleNamespace

    sent: list[str] = []
    posted: list[str] = []
    said = {"text": "Done, it is live."}
    monkeypatch.setattr("backend.automations.store.get_workflow", lambda wid: {"name": "Release"})
    monkeypatch.setattr("backend.agent.a2a_client.send_notice", lambda **kw: sent.append(kw["body"]))
    monkeypatch.setattr("frontend.ui_web.chats.conversations.load_conversation",
                        lambda cid: SimpleNamespace(messages=[{"role": "assistant", "content": said["text"]}]))
    monkeypatch.setattr("frontend.ui_web.chats.saves.append_message", lambda conv, msg: posted.append(msg["content"]))

    pa._tell_caller("lead", "wf", {"ok": True, "run": "abc123"})
    assert len(posted) == 1 and not sent

    said["text"] = "Started it.\n\nWAITING: release run `abc123`."
    pa._tell_caller("lead", "wf", {"ok": True, "run": "abc123"})
    assert len(sent) == 1

    pa._tell_caller("lead", "wf", {"ok": False, "error": "boom", "run": "zzz"})
    assert len(sent) == 2 and len(posted) == 1
