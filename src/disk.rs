// Free-disk-space queries for the pre-flight check that runs before every encode job.
//
// A job that dies half-way on a full disk wastes the whole encode, so the engine estimates the
// space a run needs (work-dir artifacts — chunk files, the combined intermediate and the final
// output — plus headroom for logs/reports) and compares it against the free space on the output
// filesystem before starting. No extra crates: two small FFI declarations (Windows
// GetDiskFreeSpaceExW, Unix statvfs) instead of a dependency.

use std::path::Path;

/// Free bytes available on the filesystem containing `path`, or None when unknown
/// (path does not exist yet, unsupported platform, FFI failure).
pub fn free_space(path: &Path) -> Option<u64> {
    // Prefer an existing ancestor directory: the output directory may not exist yet.
    let mut p = path.to_path_buf();
    loop {
        if p.exists() {
            let r = free_space_of(&p);
            if r.is_some() { return r; }
        }
        if !p.pop() { return None; }
    }
}

#[cfg(windows)]
fn free_space_of(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    unsafe {
        let mut free_bytes = 0u64;
        let mut total_bytes = 0u64;
        let mut total_free = 0u64;
        let ok = GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_bytes, &mut total_bytes, &mut total_free);
        if ok != 0 { Some(free_bytes) } else { None }
    }
}

#[cfg(windows)]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        dir_name: *const u16,
        free_bytes_available: *mut u64,
        number_of_bytes: *mut u64,
        total_free_bytes: *mut u64,
    ) -> i32;
}

#[cfg(not(windows))]
#[repr(C)]
struct Statvfs {
    f_bsize: u64,
    f_frsize: u64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_favail: u64,
    f_fsid: u64,
    f_flag: u64,
    f_namemax: u64,
}

#[cfg(not(windows))]
fn free_space_of(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf = Statvfs {
        f_bsize: 0, f_frsize: 0, f_blocks: 0, f_bfree: 0, f_bavail: 0,
        f_files: 0, f_ffree: 0, f_favail: 0, f_fsid: 0, f_flag: 0, f_namemax: 0,
    };
    let rc = unsafe { statvfs(c.as_ptr(), &mut buf) };
    if rc == 0 {
        // Prefer the fragment size, fall back to the block size; use f_bavail (space available
        // to unprivileged users, the one that matters for the encode).
        let unit = if buf.f_frsize > 0 { buf.f_frsize } else { buf.f_bsize };
        Some(buf.f_bavail.saturating_mul(unit))
    } else {
        None
    }
}

#[cfg(not(windows))]
unsafe extern "C" {
    fn statvfs(path: *const std::os::raw::c_char, buf: *mut Statvfs) -> i32;
}

/// Estimated disk space (bytes) an encode job of a source this large needs on the OUTPUT
/// filesystem, beyond the source file itself. The chunked pipeline keeps ~3x the expected
/// output on disk at peak (per-chunk files + the combined intermediate + the final output);
/// with typical AV1 compression the output stays well under the input size, so 2x the input
/// size plus 256 MB of headroom (logs, reports, filesystem slack) is a safe estimate.
pub fn estimate_needed(input_size_bytes: u64) -> u64 {
    input_size_bytes.saturating_mul(2).saturating_add(256 * 1024 * 1024)
}

/// Human-readable byte size (B/KB/MB/GB) for log/report messages.
pub fn human_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    if bytes < KB { format!("{} B", bytes) }
    else if bytes < MB { format!("{:.1} KB", bytes as f64 / KB as f64) }
    else if bytes < GB { format!("{:.1} MB", bytes as f64 / MB as f64) }
    else { format!("{:.2} GB", bytes as f64 / GB as f64) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_is_known_for_an_existing_directory() {
        let dir = std::env::temp_dir();
        let free = free_space(&dir).expect("free space query failed");
        assert!(free > 0, "free space must be positive, got {}", free);
        // A path that does not exist yet still resolves through its first existing ancestor.
        let deep = dir.join("chunkenc_disk_test_missing_subdir").join("file.mkv");
        assert!(free_space(&deep).is_some(), "ancestor lookup must succeed");
    }

    #[test]
    fn estimate_needed_scales_with_input_and_has_headroom() {
        assert_eq!(estimate_needed(0), 256 * 1024 * 1024);
        assert_eq!(estimate_needed(1_000_000_000), 2_000_000_000 + 256 * 1024 * 1024);
        // Saturating, never wrapping around on huge inputs.
        let big = estimate_needed(u64::MAX / 2);
        assert!(big >= u64::MAX / 2);
    }

    #[test]
    fn human_size_formats_units() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2 * 1024 * 1024), "2.0 MB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.00 GB");
    }
}