#!/bin/bash
# build-deb.sh — assemble the odin .deb from the release binary.
# Source of truth for the package version is packaging/control —
# bump its Version field on every user-visible change so builds
# stay distinguishable in dpkg/Valkyrie.
set -e
cd "$(dirname "$0")"
cargo build --release
VER=$(grep '^Version:' packaging/control | awk '{print $2}')
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/pkg/usr/bin" "$WORK/pkg/usr/share/xdg-desktop-portal" \
         "$WORK/pkg/usr/share/wayland-sessions" "$WORK/pkg/usr/share/doc/odin" \
         "$WORK/pkg/DEBIAN"
cp target/release/odin "$WORK/pkg/usr/bin/odin"
strip "$WORK/pkg/usr/bin/odin"
cp session/startodin "$WORK/pkg/usr/bin/startodin"
cp session/odin-portals.conf "$WORK/pkg/usr/share/xdg-desktop-portal/"
cp session/odin.desktop "$WORK/pkg/usr/share/wayland-sessions/" 2>/dev/null || true
cp packaging/control "$WORK/pkg/DEBIAN/control"
# Installed-Size in KiB, per dpkg convention.
SIZE=$(du -sk "$WORK/pkg/usr" | cut -f1)
sed -i "s/^Installed-Size:.*/Installed-Size: $SIZE/;/^Installed-Size/!b" "$WORK/pkg/DEBIAN/control" 2>/dev/null || true
grep -q '^Installed-Size:' "$WORK/pkg/DEBIAN/control" || \
    sed -i "/^Depends:/i Installed-Size: $SIZE" "$WORK/pkg/DEBIAN/control"
cat > "$WORK/pkg/usr/share/doc/odin/copyright" <<'CR'
Odin — Copyright (C) 2026 Jörg Schröder
License: GPL-3.0-or-later
CR
OUT="$HOME/odin_${VER}_amd64.deb"
dpkg-deb --build --root-owner-group "$WORK/pkg" "$OUT"
# Canonical in-repo output location — target/debian is where
# odin packages have always landed.
mkdir -p target/debian
cp "$OUT" target/debian/
cp "$OUT" "$HOME/Projekte/Liera/config/packages.chroot/" 2>/dev/null || true
echo "built: $OUT (also in target/debian/)"
