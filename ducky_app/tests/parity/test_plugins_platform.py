"""A plugin build's platform and its Store files from both backends (``plugins/platform.rs``
against ``manifest_platform`` and ``store/plugin_artifacts``), on fake build rows. Skips
until the backend serves ``/__rs/plugins/platform/...``."""

from __future__ import annotations

import pytest

from backend.store import plugin_artifacts as pa
from backend.uefn_plugins import manifest_platform as mp


def _rust(rust_store, function: str, **body):
    status, reply = rust_store.request(f"/__rs/plugins/platform/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/plugins/platform yet")
    assert status == 200, reply
    return reply


def _ok(reply):
    assert reply["ok"] is True, reply
    return reply["result"]


MANIFESTS = [
    {},
    {"compiled": True},
    {"backend": {"compiled": "backend.pyd"}},
    {"python_abi": "cp313-win_amd64"},
    {"python_abi": "cp313-win_arm64"},
    {"python_abi": "cpython-313-x86_64-linux-gnu"},
    {"python_abi": "cpython-313-aarch64-linux-gnu"},
    {"python_abi": "cpython-313-darwin-arm64"},
    {"python_abi": "cpython-313-darwin-x86_64"},
    {"python_abi": "cp313-weird"},
]
WANTS = [("windows", "x86_64"), ("windows", "arm64"), ("linux", "x86_64"), ("linux", "aarch64"), ("macos", "arm64")]
ROWS = {
    "old_windows": {"sha256": "W", "file": "p.zip", "size": 1, "compiled": True},
    "old_source": {"sha256": "S", "file": "p.zip", "size": 1},
    "signed_compiled": {"sha256": "W", "signature": {"compiled": True}},
    "split": {"sha256": "W", "artifacts": [
        {"os": "windows", "arch": "x86_64", "file": "p-windows-x86_64.zip", "sha256": "W", "size": 1},
        {"os": "linux", "arch": "amd64", "file": "p-linux-x86_64.zip", "sha256": "L", "size": 2}, "junk"]},
    "linux_sent": {"sha256": "l", "artifacts": [{"os": "linux", "arch": "x86_64", "sha256": "L"}]},
}


def test_a_builds_target_label_and_problem_are_pythons(rust_store) -> None:
    for manifest in MANIFESTS:
        target = mp.manifest_target(manifest)
        assert _ok(_rust(rust_store, "manifest_target", manifest=manifest)) == (list(target) if target else None), manifest
        assert _ok(_rust(rust_store, "platform_label", manifest=manifest)) == mp.platform_label(manifest), manifest
        for want in WANTS:
            assert _ok(_rust(rust_store, "platform_problem", manifest=manifest, want=list(want))) == mp.platform_problem(manifest, *want)


def test_abi_tags_are_pythons(rust_store) -> None:
    for os_name, arch in [*WANTS, ("macos", "x86_64"), ("linux", "riscv64")]:
        for function in ("python_abi", "module_abi"):
            try:
                want = getattr(mp, function)(os_name, arch, (3, 13))
            except ValueError as exc:
                assert _rust(rust_store, function, os=os_name, arch=arch) == {"ok": False, "error": str(exc)}
                continue
            assert _ok(_rust(rust_store, function, os=os_name, arch=arch)) == want


def test_a_built_zips_artifact_is_pythons(rust_store) -> None:
    for manifest in MANIFESTS:
        try:
            want = pa.artifact_for_build("board", manifest, "abc", 12)
        except ValueError as exc:
            assert _rust(rust_store, "artifact_for_build", plugin_id="board", manifest=manifest, sha256="abc", size=12) == {"ok": False, "error": str(exc)}
            continue
        assert _ok(_rust(rust_store, "artifact_for_build", plugin_id="board", manifest=manifest, sha256="abc", size=12)) == want


def test_a_records_files_and_the_download_check_are_pythons(rust_store) -> None:
    for name, row in ROWS.items():
        assert _ok(_rust(rust_store, "record_artifacts", record=row)) == pa.record_artifacts(row), name
        assert _ok(_rust(rust_store, "legacy_view", record=row)) == pa.legacy_view(row), name
        for want in WANTS:
            assert _ok(_rust(rust_store, "pick_artifact", record=row, want=list(want))) == pa.pick_artifact(row, *want), (name, want)
            assert _ok(_rust(rust_store, "download_problem", payload=row, want=list(want))) == pa.download_problem(row, *want), (name, want)


def test_a_new_artifact_lands_as_python_puts_it(rust_store) -> None:
    linux = {"os": "linux", "arch": "x86_64", "file": "p-linux-x86_64.zip", "sha256": "N", "size": 3}
    windows = {"os": "windows", "arch": "amd64", "file": "p-windows-x86_64.zip", "sha256": "M", "size": 4}
    for name, row in ROWS.items():
        for artifact in (linux, windows):
            assert _ok(_rust(rust_store, "put_artifact", record=row, artifact=artifact)) == pa.put_artifact(row, artifact), (name, artifact)


def test_a_download_request_names_this_platform_as_python_does(rust_store, monkeypatch) -> None:
    for os_name, arch in (("windows", "x86_64"), ("linux", "aarch64")):
        monkeypatch.setattr(mp, "host_os", lambda os_name=os_name: os_name)
        monkeypatch.setattr(mp, "host_arch", lambda arch=arch: arch)
        body = {"slug": "board"}
        named = pa.ask_for_this_platform(body)
        assert _ok(_rust(rust_store, "ask_for_this_platform", body={"slug": "board"}, want=[os_name, arch])) == {"named": named, "body": body}
