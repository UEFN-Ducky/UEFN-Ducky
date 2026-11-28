"""Videos in a turn: both backends clamp the same limits, apply the same Gemini inline rules
and media budget, and stage, find and refuse uploads the same way (one shared app data)."""

from __future__ import annotations

import base64
from pathlib import Path
from types import SimpleNamespace

from backend.agent.video import budget, limits, staging
from backend.agent.video.frames import VideoError
from backend.agent.video.routing import gemini_inline_mime

MB = 1024 * 1024
_LIMITS = [[None, None, None, "", None], [5, 0, 0, "anthropic", None], [500, 7, 300, "openai", 50],
           ["30", "abc", 3.9, " Gemini ", 0], [150, 40, 100, "x", 2], [True, -1, "", "anthropic", -4]]
_MIMES = [["video/mp4", 5 * MB, ""], ["Video/QuickTime ", 5 * MB, "a.mov"], ["video/x-matroska", 1, "b.mkv"],
          ["video/mp4", 21 * MB, "c"], ["", 0, "clip.MKV"], ["video/avi", 0, "x.avi"], ["", 0, ".mp4"], ["", 0, "dir.mp4/x"]]


def _att(kind: str, **extra) -> dict:
    return {"kind": kind, "data_base64": "", "file_path": "", "mime": "", "size_bytes": 0, "frames": [], **extra}


_BUDGET = [
    [_att("video", file_path="a", mime="video/mp4", size_bytes=10 * MB, frames=[1, 2, 3]), _att("image", data_base64="x")],
    [_att("video", file_path="", frames=[1])],
    [_att("video", file_path="b", mime="video/webm", size_bytes=5 * MB, frames=[1, 2]), _att("image", data_base64="")],
    [_att("video", file_path="c", mime="video/x-matroska", size_bytes=MB, frames=[1, 2, 3, 4]), _att("image", data_base64="y")],
]


def _python_limits(row, monkeypatch) -> list:
    mb, frames, images, provider, cap = row
    from backend.agent import model_fetch
    from frontend import settings

    monkeypatch.setattr(model_fetch, "get_model_info", lambda _p, _m: SimpleNamespace(max_images=cap))
    monkeypatch.setattr(settings.PanelSettings, "load", staticmethod(lambda: SimpleNamespace(video_max_mb=mb, video_frames_per_video=frames, max_images_per_message=images)))
    got = limits.media_limits_for(provider, "m")
    return [limits.request_image_max(provider, "m"), [got.max_bytes, got.frames_per_video, got.max_images_per_message]]


def _python_budget(provider: str, accepts: bool, image_budget: int, monkeypatch) -> list:
    monkeypatch.setattr(budget, "model_accepts_video", lambda _p, _m="": accepts)
    monkeypatch.setattr(budget, "request_image_max", lambda _p, _m: image_budget)
    per = [[SimpleNamespace(inline_ok=None, omitted=False, **a) for a in msg] for msg in _BUDGET]
    budget.apply_media_budget(per, provider=provider, model="m")
    return [[[a.inline_ok, a.omitted] for a in msg] for msg in per]


def _rust_budget(reply: list) -> list:
    return [[[a.get("inline_ok"), a.get("omitted", False)] for a in msg] for msg in reply]


def test_video_rules_match(rust_store, monkeypatch) -> None:
    for provider, accepts, image_budget in [("gemini", True, 6), ("gemini", False, 6), ("openai", True, 3), ("Gemini", True, 0)]:
        status, ours = rust_store.request("/__rs/agent/turn/video", {"limits": _LIMITS, "mimes": _MIMES, "budget": _BUDGET,
                                                                      "gemini": provider.strip().lower() == "gemini" and accepts, "image_budget": image_budget})
        assert status == 200, ours
        assert _rust_budget(ours["budget"]) == _python_budget(provider, accepts, image_budget, monkeypatch)
    assert ours["mimes"] == [[gemini_inline_mime(m, s), staging.normalize_video_mime(m, n)] for m, s, n in _MIMES]
    assert ours["limits"] == [_python_limits(row, monkeypatch) for row in _LIMITS]


def _python_stage(name, mime, data, max_bytes, monkeypatch) -> dict:
    monkeypatch.setattr(staging, "video_limits", lambda: limits.VideoLimits(max_bytes, 20, 40))
    try:
        return staging.stage_video(name, mime, data)
    except VideoError as exc:
        return {"error": str(exc)}


def test_staging_matches(rust_store, monkeypatch) -> None:
    body = base64.b64encode(b"\x00\x01video").decode()
    cases = [["bug.mp4", "video/mp4", "data:video/mp4;base64," + body, MB], ["clip.MKV", "", body, MB],
             ["a.avi", "video/avi", body, MB], ["big.mp4", "video/mp4", base64.b64encode(b"x" * 11).decode(), 10],
             ["bad.mp4", "video/mp4", "!!!", MB], [".env", "video/mp4", body, MB]]
    python_staged = staging.stage_video("py.webm", "video/webm", body)
    sdir = staging.staging_dir(create=True)
    (sdir / "plain.mp4").write_bytes(b"x")
    bad_ids = ["../x.mp4", "abc.mp4", "0" * 32 + ".exe", "", python_staged["staged_id"]]
    safe = [[str(sdir / "plain.mp4"), [".mp4"]], [str(sdir / "plain.mp4"), [".webm"]], [str(sdir / "nope.mp4"), [".mp4"]],
            [str(sdir.parent / "panel_settings.json"), [".json"]], [str(sdir / ".." / "video_staging" / "plain.mp4"), [".mp4"]]]
    (sdir.parent / "panel_settings.json").touch()
    status, ours = rust_store.request("/__rs/agent/turn/video", {"stage": cases, "resolve": bad_ids, "safe": safe})
    assert status == 200, ours
    disk = ours["disk"]
    for case, rust in zip(cases, disk["stage"]):
        python = _python_stage(*case, monkeypatch)
        if "error" in python:
            assert rust == python
        else:
            # Ids are random: compare the rest, then read Rust's file back through Python.
            assert {k: v for k, v in rust.items() if k != "staged_id"} == {k: v for k, v in python.items() if k != "staged_id"}
            assert staging.resolve_staged(rust["staged_id"]).read_bytes() == base64.b64decode(case[2].split(",")[-1])
    for sid, rust in zip(bad_ids, disk["resolve"]):
        try:
            assert rust == {"Ok": str(staging.resolve_staged(sid))}
        except VideoError as exc:
            assert rust == {"Err": str(exc)}
    for (path, suffixes), rust in zip(safe, disk["safe"]):
        found = staging.safe_media_path(path, suffixes=set(suffixes))
        assert rust == {"Ok": str(found) if found else None}, path
    assert Path(disk["resolve"][-1]["Ok"]).read_bytes() == b"\x00\x01video"
