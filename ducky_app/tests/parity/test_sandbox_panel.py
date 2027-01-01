"""The Sandbox tab's panel methods (`sandbox/panel.rs`'s catalog): Rust serves them alone.

Each one is called for real on a fresh app data folder with no engine and nothing to act on:
Rust answers every call itself (a result, or a refusal with a known code and its reason),
and Python has no such method. The few that would change this PC whatever the arguments
(start, stop or remove the VM, run a check, install WSL, open a window) are not called.
"""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any

import pytest

from .sandbox_compat import PANEL_ERRORS, PORTABLE_ERRORS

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
    "sandbox_debug_shell": (_NONE,),
    "sandbox_gpu": ("nope",),
    "sandbox_devices": ("nope",),
    "sandbox_image_search": ("",),
    "sandbox_image_scan": (_NONE,),
    "sandbox_image_sbom": (_NONE,),
    "sandbox_image_signature": (_NONE,),
    "sandbox_signature_rules": ("nope",),
    "sandbox_allowed_images": ("nope",),
    "sandbox_base_updates": (),
    "sandbox_build_secrets": ("nope",),
    "sandbox_build_ssh": ("nope",),
    "sandbox_build_cache": ("nope",),
    "sandbox_watch": (_NONE, False),
    "sandbox_helm": ("nope", {}),
    "sandbox_place": ("nope",),
    "sandbox_vm_disk": ("nope",),
    "sandbox_sync": ("nope",),
    "sandbox_project_move": ("nope", _NONE),
    "sandbox_schedule": ("nope",),
    "sandbox_backup_schedule": ("set", _NONE, {"every": "day"}),
    "sandbox_autostart": (_NONE, False),
    "sandbox_net_rules": ("nope",),
    "sandbox_slow_vm": (False,),
    "sandbox_own_distro": ("nope",),
    "sandbox_own_machine": ("nope",),
    "sandbox_models": ("nope",),
    "sandbox_all_logs": (),
    "sandbox_log_save": (_NONE,),
    "sandbox_file_write": (_NONE, "/x", ""),
    "sandbox_file_delete": (_NONE, "/x"),
    "sandbox_file_mkdir": (_NONE, "/x"),
    "sandbox_file_open": (_NONE, "/x"),
    "sandbox_folder_copy": (_NONE, "out", "", ""),
    "sandbox_file_changes": (_NONE,),
    "sandbox_container_state": (_NONE, "nope"),
    "sandbox_container_rename": (_NONE, ""),
    "sandbox_container_save_image": (_NONE, ""),
    "sandbox_container_edit": (_NONE, {}, -1),
    "sandbox_run_line": ("",),
    "sandbox_env_file": (_NONE,),
    "sandbox_volume_create": ("", "parity"),
    "sandbox_volume_clone": (_NONE, ""),
    "sandbox_volume_empty": (_NONE, ""),
    "sandbox_volume_files": (_NONE,),
    "sandbox_volume_export": (_NONE,),
    "sandbox_volume_import": (_NONE, ""),
    "sandbox_image_detail": (_NONE,),
    "sandbox_image_tag": ("nope", _NONE),
    "sandbox_build_insight": (_NONE,),
    "sandbox_build_check": ({},),
    "sandbox_bake": ("nope", {}),
    "sandbox_stack_job": (_NONE, "web", []),
    "sandbox_stack_jobs": ("nope", _NONE),
    "sandbox_stack_scale": (_NONE, "web", 1),
    "sandbox_init_project": ("nope",),
    "sandbox_compose_kube": (_NONE,),
    "sandbox_cluster_options": ("nope",),
    "sandbox_cluster_forward": ("nope",),
    "sandbox_kubeconfig": ("nope",),
    "sandbox_network_edit": ("nope", _NONE),
    "sandbox_proxy": ("nope",),
    "sandbox_certs": ("nope",),
    "sandbox_mirrors": ("nope",),
    "sandbox_open_port": ("nope", _NONE),
    "sandbox_usage": (),
    "sandbox_notices": ("nope",),
    "sandbox_templates": ("nope",),
    "sandbox_kit": ("nope",),
    "sandbox_snapshots": ("nope",),
    "sandbox_keys": ("nope",),
    "sandbox_connections": (),
    "sandbox_extra_folders": ("nope",),
    "sandbox_env": ("nope",),
    "sandbox_run_files": (),
    "sandbox_runtimes": ("nope",),
    "sandbox_devcontainer": ("nope",),
    "sandbox_engine_door": ("nope",),
    "sandbox_ssh_door": ("nope",),
    "sandbox_health": (),
    "sandbox_reset": ("nope",),
    "walls_allow_local": ("parity-chat", False),
}

# Never called from a test: each acts on this PC itself, whatever it is given.
NOT_CALLED = {
    "sandbox_vm_start": "sets up and starts Ducky's Linux VM (a download)",
    "sandbox_vm_stop": "stops the VM the person may be using",
    "sandbox_vm_remove": "removes the VM and Ducky's engine folders",
    "sandbox_vm_migrate": "switches the VM's engine",
    "sandbox_diagnostics_save": "opens a Save window",
    "sandbox_check": "runs the walls check on this PC for a minute",
    "sandbox_shell": "opens a terminal",
    "walls_enable_wsl": "installs WSL (an administrator prompt)",
    "walls_update_wsl": "updates WSL (an administrator prompt)",
    "wsl_open_settings": "opens a Windows window",
    "walls_allow_apparmor": "asks for the administrator password on Linux",
}


# The first Sandbox tab's methods: test_sandbox.py and test_untested_methods.py replay Python's answers.
_REPLAYED = {"sandbox_status", "sandbox_call", "sandbox_delete", "sandbox_apps", "sandbox_open_folder", "sandbox_relaunch",
             "sandbox_stop_program"}


def _tab_methods() -> set[str]:
    """The contract's sandbox and walls methods Python never had."""
    names = json.loads(_CONTRACT.read_text(encoding="utf-8"))
    return {n for n in names if n.startswith(("sandbox_", "walls_", "wsl_"))} - _REPLAYED


def test_every_tab_method_is_called_or_named_with_its_reason() -> None:
    assert not set(CALLS) & set(NOT_CALLED)
    assert set(CALLS) | set(NOT_CALLED) == _tab_methods()
    assert all(NOT_CALLED.values())


def test_the_panel_codes_are_the_pages() -> None:
    source = (_CONTRACT.parent / "web" / "src" / "types" / "panel" / "sandbox.ts").read_text(encoding="utf-8")
    union = re.search(r"export type SandboxErrorCode =\n((?:  \| .*\n)+)", source)
    assert union, "SandboxErrorCode not found in types/panel/sandbox.ts"
    assert set(re.findall(r'^  \| "([a-z_]+)"', union.group(1), re.M)) == set(PANEL_ERRORS)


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
