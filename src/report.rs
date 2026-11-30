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
    s.push_str(&format!("  Passes run: {}\n", result.num_passes));

    // Distribution summary.
    if !result.distribution.is_empty() {
        let sum = DistributionSummary::from(&result.distribution);
        s.push_str("--- Scene Bitrate Distribution ---\n");
        s.push_str(&format!("  Segments: {}\n", sum.num_segments));
        s.push_str(&format!("  Min bitrate: {} kbps\n", (sum.min_bitrate_bps / 1000.0) as u64));
        s.push_str(&format!("  Max bitrate: {} kbps\n", (sum.max_bitrate_bps / 1000.0) as u64));
        s.push_str(&format!("  Avg bitrate: {} kbps\n", (sum.avg_bitrate_bps / 1000.0) as u64));
        // List each segment (cap for readability), including per-scene CRF.
        for (i, seg) in result.distribution.iter().enumerate() {
            if i >= 25 { break; }
            let crf = result.scene_crf.get(i).map(|c| format!(" @CRF {}", c)).unwrap_or_default();
            s.push_str(&format!("  [{}]: {}{}\n", i, seg, &crf));
        }
        if result.distribution.len() > 25 {
            s.push_str(&format!("  ... (+{})\n", result.distribution.len() - 25));
        }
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
