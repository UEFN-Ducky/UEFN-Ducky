"""Member-turn admission: the Python side gives the same line and warning text the Rust
unit test in `api/health_admission.rs` asserts (admission has no panel method to call
across, so both sides check one fixed expectation).

Made-up memory figures only; nothing reads this PC's processes.
"""

from __future__ import annotations

from frontend.ui_web import admission

ROWS = [{"name": "chrome", "gb": 6.2}, {"name": "UEFN Ducky + agents", "gb": 1.9}]
# The same strings `the_default_line_and_one_warning_per_spell` asserts in Rust.
FIRST = ("Low RAM: 0.6 GB of 16 GB free. Biggest users: chrome 6.2 GB, UEFN Ducky + agents 1.9 GB. "
         "Agent turns still start (warning line 2.4 GB).")
NO_TOTAL = "Low RAM: 0.5 GB free. Agent turns still start (warning line 6 GB)."


def test_default_line():
    assert admission.default_min_free_gb(8) == 1.5
    assert admission.default_min_free_gb(16) == 2.4
    assert admission.default_min_free_gb(64) == 6.0


def test_one_warning_per_spell(monkeypatch):
    pushed: list[dict] = []
    free = {"gb": 3.0}
    total = {"gb": 16.0}
    monkeypatch.setattr(admission, "_read_free", lambda: free["gb"])
    monkeypatch.setattr(admission, "min_free_gb", lambda: 2.4 if total["gb"] else 6.0)
    monkeypatch.setattr(admission, "_total_gb", lambda: total["gb"])
    monkeypatch.setattr(admission, "biggest_users", lambda: ROWS if total["gb"] else [])
    monkeypatch.setattr(admission, "_role", lambda conv_id: "member")
    monkeypatch.setattr("frontend.low_memory.uefn_growth_line", lambda rows: "")
    monkeypatch.setitem(admission._warned, "low", False)

    def turn(gb: float) -> None:
        free["gb"] = gb
        assert admission.may_start("c", "agent", push=pushed.append) is True
        assert admission.holds("c")
        admission.release("c")

    turn(3.0)
    assert pushed == []
    turn(0.6)
    assert [p["text"] for p in pushed] == [FIRST]
    assert pushed[0]["type"] == "low_memory_warning" and pushed[0]["free_gb"] == 0.6 and pushed[0]["top"] == ROWS
    turn(0.5)
    turn(5.0)
    assert len(pushed) == 1
    total["gb"] = 0.0
    turn(0.5)
    assert pushed[-1]["text"] == NO_TOTAL
    assert not admission.holds("c")


def test_person_turns_take_no_slot(monkeypatch):
    monkeypatch.setattr(admission, "_role", lambda conv_id: "member")
    for source in ("person", "stop", "answer"):
        assert admission.may_start("p", source) is True
        assert not admission.holds("p")
