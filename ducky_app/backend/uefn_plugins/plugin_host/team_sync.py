"""Team sync's background rounds run in the shared plugin host, where Ducky Account's engine
is loaded: the host asks for them as it starts (the old window's ``BACKGROUND_STARTERS``
``sync_scheduler.start``) and again when someone signs in, and sends what still waits when
the app closes (``shutdown._flush_space_sync``, the ``team_sync_flush`` op).

``sync_scheduler.start`` is safe before the engine is here: it remembers the ask and
``team_engine.engine_arrived`` starts the rounds once the provider registers. Signed out
there is no team to sync, so nothing is asked.
"""

from __future__ import annotations

import logging
import threading
from typing import Any

_log = logging.getLogger(__name__)

# The flush never holds the close longer than the old app's (5 s).
FLUSH_MAX_S = 5.0

# Only the shared host runs the rounds: an isolated plugin's host has no Ducky Account.
_STATE: dict[str, Any] = {"runs_sync": False, "thread": None}


def signed_in() -> bool:
    from backend.uefn_plugins import scopes

    try:
        return scopes.account_id() != scopes.LOCAL
    except Exception:  # noqa: BLE001 — no account read is no account
        return False


def start_if_signed_in() -> bool:
    """Ask for the rounds when an account is signed in. Never raises."""
    if not signed_in():
        return False
    try:
        from backend.uefn_plugins import sync_scheduler

        sync_scheduler.start()
    except Exception:  # noqa: BLE001 — the next sign-in asks again
        _log.warning("team sync did not start", exc_info=True)
        return False
    return True


def start_soon() -> None:
    """``sidecar.main`` of the shared host: off the request loop (the account read waits on
    the database)."""
    _STATE["runs_sync"] = True
    thread = threading.Thread(target=start_if_signed_in, daemon=True, name="plugin-host-team-sync")
    _STATE["thread"] = thread
    thread.start()


def account_changed(before: str, after: str) -> bool:
    """A sign-in on a host that runs the rounds asks for them (a sign-out stops nothing:
    the engine finds no team of a signed-out account)."""
    if not _STATE["runs_sync"] or not after or before == after:
        return False
    return start_if_signed_in()


def flush(req: dict[str, Any]) -> dict[str, Any]:
    """The ``team_sync_flush`` op: one last round for each space with changes to send."""
    if not signed_in():
        return {"sent": 0}
    try:
        timeout = float(req.get("timeout") or FLUSH_MAX_S)
    except (TypeError, ValueError):
        timeout = FLUSH_MAX_S
    if not 0 < timeout <= FLUSH_MAX_S:  # NaN too
        timeout = FLUSH_MAX_S
    from backend.uefn_plugins import sync_scheduler

    return {"sent": int(sync_scheduler.flush(timeout=timeout) or 0)}
