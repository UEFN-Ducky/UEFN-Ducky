"""No Epic toolset name in Ducky's code: tools are called by name and their toolset is
found live (``mcp_plugins/epic_catalog``, ``listener/toolsets``). Epic renames and moves
toolsets between UEFN updates; a name written here breaks on the next one.

Tests may name toolsets (as made-up or recorded data); ``unreal.*`` Python classes are
fine (``unreal.EditorActorSubsystem.get_…`` has a lowercase method after the dot)."""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCES = {"ducky_app": (".py", ".ts", ".tsx"), "native_launcher/crates": (".rs",)}
EPIC_NAME = re.compile(
    r"\b[A-Za-z]+(?:Toolset|ToolSet|Subsystem)\.[A-Z][A-Za-z]+"  # Toolset.Tool
    r"|\b(?!System\.)[A-Z][A-Za-z]+\.[A-Z][A-Za-z]*(?:Toolset|ToolSet|Subsystem|Tools|Library|Extensions)\b"  # Module.Class
    r"|PythonScriptingTools"
)
SKIP_DIRS = {"node_modules", "target", "dist", "build", "__pycache__", ".venv", "tests"}


def _is_test(path: Path) -> bool:
    name = path.name
    return name.startswith("test_") or name.endswith(("_test.py", ".test.ts", ".test.tsx")) or name == "conftest.py"


def _code(path: Path) -> str:
    text = path.read_text(encoding="utf-8", errors="replace")
    # A Rust file's own tests sit after its #[cfg(test)] module.
    return text.split("#[cfg(test)]", 1)[0] if path.suffix == ".rs" else text


def _hits() -> list[str]:
    found = []
    for folder, suffixes in SOURCES.items():
        for path in (ROOT / folder).rglob("*"):
            if path.suffix not in suffixes or _is_test(path) or SKIP_DIRS & set(path.relative_to(ROOT).parts):
                continue
            for number, line in enumerate(_code(path).splitlines(), 1):
                if EPIC_NAME.search(line):
                    found.append(f"{path.relative_to(ROOT).as_posix()}:{number}: {line.strip()[:160]}")
    return found


def test_no_epic_toolset_name_in_the_code():
    hits = _hits()
    assert not hits, "Name the tool, never its toolset (it is found live):\n" + "\n".join(hits)


def test_the_pattern_catches_toolset_names_and_spares_unreal_classes():
    for named in ("EditorToolset.ObjectToolset", "Foo.BarToolset", "CanvasToolset.RunCard", "Gen.CanvasTools",
                  "UMGEditor.WidgetBlueprintEditorSubsystem", "WidgetBlueprintEditorSubsystem.GetWidgets",
                  "PythonScriptingTools.execute_python", "SequencerScripting.MovieSceneSectionExtensions"):
        assert EPIC_NAME.search(named), named
    for fine in ("unreal.EditorActorSubsystem.get_all_level_actors", "unreal.ToolsetRegistry", "unreal.WidgetAnimationToolset",
                 "toolsets.run", "EditorToolset/Content/Python", "CaptureEditorViewport",
                 "[System.WindowsRuntimeSystemExtensions]"):
        assert not EPIC_NAME.search(fine), fine
