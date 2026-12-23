"""github_builds: a platform that passed is never built again; a failed one only after a fix."""
from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import github_builds as gb  # noqa: E402


def job(name: str, status: str = "completed", conclusion: str = "success") -> dict:
    return {"name": name, "status": status, "conclusion": conclusion}


def test_each_job_counts_for_its_platform() -> None:
    assert gb.platform_of("linux build (x86_64)") == "linux"
    assert gb.platform_of("linux flatpak (x86_64)") == "linux"
    assert gb.platform_of("apt + dnf repos") == "linux"
    assert gb.platform_of("macos build (arm64)") == "macos"
    assert gb.platform_of("windows build (arm64)") == "windows"
    assert gb.platform_of("release version") is None


def test_one_failed_job_fails_only_its_platform() -> None:
    jobs = [job("release version"), job("linux build (x86_64)", conclusion="cancelled"),
            job("linux build (aarch64)", conclusion="failure"), job("macos build (arm64)"),
            job("macos build (x64)", "in_progress", ""), job("windows build (arm64)"),
            job("linux flatpak (x86_64)", conclusion="skipped")]
    assert gb.platform_results(jobs) == {"linux": "failed", "macos": "running", "windows": "ok"}


def test_a_run_for_one_platform_says_nothing_of_the_others() -> None:
    jobs = [job("release version"), job("linux build (x86_64)"), job("macos build (arm64)", conclusion="skipped")]
    assert gb.platform_results(jobs) == {"linux": "ok"}


def test_the_version_job_failing_fails_the_run() -> None:
    jobs = [job("release version", conclusion="failure"), job("linux build (x86_64)", conclusion="skipped")]
    assert set(gb.platform_results(jobs).values()) == {"failed"}


def test_a_failed_poll_keeps_waiting(monkeypatch) -> None:
    """One `gh run view` error is a GitHub blip, not a build result: the wait asks again."""
    def down(*args: str) -> str:
        raise gb.subprocess.CalledProcessError(1, ["gh", *args])
    monkeypatch.setattr(gb, "gh", down)
    assert gb.poll("7") == {}
    monkeypatch.setattr(gb, "gh", lambda *a: '{"jobs": [{"name": "linux build (x86_64)", "status": "completed", "conclusion": "success"}]}')
    assert gb.poll("7") == {"linux": "ok"}


def test_the_whole_release_is_ok_once_it_published() -> None:
    """mode=release: a failed job fails it at once, and a bump after the upload never does."""
    building = [job("release version"), job("windows tests", "in_progress", ""), job("macos build (x64)")]
    assert gb.release_result(building) == ("running", [])
    assert gb.release_result([*building, job("windows installer check", conclusion="failure")]) == ("failed", ["windows installer check"])
    live = [job("windows tests"), job(gb.PUBLISH_JOB), job("AUR + Flathub bumps", conclusion="failure")]
    assert gb.release_result(live, run_ended=True) == ("ok", [])
    # A job the run skipped (a needed one never ran) leaves nothing published.
    assert gb.release_result([job(gb.PUBLISH_JOB, conclusion="skipped")], run_ended=True)[0] == "failed"


def test_the_failure_excerpt_ends_at_the_first_error_not_at_the_jobs_cleanup() -> None:
    log = "\n".join([*(f"2026-12-10T05:33:0{i % 10}.0Z step line {i}" for i in range(50)),
                     "2026-12-10T05:33:10.5Z ##[error]AADSTS700213: No matching federated identity record",
                     *(f"2026-12-10T05:33:1{i}.0Z Post job cleanup {i}" for i in range(5))])
    lines = gb.failure_excerpt(log)
    assert lines[0] == "##[error]AADSTS700213: No matching federated identity record"
    assert lines[-1] == lines[0] and "step line 49" in lines and not any("cleanup" in line for line in lines)
    assert gb.failure_excerpt("") == ["..."]


def test_job_lines_say_each_jobs_state_and_minutes() -> None:
    """What the release workflow's step reads to report each job to the chat."""
    import calendar

    now = calendar.timegm((2026, 12, 10, 5, 40, 0))
    jobs = [
        {"name": "linux tests", "status": "completed", "conclusion": "success",
         "startedAt": "2026-12-10T04:57:29Z", "completedAt": "2026-12-10T05:24:19Z"},
        {"name": "windows tests", "status": "in_progress", "conclusion": "",
         "startedAt": "2026-12-10T04:58:11Z", "completedAt": "0001-01-01T00:00:00Z"},
        {"name": "publish to the Store", "status": "queued", "conclusion": "", "startedAt": "", "completedAt": ""},
    ]
    assert gb.job_lines(jobs, now) == [
        "JOB|success|27|linux tests", "JOB|in_progress|42|windows tests", "JOB|queued|0|publish to the Store"]


def test_the_release_job_names_are_the_workflows() -> None:
    import yaml

    jobs = yaml.safe_load((gb.ROOT / ".github" / "workflows" / "store-publish.yml").read_text(encoding="utf-8"))["jobs"]
    assert jobs["publish"]["name"] == gb.PUBLISH_JOB
    assert {jobs["macos-bumps"]["name"], jobs["linux-bumps"]["name"]} == set(gb.AFTER_PUBLISH)
    assert all(job["needs"] == ["publish"] for job in (jobs["macos-bumps"], jobs["linux-bumps"]))


def test_passed_is_kept_and_failed_is_rebuilt_only_after_a_fix() -> None:
    state = {"platforms": {
        "linux": {"run": "3", "sha": "a", "result": "failed"},
        "macos": {"run": "3", "sha": "a", "result": "ok"},
        "windows": {"run": "3", "sha": "a", "result": "running"},
    }}
    assert gb.to_dispatch(state, "a") == []  # no fix yet: never the same failure again
    assert gb.to_dispatch(state, "b") == ["linux"]  # the fix: Linux alone
    assert gb.to_dispatch({"platforms": {}}, "a") == list(gb.PLATFORMS)


def test_a_cancelled_build_is_dispatched_again_on_the_same_commit() -> None:
    """The local tests failed and cancelled the runs still building; a re-run builds them again."""
    state = {"platforms": {
        "linux": {"run": "4", "sha": "a", "result": "running"},
        "macos": {"run": "3", "sha": "a", "result": "ok"},
        "windows": {"run": "4", "sha": "a", "result": "running"},
    }}
    runs = gb.running_runs(state)
    assert runs == ["4"]
    gb.forget_runs(state, runs)
    assert gb.to_dispatch(state, "a") == ["linux", "windows"]  # macOS passed and is kept


def start_after(monkeypatch, tmp_path, jobs: list[dict], version: str = "1.2.552") -> list[str]:
    """What release-start asks GitHub for when macOS's last run, 1.2.552 on commit `old`, has
    these jobs and main is at `new`."""
    import json

    did: list[str] = []
    status = ["in_progress"]

    def github(*args: str) -> str:
        if args[0] == "api":
            if "/check-runs/7/" in args[1]:
                return "The job was not acquired by Runner of type hosted even after multiple attempts\n"
            return "new\n" if args[1].endswith("/commits/main") else ""
        if args[:2] == ("run", "view"):
            return json.dumps({"status": status[0], "jobs": jobs})
        if args[:2] == ("run", "list"):
            ids = [9, 10] if "dispatch" in did else [9]
            return json.dumps([{"databaseId": i, "displayTitle": gb.run_title(version, "macos")} for i in ids])
        did.append("dispatch" if args[0] == "workflow" else " ".join(args[1:]))
        return ""

    def cancel(*_args, **_kwargs) -> None:
        did.append("cancel")
        status[0] = "completed"

    monkeypatch.setattr(gb, "gh", github)
    monkeypatch.setattr(gb.subprocess, "run", cancel)
    monkeypatch.setattr(gb.time, "sleep", lambda _s: None)
    monkeypatch.setattr(gb, "migration_warning", lambda *_a: "")
    monkeypatch.setattr(gb, "notes_inputs", lambda _v: [])
    monkeypatch.setattr(gb, "RELEASE_RUN", tmp_path / "release-github-run")
    gb.release_run_file("macos").write_text("9 old 1.2.552\n", encoding="utf-8")
    gb.release_start(version, "macos")
    return did


def test_a_job_github_had_no_machine_for_runs_again_alone(monkeypatch, tmp_path, capsys) -> None:
    """Dec 22 2026: one Mac row waited 2 h 45 min for a machine GitHub never had. Main had moved
    meanwhile (another system's version commit), so all of macOS started over. That evening the
    arm64 build lost its machine twice, and each time four tests still running were cancelled."""
    starved = {**job("walls · native-arm64", conclusion="cancelled"), "databaseId": 7, "steps": []}
    passed = {**job("walls · vm-x64"), "databaseId": 1, "steps": [{}]}
    running = {**job("walls · lib-arm64", "in_progress", ""), "databaseId": 2, "steps": [{}]}
    summary = {**job("walls · summary", conclusion="failure"), "databaseId": 3, "steps": [{}]}
    broken = {**job("macos build (arm64)", conclusion="failure"), "databaseId": 4, "steps": [{}]}
    by_hand = {**job("walls · native-x64", conclusion="cancelled"), "databaseId": 5, "steps": []}

    assert start_after(monkeypatch, tmp_path, [passed, running, starved]) == []
    assert "runs again once these end: walls · lib-arm64" in capsys.readouterr().out
    for version in ("1.2.552", "1.2.553"):  # the workflow started again asks for the next version
        assert start_after(monkeypatch, tmp_path, [passed, starved, summary], version) == ["cancel", "rerun 9 --failed"]
        assert gb.last_release_run("macos") == ("9", "old", "1.2.552")
    capsys.readouterr()
    # The workflow's step reads this off release-status: wait and run it again, no fixer ducky.
    for jobs, told in (([passed, running, starved], True), ([passed, starved, broken], False), ([passed, running], False)):
        start_after(monkeypatch, tmp_path, jobs)
        gb.release_run_file("macos").write_text("9 old 1.2.552\n", encoding="utf-8")
        capsys.readouterr()
        gb.release_status("1.2.552", "macos")
        assert ("ONLY_NO_MACHINE" in capsys.readouterr().out.splitlines()) is told
    # A real failure beside it, or a job someone cancelled: main's new commit gets a new run.
    assert start_after(monkeypatch, tmp_path, [passed, starved, broken]) == ["cancel", "dispatch"]
    assert start_after(monkeypatch, tmp_path, [passed, by_hand]) == ["cancel", "dispatch"]
    assert "nothing to fix" in gb.job_failure_lines(starved)


def test_a_release_still_going_is_followed_never_replaced(monkeypatch, tmp_path) -> None:
    """Dec 22 2026: the PC restarted two hours into the macOS release. Main had moved and the next
    version was 1.2.553 by then, so starting the workflow again would have cancelled that run."""
    passed = {**job("walls · vm-x64"), "databaseId": 1, "steps": [{}]}
    running = {**job("walls · lib-arm64", "in_progress", ""), "databaseId": 2, "steps": [{}]}
    broken = {**job("macos build (arm64)", conclusion="failure"), "databaseId": 4, "steps": [{}]}
    published = job(gb.PUBLISH_JOB)

    for version in ("1.2.552", "1.2.553"):
        assert start_after(monkeypatch, tmp_path, [passed, running], version) == []
        assert gb.last_release_run("macos") == ("9", "old", "1.2.552")
    # A failed run is still replaced by the fix, and a published one by the next version.
    assert start_after(monkeypatch, tmp_path, [passed, running, broken]) == ["cancel", "dispatch"]
    assert start_after(monkeypatch, tmp_path, [passed, published], "1.2.553") == ["dispatch"]
    assert gb.last_release_run("macos") == ("10", "new", "1.2.553")


def test_release_start_names_a_ducky_db_upgrade(monkeypatch) -> None:
    """A new ducky.db step is one-way for every PC that runs it: release-start says so (Dec 2026:
    1.2.544's schema 29 left PCs rolled back to 1.2.542 unable to open their projects)."""
    calls: list[tuple[str, ...]] = []

    def github(*args: str) -> str:
        calls.append(args)
        if "/commits?" in args[1]:
            return '[{"sha": "bump1"}]'
        return "ducky_app/backend/store/migrations/0030_x.sql\nducky_app/frontend/app.py\n"

    monkeypatch.setattr(gb, "gh", github)
    line = gb.migration_warning("1.2.546", "main9")
    assert line.startswith("WARNING: release 1.2.546 upgrades ducky.db (0030_x.sql)."), line
    assert "path=ducky_app/frontend/__init__.py" in calls[0][1] and calls[1][1].endswith("/compare/bump1...main9")
    monkeypatch.setattr(gb, "gh", lambda *a: '[{"sha": "b"}]' if "/commits?" in a[1] else "ducky_app/frontend/app.py\n")
    assert gb.migration_warning("1.2.546", "main9") == ""

    def down(*args: str) -> str:
        raise gb.subprocess.CalledProcessError(1, ["gh", *args])

    monkeypatch.setattr(gb, "gh", down)
    assert gb.migration_warning("1.2.546", "main9").startswith("release 1.2.546: could not check main")


def test_release_start_sends_the_notes_written_for_its_version(monkeypatch, tmp_path) -> None:
    """The upload runs on GitHub, which never sees the notes written on this PC: release-start
    sends them as the run's inputs, and none for another version (Dec 10 2026: 1.2.546's
    drafts from the newest commits left out the memory work)."""
    import json

    import publish_app

    items = [{"kind": "improved", "text": "Uses much less memory"}]
    path = tmp_path / "release_notes.json"
    path.write_text(json.dumps({"version": "1.2.546", "notes": "Less memory.", "items": items}), encoding="utf-8")
    monkeypatch.setattr(publish_app, "WRITTEN_NOTES", path)
    assert gb.notes_inputs("1.2.546") == ["-f", "notes=Less memory.", "-f", f"notes_items={json.dumps(items)}"]
    assert gb.notes_inputs("1.2.547") == []
