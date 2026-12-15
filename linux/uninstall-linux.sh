#!/bin/sh
# Remove the ChunkEncoder desktop entry and icon installed by install-linux.sh.
# Idempotent: exits quietly when nothing is installed. No sudo needed; touches
# only ~/.local/share. Run it from any release folder:  sh uninstall-linux.sh
set -eu
entry="$HOME/.local/share/applications/chunk-encoder.desktop"
icon="$HOME/.local/share/icons/hicolor/256x256/apps/chunk-encoder.png"
removed=0
if [ -f "$entry" ]; then rm -f "$entry"; removed=1; fi
if [ -f "$icon" ]; then rm -f "$icon"; removed=1; fi
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$HOME/.local/share/applications" || true
if [ "$removed" -eq 1 ]; then
    echo "ChunkEncoder desktop entry and icon removed."
else
    echo "Nothing to remove: ChunkEncoder is not installed in ~/.local."
fi