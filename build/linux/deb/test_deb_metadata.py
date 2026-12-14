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


def _scripts() -> tuple[str, str, str]:
    """build_deb.sh's own lines, its postinst and its postrm."""
    script = (HERE / "build_deb.sh").read_text(encoding="utf-8")
    postinst = script.split("DEBIAN/postinst\" <<'EOF'\n", 1)[1].split("\nEOF\n", 1)[0]
    postrm = script.split("DEBIAN/postrm\" <<'EOF'\n", 1)[1].split("\nEOF\n", 1)[0]
    return script.replace(postinst, "").replace(postrm, ""), postinst, postrm


def test_the_namespace_starter_is_copied_at_install_and_its_rule_loaded_after_the_bwrap_rule():
    rule = (HERE.parent / "apparmor" / "uefn-ducky-unshare").read_text(encoding="utf-8")
    assert "profile uefn-ducky-unshare /opt/uefn-ducky/unshare flags=(unconfined) {" in rule and "  userns," in rule
    assert "/usr/bin/unshare" not in rule  # never a rule for the system's unshare
    build, postinst, _ = _scripts()
    assert '"$here/../apparmor/uefn-ducky-unshare" "$stage/usr/share/uefn-ducky/apparmor/uefn-ducky-unshare"' in build
    # No util-linux binary in the package: a build that ships one stops, the copy is postinst's.
    assert 'if [ -e "$stage/opt/uefn-ducky/unshare" ]; then' in build and "exit 1" in build
    assert 'chmod 755 "$stage/opt/uefn-ducky"' in build and "--root-owner-group" in build  # root's folder, not writable by others
    assert "util-linux" in _names(_fields()["Depends"])
    copy = 'install -o root -g root -m755 /usr/bin/unshare "$starter"'
    steps = [copy, 'install -m644 /usr/share/uefn-ducky/apparmor/uefn-ducky-unshare "$starter_rule"', 'apparmor_parser -r "$starter_rule"']
    at = [postinst.index(step) for step in steps]
    assert postinst.index('apparmor_parser -r "$dst"') < at[0] < at[1] < at[2]  # same script, after the bwrap rule
    assert "starter=/opt/uefn-ducky/unshare\n" in postinst and "starter_rule=/etc/apparmor.d/uefn-ducky-unshare\n" in postinst
    # Upgrade from a version with only the bwrap rule: every configure makes the copy and loads
    # the rule, and a distro profile that names bwrap skips the bwrap rule only.
    assert postinst.index('[ "$1" = configure ]') < at[0]
    skip_bwrap = postinst[postinst.index("if ! grep -lsE"):postinst.index("\n  fi\n") + 6]
    assert 'apparmor_parser -r "$dst"' in skip_bwrap and copy not in skip_bwrap


def test_removing_the_package_removes_the_starter_and_unloads_its_rule():
    _, _, postrm = _scripts()
    assert 'apparmor_parser -R "$starter_rule"' in postrm and 'rm -f "$starter_rule"' in postrm
    assert "rm -f /opt/uefn-ducky/unshare" in postrm
    # dpkg never owned the copy, so it left the folder: an upgrade (postrm upgrade) keeps both.
    assert "rmdir /opt/uefn-ducky" in postrm
    guard = 'if [ "$1" = remove ] || [ "$1" = purge ]; then'
    assert guard in postrm and postrm.index(guard) < postrm.index("rm -f /opt/uefn-ducky/unshare")
    ci = (HERE / "ci_test.sh").read_text(encoding="utf-8")
    assert "apparmor_parser -QK /usr/share/uefn-ducky/apparmor/uefn-ducky-unshare" in ci
    assert "test ! -e /etc/apparmor.d/uefn-ducky-unshare" in ci and "dpkg -L uefn-ducky | grep -qx /opt/uefn-ducky/unshare" in ci


def test_depends_has_the_network_helpers():
    # MXC's bubblewrap network: slirp4netns, unshare/nsenter (util-linux), ip, nft iptables.
    assert {"slirp4netns", "iproute2", "iptables", "util-linux"} <= _names(_fields()["Depends"])


def test_postinst_delegates_cgroups_only_on_old_systemd_and_postrm_undoes_it():
    script = (HERE / "build_deb.sh").read_text(encoding="utf-8")
    conf = "/etc/systemd/system/user@.service.d/uefn-ducky-delegate.conf"
    assert "\"$v\" -lt 252 ]" in script and f"printf '[Service]\\nDelegate=yes\\n' > {conf}" in script
    assert script.count("daemon-reload") == 2 and f"conf={conf}" in script
    # The AppArmor rule is still installed alongside (an upgrade keeps both).
    assert script.index("apparmor_parser -r") < script.index("-lt 252")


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
