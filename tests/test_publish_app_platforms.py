"""Windows, Linux and macOS are released one at a time, each at its own version."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_publish_app_linux_assets import LINUX_FILES, VERSION, FakeStore, _dist, _load  # noqa: E402

BASE = "https://uefnducky.org"
MAC_FILES = tuple(f"{name}-{VERSION}-macos-{arch}.{ext}" for arch in ("arm64", "x64")
                  for name, ext in (("UEFN-Ducky", "dmg"), ("uefn-ducky-update", "zip")))


class SplitStore(FakeStore):
    """A Store that keeps one live version per system."""

    def __init__(self, live: dict[str, str], lose: int = 0) -> None:
        super().__init__()
        self.live, self.lose = dict(live), lose

    def feed(self, base: str, os_name: str = "") -> dict:
        return {"currentVersion": self.live.get(os_name or "windows"), "platforms": dict(self.live)}

    def mcp(self, base, key, name, arguments) -> dict:
        super().mcp(base, key, name, arguments)
        if name == "uds_app_release":
            if self.lose:  # another system's release wrote the record at the same moment
                self.lose -= 1
            else:
                self.live[arguments["platform"]] = arguments["version"]
        return {"payload": {"ok": True}}


def _wired(store: SplitStore):
    pub = _load()
    pub.upload_app_release, pub.mcp_call, pub._store_feed = store.upload, store.mcp, store.feed
    real = pub.release_live
    pub.release_live = lambda *a: real(*a, wait=lambda s: None)
    return pub


def _mac(tmp_path: Path, files=MAC_FILES) -> Path:
    folder = tmp_path / "macos"
    folder.mkdir()
    for name in files:
        (folder / name).write_bytes(name.encode())
    return folder


def _go(pub, os_name: str, tmp_path: Path, **folders) -> None:
    none = tmp_path / "none"
    pub.publish_platform(BASE, "k", os_name, VERSION, "Notes.", [], linux=folders.get("linux", none),
                         mac=folders.get("mac", none), repo=none)


def test_a_mac_release_sends_only_mac_files_and_moves_only_the_mac(tmp_path):
    store = SplitStore({"windows": "1.2.700", "linux": "1.2.590", "macos": "1.2.580"})
    _go(_wired(store), "macos", tmp_path, mac=_mac(tmp_path))
    [(name, args)] = store.calls
    assert name == "uds_app_release" and args["platform"] == "macos" and "installerUrl" not in args
    assert {(a["os"], a["arch"], a["package"]) for a in args["assets"]} == {
        ("macos", arch, package) for arch in ("arm64", "x64") for package in ("dmg", "app-zip")}
    # Behind Windows' version is fine: only its own system's version counts.
    assert store.live == {"windows": "1.2.700", "linux": "1.2.590", "macos": VERSION}


def test_a_linux_release_sends_every_package(tmp_path):
    store = SplitStore({"windows": "1.2.550", "linux": "1.2.549"})
    _go(_wired(store), "linux", tmp_path, linux=_dist(tmp_path))
    [(_, args)] = store.calls
    assert len(args["assets"]) == len(LINUX_FILES) and {a["os"] for a in args["assets"]} == {"linux"}
    assert store.live["windows"] == "1.2.550"


def test_nothing_is_uploaded_when_a_file_is_missing_or_the_version_is_not_newer(tmp_path):
    store = SplitStore({"windows": "1.2.550", "macos": "1.2.549"})
    with pytest.raises(SystemExit, match="x64-app-zip"):
        _go(_wired(store), "macos", tmp_path, mac=_mac(tmp_path, MAC_FILES[:-1]))
    store.live["linux"] = VERSION
    with pytest.raises(SystemExit, match="not newer than the Store's linux"):
        _go(_wired(store), "linux", tmp_path, linux=_dist(tmp_path))
    assert store.uploaded == [] and store.calls == []


def test_an_old_store_refuses_a_one_system_release(tmp_path):
    """It would take the other systems' downloads off the site."""
    store = SplitStore({"windows": "1.2.550"})
    pub = _wired(store)
    pub._store_feed = lambda base, os_name="": {"currentVersion": "1.2.550"}
    with pytest.raises(SystemExit, match="release uefn-ducky-store first"):
        _go(pub, "macos", tmp_path, mac=_mac(tmp_path))
    assert store.uploaded == []


def test_a_release_another_system_wrote_over_is_registered_again(tmp_path):
    store = SplitStore({"windows": "1.2.550", "macos": "1.2.549"}, lose=2)
    _go(_wired(store), "macos", tmp_path, mac=_mac(tmp_path))
    assert store.live["macos"] == VERSION and len(store.calls) == 3
    assert len(store.uploaded) == 4, "the files are uploaded once"
    lost = SplitStore({"windows": "1.2.550", "macos": "1.2.549"}, lose=99)
    (tmp_path / "again").mkdir()
    with pytest.raises(SystemExit, match="does not serve macos"):
        _go(_wired(lost), "macos", tmp_path, mac=_mac(tmp_path / "again"))


def test_a_version_main_already_passed_is_not_committed(monkeypatch):
    import types

    pub, committed, written = _load(), [], []
    fake = types.SimpleNamespace(commit_and_push_before_publish=lambda root, notes: committed.append(notes))
    monkeypatch.setitem(sys.modules, "commit_before_store", fake)
    pub.read_version, pub.write_version, pub.notes_from_git = lambda: "1.2.551", written.append, lambda: "Notes."
    assert pub.commit_release_version("1.2.550") is False  # Linux, behind Windows' 1.2.551
    assert pub.commit_release_version("1.2.551") is False  # the same version from another system
    assert committed == [] and written == []
    assert pub.commit_release_version("1.2.552") is True
    assert committed == ["Notes."] and written == ["1.2.552"]


def test_the_next_version_goes_past_every_systems(monkeypatch):
    pub = _load()
    feed = {"currentVersion": "1.2.550", "platforms": {"windows": "1.2.550", "linux": "1.2.552", "macos": None}}
    monkeypatch.setattr(pub, "_store_feed", lambda base, os_name="": feed)
    assert pub.newest_store_version(BASE) == "1.2.552"
    feed = {"currentVersion": "1.2.549"}  # a Store from before the split
    assert pub.newest_store_version(BASE) == "1.2.549"
    monkeypatch.setattr(pub, "_store_feed", lambda base, os_name="": None)
    assert pub.newest_store_version(BASE) is None
