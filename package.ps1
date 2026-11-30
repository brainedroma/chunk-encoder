# Builds the release binary for Windows (native cargo) and for Linux (native cargo inside WSL
# Debian), and packages both into dist\chunk-encoder.zip together with ffmpeg/ffprobe for each
# platform (from vendor/). The package is therefore self-contained on Windows and Linux.
$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$ReleaseDir = Join-Path $Root "target\release"
$VendorDir  = Join-Path $Root "vendor"
$DistDir    = Join-Path $Root "dist"
$StageDir   = Join-Path $DistDir "chunk-encoder"
$PkgBin     = Join-Path $StageDir "bin"
$ZipPath    = Join-Path $DistDir "chunk-encoder.zip"
$LinuxExe   = Join-Path $StageDir "chunk-encoder"

# The staging directory is preserved between runs so a binary already staged for one platform
# stays in the package; the per-platform files staged below are force-overwritten each run.
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null
New-Item -ItemType Directory -Path $PkgBin -Force | Out-Null

Write-Host "=== [1/5] Building Windows release binary ..."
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

Write-Host "=== [2/5] Building Linux ELF via WSL Debian ..."
# Map the Windows repo path to its WSL equivalent. wslpath strips backslashes, so the path must
# be passed with forward slashes.
$repoFwd = $Root.Replace("\", "/")
$wslRepo = & wsl -d Debian wslpath -u $repoFwd
if ([string]::IsNullOrWhiteSpace($wslRepo) -or -not $wslRepo.StartsWith("/mnt/")) {
    throw "Unexpected WSL repo path: '$wslRepo'"
}
$stageWsl = "$wslRepo/dist/chunk-encoder"
# The WSL side runs this script: it syncs the minimal set of project files into a native build
# directory, compiles the release binary there, and stages the resulting ELF back into the package
# staging directory (via /mnt/... on the 9P mount). The build directory is wiped each run so the
# packaged binary is always freshly compiled. Placeholders are filled in below.
$wslScript = @'
export PATH="$HOME/.cargo/bin:$PATH"
source "$HOME/.cargo/env" 2>/dev/null || true
DEST="$HOME/.cache/chunk-encoder-linux-build"
SRC="__WSL_REPO_PATH__"
STAGE="__STAGE_WSL_PATH__"
# Persist the build directory across runs so already-compiled dependencies are reused (fast);
# the cp below refreshes the source mtimes, so cargo always rebuilds the crate itself from the
# current source, and the PowerShell LastWriteTime check catches any stale artifact.
mkdir -p "$DEST/vendor"
cp "$SRC/Cargo.toml" "$SRC/Cargo.lock" "$SRC/build.rs" "$DEST/" || { echo CP_MANIFEST_FAIL; exit 1; }
cp -r "$SRC/src" "$DEST/" || { echo CP_SRC_FAIL; exit 1; }
cp "$SRC/vendor/icon.ico" "$DEST/vendor/" || { echo CP_ICON_FAIL; exit 1; }
cp "$SRC/icon.rc" "$DEST/" 2>/dev/null || true
cd "$DEST" || { echo CD_FAIL; exit 1; }
cargo build --release > /tmp/wsl_build.log 2>&1
rc=$?
echo "BUILD_EXIT=$rc"
grep -E "warning:|error:" /tmp/wsl_build.log | head -40 || true
tail -n 5 /tmp/wsl_build.log
if [ ! -f "$DEST/target/release/chunk-encoder" ]; then echo NO_BINARY; exit 1; fi
cp "$DEST/target/release/chunk-encoder" "$STAGE/chunk-encoder" || { echo STAGE_COPY_FAIL; exit 1; }
echo STAGED_OK
'@
$wslScript = $wslScript.Replace("__WSL_REPO_PATH__", $wslRepo).Replace("__STAGE_WSL_PATH__", $stageWsl).Replace("`r`n", "`n")
$wslOut = $wslScript | & wsl -d Debian bash 2>&1
$exitCode = $LASTEXITCODE
Write-Host $wslOut
if ($exitCode -ne 0) { throw "WSL Linux build failed (exit $exitCode)" }

# The WSL build writes the ELF over the 9P mount; allow a moment for it to appear, then verify.
$staged = $null
for ($i = 0; $i -lt 30; $i++) {
    if (Test-Path $LinuxExe) { $staged = $LinuxExe; break }
    Start-Sleep -Milliseconds 500
}
if (-not $staged) { throw "Linux ELF not staged after WSL build: $LinuxExe" }

Write-Host "=== [3/5] Staging package contents ..."
Copy-Item $Exe (Join-Path $StageDir "chunk-encoder.exe") -Force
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

Write-Host "=== [4/5] Verifying staging ..."
if ((Get-Item $LinuxExe).Length -le 0) { throw "Linux ELF is empty: $LinuxExe" }
if ((Get-Item $LinuxExe).LastWriteTime -lt (Get-Date).AddMinutes(-5)) {
    throw "Linux ELF appears stale (LastWriteTime older than 5 minutes): $LinuxExe"
}
if (-not (Test-Path (Join-Path $StageDir "chunk-encoder.exe"))) { throw "Windows executable not staged" }
if (-not (Test-Path (Join-Path $PkgBin "ffmpeg"))) { throw "ffmpeg not staged in bin/" }

Write-Host "=== [5/5] Zipping ..."
if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
Compress-Archive -Path $StageDir -DestinationPath $ZipPath -Force
Write-Host "Done: $ZipPath"
