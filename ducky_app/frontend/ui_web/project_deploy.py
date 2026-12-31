"""Report a failed listener deploy once per island and error. Ducky-Backend sets up every island at start."""

from __future__ import annotations

from pathlib import Path

from frontend.deploy import resolve_uefn_project_root
from frontend.error_log import record_error

# Island path -> the failure last reported for it. A deploy that keeps failing the same way
# is reported once, not on every pass (Nov 11 2026: one PC sent 115 deploy errors in a day,
# 64% of that day's error rows). A new error, or a pass that works, clears it.
_reported: dict[str, str] = {}


def _failure_key(exc: BaseException) -> str:
    """The same failure again: same exception type and OS error code, whichever file it names
    (a WinError text that names a different file each try defeated a whole-message match)."""
    code = getattr(exc, "winerror", None) or getattr(exc, "errno", None)
    return f"{type(exc).__name__}:{code}" if code else f"{type(exc).__name__}:{exc}"


def report_deploy_failure(path: str, exc: BaseException, msg: str = "", *, alert: bool = True) -> None:
    """Error-log row (plus one alert) for a deploy failure this island has not shown before.

    Every deploy path reports here: boot, project switch, Settings save, the Deploy button.
    Nov 19 2026: a 1.2.507 PC still sent 14 rows a day from the paths that logged every try."""
    key, island = _failure_key(exc), _safe_normalize(path) or path
    if _reported.get(island) == key:
        return
    _reported[island] = key
    record_error("deploy", msg or f"Deploy failed for {path}: {exc}")
    if not alert:
        return
    try:
        from frontend import notifications

        notifications.alert(
            "UEFN Ducky", "Ducky can't set up an island's UEFN link.", level="error", detail=msg,
        )
    except Exception:
        pass


def deploy_worked(path: str) -> None:
    """A deploy of ``path`` went through: its next failure is reported again."""
    _reported.pop(_safe_normalize(path) or path, None)


def _safe_normalize(path: str) -> str:
    raw = (path or "").strip()
    if not raw:
        return ""
    try:
        return str(resolve_uefn_project_root(Path(raw)))
    except (OSError, ValueError):
        try:
            return str(Path(raw).resolve())
        except OSError:
            return raw
