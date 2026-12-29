#!/bin/sh
# Installs Minzal for the current user, without root. Run it again to update.
#   ./install.sh            installs
#   ./install.sh --remove   removes the program, and keeps the list and settings
set -eu
here=$(cd "$(dirname "$0")" && pwd)
data=${XDG_DATA_HOME:-$HOME/.local/share}
app=$data/minzal-app
bin=$HOME/.local/bin

# Downloads that are running are saved, and go on when Minzal starts again.
if [ -x "$app/minzal-cli" ]; then "$app/minzal-cli" quit >/dev/null 2>&1 && sleep 1.5 || true; fi
rm -rf "$app"
rm -f "$bin/minzal" "$bin/minzal-cli" "$data/applications/minzal.desktop" \
    "$data/icons/hicolor/scalable/apps/minzal.svg" "$data/icons/hicolor/128x128/apps/minzal.png"

if [ "${1:-}" = --remove ]; then
    rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/minzal.desktop"
    echo "Minzal is removed. Your list and settings are still in $data/Minzal."
    exit 0
fi

mkdir -p "$app" "$bin" "$data/applications" "$data/icons/hicolor/scalable/apps" "$data/icons/hicolor/128x128/apps"
cp -r "$here/minzal" "$here/minzal-host" "$here/minzal-cli" "$here/extension" "$here/README.md" "$here/LICENSE" "$app/"
ln -s "$app/minzal" "$bin/minzal"
ln -s "$app/minzal-cli" "$bin/minzal-cli"
cp "$here/share/minzal.svg" "$data/icons/hicolor/scalable/apps/"
cp "$here/extension/icons/128.png" "$data/icons/hicolor/128x128/apps/minzal.png"
# With the full path, because ~/.local/bin is not always in PATH.
sed "s|^Exec=minzal |Exec=\"$app/minzal\" |" "$here/share/minzal.desktop" > "$data/applications/minzal.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$data/applications" 2>/dev/null || true
echo "Minzal is installed. Open it from the menu, or run $bin/minzal."
