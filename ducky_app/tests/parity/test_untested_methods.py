"""One parity case for each method Rust serves that no other parity file calls
(``test_panel_rest_owners.test_every_method_rust_serves_has_a_parity_test``).

Each case sends the same arguments to both backends and compares the answers. Temp app
data only (``rust_store``), signed out, the site and update feed on a fake at 127.0.0.1
(``fake``). The arguments pick the path each method takes on a fresh install: an unknown
chat, plugin, job or session, no project, no update. Calls that would act on this PC
(close UEFN, restart its listener, start an uninstaller) only run when this PC's state
makes them a no-op, and skip with the reason otherwise.

``WINDOW_ONLY``: the desktop's own calls, which Rust never serves over HTTP (as
``test_voice`` and ``test_api_update`` hold for their neighbours). ``KNOWN_GAPS``: Rust
answers differently today; each is a strict xfail naming the owner's fix, so the case
fails again (and its mark goes) the day the answers agree.
"""

from __future__ import annotations

import base64
import re
import sys
import threading
from pathlib import Path
from typing import Any, Callable

import pytest

from .parity_harness import plain, uefn_installed
from .sandbox_compat import skip_without_walls

APP = Path(__file__).resolve().parents[2]
_GONE = "no-such-chat"
_PLUGIN = "no-such-plugin"


def _uefn_running() -> bool:
    from frontend.window_view import _uefn_running as running

    return running()


def _not_while_uefn_runs(_rust: Any) -> str:
    return "UEFN is running on this PC: the call would close, restart or reload it" if _uefn_running() else ""


def _only_portable(rust: Any) -> str:
    """``launch_uninstall`` opens the uninstaller of an installed copy: both must see none."""
    from frontend.install_info import get_install_info

    status, reply = rust.call("get_install_info")
    if get_install_info().get("installed") or (status == 200 and (reply.get("result") or {}).get("installed")):
        return "this copy is installed: the call would open its uninstaller"
    return ""


def _whisper_in_place(_rust: Any) -> str:
    """Whisper as installed, in the temp app data: the files ``installed`` (voice/whisper.rs)
    checks, the model at its full size (sparse), so ``voice_whisper_install`` downloads nothing."""
    from frontend.app_paths import resolve_app_data_dir

    if sys.platform != "win32":
        return "golden recorded on Windows; test_voice holds the refusal elsewhere"
    root = resolve_app_data_dir() / "tools" / "whisper" / "1.9.2"
    root.mkdir(parents=True, exist_ok=True)
    for name in ("whisper-server.exe", "ggml-silero-v5.1.2.bin", "whisper.dll", "ggml.dll", "ggml-base.dll", "ggml-cpu-x64.dll"):
        (root / name).write_bytes(b"")
    with (root / "ggml-large-v3-turbo-q5_0.bin").open("wb") as model:
        model.truncate(574_041_195)
    return ""


def _no_uefn(_rust: Any) -> str:
    """No UEFN here (a CI runner, any PC off Windows): Rust says so before it asks for a project."""
    return "" if uefn_installed() else "golden recorded on a PC with UEFN; none is installed here"


_WAV = base64.b64encode(b"not a wav").decode()
# Valid script and module code: the node checks, not either JS engine's syntax wording.
_NODE = "const x = 1;\n"

# (method, args, guard, answer keys that differ by nature)
CASES: list[tuple[str, tuple, Callable[[Any], str] | None, tuple[str, ...]]] = [
    # Updates and install
    # ponytail: a Mac's Rust update points at the download page; port Python's Mac install to compare it.
    ("apply_update", (), lambda _host: "golden recorded on Windows; off Windows the update path is the OS's own" if sys.platform != "win32" else "", ()),
    ("cancel_update", (), None, ()),
    ("launch_uninstall", (), _only_portable, ()),
    # UEFN, its listener, the IDE
    ("launch_uefn_project", (), _no_uefn, ()),
    ("close_uefn", (), lambda rust: _no_uefn(rust) or _not_while_uefn_runs(rust), ()),
    ("restart_uefn_project", (), lambda host: _no_uefn(host) or _not_while_uefn_runs(host), ()),
    ("get_listener_status", (), None, ()),
    ("restart_listener", (), _not_while_uefn_runs, ()),
    ("test_ide", ("no-such-ide",), None, ()),
    ("list_plugin_references", (), None, ()),
    ("move_to_linux", ("no-such-action", "", ""), None, ()),
    ("search_rebuild", (), None, ()),
    ("copy_support_dump", (), None, ()),
    # Workflows
    ("check_workflow_node_code", (_NODE,), None, ()),
    ("check_workflow_node_code", ("",), None, ()),
    ("approve_workflow_node_code", ("no-such-workflow", "n1", "0" * 64), None, ()),
    ("check_workflow_expression", ("1 + 1",), None, ()),
    ("check_workflow_expression", ("(",), None, ()),
    ("dismiss_workflow_run", (_GONE, "no-such-run"), None, ()),
    ("workflow_run_snapshot", (), None, ()),
    # Chats
    ("compress_chat_context", (_GONE,), None, ()),
    ("resend_last_user_message", (_GONE, "hi", "agent", ""), None, ()),
    ("save_chat_file", ("", "a.txt", ""), None, ()),
    ("save_chat_file", (_GONE, "a.txt", "not base64!"), None, ()),
    # Other Duckies on the account (signed out)
    ("ducky_link_list", (), None, ()),
    ("ducky_link_call", ("", "", {}), None, ()),
    ("ducky_link_open", ("", "", ""), None, ()),
    ("ducky_link_open", ("key-1", "", "bad chat id!"), None, ()),
    ("ducky_sync_now", (), None, ()),
    # The Store and plugins
    ("duckyos_store_download", ("", "", False), None, ()),
    ("reload_uefn_plugin", (_PLUGIN,), None, ()),
    ("plugin_call", (_PLUGIN, "nothing", {}), None, ()),
    ("plugin_data_copy_to_space", (_PLUGIN, ""), None, ()),
    ("plugin_data_open_web", (_PLUGIN,), None, ()),
    ("plugin_team_overview", ("", ""), None, ("etag",)),
    ("space_reset_settle", ("", ""), None, ()),
    ("plugin_scope_status", (_PLUGIN,), None, ()),
    ("plugin_scope_choices", (), None, ()),
    ("plugin_scope_sync", (_PLUGIN, False), None, ()),
    ("plugin_scope_activity", (_PLUGIN,), None, ()),
    ("plugin_scope_lock", (_PLUGIN, "unit", ""), None, ()),
    ("plugin_scope_unlock", (_PLUGIN, "unit"), None, ()),
    ("plugin_scope_break", (_PLUGIN, "unit"), None, ()),
    ("plugin_scope_ask", (_PLUGIN, "unit"), None, ()),
    ("plugin_scope_resolve", (_PLUGIN, "data", "k", "mine"), None, ()),
    ("plugin_scope_restore", (_PLUGIN, {}), None, ()),
    ("plugin_scope_history", (_PLUGIN, {}), None, ()),
    ("plugin_scope_mode", (_PLUGIN, "no-such-mode"), None, ()),
    ("plugin_scope_push", (_PLUGIN, ""), None, ()),
    ("plugin_scope_pull", (_PLUGIN, "", ""), None, ()),
    ("plugin_scope_save_unsent", (_PLUGIN, "save"), None, ()),
    # A plugin's model, voice and translation jobs
    ("plugin_llm_complete", (_PLUGIN, "", "hi"), None, ()),
    ("plugin_llm_start", (_PLUGIN, "", "hi"), None, ()),
    ("plugin_llm_poll", ("no-such-job",), None, ()),
    ("plugin_llm_cancel", ("no-such-job",), None, ()),
    ("plugin_translate_batch_start", (_PLUGIN, "fr"), None, ()),
    ("plugin_translate_batch_poll", ("no-such-job",), None, ()),
    ("plugin_tts_start", (_PLUGIN, "hi", ""), None, ("job_id",)),
    ("plugin_tts_poll", ("no-such-job",), None, ()),
    ("plugin_tts_voices_start", (_PLUGIN,), None, ("job_id",)),
    ("plugin_tts_voices_poll", ("no-such-job",), None, ()),
    # Sandboxes and terminals
    ("sandbox_apps", (), None, ()),
    ("sandbox_open_folder", (_GONE,), None, ()),
    ("sandbox_relaunch", (_GONE, "app"), None, ()),
    ("sandbox_stop_program", (_GONE, 0), None, ()),
    ("set_visible_terminals", ([], "main"), None, ()),
    ("terminal_hold", ("no-such-session",), None, ()),
    ("terminal_let_go", ("no-such-session",), None, ()),
    ("terminal_approve_command", ("no-such-request", "once", ""), None, ()),
    # Voice
    ("voice_create_realtime_token", (), None, ()),
    # Whisper by name: the default engine depends on this PC's language and processor, and
    # only Whisper is in place.
    ("voice_whisper_install", ("whisper",), _whisper_in_place, ()),
    ("voice_whisper_transcribe", (_WAV, "ja"), None, ()),
    ("voice_win_tts_voices_start", (), None, ("job_id",)),
    # Python bodies gone: Rust's answers, recorded (PARITY_RECORD=test_untested_methods)
    ("get_context_usage", (_GONE, ""), None, ()),
    ("get_session_files", (_GONE,), None, ()),
    ("reset_context", (_GONE, []), None, ()),
    ("restore_context", (_GONE, []), None, ()),
    ("move_chats_to_project", ([], [], ""), None, ()),
    ("close_this_window", ("", "no-such-window", False), None, ()),
    ("notify_focus_tab_active", ("no-such-focus", ""), None, ()),
    ("report_focus_window_layout", ("no-such-tab", {}), None, ()),
]

# The desktop window's own calls (Reach::Window, REMOTE_DENY): never over HTTP. Python's
# harness would run them for real (start an update, the dictation helper, the mic), so
# only Rust's refusal is compared.
WINDOW_ONLY: list[tuple[str, tuple]] = [
    ("apply_auto_update_now", ()),
    ("voice_win_stt_prewarm", ()),
    ("voice_win_stt_start", ("en-US",)),
    ("voice_win_stt_poll", ("no-such-session", 0, 0)),
    ("voice_win_stt_stop", ("no-such-session",)),
    ("voice_win_stt_cancel", ("no-such-session",)),
    # The launcher's folder dialog (port_window/pick.rs), asked over its pipe only.
    ("pick_project_path", ()),
]

KNOWN_GAPS: dict[str, str] = {}


@pytest.fixture
def rust_host(monkeypatch, request):
    """``rust_store`` whose plugin-host forwards reach a real host (this Python running
    ``ducky_app``), as ``test_port_models_keys`` does."""
    monkeypatch.setenv("DUCKY_PLUGIN_PYTHON", sys.executable)
    monkeypatch.setenv("DUCKY_APP_DIR", str(APP))
    return request.getfixturevalue("rust_store")


@pytest.fixture
def windowless_python(python, monkeypatch):
    """The harness's ``PanelApi`` has no ``__init__`` state: the listener status cache's
    lock and state, and a push that goes nowhere (no window)."""
    from backend.bridge.status import ListenerStatusState

    python.api._listener_status_lock = threading.Lock()
    python.api._listener_status_state = ListenerStatusState()
    python.api._last_listener_status = None
    monkeypatch.setattr(python.api, "_push_panel", lambda event: None, raising=False)
    return python


def _answer(call: Callable[..., Any], method: str, args: tuple, ignore: tuple[str, ...]) -> Any:
    status, reply = plain(call(method, *args))
    result = reply.get("result") if isinstance(reply, dict) else None
    if isinstance(result, str):  # copy_support_dump's header clock: the two calls run seconds apart
        reply = {**reply, "result": re.sub(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d", "<when>", result)}
    if ignore and isinstance(result, dict):
        reply = {**reply, "result": {k: v for k, v in result.items() if k not in ignore}}
    return status, reply


def _params() -> list[Any]:
    out = []
    for i, (method, args, guard, ignore) in enumerate(CASES):
        gap = KNOWN_GAPS.get(method)
        marks = [pytest.mark.xfail(reason=gap, strict=True)] if gap else []
        out.append(pytest.param(method, args, guard, ignore, marks=marks, id=f"{method}-{i}"))
    return out


@pytest.mark.parametrize(("method", "args", "guard", "ignore"), _params())
def test_answers_alike(fake, windowless_python, rust_host, method, args, guard, ignore) -> None:
    if guard is not None and (reason := guard(rust_host)):
        pytest.skip(reason)
    theirs = _answer(windowless_python.call, method, args, ignore)
    ours = _answer(rust_host.call, method, args, ignore)
    skip_without_walls(ours[1].get("result") if isinstance(ours[1], dict) else None)
    assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"


@pytest.mark.parametrize(("method", "args"), WINDOW_ONLY, ids=[m for m, _ in WINDOW_ONLY])
def test_window_only_calls_are_refused_over_http(rust_store, method, args) -> None:
    from frontend.duckyos_account import REMOTE_DENY

    assert method in REMOTE_DENY
    assert plain(rust_store.call(method, *args)) == [403, {"ok": False, "error": "method not allowed"}]
    status, reaches = rust_store.request("/__rs/api/methods")
    assert status == 200 and reaches[method] == "window"


def test_every_case_names_a_method_rust_serves(rust_store) -> None:
    status, reaches = rust_store.request("/__rs/api/methods")
    assert status == 200
    named = {c[0] for c in CASES} | {m for m, _ in WINDOW_ONLY}
    assert named <= set(reaches), sorted(named - set(reaches))
    assert set(KNOWN_GAPS) <= {c[0] for c in CASES}
