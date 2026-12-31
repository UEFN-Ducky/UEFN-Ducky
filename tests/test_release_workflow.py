"""store-publish.yml ships macOS: macos-build on both chips, before publish, green without Apple secrets."""
import re
from pathlib import Path

import yaml

WF = Path(__file__).resolve().parents[1] / ".github" / "workflows" / "store-publish.yml"
APPLE = ("MACOS_CERT_P12_B64", "MACOS_CERT_PASSWORD", "APPLE_TEAM_ID", "ASC_KEY_ID", "ASC_ISSUER_ID", "ASC_KEY_P8_B64")


def _doc():
    return yaml.safe_load(WF.read_text(encoding="utf-8"))


def _on(doc):
    return doc.get("on", doc.get(True))  # pyyaml reads a bare `on:` key as True


def test_macos_build_runs_before_publish():
    jobs = _doc()["jobs"]
    assert "macos-build" in jobs["publish"]["needs"]
    # A release's Mac starts only after the big rows' check; the other modes skip that check and
    # still build. What its condition lets by: test_publish_app_workflow.
    assert jobs["macos-build"]["needs"] == ["linux-version", "mac-sandbox-rows"]
    assert "inputs.mode != 'linux-bumps' && contains(inputs.platforms, 'macos')" in jobs["macos-build"]["if"]


def test_both_mac_runners():
    text = _doc()["jobs"]["macos-build"]["strategy"]["matrix"]["include"]
    rows = set(re.findall(r'"runner": "([^"]+)", "arch": "([^"]+)"', text))  # which one runs when: test_publish_app_workflow
    assert rows == {("macos-26", "arm64"), ("macos-15-intel", "x64")}
    assert "large" not in text  # paid runners


def test_green_without_apple_secrets():
    job = _doc()["jobs"]["macos-build"]
    assert set(APPLE) <= set(job["env"])
    text = "\n".join(str(s.get("run", "")) for s in job["steps"])
    # Nothing ever refuses to go on because a secret is missing, and none is echoed.
    assert not re.search(r'-z "\$\{?(' + "|".join(APPLE) + ")", text)
    assert not re.search(r"echo[^\n]*\$\{?(" + "|".join(APPLE) + ")", text)
    sign = next(s for s in job["steps"] if s.get("name", "").startswith("Sign"))
    assert "codesign --force --deep -s -" in sign["run"]
    assert "::notice::unsigned macOS build (no Apple secrets)" in sign["run"]
    notarize = next(s for s in job["steps"] if s.get("name") == "Notarize")
    assert notarize["if"] == "env.MACOS_SIGNED == '1'"
    cleanup = next(s for s in job["steps"] if "keychain" in s.get("name", "").lower() and "Delete" in s["name"])
    assert "always()" in cleanup["if"]


def test_macos_bumps_tap_and_skips_without_token():
    jobs = _doc()["jobs"]
    job = jobs["macos-bumps"]
    # Each bump follows its own system's release.
    assert job["if"].replace("'macos'", "'linux'") == jobs["linux-bumps"]["if"] and job["needs"] == ["publish"]
    assert "contains(inputs.platforms, 'macos')" in job["if"]
    assert job["runs-on"] == "macos-26"
    token, *rest = job["steps"]
    assert '-z "$HOMEBREW_TAP_TOKEN"' in token["run"] and "::warning::" in token["run"] and "SKIP=1" in token["run"]
    assert "exit 1" not in token["run"]
    assert all(s.get("if") == "env.SKIP != '1'" for s in rest)
    run = rest[-1]["run"]
    assert "build/macos/cask_bump.py" in run and "brew audit --cask --online" in run
    assert "UEFN-Ducky/homebrew-tap" in run and 'commit -m "uefn-ducky $VERSION"' in run


def test_upload_download_and_modes():
    doc = _doc()
    job = doc["jobs"]["macos-build"]
    up = next(s for s in job["steps"] if str(s.get("uses", "")).startswith("actions/upload-artifact"))
    assert up["with"]["name"] == "macos-dist-${{ matrix.arch }}" and up["with"]["retention-days"] == 14
    downs = [s["with"] for s in doc["jobs"]["publish"]["steps"] if str(s.get("uses", "")).startswith("actions/download-artifact")]
    assert {"pattern": "macos-dist-*", "path": "dist/macos", "merge-multiple": True} in downs
    assert "macos-packages" in _on(doc)["workflow_dispatch"]["inputs"]["mode"]["options"]
    assert doc["env"]["DUCKY_SANDBOX"] == "1"


def test_iced_x86_pin_per_platform():
    """1.22.0's macOS wheel is arm64-only, so an Intel Mac stays on 1.21.0; nothing else changes."""
    from packaging.requirements import Requirement

    reqs = WF.parents[2] / "requirements.txt"
    pins = [Requirement(line.split("#")[0]) for line in reqs.read_text(encoding="utf-8").splitlines()
            if line.lower().startswith("iced-x86")]

    def pin(sys_platform, machine):
        env = {"sys_platform": sys_platform, "platform_machine": machine}
        return [str(r.specifier) for r in pins if r.marker.evaluate(env)]

    assert pin("darwin", "x86_64") == ["==1.21.0"]
    assert pin("darwin", "arm64") == ["==1.22.0"]
    assert pin("win32", "AMD64") == ["==1.22.0"]
    assert pin("linux", "x86_64") == pin("linux", "aarch64") == ["==1.22.0"]
    assert pin("win32", "ARM64") == []  # no win_arm64 wheel, as before


def test_windows_arm64_takes_only_the_makers_cryptography():
    """No own OpenSSL, source build or cached copy: a pin without a win_arm64 wheel fails the install."""
    install = next(s for s in _doc()["jobs"]["windows-arm64"]["steps"] if s.get("name") == "Python packages")
    assert "pip install --only-binary cryptography -r requirements.txt pyinstaller" in install["run"]
    steps = str(_doc()["jobs"]["windows-arm64"]["steps"]).lower()
    assert not re.search(r"vcpkg|openssl|--no-binary|--find-links|actions/cache", steps)
