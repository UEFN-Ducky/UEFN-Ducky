"""The panel's OS calls in Rust (``panel_rest/os.rs``): the files and links a launch
handed over, the tabs a crashed page gets back and a sound copied in. The
browser, file manager and clipboard are never touched: under the tests the backend only
records the program it would start."""

from __future__ import annotations

import sys
from typing import Any


def _os(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/os/{what}", body)
    assert status == 200, (what, reply)
    return reply


def _result(answer) -> Any:
    status, reply = answer
    assert status == 200 and reply.get("ok") is True, reply
    return reply.get("result")


def test_pending_files_and_links_are_taken_once(rust_store):
    paths, links = [" C:/a.txt ", "C:/a.txt", "", "C:/b.txt"], ["uefn-ducky://store/x", "uefn-ducky://store/x"]
    _os(rust_store, "reset")
    _os(rust_store, "enqueue", paths=paths, links=links)
    for method, waiting in (("consume_pending_open_files", ["C:/a.txt", "C:/b.txt"]), ("consume_pending_deep_links", ["uefn-ducky://store/x"])):
        assert _result(rust_store.call(method)) == waiting
        assert _result(rust_store.call(method)) == []


def test_a_crash_reload_gets_its_tabs_back_once(rust_store):
    call = rust_store.call
    tabs = ["chat:450a3ccd", "chat:80fcc09e", ""]
    _os(rust_store, "reset")

    assert _result(call("report_open_tabs", "main", tabs)) is None and _result(call("get_restore_tabs", "main")) == []
    _os(rust_store, "crash_reload")
    assert _result(call("report_open_tabs", "main", [])) is None
    assert [_result(call("get_restore_tabs", "main")) for _ in range(2)] == [tabs[:2], []]


def test_a_sound_is_copied_in_under_a_safe_name(rust_store, tmp_path):
    (tmp_path / "My Song!.MP3").write_bytes(b"ID3")
    (tmp_path / "notes.txt").write_text("x")
    (tmp_path / "noext").write_text("x")
    for picked in ("", "missing.wav", "notes.txt", "noext"):
        got = _os(rust_store, "copy_into_sounds", picked=picked and str(tmp_path / picked), sounds=str(tmp_path / "sounds"))
        assert got["ok"] is False and got["error"], picked
    got = _os(rust_store, "copy_into_sounds", picked=str(tmp_path / "My Song!.MP3"), sounds=str(tmp_path / "sounds"))
    assert got["ok"] is True and got["filename"][:-12] == "My_Song__"
    assert (tmp_path / "sounds" / got["filename"]).read_bytes() == b"ID3"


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
