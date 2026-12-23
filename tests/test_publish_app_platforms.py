"""Every system and chip is released on its own, each at its own version."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_publish_app_linux_assets import VERSION, FakeStore, _load  # noqa: E402

BASE = "https://uefnducky.org"
MAC_FILES = {arch: tuple(f"{name}-{VERSION}-macos-{arch}.{ext}" for name, ext in (("UEFN-Ducky", "dmg"), ("uefn-ducky-update", "zip")))
             for arch in ("arm64", "x64")}


class SplitStore(FakeStore):
    """A Store that keeps one live version per build."""

    def __init__(self, live: dict[str, str], lose: int = 0) -> None:
        super().__init__()
        self.live, self.lose = dict(live), lose

    def feed(self, base: str, name: str = "") -> dict:
        return {"currentVersion": self.live.get(name or "windows-x64"), "chips": dict(self.live)}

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


def _folder(tmp_path: Path, files) -> Path:
    folder = tmp_path / "files"
    folder.mkdir(parents=True)
    for name in files:
        (folder / name).write_bytes(name.encode())
    return folder


def _linux(arch: str) -> list[str]:
    names = ("x86_64", "amd64") if arch == "x64" else ("aarch64", "arm64")
    kinds = [f"UEFN-Ducky-{VERSION}-{names[0]}.AppImage", f"uefn-ducky_{VERSION}_{names[1]}.deb", f"uefn-ducky-{VERSION}-1.{names[0]}.rpm"]
    return kinds + ([f"UEFN-Ducky-{VERSION}-x86_64.flatpak"] if arch == "x64" else [])


def _files(build: str) -> list[str]:
    os_name, arch = build.split("-")
    return {"linux": _linux(arch), "macos": list(MAC_FILES[arch]), "windows": [f"UEFN-Ducky-Setup-{VERSION}-arm64.exe"]}[os_name]


def _go(pub, build: str, folder: Path) -> None:
    pub.publish_platform(BASE, "k", build, VERSION, "Notes.", [], linux=folder, mac=folder, dist=folder)


BUILDS = ["windows-arm64", "linux-x64", "linux-arm64", "macos-x64", "macos-arm64"]


@pytest.mark.parametrize("build", BUILDS)
def test_a_release_sends_its_own_files_and_moves_only_that_build(tmp_path, build):
    live = {"windows-x64": "1.2.700", **dict.fromkeys(BUILDS, "1.2.580")}
    store = SplitStore(live)
    _go(_wired(store), build, _folder(tmp_path, _files(build)))
    [(name, args)] = store.calls
    assert name == "uds_app_release" and args["platform"] == build and "installerUrl" not in args
    assert {f"{a['os']}-{a['arch']}" for a in args["assets"]} == {build} and len(args["assets"]) == len(_files(build))
    # Behind Windows' version is fine: only its own version counts.
    assert store.live == {**live, build: VERSION}


def test_nothing_is_uploaded_when_a_file_is_missing_or_wrong_or_the_version_is_not_newer(tmp_path):
    store = SplitStore(dict.fromkeys(["windows-x64", *BUILDS], "1.2.549"))
    pub = _wired(store)
    for at, (build, files, why) in enumerate([
        ("macos-x64", MAC_FILES["x64"][:-1], "has no app-zip"),
        ("linux-arm64", _linux("arm64")[:-1], "has no rpm"),
        ("windows-arm64", [f"UEFN-Ducky-Setup-{VERSION}.exe"], "has no setup"),
        ("macos-arm64", [*MAC_FILES["arm64"], *MAC_FILES["x64"]], "x64.dmg is not macos-arm64"),
        ("linux-x64", [*_linux("x64"), "uefn-ducky_1.0.1_amd64.deb"], "1.0.1_amd64.deb is not linux-x64"),
    ]):
        with pytest.raises(SystemExit, match=why):
            _go(pub, build, _folder(tmp_path / str(at), files))
    store.live["linux-x64"] = VERSION
    with pytest.raises(SystemExit, match="not newer than the Store's linux-x64"):
        _go(pub, "linux-x64", _folder(tmp_path / "same", _linux("x64")))
    assert store.uploaded == [] and store.calls == []


def test_the_check_before_the_upload_writes_the_checksums(tmp_path, monkeypatch):
    import hashlib

    pub = _load()
    names = [f"UEFN-Ducky-Setup-{VERSION}.exe", f"UEFN-Ducky-Update-{VERSION}.zip"]
    dist = _folder(tmp_path, names)
    dist.rename(tmp_path / "dist")
    monkeypatch.setattr(pub, "ROOT", tmp_path)
    monkeypatch.setattr(pub.release_files, "__defaults__", (*pub.release_files.__defaults__[:2], tmp_path / "dist"))
    pub.check_files("windows-x64", VERSION)
    want = [f"{hashlib.sha256(name.encode()).hexdigest()}  {name}" for name in names]
    assert (tmp_path / "dist" / "SHA256SUMS.txt").read_text(encoding="utf-8").splitlines() == want


def test_an_old_store_refuses_a_one_chip_release(tmp_path):
    """It would take the other chip's downloads off the site."""
    store = SplitStore({"windows-x64": "1.2.550"})
    pub = _wired(store)
    pub._store_feed = lambda base, name="": {"currentVersion": "1.2.550", "platforms": {"macos": "1.2.550"}}
    with pytest.raises(SystemExit, match="release uefn-ducky-store first"):
        _go(pub, "macos-x64", _folder(tmp_path, _files("macos-x64")))
    assert store.uploaded == []


def test_a_release_another_build_wrote_over_is_registered_again(tmp_path):
    folder = _folder(tmp_path, _files("macos-x64"))
    store = SplitStore({"windows-x64": "1.2.550", "macos-x64": "1.2.549"}, lose=2)
    _go(_wired(store), "macos-x64", folder)
    assert store.live["macos-x64"] == VERSION and len(store.calls) == 3
    assert len(store.uploaded) == 2, "the files are uploaded once"
    lost = SplitStore({"windows-x64": "1.2.550", "macos-x64": "1.2.549"}, lose=99)
    with pytest.raises(SystemExit, match="does not serve macos-x64"):
        _go(_wired(lost), "macos-x64", folder)


def test_the_feed_is_asked_for_one_build(monkeypatch):
    import io
    import json

    pub, asked = _load(), []

    def answer(req, timeout):
        asked.append(json.loads(req.data))
        return io.BytesIO(b'{"currentVersion": "1.2.550"}')

    monkeypatch.setattr(pub.urllib.request, "urlopen", answer)
    for name in ("", "linux", "linux-arm64"):
        assert pub._store_feed(BASE, name) == {"currentVersion": "1.2.550"}
    assert pub.fetch_store_version(BASE) == "1.2.550"
    assert asked == [{}, {"os": "linux"}, {"os": "linux", "arch": "arm64"}, {"os": "windows", "arch": "x64"}]


def test_the_package_lists_take_what_the_store_serves_for_each_chip(monkeypatch, tmp_path):
    """One chip released, the other is versions behind: apt and dnf still list both."""
    import hashlib
    import io

    pub = _load()
    versions = {"linux-x64": "1.2.560", "linux-arm64": "1.2.552"}
    broken: set[str] = set()

    def feed(base, name=""):
        arch = name.split("-")[1]
        rows = [{"os": "linux", "arch": arch, "package": package, "url": f"/api/v1/files/{name}-{package}/content",
                 "sha256": hashlib.sha256(f"/api/v1/files/{name}-{package}/content".encode()).hexdigest()} for package in ("deb", "rpm", "appimage")]
        return {"currentVersion": versions[name], "assets": [row for row in rows if f"{name}-{row['package']}" not in broken]}

    monkeypatch.setattr(pub, "_store_feed", feed)
    monkeypatch.setattr(pub.urllib.request, "urlopen", lambda req, timeout: io.BytesIO(req.full_url.removeprefix(BASE).encode()))
    pub.live_packages(BASE, tmp_path / "live")
    assert sorted(p.name for p in (tmp_path / "live").iterdir()) == [
        "uefn-ducky-1.2.552-1.aarch64.rpm", "uefn-ducky-1.2.560-1.x86_64.rpm", "uefn-ducky_1.2.552_arm64.deb", "uefn-ducky_1.2.560_amd64.deb"]
    broken.add("linux-arm64-rpm")  # a list without one chip would take it from those PCs
    with pytest.raises(SystemExit, match="no rpm for linux-arm64"):
        pub.live_packages(BASE, tmp_path / "live")
    broken.clear()
    monkeypatch.setattr(pub.urllib.request, "urlopen", lambda req, timeout: io.BytesIO(b"other"))
    with pytest.raises(SystemExit, match="other bytes"):
        pub.live_packages(BASE, tmp_path / "live")


def test_a_list_with_one_version_points_at_one_both_chips_have(monkeypatch):
    pub = _load()
    row = lambda arch, sha: {"os": "macos", "arch": arch, "package": "dmg", "sha256": sha * 64}  # noqa: E731
    feed = {"currentVersion": "1.2.552", "assets": [row("x64", "a"), row("arm64", "b")]}
    monkeypatch.setattr(pub, "_store_feed", lambda base, name="": feed if name == "macos" else None)
    assert pub.both_chips(BASE, "macos", "dmg") == ("1.2.552", {"x64": "a" * 64, "arm64": "b" * 64})
    feed["assets"].pop()
    with pytest.raises(SystemExit, match="for both chips"):
        pub.both_chips(BASE, "macos", "dmg")
    feed["assets"].append(row("arm64", "$"))  # the workflow evals what this prints
    with pytest.raises(SystemExit, match="for both chips"):
        pub.both_chips(BASE, "macos", "dmg")


def test_a_version_main_already_passed_is_not_committed(monkeypatch):
    import types

    pub, committed, written = _load(), [], []
    fake = types.SimpleNamespace(commit_and_push_before_publish=lambda root, notes, tag: committed.append(notes))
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
    monkeypatch.setattr(pub, "_store_feed", lambda base, name="": feed)
    assert pub.newest_store_version(BASE) == "1.2.552"
    feed["chips"] = {"linux-x64": "1.2.550", "linux-arm64": "1.2.553", "macos-x64": None}
    assert pub.newest_store_version(BASE) == "1.2.553"
    feed = {"currentVersion": "1.2.549"}  # a Store from before the split
    assert pub.newest_store_version(BASE) == "1.2.549"
    monkeypatch.setattr(pub, "_store_feed", lambda base, name="": None)
    assert pub.newest_store_version(BASE) is None
