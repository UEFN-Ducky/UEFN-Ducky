"""Skill pack archives: the size cap and what an update keeps."""

from __future__ import annotations

import zipfile

import pytest

from backend.skills import archive


def _zip(path, refs: dict[str, str], extra: dict[str, bytes] | None = None):
    with zipfile.ZipFile(path, "w") as zf:
        zf.writestr(archive.PACK_FILE, "---\nname: demo\n---\n# Demo\n")
        for name, text in refs.items():
            zf.writestr(f"{archive.REFERENCES_DIR}/{name}", text)
        for name, data in (extra or {}).items():
            zf.writestr(name, data)
    return path


def test_a_member_over_two_megabytes_is_refused(tmp_path) -> None:
    big = _zip(tmp_path / "big.zip", {"a.md": "ok"}, {f"{archive.REFERENCES_DIR}/huge.md": b"x" * (archive._MAX_MEMBER_BYTES + 1)})
    with pytest.raises(ValueError, match="over 2 MB"):
        archive.validate_skill_pack_archive(big)


def test_an_update_drops_the_references_the_new_pack_left_out(tmp_path, monkeypatch) -> None:
    packs = tmp_path / "packs"
    monkeypatch.setattr(archive, "appdata_skill_packs_dir", lambda: packs)
    monkeypatch.setattr(archive, "plugin_owner_for_skill", lambda _id: None)
    monkeypatch.setattr(archive, "_is_bundled_pack_id", lambda _id: False)
    monkeypatch.setattr(archive, "load_pack_manifest", lambda _id: {})
    monkeypatch.setattr(archive, "_skills_changed", lambda: None)
    first = _zip(tmp_path / "v1.zip", {"keep.md": "k", "gone.md": "g"})
    assert archive.import_skill_pack_from_zip(first, pack_id="demo", source="store")["ok"]
    refs = packs / "demo" / archive.REFERENCES_DIR
    mine = refs / "mine.md"
    mine.write_text("my own notes", encoding="utf-8")
    monkeypatch.setattr(archive, "_is_user_origin_file", lambda p: p.name == "mine.md")
    second = _zip(tmp_path / "v2.zip", {"keep.md": "k2"})
    assert archive.import_skill_pack_from_zip(second, pack_id="demo", replace=True, source="store")["ok"]
    assert sorted(p.name for p in refs.glob("*.md")) == ["keep.md", "mine.md"]
