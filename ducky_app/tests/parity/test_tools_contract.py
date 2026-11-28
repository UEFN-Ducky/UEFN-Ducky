"""Built-in tool names, descriptions and input schemas are a contract with every agent,
skill and saved workflow: ``backend/tools/tool_contract.json`` holds them, and the Rust
backend's tools are checked against the same file.

A change on purpose: ``py -3 -m tests.parity.test_tools_contract`` (from ``ducky_app``)
writes the file again; commit it with the change.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

APP = Path(__file__).resolve().parents[2]
CONTRACT = APP / "backend" / "tools" / "tool_contract.json"

# A fresh process: other tests import plugin and editor tool modules into the shared server.
_DUMP = (
    "import json, backend.tools\n"
    "from backend.server import mcp\n"
    "tools = mcp._tool_manager._tools\n"
    "print(json.dumps({n: {'description': t.description or '', 'input': t.parameters}"
    " for n, t in sorted(tools.items())}, sort_keys=True))"
)


def registered() -> dict:
    """``{tool name: {description, input}}`` of the built-in tools, no plugins."""
    out = subprocess.run([sys.executable, "-c", _DUMP], cwd=APP, capture_output=True,
                         text=True, encoding="utf-8", timeout=180, check=True)
    return json.loads(out.stdout.strip().splitlines()[-1])


def contract() -> dict:
    return json.loads(CONTRACT.read_text(encoding="utf-8"))


def differences(expected: dict, actual: dict) -> dict[str, list[str]]:
    return {
        "added": sorted(set(actual) - set(expected)),
        "removed": sorted(set(expected) - set(actual)),
        "changed": sorted(n for n in set(expected) & set(actual) if expected[n] != actual[n]),
    }


def describe(diff: dict[str, list[str]]) -> str:
    return "; ".join(f"{kind}: {', '.join(names)}" for kind, names in diff.items() if names)


def write(tools: dict) -> None:
    CONTRACT.write_text(json.dumps(tools, indent=1, sort_keys=True, ensure_ascii=False) + "\n",
                        encoding="utf-8", newline="\n")


def test_built_in_tools_match_the_contract() -> None:
    diff = differences(contract(), registered())
    assert not any(diff.values()), (
        f"built-in tools differ from tool_contract.json ({describe(diff)}); on purpose? "
        "run `py -3 -m tests.parity.test_tools_contract` and commit the file")


def test_a_changed_schema_fails() -> None:
    base = {"workspace_read_file": {"description": "Read.", "input": {"properties": {"path": {"type": "string"}}}}}
    changed = json.loads(json.dumps(base))
    changed["workspace_read_file"]["input"]["properties"]["path"]["type"] = "integer"
    reworded = json.loads(json.dumps(base))
    reworded["workspace_read_file"]["description"] = "Read a file."
    fake = {**base, "fake_tool": {"description": "", "input": {}}}
    assert differences(base, base) == {"added": [], "removed": [], "changed": []}
    assert differences(base, changed)["changed"] == ["workspace_read_file"]
    assert differences(base, reworded)["changed"] == ["workspace_read_file"]
    assert describe(differences(base, fake)) == "added: fake_tool"
    assert describe(differences(fake, base)) == "removed: fake_tool"


if __name__ == "__main__":
    write(registered())
    print(f"wrote {CONTRACT}")
