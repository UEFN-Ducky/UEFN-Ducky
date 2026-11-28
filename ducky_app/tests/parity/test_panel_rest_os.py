"""The panel's OS calls in Rust (``panel_rest/os.rs``): the files and links a launch
handed over, the tabs a crashed page gets back and a sound copied in match Python. The
browser, file manager and clipboard are never touched: under the tests the backend only
records the program it would start."""

from __future__ import annotations

import sys
from typing import Any

from .parity_harness import PythonBackend


def _os(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/os/{what}", body)
    assert status == 200, (what, reply)
    return reply


def _result(answer) -> Any:
    status, reply = answer
    assert status == 200 and reply.get("ok") is True, reply
    return reply.get("result")


def test_pending_files_and_links_are_taken_once(rust_store):
    from frontend import open_files

    python = PythonBackend()
    paths, links = [" C:/a.txt ", "C:/a.txt", "", "C:/b.txt"], ["uefn-ducky://store/x", "uefn-ducky://store/x"]
    open_files.enqueue_open_paths(paths)
    open_files.enqueue_deep_links(links)
    _os(rust_store, "reset")
    _os(rust_store, "enqueue", paths=paths, links=links)
    for method in ("consume_pending_open_files", "consume_pending_deep_links"):
        ours = _result(python.call(method))
        assert _result(rust_store.call(method)) == ours and ours
        assert _result(rust_store.call(method)) == [] == _result(python.call(method))


def test_a_crash_reload_gets_its_tabs_back_once(rust_store):
    from frontend.ui_web import panel_api

    python = PythonBackend()
    tabs = ["chat:450a3ccd", "chat:80fcc09e", ""]
    _os(rust_store, "reset")

    def story(call, crash) -> list:
        out = [_result(call("report_open_tabs", "main", tabs)), _result(call("get_restore_tabs", "main"))]
        crash()
        out += [_result(call("report_open_tabs", "main", [])), _result(call("get_restore_tabs", "main")), _result(call("get_restore_tabs", "main"))]
        return out

    ours = story(python.call, panel_api.mark_crash_reload)
    assert story(rust_store.call, lambda: _os(rust_store, "crash_reload")) == ours
    assert ours == [None, [], None, tabs[:2], []]


def test_a_sound_is_copied_in_under_a_safe_name(rust_store, tmp_path):
    from frontend.ui_web.sound_import import copy_into_sounds

    (tmp_path / "My Song!.MP3").write_bytes(b"ID3")
    (tmp_path / "notes.txt").write_text("x")
    (tmp_path / "noext").write_text("x")
    for picked in ("", str(tmp_path / "missing.wav"), str(tmp_path / "notes.txt"), str(tmp_path / "noext"), str(tmp_path / "My Song!.MP3")):
        ours = copy_into_sounds(picked, tmp_path / "py_sounds")
        theirs = _os(rust_store, "copy_into_sounds", picked=picked, sounds=str(tmp_path / "rs_sounds"))
        if ours.get("ok"):
            assert theirs["ok"] is True
            assert ours["filename"][:-12] == theirs["filename"][:-12] == "My_Song__"
            assert (tmp_path / "rs_sounds" / theirs["filename"]).read_bytes() == b"ID3"
        else:
            assert theirs == ours


def test_import_sound_file_takes_the_picked_path(rust_store, tmp_path):
    (tmp_path / "Boom.wav").write_bytes(b"RIFF")
    assert _os(rust_store, "import_sound_file") == {"ok": False, "error": "Could not open file dialog"}
    assert _os(rust_store, "import_sound_file", picked="") == {"ok": False, "error": "cancelled"}
    got = _os(rust_store, "import_sound_file", picked=str(tmp_path / "Boom.wav"))
    assert got["ok"] is True and got["filename"].startswith("Boom_")
    assert (tmp_path / "UEFN-Ducky" / "sounds" / got["filename"]).read_bytes() == b"RIFF"


def test_links_paths_and_copies_go_to_the_os_tools(rust_store, tmp_path):
    (tmp_path / "file.txt").write_text("x")
    _os(rust_store, "reset")
    for url in ("https://uefnducky.org/help", "http://example.com", "file:///C:/x"):
        assert _result(rust_store.call("open_external_url", url)) is None
    for path in (str(tmp_path / "file.txt"), str(tmp_path / "gone.txt"), str(tmp_path / "no" / "such" / "x")):
        assert _result(rust_store.call("open_path_in_explorer", path)) is None
    assert rust_store.call("copy_text", "x")[0] == 403  # this PC's window only
    copied = _os(rust_store, "copy", text="héllo")
    opened = _os(rust_store, "opened")
    file, folder = str(tmp_path / "file.txt"), str(tmp_path)
    if sys.platform == "win32":
        assert opened[:3] == [["rundll32", "url.dll,FileProtocolHandler", "https://uefnducky.org/help"], ["explorer", "/select,", file], ["explorer", folder]]
        assert copied is True and opened[3] == ["clip"]
    elif sys.platform == "darwin":
        assert opened[:3] == [["open", "https://uefnducky.org/help"], ["open", "-R", file], ["open", folder]]
    else:
        assert opened[:3] == [["xdg-open", "https://uefnducky.org/help"], ["xdg-open", folder], ["xdg-open", folder]]
    assert len(opened) == (4 if copied else 3)
