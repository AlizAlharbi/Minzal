#!/bin/sh
# Builds the Windows zip and installer into dist/, from Linux.
# Needs: mingw-w64, nsis, zip, and `rustup target add x86_64-pc-windows-gnu`.
set -eu
cd "$(dirname "$0")/.."
target=x86_64-pc-windows-gnu
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

cargo build --release --target "$target" -p minzal-app -p minzal-host -p minzal-cli

rm -rf dist
mkdir -p dist/Minzal
for exe in minzal minzal-host minzal-cli; do cp "target/$target/release/$exe.exe" dist/Minzal/; done
cp -r extension dist/Minzal/
cp docs/GUIDE.md dist/Minzal/README.md
(cd dist && zip -qr "Minzal-$version-windows-x64.zip" Minzal)
makensis -V2 -DVERSION="$version" -DSOURCE="$PWD/dist/Minzal" -DOUTPUT="$PWD/dist/Minzal-$version-setup.exe" installer/minzal.nsi
ls -l dist
