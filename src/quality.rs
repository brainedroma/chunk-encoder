// Perceptual quality verification with per-frame scoring.
// Primary metric is libvmaf (per-frame JSON -> mean + 5th percentile / worst-case).
// Falls back cleanly to an aggregate perceptual value mapped onto an equivalent 0..100 scale.

use std::fs;
use std::fmt::Display;
use crate::ffmpeg;
use crate::embed;

/// Detected perceptual-metric backend, probed once at startup.
#[derive(Clone, Copy, PartialEq)]
pub enum MetricBackend {
    VmaF,
    Xpsnr,
    Ssim,
}

impl std::fmt::Display for MetricBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MetricBackend::VmaF => write!(f, "libvmaf"),
            MetricBackend::Xpsnr => write!(f, "xpsnr"),
            MetricBackend::Ssim => write!(f, "ssim"),
        }
    }
}

/// Aggregate quality metrics on a 0..100 perceptual scale.
#[derive(Clone)]
pub struct QualityMetrics {
    pub metric: String,       // e.g. "libvmaf", "xpsnr", "ssim"
    pub mean: f64,            // 0..100
    pub percentile5: f64,     // worst-case 5th percentile, 0..100
}

impl Default for QualityMetrics {
    fn default() -> Self {
        QualityMetrics { metric: String::new(), mean: 0.0, percentile5: 0.0 }
    }
}

impl Display for QualityMetrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}={:.2}/p5={:.2}", self.metric, self.mean, self.percentile5)
    }
}

/// Per-chunk verification result on a 0..100 perceptual scale (mean + worst-case 5th percentile).
#[derive(Clone)]
pub struct ChunkScore {
    pub mean: f64,
    pub p5: f64,
}

/// Probe `ffmpeg -filters` once and return the best available perceptual-metric backend.
/// Cached at the call-site (app state) so this only runs at startup.
pub fn detect_metric_backend(log: &crate::ffmpeg::CmdLog) -> MetricBackend {
    let ff = embed::ffmpeg_path();
    let out = ffmpeg::run_cmd(
        &[ff.to_string_lossy().into(), "-hide_banner".to_string(), "-filters".to_string()],
        log,
    );
    let text = out.1;
    if text.contains("vmaf") {
        return MetricBackend::VmaF;
    }
    if text.contains("xpsnr") || text.contains("psnr") {
        return MetricBackend::Xpsnr;
    }
    // ssim/psnr are present in virtually every libavfilter build.
    MetricBackend::Ssim
}

// ----------------------------- stats helpers ----------------------------------

fn percentile_p(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let n = sorted.len();
    let idx = ((n - 1) as f64 * p.min(1.0)) as usize;
    if idx >= n {
        return *sorted.last().unwrap();
    }
    sorted[idx]
}

/// Parse the aggregate perceptual value (ssim 0..1 or psnr dB) from a two-input ffmpeg run.
fn measure_pair_metric(source: &str, output: &str, metric: &str, log: &crate::ffmpeg::CmdLog, cancelled: Option<&std::sync::atomic::AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, cwd: &std::path::Path, vmaf_threads: usize) -> Option<f64> {
    let ff = embed::ffmpeg_path();
    let vt = vmaf_threads.max(1);
    let args: Vec<String> = vec![
        ff.to_string_lossy().to_string(), "-hide_banner".into(), "-loglevel".into(), "info".into(),
        "-threads".into(), vt.to_string(), "-filter_complex_threads".into(), vt.to_string(),
        "-i".into(), source.into(), "-i".into(), output.into(),
        "-filter_complex".into(), format!("[0:v][1:v]{metric}"),
        "-f".into(), "null".into(), "-".into(),
    ];
if let Some(c) = cancelled { if c.load(std::sync::atomic::Ordering::Relaxed) { return None; } }
    let (ok, _, err) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, Some(cwd));
    if !ok {
        return None;
    }
    let overall_key = if metric == "ssim" { "ALL:" } else { "AVERAGE:" };
    for line in err.lines() {
        let up = line.to_uppercase();
        if let Some(pos) = up.find(overall_key) {
            if let Some(n) = extract_number(&line[pos + overall_key.len()..].trim_start()) {
                return Some(n);
            }
        }
    }
    let fallback = if metric == "ssim" { "SSIM" } else { "PSNR" };
    for line in err.lines() {
        let up = line.to_uppercase();
        if let Some(pos) = up.find(fallback) {
            if let Some(n) = extract_number(&line[pos + fallback.len()..].trim_start()) {
                return Some(n);
            }
        }
    }
    None
}

fn extract_number(s: &str) -> Option<f64> {
    let s = s.trim();
    let mut i = 0;
    while i < s.len() && !s.as_bytes()[i].is_ascii_digit() {
        i += 1;
    }
    let start = i;
    while i < s.len() {
        let c = s.as_bytes()[i];
        if c.is_ascii_digit() || c == b'.' {
            i += 1;
        } else {
            break;
        }
    }
    if i > start {
        s[start..i].parse::<f64>().ok()
    } else {
        None
    }
}

// ----------------------------- vmaf per-frame scoring ----------------------------------

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Verify an encoded chunk against its exact reference segment and report mean + 5th-percentile score (0..100).
/// `cwd` is the working directory of the spawned ffmpeg process (the VMAF JSON log lands there).
pub fn verify_chunk(encoded: &str, ref_path: &str, backend: MetricBackend, ten_bit: bool, log: &crate::ffmpeg::CmdLog, cancelled: Option<&std::sync::atomic::AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, cwd: &std::path::Path, vmaf_threads: usize) -> Result<ChunkScore, String> {
    match backend {
        // VMAF: parse per-frame scores from the JSON log so static frames don't mask action spikes.
        MetricBackend::VmaF => run_vmaf_compare(encoded, ref_path, ten_bit, log, cancelled, registry, cwd, vmaf_threads),
        // Aggregate perceptual fallbacks mapped onto the same 0..100 scale (single value -> both stats).
        _ => {
            let v = measure_pair_metric(ref_path, encoded, "ssim", log, cancelled, registry, cwd, vmaf_threads).unwrap_or_default();
            let hundred = (v * 100.0).clamp(0.0, 100.0);
            Ok(ChunkScore { mean: hundred, p5: hundred })
        }
    }
}

fn run_vmaf_compare(encoded: &str, ref_path: &str, ten_bit: bool, log: &crate::ffmpeg::CmdLog, cancelled: Option<&std::sync::atomic::AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, cwd: &std::path::Path, vmaf_threads: usize) -> Result<ChunkScore, String> {
    if !fs::exists(encoded).unwrap_or(false) || !fs::exists(ref_path).unwrap_or(false) {
        return Err(format!("reference/encoded chunk missing ({encoded}/{ref_path})"));
    }
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Use a RELATIVE log_path (colon-free): this ffmpeg build rejects absolute
    // paths because the drive-letter colon breaks filter-graph option parsing.
    // The child process runs with its working directory set to `cwd`, so the
    // JSON is written inside the job folder; resolve it against the same dir here.
    let json_rel = format!("vmaf_{}.json", seq);
    let json_abs = cwd.join(&json_rel);
    let ff = embed::ffmpeg_path().to_string_lossy().into();
    // Normalize both inputs to even dimensions + yuv420p so VMAF never sees a
    // mismatched pixfmt/dim pair; omit the output label [a] (this build leaves
    // libvmaf's default output unconnected when a label is used).
    let pix = if ten_bit { "yuv420p10le" } else { "yuv420p" };
    let vmaf_t = vmaf_threads.max(1);
    let fc = format!(
        "[0:v]scale=trunc(iw/2)*2:trunc(ih/2)*2,format={}[vref];[1:v]scale=trunc(iw/2)*2:trunc(ih/2)*2,format={}[vdist];[vref][vdist]libvmaf=log_fmt=json:log_path={}:n_threads={}",
        pix, pix, json_rel, vmaf_t
    );
    let cmd: Vec<String> = vec![
        ff, "-hide_banner".into(), "-loglevel".into(), "error".into(), "-y".into(),
        "-threads".into(), vmaf_t.to_string(), "-filter_complex_threads".into(), vmaf_t.to_string(),
        "-i".into(), ref_path.into(), "-i".into(), encoded.into(),
        "-filter_complex".into(), fc.clone(), "-f".into(), "null".into(), "-".to_string(),
    ];
if let Some(c) = cancelled { if c.load(std::sync::atomic::Ordering::Relaxed) { return Err("cancelled".into()); } }
    let (ok, _, err) = crate::ffmpeg::run_cmd_cancelled(&cmd, log, cancelled, registry, Some(cwd));
    if !ok && fs::read_to_string(&json_abs).is_err() {
        // No output file at all -> the filter likely failed.
        let _ = fs::remove_file(&json_abs);
        return Err(format!(
            "vmaf compare failed (exit non-zero): {}",
            err.lines().last().map(|l| l.trim()).unwrap_or("no stderr")
        ));
    }
    let content = match fs::read_to_string(&json_abs) {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_file(&json_abs);
            return Err(e.to_string());
        }
    };
    let _ = fs::remove_file(&json_abs); // RAII-style cleanup: always delete after reading.
    let val = serde_json::from_str::<serde_json::Value>(&content)
        .map_err(|e| format!("bad vmaf json: {}", e))?;
    // libvmaf emits { version, fps, frames: [ { frameNum, metrics: {...} } ] }.
    // The per-frame VMAF score lives under frames[].metrics.vmaf (already 0..100).
    let frames_val = match val.get("frames") {
        Some(a) if a.is_array() => a,
        _ => return Err("no 'frames' array in vmaf output".into()),
    };
    let mut scores: Vec<f64> = Vec::new();
    for frame in frames_val.as_array().unwrap() {
        let s = frame
            .get("metrics")
            .and_then(|m| m.get("vmaf"))
            .and_then(|s| s.as_f64());
        if let Some(v) = s {
            scores.push(v);
        }
    }
    if scores.len() < 2 {
        // Single frame or no per-frame data: treat as both stats.
        let mean = scores.first().copied().unwrap_or(0.0);
        return Ok(ChunkScore { mean, p5: mean });
    }
    scores.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = scores.iter().sum::<f64>() / scores.len() as f64;
    let p5 = percentile_p(&scores, 0.05);
    Ok(ChunkScore { mean, p5 })
}
