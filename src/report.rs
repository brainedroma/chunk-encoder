// Text report generation summarizing the full workflow result.

use std::fs;
use crate::engine::EngineResult;
use crate::analyze::DistributionSummary;

pub fn generate_report(result: &EngineResult, path: &std::path::Path) -> std::io::Result<()> {
    let mut s = String::new();
    s.push_str(&format!("=== ChunkEncoder {} Report ===\n", env!("CARGO_PKG_VERSION")));
    s.push_str(&format!("Generated: {}\n", format_utc_timestamp()));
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

    // External .srt subtitles auto-discovered next to the source and muxed into the output.
    s.push_str("--- External Subtitles ---\n");
    if result.external_subtitles.is_empty() {
        s.push_str("  (none discovered)\n");
    } else {
        for sub in &result.external_subtitles {
            s.push_str(&format!("  {}\n", sub));
        }
    }

    // External audio files auto-discovered next to the source and muxed into the output.
    s.push_str("--- External Audio ---\n");
    if result.external_audio.is_empty() {
        s.push_str("  (none discovered)\n");
    } else {
        for audio in &result.external_audio {
            s.push_str(&format!("  {}\n", audio));
        }
    }

    // Effective job settings actually applied to this run.
    s.push_str("--- Settings ---\n");
    s.push_str(&format!("  Ten-bit: {}\n", if result.ten_bit { "Yes" } else { "No" }));
    s.push_str(&format!("  Workers: {}\n", result.workers));
    s.push_str(&format!("  Min bitrate fraction: {}\n", result.min_bitrate_fraction));
    s.push_str(&format!("  Film grain: {}\n", result.film_grain_mode.label()));
    s.push_str(&format!("  Audio codec: {}\n", result.audio_codec_label));
    s.push_str(&format!("  3D Stereo Mode: {}\n", result.stereo_3d));
    s.push_str(&format!("  Elapsed time: {}\n", format_elapsed(result.elapsed_seconds)));

    // File sizes and compression ratio.
    s.push_str("--- Size ---\n");
    s.push_str(&format!("  Input size: {}\n", human_size(result.input_size_bytes)));
    s.push_str(&format!("  Output size: {}\n", human_size(result.output_size_bytes)));
    let ratio = if result.input_size_bytes > 0 && result.output_size_bytes > 0 {
        result.output_size_bytes as f64 / result.input_size_bytes as f64
    } else {
        0.0
    };
    s.push_str(&format!("  Compression ratio: {:.2}x\n", ratio));

    s.push_str("--- Encoder ---\n");
    s.push_str(&format!("  Selected: {}\n", result.encoder));
    s.push_str(&format!("  Preset: {}\n", result.preset));
    s.push_str(&format!("  Passes run: {}\n", result.num_passes));

    // Distribution summary.
    if !result.distribution.is_empty() {
        let sum = DistributionSummary::from(&result.distribution);
        s.push_str("--- Source Scene Bitrate Distribution ---\n");
        s.push_str(&format!("  Segments: {}\n", sum.num_segments));
        s.push_str(&format!("  Min bitrate: {} kbps\n", (sum.min_bitrate_bps / 1000.0) as u64));
        s.push_str(&format!("  Max bitrate: {} kbps\n", (sum.max_bitrate_bps / 1000.0) as u64));
        s.push_str(&format!("  Avg bitrate: {} kbps\n", (sum.avg_bitrate_bps / 1000.0) as u64));
    } else {
        s.push_str("--- Source Scene Bitrate Distribution --- (none detected)\n");
    }

    // Per-chunk CRF / retry / film-grain statistics.
    s.push_str("--- CRF / Retry / Grain ---\n");
    if result.chunks.is_empty() {
        s.push_str("  (no chunks measured)\n");
    } else {
        let crfs: Vec<u32> = result.chunks.iter().map(|o| o.crf).collect();
        let min_crf = *crfs.iter().min().unwrap_or(&0);
        let max_crf = *crfs.iter().max().unwrap_or(&0);
        s.push_str(&format!("  CRF range used: {} - {}\n", min_crf, max_crf));
        let retries = result.chunks.iter().filter(|o| o.attempts > 1).count();
        let extra_attempts: usize = result.chunks.iter().map(|o| o.attempts.saturating_sub(1)).sum();
        s.push_str(&format!("  Chunks requiring retry: {} ({} extra attempts)\n", retries, extra_attempts));
        let mut reasons: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
        for o in result.chunks.iter() {
            for r in &o.retry_reasons {
                *reasons.entry(r.clone()).or_insert(0) += 1;
            }
        }
        if !reasons.is_empty() {
            let listing = reasons.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ");
            s.push_str(&format!("  Retry reasons (primary, per failed attempt): {listing}\n"));
        }
        let first_ok = result.chunks.iter().filter(|o| o.first_attempt_accepted).count();
        s.push_str(&format!("  Chunks accepted on first attempt: {}\n", first_ok));
        let probes: usize = result.chunks.iter().map(|o| o.upward_probes as usize).sum();
        let promoted = result.chunks.iter().filter(|o| o.probe_promoted).count();
        s.push_str(&format!("  Upward probes: {probes} run, {promoted} promoted (lighter replacements)\n"));
        let marg = result.chunks.iter().filter(|o| o.marginal_discarded).count();
        let marg_mb: f64 = result.chunks.iter().map(|o| o.marginal_saved_bytes as f64).sum::<f64>() / 1048576.0;
        s.push_str(&format!("  Best earlier attempt kept: {marg} chunks, {marg_mb:.1} MB saved\n"));
        let total_chunks = result.chunks.len();
        let grain_chunks = result.chunks.iter().filter(|o| o.grain_level > 0).count();
        s.push_str(&format!("  Chunks with film grain: {}/{}\n", grain_chunks, total_chunks));
        if grain_chunks > 0 {
            let grain_sum: u32 = result.chunks.iter().filter(|o| o.grain_level > 0).map(|o| o.grain_level).sum();
            s.push_str(&format!("  Avg film grain (on grained chunks): {:.1}\n", grain_sum as f64 / grain_chunks as f64));
        } else {
            s.push_str("  Avg film grain (on grained chunks): -\n");
        }
    }

    // Per-chunk output bitrate distribution of the encoded segments.
    s.push_str("--- Output Bitrate Distribution ---\n");
    s.push_str(&output_bitrate_distribution(&result.chunks));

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
        if let Some(m) = &result.vmaf_model {
            s.push_str(&format!("  Model used: {}\n", m));
        }
        if let Some((mean, p5)) = result.final_check {
            s.push_str(&format!(
                "  Final whole-file check: mean={:.2} p5={:.2} (same model as the chunks)\n",
                mean, p5
            ));
        } else if let Some(err) = &result.final_check_err {
            // A process-level failure (glibc/ENOMEM fatal, kill) of the whole-file check
            // must be visible in the report, not only in the log (one episode, 20/12).
            s.push_str(&format!("  Final whole-file check: FAILED ({err})\n"));
        }
        if let Some(d) = &result.final_drops
            && !d.runs.is_empty()
        {
            let worst = d.runs.iter().fold(d.runs[0], |acc, r| if r.1 - r.0 > acc.1 - acc.0 { *r } else { acc });
            s.push_str(&format!(
                "  Low-score frames (<50): {:.1}% over {} runs; worst run {:.1}-{:.1}s\n",
                d.low_frac * 100.0,
                d.runs.len(),
                worst.0,
                worst.1
            ));
        }
        if let Some((mean, p5)) = result.final_denoised {
            let desc = result.final_win_desc.clone().unwrap_or_else(|| "whole file".to_string());
            let plain = result
                .final_win_plain
                .map(|(m, p)| format!(" (plain same windows: {m:.2}/{p:.2})"))
                .unwrap_or_default();
            s.push_str(&format!(
                "  Grain-matched check on {desc}: mean={mean:.2} p5={p5:.2}{plain}\n"
            ));
        }
        if let Some(note) = &result.final_note {
            s.push_str(&format!("  Note: {note}\n"));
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

/// Format a UTC timestamp as `YYYY-MM-DD HH:MM:SS UTC` using Hinnant's civil-from-days algorithm.
fn format_utc_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_utc_timestamp_from_secs(secs)
}

/// Format a UTC timestamp from epoch seconds as `YYYY-MM-DD HH:MM:SS UTC`.
fn format_utc_timestamp_from_secs(secs: u64) -> String {
    let days = secs / 86400;
    let sod = secs % 86400;
    let h = sod / 3600;
    let m = (sod % 3600) / 60;
    let s = sod % 60;
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if mo <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC", year, mo, d, h, m, s)
}

/// Format an elapsed duration as `<X>s` (< 60s) or `<X>m <Y>s` (>= 60s).
pub(crate) fn format_elapsed(seconds: f64) -> String {
    if seconds < 60.0 {
        format!("{:.1}s", seconds)
    } else {
        let m = (seconds / 60.0).floor() as u64;
        let s = (seconds - m as f64 * 60.0).round() as u64;
        format!("{}m {}s", m, s)
    }
}

/// Human-readable byte size.
fn human_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Histogram of per-chunk output bitrate plus min/max/avg.
fn output_bitrate_distribution(outcomes: &[crate::chunk_encode::ChunkOutcome]) -> String {
    let kbps: Vec<f64> = outcomes.iter()
        .filter(|o| o.duration_s > 0.0 && o.file_size > 0)
        .map(|o| (o.file_size as f64 * 8.0) / (o.duration_s * 1000.0))
        .collect();
    if kbps.is_empty() {
        return "  (no per-chunk output bitrate available)\n".to_string();
    }
    let min = kbps.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = kbps.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let avg = kbps.iter().sum::<f64>() / kbps.len() as f64;
    let mut out = String::new();
    out.push_str(&format!("  Min chunk bitrate: {} kbps\n", min as u64));
    out.push_str(&format!("  Max chunk bitrate: {} kbps\n", max as u64));
    out.push_str(&format!("  Avg chunk bitrate: {} kbps\n", avg as u64));
    out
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
            report_path: PathBuf::new(),
            error: None,
            preset: "Balanced".into(),
            ten_bit: false,
            film_grain_mode: crate::chunk_encode::FilmGrainMode::Fixed(3),
            audio_codec_label: "Copy".into(),
            workers: 4,
            min_bitrate_fraction: 0.6,
            output_size_bytes: 15_000_000,
            input_size_bytes: 30_000_000,
            elapsed_seconds: 75.0,
            vmaf_model: Some("version=vmaf_v1.0.16_3d0h".into()),
            final_check: Some((97.08, 94.96)),
            final_drops: Some(crate::quality::DropStats {
                low_frac: 0.098,
                runs: vec![(2273.9, 2274.9), (2436.6, 2504.0)],
            }),
            final_denoised: Some((96.5, 93.0)),
            final_win_plain: Some((95.0, 92.0)),
            final_win_desc: Some("100.0-101.0s, 200.0-201.0s".into()),
            final_note: Some(
                "whole-file p5 36.19 reads well below the per-chunk ledger p5 93.76: isolated dark frames where the synthesized film grain mismatches the source dominate the whole-file percentiles; the per-chunk ledger stays the quality gate"
                    .into(),
            ),
            final_check_err: None,
            chunks: vec![
                crate::chunk_encode::ChunkOutcome {
                    file_size: 5_000_000,
                    duration_s: 10.0,
                    crf: 20,
                    grain_level: 3,
                    attempts: 1,
                    first_attempt_accepted: true,
                    upward_probes: 1,
                    probe_promoted: true,
                    marginal_discarded: false,
                    marginal_saved_bytes: 0,
                    retry_reasons: Vec::new(),
                },
                crate::chunk_encode::ChunkOutcome {
                    file_size: 10_000_000,
                    duration_s: 10.0,
                    crf: 16,
                    grain_level: 3,
                    attempts: 2,
                    first_attempt_accepted: false,
                    upward_probes: 0,
                    probe_promoted: false,
                    marginal_discarded: false,
                    marginal_saved_bytes: 0,
                    retry_reasons: vec!["quality".to_string()],
                },
            ],
            external_subtitles: vec![
                "Movie.it.srt [language=ita, title=Italiano]".into(),
            ],
            external_audio: vec![
                "Movie.it.mka [language=ita, title=Italiano]".into(),
            ],
            stereo_3d: "Off (2D)".into(),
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
        // Effective job settings section.
        assert!(content.contains("Ten-bit: No"), "missing ten-bit setting");
        assert!(content.contains("Workers: 4"), "missing worker count");
        assert!(content.contains("Audio codec: Copy"), "missing audio codec label");
        assert!(content.contains("3D Stereo Mode: Off (2D)"), "missing 3D stereo mode line");
        assert!(content.contains("Elapsed time: 1m 15s"), "missing elapsed time");
        assert!(content.contains("Model used: version=vmaf_v1.0.16_3d0h"), "missing VMAF model line");
        assert!(content.contains("Final whole-file check: mean=97.08 p5=94.96"), "missing final whole-file check line");
        assert!(content.contains("Note: whole-file p5 36.19 reads well below the per-chunk ledger"), "missing whole-file collapse note");
        assert!(
            content.contains("Grain-matched check on 100.0-101.0s, 200.0-201.0s: mean=96.50 p5=93.00 (plain same windows: 95.00/92.00)"),
            "missing grain-matched window line"
        );
        // Per-chunk CRF / retry / grain statistics.
        assert!(content.contains("CRF range used: 16 - 20"), "missing CRF range");
        assert!(content.contains("Chunks requiring retry: 1 (1 extra attempts)"), "missing retry stats");
        assert!(content.contains("Retry reasons (primary, per failed attempt): quality=1"), "missing retry reasons breakdown");
        assert!(content.contains("Chunks accepted on first attempt: 1"), "missing first-attempt stat");
        assert!(content.contains("Chunks with film grain: 2/2"), "missing film grain count");
        assert!(content.contains("Avg film grain (on grained chunks): 3.0"), "missing avg film grain");
        // Per-chunk output bitrate distribution (min/max/avg, no histogram).
        assert!(content.contains("Min chunk bitrate: 4000 kbps"), "missing min chunk bitrate");
        assert!(content.contains("Max chunk bitrate: 8000 kbps"), "missing max chunk bitrate");
        assert!(content.contains("Avg chunk bitrate: 6000 kbps"), "missing avg chunk bitrate");
        // External subtitle section lists the discovered .srt files.
        assert!(content.contains("--- External Subtitles ---"), "missing external subtitle section");
        assert!(content.contains("Movie.it.srt [language=ita, title=Italiano]"), "missing external subtitle entry");
        // External audio section lists the discovered audio files.
        assert!(content.contains("--- External Audio ---"), "missing external audio section");
        assert!(content.contains("Movie.it.mka [language=ita, title=Italiano]"), "missing external audio entry");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn report_utc_timestamp_formats_real_year() {
        assert_eq!(format_utc_timestamp_from_secs(1796590000), "2026-12-06 20:46:40 UTC");
    }

    #[test]
    fn report_marks_failed_whole_file_check() {
        let mut result = sample_result();
        result.final_check = None;
        result.final_drops = None;
        result.final_note = None;
        result.final_check_err = Some("Fatal glibc error: pthread_mutex_lock".into());
        let dir = std::env::temp_dir().join(format!("kilo_av1_report_fail_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sample_report_fail.txt");
        generate_report(&result, &path).expect("generate_report failed");
        let content = std::fs::read_to_string(&path).expect("could not read report");
        assert!(
            content.contains("Final whole-file check: FAILED (Fatal glibc error: pthread_mutex_lock)"),
            "missing FAILED whole-file check line"
        );
        let _ = std::fs::remove_file(&path);
    }
}
