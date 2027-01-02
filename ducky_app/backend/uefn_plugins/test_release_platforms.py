"""A plugin release builds its six zips in the plugin's OWN repo (one release.yml run, never a
UEFN-Ducky workflow) and publishes them in ONE uds_release; a failed build uploads nothing."""

from __future__ import annotations

import json
import subprocess
import textwrap
import zipfile
from pathlib import Path

import pytest

from backend.uefn_plugins import release_platforms as rp

SHA = "a" * 40
SLUG = "UEFN-Ducky/uefn-plugin-fake"
ABI = {"windows-x64": "cp313-win_amd64", "windows-arm64": "cp313-win_arm64",
       "linux-x86_64": "cpython-313-x86_64-linux-gnu", "linux-arm64": "cpython-313-aarch64-linux-gnu",
       "macos-arm64": "cpython-313-darwin-arm64", "macos-x64": "cpython-313-darwin-x86_64"}

# A plugin repo's scripts: its local (Windows x64) build and its Store calls.
BUILD_ZIP = textwrap.dedent('''
    import json, zipfile
    from pathlib import Path
    ROOT = Path(__file__).resolve().parents[1]
    def build_compiled_zip(*, out=None, release=False, target=""):
        assert release, "a Store build bakes the license check in"
        m = json.loads((ROOT / "plugin.json").read_text())
        (ROOT / "deploy").mkdir(exist_ok=True)
        dest = ROOT / "deploy" / f"{m['id']}-{m['version']}-compiled.ducky-plugin.zip"
        with zipfile.ZipFile(dest, "w") as zf:
            zf.writestr("plugin.json", json.dumps({**m, "compiled": True, "python_abi": "cp313-win_amd64"}))
        return dest
''')

RELEASE = textwrap.dedent('''
    CALLS, UPLOADS = [], []
    RESULT = {"ok": True}  # what uds_release answers
    CATALOG = {"items": []}  # what uds_public_catalog lists
    DROPS = 0  # uploads whose connection resets before one goes through
    def _load_dotenv():
        pass
    def upload_with_ticket(base, key, path):
        global DROPS
        if DROPS:
            DROPS -= 1
            raise SystemExit("Upload PUT failed: connection reset")
        UPLOADS.append(path.name)
        return f"up-{len(UPLOADS)}"
    def mcp_call(base, key, name, arguments):
        CALLS.append((name, arguments))
        return {"uds_release": RESULT, "uds_public_catalog": CATALOG}.get(name, {"ok": True})
''')


@pytest.fixture
def plugin(tmp_path, monkeypatch):
    root = tmp_path / "uefn-plugin-fake"
    (root / "scripts").mkdir(parents=True)
    (root / "plugin.json").write_text(json.dumps({"id": "fake", "version": "1.2.3", "label": "Fake"}))
    (root / "scripts" / "build_zip.py").write_text(BUILD_ZIP)
    (root / "scripts" / "release.py").write_text(RELEASE)
    monkeypatch.setenv("DUCKYOS_API_KEY", "k")
    return root


def fake_gh(monkeypatch, *, release_yml=True, remote=True, fail_watch=False, earlier=(), sign="ok", drops=()):
    """Stands in for git + gh: a pushed plugin repo, its release.yml run and six artifacts.
    ``earlier``: the runs GitHub lists before this release dispatches one. ``sign``: how the
    signing job in UEFN-Ducky ends (ok, fails, half: one zip only, refused: no right to start it).
    ``drops``: what GitHub says of the run each time a watch breaks off (None: no answer)."""
    drops = list(drops)
    seen: dict = {"dispatch": [], "download": [], "watch": [], "sign": []}

    def signing(cmd):
        if cmd[:3] == ["gh", "workflow", "run"]:
            if sign == "refused":
                raise subprocess.CalledProcessError(1, cmd)
            seen["sign"].append({a.split("=", 1)[0]: a.split("=", 1)[1] for a in cmd if "=" in a})
            return ""
        if cmd[:3] == ["gh", "run", "list"]:
            asked = seen["sign"][-1]
            title = f"sign-plugin {asked['repository']} {asked['run_id']} {asked['request']}"
            return json.dumps([{"databaseId": 9, "displayTitle": title, "status": "queued"}])
        assert cmd[:4] == ["gh", "run", "download", "9"] and cmd[cmd.index("-n") + 1] == "signed-plugin-zips"
        for target in ("windows-x64", "windows-arm64")[:1 if sign == "half" else 2]:
            with zipfile.ZipFile(Path(cmd[cmd.index("-D") + 1]) / f"fake-1.2.3-{target}-compiled.ducky-plugin.zip", "w") as zf:
                zf.writestr("plugin.json", json.dumps({"id": "fake", "version": "1.2.3", "compiled": True,
                                                       "python_abi": ABI[target], "signed": True}))
        return ""

    def out(cmd, cwd=None):
        if rp.SIGN_REPO in cmd:
            return signing(cmd)
        if cmd[:2] == ["git", "remote"]:
            if not remote:
                raise subprocess.CalledProcessError(2, cmd)
            return f"https://github.com/{SLUG}.git"
        if cmd[:2] == ["git", "rev-parse"]:
            return SHA
        if cmd[:2] == ["gh", "api"]:
            assert cmd[2] == f"repos/{SLUG}/contents/.github/workflows/release.yml?ref={SHA}"
            if not release_yml:
                raise subprocess.CalledProcessError(1, cmd)
            return "blobsha"
        if cmd[:3] == ["gh", "workflow", "run"]:
            seen["dispatch"].append(cmd)
            seen["request"] = next(a.split("=", 1)[1] for a in cmd if a.startswith("request="))
            return ""
        if cmd[:3] == ["gh", "run", "list"]:
            assert cmd[cmd.index("-R") + 1] == SLUG
            own = [{"databaseId": 7, "displayTitle": f"release {SHA} {seen['request']}", "status": "queued"}] if "request" in seen else []
            return json.dumps([*own, *earlier])
        if cmd[:3] == ["gh", "run", "view"]:
            said = ("completed", "failure") if fail_watch else drops.pop(0)
            if said is None:
                raise subprocess.CalledProcessError(1, cmd)
            return json.dumps({"status": said[0], "conclusion": said[1]})
        if cmd[:3] == ["gh", "run", "download"]:
            assert cmd[cmd.index("-R") + 1] == SLUG
            artifact, dest = cmd[cmd.index("-n") + 1], Path(cmd[cmd.index("-D") + 1])
            seen["download"].append(artifact)
            target = rp.TARGETS[artifact]
            with zipfile.ZipFile(dest / f"fake-1.2.3-{target}-compiled.ducky-plugin.zip", "w") as zf:
                zf.writestr("plugin.json", json.dumps({"id": "fake", "version": "1.2.3", "compiled": True,
                                                       "python_abi": ABI[target]}))
            return ""
        raise AssertionError(cmd)

    def run(cmd, **kw):
        if rp.SIGN_REPO in cmd:
            return type("R", (), {"returncode": int(sign == "fails")})()
        seen["watch"].append(cmd)
        return type("R", (), {"returncode": int(fail_watch or bool(drops))})()

    monkeypatch.setattr(rp, "_out", out)
    monkeypatch.setattr(rp.time, "sleep", lambda s: None)
    monkeypatch.setattr(rp.subprocess, "run", run)
    return seen


def test_one_release_yml_run_in_the_plugin_repo_gives_six_zips(plugin, monkeypatch):
    seen = fake_gh(monkeypatch)
    zips = rp.build(plugin)
    assert [z.name for z in zips] == [f"fake-1.2.3-{t}-compiled.ducky-plugin.zip" for t in rp.TARGETS.values()]
    [dispatch] = seen["dispatch"]  # one run, in the plugin's own repo, at the pushed commit
    assert dispatch[3:6] == ["release.yml", "-R", SLUG] and f"ref={SHA}" in dispatch
    assert "UEFN-Ducky/UEFN-Ducky" not in json.dumps([seen["dispatch"], seen["watch"]])  # it only signs
    assert seen["download"] == list(rp.TARGETS)
    [watch] = seen["watch"]
    assert watch[:3] == ["gh", "run", "watch"] and watch[watch.index("-R") + 1] == SLUG
    assert not (plugin / "deploy").exists()  # nothing built on this PC


def test_the_two_windows_zips_come_back_signed(plugin, monkeypatch, capsys):
    seen = fake_gh(monkeypatch)
    zips = rp.build(plugin)
    assert [bool(rp._zip_manifest(z).get("signed")) for z in zips] == ["windows" in t for t in rp.TARGETS.values()]
    [asked] = seen["sign"]
    assert (asked["repository"], asked["run_id"], asked["artifacts"]) == (SLUG, "7", "plugin-windows-*")
    assert "signed 2 Windows build(s)" in capsys.readouterr().out


@pytest.mark.parametrize("how", ["fails", "half", "refused"])
def test_a_signing_that_does_not_work_is_said_and_never_mixes(plugin, monkeypatch, capsys, how):
    fake_gh(monkeypatch, sign=how)
    zips = rp.build(plugin)
    assert len(zips) == 6 and not any(rp._zip_manifest(z).get("signed") for z in zips)
    assert "WARNING: the Windows builds go out unsigned" in capsys.readouterr().out


@pytest.mark.parametrize(("title", "status", "conclusion", "used"), [
    (f"release {SHA} 0123456789ab", "queued", "", True),
    (f"release {SHA} 0123456789ab", "completed", "success", True),
    (f"release {SHA} 0123456789ab", "completed", "failure", False),
    (f"release {SHA} 0123456789ab", "completed", "cancelled", False),
    (f"release {'b' * 40} 0123456789ab", "completed", "success", False),  # another commit's build
])
def test_a_build_of_this_commit_that_goes_on_or_passed_is_not_built_twice(plugin, monkeypatch, title, status, conclusion, used):
    # Dec 23 2026: four releases ran into their time limit while GitHub had no free Mac; their
    # builds went on, and releasing again would have built all six targets a second time.
    seen = fake_gh(monkeypatch, earlier=[{"databaseId": 5, "displayTitle": title, "status": status, "conclusion": conclusion}])
    assert len(rp.build(plugin)) == 6
    assert len(seen["dispatch"]) == (0 if used else 1)
    [watch] = seen["watch"]
    assert watch[3] == ("5" if used else "7")


@pytest.mark.parametrize(("drops", "watched"), [([("queued", ""), None], 3), ([("completed", "success")], 1)])
def test_a_watch_that_breaks_off_is_no_failed_build(plugin, monkeypatch, drops, watched):
    # Jan 2 2027: two releases said "build failed" at the same minute, both builds waited for a Mac.
    seen = fake_gh(monkeypatch, drops=drops)
    assert len(rp.build(plugin)) == 6
    assert len(seen["dispatch"]) == 1 and len(seen["watch"]) == watched


def test_publish_sends_six_artifacts_in_one_release(plugin, monkeypatch, capsys):
    fake_gh(monkeypatch)
    zips = rp.build(plugin)
    store = rp._script(plugin, "release")
    monkeypatch.setattr(rp, "_script", lambda p, name: store if name == "release" else None)
    rp.publish(plugin, zips, category="plugins", changelog="six")
    assert len(store.UPLOADS) == 6
    [args] = [a for n, a in store.CALLS if n == "uds_release"]
    assert {(a["os"], a["arch"]) for a in args["artifacts"]} == {
        ("windows", "x86_64"), ("windows", "aarch64"), ("linux", "x86_64"), ("linux", "aarch64"),
        ("macos", "aarch64"), ("macos", "x86_64")}
    win = next(a for a in args["artifacts"] if (a["os"], a["arch"]) == ("windows", "x86_64"))
    assert args["uploadId"] == win["uploadId"] and args["publish"] is True and args["name"] == "Fake"
    assert "LIVE: fake 1.2.3 (6 platforms)" in capsys.readouterr().out


def _publish_with(plugin, monkeypatch, *, result=None, catalog=None):
    fake_gh(monkeypatch)
    zips = rp.build(plugin)
    store = rp._script(plugin, "release")
    if result is not None:
        store.RESULT = result
    if catalog is not None:
        store.CATALOG = catalog
    monkeypatch.setattr(rp, "_script", lambda p, name: store if name == "release" else None)
    rp.publish(plugin, zips, category="plugins", changelog="x")


def test_a_store_tool_error_is_not_live(plugin, monkeypatch, capsys):
    # The Store answered ok with an error text (its plugin did not respond): not a release.
    with pytest.raises(SystemExit, match="tool error"):
        _publish_with(plugin, monkeypatch, result={"ok": True, "text": "tool error: plugin invoke failed"})
    assert "LIVE:" not in capsys.readouterr().out


def test_live_only_when_the_catalog_serves_the_new_version(plugin, monkeypatch, capsys):
    old = {"items": [{"slug": "fake", "latest_version": "1.2.2"}]}
    with pytest.raises(SystemExit, match="still serves fake '1.2.2', not '1.2.3'"):
        _publish_with(plugin, monkeypatch, catalog=old)
    assert "LIVE:" not in capsys.readouterr().out
    _publish_with(plugin, monkeypatch, catalog={"items": [{"slug": "fake", "latest_version": "1.2.3"}]})
    assert "LIVE: fake 1.2.3 (6 platforms)" in capsys.readouterr().out


def test_a_failed_run_fails_once_and_uploads_nothing(plugin, monkeypatch):
    seen = fake_gh(monkeypatch, fail_watch=True)
    published = []
    monkeypatch.setattr(rp, "publish", lambda *a, **k: published.append(a))
    real = rp._script

    class _Commit:
        @staticmethod
        def commit_and_push_before_publish(root, changelog):
            pass

    monkeypatch.setattr(rp, "_script", lambda p, name: _Commit if name == "commit_before_store" else real(p, name))
    with pytest.raises(SystemExit, match=f"build failed: https://github.com/{SLUG}/actions/runs/7"):
        rp.main([str(plugin), "--publish"])
    assert len(seen["dispatch"]) == 1 and len(seen["watch"]) == 1  # never retried
    assert published == [] and seen["download"] == []


@pytest.mark.parametrize("kw", [{"release_yml": False}, {"remote": False}])
def test_without_release_yml_only_windows_x64_builds_here(plugin, monkeypatch, kw):
    seen = fake_gh(monkeypatch, **kw)
    monkeypatch.delenv("DUCKY_REPO", raising=False)
    zips = rp.build(plugin)
    assert [z.name for z in zips] == ["fake-1.2.3-windows-x64-compiled.ducky-plugin.zip"]
    assert seen["dispatch"] == [] and seen["watch"] == []
    import os

    assert os.environ["DUCKY_REPO"] == str(rp.DUCKY_REPO)  # the plugin's build_zip finds this kit


def test_a_dropped_upload_is_retried_then_gives_up(plugin, monkeypatch, capsys):
    fake_gh(monkeypatch)
    zips = rp.build(plugin)
    store = rp._script(plugin, "release")
    store.CATALOG = {"items": [{"slug": "fake", "latest_version": "1.2.3"}]}
    monkeypatch.setattr(rp, "_script", lambda p, name: store if name == "release" else None)
    store.DROPS = 2  # two resets, the third try goes through
    rp.publish(plugin, zips, category="plugins", changelog="x")
    assert len(store.UPLOADS) == 6 and "LIVE: fake 1.2.3" in capsys.readouterr().out
    store.DROPS, store.CALLS[:] = 3, []  # three resets in a row: no release
    with pytest.raises(SystemExit, match="connection reset"):
        rp.publish(plugin, zips, category="plugins", changelog="x")
    assert not [n for n, _ in store.CALLS if n == "uds_release"]


def test_two_builds_for_one_platform_are_refused(plugin, monkeypatch):
    fake_gh(monkeypatch)
    zips = rp.build(plugin)
    twin = zips[-1].with_name("fake-1.2.3-macos-x64-again-compiled.ducky-plugin.zip")
    twin.write_bytes(zips[-1].read_bytes())
    store = rp._script(plugin, "release")
    monkeypatch.setattr(rp, "_script", lambda p, name: store if name == "release" else None)
    with pytest.raises(SystemExit, match="two builds for one platform"):
        rp.publish(plugin, [*zips, twin], category="plugins", changelog="x")
    assert not [n for n, _ in store.CALLS if n == "uds_release"]


def test_github_slug_reads_https_and_ssh_remotes():
    assert rp.github_slug("https://github.com/UEFN-Ducky/uefn-plugin-vim.git") == "UEFN-Ducky/uefn-plugin-vim"
    assert rp.github_slug("git@github.com:UEFN-Ducky/uefn-plugin-vim.git") == "UEFN-Ducky/uefn-plugin-vim"
    assert rp.github_slug("https://x-access-token:t@github.com/o/r") == "o/r"
    assert rp.github_slug("https://gitlab.com/o/r.git") is None
