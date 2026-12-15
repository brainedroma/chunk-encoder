#!/bin/sh
# Install ChunkEncoder as a desktop launcher: registers the application entry
# and its icon so the app shows up in the system menu (XFCE/GNOME/KDE).
# Run it from the extracted release folder:  sh install-linux.sh
set -eu
dir="$(cd "$(dirname "$0")" && pwd)"
chmod +x "$dir/chunk-encoder"
mkdir -p "$HOME/.local/share/applications" "$HOME/.local/share/icons/hicolor/256x256/apps"
cp -f "$dir/icon.png" "$HOME/.local/share/icons/hicolor/256x256/apps/chunk-encoder.png"
sed "s|^Exec=.*|Exec=$dir/chunk-encoder|" "$dir/chunk-encoder.desktop" > "$HOME/.local/share/applications/chunk-encoder.desktop"
chmod +x "$HOME/.local/share/applications/chunk-encoder.desktop"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$HOME/.local/share/applications" || true
echo "ChunkEncoder installed: look for it in the application menu."