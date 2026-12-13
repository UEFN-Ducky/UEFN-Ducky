"""The .deb control file: the runtime libraries, voice dependencies and placeholders."""

from pathlib import Path

HERE = Path(__file__).resolve().parent


def _fields() -> dict[str, str]:
    text = (HERE / "control").read_text(encoding="utf-8")
    return dict(line.split(": ", 1) for line in text.splitlines() if line and not line.startswith(" "))


def _names(value: str) -> set[str]:
    return {alt.strip().split(" ")[0] for dep in value.split(",") for alt in dep.split("|")}


def test_control_depends_on_the_runtime_and_voice_libraries():
    depends = _names(_fields()["Depends"])
    assert {"libwebkit2gtk-4.1-0", "libayatana-appindicator3-1", "libsecret-1-0", "espeak-ng", "libportaudio2"} <= depends


def test_depends_has_bubblewrap():
    assert "bubblewrap" in _names(_fields()["Depends"])  # the native sandbox walls


def test_recommends_has_podman():
    fields = _fields()
    assert "podman" in _names(fields["Recommends"])  # images and the sandbox VM, optional
    assert "podman" not in _names(fields["Depends"])


def test_the_apparmor_rule_ships_and_postinst_leaves_a_distro_profile_alone():
    rule = (HERE.parent / "apparmor" / "uefn-ducky-bwrap").read_text(encoding="utf-8")
    assert "profile uefn-ducky-bwrap /usr/bin/bwrap flags=(unconfined) {" in rule and "  userns," in rule
    script = (HERE / "build_deb.sh").read_text(encoding="utf-8")
    assert '"$here/../apparmor/uefn-ducky-bwrap" "$stage/usr/share/uefn-ducky/apparmor/uefn-ducky-bwrap"' in script
    assert "aa-enabled --quiet" in script and 'apparmor_parser -r "$dst"' in script
    assert "/usr/bin/bwrap([[:space:]{]|$)' /etc/apparmor.d/* | grep -qvx \"$dst\"" in script
    assert 'apparmor_parser -R "$dst"' in script  # postrm unloads it


def test_control_is_filled_in_by_build_deb():
    fields = _fields()
    assert fields["Package"] == "uefn-ducky"
    assert (fields["Version"], fields["Architecture"], fields["Installed-Size"]) == ("@VERSION@", "@ARCH@", "@SIZE@")
    script = (HERE / "build_deb.sh").read_text(encoding="utf-8")
    assert all(f"s/@{key}@/" in script for key in ("VERSION", "ARCH", "SIZE"))
    assert 'uefn-ducky_${version}_${arch}.deb' in script  # the name publish_app.py picks up


def test_repo_release_is_signed_through_sign_linux():
    script = (HERE / "build_apt_repo.sh").read_text(encoding="utf-8")
    assert "release/sign_linux.py}" in script
    assert '"${signer[@]}" --repo-meta dists/stable/Release' in script
    assert "test -s dists/stable/InRelease && test -s dists/stable/Release.gpg" in script
