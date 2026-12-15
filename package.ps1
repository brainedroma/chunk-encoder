# Builds the release binary for Windows (native cargo) and for Linux (native cargo inside WSL
# Debian on a Windows host, native cargo on a Linux host) and packages each platform into its
# own self-contained release zip:
#   dist/chunk-encoder-v<VERSION>-windows.zip  -> chunk-encoder.exe + Windows bin/ tools
#   dist/chunk-encoder-v<VERSION>-linux.zip    -> Linux ELF chunk-encoder + Linux bin/ tools
# Before building, the version in Cargo.toml is bumped by one patch step (e.g. 0.99.4 ->
# 0.99.5) unless the -NoBump switch is passed, in which case the current version is packaged.
# -Platform limits the run to one stage (used by the CI release workflow so each runner only
# builds and zips its own platform); "both" keeps the historical local behaviour.
param(
    [switch]$NoBump,
    [ValidateSet("windows", "linux", "both")][string]$Platform = "both"
)

$ErrorActionPreference = "Stop"

$WantWin   = $Platform -in @("windows", "both")
$WantLinux = $Platform -in @("linux", "both")
$OnWindows = $IsWindows

$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$ReleaseDir = Join-Path $Root "target\release"
$VendorDir  = Join-Path $Root "vendor"
$DistDir    = Join-Path $Root "dist"
$CargoToml  = Join-Path $Root "Cargo.toml"

function Get-CargoVersion {
    param([string]$path)
    $content = Get-Content -Raw $path
    if ($content -match '(?m)^version\s*=\s*"([^"]+)"') { return $Matches[1] }
    throw "Could not parse version from $path"
}

# Render a semver string like "0.54.0" as its short display form "0.54" (for titles + zip names).
function Get-DisplayVersion {
    param([string]$version)
    if ($version.EndsWith(".0")) { return $version.Substring(0, $version.Length - 2) }
    return $version
}

# Bump the patch component: "0.99.4" -> "0.99.5", "0.99" -> "0.99.1". The old
# "increment minor" rule turned 0.99.3 into 0.100.0, which read as a new major
# series and confused the release naming; the recent series is patch-based.
function Get-BumpedVersion {
    param([string]$version)
    $parts = $version.Split(".")
    $major = [int]$parts[0]
    $minor = if ($parts.Count -gt 1) { [int]$parts[1] } else { 0 }
    $patch = if ($parts.Count -gt 2) { [int]$parts[2] } else { 0 }
    "$major.$($minor).$($patch + 1)"
}

$currentVersion = Get-CargoVersion $CargoToml
if ($NoBump) {
    $version = $currentVersion
} else {
    $version = Get-BumpedVersion $currentVersion
    $newContent = (Get-Content -Raw $CargoToml).Replace("`"$currentVersion`"", "`"$version`"")
    [System.IO.File]::WriteAllText($CargoToml, $newContent, [System.Text.UTF8Encoding]::new())
    Write-Host "Bumped version: $currentVersion -> $version"
}
$displayVersion = Get-DisplayVersion $version
Write-Host "Packaging chunk-encoder v$displayVersion ($Platform)"

$WinStage = Join-Path $DistDir ("chunk-encoder-v{0}-windows" -f $displayVersion)
$LinuxStage = Join-Path $DistDir ("chunk-encoder-v{0}-linux" -f $displayVersion)
$WinBin = Join-Path $WinStage "bin"
$LinuxBin = Join-Path $LinuxStage "bin"
$WinZip = Join-Path $DistDir ("chunk-encoder-v{0}-windows.zip" -f $displayVersion)
$LinuxZip = Join-Path $DistDir ("chunk-encoder-v{0}-linux.zip" -f $displayVersion)
$LinuxExe = Join-Path $LinuxStage "chunk-encoder"

# Fresh staging directories each run so every zip reflects only the freshly built binaries.
$stageDirs = @()
if ($WantWin) { $stageDirs += $WinStage }
if ($WantLinux) { $stageDirs += $LinuxStage }
foreach ($dir in $stageDirs) {
    if (Test-Path $dir) { Remove-Item $dir -Recurse -Force }
    New-Item -ItemType Directory -Path $dir -Force | Out-Null
    New-Item -ItemType Directory -Path (Join-Path $dir "bin") -Force | Out-Null
}

if ($WantWin) {
    Write-Host "=== [1/5] Building Windows release binary ..."
    # Direct invocation: with $ErrorActionPreference = "Stop" cargo's stderr still flows to
    # the console (no 2>&1 redirect), so no NativeCommandError is raised. The earlier
    # Start-Process -Wait variant hung on the Windows runner after cargo printed its final
    # line (job stuck ~1 h with no further output).
    & cargo build --release --manifest-path (Join-Path $Root "Cargo.toml")
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed (exit $LASTEXITCODE)" }
    Write-Host "=== [1b/5] Making the in-place executable self-contained ..."
    $Exe = Join-Path $ReleaseDir "chunk-encoder.exe"
    if (-not (Test-Path $Exe)) { throw "Release binary not found: $Exe" }
    # The runtime looks for the binaries in <exe_dir>\bin before falling back to PATH.
    $ExeBinDir = Join-Path $ReleaseDir "bin"
    New-Item -ItemType Directory -Path $ExeBinDir -Force | Out-Null
    foreach ($name in @("ffmpeg.exe", "ffprobe.exe", "vmaf.exe")) {
        $src = Join-Path $VendorDir $name
        if (Test-Path $src) { Copy-Item $src $ExeBinDir -Force }
    }
    # External VMAF model files next to the CLI (src/quality.rs resolves bin/models/<name>.json).
    $ModelSrc = Join-Path $VendorDir "models"
    if (Test-Path $ModelSrc) { Copy-Item $ModelSrc (Join-Path $ExeBinDir "models") -Recurse -Force }
    Write-Host "=== [1c/5] Windows binary staged in place ..."
}

if ($WantLinux) {
    Write-Host "=== [2/5] Building Linux ELF ..."
    if ($OnWindows) {
        # Windows host: compile inside WSL Debian (the historical local path). Map the
        # Windows repo path to its WSL equivalent; wslpath strips backslashes, so the
        # path must be passed with forward slashes.
        $repoFwd = $Root.Replace("\", "/")
        $wslRepo = & wsl -d Debian wslpath -u $repoFwd
        if ([string]::IsNullOrWhiteSpace($wslRepo) -or -not $wslRepo.StartsWith("/mnt/")) {
            throw "Unexpected WSL repo path: '$wslRepo'"
        }
        $stageWsl = "$wslRepo/dist/chunk-encoder-v$displayVersion-linux"
        # The WSL side runs this script: it syncs the minimal set of project files into a
        # native build directory, compiles the release binary there, and stages the
        # resulting ELF back into the package staging directory (via /mnt/... on the 9P
        # mount). The build directory is wiped each run so the packaged binary is always
        # freshly compiled. Placeholders are filled in below.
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
        # Write the build script to a file (UTF-8, no BOM) so WSL's bash reads it cleanly.
        # Piping the string straight into bash makes PowerShell prepend a UTF-8 BOM to
        # stdin, which corrupts line 1.
        $wslScriptPath = Join-Path $DistDir ".wsl_build.sh"
        [System.IO.File]::WriteAllText($wslScriptPath, $wslScript, [System.Text.UTF8Encoding]::new())
        $wslOut = & wsl -d Debian bash "$wslRepo/dist/.wsl_build.sh" 2>&1
        $exitCode = $LASTEXITCODE
        Write-Host $wslOut
        Remove-Item $wslScriptPath -Force -ErrorAction SilentlyContinue
        if ($exitCode -ne 0) { throw "WSL Linux build failed (exit $exitCode)" }

        # The WSL build writes the ELF over the 9P mount; allow a moment for it to appear.
        $staged = $null
        for ($i = 0; $i -lt 30; $i++) {
            if (Test-Path $LinuxExe) { $staged = $LinuxExe; break }
            Start-Sleep -Milliseconds 500
        }
        if (-not $staged) { throw "Linux ELF not staged after WSL build: $LinuxExe" }
    } else {
        # Linux host (CI): the workflow builds the release binary natively beforehand;
        # fall back to building here when it is missing (manual local runs on Linux).
        $native = Join-Path $ReleaseDir "chunk-encoder"
        if (-not (Test-Path $native)) {
            & cargo build --release --manifest-path (Join-Path $Root "Cargo.toml")
            if ($LASTEXITCODE -ne 0) { throw "cargo build failed (exit $LASTEXITCODE)" }
        }
        if (-not (Test-Path $native)) { throw "Linux release binary not found: $native" }
        Copy-Item $native $LinuxExe -Force
    }
}

Write-Host "=== [3/5] Staging package contents ..."
$ModelSrc = Join-Path $VendorDir "models"
if ($WantWin) {
    Copy-Item (Join-Path $ReleaseDir "chunk-encoder.exe") (Join-Path $WinStage "chunk-encoder.exe") -Force
    foreach ($name in @("ffmpeg.exe", "ffprobe.exe", "vmaf.exe")) {
        $src = Join-Path $VendorDir $name
        if (Test-Path $src) { Copy-Item $src (Join-Path $WinBin $name) -Force }
    }
}
if ($WantLinux) {
    foreach ($name in @("ffmpeg", "ffprobe", "vmaf")) {
        $src = Join-Path $VendorDir $name
        if (Test-Path $src) { Copy-Item $src (Join-Path $LinuxBin $name) -Force }
    }
}
# External VMAF model files: platform-independent, shipped in every package.
if (Test-Path $ModelSrc) {
    if ($WantWin) { Copy-Item $ModelSrc (Join-Path $WinBin "models") -Recurse -Force }
    if ($WantLinux) { Copy-Item $ModelSrc (Join-Path $LinuxBin "models") -Recurse -Force }
}
# Bundle the 3D (MVC) decoders and their README into the packages so Blu-ray 3D sources
# work out of the box (runtime resolution order lives in src/mvc.rs).
if ($WantWin) {
    foreach ($name in @("FRIMDecode64.exe", "FRIMDecode.exe", "sample_decode.exe", "ldecod.exe")) {
        $src = Join-Path $VendorDir $name
        if (Test-Path $src) { Copy-Item $src (Join-Path $WinBin $name) -Force }
    }
}
if ($WantLinux) {
    foreach ($name in @("FRIMDecode64", "FRIMDecode", "sample_decode", "ldecod")) {
        $src = Join-Path $VendorDir $name
        if (Test-Path $src) { Copy-Item $src (Join-Path $LinuxBin $name) -Force }
    }
}
$vendorReadme = Join-Path $VendorDir "README.md"
if (Test-Path $vendorReadme) {
    if ($WantWin) { Copy-Item $vendorReadme (Join-Path $WinStage "README-vendor.md") -Force }
    if ($WantLinux) { Copy-Item $vendorReadme (Join-Path $LinuxStage "README-vendor.md") -Force }
}

# No bundled settings.json on purpose: when the file is absent the app falls back to the
# exact code defaults (load_settings per-key defaults + DEFAULT_PRESET_IDX = Balanced+),
# and writes its own settings.json next to the executable on the first settings change.
# A bundled copy only ever drifts from the code (it once shipped preset_idx=2/Balanced
# while the default had moved to Balanced+).

# Ship the versioned user manuals and changelog inside every release zip; regenerate the
# manuals if missing. make_manual.py reads the version from Cargo.toml (already bumped above)
# and writes ChunkEncoder_Manual_v<VER>_IT.pdf / _EN.pdf, removing stale older-version PDFs.
$ManualIt = Join-Path $Root ("assets\ChunkEncoder_Manual_v{0}_IT.pdf" -f $displayVersion)
$ManualEn = Join-Path $Root ("assets\ChunkEncoder_Manual_v{0}_EN.pdf" -f $displayVersion)
if (-not (Test-Path $ManualIt) -or -not (Test-Path $ManualEn)) {
    Write-Host "Regenerating user manuals via make_manual.py ..."
    python (Join-Path $Root "make_manual.py") 2>&1 | Out-Null
}
foreach ($m in @($ManualIt, $ManualEn)) {
    if (-not (Test-Path $m)) { throw "Manual not found after generation: $m" }
    if ($WantWin) { Copy-Item $m (Join-Path $WinStage (Split-Path -Leaf $m)) -Force }
    if ($WantLinux) { Copy-Item $m (Join-Path $LinuxStage (Split-Path -Leaf $m)) -Force }
}
if ($WantWin) { Copy-Item (Join-Path $Root "CHANGELOG.md") (Join-Path $WinStage "CHANGELOG.md") -Force }
if ($WantLinux) { Copy-Item (Join-Path $Root "CHANGELOG.md") (Join-Path $LinuxStage "CHANGELOG.md") -Force }
# Netflix VMAF (BSD-2-Clause) ships with the bundled CLI and models: its license text
# travels next to THIRD_PARTY_LICENSES.md in every release.
if ($WantWin) { Copy-Item (Join-Path $VendorDir "LICENSE.vmaf.txt") (Join-Path $WinStage "LICENSE-VMAF.txt") -Force }
if ($WantLinux) { Copy-Item (Join-Path $VendorDir "LICENSE.vmaf.txt") (Join-Path $LinuxStage "LICENSE-VMAF.txt") -Force }
# Ship the project license, third-party attributions and the README inside every release zip.
foreach ($doc in @("LICENSE", "THIRD_PARTY_LICENSES.md", "README.md")) {
    $docSrc = Join-Path $Root $doc
    if (Test-Path $docSrc) {
        if ($WantWin) { Copy-Item $docSrc (Join-Path $WinStage $doc) -Force }
        if ($WantLinux) { Copy-Item $docSrc (Join-Path $LinuxStage $doc) -Force }
    }
}

# Linux desktop launcher: .desktop entry + icon + install/uninstall scripts so the
# binary appears in the system menu (XFCE/GNOME/KDE) with its icon. The install
# script rewrites Exec= to the absolute path of the extracted folder; run it with
# "sh install-linux.sh" so a lost exec bit after unzip cannot break it.
if ($WantLinux) {
    Copy-Item (Join-Path $Root "assets\icon.png") (Join-Path $LinuxStage "icon.png") -Force
    Copy-Item (Join-Path $Root "linux\chunk-encoder.desktop") (Join-Path $LinuxStage "chunk-encoder.desktop") -Force
    Copy-Item (Join-Path $Root "linux\install-linux.sh") (Join-Path $LinuxStage "install-linux.sh") -Force
    Copy-Item (Join-Path $Root "linux\uninstall-linux.sh") (Join-Path $LinuxStage "uninstall-linux.sh") -Force
}

Write-Host "=== [4/5] Verifying staging ..."
if ($WantWin) {
    if ((Get-Item (Join-Path $WinStage "chunk-encoder.exe")).Length -le 0) { throw "Windows executable is empty" }
    if (-not (Test-Path (Join-Path $WinBin "ffmpeg.exe"))) { throw "ffmpeg.exe not staged in Windows bin/" }
}
if ($WantLinux) {
    if ((Get-Item $LinuxExe).Length -le 0) { throw "Linux ELF is empty: $LinuxExe" }
    if ($OnWindows -and (Get-Item $LinuxExe).LastWriteTime -lt (Get-Date).AddMinutes(-5)) {
        throw "Linux ELF appears stale (LastWriteTime older than 5 minutes): $LinuxExe"
    }
    if (-not (Test-Path (Join-Path $LinuxBin "ffmpeg"))) { throw "ffmpeg not staged in Linux bin/" }
}

Write-Host "=== [5/5] Zipping ..."
if ($WantWin) {
    if (Test-Path $WinZip) { Remove-Item $WinZip -Force }
    Compress-Archive -Path $WinStage -DestinationPath $WinZip -Force
}
if ($WantLinux) {
    if (Test-Path $LinuxZip) { Remove-Item $LinuxZip -Force }
    Compress-Archive -Path $LinuxStage -DestinationPath $LinuxZip -Force
}
Write-Host "Done:"
if ($WantWin) { Write-Host "  $WinZip" }
if ($WantLinux) { Write-Host "  $LinuxZip" }