"""github_builds: a platform that passed is never built again; a failed one only after a fix."""
from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))
import github_builds as gb  # noqa: E402


def job(name: str, status: str = "completed", conclusion: str = "success") -> dict:
    return {"name": name, "status": status, "conclusion": conclusion, "steps": [{}] if conclusion == "success" else []}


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
    # Linux is out once apt and dnf serve it too.
    up = [job(gb.PUBLISH_JOB), job(gb.REPO_JOB, "in_progress", "")]
    assert gb.release_result(up, platform="linux-arm64") == ("running", []) and gb.release_result(up, platform="macos-x64") == ("ok", [])
    assert gb.release_result([job(gb.PUBLISH_JOB), job(gb.REPO_JOB)], platform="linux-arm64") == ("ok", [])
    assert gb.release_result([job(gb.PUBLISH_JOB), job(gb.REPO_JOB, conclusion="failure")], platform="linux-x64") == ("failed", [gb.REPO_JOB])


@pytest.mark.parametrize("word", ["failure", "cancelled", "timed_out", "abandoned", "a word of tomorrow"])
def test_whatever_is_no_pass_fails_the_release(word) -> None:
    red = job("walls macos / walls · vm-x64-data-b", conclusion=word)
    assert gb.release_result([job("release version"), red]) == ("failed", [red["name"]])
    # The two jobs that only repeat it are not named beside it: the fix starts at the test.
    judges = [job(gb.TESTS_JOB, conclusion="failure"), job(gb.PUBLISH_JOB, conclusion="failure")]
    assert gb.release_result([*judges, red], run_ended=True) == ("failed", [red["name"]])
    assert gb.release_result(judges[1:], run_ended=True) == ("failed", [gb.PUBLISH_JOB])  # the upload itself failed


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
    assert (jobs["tests-passed"]["name"], jobs["intel-tests"]["name"]) == (gb.TESTS_JOB, gb.INTEL_JOB)
    called = yaml.safe_load((gb.ROOT / ".github" / "workflows" / "linux-repo.yml").read_text(encoding="utf-8"))["jobs"]
    assert f"{jobs['linux-repos']['name']} / {called['publish']['name']}" == gb.REPO_JOB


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


def start_after(monkeypatch, tmp_path, jobs: list[dict], version: str = "1.2.552", build: str = "macos-x64",
                intel: tuple[str, str, list[dict]] | None = None, took: str = "", intel_after: int = 0,
                compare: dict[str, str] | None = None) -> list[str]:
    """What release-start asks GitHub for when `build`'s last run, 1.2.552 on commit `old`, has
    these jobs and main is at `new`. `intel`: the Intel release's (run, commit, jobs), there from
    the start or after `intel_after` waits; `took`: the Intel run whose test results the last run
    was given. `compare`: GitHub's answer per `<commit>...<commit>`."""
    import json

    did: list[str] = []
    status = ["in_progress"]

    def github(*args: str) -> str:
        if args[0] == "api":
            if "/check-runs/7/" in args[1]:
                return "The job was not acquired by Runner of type hosted even after multiple attempts\n"
            if "/check-runs/70/" in args[1]:
                return "The hosted runner lost communication with the server. Anything in your workflow\n"
            if "/compare/" in args[1]:
                return (compare or {}).get(args[1].rsplit("/", 1)[1], "diverged\nother.py\n")
            return "new\n" if args[1].endswith("/commits/main") else ""
        if args[:2] == ("run", "view"):
            if intel and args[2] == intel[0]:
                return json.dumps({"status": "completed" if all(j["conclusion"] for j in intel[2]) else "in_progress", "jobs": intel[2]})
            return json.dumps({"status": status[0], "jobs": jobs})
        if args[:2] == ("run", "list"):
            ids = [9, 10] if did and did[-1].startswith("dispatch") else [9]
            return json.dumps([{"databaseId": i, "displayTitle": gb.run_title(version, build)} for i in ids])
        if args[0] == "workflow":
            assert f"platforms={build}" in args
            did.append(" ".join(["dispatch", *(a for a in args if a.startswith("tests_run="))]))
        else:
            did.append(" ".join(args[1:]))
        return ""

    def cancel(*_args, **_kwargs) -> None:
        did.append("cancel")
        status[0] = "completed"

    monkeypatch.setattr(gb, "gh", github)
    monkeypatch.setattr(gb.subprocess, "run", cancel)
    waits: list[float] = []

    def sleep(seconds: float) -> None:
        waits.append(seconds)
        if intel and len(waits) == intel_after:
            gb.release_run_file(gb.intel_name(build)).write_text(f"{intel[0]} {intel[1]} 1.2.552\n", encoding="utf-8")

    monkeypatch.setattr(gb.time, "sleep", sleep)
    monkeypatch.setattr(gb, "migration_warning", lambda *_a: "")
    monkeypatch.setattr(gb, "stop_without_mac_rows", lambda *_a: None)  # test_mac_rows.py
    monkeypatch.setattr(gb, "notes_inputs", lambda _v: [])
    monkeypatch.setattr(gb, "RELEASE_RUN", tmp_path / "release-github-run")
    if jobs:
        gb.release_run_file(build).write_text("9 old 1.2.552\n", encoding="utf-8")
        (tmp_path / f"release-github-run-{build}.tests").write_text(took + "\n", encoding="utf-8")
    if intel and not intel_after:
        gb.release_run_file(gb.intel_name(build)).write_text(f"{intel[0]} {intel[1]} 1.2.552\n", encoding="utf-8")
    gb.release_start(version, build)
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
    assert "no machine or lost it for walls · native-arm64. Run 9 runs it again once these end: walls · lib-arm64" in capsys.readouterr().out
    for version in ("1.2.552", "1.2.553"):  # the workflow started again asks for the next version
        assert start_after(monkeypatch, tmp_path, [passed, starved, summary], version) == ["cancel", "rerun 9 --failed"]
        assert gb.last_release_run("macos-x64") == ("9", "old", "1.2.552")
    capsys.readouterr()
    # The workflow's step reads this off release-status: wait and run it again, no fixer ducky.
    for jobs, told in (([passed, running, starved], True), ([passed, starved, broken], False), ([passed, running], False)):
        start_after(monkeypatch, tmp_path, jobs)
        gb.release_run_file("macos-x64").write_text("9 old 1.2.552\n", encoding="utf-8")
        capsys.readouterr()
        gb.release_status("1.2.552", "macos-x64")
        assert ("NO_FIX|GitHub had no machine or lost it for walls · native-arm64" in capsys.readouterr().out.splitlines()) is told
    # "All tests passed" and the publish job say no then, and that is nothing to fix either.
    judges = [{**job(name, conclusion="failure"), "databaseId": 8, "steps": [{}]} for name in (gb.TESTS_JOB, gb.PUBLISH_JOB)]
    assert start_after(monkeypatch, tmp_path, [passed, starved, summary, *judges]) == ["cancel", "rerun 9 --failed"]
    assert gb.no_fix_reason([passed, *judges]) == ""
    # A real failure beside it, or a job someone cancelled: main's new commit gets a new run.
    assert start_after(monkeypatch, tmp_path, [passed, starved, broken]) == ["cancel", "dispatch"]
    assert start_after(monkeypatch, tmp_path, [passed, by_hand]) == ["cancel", "dispatch"]
    assert "nothing to fix" in gb.job_failure_lines(starved)
    # A machine lost halfway: its steps ran, and it is still nothing to fix.
    lost = {**job("walls · soak-x64", conclusion="failure"), "databaseId": 70, "steps": [{}]}
    assert start_after(monkeypatch, tmp_path, [passed, running, lost]) == []
    assert start_after(monkeypatch, tmp_path, [passed, lost, summary, *judges]) == ["cancel", "rerun 9 --failed"]
    assert start_after(monkeypatch, tmp_path, [passed, lost, broken]) == ["cancel", "dispatch"]


def test_a_release_still_going_is_followed_never_replaced(monkeypatch, tmp_path) -> None:
    """Dec 22 2026: the PC restarted two hours into the macOS release. Main had moved and the next
    version was 1.2.553 by then, so starting the workflow again would have cancelled that run."""
    passed = {**job("walls · vm-x64"), "databaseId": 1, "steps": [{}]}
    running = {**job("walls · lib-arm64", "in_progress", ""), "databaseId": 2, "steps": [{}]}
    broken = {**job("macos build (arm64)", conclusion="failure"), "databaseId": 4, "steps": [{}]}
    published = job(gb.PUBLISH_JOB)

    for version in ("1.2.552", "1.2.553"):
        assert start_after(monkeypatch, tmp_path, [passed, running], version) == []
        assert gb.last_release_run("macos-x64") == ("9", "old", "1.2.552")
    # A failed run is still replaced by the fix, and a published one by the next version.
    assert start_after(monkeypatch, tmp_path, [passed, running, broken]) == ["cancel", "dispatch"]
    assert start_after(monkeypatch, tmp_path, [passed, published], "1.2.553") == ["dispatch"]
    assert gb.last_release_run("macos-x64") == ("10", "new", "1.2.553")


@pytest.mark.parametrize("arm", ["windows-arm64", "linux-arm64"])
def test_an_arm_release_takes_the_intel_tests_of_the_same_commit(monkeypatch, tmp_path, capsys, arm) -> None:
    """Most tests run on Intel machines alone: the ARM release never runs them a second time, and
    never sends a fixer after a failure the Intel release already fixes."""
    running, tested = [job("walls · vm", "in_progress", "")], [job(gb.TESTS_JOB), job("linux build (x86_64)", "in_progress", "")]
    red = [job("walls · vm", conclusion="failure")]
    # "All tests passed" beside a test that never ran is no result to take.
    dropped = [job(gb.TESTS_JOB), job("walls · native", conclusion="cancelled")]
    # The first run of a release: the Intel run of main's commit, as long as nothing failed in it.
    for intel, asked in ((("5", "new", dropped), "dispatch"), (("5", "new", running), "dispatch tests_run=5"), (("5", "new", tested), "dispatch tests_run=5"),
                         (("5", "new", red), "dispatch"), (("5", "old", running), "dispatch"), (None, "dispatch")):
        for left in tmp_path.glob("release-github-run*"):
            left.unlink()
        assert start_after(monkeypatch, tmp_path, [], build=arm, intel=intel) == [asked], intel
        assert (tmp_path / f"release-github-run-{arm}.tests").read_text(encoding="utf-8").strip() == asked.partition("tests_run=")[2]
    capsys.readouterr()

    # The Intel tests failed: nothing to fix here. Wait, then follow what Intel does.
    waits = {**job(gb.INTEL_JOB, conclusion="failure"), "databaseId": 4, "steps": [{}]}
    built = {**job("linux build (aarch64)"), "databaseId": 1, "steps": [{}]}
    assert start_after(monkeypatch, tmp_path, [built, waits], build=arm, intel=("5", "old", red), took="5") == []
    assert "waiting for its fix" in capsys.readouterr().out
    # Intel ran its failed jobs again (no fix needed): the same results are asked for once more.
    assert start_after(monkeypatch, tmp_path, [built, waits], build=arm, intel=("5", "old", running), took="5") == ["cancel", "rerun 9 --failed"]
    # Intel's fix landed and runs on main's commit: this release starts over on it.
    assert start_after(monkeypatch, tmp_path, [built, waits], build=arm, intel=("6", "new", running), took="5") == ["dispatch tests_run=6"]
    # Main moved past Intel's fix. Dec 23 2026, found in a rehearsal: another build had committed its
    # version there, the commits never matched and the ARM release waited for ever.
    version_only = {"fix...new": f"ahead\n{gb.VERSION_FILE}\n"}
    stuck = {"build": arm, "took": "5"}
    assert start_after(monkeypatch, tmp_path, [built, waits], intel=("6", "fix", running), compare=version_only, **stuck) == ["dispatch tests_run=6"]
    # With other code on main as well, this release runs every test itself.
    more = {"fix...new": f"ahead\n{gb.VERSION_FILE}\nducky_app/x.py\n"}
    assert start_after(monkeypatch, tmp_path, [built, waits], intel=("6", "fix", running), compare=more, **stuck) == ["dispatch"]
    # The fix failed too: still Intel's to mend.
    for changed in (version_only, more):
        assert start_after(monkeypatch, tmp_path, [built, waits], intel=("6", "fix", red), compare=changed, **stuck) == []
    # A failure of its own beside it is this release's to fix.
    broken = {**job("walls · native-arm64", conclusion="failure"), "databaseId": 6, "steps": [{}]}
    assert gb.no_fix_reason([built, waits, broken]) == "" and gb.no_fix_reason([built, waits]) == gb.NO_INTEL_TESTS


def test_the_m_chip_mac_never_waits_for_intel(monkeypatch, tmp_path, capsys) -> None:
    """Dec 28 2026: the M chip build was green and then waited 5 to 7 hours for the Intel Mac's rows."""
    arm = "macos-arm64"
    running, red = [job("walls · vm", "in_progress", "")], [job("walls · vm", conclusion="failure")]
    for with_intel in ("", "yes"):
        monkeypatch.setenv("WITH_INTEL", with_intel)
        for intel in (("5", "new", running), ("5", "new", red), None):
            for left in tmp_path.glob("release-github-run*"):
                left.unlink()
            assert start_after(monkeypatch, tmp_path, [], build=arm, intel=intel) == ["dispatch"], intel
            assert gb.intel_run(arm, "new") == ""
    assert "Intel" not in (said := capsys.readouterr().out) and "after 10 minutes" not in said
    # A run from before still failed at that wait: its own version repeats it, the next one starts anew.
    waits = {**job(gb.INTEL_JOB, conclusion="failure"), "databaseId": 4, "steps": [{}]}
    for intel in (("5", "old", red), ("6", "new", running)):
        assert start_after(monkeypatch, tmp_path, [waits], "1.2.553", build=arm, intel=intel, took="5") == ["dispatch"]
        assert start_after(monkeypatch, tmp_path, [waits], "1.2.552", build=arm, intel=intel, took="5")[-1] == "rerun 9 --failed"


def test_all_six_started_at_once_still_share_the_intel_tests(monkeypatch, tmp_path, capsys) -> None:
    """"All six" starts every release in the same moment, so all six show above the chat: the
    Windows and Linux ARM ones wait for their Intel run to exist instead of being started later."""
    running = [job("walls · vm", "in_progress", "")]

    def fresh(build: str, **more) -> list[str]:
        for left in tmp_path.glob("release-github-run*"):
            left.unlink()
        capsys.readouterr()
        return start_after(monkeypatch, tmp_path, [], build=build, **more)

    for arm in ("windows-arm64", "linux-arm64"):
        monkeypatch.delenv("WITH_INTEL", raising=False)
        assert fresh(arm, intel=("5", "new", running), intel_after=3) == ["dispatch"], "started alone: it waits for nobody"
        monkeypatch.setenv("WITH_INTEL", "yes")
        assert fresh(arm, intel=("5", "new", running), intel_after=3) == ["dispatch tests_run=5"]
        assert fresh(arm) == ["dispatch"]
        assert f"no {gb.intel_name(arm)} release of new after 10 minutes: this one runs its tests too" in capsys.readouterr().out
    assert fresh("macos-x64") == ["dispatch"] and "after 10 minutes" not in capsys.readouterr().out, "Intel never waits"


def test_the_intel_tests_job_waits_for_that_commits_run(monkeypatch) -> None:
    import json

    def run(*views: dict, title: str = "release linux-x64 1.2.553", sha: str = "abc") -> None:
        left = list(views)
        monkeypatch.setattr(gb, "gh", lambda *_a: json.dumps({"headSha": sha, "displayTitle": title, **left.pop(0)}))
        monkeypatch.setattr(gb.time, "sleep", lambda _s: None)
        gb.intel_tests("linux-arm64", "5", "abc")
        assert not left

    going = {"status": "in_progress", "jobs": [job("linux tests", "in_progress", "")]}
    run(going, going, {"status": "in_progress", "jobs": [job(gb.TESTS_JOB), job("publish to the Store", "queued", "")]})
    with pytest.raises(SystemExit, match="did not all pass"):
        run(going, {"status": "completed", "jobs": [job("linux tests", conclusion="failure"), job(gb.TESTS_JOB, conclusion="skipped")]})
    # Dec 28 2026: "all tests passed" was green beside one red row and three that never got a
    # machine, and this wait believed it. Each test speaks for itself.
    for name, word in (("walls · data-b", "failure"), ("walls · native", "cancelled"), ("walls · lib", "abandoned"), ("walls · x", "a word of tomorrow")):
        beside = [job(gb.TESTS_JOB), job(name, conclusion=word), job("linux build (x86_64)")]
        with pytest.raises(SystemExit, match=f"did not all pass: {name}: {word}"):
            run({"status": "in_progress", "jobs": beside}, {"status": "completed", "jobs": beside})
    with pytest.raises(SystemExit, match="walls · data-b: never ran"):  # passed, without a single step
        run({"status": "completed", "jobs": [job(gb.TESTS_JOB), {**job("walls · data-b"), "steps": []}]})
    with pytest.raises(SystemExit, match="none says so"):  # every test green, and no word on the whole
        run({"status": "completed", "jobs": [job("linux tests")]})
    # One started again after that word: wait for it. Its build and upload are never this wait's business.
    still = {"status": "in_progress", "jobs": [job(gb.TESTS_JOB), job("walls · data-b", "in_progress", "")]}
    run(still, {"status": "completed", "jobs": [
        job(gb.TESTS_JOB), job("walls · data-b"), job("linux tests (arm)", conclusion="skipped"), job("linux build (x86_64)", conclusion="failure"),
        job("windows installer check", conclusion="failure"), job(gb.PUBLISH_JOB, conclusion="failure"), job(gb.REPO_JOB, conclusion="failure"),
        job(gb.AFTER_PUBLISH[0], conclusion="failure")]})
    # Only a version commit in between: the same code. Anything else is not.
    monkeypatch.setattr(gb, "same_code", lambda tested, commit: (tested, commit) in (("abc", "abc"), ("old", "abc")))
    run({"status": "in_progress", "jobs": [job(gb.TESTS_JOB)]}, sha="old")
    for wrong in ({"title": "release macos-x64 1.2.553"}, {"title": "release linux-arm64 1.2.553"}, {"sha": "def"}):
        with pytest.raises(SystemExit, match="not linux-x64's release of abc"):
            run(going, **wrong)


def test_a_release_on_the_store_only_finishes_its_last_jobs(monkeypatch, tmp_path) -> None:
    """The upload is done and the apt + dnf lists failed: a new run would be refused by the Store."""
    left = {**job(gb.REPO_JOB, conclusion="failure"), "databaseId": 4, "steps": [{}]}
    for version in ("1.2.552", "1.2.553"):
        assert start_after(monkeypatch, tmp_path, [job(gb.PUBLISH_JOB), left], version, build="linux-x64") == ["cancel", "rerun 9 --failed"]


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
