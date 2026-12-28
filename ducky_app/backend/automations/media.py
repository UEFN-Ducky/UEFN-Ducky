"""Image and 3D nodes: each node type has a table of backends — a tool an installed
plugin registers (3D AI Studio, Meshy), or an AI gateway plugin's own image node
(Google, OpenAI) — and the node calls the one picked in its details, waits for it, and
turns the files it downloads into file refs on its output pins. Text to Image lists only
what the plugins turned on here declare (contributes.automations.image_generators) and
the gateways' image nodes; the other nodes add what plugins declare under
contributes.automations.media_backends. A backend whose plugin is off, or (gateways)
has no key, can't be picked or run.

Paid backends keep the plugins' spend lock: a node only spends credits (or, on a
gateway, the person's own API key) when its "Spend credits" switch is on (a person
turns it on; an AI asks them first)."""

from __future__ import annotations

import base64
import json
import shutil
from pathlib import Path
from typing import Any, Callable

from backend.automations.files import file_ref, is_file_ref, kind_of, with_url

Args = Callable[[dict[str, Any], dict[str, Any]], dict[str, Any]]

STUDIO = "3D AI Studio"
MESHY = "Meshy"
# AI gateways whose image node we know by name: plugin id → (backend id, label, model, key, name).
# Any other gateway plugin that registers "<id>.image" is listed too, on its own default model.
GATEWAY_IMAGES = {
    "google": ("google_imagen", "Imagen 4", "imagen-4.0-generate-001", "gemini", "Google"),
    # OpenAI retired gpt-image-1 ("does not exist", Dec 10 2026).
    "openai": ("openai_image", "GPT Image 2", "gpt-image-2", "openai", "OpenAI"),
}
_MAX_INLINE_MODEL = 25 * 1024 * 1024
# Main file when a generator downloads several (a model in many formats, textures…).
_PREFERRED = {
    "image": (".png", ".webp", ".jpg", ".jpeg"),
    "mesh": (".glb", ".fbx", ".obj", ".usdz", ".gltf", ".stl"),
}


# --------------------------------------------------------------------------- inputs


def path_of(value: Any) -> str:
    """A local path or URL from a wired value (a file ref, a list's first item, text)."""
    if isinstance(value, list):
        return path_of(value[0]) if value else ""
    if isinstance(value, dict):
        return str(value.get("path") or value.get("url") or "")
    return str(value or "").strip()


def _need_file(inputs: dict[str, Any], pin: str, what: str) -> str:
    path = path_of(inputs.get(pin))
    if not path:
        raise ValueError(f"Nothing in {what}: wire one in or pick it in the details.")
    if not path.lower().startswith(("http://", "https://", "data:")) and not Path(path).is_file():
        raise ValueError(f"{what} {Path(path).name} isn't on this PC any more.")
    return path


def _need_text(inputs: dict[str, Any], pin: str, what: str) -> str:
    raw = inputs.get(pin)
    text = (raw if isinstance(raw, str) else json.dumps(raw) if isinstance(raw, (dict, list)) else str(raw if raw is not None else "")).strip()
    if not text:
        raise ValueError(f"Nothing in {what}: wire text in or type it in the details.")
    return text


def _number(inputs: dict[str, Any], cfg: dict[str, Any], key: str, default: float) -> float:
    for raw in (inputs.get(key), cfg.get(key)):
        try:
            if raw not in (None, ""):
                return float(raw)
        except (TypeError, ValueError):
            continue
    return default


def _model_source(inputs: dict[str, Any]) -> dict[str, str]:
    """How a Meshy edit finds the model: the Meshy task that made it, else its link,
    else the file itself (sent inline)."""
    ref = inputs.get("mesh")
    if isinstance(ref, dict) and ref.get("provider") == MESHY and ref.get("task_id"):
        return {"input_task_id": str(ref["task_id"])}
    if isinstance(ref, dict) and str(ref.get("remote") or "").startswith("https://"):
        return {"model_url": str(ref["remote"])}
    path = _need_file(inputs, "mesh", "3D model")
    if path.lower().startswith(("http://", "https://", "data:")):
        return {"model_url": path}
    data = Path(path).read_bytes()
    if len(data) > _MAX_INLINE_MODEL:
        raise ValueError(f"{Path(path).name} is over 25 MB; Meshy can only edit models it made or smaller files.")
    return {"model_url": "data:application/octet-stream;base64," + base64.b64encode(data).decode("ascii")}


def _prompt(inputs: dict[str, Any], _cfg: dict[str, Any]) -> dict[str, Any]:
    return {"prompt": _need_text(inputs, "prompt", "Prompt")}


def _image(inputs: dict[str, Any], _cfg: dict[str, Any]) -> dict[str, Any]:
    return {"image": _need_file(inputs, "image", "Image")}


def _image_and_prompt(inputs: dict[str, Any], _cfg: dict[str, Any]) -> dict[str, Any]:
    return {"image": _need_file(inputs, "image", "Image"), "prompt": _need_text(inputs, "prompt", "Prompt")}


def _meshy_from_image(inputs: dict[str, Any], _cfg: dict[str, Any]) -> dict[str, Any]:
    args: dict[str, Any] = {"image": _need_file(inputs, "image", "Image")}
    hint = inputs.get("prompt")
    if isinstance(hint, str) and hint.strip():
        args["texture_prompt"] = hint.strip()
    return args


def _remesh(inputs: dict[str, Any], cfg: dict[str, Any]) -> dict[str, Any]:
    return {**_model_source(inputs), "target_polycount": int(_number(inputs, cfg, "polycount", 30000)),
            "topology": "quad" if str(cfg.get("topology") or "") == "quad" else "triangle"}


def _retexture(inputs: dict[str, Any], _cfg: dict[str, Any]) -> dict[str, Any]:
    style = path_of(inputs.get("style_image"))
    hint = inputs.get("prompt")
    if not style and not (isinstance(hint, str) and hint.strip()):
        raise ValueError("Nothing in Style: type a style prompt or wire a style picture in.")
    args: dict[str, Any] = _model_source(inputs)
    if isinstance(hint, str) and hint.strip():
        args["text_style_prompt"] = hint.strip()
    if style:
        args["image_style"] = _need_file(inputs, "style_image", "Style image")
    return args


def _rig(inputs: dict[str, Any], cfg: dict[str, Any]) -> dict[str, Any]:
    return {**_model_source(inputs), "height_meters": _number(inputs, cfg, "height", 1.7)}


def action_ids(inputs: dict[str, Any], cfg: dict[str, Any]) -> list[int]:
    """The animations to make: '12, 35 101' or a list → [12, 35, 101] (at most 10)."""
    raw = inputs.get("actions")
    if raw in (None, "", []):
        raw = cfg.get("actions") if cfg.get("actions") not in (None, "") else cfg.get("action_id")
    items = raw if isinstance(raw, list) else str(raw or "").replace(",", " ").split()
    out: list[int] = []
    for item in items:
        try:
            value = int(float(item))
        except (TypeError, ValueError) as exc:
            raise ValueError(f"Animations are numbers from the Meshy library, not {item!r}.") from exc
        if value <= 0:
            raise ValueError("Walking and running come with the Rig node; animations here are numbers from 1 up (Idle 1 is 11).")
        if value not in out:
            out.append(value)
    if not out:
        raise ValueError("Set the animation numbers in the details (the Meshy animation library lists them).")
    if len(out) > 10:
        raise ValueError("Ten animations at most per node.")
    return out


def _animate(inputs: dict[str, Any], cfg: dict[str, Any]) -> dict[str, Any]:
    ref = inputs.get("mesh")
    if not (isinstance(ref, dict) and ref.get("provider") == MESHY and ref.get("stage") == "rig" and ref.get("task_id")):
        raise ValueError("Animate needs the model straight from a Rig node (Meshy).")
    return {"rig_task_id": str(ref["task_id"]), "action_id": action_ids(inputs, cfg)[0]}


def _web_link(inputs: dict[str, Any], pin: str = "mesh", what: str = "3D model") -> str:
    """A web link to the model: 3D AI Studio's tools only take links, not files."""
    ref = inputs.get(pin)
    if isinstance(ref, dict) and str(ref.get("remote") or "").startswith("https://"):
        return str(ref["remote"])
    path = path_of(ref)
    if path.lower().startswith("https://"):
        return path
    if not path:
        raise ValueError(f"Nothing in {what}: wire a model in.")
    raise ValueError(f"3D AI Studio needs a model one of the 3D generators made (it has a web link); {Path(path).name} is only on this PC. Use the Meshy backend for local files.")


def _studio_model(inputs: dict[str, Any], _cfg: dict[str, Any]) -> dict[str, Any]:
    return {"model_url": _web_link(inputs)}


def _multi_view(inputs: dict[str, Any], _cfg: dict[str, Any]) -> dict[str, Any]:
    raw = inputs.get("images")
    paths = [path_of(item) for item in (raw if isinstance(raw, list) else [raw]) if path_of(item)]
    if len(paths) < 2:
        raise ValueError("Multi-view needs at least 2 pictures of the same thing (front, side, back…).")
    for path in paths:
        if not path.lower().startswith(("http://", "https://")) and not Path(path).is_file():
            raise ValueError(f"{Path(path).name} isn't on this PC any more.")
    return {"images": json.dumps(paths[:4])}


def _convert_meshy(inputs: dict[str, Any], cfg: dict[str, Any]) -> dict[str, Any]:
    return {**_model_source(inputs), "target_formats": _format(cfg, ("fbx", "glb", "obj", "usdz", "stl"))}


def _convert_studio(inputs: dict[str, Any], cfg: dict[str, Any]) -> dict[str, Any]:
    return {"model_url": _web_link(inputs), "output_format": _format(cfg, ("fbx", "obj", "stl", "ply"))}


def _format(cfg: dict[str, Any], allowed: tuple[str, ...]) -> str:
    fmt = str(cfg.get("format") or "fbx").strip().lower()
    if fmt not in allowed:
        raise ValueError(f"This backend makes {', '.join(allowed)}; pick one of those or another backend.")
    return fmt


def _bake(inputs: dict[str, Any], _cfg: dict[str, Any]) -> dict[str, Any]:
    return {"high_poly_url": _web_link(inputs, "high", "High-poly model"), "low_poly_url": _web_link(inputs, "low", "Low-poly model")}


def _studio(tool: str, label: str, credits: int, args: Args, bid: str = "") -> dict[str, Any]:
    return {"id": bid or tool.removeprefix("studio3d_image_").removeprefix("studio3d_"), "label": label, "plugin": STUDIO,
            "plugin_id": "studio3d", "tool": tool, "credits": credits, "args": args}


def _meshy(tool: str, label: str, credits: int, args: Args, bid: str = "", stage: str = "") -> dict[str, Any]:
    row = {"id": bid or tool, "label": label, "plugin": MESHY, "plugin_id": "meshy", "tool": tool, "credits": credits, "args": args}
    return {**row, "stage": stage} if stage else row


def _gateway(plugin_id: str, node: str, *, edit: bool = False) -> dict[str, Any]:
    """An AI gateway plugin's own image node, billed to the person's API key (no credits).
    edit: on Edit Image, the input picture goes into its config as ``image``."""
    known = GATEWAY_IMAGES.get(plugin_id)
    name = _manifest_label(plugin_id) or (known[4] if known else plugin_id.title())
    bid, _label, model, key, _name = known or (f"{plugin_id}_image", f"{name} image", "", plugin_id, name)
    return {"id": bid, "label": f"{name} image", "plugin": name, "plugin_id": plugin_id, "node": node, "key": key, "model": model,
            "config_fields": gateway_image_fields(node), "credits": 0, "paid": True, "args": _image_and_prompt if edit else _prompt}


_IMAGE_FIELDS = ("prompt", "image", "input_image")


def _gateway_node_spec(node: str) -> dict[str, Any]:
    try:
        from backend.uefn_plugins.plugin_host.ui_registry import get_ui_contributions

        return next((row for row in get_ui_contributions().get("automations_nodes", []) if row.get("id") == node), {})
    except Exception:
        return {}


def gateway_takes_image(node: str) -> bool:
    """The gateway's image node edits a picture: it says so (accepts_image) or has an image setting."""
    spec = _gateway_node_spec(node)
    fields = [f for f in spec.get("config_fields") or [] if isinstance(f, dict)]
    return spec.get("accepts_image") is True or any(f.get("id") in _IMAGE_FIELDS[1:] or f.get("type") in ("image", "images") for f in fields)


def gateway_image_fields(node: str) -> list[dict[str, Any]]:
    """Use the image handler's own controls, never the gateway's chat/agent models."""
    try:
        spec = _gateway_node_spec(node)
        fields = [dict(field) for field in spec.get("config_fields", []) if field.get("id") not in _IMAGE_FIELDS
                  and field.get("type") not in ("image", "images")]
        for field in fields:
            if field.get("type") == "model":
                field["type"] = "text"  # no image capability list: allow an explicit image model ID
        return fields or [{"id": "model", "label": "Image model", "type": "text"}]
    except Exception:
        return [{"id": "model", "label": "Image model", "type": "text"}]


def gateway_image_nodes() -> list[tuple[str, str]]:
    """(node type, plugin id) of every installed plugin's "<id>.image" node."""
    try:
        from backend.automations.plugin import node_types

        return [(ntype, pid) for ntype, pid in node_types() if ntype.endswith(".image") and pid]
    except Exception:
        return []


def plugin_image_generators() -> list[dict[str, Any]]:
    """What the plugins turned on here declare under contributes.automations.image_generators.
    A maker whose tool its plugin lists only for some accounts (``api.tool(visible=)``: a
    paid service this account does not have) is left out: it is nobody's default here."""
    try:
        from backend.uefn_plugins.plugin_host.tool_registry import plugin_tool_hidden
        from backend.uefn_plugins.plugin_host.ui_registry import image_generators

        return [row for row in image_generators() if not plugin_tool_hidden(str(row.get("tool") or ""))]
    except Exception:
        return []


def _declared(row: dict[str, Any]) -> dict[str, Any]:
    """A plugin's own Text to Image tool: the prompt goes in its prompt_arg, next to its fixed
    args and the values of its own settings (size, quality…) set in the node's details."""
    prompt_arg = str(row.get("prompt_arg") or "prompt")
    fixed = dict(row.get("args") or {})
    pid = str(row.get("plugin_id") or "")
    fields = [dict(field) for field in row.get("config_fields") or [] if isinstance(field, dict) and field.get("id")]
    allowed = {str(field["id"]) for field in fields}

    image_arg = str(row.get("image_arg") or "")

    def args(inputs: dict[str, Any], cfg: dict[str, Any]) -> dict[str, Any]:
        settings = ((cfg.get("gateway_config") or {}).get(row["id"]) or {}) if isinstance(cfg.get("gateway_config"), dict) else {}
        chosen = {key: value for key, value in settings.items() if key in allowed and value not in (None, "")} if isinstance(settings, dict) else {}
        out = {**fixed, **chosen, prompt_arg: _need_text(inputs, "prompt", "Prompt")}
        if image_arg and path_of(inputs.get("image")):  # Edit Image: the picture it starts from
            out[image_arg] = _need_file(inputs, "image", "Image")
        return out

    out = {"id": row["id"], "label": row["label"], "plugin": _manifest_label(pid) or pid, "plugin_id": pid,
           "tool": row["tool"], "credits": int(row.get("credits") or 0), "args": args}
    if row.get("cost"):
        out["cost"] = str(row["cost"])
    if row.get("paid") is True:
        out["paid"] = True
    if fields:
        out["config_fields"] = fields
    return out


def plugin_media_backends(ntype: str) -> list[dict[str, Any]]:
    """What the plugins turned on here add to this node (contributes.automations.media_backends)."""
    try:
        from backend.uefn_plugins.plugin_host.ui_registry import media_backends

        return media_backends(ntype)
    except Exception:
        return []


def _pin_types(ntype: str) -> dict[str, dict[str, Any]]:
    from backend.automations.node_library import LIBRARY

    spec = next((node for node in LIBRARY if node["type"] == ntype), {})
    return {pin["id"]: pin for pin in spec.get("inputs") or []}


def _declared_media(row: dict[str, Any]) -> dict[str, Any]:
    """A plugin's backend for a built-in node: each wired pin goes into the tool argument the
    plugin named. A file this plugin made goes in as its task id (no upload) when it says where."""
    pid, ntype = str(row.get("plugin_id") or ""), str(row["node"])
    pins, task_args, cfg_map = dict(row.get("pins") or {}), dict(row.get("task_args") or {}), dict(row.get("cfg") or {})
    only = set(row.get("task_only") or [])
    fields = [dict(field) for field in row.get("config_fields") or [] if isinstance(field, dict) and field.get("id")]
    allowed = {str(field["id"]) for field in fields}
    name = _manifest_label(pid) or pid

    def args(inputs: dict[str, Any], cfg: dict[str, Any]) -> dict[str, Any]:
        settings = ((cfg.get("gateway_config") or {}).get(row["id"]) or {}) if isinstance(cfg.get("gateway_config"), dict) else {}
        out: dict[str, Any] = {**dict(row.get("args") or {}),
                               **({k: v for k, v in settings.items() if k in allowed and v not in (None, "")} if isinstance(settings, dict) else {})}
        for key, arg in cfg_map.items():
            if cfg.get(key) not in (None, ""):
                out[arg] = cfg[key]
        types = _pin_types(ntype)
        for pin, arg in pins.items():
            spec = types.get(pin, {"label": pin, "type": "text"})
            what, value = str(spec.get("label") or pin), inputs.get(pin)
            first = value[0] if isinstance(value, list) and value else value
            if pin in task_args and isinstance(first, dict) and first.get("plugin_id") == pid and first.get("task_id"):
                out[task_args[pin]] = str(first["task_id"])
            elif pin in only:
                raise ValueError(f"{row['label']} needs {what} straight from a {name} node.")
            elif spec.get("type") == "images":
                paths = [path_of(item) for item in (value if isinstance(value, list) else [value]) if path_of(item)]
                if not paths and spec.get("required"):
                    raise ValueError(f"Nothing in {what}: wire one in or pick it in the details.")
                if paths:
                    out[arg] = json.dumps([_need_file({"x": p}, "x", what) for p in paths[:4]])
            elif spec.get("type") in ("image", "mesh"):
                if path_of(value) or spec.get("required"):
                    out[arg] = _need_file(inputs, pin, what)
            elif spec.get("type") == "number":
                if value not in (None, ""):
                    out[arg] = _number(inputs, {}, pin, 0)
            elif spec.get("required"):
                out[arg] = _need_text(inputs, pin, what)
            elif value not in (None, "", []):
                out[arg] = value if isinstance(value, str) else json.dumps(value)
        return out

    out = {"id": row["id"], "label": row["label"], "plugin": name, "plugin_id": pid, "tool": row["tool"],
           "credits": int(row.get("credits") or 0), "args": args, "declared": True}
    for key in ("cost", "stage"):
        if row.get(key):
            out[key] = str(row[key])
    if row.get("paid") is True:
        out["paid"] = True
    if fields:
        out["config_fields"] = fields
    return out


def table(ntype: str) -> list[dict[str, Any]]:
    """The node's backends. Text to Image: every image tool a plugin turned on here
    declares (the account plugin's first, so its gateway is the default pick), plus the
    image node of every AI gateway plugin installed here. The other nodes: the built-in
    rows, then what the plugins turned on here add."""
    if ntype == "image.generate":
        rows = sorted((_declared(row) for row in plugin_image_generators()), key=lambda row: row["plugin_id"] != "account")
        rows.extend(_gateway(pid, node) for node, pid in gateway_image_nodes())
        return rows
    if ntype == "image.edit":
        # The same image tools when they take a reference picture (account first), then the built-in rows.
        editors = [row for row in plugin_image_generators() if row.get("image_arg")]
        rows = sorted((_declared(row) for row in editors), key=lambda row: row["plugin_id"] != "account")
        rows.extend(_gateway(pid, node, edit=True) for node, pid in gateway_image_nodes() if gateway_takes_image(node))
        return rows + list(BACKENDS["image.edit"]) + [_declared_media(row) for row in plugin_media_backends(ntype)]
    return list(BACKENDS.get(ntype) or []) + [_declared_media(row) for row in plugin_media_backends(ntype)]


# node type → backends, first = default (first that can run, when none is picked).
# Credits are the plugins' own estimates (the amount each tool's spend gate names).
BACKENDS: dict[str, list[dict[str, Any]]] = {
    "image.generate": [],  # what the plugins turned on here declare (table())
    "image.edit": [
        _meshy("meshy_image_to_image", "Meshy · Nano Banana", 5, lambda i, c: {**_image_and_prompt(i, c), "ai_model": "nano-banana"}),
    ],
    "image.remove_bg": [_studio("studio3d_remove_bg", "3D AI Studio", 5, _image, "studio3d")],
    "image.upscale": [_studio("studio3d_image_enhance", "3D AI Studio", 20, _image, "studio3d")],
    "mesh.generate": [
        _meshy("meshy_text_to_3d", "Meshy", 25, _prompt),
        _studio("studio3d_tripo", "Tripo v3", 60, _prompt),
        _studio("studio3d_tencent_rapid", "Hunyuan Rapid", 35, _prompt),
        _studio("studio3d_tencent_pro", "Hunyuan Pro", 80, _prompt),
        _studio("studio3d_tripo_p1", "Tripo P1", 100, _prompt),
    ],
    "mesh.from_image": [
        _meshy("meshy_image_to_3d", "Meshy", 25, _meshy_from_image),
        _studio("studio3d_trellis", "TRELLIS.2", 30, _image),
        _studio("studio3d_tripo", "Tripo v3", 60, _image),
        _studio("studio3d_tencent_rapid", "Hunyuan Rapid", 35, _image),
        _studio("studio3d_tencent_pro", "Hunyuan Pro", 80, _image),
    ],
    "mesh.multi_view": [_meshy("meshy_multi_image_to_3d", "Meshy", 25, _multi_view)],
    "mesh.remesh": [
        _meshy("meshy_remesh", "Meshy remesh", 5, _remesh),
        _studio("studio3d_optimize", "3D AI Studio optimize", 10, _studio_model, "studio3d_optimize"),
    ],
    "mesh.uv_unwrap": [_meshy("meshy_uv_unwrap", "Meshy", 5, lambda i, c: _model_source(i))],
    "mesh.convert": [
        _meshy("meshy_convert", "Meshy", 1, _convert_meshy),
        _studio("studio3d_convert", "3D AI Studio", 10, _convert_studio, "studio3d_convert"),
    ],
    "mesh.render": [_studio("studio3d_render", "3D AI Studio", 15, _studio_model, "studio3d")],
    "mesh.repair": [_studio("studio3d_repair", "3D AI Studio", 75, _studio_model, "studio3d")],
    "mesh.bake": [_studio("studio3d_bake_texture", "3D AI Studio", 5, _bake, "studio3d")],
    "mesh.retexture": [_meshy("meshy_retexture", "Meshy", 10, _retexture)],
    "mesh.rig": [_meshy("meshy_rig", "Meshy", 5, _rig, stage="rig")],
    "mesh.animate": [_meshy("meshy_animate", "Meshy", 3, _animate, stage="animate")],
}
# What each node's main output pin is called and what kind of file it carries.
OUTPUT: dict[str, tuple[str, str]] = {
    "image.generate": ("image", "image"),
    "image.edit": ("image", "image"),
    "image.remove_bg": ("image", "image"),
    "image.upscale": ("image", "image"),
    "mesh.generate": ("mesh", "mesh"),
    "mesh.from_image": ("mesh", "mesh"),
    "mesh.remesh": ("mesh", "mesh"),
    "mesh.retexture": ("mesh", "mesh"),
    "mesh.rig": ("mesh", "mesh"),
    "mesh.animate": ("mesh", "mesh"),
    "mesh.multi_view": ("mesh", "mesh"),
    "mesh.uv_unwrap": ("mesh", "mesh"),
    "mesh.convert": ("mesh", "mesh"),
    "mesh.render": ("image", "image"),
    "mesh.repair": ("mesh", "mesh"),
    "mesh.bake": ("mesh", "mesh"),
}


# --------------------------------------------------------------------------- tools


def tool_fn(name: str) -> Callable[..., Any] | None:
    """The function behind a registered tool, or None when its plugin is off."""
    try:
        from backend.server import mcp

        tool = mcp._tool_manager.get_tool(name)
    except Exception:
        return None
    return getattr(tool, "fn", None) if tool is not None else None


def node_fn(node_type: str) -> Callable[..., Any] | None:
    """A gateway plugin's image node handler, or None when that plugin is off."""
    try:
        from backend.automations.plugin import get_handler

        return get_handler(node_type)
    except Exception:
        return None


def _has_key(provider: str) -> bool:
    """A key the gateway can run on: the plain saved key, or a key account's. Keys added
    since accounts are key accounts with no plain key: reading only that one called every
    such gateway's picture maker "not set up" (Nov 11 2026: Google, two keys saved, was
    "unavailable" to ducky_generate_image while its plugin made pictures)."""
    try:
        from backend.agent.secrets import get_key

        if (get_key(provider) or "").strip():
            return True
    except Exception:
        pass
    try:
        from backend.agent import accounts

        return bool((accounts.account_key(provider, accounts.pick_account(provider)) or "").strip())
    except Exception:
        return False


def is_ready(row: dict[str, Any]) -> bool:
    """The plugin is installed, on and loaded (and a gateway has its key)."""
    if row.get("node"):
        return node_fn(row["node"]) is not None and _has_key(str(row.get("key") or ""))
    return tool_fn(row["tool"]) is not None


def _manifest_label(plugin_id: str) -> str:
    try:
        from backend.uefn_plugins.store import load_plugin_manifest

        manifest = load_plugin_manifest(plugin_id) or {} if plugin_id else {}
    except Exception:
        manifest = {}
    return str(manifest.get("label") or manifest.get("name") or "")


def plugin_label(row: dict[str, Any]) -> str:
    """The installed plugin's own name for itself, else the name the table uses."""
    return _manifest_label(str(row.get("plugin_id") or "")) or row["plugin"]


def _missing(row: dict[str, Any]) -> str:
    """What stops this backend: "install", "enable", "key", or "" when nothing known."""
    pid = str(row.get("plugin_id") or "")
    try:
        from backend.uefn_plugins.plugin_host.lifecycle import is_plugin_enabled
        from backend.uefn_plugins.store import is_plugin_installed

        if pid and not is_plugin_installed(pid):
            return "install"
        if pid and not is_plugin_enabled(pid):
            return "enable"
    except Exception:
        pass
    if row.get("node") and not _has_key(str(row.get("key") or "")):
        return "key"
    return ""


def why_not(row: dict[str, Any], label: str = "") -> str:
    """What to do so this backend can run: install, turn on, or add the key."""
    name = label or row["plugin"]
    return {
        "install": f"Install the {name} plugin from the Store.",
        "enable": f"Turn on the {name} plugin in Plugins.",
        "key": f"Add your {name} API key in Settings.",
    }.get(_missing(row), f"Turn on the {name} plugin in the Store and add its API key.")


def setup_for(row: dict[str, Any], label: str = "") -> dict[str, str] | None:
    """Where to fix it, for the details' button and its Show me: the plugin's Store page
    (install / turn on) or the gateway's API key in Settings > LLMs."""
    name = label or row["plugin"]
    pid = str(row.get("plugin_id") or "")
    missing = _missing(row)
    if missing in ("install", "enable") and pid:
        verb = "Get" if missing == "install" else "Turn on"
        return {"kind": missing, "route": "settings.store", "item": pid, "label": f"{verb} {name}"}
    if missing == "key":
        return {"kind": "key", "route": "settings.llms", "item": str(row.get("key") or pid),
                "label": f"Add your {name} API key"}
    return None


def cost_text(row: dict[str, Any]) -> str:
    if row.get("cost"):
        return str(row["cost"])  # the plugin's own words
    return "Your own API key" if row.get("node") else f"~{row['credits']} credits"


def backends_for(ntype: str) -> list[dict[str, Any]]:
    """The node's backends for its details dropdown: who makes it (the installed plugin's
    name), what it costs, and whether it can run here (if not, why). Image gateway
    controls come from the plugin's direct image handler."""
    out: list[dict[str, Any]] = []
    rows = table(ntype)
    first = _default_row(ntype, rows) if rows else None  # what runs with nothing picked
    for row in rows:
        ready = is_ready(row)
        label = plugin_label(row)
        setup = None if ready else setup_for(row, label)
        out.append({
            "id": row["id"], "label": row["label"], "plugin": label, "plugin_id": str(row.get("plugin_id") or ""),
            "credits": row["credits"], "cost": cost_text(row),
            "available": ready, **({} if ready else {"reason": why_not(row, label)}),
            **({"setup": setup} if setup else {}),
            **({"config_fields": row["config_fields"], "model": row["model"], "own_key": True} if row.get("node")
               else {"config_fields": row["config_fields"]} if row.get("config_fields") else {}),
            **({"paid": True} if row.get("paid") is True else {}),
            **({"default": True} if row is first else {}),
        })
    if ntype in _AUTO_NODES and out:
        what = "by body: humanoid to Meshy, animals to Tripo" if ntype == "mesh.rig" else "the plugin that rigged it"
        out.insert(0, {"id": AUTO, "label": f"Auto ({what})", "plugin": "Ducky", "plugin_id": "", "credits": 0,
                       "cost": "What the picked backend costs", "available": any(row["available"] for row in out)})
    return out


_DEFAULT_SETTING = {"image": "default_image_provider", "mesh": "default_mesh_provider"}


def default_provider(ntype: str) -> str:
    """The plugin the person picked to make pictures or 3D models (welcome setup, Settings > LLMs)."""
    key = _DEFAULT_SETTING.get(ntype.split(".", 1)[0])
    if not key:
        return ""
    try:
        from frontend.settings import PanelSettings

        return str(getattr(PanelSettings.load(), key, "") or "").strip()
    except Exception:
        return ""


def _default_row(ntype: str, rows: list[dict[str, Any]]) -> dict[str, Any]:
    mine = default_provider(ntype)
    preferred = next((row for row in rows if mine and row.get("plugin_id") == mine and is_ready(row)), None)
    return preferred or next((row for row in rows if is_ready(row)), rows[0])


class MakerChoice(ValueError):
    """The person picks the maker: an answer to ask them with, not a failure."""


def which_maker(ntype: str, rows: list[dict[str, Any]]) -> str:
    """An agent's answer when it named no maker and more than one can make it here: each
    one's id, maker and cost, so it asks the person which. Nothing was made or charged."""
    mine = default_provider(ntype)
    lines = "\n".join(
        f'- backend="{row["id"]}": {row["label"]} ({plugin_label(row)}, {cost_text(row)})'
        + (", their default in Settings > LLMs" if mine and row.get("plugin_id") == mine else "")
        + ("; billed, so picking it is their yes: add confirm_spend=true"
           if not row.get("node") and (int(row.get("credits") or 0) > 0 or row.get("paid") is True) else "")
        for row in rows)
    return ("Nothing was made: more than one picture maker can make this here. Ask the person which one "
            "(ducky_ask_user, one option per maker with its cost), then call again with its backend:\n"
            f"{lines}\nUse the one they pick only for the pictures of this request; their next "
            "request for pictures asks again.")


def pick_backend(ntype: str, wanted: Any, *, ask: bool = False) -> dict[str, Any]:
    """The picked backend; with none picked, the person's default maker when it can run
    here, else the first one that can. ``ask`` (an agent's picture: the person picks the
    maker whenever there is a choice): naming none, or a plugin with more than one that can
    run, while more than one can, raises :class:`MakerChoice` with :func:`which_maker`."""
    rows = table(ntype)
    if ntype == "image.generate" and wanted == "agent":
        raise ValueError("Choose a direct image backend in this node's details. The saved agent backend cannot generate images directly.")
    if not rows:
        if ntype == "image.generate":
            raise ValueError("No direct image backend is installed. Turn on an image-capable gateway or image plugin from the Store.")
        raise ValueError(f"No backends for {ntype}.")
    want = str(wanted or "").strip()
    # A plugin's own id ("openai") names its backend too: its only one, else its only ready one
    # (OpenAI: the API-key image node and Codex on the ChatGPT sign-in).
    picked = next((row for row in rows if row["id"] == want), None)
    by_plugin = [row for row in rows if want and row.get("plugin_id") == want]
    ready = [row for row in by_plugin if is_ready(row)]
    if ask and picked is None and len(ready) > 1:
        raise MakerChoice(which_maker(ntype, ready))
    if picked is None and (len(by_plugin) == 1 or len(ready) == 1):
        picked = by_plugin[0] if len(by_plugin) == 1 else ready[0]
    if picked is not None:
        return picked
    if ntype == "image.generate" and wanted:
        here = "; ".join(f"{row['id']} ({plugin_label(row)}, {cost_text(row)}"
                         f"{'' if is_ready(row) else ', not set up'})" for row in rows)
        raise ValueError(f"Image backend {wanted} is unavailable. Image backends here: {here}. "
                         "Choose a direct image backend in this node's details.")
    can = [row for row in rows if is_ready(row)] if ask else []
    if len(can) > 1:
        raise MakerChoice(which_maker(ntype, can))
    return _default_row(ntype, rows)


AUTO = "auto"
_AUTO_NODES = ("mesh.rig", "mesh.animate")


def _plugin_row(rows: list[dict[str, Any]], plugin: str) -> dict[str, Any] | None:
    return next((row for row in rows if plugin in str(row.get("plugin_id") or "") and is_ready(row)), None)


def auto_backend(ntype: str, inputs: dict[str, Any], cfg: dict[str, Any]) -> dict[str, Any]:
    """Backend auto. Rig: a humanoid goes to Meshy when it is on, else Tripo; any other
    body (a quadruped, an animal) to Tripo, since Meshy rigs humanoids only. Animate: the
    plugin that rigged the model."""
    rows = table(ntype)
    if ntype == "mesh.animate":
        mesh = inputs.get("mesh")
        mesh = mesh[0] if isinstance(mesh, list) and mesh else mesh
        made = mesh if isinstance(mesh, dict) else {}
        plugin = str(made.get("plugin_id") or ("meshy" if str(made.get("backend") or "").startswith("meshy") else ""))
        return (_plugin_row(rows, plugin) if plugin else None) or pick_backend(ntype, "")
    body = str(inputs.get("body") or cfg.get("body") or "humanoid").strip().lower()
    if body in ("humanoid", "human", "biped"):
        picked = _plugin_row(rows, "meshy") or _plugin_row(rows, "tripo")
    else:
        picked = _plugin_row(rows, "tripo")
        if picked is None:
            raise ValueError(f"Rig: a {body} body needs the Tripo plugin (Meshy rigs humanoids only). Turn Tripo on in the Store.")
    return picked or pick_backend(ntype, "")


def _parse(raw: Any) -> dict[str, Any]:
    """A plugin tool's answer: JSON text, or text starting with "Error"."""
    if isinstance(raw, dict):
        return raw
    text = str(raw or "").strip()
    if text.lower().startswith("error"):
        raise RuntimeError(text.split(":", 1)[1].strip() if ":" in text[:12] else text)
    try:
        data = json.loads(text)
    except ValueError as exc:
        raise RuntimeError(text[:300] or "The tool sent nothing back.") from exc
    if not isinstance(data, dict):
        raise RuntimeError("The tool sent back something unexpected.")
    return data


def _main_file(paths: list[str], kind: str) -> str:
    for ext in _PREFERRED.get(kind, ()):
        for path in paths:
            if path.lower().endswith(ext):
                return path
    same = [path for path in paths if kind_of(path) == kind]
    return (same or paths)[0]


def _remote(data: dict[str, Any], kind: str) -> str:
    """The generator's own link to the main file (Meshy edits take it as model_url)."""
    if kind == "mesh":
        urls = data.get("model_urls") if isinstance(data.get("model_urls"), dict) else {}
        for fmt in ("glb", "fbx", "obj"):
            if str(urls.get(fmt) or "").startswith("https://"):
                return str(urls[fmt])
        if str(data.get("model_url") or "").startswith("https://"):
            return str(data["model_url"])
    for item in data.get("results") or []:
        url = item.get("asset") if isinstance(item, dict) else None
        if isinstance(url, str) and url.startswith("https://") and kind_of(url.split("?")[0], "") == kind:
            return url
    return ""


def run_media(ntype: str, cfg: dict[str, Any], inputs: dict[str, Any], folder: Path) -> dict[str, Any]:
    """Run one image / 3D node on the backend picked in its details. With "Try the
    next backend if it fails" on, a failure moves on to the next one that is set up."""
    first = auto_backend(ntype, inputs, cfg) if cfg.get("backend") == AUTO else pick_backend(ntype, cfg.get("backend"))
    if ntype == "mesh.animate":
        return _run_animations(first, cfg, inputs, folder)
    if cfg.get("fallback") is not True:
        return _run_once(ntype, first, cfg, inputs, folder)
    order = [first] + [row for row in table(ntype) if row["id"] != first["id"]]
    errors: list[str] = []
    for backend in order:
        if backend is not first and not is_ready(backend):
            continue
        step = _run_once(ntype, backend, cfg, inputs, folder)
        if step.get("ok"):
            if errors:
                step["result"] = {**step.get("result", {}), "fell_back_after": errors}
            return step
        if step.get("gate"):  # spend switch off or nothing wired: another backend won't help
            return step
        errors.append(str(step.get("error") or "failed"))
    return {"ok": False, "error": "Every backend failed: " + " · ".join(errors)}


def action_names(inputs: dict[str, Any], cfg: dict[str, Any]) -> list[str]:
    """A plugin backend's animations by name: 'idle, walk run' or a list (at most 10)."""
    raw = inputs.get("actions")
    if raw in (None, "", []):
        raw = cfg.get("actions")
    items = raw if isinstance(raw, list) else str(raw or "").replace(",", " ").split()
    out = [str(item).strip() for item in items if str(item).strip()]
    if not out:
        raise ValueError("Set the animations in the details (names from the backend's library, like idle, walk, run).")
    if len(out) > 10:
        raise ValueError("Ten animations at most per node.")
    return list(dict.fromkeys(out))


def _run_animations(backend: dict[str, Any], cfg: dict[str, Any], inputs: dict[str, Any], folder: Path) -> dict[str, Any]:
    try:
        actions: list[Any] = action_names(inputs, cfg) if backend.get("declared") else action_ids(inputs, cfg)
    except ValueError as exc:
        return {"ok": False, "error": str(exc), "gate": True}
    meshes: list[dict[str, Any]] = []
    files: list[dict[str, Any]] = []
    for n, action in enumerate(actions):
        one = action if backend.get("declared") else [action]
        where = folder / f"{n + 1}-{''.join(c if c.isalnum() or c in '-_' else '_' for c in str(action))[:40]}"
        step = _run_once("mesh.animate", backend, cfg, {**inputs, "actions": one}, where, credits_for=len(actions))
        if not step.get("ok"):
            return step if not meshes else {**step, "error": f"Animation {action}: {step.get('error')}"}
        meshes.append(step["outputs"]["mesh"])
        files.extend(step["outputs"]["files"])
    return {"ok": True, "outputs": {"mesh": meshes[0], "meshes": meshes, "files": files},
            "result": {"backend": backend["label"], "animations": actions, "credits": int(backend["credits"]) * len(actions)}}


def _run_gateway(ntype: str, backend: dict[str, Any], cfg: dict[str, Any], inputs: dict[str, Any], folder: Path) -> dict[str, Any]:
    """Run a gateway plugin's own image node and keep the picture with this run."""
    handler = node_fn(backend["node"])
    if handler is None or not _has_key(str(backend.get("key") or "")):
        return {"ok": False, "error": f"{backend['label']}: {why_not(backend, plugin_label(backend))}"}
    try:
        args = backend["args"](inputs, cfg)
    except (ValueError, OSError) as exc:
        return {"ok": False, "gate": True, "error": str(exc)}
    try:
        settings = (cfg.get("gateway_config") or {}).get(backend["id"], {})
        allowed = {field["id"] for field in backend["config_fields"]}
        settings = {key: value for key, value in settings.items() if key in allowed and value not in (None, "")}
        picture = {"image": args["image"]} if args.get("image") else {}
        data = handler({"config": {"model": backend["model"], **settings, "prompt": args["prompt"], **picture}, "payload": {}})
    except Exception as exc:  # noqa: BLE001 - a plugin's failure is this node's error
        return {"ok": False, "error": f"{backend['label']}: {exc}"}
    if not isinstance(data, dict) or not data.get("ok"):
        reason = data.get("error") if isinstance(data, dict) else ""
        return {"ok": False, "error": f"{backend['label']} failed: {reason or 'no picture came back'}"}
    made = str(data.get("path") or next((f.get("path") for f in data.get("files") or [] if isinstance(f, dict)), "") or "")
    if not made or not Path(made).is_file():
        return {"ok": False, "error": f"{backend['label']} finished but sent no picture back."}
    folder.mkdir(parents=True, exist_ok=True)
    kept = str(shutil.copy2(made, folder / Path(made).name))
    pin, kind = OUTPUT[ntype]
    ref = {**file_ref(kept, kind), "provider": backend["plugin"], "backend": backend["id"]}
    return {
        "ok": True,
        "outputs": {pin: with_url(ref), "files": [with_url(file_ref(kept, kind))]},
        "result": {"backend": backend["label"], "credits": 0, "billed_to": f"{backend['plugin']} API key", "files": [kept]},
    }


def _run_once(ntype: str, backend: dict[str, Any], cfg: dict[str, Any], inputs: dict[str, Any], folder: Path, *, credits_for: int = 1) -> dict[str, Any]:
    credits = int(backend.get("credits") or 0)
    if backend.get("node"):
        if cfg.get("spend") is not True:
            return {"ok": False, "gate": True, "error": f"{backend['label']} is billed to your {backend['plugin']} API key. Turn on Spend credits in this node's details to let it run."}
        return _run_gateway(ntype, backend, cfg, inputs, folder)
    paid = credits > 0 or backend.get("paid") is True
    if paid and cfg.get("spend") is not True:
        price = backend.get("cost") or f"about {credits * credits_for} credits"
        return {"ok": False, "gate": True, "error": f"{backend['label']} costs {price} a run. Turn on Spend credits in this node's details to let it run."}
    fn = tool_fn(backend["tool"])
    if fn is None:
        return {"ok": False, "error": f"{backend['label']} needs the {backend['plugin']} plugin: turn it on in the Store and add its API key."}
    try:
        args = backend["args"](inputs, cfg)
    except (ValueError, OSError) as exc:
        return {"ok": False, "gate": True, "error": str(exc)}
    args.update({"wait": True, "output_dir": str(folder), **({"confirm_spend": True} if paid else {})})
    try:
        data = _parse(fn(**args))
    except RuntimeError as exc:
        return {"ok": False, "error": f"{backend['label']}: {exc}"}
    if data.get("failed") or str(data.get("status") or "").upper() in ("FAILED", "CANCELED", "CANCELLED"):
        reason = data.get("failure_reason") or data.get("error") or data.get("status")
        return {"ok": False, "error": f"{backend['label']} failed: {reason}"}
    paths = [str(p) for p in data.get("downloaded") or [] if p]
    pin, kind = OUTPUT[ntype]
    if not paths:
        return {"ok": False, "error": f"{backend['label']} finished but sent no files back."}
    wanted = str(cfg.get("format") or "").lower() if ntype == "mesh.convert" else ""
    main = next((path for path in paths if wanted and path.lower().endswith("." + wanted)), "") or _main_file(paths, kind)
    ref: dict[str, Any] = {**file_ref(main, kind), "provider": backend["plugin"], "backend": backend["id"]}
    if backend.get("declared"):  # the plugin's next step takes its own task instead of the file
        ref["plugin_id"] = backend["plugin_id"]
    if data.get("task_id"):
        ref["task_id"] = str(data["task_id"])
    if backend.get("stage"):
        ref["stage"] = backend["stage"]
    remote = _remote(data, kind)
    if remote:
        ref["remote"] = remote
    files = [with_url({**file_ref(path, kind_of(path)), **({"task_id": ref.get("task_id")} if ref.get("task_id") else {})}) for path in paths]
    return {
        "ok": True,
        "outputs": {pin: with_url(ref), "files": files},
        "result": {"backend": backend["label"], "credits": credits, **({"cost": backend["cost"]} if backend.get("cost") else {}),
                   "files": [f["path"] for f in files]},
    }


# --------------------------------------------------------------------------- send on


def _no_importer(path: str) -> str:
    """Why UEFN can't import this kind of file; empty when it may (`import_check.rs: no_importer`)."""
    name, ext = Path(path).name, Path(path).suffix.lower()
    if ext == ".blend":
        return f"UEFN can't read Blender files. Export {name} as FBX or GLB first."
    if ext in (".zip", ".rar", ".7z", ".tar", ".gz"):
        return f"{name} is an archive. Unpack it and import the file inside."
    if ext in (".stl", ".ply", ".dae", ".3ds", ".max", ".c4d", ".lwo", ".ma", ".mb"):
        return f"UEFN can't import {ext} files. Turn {name} into FBX or GLB first."
    if ext in (".exe", ".dll", ".html", ".htm"):
        return f"{name} is no model, picture or sound."
    return ""


def send_to_uefn(cfg: dict[str, Any], inputs: dict[str, Any]) -> dict[str, Any]:
    """Import files into the open UEFN project's Content Browser (needs UEFN running).
    A list (every animation, every picture) imports each one."""
    raw = inputs.get("file")
    items = [item for item in (raw if isinstance(raw, list) else [raw]) if path_of(item)]
    if not items:
        return {"ok": False, "error": "Nothing in File: wire a model, picture or sound in."}
    fn = tool_fn("import_asset")
    if fn is None:
        return {"ok": False, "error": "UEFN tools are off: turn on the UEFN plugin."}
    folder = str(inputs.get("folder") or cfg.get("folder") or "").strip() or "Ducky"
    assets: list[str] = []
    paths = [path_of(item) for item in items[:50]]
    for path in paths:  # all of them first: a list is never left half imported
        if path.lower().startswith(("http://", "https://", "data:")):
            return {"ok": False, "error": "Send to UEFN takes files on this PC; wire a generator's file or pick one."}
        if not Path(path).is_file():
            return {"ok": False, "error": f"{Path(path).name} isn't on this PC any more."}
        why = _no_importer(path)
        if why:
            return {"ok": False, "error": why}
    for path in paths:
        try:
            data = _parse(fn(source_file=path, destination_path=folder, replace_existing=cfg.get("replace") is not False))
        except RuntimeError as exc:
            return {"ok": False, "error": f"UEFN didn't take {Path(path).name}: {exc}"}
        if data.get("ok") is False or data.get("error"):
            return {"ok": False, "error": f"UEFN didn't take {Path(path).name}: {data.get('error') or data}"}
        body = data.get("result") if isinstance(data.get("result"), dict) else data
        imported = [str(entry) for entry in body.get("imported") or [] if entry]
        if "imported" in body and not imported:
            return {"ok": False, "error": f"UEFN imported nothing from {Path(path).name}; check its format."}
        where = str(body.get("destination_path") or folder)
        assets.extend(imported or [f"{where}/{Path(path).stem}"])
    return {"ok": True, "outputs": {"asset": assets[0], "assets": assets}, "result": {"imported": assets, "folder": folder}}


_IMPORT_CODE = """
import bpy
SRC = {src!r}
ext = SRC.lower().rsplit(".", 1)[-1]
old = set(bpy.data.objects)
if ext in ("glb", "gltf"):
    bpy.ops.import_scene.gltf(filepath=SRC)
elif ext == "fbx":
    bpy.ops.import_scene.fbx(filepath=SRC)
elif ext == "obj":
    bpy.ops.wm.obj_import(filepath=SRC)
elif ext == "stl":
    bpy.ops.wm.stl_import(filepath=SRC)
else:
    raise ValueError("Blender opens GLB, FBX, OBJ or STL here")
result = {{"objects": [o.name for o in bpy.data.objects if o not in old]}}
"""


def open_in_blender(_cfg: dict[str, Any], inputs: dict[str, Any]) -> dict[str, Any]:
    """Import a model into the Blender that is open (Blender plugin + its MCP add-on)."""
    try:
        path = _need_file(inputs, "mesh", "3D model")
    except ValueError as exc:
        return {"ok": False, "error": str(exc)}
    try:
        result = _blender(_IMPORT_CODE.format(src=path))
    except RuntimeError as exc:
        return {"ok": False, "error": f"Blender: {exc}"}
    return {"ok": True, "outputs": {"mesh": inputs.get("mesh")}, "result": result}


_RENDER_CODE = """
import bpy, math
from mathutils import Vector
SRC = {src!r}
OUT = {out!r}
W, H = {width}, {height}
before_scene = bpy.context.window_manager.windows[0].scene if bpy.context.window_manager.windows else bpy.context.scene
scene = bpy.data.scenes.new("Ducky render")
win = bpy.context.window_manager.windows[0] if bpy.context.window_manager.windows else None
if win:
    win.scene = scene
old = set(bpy.data.objects)
ext = SRC.lower().rsplit(".", 1)[-1]
if ext in ("glb", "gltf"):
    bpy.ops.import_scene.gltf(filepath=SRC)
elif ext == "fbx":
    bpy.ops.import_scene.fbx(filepath=SRC)
elif ext == "obj":
    bpy.ops.wm.obj_import(filepath=SRC)
else:
    raise ValueError("Blender render takes GLB, FBX or OBJ")
made = [o for o in bpy.data.objects if o not in old]
for o in made:
    if o.name not in scene.collection.all_objects:
        scene.collection.objects.link(o)
pts = [o.matrix_world @ Vector(c) for o in made if o.type == "MESH" for c in o.bound_box]
lo = Vector((min(p.x for p in pts), min(p.y for p in pts), min(p.z for p in pts)))
hi = Vector((max(p.x for p in pts), max(p.y for p in pts), max(p.z for p in pts)))
center, radius = (lo + hi) / 2, max((hi - lo).length / 2, 0.01)
cam = bpy.data.objects.new("Ducky camera", bpy.data.cameras.new("Ducky camera"))
scene.collection.objects.link(cam)
cam.location = center + Vector((1.0, -1.4, 0.8)).normalized() * radius * 3.2
cam.rotation_euler = (center - cam.location).to_track_quat("-Z", "Y").to_euler()
scene.camera = cam
sun = bpy.data.objects.new("Ducky light", bpy.data.lights.new("Ducky light", "SUN"))
sun.rotation_euler = (math.radians(50), 0, math.radians(30))
scene.collection.objects.link(sun)
world = bpy.data.worlds.new("Ducky world")
world.color = (0.05, 0.05, 0.05)
scene.world = world
for engine in ("BLENDER_EEVEE_NEXT", "BLENDER_EEVEE", "CYCLES"):
    try:
        scene.render.engine = engine
        break
    except TypeError:
        continue
note = ""
if scene.render.engine == "CYCLES" and scene.cycles.use_denoising:
    import _cycles
    if not getattr(_cycles, "with_openimagedenoise", True):  # ponytail: no OptiX fallback; add when a GPU box needs it
        scene.cycles.use_denoising = False  # distro Blender builds (Ubuntu apt) ship without OIDN
        note = "This Blender has no OpenImageDenoise, so the render is not denoised."
scene.render.resolution_x, scene.render.resolution_y = W, H
scene.render.film_transparent = {transparent}
scene.render.image_settings.file_format = "PNG"
scene.render.filepath = OUT
bpy.ops.render.render(write_still=True, scene=scene.name)
for o in made + [cam, sun]:
    bpy.data.objects.remove(o, do_unlink=True)
if win:
    win.scene = before_scene
bpy.data.scenes.remove(scene)
result = {{"image": OUT, "objects": len(made), "note": note}}
"""

_EXPORT_CODE = """
import bpy
OUT = {out!r}
bpy.ops.export_scene.gltf(filepath=OUT, export_format="GLB", use_selection={selected})
result = {{"mesh": OUT}}
"""


def _blender(code: str) -> dict[str, Any]:
    fn = tool_fn("blender_execute_blender_code")
    if fn is None:
        raise RuntimeError("Turn on the Blender plugin and open Blender with its MCP add-on.")
    data = _parse(fn(code=code))
    if data.get("ok") is False or data.get("error"):
        raise RuntimeError(str(data.get("error") or data.get("stderr") or "Blender didn't run it."))
    return data.get("result") if isinstance(data.get("result"), dict) else {}


def blender_render(cfg: dict[str, Any], inputs: dict[str, Any], folder: Path) -> dict[str, Any]:
    """Render a model in the running Blender (its own temporary scene) to a PNG."""
    try:
        path = _need_file(inputs, "mesh", "3D model")
    except ValueError as exc:
        return {"ok": False, "error": str(exc)}
    folder.mkdir(parents=True, exist_ok=True)
    out = str(folder / "render.png")
    size = int(_number(inputs, cfg, "size", 1024))
    code = _RENDER_CODE.format(src=path, out=out, width=size, height=size, transparent=cfg.get("transparent") is not False)
    try:
        done = _blender(code)
    except RuntimeError as exc:
        return {"ok": False, "error": f"Blender: {exc}"}
    if not Path(out).is_file():
        return {"ok": False, "error": "Blender finished but wrote no picture."}
    step: dict[str, Any] = {"ok": True, "outputs": {"image": with_url(file_ref(out, "image"))}}
    if done.get("note"):
        step["note"] = done["note"]
    return step


def blender_export(cfg: dict[str, Any], _inputs: dict[str, Any], folder: Path) -> dict[str, Any]:
    """Save what is open in Blender (or just the selection) as a GLB for other 3D nodes."""
    folder.mkdir(parents=True, exist_ok=True)
    out = str(folder / "scene.glb")
    try:
        _blender(_EXPORT_CODE.format(out=out, selected=cfg.get("selected") is True))
    except RuntimeError as exc:
        return {"ok": False, "error": f"Blender: {exc}"}
    if not Path(out).is_file():
        return {"ok": False, "error": "Blender finished but wrote no GLB."}
    return {"ok": True, "outputs": {"mesh": with_url(file_ref(out, "mesh"))}}


def refs_with_urls(value: Any, depth: int = 0) -> Any:
    """Every file ref inside a value gets a fresh link (run outputs, saved picks)."""
    if depth > 4:
        return value
    if is_file_ref(value):
        return with_url(value)
    if isinstance(value, list):
        return [refs_with_urls(item, depth + 1) for item in value]
    if isinstance(value, dict):
        return {key: refs_with_urls(item, depth + 1) for key, item in value.items()}
    return value


def refresh_links(wf: dict[str, Any]) -> dict[str, Any]:
    """Links for every file a workflow shows: picked files and what its runs made."""
    for node in (wf.get("graph") or {}).get("nodes") or []:
        cfg = node.get("config") if isinstance(node, dict) else None
        if isinstance(cfg, dict):
            for key in ("value", "inputs"):
                if key in cfg:
                    cfg[key] = refs_with_urls(cfg[key])
    for run in wf.get("runs") or []:
        if isinstance(run, dict) and isinstance(run.get("node_outputs"), dict):
            run["node_outputs"] = refs_with_urls(run["node_outputs"])
    return wf
