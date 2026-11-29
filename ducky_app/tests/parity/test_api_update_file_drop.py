"""OS-file drops: Python's drop handler routes a drop as `api/app_info_drop.rs` does
(`route`, `file_drop_import`): the chat composer's drops do nothing, no target or the
editor's opens the files, a folder target copies them in, and every drop uses the target
up. The copy itself is `import_external_entries`, stubbed here; no window, no files.
"""

from __future__ import annotations

import pytest

from frontend.ui_web import file_drop_import as fdi
from frontend.ui_web import project_files


class FakeApi:
    def __init__(self, target: str) -> None:
        self.target = target

    def read_import_drop_target(self) -> str:
        return self.target

    def set_import_drop_target(self, dest: str) -> None:
        self.target = dest


def _event(*paths: str) -> dict:
    return {"dataTransfer": {"files": [{"pywebviewFullPath": p} for p in paths] + [{"name": "no path"}]}}


@pytest.fixture
def seen(monkeypatch):
    out: dict[str, object] = {}
    monkeypatch.setattr(fdi, "_notify_open_external", lambda window, paths: out.update(open_external=paths))
    monkeypatch.setattr(fdi, "_notify_ui", lambda window, result: out.update(imported=result))

    def fake_import(dest, paths):
        out["copied_into"] = dest
        return {"paths": [f"{dest}/a.png"], "errors": []}

    monkeypatch.setattr(project_files, "import_external_entries", fake_import)
    return out


@pytest.mark.parametrize(
    "target, paths, want",
    [
        ("Content/Art", [], {}),  # Dropped::Nothing
        (fdi.CHAT_ATTACH_TARGET, ["C:/a.png"], {}),  # Dropped::Nothing
        ("", ["C:/a.png"], {"open_external": ["C:/a.png"]}),  # Dropped::OpenExternal
        (fdi.OPEN_EXTERNAL_TARGET, ["C:/a.png"], {"open_external": ["C:/a.png"]}),
        ("Content/Art", ["C:/a.png"], {"copied_into": "Content/Art", "imported": {"paths": ["Content/Art/a.png"], "errors": []}}),
    ],
)
def test_drops_route_as_rust_does(seen, target, paths, want):
    api = FakeApi(target)
    fdi._on_drop(None, api, _event(*paths))
    assert seen == want
    assert api.target == ""  # used up by every drop


def test_targets_match_rust():
    # api/app_info_drop.rs OPEN_EXTERNAL_TARGET / CHAT_ATTACH_TARGET
    assert (fdi.OPEN_EXTERNAL_TARGET, fdi.CHAT_ATTACH_TARGET) == (":open-external:", ":chat-attach:")


def test_a_failed_import_reports_its_error(seen, monkeypatch):
    def broken(dest, paths):
        raise PermissionError("denied")

    monkeypatch.setattr(project_files, "import_external_entries", broken)
    fdi._on_drop(None, FakeApi("Content/Art"), _event("C:/a.png"))
    assert seen["imported"] == {"paths": [], "errors": ["denied"]}
