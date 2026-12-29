"""Were the big Mac rows green on a Mac for this sandbox code?

    py -3 release/mac_rows.py <commit>

A Mac release runs one short job a chip (macos-tests.yml, walls=release). The long rows (walls=big)
run before a release that changed sandbox code, and this asks GitHub for them: per row the newest
result whose tested commit holds the same sandbox files as <commit>. Contents are compared, never
history: a merge or a cherry-pick changes a commit's id and not its files. Red, never run, no
answer or a commit that can't be fetched: not green, exit code 1, with the command that runs them.
"""
from __future__ import annotations

import functools
import json
import re
import subprocess
import sys
from collections.abc import Iterable
from dataclasses import dataclass

import github_builds as gb

WORKFLOW = ".github/workflows/macos-tests.yml"
# macos-tests.yml's walls=big (a test compares the two).
BIG = ("vm-x64-projects", "vm-x64-data-b", "vm-x64-data-c", "vm-x64-data-a",
       "vm-x64-next-walls", "vm-x64-next-use", "vm-x64-next-backup", "vm-x64-next-own-machine",
       "vm-x64-next-vm", "vm-x64-next-vm-killed", "vm-x64-next-apps", "vm-x64-next-data",
       "vm-x64-next-round", "vm-x64-next-round-more",
       "vm-x64-files", "vm-x64-soak-cycles", "vm-x64-soak-idle", "vm-x64-images", "vm-x64-cluster")
# On this runner that row skips its cases and still ends green: nobody tested them on a Mac.
STANDARD_RUNNER, NOT_ON_STANDARD = "macos-15-intel", ("vm-x64-cluster",)

_CRATE = "native_launcher/crates/backend"
# What the big rows test: the sandbox, the way a call takes to it, the live cases themselves and
# what they are built from. Rather a path too many: it costs a test run, one too few a broken Mac.
PATHS = (
    f"{_CRATE}/src/sandbox/", f"{_CRATE}/src/mcp/", f"{_CRATE}/src/terminals/",
    *(f"{_CRATE}/src/{name}" for name in (
        "main.rs", "console_main.rs", "cli.rs", "lib.rs", "proc.rs", "api/mod.rs", "api/router.rs", "api/health.rs",
        "api/health/", "api/privacy.rs", "api/settings.rs", "api/socket_watch.rs", "store/os_keyring.rs", "store/pyjson.rs",
        "store/seal.rs", "tools/mod.rs", "tools/core/mod.rs", "tools/panel/ask.rs", "tools/panel/permission.rs",
        "workflows/grants.rs")),
    f"{_CRATE}/tests/walls_live.rs", f"{_CRATE}/tests/walls_live/", f"{_CRATE}/tests/desktop_cases.rs",
    f"{_CRATE}/tests/desktop_cases/", f"{_CRATE}/tests/fixtures/", f"{_CRATE}/Cargo.toml", f"{_CRATE}/build.rs",
    "native_launcher/crates/supervisor/", "native_launcher/vendor/", "native_launcher/.cargo/",
    "native_launcher/Cargo.toml", "native_launcher/Cargo.lock",
    "ducky_app/backend/sandbox/", "ducky_app/backend/tools/core/sandbox_tools.py", "ducky_app/frontend/sandbox_tab_methods.py",
    WORKFLOW,
)


@dataclass(frozen=True)
class Verdict:
    row: str
    ok: bool
    why: str


def git(*args: str) -> str:
    return subprocess.run(["git", *args], cwd=gb.ROOT, check=True, capture_output=True, text=True, encoding="utf-8").stdout


def here(commit: str) -> bool:
    """The commit is in this checkout, fetched when it isn't."""
    def known() -> bool:
        return subprocess.run(["git", "cat-file", "-e", f"{commit}^{{commit}}"], cwd=gb.ROOT, capture_output=True).returncode == 0

    if known():
        return True
    # A runner's checkout holds one commit. Never a depth in a whole one: it would cut its history.
    depth = ["--depth=1"] if git("rev-parse", "--is-shallow-repository").strip() == "true" else []
    for remote in git("remote").split():
        subprocess.run(["git", "fetch", "--no-tags", "--quiet", *depth, remote, commit], cwd=gb.ROOT, capture_output=True)
        if known():
            return True
    return False


def without_version(name: str, text: str) -> str:
    """A Cargo file without this app's own version numbers: a release raises them and changes nothing."""
    if name.endswith("Cargo.toml"):
        return re.sub(r'(?m)^(\[(?:workspace\.)?package\]\n(?:(?!\[).*\n)*?version = )"[^"]*"', r"\1", text)
    if name.endswith("Cargo.lock"):  # a package from this repository has no source line
        return "\n\n".join(p if "\nsource = " in p else re.sub(r'(?m)^version = "[^"]*"$', "", p) for p in text.split("\n\n"))
    return text


@functools.lru_cache(maxsize=None)
def changed(tested: str, commit: str, paths: tuple[str, ...] = PATHS) -> tuple[str, ...] | None:
    """The files under `paths` that differ between the two commits; None when git can't say."""
    try:
        if not (here(tested) and here(commit)):
            return None
        names = git("diff", "--name-only", "--no-renames", tested, commit, "--", *paths).splitlines()

        def same(name: str) -> bool:
            if not name.endswith(("Cargo.toml", "Cargo.lock")):
                return False
            try:
                return without_version(name, git("show", f"{tested}:{name}")) == without_version(name, git("show", f"{commit}:{name}"))
            except subprocess.CalledProcessError:
                return False  # one of the two has no such file

        return tuple(name for name in names if not same(name))
    except (subprocess.CalledProcessError, OSError, UnicodeDecodeError):
        return None


def tested_commit(run: dict) -> str:
    """The commit whose rows a run tested, "" when it says none or ran single cases. By hand it is
    the input `candidate_sha`, which macos-tests.yml writes into the run's name, never the run's own
    commit; a release tests its own."""
    title = run.get("display_title") or ""
    if run["path"].endswith("macos-tests.yml"):
        said = re.fullmatch(r"walls (?:all|vm|big) on ([0-9a-f]{40})( only [a-z0-9 -]+)?", title)
        return said[1] if said and " cases " not in title else ""
    return run["head_sha"] if title.startswith("release macos-") else ""


def our_runs() -> Iterable[dict]:
    """The newest hand-started and release runs of this repository itself, the newest first."""
    runs = []
    for name in ("macos-tests.yml", "store-publish.yml"):
        said = json.loads(gb.gh("api", f"repos/{{owner}}/{{repo}}/actions/workflows/{name}/runs?event=workflow_dispatch&per_page=100"))
        runs += said["workflow_runs"]
    own = [r for r in runs if (r.get("head_repository") or {}).get("full_name") == r["repository"]["full_name"]]
    return sorted(own, key=lambda run: run["created_at"], reverse=True)


def check(commit: str) -> list[Verdict]:
    """One verdict a row. Raises when GitHub doesn't answer."""
    found: dict[str, Verdict] = {}
    last_green: dict[str, tuple[str, tuple[str, ...] | None]] = {}
    for run in our_runs():
        if len(found) == len(BIG):
            break
        tested = tested_commit(run)
        if not tested:
            continue
        jobs = json.loads(gb.gh("api", f"repos/{{owner}}/{{repo}}/actions/runs/{run['id']}/jobs?per_page=100"))["jobs"]
        for job in jobs:
            name = re.search(r"walls · (vm-x64-[a-z-]+) \(([\w.-]+)\)$", job["name"])
            ended = job.get("conclusion")
            if not name or name[1] not in BIG or name[1] in found or ended in (None, "", "skipped") or not job.get("steps"):
                continue  # no step ran: GitHub had no Mac for it
            row, runner = name[1], name[2]
            if row in NOT_ON_STANDARD and runner == STANDARD_RUNNER:
                continue
            differs = changed(tested, commit)
            # The rows are the workflow's of the run's own branch, whatever commit they tested.
            if differs == () and changed(run["head_sha"], commit, (WORKFLOW,)) == ():
                where = f"{tested[:9]} (run {run['id']})"
                found[row] = (Verdict(row, True, f"green on {where}, the same sandbox code") if ended == "success"
                              else Verdict(row, False, f"{ended} on {where}, the same sandbox code"))
            elif ended == "success":
                last_green.setdefault(row, (tested, differs))
    return [found.get(row) or not_green(row, last_green.get(row)) for row in BIG]


def not_green(row: str, last: tuple[str, tuple[str, ...] | None] | None) -> Verdict:
    if last and last[1]:
        # The sandbox's own files first, named from their folder on.
        names = sorted((name.removeprefix(f"{_CRATE}/src/") for name in last[1]), key=lambda name: not name.startswith("sandbox/"))
        more = f" and {len(names) - 5} more" if len(names) > 5 else ""
        why = f"last green on {last[0][:9]}, since then changed: {', '.join(names[:5])}{more}"
    elif last:
        why = (f"last green on {last[0][:9]}, which can't be compared here" if last[1] is None
               else f"last green on {last[0][:9]}, with another {WORKFLOW} than this one")
    else:
        why = "never green on a Mac in the runs GitHub lists"
    if row in NOT_ON_STANDARD:
        return Verdict(row, True, f"not tested on a Mac: GitHub's standard Mac can't run it ({why})")
    return Verdict(row, False, why)


def command(commit: str, rows: list[str]) -> str:
    only = "" if len(rows) >= len(BIG) - len(NOT_ON_STANDARD) else f' -f only="{" ".join(rows)}"'
    return f"gh workflow run macos-tests.yml --ref main -f walls=big -f candidate_sha={commit}{only}"


def missing(commit: str) -> tuple[list[str], str]:
    """A line a row, and "" or the one line that says why no Mac release of `commit` may start."""
    try:
        verdicts = check(commit)
    except (subprocess.CalledProcessError, OSError, ValueError, KeyError, TypeError) as err:
        return [], f"GitHub did not say whether the big Mac rows were green ({type(err).__name__}): not green. Ask again"
    lines = [f"{v.row}: {v.why}" for v in verdicts]
    red = [v.row for v in verdicts if not v.ok]
    return lines, f"{len(red)} big Mac rows are not green for this sandbox code. Run them first: {command(commit, red)}" if red else ""


def main(commit: str) -> int:
    commit = git("rev-parse", "--verify", f"{commit}^{{commit}}").strip()
    lines, stop = missing(commit)
    print("\n".join(lines))
    print(stop or f"the big Mac rows are green for the sandbox code of {commit[:9]}")
    return 1 if stop else 0


if __name__ == "__main__":
    if len(sys.argv) != 2 or sys.argv[1].startswith("-"):
        raise SystemExit(__doc__)
    sys.exit(main(sys.argv[1]))
