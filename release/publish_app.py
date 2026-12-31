#!/usr/bin/env python3
"""Publish UEFN-Ducky Setup.exe to the UEFN Ducky Store (https://uefnducky.org).

Default flow (always bumps):
  0. Sync __version__ up to the live Store version if Store is ahead
  1. Build release EXE (build_exes.py bumps patch once) + Inno Setup
     (custom Ducky host only when Authenticode is configured — unsigned host
     embeds+extracts an EXE and Defender treats it as a dropper). Signing
     (release/sign_windows.py, DUCKY_SIGN_PROVIDER in the .env) covers the app
     EXEs, every other unsigned .exe/.dll/.pyd of the one-dir build, the Inno
     engine + its uninstaller and the Ducky Setup host.
  2. Direct-to-S3: ticket → PUT Setup.exe → complete → poll job
     (falls back to multipart POST /api/v1/files/app-release if ticket API missing)
  3. MCP uds_app_release on that same site   (latest-only version + url + sha256)

Env:
  DUCKYOS_BASE_URL   the UEFN Ducky Store site (default https://uefnducky.org)
  DUCKYOS_API_KEY    staff key for that site (mcp_remote.plugins + files.write)

If DUCKYOS_API_KEY is unset, the key is read from ~/.cursor/mcp.json
(mcpServers.uefn-duckyos-site Authorization Bearer) or a .env file
(./.env, the main checkout's .env when run from a worktree, or ~/.duckyos/.env).

Usage:
  py release/publish_app.py
  py release/publish_app.py --notes "Bug fixes"
  py release/publish_app.py --set-version 1.1.0   # minor/major (patch bump cannot cross)
  py release/publish_app.py --require-sign   # refuse unsigned (Chrome/SmartScreen)
  py release/publish_app.py --no-bump --exe dist/UEFN-Ducky-Setup-1.0.450.exe
  py release/publish_app.py --phase test      # the same release in steps (a workflow):
  py release/publish_app.py --phase build     #   test and build may run side by side (in two
  py release/publish_app.py --phase upload    #   worktrees); upload refuses unless both passed
                                              #   on this same commit

A release (the app's "UEFN Ducky Release" workflow, and the GitHub Actions
store-publish.yml) runs exactly RELEASE_STEPS below, signing included.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import http.client
import time
import urllib.error
import urllib.request
from pathlib import Path
from urllib.parse import urljoin, urlparse

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_BASE = "https://uefnducky.org"
# The one release command line, step by step. Local releases and
# .github/workflows/store-publish.yml both run these (CI may add --set-version
# to the build step and --notes to the upload step).
RELEASE_STEPS = ("--phase test", "--phase build", "--phase upload --notes-from-git")
INIT_PY = ROOT / "ducky_app" / "frontend" / "__init__.py"
_VERSION_RE = re.compile(r"(?m)^(__version__\s*=\s*[\"'])([^\"']+)([\"'])")

_MCP_JSON = Path.home() / ".cursor" / "mcp.json"
_BEARER_RE = re.compile(r"^\s*[Bb]earer\s+(.+)$")
_ALLOWED_HOSTS = frozenset(
    {
        "uefnducky.org",
        "www.uefnducky.org",
        "uefn-ducky.duckyos.org",  # legacy platform subdomain
        "localhost",
        "127.0.0.1",
    }
)


# ---------------------------------------------------------------------------
# Credentials + host guard
# ---------------------------------------------------------------------------


def _is_uefn_ducky_host(host: str) -> bool:
    if host in _ALLOWED_HOSTS:
        return True
    return host.endswith(".uefnducky.org") or "uefn-ducky" in host


def assert_uefn_ducky_store_base(base: str | None = None) -> str:
    """Refuse apex Marketplace / wrong hosts — releases are the Store site only."""
    base = (base or "").strip().rstrip("/") or DEFAULT_BASE
    host = (urlparse(base).hostname or "").lower()
    if host in ("duckyos.org", "www.duckyos.org"):
        raise SystemExit(
            f"Refusing {base!r} — that is the DuckyOS Marketplace host.\n"
            f"Desktop Setup publishes only to the UEFN Ducky Store ({DEFAULT_BASE})."
        )
    if "marketplace" in host:
        raise SystemExit(f"Refusing marketplace host {base!r} — use {DEFAULT_BASE}")
    if host and not _is_uefn_ducky_host(host):
        raise SystemExit(
            f"Refusing {base!r} — expected an UEFN Ducky site host "
            f"(e.g. uefnducky.org), not Marketplace."
        )
    return base


def _bearer_from_mcp_json() -> str:
    if not _MCP_JSON.is_file():
        return ""
    try:
        data = json.loads(_MCP_JSON.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return ""
    servers = data.get("mcpServers") or {}
    for name in ("uefn-duckyos-site", "uefn-duckyos", "uefn-ducky"):
        entry = servers.get(name)
        if not isinstance(entry, dict):
            continue
        headers = entry.get("headers") or {}
        auth = str(headers.get("Authorization") or headers.get("authorization") or "")
        m = _BEARER_RE.match(auth)
        if m:
            return m.group(1).strip()
        env = entry.get("env") or {}
        key = str(env.get("DUCKYOS_API_KEY") or "").strip()
        if key:
            return key
    return ""


def _load_dotenv() -> None:
    # Same files as sign_windows.py, minus DuckyOS/.env (its DUCKYOS_* keys
    # belong to other sites, not the Store this uploads to).
    from sign_windows import SIGNING_KEYS, dotenv_paths, load_dotenv

    load_dotenv(dotenv_paths(ROOT, duckyos=False))
    # The signing keys come from every file sign_windows.py reads, so the
    # custom-host choice below matches what actually gets signed.
    load_dotenv(dotenv_paths(ROOT), keys=SIGNING_KEYS)


def _signing_on() -> bool:
    from sign_windows import signing_configured

    return signing_configured()


def _load_signing():
    """The app's signing module, loaded by path (it imports only the standard library)."""
    import importlib.util

    path = ROOT / "ducky_app" / "backend" / "uefn_plugins" / "signing.py"
    spec = importlib.util.spec_from_file_location("_ducky_store_signing", path)
    if spec is None or spec.loader is None:
        raise SystemExit(f"Refusing to release: cannot read {path}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def preflight_store_signing_key() -> str:
    """Before the tests and the version bump: fetch the Store's version-signing public key
    and build it into this release (unified.spec ships it). No Store, no key → no release:
    an app without it would install Store plugins unverified."""
    _load_dotenv()
    base = assert_uefn_ducky_store_base(os.environ.get("DUCKYOS_BASE_URL") or DEFAULT_BASE)
    mod = _load_signing()
    try:
        key = mod.fetch_store_public_key(base, user_agent=f"UEFN-Ducky/{read_version()}")
        path = mod.write_built_in_key(key, source=base)
    except mod.SigningKeyError as exc:
        raise SystemExit(f"Refusing to release: {exc}") from exc
    print(f"=== Store signing key: {key[:10]}… from {base} → {path.relative_to(ROOT).as_posix()} ===")
    return key


def refuse_unsigned_stable(built: dict, channel: str, *, allow_unsigned: bool) -> None:
    """Every client installs a stable release: it ships signed unless someone said otherwise."""
    if channel == "stable" and built.get("signed") != "yes" and not allow_unsigned:
        raise SystemExit(
            "Refusing a stable upload: the build step was not signed (its signing setup was off or "
            "expired). Fix signing (py release/sign_windows.py --check) and build again, or pass "
            "--allow-unsigned to ship it unsigned on purpose."
        )


# The Windows chips each release carries. Only Windows builds have Authenticode-signed program
# files: Linux and macOS sign their packages their own way (sign_linux.py, sign_macos.py).
_WINDOWS_CHIPS = {"all": ("x64", "arm64"), "windows-x64": ("x64",), "windows-arm64": ("arm64",)}


def unsigned_build_files(version: str, *, platform: str = "all", dist: Path | None = None,
                         find=None) -> list[str] | None:
    """The program files (.exe, .dll, .pyd) of the finished build that Windows does not accept
    as signed, as paths under dist/: the one-dir build and the Setup of each Windows chip the
    release carries. None when there is nothing to count: a Linux or macOS release, or a PC
    that is not Windows (Get-AuthenticodeSignature is Windows only)."""
    chips = _WINDOWS_CHIPS.get(platform)
    if not chips or not _on_windows():
        return None
    dist = ROOT / "dist" if dist is None else dist
    if find is None:
        from sign_windows import unsigned_program_files as find
    places: list[Path] = []
    if "x64" in chips:
        places += [dist / f"UEFN-Ducky-{version}", dist / f"UEFN-Ducky-Setup-{version}.exe"]
    if "arm64" in chips:
        places += [dist / "arm64" / f"UEFN-Ducky-{version}", dist / f"UEFN-Ducky-Setup-{version}-arm64.exe"]
    found = find([p for p in places if p.exists()])
    return [p.relative_to(dist).as_posix() for p in found]


def release_tag_name(version: str, platform: str) -> str:
    """The tag a release puts on its commit: its own platform and chip, the names of
    REQUIRED_ASSETS, so six releases of one version never share a tag. ``all`` (one release
    for everyone, packed on a Windows PC) keeps the name it always had."""
    return f"v{version}-{'windows' if platform == 'all' else platform}"


def refuse_unsigned_files(built: dict, channel: str, *, allow_unsigned: bool) -> None:
    """1.2.544 went out unsigned and nobody noticed: a stable upload stops while any program file
    the build step counted (its ``unsigned`` record) is unsigned, and names them. Beta warns."""
    stop = channel == "stable" and not allow_unsigned
    raw = built.get("unsigned")
    try:
        names = None if raw is None else [str(n) for n in json.loads(str(raw))]
    except (ValueError, TypeError):
        names = None
    if names is None:
        # Only a record from before this check: the build step of this same commit counts them.
        print("WARNING: the build step did not count its unsigned program files (built before this check?)")
        return
    if not names:
        print("=== every program file of the build is signed ===")
        return
    listing = "\n  - ".join(names)
    if stop:
        raise SystemExit(
            f"Refusing a stable upload: {len(names)} program file(s) of the build are not signed:\n  - {listing}\n"
            "Fix signing (py release/sign_windows.py --check) and build again, or pass --allow-unsigned "
            "to ship them unsigned on purpose."
        )
    print(f"WARNING: {len(names)} program file(s) of the build are not signed ({channel} upload goes ahead):\n  - {listing}")


def preflight_signing(*, require: bool) -> None:
    """Before the tests and the version bump: a signing setup that would fail
    (or is missing under --require-sign) should not cost a whole build to find out."""
    _load_dotenv()
    if not _signing_on():
        if require:
            raise SystemExit(
                "--require-sign: no code-signing certificate configured. Set DUCKY_SIGN_PROVIDER=azure "
                "and the AZURE_TRUSTED_SIGNING_* keys (or DUCKY_WINDOWS_PFX) in the main checkout's .env."
            )
        print("=== signing: off (unsigned release ships the plain Inno Setup) ===")
        return
    from sign_windows import check

    print("=== Code signing check ===")
    missing = check()
    if missing:
        raise SystemExit(
            "Refusing to release: signing is turned on but not ready:\n  - "
            + "\n  - ".join(missing)
            + "\nFix these (py release/sign_windows.py --check), or turn signing off."
        )


def ensure_store_env(require_key: bool = True) -> tuple[str, str]:
    """Ensure DUCKYOS_BASE_URL + DUCKYOS_API_KEY are set; return (base, key). The build step
    only reads the public Store version, so it passes ``require_key=False``."""
    if not (os.environ.get("DUCKYOS_API_KEY") or "").strip():
        key = _bearer_from_mcp_json()
        if key:
            os.environ["DUCKYOS_API_KEY"] = key
    base = assert_uefn_ducky_store_base(os.environ.get("DUCKYOS_BASE_URL") or DEFAULT_BASE)
    os.environ["DUCKYOS_BASE_URL"] = base
    key = (os.environ.get("DUCKYOS_API_KEY") or "").strip()
    if not key and require_key:
        raise SystemExit(
            "Missing DUCKYOS_API_KEY.\n"
            "Set it in the environment, or add Bearer auth on mcpServers.uefn-duckyos-site "
            f"in {_MCP_JSON}."
        )
    return base, key


# ---------------------------------------------------------------------------
# Version helpers
# ---------------------------------------------------------------------------


def parse_version_tuple(version: str) -> tuple[int, int, int]:
    base = (version or "").strip().partition("+")[0]
    parts = base.split(".")
    if len(parts) != 3:
        raise ValueError(f"expected MAJOR.MINOR.PATCH, got {version!r}")
    return int(parts[0]), int(parts[1]), int(parts[2])


def read_version() -> str:
    m = _VERSION_RE.search(INIT_PY.read_text(encoding="utf-8"))
    if not m:
        raise SystemExit(f"Could not parse __version__ from {INIT_PY}")
    return m.group(2)


def first_sentences(subjects: list[str], limit: int = 700) -> str:
    """Release notes from commit subjects (oldest first): the first sentence of each, the
    newest kept when they don't all fit in ``limit`` chars, read oldest first."""
    picked: list[str] = []
    size = 0
    for subject in reversed(subjects):
        first = re.split(r"(?<=[.!?])\s", subject.strip(), maxsplit=1)[0]
        if not first:
            continue
        if not first.endswith((".", "!", "?")):
            first += "."
        if first in picked:
            continue
        if picked and size + 1 + len(first) > limit:
            break
        picked.append(first)
        size += len(first) + 1
    return " ".join(reversed(picked))


def commit_subjects_since_release() -> list[str]:
    """Subjects of the commits after the last version bump, oldest first."""
    def git(*args: str) -> str:
        return subprocess.run(["git", *args], cwd=str(ROOT), capture_output=True, text=True, check=True).stdout

    last = git("log", "-1", "--format=%H", "--", INIT_PY.relative_to(ROOT).as_posix()).strip()
    return public_subjects(git("log", "--reverse", "--no-merges", "--format=%s", f"{last}..HEAD" if last else "-20").splitlines())


# Internal team-sync engine work is never described in release notes.
_PRIVATE_SUBJECT = re.compile(r"team[ _-]?engine|sync[ -]engine", re.IGNORECASE)
# Nor is anything a commit marks as internal, or the app's own counting: a subject that
# opens "Internal: …" or "Usage: …" stays out (1.2.497's notes told people "a new PC's
# first open is sent right away"). How the release itself is made ("Release: …", "GitHub
# release: …") is no news to the people updating either.
_INTERNAL_SUBJECT = re.compile(r"^\s*(internal|usage|usage stats|analytics|release|github release)\s*:", re.IGNORECASE)


def public_subjects(subjects: list[str]) -> list[str]:
    """The subjects release notes may show: internal work left out, each once."""
    out: list[str] = []
    for s in subjects:
        if s.strip() and not _PRIVATE_SUBJECT.search(s) and not _INTERNAL_SUBJECT.search(s) and s not in out:
            out.append(s)
    return out


def notes_from_git() -> str:
    """What changed since the last release: the commits after the last version bump."""
    return first_sentences(commit_subjects_since_release())


# The app's What's new window lists at most this many one-line changes per version
# (the Store refuses more, or longer lines).
MAX_NOTE_ITEMS = 5
MAX_NOTE_ITEM_CHARS = 70
_NOTE_KINDS = ("new", "improved", "fix")
_FIX_WORDS = re.compile(r"\b(no longer|fixed|fixes|again|works now|now works)\b", re.IGNORECASE)
_NEW_WORDS = re.compile(r"^(new\b|now you can\b|you can now\b|adds?\b)|\bnew\b", re.IGNORECASE)


# Commits about the release itself or its tests are not changes anyone using Ducky sees.
_INTERNAL_NOTE = re.compile(r"^(release desktop\b|fix release tests\b|split:)|\btests?\b", re.IGNORECASE)


def note_item(subject: str) -> dict[str, str] | None:
    """One short change from a commit subject: the first sentence up to its first
    colon, semicolon or ", so", without the closing full stop. A short topic label
    ("Bridge: …", "API keys: …") gives the sentence after it, never the label alone
    (1.2.492's What's new listed just "Bridge", "API keys", "perf")."""
    first = re.split(r"(?<=[.!?])\s", subject.strip(), maxsplit=1)[0]
    label, colon, rest = first.partition(": ")
    if colon and len(label.split()) <= 4:
        if _INTERNAL_NOTE.search(label):
            return None
        first = rest
    elif _INTERNAL_NOTE.search(first):
        return None
    text = re.split(r"[:;]\s|,\s+so\s|\s+—\s|\s+\(", first, maxsplit=1)[0].strip().rstrip(".")
    if not text:
        return None
    text = text[0].upper() + text[1:]
    kind = "fix" if _FIX_WORDS.search(text) else "new" if _NEW_WORDS.search(text) else "improved"
    return {"kind": kind, "text": text}


def short_note_items(subjects: list[str]) -> tuple[list[dict[str, str]], list[str]]:
    """``(items, left_out)``: the newest commits' short changes that fit the What's new
    window (oldest first), and the drafts too long or past the limit."""
    drafts: list[dict[str, str]] = []
    for subject in subjects:
        item = note_item(subject)
        if item and all(d["text"] != item["text"] for d in drafts):
            drafts.append(item)
    kept: list[dict[str, str]] = []
    left_out: list[str] = []
    for item in reversed(drafts):
        if len(item["text"]) <= MAX_NOTE_ITEM_CHARS and len(kept) < MAX_NOTE_ITEMS:
            kept.append(item)
        else:
            left_out.append(item["text"])
    return list(reversed(kept)), list(reversed(left_out))


def load_note_items(path: Path) -> list[dict[str, str]]:
    """Hand-written short changes: a JSON list of ``{"kind", "text"}`` under the window's limits."""
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise SystemExit(f"--notes-file {path}: {exc}") from exc
    return check_note_items(raw, "--notes-file")


def check_note_items(raw: object, where: str) -> list[dict[str, str]]:
    """The short changes the What's new window takes, or a refusal that names ``where``."""
    if not isinstance(raw, list) or not 1 <= len(raw) <= MAX_NOTE_ITEMS:
        raise SystemExit(f"{where}: a list of 1 to {MAX_NOTE_ITEMS} changes")
    items: list[dict[str, str]] = []
    for row in raw:
        kind = str(row.get("kind") or "").strip() if isinstance(row, dict) else ""
        text = str(row.get("text") or "").strip() if isinstance(row, dict) else ""
        if kind not in _NOTE_KINDS:
            raise SystemExit(f"{where}: kind must be one of {', '.join(_NOTE_KINDS)}")
        if not text or "\n" in text or len(text) > MAX_NOTE_ITEM_CHARS:
            raise SystemExit(f"{where}: \"{text}\" must be one line of at most {MAX_NOTE_ITEM_CHARS} characters")
        items.append({"kind": kind, "text": text})
    return items


# Notes someone wrote for one release:
#   {"version": "1.2.499", "notes": "One line for the toast.", "items": [{"kind": "fix", "text": "…"}]}
# The release workflow's upload step takes no notes (it runs --notes-from-git), so its drafts
# from commit subjects went live unread. A release that drafts its notes uses this file
# instead when its version is the one being published; a file for any other version is
# ignored, so one left behind never labels a later release.
WRITTEN_NOTES = Path.home() / ".duckyos" / "release_notes.json"


def written_notes(version: str, path: Path | None = None) -> tuple[str, list[dict[str, str]]] | None:
    """``(notes, items)`` written for exactly ``version``, or None to keep the drafts."""
    path = path or WRITTEN_NOTES
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(raw, dict) or str(raw.get("version") or "").strip() != version:
        return None
    notes = str(raw.get("notes") or "").strip()
    if not notes or "\n" in notes:
        raise SystemExit(f"{path}: \"notes\" must be one line of text")
    return notes, check_note_items(raw.get("items"), str(path))


def write_version(version: str) -> None:
    text = INIT_PY.read_text(encoding="utf-8")
    m = _VERSION_RE.search(text)
    if not m:
        raise SystemExit(f"Could not parse __version__ from {INIT_PY}")
    INIT_PY.write_text(text[: m.start(2)] + version + text[m.end(2) :], encoding="utf-8")


def _store_feed(base: str, name: str = "") -> dict | None:
    """Public collect/app-version — no API key required. ``name``: one build's own release
    (``linux-arm64``), or what an app that says only its system hears of (``linux``: the newest
    version both chips have)."""
    url = base.rstrip("/") + "/api/v1/plugins/uefn-ducky-store/collect/app-version"
    os_name, _, arch = name.partition("-")
    req = urllib.request.Request(
        url,
        data=json.dumps({key: value for key, value in (("os", os_name), ("arch", arch)) if value}).encode(),
        headers={
            "Accept": "application/json",
            "Content-Type": "application/json",
            "Origin": base.rstrip("/"),
            "User-Agent": "UEFN-Ducky-PublishApp/1.0",
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            envelope = json.loads(resp.read().decode("utf-8"))
    except (OSError, urllib.error.URLError, ValueError) as exc:
        print(f"  warn: could not read store version ({exc})")
        return None
    if not isinstance(envelope, dict):
        return None
    # Host wraps plugin {handled,payload}; may nest again — prefer innermost currentVersion.
    payload: object = envelope
    best: dict | None = None
    for _ in range(4):
        if not isinstance(payload, dict):
            break
        if payload.get("currentVersion") or payload.get("version"):
            best = payload
        nested = payload.get("payload")
        if not isinstance(nested, dict):
            break
        payload = nested
    if best is None and isinstance(payload, dict):
        best = payload
    return best or None


def fetch_store_version(base: str, name: str = "windows-x64") -> str | None:
    """The version ``name``'s apps see. Every system and chip ships on its own."""
    feed = _store_feed(base, name) or {}
    return str(feed.get("currentVersion") or feed.get("version") or "").strip() or None


def newest_store_version(base: str) -> str | None:
    """The newest version any system or chip has: the next release of any of them goes past it, so
    one version number is never two different builds."""
    feed = _store_feed(base) or {}
    live = [version for key in ("platforms", "chips") if isinstance(feed.get(key), dict) for version in feed[key].values()]
    newest = None
    for raw in (feed.get("currentVersion") or feed.get("version"), *live):
        with contextlib.suppress(ValueError):
            if raw and (newest is None or parse_version_tuple(str(raw)) > parse_version_tuple(newest)):
                newest = str(raw).strip()
    return newest


def sync_local_at_least_store(base: str) -> None:
    """If Store is ahead of local __version__, jump local up to Store before build bump."""
    store = newest_store_version(base)
    if not store:
        print("  store version: (unknown)")
        return
    local = read_version()
    print(f"  store version: {store}  local: {local}")
    try:
        if parse_version_tuple(store) > parse_version_tuple(local):
            write_version(store)
            print(f"  synced __version__ {local} → {store} (Store was ahead)")
    except ValueError as exc:
        print(f"  warn: skip store sync ({exc})")


# ---------------------------------------------------------------------------
# Build + sign
# ---------------------------------------------------------------------------


def build_setup(*, require_sign: bool = False, bump: bool = True) -> str:
    """Build (bumping patch unless ``bump`` is off) into dist/UEFN-Ducky-Setup-<v>.exe."""
    print(f"=== Build release EXE ({'bumps patch' if bump else 'no bump'}) ===")
    cmd = [sys.executable, str(ROOT / "build" / "build_exes.py")]
    if not bump:
        cmd.append("--no-bump")
    # Below normal (idle with UEFN open), inherited by the cargo and npm it starts: the release
    # tests run beside this build on every core, and they and UEFN keep the CPU first.
    flags = _BELOW_NORMAL_PRIORITY_CLASS
    if uefn_open():
        print("UEFN is open: the EXE build runs at idle priority")
        flags = _IDLE_PRIORITY_CLASS
    with timed("build_exes (panel + PyInstaller)"):
        subprocess.run(cmd, check=True, cwd=str(ROOT), creationflags=flags)
    version = read_version()
    # UEFN Ducky's own uninstaller (the Setup host under its uninstall name) goes into the
    # one-dir build, so Setup installs it and the update pack carries it. Signed builds
    # only, like the Setup host: unsigned, its extract-and-load trips Defender.
    if _signing_on():
        from build_web_setup import build_uninstaller

        with timed("uninstaller"):
            build_uninstaller(ROOT / "dist" / f"UEFN-Ducky-{version}")
    # Sign the app EXEs before Inno packs them, so the installed copies are signed, and
    # every other program file Windows does not accept as signed (ffmpeg, winpty, the WebView
    # parts, Python packages): 1.2.549 shipped 56 of them unsigned.
    cmd = [sys.executable, str(ROOT / "release" / "sign_windows.py")]
    if require_sign:
        cmd.append("--require")
    cmd.extend(str(p) for p in payload_exes(version))
    cmd.extend(["--unsigned-in", str(ROOT / "dist" / f"UEFN-Ducky-{version}")])
    print("=== Authenticode sign (payload) ===")
    with timed("sign payload"):
        subprocess.run(cmd, check=True, cwd=str(ROOT))
    # The pack carries the signed EXEs, so it is made after signing.
    from update_pack import build_update_pack

    print("=== Update pack (installed copies update from it without Setup) ===")
    with timed("update pack"):
        pack, _, manifest = build_update_pack(ROOT / "dist" / f"UEFN-Ducky-{version}", version, ROOT / "dist")
    print(f"  {pack.name}: {len(manifest['files'])} files, {manifest['pack']['size']} bytes")
    with timed("x64 Setup (Inno, host, signing)"):
        package_setup(ROOT / "dist" / f"UEFN-Ducky-Setup-{version}.exe", require_sign=require_sign)
    if arm64_app_dir(version) is not None:
        with timed("arm64 Setup"):
            build_arm64_setup(version, require_sign=require_sign)
    return version


def build_arm64_setup(version: str, *, require_sign: bool) -> Path:
    """Sign the arm64 one-dir build in dist/arm64 and pack UEFN-Ducky-Setup-<v>-arm64.exe."""
    arm = arm64_app_dir(version)
    if arm is None:
        raise SystemExit(f"No arm64 build at {ARM64_DIST / f'UEFN-Ducky-{version}'}")
    print(f"=== Windows arm64 ({arm.relative_to(ROOT)}) ===")
    if _signing_on():
        from build_web_setup import build_uninstaller

        build_uninstaller(arm)
    sign_exes(sorted(arm.glob("*.exe")), require_sign=require_sign, what="arm64 payload", folders=[arm])
    setup = arm64_setup_path(version)
    # Packing reuses dist/Setup-engine.exe; the steps after it (the installer panel check,
    # the upload) read the x64 engine there, so it goes back once the arm64 Setup is made.
    engine = ROOT / "dist" / "Setup-engine.exe"
    keep = engine.with_name("Setup-engine.x64.exe")
    if engine.is_file():
        shutil.copy2(engine, keep)
    try:
        package_setup(setup, require_sign=require_sign,
                      ps1_args=["-Arch", "arm64", "-AppDir", str(arm), "-Out", str(setup)])
    finally:
        if keep.is_file():
            os.replace(keep, engine)
    return setup


# The arm64 job (windows-11-arm: PyInstaller can't cross-build) freezes the app there; the
# release job downloads that one-dir build here and signs and packs it beside the x64 one.
ARM64_DIST = ROOT / "dist" / "arm64"


def arm64_app_dir(version: str, folder: Path = ARM64_DIST) -> Path | None:
    app = folder / f"UEFN-Ducky-{version}"
    return app if (app / "UEFN-Ducky.exe").is_file() else None


def arm64_setup_path(version: str) -> Path:
    return ROOT / "dist" / f"UEFN-Ducky-Setup-{version}-arm64.exe"


def sign_exes(paths: list[Path], *, require_sign: bool, what: str, folders: list[Path] | None = None) -> None:
    """Sign ``paths``, and every program file under ``folders`` that is not validly signed."""
    cmd = [sys.executable, str(ROOT / "release" / "sign_windows.py")]
    if require_sign:
        cmd.append("--require")
    cmd.extend(str(p) for p in paths)
    for folder in folders or []:
        cmd.extend(["--unsigned-in", str(folder)])
    print(f"=== Authenticode sign ({what}) ===")
    subprocess.run(cmd, check=True, cwd=str(ROOT))


def package_setup(setup: Path, *, require_sign: bool, ps1_args: list[str] | None = None) -> None:
    """Inno engine → sign → Ducky Setup host (signed builds) or the engine itself → sign."""
    ps1_args = ps1_args or []
    print(f"=== Inno Setup engine ({setup.name}) ===")
    ps1 = ROOT / "release" / "installer" / "make_release_installer.ps1"
    # With signing on, ISCC also signs the uninstaller it packs (unins000.exe)
    # by running sign_windows.py with this same Python.
    env = dict(os.environ)
    env.pop("DUCKY_SIGN_PYTHON", None)
    if _signing_on():
        env["DUCKY_SIGN_PYTHON"] = sys.executable
    with timed("Inno engine"):
        subprocess.run(
            ["powershell", "-ExecutionPolicy", "Bypass", "-File", str(ps1), "-EngineOnly", *ps1_args],
            check=True,
            cwd=str(ROOT),
            env=env,
        )
    engine = ROOT / "dist" / "Setup-engine.exe"
    if engine.is_file():
        sign_exes([engine], require_sign=require_sign, what="engine")
    # Unsigned custom host = extract embedded EXE + Load DLLs from memory.
    # Defender flags that as Trojan:Win32/Wacatac (dropper). Ship the Inno stub
    # until signing is configured (DUCKY_SIGN_PROVIDER / DUCKY_WINDOWS_PFX).
    if _signing_on():
        print("=== Ducky Setup host ===")
        subprocess.run(
            ["powershell", "-ExecutionPolicy", "Bypass", "-File", str(ps1), "-HostOnly", *ps1_args],
            check=True,
            cwd=str(ROOT),
        )
    else:
        print("=== Setup (Inno stub; skip unsigned custom host — Defender dropper heuristic) ===")
        if not engine.is_file():
            raise SystemExit(f"Inno engine missing: {engine}")
        shutil.copy2(engine, setup)
    if not setup.is_file():
        raise SystemExit(f"Installer did not produce {setup.name}")
    # Sign the outer Setup.exe — this is what Chrome downloads.
    sign_exes([setup], require_sign=require_sign, what="Setup")


def payload_exes(version: str) -> list[Path]:
    """The EXEs of the one-dir build: dist/UEFN-Ducky-<v>/UEFN-Ducky.exe (the launcher), the
    backend, and host/ (the Python app and the bridge)."""
    folder = ROOT / "dist" / f"UEFN-Ducky-{version}"
    exes = sorted([*folder.glob("*.exe"), *folder.glob("host/*.exe")])
    if not any(p.name == "UEFN-Ducky.exe" for p in exes):
        raise SystemExit(f"Build output missing: {folder / 'UEFN-Ducky.exe'}")
    return exes


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def find_setup_exe(version: str, override: Path | None) -> Path:
    if override is not None:
        if not override.is_file():
            raise SystemExit(f"Setup exe not found: {override}")
        return override
    candidate = ROOT / "dist" / f"UEFN-Ducky-Setup-{version}.exe"
    if not candidate.is_file():
        raise SystemExit(
            f"Missing {candidate.name} — default publish builds it; or pass --exe"
        )
    return candidate


# ---------------------------------------------------------------------------
# Store upload + release
# ---------------------------------------------------------------------------


# The Store's app-release upload limit (duckyos-core files/app_release.rs MAX_APP_RELEASE_BYTES).
MAX_UPLOAD_BYTES = 256 * 1024 * 1024


def upload_update_pack(base: str, api_key: str, version: str) -> dict | None:
    """Upload the update pack and its manifest like the Setup; the ``update`` field of
    uds_app_release, or ``None`` when this build has no pack (Setup-only release)."""
    from update_pack import pack_paths

    pack, manifest_zip = pack_paths(ROOT / "dist", version)
    if not pack.is_file() or not manifest_zip.is_file():
        print(f"  no update pack for {version}: installed copies update with Setup")
        return None
    if pack.stat().st_size > MAX_UPLOAD_BYTES:
        print(
            f"  WARNING: {pack.name} is {pack.stat().st_size} bytes, over the Store's {MAX_UPLOAD_BYTES}-byte "
            "upload limit: released without a pack, so installed copies update with Setup"
        )
        return None
    fields: dict = {}
    for path, prefix in ((pack, "pack"), (manifest_zip, "manifest")):
        digest = sha256_file(path)
        print(f"  uploading {path.name} ({path.stat().st_size} bytes)")
        try:
            uploaded = upload_app_release(base, api_key, path)
        except SystemExit as exc:
            # The Setup is already up: a refused pack (e.g. a core whose upload scan
            # predates update packs) must not stop the release.
            print(f"  WARNING: {path.name} was not taken ({exc}): released without a pack, so installed copies update with Setup")
            return None
        file_id = str(uploaded.get("fileId") or "")
        remote_sha = str(uploaded.get("sha256") or "").lower()
        if not file_id or (remote_sha and remote_sha != digest):
            raise SystemExit(f"{path.name}: upload gave fileId={file_id!r} sha256={remote_sha!r}, expected {digest}")
        fields[f"{prefix}FileId"] = file_id
        fields[f"{prefix}Sha256"] = digest
    fields["packSize"] = pack.stat().st_size
    return fields


# The Linux build job's output: every package of a version, each with an optional
# detached `<file>.sig` beside it.
LINUX_DIST = ROOT / "dist" / "linux"
LINUX_PACKAGES = {".appimage": "appimage", ".deb": "deb", ".rpm": "rpm", ".flatpak": "flatpak"}
LINUX_ARCHES = {"x86_64": "x64", "amd64": "x64", "x64": "x64", "aarch64": "arm64", "arm64": "arm64"}


def linux_artifacts(version: str, folder: Path = LINUX_DIST) -> list[dict]:
    """The Linux packages of ``version`` in ``folder``: ``{path, sig, os, arch, package}``."""
    found: list[dict] = []
    if not folder.is_dir():
        return found
    for path in sorted(folder.iterdir()):
        package = LINUX_PACKAGES.get(path.suffix.lower())
        if not package or not path.is_file() or version not in path.name:
            continue
        arches = {LINUX_ARCHES[t] for t in re.findall(r"x86_64|amd64|aarch64|arm64|x64", path.stem.lower())}
        if len(arches) != 1:
            raise SystemExit(f"{path.name}: the name must say x86_64/amd64 or aarch64/arm64")
        arch = arches.pop()
        if any(a["arch"] == arch and a["package"] == package for a in found):
            raise SystemExit(f"{path.name}: a second linux-{arch}-{package} for {version}")
        # sign_linux.py writes <file>.minisig; older builds left <file>.sig.
        sig = next((s for s in (path.with_name(path.name + ".minisig"), path.with_name(path.name + ".sig"))
                    if s.is_file()), None)
        found.append({"path": path, "sig": sig,
                      "os": "linux", "arch": arch, "package": package})
    return found


# The macos-build job's output (store-publish.yml): UEFN-Ducky-<v>-macos-<arm64|x64>.dmg and
# uefn-ducky-update-<v>-macos-<arm64|x64>.zip, signed inside (Developer ID or ad-hoc), so no
# detached signature. The Store scans only uefn-ducky-update-*.zip as a release pack; any
# other zip name gets the plugin-source text rules (1.2.531 was refused: hidden_characters).
MACOS_DIST = ROOT / "dist" / "macos"
MACOS_UPDATE_PREFIX = "uefn-ducky-update-"


def macos_artifacts(version: str, folder: Path = MACOS_DIST) -> list[dict]:
    """The macOS packages of ``version`` in ``folder``: ``{path, sig, os, arch, package}``."""
    found: list[dict] = []
    if not folder.is_dir():
        return found
    for path in sorted(folder.iterdir()):
        low = path.name.lower()
        if low.endswith(".app.zip"):
            raise SystemExit(f"{path.name}: the Store refuses a .app.zip; name it {MACOS_UPDATE_PREFIX}<v>-macos-<arch>.zip")
        package = ("dmg" if low.endswith(".dmg")
                   else "app-zip" if path.name.startswith(MACOS_UPDATE_PREFIX) and low.endswith(".zip") else None)
        if not package or not path.is_file() or version not in path.name:
            continue
        arch = re.search(r"-macos-(arm64|x64)\.", low)
        if not arch:
            raise SystemExit(f"{path.name}: the name must end -macos-arm64 or -macos-x64")
        if any(a["arch"] == arch[1] and a["package"] == package for a in found):
            raise SystemExit(f"{path.name}: a second macos-{arch[1]}-{package} for {version}")
        found.append({"path": path, "sig": None, "os": "macos", "arch": arch[1], "package": package})
    return found


def _uploaded_url(uploaded: dict, path: Path, digest: str) -> str:
    file_id = str(uploaded.get("fileId") or "")
    remote_sha = str(uploaded.get("sha256") or "").lower()
    if not file_id or (remote_sha and remote_sha != digest):
        raise SystemExit(f"{path.name}: upload gave fileId={file_id!r} sha256={remote_sha!r}, expected {digest}")
    return f"/api/v1/files/{file_id}/content"


# core's identity rule for the ticket's `filename` (duckyos-input normalize_platform_identity):
# only [A-Za-z0-9 .'-], at most 120 characters. `_` (x86_64, foo_1.2_amd64.deb) is HTTP 400.
_STORE_NAME_BAD = re.compile(r"[^A-Za-z0-9.'-]")
_STORE_NAME_MAX = 120


def store_upload_name(version: str, name: str) -> str:
    """``linux-repo-<version>-<name>`` as the Store accepts it: every other character becomes
    ``-``, and a name past 120 characters keeps its start plus a hash of the whole name."""
    safe = _STORE_NAME_BAD.sub("-", f"linux-repo-{version}-{name}")
    if len(safe) > _STORE_NAME_MAX:
        tag = hashlib.sha256(name.encode()).hexdigest()[:12]
        safe = f"{safe[:_STORE_NAME_MAX - len(tag) - 1]}-{tag}"
    return safe


def _upload_linux_file(base: str, api_key: str, version: str, path: Path) -> str:
    """Upload a Linux package or signature as ``linux-repo-<version>-<name>``: the Store
    takes only .exe/.zip/.apk or a linux-repo-* name for an app release (HTTP 400 on a
    plain .rpm, after the Windows files were up), and files those under app-releases/linux/."""
    import tempfile

    digest = sha256_file(path)
    with tempfile.TemporaryDirectory(prefix="ducky-linux-pkg-") as tmp:
        named = Path(tmp) / store_upload_name(version, path.name)
        shutil.copyfile(path, named)
        return _uploaded_url(upload_app_release(base, api_key, named), path, digest)


def release_assets(base: str, api_key: str, version: str, installer_url: str, sha256: str,
                   folder: Path = LINUX_DIST, mac_folder: Path = MACOS_DIST) -> list[dict]:
    """The ``assets`` of uds_app_release: the Windows Setup plus every Linux package and
    signature, every macOS DMG / update zip, and the Windows arm64 Setup when there is one,
    uploaded here. ``[]`` without any of them (an x64-only release sends what it always did).
    Any failed upload raises before anything is registered."""
    arm = arm64_setup_path(version)
    if not linux_artifacts(version, folder) and not macos_artifacts(version, mac_folder) and not arm.is_file():
        return []
    assets = [{"os": "windows", "arch": "x64", "package": "setup",
               "url": installer_url, "sha256": sha256, "sig_url": ""}]
    if arm.is_file():
        digest = sha256_file(arm)
        print(f"  uploading {arm.name} ({arm.stat().st_size} bytes)")
        assets.append({"os": "windows", "arch": "arm64", "package": "setup",
                       "url": _uploaded_url(upload_app_release(base, api_key, arm), arm, digest),
                       "sha256": digest, "sig_url": ""})
    return assets + _linux_assets(base, api_key, version, folder) + _macos_assets(base, api_key, version, mac_folder)


def _linux_assets(base: str, api_key: str, version: str, folder: Path) -> list[dict]:
    assets = []
    for art in linux_artifacts(version, folder):
        path, sig = art["path"], art["sig"]
        digest = sha256_file(path)
        print(f"  uploading {path.name} ({path.stat().st_size} bytes)")
        url = _upload_linux_file(base, api_key, version, path)
        sig_url = ""
        if sig is not None:
            sig_url = _upload_linux_file(base, api_key, version, sig)
        else:
            print(f"  WARNING: {path.name} has no .sig beside it")
        assets.append({"os": "linux", "arch": art["arch"], "package": art["package"],
                       "url": url, "sha256": digest, "sig_url": sig_url})
    return assets


def _macos_assets(base: str, api_key: str, version: str, folder: Path) -> list[dict]:
    assets = []
    for art in macos_artifacts(version, folder):
        path = art["path"]
        digest = sha256_file(path)
        print(f"  uploading {path.name} ({path.stat().st_size} bytes)")
        # ponytail: the Store takes .zip by name; a .dmg rides the linux-repo-* name like an .rpm
        # until uds_app_release takes .dmg itself.
        if art["package"] == "app-zip":
            url = _uploaded_url(upload_app_release(base, api_key, path), path, digest)
        else:
            url = _upload_linux_file(base, api_key, version, path)
        assets.append({"os": "macos", "arch": art["arch"], "package": art["package"],
                       "url": url, "sha256": digest, "sig_url": ""})
    return assets


# The signed apt + dnf repos the Linux release jobs build (build/linux/deb/build_apt_repo.sh,
# build/linux/rpm/build_dnf_repo.sh): apt/…, rpm/…, uefn-ducky.gpg at the top.
LINUX_REPO = ROOT / "dist" / "linux-repo"
_REPO_SEGMENT = re.compile(r"^[A-Za-z0-9._+~-]+$")
# Where the site serves the repo (uefnducky.org/linux/…), so where dnf must look.
LINUX_REPO_SITE = "https://uefnducky.org/linux"
_REPO_URLS = {"baseurl": f"{LINUX_REPO_SITE}/rpm", "gpgkey": f"{LINUX_REPO_SITE}/uefn-ducky.gpg"}


def linux_repo_files(folder: Path = LINUX_REPO) -> dict[str, Path]:
    """``{repo path: file}`` of every file in the repo folder; ``{}`` without one."""
    if not folder.is_dir():
        return {}
    files = {p.relative_to(folder).as_posix(): p for p in sorted(folder.rglob("*")) if p.is_file()}
    for rel in files:
        if len(rel) > 200 or not all(_REPO_SEGMENT.match(s) for s in rel.split("/")):
            raise SystemExit(f"linux repo path {rel!r}: only [A-Za-z0-9._+~-] per segment, at most 200 characters")
        # uds_linux_repo's allow-list: one stray file refuses the whole repo after Windows uploaded.
        if rel != "uefn-ducky.gpg" and not rel.startswith(("apt/", "rpm/")):
            raise SystemExit(f"linux repo path {rel!r}: the Store takes only uefn-ducky.gpg, apt/… and rpm/…")
    if files and "uefn-ducky.gpg" not in files:
        raise SystemExit(f"{folder}: the repo has no uefn-ducky.gpg (the key apt and dnf trust)")
    if files and not files["uefn-ducky.gpg"].read_bytes().startswith(b"-----BEGIN PGP PUBLIC KEY BLOCK-----"):
        raise SystemExit(f"{folder}/uefn-ducky.gpg: must be the armored public key (gpg --armor --export)")
    if "rpm/uefn-ducky.repo" in files:
        import configparser

        conf = configparser.ConfigParser()
        conf.read_string(files["rpm/uefn-ducky.repo"].read_text(encoding="utf-8"))
        for field, want in _REPO_URLS.items():
            got = conf.get("uefn-ducky", field, fallback="")
            if got != want:
                raise SystemExit(f"rpm/uefn-ducky.repo {field}={got!r}: the site serves it at {want}")
    return files


def _stamp_release(named: Path, rel: str, stamp: str) -> None:
    """Give the two repo files whose bytes never change a line naming this release. core
    keys its upload job by sha256 and answers an old finished job (no fileId) for bytes it
    saw before whose file is gone, so an unchanged file never lands again."""
    # ponytail: fixes the two known unchanging files; core forgetting old jobs is the real fix.
    if rel == "rpm/uefn-ducky.repo":
        with named.open("a", encoding="utf-8", newline="\n") as fh:
            fh.write(f"# {stamp}\n")
    elif rel == "uefn-ducky.gpg":
        head = b"-----BEGIN PGP PUBLIC KEY BLOCK-----\n"
        data = named.read_bytes().replace(b"\r\n", b"\n")
        named.write_bytes(head + f"Comment: {stamp}\n".encode() + data[len(head):])


def publish_linux_repo(base: str, api_key: str, version: str, folder: Path = LINUX_REPO,
                       channel: str = "stable", tag: str = "") -> dict | None:
    """Upload each repo file under a name unique to this release (``tag``: and to this upload,
    as the second chip of one version uploads the repo again), then swap the live repo
    with one uds_linux_repo call. ``None`` without a repo (Windows-only release) or on beta
    (apt/dnf follow stable). Any failed upload or a refused swap raises, so
    uds_app_release never runs on a half repo."""
    import tempfile

    if channel != "stable":
        print(f"  linux repo: {channel} release, apt/dnf stay on stable")
        return None
    files = linux_repo_files(folder)
    if not files:
        return None
    ids: dict[str, str] = {}
    with tempfile.TemporaryDirectory(prefix="ducky-linux-repo-") as tmp:
        for rel, path in files.items():
            # A reused name would overwrite the live file before the swap.
            named = Path(tmp) / store_upload_name(version, f"{tag}-{rel}" if tag else rel)
            if named.exists():
                raise SystemExit(f"linux repo path {rel!r}: its Store name {named.name} is taken by another file")
            shutil.copyfile(path, named)
            _stamp_release(named, rel, f"UEFN Ducky {version} {tag}".strip())
            print(f"  uploading repo file {rel}")
            url = _uploaded_url(upload_app_release(base, api_key, named), named, sha256_file(named))
            ids[rel] = url.split("/")[-2]
    result = mcp_call(base, api_key, "uds_linux_repo", {"version": version, "files": ids})
    reply = result.get("payload") if isinstance(result.get("payload"), dict) else result
    if reply.get("ok") is not True:
        raise SystemExit(f"uds_linux_repo refused the {version} repo: {reply.get('error') or reply}")
    print(f"  linux repo {version}: {len(ids)} files live")
    return reply


# uds_app_release's channels: beta has its own record, stable is what every client reads.
RELEASE_CHANNELS = ("beta", "stable")

# One release per system and chip, each with its own version, and what it must carry: a file
# missing here would leave those PCs with no update.
REQUIRED_ASSETS = {
    "windows-x64": {"setup", "update"},
    "windows-arm64": {"setup"},
    "linux-x64": {"appimage", "deb", "rpm", "flatpak"},
    "linux-arm64": {"appimage", "deb", "rpm"},
    "macos-x64": {"dmg", "app-zip"},
    "macos-arm64": {"dmg", "app-zip"},
}
# `all` is the old one-for-everyone release, packed on a PC.
RELEASE_PLATFORMS = ("all", *REQUIRED_ASSETS)


def release_files(name: str, version: str, linux: Path = LINUX_DIST, mac: Path = MACOS_DIST,
                  dist: Path = ROOT / "dist") -> list[dict]:
    """The files of ``name``'s release, ``{path, sig, os, arch, package}`` each. Refuses when one
    is missing, or when a package of another version or chip lies beside them."""
    os_name, arch = name.split("-")
    if os_name == "windows":
        files = {"setup": dist / f"UEFN-Ducky-Setup-{version}.exe", "update": dist / f"UEFN-Ducky-Update-{version}.zip"}
        if arch == "arm64":
            files = {"setup": dist / arm64_setup_path(version).name}
        found = [{"path": path, "sig": None, "os": os_name, "arch": arch, "package": package}
                 for package, path in files.items() if path.is_file()]
    else:
        folder = linux if os_name == "linux" else mac
        found = linux_artifacts(version, folder) if os_name == "linux" else macos_artifacts(version, folder)
        own = {art["path"] for art in found if art["arch"] == arch}
        for path in sorted(folder.iterdir()) if folder.is_dir() else ():
            if path.suffix.lower() in (*LINUX_PACKAGES, ".dmg", ".zip") and path not in own:
                raise SystemExit(f"{path.name} is not {name} {version}: nothing uploaded")
    missing = REQUIRED_ASSETS[name] - {art["package"] for art in found}
    if missing:
        raise SystemExit(f"{name} {version} has no {', '.join(sorted(missing))}: nothing uploaded")
    return found


def check_files(name: str, version: str) -> None:
    """``--check-files``: every file of the release, with its checksum in dist/SHA256SUMS.txt."""
    sums = [f"{sha256_file(art['path'])}  {art['path'].name}" for art in release_files(name, version)]
    print("\n".join(sums))
    (ROOT / "dist" / "SHA256SUMS.txt").write_text("\n".join(sums) + "\n", encoding="utf-8")


def both_chips(base: str, os_name: str, package: str) -> tuple[str, dict[str, str]]:
    """The newest version both chips of ``os_name`` have, and its ``package``'s sha256 for each:
    what a list that names one version for both (AUR, Flathub, Homebrew) can point at."""
    feed = _store_feed(base, os_name) or {}
    version = str(feed.get("currentVersion") or "")
    parse_version_tuple(version)
    shas = {art["arch"]: str(art["sha256"]) for art in feed.get("assets") or [] if art["package"] == package}
    if set(shas) != {"x64", "arm64"} or not all(re.fullmatch(r"[0-9a-f]{64}", sha) for sha in shas.values()):
        raise SystemExit(f"the Store has no {package} of {os_name} {version} for both chips: {shas}")
    return version, shas


def live_packages(base: str, folder: Path) -> None:
    """The .deb and .rpm the Store serves right now for each chip, checked against its sha256:
    the apt and dnf repos list both chips, whichever of them released last."""
    folder.mkdir(parents=True, exist_ok=True)
    for arch, deb, rpm in (("x64", "amd64", "x86_64"), ("arm64", "arm64", "aarch64")):
        feed = _store_feed(base, f"linux-{arch}") or {}
        version = str(feed.get("currentVersion") or "")
        names = {"deb": f"uefn-ducky_{version}_{deb}.deb", "rpm": f"uefn-ducky-{version}-1.{rpm}.rpm"}
        rows = {art["package"]: art for art in feed.get("assets") or [] if art["arch"] == arch and art["package"] in names}
        if set(rows) != set(names):
            raise SystemExit(f"the Store has no {', '.join(sorted(set(names) - set(rows)))} for linux-{arch} {version}")
        for package, name in names.items():
            path = folder / name
            req = urllib.request.Request(urljoin(base, rows[package]["url"]), headers={"User-Agent": "UEFN-Ducky-PublishApp/1.0"})
            with urllib.request.urlopen(req, timeout=120) as resp, path.open("wb") as out:
                shutil.copyfileobj(resp, out, 1024 * 1024)
            if sha256_file(path) != rows[package]["sha256"]:
                raise SystemExit(f"{name}: the Store served other bytes than its sha256 says")
            print(f"  {name} ({path.stat().st_size} bytes)")


def require_store_with_chips(base: str) -> None:
    """A Store plugin from before the split puts one chip's files over its whole system's: the
    other chip's downloads would leave the site."""
    if not isinstance((_store_feed(base) or {}).get("chips"), dict):
        raise SystemExit("The Store can't release one chip on its own yet: release uefn-ducky-store first.")


def release_live(base: str, name: str, version: str, register, wait=time.sleep) -> None:
    """Read a registered release back, and ``register()`` it again when the Store serves another
    version: two systems publishing at the same moment write one Store record, and the later
    write can put the earlier one's old version back."""
    for _ in range(4):
        wait(5)
        if fetch_store_version(base, name) == version:
            return
        print(f"  {name} {version} is not what the Store serves yet: registering it again")
        register()
    raise SystemExit(f"the Store does not serve {name} {version} after 4 tries")


def publish_platform(base: str, api_key: str, name: str, version: str, notes: str, items: list[dict],
                     channel: str = "stable", linux: Path = LINUX_DIST, mac: Path = MACOS_DIST,
                     dist: Path = ROOT / "dist") -> None:
    """Release one build alone (every one but Windows x64, whose upload is `main`'s): every file
    it needs is there and newer than its live version, then upload, then register. The other
    five keep the version they have. The apt and dnf repos follow in their own job."""
    require_store_with_chips(base)
    found = release_files(name, version, linux, mac, dist)
    store = fetch_store_version(base, name)
    if store and parse_version_tuple(version) <= parse_version_tuple(store):
        raise SystemExit(f"Refusing publish: {version} is not newer than the Store's {name} {store}.")
    if name.startswith("linux"):
        assets = _linux_assets(base, api_key, version, linux)
    elif name.startswith("macos"):
        assets = _macos_assets(base, api_key, version, mac)
    else:
        setup = found[0]["path"]
        digest = sha256_file(setup)
        print(f"  uploading {setup.name} ({setup.stat().st_size} bytes)")
        assets = [{"os": "windows", "arch": "arm64", "package": "setup", "sha256": digest, "sig_url": "",
                   "url": _uploaded_url(upload_app_release(base, api_key, setup), setup, digest)}]

    def register() -> None:
        result = mcp_call(base, api_key, "uds_app_release", {
            "platform": name, "channel": channel, "version": version, "assets": assets, "notes": notes, "items": items})
        released = result.get("payload") if isinstance(result.get("payload"), dict) else result
        if released.get("ok") is not True or result.get("error"):
            raise SystemExit(released.get("error") or result.get("error") or f"uds_app_release failed: {result}")

    register()
    if channel == "stable":
        release_live(base, name, version, register)
    print(f"ok — {name} apps will see {version}; it was {store or 'not released'}")


def next_version(local: str, store: str | None, set_version: str = "") -> str:
    """The version the build step will make: ``set_version``, else one patch past the newer
    of local and Store (sync_local_at_least_store + build_exes' bump)."""
    if set_version.strip():
        parse_version_tuple(set_version.strip())
        return set_version.strip()
    newest = local
    if store:
        with contextlib.suppress(ValueError):
            if parse_version_tuple(store) > parse_version_tuple(local):
                newest = store
    major, minor, patch = parse_version_tuple(newest)
    return f"{major}.{minor}.{patch + 1}"


def print_next_version(set_version: str = "") -> None:
    """The version both platforms build, alone on stdout (store warnings go to stderr):
    store-publish.yml's linux-version job and the release workflow read it with $(...)."""
    with contextlib.redirect_stdout(sys.stderr):
        store = None if set_version.strip() else newest_store_version(
            assert_uefn_ducky_store_base(os.environ.get("DUCKYOS_BASE_URL") or DEFAULT_BASE))
    print(next_version(read_version(), store, set_version))



UPLOAD_CHUNK = 256 * 1024
PROGRESS_EVERY_S = 10.0


class UploadProgress:
    """One line every PROGRESS_EVERY_S while a file uploads: percent, MB, speed, time left."""

    def __init__(self, name: str, total: int, clock=time.monotonic, out=print) -> None:
        self.name, self.total, self.clock, self.out = name, max(1, int(total)), clock, out
        self.sent = 0
        self.started = self.last = clock()

    def line(self) -> str:
        elapsed = max(0.001, self.clock() - self.started)
        rate = self.sent / elapsed
        left = (self.total - self.sent) / rate if rate > 0 else 0.0
        eta = f"{int(left // 60)}m{int(left % 60):02d}s left" if self.sent < self.total else "sent"
        return (f"  upload {self.name}: {100 * self.sent / self.total:5.1f}%  "
                f"{self.sent / 1e6:.1f}/{self.total / 1e6:.1f} MB  {rate / 1024:,.0f} KB/s  {eta}")

    def add(self, n: int) -> None:
        self.sent += n
        if self.clock() - self.last >= PROGRESS_EVERY_S:
            self.last = self.clock()
            self.out(self.line(), flush=True)

    def done(self) -> None:
        self.out(self.line() + " — waiting for the server", flush=True)


def _presigned_put_file(upload_url: str, exe_path: Path, size: int) -> None:
    """Stream the file handle to the presigned URL (no second in-memory copy)."""
    parsed = urlparse(upload_url)
    if parsed.scheme not in ("https", "http") or not parsed.hostname:
        raise SystemExit(f"invalid uploadUrl scheme/host: {upload_url[:64]}…")
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    headers = {
        "Content-Length": str(size),
        "Content-Type": "application/octet-stream",
        "User-Agent": "UEFN-Ducky-PublishApp/1.0",
    }
    conn_cls = http.client.HTTPSConnection if parsed.scheme == "https" else http.client.HTTPConnection
    conn = conn_cls(parsed.hostname, parsed.port, timeout=600)
    try:
        with exe_path.open("rb") as fh:
            conn.putrequest("PUT", path, skip_accept_encoding=True)
            for name, value in headers.items():
                conn.putheader(name, value)
            conn.endheaders()
            # Nov 2026: a 137 MB Setup on a 40 KB/s uplink sat silent for an hour; the
            # terminal now shows how far it is, how fast, and how long is left.
            progress = UploadProgress(exe_path.name, size)
            while chunk := fh.read(UPLOAD_CHUNK):
                conn.send(chunk)
                progress.add(len(chunk))
            progress.done()
            resp = conn.getresponse()
            body = resp.read()
            if resp.status >= 400:
                detail = body.decode("utf-8", errors="replace")
                raise SystemExit(f"Presigned PUT HTTP {resp.status}: {detail}")
    finally:
        conn.close()


def _api_json(
    base: str,
    api_key: str,
    method: str,
    path: str,
    body: dict | None = None,
    timeout: int = 120,
) -> dict:
    url = base.rstrip("/") + path
    data = None if body is None else json.dumps(body).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        headers={
            "Authorization": f"Bearer {api_key}",
            "Accept": "application/json",
            "User-Agent": "UEFN-Ducky-PublishApp/1.0",
            "Origin": base.rstrip("/"),
            **({"Content-Type": "application/json"} if body is not None else {}),
        },
        method=method,
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", errors="replace")
        raise SystemExit(f"{method} {path} HTTP {exc.code}: {detail}") from exc
    if not isinstance(payload, dict):
        raise SystemExit(f"{method} {path} bad response: {payload!r}")
    return payload


UPLOAD_TRIES = 3
UPLOAD_DROP_TRIES = 5
UPLOAD_DROP_WAIT_S = 15
UPLOAD_RATE_TRIES = 10


class UploadDropped(Exception):
    """The connection died while the file was being sent; nothing was stored."""


def upload_app_release(base: str, api_key: str, exe_path: Path) -> dict:
    """Upload the Setup, the update pack or its manifest. A slow PUT can outlive its
    upload ticket (core's TICKET_TTL_SECS, 5 minutes: "ticket expired" at complete); a
    fresh ticket usually goes through (1.2.418's first pack and 1.2.419's first Setup didn't)."""
    expired = 0
    drops = 0
    limited = 0
    lost = 0
    while True:
        try:
            return _upload_app_release_once(base, api_key, exe_path)
        except UploadDropped as exc:
            # Each try gets a fresh ticket and sends the whole file again.
            drops += 1
            if drops >= UPLOAD_DROP_TRIES:
                raise SystemExit(
                    f"{exe_path.name}: the connection dropped {drops} times while uploading ({exc}). "
                    "Run 'UEFN Ducky Release - finish after a failed upload' to send this build again."
                ) from exc
            wait = UPLOAD_DROP_WAIT_S * drops
            print(f"  {exe_path.name}: connection dropped ({exc}), try {drops + 1} of {UPLOAD_DROP_TRIES} in {wait}s")
            time.sleep(wait)
        except SystemExit as exc:
            if "HTTP 429" in str(exc):
                # core allows 10 upload tickets a minute per key; the Linux repo has more files.
                limited += 1
                if limited >= UPLOAD_RATE_TRIES:
                    raise
                wait = 61 - int(time.time()) % 60
                print(f"  {exe_path.name}: ticket rate limit, waiting {wait}s for the next minute")
                time.sleep(wait)
                continue
            if "S3 copy failed" in str(exc):
                # The bucket answered 404 for a file core had just read from it (1.2.553's apt
                # lists). core drops that upload, so the file is sent again.
                lost += 1
                if lost >= UPLOAD_TRIES:
                    raise
                print(f"  {exe_path.name}: the server could not store it ({exc}), sending it again")
                time.sleep(UPLOAD_DROP_WAIT_S * lost)
                continue
            expired += 1
            if "ticket expired" not in str(exc) or expired >= UPLOAD_TRIES:
                raise
            print(f"  {exe_path.name}: the upload ticket expired, trying again with a new one")


def _upload_app_release_once(base: str, api_key: str, exe_path: Path) -> dict:
    """Direct-to-S3: ticket → PUT file handle → complete → poll job status."""
    filename = exe_path.name
    size = exe_path.stat().st_size
    digest = sha256_file(exe_path)
    ticket_resp = _api_json(
        base,
        api_key,
        "POST",
        "/api/v1/files/app-release/ticket",
        {"filename": filename, "size": size, "sha256": digest},
    )
    upload_url = str(ticket_resp.get("uploadUrl") or "").strip()
    ticket = str(ticket_resp.get("ticket") or "").strip()
    if not upload_url or not ticket:
        # Fall back to legacy multipart if the new endpoints are not deployed yet.
        return _upload_app_release_multipart(base, api_key, exe_path)

    print(f"  ticket ok — streaming {size} bytes direct to object storage")
    # Only the send is retried: past this point the server may already have the file.
    try:
        _presigned_put_file(upload_url, exe_path, size)
    except (OSError, http.client.HTTPException) as exc:
        raise UploadDropped(str(exc) or type(exc).__name__) from exc

    complete = _api_json(
        base,
        api_key,
        "POST",
        "/api/v1/files/app-release/complete",
        {"ticket": ticket},
    )
    job_id = str(complete.get("jobId") or "").strip()
    if not job_id:
        raise SystemExit(f"complete missing jobId: {complete}")

    deadline = time.time() + 600
    while time.time() < deadline:
        try:
            status = _api_json(
                base,
                api_key,
                "GET",
                f"/api/v1/files/app-release/status/{job_id}",
                timeout=60,
            )
        except SystemExit as exc:
            # A busy server answers 5xx now and then while the job runs; the upload
            # is already stored, so keep polling instead of dropping the release.
            if " HTTP 5" not in str(exc):
                raise
            print(f"  status check: {exc} — retrying")
            time.sleep(5)
            continue
        state = str(status.get("status") or "").lower()
        if state in ("complete", "completed", "succeeded", "ok"):
            if not status.get("ok", True) and status.get("error"):
                raise SystemExit(f"process failed: {status.get('error')}")
            return {
                "ok": True,
                "fileId": status.get("fileId") or "",
                "url": status.get("url") or f"/api/v1/files/{status.get('fileId')}/content",
                "sha256": status.get("sha256") or digest,
                "size": status.get("size") or size,
                "latestUrl": "/api/v1/files/app-release/latest",
            }
        if state in ("failed", "fail", "error"):
            raise SystemExit(f"process failed: {status.get('error') or status}")
        time.sleep(2)
    raise SystemExit(f"timed out waiting for job {job_id}")


def _upload_app_release_multipart(base: str, api_key: str, exe_path: Path) -> dict:
    boundary = "----DuckyAppReleaseBoundary7MA4YWxkTrZu0gW"
    filename = exe_path.name
    file_bytes = exe_path.read_bytes()
    body = b"".join(
        [
            f"--{boundary}\r\n".encode(),
            (
                f'Content-Disposition: form-data; name="file"; filename="{filename}"\r\n'
                "Content-Type: application/octet-stream\r\n\r\n"
            ).encode(),
            file_bytes,
            b"\r\n",
            f"--{boundary}--\r\n".encode(),
        ]
    )
    url = base.rstrip("/") + "/api/v1/files/app-release"
    req = urllib.request.Request(
        url,
        data=body,
        headers={
            "Authorization": f"Bearer {api_key}",
            "Content-Type": f"multipart/form-data; boundary={boundary}",
            "Accept": "application/json",
            "User-Agent": "UEFN-Ducky-PublishApp/1.0",
            "Origin": base.rstrip("/"),
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=600) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", errors="replace")
        raise SystemExit(f"Upload HTTP {exc.code}: {detail}") from exc
    if not isinstance(payload, dict) or not payload.get("ok"):
        raise SystemExit(f"Upload failed: {payload}")
    return payload


def mcp_call(base: str, api_key: str, name: str, arguments: dict) -> dict:
    url = base.rstrip("/") + "/api/v1/mcp"
    body = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    }
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode("utf-8"),
        headers={
            "Authorization": f"Bearer {api_key}",
            "Content-Type": "application/json",
            "Accept": "application/json",
            "User-Agent": "UEFN-Ducky-PublishApp/1.0",
            "Origin": base.rstrip("/"),
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=120) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", errors="replace")
        raise SystemExit(f"MCP HTTP {exc.code}: {detail}") from exc
    if payload.get("error"):
        raise SystemExit(f"MCP error: {payload['error']}")
    result = payload.get("result") or {}
    structured = result.get("structuredContent")
    if isinstance(structured, dict):
        return structured
    for block in result.get("content") or []:
        if isinstance(block, dict) and block.get("type") == "text":
            text = str(block.get("text") or "").strip()
            if text.startswith("{"):
                try:
                    return json.loads(text)
                except json.JSONDecodeError:
                    pass
            return {"ok": True, "text": text}
    return result if isinstance(result, dict) else {"ok": True, "result": result}


def _self_check() -> None:
    assert parse_version_tuple("1.0.450") == (1, 0, 450)
    assert parse_version_tuple("1.0.450") < parse_version_tuple("1.0.451")
    # --set-version exists because a patch bump can never reach the next minor.
    assert parse_version_tuple("1.1.0") > parse_version_tuple("1.0.660")
    for bad in ("1.1", "1.1.0.0", "v1.1.0", ""):
        try:
            parse_version_tuple(bad)
            raise AssertionError(f"expected {bad!r} to be rejected")
        except ValueError:
            pass
    assert first_sentences(["Faster chats. Details here.", "Fix the build", "Fix the build"]) == "Faster chats. Fix the build."
    assert first_sentences(["A" * 20 + ".", "B" * 20 + "."], limit=30) == "B" * 20 + "."  # the newest
    assert assert_uefn_ducky_store_base("https://uefnducky.org").endswith("uefnducky.org")
    try:
        assert_uefn_ducky_store_base("https://duckyos.org")
        raise AssertionError("expected apex host to be refused")
    except SystemExit:
        pass
    print("publish_app self-check ok")


# --phase: a release in steps (a workflow shows each one). Every step records the
# commit it ran on; the upload refuses unless the tests and the build passed on its commit.
_PHASES = ROOT / "dist" / "release-phases.json"
# The test phase's pass, shared by every worktree of this repo on this PC: the release tests
# in one worktree while the installer builds in another, and the upload checks both.
_TESTED = Path(os.environ.get("LOCALAPPDATA") or Path.home()) / "UEFN-Ducky" / "release-tested.json"


def _head() -> str:
    return subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=str(ROOT), capture_output=True, text=True, check=True
    ).stdout.strip()


def _phase_state() -> dict:
    try:
        state = json.loads(_PHASES.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return state if isinstance(state, dict) else {}


def _tested_sha() -> str:
    try:
        return str(json.loads(_TESTED.read_text(encoding="utf-8")).get("sha") or "")
    except (OSError, ValueError, AttributeError):
        return ""


# GitHub runs --phase test as these parts side by side, one runner each (--part); a PC runs it
# whole. Each part leaves a record of its own, and the upload needs every one of them.
TEST_PARTS = ("checks", "pytest-1", "pytest-2")


def _tested_part(folder: Path, part: str) -> Path:
    return folder / f"release-tested-{part}.json"


def _record_tested(part: str = "") -> None:
    record = _tested_part(_TESTED.parent, part) if part else _TESTED
    record.parent.mkdir(parents=True, exist_ok=True)
    record.write_text(json.dumps({"sha": _head()}) + "\n", encoding="utf-8")


def join_test_parts(folder: Path) -> None:
    """The parts' records in ``folder`` become this commit's test record, or nothing is published:
    a part that is missing, or passed on another commit, is a part that did not pass."""
    head = _head()
    for part in TEST_PARTS:
        try:
            sha = json.loads(_tested_part(folder, part).read_text(encoding="utf-8")).get("sha")
        except (OSError, ValueError, AttributeError):
            sha = None
        if sha != head:
            raise SystemExit(f"Refusing: --phase test --part {part} has not passed on this commit ({head[:9]}).")
    _record_tested()


def _require_tested() -> None:
    head = _head()
    if _tested_sha() != head:
        raise SystemExit(f"Refusing: --phase test has not passed on this commit ({head[:9]}). Run it first.")


def _only_the_version_differs(sha: str) -> bool:
    """True when HEAD's files are ``sha``'s apart from the version file: the release commit,
    with no commit of anyone else's pulled in by its rebase onto main."""
    rel = INIT_PY.relative_to(ROOT).as_posix()
    return subprocess.run(
        ["git", "diff", "--quiet", sha, "HEAD", "--", ".", f":(exclude){rel}"], cwd=str(ROOT), capture_output=True
    ).returncode == 0


def _record_phase(name: str, **fields: str) -> None:
    state = _phase_state()
    state[name] = {"sha": _head(), **fields}
    _PHASES.parent.mkdir(parents=True, exist_ok=True)
    _PHASES.write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")


def _passed_here(name: str) -> dict:
    """The phase's record when it passed on this very commit, else {}."""
    done = _phase_state().get(name)
    return done if isinstance(done, dict) and done.get("sha") == _head() else {}


def _require_phase(name: str, before: str) -> dict:
    done = _phase_state().get(name)
    head = _head()
    if not isinstance(done, dict) or done.get("sha") != head:
        raise SystemExit(
            f"Refusing: --phase {before} has not passed on this commit ({head[:9]}). Run it first."
        )
    return done


def run_security_gate() -> None:
    """Refuse to bump or upload when secrets or known dependency CVEs exist.

    The panel ``npm install`` audit is one of these checks. A critical or
    high finding stops publish before the version bump.
    """
    print("=== security gate (required before Store publish) ===")
    script = ROOT / "scripts" / "check_security.py"
    proc = subprocess.run([sys.executable, str(script), "--app-only"], cwd=str(ROOT))
    if proc.returncode != 0:
        raise SystemExit(
            "Refusing publish: security check failed "
            "(dependency vulnerabilities or secrets). Fix them, then publish again."
        )


@contextlib.contextmanager
def timed(label: str):
    """Prints how long the block took, so a slow release names its slow step."""
    start = time.monotonic()
    try:
        yield
    finally:
        print(f"[time] {label}: {time.monotonic() - start:.0f}s", flush=True)


_IDLE_PRIORITY_CLASS = 0x00000040 if os.name == "nt" else 0
_BELOW_NORMAL_PRIORITY_CLASS = 0x00004000 if os.name == "nt" else 0
_UEFN_EXE_PREFIX = "unrealeditorfortnite"


def _process_names() -> list[str]:
    """Every running program's exe name ([] off Windows or when tasklist fails)."""
    if os.name != "nt":
        return []
    import csv

    try:
        out = subprocess.run(["tasklist", "/fo", "csv", "/nh"], capture_output=True, text=True, timeout=30,
                             creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0)).stdout
    except (OSError, subprocess.SubprocessError):
        return []
    return [row[0] for row in csv.reader(out.splitlines()) if row]


def uefn_open(names: list[str] | None = None) -> bool:
    """UEFN (UnrealEditorFortnite*.exe) is running on this PC."""
    return any(n.lower().startswith(_UEFN_EXE_PREFIX) for n in (_process_names() if names is None else names))


def pytest_workers(uefn: bool, cores: int | None = None) -> str:
    """pytest's -n: half the cores, or a third of them (at least 2) while UEFN is open.
    Nov 5 2026: UEFN ran out of memory beside pytest on 16 workers, vitest and the EXE build;
    later that day the PC hard-reset during a release test run on every core. The release
    never waits for UEFN to close; it only runs smaller. A quarter made the suite the
    release's slowest step (21 min, Nov 22 2026); vitest and the build still run apart from it."""
    count = int(cores or os.cpu_count() or 4)
    # ponytail: every core, UEFN open or not (the person's call, Nov 22 2026). Memory is the
    # ceiling (Nov 5 hard-reset); drop back to count // 2 if the PC runs out again.
    return str(max(2, count))


def pytest_env(root: Path = ROOT) -> dict[str, str]:
    """pytest's environment: the release PC's ffmpeg bundle, so the ffmpeg tests run instead of
    skipping. A DUCKY_FFMPEG_DIR already set wins."""
    env = dict(os.environ)
    bundle = root / "build" / "ffmpeg-bundle"
    if bundle.is_dir():
        env.setdefault("DUCKY_FFMPEG_DIR", str(bundle))
    return env


RUFF_PATHS = ("ducky_app", "release", "build", "scripts")


def run_ruff() -> None:
    """ruff check with ruff.toml's rules, before any test suite: a lint finding fails the phase."""
    print("=== ruff check ===")
    proc = subprocess.run([sys.executable, "-m", "ruff", "check", *RUFF_PATHS], cwd=str(ROOT))
    if proc.returncode != 0:
        raise SystemExit(f"ruff check failed (exit {proc.returncode}); fix the findings above")


NATIVE_MANIFEST = ROOT / "native_launcher" / "Cargo.toml"
# The full pytest run names its folders: pytest.ini's testpaths leaves out release/, whose
# tests pin these release steps.
PYTEST_PATHS = ("ducky_app", "tests", "release")
# The tests marked slow, all in this folder: they measure memory and time, so nothing runs beside
# them. On GitHub a job of their own runs them (--slow-tests) and sets this for the other one.
SLOW_TESTS = "tests/perf"
SLOW_TESTS_ELSEWHERE = "DUCKY_SLOW_TESTS_ELSEWHERE"
NOT_SLOW = ("-m", "not slow")
# More failed tests than this in one full run are not re-run one by one as flaky.
FLAKY_RERUN_MAX = 200


def run_cargo_tests(manifest: Path | None = None) -> None:
    """The Rust launcher's tests (cargo test over its workspace), after pytest and vitest.

    A failure fails the test phase. No cargo on this PC is only a warning: the launcher
    ships off by default and the release still builds without it.
    """
    manifest = NATIVE_MANIFEST if manifest is None else manifest
    if not manifest.is_file():
        print(f"=== cargo test: skipped, no {manifest} ===")
        return
    cargo = shutil.which("cargo")
    if not cargo:
        print("WARNING: cargo not found, so the native launcher's Rust tests did not run.")
        return
    print("=== cargo clippy (no warnings) ===")
    lint = subprocess.run(
        [cargo, "clippy", "--manifest-path", str(manifest), "--workspace", "--all-targets", "--", "-D", "warnings"],
        cwd=str(ROOT),
    )
    if lint.returncode != 0:
        raise SystemExit(f"cargo clippy found warnings (exit {lint.returncode}): fix them, a release ships none")
    run_unused_rust()
    print("=== cargo test (native launcher) ===")
    # --no-fail-fast: one run names every failing test, not only the first crate's.
    # PYTHON: the tests that start the plugin host need this Python's packages (the `py` they
    # try next is GitHub's bare one).
    proc = subprocess.run(
        [cargo, "test", "--no-fail-fast", "--manifest-path", str(manifest)],
        cwd=str(ROOT),
        env={**os.environ, "PYTHON": os.environ.get("PYTHON") or sys.executable},
    )
    if proc.returncode != 0:
        raise SystemExit(f"cargo test failed (exit {proc.returncode})")


UNUSED_RUST = "release/unused_rust.py"


def _on_windows() -> bool:
    return os.name == "nt"


def run_unused_rust(run=None) -> None:
    """After clippy, on Windows: no Rust function without a caller beyond the lists in
    native_launcher/crates/backend/unused/ (the script runs the compiler itself). A function
    nobody called cost four releases. Its own lines are the report; a failure stops the
    release like a clippy warning."""
    if not _on_windows():
        print("=== uncalled Rust functions: skipped (Windows only) ===")
        return
    if not (ROOT / UNUSED_RUST).is_file():
        print(f"WARNING: {UNUSED_RUST} is missing, so uncalled Rust functions were not checked")
        return
    print(f"=== uncalled Rust functions (python {UNUSED_RUST}) ===")
    proc = (run or subprocess.run)([sys.executable, UNUSED_RUST], cwd=str(ROOT))
    if proc.returncode != 0:
        raise SystemExit(
            f"{UNUSED_RUST} found Rust functions nobody calls (exit {proc.returncode}): call them, delete them, "
            "or list them in native_launcher/crates/backend/unused/"
        )


def backend_test_env(base: dict[str, str] | None = None) -> dict[str, str]:
    """The backend profile without fat LTO, for the tests only: the same optimized, GUI-subsystem
    build in target/backend, but incremental (15+ minutes of LTO per release down to a few).
    linux-tests.yml builds its test backend without LTO too; the installer build keeps it."""
    env = dict(os.environ if base is None else base)
    env.update(CARGO_PROFILE_BACKEND_LTO="off", CARGO_PROFILE_BACKEND_CODEGEN_UNITS="256",
               CARGO_PROFILE_BACKEND_INCREMENTAL="true")
    return env


def build_test_backend(manifest: Path | None = None, run=subprocess.run) -> None:
    """Build Ducky-Backend before pytest, as CI does: only it upgrades ducky.db's schema, and
    db.migrate finds a checkout's ``native_launcher/target/*/Ducky-Backend``. Without it a
    fresh release worktree fails every store test ("ducky.db needs schema N"). Its examples
    too: the parity tests' stand-ins, built inside a test, outran that test's timeout."""
    manifest = NATIVE_MANIFEST if manifest is None else manifest
    cargo = shutil.which("cargo")
    if not cargo:
        raise SystemExit("cargo not found: the tests need Ducky-Backend (it upgrades ducky.db)")
    print("=== Ducky-Backend (cargo build --profile backend -p backend, no LTO) ===")
    # parity-tests: the /__rs/* probes the parity suite drives (never in build_exes' shipped
    # build, which has its own target dir).
    proc = run([cargo, "build", "--profile", "backend", "-p", "backend", "--bins", "--examples",
                "--features", "parity-tests", "--manifest-path", str(manifest)],
               cwd=str(ROOT), env=backend_test_env())
    if proc.returncode != 0:
        raise SystemExit(f"cargo build -p backend failed (exit {proc.returncode})")
    # The native half of ducky_app/PIL, once here instead of in the first test to need it.
    proc = run([cargo, "build", "-p", "pictures", "--manifest-path", str(manifest)], cwd=str(ROOT), env=backend_test_env())
    if proc.returncode != 0:
        raise SystemExit(f"cargo build -p pictures failed (exit {proc.returncode})")
    exe = manifest.parent / "target" / "backend" / "Ducky-Backend.exe"
    if os.name == "nt" and exe.is_file() and pe_subsystem(exe) != PE_WINDOWS_GUI:
        raise SystemExit(f"{exe} is a console EXE: every agent and IDE that starts it opens a black window")


PE_WINDOWS_GUI = 2


def pe_subsystem(exe: Path) -> int:
    """A Windows EXE's subsystem (2 windowless, 3 console), from its PE optional header."""
    data = exe.read_bytes()[:4096]
    header = int.from_bytes(data[0x3C:0x40], "little")
    return int.from_bytes(data[header + 92 : header + 94], "little")


def pytest_argv(record: Path, *options: str) -> list[str]:
    """pytest with every collected test and each result written into ``record`` (ran_tests)."""
    return [sys.executable, "-m", "pytest", "-q", "--tb=short", "-p", "release.ran_tests", f"--ran-record={record}", *options]


def in_parallel(workers: str) -> list[str]:
    """Each test file on one worker (module state stays together). A test stuck for 5 minutes
    fails with its stack instead of holding the release forever (a lock deadlock once hung it 45
    minutes): its worker ends with it. --max-worker-restart 0: a replacement got no work and the
    run never ended (Nov 24 2026: every test done, the controller waited on the new node for 30+
    min). So the run stops there, and run_every_test takes what was still waiting."""
    return ["-n", workers, "--dist", "loadfile", "--max-worker-restart", "0", "--timeout", "300", "--timeout-method", "thread"]


def rerun_argv(folder: Path, failed: list[str], never_ran: set[str], workers: str) -> list[str]:
    """The one second run: a full run's failed tests and those without a result, one at a time.
    Their ids go into files in ``folder``: on the command line they hit Windows' 32K limit
    ([WinError 206]) once enough failed. More than FLAKY_RERUN_MAX failed is never one flaky test:
    a broken checkout (a second release deleted this worktree mid-run, Nov 10 2026: 2178 import
    errors) or a real break, so it stops with that instead of re-running them all. That many that
    never ran are only waiting: they run on every core, like the full run."""
    if len(failed) > FLAKY_RERUN_MAX:
        raise SystemExit(f"{len(failed)} tests failed: too many to be flaky, not re-run; see above")
    tests, files = folder / "tests.txt", folder / "files.txt"
    tests.write_text("\n".join(sorted({*failed, *never_ran})) + "\n", encoding="utf-8")
    files.write_text("\n".join(sorted({t.split("::", 1)[0] for t in (*failed, *never_ran)})) + "\n", encoding="utf-8")
    many = in_parallel(workers) if len(never_ran) > FLAKY_RERUN_MAX else []
    return pytest_argv(folder / "second.jsonl", *many, f"--only-tests={tests}", *NOT_SLOW, f"@{files}")


def named(tests: set[str]) -> str:
    """How many never ran and the first ten of them."""
    rest = f" and {len(tests) - 10} more" if len(tests) > 10 else ""
    return f"{len(tests)} tests never ran: {', '.join(sorted(tests)[:10])}{rest}"


def shard_of_part(part: str) -> str:
    """release/pytest_shard.py's DUCKY_TEST_SHARD of a pytest part: its number / how many there are."""
    return f"{part.removeprefix('pytest-')}/{sum(p.startswith('pytest-') for p in TEST_PARTS)}"


def run_every_test(workers: str, env: dict[str, str], part: str = "") -> str:
    """The full pytest run, and once more what failed in it or never ran: a worker that ends
    stops the run, and release run 52250187549 left tests out that way without a word. Returns
    "N collected, N ran"; anything else than all of them stops the release. With a ``part``, "all"
    is its share of the test files."""
    import tempfile

    import ran_tests
    import retry_scope

    share = ["-p", "release.pytest_shard"] if part else []
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        with timed("pytest"):
            # --durations: the slowest tests are listed every run, so they can be made faster.
            code = subprocess.run(
                pytest_argv(folder / "first.jsonl", *share, *in_parallel(workers), "--durations=25", *NOT_SLOW, *PYTEST_PATHS),
                cwd=str(ROOT), env={**env, "DUCKY_TEST_SHARD": shard_of_part(part)} if part else env,
            ).returncode
        collected, ran = ran_tests.read(folder / "first.jsonl")
        never_ran = collected - ran
        if code or never_ran:
            # Release runs used to fail one different test that passes alone (timing, Windows
            # file locks, threads left by an earlier test, real windows opened side by side). The
            # failed tests run once more, one at a time; a real failure fails again and stops it.
            failed = retry_scope.last_failed(ROOT) if code else []
            if not failed and not never_ran:
                # Nothing to re-run (pytest's exit 5 used to read as a test failure): the run
                # failed outside any test, e.g. the AppData guard (exit 3).
                raise SystemExit(f"pytest failed (exit {code}) with no failed test to re-run; see above")
            waiting = f" and the {len(never_ran)} that never ran" if never_ran else ""
            print(f"=== pytest: running only the {len(failed)} failed tests again{waiting} ===", flush=True)
            again = subprocess.run(rerun_argv(folder, failed, never_ran, workers), cwd=str(ROOT), env=env).returncode
            never_ran -= ran_tests.read(folder / "second.jsonl")[1]
            if again or never_ran:
                print(f"pytest: {len(collected)} collected, {len(collected) - len(never_ran)} ran")
                # The fixer's commit is tested against just these (and what it touches) next time.
                retry_scope.record_failure(ROOT, sorted({*(retry_scope.last_failed(ROOT) or failed), *never_ran}))
                raise SystemExit("; ".join([
                    *([f"{len(failed)} failed tests{waiting}: red again on their own (exit {again})"] if again else []),
                    *([named(never_ran)] if never_ran else [])]))
            print("They passed on their own: the failed ones only fail inside the full suite (see above).")
        if not collected:
            raise SystemExit("pytest wrote down no test it collected (release/ran_tests.py): nothing shows that all of them ran")
    return f"{len(collected)} collected, {len(collected)} ran"


def slow_test_files(root: Path = ROOT) -> list[str]:
    return sorted(path.relative_to(root).as_posix() for path in (root / SLOW_TESTS).glob("test_*.py"))


def slow_argv(file: str) -> list[str]:
    # -s: the numbers they measured. The time limits are the tests' own and pytest.ini's.
    return [sys.executable, "-m", "pytest", "-q", "-s", "-rA", "--tb=short", "-m", "slow", file]


def run_slow_tests() -> None:
    """The slow tests, one file after the other, each in a process of its own: a test the time
    limit kills takes no other file with it. A file that fails runs once more, like every failed
    test of the full run; every file runs, so one run names all that fail."""
    import retry_scope

    cargo = shutil.which("cargo")
    if cargo and NATIVE_MANIFEST.is_file():
        # test_db_growth runs one of these: compiled inside the test, it ran into its time limit.
        print("=== the backend's own tests (built before the timed ones) ===")
        with timed("backend tests, build"):
            subprocess.run([cargo, "test", "-p", "backend", "--lib", "--no-run", "--manifest-path", str(NATIVE_MANIFEST)],
                           cwd=str(ROOT), check=True)
    ran, red = 0, []
    for file in slow_test_files():
        print(f"=== slow tests: {file} ===", flush=True)
        with timed(file):
            code = subprocess.run(slow_argv(file), cwd=str(ROOT), env=pytest_env()).returncode
        if code == 1:
            print(f"=== slow tests: {file} failed, once more ===", flush=True)
            with timed(f"{file}, once more"):
                code = subprocess.run(slow_argv(file), cwd=str(ROOT), env=pytest_env()).returncode
        if code == 5:
            continue  # no slow test in it: the full run has its tests
        ran += 1
        if code:
            red.append(file)
    if red:
        retry_scope.record_failure(ROOT, red)
        raise SystemExit(f"slow tests failed: {', '.join(red)}")
    if not ran:
        raise SystemExit(f"no slow test in {SLOW_TESTS}: they have to run")
    print(f"slow tests ok ({ran} files)")


def run_slow_tests_here() -> None:
    """The end of a test phase: every other test is through, so nothing runs beside them."""
    if os.environ.get(SLOW_TESTS_ELSEWHERE) == "1":
        print("=== slow tests: a job of their own runs them ===")
        return
    with timed("slow tests"):
        run_slow_tests()


def vitest_failed_files(report: Path, web: Path) -> list[str]:
    """The test files a ``--reporter=json`` vitest run failed, relative to ``web`` (posix)."""
    try:
        results = json.loads(report.read_text(encoding="utf-8")).get("testResults") or []
    except (OSError, ValueError, AttributeError):
        return []
    return [
        Path(os.path.relpath(r["name"], web)).as_posix()
        for r in results
        if isinstance(r, dict) and r.get("status") == "failed" and r.get("name")
    ]


def run_vitest(npm: str, web: Path, workers: str) -> None:
    """The panel suite; like pytest, a file that fails only under load (a slow CI runner
    ignores a click on a still-busy button) runs once more on its own, one worker, and only
    a file that fails again stops the release."""
    import tempfile

    with tempfile.TemporaryDirectory() as tmp:
        report = Path(tmp) / "vitest.json"
        full = subprocess.run(
            [npm, "test", "--", f"--maxWorkers={workers}", "--reporter=default", "--reporter=json",
             f"--outputFile={report}"],
            cwd=str(web),
        )
        if full.returncode == 0:
            return
        failed = vitest_failed_files(report, web)
    if not failed:
        raise SystemExit(f"vitest failed (exit {full.returncode}) with no failed test file to re-run; see above")
    if len(failed) > FLAKY_RERUN_MAX:
        raise SystemExit(f"{len(failed)} vitest files failed: too many to be flaky, not re-run; see above")
    print(f"=== vitest: running only the {len(failed)} failed test files again, one worker ===")
    alone = subprocess.run([npm, "test", "--", "--maxWorkers=1", *failed], cwd=str(web))
    if alone.returncode != 0:
        raise SystemExit(f"{len(failed)} vitest files failed again on their own (exit {alone.returncode})")
    print("The failed vitest files passed on their own: they only fail inside the full suite (see above).")


def install_test_requirements() -> None:
    # The build installs requirements.txt too, but only after this: a new
    # dependency would fail the suite here first. requirements-dev.txt adds pytest-xdist.
    print("=== dependencies (requirements-dev.txt) ===")
    with timed("pip (requirements-dev)"):
        subprocess.run(
            [sys.executable, "-m", "pip", "install", "-q", "-r", str(ROOT / "requirements-dev.txt")],
            check=True,
            cwd=str(ROOT),
        )


def run_regression_tests(part: str = "") -> None:
    """Refuse to bump/upload unless pytest + panel vitest are green. ``part``: only that one of
    TEST_PARTS (``checks``: ruff, vitest and Rust; ``pytest-N``: that share of the Python tests).

    1.2.133 shipped a SyntaxError in ``backend.agent.prompt`` because publish
    froze without running the suite. That module dropped out of the PYZ and
    every install crashed on boot.
    """
    checks, python_tests = part in ("", "checks"), part != "checks"
    install_test_requirements()
    if checks:
        with timed("ruff"):
            run_ruff()
    if python_tests:
        with timed("Ducky-Backend"):
            build_test_backend()
    web = ROOT / "ducky_app" / "frontend" / "ui_web" / "web"
    npm = shutil.which("npm")
    if not npm:
        raise SystemExit("npm not found — panel vitest is required before Store publish")
    # The panel suite goes first: it takes a couple of minutes, so a broken panel stops the
    # release before pytest. The git-ignored generated sources (Verse language assets,
    # bundled duckies, critical CSS) are made by predev/prebuild, never by `npm test`: a
    # fresh checkout or worktree failed 34 test files on a missing import before this ran.
    print("=== generated web sources (predev) ===")
    with timed("predev"):
        subprocess.run([npm, "run", "-s", "predev"], check=True, cwd=str(web))
    uefn = uefn_open()
    workers = pytest_workers(uefn)
    print(f"tests use {workers} workers ({os.cpu_count()} cores{', UEFN is open' if uefn else ''})")
    import retry_scope

    retry = None if part else retry_scope.retry_targets(ROOT)
    vitest_workers = workers
    env = pytest_env()
    if retry is not None:
        # A fix on top of a failed full run: never the whole suite again (see retry_scope).
        print(f"=== retry after {retry.since[:9]}: {len(retry.targets)} test targets, not the full suite ===")
        for target in retry.targets:
            print(f"  {target}")
        if retry.web_changed:
            print("=== vitest (panel): the fix changed the web panel ===")
            run_vitest(npm, web, vitest_workers)
        import tempfile

        import ran_tests

        with tempfile.TemporaryDirectory() as tmp:
            record, targets = Path(tmp, "retry.jsonl"), Path(tmp, "targets.txt")
            targets.write_text("\n".join(retry.targets) + "\n", encoding="utf-8")
            again = subprocess.run(pytest_argv(record, *in_parallel(workers), *NOT_SLOW, f"@{targets}"), cwd=str(ROOT), env=env)
            collected, ran = ran_tests.read(record)
        never_ran = collected - ran
        print(f"pytest: {len(collected)} collected, {len(ran)} ran")
        # Only slow tests to run again: nothing is left for this call (pytest's exit 5).
        only_slow = all(target.startswith(f"{SLOW_TESTS}/") for target in retry.targets)
        if never_ran or again.returncode != 0 and not (only_slow and again.returncode == 5):
            retry_scope.record_failure(ROOT, sorted({*(retry_scope.last_failed(ROOT) or retry.targets), *never_ran}))
            raise SystemExit(f"retry tests failed (exit {again.returncode})" + (f"; {named(never_ran)}" if never_ran else ""))
        run_cargo_tests()
        # All of them: the run that failed may have stopped before it came to them.
        run_slow_tests_here()
        retry_scope.clear(ROOT)
        print("regression tests ok (retry)")
        return
    if checks:
        print("=== vitest (panel) ===")
        with timed("vitest"):
            run_vitest(npm, web, vitest_workers)
    said = [part] if part else []
    if python_tests:
        print("=== pytest (required before Store publish) ===")
        said.append(run_every_test(workers, env, part))
        print(f"pytest: {said[-1]}")
    if checks:
        with timed("cargo test"):
            run_cargo_tests()
    run_slow_tests_here()
    retry_scope.clear(ROOT)
    print(f"regression tests ok: {', '.join(said)}")


def commit_release_version(version: str, platform: str = "all") -> bool:
    """Put a version GitHub published onto main (it can't push there itself), from a checkout of
    main, tagged for ``platform`` (one of RELEASE_PLATFORMS). Windows, Linux and macOS release
    on their own, so main may already hold this version or a newer one: then there is nothing
    to commit, and never a step back."""
    main_has = read_version()
    if parse_version_tuple(version) <= parse_version_tuple(main_has):
        print(f"main is at {main_has}: {version} needs no version commit")
        return False
    from commit_before_store import commit_and_push_before_publish

    notes = notes_from_git()
    write_version(version)
    commit_and_push_before_publish(ROOT, notes or f"Release desktop {version}.", release_tag_name(version, platform))
    return True


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, default=None, help="Skip build; publish this Setup exe")
    parser.add_argument("--notes", default="", help="Release notes for the in-app toast")
    parser.add_argument(
        "--notes-from-git",
        action="store_true",
        help="Without --notes: the first sentence of each commit since the last release",
    )
    parser.add_argument(
        "--notes-file",
        type=Path,
        default=None,
        help="JSON list of short changes for the What's new window: "
        f'[{{"kind": "fix", "text": "…"}}], kind new|improved|fix, at most {MAX_NOTE_ITEMS}, '
        f"each at most {MAX_NOTE_ITEM_CHARS} characters. Without it, --notes-from-git drafts them",
    )
    parser.add_argument("--version", default="", help="Override version (only with --no-bump)")
    parser.add_argument(
        "--set-version",
        default="",
        help="Build and publish this exact version instead of bumping patch (e.g. 1.1.0)",
    )
    parser.add_argument(
        "--no-bump",
        action="store_true",
        help="Do not bump/rebuild — publish existing Setup at current __version__",
    )
    parser.add_argument("--self-check", action="store_true", help="Run version helper asserts and exit")
    parser.add_argument("--print-version", action="store_true", help="Print __version__ and exit")
    parser.add_argument(
        "--slow-tests",
        action="store_true",
        help=f"Build the test backend, run the slow tests ({SLOW_TESTS}) and exit: the release's job of their own",
    )
    parser.add_argument(
        "--fetch-signing-key",
        action="store_true",
        help="Fetch the Store's signing public key into the app build and exit (build_all.ps1's first step)",
    )
    parser.add_argument(
        "--require-sign",
        action="store_true",
        help="Fail if Authenticode signing is not configured",
    )
    parser.add_argument(
        "--allow-unsigned",
        action="store_true",
        help="Let --phase upload publish an unsigned build on the stable channel",
    )
    parser.add_argument(
        "--build-only",
        action="store_true",
        help="Bump/build Setup.exe and stop (CI Azure sign, then --no-bump --exe)",
    )
    parser.add_argument(
        "--arm64-setup",
        action="store_true",
        help="After --phase build: sign and pack the arm64 build downloaded to dist/arm64 "
        "(the release's windows-arm64 job) as UEFN-Ducky-Setup-<v>-arm64.exe; upload sends it",
    )
    parser.add_argument(
        "--phase",
        choices=("test", "build", "upload"),
        default="",
        help="The default release in steps: test, then build (bump + Setup), then upload. "
        "Each refuses unless the step before passed on the same commit.",
    )
    parser.add_argument("--part", choices=TEST_PARTS, default="",
                        help="With --phase test: only this part (store-publish.yml runs them side by side)")
    parser.add_argument(
        "--no-commit",
        action="store_true",
        help="With --phase upload on GitHub: upload from the checked-out commit without committing "
        "or pushing the version (main takes pushes only from an admin; the PC commits it after)",
    )
    parser.add_argument(
        "--channel",
        choices=RELEASE_CHANNELS,
        default="stable",
        help="Store release record to write: stable (default; every client reads it and the apt/dnf "
        "repo swaps) or beta (a record no client reads since the Beta updates switch is gone)",
    )
    parser.add_argument(
        "--platform",
        choices=RELEASE_PLATFORMS,
        default="all",
        help="With --phase upload: release one build alone, the others keep the version they have",
    )
    parser.add_argument("--check-files", action="store_true",
                        help="Refuse unless every file of --platform's release is in dist, at this version; write their checksums")
    parser.add_argument("--both-chips", metavar="OS-PACKAGE", default="",
                        help="Print VERSION, SHA_X64 and SHA_ARM64 of the newest version both chips have (linux-appimage, macos-dmg)")
    parser.add_argument("--live-packages", type=Path, default=None, metavar="FOLDER",
                        help="Download the .deb and .rpm the Store serves for both chips (linux-repo.yml)")
    parser.add_argument("--publish-linux-repo", metavar="TAG", default="",
                        help="Upload dist/linux-repo and switch the site to it; TAG makes this upload's names its own")
    args = parser.parse_args()

    if args.self_check:
        _self_check()
        return
    if args.print_version:
        print(read_version())
        return
    if args.slow_tests:
        install_test_requirements()
        with timed("Ducky-Backend"):
            build_test_backend()
        run_slow_tests()
        return
    if args.fetch_signing_key:
        preflight_store_signing_key()
        return
    if args.check_files:
        check_files(args.platform, read_version())
        return
    if args.both_chips:
        version, shas = both_chips(ensure_store_env(require_key=False)[0], *args.both_chips.split("-", 1))
        print(f"VERSION={version}\nSHA_X64={shas['x64']}\nSHA_ARM64={shas['arm64']}")
        return
    if args.live_packages is not None:
        live_packages(ensure_store_env(require_key=False)[0], args.live_packages)
        return
    if args.publish_linux_repo:
        base, key = ensure_store_env()
        newest = max((v for v in (fetch_store_version(base, f"linux-{arch}") for arch in ("x64", "arm64")) if v), key=parse_version_tuple)
        if publish_linux_repo(base, key, newest, tag=args.publish_linux_repo) is None:
            raise SystemExit(f"{LINUX_REPO} has no repo files")
        return
    if args.arm64_setup:
        preflight_signing(require=args.require_sign)
        print(f"BUILT={build_arm64_setup(read_version(), require_sign=args.require_sign)}")
        return

    if args.phase != "upload":
        preflight_store_signing_key()
        preflight_signing(require=args.require_sign)

    drafted_notes = args.notes_from_git and not args.notes.strip() and args.notes_file is None
    if args.notes_from_git and not args.notes.strip():
        args.notes = notes_from_git()
        print(f"notes: {args.notes or '(no commits since the last release)'}")

    args.note_items = []
    if args.notes_file is not None:
        args.note_items = load_note_items(args.notes_file)
    elif args.notes_from_git:
        args.note_items, left_out = short_note_items(commit_subjects_since_release())
        for text in left_out:
            print(f"  not in What's new (over {MAX_NOTE_ITEM_CHARS} characters or past {MAX_NOTE_ITEMS}): {text}")
    for item in args.note_items:
        print(f"  What's new · {item['kind']}: {item['text']}")

    phase = args.phase
    if args.platform != "all" and phase != "upload":
        raise SystemExit("--platform goes with --phase upload.")
    if args.platform not in ("all", "windows-x64"):
        # Their tests and builds are jobs of the GitHub run (github_builds.gate), which has no
        # Windows test or build record.
        if not args.no_commit:
            raise SystemExit(f"--platform {args.platform} runs on GitHub: it goes with --no-commit.")
        _load_dotenv()
        base, key = ensure_store_env()
        publish_platform(base, key, args.platform, read_version(), args.notes or "", args.note_items, args.channel)
        return
    if phase and (args.no_bump or args.exe is not None or args.build_only):
        raise SystemExit("--phase is the default release (bump, build, upload) in steps; "
                         "it does not pair with --no-bump, --exe or --build-only.")
    if phase and phase != "build" and (args.set_version or "").strip():
        raise SystemExit("--set-version goes with --phase build (the step that writes the version).")
    if args.no_commit and phase != "upload":
        raise SystemExit("--no-commit goes with --phase upload (the step that commits the version).")
    if args.part and phase != "test":
        raise SystemExit("--part goes with --phase test.")
    if args.part and os.environ.get(SLOW_TESTS_ELSEWHERE) != "1":
        raise SystemExit(f"No part runs the slow tests: --part needs a job of their own beside it and {SLOW_TESTS_ELSEWHERE}=1.")
    built: dict = {}
    if phase == "test" and _tested_sha() == _head():
        # A release run again after a later step failed: its tests already passed on this commit.
        print(f"TESTED={_head()} (already passed on this commit)")
        return
    if phase == "test":
        if args.part in ("", "checks"):
            with timed("security gate"):
                run_security_gate()
        with timed(f"tests ({args.part or 'all'})"):
            run_regression_tests(args.part)
        _record_tested(args.part)
        print(f"TESTED={_head()} {args.part}".rstrip())
        return
    if phase == "build":
        # No test guard here: the build runs beside the tests, and the upload checks both.
        if (done := _passed_here("built")) and Path(str(done.get("exe"))).is_file():
            # Same commit, Setup still on disk: the version the reset took back is put back.
            write_version(str(done["version"]))
            print(f"BUILT={done['version']} {done['exe']} (already built on this commit)")
            return
    elif phase == "upload":
        _require_tested()
        built = _require_phase("built", "build")
        refuse_unsigned_stable(built, args.channel, allow_unsigned=args.allow_unsigned)
        refuse_unsigned_files(built, args.channel, allow_unsigned=args.allow_unsigned)
    else:
        run_security_gate()
        run_regression_tests()

    _load_dotenv()
    base, key = ensure_store_env(require_key=phase != "build")

    if args.exe is not None and not args.no_bump:
        raise SystemExit(
            "--exe skips the rebuild, so it requires --no-bump.\n"
            "Default publish always bumps + builds Setup, then uploads."
        )
    if args.build_only and (args.no_bump or args.exe is not None):
        raise SystemExit("--build-only always builds Setup; omit --no-bump and --exe")
    if (args.version or "").strip() and not args.no_bump:
        raise SystemExit("--version only makes sense with --no-bump")

    set_version = (args.set_version or "").strip()
    if set_version:
        if args.no_bump:
            raise SystemExit(
                "--set-version builds a fresh Setup, so it cannot pair with --no-bump.\n"
                "To publish an already-built Setup at a given version use --no-bump --version."
            )
        try:
            parse_version_tuple(set_version)
        except ValueError as exc:
            raise SystemExit(f"--set-version: {exc}") from exc

    if phase == "upload":
        version = read_version()
        if version != built.get("version"):
            raise SystemExit(f"Refusing: the build step made {built.get('version')}, but the version here is {version}.")
        print(f"=== Upload {version} to Store ===")
    elif args.no_bump:
        version = (args.version or "").strip() or read_version()
        print(f"=== Publish without bump (version {version}) ===")
    elif set_version:
        # Patch bump can never cross a minor (1.0.660 → 1.0.661), so a minor/major
        # release has to write the version before an unbumped build.
        print("=== Publish to Store (explicit version) ===")
        print(f"  base: {base}")
        store_now = fetch_store_version(base)
        if store_now and parse_version_tuple(set_version) <= parse_version_tuple(store_now):
            raise SystemExit(
                f"Refusing publish: {set_version} is not newer than Store {store_now}."
            )
        before = read_version()
        write_version(set_version)
        version = build_setup(require_sign=args.require_sign, bump=False)
        print(f"  set {before} → {version}")
    else:
        print("=== Publish to Store (auto-bump) ===")
        print(f"  base: {base}")
        sync_local_at_least_store(base)
        before = read_version()
        version = build_setup(require_sign=args.require_sign)
        print(f"  bumped {before} → {version}")

    if phase == "build":
        exe_path = find_setup_exe(version, None)
        # Counted here, where the one-dir builds still exist (the upload job gets only the
        # Setups and the pack); the upload reads this list.
        with timed("count unsigned program files"):
            unsigned = unsigned_build_files(version, platform=args.platform)
        counted: dict[str, str] = {}
        if unsigned is None:
            print("=== unsigned program files: not counted (not a Windows PC) ===")
        else:
            print(f"=== {len(unsigned)} program file(s) of the build not signed ===")
            for name in unsigned:
                print(f"  unsigned: {name}")
            counted["unsigned"] = json.dumps(unsigned)
        _record_phase("built", version=version, exe=str(exe_path), signed="yes" if _signing_on() else "no",
                      **counted)
        print(f"BUILT={version} {exe_path}")
        return

    if args.build_only:
        if args.exe is not None:
            raise SystemExit("--build-only cannot pair with --exe")
        exe_path = find_setup_exe(version, None)
        print(f"build-only {exe_path}")
        print(f"VERSION={version}")
        return

    # Notes written for exactly this version replace the drafts from commit subjects.
    if drafted_notes and (written := written_notes(version)):
        args.notes, args.note_items = written
        print(f"notes written for {version} ({WRITTEN_NOTES}): {args.notes}")
        for item in args.note_items:
            print(f"  What's new · {item['kind']}: {item['text']}")

    if args.no_commit:
        print("not committing the version here (--no-commit): it is committed after the upload")
    else:
        from commit_before_store import commit_and_push_before_publish

        commit_and_push_before_publish(ROOT, args.notes or f"Release desktop {version}.",
                                       release_tag_name(version, args.platform))
    if phase == "upload" and not args.no_commit:
        # That commit moved HEAD: the same build still uploads when 'finish after a failed
        # upload' runs this phase again. Not when its rebase pulled in commits made since the
        # build (1.2.544's second upload moved onto one): nobody built or tested that commit,
        # and recording it had the next release skip its tests and reuse the old Setup.
        if _only_the_version_differs(str(built.get("sha"))):
            again = {"unsigned": str(built["unsigned"])} if "unsigned" in built else {}
            _record_phase(
                "built", version=str(built.get("version")), exe=str(built.get("exe")), signed=str(built.get("signed")),
                **again,
            )
            _record_tested()
        else:
            print("main moved during the release: this commit holds changes the build does not, "
                  "so it is not recorded as built or tested")

    exe_path = find_setup_exe(version, args.exe)
    # --no-bump / --exe: sign the Setup we are about to upload (payload already baked in).
    if args.no_bump:
        cmd = [sys.executable, str(ROOT / "release" / "sign_windows.py")]
        if args.require_sign:
            cmd.append("--require")
        cmd.append(str(exe_path))
        print("=== Authenticode sign (Setup) ===")
        subprocess.run(cmd, check=True, cwd=str(ROOT))
    digest = sha256_file(exe_path)
    size = exe_path.stat().st_size
    print(f"publishing {exe_path.name} ({size} bytes, sha256={digest[:12]}…)")
    print(f"  version: {version}")
    print(f"  base:    {base}")

    store = fetch_store_version(base)
    if store:
        try:
            if parse_version_tuple(version) <= parse_version_tuple(store):
                raise SystemExit(
                    f"Refusing publish: {version} is not newer than Store {store}. "
                    "Re-run without --no-bump so it auto-bumps."
                )
        except ValueError:
            pass

    print(f"  channel: {args.channel}")
    windows_alone = args.platform == "windows-x64"
    if windows_alone:
        require_store_with_chips(base)
    elif args.channel == "stable":
        linux_repo_files()  # refuse a bad Linux repo before the first upload, not after Windows is live
    uploaded = upload_app_release(base, key, exe_path)
    file_id = str(uploaded.get("fileId") or "")
    remote_sha = str(uploaded.get("sha256") or "").lower()
    if remote_sha and remote_sha != digest:
        raise SystemExit(f"Server sha256 mismatch: local={digest} remote={remote_sha}")
    # Relative only — uds_app_release rejects absolute off-site URLs.
    installer_url = f"/api/v1/files/{file_id}/content" if file_id else "/api/v1/files/app-release/latest"
    print(f"  uploaded fileId={file_id}")
    print(f"  installerUrl={installer_url}")
    update = upload_update_pack(base, key, version)
    if windows_alone:
        assets = [{"os": "windows", "arch": "x64", "package": "setup", "url": installer_url, "sha256": digest, "sig_url": ""}]
    else:
        assets = release_assets(base, key, version, installer_url, digest)
        publish_linux_repo(base, key, version, channel=args.channel)

    release = {
        "channel": args.channel,
        "version": version,
        "installerUrl": installer_url,
        "sha256": digest,
        "fileId": file_id,
        "size": size,
        "notes": args.notes or "",
        "items": getattr(args, "note_items", []),
        **({"update": update} if update else {}),
        **({"assets": assets} if assets else {}),
    }
    result = mcp_call(base, key, "uds_app_release", release)
    print(json.dumps(result, indent=2))
    released = result.get("payload") if isinstance(result.get("payload"), dict) else result
    if released.get("ok") is False or result.get("error"):
        raise SystemExit(released.get("error") or result.get("error") or "uds_app_release failed")
    if store:
        prev = released.get("previous") if isinstance(released.get("previous"), dict) else {}
        prev_ver = str(prev.get("version") or "").strip()
        prev_fid = str(prev.get("fileId") or prev.get("file_id") or "").strip()
        if prev_ver == store and not prev_fid:
            raise SystemExit(
                f"Refusing: predecessor {store} has no installer file_id in history"
            )
    if update and not released.get("updatePack"):
        print(
            "WARNING: the Store kept no update pack (uefn-ducky-store older than 0.3.9?): "
            "installed copies of this version update with Setup."
        )
    if windows_alone and args.channel == "stable":
        release_live(base, "windows-x64", version, lambda: mcp_call(base, key, "uds_app_release", release))
    print(f"ok — {args.channel} {'Windows x64' if windows_alone else 'desktop'} apps will see {version} via collect/app-version")
    publish_panel_bundle(version)


def publish_panel_bundle(version: str) -> None:
    """Stage the phone panel that matches this desktop build into the plugin.

    Direct Remote View serves the panel from the tenant's own platform, inside
    plugin-uefn-ducky. The EXE build already produced web/dist for this exact
    version, so this is a copy. Publishing it is the plugin release, which is a
    separate repo and key — this prints the command rather than running it.
    A failure here is reported, not fatal: phones keep the panel already published.
    """
    script = Path(__file__).resolve().parent / "publish_panel.py"
    if not script.is_file():
        print("panel: release/publish_panel.py missing — skipped", file=sys.stderr)
        return
    print(f"panel: staging {version} into the site plugin…")
    proc = subprocess.run([sys.executable, str(script), "--no-build"], cwd=str(script.parent.parent))
    if proc.returncode != 0:
        print(
            "panel: staging FAILED — phones keep the previous panel until "
            f"`py release/publish_panel.py --no-build` succeeds for {version}",
            file=sys.stderr,
        )
        return
    print(f"panel: {version} staged — publish it with the plugin release:")
    print("  bash plugins/tooling/scripts/release.sh plugins/plugin-uefn-ducky --docker --upload --approve")


def hold_release_lock(path: Path):
    """Take this checkout's release lock for the life of the process, or exit.

    Two releases in one checkout each bump __version__: on Oct 26 one built 1.2.437
    while the other bumped to 1.2.438 under it, and the first failed with 'Installer
    did not produce UEFN-Ducky-Setup-1.2.437.exe'. The OS drops the lock when the
    process ends, so a crashed run never leaves it held."""
    path.parent.mkdir(parents=True, exist_ok=True)
    handle = open(path, "a+b")
    try:
        if sys.platform == "win32":
            import msvcrt

            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        handle.close()
        raise SystemExit(f"Another release is already running in {ROOT} - wait for it to finish.")
    return handle


if __name__ == "__main__":
    _lock = hold_release_lock(ROOT / "dist" / ".publish_app.lock")
    main()
