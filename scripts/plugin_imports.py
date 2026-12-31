"""List every app module Store plugins import, so deletions never break a plugin.

Usage: py -3 scripts/plugin_imports.py <plugins_dir> [out_file]
<plugins_dir> holds one folder per plugin repo. Writes the sorted unique module list
(default: ducky_app/backend/uefn_plugins/plugin_imports.txt).
"""

from __future__ import annotations

import ast
import sys
from pathlib import Path

APP_ROOTS = ("backend.", "frontend.", "uefn_plugins.")
SKIP_DIRS = {".git", "node_modules", ".venv", "venv", "__pycache__", "dist", "build"}
APP = Path(__file__).resolve().parents[1] / "ducky_app"
DEFAULT_OUT = APP / "backend" / "uefn_plugins" / "plugin_imports.txt"


def _py_files(repo: Path):
    for path in repo.rglob("*.py"):
        if not SKIP_DIRS.intersection(path.relative_to(repo).parts):
            yield path


def _targets(source: str) -> set[str]:
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return set()
    found: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            found.update(alias.name for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
            found.add(node.module)
            # `from package import module` names a module too, not only the package.
            found.update(m for m in (f"{node.module}.{a.name}" for a in node.names) if _is_file(APP, m))
    return {t for t in found if t.startswith(APP_ROOTS)}


def _is_file(root: Path, module: str) -> bool:
    base = root.joinpath(*module.split("."))
    return base.with_suffix(".py").is_file() or base.is_dir()


def scan(plugins_dir: Path) -> list[str]:
    modules: set[str] = set()
    for repo in sorted(p for p in plugins_dir.iterdir() if p.is_dir() and p.name not in SKIP_DIRS):
        for path in _py_files(repo):
            text = path.read_text(encoding="utf-8", errors="replace")
            modules.update(m for m in _targets(text) if not _is_file(repo, m))
    return sorted(modules)


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__)
        return 2
    out = Path(argv[1]) if len(argv) > 1 else DEFAULT_OUT
    modules = scan(Path(argv[0]))
    out.write_text("".join(m + "\n" for m in modules), encoding="utf-8")
    print(f"{len(modules)} modules -> {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
