"""TCP client for UEFN Verse Workflow Server (127.0.0.1:1962)."""

from __future__ import annotations

import socket
import threading
from typing import Any

from frontend.ui_web.verse_editor.workflow.protocol import BuildState
from frontend.ui_web.verse_editor.workflow.protocol_client import VerseWorkflowProtocolClient


def save_modal_watchdog(*args: Any, **kwargs: Any) -> Any:
    """Lazy: ``backend.tools`` registers every MCP tool on import (FastMCP, ~800 ms),
    which must not happen on the panel's cold import path (test_boot_imports)."""
    from backend.tools.core.uefn_modal import save_modal_watchdog as _real

    return _real(*args, **kwargs)


DEFAULT_PORT = 1962
DEFAULT_ADDRESS = "127.0.0.1"


def _presave_dirty_packages() -> None:
    """Save dirty packages prompt-lessly before a build/push.

    UEFN answers compileProject / pushChanges with a modal "Save Content" when
    packages are dirty; that blocks the Slate thread and the request never
    returns. Best-effort: listener offline or a failed save just leaves the
    watchdog to press the prompt.
    """
    try:
        from backend.bridge.client import configured_listener_port, listener_get_health, send_command
        from backend.tools.core.uefn_popups import verse_skip_active

        if verse_skip_active():
            return  # the level was opened past Verse errors: saving it breaks its devices
        if listener_get_health(configured_listener_port(), timeout=0.5) is None:
            return
        send_command("save_all_dirty", {"content": True, "maps": True}, timeout=30.0)
    except Exception:
        pass


class VerseWorkflowClient(VerseWorkflowProtocolClient):
    def __init__(self) -> None:
        super().__init__()
        self.connected = False
        self.build_state = int(BuildState.NoBuild)
        self.can_push_verse_changes = False
        self.last_log = ""
        self._create_handlers()

    def _create_handlers(self) -> None:
        def on_log(params: dict[str, Any]) -> None:
            self.last_log = str(params.get("message") or "")

        def on_build(state: int) -> None:
            prev = self.build_state
            self.build_state = int(state)
            # Every build ends here, UEFN's own included: digest folders may be new now.
            if prev == int(BuildState.Building) and int(state) != int(BuildState.Building):
                from frontend.ui_web.project_files import invalidate_workspace_folders_cache

                invalidate_workspace_folders_cache()

        def on_can_push(value: bool) -> None:
            self.can_push_verse_changes = bool(value)

        self.on("logMessage", on_log)
        self.on("updateBuildState", on_build)
        self.on("canPushVerseChanges", on_can_push)

    def start(
        self,
        port: int = DEFAULT_PORT,
        address: str = DEFAULT_ADDRESS,
        timeout_s: float = 5.0,
    ) -> None:
        if self.connected:
            return
        sock = socket.create_connection((address, port), timeout=timeout_s)
        sock.settimeout(None)
        self.connect_socket(sock)
        self.connected = True

    def stop(self) -> None:
        self.connected = False
        self.disconnect()

    def _closed(self, sock: socket.socket) -> None:
        # Without this a socket UEFN dropped stayed "connected" forever and every compile
        # failed instantly on it; now the next call reconnects through start().
        if self._sock is sock:
            super()._closed(sock)
            self.connected = False

    def compile_project(self) -> dict[str, Any]:
        _presave_dirty_packages()
        with save_modal_watchdog("compileProject"):
            result = self.send_request("compileProject", {})
        if not isinstance(result, dict):
            raise RuntimeError("Unexpected compileProject result")
        return result

    def push_changes(self, verse_only: bool = True) -> str:
        _presave_dirty_packages()
        with save_modal_watchdog("pushChanges"):
            result = self.send_request("pushChanges", verse_only)
        return str(result)

    def get_status(self) -> dict[str, Any]:
        return {
            "connected": self.connected,
            "build_state": self.build_state,
            "can_push_verse_changes": self.can_push_verse_changes,
            "last_log": self.last_log,
        }


_workflow: VerseWorkflowClient | None = None
_workflow_lock = threading.Lock()


def get_workflow_client() -> VerseWorkflowClient:
    global _workflow
    with _workflow_lock:
        if _workflow is None:
            _workflow = VerseWorkflowClient()
        return _workflow
