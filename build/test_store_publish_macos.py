"""The release checks every Mac file's version, and no Mac CI run counts as a real Mac user."""
from pathlib import Path

import pytest
import yaml

WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"


def _load(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


def test_every_file_is_checked_once_it_is_there_and_before_the_upload():
    """What it refuses (a missing kind, another version or chip): test_publish_app_platforms.py."""
    steps = _load("store-publish.yml")["jobs"]["publish"]["steps"]
    names = [s.get("name") for s in steps]
    check = names.index("Every file of this release is here, at this version")
    assert '--check-files --platform "$PLATFORMS"' in steps[check]["run"] and "if" not in steps[check]
    downloads = [i for i, s in enumerate(steps) if s.get("uses", "").startswith("actions/download-artifact")]
    assert max(downloads) < names.index("This checkout is the release version") < check < names.index("Upload to the Store")


def test_mac_update_zip_has_the_store_release_pack_name():
    """The Store scans only uefn-ducky-update-*.zip as a release pack (1.2.531's .app.zip was blocked)."""
    for name in ("store-publish.yml", "macos-install-check.yml"):
        text = (WORKFLOWS / name).read_text(encoding="utf-8")
        assert ".app.zip" not in text, name
        assert "uefn-ducky-update-" in text and "-macos-" in text, name


def test_install_check_jobs_on_both_chips():
    doc = _load("macos-install-check.yml")
    assert set(doc["jobs"]) == {"install", "update", "rollback"}
    for job in doc["jobs"].values():
        rows = job["strategy"]["matrix"]["include"]
        assert {(r["runner"], r["arch"]) for r in rows} == {("macos-26", "arm64"), ("macos-15-intel", "x64")}
    inputs = doc.get("on", doc.get(True))["workflow_dispatch"]["inputs"]
    assert inputs["job"]["options"] == ["install", "update", "rollback", "all"]
    assert inputs["channel"]["options"] == ["stable", "beta"]


def test_no_mac_app_ships_without_opening_its_window():
    """1.2.534 to 1.2.556 passed --runtime-smoke and opened no window: each build starts it plainly."""
    for name, job in (("store-publish.yml", "macos-build"), ("macos-app.yml", "build"), ("macos-install-check.yml", "install")):
        runs = [str(s.get("run", "")) for s in _load(name)["jobs"][job]["steps"]]
        assert any("build/macos/starts.sh" in run for run in runs), name
    steps = [s.get("name") for s in _load("store-publish.yml")["jobs"]["macos-build"]["steps"]]
    assert steps.index("Opens its window (a plain start)") < steps.index("DMG + update zip")


def test_look_never_sends_usage():
    doc = _load("macos-look.yml")
    inputs = doc.get("on", doc.get(True))["workflow_dispatch"]["inputs"]
    assert "mode" not in inputs
    run = next(s for s in doc["jobs"]["look"]["steps"] if s.get("name") == "Start, wait and screenshot")["run"]
    assert "unset DUCKY_SANDBOX" not in run and "run_app look" in run
    upload = next(s for s in doc["jobs"]["look"]["steps"] if str(s.get("uses", "")).startswith("actions/upload-artifact"))
    assert upload["if"] == "${{ always() }}" and upload["with"]["name"] == "macos-look-${{ inputs.arch }}"


@pytest.mark.parametrize("name", ["macos-look.yml", "macos-app.yml", "macos-install-check.yml", "macos-tests.yml",
                                  "macos-plugins-smoke.yml"])
def test_mac_ci_is_a_test_copy(name):
    assert _load(name)["env"]["DUCKY_SANDBOX"] == "1"
