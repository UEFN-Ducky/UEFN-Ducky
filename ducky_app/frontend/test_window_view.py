from __future__ import annotations

import sys

import pytest

from frontend.window_view import (
    _view_rect,
    _vk_for_key,
    bring_to_front,
    close_uefn,
    fortnite_roots_from_launcher_dat,
    fortnite_studio_launch_from_item,
    kill_uefn_cmd,
    kind_for,
    launch_uefn_cmd,
    launch_uefn_project,
    map_norm_to_screen,
    restart_uefn_project,
    uefn_editor_launch,
    uefnproject_path,
    window_box,
)


def test_kind_for_uefn_and_blender() -> None:
    assert kind_for("Unreal Editor for Fortnite", "UnrealEditorFortnite.exe") == "uefn"
    assert kind_for("ExampleProject1 - Unreal Editor", "UnrealEditorFortnite.exe") == "uefn"
    assert kind_for("Blender", "blender.exe") == "blender"
    assert kind_for("Notes", "notepad.exe") == "app"


def test_map_norm_to_screen_corners() -> None:
    box = (100, 200, 300, 400)
    assert map_norm_to_screen(box, 0, 0) == (100, 200)
    assert map_norm_to_screen(box, 1, 1) == (299, 399)
    assert map_norm_to_screen(box, -1, 2) == (100, 399)
    x, y = map_norm_to_screen(box, 0.5, 0.5)
    assert 100 <= x <= 299 and 200 <= y <= 399


def test_bring_to_front_skips_when_already_foreground(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(wv.sys, "platform", "win32")
    monkeypatch.setattr(wv, "_is_our_hwnd", lambda hwnd: False)
    monkeypatch.setattr(wv, "_foreground_hwnd", lambda: 7)
    raised: list[int] = []
    monkeypatch.setattr(wv, "_raise_window", lambda hwnd: raised.append(hwnd) or True)
    assert bring_to_front(7) is True
    assert raised == []
    assert bring_to_front(8) is True
    assert raised == [8]


def test_raise_window_never_steals_focus_from_our_own_window(monkeypatch) -> None:
    """Regression: SetForegroundWindow/AttachThreadInput against the Ducky panel
    deadlocked the UI thread with WebView2 (WER AppHangXProcB1). Only the
    NOACTIVATE z-order flip may run when we are the foreground window."""
    import ctypes
    import types

    import frontend.window_view as wv

    calls: list[str] = []

    class _User32:
        def __getattr__(self, name):
            def _fn(*_a, **_k):
                calls.append(name)
                return 1 if name in ("IsWindow", "GetForegroundWindow") else 0

            return _fn

    fake = types.SimpleNamespace(user32=_User32(), kernel32=types.SimpleNamespace())
    monkeypatch.setattr(ctypes, "windll", fake, raising=False)
    monkeypatch.setattr(wv, "_send_key", lambda *a, **k: calls.append("SendInput"))

    monkeypatch.setattr(wv, "_is_our_hwnd", lambda hwnd: True)
    assert wv._raise_window(5) is True
    assert calls.count("SetWindowPos") == 2
    assert "AttachThreadInput" not in calls
    assert "SetForegroundWindow" not in calls and "SendInput" not in calls

    calls.clear()
    monkeypatch.setattr(wv, "_is_our_hwnd", lambda hwnd: False)
    assert wv._raise_window(5) is True
    assert "SetForegroundWindow" in calls
    assert "AttachThreadInput" not in calls


def test_window_box_empty_for_bad_hwnd() -> None:
    assert window_box(0) == {}


def test_phone_finger_is_touch_and_never_moves_the_mouse(monkeypatch) -> None:
    import frontend.window_view as wv

    touches: list[tuple[int, int, int]] = []
    mice: list[list] = []
    monkeypatch.setattr(wv, "_touch_ready", True)
    monkeypatch.setattr(wv, "_touch_at", None)
    monkeypatch.setattr(wv, "_inject_touch", lambda x, y, flags: touches.append((x, y, flags)) or True)
    monkeypatch.setattr(wv, "_send_mice", lambda events: mice.append(events))
    monkeypatch.setattr("time.sleep", lambda _s: None)
    box = (0, 0, 1000, 500)
    wv._pointer_on_box(box, "move", 0.5, 0.5, touch=True)  # no finger down: nothing at all
    wv._pointer_on_box(box, "down", 0.5, 0.5, touch=True)
    wv._pointer_on_box(box, "move", 0.6, 0.5, touch=True)
    wv._pointer_on_box(box, "up", 0.6, 0.5, touch=True)
    wv._pointer_on_box(box, "dblclick", 0.2, 0.2, touch=True)
    assert mice == []
    flags = [f for _x, _y, f in touches]
    assert flags[0] & wv._POINTER_FLAG_DOWN and flags[1] & wv._POINTER_FLAG_UPDATE
    assert flags[2] == wv._POINTER_FLAG_UP
    assert [f & wv._POINTER_FLAG_DOWN for f in flags[3:]] == [wv._POINTER_FLAG_DOWN, 0, wv._POINTER_FLAG_DOWN, 0]
    assert wv._touch_at is None


def test_refused_touch_falls_back_to_the_mouse_for_the_session(monkeypatch) -> None:
    import frontend.window_view as wv

    mice: list[list] = []
    monkeypatch.setattr(wv, "_touch_ready", True)
    monkeypatch.setattr(wv, "_touch_at", None)
    monkeypatch.setattr(wv, "_inject_touch", lambda *_a: False)
    monkeypatch.setattr(wv, "_screen_metrics", lambda: (0, 0, 1000, 500, 1000, 500))
    monkeypatch.setattr(wv, "_send_mice", lambda events: mice.append(events))
    box = (0, 0, 1000, 500)
    wv._pointer_on_box(box, "down", 0.5, 0.5, touch=True)
    wv._pointer_on_box(box, "up", 0.5, 0.5, touch=True)
    assert len(mice) == 2  # the press and its release both reach the mouse
    assert wv._touch_ready is False


def test_inject_pointer_uses_window_box(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(wv.sys, "platform", "win32")
    monkeypatch.setattr(wv, "_is_our_hwnd", lambda hwnd: False)
    monkeypatch.setattr(wv, "_window_box", lambda hwnd: (0, 0, 800, 600))
    boxes: list[object] = []
    monkeypatch.setattr(wv, "_pointer_on_box", lambda box, *_a, **_k: boxes.append(box))
    monkeypatch.setattr(wv, "bring_to_front", lambda h: True)
    wv.inject_pointer(5, "down", 0.99, 0.01)
    assert boxes == [(0, 0, 800, 600)]


def test_inject_up_does_not_raise(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(wv.sys, "platform", "win32")
    monkeypatch.setattr(wv, "_is_our_hwnd", lambda hwnd: False)
    monkeypatch.setattr(wv, "_window_box", lambda hwnd: (0, 0, 800, 600))
    monkeypatch.setattr(wv, "_pointer_on_box", lambda *_a, **_k: None)
    raised: list[int] = []
    monkeypatch.setattr(wv, "bring_to_front", lambda h: raised.append(h) or True)
    wv.inject_pointer(5, "up", 0.5, 0.5)
    assert raised == []
    wv.inject_pointer(5, "down", 0.5, 0.5)
    assert raised == [5]
    wv.inject_pointer(5, "dblclick", 0.5, 0.5)
    assert raised == [5, 5]


def test_pointer_down_up_share_absolute_coords(monkeypatch) -> None:
    import frontend.window_view as wv

    events: list[tuple] = []
    monkeypatch.setattr(wv, "_send_mice", lambda ev: events.extend(ev))
    monkeypatch.setattr(wv, "_screen_metrics", lambda: (0, 0, 1920, 1080, 1920, 1080))
    box = (100, 200, 300, 400)
    wv._pointer_on_box(box, "down", 0.5, 0.5, button=0)
    wv._pointer_on_box(box, "up", 0.5, 0.5, button=0)
    assert len(events) == 2
    assert events[0][0] == events[1][0] and events[0][1] == events[1][1]
    assert events[0][3] & wv._ABS and events[1][3] & wv._ABS


def test_dblclick_is_four_events_one_position(monkeypatch) -> None:
    import frontend.window_view as wv

    events: list[tuple] = []
    monkeypatch.setattr(wv, "_send_mice", lambda ev: events.extend(ev))
    monkeypatch.setattr(wv, "_screen_metrics", lambda: (0, 0, 1920, 1080, 1920, 1080))
    wv._pointer_on_box((100, 200, 300, 400), "dblclick", 0.5, 0.5)
    assert len(events) == 4
    assert all(e[0] == events[0][0] and e[1] == events[0][1] for e in events)


def test_button_only_down_has_no_abs(monkeypatch) -> None:
    import frontend.window_view as wv

    events: list[tuple] = []
    monkeypatch.setattr(wv, "_send_mice", lambda ev: events.extend(ev))
    wv._pointer_on_box(None, "down", 0, 0, button=2)
    assert len(events) == 1
    assert events[0][3] == wv._BUTTON_DOWN[2]
    assert not (events[0][3] & wv._ABS)
    events.clear()
    wv._pointer_on_box(None, "up", 0, 0, button=2)
    assert events[0][3] == wv._BUTTON_UP[2]
    assert not (events[0][3] & wv._ABS)


def test_button_only_inject_does_not_raise(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(wv.sys, "platform", "win32")
    monkeypatch.setattr(wv, "_is_our_hwnd", lambda hwnd: False)
    boxes: list[object] = []
    monkeypatch.setattr(wv, "_pointer_on_box", lambda box, *_a, **_k: boxes.append(box))
    raised: list[int] = []
    monkeypatch.setattr(wv, "bring_to_front", lambda h: raised.append(h) or True)
    wv.inject_pointer(5, "down", 0, 0, button=2, xy=False)
    assert boxes == [None]
    assert raised == []


@pytest.mark.windows_only("VkKeyScanW keyboard layout")
def test_inject_key_skips_raise_on_keyup(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(wv.sys, "platform", "win32")
    monkeypatch.setattr(wv, "_is_our_hwnd", lambda hwnd: False)
    monkeypatch.setattr(wv, "_send_key", lambda *_a, **_k: None)
    raised: list[int] = []
    monkeypatch.setattr(wv, "bring_to_front", lambda h: raised.append(h) or True)
    wv.inject_key(5, "z", down=False)
    assert raised == []
    wv.inject_key(5, "z", down=True)
    assert raised == [5]


@pytest.mark.windows_only("VkKeyScanW keyboard layout")
def test_chord_does_not_raise_between_keys(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(wv.sys, "platform", "win32")
    monkeypatch.setattr(wv, "_is_our_hwnd", lambda hwnd: False)
    monkeypatch.setattr(wv, "_send_key", lambda *_a, **_k: None)
    fg = [0]
    monkeypatch.setattr(wv, "_foreground_hwnd", lambda: fg[0])
    raised: list[int] = []

    def _raise(hwnd: int) -> bool:
        raised.append(hwnd)
        fg[0] = hwnd
        return True

    monkeypatch.setattr(wv, "_raise_window", _raise)
    wv._LAST_RAISE.clear()
    wv.inject_key(5, "Control", down=True)
    wv.inject_key(5, "z", down=True)
    assert raised == [5]


def test_vk_for_named_and_function_keys() -> None:
    assert _vk_for_key("Enter") == 0x0D
    assert _vk_for_key("F1") == 0x70
    assert _vk_for_key("F12") == 0x7B
    assert _vk_for_key("") == 0


def test_bring_to_front_has_a_cooldown(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(wv.sys, "platform", "win32")
    monkeypatch.setattr(wv, "_is_our_hwnd", lambda hwnd: False)
    monkeypatch.setattr(wv, "_foreground_hwnd", lambda: 0)
    raised: list[int] = []
    monkeypatch.setattr(wv, "_raise_window", lambda hwnd: raised.append(hwnd) or True)
    wv._LAST_RAISE.clear()
    assert bring_to_front(9) is True
    assert bring_to_front(9) is False, "second raise inside the cooldown is skipped"
    assert raised == [9]
    wv._LAST_RAISE[9] -= wv.RAISE_COOLDOWN_S + 1
    assert bring_to_front(9) is True
    assert raised == [9, 9]


def test_view_rect_desktop_and_monitor() -> None:
    desktop = (0, 0, 5760, 1080)
    mons = [(0, 0, 3840, 1080), (3840, 0, 1920, 1080)]
    assert _view_rect("desktop", desktop=desktop, monitors=mons) == (0, 0, 5760, 1080)
    assert _view_rect("monitor:1", desktop=desktop, monitors=mons) == (3840, 0, 5760, 1080)
    assert _view_rect("monitor:9", desktop=desktop, monitors=mons) is None


def test_window_box_desktop_and_monitor(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(wv.sys, "platform", "win32")
    monkeypatch.setattr(wv, "_screen_metrics", lambda: (0, 0, 5760, 1080, 3840, 1080))
    monkeypatch.setattr(wv, "_monitors", lambda: [(0, 0, 3840, 1080), (3840, 0, 1920, 1080)])
    desk = window_box("desktop")
    assert desk["left"] == 0 and desk["right"] == 5760 and desk["screen_w"] == 5760
    mon = window_box("monitor:1")
    assert mon["left"] == 3840 and mon["right"] == 5760 and mon["bottom"] == 1080
    assert window_box("monitor:9") == {}


def test_uefnproject_path_finds_file(tmp_path) -> None:
    island = tmp_path / "Island.uefnproject"
    island.write_text("{}", encoding="utf-8")
    assert uefnproject_path(tmp_path) == island
    assert uefnproject_path(island) == island


def test_uefnproject_path_missing_root(tmp_path) -> None:
    try:
        uefnproject_path(tmp_path)
    except RuntimeError as e:
        assert ".uefnproject" in str(e)
    else:
        raise AssertionError("expected missing .uefnproject")


def test_uefnproject_path_no_settings(monkeypatch) -> None:
    class _S:
        uefn_project_root = ""

        @classmethod
        def load(cls):
            return cls()

    monkeypatch.setattr("frontend.settings.PanelSettings", _S)
    try:
        uefnproject_path()
    except RuntimeError as e:
        assert "No project selected" in str(e)
    else:
        raise AssertionError("expected no project")


def test_kill_uefn_cmd_is_editor_only() -> None:
    cmd = kill_uefn_cmd()
    assert cmd == [
        "taskkill",
        "/IM",
        "UnrealEditorFortnite-Win64-Shipping.exe",
        "/IM",
        "UnrealEditorFortnite.exe",
        "/F",
    ]
    assert "UEFN-Ducky" not in " ".join(cmd)


def test_launch_uefn_cmd_goes_through_editor() -> None:
    exe = r"C:\Epic\Fortnite\Engine\Binaries\Win64\UnrealEditorFortnite.exe"
    island = r"C:\islands\Demo.uefnproject"
    assert launch_uefn_cmd(exe, island) == [exe, f"-ValkyrieProject={island}"]
    assert launch_uefn_cmd(exe) == [exe]
    extra = ["-obfuscationid=abc"]
    shipping = r"C:\Epic\Fortnite\FortniteGame\Binaries\Win64\UnrealEditorFortnite-Win64-Shipping.exe"
    assert launch_uefn_cmd(shipping, island, extra) == [
        shipping,
        extra[0],
        f"-ValkyrieProject={island}",
    ]


def test_fortnite_roots_from_launcher_dat() -> None:
    raw = """{"InstallationList":[
      {"InstallLocation":"C:\\\\Epic\\\\Fortnite","AppName":"Fortnite","ArtifactId":"Fortnite"},
      {"InstallLocation":"C:\\\\Epic\\\\UE","AppName":"UE_5"}
    ]}"""
    assert fortnite_roots_from_launcher_dat(raw) == [r"C:\Epic\Fortnite"]
    assert fortnite_roots_from_launcher_dat("not-json") == []


def test_fortnite_studio_launch_from_item() -> None:
    raw = """{
      "AppName": "Fortnite_Studio",
      "DisplayName": "Unreal Editor for Fortnite",
      "InstallLocation": "C:\\\\Epic\\\\Fortnite",
      "LaunchExecutable": "FortniteGame/Binaries/Win64/UnrealEditorFortnite-Win64-Shipping.exe",
      "LaunchCommand": " -obfuscationid=abc"
    }"""
    exe, extra = fortnite_studio_launch_from_item(raw) or ("", [])
    assert exe.replace("/", "\\").endswith(
        "Fortnite\\FortniteGame\\Binaries\\Win64\\UnrealEditorFortnite-Win64-Shipping.exe"
    )
    assert extra == ["-obfuscationid=abc"]
    assert fortnite_studio_launch_from_item(
        '{"AppName":"Fortnite","InstallLocation":"C:\\\\F",'
        '"LaunchExecutable":"FortniteGame/Binaries/Win64/FortniteClient-Win64-Shipping.exe"}'
    ) is None
    assert fortnite_studio_launch_from_item("not-json") is None


def _touch_editor(root, *parts: str):
    path = root.joinpath(*parts)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"")
    return path


def test_uefn_editor_launch_prefers_studio_item(tmp_path, monkeypatch) -> None:
    import json

    pd = tmp_path / "ProgramData"
    manifests = pd / "Epic" / "EpicGamesLauncher" / "Data" / "Manifests"
    manifests.mkdir(parents=True)
    root = tmp_path / "Fortnite"
    exe = _touch_editor(
        root,
        "FortniteGame",
        "Binaries",
        "Win64",
        "UnrealEditorFortnite-Win64-Shipping.exe",
    )
    (manifests / "studio.item").write_text(
        json.dumps(
            {
                "AppName": "Fortnite_Studio",
                "DisplayName": "Unreal Editor for Fortnite",
                "InstallLocation": str(root),
                "LaunchExecutable": "FortniteGame/Binaries/Win64/UnrealEditorFortnite-Win64-Shipping.exe",
                "LaunchCommand": " -obfuscationid=abc",
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setenv("PROGRAMDATA", str(pd))
    monkeypatch.setenv("PROGRAMFILES", str(tmp_path / "pf"))
    found, extra = uefn_editor_launch()
    assert found == str(exe)
    assert extra == ["-obfuscationid=abc"]
    assert uefn_editor_launch()[0] == str(exe)


def test_uefn_editor_launch_shipping_on_root(tmp_path, monkeypatch) -> None:
    pf = tmp_path / "pf"
    exe = _touch_editor(
        pf / "Epic Games" / "Fortnite",
        "FortniteGame",
        "Binaries",
        "Win64",
        "UnrealEditorFortnite-Win64-Shipping.exe",
    )
    monkeypatch.setenv("PROGRAMFILES", str(pf))
    monkeypatch.setenv("PROGRAMDATA", str(tmp_path / "empty-pd"))
    assert uefn_editor_launch()[0] == str(exe)


def test_uefn_editor_launch_legacy_engine_exe(tmp_path, monkeypatch) -> None:
    pf = tmp_path / "pf"
    exe = _touch_editor(
        pf / "Epic Games" / "Fortnite",
        "Engine",
        "Binaries",
        "Win64",
        "UnrealEditorFortnite.exe",
    )
    monkeypatch.setenv("PROGRAMFILES", str(pf))
    monkeypatch.setenv("PROGRAMDATA", str(tmp_path / "empty-pd"))
    assert uefn_editor_launch()[0] == str(exe)


def test_uefn_editor_launch_shipping_beats_legacy(tmp_path, monkeypatch) -> None:
    pf = tmp_path / "pf"
    root = pf / "Epic Games" / "Fortnite"
    shipping = _touch_editor(
        root,
        "FortniteGame",
        "Binaries",
        "Win64",
        "UnrealEditorFortnite-Win64-Shipping.exe",
    )
    _touch_editor(root, "Engine", "Binaries", "Win64", "UnrealEditorFortnite.exe")
    monkeypatch.setenv("PROGRAMFILES", str(pf))
    monkeypatch.setenv("PROGRAMDATA", str(tmp_path / "empty-pd"))
    assert uefn_editor_launch()[0] == str(shipping)


@pytest.mark.pc_only("UEFN launches on the PC")
def test_launch_uefn_project_uses_editor(tmp_path, monkeypatch) -> None:
    import frontend.window_view as wv

    island = tmp_path / "Demo.uefnproject"
    island.write_text("{}", encoding="utf-8")
    exe = r"C:\Epic\Fortnite\FortniteGame\Binaries\Win64\UnrealEditorFortnite-Win64-Shipping.exe"
    extra = ["-obfuscationid=abc"]
    started: list[tuple] = []
    monkeypatch.setattr(wv, "uefn_editor_launch", lambda: (exe, extra))
    monkeypatch.setattr(wv, "uefnproject_path", lambda: island)
    monkeypatch.setattr(
        wv,
        "_start_uefn",
        lambda editor, project=None, extra=None: started.append(
            (editor, str(project) if project else "", extra)
        ),
    )
    assert launch_uefn_project() == {"ok": True, "exe": exe, "path": str(island)}
    assert started == [(exe, str(island), extra)]


@pytest.mark.pc_only("UEFN runs on the PC")
def test_close_uefn_kills_when_no_window(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(wv, "_request_uefn_close", lambda: 0)
    monkeypatch.setattr(wv, "_kill_uefn_editor", lambda: True)
    monkeypatch.setattr(
        wv,
        "_start_uefn",
        lambda *_a, **_k: (_ for _ in ()).throw(AssertionError("close must not launch")),
    )
    assert close_uefn() == {"ok": True, "graceful": False, "killed": True}


@pytest.mark.pc_only("UEFN runs on the PC")
def test_close_uefn_graceful_skips_kill(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(wv, "_request_uefn_close", lambda: 1)
    monkeypatch.setattr(wv, "_wait_uefn_exit", lambda _timeout: True)
    monkeypatch.setattr(
        wv,
        "_kill_uefn_editor",
        lambda: (_ for _ in ()).throw(AssertionError("taskkill after a clean close")),
    )
    assert close_uefn() == {"ok": True, "graceful": True, "killed": False}


@pytest.mark.pc_only("UEFN runs on the PC")
def test_restart_uefn_project_kills_then_launches(tmp_path, monkeypatch) -> None:
    import frontend.window_view as wv

    island = tmp_path / "Demo.uefnproject"
    island.write_text("{}", encoding="utf-8")
    exe = r"C:\Epic\Fortnite\FortniteGame\Binaries\Win64\UnrealEditorFortnite-Win64-Shipping.exe"
    order: list[str] = []
    monkeypatch.setattr(wv, "_request_uefn_close", lambda: 0)
    monkeypatch.setattr(wv, "_kill_uefn_editor", lambda: order.append("kill") or True)
    monkeypatch.setattr(wv, "uefn_editor_launch", lambda: (exe, []))
    monkeypatch.setattr(wv, "uefnproject_path", lambda: island)
    monkeypatch.setattr(
        wv,
        "_start_uefn",
        lambda editor, project=None, extra=None: order.append(f"start:{editor}:{project}"),
    )
    out = restart_uefn_project()
    assert out["ok"] is True and out["killed"] is True
    assert order == ["kill", f"start:{exe}:{island}"]


@pytest.mark.pc_only("UEFN runs on the PC")
def test_wait_uefn_ready_times_out(monkeypatch) -> None:
    import frontend.window_view as wv

    monkeypatch.setattr(
        "backend.bridge.client.listener_get_health",
        lambda *_a, **_k: None,
    )
    monkeypatch.setattr("time.sleep", lambda _s: None)
    out = wv.wait_uefn_ready(timeout=1.0)
    assert out["ok"] is False
    assert "timed out" in out["error"]


@pytest.mark.skipif(sys.platform != "win32", reason="Windows monitors")
def test_monitors_survive_another_modules_monitorinfo_argtypes():
    """Another module set the shared user32's GetMonitorInfoW argtypes to its own struct;
    the screen list read the same shared function and fell back to one 1920x1080 screen."""
    import ctypes
    from ctypes import wintypes

    import frontend.window_view as wv

    class OtherInfo(ctypes.Structure):
        _fields_ = [("cbSize", ctypes.c_ulong), ("rcMonitor", wintypes.RECT), ("rcWork", wintypes.RECT), ("dwFlags", ctypes.c_ulong)]

    shared = ctypes.windll.user32.GetMonitorInfoW
    before = shared.argtypes
    shared.argtypes = [wintypes.HMONITOR, ctypes.POINTER(OtherInfo)]
    try:
        width = ctypes.windll.user32.GetSystemMetrics(0)  # SM_CXSCREEN: the primary's width
        assert wv._monitors()[0][2] == width
    finally:
        shared.argtypes = before


def test_launcher_windows_are_ours_under_backend(monkeypatch) -> None:
    import os

    import frontend.window_view as wv

    parent = os.getppid()
    monkeypatch.setattr(wv, "_hwnd_pid", lambda hwnd: parent if hwnd == 77 else 1)
    monkeypatch.delenv("UEFN_DUCKY_NATIVE_CHILD", raising=False)
    assert not wv._is_our_hwnd(77)
    monkeypatch.setenv("UEFN_DUCKY_NATIVE_CHILD", "1")
    assert wv._is_our_hwnd(77)  # the launcher's window is the panel's
    assert not wv._is_our_hwnd(5)


# --------------------------------------------------------------------------- macOS: UEFN is on the PC


@pytest.fixture
def mac(monkeypatch):
    import subprocess

    from frontend import ducky_link

    monkeypatch.setattr(sys, "platform", "darwin")
    monkeypatch.setattr(ducky_link, "list_duckies", lambda: {"ok": True, "devices": [
        {"keyId": "k_me", "name": "Tas's Mac", "live": True, "mine": True},
        {"keyId": "k_pc", "name": "Tas's PC", "live": True, "mine": False},
        {"keyId": "k_old", "name": "Old laptop", "live": False, "mine": False},
    ]})

    def no_process(*_a, **_kw):
        raise AssertionError("a Mac must never start or kill UEFN")

    monkeypatch.setattr(subprocess, "Popen", no_process)
    monkeypatch.setattr(subprocess, "run", no_process)


@pytest.mark.parametrize("call", [launch_uefn_project, close_uefn, restart_uefn_project])
def test_on_a_mac_uefn_calls_point_to_the_pcs_ducky(mac, call) -> None:
    out = call()
    assert out["ok"] is False
    assert out["error"] == "UEFN runs on Windows. Open your PC’s Ducky (Duckies → Tas's PC) and run it there."
    assert out["open_remote"] == [{"key_id": "k_pc", "name": "Tas's PC"}]


def test_on_a_mac_signed_out_still_says_where_uefn_runs(monkeypatch) -> None:
    from frontend import ducky_link
    from frontend.window_view import uefn_on_pc, wait_uefn_ready

    monkeypatch.setattr(sys, "platform", "darwin")

    def signed_out():
        raise ducky_link.LinkError("Sign in to your Ducky account on this UEFN Ducky first.")

    monkeypatch.setattr(ducky_link, "list_duckies", signed_out)
    assert uefn_on_pc() == {"ok": False, "open_remote": [],
                            "error": "UEFN runs on Windows. Open your PC’s Ducky (Duckies → your PC) and run it there."}
    assert wait_uefn_ready(timeout=60)["ok"] is False  # answers at once, no 60 s poll


def test_uefn_on_pc_is_none_off_macos(monkeypatch) -> None:
    from frontend.window_view import uefn_on_pc

    for platform in ("win32", "linux"):
        monkeypatch.setattr(sys, "platform", platform)
        assert uefn_on_pc() is None
