"""A plugin panel's model, voice and translate jobs (``plugins/host_llm.rs``) and the plugin
host's side of them (``plugin_host/llm.py``, the sidecar's ``complete`` op). Fakes only: no
model is called. The Rust cases skip until the backend serves ``/__rs/plugins/host_llm``."""

from __future__ import annotations

import pytest

from backend.uefn_plugins.plugin_host import llm, panel_methods, sidecar
from frontend.ui_web import bridge_jobs, plugin_host_api, plugin_llm


def _rust(rust_store, function: str, **body):
    status, reply = rust_store.request(f"/__rs/plugins/host_llm/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/plugins/host_llm yet")
    assert status == 200, reply
    return reply


@pytest.fixture
def enabled(monkeypatch):
    from backend.uefn_plugins.plugin_host import lifecycle

    monkeypatch.setattr(lifecycle, "is_plugin_enabled", lambda pid: True)


def _no_id(answer: dict) -> dict:
    return {**answer, "job_id": "<id>"} if "job_id" in answer else answer


def test_the_start_checks_are_pythons(rust_store, enabled) -> None:
    assert _rust(rust_store, "llm_request", plugin_id="p", user="  ") == plugin_host_api.llm_start("p", system="", user="  ")
    assert _rust(rust_store, "translate_check", plugin_id="other") == {
        "ok": False, "error": "translate_batch is only for the translation plugin"}
    asked = _rust(rust_store, "llm_request", plugin_id="P", user="hi", system="s", model="m")
    assert asked == {"model": "m", "system": "s", "prompt": "hi", "usage_agent": "plugin", "plugin_id": "p"}


def test_a_job_answers_as_bridge_jobs_answers(rust_store) -> None:
    answer = {"ok": True, "text": "bonjour"}
    rust = _rust(rust_store, "job", answer=answer)
    started = bridge_jobs.job_start(lambda: dict(answer))
    jid = started["job_id"]
    assert rust["done"] == _no_id(bridge_jobs.job_wait(jid, timeout=5))
    assert rust["again"] == bridge_jobs.job_poll(jid)
    held = bridge_jobs.job_start(lambda: __import__("time").sleep(0.2))
    assert rust["cancel"] == _no_id(bridge_jobs.job_cancel(held["job_id"]))
    assert rust["cancelled"] == _no_id(bridge_jobs.job_poll(held["job_id"]))
    assert rust["empty"] == bridge_jobs.job_poll(" ")


def test_the_complete_op_answers_a_plugin_with_its_gateway(monkeypatch) -> None:
    from backend.agent import batch_backends

    assert sidecar.handlers(set(), set())["complete"] is sidecar._complete
    monkeypatch.setattr(plugin_llm, "_resolve_api_model", lambda model="", provider="": ("fakegw", model or "m1"))
    monkeypatch.setattr(batch_backends, "supports_batch_complete", lambda name: name == "fakegw")
    plugin_llm.set_complete_override(lambda provider, model, system, user: f"{provider}/{model}:{system}|{user}")
    try:
        out = llm.complete({"plugin_id": "p", "model": "m2", "system": "s", "prompt": "hi"})
        assert out == {"ok": True, "text": "fakegw/m2:s|hi", "provider": "fakegw", "model": "m2"}
        assert llm.complete({"usage_agent": "voice", "system": "s", "prompt": "hi"})["text"] == "fakegw/m1:s|hi"
        monkeypatch.setattr(batch_backends, "supports_batch_complete", lambda name: False)
        assert "needs an API model" in llm.complete({"plugin_id": "p", "prompt": "hi"})["error"]
    finally:
        plugin_llm.set_complete_override(None)


def test_a_workflow_complete_with_no_prompt_says_so(monkeypatch) -> None:
    from backend.automations import runner

    monkeypatch.setattr(runner, "model_choice", lambda cfg: ("openai", "gpt-test"))
    out = llm.complete({"usage_agent": "workflow", "prompt": "  ", "attachments": [{"name": "a.png", "data_base64": ""}]})
    assert out == {"ok": False, "error": "prompt required", "provider": "openai", "model": "gpt-test"}


def test_tts_work_runs_the_plugins_synthesizer(monkeypatch, enabled) -> None:
    from backend.uefn_plugins.plugin_host import services

    monkeypatch.setattr(services, "get_tts_synthesizer", lambda pid: lambda text, voice: {"audio_b64": f"{text}/{voice}"})
    monkeypatch.setattr(services, "get_tts_voices_lister", lambda pid: lambda: [{"id": "v1"}, {"label": "no id"}, "x"])
    assert panel_methods.plugin_tts_work("p", " hi ", "v1") == {"audio_b64": "hi/v1", "ok": True}
    assert panel_methods.plugin_tts_work("p", " ") == {"ok": False, "error": "text required"}
    assert panel_methods.plugin_tts_voices_work("p") == {"ok": True, "voices": [{"id": "v1", "label": "v1"}]}
