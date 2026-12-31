"""required_rows: the real workflows' rows, and a row's last run read from a made-up run list."""
from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))
import required_rows as rr  # noqa: E402

SHA = "a" * 40
ROW = rr.Row("linux", "vm-data", "walls (vm-data, ubuntu)", ("data_ --skip next_",))
WHOLE = f"env:\n  COMMIT: {SHA}\n  FILTERS: data_ --skip next_\n"


@pytest.fixture(scope="module")
def rows() -> dict[str, rr.Row]:
    return {row.job: row for row in rr.release_rows()}


def job(name: str = ROW.job, conclusion: str | None = "success", run: int = 1, steps: tuple = ("x",)) -> dict:
    return {"name": name, "conclusion": conclusion, "steps": list(steps), "run": run, "sha": "b" * 40}


def test_every_system_has_its_rows_and_the_builds_beside_them(rows) -> None:
    for system in ("windows", "linux", "macos"):
        # A Mac release has one job a chip; its big rows run before it (mac_rows).
        assert sum(row.system == system and bool(row.filters) for row in rows.values()) >= (2 if system == "macos" else 6), system
    for name in ("security gate", "windows tests (checks)", "windows tests (pytest-1)", "windows tests (pytest-2)", "windows slow tests",
                 "windows build (arm64)", "windows build and sign (Setup)",
                 "linux build (x86_64)", "linux build (aarch64)", "linux flatpak (x86_64)", "macos build (x64)", "macos build (arm64)", "mac sandbox rows",
                 "linux-tests (app, ubuntu-22.04)", "linux-tests (parity, ubuntu-24.04)", "linux-rust (cargo test)", "linux-web (vitest)"):
        assert name in rows
    assert not any("${{" in name for name in rows)


def test_a_red_row_blocks_and_only_an_unsupported_one_may_pass(rows) -> None:
    mac = rows["walls · release-x64 (macos-15-intel)"]
    assert mac.blocks and not mac.may_be_unsupported and len(mac.filters) == 4
    assert rr.line(mac, rr.NEVER, "") == "macos release-x64: BLOCKS, NEVER RAN"
    assert not any(row.name in rr.mac_rows.BIG for row in rows.values())
    # `required: false` in the Windows table is no licence to be red: the row's job and the summary
    # both fail, and github_builds.gate wants "success" of the whole workflow.
    vm = rows["walls next-vm-x64"]
    assert vm.blocks and vm.may_be_unsupported
    jobs = rr.workflow("windows-tests.yml")["jobs"]
    assert "continue-on-error" not in jobs["walls-windows"] and "continue-on-error" not in jobs["walls-summary"]
    assert 'not in ("passed", "unsupported")' in str(jobs["walls-summary"]["steps"][-1]["run"])


def test_a_job_that_may_fail_says_so() -> None:
    row = rr.Row("windows", "x", "x", blocks=rr.blocks({"continue-on-error": True}))
    assert rr.line(row, rr.RED, "") == "windows x: does not block, goes live even when red, RED"
    assert rr.report([(row, rr.RED, "")])[1] == 0


def test_never_ran_red_and_green() -> None:
    said = {1: WHOLE, 2: WHOLE}
    look = lambda jobs: rr.last_run(ROW, jobs, lambda j: said[j["run"]])  # noqa: E731
    assert look([job("another row")]) == (rr.NEVER, "")
    assert look([job(conclusion="failure", run=2), job()]) == (rr.RED, f"run 2 on {SHA[:9]}")
    assert look([job(f"linux tests / {ROW.job}", run=2), job(conclusion="failure")]) == (rr.GREEN, f"run 2 on {SHA[:9]}")


def test_a_job_without_a_machine_a_skipped_and_a_running_one_never_ran() -> None:
    jobs = [job(conclusion="cancelled", steps=()), job(conclusion="skipped"), job(conclusion=None)]
    assert rr.last_run(ROW, jobs, lambda j: WHOLE)[0] == rr.NEVER


def test_a_run_of_single_cases_is_not_the_row() -> None:
    said = {2: f"env:\n  COMMIT: {SHA}\n  FILTERS: data_one\n", 1: WHOLE}
    log = lambda j: said[j["run"]]  # noqa: E731
    assert rr.last_run(ROW, [job(run=2)], log)[0] == rr.PART
    assert rr.last_run(ROW, [job(run=2), job(run=1)], log)[0] == rr.GREEN
    state, detail = rr.last_run(ROW, [job(run=2), job(run=1, conclusion="failure")], log)
    assert state == rr.RED and "only some of its cases" in detail
    assert rr.last_run(ROW, [job()], lambda j: "")[0] == rr.PART  # no log: nothing proves it whole


def test_the_big_mac_rows_say_whether_a_mac_is_needed() -> None:
    said = rr.big_lines([rr.mac_rows.Verdict("vm-x64-images", True, "green on a"), rr.mac_rows.Verdict("vm-x64-files", False, "last green on b")])
    assert said.splitlines() == ["macos vm-x64-files: needed on a Mac: yes, because last green on b",
                                 "macos vm-x64-images: needed on a Mac: no, because green on a"]


def test_never_ran_and_red_stand_first_and_fail_the_command() -> None:
    found = [(rr.Row("linux", n, n), state, "") for n, state in
             (("c", rr.GREEN), ("b", rr.RED), ("a", rr.NEVER))]
    text, code = rr.report(found)
    assert [line.split(":")[0] for line in text.splitlines()[:3]] == ["linux a", "linux b", "linux c"]
    assert code == 1
    assert rr.report(found[:1])[1] == 0
