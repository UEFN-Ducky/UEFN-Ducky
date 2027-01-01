"""What a sandbox answer must say the same from the Python and the Rust backend, and what may
differ by platform. The parity tests compare ``portable(python) == portable(rust)``: every key
not in ``PLATFORM_FIELDS`` is compared, so a field only one backend sends (or a changed
refusal ``code``) fails even when the human text around it differs.

The codes and tool defaults mirror ``native_launcher/crates/backend/src/mcp/catalog.rs``
(``FAILURE_CODES``, ``SANDBOX_TOOLS``) and the panel's ``SandboxRefusal`` codes in
``types/panel/sandbox.ts``; a parity test pins them so a change on one side shows up here.
"""

from __future__ import annotations

from typing import Any

import pytest

# Keys that differ by nature (folders, ids, clocks, sizes) or by platform (wording, the wall
# a host uses, what holds a cap). Dropped at any depth before comparing.
PLATFORM_FIELDS = frozenset({
    "path", "work", "sandbox", "cwd", "session_id", "started", "at", "created_at", "log", "size_mb", "last_used", "pid",
    "error", "fix", "wall", "enforced_by", "os", "arch", "engine_version", "took",
})  # fmt: skip

# Never excluded: who owns it, what was done, why it was refused, what was cleaned up.
COMPARED_FIELDS = frozenset({
    "ok", "code", "owner", "conv_id", "action", "refused", "cleanup", "cleared", "generation", "revision", "supported",
})  # fmt: skip

# Wording: compared when both backends answer on the same host, skipped across platforms.
TEXT_FIELDS = frozenset({"error", "fix"})

# Fields only Rust sends, on purpose, with the reason. Dropped like platform fields.
INTENTIONAL = {
    "walls": "S2.2: how this machine is walled; the Python twin runs unwalled and is being retired.",
    "walls_backend": "S2.2: the wall's OS backend (processcontainer, seatbelt, bubblewrap); Rust only.",
    "walls_why": "S2.2: why native walls are missing on this host; Rust only.",
    "denied": "S3.9: what the walls denied; only a walled run has a report.",
    "denied_report": "S3.9: the denial report's path under logs; Rust only.",
    "denied_note": "S3.9: 'Not available on this OS.' where the walls can't trace; Rust only.",
    "images": "S7: whether container images run in this sandbox; Python runs none.",
    "images_why": "S7: why images can't run here; Python runs none.",
    "terminals_closed": "Clear: the sandbox terminals Rust closed first; Python leaves them open.",
    "relays_closed": "Clear: the relay forwards closed; Python has no relay.",
    "box_removed": "Clear: whether the chat's box in the Linux VM went; Python has no VM.",
    "box_error": "Clear: why the box stayed; Python has no VM.",
    "swept": "Clear: the walls' leftovers in the sandbox were swept; Python has no walls.",
    "sweep_error": "Clear: why the sweep failed; Python has no walls.",
    "not_in_this_version": "Open: the features this version leaves out (vm::not_in_this_version); Rust only.",
    "shell": "Run: the shell that ran the command (PowerShell under Windows walls); Rust only.",
}

# Tools whose feature this version leaves out (Rust ``sandbox::tools::offered``): they stay in
# the contract and still answer the version sentence, but Rust no longer offers them; the
# retiring Python twin still lists them. None today: stacks, Kubernetes files and the cluster
# are back, and only the box OS (a choice inside ``sandbox_os``, which stays) is left out.
LEFT_OUT_TOOLS: frozenset[str] = frozenset()

assert not (PLATFORM_FIELDS | INTENTIONAL.keys()) & COMPARED_FIELDS
assert TEXT_FIELDS <= PLATFORM_FIELDS

# Refusal codes both backends may answer: the agent tools' failure codes plus the panel's.
TOOL_ERRORS = (
    "unknown_tool", "no_chat", "untrusted_caller", "not_ready", "bad_request", "bad_argument", "mode_read_only", "not_found",
    "needs_preview", "wrong_preview", "preview_stale", "preview_expired", "over_budget", "below_use", "engine_unavailable", "timeout",
    "cancelled", "internal",
)  # fmt: skip
# The same names as ``SandboxErrorCode`` in ``types/panel/sandbox.ts`` (test_the_panel_codes_are_the_pages).
PANEL_ERRORS = (
    "forbidden", "unsupported", "disconnected", "stale_generation", "not_found", "invalid", "busy", "over_budget", "unknown_version",
    "stale_preview", "paused", "exists", "disk_full", "no_room", "no_space", "offline", "too_large", "too_small", "only_grows", "wsl_old",
    "not_running", "not_listening", "not_allowed", "already_done", "cancelled", "preview_stale", "stale", "confirm", "conflict",
    "setting_up", "needs_person", "not_open", "no_network", "refused", "unavailable", "failed", "unknown",
)  # fmt: skip
PORTABLE_ERRORS = frozenset(TOOL_ERRORS) | frozenset(PANEL_ERRORS)

# Rust ``/__rs/sandbox/<probe>`` endpoints that answer exactly what the named Python function does.
HOST_PROBES = {
    "refusal": "backend.sandbox.policy.refusal",
    "valid_conv": "backend.sandbox.paths.valid_conv",
    "reject_url": "backend.tools.core.web_lookup.reject_url",
    "safe_name": "backend.sandbox.fetch.safe_name",
    "took": "backend.sandbox.service._took",
    "card": "backend.sandbox.policy.ask_to_run",
    "card_answer": "backend.sandbox.policy.ask_to_run",
    "skips_card": "backend.tools.panel.permission_prompt.allows_sandbox",
}

# A service's revision is compared as a number: the same change bumps it once on both sides.
SERVICE_REVISION_FIELDS = ("revision", "generation")

# (timeout_s, max_output_chars) per agent tool, as SANDBOX_TOOLS declares them.
TOOL_DEFAULTS = {
    "sandbox_run": (600, 20_000),
    "sandbox_stats": (35, 8_000),
    "sandbox_limits": (60, 8_000),
    "sandbox_inventory": (15, 12_000),
    "sandbox_inspect_service": (15, 12_000),
    "sandbox_job_status": (15, 12_000),
    "sandbox_events": (15, 12_000),
    "sandbox_project_preview": (60, 12_000),
    "sandbox_container_create": (300, 8_000),
    "sandbox_service_action": (300, 8_000),
    "sandbox_job_cancel": (15, 2_000),
    "sandbox_stack_up": (600, 12_000),
    "sandbox_stack_down": (300, 8_000),
    "sandbox_stack_logs": (60, 20_000),
    "sandbox_volume_attach": (600, 8_000),
    "sandbox_volume_detach": (600, 8_000),
    "sandbox_image_build": (1800, 12_000),
    "sandbox_kube_apply": (600, 12_000),
    "sandbox_kube_delete": (300, 8_000),
    "sandbox_k8s_start": (600, 8_000),
    "sandbox_k8s": (300, 20_000),
    "sandbox_k8s_load": (600, 8_000),
    "sandbox_k8s_stop": (300, 8_000),
    "sandbox_os": (60, 4_000),
    "sandbox_disk": (120, 16_000),
    "sandbox_copy_in": (300, 4_000),
    "sandbox_publish": (60, 4_000),
    "sandbox_debug": (300, 20_000),
    "sandbox_image_search": (60, 8_000),
    "sandbox_image_report": (600, 12_000),
    "sandbox_stack_watch": (60, 4_000),
    "sandbox_revisions": (60, 12_000),
    "sandbox_models": (1800, 8_000),
    "sandbox_stack_job": (600, 20_000),
    "sandbox_k8s_port": (300, 4_000),
    "sandbox_template": (600, 8_000),
    "sandbox_connections": (60, 12_000),
    "sandbox_image_save": (600, 4_000),
}

# Shared examples. ``error``/``fix`` text and ``wall`` may differ; everything else may not.
HEALTHY = {
    "ok": True, "owner": "chat-1", "conv_id": "chat-1", "generation": 3, "path": "C:/x/sandboxes/chat-1", "wall": "mxc",
    "apps": [{"name": "web", "action": "running", "revision": 2, "pid": 41, "started": "2026-12-13T10:00:00Z"}],
}  # fmt: skip
REFUSAL = {"ok": False, "code": "mode_read_only", "error": "Read-only in ask mode.", "fix": "Switch the chat to agent mode."}
CLEANUP = {"ok": True, "owner": "chat-1", "action": "clear", "cleared": True, "cleanup": ["work", "downloads", "logs"]}


def unsupported(capability: str) -> dict[str, Any]:
    """The one shape either backend answers when this host can't do ``capability``."""
    return {"ok": False, "code": "unsupported", "supported": False, "capability": capability, "error": "", "fix": ""}


def skip_without_walls(*answers: Any) -> None:
    """Rust runs nothing unwalled: on a host that can't start the walls (a CI runner without
    PSEC or WSL) it refuses every sandbox call with ``refused_by: walls``, where Python runs it.
    The walls jobs prove that refusal; parity can only compare where the walls start."""
    for answer in answers:
        if isinstance(answer, dict) and answer.get("refused_by") == "walls":
            pytest.skip(f"this host can't start Rust's walls: {answer.get('error', '')}")


def portable(value: Any, same_host: bool = False) -> Any:
    """``value`` without its platform and intentional fields, at any depth. ``same_host`` keeps
    the wording (``error``, ``fix``): both backends on one PC must say the same words."""
    drop = (PLATFORM_FIELDS - TEXT_FIELDS if same_host else PLATFORM_FIELDS) | INTENTIONAL.keys()
    if isinstance(value, dict):
        return {key: portable(item, same_host) for key, item in value.items() if key not in drop}
    if isinstance(value, list):
        return [portable(item, same_host) for item in value]
    return value


def differences(python: Any, rust: Any, at: str = "") -> list[str]:
    """Where the portable parts differ: ``["apps[0].owner: 'a' != 'b'", "extra: rust only"]``."""
    python, rust = portable(python), portable(rust)
    if isinstance(python, dict) and isinstance(rust, dict):
        out = []
        for key in sorted(python.keys() | rust.keys()):
            here = f"{at}.{key}" if at else key
            if key not in rust:
                out.append(f"{here}: python only")
            elif key not in python:
                out.append(f"{here}: rust only")
            else:
                out += differences(python[key], rust[key], here)
        return out
    if isinstance(python, list) and isinstance(rust, list):
        if len(python) != len(rust):
            return [f"{at}: {len(python)} items != {len(rust)}"]
        return [d for i, (p, r) in enumerate(zip(python, rust)) for d in differences(p, r, f"{at}[{i}]")]
    return [] if python == rust else [f"{at}: {python!r} != {rust!r}"]
