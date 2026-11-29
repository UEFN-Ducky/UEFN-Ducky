"""The model calls the Rust backend asks of the plugin host: the gateways (the providers'
clients, a coding agent's one-shot answer) and the TTS voices are Store plugin code, so
they run here. The jobs, checks and panel methods around them are Rust's
(``plugins/host_llm.rs``, ``workflows/llm.rs``, ``agent/providers/voice.rs``).

- :func:`complete` is the sidecar's ``complete`` op: ``{model, system, prompt,
  attachments, usage_agent, plugin_id}`` -> ``{ok, text, provider, model}``.
- :func:`tts_work`, :func:`tts_voices_work` and :func:`translate_batch_work` are one plugin
  job's work, as ``plugin_host_api`` ran it on a bridge job.
"""

from __future__ import annotations

import asyncio
from typing import Any

_PLUGIN_NO_API_MODEL = (
    "UI translation needs an API model (Settings → LLMs gateway). "
    "{provider} hangs on batch translate — change Model in Settings → Languages."
)


def _plugin_complete(plugin_id: str, model: str, system: str, user: str) -> dict[str, Any]:
    """``plugin_host_api._llm_work``: a plugin panel's one-shot answer."""
    from frontend.ui_web import plugin_host_api as host

    return host._llm_work(plugin_id, system, user, model)


def _workflow_complete(model: str, system: str, prompt: str, attachments: list[dict[str, Any]]) -> dict[str, Any]:
    """A workflow model step: the node's pick (``runner._model_choice``) and
    ``llm_complete.complete_prompt``, with the pictures already read and scaled by Rust."""
    from backend.automations import llm_complete
    from backend.automations.runner import _model_choice

    provider, model_id = _model_choice({"model": model})
    if not attachments:
        out = llm_complete.complete_prompt(provider, prompt, model_id, system=system)
        return {**out, "provider": provider, "model": model_id}
    if llm_complete._one_shot_for(provider) is not None:
        return {"ok": False, "error": f"{provider.title()} models can't look at pictures in a workflow. Pick an API model (Anthropic, OpenAI, Google…) for this node."}
    text = prompt.strip()
    if not text:
        return {"ok": False, "error": "prompt required", "provider": provider, "model": model_id}
    from backend.agent.message_attachment import MessageAttachment
    from backend.agent.providers import make_provider
    from backend.agent.providers.base import ProviderMessage, StreamEventKind

    # ponytail: complete_prompt's API path with pictures already read (it takes paths);
    # one copy again once llm_complete moves (R7.4).
    pictures = [MessageAttachment(kind="image", name=str(a.get("name") or ""), mime=str(a.get("mime") or "image/png"), data_base64=str(a.get("data_base64") or "")) for a in attachments]
    try:
        from backend.uefn_plugins.plugin_host.gateways import resolve_gateway_credential

        key = resolve_gateway_credential(provider)
    except Exception:  # noqa: BLE001 - as complete_prompt: the saved key
        from backend.agent.secrets import get_key

        key = get_key(provider) or ""
    gateway = make_provider(provider, key, model=model_id)

    async def run() -> dict[str, Any]:
        chunks: list[str] = []
        async for ev in gateway.stream_turn(system=system, messages=[ProviderMessage(role="user", content=text, attachments=pictures)], tools=[]):
            if ev.kind == StreamEventKind.TEXT_DELTA and ev.text:
                chunks.append(ev.text)
            if ev.kind == StreamEventKind.ERROR:
                return {"ok": False, "error": ev.error or "complete failed"}
        return {"ok": True, "text": "".join(chunks), "prompt": text}

    return {**asyncio.run(run()), "provider": provider, "model": model_id}


def complete(req: dict[str, Any]) -> dict[str, Any]:
    model = str(req.get("model") or "").strip()
    system = str(req.get("system") or "")
    prompt = str(req.get("prompt") or "")
    agent = str(req.get("usage_agent") or "plugin").strip() or "plugin"
    try:
        if agent == "workflow":
            attachments = [a for a in req.get("attachments") or [] if isinstance(a, dict)]
            return _workflow_complete(model, system, prompt, attachments)
        if agent == "voice":
            from backend.voice.summary import complete_voice_text

            return complete_voice_text(system, prompt, model)
        return _plugin_complete(str(req.get("plugin_id") or ""), model, system, prompt)
    except Exception as exc:  # noqa: BLE001 - every failure is the caller's answer
        return {"ok": False, "error": str(exc) or "LLM complete failed"}


def tts_work(plugin_id: str, text: str, voice_id: str = "") -> dict[str, Any]:
    from frontend.ui_web.plugin_host_api import _tts_work

    return _tts_work(str(plugin_id or ""), str(text or ""), str(voice_id or ""))


def tts_voices_work(plugin_id: str) -> dict[str, Any]:
    from frontend.ui_web.plugin_host_api import _tts_voices_work

    return _tts_voices_work(str(plugin_id or ""))


def translate_batch_work(language: str, strings: Any = None, model: str = "") -> dict[str, Any]:
    from backend.tools.integrations.translation_service import run_translate_ui_batch

    return run_translate_ui_batch(
        str(language or "").strip(),
        strings if strings is not None else {},
        model=str(model or "").strip(),
        write_cache=True,
        require_enabled=True,
    )
