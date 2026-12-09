"""Epic's in-editor tools by tool name: the toolset is found live, never named here.

``ToolsetRegistry`` has no safe list call (its schema dumps crash UEFN), so:

* the registered toolsets are the ``unreal`` classes ``is_toolset_class_registered``
  accepts (about 0.1 s, once per editor session);
* a tool's toolset is the one whose error for a made-up ``<tool>ZZ`` names ``<tool>``
  among its closest tools (nothing runs);
* a toolset whose errors name no tools is asked with the real call: the first one that
  does not answer "unknown tool" ran it.
"""

from __future__ import annotations

import re
from typing import Any

import unreal

_UNKNOWN = re.compile(r"Unknown tool |is not known to this wrapper")
_CLOSEST = re.compile(r"Closest tools: ([^(\n]*)")
_toolsets: list[str] = []
_home: dict[str, str] = {}


def registry() -> Any:
    reg = getattr(unreal, "ToolsetRegistry", None)
    if reg is None or not reg.is_available():
        raise RuntimeError("Epic's ToolsetRegistry is not available in this UEFN (editor not ready?)")
    return reg


def toolsets(reg: Any) -> list[str]:
    """``Module.Class`` of every registered toolset, read once."""
    if not _toolsets:
        for name in dir(unreal):
            static = getattr(getattr(unreal, name, None), "static_class", None) if name[:1].isupper() else None
            if not callable(static):
                continue
            try:
                cls = static()
                if reg.is_toolset_class_registered(cls):
                    _toolsets.append(str(cls.get_path_name()).replace("/Script/", "", 1))
            except Exception:  # noqa: BLE001 - a class that can't answer is not a toolset
                continue
    return _toolsets


def _error(result: Any) -> str:
    return str(getattr(result, "error", "") or "")


def _closest(reg: Any, toolset: str, tool: str) -> list[str] | None:
    """The tools ``toolset`` names as closest to a made-up one; None when it names none."""
    found = _CLOSEST.search(_error(reg.execute_tool(toolset, tool + "ZZ", "{}")))
    return [n.strip() for n in found.group(1).split(",")] if found else None


def home(tool: str) -> str:
    """The toolset ``tool`` last ran in ('' before its first call)."""
    return _home.get(tool, "")


def run(tool: str, payload: str = "{}") -> Any:
    """``execute_tool`` for ``tool`` in whichever registered toolset has it (the raw result)."""
    reg = registry()
    if tool in _home:
        result = reg.execute_tool(_home[tool], tool, payload)
        if not _UNKNOWN.search(_error(result)):
            return result
        _home.pop(tool)
        _toolsets.clear()  # the editor's toolsets changed: read them again
    sets = toolsets(reg)
    named, silent = [], []
    for toolset in sets:
        names = _closest(reg, toolset, tool)
        if names is None:
            silent.append(toolset)
        elif tool in names:
            named.append(toolset)
    # ponytail: a tool name in two toolsets runs in the first found; pass a hint when that happens.
    for toolset in named + silent:
        result = reg.execute_tool(toolset, tool, payload)
        if not _UNKNOWN.search(_error(result)):
            _home[tool] = toolset
            return result
    _toolsets.clear()
    raise ValueError(f"No registered toolset in this UEFN has the tool {tool!r} ({len(sets)} toolsets checked)")
