"""The release's Linux build job installs every apt package build_exes needs for PyGObject."""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def test_linux_build_installs_build_exes_apt_packages():
    src = (ROOT / "build" / "build_exes.py").read_text(encoding="utf-8")
    apt = re.search(r"^LINUX_BUILD_APT = \((.*?)\)", src, re.M)
    assert apt, "LINUX_BUILD_APT not found in build_exes.py"
    wanted = re.findall(r'"([^"]+)"', apt.group(1))
    assert wanted

    wf = (ROOT / ".github" / "workflows" / "store-publish.yml").read_text(encoding="utf-8")
    job = wf.split("\n  linux-build:", 1)[1].split("\n  linux-repo:", 1)[0]
    install = re.search(r"apt-get install -y ((?:.*\\\n)*.*)", job)
    assert install, "linux-build has no apt-get install step"
    installed = set(install.group(1).replace("\\\n", " ").split())
    assert set(wanted) <= installed, sorted(set(wanted) - installed)
    assert "ripgrep" in installed  # the panel's prebuild check-shipped-ui.mjs runs rg


def _jobs():
    import yaml

    return yaml.safe_load((ROOT / ".github" / "workflows" / "store-publish.yml").read_text(encoding="utf-8"))["jobs"]


def test_the_builds_people_install_take_no_crates_from_a_cache():
    """A cache other runs write to would put their compiled code into a signed release."""
    jobs = _jobs()
    for name in ("linux-rust", "linux-build", "macos-build", "windows-build", "windows-arm64"):
        used = [step.get("uses", "") for step in jobs[name]["steps"]]
        assert used and not [action for action in used if "rust-cache" in action], (name, used)


def test_bumps_skip_with_a_warning_when_their_secret_is_missing():
    steps = {s.get("name"): s for s in _jobs()["linux-bumps"]["steps"]}
    for step, secret in (("AUR (uefn-ducky-bin)", "AUR_SSH_PRIVATE_KEY"), ("Flathub (online.uefnducky.Ducky)", "FLATHUB_TOKEN")):
        first = steps[step]["run"].strip().splitlines()[0]
        assert f'-z "${secret}"' in first and "::warning::" in first and secret in first.split("::warning::")[1], first
        assert first.rstrip().endswith("exit 0; fi"), first


def test_no_other_linux_job_is_skipped_or_soft_failed():
    for name in ("linux-version", "security-gate", "linux-rust", "linux-build", "linux-repo"):
        job = _jobs()[name]
        assert not job.get("continue-on-error"), name
        for step in job["steps"]:
            assert not step.get("continue-on-error"), (name, step.get("name"))
            run = step.get("run", "")
            assert "::warning::" not in run, (name, step.get("name"))
            assert "AUR_SSH_PRIVATE_KEY" not in run and "FLATHUB_TOKEN" not in run, (name, step.get("name"))


def test_both_builds_unpack_the_verse_grammar_before_building():
    for name, build_step in (("linux-build", "Freeze (PyInstaller) + runtime smoke"), ("windows-tests", "Test"),
                             ("windows-build", "Build and sign Setup")):
        job = _jobs()[name]
        names = [s.get("name") for s in job["steps"]]
        assert names.index("Verse language assets") < names.index(build_step), name
        assert job["env"]["VERSE_LANG_ASSETS"] == "${{ secrets.VERSE_LANG_ASSETS }}", name
        assert "build/ci_verse_lang.sh" in job["steps"][names.index("Verse language assets")]["run"], name


def test_every_build_job_runs_python_in_utf8():
    for name in ("linux-build", "windows-tests", "windows-slow-tests", "windows-build", "windows-installer-check", "publish"):
        assert _jobs()[name]["env"]["PYTHONUTF8"] == "1", name


def test_each_secret_stays_with_the_job_that_needs_it():
    """The tests run on their own runner beside the builds; only windows-build can sign, and the
    Store key is only in publish, which waits for every other job, and in the job that puts the
    apt + dnf lists up, which never sees the key they are signed with."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "store-publish.yml").read_text(encoding="utf-8"))
    jobs = doc["jobs"]
    assert doc["permissions"] == {"contents": "read", "actions": "read"}
    assert jobs["windows-tests"]["needs"] == "linux-version"  # beside the builds, not after them
    for name, job in jobs.items():
        text = yaml.safe_dump(job)
        assert ("secrets.DUCKYOS_API_KEY" in text) == (name in ("publish", "linux-repos")), name
        assert ("secrets.AZURE_CLIENT_ID" in text) == (name == "windows-build"), name
        assert (job.get("permissions") == {"contents": "read", "id-token": "write"}) == (name == "windows-build"), name
    assert "steps" not in jobs["linux-repos"]  # it only hands the keys on, one to each job there
    lists = yaml.safe_load((ROOT / ".github" / "workflows" / "linux-repo.yml").read_text(encoding="utf-8"))
    build, upload = (yaml.safe_dump(lists["jobs"][name]) for name in ("build", "publish"))
    assert "LINUX_REPO_GPG_PRIVATE_KEY" in build and "DUCKYOS_API_KEY" not in build
    assert "DUCKYOS_API_KEY" in upload and "GPG" not in upload
    assert lists["permissions"] == {"contents": "read"}
    assert {"windows-tests", "linux-tests", "windows-build", "windows-installer-check"} <= set(jobs["publish"]["needs"])
    assert jobs["linux-tests"]["uses"] == "./.github/workflows/linux-tests.yml"
    called = yaml.safe_load((ROOT / ".github" / "workflows" / "linux-tests.yml").read_text(encoding="utf-8"))
    assert "workflow_call" in called[True]  # PyYAML reads the `on:` key as True
    assert "github.workflow" in called["concurrency"]["group"]  # a manual run never cancels the release's
    upload = next(s for s in jobs["publish"]["steps"] if s.get("name") == "Upload to the Store")
    assert "--no-commit" in upload["run"]  # main takes pushes only from an admin
    assert "git push" not in yaml.safe_dump(jobs["publish"])


def test_the_slow_tests_have_a_job_of_their_own_that_blocks_like_the_suite():
    """tests/perf measures memory and time: beside the whole suite on four cores it turned red."""
    jobs, gb = _jobs(), _builds()
    suite, slow = jobs["windows-tests"], jobs["windows-slow-tests"]
    assert suite["env"]["DUCKY_SLOW_TESTS_ELSEWHERE"] == "1" and "DUCKY_SLOW_TESTS_ELSEWHERE" not in slow["env"]
    assert slow["steps"][-1]["run"].strip().endswith("release/publish_app.py --slow-tests")
    assert (slow["if"], slow["needs"], slow["runs-on"]) == (suite["if"], suite["needs"], suite["runs-on"])  # beside it, in the same runs
    assert not slow.get("continue-on-error") and not any(s.get("continue-on-error") for s in slow["steps"])
    assert slow["timeout-minutes"] >= 150
    for waits in ("publish", "tests-passed"):  # an ARM run reads "all tests passed" of the Intel one
        assert {"windows-tests", "windows-slow-tests"} <= set(jobs[waits]["needs"]), waits
    for build in ("windows-x64", "windows-arm64"):
        assert {"windows-tests", "windows-slow-tests"} <= set(gb.needed_jobs(build)), build
    assert not {"windows-tests", "windows-slow-tests"} & set(gb.needed_jobs("windows-arm64", "5"))
    # Two caches for four jobs: the suite's pytest parts read the backend this job builds and saves.
    ours, theirs = (next(s["with"] for s in job["steps"] if "rust-cache" in s.get("uses", "")) for job in (slow, suite))
    assert ours["shared-key"] == "windows-release-backend" and ours["save-if"] == "${{ github.ref == 'refs/heads/main' }}"
    assert theirs["shared-key"] == "${{ matrix.part == 'checks' && 'windows-tests' || 'windows-release-backend' }}"
    assert theirs["save-if"] == "${{ matrix.part == 'checks' && github.ref == 'refs/heads/main' }}"


def test_verse_grammar_unpacks_and_a_real_release_needs_the_secret(tmp_path):
    import base64
    import io
    import os
    import shutil
    import subprocess
    import tarfile

    import pytest

    bash = shutil.which("bash")
    if not bash or "system32" in bash.lower():
        pytest.skip("no bash (System32's is WSL's, which can't read a Windows path)")
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        data = b'{"scopeName": "source.verse"}'
        info = tarfile.TarInfo("./verse.tmGrammar.json")
        info.size = len(data)
        tar.addfile(info, io.BytesIO(data))
    script = str(ROOT / "build" / "ci_verse_lang.sh")
    lang = tmp_path / "ducky_app/frontend/ui_web/web/src/verse-editor/lang"

    def run(dry, secret):
        env = {**os.environ, "VERSE_LANG_ASSETS": secret}
        return subprocess.run([bash, script, dry], cwd=tmp_path, env=env, capture_output=True, text=True)

    assert run("false", "").returncode == 1
    assert run("true", "").returncode == 0 and (lang / "verse-dark.tmTheme.json").is_file()
    shutil.rmtree(lang)
    r = run("false", base64.b64encode(buf.getvalue()).decode())
    assert r.returncode == 0, r.stderr
    assert (lang / "verse.tmGrammar.json").read_bytes() == data


def test_linux_packs_only_the_rust_programs_its_own_jobs_built_and_tested():
    """The Rust tests, the launcher and the backend build side by side on the chips linux-build
    packs. linux-build needs all three (a failed test still stops the release) and refuses to
    pack anything but their programs for this source and version."""
    jobs, gb = _jobs(), _builds()
    rust, pack = jobs["linux-rust"], jobs["linux-build"]
    assert set(pack["needs"]) == {"linux-version", "linux-rust"} and rust["if"] == pack["if"]
    assert not any(f in str(pack["if"]) for f in ("failure()", "cancelled()", "always()"))  # a failed part skips it
    assert "linux-build" in gb.RELEASE_JOBS["linux-x64"] and "linux-build" in gb.RELEASE_JOBS["linux-arm64"]
    assert rust["strategy"]["matrix"]["part"] == ["tests", "launcher", "backend"]
    assert gb.platform_of(rust["name"].replace("${{ matrix.part }}", "tests")) == "linux"  # its failure is Linux's
    for build in ("linux-x64", "linux-arm64", gb.ALL_PLATFORMS):
        hosts = [(h["runner"], h["arch"]) for h in _gh(rust["strategy"]["matrix"]["host"], build)]
        assert hosts == [(r["runner"], r["arch"]) for r in _gh(pack["strategy"]["matrix"]["include"], build)], build
    steps = {s.get("name"): s for s in rust["steps"]}
    assert "p.write_version(os.environ['VERSION'])" in steps["Set the release version"]["run"] and "if" not in steps["Set the release version"]
    assert steps["Tests"]["env"]["LINUX_BUILD_STEPS"] == "tests" and steps["Build"]["env"]["LINUX_BUILD_STEPS"] == "launcher"
    assert "secrets." not in str(rust)
    script = (ROOT / "native_launcher" / "linux-build.sh").read_text(encoding="utf-8")
    assert '${LINUX_BUILD_STEPS:-tests launcher}' in script  # everyone else still tests before it builds
    names = [s.get("name") or s.get("uses", "") for s in pack["steps"]]
    freeze = names.index("Freeze (PyInstaller) + runtime smoke")
    assert pack["steps"][freeze]["env"] == {"DUCKY_RUST_PREBUILT": "1"}
    fetch = pack["steps"][freeze - 1]
    upload = next(s for s in rust["steps"] if s.get("uses", "").startswith("actions/upload-artifact"))
    assert fetch["with"]["pattern"] == "linux-rust-${{ matrix.arch }}-*"
    assert upload["with"]["name"] == "linux-rust-${{ matrix.host.arch }}-${{ matrix.part }}"


def test_flatpak_builds_on_24_04_and_the_release_waits_for_it():
    jobs = _jobs()
    flatpak = jobs["linux-flatpak"]
    assert flatpak["runs-on"] == "ubuntu-24.04"  # 22.04's flatpak-builder needs appstream-compose
    assert all("ci_test.sh" not in s.get("run", "") for s in jobs["linux-build"]["steps"])
    assert any("build/linux/flatpak/ci_test.sh" in s.get("run", "") for s in flatpak["steps"])
    uploads = [s["with"]["name"] for s in flatpak["steps"] if s.get("uses", "").startswith("actions/upload-artifact")]
    assert uploads == ["linux-dist-flatpak"]  # publish and the bumps merge linux-dist-*
    assert "linux-flatpak" in jobs["publish"]["needs"]


GATES = {"linux-tests": "./.github/workflows/linux-tests.yml", "walls-macos": "./.github/workflows/macos-tests.yml",
         "walls-windows": "./.github/workflows/windows-tests.yml"}


def test_publish_needs_the_walls_gate_on_three_systems():
    jobs = _jobs()
    publish = jobs["publish"]
    assert set(GATES) <= set(publish["needs"])
    assert "always()" not in str(publish.get("if", ""))
    # The other releases' jobs are skipped, so publish runs past skipped jobs, never past a failed
    # or cancelled one, and checks its own release's jobs first.
    assert publish["if"] == "${{ inputs.mode == 'release' && !failure() && !cancelled() }}"
    named = [s.get("name") for s in publish["steps"] if s.get("name")]
    assert named[0] == "Every job of this release passed"
    for name, uses in GATES.items():
        job = jobs[name]
        assert job["uses"] == uses, name
        system = {"linux-tests": "linux", "walls-macos": "macos", "walls-windows": "windows"}[name]
        assert job["if"] == f"inputs.mode == 'release' && contains(inputs.platforms, '{system}')", name  # a dry run is a release run too
        # Beside the builds, not after them; no Mac starts before the big rows were asked for.
        assert job.get("needs") == ("mac-sandbox-rows" if name == "walls-macos" else None), name


def _builds():
    import importlib.util

    spec = importlib.util.spec_from_file_location("github_builds_gate", ROOT / "release" / "github_builds.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


# What GitHub calls a job that did not pass. failure() and cancelled() see the first alone; the
# last stands for the next word nobody knows yet.
NOT_PASSED = ("failure", "cancelled", "abandoned", "a word of tomorrow")


def _gh(text: str, build: str, tests_run: str = "", mode: str = "release", ran: set[str] | None = None,
        ended: dict[str, str] | None = None):
    """One of store-publish.yml's own expressions, worked out as GitHub does for a run's inputs.
    ``ran``: the jobs that ran and passed, for ``needs.<job>.result``; ``ended``: how others ended."""
    import json

    said = {**dict.fromkeys(ran or (), "success"), **(ended or {})}
    expr = re.sub(r"\s+", " ", text.strip()).removeprefix("${{").removesuffix("}}").strip()
    expr = re.sub(r"needs\.([\w-]+)\.result", lambda m: repr(said.get(m.group(1), "skipped")), expr)
    texts = re.findall(r"'[^']*'", expr)
    expr = re.sub(r"'[^']*'", "\0", expr)  # never rewrite inside a string
    for old, new in (("!=", "\1"), ("!", " not "), ("\1", "!="), ("&&", " and "), ("||", " or "), ("inputs.dry_run", "False"),
                     ("inputs.channel", "'stable'"), ("inputs.mode", repr(mode)), ("inputs.platforms", repr(build)), ("inputs.tests_run", repr(tests_run))):
        expr = expr.replace(old, new)
    for value in texts:
        expr = expr.replace("\0", value, 1)
    return eval(expr.strip(), {"contains": lambda a, b: b in a, "endsWith": str.endswith, "fromJSON": json.loads,  # noqa: S307
                               "failure": lambda: False, "cancelled": lambda: False})


def _runs(build: str, tests_run: str = "", mode: str = "release") -> set[str]:
    """The jobs a run with these inputs starts when nothing fails."""
    jobs, out = _jobs(), set()

    def needs_of(name: str) -> list[str]:
        n = jobs[name].get("needs", [])
        return [n] if isinstance(n, str) else n

    def chain(name: str) -> set[str]:
        """Every job before ``name``: its needs, theirs, and so on."""
        return {up for need in needs_of(name) for up in {need} | chain(need)}

    order: list[str] = []

    def after_its_needs(name: str) -> None:
        for need in needs_of(name):
            after_its_needs(need)
        if name not in order:
            order.append(name)

    for name in jobs:
        after_its_needs(name)
    for name in order:
        job = jobs[name]
        cond = str(job.get("if", ""))
        if name in ("linux-bumps", "macos-bumps"):
            continue  # the bumps after the upload
        # GitHub: with a status check (failure(), cancelled(), always()) a job runs whatever its
        # needs did; without one, a skipped job anywhere before it (not only a direct need) skips it.
        status = any(f in cond for f in ("failure()", "cancelled()", "always()"))
        if (not cond or _gh(cond, build, tests_run, mode, out)) and (status or chain(name) <= out):
            out.add(name)
    # linux-rust is linux-build's first half: it runs whenever that does, and never alone.
    assert ("linux-rust" in out) == ("linux-build" in out)
    return out - {"linux-rust"}


def test_each_build_releases_alone_and_only_when_its_own_jobs_passed():
    import pytest

    jobs, gb = _jobs(), _builds()
    needs = jobs["publish"]["needs"]
    assert set(needs) == {"linux-version", "security-gate", "intel-tests"} | {job for own in gb.RELEASE_JOBS.values() for job in own}
    after = {"tests-passed", "publish"}
    for build in gb.RELEASE_JOBS:
        for tests_run in (["", "5"] if gb.takes_intel_tests(build) else [""]):
            own = set(gb.needed_jobs(build, tests_run))
            helpers = {"innoextract-tool"} if build == "windows-x64" else {"linux-repos"} if build.startswith("linux") else set()
            # Exactly the jobs it needs run, and no job of the other five.
            assert _runs(build, tests_run) == own | after | helpers, (build, tests_run)
            passed = {name: {"result": "success" if name in own else "skipped"} for name in needs}
            gb.gate(build, passed, tests_run)
            for name in own:  # its own job skipped, failed or anything else but passed: nothing is published
                for result in ("skipped", *NOT_PASSED):
                    with pytest.raises(SystemExit, match=f"nothing is published: {name}: {result}"):
                        gb.gate(build, {**passed, name: {"result": result}}, tests_run)
            with pytest.raises(SystemExit, match="missing"):
                gb.gate(build, {}, tests_run)
            for name in set(needs) - own:  # another release's job is skipped here, never red
                with pytest.raises(SystemExit, match=f"{name}: abandoned"):
                    gb.gate(build, {**passed, name: {"result": "abandoned"}}, tests_run)
    for bad in ("", "linux", "linux-x64,linux-arm64", gb.ALL_PLATFORMS, "window"):
        with pytest.raises(SystemExit, match="a release is for"):
            gb.gate(bad, passed)
    for alone in ("linux-x64", "macos-x64", "macos-arm64"):
        with pytest.raises(SystemExit, match=f"{alone} runs its own tests and waits for no other release"):
            gb.one_build(alone, "5")
    # The other modes still build every system and chip.
    assert _runs(gb.ALL_PLATFORMS, mode="linux-packages") == {"linux-version", "security-gate", "linux-build", "linux-flatpak", "linux-repo", "windows-arm64", "macos-build"}
    assert _runs(gb.ALL_PLATFORMS, mode="macos-packages") == {"linux-version", "security-gate", "macos-build"}
    assert _runs(gb.ALL_PLATFORMS, mode="linux-bumps") == set()


def test_the_security_gate_runs_beside_the_builds_and_nothing_ships_without_it():
    jobs, gb = _jobs(), _builds()
    gate = jobs["security-gate"]
    assert "needs" not in gate and "python scripts/check_security.py --app-only" in gate["steps"][-1]["run"]
    assert not gate.get("continue-on-error") and not any(s.get("continue-on-error") for s in gate["steps"])
    assert {name for name, job in jobs.items() if "security-gate" in job.get("needs", [])} == {"publish", "tests-passed"}
    for build in gb.RELEASE_JOBS:
        assert "security-gate" in gb.needed_jobs(build)
    # The PC's older path (`wait`) reads platforms: a failed gate fails each of them, as it did as a step.
    shown = [{"name": gate["name"], "status": "completed", "conclusion": "failure"},
             {"name": "linux build (x86_64)", "status": "completed", "conclusion": "success"}]
    assert gb.platform_results(shown) == {"linux": "failed"}


def test_an_arm_release_waits_for_intels_tests_only_after_its_own_build():
    """The wait holds one of the account's 20 runners: it starts after the build, which publish
    needs too, and a failed build ends the release without it."""
    job, gb = _jobs()["intel-tests"], _builds()
    builds = {"linux-build", "windows-arm64"}
    assert set(job["needs"]) == builds
    assert [build for build in gb.RELEASE_JOBS if gb.takes_intel_tests(build)] == ["windows-arm64", "linux-arm64"]
    assert "intel-tests" not in _runs("macos-arm64") | _runs("macos-arm64", "5")
    for build in gb.RELEASE_JOBS:
        if gb.takes_intel_tests(build):
            assert len(builds & set(gb.needed_jobs(build, "5"))) == 1, build  # its own build, and only that one
            assert "intel-tests" in _runs(build, "5") and "intel-tests" not in _runs(build)
            assert "intel-tests" in gb.needed_jobs(build, "5")  # skipped after a failed build: the gate still stops


def test_all_tests_passed_is_said_only_when_every_test_says_success():
    """Tests GitHub finds no machine for make their workflow "cancelled" or "abandoned", and neither
    failure() nor cancelled() sees it: 1.2.553's Mac ARM run said "all tests passed" with two tests
    that never ran, and 1.2.555's went to the Store past one red Intel row and three that never ran."""
    import pytest

    job, gb = _jobs()["tests-passed"], _builds()
    assert set(job["needs"]) == set(gb.TEST_JOBS) and len(job["needs"]) == len(gb.TEST_JOBS)
    # It runs whatever its needs did, and the judge the publish job asks says no.
    assert job["if"] == "${{ inputs.mode == 'release' && !cancelled() }}"
    judge = job["steps"][-1]
    assert judge["run"] == 'python release/github_builds.py tests-gate "$PLATFORMS"' and not judge.get("continue-on-error")
    publish = next(s for s in _jobs()["publish"]["steps"] if s.get("name") == "Every job of this release passed")
    assert judge["env"] == publish["env"]
    for build in gb.RELEASE_JOBS:
        for tests_run in (["", "5"] if gb.takes_intel_tests(build) else [""]):
            own = set(gb.needed_jobs(build, tests_run)) & set(gb.TEST_JOBS)
            assert len(own) > 2, build  # more than the version and the security gate: something tests it
            passed = {name: {"result": "success" if name in own else "skipped"} for name in gb.TEST_JOBS}
            gb.gate(build, passed, tests_run, gb.TEST_JOBS)
            for name in gb.TEST_JOBS:
                for result in (("skipped", *NOT_PASSED) if name in own else NOT_PASSED):
                    with pytest.raises(SystemExit, match=f"not all tests passed: {name}: {result}"):
                        gb.gate(build, {**passed, name: {"result": result}}, tests_run, gb.TEST_JOBS)


def test_the_judges_command_stops_the_job():
    """The step itself, as GitHub starts it: its needs' words in, exit code out."""
    import json
    import os
    import subprocess
    import sys

    gb = _builds()

    def judge(result: str) -> subprocess.CompletedProcess:
        needs = {name: {"result": "skipped", "outputs": {}} for name in gb.TEST_JOBS}
        needs |= {name: {"result": "success", "outputs": {}} for name in ("linux-version", "security-gate", "mac-sandbox-rows")}
        needs["walls-macos"] = {"result": result, "outputs": {}}
        return subprocess.run([sys.executable, "release/github_builds.py", "tests-gate", "macos-x64"], cwd=ROOT, capture_output=True, text=True,
                              env={**os.environ, "NEEDS": json.dumps(needs), "TESTS_RUN": ""})

    assert judge("success").returncode == 0
    red = judge("abandoned")
    assert red.returncode == 1 and "not all tests passed: walls-macos: abandoned" in red.stderr


def test_no_job_of_a_release_starts_past_one_that_did_not_pass():
    """A job whose condition looks past skipped jobs has to ask for each need's "success" itself."""
    jobs, gb = _jobs(), _builds()
    asked = set()
    for build in gb.RELEASE_JOBS:
        for tests_run in (["", "5"] if gb.takes_intel_tests(build) else [""]):
            ran = _runs(build, tests_run)
            for name in ran - {"tests-passed", "publish"}:  # these two run the judge
                cond, needs = str(jobs[name].get("if", "")), jobs[name].get("needs", [])
                if not any(f in cond for f in ("failure()", "cancelled()", "always()")):
                    continue  # GitHub starts it only past needs that passed
                assert _gh(cond, build, tests_run, ran=ran) is True, (build, name)
                for need in {needs} if isinstance(needs, str) else set(needs) & ran:
                    asked.add((name, need))
                    for result in NOT_PASSED:
                        assert _gh(cond, build, tests_run, ran=ran, ended={need: result}) is False, (build, name, need, result)
    assert {("macos-build", "mac-sandbox-rows"), ("windows-build", "windows-arm64"), ("intel-tests", "linux-build"),
            ("intel-tests", "windows-arm64"), ("windows-installer-check", "windows-build"), ("linux-repos", "publish")} <= asked


def test_a_release_download_that_hangs_ends_before_its_job():
    import yaml

    lists = yaml.safe_load((ROOT / ".github" / "workflows" / "linux-repo.yml").read_text(encoding="utf-8"))["jobs"]["publish"]
    for job in (_jobs()["publish"], lists):
        downloads = [s for s in job["steps"] if s.get("uses", "").startswith("actions/download-artifact")]
        assert downloads and all(s["timeout-minutes"] < job["timeout-minutes"] / 2 for s in downloads)
    first, again = (s for s in lists["steps"] if s.get("uses", "").startswith("actions/download-artifact"))
    assert first["continue-on-error"] is True and again["if"] == f"steps.{first['id']}.outcome != 'success'"
    assert first["with"] == again["with"] and "continue-on-error" not in again


def test_a_release_builds_and_tests_on_its_own_chip():
    jobs = _jobs()
    for system in ("linux", "macos"):
        rows = lambda build: [(r["runner"], r["arch"]) for r in _gh(jobs[f"{system}-build"]["strategy"]["matrix"]["include"], build)]  # noqa: B023, E731
        x64, arm = rows(f"{system}-x64"), rows(f"{system}-arm64")
        assert len(x64) == len(arm) == 1 and sorted(x64 + arm) == sorted(rows("linux,macos,windows"))
        assert not {"macos-26", "ubuntu-22.04-arm"} & {x64[0][0]} and arm[0][0] in ("macos-26", "ubuntu-22.04-arm")
    # A Windows or Linux ARM release beside the Intel one leaves Intel's rows to it; alone, it runs
    # them all. The M chip Mac runs its own row either way.
    for name, system in (("linux-tests", "linux"), ("walls-windows", "windows"), ("walls-macos", "macos")):
        arch = jobs[name]["with"]["arch"]
        alone = "arm64" if system == "macos" else ""
        assert (_gh(arch, f"{system}-x64"), _gh(arch, f"{system}-arm64", "5"), _gh(arch, f"{system}-arm64")) == ("x64", "arm64", alone), name


def test_a_run_for_one_build_downloads_and_uploads_only_that_one():
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "store-publish.yml").read_text(encoding="utf-8"))
    steps = doc["jobs"]["publish"]["steps"]
    for step in steps:
        if step.get("uses", "").startswith("actions/download-artifact"):
            files = step["with"].get("name") or step["with"]["pattern"]
            want = "inputs.platforms == 'windows-x64'" if files == "windows-tested-*" else f"contains(inputs.platforms, '{files.split('-')[0]}')"
            assert step["if"] == want, files
    upload = next(s for s in steps if s.get("name") == "Upload to the Store")
    assert '--platform "$PLATFORMS"' in upload["run"]
    assert "platforms" in doc["concurrency"]["group"]  # one build's run never waits for another's
    gb = _builds()
    assert doc["run-name"] == "${{ inputs.mode }} ${{ inputs.platforms }} ${{ inputs.set_version }}"
    assert gb.run_title("1.2.550", "macos-arm64") == "release macos-arm64 1.2.550"
    assert doc[True]["workflow_dispatch"]["inputs"]["platforms"]["default"] == gb.ALL_PLATFORMS


def test_a_mac_release_asks_for_the_big_rows_before_any_mac_starts():
    jobs, gb = _jobs(), _builds()
    first = jobs["mac-sandbox-rows"]
    assert first["runs-on"] == "ubuntu-latest" and "needs" not in first and not first.get("continue-on-error")
    assert first["steps"][-1]["run"] == 'python -u release/mac_rows.py "$GITHUB_SHA"'
    for name in ("walls-macos", "macos-build"):  # the jobs that run on Macs
        assert "mac-sandbox-rows" in jobs[name]["needs"], name
    # Skipped, it lets only the builds go on that release nothing.
    skipped = {"ran": {"linux-version"}, "ended": {"mac-sandbox-rows": "skipped"}}
    assert _gh(jobs["macos-build"]["if"], "macos-x64", **skipped) is False
    assert _gh(jobs["macos-build"]["if"], gb.ALL_PLATFORMS, mode="macos-packages", **skipped) is True
    for waits in ("publish", "tests-passed"):
        assert "mac-sandbox-rows" in jobs[waits]["needs"], waits
    for build in gb.RELEASE_JOBS:
        for tests_run in (["", "5"] if gb.takes_intel_tests(build) else [""]):
            assert ("mac-sandbox-rows" in gb.needed_jobs(build, tests_run)) == build.startswith("macos-"), (build, tests_run)


def test_a_mac_release_runs_one_job_a_chip_and_the_big_rows_are_the_rest(tmp_path):
    import json
    import subprocess

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=ROOT, text=True).strip()

    def plan(walls: str, **more: str) -> dict[str, dict]:
        env = {"WALLS": walls, "SHA": git("rev-parse", "HEAD"), "VM_RUNNER": "macos-15-intel", "GIT_DIR": git("rev-parse", "--absolute-git-dir"), **more}
        return {e["id"]: e for e in json.loads(_planned("macos-tests.yml", "walls-select", "pick", env, tmp_path)["matrix"])["include"]}

    def words(row: dict) -> set[str]:
        return {(target, w) for target in ("native", "sets", "desktop", "lib") for w in row[target].split()}

    every, release, big = plan("all"), plan("release"), plan("big")
    assert "release-x64" not in every and len(every) == 13
    assert set(release) == {"release-x64", "release-arm64"}
    assert [plan("release", ARCH=arch).keys() for arch in ("x64", "arm64")] == [{"release-x64"}, {"release-arm64"}]
    # `big` is every VM row a release leaves out, exactly as `all` runs it.
    assert set(big) == {i for i in every if i.startswith("vm-x64-")} - {"vm-x64-guests"} and len(big) == 9
    assert all(big[i] == every[i] for i in big)
    # The newer rows take hours of the account's five Macs: only a run that names one starts it.
    select = (ROOT / ".github" / "workflows" / "macos-tests.yml").read_text(encoding="utf-8")
    names = re.findall(r'\("(vm-x64-next-[a-z-]+)", ', select)
    assert len(names) == 10 and not [i for walls in (every, release, big, plan("vm")) for i in walls if "-next-" in i]
    assert not [w for row in release.values() for _, w in words(row) if w.startswith(("next_", "round_two"))]
    newer = plan("big", ONLY=" ".join(names))
    assert list(newer) == names == list(plan("all", ONLY=" ".join(names)))
    assert list(plan("big", ONLY="vm-x64-files vm-x64-next-use")) == ["vm-x64-next-use", "vm-x64-files"]
    # Alone in their row, without a VM from the set-up step, and no cluster on GitHub's standard Mac.
    assert [i for i in newer if newer[i]["own_vm"]] == ["vm-x64-next-vm", "vm-x64-next-vm-killed"]
    assert all(newer[i]["no_cluster"] for i in newer) and not any(every[i]["no_cluster"] or every[i]["own_vm"] for i in every)
    for only in ("", " ".join(names)):
        larger = plan("big", VM_RUNNER="macos-15-large", ONLY=only)
        assert not any(larger[i]["no_cluster"] or larger[i]["skip"] for i in larger)
    # `all` runs lib-x64 only for a release of that chip.
    every |= plan("all", ARCH="x64")
    x64, arm = release["release-x64"], release["release-arm64"]
    as_native = {("native", w) for w in every["native-x64"]["sets"].split()}
    assert words(x64) == as_native | words(every["vm-x64-guests"]) | words(every["lib-x64"]) | {
        ("sets" if start == "services::" else "desktop", case) for case, (start, _) in SHORT_ON_A_MAC.items()}
    assert words(arm) == words(every["native-arm64"]) | words(every["lib-arm64"])
    assert x64["sandbox_check"] and x64["mode"] == "vm" and x64["runner"] == "macos-15-intel" and arm["runner"] == "macos-26"
    assert x64["expect_level"] == arm["expect_level"] == every["native-x64"]["expect_level"] == "Native(seatbelt)"
    # A part that can't run is red, never left out, and no part has less time than in its own row.
    assert x64["required"] and arm["required"] and not x64["skip"] and not arm["skip"]
    assert x64["timeout"] >= max(every[i]["timeout"] for i in ("vm-x64-guests", "native-x64", "lib-x64"))
    assert arm["timeout"] >= max(every[i]["timeout"] for i in ("native-arm64", "lib-arm64"))
    # One case by name goes into the live sets alone.
    one = plan("release", ONLY="release-x64", CASES="tools::x")["release-x64"]
    assert (one["sets"], one["desktop"], one["native"], one["lib"]) == ("tools::x", "tools::x", "", "")


# The one live case each of a stack, a volume, a project and an image that a Mac release runs beside
# the guests: the case, the start of its kind's names and the big row that keeps it as well. Only
# these run in both: a release that changed no sandbox code runs no big row.
SHORT_ON_A_MAC = {
    "services::files_stacks_come_up_and_talk": ("services::", "vm-x64-files"),
    "data::live::data_order_survives_stop_start": ("data::live::", "vm-x64-data-b"),
    "service::project_live_repeat_start_makes_no_duplicates": ("service::project_live_", "vm-x64-projects"),
    "image::images_live_public_pinned_pull_runs_offline": ("image::images_live_", "vm-x64-images"),
}


def test_the_four_short_mac_cases_exist_and_stay_in_their_big_rows():
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "macos-tests.yml").read_text(encoding="utf-8"))
    select = next(s for s in doc["jobs"]["walls-select"]["steps"] if s.get("id") == "pick")["run"]
    rows = re.findall(r'\("(vm-x64-[a-z-]+)", "([^"]*)", "([^"]*)"', select)
    for case, (start, big) in SHORT_ON_A_MAC.items():
        target = "walls_live" if start == "services::" else "desktop_cases"
        cases = _live_cases(target)
        assert case.startswith(start) and [c for c in cases if case in c] == [case], case  # the filter picks this one alone
        assert [name for name, sets, desktop in rows if any(w in case for w in (sets if target == "walls_live" else desktop).split())] == [big], case


def test_the_macs_release_job_runs_its_native_part_before_the_vm_and_names_each_red_part():
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "macos-tests.yml").read_text(encoding="utf-8"))
    steps = doc["jobs"]["walls"]["steps"]
    names, by = [s.get("name") for s in steps], {s.get("name"): s for s in steps if s.get("name")}
    order = ["Test script", "Build", "Native sets and unit tests", "The VM switch", "VM set-up", "Test sets", "sandbox-check --full", "Cleanup", "Result row"]
    assert [names.index(n) for n in order] == sorted(names.index(n) for n in order)
    native, live = by["Native sets and unit tests"], by["Test sets"]
    assert native["run"] == live["run"] == 'bash -e "$WALLS_ROOT/sets.sh"'
    script = by["Test script"]["run"]
    assert script.startswith("cat > \"$WALLS_ROOT/sets.sh\" <<'SETS_SH'\n") and script.rstrip().endswith("exit $bad\nSETS_SH")
    assert "matrix.native != ''" in native["if"] and native["env"]["SETS"] == "${{ matrix.native }}" and native["env"]["MODE"] == "native"
    assert live["env"]["LIB"] == "${{ matrix.native == '' && matrix.lib || '' }}"  # once
    # A red native part never hides the VM's parts; a failed build or set-up still stops them.
    for name in ("The VM switch", "VM set-up", "Test sets"):
        assert "!cancelled()" in by[name]["if"], name
    assert "steps.build.outcome == 'success'" in by["VM set-up"]["if"] and "steps.build.outcome == 'success'" in live["if"]
    assert not any(s.get("continue-on-error") for s in steps)
    assert 'env["NATIVE"].split() + env["SETS"].split()' in by["Result row"]["run"]
    assert '[ -n "$NATIVE" ]' in by["Runner capabilities"]["run"]


def test_a_mac_run_by_hand_names_the_commit_it_tests():
    """release/mac_rows.py reads it back: the run's own commit is its branch's."""
    import yaml

    import sys
    sys.path.insert(0, str(ROOT / "release"))
    import mac_rows

    name = yaml.safe_load((ROOT / ".github" / "workflows" / "macos-tests.yml").read_text(encoding="utf-8"))["run-name"]
    assert "format('walls {0} on {1}{2}{3}', inputs.walls, inputs.candidate_sha," in name
    assert "format(' only {0}', inputs.only)" in name and "format(' cases {0}', inputs.cases)" in name
    run = {"path": ".github/workflows/macos-tests.yml", "head_sha": "b" * 40}
    sha = "a" * 40
    for title, tested in ((f"walls big on {sha}", sha), (f"walls all on {sha} only vm-x64-files vm-x64-images", sha),
                          (f"walls big on {sha} cases data::live::x", ""), (f"walls big on {sha} only vm-x64-files cases x", ""),
                          (f"walls release on {sha}", ""), ("walls big on main", ""), ("macos-tests", "")):
        assert mac_rows.tested_commit({**run, "display_title": title}) == tested, title


def test_the_release_passes_walls_all_to_each_os():
    jobs = _jobs()
    arch = jobs["linux-tests"]["with"]["arch"]
    assert jobs["linux-tests"]["with"] == {"walls": "all", "commit": "${{ github.sha }}", "arch": arch}
    # The Mac's long rows run before a release, and only when sandbox code changed.
    assert jobs["walls-macos"]["with"] == {"walls": "release", "candidate_sha": "${{ github.sha }}", "vm_runner": "macos-15-intel",
                                           "arch": "${{ endsWith(inputs.platforms, '-x64') && 'x64' || 'arm64' }}"}
    assert jobs["walls-windows"]["with"] == {"suite": "walls", "wsl": True, "commit": "${{ github.sha }}", "arch": arch}
    # github.sha is what the builds test: none of them checks out another ref.
    for name in ("linux-rust", "linux-build", "macos-build", "windows-build", "windows-arm64"):
        for step in jobs[name]["steps"]:
            if step.get("uses", "").startswith("actions/checkout"):
                assert "ref" not in (step.get("with") or {}), name


def test_no_gate_job_may_fail_softly():
    import importlib.util

    jobs = _jobs()
    for name in GATES:
        assert not jobs[name].get("continue-on-error"), name
    spec = importlib.util.spec_from_file_location("github_builds", ROOT / "release" / "github_builds.py")
    builds = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(builds)
    for name in ("walls-macos", "walls-windows"):
        shown = jobs[name]["name"]
        assert shown.startswith("walls"), name
        assert builds.platform_of(f"{shown} / walls summary") is None, name  # a gate is never a platform build
        assert builds.release_result([{"name": f"{shown} / walls summary", "conclusion": "failure"}])[0] == "failed"


def test_the_linux_gate_runs_every_rust_test():
    """The walls rows run single filters: without this job a unit test that fails on Linux alone
    is seen by nobody (the Windows release tests run the workspace on Windows)."""
    import yaml

    job = yaml.safe_load((ROOT / ".github" / "workflows" / "linux-tests.yml").read_text(encoding="utf-8"))["jobs"]["linux-rust"]
    run = job["steps"][-1]["run"]
    assert "cargo test --no-fail-fast" in run and "--workspace" in run and " -- " not in run  # no filter
    assert "requirements.txt" in str(job["steps"])  # the start-up test starts the real plugin host
    assert not job.get("continue-on-error") and not any(s.get("continue-on-error") for s in job["steps"])


def test_the_linux_gate_runs_native_walls_on_both_arches_with_tools():
    """S9.5 in the release: x86_64 and aarch64 native cases with report_level escape and the
    leak set (tools on x64, where the runner has KVM), and the AppArmor userns check (Missing,
    then Native)."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "linux-tests.yml").read_text(encoding="utf-8"))
    plan = next(s for s in doc["jobs"]["walls-plan"]["steps"] if s.get("id") == "plan")["run"]
    rows = {m.group(1): m.group(0) for m in re.finditer(r'\{"case": "([a-z0-9.-]+)".*?\}', plan, re.S)}
    for case, runner in (("native-22.04", "ubuntu-22.04"), ("apparmor-24.04", "ubuntu-24.04")):
        assert f'"runner": "{runner}"' in rows[case], case
        assert '"filters": "report_level escape tools speed::leak_ native::local_servers:: native::review::"' in rows[case], case
        assert "kvm" in rows[case], case  # the tools set starts containers in Ducky's VM
    # GitHub's hosted ARM runners have no /dev/kvm (no nested virtualization): the arm row runs
    # every set that starts no container, needs no KVM, and still must run (never a skip).
    arm = rows["native-24.04-arm"]
    assert '"runner": "ubuntu-24.04-arm"' in arm
    assert '"filters": "report_level escape speed::leak_ native::local_servers:: native::review::"' in arm and '"needs": "apparmor,cgroup2"' in arm
    assert 'no_kvm = c["runner"] == "ubuntu-24.04-arm"' in plan and 'assert no_kvm or "tools" in words' in plan
    for case in ("native-22.04", "apparmor-24.04", "native-24.04-arm"):
        assert '"heavy": False' in rows[case] and "may_be_unsupported" not in rows[case], case  # must run in a release
    for case in ("apparmor-24.04", "native-24.04-arm"):
        assert '"userns_check": True' in rows[case], case
    steps = [s.get("name") for s in doc["jobs"]["walls"]["steps"]]
    assert steps.index("AppArmor userns levels") < steps.index("Tests") < steps.index("Cleanup")


def test_linux_walls_report_a_build_failure_as_failed_and_clean_up_on_22_04():
    """A cargo failure piped into tee must reach the step (pipefail) and end the case as
    failed with its reason; Cleanup uses no short -t (podman 3.4's rm has none) and fails
    when one of its commands does."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "linux-tests.yml").read_text(encoding="utf-8"))
    for job in doc["jobs"].values():
        for step in job.get("steps", []):
            run = step.get("run", "")
            if re.search(r"\|\s*(sudo\s+)?tee\b", run):
                assert "set -o pipefail" in run or step.get("shell") == "bash", step.get("name")
    steps = {s.get("name"): s for s in doc["jobs"]["walls"]["steps"]}
    listing = steps["Test selection is nonempty"]["run"]
    assert "backend did not compile" in listing and "reason=" in listing and "exit 1" in listing
    result = steps["Result"]
    assert result["env"]["LIST"] == "${{ steps.list.outcome }}"
    assert result["env"]["REASON"] == "${{ steps.list.outputs.reason }}"
    assert '"reason": reason' in result["run"]

    for name, job in (("linux-tests.yml", "walls"), ("linux-packages.yml", "walls-metadata")):
        wf = yaml.safe_load((ROOT / ".github" / "workflows" / name).read_text(encoding="utf-8"))
        cleanup = next(s for s in wf["jobs"][job]["steps"] if s.get("name") == "Cleanup")["run"]
        for line in cleanup.splitlines():
            if re.search(r"\b(podman|docker)\b", line):
                assert not re.search(r"(?<![\w-])-[a-zA-Z]*t[a-zA-Z]*(?![\w-])", line), line
    cleanup = steps["Cleanup"]["run"]
    assert "must podman stop --all --time 5" in cleanup and "must podman rm --all --force" in cleanup
    assert '[ -z "$bad" ] || exit 1' in cleanup


def test_windows_walls_steps_pass_on_a_runner_without_wsl():
    """wsl.exe is a stub on every Windows and exits 1 without WSL, and pwsh ends a step with
    the last $LASTEXITCODE. Capabilities and Cleanup read every wsl.exe exit code, reset it and
    set their own exit; only a WSL case becomes unsupported, and real leftovers still fail."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "windows-tests.yml").read_text(encoding="utf-8"))
    steps = {s.get("name"): s for s in doc["jobs"]["walls-windows"]["steps"]}
    caps, cleanup = steps["Capabilities"]["run"], steps["Cleanup"]["run"]
    for name, run in (("Capabilities", caps), ("Cleanup", cleanup)):
        lines = [line.strip() for line in run.splitlines() if line.strip()]
        assert lines[-1] == "exit 0", name  # the step's last line sets the exit
        calls = [i for i, line in enumerate(lines) if "wsl.exe --" in line]
        assert calls, name
        for i in calls:  # the exit code is read on the call's line or the next one
            assert any("$LASTEXITCODE" in line for line in lines[i:i + 2]), lines[i]
        assert "$global:LASTEXITCODE = 0" in lines[calls[-1]:], name  # and reset after the last call

    # Capabilities: a failing wsl.exe is "no version"; only a WSL case makes that a limitation.
    assert "if ($LASTEXITCODE -ne 0) { $wsl = '' }" in caps
    assert "exit 1" not in caps  # unsupported is an output, never this step's failure
    wsl_only = caps.split("if ($env:CAP -eq 'wsl') {", 1)[1].split("$caps = ", 1)[0]
    assert "WSL is not installed or answers no version" in wsl_only
    assert "WSL is not installed" not in caps.replace(wsl_only, "")
    assert "supported=$(if ($limits) { 'false' } else { 'true' })" in caps

    # Cleanup: shut down only a WSL that answers; a failed shutdown there and leftovers fail.
    assert re.search(r"if \(\$LASTEXITCODE -eq 0\) \{\s*\n[^\n]*wsl\.exe --shutdown", cleanup)
    assert '$bad += "wsl --shutdown exited' in cleanup
    assert "if ($left.Count -or $procs.Count -or $dir) {\n  $bad +=" in cleanup
    assert cleanup.count("exit 1") == 1 and "if ($bad) {" in cleanup

    # An unsupported case never counts as passed; a required one fails.
    assert "if ($env:SUPPORTED -ne 'true' -or $noWalls) { if ($env:REQUIRED -eq 'true') { 'failed' } else { 'unsupported' } }" in steps["Result"]["run"]


def test_windows_install_check_bounds_the_smoke_and_keeps_its_logs():
    """A smoke that never returns fails in 5 minutes (not at the job's 45), its process tree is
    killed, and what it left (process list, last 200 output lines, log files only) is uploaded.
    The summary says the installed app is the released one, not the commit under test."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "windows-arm64-install-check.yml").read_text(encoding="utf-8"))
    steps = doc["jobs"]["check"]["steps"]
    smoke = next(s for s in steps if s.get("id") == "smoke")
    run = smoke["run"]
    start = next(line for line in run.splitlines() if "Start-Process" in line)
    assert "--runtime-smoke" in start and "-Wait" not in start  # never an unbounded wait
    # The smoke runs on the Python app's exe, never the launcher at the install root (a released
    # launcher without the flag starts the whole app); an old layout fails, with no fallback.
    assert start.strip().startswith("$p = Start-Process $exe ")
    assert '$exe = "$env:INSTALL_DIR\\host\\UEFN-Ducky.exe"' in run
    assert 'INSTALL_DIR\\UEFN-Ducky.exe' not in run
    missing = next(line for line in run.splitlines() if "if (-not (Test-Path $exe))" in line)
    assert "is missing" in missing and missing.rstrip().endswith("exit 1 }")
    assert "elseif (-not (Test-Path $out)) { $why = \"runtime smoke wrote no result" in run  # a missing report fails
    assert "(Get-Content $out | ConvertFrom-Json).ok" in run
    assert "Wait-Process -Timeout 300" in run
    assert "'runtime smoke did not return in 5 minutes'" in run
    assert "taskkill /PID $p.Id /T /F" in run  # the app and its children
    assert "processes.txt" in run and "-Tail 200" in run
    assert run.rstrip().endswith("exit 1") and "if (-not $why) { exit 0 }" in run

    # Logs only: files are picked by .log or a logs folder, never the whole app data folder.
    assert "$_.Extension -eq '.log' -or $_.FullName -match '\\\\logs\\\\'" in run
    assert "CommandLine" not in run
    upload = steps[steps.index(smoke) + 1]
    assert upload["uses"].startswith("actions/upload-artifact")
    assert upload["if"] == "${{ failure() && steps.smoke.outcome == 'failure' }}"
    assert upload["with"]["name"] == "smoke-logs-${{ matrix.arch }}"
    assert upload["with"]["path"] == "${{ runner.temp }}/smoke-evidence"
    assert "LOCALAPPDATA" not in str(upload["with"])

    install = next(s for s in steps if str(s.get("name", "")).startswith("x64 installs"))["run"]
    summary = next(line for line in install.splitlines() if "GITHUB_STEP_SUMMARY" in line)
    assert "$ver" in summary and "the released app" in summary and "not the commit under test" in summary


def test_the_linux_vm_rows_are_the_macs_vm_jobs_on_both_ubuntus():
    """Containers on Linux run in Ducky's Linux VM (Lima on QEMU with KVM), as on the Mac: the
    Mac's VM jobs, with the same filters, on Ubuntu 22.04 and 24.04, behind walls=vm or all,
    `only` reruns single rows, and nothing is refused by design any more. The sandbox check
    runs on the VM row that has the engine."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "linux-tests.yml").read_text(encoding="utf-8"))
    plan = next(s for s in doc["jobs"]["walls-plan"]["steps"] if s.get("id") == "plan")["run"]
    for gone in ("REFUSED", "CONTAINER_WORDS", "CONTAINER_NEEDS", "containers_are_refused_on_linux"):
        assert gone not in plan, gone
    # Every filter of the Mac's VM jobs, in exactly one Linux VM row.
    mac = yaml.safe_load((ROOT / ".github" / "workflows" / "macos-tests.yml").read_text(encoding="utf-8"))
    select = next(s for s in mac["jobs"]["walls-select"]["steps"] if s.get("id") == "pick")["run"]
    mac_all = [w for sets, desktop in re.findall(r'\("vm-x64-[a-z-]+", "([^"]*)", "([^"]*)"', select) for w in (sets + " " + desktop).split()]
    # The Mac runs the live data cases over three rows by name prefix (one row ran past its limit);
    # together they are the Linux row's one `data_` filter, each case in exactly one of them.
    data_prefixes = [w.removeprefix("data::live::") for w in mac_all if w.startswith("data::live::")]
    data_src = (ROOT / "native_launcher/crates/backend/tests/desktop_cases/data.rs").read_text(encoding="utf-8")
    data_cases = re.findall(r"^    (data_[a-z_]+) => ", data_src, re.M)
    assert len(data_cases) >= 18 and data_prefixes
    for case in data_cases:
        assert sum(case.startswith(p) for p in data_prefixes) == 1, case
    mac_newer = {w.split("::")[0] for w in mac_all if w.startswith(("next_", "round_two::"))}
    mac_words = sorted([w for w in mac_all if not w.startswith(("data::live::", "next_", "round_two::"))] + ["data_"])
    rows = re.findall(r'\("([a-z-]+)", "(walls_live|desktop_cases)", "([^"]+)", (True|False), (\d+), (\d+)\)', plan)
    # The newer sets (next_* and round_two) are rows of their own, on 24.04 only.
    newer, rows = [r for r in rows if r[0].startswith("next-")], [r for r in rows if not r[0].startswith("next-")]
    assert [name for name, *_ in newer] == ["next-vm", "next-walls", "next-apps", "next-round", "next-backup", "next-own-machine"]
    # The same sets as the Mac's, which has them over more rows.
    assert mac_newer == {w.split("::")[0] for _, _, filters, *_ in newer for w in _words(filters)[0]}
    assert 'in VM + (NEXT if version == "24.04" else [])' in plan
    assert len(rows) == 7 and mac_words
    assert sorted(w for _, _, filters, *_ in rows for w in _words(filters)[0]) == mac_words
    assert [name for name, _, _, check, *_ in rows if check == "True"] == ["guests"]  # the Mac's guests job runs the check too
    for name, _, _, _, minutes, limit in rows + newer:
        assert int(limit) < int(minutes) * 60 <= 360 * 60, name
    assert 'for version in ("22.04", "24.04"):' in plan and '"runner": f"ubuntu-{version}"' in plan
    assert '"needs": "kvm", "heavy": False, "vm": True' in plan
    assert 'assert not c["vm"] or "kvm" in c["needs"].split(",")' in plan
    # The tools set starts containers (the review engine cases): every row running it needs KVM too.
    assert 'assert "tools" not in c["filters"].split() or "kvm" in c["needs"].split(",")' in plan
    # udevadm trigger only queues the rule: the probe waits for it and sets the mode where it lost the race.
    probe = next(s for s in doc["jobs"]["walls"]["steps"] if s.get("id") == "probe")["run"]
    assert probe.index("udevadm trigger") < probe.index("udevadm settle --timeout=30") < probe.index("|| sudo chmod 0666 /dev/kvm") < probe.index("not readable and writable")
    assert 'assert not c["sandbox_check"] or c["vm"]' in plan
    assert '"vm": lambda c: c["vm"], "all": lambda c: True' in plan and 'not c["heavy"] and not c["vm"]' in plan
    on = doc.get("on") or doc[True]  # YAML reads a bare `on` as True
    assert on["workflow_dispatch"]["inputs"]["walls"]["options"] == ["none", "light", "heavy", "vm", "all"]
    for trigger in ("workflow_dispatch", "workflow_call"):
        assert on[trigger]["inputs"]["only"]["default"] == "", trigger
    assert 'only = os.environ.get("ONLY", "").split()' in plan and 'chosen = [c for c in chosen if c["case"] in only]' in plan
    assert "only" not in _jobs()["linux-tests"]["with"]  # the release runs every row

    # A runner without a usable /dev/kvm is unsupported with that reason, and a VM row may not
    # be: its verdict fails. The probe makes /dev/kvm usable, the build installs QEMU.
    steps = {s.get("name"): s for s in doc["jobs"]["walls"]["steps"]}
    probe = steps["Runner capabilities"]["run"]
    assert 'miss "no /dev/kvm on this runner"' in probe and 'KERNEL=="kvm", GROUP="kvm", MODE="0666"' in probe
    assert "udevadm control --reload-rules && sudo udevadm trigger --name-match=kvm" in probe
    # The runner's own QEMU: x86 on x64, qemu-system-arm (qemu-system-aarch64) on the arm row.
    assert '"qemu-system-$([ "$(uname -m)" = aarch64 ] && echo arm || echo x86)" qemu-utils' in steps["Build packages"]["run"]
    assert "may_be_unsupported" not in plan.split("VM = [", 1)[1].split("DISABLED", 1)[0]
    assert 'echo "DUCKY_SANDBOX_WALLS=vm" >> "$GITHUB_ENV"' in steps["The VM switch"]["run"]
    assert 'export WALLS_LIVE_DATA="${XDG_DATA_HOME:-$HOME/.local/share}"' in steps["Tests"]["run"]
    # Rows not picked are listed untested in the summary, never as passed.
    summary = next(s for s in doc["jobs"]["walls-summary"]["steps"] if s.get("name") == "Summary")["run"]
    assert '| untested | | {why} |' in summary and 'bad.append(f"{case}: no result")' in summary

    # The candidate's own sandbox-check --full: after the tests, before Cleanup, time-limited;
    # a VM row checks the VM in the runner's own folder, any other row a throwaway one.
    steps = doc["jobs"]["walls"]["steps"]
    names = [s.get("name") for s in steps]
    assert names.index("Tests") < names.index("Sandbox check") < names.index("Cleanup")
    by = {s.get("name"): s for s in steps}
    check = by["Sandbox check"]
    assert "matrix.sandbox_check" in check["if"] and "steps.probe.outputs.supported == 'true'" in check["if"]
    assert check["timeout-minutes"] <= 30 and "timeout 900" in check["run"]
    assert "Ducky-Backend sandbox-check --full" in check["run"]
    assert 'LOCALAPPDATA="$DUCKY_WALLS_TMP/data"' in check["run"] and "XDG_DATA_HOME" not in check["run"]
    assert 'if [ "$VM" = true ]; then\n  timeout 900 native_launcher/target/debug/Ducky-Backend sandbox-check --full' in check["run"]
    assert 'must rm -rf "$DUCKY_WALLS_TMP"' in by["Cleanup"]["run"]
    # A failed or skipped check is a failed case with the check's reason; an unsupported
    # runner is the probe's to say, with its limitation, and is never a pass.
    result = by["Result"]
    assert result["env"]["CHECK"] == "${{ steps.check.outcome }}"
    assert result["env"]["CHECK_REASON"] == "${{ steps.check.outputs.reason }}"
    assert 'check != "success"' in result["run"] and '"sandbox_check_exit"' in result["run"]
    assert 'echo "limitation=$limitation" >> "$GITHUB_OUTPUT"' in by["Runner capabilities"]["run"]
    assert '"limitation": e.get("LIMITATION") or None' in result["run"]


def test_windows_walls_keep_each_runners_build_level_and_reason():
    """S9.10: cases that run report_level hand it WALLS_LIVE_LEVEL_FILE; Result keeps the object
    as "level" (additive, same schema name) and such a case without one is never passed; cases
    that don't run report_level are not failed for it. The summary shows build and level."""
    import json

    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "windows-tests.yml").read_text(encoding="utf-8"))
    cases = {c["case"]: c for c in json.loads(doc["env"]["WALLS_MATRIX"])}
    with_level = {name for name, c in cases.items() if "report_level" in c["filter"].split()}
    assert with_level == {"native-x64", "native-arm64"}

    steps = {s.get("name"): s for s in doc["jobs"]["walls-windows"]["steps"]}
    tests = steps["Tests"]["run"]
    gate = 'case " $FILTER " in *" report_level "*) export WALLS_LIVE_LEVEL_FILE="$RESULT_DIR/level.json" ;; esac'
    assert gate in tests and tests.index(gate) < tests.index("cargo test")  # set before the tests, native cases only

    result = steps["Result"]["run"]
    assert 'Test-Path "$dir\\level.json"' in result and "level = $level" in result
    assert "schema = 'ducky.walls.ci/1'" in result  # additive: the schema name stays
    demote = result.split("if ($status -eq 'passed' -and \" $env:FILTER \" -like '* report_level *' -and -not $level) {", 1)
    assert len(demote) == 2 and "$status = 'failed'" in demote[1].split("$result = ", 1)[0]
    assert result.index("$status = 'failed'") < result.index("$result = [ordered]@{")  # decided before it is written

    summary = next(s for s in doc["jobs"]["walls-summary"]["steps"] if s.get("name") == "Summary")["run"]
    assert 'r.get("level")' in summary and "build {level.get('build')} · {level.get('level')}" in summary
    assert 'no_level = "report_level" in case["filter"].split() and r.get("status") == "passed" and not level' in summary
    assert "or no_level):" in summary  # a native pass without a level fails the verdict


def test_macos_walls_read_the_level_file_and_always_run_the_sandbox_check():
    """report_level's answer is read from WALLS_LIVE_LEVEL_FILE (field `level`), not from a
    display string in a captured log; the result row keeps the object; the live sets print as
    they go; sandbox-check runs after a failed test set once the build succeeded."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "macos-tests.yml").read_text(encoding="utf-8"))
    steps = {s.get("name"): s for s in doc["jobs"]["walls"]["steps"]}
    tests = steps["Test sets"]
    run = steps["Test script"]["run"]
    assert tests["env"]["LEVEL_FILE"].endswith("/walls-results/level.json")
    export = 'if [ "$n" = report_level ]; then rm -f "$LEVEL_FILE"; export WALLS_LIVE_LEVEL_FILE="$LEVEL_FILE"; fi'
    assert export in run and run.index(export) < run.index("cargo test --manifest-path")
    assert 'cause="report_level wrote no level file"' in run and '[ "$got" != native ]' in run
    assert '["level"])\' "$LEVEL_FILE"' in run  # the JSON's own field (isolation.rs level_report)
    harness = (ROOT / "native_launcher/crates/backend/tests/walls_live/isolation.rs").read_text(encoding="utf-8")
    assert '"schema":{},"os":{},"build":{},"arch":{},"level":{},"reason":{}' in harness
    assert '"walls-level-detail: os={:?} build={} level={name} probe={}' in harness
    assert "grep -E '^walls-level-detail: ' \"$log\" | grep -F \"level=$EXPECT_LEVEL \"" in run
    assert 'grep -qF "$EXPECT_LEVEL" "$log"' not in run  # the old check of a captured log
    for line in [l for l in run.splitlines() if "--ignored" in l]:
        assert line.rstrip().endswith('--nocapture; done'), line
    assert run.count("grep -E '^test result:'") == 2  # counts never come from a test's own output

    assert steps["Build"]["id"] == "build"
    check = steps["sandbox-check --full"]
    assert check["if"] == "${{ !cancelled() && steps.build.outcome == 'success' && matrix.sandbox_check }}"
    assert '"exit":%s' in check["run"] and check["run"].rstrip().endswith("exit $code")
    names = list(steps)
    assert names.index("Test sets") < names.index("sandbox-check --full") < names.index("Cleanup")

    row = steps["Result row"]["run"]
    assert '(results / "level.json").read_text' in row and '"level": level,' in row
    summary = next(s for s in doc["jobs"]["walls-summary"]["steps"] if s.get("name") == "Summarize")["run"]
    assert "build {level.get('build')} · {level.get('level')}" in summary


def test_linux_walls_show_each_failure_at_once_and_name_leftovers():
    """A cancelled case must still hold its failures' text: one test per invocation with
    --nocapture, each under its own time limit (timed out = failed, by name), and Cleanup
    prints every leftover's pid, age and command line before it kills anything."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "linux-tests.yml").read_text(encoding="utf-8"))
    plan = next(s for s in doc["jobs"]["walls-plan"]["steps"] if s.get("id") == "plan")["run"]
    assert 'c.setdefault("test_limit"' in plan
    walls = doc["jobs"]["walls"]
    assert walls["env"]["TEST_LIMIT"] == "${{ matrix.test_limit }}"
    steps = {s.get("name"): s for s in walls["steps"]}

    tests = steps["Tests"]["run"]
    assert "set -o pipefail" in tests
    line = next(l for l in tests.splitlines() if "cargo test" in l)
    assert 'timeout -k 15 "$limit" cargo test' in line  # every test has a limit
    # The row's limit, or a longer one named in slow_tests for that one test.
    assert "limit=$TEST_LIMIT\n" in tests and 'for slow in $SLOW_TESTS; do [ "${slow%%=*}" = "$t" ] && limit=${slow#*=}; done' in tests
    assert tests.index("limit=$TEST_LIMIT") < tests.index("for slow in $SLOW_TESTS") < tests.index(line)
    assert '--exact "$t"' in line and "--nocapture" in line  # one test, output as it happens
    assert "$FILTERS" not in line  # never the whole selection in one invocation
    assert 'verdict="timed out after $limit s"' in tests
    # A clean exit passes; nothing reads a test's output as "not in this version" any more.
    assert "unsupported" not in tests and "not in this version" not in tests
    assert "0) verdict=passed ;;" in tests
    assert tests.index("timed out after") < tests.index('>> "$results"') < tests.index("\ndone\n")  # recorded test by test (the loop's own done)
    assert 'timeout -k 15 "$TEST_LIMIT" cargo test' in steps["AppArmor userns levels"]["run"]

    cleanup = steps["Cleanup"]["run"]
    show, kill = cleanup.index("procs 'Ducky-Backend"), cleanup.index("kill -KILL")
    assert "ps -o pid=,pgid=,etimes=,args=" in cleanup  # pid, group, age, full command line
    assert show < kill < cleanup.index("pkill -f qemu-system") < cleanup.index('left=""')  # print, kill the groups, then scan
    assert '"$RUNNER_TEMP/test-groups"' in cleanup and '>> "$RUNNER_TEMP/test-groups"' in tests
    assert 'procs Ducky-Backend && left="$left backend"' in cleanup  # a survivor is named, and still fails
    assert '[ -z "$bad" ] || exit 1' in cleanup

    result = steps["Result"]["run"]
    assert '"tests_failed": tests_failed' in result and "tests.tsv" in result


def test_linux_walls_read_three_apparmor_states_and_install_the_starter_as_the_package_does():
    """Ubuntu 24.04: no Ducky rule is Missing, the bwrap rule alone is still Missing in Ducky's
    own words, and only the namespace starter with both rules loaded is Native. The workflow
    uses the package's own install commands, never a rule for the system's unshare, and
    Cleanup takes both rules and the starter away again."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "linux-tests.yml").read_text(encoding="utf-8"))
    steps = {s.get("name"): s for s in doc["jobs"]["walls"]["steps"]}
    names = list(steps)
    run = steps["AppArmor userns levels"]["run"]
    assert "set -o pipefail" in run and "grep -q" not in run  # grep -q would cut aa-status off under pipefail

    states = [run.index("level Missing AppArmor"), run.index('level Missing "Allow Ducky\'s sandbox rule"'), run.index('level Native ""')]
    assert states == sorted(states) and run.count("\nlevel ") == 3
    first, second, third = run[:states[0]], run[states[0]:states[1]], run[states[1]:states[2]]
    assert "apparmor_parser -R" in first and "apparmor_parser -r" not in first  # 1: nothing of Ducky's loaded
    assert "sudo rm -f /opt/uefn-ducky/unshare" in first
    assert "apparmor_parser -r /etc/apparmor.d/uefn-ducky-bwrap" in second and "unshare" not in second  # 2: the bwrap rule only
    # The reason of state 2 is Ducky's text (walls/linux.rs ALLOW_APPARMOR), not unshare's raw line.
    linux_rs = (ROOT / "native_launcher/crates/backend/src/sandbox/walls/linux.rs").read_text(encoding="utf-8")
    assert 'ALLOW_APPARMOR: &str = "Allow Ducky\'s sandbox rule (AppArmor)."' in linux_rs
    # 1 and 2 are read with podman off the PATH, 3 on the runner's own PATH.
    assert "PATH=$level_path WALLS_LIVE_EXPECT_LEVEL=$1 WALLS_LIVE_EXPECT_REASON=$2 " in run
    hidden = run.index('rm -f "$without/$n/podman"')
    assert hidden < run.index("if PATH=$level_path command -v podman; then") < states[0]
    assert "level_path=$PATH" not in run[:states[1]] and "level_path=$PATH" in third
    # A podman on PATH is no engine: Linux containers run in Ducky's Lima VM (QEMU with KVM),
    # which a PC without KVM and QEMU can't use, so the PC's podman never stands in for walls.
    engine_rs = (ROOT / "native_launcher/crates/backend/src/sandbox/vm/engine.rs").read_text(encoding="utf-8")
    assert "Os::MacOs | Os::Linux => limactl(paths)," in engine_rs and "linux_engine_on" not in engine_rs
    state_rs = (ROOT / "native_launcher/crates/backend/src/sandbox/vm/engine/machine_state.rs").read_text(encoding="utf-8")
    linux_state = state_rs[state_rs.index("        Os::Linux => {\n            use super::super::kvm::{self, Kvm};"):]
    assert linux_state.index("kvm::KVM_MISSING") < linux_state.index("machine_state(os, name, probes)")

    # 3: the commands of the package's install script, same owner and mode.
    deb = (ROOT / "build/linux/deb/build_deb.sh").read_text(encoding="utf-8")
    copy = "install -o root -g root -m755 /usr/bin/unshare"
    assert f'{copy} "$starter"' in deb and "starter=/opt/uefn-ducky/unshare\n" in deb
    setup = [f"sudo {copy} /opt/uefn-ducky/unshare", 'sudo install -m644 "$RULES/uefn-ducky-unshare" /etc/apparmor.d/uefn-ducky-unshare',
             "sudo apparmor_parser -r /etc/apparmor.d/uefn-ducky-unshare"]
    at = [third.index(line) for line in setup]
    assert at == sorted(at) and "sudo install -d -o root -g root -m755 /opt/uefn-ducky\n" in third

    # Every other Ubuntu 24.04 case that starts walled programs gets the same install before its tests.
    native = steps["Native walls setup"]
    assert "matrix.native_walls" in native["if"] and names.index("Native walls setup") < names.index("Tests")
    for line in ["sudo apparmor_parser -r /etc/apparmor.d/uefn-ducky-bwrap", *setup]:
        assert line in native["run"], line
    plan = next(s for s in doc["jobs"]["walls-plan"]["steps"] if s.get("id") == "plan")["run"]
    rows = {m.group(1): m.group(0) for m in re.finditer(r'\{"case": "([a-z0-9.-]+)".*?\}', plan, re.S)}
    wanted = {case for case, row in rows.items() if '"native_walls": True' in row}
    # The VM rows run in Ducky's VM, not the native walls.
    assert wanted == {"memcg-fallback"}
    for case in wanted:
        assert '"runner": "ubuntu-24.04"' in rows[case] and "apparmor" in rows[case], case

    # Never a rule for the system's unshare: it is only ever the source of the copy.
    for step in (run, native["run"]):
        for line in step.splitlines():
            assert "/usr/bin/unshare" not in line or line.strip().startswith(f"sudo {copy} "), line
    for rule in ("uefn-ducky-bwrap", "uefn-ducky-unshare"):
        assert "/usr/bin/unshare" not in (ROOT / "build/linux/apparmor" / rule).read_text(encoding="utf-8")

    # Cleanup: both rules unloaded and deleted and the starter removed through `must`; the scan looks for all three.
    cleanup = steps["Cleanup"]["run"]
    assert cleanup.count("for rule in uefn-ducky-bwrap uefn-ducky-unshare; do") == 2
    assert 'must sudo apparmor_parser -R "build/linux/apparmor/$rule"' in cleanup and 'must sudo rm -f "/etc/apparmor.d/$rule"' in cleanup
    assert "must sudo rm -f /opt/uefn-ducky/unshare" in cleanup
    scan = cleanup[cleanup.index('left=""'):]
    assert 'left="$left $rule"' in scan and '[ -e /opt/uefn-ducky/unshare ] && left="$left starter"' in scan


def test_windows_sandbox_check_runs_where_the_vm_cases_ran_and_prints_its_report(tmp_path):
    """Ducky's VM is named per data folder and the check never sets it up: it runs after Tests
    and before Cleanup in the folder the VM cases used (the runner's own, no override), prints
    the --out report and keeps every line. Native cases need the four quick lines only."""
    import json
    import subprocess
    import sys

    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "windows-tests.yml").read_text(encoding="utf-8"))
    steps = doc["jobs"]["walls-windows"]["steps"]
    names = [s.get("name") for s in steps]
    by = {s.get("name"): s for s in steps if s.get("name")}
    assert names.index("Tests") < names.index("Sandbox check") < names.index("Cleanup")  # before the folder's VM is shut down

    tests, check, cleanup = by["Tests"]["run"], by["Sandbox check"], by["Cleanup"]["run"]
    run = check["run"]
    # One data folder: the stacks and kube cases share the runner's own, the check overrides nothing.
    assert 'case "$CASE" in cluster-*|next-*|vm-fallback-*|fixtures-*) export WALLS_LIVE_DATA="$LOCALAPPDATA" DUCKY_FIXTURE_DATA="$LOCALAPPDATA" ;; esac' in tests
    assert tests.index("WALLS_LIVE_DATA=") < tests.index("cargo test")
    assert "LOCALAPPDATA=" not in run and "LOCALAPPDATA=" not in tests.replace('WALLS_LIVE_DATA="$LOCALAPPDATA"', "")
    assert "LOCALAPPDATA" not in cleanup and "wsl.exe --shutdown" in cleanup  # Cleanup stops the VM, after the check
    assert check["if"] == "${{ !cancelled() && steps.caps.outputs.supported == 'true' && steps.level.outputs.native != 'false' && (matrix.sandbox_check || startsWith(matrix.case, 'native-')) }}"
    assert check["env"] == {"FULL": "${{ matrix.sandbox_check }}"}
    assert 'sandbox-check --full --out "$report"' in run and 'sandbox-check --out "$report"' in run
    assert 'echo "exit=$code" >> "$GITHUB_OUTPUT"' in run

    # The step's own script, run for real on made-up reports.
    script = tmp_path / "print_report.py"
    script.write_text(run.split("<<'PY'\n", 1)[1].rsplit("\nPY", 1)[0], encoding="utf-8")
    quick = [{"id": i, "ok": True, "text": f"{i} holds", "fix": ""} for i in ("walls", "files", "local", "limits")]
    engine = [{"id": "engine", "ok": False, "text": "Ducky's Linux VM isn't set up on this PC", "fix": "Set it up"}]
    engine += [{"id": i, "ok": False, "text": "skipped: the engine didn't start", "fix": "Set it up"} for i in ("image", "cap", "stack", "kube")]

    def play(lines, code, full):
        folder = tmp_path / f"{code}-{full}-{len(lines or [])}"
        folder.mkdir()
        report = folder / "sandbox-check.json"
        if lines is not None:
            report.write_text(json.dumps({"mode": "full", "ok": code == 0, "lines": lines}), encoding="utf-8")
        out = folder / "github_output"
        done = subprocess.run([sys.executable, str(script), str(report), str(code), full], capture_output=True, text=True,
                              env={**__import__("os").environ, "GITHUB_OUTPUT": str(out), "PYTHONUTF8": "1"})
        kept = folder / "sandbox-check-lines.json"
        return done, out.read_text(encoding="utf-8"), json.loads(kept.read_text(encoding="utf-8")) if kept.exists() else None

    done, output, kept = play(quick + engine, 1, "true")  # a VM case whose engine is not set up: failed, with the reason
    assert done.returncode == 1 and "FAIL engine  Ducky's Linux VM isn't set up on this PC" in done.stdout
    assert "ok   walls   walls holds" in done.stdout and "     fix: Set it up" in done.stdout
    assert "reason=engine: Ducky's Linux VM isn't set up on this PC\n" == output
    assert "::error::sandbox-check exited 1: engine: Ducky's Linux VM isn't set up on this PC" in done.stdout
    assert [line["id"] for line in kept] == ["walls", "files", "local", "limits", "engine", "image", "cap", "stack", "kube"]

    done, output, kept = play(quick + [dict(line, ok=True, fix="") for line in engine], 0, "true")  # all nine ok
    assert done.returncode == 0 and output == "reason=\n" and all(line["ok"] is True for line in kept)

    done, output, kept = play(quick, 0, "")  # a native case: four lines are the proof, five did not run
    assert done.returncode == 0 and output == "reason=\n"
    assert [line["ok"] for line in kept] == [True] * 4 + [None] * 5
    assert done.stdout.count("not run: no engine on this runner") == 5 and "FAIL" not in done.stdout

    done, output, kept = play([dict(quick[0], ok=False, text="no walls")] + quick[1:], 1, "")  # a native wall line fails the case
    assert done.returncode == 1 and output == "reason=walls: no walls\n"

    done, output, kept = play(None, 0, "true")  # no report is never a pass
    assert done.returncode == 1 and output == "reason=no report written\n" and kept == []

    result = by["Result"]
    assert result["env"]["CHECK_EXIT"] == "${{ steps.check.outputs.exit }}"
    assert result["env"]["CHECK_REASON"] == "${{ steps.check.outputs.reason }}"
    body = result["run"]
    assert "sandbox_check_exit = " in body and 'sandbox_check_reason = "$env:CHECK_REASON"; sandbox_check = $checkLines' in body
    assert 'Test-Path "$dir\\sandbox-check-lines.json"' in body
    assert "$env:CHECK -in '', 'skipped', 'success'" in body  # a failed check is never a passed case
    summary = next(s for s in doc["jobs"]["walls-summary"]["steps"] if s.get("name") == "Summary")["run"]
    assert "r.get(\"sandbox_check_reason\")" in summary


def test_vm_jobs_set_the_vm_up_first_skip_their_sets_when_it_fails_and_remove_it():
    """No VM case sets Ducky's Linux VM up, so the Windows and Mac VM jobs let the product do
    it first (the live case behind WALLS_LIVE_SETUP_VM=1), built beforehand and under its own
    limit, in the data folder the VM cases use. A failed set-up skips the VM sets and its
    reason is the result's; Cleanup removes the VM with the product's own command."""
    import yaml

    def steps_of(workflow, job):
        doc = yaml.safe_load((ROOT / ".github" / "workflows" / workflow).read_text(encoding="utf-8"))
        return doc, doc["jobs"][job]["steps"]

    harness = (ROOT / "native_launcher/crates/backend/tests/walls_live/guests.rs").read_text(encoding="utf-8")
    assert '"setup_vm_on_a_fresh_machine"' in harness and "WALLS_LIVE_SETUP_VM" in harness
    command = "-p backend --test walls_live -- --ignored --exact guests::setup_vm_on_a_fresh_machine --nocapture"
    win_doc, win = steps_of("windows-tests.yml", "walls-windows")
    mac_doc, mac = steps_of("macos-tests.yml", "walls")
    _, linux = steps_of("linux-tests.yml", "walls")
    for steps, build, first_set, vm_only, exe in (
        (win, "VM build", "Tests", "${{ steps.caps.outputs.supported == 'true' && matrix.cap == 'wsl' && matrix.case != 'next-vm-x64' }}", "native_launcher\\target\\debug\\Ducky-Backend.exe"),
        (mac, "Build", "Test sets", "${{ !cancelled() && steps.build.outcome == 'success' && matrix.mode == 'vm' && matrix.skip == '' && !matrix.own_vm }}", "native_launcher/target/debug/Ducky-Backend"),
        (linux, "VM build", "Tests", "steps.probe.outputs.supported == 'true' && steps.list.outputs.listed != '0' && matrix.vm && !matrix.own_vm", "native_launcher/target/debug/Ducky-Backend"),
    ):
        names = [s.get("name") for s in steps]
        by = {s.get("name"): s for s in steps if s.get("name")}
        setup = by["VM set-up"]
        # Built first, set up before the first VM set, removed after the last.
        assert names.index(build) < names.index("VM set-up") < names.index(first_set) < names.index("Cleanup")
        assert "--test walls_live --no-run" in by[build]["run"]
        assert setup["id"] == "vm_setup" and setup["if"] == vm_only
        # The case waits at most 25 minutes, and six times that on the slow VM (150).
        limit = re.fullmatch(r"\$\{\{ matrix\.slow_vm && (\d+) \|\| (\d+) \}\}", str(setup["timeout-minutes"])) if steps is linux else None
        assert min(int(limit[1]) - 120, int(limit[2])) >= 30 if limit else setup["timeout-minutes"] >= 30
        assert setup["env"] == {"WALLS_LIVE_SETUP_VM": "1"}
        run = setup["run"]
        assert command in run
        assert "LOCALAPPDATA" not in run and "WALLS_LIVE_DATA" not in run  # the product's own data folder
        assert "grep -q 'guests::setup_vm_on_a_fresh_machine: ready after'" in run  # the skip line is not a set-up
        assert "reason=$(grep -A1 'panicked at' \"$out\" | sed -n 2p" in run  # the product's own words
        assert 'echo "reason=$reason" >> "$GITHUB_OUTPUT"' in run and run.rstrip().endswith("exit 1")
        # Set-up failed: the VM sets are not run.
        ready = "(matrix.mode != 'vm' || matrix.own_vm || steps.vm_setup.outcome == 'success')" if steps is mac else "steps.vm_setup.outcome != 'failure'"
        assert ready in by[first_set]["if"]
        cleanup = by["Cleanup"]
        assert cleanup["env"]["VM_SETUP"] == "${{ steps.vm_setup.outcome }}"
        assert exe in cleanup["run"] and "--remove-sandbox-vm" in cleanup["run"]
        assert "was left" in cleanup["run"] or 'left="the sandbox VM' in cleanup["run"]  # what stayed is named

    by = {s.get("name"): s for s in win if s.get("name")}
    # The next_vm cases make VMs of their own, and Cleanup keeps a VM they left stopped: no set-up.
    assert by["VM build"]["if"].replace(" }}", " && matrix.case != 'next-vm-x64' }}") == by["VM set-up"]["if"]
    cleanup = by["Cleanup"]["run"]
    # Ducky-Backend.exe is windowed: & would not wait or set an exit code. The real code is read,
    # and a removal without one says why it did not run; either way a VM left fails Cleanup.
    assert "Start-Process $exe -ArgumentList '--remove-sandbox-vm' -PassThru" in cleanup and "& $exe" not in cleanup
    assert "$code = $p.ExitCode" in cleanup and "if ($code -ne 0) { $bad += " in cleanup
    assert '$bad += "the sandbox VM was left (--remove-sandbox-vm did not run: $why)' in cleanup
    assert cleanup.index("--remove-sandbox-vm") < cleanup.index("wsl.exe --shutdown")  # removed while WSL still answers
    result = by["Result"]
    assert result["env"]["VM_SETUP"] == "${{ steps.vm_setup.outcome }}"
    assert result["env"]["VM_SETUP_REASON"] == "${{ steps.vm_setup.outputs.reason }}"
    body = result["run"]
    assert "if ($env:VM_SETUP -eq 'failure') { $reason = \"VM set-up failed: " in body and "reason = $reason; vm_setup = " in body
    assert "elseif ($env:TESTS -eq 'success' -and" in body  # skipped tests are never a passed case
    # Unsupported stays the runner's own limitation (no WSL, no virtualization), decided before set-up.
    assert "if ($env:SUPPORTED -ne 'true' -or $noWalls) { if ($env:REQUIRED -eq 'true') { 'failed' } else { 'unsupported' } }" in body
    summary = next(s for s in win_doc["jobs"]["walls-summary"]["steps"] if s.get("name") == "Summary")["run"]
    assert 'why = r.get("limitation") or r.get("reason") or ""' in summary

    by = {s.get("name"): s for s in linux if s.get("name")}
    # The next_vm cases make VMs of their own and refuse to run beside another: built, not set up.
    assert by["VM build"]["if"] + " && !matrix.own_vm" == by["VM set-up"]["if"]
    result = by["Result"]
    assert result["env"]["VM_SETUP"] == "${{ steps.vm_setup.outcome }}"
    assert result["env"]["VM_SETUP_REASON"] == "${{ steps.vm_setup.outputs.reason }}"
    assert 'elif e.get("VM_SETUP") == "failure":' in result["run"] and 'reason = "VM set-up failed: "' in result["run"]
    cleanup = by["Cleanup"]["run"]
    assert cleanup.index("--remove-sandbox-vm") < cleanup.index("pkill -f qemu-system")  # removed while its qemu still runs
    assert '[ "$VM" = true ] && [ -e "$vm_data" ] && left="$left vm-data"' in cleanup

    by = {s.get("name"): s for s in mac if s.get("name")}
    row = by["Result row"]
    assert row["env"]["VM_SETUP"] == "${{ steps.vm_setup.outcome }}"
    assert row["env"]["VM_SETUP_REASON"] == "${{ steps.vm_setup.outputs.reason }}"
    assert 'elif env.get("VM_SETUP") == "failure":' in row["run"] and 'outcome, cause = "fail", reason' in row["run"]
    assert '"reason": reason,' in row["run"]
    # Every VM job gets the set-up; the Intel VM jobs get the time for it.
    select = next(s for s in mac_doc["jobs"]["walls-select"]["steps"] if s.get("id") == "pick")["run"]
    # The Mac's real cluster (its own Lima VM) runs the k8s set in a row of its own, never beside
    # the guest sets: together they took the runner down (run 50572508195).
    assert '("vm-x64-cluster", "k8s", "", False, 180),' in select
    # On the standard Intel runner only, the cluster row's cases are skipped with a plain line
    # (a cluster never came up inside its VM there, run 50657906580); a larger runner runs them.
    assert 'STANDARD_VM_RUNNER = "macos-15-intel"' in select
    assert 'SKIP_ON_STANDARD = {"vm-x64-cluster": "Mac cluster cases - a cluster inside the VM does not start within 600 s on the standard GitHub Mac runner (run 50657906580); not tested on Mac"}' in select
    assert 'e["skip"] = SKIP_ON_STANDARD.get(e["id"], "") if e["mode"] == "vm" and e["runner"] == STANDARD_VM_RUNNER else ""' in select
    skip = by["Skipped on this runner"]
    assert skip["if"] == "${{ steps.cap.outputs.ok == 'true' && matrix.skip != '' }}"
    assert '"outcome":"skipped"' in skip["run"] and '"cause":"SKIPPED: %s"' in skip["run"]
    assert 'line="SKIPPED: $SKIP · $total cases skipped' in skip["run"] and 'echo "$line" >> "$GITHUB_STEP_SUMMARY"' in skip["run"]
    assert '[ "$n" -gt 0 ] ||' in skip["run"]  # a filter naming no case is never a skip
    for name in ("Build", "VM set-up", "Test sets"):
        assert "matrix.skip == ''" in by[name]["if"], name
    assert "matrix.skip" not in by["The VM switch"]["if"]  # the same runner still gets its one CPU
    assert row["env"]["SKIP"] == "${{ matrix.skip }}" and '"skipped": ("SKIPPED: " + env["SKIP"])' in row["run"]
    summary = next(s for s in mac_doc["jobs"]["walls-summary"]["steps"] if s.get("name") == "Summarize")["run"]
    assert 'bad = s["outcome"] in ("fail", "untested")' in summary  # skipped shows, never fails
    assert '("vm-x64-guests", "vm caps::container_ caps::budget_", ' in select
    mac_on = mac_doc.get("on") or mac_doc[True]  # YAML reads a bare `on` as True
    assert mac_on["workflow_dispatch"]["inputs"]["walls"]["options"] == ["none", "native", "vm", "all", "release", "big"]
    # `only` reruns single jobs; empty by default, and the release's call doesn't pass it.
    for trigger in ("workflow_dispatch", "workflow_call"):
        assert mac_on[trigger]["inputs"]["only"]["default"] == "", trigger
    assert "only" not in _jobs()["walls-macos"]["with"]
    assert 'only = os.environ.get("ONLY", "").split()' in select and "chosen = [e for e in chosen if e[\"id\"] in only]" in select
    assert '"group": "vm", "runner": vm_runner, "arch": "x64", "mode": "vm"' in select
    assert "SKIP_CASE" not in select and "SKIP_CASE" not in by["Test script"]["run"]  # no single case is left out
    for job in ("guests", "cluster", "files", "data-a", "data-b", "data-c", "projects", "images", "soak-cycles", "soak-idle"):
        assert f'("vm-x64-{job}", ' in select, job
    # Five Macs at once: the two longest of the older rows (160 minutes) take the first slots.
    started = re.findall(r'^    \("vm-x64-([a-z-]+)", ', select, re.M)
    assert len(started) == 20 and set(started[:2]) == {"projects", "data-b"}
    # A case that needs a cluster says why it did not run; the reason goes from the plan to the cases.
    switch = by["The VM switch"]
    assert switch["env"] == {"NO_CLUSTER": "${{ matrix.no_cluster }}"} and 'echo "WALLS_LIVE_NO_CLUSTER=$NO_CLUSTER" >> "$GITHUB_ENV"' in switch["run"]
    # Saved keys: the newer rows' own keychain, tried before any case and handed to each test Ducky.
    keychain, names = by["Keychain"], [s.get("name") for s in mac]
    assert "startsWith(matrix.id, 'vm-x64-next-')" in keychain["if"] and names.index("Keychain") < names.index("VM set-up")
    order = [keychain["run"].index(w) for w in ("create-keychain", "unlock-keychain", "default-keychain", "find-generic-password", "WALLS_LIVE_KEYCHAIN=")]
    assert order == sorted(order) and 'security delete-keychain "$WALLS_LIVE_KEYCHAIN"' in by["Cleanup"]["run"]
    helper = (ROOT / "native_launcher/crates/backend/tests/walls_live/this_pc.rs").read_text(encoding="utf-8")
    assert 'KEYCHAIN: &str = "WALLS_LIVE_KEYCHAIN"' in helper
    assert mac_doc["jobs"]["walls"]["timeout-minutes"] == "${{ matrix.timeout }}"
    # The CPU override under the name the product's set-up reads.
    product = (ROOT / "native_launcher/crates/backend/src/sandbox/vm/macos.rs").read_text(encoding="utf-8")
    assert 'CPU_OVERRIDE_ENV: &str = "DUCKY_TEST_VM_CPUS"' in product
    switch = by["The VM switch"]["run"]
    assert 'echo "DUCKY_TEST_VM_CPUS=1" >> "$GITHUB_ENV"' in switch and "DUCKY_VM_CPUS" not in switch
    # The product downloads its own pinned Lima at set-up: the job installs none.
    assert "brew install lima" not in (ROOT / ".github/workflows/macos-tests.yml").read_text(encoding="utf-8")
    # No fish on Intel: Homebrew would build LLVM and Rust from source for it, past the job's limit.
    suite = mac_doc["jobs"]["macos-tests"]
    # The suite's backend is the same quick build as on Linux: as shipped it took 58 of the job's minutes.
    quick = yaml.safe_load((ROOT / ".github/workflows/linux-tests.yml").read_text(encoding="utf-8"))["jobs"]["linux-tests"]["env"]
    assert quick["CARGO_PROFILE_BACKEND_LTO"] == "off" and quick.items() <= suite["env"].items()
    assert suite["timeout-minutes"] >= 150
    # The parity suite's route tests need the ui_port example on every system that runs it.
    order = [s.get("name") for s in suite["steps"]]
    assert order.index("Build ui_port for the parity suite") < order.index("pytest parity")
    ui_port = suite["steps"][order.index("Build ui_port for the parity suite")]["run"]
    assert "-p server --example ui_port" in ui_port and "DUCKY_UI_PORT_EXE=$EXE" in ui_port
    packages = next(s for s in suite["steps"] if s.get("name") == "System packages")
    assert packages["run"] == "brew install portaudio ${{ matrix.arch == 'arm64' && 'fish' || '' }}"
    assert 'lima_in(&tools, || runtimes::setup_pinned("lima"))' in product


def test_the_big_project_memory_test_runs_as_a_report_on_windows_and_linux():
    """Twelve agents in a big project once held gigabytes and no test noticed. Until it was green
    twice on GitHub it reports: red, it stops neither a release nor the tests after it."""
    import yaml

    wf = ROOT / ".github" / "workflows"
    windows = yaml.safe_load((wf / "windows-tests.yml").read_text(encoding="utf-8"))["jobs"]["perf-budgets"]
    steps = {s.get("name"): s for s in windows["steps"]}
    perf = steps["pytest tests/perf -m slow"]
    assert "pytest tests/perf -m slow" in perf["run"]  # the whole folder: a new test joins by itself
    assert windows["continue-on-error"] is True and perf["continue-on-error"] is True
    assert perf["timeout-minutes"] == 35 and windows["timeout-minutes"] >= 80  # and the build before it
    pattern = re.search(r're\.search\(r"([^"]+)"', steps["Summary"]["run"]).group(1)
    for line in ("big project: host 540 MB at its peak", ".big project, 1.2.554: host 1640 MB", "  holds   12.5 MB  chats._cache (dict, 300)"):
        assert re.search(pattern, line), line
    suite = yaml.safe_load((wf / "linux-tests.yml").read_text(encoding="utf-8"))["jobs"]["linux-tests"]
    names = [s.get("name") for s in suite["steps"]]
    report = suite["steps"][names.index("Big project memory (report)")]
    assert names.index("Build Ducky-Backend for the Python tests") < names.index("Big project memory (report)") < names.index("pytest")
    assert report["continue-on-error"] is True and report["timeout-minutes"] == 20
    assert report["if"] == "matrix.part == 'app' && matrix.runner == 'ubuntu-24.04'"
    assert "pytest tests/perf/test_big_project.py -m slow -q -s -rA" in report["run"] and "GITHUB_STEP_SUMMARY" in report["run"]
    test = (ROOT / "tests" / "perf" / "test_big_project.py").read_text(encoding="utf-8")
    assert 'print(f"big project: ' in test and 'print(f"  holds ' in test  # what both summaries look for


def test_the_idle_soak_watches_a_30_minute_window_and_the_restart_soak_is_unchanged():
    """The person's decision (2026-12-19): a 30-minute idle window each round, not 120. Only the
    idle soak's row gets DUCKY_SOAK_MINUTES; the restart soak (cycles, warm-up) stays as it was."""
    import json

    import yaml

    wf = ROOT / ".github" / "workflows"
    product = (ROOT / "native_launcher/crates/backend/tests/desktop_cases/soak.rs").read_text(encoding="utf-8")
    assert 'env_u64("DUCKY_SOAK_MINUTES", 120)' in product  # the setting the idle soak reads
    restart = product.split("fn soak_live_restart_cycles_leave_no_orphans")[1].split("/// Stopped for `DUCKY_SOAK_MINUTES`")[0]
    assert "DUCKY_SOAK_MINUTES" not in restart and "ducky_cycles(" in restart  # the restart soak never reads the window
    assert "DUCKY_SOAK_CYCLES" not in "".join((wf / n).read_text(encoding="utf-8") for n in ("linux-tests.yml", "macos-tests.yml", "windows-tests.yml"))

    linux = yaml.safe_load((wf / "linux-tests.yml").read_text(encoding="utf-8"))
    plan = next(s for j in linux["jobs"].values() for s in j.get("steps", []) if s.get("name") == "Validate and plan")["run"]
    assert '("soak-idle", "desktop_cases", "soak_live_idle_window_stays_flat", False, 90, 2700),' in plan
    assert '("soak-cycles", "desktop_cases", "soak_live_restart_cycles_leave_no_orphans", False, 180, 9000),' in plan
    tests = next(s for j in linux["jobs"].values() for s in j.get("steps", []) if s.get("id") == "run")["run"]
    assert 'case "$CASE" in vm-soak-idle-*) export DUCKY_SOAK_MINUTES=30 ;; esac' in tests

    mac = yaml.safe_load((wf / "macos-tests.yml").read_text(encoding="utf-8"))
    pick = next(s for s in mac["jobs"]["walls-select"]["steps"] if s.get("id") == "pick")["run"]
    assert '("vm-x64-soak-idle", "", "soak_live_idle_window_stays_flat", False, 180),' in pick
    assert '("vm-x64-soak-cycles", "", "soak_live_restart_cycles_leave_no_orphans", False, 300),' in pick
    sets = next(s for s in mac["jobs"]["walls"]["steps"] if s.get("name") == "Test script")["run"]
    assert '[ "$JOB_ID" != vm-x64-soak-idle ] || export DUCKY_SOAK_MINUTES=30' in sets

    win = yaml.safe_load((wf / "windows-tests.yml").read_text(encoding="utf-8"))
    rows = {c["case"]: c for c in json.loads(win["env"]["WALLS_MATRIX"])}
    # A row each: the idle window alone, and every other soak case (skipping only that one).
    assert rows["soak-idle-x64"]["filter"] == "soak_live_idle_window_stays_flat"
    assert rows["soak-x64"]["filter"] == "soak_ --skip soak_live_idle_window_stays_flat"
    assert rows["soak-x64"]["timeout"] == rows["soak-idle-x64"]["timeout"] == 180  # the restart soak's time
    assert product.count("fn soak_live_idle_window_stays_flat() {\n") == 1  # the one case --skip names
    tests = next(s for s in win["jobs"]["walls-windows"]["steps"] if s.get("name") == "Tests")["run"]
    assert 'soak-*) export WALLS_LIVE_DATA="$LOCALAPPDATA" DUCKY_FIXTURE_DATA="$LOCALAPPDATA" DUCKY_SOAK_MINUTES=30 ;;' in tests


def test_the_disk_row_says_what_its_pc_has_left_and_every_case_ends_by_itself():
    """Dec 28 2026: GitHub lost the PC of next-vm-x64 in the middle of its tests, without a log."""
    import json

    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "windows-tests.yml").read_text(encoding="utf-8"))
    by = {s.get("name"): s for s in doc["jobs"]["walls-windows"]["steps"]}
    tests = by["Tests"]["run"]
    watch = tests.split('if [ "$CASE" = next-vm-x64 ]; then', 1)[1].split("\nfi\n", 1)[0]
    assert "/proc/meminfo" in watch and "df -m /c /d" in watch and "sleep 30" in watch and "trap 'kill '$!'" in watch
    assert tests.index("/proc/meminfo") < tests.index("cargo test")
    row = next(c for c in json.loads(doc["env"]["WALLS_MATRIX"]) if c["case"] == "next-vm-x64")
    assert row["filter"] == "next_vm:: --test-threads=1"  # no case is left out
    case = (ROOT / "native_launcher/crates/backend/tests/walls_live/next_vm.rs").read_text(encoding="utf-8")
    limit = int(re.search(r"const CASE: .*cfg!\(windows\) \{ (\d+) \}", case)[1])
    assert limit <= 25 and case.count("    on_its_own_vm(\"") * limit + 60 <= row["timeout"]  # an hour to build and set up
    # All of WSL is ended on GitHub's throwaway PC only.
    body = case.split("fn end_wsl(", 1)[1].split("\n}\n", 1)[0]
    assert body.index('Ok("github-hosted")') < body.index("return;") < body.index("--shutdown") and case.count('"--shutdown"') == 1


def _runs_for(condition: str, row: dict, **outputs: str) -> bool:
    """A step's `if` for one matrix row: `==`, `!=`, `&&`, `||`, `!`, brackets and startsWith, as GitHub
    reads them. Anything else in it fails here, so a rule this can't read is never taken as kept."""
    said = re.fullmatch(r"\$\{\{ (.*) \}\}", condition)[1]
    known = {**{f"matrix.{key}": value for key, value in row.items()}, **outputs}
    parts = re.findall(r"'[^']*'|[\w.]+|&&|\|\||==|!=|[!(),]|\S", said)
    words = {"&&": "and", "||": "or", "!": "not", "startsWith": "str.startswith", **{p: p for p in ("==", "!=", "(", ")", ",")}}
    python = [p if p.startswith("'") else words.get(p) or repr(known[p]) for p in parts]
    return bool(eval(" ".join(python), {"__builtins__": {}, "str": str}))


def _without_a_distro(doc: dict) -> list[str]:
    """The rows whose steps use Ducky's VM while it is the PC's default distro."""
    import json

    steps = {s.get("name"): s for s in doc["jobs"]["walls-windows"]["steps"]}
    worked = {"steps.wsl_setup.outputs.limitation": "", "steps.caps.outputs.supported": "true"}
    runs = lambda step, row: _runs_for(steps[step]["if"], row, **worked)  # noqa: E731
    return [row["case"] for row in json.loads(doc["env"]["WALLS_MATRIX"])
            if (runs("VM build", row) or runs("VM set-up", row)) and not runs("Default distro", row)]


def test_every_row_that_uses_the_vm_has_a_default_distro_of_its_own():
    """GitHub's agent runs `ls` in the default distro every half minute. Three rows went red on it one
    after the other (soak, next-round, cluster): with Ducky's VM the only distro, it starts that."""
    import json

    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "windows-tests.yml").read_text(encoding="utf-8"))
    # ARM's rows: the distro is x64's, and a runner without virtualization must reach Capabilities.
    assert _without_a_distro(doc) == ["vm-fallback-arm64"]
    steps = [s.get("name") for s in doc["jobs"]["walls-windows"]["steps"]]
    assert steps.index("WSL 2 setup") < steps.index("Default distro") < steps.index("VM build") < steps.index("VM set-up")
    rows = json.loads(doc["env"]["WALLS_MATRIX"])
    new = {**next(r for r in rows if r["case"] == "next-apps-x64"), "case": "next-x-x64"}
    doc["env"]["WALLS_MATRIX"] = json.dumps([*rows, new])
    assert "next-x-x64" not in _without_a_distro(doc)
    # A list of names, as it was, misses it.
    distro = next(s for s in doc["jobs"]["walls-windows"]["steps"] if s.get("name") == "Default distro")
    distro["if"] = "${{ (startsWith(matrix.case, 'soak-') || matrix.case == 'next-round-x64') && steps.wsl_setup.outputs.limitation == '' }}"
    missed = _without_a_distro(doc)
    assert "next-x-x64" in missed and "cluster-x64" in missed and not {"soak-x64", "soak-idle-x64", "next-round-x64", "native-x64"} & set(missed)


def test_the_default_distros_step_can_not_hold_a_row():
    """A WSL call without an answer may not hold a release's row in a step of ten seconds."""
    import re

    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "windows-tests.yml").read_text(encoding="utf-8"))
    step = next(s for s in doc["jobs"]["walls-windows"]["steps"] if s.get("name") == "Default distro")
    assert step["timeout-minutes"] <= 15
    # WSL is asked only through the one function with the limit, and the download has its own.
    assert re.findall(r".*wsl\.exe.*", step["run"]) == [
        "  $run = Start-Process wsl.exe -ArgumentList $call -NoNewWindow -PassThru -RedirectStandardOutput $log"]
    assert "$run.WaitForExit($seconds * 1000)" in step["run"]
    assert all("-OperationTimeoutSeconds" in line for line in step["run"].splitlines() if "Invoke-WebRequest" in line)


def test_the_windows_workflow_accepts_its_own_rows(tmp_path):
    """The preflight's own check, run here on the workflow as it is: a set lost between two rows, a
    row it doesn't know or a changed plan fails here, not after a release has started."""
    import os
    import subprocess
    import sys

    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "windows-tests.yml").read_text(encoding="utf-8"))
    step = next(s for s in doc["jobs"]["walls-preflight"]["steps"] if s.get("name") == "Validate the Windows workflow definitions")
    script = tmp_path / "validate.py"
    script.write_text(step["run"].replace("${{ '${{' }}", "${{"), encoding="utf-8")  # as GitHub hands it to Python
    env = {**os.environ, "PYTHONUTF8": "1", "WALLS_LIVE_RS": str(ROOT / "native_launcher/crates/backend/tests/walls_live.rs")}
    done = subprocess.run([sys.executable, str(script)], cwd=ROOT, env=env, capture_output=True, text=True, encoding="utf-8")
    assert done.returncode == 0 and "workflow definitions ok" in done.stdout, done.stdout + done.stderr


def test_only_the_mirrored_row_changes_wsls_network_and_only_the_branch_run_leaves_main():
    """One row writes .wslconfig, before WSL's set-up, and a case that could not run there is no
    pass. A commit off main is taken only by a run started from sandbox-next."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "windows-tests.yml").read_text(encoding="utf-8"))
    steps = doc["jobs"]["walls-windows"]["steps"]
    names = [s.get("name") for s in steps]
    writers = [s for s in steps if "networkingMode=" in s.get("run", "") or "WALLS_LIVE_TEST_VM" in s.get("run", "")]
    assert [s["name"] for s in writers] == ["Mirrored networking"]
    assert writers[0]["if"] == "${{ matrix.case == 'next-mirrored-x64' }}"
    assert names.index("Mirrored networking") < names.index("WSL 2 setup")
    by = {s.get("name"): s for s in steps}
    # Asked before anything is built: a PC whose WSL can't mirror ends unsupported with the real mode.
    assert names.index("Default distro") < names.index("Capabilities")
    assert "--exec wslinfo --networking-mode" in by["Capabilities"]["run"] and "$limits += \"WSL's real networking mode is not mirrored" in by["Capabilities"]["run"]
    assert "--show-output" in by["Tests"]["run"] and "unsupported here: " in by["Tests"]["run"]
    assert by["Result"]["env"]["TESTS_UNSUPPORTED"] == "${{ steps.tests.outputs.unsupported }}"
    assert "$status -eq 'passed' -and $env:TESTS_UNSUPPORTED) { $status = 'unsupported'" in by["Result"]["run"]
    pin = next(s for s in doc["jobs"]["walls-preflight"]["steps"] if s.get("id") == "commit")["run"]
    assert 'on=origin/main\nif [ "$GITHUB_REF" = refs/heads/sandbox-next ]; then on=origin/sandbox-next; fi\n' in pin
    assert 'git merge-base --is-ancestor "$COMMIT" "$on" ||' in pin


def _words(filters: str) -> tuple[list[str], list[str]]:
    """A row's libtest filter: the words that pick a case by part of its name, and its --skip words."""
    return re.sub(r"--skip \S+|--\S+", " ", filters).split(), re.findall(r"--skip (\S+)", filters)


def _live_cases(target: str) -> list[str]:
    """Every `#[ignore]` case of a sandbox test program as libtest names it, read from its source:
    plain functions, and the ones a `name!{ ... }` list makes. An `#[ignore]` this can't read fails."""
    folder = ROOT / "native_launcher/crates/backend/tests"
    main = (folder / f"{target}.rs").read_text(encoding="utf-8")
    cases: list[str] = []
    for path, top in [(f"{target}.rs", ""), *re.findall(r'#\[path = "([^"]+)"\]\nmod (\w+);', main)]:
        if not (folder / path).is_file():
            continue  # the compiler's to say: without the file the test program doesn't build
        inside, ends = ([top] if top else []), [""] if top else []
        lists: dict[str, list[str]] = {}  # a macro that makes live cases -> its modules inside the macro
        macro = using = None
        waiting = False
        for n, line in enumerate((folder / path).read_text(encoding="utf-8").splitlines(), 1):
            if len(ends) > bool(top) and line == ends[-1]:
                ends.pop()
                inside.pop()
            if using and line == using[1]:
                using = None
            elif using and (made := re.match(r"\s+(\w+)(?:: \[| \[| =>)", line)):
                cases.append("::".join([*inside, *lists[using[0]], made[1]]))
            if m := re.match(r"(\s*)macro_rules! (\w+) \{", line):
                macro = (m[2], m[1] + "}", len(inside))
            if m := re.match(r"(\s*)(?:pub )?mod (\w+) \{$", line):
                inside.append(m[2])
                ends.append(m[1] + "}")
            if m := re.match(r"(\s*)(\w+)! ?\{$", line):
                using = (m[2], m[1] + "}") if m[2] in lists else None
            if re.match(r"\s*(?:\$\()?(?:#\[test\] )?#\[ignore\b", line):
                waiting = True
            if waiting and re.search(r"\bfn ", line):
                waiting = False
                name = re.search(r"\bfn (\$?\w+)\(", line)
                assert name, f"{path}:{n}: an ignored case this test can't read: {line}"
                if name[1].startswith("$"):
                    assert macro, f"{path}:{n}: a case made outside a list"
                    lists[macro[0]] = inside[macro[2]:]
                else:
                    cases.append("::".join([*inside, name[1]]))
            if macro and line == macro[1]:
                macro = None
        assert not waiting, f"{path}: an #[ignore] without a case"
    return cases


def _planned(workflow: str, job: str, step: str, env: dict[str, str], tmp_path: Path) -> dict[str, str]:
    """The outputs of a workflow's own plan script, run here as GitHub runs it."""
    import os
    import subprocess
    import sys

    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / workflow).read_text(encoding="utf-8"))
    script, out = tmp_path / "plan.py", tmp_path / "output"
    script.write_text(next(s for s in doc["jobs"][job]["steps"] if s.get("id") == step)["run"], encoding="utf-8")
    out.write_text("", encoding="utf-8")
    # The Mac's script writes a result file beside itself, so it runs in the temp folder.
    cwd = tmp_path if workflow.startswith("macos") else ROOT
    env = {**os.environ, "PYTHONUTF8": "1", "ONLY": "", "ARCH": "", "CASES": "", "CASE_FILTERS": "",
           "GITHUB_OUTPUT": str(out), "GITHUB_STEP_SUMMARY": str(tmp_path / "summary"), **env}
    done = subprocess.run([sys.executable, str(script)], cwd=cwd, env=env, capture_output=True, text=True, encoding="utf-8")
    assert done.returncode == 0, done.stdout + done.stderr
    return dict(line.split("=", 1) for line in out.read_text(encoding="utf-8").splitlines())


def _mac_options(run: str, words: list[str], cases: bool = False) -> dict[str, str]:
    """What the Mac's test script passes beside each filter word: its own `options_for`, read here
    (Windows has no bash for certain). A line this can't read fails."""
    import fnmatch

    body = run.split("options_for() {", 1)[1].split("\n}\n", 1)[0].splitlines()[1:]
    out: dict[str, list[str]] = {word: [] for word in words}
    for line in body:
        rule = re.fullmatch(r'  case "(\$CASES_MODE:)?\$1" in (?:(\S+)\) ;; \*|(\S+))\) echo "([^"]*)" ;; esac', line)
        assert rule, line
        for word in words:
            said = f"{str(cases).lower()}:{word}" if rule[1] else word
            hit = any(fnmatch.fnmatchcase(said, pattern) for pattern in (rule[2] or rule[3]).split("|"))
            if hit != bool(rule[2]):
                out[word].append(rule[4])
    return {word: " ".join(said) for word, said in out.items()}


# Live cases no release row runs, by the start of their name, with the reason.
LEFT_OUT = {
    "speed::speed_": "speed budgets: shared runners are too noisy (S9.11, a PC)",
    "caps::net::sockets_": "connection loops: run on a PC (S9.29)",
    "caps::apps_": "the apps budget: run on a PC (S9.20)",
    "caps::cost_": "the cost of measuring: run on a PC (S9.20)",
    "fixture_cold_setup_pulls_pinned_images": "by hand, with an engine of one's own (DUCKY_FIXTURE_ENGINE)",
}
# Only this system's rows leave these out as well.
LEFT_OUT_ON = {
    "windows": {"caps::watchdog_": "the low-memory fallback: run on a PC (S9.20) and in Linux's memcg-fallback row"},
    "linux": {"caps::watchdog_shutdown_owned_only": "starts a container, and the memcg-fallback row has no VM: run on a PC (S9.20)"},
    "macos": {
        "caps::watchdog_": "the low-memory fallback: run on a PC (S9.20) and in Linux's memcg-fallback row",
    },
}
# Cases two rows of one runner run on purpose: with native walls, and against Ducky's VM.
TWICE = {
    "native::refused_or_vm_never_starts_unwalled", "guests::refused_or_vm_never_runs_unwalled", "guests::refused_or_vm_refusal_names_the_fix",
    "native::escape::e18_kubectl_is_not_reachable", "tools::review_a_stack_keeps_the_vm_up",
    "tools::review_a_vm_left_running_stops", "tools::review_a_quiet_command_keeps_the_vm_up",
}


def test_every_live_case_runs_in_exactly_one_row_or_says_why_not(tmp_path):
    """A new live case that no release row picks would never run again, and one that two rows pick
    costs an hour for nothing. The cases come from the source, the rows from each workflow's own
    plan script; what is left out on purpose stands above with its reason."""
    import json
    import subprocess

    import yaml

    harness = (ROOT / "native_launcher/crates/backend/tests/walls_live.rs").read_text(encoding="utf-8")
    helpers = re.findall(r'"([^"]+)"', re.search(r"pub const HELPERS: [^=]+= &\[(.*?)\];", harness, re.S)[1])
    cases = {target: _live_cases(target) for target in ("walls_live", "desktop_cases")}
    cases["walls_live"] = [c for c in cases["walls_live"] if not any(c.endswith(h) if h.startswith("::") else c == h for h in helpers)]
    # The reader above lost nothing: each group of the harness's own list has at least its cases.
    for prefix, samples in re.findall(r'group\("([^"]+)",.*?, (\d+), "', harness):
        if prefix.startswith("next_") and not (ROOT / f"native_launcher/crates/backend/tests/walls_live/{prefix[:-2]}.rs").is_file():
            continue
        assert sum(c.startswith(prefix) for c in cases["walls_live"]) >= int(samples), prefix
    for start, least in (("data::live::", 18), ("image::", 11), ("service::", 6), ("soak::", 2), ("next_", 18), ("round_two::", 25)):
        assert sum(c.startswith(start) for c in cases["desktop_cases"]) >= least, start
    for target, names in cases.items():
        assert len(names) == len(set(names)), target

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=ROOT, text=True).strip()

    head = git("rev-parse", "HEAD")
    matrix = yaml.safe_load((ROOT / ".github/workflows/windows-tests.yml").read_text(encoding="utf-8"))["env"]["WALLS_MATRIX"]
    windows = json.loads(_planned("windows-tests.yml", "walls-preflight", "plan", {"WSL": "true", "SUITE": "walls", "WALLS_MATRIX": matrix}, tmp_path)["cases"])
    linux = json.loads(_planned("linux-tests.yml", "walls-plan", "plan", {"SELECT": "all", "COMMIT": head}, tmp_path)["matrix"])["include"]
    # Its newer rows run by name only, so they are a plan of their own.
    by_name = re.findall(r'\("(vm-x64-next-[a-z-]+)", ', (ROOT / ".github/workflows/macos-tests.yml").read_text(encoding="utf-8"))
    mac = [row for only in ("", " ".join(by_name)) for row in json.loads(_planned("macos-tests.yml", "walls-select", "pick", {
        "WALLS": "all", "SHA": head, "VM_RUNNER": "macos-15-intel", "ONLY": only, "GIT_DIR": git("rev-parse", "--absolute-git-dir")}, tmp_path)["matrix"])["include"]]
    # Every Mac row runs its words one by one, each with the options the script's own function gives it.
    run = next(s for s in yaml.safe_load((ROOT / ".github/workflows/macos-tests.yml").read_text(encoding="utf-8"))["jobs"]["walls"]["steps"] if s.get("name") == "Test script")["run"]
    options = _mac_options(run, sorted({w for c in mac for w in (c["sets"] + " " + c["desktop"]).split()}))
    # The runner that has every set of its system; the others repeat a part of them.
    systems = {
        "windows": [(c["case"], c["target"], c["filter"], c["timeout"]) for c in windows if c["arch"] == "x64"],
        "linux": [(c["case"], c["target"], c["filters"], c["timeout"]) for c in linux if c["runner"] == "ubuntu-24.04"],
        "macos": [(c["id"], target, f"{word} {options[word]}", c["timeout"]) for c in mac if c["arch"] == "x64"
                  for target, key in (("walls_live", "sets"), ("desktop_cases", "desktop")) for word in c[key].split()],
    }
    wrong, ran = [], {}
    for system, rows in systems.items():
        left_out = {**LEFT_OUT, **LEFT_OUT_ON[system]}
        used, ran[system] = set(), 0
        for target, name in ((t, c) for t, names in cases.items() for c in names):
            hits = []
            for row, row_target, filters, _ in rows:
                words, skips = _words(filters)
                if row not in hits and row_target == target and any(w in name for w in words) and not any(w in name for w in skips):
                    hits.append(row)
            reasons = [start for start in left_out if name.startswith(start)]
            used.update(reasons)
            ran[system] += bool(hits) and not reasons
            if len(hits) + len(reasons) != 1 and not (name in TWICE and len(hits) == 2):
                wrong.append(f"{system}: {name} is in {hits or 'no row'}{', and left out' if reasons else ''}")
        assert used == set(left_out), f"{system}: left out, but no such case: {set(left_out) - used}"
        # A release waits for its slowest row: the newer ones have less time than the longest older
        # one. No release waits for the Mac's: they run before it, up to GitHub's own limit.
        assert all(minutes <= (350 if system == "macos" else 180) for row, _, _, minutes in rows if "next-" in row), system
    assert not wrong, "\n".join(wrong)
    live = [line for line in run.splitlines() if "-- --ignored" in line]
    assert len(live) == 2 and all('--ignored "$f" $(options_for "$f") ' in line for line in live)
    # A Mac run that names its tests itself (`cases`) may ask for a newer one by any word.
    assert _mac_options(run, ["project_"], cases=True) == {"project_": ""}
    assert _mac_options(run, ["project_", "next_data::", "data::live::data_a"]) == {
        "project_": "--skip next_ --skip round_two::", "next_data::": "--test-threads=1",
        "data::live::data_a": "--skip next_ --skip round_two:: --test-threads=1"}
    assert all(ran[system] >= 200 for system in systems), ran
    assert not [c["case"] for c in linux if "next-" in c["case"] and c["runner"] != "ubuntu-24.04"]
    assert [c["case"] for c in linux if c["own_vm"]] == ["vm-next-vm-24.04"]


def test_the_slow_arm_row_runs_only_when_a_run_names_it(tmp_path):
    """GitHub's ARM machines have no /dev/kvm. One row turns Ducky's slow VM on there and runs a few
    cases on an ARM guest for hours: never in a release, never by walls=all alone."""
    import json
    import subprocess

    import yaml

    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()

    def plan(**more: str) -> dict:
        return _planned("linux-tests.yml", "walls-plan", "plan", {"SELECT": "all", "COMMIT": head, **more}, tmp_path)

    for more in ({}, {"ARCH": "arm64"}, {"SELECT": "vm"}):  # as a release calls it, and a whole VM round
        said = plan(**more)
        assert "next-slow-arm" not in json.loads(said["cases"]) and "only when" in json.loads(said["skipped"])["next-slow-arm"], more
    [row] = json.loads(plan(ONLY="next-slow-arm")["matrix"])["include"]
    assert (row["runner"], row["needs"], row["timeout"]) == ("ubuntu-24.04-arm", "no-kvm", 360)
    assert row["slow_vm"] and row["vm"] and not row["own_vm"] and not row["sandbox_check"]
    # Each word is one case of one of its two test programs, and no speed is measured there.
    cases = [case for target in row["target"].split() for case in _live_cases(target)]
    words = row["filters"].split()
    assert len(words) == 3 and all([case for case in cases if word in case] == [word] for word in words)
    # Built, set up and run within the row's time, the last case's own limit included.
    assert row["test_limit"] * len(words) + 60 * 60 <= row["timeout"] * 60

    doc = yaml.safe_load((ROOT / ".github/workflows/linux-tests.yml").read_text(encoding="utf-8"))
    steps = doc["jobs"]["walls"]["steps"]
    names, by = [s.get("name") for s in steps], {s.get("name"): s for s in steps}
    assert names.index("VM build") < names.index("Slow VM") < names.index("VM set-up") < names.index("Tests")
    switch = by["Slow VM"]
    assert switch["if"].endswith("&& matrix.slow_vm") and "guests::turn_on_the_slow_vm" in switch["run"]
    # The same data folder as the cases', and the choice stays known to the set-up and to them.
    assert 'WALLS_LIVE_DATA="${XDG_DATA_HOME:-$HOME/.local/share}"' in switch["run"] and 'echo "WALLS_LIVE_SLOW_VM=1" >> "$GITHUB_ENV"' in switch["run"]
    assert '[ ! -e /dev/kvm ] || miss' in by["Runner capabilities"]["run"]
    assert "printf -- '--test %s ' $TARGET" in by["Test selection is nonempty"]["run"]
    guests = (ROOT / "native_launcher/crates/backend/tests/walls_live/guests.rs").read_text(encoding="utf-8")
    body = guests.split("\nfn turn_on_the_slow_vm() {", 1)[1].split("\n}\n", 1)[0]
    assert body.index("if !on_the_slow_vm()") < body.index('"sandbox_slow_vm"') and 'SLOW_VM_ENV: &str = "WALLS_LIVE_SLOW_VM"' in guests


def test_the_three_new_files_have_rows_on_every_system(tmp_path):
    """next_own_machine makes a second VM: a row of its own."""
    import json
    import subprocess

    import yaml

    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    git_dir = subprocess.check_output(["git", "rev-parse", "--absolute-git-dir"], cwd=ROOT, text=True).strip()
    windows = json.loads(yaml.safe_load((ROOT / ".github/workflows/windows-tests.yml").read_text(encoding="utf-8"))["env"]["WALLS_MATRIX"])
    linux = json.loads(_planned("linux-tests.yml", "walls-plan", "plan", {"SELECT": "all", "COMMIT": head}, tmp_path)["matrix"])["include"]
    mac = json.loads(_planned("macos-tests.yml", "walls-select", "pick", {
        "WALLS": "big", "SHA": head, "VM_RUNNER": "macos-15-intel", "GIT_DIR": git_dir,
        "ONLY": "vm-x64-next-backup vm-x64-next-own-machine"}, tmp_path)["matrix"])["include"]
    for rows in ([c["filter"] for c in windows], [c["filters"] for c in linux], [c["sets"] for c in mac]):
        words = [_words(filters)[0] for filters in rows]
        assert [w for w in words if "next_own_machine::" in w] == [["next_own_machine::"]]
        assert [w for w in words if "next_backup::" in w or "next_compose::" in w] == [["next_backup::", "next_compose::"]]
    harness = (ROOT / "native_launcher/crates/backend/tests/walls_live.rs").read_text(encoding="utf-8")
    for name in ("next_backup", "next_own_machine", "next_compose"):
        assert f'#[path = "walls_live/{name}.rs"]\nmod {name};' in harness and f'group("{name}::", ' in harness, name


def test_no_busybox_is_built_shipped_or_named():
    # Ducky once built an unsigned busybox-w32 for walled bash on Windows; antivirus
    # machine-learning flagged it as a trojan, so it was dropped. Nothing may bring it back.
    assert not (ROOT / ".github/workflows/sandbox-sh.yml").exists()
    for workflow in (ROOT / ".github/workflows").glob("*.yml"):
        text = workflow.read_text(encoding="utf-8").lower()
        assert "busybox-w32" not in text and "busybox64" not in text, workflow.name
    for notice in ("THIRD_PARTY_NOTICES.md", "release/portable/THIRD_PARTY_NOTICES.txt"):
        assert "busybox" not in (ROOT / notice).read_text(encoding="utf-8").lower(), notice


def test_windows_native_case_reads_the_walls_level_first_and_ends_unsupported_without_walls():
    """The product's own level decides: a native case runs report_level alone before Tests; a
    level other than native runs no tests or check and ends unsupported with the product's
    reason. windows-2025 has no native walls, so native-x64 is not required; the refusal is."""
    import json

    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "windows-tests.yml").read_text(encoding="utf-8"))
    cases = {c["case"]: c for c in json.loads(doc["env"]["WALLS_MATRIX"])}
    assert cases["native-x64"]["required"] is False and cases["refusal-x64"]["required"] is True
    assert cases["native-arm64"]["required"] is False
    steps = doc["jobs"]["walls-windows"]["steps"]
    names = [s.get("name") for s in steps]
    by = {s.get("name"): s for s in steps if s.get("name")}
    level = by["Walls level"]
    # WSL cases read it too, after a VM set-up that worked: vm must be the product's own answer
    # (no switch set, the VM's data folder); an unsupported case reads none.
    assert names.index("Capabilities") < names.index("VM set-up") < names.index("Walls level") < names.index("Tests")
    assert level["id"] == "level" and level["if"] == (
        "${{ steps.caps.outputs.supported == 'true' && (startsWith(matrix.case, 'native-') || (matrix.cap == 'wsl' && steps.vm_setup.outcome == 'success')) }}")
    assert "env -u DUCKY_SANDBOX_WALLS cargo test" in level["run"] and 'if [ "$CAP" = wsl ]; then export WALLS_LIVE_DATA="$LOCALAPPDATA"; fi' in level["run"]
    assert 'vm_ok = not vm_case or level in ("vm", "native")' in level["run"]
    assert "-- report_level --include-ignored" in level["run"] and 'WALLS_LIVE_LEVEL_FILE="$RESULT_DIR/level.json"' in level["run"]
    assert 'native = vm_case or level == "native"' in level["run"] and "sys.exit(1)" in level["run"]  # no level written fails
    for later in ("Tests", "Sandbox check"):
        assert "steps.level.outputs.native != 'false'" in by[later]["if"]
    result = by["Result"]
    assert result["env"]["LEVEL_NATIVE"] == "${{ steps.level.outputs.native }}"
    body = result["run"]
    assert "$noWalls = $env:LEVEL_NATIVE -eq 'false'" in body
    assert result["env"]["LEVEL_VM_OK"] == "${{ steps.level.outputs.vm_ok }}"
    assert body.index("elseif ($env:LEVEL_VM_OK -eq 'false') { 'failed' }") < body.index("elseif ($env:TESTS -eq 'success' -and")
    assert '$reason = "the VM is set up but the walls level is not vm: $env:LEVEL_REASON"' in body
    assert "$limitation = if ($noWalls) { $env:LEVEL_REASON } else { $env:LIMITATION }" in body and "limitation = $limitation" in body
    summary = doc["jobs"]["walls-summary"]["steps"][-1]["run"]
    assert "{r.get('runner')} · build {level.get('build')} · {level.get('level')}" in summary
    assert 'r.get("status") not in ("passed", "unsupported")' in summary  # unsupported is shown, never a pass


def test_gate_jobs_get_no_secrets():
    import yaml

    for name in GATES:
        job = _jobs()[name]
        assert "secrets" not in job, name  # never secrets: inherit
        assert "secrets." not in yaml.safe_dump(job), name
        assert set((job.get("permissions") or {"contents": "read"}).values()) == {"read"}, name


def test_linux_repo_writes_only_an_armored_uefn_ducky_gpg_at_the_root():
    script = "build/linux/build_repos.sh"
    lists = (ROOT / ".github" / "workflows" / "linux-repo.yml").read_text(encoding="utf-8")
    assert script in lists and script in str(_jobs()["linux-repo"]["steps"])  # one way to make them
    run = (ROOT / script).read_text(encoding="utf-8")
    assert "uefn-ducky.asc" not in run  # the Store's uds_linux_repo refuses any other root file
    assert 'gpg --batch --armor --export > "$repo/uefn-ducky.gpg"' in run
    assert 'cp "$GNUPGHOME/repo.asc" "$repo/uefn-ducky.gpg"' in run


def test_linux_images_rows_get_a_secret_service_proven_before_their_tests():
    """The images sets connect a private registry and three of the newer sets save keys, which the
    product keeps in the Secret Service only. A hosted runner runs none, so those rows (and only those) start a
    session bus with an unlocked GNOME Keyring, prove it with a throwaway value before any test,
    report its own reason when it is missing, and stop it in Cleanup."""
    import yaml

    doc = yaml.safe_load((ROOT / ".github" / "workflows" / "linux-tests.yml").read_text(encoding="utf-8"))
    plan = next(s for s in doc["jobs"]["walls-plan"]["steps"] if s.get("id") == "plan")["run"]
    assert 'c.setdefault("secret_service", any(w.startswith(KEEPS_KEYS) for w in c["filters"].split()))' in plan
    assert 'KEEPS_KEYS = ("images", "next_containers", "next_builds", "round_two")' in plan
    assert '("images", "desktop_cases", "images_ ' in plan and '("files", "walls_live", "images stacks kube",' in plan
    job = doc["jobs"]["walls"]
    assert job["env"]["SECRET_SERVICE"] == "${{ matrix.secret_service }}"
    names = [s.get("name") for s in job["steps"]]
    steps = {s.get("name"): s for s in job["steps"]}
    keyring = steps["Secret Service"]
    assert keyring["id"] == "keyring" and "matrix.secret_service" in keyring["if"]
    assert names.index("Build packages") < names.index("Secret Service") < names.index("Tests")
    run = keyring["run"]
    assert "sudo apt-get install -y gnome-keyring dbus-x11 libsecret-tools" in run
    # A headless keyring has no default collection (making one needs a prompt): an unlocked
    # `login` keyring is laid down as the default before the daemon starts.
    order = [run.index('eval "$(dbus-launch --sh-syntax)"'), run.index('>> "$GITHUB_ENV"'),
             run.index('> "$keyrings/login.keyring"'), run.index('printf login > "$keyrings/default"'),
             run.index("printf '' | gnome-keyring-daemon --unlock --components=secrets"),
             run.index("secret-tool store"), run.index("secret-tool lookup"), run.index("secret-tool clear")]
    assert order == sorted(order)
    assert 'echo "reason=$1" >> "$GITHUB_OUTPUT"' in run
    # A keyring lost in the middle of a row is named with its test and started again, before the next.
    tests = steps["Tests"]["run"]
    order = [tests.index('[ "$SECRET_SERVICE" = true ] && ! keyring_owned'), tests.index("the keyring was lost during $last"),
             tests.index("gnome-keyring-daemon --unlock"), tests.index("last=$t"), tests.index("timeout -k 15")]
    assert order == sorted(order)
    # A missing service is the row's set-up failing with its reason, not a test's.
    result = steps["Result"]
    assert result["env"]["KEYRING"] == "${{ steps.keyring.outcome }}"
    assert '"Secret Service set-up failed: "' in result["run"]
    # The backend's own ignored tests of the key store lock a keyring and kill its daemon: they run
    # in the images rows on a bus and a keyring of their own, over before the row's keyring starts.
    # One that fails, or fewer than there are, fails the row, not its other tests.
    keys = steps["Key ring tests"]
    assert keys["id"] == "keys" and "startsWith(matrix.case, 'vm-images-')" in keys["if"] and keys["continue-on-error"] is True
    assert names.index("VM set-up") < names.index("Key ring tests") < names.index("Secret Service")
    line = next(l for l in keys["run"].splitlines() if "cargo test" in l)
    assert line.startswith("DUCKY_KEYRING_TEST_BUS=1 dbus-run-session -- sh -c 'printf test | gnome-keyring-daemon --unlock --components=secrets && ")
    assert "-p backend --lib -- --ignored --test-threads=1 --nocapture keyring'" in line and "| tee" not in line
    before = keys["run"].split(line)[0]
    assert "XDG_DATA_HOME=$(mktemp -d); XDG_RUNTIME_DIR=$(mktemp -d)" in before and "unset DISPLAY" in before and "command -v busctl" in before
    store = ROOT / "native_launcher/crates/backend/src/store"
    there = sum((store / name).read_text(encoding="utf-8").count('#[ignore = "needs a session bus of its own') for name in ("os_keyring.rs", "seal.rs"))
    assert 3 <= int(re.search(r'"\$\{passed:-0\}" -ge (\d+) \]', keys["run"]).group(1)) <= there
    assert "DUCKY_KEYRING_TEST_BUS" in (store / "os_keyring.rs").read_text(encoding="utf-8")
    assert result["env"]["KEYS"] == "${{ steps.keys.outcome }}"
    assert 'if e.get("KEYS") == "failure" and status in ("passed", "failed"):' in result["run"]
    cleanup = steps["Cleanup"]["run"]
    assert "pkill -f gnome-keyring-daemon" in cleanup and 'kill "$DUCKY_CI_DBUS_PID"' in cleanup
    assert 'procs gnome-keyring-daemon && left="$left keyring"' in cleanup
    assert 'must rm -rf "${XDG_DATA_HOME:-$HOME/.local/share}/keyrings"' in cleanup
