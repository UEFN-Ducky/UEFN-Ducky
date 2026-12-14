# The .rpm from the one-dir Linux build; build_rpm.sh passes ducky_version, ducky_tar
# (the dist/uefn-ducky.tar from build_exes.py) and ducky_packaging (packaging/linux).
# The bundle is PyInstaller output: no debuginfo, no stripping, no auto-generated
# requires from its private libraries.
%global debug_package %{nil}
%global __os_install_post %{nil}
%global _build_id_links none

Name:           uefn-ducky
Version:        %{ducky_version}
Release:        1
Summary:        AI assistant for Unreal Editor for Fortnite
License:        LicenseRef-Ducky-Source-Available
URL:            https://uefnducky.org
ExclusiveArch:  x86_64 aarch64
AutoReqProv:    no
Requires:       webkit2gtk4.1, libayatana-appindicator-gtk3, libsecret, gtk3, espeak-ng, portaudio, bubblewrap
# The sandbox's own network (MXC: slirp4netns, unshare/nsenter, ip, nft iptables).
Requires:       slirp4netns, iproute, util-linux, (iptables-nft or iptables-backend-nft)
Recommends:     git
Recommends:     (wl-clipboard or xclip)
Recommends:     podman

%description
UEFN Ducky runs AI agents, Verse tools and the UEFN editor bridge from one desktop app.

%prep
%setup -q -c -T
tar -xf %{ducky_tar}

%install
mkdir -p %{buildroot}/opt %{buildroot}%{_bindir} %{buildroot}%{_datadir}
cp -a uefn-ducky %{buildroot}/opt/uefn-ducky
ln -s /opt/uefn-ducky/uefn-ducky %{buildroot}%{_bindir}/uefn-ducky
install -Dm644 %{ducky_packaging}/uefn-ducky.desktop %{buildroot}%{_datadir}/applications/uefn-ducky.desktop
cp -r %{ducky_packaging}/icons %{buildroot}%{_datadir}/icons
install -Dm644 %{ducky_packaging}/../../build/linux/apparmor/uefn-ducky-bwrap %{buildroot}%{_datadir}/uefn-ducky/apparmor/uefn-ducky-bwrap
# The namespace starter's rule. The starter itself is never in the package (no util-linux
# binary ships with Ducky): the post script copies this PC's own unshare to
# /opt/uefn-ducky/unshare. Ducky uses it only while it and its folder are root's and not
# writable by anyone else.
install -Dm644 %{ducky_packaging}/../../build/linux/apparmor/uefn-ducky-unshare %{buildroot}%{_datadir}/uefn-ducky/apparmor/uefn-ducky-unshare
if [ -e %{buildroot}/opt/uefn-ducky/unshare ]; then echo "the build ships its own unshare; the package must not" >&2; exit 1; fi
chmod 755 %{buildroot}/opt/uefn-ducky

# The AppArmor rule for /usr/bin/bwrap (openSUSE and other AppArmor systems): installed only
# when AppArmor is on and no other profile already names /usr/bin/bwrap.
%post
dst=/etc/apparmor.d/uefn-ducky-bwrap
starter=/opt/uefn-ducky/unshare
starter_rule=/etc/apparmor.d/uefn-ducky-unshare
if command -v aa-enabled >/dev/null 2>&1 && aa-enabled --quiet 2>/dev/null; then
  if ! grep -lsE '^[[:space:]]*(profile[[:space:]]+[^[:space:]]+[[:space:]]+)?/usr/bin/bwrap([[:space:]{]|$)' /etc/apparmor.d/* | grep -qvx "$dst"; then
    install -m644 %{_datadir}/uefn-ducky/apparmor/uefn-ducky-bwrap "$dst"
    apparmor_parser -r "$dst" || echo "uefn-ducky: could not load $dst" >&2
  fi
  # Ducky's namespace starter and its rule, also when a distro's own profile covers bwrap.
  # Copied again on every install and upgrade, so it follows util-linux updates and an
  # upgrade from a version that had only the bwrap rule ends with both.
  { install -o root -g root -m755 /usr/bin/unshare "$starter" \
      && install -m644 %{_datadir}/uefn-ducky/apparmor/uefn-ducky-unshare "$starter_rule" \
      && apparmor_parser -r "$starter_rule"; } \
    || echo "uefn-ducky: could not set up $starter and $starter_rule" >&2
fi
# Rootless clusters: delegate cgroup controllers to user services on systemd < 252
# (sandbox/vm/rootless.rs postinstall_script).
v=$(systemctl --version 2>/dev/null | awk 'NR==1{print $2}')
if [ -n "$v" ] && [ "$v" -lt 252 ] 2>/dev/null; then
  mkdir -p /etc/systemd/system/user@.service.d
  printf '[Service]\nDelegate=yes\n' > /etc/systemd/system/user@.service.d/uefn-ducky-delegate.conf
  systemctl daemon-reload || true
fi
exit 0

%postun
if [ "$1" = 0 ] && [ -f /etc/apparmor.d/uefn-ducky-bwrap ]; then
  apparmor_parser -R /etc/apparmor.d/uefn-ducky-bwrap 2>/dev/null || true
  rm -f /etc/apparmor.d/uefn-ducky-bwrap
fi
if [ "$1" = 0 ]; then
  if [ -f /etc/apparmor.d/uefn-ducky-unshare ]; then
    apparmor_parser -R /etc/apparmor.d/uefn-ducky-unshare 2>/dev/null || true
    rm -f /etc/apparmor.d/uefn-ducky-unshare
  fi
  rm -f /opt/uefn-ducky/unshare
  rmdir /opt/uefn-ducky 2>/dev/null || true
fi
if [ "$1" = 0 ] && [ -f /etc/systemd/system/user@.service.d/uefn-ducky-delegate.conf ]; then
  rm -f /etc/systemd/system/user@.service.d/uefn-ducky-delegate.conf
  systemctl daemon-reload || true
fi
exit 0

%files
/opt/uefn-ducky
%{_bindir}/uefn-ducky
%{_datadir}/applications/uefn-ducky.desktop
%{_datadir}/icons/hicolor/*/apps/uefn-ducky.png
%{_datadir}/uefn-ducky/apparmor/uefn-ducky-bwrap
%{_datadir}/uefn-ducky/apparmor/uefn-ducky-unshare
# The post script's copy of this PC's unshare: owned so an erase removes it, never packed.
%ghost %attr(0755,root,root) /opt/uefn-ducky/unshare
