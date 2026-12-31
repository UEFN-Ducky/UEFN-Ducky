"""Loopback media URLs for in-panel image/model tabs (no base64 in JSON). Ducky-Backend serves them."""

from __future__ import annotations

from urllib.parse import quote

from frontend.ui_web.panel_bind import panel_port


def build_project_media_url(encoded_path: str) -> str:
    from frontend.ui_web.media_sign import signed_path

    token = quote(encoded_path, safe="")
    return f"http://127.0.0.1:{panel_port()}{signed_path('project-media', token, token)}"


def _split_encoded_path(encoded_path: str) -> tuple[str, str]:
    """Return (encoded_parent_dir, filename) for Content / abs: / ext: paths."""
    norm = (encoded_path or "").strip().replace("\\", "/")
    lower = norm.lower()
    if lower.startswith("ext:") or lower.startswith("abs:"):
        prefix = norm[:4]
        rest = norm[4:]
        slash = rest.rfind("/")
        if slash < 0:
            raise ValueError("Model path has no directory")
        return f"{prefix}{rest[:slash]}", rest[slash + 1 :]
    slash = norm.rfind("/")
    if slash < 0:
        raise ValueError("Model path has no directory")
    return norm[:slash], norm[slash + 1 :]


def build_model_media_urls(encoded_path: str) -> dict[str, str]:
    """URLs for Three.js: file URL + directory base for relative resource loads."""
    encoded_dir, filename = _split_encoded_path(encoded_path)
    dir_token = quote(encoded_dir, safe="")
    name_token = quote(filename, safe="")
    from frontend.ui_web.media_sign import signed_path

    # Signed for the folder: the model loads the textures beside it by relative URL.
    base = f"http://127.0.0.1:{panel_port()}{signed_path('model-files', dir_token, dir_token + '/')}"
    return {
        "media_url": f"{base}{name_token}",
        "media_base_url": base,
        "media_filename": filename,
    }
