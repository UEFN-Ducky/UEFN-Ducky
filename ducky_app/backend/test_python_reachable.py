"""Every app Python module is reached from an entry point, or listed in python_entrypoints.txt.

Walks imports (top level, inside functions, relative, parent ``__init__``) from the seeds:
``plugin_host/*``, the UEFN listener, the launcher, runtime smoke, ``import_compat``'s aliases,
every module Store plugins import (``uefn_plugins/plugin_imports.txt``) and the entry points in
``python_entrypoints.txt`` (the PyInstaller hidden imports). Repo scripts and build files, and
module names quoted in Rust, specs and CI workflows count as entry points too.

A string literal naming a module counts as an import (``importlib.import_module("x.y")``), and an
f-string starting with ``"pkg."`` reaches all of ``pkg``.
"""

from __future__ import annotations

import ast
import re
from pathlib import Path

APP = Path(__file__).resolve().parents[1]  # ducky_app
REPO = APP.parent
LISTENER = APP / "uefn_listener"
ENTRYPOINTS = Path(__file__).with_name("python_entrypoints.txt")
PLUGIN_IMPORTS = Path(__file__).parent / "uefn_plugins" / "plugin_imports.txt"
SKIP_DIRS = {"node_modules", "__pycache__", ".venv", "venv", "dist", "build"}
SEED_PREFIXES = ("backend.uefn_plugins.plugin_host.", "listener.")
SEED_MODULES = ("frontend.launcher", "frontend.runtime_smoke", "backend.util.import_compat")
# Non-Python files that start Python by module name (Rust spawns, PyInstaller specs, CI).
TEXT_GLOBS = (("native_launcher", "*.rs"), ("build", "*.spec"), (".github", "*.yml"), ("packaging", "*"))
MODULE_TOKEN = re.compile(r"\b(?:backend|frontend|listener)(?:\.[A-Za-z_][A-Za-z0-9_]*)+")


def _is_test(name: str) -> bool:
    return any(p.startswith("test_") or p in ("tests", "conftest") for p in name.split("."))


def _modules() -> dict[str, Path]:
    found: dict[str, Path] = {}
    for root in (APP, LISTENER):
        for path in root.rglob("*.py"):
            rel = path.relative_to(root)
            if SKIP_DIRS.intersection(rel.parts) or (root == APP and rel.parts[0] == "uefn_listener"):
                continue
            parts = list(rel.with_suffix("").parts)
            if parts[-1] == "__init__":
                parts.pop()
            if parts:
                found[".".join(parts)] = path
    return found


def _parents(name: str):
    parts = name.split(".")
    for i in range(1, len(parts)):
        yield ".".join(parts[:i])


def _refs(path: Path, name: str, modules: dict[str, Path]) -> set[str]:
    try:
        tree = ast.parse(path.read_text(encoding="utf-8", errors="replace"))
    except SyntaxError:
        return set()
    package = name if path.name == "__init__.py" else name.rpartition(".")[0]
    out: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            out.update(a.name for a in node.names)
        elif isinstance(node, ast.ImportFrom):
            base = node.module or ""
            if node.level:
                up = package.split(".")[: len(package.split(".")) - (node.level - 1)]
                base = ".".join([*up, base] if base else up)
            out.add(base)
            out.update(f"{base}.{a.name}" for a in node.names)
        elif isinstance(node, ast.Constant) and isinstance(node.value, str) and node.value in modules:
            out.add(node.value)
        elif isinstance(node, ast.JoinedStr) and node.values:
            head = node.values[0]
            if isinstance(head, ast.Constant) and isinstance(head.value, str) and head.value.endswith("."):
                out.update(m for m in modules if m.startswith(head.value) and not _is_test(m))
    return out


def _listed(text: str) -> dict[str, set[str]]:
    """Lines per section: '' (entry points), 'keep', 'pending-delete'."""
    sections: dict[str, set[str]] = {"": set(), "keep": set(), "pending-delete": set()}
    current = ""
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("#"):
            head = line.lstrip("#").split(":")[0].strip()
            if head in sections:
                current = head
            continue
        if line:
            sections[current].add(line.split()[0])
    return sections


def _external_seeds(modules: dict[str, Path]) -> set[str]:
    seeds: set[str] = set()
    for folder, pattern in TEXT_GLOBS:
        for path in (REPO / folder).rglob(pattern):
            if path.is_file() and not SKIP_DIRS.intersection(path.relative_to(REPO).parts[1:]):
                seeds.update(MODULE_TOKEN.findall(path.read_text(encoding="utf-8", errors="replace")))
    for folder in ("scripts", "build", "release", "packaging"):
        for path in (REPO / folder).rglob("*.py"):
            if not path.name.startswith("test_"):
                seeds.update(_refs(path, "", modules))
    for path in REPO.rglob("conftest.py"):  # runs for every test session
        if not SKIP_DIRS.intersection(path.relative_to(REPO).parts):
            seeds.update(_refs(path, "", modules))
    return seeds


def unreachable() -> tuple[list[str], dict[str, set[str]]]:
    modules = _modules()
    listed = _listed(ENTRYPOINTS.read_text(encoding="utf-8"))
    plugin = {ln.strip() for ln in PLUGIN_IMPORTS.read_text(encoding="utf-8").splitlines() if ln.strip()}
    todo = {m for m in modules if m.startswith(SEED_PREFIXES) and not _is_test(m)}
    todo |= set(SEED_MODULES) | plugin | listed[""] | listed["keep"] | _external_seeds(modules)
    seen: set[str] = set()
    while todo:
        name = todo.pop()
        if name in seen:
            continue
        seen.add(name)
        todo.update(p for p in _parents(name) if p not in seen)
        if name in modules:
            todo.update(r for r in _refs(modules[name], name, modules) if r not in seen)
    dead = sorted(m for m in modules if m not in seen and not _is_test(m))
    return dead, listed


def test_every_module_is_reached_or_listed():
    dead, listed = unreachable()
    unlisted = [m for m in dead if m not in listed["keep"] and m not in listed["pending-delete"]]
    assert not unlisted, (
        "No entry point imports these. Delete them, or list them in python_entrypoints.txt under "
        "'# keep:' (loaded some other way) or '# pending-delete:':\n" + "\n".join(unlisted)
    )


def _still_used() -> list[str]:
    dead, listed = unreachable()
    return sorted(listed["pending-delete"] - set(dead))


def test_nothing_marked_for_deletion_is_still_imported():
    used = _still_used()
    assert not used, "Still imported (or gone already): take these off '# pending-delete:':\n" + "\n".join(used)


def test_a_module_a_plugin_imports_cannot_be_marked_for_deletion(tmp_path, monkeypatch):
    marked = tmp_path / "entrypoints.txt"
    marked.write_text(ENTRYPOINTS.read_text(encoding="utf-8") + "\n# pending-delete:\nbackend.uefn_plugins.json_merge\n", encoding="utf-8")
    monkeypatch.setitem(globals(), "ENTRYPOINTS", marked)
    assert _still_used() == ["backend.uefn_plugins.json_merge"]


if __name__ == "__main__":
    print("\n".join(unreachable()[0]))
