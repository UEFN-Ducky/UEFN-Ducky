"""A busy PC: the health report says what the PC was short of during the window's freezes."""

from __future__ import annotations

from frontend import busy_pc


def test_the_health_report_says_what_the_pc_was_short_of() -> None:
    rows = [{"pc_gpu": 0.96, "pc_cpu": 36.0, "pc_free_gb": 12.2}, {"pc_gpu": 0.97, "pc_cpu": 40.0, "pc_free_gb": 11.0},
            {"duration_ms": 300}]
    assert busy_pc.freeze_cause(rows) == ("During them the graphics card was 97% full, the CPU 40% busy "
                                          "and 12.2 GB of memory was free.")
    assert busy_pc.freeze_cause([{"pc_cpu": 91.0}]) == "During them the CPU 91% busy."
    assert busy_pc.freeze_cause([{"duration_ms": 300}]) == ""


def test_the_health_report_says_what_the_window_sent_with_its_freezes() -> None:
    rows = [{"blocked_ms": 0, "panel": "road-network:main", "light": True},
            {"blocked_ms": 12, "panel": "road-network:main"},
            {"blocked_ms": 361, "panel": "kanban:board", "pc_soft": 1.0, "pc_gpu": 0.93},
            {"blocked_ms": True}, {"duration_ms": 300}]  # a wrong type and an older window's row: not counted
    assert busy_pc.freeze_cause(rows) == (
        "During them the graphics card was 93% full. "
        "The page itself was busy in 1 of 3; in the others it waited for the screen. "
        "With the road-network:main panel on screen: 2. "
        "Drawn without the graphics card: 1. In light drawing: 1.")
    assert busy_pc.freeze_cause([{"blocked_ms": 0}]) == (
        "The page itself was busy in 0 of 1; in the others it waited for the screen.")


def test_a_restart_does_not_carry_the_no_gpu_drawing(monkeypatch) -> None:
    from frontend import app_versions

    monkeypatch.setenv("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", "--disable-features=X --disable-gpu")
    assert app_versions.hand_off_env()["WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"] == "--disable-features=X"
    monkeypatch.setenv("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", "--disable-gpu")
    assert "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS" not in app_versions.own_start_env()  # the next start decides
