"""Local Daily Security Check: secrets + dep CVEs for the EXE and org plugins.

Mirrors .github/workflows/security.yml (gitleaks + pip-audit + npm audit + cargo audit).
``release/publish_app.py`` runs this with ``--app-only`` and refuses to
bump or upload when it exits 1. npm audit includes devDependencies — the
same set ``npm install`` prints.

  py -3 scripts/check_security.py
  py -3 scripts/check_security.py --app-only
  py -3 scripts/check_security.py --self-check
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import tomllib
import urllib.request
import zipfile
from pathlib import Path

RELEASE = Path(__file__).resolve().parents[1]
PLUGINS_ROOT = RELEASE.parent / "uefn-plugins"
GITLEAKS_VERSION = "8.30.1"
# From the release's gitleaks_8.30.1_checksums.txt; a download that differs is refused.
GITLEAKS_SHA256 = {
    "windows_x64.zip": "d29144deff3a68aa93ced33dddf84b7fdc26070add4aa0f4513094c8332afc4e",
    "windows_arm64.zip": "b95f5e4f5c425cedca7ee203d9afd29597e692c4924a12ed42f970537c72cc0f",
    "linux_x64.tar.gz": "551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb",
    "linux_arm64.tar.gz": "e4a487ee7ccd7d3a7f7ec08657610aa3606637dab924210b3aee62570fb4b080",
    "darwin_x64.tar.gz": "dfe101a4db2255fc85120ac7f3d25e4342c3c20cf749f2c20a18081af1952709",
    "darwin_arm64.tar.gz": "b40ab0ae55c505963e365f271a8d3846efbc170aa17f2607f13df610a9aeb6a5",
}
# Same pin as security.yml's cargo-audit job.
CARGO_AUDIT_VERSION = "0.22.2"
TOOLS = Path(os.environ.get("LOCALAPPDATA") or tempfile.gettempdir()) / "UEFN-Ducky" / "tools"


def _req_pins(text: str) -> list[str]:
    out: list[str] = []
    for line in text.splitlines():
        s = line.strip()
        if not s or s.startswith("#") or s.startswith("-r ") or "git+" in s:
            continue
        out.append(s)
    return list(dict.fromkeys(out))


def _plugin_dirs(root: Path) -> list[Path]:
    if not root.is_dir():
        return []
    return [
        p
        for p in sorted(root.iterdir())
        if p.is_dir()
        and (p.name.startswith("uefn-plugin-") or p.name.startswith("uefn-skill-"))
    ]


def _targets(*, app_only: bool) -> list[tuple[str, Path]]:
    found = [("UEFN-Ducky", RELEASE)]
    if not app_only:
        found.extend((p.name, p) for p in _plugin_dirs(PLUGINS_ROOT))
    return found


def _gitleaks_asset(system: str, machine: str) -> str:
    """The release archive's suffix for this OS and CPU (a GITLEAKS_SHA256 key)."""
    os_name = {"windows": "windows", "linux": "linux", "darwin": "darwin"}.get(system.lower())
    arch = "arm64" if machine.lower() in ("arm64", "aarch64") else "x64"
    if not os_name:
        raise SystemExit(f"no gitleaks build for {system}: install gitleaks on PATH")
    return f"{os_name}_{arch}.{'zip' if os_name == 'windows' else 'tar.gz'}"


def _ensure_gitleaks() -> Path:
    exe_name = "gitleaks.exe" if os.name == "nt" else "gitleaks"
    cached = TOOLS / exe_name
    on_path = shutil.which("gitleaks")
    if on_path:
        return Path(on_path)
    if cached.is_file():
        return cached
    TOOLS.mkdir(parents=True, exist_ok=True)
    asset = _gitleaks_asset(platform.system(), platform.machine())
    archive = f"gitleaks_{GITLEAKS_VERSION}_{asset}"
    url = f"https://github.com/gitleaks/gitleaks/releases/download/v{GITLEAKS_VERSION}/{archive}"
    dest = TOOLS / archive
    urllib.request.urlretrieve(url, dest)
    try:
        if hashlib.sha256(dest.read_bytes()).hexdigest() != GITLEAKS_SHA256[asset]:
            raise SystemExit(f"{archive} does not match its pinned sha256: refusing to run it")
        if asset.endswith(".zip"):
            with zipfile.ZipFile(dest) as zf:
                zf.extract(exe_name, TOOLS)
        else:
            import tarfile

            with tarfile.open(dest) as tf:
                tf.extract(exe_name, TOOLS, filter="data")
            cached.chmod(0o755)
    finally:
        dest.unlink(missing_ok=True)
    return cached


# Seconds per PyPI request. pip-audit's default 15 failed the release twice on one slow reply.
PIP_AUDIT_TIMEOUT = "60"


def _ensure_pip_audit() -> None:
    try:
        import pip_audit  # noqa: F401
    except ImportError:
        subprocess.check_call(
            [sys.executable, "-m", "pip", "install", "--upgrade", "pip", "pip-audit"]
        )


def _run(cmd: list[str], *, cwd: Path) -> tuple[int, str]:
    proc = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    out = (proc.stdout or "") + (proc.stderr or "")
    return proc.returncode, out.strip()


def _gitleaks(root: Path, exe: Path) -> tuple[str, bool]:
    cmd = [str(exe), "detect", "--source", ".", "--verbose", "--redact"]
    cfg = RELEASE / ".gitleaks.toml"
    if cfg.is_file():
        cmd.extend(["--config", str(cfg)])
    code, out = _run(cmd, cwd=root)
    if code == 0:
        return "ok", True
    return out or f"exit {code}", False


def _pip_audit(root: Path) -> tuple[str, bool]:
    srcs = [p for p in (root / "requirements.txt", root / "requirements-dev.txt") if p.is_file()]
    if not srcs:
        return "skip (no requirements)", True
    pins: list[str] = []
    for src in srcs:
        pins.extend(_req_pins(src.read_text(encoding="utf-8")))
    pins = list(dict.fromkeys(pins))
    if not pins:
        return "skip (no PyPI pins)", True
    with tempfile.NamedTemporaryFile(
        "w", encoding="utf-8", suffix=".txt", delete=False
    ) as fh:
        fh.write("\n".join(pins) + "\n")
        req = Path(fh.name)
    try:
        code, out = _run(
            [sys.executable, "-m", "pip_audit", "--timeout", PIP_AUDIT_TIMEOUT, "-r", str(req)], cwd=root
        )
    finally:
        req.unlink(missing_ok=True)
    if code == 0:
        return "ok", True
    return out or f"exit {code}", False


def _venv_audit(root: Path) -> tuple[str, bool]:
    """Audit what the build venv really holds: ``-r`` resolves ``>=`` to the newest
    release, so it stays green while an old, vulnerable copy sits in the venv and ships."""
    site = root / ".venv" / "Lib" / "site-packages"
    if not site.is_dir():
        return "skip (no .venv)", True
    code, out = _run(
        [sys.executable, "-m", "pip_audit", "--timeout", PIP_AUDIT_TIMEOUT, "--path", str(site), "--skip-editable"], cwd=root
    )
    if code == 0:
        return "ok", True
    return out or f"exit {code}", False


def _npm_targets(root: Path) -> list[Path]:
    """package.json files to audit. A vendored bundle without a lockfile ships prebuilt
    with no installed dependencies, so there is nothing for npm audit to read."""
    return sorted(
        p
        for p in root.rglob("package.json")
        if "node_modules" not in p.parts
        and not ("vendor" in p.parts and not (p.parent / "package-lock.json").is_file())
    )


def _npm_summary(raw: str) -> str:
    data = json.loads(raw)
    counts = data.get("metadata", {}).get("vulnerabilities") or {}
    roots: list[str] = []
    for name, info in (data.get("vulnerabilities") or {}).items():
        via = info.get("via") or []
        if any(isinstance(item, dict) for item in via):
            roots.append(f"{name} ({info.get('severity', '?')})")
    parts = [f"{k}={v}" for k, v in counts.items() if v]
    line = ", ".join(parts) or "issues"
    if roots:
        line += " — " + ", ".join(sorted(roots))
    return line


# Advisories let through with a WARNING on every run, and only while `npm audit --omit=dev`
# is clean: the package is in build and test tools, not in what ships. Remove an entry as
# soon as its package publishes a fix.
ALLOWED_DEV_ADVISORIES = {
    # picomatch <=4.0.7, ReDoS on a hostile glob. No fixed version on Nov 17 2026 (4.0.7 is
    # the newest); it comes in through vite, vitest and typescript-eslint only.
    "GHSA-fc5q-39xc-vjpf": "picomatch has no fixed version yet",
}


def _npm_advisories(raw: str) -> set[str]:
    """The advisory ids (GHSA-...) an ``npm audit --json`` report names."""
    ids: set[str] = set()
    for info in (json.loads(raw).get("vulnerabilities") or {}).values():
        for item in info.get("via") or []:
            if isinstance(item, dict):
                ids.add(str(item.get("url") or "").rstrip("/").rsplit("/", 1)[-1] or f"source-{item.get('source')}")
    return ids


def _npm_audit(root: Path) -> tuple[str, bool]:
    pkgs = _npm_targets(root)
    if not pkgs:
        return "skip (no package.json)", True
    npm = shutil.which("npm")
    if not npm:
        return "npm not on PATH", False
    failed: list[str] = []
    allowed: list[str] = []
    ok_n = 0
    for pkg in pkgs:
        # Full tree, including devDependencies. --omit=dev hid the critical
        # vitest/vite findings npm install itself reports.
        code, out = _run([npm, "audit", "--json"], cwd=pkg.parent)
        if code == 0:
            ok_n += 1
            continue
        rel = pkg.parent.relative_to(root) if pkg.parent != root else Path(".")
        out = out[out.find("{"): out.rfind("}") + 1] or out  # npm's own notices around the report
        try:
            ids = _npm_advisories(out)
        except (json.JSONDecodeError, TypeError, AttributeError):
            ids = set()
        if ids and ids <= set(ALLOWED_DEV_ADVISORIES) and _run([npm, "audit", "--omit=dev", "--json"], cwd=pkg.parent)[0] == 0:
            ok_n += 1
            allowed += [f"{rel}: {i} ({ALLOWED_DEV_ADVISORIES[i]})" for i in sorted(ids)]
            continue
        try:
            detail = _npm_summary(out)
        except (json.JSONDecodeError, TypeError, KeyError):
            detail = out.splitlines()[-1] if out else f"exit {code}"
        failed.append(f"{rel}: {detail}")
    if not failed:
        warning = f" WARNING: allowed, build and test tools only: {'; '.join(allowed)}" if allowed else ""
        return f"ok ({ok_n}){warning}", True
    return "\n".join(failed), False


# RustSec ids let through on every run, each with why. Remove an entry once a fixed
# version is in Cargo.lock.
ALLOWED_CARGO_ADVISORIES: dict[str, str] = {}

# cargo audit's warnings (unmaintained, unsound, yanked) never fail it. The ones looked at, by
# RustSec id (a yanked crate has none: its name), each with why it stays. Any other is printed
# as new. Remove an entry when its crate leaves Cargo.lock.
KNOWN_CARGO_WARNINGS: dict[str, str] = {
    # tao >=0.37.2 has the fix; we are on 0.34, so it needs a build and a look at its change notes.
    "RUSTSEC-2026-0717": "Linux only, when no X11 display opens; fixed in tao 0.37.2, a major step",
    "RUSTSEC-2024-0429": "Linux only, in glib's VariantStrIter, which our code never uses; gtk 0.18 needs glib 0.18",
    "RUSTSEC-2026-0097": "rand 0.7.3 only, from wry's Android part, which we don't build",
    "RUSTSEC-2025-0057": "fxhash, from wry's Android part, which we don't build",
    "RUSTSEC-2026-0543": "chrono, no successor version; watch mxc-sdk and lopdf for a move to another crate",
    "RUSTSEC-2026-0192": "ttf-parser, no successor version; watch ab_glyph for a move to skrifa",
    # zbus 6 took these three in: they go once keyring, ksni and rfd use it.
    "RUSTSEC-2026-0370": "zvariant, Linux only; watch keyring, ksni and rfd for zbus 6",
    "RUSTSEC-2026-0371": "zbus_names, Linux only; watch keyring, ksni and rfd for zbus 6",
    "RUSTSEC-2026-0372": "zvariant_derive, runs while building; watch keyring, ksni and rfd for zbus 6",
    "RUSTSEC-2024-0436": "paste, runs while building; watch tokenizers",
    "RUSTSEC-2024-0370": "proc-macro-error, runs while building; from gtk 0.18's macros",
}

# One target per system we ship. A crate no `cargo tree` of these lists (a test, build or
# macro crate, or one for Android) is not in what users run.
SHIPPED_TARGETS = ("x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu", "x86_64-apple-darwin")


def _cargo_targets(root: Path) -> list[Path]:
    """Cargo.lock files that ship: not build output, not a vendored crate (its own lock
    never builds; the workspace lock above it pins what does)."""
    skip = {"target", "vendor", "node_modules", ".git"}
    return sorted(p for p in root.rglob("Cargo.lock") if not skip & set(p.relative_to(root).parts))


def _ensure_cargo_audit() -> str | None:
    """cargo-audit at the pinned version (installed once into cargo's bin), or None."""
    cargo = shutil.which("cargo")
    if not cargo:
        return None
    code, out = _run([cargo, "audit", "--version"], cwd=RELEASE)
    if code != 0 or CARGO_AUDIT_VERSION not in out:
        subprocess.check_call([cargo, "install", "cargo-audit", "--version", CARGO_AUDIT_VERSION, "--locked"])
    return cargo


def _cargo_shipped(cwd: Path) -> set[tuple[str, str]] | None:
    """(name, version) of every crate linked into what we ship, or None when cargo can't say."""
    cargo = shutil.which("cargo") or "cargo"
    shipped: set[tuple[str, str]] = set()
    for target in SHIPPED_TARGETS:
        code, out = _run([cargo, "tree", "--workspace", "--locked", "--target", target,
                          "-e", "no-dev,no-build,no-proc-macro", "--prefix", "none"], cwd=cwd)
        if code != 0:
            return None
        for line in out.splitlines():
            words = line.split()
            if len(words) > 1 and words[1].startswith("v"):
                shipped.add((words[0], words[1][1:]))
    return shipped


def _cargo_warnings(raw: str, lock_text: str, shipped: set[tuple[str, str]] | None) -> tuple[list[str], int, list[str]]:
    """From a ``cargo audit --json`` report: one line per warning (shipping ones first), how
    many ship, and the ones KNOWN_CARGO_WARNINGS doesn't name."""
    parents: dict[tuple[str, str], set[str]] = {}
    packages = tomllib.loads(lock_text).get("package", [])
    versions: dict[str, list[str]] = {}
    for p in packages:
        versions.setdefault(p["name"], []).append(p["version"])
    for p in packages:
        for dep in p.get("dependencies", []):
            name, _, rest = dep.partition(" ")
            for version in [rest.split()[0]] if rest else versions.get(name, []):
                parents.setdefault((name, version), set()).add(p["name"])
    rows: list[tuple[bool, str]] = []
    new: list[str] = []
    for kind, items in (json.loads(raw).get("warnings") or {}).items():
        for item in items:
            pkg = (item["package"]["name"], item["package"]["version"])
            rid = (item.get("advisory") or {}).get("id") or pkg[0]
            ships = shipped is not None and pkg in shipped
            where = "ships" if ships else "does not ship" if shipped is not None else "ships: unknown"
            via = ", ".join(sorted(parents.get(pkg, ()))) or "?"
            label = f"{pkg[0]} {pkg[1]}: {kind}" + (f" {rid}" if rid != pkg[0] else "")
            why = KNOWN_CARGO_WARNINGS.get(rid)
            rows.append((not ships, f"{label}, {where}, from {via}" + (f" ({why})" if why else "")))
            if not why:
                new.append(label)
    return [line for _, line in sorted(rows)], sum(not hidden for hidden, _ in rows), sorted(new)


def _cargo_audit(root: Path) -> tuple[str, bool]:
    locks = _cargo_targets(root)
    if not locks:
        return "skip (no Cargo.lock)", True
    cargo = _ensure_cargo_audit()
    if not cargo:
        return "cargo not on PATH", False
    ignore = [arg for rid in sorted(ALLOWED_CARGO_ADVISORIES) for arg in ("--ignore", rid)]
    failed: list[str] = []
    lines: list[str] = []
    new: list[str] = []
    ship_n = 0
    ships_known = True
    for lock in locks:
        cmd = [cargo, "audit", "--file", str(lock), *ignore]
        code, out = _run([*cmd, "--json"], cwd=lock.parent)
        if code != 0:
            code, out = _run(cmd, cwd=lock.parent)  # the same report, readable
            failed.append(f"{lock.relative_to(root).as_posix()}:\n{out or f'exit {code}'}")
            continue
        shipped = _cargo_shipped(lock.parent)
        ships_known = ships_known and shipped is not None
        report = out[out.find("{"): out.rfind("}") + 1]  # cargo's own notices around the report
        found, ships, unknown = _cargo_warnings(report, lock.read_text(encoding="utf-8"), shipped)
        lines += found
        new += unknown
        ship_n += ships
    if failed:
        return "\n".join(failed), False
    msg = f"ok ({len(locks)}), {len(lines)} warnings ({ship_n if ships_known else 'unknown how many'} ship)"
    msg += "".join(f"\n    {line}" for line in lines)
    notes = [f"allowed: {', '.join(sorted(ALLOWED_CARGO_ADVISORIES))}"] if ALLOWED_CARGO_ADVISORIES else []
    notes += [f"new, look at each: {'; '.join(new)}"] if new else []
    return msg + (f"\n    WARNING: {'. '.join(notes)}" if notes else ""), True


def _self_check() -> None:
    assert _req_pins("# a\nmcp>=1\ntoon @ git+https://x\n-r other.txt\n") == ["mcp>=1"]
    assert _gitleaks_asset("Windows", "AMD64") == "windows_x64.zip"
    assert _gitleaks_asset("Darwin", "arm64") == "darwin_arm64.tar.gz"
    assert _gitleaks_asset("Linux", "aarch64") == "linux_arm64.tar.gz"
    assert all(_gitleaks_asset(s, m) in GITLEAKS_SHA256 for s in ("Windows", "Linux", "Darwin") for m in ("x86_64", "arm64"))
    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        (root / "uefn-plugin-x").mkdir()
        (root / "uefn-skill-y").mkdir()
        (root / "ignore-me").mkdir()
        names = [p.name for p in _plugin_dirs(root)]
        assert names == ["uefn-plugin-x", "uefn-skill-y"], names
    sample = json.dumps(
        {
            "metadata": {"vulnerabilities": {"high": 1, "moderate": 2, "total": 3}},
            "vulnerabilities": {
                "brace-expansion": {"severity": "high", "via": [{"source": 1}]},
                "monaco-languageclient": {"severity": "moderate", "via": ["dompurify"]},
            },
        }
    )
    assert "brace-expansion (high)" in _npm_summary(sample)
    assert "monaco-languageclient" not in _npm_summary(sample)
    report = json.dumps({"vulnerabilities": {
        "picomatch": {"via": [{"source": 1, "url": "https://github.com/advisories/GHSA-fc5q-39xc-vjpf"}]},
        "vite": {"via": ["picomatch"]}}})
    assert _npm_advisories(report) == {"GHSA-fc5q-39xc-vjpf"} <= set(ALLOWED_DEV_ADVISORIES)
    other = json.dumps({"vulnerabilities": {"x": {"via": [{"url": "https://github.com/advisories/GHSA-aaaa-bbbb-cccc"}]}}})
    assert not _npm_advisories(other) <= set(ALLOWED_DEV_ADVISORIES)  # any other advisory still fails
    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        for rel in ("package.json", "vendor/bundle/package.json", "vendor/locked/package.json"):
            (root / rel).parent.mkdir(parents=True, exist_ok=True)
            (root / rel).write_text("{}", encoding="utf-8")
        (root / "vendor/locked/package-lock.json").write_text("{}", encoding="utf-8")
        got = [p.parent.relative_to(root).as_posix() for p in _npm_targets(root)]
        assert got == [".", "vendor/locked"], got
        assert _venv_audit(root) == ("skip (no .venv)", True)
    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        for rel in ("native_launcher/Cargo.lock", "native_launcher/vendor/sdk/Cargo.lock", "target/x/Cargo.lock"):
            (root / rel).parent.mkdir(parents=True, exist_ok=True)
            (root / rel).write_text("", encoding="utf-8")
        got = [p.relative_to(root).as_posix() for p in _cargo_targets(root)]
        assert got == ["native_launcher/Cargo.lock"], got
        assert _cargo_audit(Path(td) / "none") == ("skip (no Cargo.lock)", True)
    report = json.dumps({"warnings": {"yanked": [{"package": {"name": "a-crate", "version": "1.0.0"}, "advisory": None}]}})
    lock = (
        '[[package]]\nname = "app"\nversion = "0.1.0"\ndependencies = ["a-crate 1.0.0"]\n'
        '[[package]]\nname = "a-crate"\nversion = "1.0.0"\n'
        '[[package]]\nname = "a-crate"\nversion = "2.0.0"\n'
    )
    row = "a-crate 1.0.0: yanked"
    assert _cargo_warnings(report, lock, {("a-crate", "1.0.0")}) == ([f"{row}, ships, from app"], 1, [row])
    assert _cargo_warnings(report, lock, {("a-crate", "2.0.0")}) == ([f"{row}, does not ship, from app"], 0, [row])
    assert _cargo_warnings(report, lock, None)[0] == [f"{row}, ships: unknown, from app"]
    assert _cargo_warnings('{"warnings": {}}', lock, set()) == ([], 0, [])
    print("self-check: ok")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app-only", action="store_true")
    parser.add_argument("--self-check", action="store_true")
    args = parser.parse_args()
    if args.self_check:
        _self_check()
        return 0

    _self_check()
    exe = _ensure_gitleaks()
    _ensure_pip_audit()
    targets = _targets(app_only=args.app_only)
    if not args.app_only and len(targets) < 2:
        print(f"WARN: no plugin clones under {PLUGINS_ROOT}", file=sys.stderr)

    failed: list[str] = []
    warned: list[str] = []
    for name, root in targets:
        print(f"== {name}")
        checks = (
            ("gitleaks", lambda: _gitleaks(root, exe)),
            ("pip-audit", lambda: _pip_audit(root)),
            ("venv-audit", lambda: _venv_audit(root)),
            ("npm-audit", lambda: _npm_audit(root)),
            ("cargo-audit", lambda: _cargo_audit(root)),
        )
        for label, fn in checks:
            msg, ok = fn()
            print(f"  {label}: {msg if ok else 'FAIL'}")
            if not ok:
                print(msg)
                failed.append(f"{name}/{label}")
            elif "WARNING:" in msg:
                warned.append(f"{name}/{label}:{msg.split('WARNING:', 1)[1]}")
        print()

    print(f"scanned {len(targets)} repos ({'app only' if args.app_only else 'app + org plugins'})")
    if failed:
        print("FAIL: " + ", ".join(failed))
        return 1
    for line in warned:
        print(f"WARNING: {line}")
    print("ok: no secrets, no known dep CVEs" + (f", {len(warned)} warned about above" if warned else ""))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
