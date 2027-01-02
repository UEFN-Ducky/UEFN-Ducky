"""The release's GitHub builds (Linux, macOS, Windows arm64), one platform at a time.

    py -3 release/github_builds.py start <version>   # dispatch what has no good build yet
    py -3 release/github_builds.py wait <version>    # wait; download them all, or name what failed
    py -3 release/github_builds.py cancel <version>  # the local tests failed: stop what still builds

The whole release on GitHub (tests, builds, signing and the Store upload in one run). Windows,
Linux and macOS on Intel and on ARM are six releases, each its own run and version; <build> is
one of windows-x64, windows-arm64, linux-x64, linux-arm64, macos-x64, macos-arm64:

    py -3 release/github_builds.py release-start <version> <build>  # dispatch it for main's commit
                            # (WITH_INTEL=yes: a Windows or Linux ARM one started in the same moment as the Intel one)
    py -3 release/github_builds.py release-wait <version> <build>   # wait until it published, or name what failed
    py -3 release/github_builds.py release-status <version> <build> # one look: a line per job, then RESULT=

Inside that run:

    python release/github_builds.py one-build <build>    # its first step: it is one of the six
    python release/github_builds.py intel-tests <build>  # an ARM run waits for TESTS_RUN's test results
    python release/github_builds.py tests-gate <build>   # "all tests passed": NEEDS says every test passed
    python release/github_builds.py gate <build>         # the publish job: NEEDS says every job passed

A platform that passed stays passed for the whole release: it is never built again. A failed
one is built again only once a fix is on main (its run's commit is not main any more), and
then on its own. Nothing is retried blindly: the release's fix step mends the failure first.
"""
from __future__ import annotations

import calendar
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
STATE = Path(os.environ.get("LOCALAPPDATA", Path.home())) / "UEFN-Ducky" / "release-builds.json"
LINUX_RUN = STATE.with_name("release-linux-run")
PLATFORMS = ("linux", "macos", "windows")
ARTIFACTS = {
    "linux": [("linux-dist-x86_64", "dist/linux"), ("linux-dist-aarch64", "dist/linux"),
              ("linux-dist-flatpak", "dist/linux"), ("linux-repo", "dist/linux-repo")],
    "macos": [("macos-dist-arm64", "dist/macos"), ("macos-dist-x64", "dist/macos")],
    "windows": [("windows-arm64-onedir", "dist/arm64/UEFN-Ducky-{version}")],
}


# The jobs of a run that every build's release needs, by the names they show.
EVERY_BUILD = ("release version", "security gate")


def platform_of(job_name: str) -> str | None:
    """The platform a store-publish job builds (None: the version job and later steps)."""
    if job_name.startswith(("linux build", "linux flatpak", "apt + dnf")):
        return "linux"
    if job_name.startswith("macos build"):
        return "macos"
    if job_name.startswith("windows build"):
        return "windows"
    return None


def platform_results(jobs: list[dict]) -> dict[str, str]:
    """ok / failed / running for each platform these jobs build. The version job or the security
    gate failing fails them all; a skipped job is one this run was not asked to build."""
    out: dict[str, str] = {}
    version_failed = any(j["name"] in EVERY_BUILD and j.get("conclusion") not in (None, "", "success") for j in jobs)
    for job in jobs:
        platform = platform_of(job["name"])
        if not platform or job.get("conclusion") == "skipped":
            continue
        if job.get("status") != "completed":
            state = "running"
        elif job.get("conclusion") == "success":
            state = "ok"
        else:
            state = "failed"
        before = out.get(platform)
        if before == "failed" or state == "failed":
            out[platform] = "failed"
        elif before == "running" or state == "running":
            out[platform] = "running"
        else:
            out[platform] = "ok"
    if version_failed:
        out = {platform: "failed" for platform in out} or {platform: "failed" for platform in PLATFORMS}
    return out


def to_dispatch(state: dict, main_sha: str) -> list[str]:
    """Platforms to build now: never built, or failed with a fix on main since."""
    todo = []
    for platform in PLATFORMS:
        mine = state["platforms"].get(platform)
        if not mine or (mine.get("result") == "failed" and mine.get("sha") != main_sha):
            todo.append(platform)
    return todo


def gh(*args: str) -> str:
    return subprocess.run(["gh", *args], cwd=ROOT, check=True, capture_output=True, text=True, encoding="utf-8").stdout


def load(version: str) -> dict:
    try:
        state = json.loads(STATE.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        state = {}
    if state.get("version") != version:
        state = {"version": version, "platforms": {}}
    return state


def save(state: dict) -> None:
    STATE.parent.mkdir(parents=True, exist_ok=True)
    STATE.write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")


def run_title(version: str, platform: str = "") -> str:
    """store-publish.yml's run-name for a release: which run belongs to which system."""
    return f"release {platform or ALL_PLATFORMS} {version}"


def run_ids(title: str = "") -> set[str]:
    listed = gh("run", "list", "-w", "store-publish.yml", "-e", "workflow_dispatch", "-L", "20", "--json", "databaseId,displayTitle")
    return {str(run["databaseId"]) for run in json.loads(listed) if not title or run.get("displayTitle") == title}


def start(version: str) -> None:
    state = load(version)
    main_sha = gh("api", "repos/{owner}/{repo}/commits/main", "--jq", ".sha").strip()
    todo = to_dispatch(state, main_sha)
    for platform in PLATFORMS:
        if platform not in todo:
            mine = state["platforms"][platform]
            print(f"{platform}: keeping run {mine['run']} ({mine.get('result', 'running')})")
    if not todo:
        return
    before = run_ids()
    gh("workflow", "run", "store-publish.yml", "--ref", "main", "-f", "mode=linux-packages",
       "-f", f"set_version={version}", "-f", f"platforms={','.join(todo)}")
    for _ in range(24):
        time.sleep(5)
        new = run_ids() - before
        if new:
            run = max(new, key=int)
            break
    else:
        raise SystemExit("GitHub started no store-publish run")
    for platform in todo:
        state["platforms"][platform] = {"run": run, "sha": main_sha, "result": "running"}
    save(state)
    print(f"{', '.join(todo)}: building in run {run} on {main_sha[:9]}")


def failure_lines(run: str, platform: str) -> str:
    """The failing job's errors: test names, panics, assertion text and the step's last lines."""
    jobs = json.loads(gh("run", "view", run, "--json", "jobs"))["jobs"]
    return "\n".join(job_failure_lines(job) for job in jobs
                     if platform_of(job["name"]) == platform and job.get("conclusion") not in ("success", "skipped", None, ""))


def job_failure_lines(job: dict) -> str:
    if no_machine(job):
        return (f"--- {job['name']} ({job['conclusion']}) ---\nGitHub had no machine for this job or lost it: "
                "nothing to fix, release-start runs it again on the same commit")
    # The job's own log: `gh run view --log-failed` gives nothing until every other job of the
    # run has ended, and the fix starts while they still build.
    log = subprocess.run(["gh", "api", f"repos/{{owner}}/{{repo}}/actions/jobs/{job['databaseId']}/logs"], cwd=ROOT,
                         capture_output=True, text=True, encoding="utf-8", errors="replace").stdout
    return f"--- {job['name']} ({job['conclusion']}) ---\n" + "\n".join(failure_excerpt(log))


def failure_excerpt(log: str) -> list[str]:
    """The lines that say what failed, then the 30 lines up to the first error GitHub marked."""
    lines = [line.split("Z ", 1)[-1] for line in log.splitlines()]
    keep = [line for line in lines if re.search(r"FAILED|panicked|assert|Error|error:|##\[error\]|left:|right:", line)]
    stop = next((i for i, line in enumerate(lines) if "##[error]" in line), len(lines) - 1)
    return keep[-60:] + ["..."] + lines[max(0, stop - 30):stop + 1]


def poll(run: str) -> dict:
    """The run's platform results; {} (all still running) when GitHub doesn't answer this time."""
    try:
        return platform_results(json.loads(gh("run", "view", run, "--json", "jobs"))["jobs"])
    except (subprocess.CalledProcessError, ValueError, KeyError) as err:
        print(f"run {run}: GitHub did not answer ({err}), asking again", flush=True)
        return {}


def wait(version: str) -> int:
    state = load(version)
    if set(state["platforms"]) != set(PLATFORMS):
        raise SystemExit(f"run `start {version}` first")
    while True:
        for run in running_runs(state):
            results = poll(run)
            for platform, mine in state["platforms"].items():
                if mine["run"] == run and mine["result"] == "running" and results.get(platform, "running") != "running":
                    mine["result"] = results[platform]
                    print(f"{platform}: {mine['result']} (run {run})", flush=True)
        save(state)
        failed = [p for p, mine in state["platforms"].items() if mine["result"] == "failed"]
        if failed:
            # Straight away, while the rest keep building: the fix starts now.
            for platform in failed:
                print(failure_lines(state["platforms"][platform]["run"], platform))
            print(f"GITHUB_FAILED={','.join(failed)}")
            return 1
        if all(mine["result"] == "ok" for mine in state["platforms"].values()):
            break
        time.sleep(30)
    for platform in PLATFORMS:
        for _, folder in ARTIFACTS[platform]:
            shutil.rmtree(ROOT / folder.format(version=version), ignore_errors=True)
    for platform in PLATFORMS:
        run = state["platforms"][platform]["run"]
        for name, folder in ARTIFACTS[platform]:
            gh("run", "download", run, "-n", name, "-D", folder.format(version=version))
    for path in (ROOT / "dist" / "macos").iterdir():
        if not re.fullmatch(rf"(UEFN-Ducky-{re.escape(version)}-macos-|uefn-ducky-update-{re.escape(version)}-macos-).*", path.name):
            raise SystemExit(f"{path} is not {version}")
    LINUX_RUN.write_text(f"{state['platforms']['linux']['run']} {version}\n", encoding="utf-8")
    print(f"GITHUB_BUILDS_OK {version}: " + ", ".join(f"{p} run {state['platforms'][p]['run']}" for p in PLATFORMS))
    return 0


def running_runs(state: dict) -> list[str]:
    """The runs this release still waits on."""
    return sorted({mine["run"] for mine in state["platforms"].values() if mine.get("result") == "running"})


def forget_runs(state: dict, runs: list[str]) -> None:
    """A cancelled platform is one never built: the next `start` dispatches it, same commit or not."""
    state["platforms"] = {p: mine for p, mine in state["platforms"].items() if mine["run"] not in runs}


def cancel(version: str) -> None:
    """The builds start beside the local tests; when those fail, nothing ships, so the GitHub
    runs stop too (no failure mail, no runner minutes). Their platforms build again next time."""
    state = load(version)
    runs = running_runs(state)
    for run in runs:
        done = subprocess.run(["gh", "run", "cancel", run], cwd=ROOT, capture_output=True, text=True, encoding="utf-8")
        print(f"run {run}: {'cancelled' if done.returncode == 0 else (done.stderr.strip() or 'already ended')}")
    forget_runs(state, runs)
    save(state)


# --- the whole release on GitHub (store-publish.yml, mode=release) -----------------------

# "<run> <commit> <version>" of the release run this PC started last, one file per build.
RELEASE_RUN = STATE.with_name("release-github-run")
ALL_PLATFORMS = "linux,macos,windows"  # store-publish.yml's own default, for the modes that build them all
# The publish job's `needs` each build's release cannot go live without. An ARM run that takes
# an Intel run's test results (tests_run) needs them in place of the x64 suite: `needed_jobs`.
# macos-arm64 never takes them: Intel Macs need hours, so its own build and tests decide alone.
RELEASE_JOBS = {
    "windows-x64": ("windows-tests", "windows-slow-tests", "walls-windows", "windows-build", "windows-installer-check"),
    "windows-arm64": ("windows-tests", "windows-slow-tests", "walls-windows", "windows-arm64", "windows-build"),
    "linux-x64": ("linux-tests", "linux-build", "linux-flatpak"),
    "linux-arm64": ("linux-tests", "linux-build"),
    # mac-sandbox-rows: the big Mac rows were green for this sandbox code (mac_rows.py).
    "macos-x64": ("mac-sandbox-rows", "walls-macos", "macos-build"),
    "macos-arm64": ("mac-sandbox-rows", "walls-macos", "macos-build"),
}
# They run on Intel machines only, so an ARM run takes the Intel run's results for them.
INTEL_SUITES = ("windows-tests", "windows-slow-tests")
PUBLISH_JOB = "publish to the Store"
# A Linux release is out once apt and dnf serve it too (linux-repo.yml, after the upload).
REPO_JOB = "apt + dnf lists / publish"
TESTS_JOB = "all tests passed"  # in every run: one job that says so
INTEL_JOB = "Intel test results"  # in a Windows or Linux ARM run: waits for that job of the Intel run
# These run after the Store has the release: one failing is a warning, never a failed release.
AFTER_PUBLISH = ("Homebrew tap bump", "AUR + Flathub bumps")
# The publish job's needs that test: what "all tests passed" speaks for. The rest builds.
TEST_JOBS = ("linux-version", "security-gate", "windows-tests", "windows-slow-tests", "linux-tests",
             "mac-sandbox-rows", "walls-macos", "walls-windows")
# These two only repeat what other jobs of the run said (`gate`).
JUDGES = (TESTS_JOB, PUBLISH_JOB)


def ended_badly(job: dict) -> bool:
    """It ended, and not with a pass. Never a list of the bad words: GitHub has more of them than it
    names. Dec 28 2026: "abandoned" stood on none, and a release went out past three Intel tests
    that had never run."""
    return job.get("conclusion") not in (None, "", "success", "skipped")


def bad_jobs(jobs: list[dict]) -> list[dict]:
    """The jobs a release failed on. A judge is named only when nothing else failed."""
    bad = [j for j in jobs if ended_badly(j) and j["name"] not in AFTER_PUBLISH]
    return [j for j in bad if j["name"] not in JUDGES] or bad


def no_machine(job: dict) -> bool:
    """GitHub gave up finding a machine for this job (it marks the job cancelled, hours later), or
    lost the one it ran on halfway: no commit can fix it. Dec 30 2026 and Jan 2 2027: a lost one
    counted as a failure, and the release started over past all its green jobs."""
    if not ended_badly(job) or not job.get("databaseId"):
        return False
    notes = gh("api", f"repos/{{owner}}/{{repo}}/check-runs/{job['databaseId']}/annotations", "--jq", ".[].message")
    return "lost communication with the server" in notes or not job.get("steps") and "not acquired by Runner" in notes


def no_fix_reason(jobs: list[dict]) -> str:
    """Why a failed run has nothing to fix in this release, or ''. Such a run waits for its other
    jobs and runs the failed ones again: GitHub had no machine for them, or (an ARM release) the
    Intel release's tests failed, which that release fixes. A summary job only repeats its rows."""
    bad = [j for j in bad_jobs(jobs) if not j["name"].endswith("summary")]
    lacked = [j["name"] for j in bad if j["name"] != INTEL_JOB and no_machine(j)]
    waits = [j["name"] for j in bad if j["name"] == INTEL_JOB]
    if not bad or len(lacked) + len(waits) != len(bad):
        return ""
    return NO_INTEL_TESTS if waits else f"GitHub had no machine or lost it for {', '.join(lacked)}"


NO_INTEL_TESTS = "the Intel release of this commit has not passed its tests"


def release_result(jobs: list[dict], run_ended: bool = False, platform: str = "") -> tuple[str, list[str]]:
    """('ok', []) once the publish job passed (Linux: and the apt + dnf lists), ('failed', the jobs
    that failed) as soon as one did (the fix starts while the rest still build), else
    ('running', [])."""
    bad = [j["name"] for j in bad_jobs(jobs)]
    if bad:
        return "failed", bad
    passed = {j["name"] for j in jobs if j.get("conclusion") == "success"}
    if passed.issuperset((PUBLISH_JOB, REPO_JOB) if platform.startswith("linux") else (PUBLISH_JOB,)):
        return "ok", []
    return ("failed", ["the run ended without publishing"]) if run_ended else ("running", [])


def takes_intel_tests(platform: str) -> bool:
    """Whether this release can wait for the Intel release's test results."""
    return platform.endswith("-arm64") and platform != "macos-arm64"


def one_build(platform: str, tests_run: str = "") -> None:
    if platform not in RELEASE_JOBS:
        raise SystemExit(f"a release is for one of {', '.join(RELEASE_JOBS)}, not {platform!r}")
    if tests_run and not takes_intel_tests(platform):
        raise SystemExit(f"{platform} runs its own tests and waits for no other release: tests_run is for a Windows or Linux ARM release")


def needed_jobs(platform: str, tests_run: str = "") -> tuple[str, ...]:
    """The jobs `platform`'s release waits for, with another run's Intel tests when it takes them."""
    own = RELEASE_JOBS[platform]
    if tests_run:
        own = ("intel-tests", *(job for job in own if job not in INTEL_SUITES))
    return ("linux-version", "security-gate", *own)


def gate(platform: str, needs: dict, tests_run: str = "", only: tuple[str, ...] = ()) -> None:
    """The one judge of a run's `needs`: stop unless every job of this release (`only`: those of
    them) ran and passed. The other releases' jobs are skipped in this run, so a skipped one only
    counts for its own release; any other word, known or not, stops it."""
    one_build(platform, tests_run)
    wanted = [job for job in needed_jobs(platform, tests_run) if not only or job in only]
    said = {job: needs.get(job, {}).get("result", "missing") for job in (*wanted, *needs)}
    bad = [f"{job}: {result}" for job, result in said.items()
           if result != "success" and (job in wanted or result != "skipped")]
    if bad:
        raise SystemExit(f"{'not all tests passed' if only else 'nothing is published'}: {', '.join(bad)}")
    print(f"{platform}: {len(wanted)} jobs passed")


def intel_name(platform: str) -> str:
    return platform.removesuffix("-arm64") + "-x64"


def same_code(tested: str, commit: str) -> bool:
    """`commit` is the tested one, or follows it with nothing but the version file changed: each
    build that publishes commits its version onto main while the others still run."""
    if tested == commit:
        return True
    said = gh("api", f"repos/{{owner}}/{{repo}}/compare/{tested}...{commit}", "--jq", ".status, .files[].filename").split()
    return said[:1] == ["ahead"] and set(said[1:]) <= {VERSION_FILE}


def tests_of(jobs: list[dict]) -> list[dict]:
    """The jobs of a run that test: neither a build nor its upload."""
    return [j for j in jobs if not platform_of(j["name"]) and j["name"] not in (PUBLISH_JOB, *AFTER_PUBLISH)
            and not j["name"].startswith(("windows installer check", "innoextract"))]


def red_tests(jobs: list[dict]) -> list[str]:
    """The tests of a run that did not pass, by their own word. A pass without a single step is none."""
    return [f"{j['name']}: {j['conclusion'] if ended_badly(j) else 'never ran'}" for j in tests_of(jobs)
            if ended_badly(j) or j.get("conclusion") == "success" and not j.get("steps")]


def tests_passed(jobs: list[dict]) -> bool:
    """"All tests passed" is green, and so is every test beside it: nothing rests on that one job."""
    return (any(j["name"] == TESTS_JOB and j.get("conclusion") == "success" for j in jobs)
            and not red_tests(jobs) and all(j.get("conclusion") for j in tests_of(jobs)))


def intel_tests(platform: str, run: str, commit: str) -> None:
    """In an ARM release's run: wait until the Intel release `run` passed all its tests, on this
    very code. That run ending without them ends this wait too (`no_fix_reason`)."""
    one_build(platform, run)
    while True:
        try:
            view = json.loads(gh("run", "view", run, "--json", "headSha,displayTitle,status,jobs"))
        except (subprocess.CalledProcessError, ValueError) as err:
            print(f"run {run}: GitHub did not answer ({err}), asking again", flush=True)
            time.sleep(60)
            continue
        if not same_code(view["headSha"], commit) or not view["displayTitle"].startswith(f"release {intel_name(platform)} "):
            raise SystemExit(f"run {run} is {view['displayTitle']!r} on {view['headSha'][:9]}, not {intel_name(platform)}'s release of {commit[:9]}")
        if tests_passed(view["jobs"]):
            print(f"every test of run {run} passed on {commit[:9]}")
            return
        if view["status"] == "completed":
            raise SystemExit(f"run {run} ended and its tests did not all pass: {', '.join(red_tests(view['jobs'])) or 'none says so'}")
        time.sleep(60)


def release_run_file(platform: str = "") -> Path:
    if platform and platform not in RELEASE_JOBS:
        raise SystemExit(f"no build {platform!r}: {', '.join(RELEASE_JOBS)}")
    return RELEASE_RUN.with_name(f"{RELEASE_RUN.name}-{platform}") if platform else RELEASE_RUN


def last_release_run(platform: str = "") -> tuple[str, str, str]:
    try:
        run, sha, version = release_run_file(platform).read_text(encoding="utf-8").split()
    except (OSError, ValueError):
        return "", "", ""
    return run, sha, version


# A ducky.db step is one-way: a PC that ran it holds a file older versions refuse ("ducky.db is
# at schema N but this app knows up to N-1"), so no rollback or downgrade opens it again.
MIGRATIONS_DIR = "ducky_app/backend/store/migrations/"
# Every release bumps the version here (publish_app's notes count the commits since).
VERSION_FILE = "ducky_app/frontend/__init__.py"


def new_migrations(main_sha: str) -> list[str]:
    """The ducky.db steps main adds since the last release, by GitHub's compare."""
    bumps = json.loads(gh("api", f"repos/{{owner}}/{{repo}}/commits?sha={main_sha}&path={VERSION_FILE}&per_page=1"))
    if not bumps:
        return []
    # ponytail: compare lists at most 300 files; a release that big could hide a step.
    added = gh("api", f"repos/{{owner}}/{{repo}}/compare/{bumps[0]['sha']}...{main_sha}",
               "--jq", '.files[] | select(.status == "added") | .filename')
    return [name for name in added.splitlines() if name.startswith(MIGRATIONS_DIR)]


def migration_warning(version: str, main_sha: str) -> str:
    """What release-start says when this release upgrades ducky.db; '' when it doesn't. A check
    GitHub can't answer says so and never stops the release."""
    try:
        steps = new_migrations(main_sha)
    except (subprocess.CalledProcessError, ValueError, LookupError) as exc:
        return f"release {version}: could not check main for ducky.db upgrades ({exc})"
    if not steps:
        return ""
    names = ", ".join(Path(step).name for step in steps)
    return (f"WARNING: release {version} upgrades ducky.db ({names}). One-way: a PC that runs it holds a file "
            "older versions refuse, so an update rollback or a downgrade can't open those projects. "
            "Check the first start on a big ducky.db before it goes to everyone.")


def notes_inputs(version: str) -> list[str]:
    """The notes written on this PC for exactly ``version`` (publish_app.WRITTEN_NOTES) as the
    release run's inputs, else none (its upload drafts them from the commits). The upload
    runs on GitHub, which never sees that file."""
    from publish_app import written_notes

    written = written_notes(version)
    if not written:
        return []
    notes, items = written
    print(f"release {version}: notes written for it: {notes}")
    return ["-f", f"notes={notes}", "-f", f"notes_items={json.dumps(items)}"]


def intel_run(platform: str, commit: str) -> str:
    """The Intel release run whose test results an ARM release of `commit` can take: this PC
    started it, on that code, and nothing failed in it. Else '', and always for macos-arm64."""
    if not takes_intel_tests(platform):
        return ""
    run, sha, _version = last_release_run(intel_name(platform))
    if not run or not same_code(sha, commit):
        return ""
    view = json.loads(gh("run", "view", run, "--json", "status,jobs"))
    failed = release_result(view["jobs"], view["status"] == "completed", intel_name(platform))[0] == "failed"
    return "" if failed and not tests_passed(view["jobs"]) else run


def wait_for_intel(platform: str, commit: str) -> None:
    """An ARM release started in the same moment as the Intel one (WITH_INTEL=yes, "all six"):
    that one's run is on its way, and without it this one would run every test itself."""
    for _ in range(60):
        if last_release_run(intel_name(platform))[1] == commit:
            return
        time.sleep(10)
    print(f"no {intel_name(platform)} release of {commit[:9]} after 10 minutes: this one runs its tests too")


def stop_without_mac_rows(platform: str, commit: str) -> None:
    """A Mac release's first job asks for the big rows too; asked here, no run starts for nothing."""
    if not platform.startswith("macos-"):
        return
    import mac_rows

    lines, stop = mac_rows.missing(commit)
    if stop:
        raise SystemExit("\n".join([*lines, stop]))


def release_start(version: str, platform: str) -> None:
    """One release run at a time per build. A run still going with nothing failed is followed,
    whatever version or commit is asked for: the workflow started again after this PC restarted
    must never cancel it (`gh run cancel` it first to release a newer commit). One that failed on
    main's commit runs only its failed jobs again, and a new commit (the fix) gets a new run
    after the old one is cancelled (both share one concurrency group). A run with nothing to fix
    (`no_fix_reason`) runs its failed jobs again on its own commit, wherever main is by now, and
    only once its other jobs have ended (GitHub reruns no job of a run still going, and a cancel
    throws hours of tests away). A Windows or Linux ARM release started while the Intel one of the
    same commit is there takes its test results; when those failed it waits for Intel's fix, then
    starts over. macos-arm64 never waits for Intel. No other build's run is ever touched."""
    record = release_run_file(platform)
    main_sha = gh("api", "repos/{owner}/{repo}/commits/main", "--jq", ".sha").strip()
    run, sha, was = last_release_run(platform)
    view = json.loads(gh("run", "view", run, "--json", "status,jobs")) if run else {"status": "", "jobs": []}
    result, _ = release_result(view["jobs"], view["status"] == "completed", platform)
    if run and result == "running":
        print(f"release {was}: run {run} on {sha[:9]} is still going and nothing failed, following it")
        return
    # Asked before the cancel below, which marks the rows still running as cancelled too.
    reason = no_fix_reason(view["jobs"]) if run and result == "failed" else ""
    going = [job["name"] for job in view["jobs"] if not job.get("conclusion")]
    if reason and going:
        print(f"release {was}: {reason}. Run {run} runs it again once these end: {', '.join(going)}")
        return
    if takes_intel_tests(platform) and os.environ.get("WITH_INTEL") == "yes":
        wait_for_intel(platform, main_sha)
    tests = intel_run(platform, main_sha)
    took = record.with_name(f"{record.name}.tests")
    # A Mac run of before, when the M chip version still waited for Intel: the next version leaves it behind.
    new_tests = reason == NO_INTEL_TESTS and not takes_intel_tests(platform) and was != version
    if reason == NO_INTEL_TESTS and takes_intel_tests(platform) and intel_run(platform, sha) != (took.read_text(encoding="utf-8").strip() if took.is_file() else None):
        theirs = last_release_run(intel_name(platform))[1]
        if not tests and (theirs == sha or not intel_run(platform, theirs)):
            print(f"release {was}: {reason}, waiting for its fix")
            return
        # Intel's fix has a run of its own: so does this one. Main may be past that fix by now;
        # then this run tests everything itself rather than wait for a match that never comes.
        new_tests = True
    warning = migration_warning(version, main_sha)
    if warning:
        print(warning)
    published = any(j["name"] == PUBLISH_JOB and j.get("conclusion") == "success" for j in view["jobs"])
    if run and (was == version or reason or published and result == "failed") and not new_tests:
        if sha == main_sha and result == "ok":
            print(f"release {version}: keeping run {run} ({result})")
            return
        if view["status"] != "completed":
            subprocess.run(["gh", "run", "cancel", run], cwd=ROOT, capture_output=True, text=True, encoding="utf-8")
            for _ in range(60):  # a rerun and a new run both wait for the cancel to land
                if json.loads(gh("run", "view", run, "--json", "status"))["status"] == "completed":
                    break
                time.sleep(5)
        # Already on the Store: a new run of this version would only be refused there.
        if sha == main_sha or reason or published:
            gh("run", "rerun", run, "--failed")
            print(f"release {was}: {reason or 'no fix to take from main'}, running run {run}'s failed jobs again on {sha[:9]}")
            return
    stop_without_mac_rows(platform, main_sha)
    before = run_ids()
    gh("workflow", "run", "store-publish.yml", "--ref", "main", "-f", "mode=release",
       "-f", f"set_version={version}", "-f", "channel=stable",
       "-f", f"platforms={platform}", *(["-f", f"tests_run={tests}"] if tests else []), *notes_inputs(version))
    # Another build's release may start in the same minute: this run is the one named for it.
    title = run_title(version, platform)
    for _ in range(24):
        time.sleep(5)
        new = {run_id for run_id in run_ids(title) if run_id not in before}
        if new:
            run = max(new, key=int)
            break
    else:
        raise SystemExit("GitHub started no store-publish run")
    record.parent.mkdir(parents=True, exist_ok=True)
    record.write_text(f"{run} {main_sha} {version}\n", encoding="utf-8")
    took.write_text(tests + "\n", encoding="utf-8")
    print(f"release {version} ({platform}): run {run} on {main_sha[:9]}" + (f", with the test results of Intel run {tests}" if tests else ""))


def release_wait(version: str, platform: str) -> int:
    run, sha, was = last_release_run(platform)
    if not run or was != version:
        raise SystemExit(f"run `release-start {version} {platform}` first")
    seen: dict[str, str] = {}
    while True:
        try:
            view = json.loads(gh("run", "view", run, "--json", "status,jobs"))
        except (subprocess.CalledProcessError, ValueError) as err:
            print(f"run {run}: GitHub did not answer ({err}), asking again", flush=True)
            time.sleep(30)
            continue
        for job in view["jobs"]:
            ended = job.get("conclusion") or ""
            if ended and seen.get(job["name"]) != ended:
                seen[job["name"]] = ended
                print(f"{job['name']}: {ended}", flush=True)
        result, bad = release_result(view["jobs"], view["status"] == "completed", platform)
        if result == "failed":
            for job in view["jobs"]:
                if job["name"] in bad:
                    print(job_failure_lines(job))
            print(f"GITHUB_FAILED={','.join(bad)}")
            return 1
        if result == "ok":
            print(f"GITHUB_RELEASE_OK {version}: run {run} on {sha[:9]}")
            return 0
        time.sleep(30)


def job_lines(jobs: list[dict], now: float) -> list[str]:
    """``JOB|<state>|<minutes>|<name>`` per job: its conclusion once it ended, else its status;
    the minutes it ran (so far). Short lines: the release workflow reads them off a terminal."""
    def at(stamp: str) -> float | None:
        if not stamp or stamp.startswith("0001"):
            return None
        return calendar.timegm(time.strptime(stamp, "%Y-%m-%dT%H:%M:%SZ"))

    out = []
    for job in jobs:
        started = at(job.get("startedAt") or "")
        ended = at(job.get("completedAt") or "") or now
        minutes = max(0, round((ended - started) / 60)) if started else 0
        out.append(f"JOB|{job.get('conclusion') or job.get('status') or 'queued'}|{minutes}|{job['name']}")
    return out


def release_status(version: str, platform: str) -> int:
    """One look at the release run, for the workflow step that reports each job to the chat.
    ``NO_FIX|<why>``: nothing to fix here, release-start runs the failed jobs again."""
    run, _sha, was = last_release_run(platform)
    if not run or was != version:
        raise SystemExit(f"run `release-start {version} {platform}` first")
    view = json.loads(gh("run", "view", run, "--json", "status,jobs"))
    print("\n".join(job_lines(view["jobs"], time.time())))
    result, _bad = release_result(view["jobs"], view["status"] == "completed", platform)
    if result == "failed" and (reason := no_fix_reason(view["jobs"])):
        print(f"NO_FIX|{reason}")
    print(f"RESULT={result} run={run} version={version}")
    return 0


if __name__ == "__main__":
    commands = {"start": start, "wait": wait, "cancel": cancel, "release-start": release_start,
                "release-wait": release_wait, "release-status": release_status}
    if len(sys.argv) == 3 and sys.argv[1] in ("one-build", "intel-tests", "gate", "tests-gate"):
        tests_run = os.environ.get("TESTS_RUN", "").strip()
        if sys.argv[1] in ("gate", "tests-gate"):
            gate(sys.argv[2], json.loads(os.environ["NEEDS"]), tests_run, TEST_JOBS if sys.argv[1] == "tests-gate" else ())
        elif sys.argv[1] == "intel-tests":
            intel_tests(sys.argv[2], tests_run, os.environ["GITHUB_SHA"])
        else:
            one_build(sys.argv[2], tests_run)
        sys.exit(0)
    if len(sys.argv) != (4 if sys.argv[1:] and sys.argv[1].startswith("release-") else 3) or sys.argv[1] not in commands:
        raise SystemExit(__doc__)
    sys.exit(commands[sys.argv[1]](*sys.argv[2:]))
