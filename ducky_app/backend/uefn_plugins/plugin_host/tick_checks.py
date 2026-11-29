"""The tick gate's plugin checks: the static ``ducky_plugin_validate`` rules (hidden
characters, the backend import scan, the manifest rules and refs) on the changed files that
sit in a plugin. No tests run.

They live with the plugin host, which outlives the Python backend: the Rust tick gate asks
for them through the ``tick_plugin_checks`` panel method (``plugins::panel_methods``), and
``backend.agent.coding_agents.tick_gate`` runs the same checks on its lane's files.
"""

from __future__ import annotations

import ast
import json
from pathlib import Path
from typing import Any, Iterable

# Zero-width, bidi-control and other invisible characters that change how code reads or runs.
HIDDEN = {chr(c) for c in (*range(0x200B, 0x2010), *range(0x202A, 0x202F), *range(0x2066, 0x206A), 0x00AD, 0x2060, 0xFEFF)}
TEXT_SUFFIXES = frozenset({".py", ".js", ".mjs", ".ts", ".tsx", ".html", ".htm", ".css", ".json", ".md", ".toml", ".yml", ".yaml"})
REF_SUFFIXES = frozenset({".html", ".htm", ".js", ".mjs", ".css", ".md", ".json", ".py", ".png", ".svg", ".jpg", ".jpeg"})


def plugin_root(path: Path) -> Path | None:
    for parent in path.parents:
        if (parent / "plugin.json").is_file():
            return parent
    return None


def manifest_issues(root: Path) -> list[str]:
    from backend.uefn_plugins.plugin_host.plugin_lint import check_manifest

    try:
        manifest = json.loads((root / "plugin.json").read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        return [f"plugin.json: {exc}"]
    if not isinstance(manifest, dict):
        return ["plugin.json must be an object"]
    issues = [f"plugin.json: {m}" for m in check_manifest(manifest)]
    refs: list[str] = []

    def walk(node: Any) -> None:
        if isinstance(node, dict):
            for value in node.values():
                walk(value)
        elif isinstance(node, list):
            for value in node:
                walk(value)
        elif (isinstance(node, str) and "://" not in node and not node.startswith(("{", "/"))
              and Path(node).suffix.lower() in REF_SUFFIXES):
            refs.append(node)

    walk(manifest.get("contributes"))
    for ref in dict.fromkeys(refs):
        if not (root / ref.lstrip("./")).is_file():
            issues.append(f"plugin.json names {ref}, but that file isn't in the plugin.")
    return issues


def file_issues(root: Path, path: Path) -> list[str]:
    from backend.uefn_plugins.plugin_host.plugin_lint import _Backend

    rel = path.relative_to(root).as_posix()
    if path.suffix.lower() not in TEXT_SUFFIXES or not path.is_file():
        return []
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return []
    issues: list[str] = []
    for n, line in enumerate(text.splitlines(), 1):
        found = sorted({f"U+{ord(ch):04X}" for i, ch in enumerate(line) if ch in HIDDEN and not (n == 1 and i == 0)})
        if found:
            issues.append(f"{rel}:{n}: hidden character {', '.join(found)}; delete it (it changes how the code reads).")
    if path.suffix.lower() == ".py" and rel.startswith("backend/"):
        try:
            tree = ast.parse(text, filename=rel)
        except (SyntaxError, ValueError) as exc:
            return issues + [f"{rel}: {exc}"]
        scan = _Backend()
        scan.scan(rel, tree)
        issues.extend(scan.source_reads)
    return issues


def plugin_issues(files: Iterable[str]) -> list[str]:
    """Every issue of these full paths that sit in a plugin; a plugin's own ``plugin.json``
    runs the manifest rules once per plugin, after the files."""
    issues: list[str] = []
    manifests: set[Path] = set()
    for full in files:
        path = Path(full)
        root = plugin_root(path)
        if root is None:
            continue
        if path.name == "plugin.json" and path.parent == root:
            manifests.add(root)
            continue
        issues.extend(file_issues(root, path))
    for root in sorted(manifests):
        issues.extend(manifest_issues(root))
    return list(dict.fromkeys(issues))
