//! Shared helpers for the integration-style tests. Centralize the fixture video path and
//! scratch output locations so the test suite runs on any machine / CI checkout instead of
//! only where `G:\av1test\tA.mp4` happens to exist.

use std::path::PathBuf;

/// Per-process scratch directory for test outputs. Lives inside the project's
/// `target/` directory, never the system temp: the project rule is that scratch
/// (app probe files and test outputs alike) stays on the job/data disk or in
/// RAM, not on the system SSD.
pub fn test_dir() -> PathBuf {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("test_scratch_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&base);
    base
}

/// Serializes on-demand fixture generation across parallel test threads (a
/// half-written fixture would make concurrent consumers fail with "Invalid data").
static FIXTURE_GEN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The video file used by the integration tests.
///
/// Resolution order:
/// 1. `CHUNK_ENCODER_TEST_VIDEO` environment variable (explicit override).
/// 2. The standard dev fixture `G:\av1test\tA.mp4` (the full-resolution reference video).
/// 3. A short 1920x1080@24fps libx264 clip generated on demand from three lavfi sources
///    concatenated with hard scene cuts, cached in the scratch directory.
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
        let _guard = FIXTURE_GEN.lock().unwrap_or_else(|e| e.into_inner());
        if !out.exists() {
            let ff = crate::embed::ffmpeg_path();
            // Canonical lavfi form: a bare `-f testsrc` (without `-i`) is parsed as an output
            // format by current ffmpeg builds and fails with "Requested output format 'testsrc'
            // is not known" (exit -22). Three different sources concatenated with hard cuts
            // give the scene-boundary detector real per-frame scores — a single continuous
            // testsrc pattern produces none.
            let tmp = test_dir().join(format!("tA_generated.{}.part.mp4", std::process::id()));
            let status = std::process::Command::new(&ff)
                .args([
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=1920x1080:rate=24:duration=1",
                    "-f",
                    "lavfi",
                    "-i",
                    "smptebars=size=1920x1080:rate=24:duration=1",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=1920x1080:rate=24:duration=1",
                    "-filter_complex",
                    "[0:v][1:v][2:v]concat=n=3:v=1:a=0[v]",
                    "-map",
                    "[v]",
                    "-pix_fmt",
                    "yuv420p",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                ])
                .arg(&tmp)
                .status();
            match status {
                Ok(s) if s.success() => {}
                other => panic!("failed to generate test video at {}: {:?}", tmp.display(), other),
            }
            // Rename into place so consumers never observe a half-written file. If another
            // thread already placed a complete copy, the rename simply loses and we clean up.
            if std::fs::rename(&tmp, &out).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            assert!(out.exists(), "test video generation produced no file: {}", out.display());
        }
    }
    out
}

/// A scratch output path inside the shared test directory.
pub fn temp_output(stem: &str) -> PathBuf {
    test_dir().join(stem)
}
