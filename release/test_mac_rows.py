"""mac_rows: a Mac release starts only when the big Mac rows were green for its sandbox code. A small
git repository and a stand-in GitHub; no network."""
from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))
import github_builds as gb  # noqa: E402
import mac_rows  # noqa: E402

SANDBOX = "native_launcher/crates/backend/src/sandbox/inventory.rs"
LOCK = "native_launcher/Cargo.lock"
TOML = "native_launcher/crates/backend/Cargo.toml"
PAGE = "ducky_app/frontend/ui_web/web/src/Chat.tsx"
START = {
    SANDBOX: "one\n", PAGE: "one\n", mac_rows.WORKFLOW: "rows\n", gb.VERSION_FILE: '__version__ = "1.2.555"\n',
    TOML: '[package]\nname = "backend"\nversion = "0.1.0"\n\n[dependencies.serde]\nversion = "1.0"\n',
    LOCK: '[[package]]\nname = "backend"\nversion = "0.1.0"\ndependencies = []\n\n[[package]]\nname = "serde"\nversion = "1.0.1"\nsource = "registry"\n',
}


class Hub:
    """GitHub and a repository: `commit` makes a commit, `run` a run on GitHub's list."""

    def __init__(self, root: Path) -> None:
        self.root, self.runs, self.jobs = root, [], {}
        self.git("init", "-q", "-b", "main")
        self.tested = self.commit(START)

    def git(self, *args: str) -> str:
        return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.autocrlf=false", *args],
                              cwd=self.root, check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, files: dict[str, str]) -> str:
        for name, text in files.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8", newline="\n")
        self.git("add", ".")
        self.git("commit", "-q", "--allow-empty", "-m", "x")
        return self.git("rev-parse", "HEAD")

    def run(self, title: str = "", rows: dict[str, str] | None = None, *, file: str = "macos-tests.yml", head: str = "",
            repo: str = "own/repo", runner: str = "macos-15-intel", steps: tuple = ("x",)) -> None:
        number = len(self.runs) + 1
        self.runs.append({"id": number, "path": f".github/workflows/{file}", "display_title": title or f"walls big on {self.tested}",
                          "head_sha": head or self.tested, "created_at": f"2026-12-28T00:00:{number:02}Z",
                          "repository": {"full_name": "own/repo"}, "head_repository": {"full_name": repo}})
        rows = dict.fromkeys(mac_rows.BIG, "success") if rows is None else rows
        self.jobs[number] = [{"name": f"walls · {row} ({runner})", "conclusion": end, "steps": list(steps)} for row, end in rows.items()]

    def gh(self, *args: str) -> str:
        path = args[1]
        if "/actions/workflows/" in path:
            return json.dumps({"workflow_runs": [r for r in self.runs if f"/{Path(r['path']).name}/runs?event=workflow_dispatch" in path]})
        return json.dumps({"jobs": self.jobs[int(path.split("/runs/")[1].split("/")[0])]})


@pytest.fixture
def hub(tmp_path, monkeypatch) -> Hub:
    made = Hub(tmp_path)
    monkeypatch.setattr(gb, "ROOT", tmp_path)
    monkeypatch.setattr(gb, "gh", made.gh)
    mac_rows.changed.cache_clear()
    return made


def stops(commit: str) -> str:
    return mac_rows.missing(commit)[1]


def test_changed_sandbox_code_stops_the_release_and_names_the_file_and_the_command(hub) -> None:
    hub.run()
    assert not stops(hub.tested)
    new = hub.commit({SANDBOX: "two\n"})
    lines, stop = mac_rows.missing(new)
    assert f"vm-x64-files: last green on {hub.tested[:9]}, since then changed: sandbox/inventory.rs" in lines
    assert stop.endswith(f"gh workflow run macos-tests.yml --ref main -f walls=big -f candidate_sha={new}")
    # A new live case or another row in the workflow counts as well.
    for name in (mac_rows.WORKFLOW, "native_launcher/crates/backend/tests/desktop_cases/data.rs", "native_launcher/vendor/mxc-sdk/x.rs"):
        hub.git("checkout", "-q", hub.tested)
        assert stops(hub.commit({name: "new\n"})), name


def test_a_page_or_the_version_alone_needs_no_mac(hub) -> None:
    hub.run()
    assert not stops(hub.commit({PAGE: "two\n"}))
    raised = {name: START[name].replace("0.1.0", "0.2.0") for name in (TOML, LOCK)}
    assert not stops(hub.commit({gb.VERSION_FILE: '__version__ = "1.2.556"\n', **raised}))
    # Another version of something Ducky uses is a change.
    assert stops(hub.commit({LOCK: raised[LOCK].replace("1.0.1", "1.0.2")}))
    assert stops(hub.commit({LOCK: raised[LOCK], TOML: raised[TOML].replace('"1.0"', '"2.0"')}))


def test_the_same_files_under_another_commit_id_pass(hub) -> None:
    hub.run()
    hub.commit({SANDBOX: "two\n"})
    again = hub.commit({SANDBOX: START[SANDBOX], PAGE: "three\n"})
    assert again != hub.tested and not stops(again)


def test_a_red_a_missing_a_queued_and_a_cancelled_row_each_stop_it(hub) -> None:
    hub.run()
    for ended in ("failure", "timed_out", "cancelled"):
        hub.run(rows={"vm-x64-images": ended})
        lines, stop = mac_rows.missing(hub.tested)
        assert f"vm-x64-images: {ended} on {hub.tested[:9]} (run {len(hub.runs)}), the same sandbox code" in lines
        assert stop.startswith("1 big Mac rows") and stop.endswith('-f only="vm-x64-images"')
    hub.run(rows={"vm-x64-images": "success"})  # run again, green
    assert not stops(hub.tested)
    hub.runs.clear()
    hub.run(rows=dict.fromkeys(mac_rows.BIG[1:], "success"))
    assert mac_rows.BIG[0] in stops(hub.tested) and "never green on a Mac" in mac_rows.missing(hub.tested)[0][0]
    hub.run(rows={mac_rows.BIG[0]: "success"}, steps=())  # GitHub had no Mac for it
    hub.run(rows={mac_rows.BIG[0]: None})  # still running
    assert mac_rows.BIG[0] in stops(hub.tested)


def test_only_whole_rows_of_this_repositorys_own_runs_count(hub) -> None:
    title = f"walls big on {hub.tested}"
    hub.run(f"{title} cases data::live::x")
    hub.run(title, repo="somebody/fork")
    hub.run("macos-tests")  # says no commit: never guessed from the run's own
    hub.run("a pull request", file="store-publish.yml")
    needed = len(mac_rows.BIG) - len(mac_rows.NOT_ON_STANDARD)
    assert stops(hub.tested).startswith(f"{needed} big Mac rows")
    # A branch whose workflow has other rows proves nothing about these.
    branch = hub.commit({mac_rows.WORKFLOW: "one row less\n"})
    hub.run(title, head=branch)
    assert stops(hub.tested) and "with another .github/workflows/macos-tests.yml" in mac_rows.missing(hub.tested)[0][0]
    hub.run(f"{title} only {' '.join(mac_rows.BIG)}")
    assert not stops(hub.tested)


def test_a_release_that_ran_them_itself_counts(hub) -> None:
    hub.run("release macos-x64 1.2.555", file="store-publish.yml")
    assert not stops(hub.tested)


def test_no_answer_and_an_unknown_commit_are_not_green(hub, monkeypatch) -> None:
    hub.run(f"walls big on {'d' * 40}")
    assert "can't be compared here" in mac_rows.missing(hub.tested)[0][0] and stops(hub.tested)
    for wrong in ("", "{}", '{"message": "Bad credentials"}'):
        monkeypatch.setattr(gb, "gh", lambda *_a, wrong=wrong: wrong)
        assert "GitHub did not say" in stops(hub.tested)

    def down(*args: str) -> str:
        raise subprocess.CalledProcessError(1, ["gh", *args])

    monkeypatch.setattr(gb, "gh", down)
    assert "GitHub did not say" in stops(hub.tested)
    monkeypatch.setattr(mac_rows, "git", lambda *_a: hub.tested)
    assert mac_rows.main("HEAD") == 1


def test_the_cluster_row_says_aloud_that_no_mac_tested_it(hub) -> None:
    hub.run()
    said = next(line for line in mac_rows.missing(hub.tested)[0] if line.startswith("vm-x64-cluster"))
    assert "not tested on a Mac" in said
    hub.run(rows={"vm-x64-cluster": "success"}, runner="macos-15-large")
    assert "vm-x64-cluster: green on" in mac_rows.missing(hub.tested)[0][-1]


def test_a_mac_release_is_not_started_without_them(hub) -> None:
    gb.stop_without_mac_rows("windows-x64", hub.tested)  # Windows and Linux never ask
    for build in ("macos-x64", "macos-arm64"):
        with pytest.raises(SystemExit, match="-f walls=big -f candidate_sha="):
            gb.stop_without_mac_rows(build, hub.tested)
    hub.run()
    gb.stop_without_mac_rows("macos-x64", hub.tested)


# --- the real repository ---------------------------------------------------------------------

ROOT = Path(__file__).resolve().parents[1]
# Named after the sandbox, but no part of what the big rows test.
NOT_TESTED_THERE = {
    "native_launcher/crates/backend/unused/": "the list of functions nobody calls",
    "ducky_app/tests/": "the Python tests: they run in every release",
    "ducky_app/backend/tools/core/test_sandbox_tools.py": "a Python test: it runs in every release",
    "ducky_app/frontend/ui_web/": "the Sandbox tab's page: vitest runs in every release",
    "ducky_app/frontend/skill_packs/": "texts agents read",
}
# The sandbox's code names them, and they are the same on every system: the whole Rust suite runs
# in every Windows release.
CALLED_ONLY = {
    "agent/": "chats and teams that hear about a sandbox",
    "api/project_files.rs": "a team member's folders",
    "api/usage_events.rs": "counters",
    "bridge/": "the running app and the projects it knows",
    "guard.rs": "how long any request may run",
    "notify/": "notifications",
    "port_window/": "the Choose file window",
    "skills/memory.rs": "the time as text",
    "sources/known.rs": "links to a chat's pictures",
    "store/": "the database (what seals a login is on PATHS)",
    "tools/panel/settings_schema.rs": "the table of every setting: nearly each release adds one",
    "tools_web/text.rs": "which addresses are public",
    "workflows/scheduler.rs": "when a timed job is due",
}


def test_the_big_rows_are_the_workflows(tmp_path, monkeypatch) -> None:
    import required_rows as rr

    doc = rr.workflow("macos-tests.yml")
    inputs = {"walls": "big", "candidate_sha": rr.git("rev-parse", "HEAD"), "vm_runner": mac_rows.STANDARD_RUNNER}
    rows = rr.planned("macos-tests.yml", doc, inputs)
    assert {row["id"] for row in rows} == set(mac_rows.BIG) and len(rows) == len(mac_rows.BIG)
    assert tuple(row["id"] for row in rows if row["skip"]) == mac_rows.NOT_ON_STANDARD


def test_every_sandbox_file_is_on_a_list() -> None:
    """A new folder or file named after the sandbox belongs to PATHS, or above with its reason."""
    files = subprocess.run(["git", "ls-files", "native_launcher", "ducky_app"], cwd=ROOT, check=True, capture_output=True, text=True, encoding="utf-8").stdout.splitlines()
    for path in mac_rows.PATHS:
        assert path == mac_rows.WORKFLOW or any(f == path or path.endswith("/") and f.startswith(path) for f in files), f"{path} is gone"
    for path in NOT_TESTED_THERE:
        assert any(f.startswith(path) for f in files), f"{path} is gone"
    lost = [f for f in files if "sandbox" in f.lower() and not f.startswith((*mac_rows.PATHS, *NOT_TESTED_THERE))]
    assert not lost, "\n".join(lost)


def test_every_file_the_sandbox_calls_is_on_a_list() -> None:
    """A file its code names as `crate::...` belongs to PATHS, or to CALLED_ONLY with its reason."""
    crate = "native_launcher/crates/backend/src/"
    called: dict[str, str] = {}
    for file in (ROOT / crate / "sandbox").rglob("*.rs"):
        for path in re.findall(r"\bcrate::((?:[a-z_0-9]+::)*[a-z_0-9]+)", file.read_text(encoding="utf-8")):
            parts = path.split("::")
            names = (f"{'/'.join(parts[:n])}{end}" for n in range(len(parts), 0, -1) for end in (".rs", "/mod.rs"))
            if name := next((n for n in names if (ROOT / crate / n).is_file()), ""):
                called.setdefault(name, file.name)
    for path in CALLED_ONLY:
        assert any(name.startswith(path) for name in called), f"{path}: the sandbox calls it no more"
    lost = [f"{name} (from {by})" for name, by in sorted(called.items())
            if not f"{crate}{name}".startswith(mac_rows.PATHS) and not name.startswith(tuple(CALLED_ONLY))]
    assert not lost, "\n".join(lost)
