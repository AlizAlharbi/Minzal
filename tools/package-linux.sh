#!/bin/sh
# Builds the Linux .tar.gz and .deb into dist/.
# Needs: cargo-zigbuild and zig (`pip install cargo-zigbuild ziglang`), dpkg-deb.
# Zig links against an old glibc, so that the programs also run on older systems.
set -eu
cd "$(dirname "$0")/.."
target=x86_64-unknown-linux-gnu
glibc=2.31
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

cargo zigbuild --release --target "$target.$glibc" -p minzal-app -p minzal-host -p minzal-cli
built=target/$target/release
mkdir -p dist

# ---- .tar.gz ----
name=Minzal-$version-linux-x86_64
tar=dist/$name
rm -rf "$tar"
mkdir -p "$tar/share"
cp "$built/minzal" "$built/minzal-host" "$built/minzal-cli" LICENSE installer/linux/install.sh "$tar/"
cp -r extension "$tar/"
cp docs/GUIDE.md "$tar/README.md"
cp installer/linux/minzal.desktop "$tar/share/"
cp crates/minzal-app/ui/icons/app.svg "$tar/share/minzal.svg"
chmod 755 "$tar/install.sh"
tar -C dist --owner=0 --group=0 -czf "dist/$name.tar.gz" "$name"

# ---- .deb ----
deb=dist/deb
rm -rf "$deb"
mkdir -p "$deb/DEBIAN" "$deb/usr/bin" "$deb/usr/lib/minzal" "$deb/usr/share/applications" "$deb/usr/share/doc/minzal" \
    "$deb/usr/share/icons/hicolor/scalable/apps" "$deb/usr/share/icons/hicolor/128x128/apps"
cp "$built/minzal" "$built/minzal-host" "$built/minzal-cli" "$deb/usr/lib/minzal/"
cp -r extension "$deb/usr/lib/minzal/"
ln -s ../lib/minzal/minzal "$deb/usr/bin/minzal"
ln -s ../lib/minzal/minzal-cli "$deb/usr/bin/minzal-cli"
cp installer/linux/minzal.desktop "$deb/usr/share/applications/"
cp crates/minzal-app/ui/icons/app.svg "$deb/usr/share/icons/hicolor/scalable/apps/minzal.svg"
cp extension/icons/128.png "$deb/usr/share/icons/hicolor/128x128/apps/minzal.png"
cp docs/GUIDE.md "$deb/usr/share/doc/minzal/README.md"
cp LICENSE "$deb/usr/share/doc/minzal/copyright"
cat > "$deb/DEBIAN/control" <<EOF
Package: minzal
Version: $version
Architecture: amd64
Maintainer: Ali Alharbi <367178141+AlizAlharbi@users.noreply.github.com>
Installed-Size: $(du -sk "$deb/usr" | cut -f1)
Section: net
Priority: optional
Homepage: https://github.com/AlizAlharbi/Minzal
Depends: libc6 (>= $glibc), ca-certificates, libfontconfig1, libx11-6, libx11-xcb1, libxcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0
Recommends: ffmpeg, xdg-desktop-portal | zenity
Suggests: 7zip | p7zip-full
Description: Fast download manager, in Arabic and English
 Minzal downloads a file over many connections at once, goes on after a crash
 or a lost connection, takes over downloads from the browser, saves videos from
 web pages and downloads torrents.
EOF
find "$deb" -type d -exec chmod 755 {} +
dpkg-deb --root-owner-group --build "$deb" "dist/minzal_${version}_amd64.deb"
rm -rf "$deb"
ls -l dist
