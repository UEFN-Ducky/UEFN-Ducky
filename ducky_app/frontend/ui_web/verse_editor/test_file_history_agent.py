"""File history records who wrote each version (schema v2) and stays readable for v1 entries."""

from __future__ import annotations

import json
import os
from pathlib import Path

import pytest

import frontend.ui_web.verse_editor.file_history as file_history

REL = "Content/Verse/Game.verse"
BEFORE = "using { /Fortnite.com/Devices }\n"
AFTER = "using { /Fortnite.com/Devices }\n# AI edit\n"
WRITER = {
    "source": "agent",
    "run_id": "run-1",
    "conv_id": "conv-1",
    "profile_id": "hacker",
    "ducky_name": "Hacker",
    "model": "anthropic:claude-sonnet-5",
    "group_id": "hub-1",
    "coding_agent": "ducky",
    "tool": "workspace_write_file",
}


@pytest.fixture
def root(tmp_path: Path, monkeypatch) -> str:
    monkeypatch.setattr(file_history, "default_app_data_dir", lambda: tmp_path)
    return str(tmp_path / "MyProject")


def test_record_write_keeps_restore_point_and_attributed_version(root: str) -> None:
    ids = file_history.record_write(REL, BEFORE, AFTER, project_root=root, writer=WRITER)
    assert ids["before_id"] and ids["after_id"] and ids["before_id"] != ids["after_id"]

    entries = file_history.list_entries(REL, project_root=root)
    assert len(entries) == 2
    newest, previous = entries
    assert newest["id"] == ids["after_id"]
    assert newest["schema_version"] == 2
    assert newest["source"] == "agent"
    assert newest["ducky_name"] == "Hacker" and newest["run_id"] == "run-1"
    assert newest["model"] == "anthropic:claude-sonnet-5" and newest["tool"] == "workspace_write_file"
    assert previous["source"] == "" and previous["ducky_name"] == ""  # restore point is unattributed
    assert file_history.read_entry(REL, newest["id"], project_root=root)["content"] == AFTER
    assert file_history.read_entry(REL, previous["id"], project_root=root)["content"] == BEFORE


def test_user_save_records_only_the_restore_point(root: str) -> None:
    ids = file_history.record_write(REL, BEFORE, AFTER, project_root=root, writer={"source": "user"})
    assert ids["before_id"] and ids["after_id"] is None
    entries = file_history.list_entries(REL, project_root=root)
    assert [e["source"] for e in entries] == [""]


def test_new_file_has_no_restore_point(root: str) -> None:
    ids = file_history.record_write(REL, None, AFTER, project_root=root, writer=WRITER)
    assert ids["before_id"] is None and ids["after_id"]


def test_entry_on_disk_matches_schema_and_omits_empty_attribution(root: str, monkeypatch) -> None:
    # Legacy on-disk contract (what the importer reads); rows are covered by backend/store/test_phase3.py.
    monkeypatch.setenv("DUCKY_STORE_BACKEND_LEDGER", "files")
    from backend.workspace.test_schemas import validate

    file_history.record_write(REL, None, AFTER, project_root=root, writer={"source": "agent", "run_id": "r"})
    entry_file = next((Path(root).parent / "file_history").rglob("*.json"))
    data = json.loads(entry_file.read_text(encoding="utf-8"))
    assert validate("file_history_entry", data) == []
    assert data["run_id"] == "r" and "ducky_name" not in data


def test_v1_entry_reads_back_with_empty_attribution(root: str, monkeypatch) -> None:
    # Legacy on-disk contract (what the importer reads); rows are covered by backend/store/test_phase3.py.
    monkeypatch.setenv("DUCKY_STORE_BACKEND_LEDGER", "files")
    entries_dir = file_history._entries_dir(REL, root)  # noqa: SLF001
    legacy = {
        "id": "1700000000000",
        "path": REL,
        "saved_at": 1700000000,
        "bytes": len(BEFORE),
        "preview": BEFORE.strip(),
        "content_hash": file_history._content_hash(BEFORE),  # noqa: SLF001
        "content": BEFORE,
    }
    (entries_dir / "1700000000000.json").write_text(json.dumps(legacy), encoding="utf-8")
    [entry] = file_history.list_entries(REL, project_root=root)
    assert entry["schema_version"] == 1 and entry["source"] == "" and entry["run_id"] == ""


def test_record_agent_write_is_a_deprecated_shim(root: str) -> None:
    with pytest.warns(DeprecationWarning):
        file_history.record_agent_write(REL, BEFORE, AFTER, project_root=root)
    newest = file_history.list_entries(REL, project_root=root)[0]
    assert newest["source"] == "agent" and newest["run_id"] == ""


# `C:/...` is an absolute path only on Windows; elsewhere it is a folder named `C:` inside the project.
_DRIVE = pytest.mark.skipif(os.name != "nt", reason="a drive letter is absolute only on Windows")


@pytest.mark.parametrize("rel", ["../../outside.verse", pytest.param("C:/Windows/evil.verse", marks=_DRIVE), "/etc/evil.verse"])
def test_history_paths_never_leave_the_project_history_folder(root: str, rel: str) -> None:
    with pytest.raises(ValueError, match="inside the project"):
        file_history._entries_dir(rel, root)  # noqa: SLF001


def test_an_entry_id_is_only_digits(root: str) -> None:
    with pytest.raises(ValueError, match="not found"):
        file_history.read_entry(REL, "../../secret", project_root=root)


def test_urc_commit_says_its_message_is_not_passed_and_a_hang_is_an_error(monkeypatch) -> None:
    import subprocess

    from frontend.ui_web.verse_editor.urc import cli_service

    svc = cli_service.UrcCliService()
    svc._urc_path, svc._project_root = "urc.exe", "C:/island"  # noqa: SLF001
    real_run_urc = cli_service._run_urc  # noqa: SLF001
    monkeypatch.setattr(cli_service, "_run_urc", lambda *a, **k: "")
    out = svc.commit("Fix the doors")
    assert out["ok"] and "Fix the doors" not in out["message"] and "can't take the message" in out["message"]

    def hang(*_a, **_k):
        raise subprocess.TimeoutExpired("urc", 1)

    monkeypatch.setattr(cli_service.subprocess, "run", hang)
    with pytest.raises(RuntimeError, match="did not answer"):
        real_run_urc(cli_service.Path("urc.exe"), cli_service.Path("."), ["project", "status"], timeout=1)
