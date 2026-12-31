"""pytest plugin: collect one share of the test files, for a suite split over several runners.

    DUCKY_TEST_SHARD=1/2 python -m pytest -p release.pytest_shard ducky_app tests release

A file's share comes from its own path alone, never from the other files, so every test file is
in exactly one share whatever each runner finds. publish_app's ``--part pytest-1`` uses it.
"""
from __future__ import annotations

import os
import zlib
from pathlib import Path


def shard_of(rel_posix: str, count: int) -> int:
    """1-based share of the file at this repo path."""
    return zlib.crc32(rel_posix.encode("utf-8")) % count + 1


def wanted() -> tuple[int, int]:
    index, count = (int(n) for n in os.environ["DUCKY_TEST_SHARD"].split("/"))
    if not 1 <= index <= count:
        raise ValueError(f"DUCKY_TEST_SHARD={index}/{count}")
    return index, count


def pytest_ignore_collect(collection_path: Path, config) -> bool | None:
    # Only test files are shared out: folders and conftest.py stay everybody's.
    if collection_path.suffix != ".py" or not collection_path.name.startswith("test_"):
        return None
    index, count = wanted()
    rel = collection_path.relative_to(config.rootpath).as_posix()
    return True if shard_of(rel, count) != index else None
