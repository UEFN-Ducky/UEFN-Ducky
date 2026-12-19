"""The Sandbox tab's panel methods (`sandbox/panel.rs`'s catalog): Rust serves them alone.

Each one is called for real on a fresh app data folder with no engine and nothing to act on:
Rust answers every call itself (a result, or a refusal with a known code and its reason),
and Python has no such method. The few that would change this PC whatever the arguments
(start, stop or remove the VM, run a check, install WSL, open a window) are not called.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from .sandbox_compat import PORTABLE_ERRORS

_CONTRACT = Path(__file__).resolve().parents[2] / "frontend" / "ui_web" / "api_contract.json"
_NONE = "parity-none"  # a row, job, backup, volume or preview that does not exist

# method -> arguments, in the contract's order. Nothing here names a thing that exists.
CALLS: dict[str, tuple[Any, ...]] = {
    "sandbox_overview": (),
    "sandbox_rows": (),
    "sandbox_settings_get": (),
    "sandbox_settings_set": ({}, -1),
    "sandbox_set_budget": ({},),
    "sandbox_checks": (),
    "sandbox_check_result": (_NONE,),
    "sandbox_logs": (_NONE,),
    "sandbox_timeline": (_NONE,),
    "sandbox_diagnostic_preview": (),
    "sandbox_terminals": (),
    "sandbox_metrics": ([],),
    "sandbox_pods": (_NONE,),
    "sandbox_action": (_NONE, "stop", -1),
    "sandbox_stop_container": (_NONE, "none"),
    "sandbox_preview": (_NONE,),
    "sandbox_transfer": (_NONE, "out", "", ""),
    "sandbox_backup": (_NONE,),
    "sandbox_backups": (_NONE,),
    "sandbox_restore": (_NONE, -1),
    "sandbox_restore_copy": (_NONE, "", -1),
    "sandbox_inspect": (_NONE,),
    "sandbox_files": (_NONE, "/"),
    "sandbox_copy_out": (_NONE, "/", True),
    "sandbox_jobs": (),
    "sandbox_job": (_NONE,),
    "sandbox_job_cancel": (_NONE,),
    "sandbox_revisions": (),
    "sandbox_recovery": (),
    "sandbox_recover": ("forget", -1),
    "sandbox_change_compare": ("parity", "web"),
    "sandbox_change_propose": ("parity", "web", "memory_mb"),
    "sandbox_change_apply": ("parity", "web", _NONE),
    "sandbox_change_undo": ("parity", "web"),
    "sandbox_image_preview": ("", "parity"),
    "sandbox_image_transfer": ({},),
    "sandbox_image_remove": (_NONE,),
    "sandbox_registry_connect": ({},),
    "sandbox_registry_revoke": ("parity", "registry.invalid"),
    "sandbox_container_create": ({}, -1),
    "sandbox_build_history": (),
    "sandbox_build_start": ({},),
    "sandbox_build_cancel": (_NONE,),
    "sandbox_build_watch": (_NONE,),
    "sandbox_kube_overview": (),
    "sandbox_kube_action": ("nope", {}, -1),
    "sandbox_compose_preview": ({},),
    "sandbox_service_action": ("web", "nope"),
    "sandbox_compose_apply": (_NONE,),
    "sandbox_network_join": ([], -1),
    "sandbox_network_leave": ([], -1),
    "sandbox_processes": (_NONE,),
    "sandbox_clear": ([], -1),
    "sandbox_compose_services": (),
    "sandbox_compose_files": ("parity-chat",),
    "sandbox_service_publish": ([], -1),
    "sandbox_storage_usage": (),
    "sandbox_storage_preview": (),
    "sandbox_storage_apply": (_NONE, []),
    "sandbox_volumes": (),
    "sandbox_volume_remove": (_NONE, "", -1),
    "sandbox_delete_volumes": ([], -1),
    "sandbox_volume_cutover": (_NONE, _NONE, -1),
    "sandbox_volume_attach": (_NONE, _NONE),
    "sandbox_volume_detach": (_NONE, _NONE),
    "sandbox_rules": ("parity-chat",),
    "sandbox_os_get": (),
    "sandbox_os_set": ("nope-os",),
    "sandbox_set_limits": (_NONE, {}),
    "walls_allow_local": ("parity-chat", False),
}

# Never called from a test: each acts on this PC itself, whatever it is given.
NOT_CALLED = {
    "sandbox_vm_start": "sets up and starts Ducky's Linux VM (a download)",
    "sandbox_vm_stop": "stops the VM the person may be using",
    "sandbox_vm_remove": "removes the VM and Ducky's engine folders",
    "sandbox_check": "runs the walls check on this PC for a minute",
    "sandbox_shell": "opens a terminal",
    "walls_enable_wsl": "installs WSL (an administrator prompt)",
    "walls_update_wsl": "updates WSL (an administrator prompt)",
    "wsl_open_settings": "opens a Windows window",
    "walls_allow_apparmor": "asks for the administrator password on Linux",
}


def _tab_methods() -> set[str]:
    """The contract's sandbox and walls methods that Python no longer has."""
    from frontend.ui_web.panel_api import PanelApi

    names = json.loads(_CONTRACT.read_text(encoding="utf-8"))
    return {n for n in names if n.startswith(("sandbox_", "walls_", "wsl_")) and not hasattr(PanelApi, n)}


def test_every_tab_method_is_called_or_named_with_its_reason() -> None:
    assert not set(CALLS) & set(NOT_CALLED)
    assert set(CALLS) | set(NOT_CALLED) == _tab_methods()
    assert all(NOT_CALLED.values())


@pytest.mark.parametrize("method", sorted(CALLS))
def test_rust_answers_the_tab_method_itself(rust_store, python, method) -> None:
    status, reply = rust_store.call(method, *CALLS[method])
    assert status == 200 and isinstance(reply, dict), (method, status, reply)
    answer = reply.get("result", reply)
    assert isinstance(answer, dict) and isinstance(answer.get("ok"), bool), (method, reply)
    if not answer["ok"]:
        # a refusal the tab can show: a code it knows and the reason in words
        assert answer.get("code") in PORTABLE_ERRORS, (method, answer)
        assert isinstance(answer.get("error"), str) and answer["error"].strip(), (method, answer)
    theirs = python.call(method, *CALLS[method])
    assert theirs[0] == 404, f"{method} is back in Python: compare the two answers"
