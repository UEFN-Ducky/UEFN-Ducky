"""Every job and test row a release has to pass, beside its last run on one branch.

    py -3 release/required_rows.py <branch>

The rows come from this checkout: github_builds.RELEASE_JOBS, store-publish.yml and the plan step
of each test workflow, run here as GitHub runs it. One line per row, what never ran and what is
red first. The big Mac rows run before a release, and only when sandbox code changed: they stand at
the end with "needed on a Mac: yes / no" for this checkout's code (mac_rows.py). It only reads; exit
code 1 while a row that blocks a release is not green or a big Mac row is needed.
"""
from __future__ import annotations

import concurrent.futures
import itertools
import json
import os
import re
import subprocess
import sys
import tempfile
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from pathlib import Path

import github_builds as gb
import mac_rows
import yaml

WORKFLOWS = gb.ROOT / ".github" / "workflows"
PUBLISH = "store-publish.yml"
# The job and the step that choose each test workflow's rows.
PLANS = {"windows-tests.yml": ("walls-preflight", "plan"), "linux-tests.yml": ("walls-plan", "plan"),
         "macos-tests.yml": ("walls-select", "pick")}
CHIPS = {"x64": ("x64", "x86_64"), "arm64": ("arm64", "aarch64")}
NEVER, RED, PART, GREEN = "NEVER RAN", "RED", "GREEN IN PART", "GREEN"
ORDER = (NEVER, RED, PART, GREEN)


@dataclass(frozen=True)
class Row:
    system: str
    name: str
    job: str  # as GitHub shows it; in a release run "<calling job> / " stands before it
    filters: tuple[str, ...] = ()
    blocks: bool = True
    # GitHub's PC being unable to run it lets a release through; a red result never does.
    may_be_unsupported: bool = False


def workflow(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


def git(*args: str) -> str:
    return subprocess.run(["git", *args], cwd=gb.ROOT, check=True, capture_output=True, text=True).stdout.strip()


def named(job: dict, key: str, values: dict) -> str:
    return re.sub(r"\$\{\{ matrix\.(\w+) \}\}", lambda m: str(values[m[1]]), job.get("name", key))


def blocks(job: dict) -> bool:
    return job.get("continue-on-error") is not True


def planned(name: str, doc: dict, inputs: dict) -> list[dict]:
    """The rows the workflow's own plan step picks when it is called with `inputs`."""
    job, step_id = PLANS[name]
    step = next(s for s in doc["jobs"][job]["steps"] if s.get("id") == step_id)

    def value(text: object) -> str:
        return re.sub(r"\$\{\{ inputs\.(\w+) \}\}", lambda m: str(inputs.get(m[1], "")), str(text))

    env = {key: value(text) for key, text in {**doc.get("env", {}), **step["env"]}.items()}
    with tempfile.TemporaryDirectory() as folder:
        script, out = Path(folder, "plan.py"), Path(folder, "output")
        script.write_text(step["run"], encoding="utf-8")
        out.touch()
        # The Mac's step writes a file into the folder it runs in, the Linux one reads the workflows.
        mac = name.startswith("macos")
        where = {"GIT_DIR": git("rev-parse", "--absolute-git-dir")} if mac else {}
        done = subprocess.run(
            [sys.executable, str(script)], cwd=folder if mac else gb.ROOT, capture_output=True, text=True, encoding="utf-8",
            env={**os.environ, **env, **where, "PYTHONUTF8": "1", "GITHUB_OUTPUT": str(out), "GITHUB_STEP_SUMMARY": str(Path(folder, "summary"))},
        )
        if done.returncode:
            raise SystemExit(f"{name}: its plan step failed\n{done.stdout}{done.stderr}")
        said = dict(line.split("=", 1) for line in out.read_text(encoding="utf-8").splitlines())
    return json.loads(said["matrix"])["include"] if "matrix" in said else json.loads(said["cases"])


def called_rows(system: str, name: str, given: dict, chip: str) -> list[Row]:
    """The rows of the test workflow `name`, called as the release of `chip` calls it."""
    doc, head = workflow(name), git("rev-parse", "HEAD")
    inputs = {key: str(value).lower() if isinstance(value, bool) else value for key, value in given.items()}
    inputs |= {key: head for key, value in inputs.items() if "github.sha" in value} | {"arch": chip}
    rows = []
    for key, job in doc["jobs"].items():
        matrix = job.get("strategy", {}).get("matrix", {})
        if "needs." in str(matrix):  # the planned rows
            for case in planned(name, doc, inputs):
                rows.append(Row(
                    system, case.get("case") or case["id"], named(job, key, case),
                    tuple(case[k] for k in ("filter", "filters", "native", "sets", "desktop", "lib") if case.get(k)),
                    blocks(job), case.get("required") is False or bool(case.get("may_be_unsupported"))))
        elif "inputs.arch" in str(job.get("if", "")) and chip == "x64":  # the suites beside them
            for values in itertools.product(*matrix.values()):
                shown = named(job, key, dict(zip(matrix, values)))
                rows.append(Row(system, shown, shown, blocks=blocks(job)))
    return rows


def release_rows() -> list[Row]:
    """Every row of the six releases, each once. What runs after the upload is not in it."""
    jobs = workflow(PUBLISH)["jobs"]
    rows: dict[str, Row] = {}
    for build in gb.RELEASE_JOBS:
        system, chip = build.split("-")
        for key in gb.needed_jobs(build):
            job = jobs[key]
            if "uses" in job:
                found = called_rows(system, Path(job["uses"]).name, job["with"], chip)
            else:
                matrix = job.get("strategy", {}).get("matrix", {})
                if "include" in matrix:
                    each = [v for text in re.findall(r"'(\[.*?\])'", str(matrix["include"])) for v in json.loads(text) if v["arch"] in CHIPS[chip]]
                else:  # plain lists, like windows-tests' parts
                    each = [dict(zip(matrix, values)) for values in itertools.product(*matrix.values())]
                everybody = key in ("linux-version", "security-gate")
                names = [named(job, key, values) for values in each or [{}]]
                found = [Row("all", n, n, blocks=blocks(job)) if everybody else Row(system, n, n, blocks=blocks(job)) for n in names]
            for row in found:
                rows.setdefault(row.job, row)
    return list(rows.values())


def last_run(row: Row, jobs: Iterable[dict], log: Callable[[dict], str]) -> tuple[str, str]:
    """The row's state and what says so. `jobs`: the branch's jobs, the newest run first. A job
    without a step never ran: GitHub had no machine for it, or it was cancelled in the queue."""
    part = ""
    for job in jobs:
        ended = job.get("conclusion")
        if job["name"] != row.job and not job["name"].endswith(f" / {row.job}"):
            continue
        if ended in (None, "", "skipped") or not job.get("steps"):
            continue
        said = log(job) if row.filters or ended != "success" else ""
        tested = re.search(r"\b(?:COMMIT|SHA|CANDIDATE_SHA): ([0-9a-f]{40})\b", said)
        where = f"run {job['run']} on {(tested[1] if tested else job['sha'])[:9]}"
        if ended != "success":
            return RED, where + ("" if ended == "failure" else f" ({ended})") + (f"; since then only some of its cases, green in {part}" if part else "")
        # A run of single cases (`cases`) shows the row's name too, with other filters in its log.
        if all(re.search(rf": {re.escape(words)}\s*$", said, re.M) for words in row.filters):
            unsupported = re.search(r'"(?:status|outcome)": "unsupported"|^\W*SKIPPED: ', said, re.M)
            return GREEN, where + (", but GitHub's PC could not run all of it" if unsupported else "")
        part = part or where + ("" if said else " (its log can't be read)")
    return (PART, f"{part}: not the row's whole filter") if part else (NEVER, "")


def line(row: Row, state: str, detail: str) -> str:
    if not row.blocks:
        rule = "does not block, goes live even when red"
    elif row.may_be_unsupported:
        rule = "BLOCKS when red, not when GitHub's PC can't run it"
    else:
        rule = "BLOCKS"
    return f"{row.system} {row.name}: {rule}, {state}" + (f", {detail}" if detail else "")


def report(found: list[tuple[Row, str, str]]) -> tuple[str, int]:
    """The lines, system by system, and the exit code."""
    lines = []
    for system in dict.fromkeys(row.system for row, _, _ in found):
        mine = sorted((f for f in found if f[0].system == system), key=lambda f: ORDER.index(f[1]))
        lines += [line(*f) for f in mine] + [""]
    count = ", ".join(f"{sum(state == s for _, state, _ in found)} {s}" for s in ORDER)
    lines.append(f"{len(found)} rows: {count}")
    return "\n".join(lines), int(any(row.blocks and state != GREEN for row, state, _ in found))


def big_lines(verdicts: list[mac_rows.Verdict]) -> str:
    """The big Mac rows, the needed ones first."""
    return "\n".join(f"macos {v.row}: needed on a Mac: {'no' if v.ok else 'yes'}, because {v.why}"
                     for v in sorted(verdicts, key=lambda v: v.ok))


def branch_jobs(branch: str) -> list[dict]:
    """The jobs of the branch's last runs of the release's workflows, the newest run first."""
    runs = [run for name in (PUBLISH, *PLANS) for run in json.loads(gb.gh(
        "run", "list", "-w", name, "-b", branch, "-L", "50", "--json", "databaseId,headSha,createdAt"))]
    runs.sort(key=lambda run: run["createdAt"], reverse=True)

    def jobs(run: dict) -> list[dict]:
        got = json.loads(gb.gh("run", "view", str(run["databaseId"]), "--json", "jobs"))["jobs"]
        return [{**job, "run": run["databaseId"], "sha": run["headSha"]} for job in got]

    with concurrent.futures.ThreadPoolExecutor(6) as pool:
        return list(itertools.chain.from_iterable(pool.map(jobs, runs)))


def job_log(job: dict) -> str:
    """The job's log without times and colours; "" when GitHub has none."""
    try:
        done = subprocess.run(["gh", "api", f"repos/{{owner}}/{{repo}}/actions/jobs/{job['databaseId']}/logs"], cwd=gb.ROOT,
                              capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=90, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        return ""
    text = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", done.stdout) if done.returncode == 0 else ""
    return re.sub(r"(?m)^\ufeff?\d{4}-\d\d-\d\dT[\d:.]+Z ", "", text)


def main(branch: str) -> int:
    rows, jobs = release_rows(), branch_jobs(branch)
    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        states = list(pool.map(lambda row: last_run(row, jobs, job_log), rows))
    text, code = report([(row, *state) for row, state in zip(rows, states)])
    big = mac_rows.check(git("rev-parse", "HEAD"))
    print(f"{branch}: what a release has to pass, by the workflows of {git('rev-parse', '--short=9', 'HEAD')}\n\n{text}\n\n{big_lines(big)}")
    return code or int(any(not v.ok for v in big))


if __name__ == "__main__":
    if len(sys.argv) != 2 or sys.argv[1].startswith("-"):
        raise SystemExit(__doc__)
    sys.exit(main(sys.argv[1]))
