#!/bin/sh
# Install ChunkEncoder as a desktop launcher: registers the application entry
# and its icon so the app shows up in the system menu (XFCE/GNOME/KDE).
# Run it from the extracted release folder:  sh install-linux.sh
set -eu
dir="$(cd "$(dirname "$0")" && pwd)"
chmod +x "$dir/chunk-encoder"
mkdir -p "$HOME/.local/share/applications" "$HOME/.local/share/icons/hicolor/256x256/apps"
# Warn when an earlier install pointed at a folder that no longer exists (the entry
# is rewritten to this folder below either way).
entry="$HOME/.local/share/applications/chunk-encoder.desktop"
if [ -f "$entry" ]; then
    oldbin=$(sed -n 's|^Exec=||p' "$entry" | head -1)
    if [ -n "$oldbin" ] && [ ! -e "$oldbin" ]; then
        echo "note: previous install pointed to $oldbin (no longer present) - updating to $dir/chunk-encoder"
    fi
fi
cp -f "$dir/icon.png" "$HOME/.local/share/icons/hicolor/256x256/apps/chunk-encoder.png"
sed "s|^Exec=.*|Exec=$dir/chunk-encoder|" "$dir/chunk-encoder.desktop" > "$HOME/.local/share/applications/chunk-encoder.desktop"
chmod +x "$HOME/.local/share/applications/chunk-encoder.desktop"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$HOME/.local/share/applications" || true
echo "ChunkEncoder installed: look for it in the application menu."