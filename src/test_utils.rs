//! Shared helpers for the integration-style tests. Centralize the fixture video path and
//! scratch output locations so the test suite runs on any machine / CI checkout instead of
//! only where `G:\av1test\tA.mp4` happens to exist.

use std::path::PathBuf;

/// Per-process scratch directory for test outputs.
pub fn test_dir() -> PathBuf {
    let base = std::env::temp_dir().join(format!("chunk_encoder_test_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&base);
    base
}

/// The video file used by the integration tests.
///
/// Resolution order:
/// 1. `CHUNK_ENCODER_TEST_VIDEO` environment variable (explicit override).
/// 2. The standard dev fixture `G:\av1test\tA.mp4` (the full-resolution reference video).
/// 3. A short 1920x1080@24fps libx264 clip generated on demand from `testsrc`, cached in
///    the scratch directory.
pub fn test_video() -> PathBuf {
    if let Ok(v) = std::env::var("CHUNK_ENCODER_TEST_VIDEO") {
        let p = PathBuf::from(v);
        assert!(p.exists(), "CHUNK_ENCODER_TEST_VIDEO points to missing file: {}", p.display());
        return p;
    }
    let fixed = PathBuf::from("G:\\av1test\\tA.mp4");
    if fixed.exists() {
        return fixed;
    }
    let out = test_dir().join("tA_generated.mp4");
    if !out.exists() {
        let ff = crate::embed::ffmpeg_path();
        let status = std::process::Command::new(&ff)
            .args([
                "-y",
                "-f",
                "testsrc",
                "-t",
                "3",
                "-r",
                "24",
                "-s",
                "1920x1080",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
            ])
            .arg(&out)
            .status();
        match status {
            Ok(s) if s.success() => {}
            other => panic!("failed to generate test video at {}: {:?}", out.display(), other),
        }
        assert!(out.exists(), "test video generation produced no file: {}", out.display());
    }
    out
}

/// A scratch output path inside the shared test directory.
pub fn temp_output(stem: &str) -> PathBuf {
    test_dir().join(stem)
}
