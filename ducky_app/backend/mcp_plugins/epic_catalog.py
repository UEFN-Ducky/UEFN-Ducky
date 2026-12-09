"""Epic's toolset and tool names, read live from the editor's MCP: never a table in Ducky.

A ``call_tool`` Epic answers "not found" is matched against what ``list_toolsets`` and
``describe_toolsets`` (older builds: ``describe_toolset``) say right now. One live tool fits:
the call goes out once more with its name and its argument keys. None or several: the error
names the closest live tools. The catalog is kept per MCP session, so a reconnect (a new
editor build) reads it again. Rust: ``src/mcp/epic_catalog.rs``.
"""

from __future__ import annotations

import difflib
import json
import re
from typing import Any

# A toolset or qualified tool name: dotted identifiers, no spaces (descriptions never match).
_DOTTED = re.compile(r"^[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)+$")
# UEFN 44 lists toolsets as text lines: ``- Module.Class: description``.
_LINE_HEAD = re.compile(r"^\s*[-*]\s*([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)+)\s*:", re.M)
_SCHEMA_KEYS = ("inputSchema", "input_schema", "parameters", "schema", "arguments")


def fold(name: str) -> str:
    """Case and underscores dropped: ``set_properties`` == ``SetProperties``."""
    return str(name or "").replace("_", "").lower()


def split_call(args: dict[str, Any]) -> tuple[str, str]:
    """(toolset, tool) of ``call_tool`` arguments; a lone ``tool_name`` may be ``Toolset.Tool``."""
    toolset = str(args.get("toolset_name") or "")
    tool = str(args.get("tool_name") or "")
    if toolset and tool.startswith(toolset + "."):
        tool = tool[len(toolset) + 1:]
    elif not toolset and "." in tool:
        toolset, tool = tool.rsplit(".", 1)
    return toolset, tool


def _as_object(arguments: Any) -> Any:
    """JSON text holding an object, as that object (Epic: "Expected object parameter: arguments")."""
    if not isinstance(arguments, str):
        return arguments
    try:
        parsed = json.loads(arguments)
    except ValueError:
        return arguments
    return parsed if isinstance(parsed, dict) else arguments


def normalize_call(args: Any) -> Any:
    """``call_tool`` arguments the way Epic's MCP takes them: ``tool_name`` short with its toolset
    in ``toolset_name``, ``arguments`` an object. Names are never changed here."""
    if not isinstance(args, dict):
        return args
    toolset, tool = split_call(args)
    out = dict(args)
    if toolset:
        out["toolset_name"] = toolset
    if tool or "tool_name" in args:
        out["tool_name"] = tool
    if "arguments" in args:
        out["arguments"] = _as_object(args["arguments"])
    return args if out == args else out


def _loads(text: str) -> Any:
    try:
        return json.loads(text)
    except ValueError:
        return text


def _unwrap(value: Any) -> Any:
    """Epic wraps answers as ``{"returnValue": "<json text>"}``; JSON text inside, parsed."""
    if isinstance(value, str):
        parsed = _loads(value)
        return _unwrap(parsed) if parsed is not value and not isinstance(parsed, str) else value
    if isinstance(value, dict):
        return {k: _unwrap(v) for k, v in value.items()}
    if isinstance(value, list):
        return [_unwrap(v) for v in value]
    return value


def toolset_names(reply: str) -> list[str]:
    """Every toolset name in a ``list_toolsets`` answer, whatever its shape."""
    found: list[str] = []

    def walk(value: Any) -> None:
        if isinstance(value, str):
            # A listed line names its toolset before the colon; its description is not a name.
            for part in _LINE_HEAD.findall(value) or value.replace(",", " ").split():
                if _DOTTED.match(part) and part not in found:
                    found.append(part)
        elif isinstance(value, dict):
            for key, inner in value.items():
                if _DOTTED.match(str(key)) and key not in found:
                    found.append(str(key))
                if key not in ("description", "Description"):
                    walk(inner)
        elif isinstance(value, list):
            for inner in value:
                walk(inner)

    walk(_unwrap(reply))
    return found


def _arg_keys(tool: dict[str, Any]) -> list[str]:
    for key in _SCHEMA_KEYS:
        schema = tool.get(key)
        if isinstance(schema, dict):
            props = schema.get("properties", schema)
            if isinstance(props, dict):
                return [str(k) for k in props if k not in ("type", "required", "properties")]
        if isinstance(schema, list):
            return [str(p.get("name")) for p in schema if isinstance(p, dict) and p.get("name")]
    return []


def tools_of(reply: str, toolsets: list[str]) -> dict[str, list[str]]:
    """``{"Toolset.Tool": [argument keys]}`` from a ``describe_toolsets`` answer, whatever its shape:
    a dict that holds a ``tools`` list is a toolset; each entry's ``name`` is a tool."""
    out: dict[str, list[str]] = {}

    def add(toolset: str, tool: dict[str, Any]) -> None:
        name = str(tool.get("name") or tool.get("tool_name") or "")
        if not name:
            return
        qualified = name if toolset and name.startswith(toolset + ".") or not toolset else f"{toolset}.{name}"
        out[qualified] = _arg_keys(tool)

    def walk(value: Any, toolset: str) -> None:
        if isinstance(value, dict):
            own = str(value.get("name") or value.get("toolset_name") or value.get("toolset") or "")
            tools = value.get("tools")
            if isinstance(tools, list):
                here = own if own in toolsets or _DOTTED.match(own) else toolset
                for tool in tools:
                    if isinstance(tool, dict):
                        add(here, tool)
                return
            for key, inner in value.items():
                if key in toolsets and isinstance(inner, list):  # {"Toolset": [tool, ...]}
                    for tool in inner:
                        if isinstance(tool, dict):
                            add(key, tool)
                    continue
                walk(inner, key if key in toolsets else toolset)
        elif isinstance(value, list):
            for inner in value:
                walk(inner, toolset)

    walk(_unwrap(reply), toolsets[0] if len(toolsets) == 1 else "")
    return out


def needs_toolset(args: Any) -> bool:
    """A ``call_tool`` that names no toolset (Ducky's own calls never do)."""
    return isinstance(args, dict) and not split_call(args)[0]


def fill_toolset(catalog: dict[str, list[str]], args: dict[str, Any]) -> dict[str, Any]:
    """Ducky's own calls name the tool (and in ``ducky_with`` other tools of the same toolset),
    never the toolset: the one live toolset that has them all goes in ``toolset_name``. None or
    several: it goes out without one, and Epic's "not found" names what there is."""
    out = {k: v for k, v in args.items() if k != "ducky_with"}
    toolset, tool = split_call(out)
    if toolset or not tool:
        return out
    want = [fold(t) for t in (tool, *(args.get("ducky_with") or []))]
    sets: dict[str, set[str]] = {}
    for q in catalog:
        name, _, leaf = q.rpartition(".")
        sets.setdefault(name, set()).add(fold(leaf))
    hits = [name for name, have in sets.items() if all(w in have for w in want)]
    if len(hits) == 1:
        out["toolset_name"], out["tool_name"] = hits[0], tool
    return out


async def read_catalog(meta_tools: list[Any], call: Any) -> dict[str, list[str]]:
    """The live catalog. ``meta_tools``: the server's ``tools/list`` (it names the describe tool
    this build has and its argument shape); ``call(name, arguments)``: its answer as text."""
    describe = next((t for t in meta_tools if str(getattr(t, "name", "")).startswith("describe_toolset")), None)
    if describe is None:
        return {}
    toolsets = toolset_names(await call("list_toolsets", {}))
    if not toolsets:
        return {}
    props = (getattr(describe, "inputSchema", None) or {}).get("properties") or {}
    many = next((k for k, v in props.items() if isinstance(v, dict) and v.get("type") == "array"), "")
    one = next((k for k, v in props.items() if isinstance(v, dict) and v.get("type") == "string"), "")
    extra = {k: True for k, v in props.items() if isinstance(v, dict) and v.get("type") == "boolean" and "schema" in k}
    if not many and not one:
        return {}
    if many:
        return tools_of(await call(describe.name, {many: toolsets, **extra}), toolsets)
    catalog: dict[str, list[str]] = {}
    for name in toolsets:
        catalog.update(tools_of(await call(describe.name, {one: name, **extra}), [name]))
    return catalog


def resolve(catalog: dict[str, list[str]], args: dict[str, Any]) -> tuple[dict[str, Any] | None, list[str]]:
    """(the call sent the way the live catalog has it, or None; the closest live tool names).

    Order: the same tool in the same toolset (only argument keys differ); the same tool name
    (case and underscores folded) in exactly one toolset. Argument keys fold to the live keys."""
    toolset, tool = split_call(args)
    want = fold(tool)
    same = [q for q in catalog if fold(q.rsplit(".", 1)[-1]) == want]
    here = [q for q in same if fold(q.rsplit(".", 1)[0]) == fold(toolset)]
    pick = here if len(here) == 1 else same if len(same) == 1 else []
    wanted = f"{toolset}.{tool}" if toolset else tool
    if not pick:
        names = list(catalog)
        close = same[:3] or difflib.get_close_matches(wanted, names, n=3, cutoff=0.4)
        if not close:
            leaves = {q.rsplit(".", 1)[-1]: q for q in names}
            close = [leaves[n] for n in difflib.get_close_matches(tool, list(leaves), n=3, cutoff=0.5)]
        return None, close
    live = pick[0]
    live_set, live_tool = live.rsplit(".", 1)
    arguments = _as_object(args.get("arguments"))
    if isinstance(arguments, dict) and catalog[live]:
        keys = {fold(k): k for k in catalog[live]}
        arguments = {keys.get(fold(k), k): v for k, v in arguments.items()}
    out = {**args, "toolset_name": live_set, "tool_name": live_tool}
    if "arguments" in args:
        out["arguments"] = arguments
    if normalize_call(out) == normalize_call(args):
        return None, [live]
    return out, [live]
