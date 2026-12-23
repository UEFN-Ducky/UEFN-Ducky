"""Fails when a backend function (or any other item) has no caller and no list says why.

Rust stays quiet about a public function nobody calls while the crate is a library. Checked
as a program (the backend's `whole-app` feature), the compiler names every item nothing
reaches. Each of them must be on one of the lists in `native_launcher/crates/backend/unused/`
with a reason; a line that covers nothing any more must go.

Run from the repo's root, no arguments:
    py -3 release/unused_rust.py                  # exit 1 names every problem
    py -3 release/unused_rust.py --write-missing  # adds uncovered items to unused/unsorted.txt with `?`
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LAUNCHER = ROOT / "native_launcher"
BACKEND = LAUNCHER / "crates" / "backend"
LISTS = BACKEND / "unused"
SRC_MARKER = "crates/backend/src/"
UNSORTED = "unsorted"

COMMAND = ["cargo", "rustc", "-p", "backend", "--lib", "--crate-type", "bin", "--profile", "check",
           "--features", "whole-app", "--message-format=json"]

# The first word of every reason (rules, part C).
REASON_WORDS = ("host", "test", "os", "old", "lost", "later")

UNSORTED_HEAD = """\
# Items the compiler says nothing calls, not sorted yet. One line per item:
#   <path>::<name> | <reason>     one item (path relative to crates/backend/src)
#   <path> | <reason>             every item in that file
# A reason starts with host, test, os, old, lost or later. `?` = nobody has looked yet:
# release/unused_rust.py fails while one is left.
"""


@dataclass(frozen=True)
class Entry:
    """One line of a list."""
    list_name: str
    line_no: int
    path: str
    name: str | None  # None: the line covers the whole file
    reason: str

    @property
    def where(self) -> str:
        return f"unused/{self.list_name}.txt:{self.line_no}"

    @property
    def target(self) -> str:
        return self.path if self.name is None else f"{self.path}::{self.name}"


def source_path(file_name: str) -> str | None:
    """`file_name` as the compiler wrote it (absolute or relative, either slash) -> the path
    relative to the backend's source folder, with `/`. None for a file outside it."""
    norm = file_name.replace("\\", "/")
    if norm.startswith(SRC_MARKER):
        return norm[len(SRC_MARKER):]
    at = norm.find("/" + SRC_MARKER)
    if at < 0:
        return None
    return norm[at + 1 + len(SRC_MARKER):]


def _span_name(span: dict) -> str | None:
    lines = span.get("text") or []
    if not lines:
        return None
    text = lines[0].get("text", "")
    start = int(span.get("column_start", 0)) - 1
    end = int(span.get("column_end", 0)) - 1
    if span.get("line_end", span.get("line_start")) != span.get("line_start"):
        end = len(text)  # the name never spans lines; keep the first line's part
    if start < 0 or end <= start:
        return None
    name = text[start:end].strip()
    return name or None


def parse_compiler_output(text: str) -> set[tuple[str, str]]:
    """Every (path, name) the compiler's JSON lines call dead code.

    One message can name several items (`functions `a` and `b` are never used`): each primary
    span is one item. The same name twice in one file counts once."""
    items: set[tuple[str, str]] = set()
    for raw in text.splitlines():
        raw = raw.strip()
        if not raw.startswith("{"):
            continue
        try:
            line = json.loads(raw)
        except ValueError:
            continue
        if line.get("reason") != "compiler-message":
            continue
        message = line.get("message") or {}
        if ((message.get("code") or {}).get("code")) != "dead_code":
            continue
        for span in message.get("spans") or []:
            if not span.get("is_primary"):
                continue
            path = source_path(span.get("file_name", ""))
            name = _span_name(span)
            if path and name:
                items.add((path, name))
    return items


def compiler_errors(text: str) -> list[str]:
    """The rendered text of every compiler error in the JSON lines (the build did not finish)."""
    errors = []
    for raw in text.splitlines():
        raw = raw.strip()
        if not raw.startswith("{"):
            continue
        try:
            line = json.loads(raw)
        except ValueError:
            continue
        message = line.get("message") or {}
        if line.get("reason") == "compiler-message" and message.get("level") == "error":
            errors.append((message.get("rendered") or message.get("message") or "").rstrip())
    return errors


def parse_list(list_name: str, text: str) -> tuple[list[Entry], list[str]]:
    """The entries of one list and the lines it can't read. `#` lines and empty lines don't count."""
    entries: list[Entry] = []
    problems: list[str] = []
    for no, raw in enumerate(text.splitlines(), start=1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        where = f"unused/{list_name}.txt:{no}"
        if "|" not in line:
            problems.append(f"no reason: {where}: {line}")
            continue
        left, reason = (part.strip() for part in line.split("|", 1))
        left = left.replace("\\", "/")
        path, sep, name = left.partition("::")
        path, name = path.strip(), name.strip()
        if not path or (sep and not name):
            problems.append(f"can't read: {where}: {line}")
            continue
        entries.append(Entry(list_name, no, path, name if sep else None, reason))
    return entries, problems


def reason_problem(entry: Entry) -> str | None:
    reason = entry.reason.strip()
    if not reason or reason == "?":
        return f"no reason yet: {entry.where}: {entry.target} | {reason or '(empty)'}"
    word = re.match(r"[A-Za-z]+", reason)
    if not word or word.group(0).lower() not in REASON_WORDS:
        return (f"reason starts with none of {', '.join(REASON_WORDS)}: "
                f"{entry.where}: {entry.target} | {reason}")
    return None


def _covers(entry: Entry, item: tuple[str, str]) -> bool:
    path, name = item
    return entry.path == path and (entry.name is None or entry.name == name)


def compare(items: set[tuple[str, str]], entries: list[Entry]) -> tuple[list[str], list[tuple[str, str]]]:
    """(problems, uncovered items). A problem: an item no line covers, a line that covers
    nothing, a reason that is `?`, empty or starts with none of the allowed words."""
    problems: list[str] = []
    uncovered = sorted(item for item in items if not any(_covers(e, item) for e in entries))
    for path, name in uncovered:
        problems.append(f"not on a list: {path}::{name}")
    for entry in entries:
        if not any(_covers(entry, item) for item in items):
            problems.append(f"covers nothing (it has a caller now, delete the line): "
                            f"{entry.where}: {entry.target}")
        bad = reason_problem(entry)
        if bad:
            problems.append(bad)
    return problems, uncovered


def read_lists(folder: Path) -> tuple[list[Entry], list[str]]:
    entries: list[Entry] = []
    problems: list[str] = []
    if not folder.is_dir():
        return entries, problems
    for path in sorted(folder.glob("*.txt")):
        got, bad = parse_list(path.stem, path.read_text(encoding="utf-8"))
        entries += got
        problems += bad
    return entries, problems


def check(compiler_json: str, folder: Path) -> tuple[list[str], list[tuple[str, str]]]:
    """The whole check on text and a lists folder: no compiler needed."""
    items = parse_compiler_output(compiler_json)
    entries, problems = read_lists(folder)
    found, uncovered = compare(items, entries)
    return problems + found, uncovered


def write_missing(folder: Path, uncovered: list[tuple[str, str]]) -> Path:
    """Adds each uncovered item to `unsorted.txt` with `?` (made with its head when new)."""
    folder.mkdir(parents=True, exist_ok=True)
    target = folder / f"{UNSORTED}.txt"
    old = target.read_text(encoding="utf-8") if target.exists() else UNSORTED_HEAD
    if old and not old.endswith("\n"):
        old += "\n"
    new = "".join(f"{path}::{name} | ?\n" for path, name in uncovered)
    target.write_text(old + new, encoding="utf-8", newline="\n")
    return target


def run_compiler() -> tuple[int, str, str]:
    """The compiler's JSON straight from the process (never from a redirected file)."""
    done = subprocess.run(COMMAND, cwd=LAUNCHER, capture_output=True, text=True,
                          encoding="utf-8", errors="replace")
    return done.returncode, done.stdout, done.stderr


def main(argv: list[str]) -> int:
    args = argv[1:]
    unknown = [a for a in args if a != "--write-missing"]
    if unknown:
        print(f"unused_rust: unknown argument {unknown[0]} (only --write-missing)", file=sys.stderr)
        return 2
    if sys.platform != "win32":
        print("unused_rust: skipped, the backend is checked on Windows only")
        return 0
    code, out, err = run_compiler()
    errors = compiler_errors(out)
    if code != 0 or errors:
        print(f"unused_rust: the backend did not build as a program (cargo exit {code})", file=sys.stderr)
        for text in errors:
            print(text, file=sys.stderr)
        if not errors and err.strip():
            print(err.strip(), file=sys.stderr)
        return 1
    problems, uncovered = check(out, LISTS)
    if "--write-missing" in args and uncovered:
        target = write_missing(LISTS, uncovered)
        print(f"unused_rust: added {len(uncovered)} item(s) to {target.relative_to(ROOT).as_posix()} with `?`")
    if problems:
        for text in problems:
            print(text)
        print(f"unused_rust: {len(problems)} problem(s)")
        return 1
    print("unused_rust: every item without a caller is on a list with a reason")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
