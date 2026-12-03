// Resolves ffmpeg / ffprobe at runtime (cross-platform): prefers the copy shipped next to the
// executable (<exe_dir>/bin/, e.g. ffmpeg.exe on Windows or ffmpeg on Linux), then the system
// PATH. This keeps the final binary small and the build fast (no embedded binaries) while
// staying fully portable when packaged with the binaries in the bin/ folder next to the exe.

use std::fs;
use std::path::{Path, PathBuf};

/// Directory containing the running executable.
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .map(|p| p.parent().unwrap_or(Path::new(".")).to_path_buf())
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// Directory where co-installed binaries live, right next to the executable.
pub fn bin_dir() -> PathBuf {
    let dir = exe_dir().join("bin");
    fs::create_dir_all(&dir).ok();
    dir
}

/// In development/test builds (no packaging) the build script copies the vendor
/// binaries into <OUT_DIR>/bin. This is the fallback location for those builds.
fn out_dir_bin() -> PathBuf {
    Path::new(env!("OUT_DIR")).join("bin")
}

/// Find an executable by name on the system PATH (with or without the .exe extension).
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?.to_string_lossy().into_owned();
    for dir in path.split(std::path::MAIN_SEPARATOR) {
        if dir.is_empty() { continue; }
        for cand in [name, format!("{}{}", name, ".exe").as_str()] {
            let p = Path::new(&dir).join(cand);
            if p.is_file() { return Some(p); }
        }
    }
    None
}



/// On Unix, ensures the execute bit is set (no-op on Windows).
#[cfg(not(windows))]
fn ensure_executable(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(p) {
        let mut perms = meta.permissions();
        if perms.mode() & 0o111 == 0 {
            perms.set_mode(perms.mode() | 0o755);
            let _ = fs::set_permissions(p, perms);
        }
    }
}
#[cfg(windows)]
fn ensure_executable(_p: &Path) {}

/// Return the path to ffmpeg: <exe_dir>/bin/ffmpeg first, then a copy next to the
/// executable, then the system PATH.
pub fn ffmpeg_path() -> PathBuf {
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    for candidate in [bin_dir().join(name), out_dir_bin().join(name), exe_dir().join(name)] {
        if candidate.exists() {
            ensure_executable(&candidate);
            return candidate;
        }
    }
    find_in_path("ffmpeg").unwrap_or_else(|| bin_dir().join(name))
}

/// Return the path to ffprobe: <exe_dir>/bin/ffprobe first, then a copy next to the
/// executable, then the system PATH.
pub fn ffprobe_path() -> PathBuf {
    let name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };
    for candidate in [bin_dir().join(name), out_dir_bin().join(name), exe_dir().join(name)] {
        if candidate.exists() {
            ensure_executable(&candidate);
            return candidate;
        }
    }
    find_in_path("ffprobe").unwrap_or_else(|| bin_dir().join(name))
}

/// Per-job work folder. When `work_dir` is provided and non-empty, the folder is created inside
/// it (i.e. <work_dir>/.av1_work_<output_stem>/) so temp chunks can be kept off the output's
/// directory (e.g. avoiding slow network shares); otherwise it falls back to next to the output:
/// <output_parent>/.av1_work_<output_stem>/ — deterministic per output file, so chunks completed
/// by a previous (cancelled or failed) run can be resumed.
pub fn job_tmp_dir(output: &Path, work_dir: Option<&Path>) -> PathBuf {
    let parent = match work_dir {
        Some(w) if !w.as_os_str().is_empty() => w.to_path_buf(),
        _ => match output.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        },
    };
    let stem = output
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "video".to_string());
    parent.join(format!(".av1_work_{stem}"))
}

/// Build a full command-args slice for an executable path.
#[allow(dead_code)]
pub fn cmd(args: &[PathBuf]) -> Vec<String> {
    args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
}
