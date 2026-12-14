"""The .rpm spec and dnf repo: runtime and voice Requires, the file name, signed metadata."""

import configparser
import re
from pathlib import Path

HERE = Path(__file__).resolve().parent


def _spec(tag: str) -> list[str]:
    text = (HERE / "uefn-ducky.spec").read_text(encoding="utf-8")
    return [m.group(1).strip() for m in re.finditer(rf"^{tag}:\s*(.+)$", text, re.M)]


def test_spec_requires_the_runtime_and_voice_libraries():
    requires = {name.strip() for line in _spec("Requires") for name in line.split(",")}
    assert {"webkit2gtk4.1", "libayatana-appindicator-gtk3", "libsecret", "espeak-ng", "portaudio"} <= requires


def test_spec_names_the_file_publish_app_expects():
    # uefn-ducky-<version>-1.<arch>.rpm
    assert _spec("Name") == ["uefn-ducky"] and _spec("Release") == ["1"]
    assert _spec("Version") == ["%{ducky_version}"]
    assert _spec("AutoReqProv") == ["no"]  # the PyInstaller bundle's private libs are not system deps


def test_the_namespace_starter_is_copied_at_install_and_goes_with_the_package():
    text = (HERE / "uefn-ducky.spec").read_text(encoding="utf-8")
    install = text[text.index("%install"):text.index("%post\n")]
    post = text[text.index("%post\n"):text.index("%postun")]
    postun = text[text.index("%postun"):text.index("%files")]
    files = text[text.index("%files"):]
    assert "apparmor/uefn-ducky-unshare %{buildroot}%{_datadir}/uefn-ducky/apparmor/uefn-ducky-unshare" in install
    # No util-linux binary in the package: a build that ships one stops; the copy is the post script's.
    assert "if [ -e %{buildroot}/opt/uefn-ducky/unshare ]; then" in install and "chmod 755 %{buildroot}/opt/uefn-ducky" in install
    assert "util-linux" in {name.strip() for line in _spec("Requires") for name in line.split(",")}
    copy = 'install -o root -g root -m755 /usr/bin/unshare "$starter"'
    steps = [copy, 'install -m644 %{_datadir}/uefn-ducky/apparmor/uefn-ducky-unshare "$starter_rule"', 'apparmor_parser -r "$starter_rule"']
    at = [post.index(step) for step in steps]
    assert post.index('apparmor_parser -r "$dst"') < at[0] < at[1] < at[2]  # same script, after the bwrap rule
    assert "starter=/opt/uefn-ducky/unshare\n" in post and "starter_rule=/etc/apparmor.d/uefn-ducky-unshare\n" in post
    # Upgrade from a version with only the bwrap rule: the post script runs on every install
    # and upgrade, and a distro profile that names bwrap skips the bwrap rule only.
    skip_bwrap = post[post.index("if ! grep -lsE"):post.index("\n  fi\n") + 6]
    assert 'apparmor_parser -r "$dst"' in skip_bwrap and copy not in skip_bwrap
    # Erase ($1 = 0) unloads the rule and removes the copy; an upgrade ($1 = 1) keeps both.
    erase = postun[postun.index("uefn-ducky-unshare") - 80:]
    assert 'if [ "$1" = 0 ]; then' in erase
    assert "apparmor_parser -R /etc/apparmor.d/uefn-ducky-unshare" in postun and "rm -f /etc/apparmor.d/uefn-ducky-unshare" in postun
    assert "rm -f /opt/uefn-ducky/unshare" in postun
    assert "%{_datadir}/uefn-ducky/apparmor/uefn-ducky-unshare\n" in files
    assert "%ghost %attr(0755,root,root) /opt/uefn-ducky/unshare" in files
    assert "/usr/bin/unshare" not in files  # only the post script reads the PC's own
    ci = (HERE / "ci_test.sh").read_text(encoding="utf-8")
    assert "test -f /usr/share/uefn-ducky/apparmor/uefn-ducky-unshare" in ci and "test ! -e /etc/apparmor.d/uefn-ducky-unshare" in ci


def test_repo_metadata_is_signed_and_checked():
    script = (HERE / "build_dnf_repo.sh").read_text(encoding="utf-8")
    assert "createrepo_c" in script and "release/sign_linux.py}" in script
    assert '--repo-meta "$repo/repodata/repomd.xml"' in script
    assert 'test -s "$repo/repodata/repomd.xml.asc"' in script
    repo = configparser.ConfigParser()
    repo.read(HERE / "uefn-ducky.repo", encoding="utf-8")
    assert repo["uefn-ducky"]["repo_gpgcheck"] == "1"
