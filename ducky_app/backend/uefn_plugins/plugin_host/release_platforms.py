"""Release one compiled desktop Store plugin for Windows x64, Windows arm64, Linux x86_64,
Linux arm64, macOS arm64 and macOS x64: six zips.

The "Release a desktop Store plugin" workflow runs this in the plugin's fresh worktree:

    cd <UEFN-Ducky>/ducky_app && python -m backend.uefn_plugins.release_platforms <plugin> --publish --changelog TEXT

1. The plugin builds in its OWN repo: its ``.github/workflows/release.yml`` (which calls the
   reusable build in UEFN-Ducky/plugin-build) is dispatched once at the plugin's pushed commit.
   It checks the plugin out with that repo's own token, so private plugins need no stored
   token, and builds all six targets natively. This waits for that one run (a failed run fails
   the release; nothing retries) and downloads its six ``plugin-<target>`` artifacts. A run of
   that commit that is still going or passed is used instead of a second one.
   UEFN-Ducky itself never builds a plugin.
2. The two Windows zips are signed with the app's own signature by UEFN-Ducky's
   ``sign-plugin.yml`` (an antivirus takes an unsigned .pyd for an unknown program). When that
   does not work the release goes on with the unsigned ones and says so: the Store's own signed
   record still guards every zip.
3. A plugin with no GitHub remote or no release.yml at that commit gets only the Windows x64
   zip, built on this PC by its own ``scripts/build_zip.build_compiled_zip(release=True)``.
4. Every zip uploads with the plugin's ``scripts/release.upload_with_ticket``, then ONE
   ``uds_release`` names the Windows upload (what old apps install) and lists every build in
   ``artifacts`` (store/plugin_artifacts.py's shape plus its ``uploadId``).

Any failed build raises before anything uploads, and any failed upload before ``uds_release``,
so a release never half-ships.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
import zipfile
from pathlib import Path

from backend.store.plugin_artifacts import artifact_for_build

DUCKY_REPO = Path(__file__).resolve().parents[4]
RELEASE_WORKFLOW = "release.yml"
# Azure signs for this repo's main alone, so the signing job lives there, never in a plugin's repo.
SIGN_REPO = "UEFN-Ducky/UEFN-Ducky"
SIGN_WORKFLOW = "sign-plugin.yml"
# The reusable build's artifact names -> the target in each zip's name.
TARGETS = {"plugin-windows-x64": "windows-x64", "plugin-windows-arm64": "windows-arm64",
           "plugin-linux-x86_64": "linux-x86_64", "plugin-linux-arm64": "linux-arm64",
           "plugin-macos-arm64": "macos-arm64", "plugin-macos-x64": "macos-x64"}


def github_slug(url: str) -> str | None:
    """``owner/name`` of a github.com remote URL (https or ssh), else None."""
    m = re.match(r"^(?:https://(?:[^@/]+@)?github\.com/|git@github\.com:|ssh://git@github\.com/)([\w.-]+/[\w.-]+?)(?:\.git)?/?$", url.strip())
    return m.group(1) if m else None


def _out(cmd: list[str], cwd: Path | None = None) -> str:
    return subprocess.run(cmd, cwd=cwd, check=True, capture_output=True, text=True,
                          encoding="utf-8", errors="replace").stdout.strip()


def _pushed(plugin: Path) -> tuple[str, str] | None:
    """(``owner/name``, HEAD sha) of a plugin with a GitHub remote, else None."""
    try:
        slug = github_slug(_out(["git", "remote", "get-url", "origin"], plugin))
        sha = _out(["git", "rev-parse", "HEAD"], plugin)
    except (subprocess.CalledProcessError, FileNotFoundError):
        return None
    return (slug, sha) if slug else None


def has_release_workflow(slug: str, sha: str) -> bool:
    """The plugin repo has ``.github/workflows/release.yml`` at ``sha``."""
    try:
        _out(["gh", "api", f"repos/{slug}/contents/.github/workflows/{RELEASE_WORKFLOW}?ref={sha}", "-q", ".sha"])
    except subprocess.CalledProcessError:
        return False
    return True


def _runs(slug: str, workflow: str = RELEASE_WORKFLOW) -> list[dict]:
    """A repo's newest runs of ``workflow`` (the plugin's release.yml), newest first."""
    return json.loads(_out(["gh", "run", "list", "-R", slug, "-w", workflow, "-L", "30",
                            "--json", "databaseId,displayTitle,status,conclusion"]) or "[]")


def _started_run(slug: str, title: str, workflow: str = RELEASE_WORKFLOW) -> str:
    """The id of the run just dispatched as ``title``, "" when it never showed up."""
    for _ in range(60):  # a dispatched run takes a few seconds to be listed
        time.sleep(5)
        run_id = next((str(r["databaseId"]) for r in _runs(slug, workflow) if r.get("displayTitle") == title), "")
        if run_id:
            return run_id
    return ""


def _usable_run(slug: str, sha: str) -> str:
    """The newest run of ``sha`` that is still going or passed, else "". GitHub can take longer to
    find a free Mac than the caller's time limit: releasing again goes on with that same build."""
    return next((str(r["databaseId"]) for r in _runs(slug)
                 if str(r.get("displayTitle") or "").startswith(f"release {sha} ")
                 and (r.get("status") != "completed" or r.get("conclusion") == "success")), "")


def _ended(slug: str, run_id: str) -> str:
    """How a run ended (success, failure, cancelled), "" while it goes on or GitHub can't be asked."""
    try:
        run = json.loads(_out(["gh", "run", "view", run_id, "-R", slug, "--json", "status,conclusion"]))
    except (subprocess.CalledProcessError, ValueError):
        return ""
    return str(run.get("conclusion") or "failure") if run.get("status") == "completed" else ""


def github_run(slug: str, sha: str) -> str:
    """The run id of the plugin repo's passed release.yml run at ``sha``: the one already there,
    or one dispatched ONCE here, waited for."""
    run_id = _usable_run(slug, sha)
    if run_id:
        print(f"using the GitHub build of {slug} @ {sha[:12]} already there: run {run_id}")
    else:
        request = f"{uuid.uuid4().hex[:12]}"
        title = f"release {sha} {request}"
        print(f"building all six targets on GitHub ({slug} {RELEASE_WORKFLOW} @ {sha[:12]})")
        _out(["gh", "workflow", "run", RELEASE_WORKFLOW, "-R", slug, "-f", f"ref={sha}", "-f", f"request={request}"])
        run_id = _started_run(slug, title)
        if not run_id:
            raise SystemExit(f"the {slug} {RELEASE_WORKFLOW} run for {request} never showed up")
    # The watch also ends on one answer GitHub did not give: only the run itself says it failed.
    # The caller's own time limit ends a wait for a Mac that never comes.
    while subprocess.run(["gh", "run", "watch", run_id, "-R", slug, "--exit-status", "--interval", "30"]).returncode:
        ended = _ended(slug, run_id)
        if ended == "success":
            break
        if ended:
            raise SystemExit(f"build failed: https://github.com/{slug}/actions/runs/{run_id} (is the commit pushed?)")
        print("the watch broke off, the build goes on: watching again")
        time.sleep(30)
    return run_id


def github_download(slug: str, run_id: str, artifact: str, target: str, hold: Path) -> Path:
    """The one ``*-<target>-compiled`` zip of ``artifact`` from run ``run_id``, moved into ``hold``."""
    got = Path(tempfile.mkdtemp(prefix=f"ducky-{target}-"))
    _out(["gh", "run", "download", run_id, "-R", slug, "-n", artifact, "-D", str(got)])
    found = sorted(got.glob(f"*-{target}-compiled.ducky-plugin.zip"))
    if len(found) != 1:
        raise SystemExit(f"{target}: expected one zip from run {run_id}, got {[p.name for p in found]}")
    return Path(shutil.move(str(found[0]), str(hold / found[0].name)))


def _sign(slug: str, run_id: str) -> dict[str, Path]:
    """The signed Windows zips of the plugin's run ``run_id``, by name. Raises when they don't come."""
    request = uuid.uuid4().hex[:12]
    _out(["gh", "workflow", "run", SIGN_WORKFLOW, "-R", SIGN_REPO, "-f", f"repository={slug}", "-f", f"run_id={run_id}",
          "-f", "artifacts=plugin-windows-*", "-f", f"request={request}"])
    signing = _started_run(SIGN_REPO, f"sign-plugin {slug} {run_id} {request}", SIGN_WORKFLOW)
    if not signing:
        raise RuntimeError("its run never showed up")
    if subprocess.run(["gh", "run", "watch", signing, "-R", SIGN_REPO, "--exit-status", "--interval", "30"]).returncode:
        raise RuntimeError(f"https://github.com/{SIGN_REPO}/actions/runs/{signing} failed")
    got = Path(tempfile.mkdtemp(prefix="ducky-signed-"))
    _out(["gh", "run", "download", signing, "-R", SIGN_REPO, "-n", "signed-plugin-zips", "-D", str(got)])
    return {p.name: p for p in got.glob("*.ducky-plugin.zip")}


def signed_windows(slug: str, run_id: str, zips: list[Path]) -> list[Path]:
    """``zips`` with the Windows ones replaced by their signed copies; all or none of them."""
    windows = [z for z in zips if "-windows-" in z.name]
    try:
        signed = _sign(slug, run_id)
        missing = [z.name for z in windows if z.name not in signed]
        if missing:
            raise RuntimeError(f"it gave back no {', '.join(missing)}")
    except (RuntimeError, OSError, subprocess.CalledProcessError) as exc:
        print(f"WARNING: the Windows builds go out unsigned, {SIGN_WORKFLOW} did not work: {exc}")
        return zips
    for z in windows:
        shutil.move(str(signed[z.name]), str(z))
    print(f"signed {len(windows)} Windows build(s)")
    return zips


def _script(plugin: Path, name: str):
    """The plugin's own ``scripts/<name>.py`` (its build and Store code, never a copy)."""
    path = plugin / "scripts" / f"{name}.py"
    if not path.is_file():
        raise SystemExit(f"{plugin.name}: no scripts/{name}.py")
    sys.path.insert(0, str(path.parent))
    spec = importlib.util.spec_from_file_location(f"plugin_{name}_{abs(hash(str(plugin)))}", path)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


def _zip_manifest(path: Path) -> dict:
    with zipfile.ZipFile(path) as zf:
        return json.loads(zf.read("plugin.json").decode("utf-8"))


def build(plugin: Path) -> list[Path]:
    """The six zips from the plugin repo's own release.yml run; only the Windows x64 zip built
    here for a plugin with no GitHub remote or no release.yml. Each lands in a temp folder."""
    hold = Path(tempfile.mkdtemp(prefix=f"ducky-release-{plugin.name}-"))
    pushed = _pushed(plugin)
    if pushed and has_release_workflow(*pushed):
        slug, sha = pushed
        run_id = github_run(slug, sha)
        return signed_windows(slug, run_id, [github_download(slug, run_id, artifact, target, hold) for artifact, target in TARGETS.items()])
    why = "no GitHub remote" if not pushed else f"no .github/workflows/{RELEASE_WORKFLOW} in {pushed[0]}"
    print(f"WARNING: {plugin.name} has {why}: building Windows x64 only, on this PC")
    # This kit, for a plugin whose build_zip looks only next to its own checkout.
    os.environ.setdefault("DUCKY_REPO", str(DUCKY_REPO))
    win = Path(_script(plugin, "build_zip").build_compiled_zip(release=True))
    return [Path(shutil.move(str(win), str(hold / win.name.replace(
        "-compiled.ducky-plugin.zip", "-windows-x64-compiled.ducky-plugin.zip"))))]


def _upload(rel, base: str, key: str, path: Path, tries: int = 3) -> str:
    """The Store's storage sometimes resets a PUT mid-upload (WinError 10054): each try takes a
    fresh ticket, so a dropped connection costs a retry, not the release."""
    for n in range(1, tries + 1):
        try:
            return rel.upload_with_ticket(base, key, path)
        except SystemExit as exc:
            if n == tries:
                raise
            print(f"  try {n} of {tries} failed ({exc}); retrying")
            time.sleep(5 * n)


def publish(plugin: Path, zips: list[Path], *, category: str, changelog: str) -> dict:
    rel = _script(plugin, "release")
    rel._load_dotenv()
    base = os.environ.get("DUCKYOS_BASE_URL") or os.environ.get("DUCKYOS_MARKETPLACE_URL") or "https://uefnducky.org"
    key = os.environ.get("DUCKYOS_API_KEY") or os.environ.get("DUCKYOS_MARKETPLACE_API_KEY") or ""
    if not key:
        raise SystemExit("Set DUCKYOS_API_KEY (staff key with mcp_remote scopes) to publish")
    manifest = json.loads((plugin / "plugin.json").read_text(encoding="utf-8"))
    pid = str(manifest.get("id") or "").strip()
    artifacts = []
    for path in zips:
        data = path.read_bytes()
        art = artifact_for_build(pid, _zip_manifest(path), hashlib.sha256(data).hexdigest(), len(data))
        print(f"uploading {path.name} ({art['os']}-{art['arch']}, {len(data)} bytes)")
        artifacts.append({**art, "uploadId": _upload(rel, base, key, path)})
    if len({(a["os"], a["arch"]) for a in artifacts}) != len(artifacts):
        raise SystemExit(f"two builds for one platform: {[(a['os'], a['arch']) for a in artifacts]}")
    win = next((a for a in artifacts if a["os"] == "windows" and a["arch"] == "x86_64"), None)
    if win is None:
        raise SystemExit("no Windows x64 build: old apps would have nothing to install")
    rel.mcp_call(base, key, "uds_ensure_category", {"name": category, "slug": category})
    args: dict = {"uploadId": win["uploadId"], "category": category, "changelog": changelog,
                  "publish": True, "artifacts": artifacts}
    for field, src in (("name", "label"), ("description", "description")):
        if str(manifest.get(src) or "").strip():
            args[field] = str(manifest[src]).strip()
    result = rel.mcp_call(base, key, "uds_release", args)
    print(json.dumps(result, indent=2))
    if result.get("ok") is False or result.get("error") or str(result.get("text") or "").startswith("tool error"):
        raise SystemExit(result.get("error") or result.get("text") or "release failed")
    # "ok" is not proof (a Store tool error comes back as ok text): the public catalog must serve it.
    want = str(manifest.get("version") or "")
    catalog = rel.mcp_call(base, key, "uds_public_catalog", {"search": pid})
    live = next((i for i in catalog.get("items") or [] if i.get("slug") == pid), None)
    if live is None:  # ponytail: a private plugin is not in the public catalog, so it can't be checked here
        print(f"WARNING: {pid} is not in the public catalog (private?): its version was not checked")
    elif str(live.get("latest_version") or "") != want:
        raise SystemExit(f"the Store still serves {pid} {live.get('latest_version')!r}, not {want!r}: {result}")
    # The workflow's last message quotes this line: the version that went live.
    print(f"LIVE: {pid} {want} ({len(artifacts)} platforms)")
    return result


def main(argv: list[str] | None = None) -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("plugin", type=Path, help="the plugin repo (its plugin.json and scripts/)")
    ap.add_argument("--publish", action="store_true", help="upload all builds and publish them")
    ap.add_argument("--changelog", default="")
    ap.add_argument("--category", default=os.environ.get("UDS_CATEGORY") or "plugins")
    args = ap.parse_args(argv)
    plugin = args.plugin.resolve()
    if args.publish:
        _script(plugin, "commit_before_store").commit_and_push_before_publish(plugin, args.changelog)
    zips = build(plugin)
    for z in zips:
        print(f"built {z.name}")
    if args.publish:
        publish(plugin, zips, category=args.category, changelog=args.changelog)


if __name__ == "__main__":
    main()
