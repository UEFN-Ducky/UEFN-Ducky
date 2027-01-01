"""What the plugin host needs of the panels' web pages: the rows it reads while it loads a
plugin, the scripts every panel page starts with, and the page policy the plugin check knows.
The files themselves are served by the Rust backend (``files/serve.rs``)."""

from __future__ import annotations

import re

from backend.uefn_plugins.plugin_host.ui_panels import merge_ui_panels, sanitize_entry  # noqa: F401

# Opaque plugin iframes (Origin null) cannot CORS-post CF RUM. Do not allow
# static.cloudflareinsights.com — that stops the injected beacon from running.
# No outside code: a plugin ships every library it uses inside its package (ui/vendor/),
# so a panel works offline and never runs code that changed after it was published.
PLUGIN_UI_HTML_CSP = (
    "default-src 'self'; "
    "script-src 'self' 'unsafe-inline' 'unsafe-eval'; "
    "style-src 'self' 'unsafe-inline'; "
    "img-src 'self' data: blob: https:; "
    "connect-src 'self' data: blob:; "
    # https media like https images: shared-data players (short presigned storage links).
    "font-src 'self' data:; media-src 'self' data: blob: https:; "
    "object-src 'none'; base-uri 'self'"
)

_HTML_HEAD_RE = re.compile(rb"<head\b[^>]*>|<html\b[^>]*>|<!doctype\b[^>]*>", re.IGNORECASE)


def with_panel_error_script(html: bytes) -> bytes:
    """``html`` with the app's scrollbars (``ui_kit.PANEL_SCROLLBAR_STYLE``), the panel error
    reporter (``ui_kit.PANEL_ERROR_SCRIPT``) and the live pointers and names
    (``ui_kit.LIVE_PRESENCE_SCRIPT``) first: right after ``<head>`` (else ``<html>``, else the
    doctype, so the page never drops into quirks mode), before any of the plugin's own styles
    and scripts."""
    from backend.uefn_plugins.ui_kit import LIVE_PRESENCE_SCRIPT, PANEL_ERROR_SCRIPT, PANEL_SCROLLBAR_STYLE

    found: dict[bytes, re.Match[bytes]] = {}
    for m in _HTML_HEAD_RE.finditer(html[:8192]):
        found.setdefault(m.group(0)[:5].lower(), m)
    at = next((found[tag] for tag in (b"<head", b"<html", b"<!doc") if tag in found), None)
    cut = at.end() if at is not None else 0
    return html[:cut] + (PANEL_SCROLLBAR_STYLE + PANEL_ERROR_SCRIPT + LIVE_PRESENCE_SCRIPT).encode("utf-8") + html[cut:]
