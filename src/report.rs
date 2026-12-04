// Text report generation summarizing the full workflow result.

use std::fs;
use crate::engine::EngineResult;
use crate::analyze::DistributionSummary;

pub fn generate_report(result: &EngineResult, path: &std::path::Path) -> std::io::Result<()> {
    let mut s = String::new();
    s.push_str("=== ChunkEncoder Report ===\n");
    s.push_str(&format!("Generated: {}s since epoch\n", now().duration_since(std::time::SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs()));
    s.push_str("--- Input ---\n");
    s.push_str(&format!("  Path: {}\n", result.input));
    if let Some(src) = &result.source {
        s.push_str(&format!("  Codec: {}\n", src.codec));
        s.push_str(&format!("  Resolution: {}x{}\n", src.width, src.height));
        s.push_str(&format!("  FPS: {}/{}\n", src.fps_num, src.fps_den));
        s.push_str(&format!("  Duration: {:.2}s\n", src.duration));
        s.push_str(&format!("  Source avg bitrate: {} kbps\n", (src.avg_bitrate_bps / 1000.0) as u64));
    } else {
        s.push_str("  (source info unavailable)\n");
    }
    s.push_str("--- Encoder ---\n");
    s.push_str(&format!("  Selected: {}\n", result.encoder));
    s.push_str(&format!("  Preset: {}\n", result.preset));
    s.push_str(&format!("  Passes run: {}\n", result.num_passes));

    // Distribution summary.
    if !result.distribution.is_empty() {
        let sum = DistributionSummary::from(&result.distribution);
        s.push_str("--- Scene Bitrate Distribution ---\n");
        s.push_str(&format!("  Segments: {}\n", sum.num_segments));
        s.push_str(&format!("  Min bitrate: {} kbps\n", (sum.min_bitrate_bps / 1000.0) as u64));
        s.push_str(&format!("  Max bitrate: {} kbps\n", (sum.max_bitrate_bps / 1000.0) as u64));
        s.push_str(&format!("  Avg bitrate: {} kbps\n", (sum.avg_bitrate_bps / 1000.0) as u64));
    } else {
        s.push_str("--- Scene Bitrate Distribution --- (none detected)\n");
    }

    // Final results.
    s.push_str("--- Result ---\n");
    s.push_str(&format!("  Output path: {}\n", result.output));
    s.push_str(&format!("  Target VMAF requested: {:.0}\n", result.final_requested_bps));
    s.push_str(&format!("  Actual output bitrate: {} kbps\n", (result.final_actual_bps / 1000.0) as u64));

    // Quality metrics.
    {
        s.push_str("--- Quality vs Source ---\n");
        let q = &result.quality;
        if q.mean > 0.0 || !q.metric.is_empty() {
            s.push_str(&format!(
                "  Metric: {}\n  Mean score: {:.2} (target >= {:.0})\n  Worst-case 5th percentile: {:.2}\n",
                q.metric, q.mean, result.final_requested_bps, q.percentile5
            ));
        } else {
            s.push_str("  (not measured)\n");
        }
    }

    // Error.
    if let Some(err) = &result.error {
        s.push_str("--- Error ---\n");
        s.push_str(&format!("  {}\n", err));
    }

    fs::write(path, s)?;
    Ok(())
}

fn now() -> std::time::SystemTime {
    std::time::SystemTime::now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::Segment;
    use crate::engine::EngineResult;
    use crate::quality::QualityMetrics;
    use std::path::PathBuf;

    fn sample_result() -> EngineResult {
        EngineResult {
            input: "in.mp4".into(),
            output: "out.mp4".into(),
            encoder: "libsvtav1".into(),
            source: None,
            distribution: vec![
                Segment { start: 0.0, end: 10.0, duration: 10.0, size_bytes: 6_250_000, bitrate_bps: 5000.0 },
                Segment { start: 10.0, end: 20.0, duration: 10.0, size_bytes: 12_500_000, bitrate_bps: 10000.0 },
            ],
            final_requested_bps: 90.0,
            final_actual_bps: 7500.0,
            quality: QualityMetrics { metric: "vmaf".into(), mean: 91.0, percentile5: 88.0 },
            num_passes: 1,
            passes: vec![],
            report_path: PathBuf::new(),
            error: None,
            scene_crf: vec![20, 21],
            preset: "Balanced".into(),
        }
    }

    #[test]
    fn report_records_aggregates_and_preset_without_segment_listing() {
        let result = sample_result();
        let dir = std::env::temp_dir().join(format!("kilo_av1_report_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sample_report.txt");
        generate_report(&result, &path).expect("generate_report failed");
        let content = std::fs::read_to_string(&path).expect("could not read report");
        // Aggregate stats are present.
        assert!(content.contains("Segments: 2"), "missing segment count");
        assert!(content.contains("Min bitrate: 5 kbps"), "missing min bitrate");
        assert!(content.contains("Max bitrate: 10 kbps"), "missing max bitrate");
        // The applied preset label is recorded in the report.
        assert!(content.contains("Preset: Balanced"), "missing preset label");
        // Per-segment listing was dropped — no "  [N]:" lines remain.
        assert!(!content.contains("  [0]:"), "per-segment listing should be removed");
        assert!(!content.contains("  [1]:"), "per-segment listing should be removed");
        let _ = std::fs::remove_file(&path);
    }
}
