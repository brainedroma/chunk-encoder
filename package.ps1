# Builds the release binary and packages it as dist\chunk-encoder.zip.
# The package contains the app binary plus ffmpeg/ffprobe for both Windows (.exe) and
# Linux (no extension), copied from vendor/, so the release is self-contained across
# platforms. The staging directory is preserved between runs, so a binary already staged
# for another OS stays in the package.
$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$ReleaseDir = Join-Path $Root "target\release"
$VendorDir = Join-Path $Root "vendor"
$DistDir = Join-Path $Root "dist"
$StageDir = Join-Path $DistDir "chunk-encoder"
$ZipPath = Join-Path $DistDir "chunk-encoder.zip"

Write-Host "Building release binary..."
# Run the native build via Start-Process so its stdout does not surface as a
# terminating NativeCommandError under $ErrorActionPreference = "Stop".
$proc = Start-Process -FilePath "cargo" -ArgumentList "build", "--release", "--manifest-path", (Join-Path $Root "Cargo.toml") -Wait -NoNewWindow -PassThru
if ($proc.ExitCode -ne 0) { throw "cargo build failed (exit $($proc.ExitCode))" }

$Exe = Join-Path $ReleaseDir "chunk-encoder.exe"
if (-not (Test-Path $Exe)) { throw "Release binary not found: $Exe" }

# Make the in-place release executable self-contained as well:
# the runtime looks for the binaries in <exe_dir>\bin before falling back to PATH.
$ExeBinDir = Join-Path $ReleaseDir "bin"
New-Item -ItemType Directory -Path $ExeBinDir -Force | Out-Null
foreach ($name in @("ffmpeg.exe", "ffprobe.exe", "ffmpeg", "ffprobe")) {
    $src = Join-Path $VendorDir $name
    if (Test-Path $src) { Copy-Item $src $ExeBinDir -Force }
}

# Stage the package contents (keeps binaries already staged for other platforms).
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null
$PkgBin = Join-Path $StageDir "bin"
New-Item -ItemType Directory -Path $PkgBin -Force | Out-Null
Copy-Item $Exe (Join-Path $StageDir "chunk-encoder.exe") -Force
# Also stage any cross-compiled app binaries that exist, so the release is
# self-contained on both Windows and Linux.
foreach ($other in @(
    (Join-Path $Root "target\x86_64-unknown-linux-musl\release\chunk-encoder"),
    (Join-Path $Root "target\x86_64-unknown-linux-gnu\release\chunk-encoder"),
    (Join-Path $Root "target\x86_64-pc-windows-msvc\release\chunk-encoder.exe"),
    (Join-Path $Root "target\release\chunk-encoder.exe")
)) {
    if (Test-Path $other) { Copy-Item $other (Join-Path $StageDir (Split-Path -Leaf $other)) -Force }
}
foreach ($name in @("ffmpeg.exe", "ffprobe.exe", "ffmpeg", "ffprobe")) {
    $src = Join-Path $VendorDir $name
    if (Test-Path $src) { Copy-Item $src (Join-Path $PkgBin $name) -Force }
}

# Default settings.json (matches the app defaults when the file is absent).
$defaultSettings = @{
    format_idx = 0
    encoder_idx = 0
    preset_idx = 1
    workers = 2
    metric_idx = 0
    target_quality = 95.0
    enable_film_grain = $false
    ten_bit = $true
    floor_enabled = $false
    floor_pct = 60.0
    theme_dark = $false
    batch_output_dir = ""
    keep_av1_suffix = $true
    skip_existing = $true
} | ConvertTo-Json
Set-Content -Path (Join-Path $StageDir "settings.json") -Value $defaultSettings

# Zip it up.
if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
Compress-Archive -Path $StageDir -DestinationPath $ZipPath -Force
Write-Host "Done: $ZipPath"
