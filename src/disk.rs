// Free-disk-space queries for the pre-flight check that runs before every encode job and for
// the in-job monitor that pauses the chunk loop while the disk is low.
//
// A job that dies half-way on a full disk wastes the whole encode, so the engine estimates the
// space a run needs (work-dir artifacts — chunk files, the combined intermediate and the final
// output — plus headroom for logs/reports) and compares it against the free space on the output
// filesystem before starting; during the run it pauses before each new chunk while the space
// stays below the low-space threshold. No extra crates: two small FFI declarations (Windows
// GetDiskFreeSpaceExW, Unix statvfs) instead of a dependency.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Free bytes available on the filesystem containing `path`, or None when unknown
/// (path does not exist yet, unsupported platform, FFI failure).
pub fn free_space(path: &Path) -> Option<u64> {
    space_info(path).map(|(free, _)| free)
}

/// `(free, total)` bytes on the filesystem containing `path`, or None when unknown.
pub fn space_info(path: &Path) -> Option<(u64, u64)> {
    // Prefer an existing ancestor directory: the output directory may not exist yet.
    let mut p = path.to_path_buf();
    loop {
        if p.exists() {
            let r = space_info_of(&p);
            if r.is_some() { return r; }
        }
        if !p.pop() { return None; }
    }
}

#[cfg(windows)]
fn space_info_of(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    unsafe {
        let mut free_bytes = 0u64;
        let mut total_bytes = 0u64;
        let mut total_free = 0u64;
        let ok = GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_bytes, &mut total_bytes, &mut total_free);
        if ok != 0 { Some((free_bytes, total_bytes)) } else { None }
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
fn space_info_of(path: &Path) -> Option<(u64, u64)> {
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
        Some((buf.f_bavail.saturating_mul(unit), buf.f_blocks.saturating_mul(unit)))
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

/// True when the filesystem is considered low on space: less than 1 GB free, or less
/// than 5% of its total capacity. Used by the in-job disk monitor.
pub fn low_space(free: u64, total: u64) -> bool {
    const LOW_ABS: u64 = 1024 * 1024 * 1024; // 1 GB
    free < LOW_ABS || (total > 0 && free.saturating_mul(20) < total)
}

/// Block until the filesystem holding `path` is no longer low on space, or `cancelled` is
/// set. The work dir keeps growing during a chunked run (references + chunk files), so a
/// pre-flight check alone cannot catch a disk that fills up mid-job: this pauses the chunk
/// loop instead of letting ffmpeg fail with "No space left on device". Logs a warning when
/// entering the low state and a resumption note once space is freed; polls every 5 seconds.
/// Returns immediately when the space is unknown or already sufficient.
pub fn wait_for_space_if_low(path: &Path, log: &crate::ffmpeg::CmdLog, cancelled: Option<&AtomicBool>) {
    let mut was_low = false;
    loop {
        let (free, total) = match space_info(path) { Some(v) => v, None => return };
        if !low_space(free, total) {
            if was_low {
                crate::ffmpeg::log_push(log, format!(
                    "[DISK] space restored ({} free of {}) — resuming",
                    human_size(free), human_size(total)
                ));
            }
            return;
        }
        if !was_low {
            was_low = true;
            crate::ffmpeg::log_warning(log, format!(
                "[DISK] low disk space ({} free of {}) — pausing the job until space is freed",
                human_size(free), human_size(total)
            ));
        }
        // Poll every 5 seconds in 100 ms steps so Cancel stays responsive.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(c) = cancelled { if c.load(Ordering::Relaxed) { return; } }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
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
    use std::sync::{Arc, Mutex};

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

    #[test]
    fn low_space_thresholds() {
        let gb = 1024u64 * 1024 * 1024;
        // Absolute floor: under 1 GB free is low regardless of the total.
        assert!(low_space(512 * 1024 * 1024, 1024 * gb));
        // The absolute floor is strict: exactly 1 GB free is not low (2 GB disk: the
        // relative floor 20 GB does not trigger either).
        assert!(!low_space(1024 * gb, 2 * gb));
        // Relative floor: under 5% of the total is low even with more than 1 GB free.
        assert!(low_space(2 * gb, 1024 * gb), "0.2% of a 1 TB disk is low");
        assert!(low_space(40 * gb, 1024 * gb), "3.9% of a 1 TB disk is low");
        assert!(!low_space(60 * gb, 1024 * gb), "5.9% of a 1 TB disk is healthy");
        // Unknown total (0): the absolute floor still applies.
        assert!(low_space(10 * 1024 * 1024, 0));
        assert!(!low_space(2 * gb, 0));
    }

    #[test]
    fn space_info_reports_free_and_total() {
        let dir = std::env::temp_dir();
        let (free, total) = space_info(&dir).expect("space info failed");
        assert!(free > 0, "free must be positive");
        assert!(total >= free, "total must be >= free");
    }

    #[test]
    fn wait_for_space_returns_immediately_when_not_low() {
        // The temp dir has plenty of space, so the wait must return without blocking
        // (and must be cancel-safe even when not low).
        let log: crate::ffmpeg::CmdLog = Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let cancelled = AtomicBool::new(false);
        let start = Instant::now();
        wait_for_space_if_low(&std::env::temp_dir(), &log, Some(&cancelled));
        assert!(start.elapsed() < Duration::from_secs(2), "must not block when space is sufficient");
    }
}