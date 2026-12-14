#!/usr/bin/env bash
# The .deb from the one-dir Linux build (dist/uefn-ducky, made by build_exes.py):
#   build_deb.sh <version> <amd64|arm64> <build-dir> [out-dir]
# writes <out-dir>/uefn-ducky_<version>_<arch>.deb (/opt/uefn-ducky + /usr/bin link,
# desktop file and hicolor icons; dpkg's triggers refresh the menu and icon caches).
set -euo pipefail
version=$1 arch=$2 build=$3 out=${4:-dist}
here=$(cd "$(dirname "$0")" && pwd)
pkg=$(cd "$here/../../../packaging/linux" && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
chmod 755 "$stage"

mkdir -p "$stage/DEBIAN" "$stage/opt" "$stage/usr/bin" "$stage/usr/share/applications"
cp -a "$build" "$stage/opt/uefn-ducky"
ln -s /opt/uefn-ducky/uefn-ducky "$stage/usr/bin/uefn-ducky"
install -m644 "$pkg/uefn-ducky.desktop" "$stage/usr/share/applications/uefn-ducky.desktop"
cp -r "$pkg/icons" "$stage/usr/share/icons"

# The AppArmor rule that lets /usr/bin/bwrap make user namespaces (Ubuntu 23.10+ blocks
# them otherwise). postinst copies it into /etc/apparmor.d only when AppArmor is on and
# no other profile already names /usr/bin/bwrap (a distro's own is left alone).
install -Dm644 "$here/../apparmor/uefn-ducky-bwrap" "$stage/usr/share/uefn-ducky/apparmor/uefn-ducky-bwrap"
# The namespace starter's rule. The starter itself is never in the package (no util-linux
# binary ships with Ducky): postinst copies this PC's own unshare to /opt/uefn-ducky/unshare.
# Ducky uses it only while it and its folder are root's and not writable by anyone else.
install -Dm644 "$here/../apparmor/uefn-ducky-unshare" "$stage/usr/share/uefn-ducky/apparmor/uefn-ducky-unshare"
if [ -e "$stage/opt/uefn-ducky/unshare" ]; then echo "build_deb: the build ships its own unshare; the package must not" >&2; exit 1; fi
chmod 755 "$stage/opt/uefn-ducky"
cat > "$stage/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
dst=/etc/apparmor.d/uefn-ducky-bwrap
starter=/opt/uefn-ducky/unshare
starter_rule=/etc/apparmor.d/uefn-ducky-unshare
if [ "$1" = configure ] && command -v aa-enabled >/dev/null 2>&1 && aa-enabled --quiet 2>/dev/null; then
  if ! grep -lsE '^[[:space:]]*(profile[[:space:]]+[^[:space:]]+[[:space:]]+)?/usr/bin/bwrap([[:space:]{]|$)' /etc/apparmor.d/* | grep -qvx "$dst"; then
    install -m644 /usr/share/uefn-ducky/apparmor/uefn-ducky-bwrap "$dst"
    apparmor_parser -r "$dst" || echo "uefn-ducky: could not load $dst; sandbox walls may be refused until it loads" >&2
  fi
  # Ducky's namespace starter and its rule, also when a distro's own profile covers bwrap:
  # nothing but this rule lets a program at this path make user namespaces. Copied again
  # on every configure, so it follows util-linux updates and an upgrade from a version
  # that had only the bwrap rule ends with both.
  { install -o root -g root -m755 /usr/bin/unshare "$starter" \
      && install -m644 /usr/share/uefn-ducky/apparmor/uefn-ducky-unshare "$starter_rule" \
      && apparmor_parser -r "$starter_rule"; } \
    || echo "uefn-ducky: could not set up $starter and $starter_rule; sandbox walls may be refused until they are" >&2
fi
# Rootless clusters: delegate cgroup controllers to user services on systemd < 252
# (sandbox/vm/rootless.rs postinstall_script).
v=$(systemctl --version 2>/dev/null | awk 'NR==1{print $2}')
if [ -n "$v" ] && [ "$v" -lt 252 ] 2>/dev/null; then
  mkdir -p /etc/systemd/system/user@.service.d
  printf '[Service]\nDelegate=yes\n' > /etc/systemd/system/user@.service.d/uefn-ducky-delegate.conf
  systemctl daemon-reload || true
fi
EOF
cat > "$stage/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
dst=/etc/apparmor.d/uefn-ducky-bwrap
if { [ "$1" = remove ] || [ "$1" = purge ]; } && [ -f "$dst" ]; then
  apparmor_parser -R "$dst" 2>/dev/null || true
  rm -f "$dst"
fi
# The starter is postinst's copy, not a file of the package: dpkg left it and its folder.
starter_rule=/etc/apparmor.d/uefn-ducky-unshare
if [ "$1" = remove ] || [ "$1" = purge ]; then
  if [ -f "$starter_rule" ]; then
    apparmor_parser -R "$starter_rule" 2>/dev/null || true
    rm -f "$starter_rule"
  fi
  rm -f /opt/uefn-ducky/unshare
  rmdir /opt/uefn-ducky 2>/dev/null || true
fi
conf=/etc/systemd/system/user@.service.d/uefn-ducky-delegate.conf
if { [ "$1" = remove ] || [ "$1" = purge ]; } && [ -f "$conf" ]; then
  rm -f "$conf"
  systemctl daemon-reload 2>/dev/null || true
fi
EOF
chmod 755 "$stage/DEBIAN/postinst" "$stage/DEBIAN/postrm"

size=$(du -sk "$stage" | cut -f1)
sed -e "s/@VERSION@/$version/" -e "s/@ARCH@/$arch/" -e "s/@SIZE@/$size/" "$here/control" > "$stage/DEBIAN/control"
mkdir -p "$out"
dpkg-deb --root-owner-group -Zxz --build "$stage" "$out/uefn-ducky_${version}_${arch}.deb"
