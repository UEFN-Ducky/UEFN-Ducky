"""No source file grows past MAX_LINES.

host.py (4759 lines), project_chats.py (2720), agent_modes.py (2394), panel_api_chats.py
(2130) and skills/store.py (2059) grew one fix at a time until nobody could own them. A new
file over the limit fails here; split it into modules with their own tests instead.

SPLITTING lists the files already over it, with their line count today. A listed file may
shrink but never grow past its count; lower the count after a split (or drop the entry once
the file is under MAX_LINES). SPLITTING_CODE does the same for Rust, window code and styles.
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest

APP = Path(__file__).resolve().parent  # ducky_app/
REPO = APP.parent
MAX_LINES = 1500
_SKIP_DIRS = {"__pycache__", "node_modules", ".venv", "venv", "build", "dist"}

# path relative to ducky_app -> its line count when it was listed
SPLITTING: dict[str, int] = {
    'backend/agent/coding_agents/plans.py': 2054,
    'backend/automations/runner.py': 2821,
    'backend/tools/panel/ducky_panel.py': 2730,
    'backend/workspace/journal.py': 1932,
    'frontend/duckyos_account.py': 2732,
    'frontend/ui_web/panel_api_settings.py': 2029,
    'frontend/ui_web/panel_api_store.py': 2020,
    'frontend/ui_web/project_files.py': 1595,
    'uefn_listener/listener/verse_editable_editor.py': 1866,
}

# Hand-written Rust, window code and styles; vendored crates, build output and tests are not.
_CODE_ROOTS = ("native_launcher", "ducky_app/frontend/ui_web/web/src")
_CODE_SUFFIXES = (".rs", ".ts", ".tsx", ".css")
_CODE_SKIP_DIRS = _SKIP_DIRS | {"vendor", "target", "tests"}
_FILTER_LISTS = {"native_launcher/app/src/browser_shield/hide.css"}  # data, not code

# path relative to the repo -> its line count when it was listed
SPLITTING_CODE: dict[str, int] = {
    'ducky_app/frontend/ui_web/web/src/components/ChatSidebar.tsx': 1920,
    'ducky_app/frontend/ui_web/web/src/components/RemoteWindowView.tsx': 2180,
    'ducky_app/frontend/ui_web/web/src/components/SetupWizard.tsx': 1643,
    'ducky_app/frontend/ui_web/web/src/components/SidebarFolderTree.tsx': 1706,
    'ducky_app/frontend/ui_web/web/src/components/VirtualChatMessageList.tsx': 1533,
    'ducky_app/frontend/ui_web/web/src/components/changes/ChangesView.tsx': 2080,
    'ducky_app/frontend/ui_web/web/src/components/gateway-setup.css': 1737,
    'ducky_app/frontend/ui_web/web/src/theme/styles/chat.css': 8853,
    'ducky_app/frontend/ui_web/web/src/theme/styles/components-inline.css': 6654,
    'ducky_app/frontend/ui_web/web/src/theme/styles/global.css': 5067,
    'ducky_app/frontend/ui_web/web/src/theme/styles/settings-shared.css': 1949,
    'ducky_app/frontend/ui_web/web/src/theme/styles/settings.css': 3345,
    'ducky_app/frontend/ui_web/web/src/theme/styles/store.css': 2172,
    'ducky_app/frontend/ui_web/web/src/verse-editor/verse-editor.css': 1506,
    'ducky_app/frontend/ui_web/web/src/views/ChatView.tsx': 1899,
    'ducky_app/frontend/ui_web/web/src/views/settings/PlansTab.tsx': 2054,
    'ducky_app/frontend/ui_web/web/src/views/settings/StoreTab.tsx': 1509,
    'native_launcher/app/src/browser_pane.rs': 2152,
    'native_launcher/app/src/capture.rs': 1651,
    'native_launcher/crates/backend/src/agent/teams/swarm_create.rs': 1842,
    'native_launcher/crates/backend/src/agent/teams/tools.rs': 1571,
    'native_launcher/crates/backend/src/agent/turn/chat.rs': 1838,
    'native_launcher/crates/backend/src/cli.rs': 1856,
    'native_launcher/crates/backend/src/files/journal.rs': 1954,
    'native_launcher/crates/backend/src/lib.rs': 1600,
    'native_launcher/crates/backend/src/mcp/server.rs': 1549,
    'native_launcher/crates/backend/src/sandbox/backup.rs': 1940,
    'native_launcher/crates/backend/src/sandbox/bake.rs': 2656,
    'native_launcher/crates/backend/src/sandbox/builds.rs': 1842,
    'native_launcher/crates/backend/src/sandbox/check.rs': 2314,
    'native_launcher/crates/backend/src/sandbox/compose_preview.rs': 1724,
    'native_launcher/crates/backend/src/sandbox/containers.rs': 2751,
    'native_launcher/crates/backend/src/sandbox/engine_door.rs': 1889,
    'native_launcher/crates/backend/src/sandbox/file_edit.rs': 1822,
    'native_launcher/crates/backend/src/sandbox/file_sync.rs': 2532,
    'native_launcher/crates/backend/src/sandbox/health_watch.rs': 1543,
    'native_launcher/crates/backend/src/sandbox/image_archive.rs': 1848,
    'native_launcher/crates/backend/src/sandbox/inventory.rs': 1882,
    'native_launcher/crates/backend/src/sandbox/mod.rs': 4356,
    'native_launcher/crates/backend/src/sandbox/models.rs': 2099,
    'native_launcher/crates/backend/src/sandbox/paths.rs': 2021,
    'native_launcher/crates/backend/src/sandbox/place.rs': 2208,
    'native_launcher/crates/backend/src/sandbox/project_services.rs': 2854,
    'native_launcher/crates/backend/src/sandbox/registry.rs': 1869,
    'native_launcher/crates/backend/src/sandbox/resource_control.rs': 1504,
    'native_launcher/crates/backend/src/sandbox/storage.rs': 1737,
    'native_launcher/crates/backend/src/sandbox/tab/data.rs': 1859,
    'native_launcher/crates/backend/src/sandbox/templates.rs': 1559,
    'native_launcher/crates/backend/src/sandbox/tools.rs': 3881,
    'native_launcher/crates/backend/src/sandbox/vm.rs': 4175,
    'native_launcher/crates/backend/src/sandbox/vm/build.rs': 2033,
    'native_launcher/crates/backend/src/sandbox/vm/cluster.rs': 4800,
    'native_launcher/crates/backend/src/sandbox/vm/engine.rs': 4833,
    'native_launcher/crates/backend/src/sandbox/vm/stacks.rs': 3882,
    'native_launcher/crates/backend/src/sandbox/vm/windows.rs': 2648,
    'native_launcher/crates/backend/src/sandbox/vm_move.rs': 1689,
    'native_launcher/crates/backend/src/sandbox/volume_tools.rs': 1535,
    'native_launcher/crates/backend/src/sandbox/volumes.rs': 1706,
    'native_launcher/crates/backend/src/terminals/manager.rs': 3416,
    'native_launcher/crates/backend/src/terminals/session.rs': 1639,
    'native_launcher/crates/backend/src/workflows/runner/mod.rs': 1787,
    'native_launcher/crates/backend/src/workflows/store.rs': 1635,
}


def _is_test(path: Path) -> bool:
    return path.name.startswith("test_") or path.name == "conftest.py"


def line_counts(app: Path = APP) -> dict[str, int]:
    """{path relative to *app*: lines} for every non-test ``.py`` under it."""
    counts: dict[str, int] = {}
    for path in sorted(app.rglob("*.py")):
        rel = path.relative_to(app)
        if _is_test(path) or _SKIP_DIRS.intersection(rel.parts):
            continue
        with open(path, "rb") as fh:
            counts[rel.as_posix()] = sum(1 for _ in fh)
    return counts


def code_line_counts(repo: Path = REPO) -> dict[str, int]:
    """{path relative to *repo*: lines} for every non-test Rust, window and style file."""
    counts: dict[str, int] = {}
    for root in _CODE_ROOTS:
        for folder, dirs, files in os.walk(repo / root):
            dirs[:] = [d for d in dirs if d not in _CODE_SKIP_DIRS]
            for name in files:
                if not name.endswith(_CODE_SUFFIXES) or ".test." in name:
                    continue
                path = Path(folder, name)
                rel = path.relative_to(repo).as_posix()
                if rel not in _FILTER_LISTS:
                    with open(path, "rb") as fh:
                        counts[rel] = sum(1 for _ in fh)
    return counts


def oversize(counts: dict[str, int], splitting: dict[str, int], limit: int = MAX_LINES) -> list[str]:
    """Why each file breaks the rule; [] when none does."""
    bad = []
    for rel, lines in sorted(counts.items()):
        cap = splitting.get(rel)
        if cap is None and lines > limit:
            bad.append(f"{rel}: {lines} lines (max {limit}); split it into modules with their own tests")
        elif cap is not None and lines > cap:
            bad.append(f"{rel}: {lines} lines, grew past its SPLITTING count {cap}; move code out instead")
    return bad


def test_no_file_grows_past_the_limit():
    bad = oversize(line_counts(), SPLITTING)
    assert not bad, "Files too big:\n  " + "\n  ".join(bad)


def test_splitting_lists_only_files_that_exist():
    gone = sorted(set(SPLITTING) - set(line_counts()))
    assert not gone, "Not in ducky_app any more; delete from SPLITTING: " + ", ".join(gone)


def test_no_rust_window_or_style_file_grows_past_the_limit():
    counts = code_line_counts()
    bad = oversize(counts, SPLITTING_CODE)
    assert not bad, "Files too big:\n  " + "\n  ".join(bad)
    gone = sorted(set(SPLITTING_CODE) - set(counts))
    assert not gone, "Not in the repo any more; delete from SPLITTING_CODE: " + ", ".join(gone)


@pytest.mark.parametrize("rel", [
    "native_launcher/crates/backend/src/new.rs",
    "ducky_app/frontend/ui_web/web/src/new.ts",
    "ducky_app/frontend/ui_web/web/src/views/New.tsx",
    "ducky_app/frontend/ui_web/web/src/theme/new.css",
])
def test_a_planted_oversize_code_file_fails(tmp_path, rel):
    path = tmp_path / rel
    path.parent.mkdir(parents=True)
    path.write_text("x\n" * 1500)
    for skipped in ("vendor/big", "target/big", "tests/big", "big.test"):  # none of these count
        other = path.parent / (skipped + path.suffix)
        other.parent.mkdir(exist_ok=True)
        other.write_text("x\n" * 5000)
    assert oversize(code_line_counts(tmp_path), {}) == []
    path.write_text("x\n" * 1501)
    assert oversize(code_line_counts(tmp_path), {}) == [
        f"{rel}: 1501 lines (max 1500); split it into modules with their own tests",
    ]
    assert oversize(code_line_counts(tmp_path), {rel: 1501}) == []


def test_a_planted_oversize_file_fails(tmp_path):
    (tmp_path / "backend").mkdir()
    (tmp_path / "backend" / "small.py").write_text("x = 1\n" * 1495)
    (tmp_path / "backend" / "host.py").write_text("x = 1\n" * 4759)
    (tmp_path / "backend" / "test_huge.py").write_text("x = 1\n" * 5000)  # tests are not counted
    listed = {"backend/host.py": 4759}
    assert oversize(line_counts(tmp_path), listed) == []
    (tmp_path / "backend" / "small.py").write_text("x = 1\n" * 1505)  # +10 lines on an unlisted file
    (tmp_path / "backend" / "host.py").write_text("x = 1\n" * 4769)  # a listed file grew
    assert oversize(line_counts(tmp_path), listed) == [
        "backend/host.py: 4769 lines, grew past its SPLITTING count 4759; move code out instead",
        "backend/small.py: 1505 lines (max 1500); split it into modules with their own tests",
    ]
    (tmp_path / "backend" / "host.py").write_text("x = 1\n" * 3000)  # shrinking is fine
    assert oversize(line_counts(tmp_path), listed) == [
        "backend/small.py: 1505 lines (max 1500); split it into modules with their own tests",
    ]
