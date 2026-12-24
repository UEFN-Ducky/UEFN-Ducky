"""``@api.action``: one function is an MCP tool, a panel call and a workflow node at once.

- :func:`register` runs in the plugin host while ``register(api)`` does.
- :func:`read_actions` / :func:`sync_manifest` read the same declarations from the source
  (never imported) and keep ``plugin.json``'s node rows in step, so nobody writes a node by
  hand. Rows the plugin wrote itself are left alone; a row made here has ``"action": true``.
"""

from __future__ import annotations

import ast
import functools
import inspect
import json
import re
from pathlib import Path
from typing import Any, Callable

# First app with api.action and DuckyKit.rpc: a published plugin that uses either asks for it.
ACTION_MIN_APP = "1.2.554"
# What a person or an agent can fix: answered as {"ok": false, "error": ...}, never a crash.
EXPECTED = (ValueError, PermissionError, FileNotFoundError, ConnectionError, TimeoutError)
_TRUE = frozenset({"true", "1", "yes", "on"})


def names(plugin_id: str, name: str) -> tuple[str, str, str]:
    """(tool, panel call, workflow node) of the action ``name``."""
    prefix = plugin_id.replace("-", "_") + "_"
    short = str(name or "").strip()
    short = short[len(prefix):] if short.startswith(prefix) and len(short) > len(prefix) else short
    if not re.fullmatch(r"[a-z][a-z0-9_]*", short):
        raise ValueError(f"api.action name {name!r}: use small letters, numbers and _")
    return prefix + short, short, f"{plugin_id}.{short}"


def _words(short: str) -> str:
    text = short.replace("_", " ")
    return text[:1].upper() + text[1:]


# --------------------------------------------------------------------------- running


def _guarded(fn: Callable[..., Any]) -> Callable[..., Any]:
    """``fn`` with named arguments checked, and expected problems as an answer."""
    try:
        signature = inspect.signature(fn, eval_str=True)
    except Exception:  # noqa: BLE001 — an annotation that needs a missing import: the plain signature does
        signature = inspect.signature(fn)
    params = signature.parameters
    needed = [n for n, p in params.items() if p.default is p.empty and p.kind in (p.POSITIONAL_OR_KEYWORD, p.KEYWORD_ONLY)]
    any_name = any(p.kind is p.VAR_KEYWORD for p in params.values())

    @functools.wraps(fn)
    def run(*args: Any, **kwargs: Any) -> Any:
        taken = list(params)[:len(args)]
        missing = [n for n in needed if n not in kwargs and n not in taken]
        if missing:
            return {"ok": False, "error": f"Give {', '.join(missing)}."}
        odd = [n for n in kwargs if n not in params]
        if odd and not any_name:
            return {"ok": False, "error": f"Unknown: {', '.join(odd)}. It takes {', '.join(params) or 'nothing'}."}
        try:
            return fn(*args, **kwargs)
        except EXPECTED as exc:
            return {"ok": False, "error": str(exc) or type(exc).__name__}

    run.__signature__ = signature  # type: ignore[attr-defined]
    return run


def _coerce(value: Any, kind: str) -> Any:
    """A pin's or setting's value as the argument's type (workflows often carry text)."""
    if not isinstance(value, str):
        return value
    if kind == "boolean":
        return value.strip().lower() in _TRUE
    if kind == "number":
        number = float(value)
        return int(number) if number.is_integer() else number
    if kind == "json":
        return json.loads(value)
    return value


def _node_handler(run: Callable[..., Any]) -> Callable[[dict[str, Any]], dict[str, Any]]:
    kinds = {n: _kind(p.annotation if isinstance(p.annotation, str) else _type_name(p.annotation))[0]
             for n, p in inspect.signature(run).parameters.items()}

    def node(ctx: dict[str, Any]) -> dict[str, Any]:
        given: dict[str, Any] = {}
        for name, kind in kinds.items():
            for source in (ctx.get("inputs") or {}, ctx.get("config") or {}):
                value = source.get(name)
                if value is not None and value != "":
                    try:
                        given[name] = _coerce(value, kind)
                    except ValueError:
                        return {"ok": False, "error": f"{name}: {value!r} is not a {kind} value."}
                    break
        out = run(**given)
        out = out if isinstance(out, dict) else {"ok": True, "value": out}
        return {**out, "result": dict(out)}

    return node


def register(api: Any, fn: Callable[..., Any], *, name: str | None, listener: bool, node: bool, rpc: bool) -> Callable[..., Any]:
    """Register ``fn`` as the plugin's action ``name`` (the function's own name by default)."""
    tool, short, node_id = names(api.plugin_id, name or fn.__name__)
    run = _guarded(fn)
    run.__name__ = tool
    api.tool(name=tool, listener=listener)(run)
    if rpc:
        api.register_panel_rpc(short, run)
    if node:
        api.register_pipeline_node(node_id, _node_handler(run))
    return fn


# --------------------------------------------------------------------------- reading the source


def _type_name(annotation: Any) -> str:
    if annotation is inspect.Parameter.empty:
        return ""
    return annotation.__name__ if isinstance(annotation, type) else str(annotation)


def _kind(annotation: str) -> tuple[str, list[str]]:
    """(json | boolean | number | select | string, a Literal's choices) of an argument's type."""
    text = annotation.replace("typing.", "")
    picks = re.search(r"Literal\[([^\]]*)\]", text)
    if picks:
        return "select", [str(v) for v in ast.literal_eval(f"[{picks.group(1)}]")]
    parts = [p for p in re.sub(r"^Optional\[(.*)\]$", r"\1", text.replace(" ", "")).split("|") if p != "None"]
    first = parts[0] if len(parts) == 1 else ""
    if first == "bool":
        return "boolean", []
    if first in ("int", "float"):
        return "number", []
    if re.match(r"(dict|list|tuple|set)\b", first):
        return "json", []
    return "string", []


def declared(node: ast.AST) -> ast.Call | ast.Attribute | None:
    """The ``@api.action`` / ``@api.action(...)`` decorator of a function, else None."""
    for deco in getattr(node, "decorator_list", []):
        target = deco.func if isinstance(deco, ast.Call) else deco
        if isinstance(target, ast.Attribute) and target.attr == "action" and ast.unparse(target.value).split(".")[-1] == "api":
            return deco
    return None


def options(deco: ast.AST) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for kw in deco.keywords if isinstance(deco, ast.Call) else []:
        if kw.arg and isinstance(kw.value, ast.Constant):
            out[kw.arg] = kw.value.value
    return out


def _params(fn: ast.FunctionDef | ast.AsyncFunctionDef) -> list[dict[str, Any]]:
    args = [*fn.args.posonlyargs, *fn.args.args]
    defaults: list[ast.expr | None] = [None] * (len(args) - len(fn.args.defaults)) + list(fn.args.defaults)
    out = []
    for arg, default in [*zip(args, defaults), *zip(fn.args.kwonlyargs, fn.args.kw_defaults)]:
        kind, choices = _kind(ast.unparse(arg.annotation) if arg.annotation else "")
        row: dict[str, Any] = {"id": arg.arg, "label": _words(arg.arg), "type": kind}
        if choices:
            row["options"] = choices
        try:
            value = ast.literal_eval(default) if default is not None else None
        except ValueError:
            value = None
        if value not in (None, "", [], {}):
            row["default"] = value
        out.append({**row, "required": default is None})
    return out


def read_actions(root: Path, plugin_id: str) -> list[dict[str, Any]]:
    """Every action the backend declares, in file order: its names, arguments and options."""
    out: list[dict[str, Any]] = []
    backend = root / "backend"
    for py in sorted(backend.rglob("*.py")) if backend.is_dir() else []:
        if py.name.startswith(("test_", "conftest")) or "tests" in py.relative_to(root).parts:
            continue
        try:
            tree = ast.parse(py.read_text(encoding="utf-8"))
        except (OSError, SyntaxError, UnicodeDecodeError, ValueError):
            continue  # py_compile reports it
        found = [n for n in ast.walk(tree) if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef))]
        for fn in sorted(found, key=lambda n: n.lineno):
            deco = declared(fn)
            if deco is None:
                continue
            opts = options(deco)
            try:
                tool, short, node_id = names(plugin_id, str(opts.get("name") or fn.name))
            except ValueError:
                continue  # register() refuses it with the reason
            doc = (ast.get_docstring(fn) or "").strip().split("\n", 1)[0].strip()
            out.append({"tool": tool, "rpc": short, "node": node_id, "label": str(opts.get("label") or _words(short)),
                        "doc": doc, "params": _params(fn), "options": opts})
    return out


def _node_row(action: dict[str, Any], group: str) -> dict[str, Any]:
    pins = {"string": "text", "select": "text"}
    fields = [{k: v for k, v in p.items() if k != "required"} for p in action["params"]]
    for field in fields:
        if field["type"] == "json":
            field["type"] = "string"  # typed as JSON text in the details panel
            field.pop("default", None)
    return {
        "id": action["node"], "label": action["label"], "group": group, "action": True,
        **({"description": action["doc"]} if action["doc"] else {}),
        **({"config_fields": fields} if fields else {}),
        **({"inputs": [{"id": p["id"], "label": p["label"], "type": pins.get(p["type"], p["type"])} for p in action["params"]]} if fields else {}),
        "outputs": [{"id": "result", "label": "Result", "type": "json"}],
    }


def _template(plugin_id: str, label: str, node_id: str) -> dict[str, Any]:
    kinds = [("s", "start.chat"), ("a", "pipeline.agent"), ("n", node_id), ("f", "pipeline.finish")]
    return {
        "id": f"{plugin_id}-run", "label": f"Run {label}", "description": f"Chat start → Agent → {label} → Finish.",
        "graph": {
            "nodes": [{"id": i, "type": kind, "x": n * 300, "y": 0, "config": {}} for n, (i, kind) in enumerate(kinds)],
            "edges": [{"source": a, "target": b, "kind": "main"} for a, b in (("s", "a"), ("a", "n"), ("n", "f"))],
        },
    }


def _dict(parent: dict[str, Any], key: str) -> dict[str, Any]:
    if not isinstance(parent.get(key), dict):
        parent[key] = {}
    return parent[key]


def synced(manifest: dict[str, Any], actions: list[dict[str, Any]], plugin_id: str) -> dict[str, Any]:
    """``manifest`` with the node rows, the starter workflow and the tool lists its actions need."""
    out = json.loads(json.dumps(manifest))
    contributes = _dict(out, "contributes")
    old = contributes.get("automations") if isinstance(contributes.get("automations"), dict) else {}
    rows = [r for r in old.get("nodes") or [] if isinstance(r, dict)]
    if not actions and not any(r.get("action") for r in rows):
        return manifest
    label = str(out.get("label") or plugin_id)
    auto = _dict(contributes, "automations")
    made = {a["node"]: _node_row(a, label) for a in actions if a["options"].get("node") is not False}
    nodes = []
    for row in rows:
        fresh = made.pop(str(row.get("id") or ""), None)
        if not row.get("action"):
            nodes.append(row)  # written by hand
        elif fresh:
            nodes.append({**{k: v for k, v in row.items() if k in ("icon", "exec")}, **fresh})
    auto["nodes"] = [*nodes, *made.values()]
    ids = [str(r.get("id") or "") for r in auto["nodes"]]
    templates = [t for t in auto.get("templates") or [] if isinstance(t, dict)]
    if ids and not any(f'"{i}"' in json.dumps(templates) for i in ids):
        easy = next((a["node"] for a in actions if a["node"] in ids and not any(p["required"] for p in a["params"])), ids[0])
        templates = [t for t in templates if t.get("id") != f"{plugin_id}-run"] + [_template(plugin_id, label, easy)]
    auto["templates"] = templates
    agent = _dict(contributes, "agent.tools")
    mine = {a["tool"] for a in actions}
    for option, key in (("read", "plan_tools"), ("destructive", "destructive_tools")):
        have = [t for t in agent.get(key) or [] if t not in mine]
        have += [a["tool"] for a in actions if a["options"].get(option) is True]
        if have or key in agent:
            agent[key] = have
    return out


def sync_manifest(root: Path, plugin_id: str) -> bool:
    """Bring a draft's ``plugin.json`` in step with its actions; True when it was written."""
    from backend.tools.panel.panel_ai_plugins import write_json

    path = root / "plugin.json"
    try:
        manifest = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return False
    if not isinstance(manifest, dict):
        return False
    fresh = synced(manifest, read_actions(root, plugin_id), plugin_id)
    if fresh == manifest:
        return False
    write_json(path, fresh)
    return True


def min_app(root: Path, plugin_id: str) -> str:
    """The oldest app that can run what this plugin uses from this module, or ''."""
    if read_actions(root, plugin_id):
        return ACTION_MIN_APP
    for path in (root / "ui").rglob("*") if (root / "ui").is_dir() else []:
        if path.suffix.lower() in (".html", ".js") and re.search(r"DuckyKit\.(?:rpc|call|onEvent|esc)\b",
                                                                  path.read_text(encoding="utf-8", errors="replace")):
            return ACTION_MIN_APP
    return ""
