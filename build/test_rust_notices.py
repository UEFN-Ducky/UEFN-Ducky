"""THIRD_PARTY_RUST.txt: each crate's licence text, mxc-sdk's MIT text though its package has none."""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import rust_notices as rn  # noqa: E402


def test_each_crate_carries_its_own_licence_text_and_no_local_path(tmp_path: Path) -> None:
    serde = tmp_path / "registry" / "serde-1.0.0"
    serde.mkdir(parents=True)
    (serde / "Cargo.toml").write_text("[package]\n", encoding="utf-8")
    (serde / "LICENSE-MIT").write_text("MIT text of serde", encoding="utf-8")
    (serde / "LICENSE-APACHE").write_text("Apache text of serde", encoding="utf-8")
    mxc = tmp_path / "vendor" / "mxc-sdk"
    mxc.mkdir(parents=True)
    (mxc / "Cargo.toml").write_text("[package]\n", encoding="utf-8")
    bare = tmp_path / "registry" / "bare-0.1.0"
    bare.mkdir(parents=True)
    rows = [
        {"name": "mxc-sdk", "version": "1.2.0", "license": "MIT", "manifest_path": str(mxc / "Cargo.toml"), "repository": "https://github.com/microsoft/mxc"},
        {"name": "serde", "version": "1.0.0", "license": "MIT OR Apache-2.0", "manifest_path": str(serde / "Cargo.toml")},
        {"name": "bare", "version": "0.1.0", "license": "ISC", "manifest_path": str(bare / "Cargo.toml")},
    ]
    text = rn.render(rows)
    assert "mxc-sdk 1.2.0 | MIT" in text and "Copyright (c) Microsoft Corporation." in text
    assert "MIT text of serde" in text and "Apache text of serde" in text
    assert "carries no licence file. Its licence: ISC" in text
    assert str(tmp_path) not in text, "no local path goes into the notices"


def test_every_platform_build_writes_the_notices() -> None:
    text = (Path(__file__).resolve().parent / "build_exes.py").read_text(encoding="utf-8")
    win = text[text.index("def main() -> int:"):]
    linux = text[text.index("def main_linux("): text.index("def mac_names(")]
    mac = text[text.index("def main_macos("): text.index("def main() -> int:")]
    assert "write_rust_notices(wrote)" in win
    assert "write_rust_notices(out)" in linux
    assert 'write_rust_notices(out / "Contents" / "Resources")' in mac


def test_the_app_folder_gets_the_file(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setattr(rn, "packages", lambda _workspace=None: [])
    dest = rn.write(tmp_path / "UEFN Ducky.app" / "Contents" / "Resources")
    assert dest.name == rn.NAME and dest.read_text(encoding="utf-8").startswith("Third-party Rust crates")
