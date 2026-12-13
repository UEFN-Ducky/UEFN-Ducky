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

# The AppArmor rule for /usr/bin/bwrap (openSUSE and other AppArmor systems): installed only
# when AppArmor is on and no other profile already names /usr/bin/bwrap.
%post
dst=/etc/apparmor.d/uefn-ducky-bwrap
if command -v aa-enabled >/dev/null 2>&1 && aa-enabled --quiet 2>/dev/null \
  && ! grep -lsE '^[[:space:]]*(profile[[:space:]]+[^[:space:]]+[[:space:]]+)?/usr/bin/bwrap([[:space:]{]|$)' /etc/apparmor.d/* | grep -qvx "$dst"; then
  install -m644 %{_datadir}/uefn-ducky/apparmor/uefn-ducky-bwrap "$dst"
  apparmor_parser -r "$dst" || echo "uefn-ducky: could not load $dst" >&2
fi
exit 0

%postun
if [ "$1" = 0 ] && [ -f /etc/apparmor.d/uefn-ducky-bwrap ]; then
  apparmor_parser -R /etc/apparmor.d/uefn-ducky-bwrap 2>/dev/null || true
  rm -f /etc/apparmor.d/uefn-ducky-bwrap
fi
exit 0

%files
/opt/uefn-ducky
%{_bindir}/uefn-ducky
%{_datadir}/applications/uefn-ducky.desktop
%{_datadir}/icons/hicolor/*/apps/uefn-ducky.png
%{_datadir}/uefn-ducky/apparmor/uefn-ducky-bwrap
