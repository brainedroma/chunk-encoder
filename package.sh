#!/usr/bin/env bash
# Builds the release binary and packages it as dist/chunk-encoder.zip.
# The package contains the app binary plus ffmpeg/ffprobe for both Windows (.exe) and
# Linux (no extension), copied from vendor/, so the release is self-contained across
# platforms. The staging directory is preserved between runs, so a binary already staged
# for another OS stays in the package.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RELEASE_DIR="$ROOT/target/release"
VENDOR_DIR="$ROOT/vendor"
DIST_DIR="$ROOT/dist"
STAGE_DIR="$DIST_DIR/chunk-encoder"
ZIP_PATH="$DIST_DIR/chunk-encoder.zip"

echo "Building release binary..."
cargo build --release --manifest-path "$ROOT/Cargo.toml"

EXE="$RELEASE_DIR/chunk-encoder"
if [[ ! -f "$EXE" ]]; then
    # Fallback to the Windows binary when this machine builds on Windows.
    EXE="$RELEASE_DIR/chunk-encoder.exe"
fi
[[ -f "$EXE" ]] || { echo "Release binary not found: $EXE" >&2; exit 1; }

BIN_NAME=$(basename "$EXE")

# Make the in-place release executable self-contained as well:
# the runtime looks for the binaries in <exe_dir>/bin before falling back to PATH.
EXE_BIN_DIR="$RELEASE_DIR/bin"
mkdir -p "$EXE_BIN_DIR"
for name in ffmpeg.exe ffprobe.exe ffmpeg ffprobe; do
    src="$VENDOR_DIR/$name"
    if [[ -f "$src" ]]; then
        cp -f "$src" "$EXE_BIN_DIR/"
    fi
done

# Stage the package contents (keeps binaries already staged for other platforms).
mkdir -p "$STAGE_DIR/bin"
cp -f "$EXE" "$STAGE_DIR/$BIN_NAME"
# Also stage any cross-compiled app binaries that exist, so the release is
# self-contained on both Windows and Linux.
for other in \
  "$ROOT/target/x86_64-unknown-linux-musl/release/chunk-encoder" \
  "$ROOT/target/x86_64-unknown-linux-gnu/release/chunk-encoder" \
  "$ROOT/target/x86_64-pc-windows-msvc/release/chunk-encoder.exe" \
  "$ROOT/target/release/chunk-encoder.exe"; do
  if [[ -f "$other" ]]; then
    cp -f "$other" "$STAGE_DIR/$(basename "$other")"
  fi
done
for name in ffmpeg.exe ffprobe.exe ffmpeg ffprobe; do
    src="$VENDOR_DIR/$name"
    if [[ -f "$src" ]]; then
        cp -f "$src" "$STAGE_DIR/bin/$name"
    fi
done

# Default settings.json (matches the app defaults when the file is absent).
cat > "$STAGE_DIR/settings.json" <<'JSON'
{
  "format_idx": 0,
  "encoder_idx": 0,
  "preset_idx": 1,
  "workers": 2,
  "metric_idx": 0,
  "target_quality": 94.0,
  "enable_film_grain": false,
  "floor_enabled": false,
  "floor_pct": 60.0,
  "theme_dark": false,
  "batch_output_dir": "",
  "keep_av1_suffix": true,
  "skip_existing": true
}
JSON

# Ship the project license, third-party attributions and the README inside the package.
for doc in LICENSE THIRD_PARTY_LICENSES.md README.md CHANGELOG.md; do
    [[ -f "$ROOT/$doc" ]] && cp -f "$ROOT/$doc" "$STAGE_DIR/$doc"
done

# Zip it up.
if [[ -f "$ZIP_PATH" ]]; then
    rm -f "$ZIP_PATH"
fi
(cd "$DIST_DIR" && zip -r "$ZIP_PATH" "chunk-encoder")
echo "Done: $ZIP_PATH"
