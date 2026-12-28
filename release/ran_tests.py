"""A pytest plugin (``-p release.ran_tests``) for the release's test phase: which tests a run
collected and which of them got a result.

When a worker's process ends (a test over its time limit takes it along), pytest-xdist stops the
run: the tests still waiting never start, and pytest's own record names only failed ones. Release
run 52250187549 ended at 99 % that way.

    --ran-record FILE   write every collected test, and each one as it gets its result
    --only-tests FILE   run only the tests listed in FILE, one a line (a file's name: all of it);
                        a list this long doesn't fit on a Windows command line
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest


def pytest_addoption(parser):
    group = parser.getgroup("release")
    group.addoption("--ran-record", default="", help="write the collected tests and each result into this file")
    group.addoption("--only-tests", default="", help="run only the tests listed in this file")


def pytest_configure(config):
    # With xdist the main process hears of every worker's tests; a worker writes nothing.
    if config.getoption("--ran-record") and not hasattr(config, "workerinput"):
        config.pluginmanager.register(_Record(Path(config.getoption("--ran-record"))))


def pytest_collection_modifyitems(config, items):
    if not config.getoption("--only-tests"):
        return
    wanted = set(Path(config.getoption("--only-tests")).read_text(encoding="utf-8").splitlines())
    left_out = [i for i in items if i.nodeid not in wanted and i.nodeid.split("::", 1)[0] not in wanted]
    if left_out:
        config.hook.pytest_deselected(items=left_out)
        gone = set(left_out)
        items[:] = [i for i in items if i not in gone]


class _Record:
    def __init__(self, path: Path) -> None:
        # Line by line: what stands in it is still there when this process is ended.
        self.out = path.open("a", encoding="utf-8", buffering=1)

    def _write(self, kind: str, tests: list[str]) -> None:
        self.out.write(json.dumps([kind, tests]) + "\n")

    def pytest_collection_finish(self, session):
        self._write("collected", [item.nodeid for item in session.items])

    @pytest.hookimpl(optionalhook=True)
    def pytest_xdist_node_collection_finished(self, node, ids):
        self._write("collected", list(ids))

    def pytest_runtest_logreport(self, report):
        # A skip ends in setup. xdist reports the test its worker died in with a "when" of its own.
        if report.when not in ("setup", "teardown") or report.when == "setup" and not report.passed:
            self._write("ran", [report.nodeid])

    def pytest_unconfigure(self):
        self.out.close()


def read(path: Path) -> tuple[set[str], set[str]]:
    """The tests a run collected, and those that got a result."""
    said: dict[str, set[str]] = {"collected": set(), "ran": set()}
    if path.is_file():
        for line in path.read_text(encoding="utf-8").splitlines():
            try:
                kind, tests = json.loads(line)
            except ValueError:
                continue  # the line the process ended in
            said[kind].update(tests)
    return said["collected"], said["ran"]
