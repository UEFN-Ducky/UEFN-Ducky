"""Signed media links: the UI port's ``server::media_signature``.

The macOS and Linux window can't send the local secret header with an ``<img>``,
``<video>`` or iframe, so a media link carries ``/<route>/~<sig>/<rest>``: the first 32 hex
characters of HMAC-SHA256(secret, ``ducky-media:<route>/<scope>``). ``scope`` is the URL
text the server reads (already quoted): ``rest`` for one file, the folder token for
``model-files``. The server checks it and strips it. The Rust backend signs the same way
(``sources::known::signed_path``), the page with ``mediaToken``.
"""

from __future__ import annotations

import hashlib
import hmac


def media_signature(secret: str, route: str, scope: str) -> str:
    mac = hmac.new(secret.encode(), f"ducky-media:{route}/{scope}".encode(), hashlib.sha256)
    return mac.hexdigest()[:32]


def signed_path(route: str, scope: str, rest: str) -> str:
    """``/<route>/~<sig>/<rest>``, or ``/<route>/<rest>`` before the launcher wrote a secret."""
    from backend.uefn_plugins.plugin_host.events import SECRET_HEADER, local_secret_headers

    secret = local_secret_headers().get(SECRET_HEADER, "")
    if not secret:
        return f"/{route}/{rest}"
    return f"/{route}/~{media_signature(secret, route, scope)}/{rest}"
