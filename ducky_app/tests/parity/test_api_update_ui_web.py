"""The window's file-pick queue and font cache refusals on both backends.

No network: every font name here is refused before a download. The paths are made up
under the test's temp folder.
"""

from __future__ import annotations

import pytest


def _rust(rust_store, method: str, *args):
    status, reply = rust_store.request(f"/__panel_api/{method}", {"args": list(args)})
    if status == 404:
        pytest.skip(f"{method} is not routed on the Rust backend yet")
    assert status == 200 and reply.get("ok") is True, reply
    return reply["result"]  # the panel's envelope; the method's own answer is compared


def test_queue_file_pick_matches(rust_store, tmp_path):
    from frontend.ui_web import picker_queue

    missing = str(tmp_path / "nope.txt")
    assert _rust(rust_store, "queue_file_pick", [missing], False) == picker_queue.queue_pick([missing], False)
    assert _rust(rust_store, "queue_file_pick", [], False) == picker_queue.queue_pick([], False)
    assert _rust(rust_store, "queue_file_pick", [], True) == picker_queue.queue_pick([], True)

    real = tmp_path / "real.txt"
    real.write_text("x")
    ours = _rust(rust_store, "queue_file_pick", [str(real)], False)
    theirs = picker_queue.queue_pick([str(real)], False)
    assert ours == theirs
    assert ours["ok"] is True and ours["expires_in_s"] == 120
    picker_queue.queue_pick(cancel=True)
    _rust(rust_store, "queue_file_pick", [], True)


@pytest.mark.parametrize("family", ["", "   ", "Bad<Font>", "x" * 81, "'\"'"])
def test_cache_font_refuses_like_python(rust_store, family):
    from frontend.ui_web import font_cache

    assert _rust(rust_store, "cache_font", family) == font_cache.cache_google_font(family)
