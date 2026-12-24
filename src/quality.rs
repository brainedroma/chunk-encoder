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

impl MetricBackend {
    /// UI-style label ("VMAF"), unlike the lowercase `Display` form ("vmaf").
    pub fn label(self) -> &'static str {
        match self {
            MetricBackend::VmaF => "VMAF",
            MetricBackend::Xpsnr => "XPSNR",
            MetricBackend::Ssim => "SSIM",
        }
    }
}

impl std::fmt::Display for MetricBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MetricBackend::VmaF => write!(f, "vmaf"),
            MetricBackend::Xpsnr => write!(f, "xpsnr"),
            MetricBackend::Ssim => write!(f, "ssim"),
        }
    }
}

/// What "Auto" resolves to for a given source (height + frame rate).
/// Low-res / old footage sits outside the VMAF training domain (modern content,
/// ~1080p@3H): XPSNR is signal-based and domain-independent there. UHD and HFR
/// sources get the v1.0.16 models calibrated for their viewing condition.
#[derive(Clone, Copy, PartialEq)]
pub struct MetricDecision {
    pub backend: MetricBackend,
    pub vmaf_model: Option<&'static str>,
}

pub fn auto_metric_for_source(height: u32, fps: f64) -> MetricDecision {
    // HFR sources (above 55 fps) get the hfr-calibrated models of the same class.
    let hfr = fps > 55.0;
    if height < 576 {
        MetricDecision { backend: MetricBackend::Xpsnr, vmaf_model: None }
    } else if height >= 2000 {
        // 2160p: the v1.0.16 3d0h/2160 models supersede vmaf_4k_v0.6.1.
        let m = if hfr { "version=vmaf_v1.0.16_hfr_3d0h_2160" } else { "version=vmaf_v1.0.16_3d0h_2160" };
        MetricDecision { backend: MetricBackend::VmaF, vmaf_model: Some(m) }
    } else {
        // HD: v1.0.16 3d0h is the default class for 720p/1080p; HFR HD sources get the
        // hfr-calibrated model of the same class.
        let m = if hfr { Some("version=vmaf_v1.0.16_hfr_3d0h") } else { Some("version=vmaf_v1.0.16_3d0h") };
        MetricDecision { backend: MetricBackend::VmaF, vmaf_model: m }
    }
}

/// Approximate VMAF(0..100) -> XPSNR(dB) calibration for target conversion.
/// Local linear fit through the measured points on the low-bitrate 360p
/// testh264 source (2026-12-14): (32.12 dB, VMAF 73.56), (36.98, 98.37),
/// (37.75, 99.27) -> slope ~5.1 VMAF points per dB around the 98.37 anchor.
/// VMAF saturates above ~98, so the fit is only trusted in that neighbourhood;
/// outside it the clamps keep the slider sane. Inverse: `xpsnr_to_vmaf_target`.
const XPSNR_ANCHOR_DB: f64 = 36.98;
const XPSNR_ANCHOR_VMAF: f64 = 98.37;
const XPSNR_SLOPE: f64 = 5.1;

pub fn vmaf_target_to_xpsnr(t: f64) -> f64 {
    (XPSNR_ANCHOR_DB + (t - XPSNR_ANCHOR_VMAF) / XPSNR_SLOPE).clamp(15.0, 60.0)
}

pub fn xpsnr_to_vmaf_target(db: f64) -> f64 {
    (XPSNR_ANCHOR_VMAF + (db - XPSNR_ANCHOR_DB) * XPSNR_SLOPE).clamp(0.0, 200.0)
}

/// Retry/accept threshold in the metric's own unit: XPSNR scores are dB while
/// VMAF/SSIM stay on the 0..100 intent scale. Comparisons must use this, not
/// the raw intent target, or an XPSNR run can never accept (37 dB < 94).
/// True when the resolved VMAF model is a v1.0.16-class model.
/// Default target for the auto-resolved model while the user never set one: 91 for the
/// v1.0.16 family, 101 for its 2160p variants (their score scale reaches ~110 at the
/// 2160p viewing class), None for everything else (the saved target applies as-is).
pub fn default_target_for_model(m: Option<&str>) -> Option<f64> {
    let name = m?;
    if name.contains("v1.0.16") || name.contains("hdr_vmaf_v1.1.8") {
        // The 2160p variants (both families) score on a scale reaching ~110.
        if name.contains("_2160") { Some(101.0) } else { Some(91.0) }
    } else {
        None
    }
}

/// Slider range for the VMAF target sliders, following the model family: the 2160p
/// variants score on a scale reaching ~110 (default 102), so their window sits higher;
/// the legacy v0.6.1 scale saturates at 100; the v1.0.16/hdr family (default 92) gets a
/// tighter window centred on that default so fine tuning is easier.
pub fn slider_range_for_model(m: Option<&str>) -> (f32, f32) {
    match m {
        Some(name) if name.contains("_2160") => (90.0, 110.0),
        Some(name) if name.contains("v0.6.1") => (70.0, 100.0),
        _ => (80.0, 100.0),
    }
}

pub fn metric_threshold(backend: MetricBackend, target: f64) -> f64 {
    match backend {
        MetricBackend::Xpsnr => vmaf_target_to_xpsnr(target),
        _ => target,
    }
}

/// Aggregate quality metrics on a 0..100 perceptual scale.
#[derive(Clone)]
pub struct QualityMetrics {
    pub metric: String,       // e.g. "vmaf", "xpsnr", "ssim"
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

/// Frame-distribution extras for the whole-file check: the share of frames scoring below 50
/// and the contiguous drop runs in seconds, so the report can say WHERE the bad frames are
/// (dark-scene grain mismatches) instead of only how low the p5 is.
#[derive(Clone, Default)]
pub struct DropStats {
    pub low_frac: f64,
    pub runs: Vec<(f64, f64)>,
}

/// Contiguous runs of per-frame scores below `threshold`, expressed in seconds when `fps` is
/// positive (otherwise in frame indices). Capped at 500 runs to keep the report sane.
fn drop_stats(ordered: &[f64], threshold: f64, fps: f64) -> DropStats {
    if ordered.is_empty() {
        return DropStats::default();
    }
    let low = ordered.iter().filter(|v| **v < threshold).count();
    let mut runs: Vec<(f64, f64)> = Vec::new();
    let mut start: Option<usize> = None;
    for (i, v) in ordered.iter().enumerate() {
        if *v < threshold {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            if runs.len() < 500 {
                runs.push((s as f64 / fps.max(1e-9), i as f64 / fps.max(1e-9)));
            }
        }
    }
    if let Some(s) = start && runs.len() < 500 {
        runs.push((s as f64 / fps.max(1e-9), ordered.len() as f64 / fps.max(1e-9)));
    }
    DropStats { low_frac: low as f64 / ordered.len() as f64, runs }
}

/// Parse a libvmaf/VMAF-CLI JSON log into ordered per-frame scores, mean and p5.
fn parse_vmaf_json(content: &str) -> Result<(Vec<f64>, ChunkScore), String> {
    let val = serde_json::from_str::<serde_json::Value>(content)
        .map_err(|e| format!("bad vmaf json: {}", e))?;
    // libvmaf emits { version, fps, frames: [ { frameNum, metrics: {...} } ] }.
    // The per-frame VMAF score lives under frames[].metrics.vmaf (already 0..100).
    let frames_val = match val.get("frames") {
        Some(a) if a.is_array() => a,
        _ => return Err("no 'frames' array in vmaf output".into()),
    };
    let mut ordered: Vec<f64> = Vec::new();
    for frame in frames_val.as_array().unwrap() {
        let s = frame
            .get("metrics")
            .and_then(|m| m.get("vmaf"))
            .and_then(|s| s.as_f64());
        if let Some(v) = s {
            ordered.push(v);
        }
    }
    if ordered.len() < 2 {
        let mean = ordered.first().copied().unwrap_or(0.0);
        return Ok((ordered, ChunkScore { mean, p5: mean }));
    }
    let mut sorted = ordered.clone();
    sorted.sort_by(f64::total_cmp);
    let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
    let p5 = percentile_p(&sorted, 0.05);
    Ok((ordered, ChunkScore { mean, p5 }))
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
if let Some(c) = cancelled && c.load(std::sync::atomic::Ordering::Relaxed) { return None; }
    crate::ffmpeg::set_proc_label(format!("measuring {metric}"));
    let (ok, _, err) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, Some(cwd));
    if !ok {
        return None;
    }
    let overall_key = if metric == "ssim" { "ALL:" } else { "AVERAGE:" };
    for line in err.lines() {
        let up = line.to_uppercase();
        if let Some(pos) = up.find(overall_key)
            && let Some(n) = extract_number(line[pos + overall_key.len()..].trim_start()) {
                return Some(n);
            }
    }
    let fallback = if metric == "ssim" { "SSIM" } else { "PSNR" };
    for line in err.lines() {
        let up = line.to_uppercase();
        if let Some(pos) = up.find(fallback)
            && let Some(n) = extract_number(line[pos + fallback.len()..].trim_start()) {
                return Some(n);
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
/// `vmaf_model` selects the compiled-in libvmaf model (e.g. "version=vmaf_4k_v0.6.1" for UHD);
/// None = the default model.
pub fn verify_chunk(
    encoded: &str,
    ref_path: &str,
    backend: MetricBackend,
    ten_bit: bool,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
    cwd: &std::path::Path,
    vmaf_threads: usize,
    vmaf_model: Option<&str>,
    // Per-input colorimetry overrides (-color_primaries etc.): the v1.1.8 HDR
    // models refuse pictures without explicit primaries/transfer/matrix.
    color_flags: &[String],
) -> Result<ChunkScore, String> {
    match backend {
        // VMAF: parse per-frame scores from the JSON log so static frames don't mask action spikes.
        MetricBackend::VmaF => run_vmaf_compare(encoded, ref_path, ten_bit, log, cancelled, registry, cwd, vmaf_threads, vmaf_model, color_flags, None, false, false, 0.0, 1).map(|(s, _)| s),
        // XPSNR: per-frame dB values from the dedicated filter, combined over Y/U/V.
        MetricBackend::Xpsnr => run_xpsnr_compare(encoded, ref_path, log, cancelled, registry, cwd, vmaf_threads),
        // Aggregate SSIM fallback mapped onto the same 0..100 scale (single value -> both stats).
        MetricBackend::Ssim => {
            let v = measure_pair_metric(ref_path, encoded, "ssim", log, cancelled, registry, cwd, vmaf_threads).unwrap_or_default();
            let hundred = (v * 100.0).clamp(0.0, 100.0);
            Ok(ChunkScore { mean: hundred, p5: hundred })
        }
    }
}

/// Same as [verify_chunk] but also returns the drop distribution (share of frames below 50 and
/// the contiguous runs, in seconds at the given frame rate) of the whole-file measurement.
pub fn verify_chunk_with_drops(
    encoded: &str,
    ref_path: &str,
    backend: MetricBackend,
    ten_bit: bool,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
    cwd: &std::path::Path,
    vmaf_threads: usize,
    vmaf_model: Option<&str>,
    color_flags: &[String],
    fps: f64,
    force_filter: bool,
    // Measure every K-th frame on both sides (1 = all frames). Whole-file sanity
    // checks use K > 1: join alignment is visible on any sampled frame pair, and
    // halving/thirding the frames halves/thirds the decode+libvmaf cost.
    sample_every: usize,
) -> Result<(ChunkScore, DropStats), String> {
    match backend {
        MetricBackend::VmaF => run_vmaf_compare(encoded, ref_path, ten_bit, log, cancelled, registry, cwd, vmaf_threads, vmaf_model, color_flags, None, false, force_filter, fps, sample_every),
        MetricBackend::Xpsnr => run_xpsnr_compare(encoded, ref_path, log, cancelled, registry, cwd, vmaf_threads).map(|s| (s, DropStats::default())),
        MetricBackend::Ssim => {
            let v = measure_pair_metric(ref_path, encoded, "ssim", log, cancelled, registry, cwd, vmaf_threads).unwrap_or_default();
            let hundred = (v * 100.0).clamp(0.0, 100.0);
            Ok((ChunkScore { mean: hundred, p5: hundred }, DropStats::default()))
        }
    }
}

/// Grain-matched diagnostic: the same comparison with a light denoise applied to both sides, so
/// the whole-file number separates "grain mismatch" from "quality loss". Scores only.
#[allow(dead_code)]
pub fn verify_denoised(
    encoded: &str,
    ref_path: &str,
    ten_bit: bool,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
    cwd: &std::path::Path,
    vmaf_threads: usize,
    vmaf_model: Option<&str>,
    color_flags: &[String],
    windows: &[(f64, f64)],
) -> Result<ChunkScore, String> {
    verify_scored(encoded, ref_path, ten_bit, log, cancelled, registry, cwd, vmaf_threads, vmaf_model, color_flags, windows, true)
}

/// Same comparison over an explicit list of time windows (start, end in seconds); an empty
/// list measures the whole file. Used by the grain-matched diagnostic so it costs seconds
/// instead of the full-episode decode when only the drop regions matter.
pub fn verify_scored(
    encoded: &str,
    ref_path: &str,
    ten_bit: bool,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
    cwd: &std::path::Path,
    vmaf_threads: usize,
    vmaf_model: Option<&str>,
    color_flags: &[String],
    windows: &[(f64, f64)],
    denoise: bool,
) -> Result<ChunkScore, String> {
    let mut means: Vec<f64> = Vec::new();
    let mut p5s: Vec<f64> = Vec::new();
    let list: Vec<Option<(f64, f64)>> = if windows.is_empty() {
        vec![None]
    } else {
        windows.iter().map(|&w| Some(w)).collect()
    };
    for window in list {
        let (s, _) = run_vmaf_compare(encoded, ref_path, ten_bit, log, cancelled, registry, cwd, vmaf_threads, vmaf_model, color_flags, window, denoise, false, 0.0, 1)?;
        means.push(s.mean);
        p5s.push(s.p5);
    }
    let n = means.len() as f64;
    Ok(ChunkScore {
        mean: means.iter().sum::<f64>() / n,
        p5: p5s.iter().cloned().fold(f64::INFINITY, f64::min),
    })
}

/// Decoder thread cap for the whole-file check inputs (also used for
/// `-filter_complex_threads`). The check pairs two decoded streams through framesync:
/// the freshly encoded AV1 decodes 2-3x faster than the HEVC source over SMB, and
/// while the fast side outruns the slow one framesync queues the unpaired frames as
/// raw YUV (~6.2 MB/frame at 1080p10). Measured check-process peak RSS: 0.55 GiB with
/// the old select= subsampling at 2 threads; 7.29 GiB at 2t and 11.18 GiB at 2t with
/// n_subsample (two runs — the RSS tracks the free memory at check time); 14.9 GiB at
/// 4t and 20.8 GiB at 6t. Cap lowered from 2 to 1 on 2026-12-23: at one thread
/// neither decoder can outrun libvmaf's consumption, so the framesync queue stays
/// near-empty; libvmaf keeps its own parallelism via the policy-chosen n_threads
/// inside the filter chain. CONFIRMED by the overnight runs on a 16 GB VM:
/// peak RSS 0.84-0.93 GiB with swap untouched, ~6.5 min each, vs 7.3-11.2 GiB at
/// cap 2. The x2 proportion test (2026-12-23: cap 2 + libvmaf 4t) peaked at
/// 15.00 GiB RSS in 6 min 00 s — at cap 2 the framesync queue grows again regardless
/// of libvmaf threads, so cap 1 stays: with libvmaf 2t the working point is peak RSS
/// 0.86-0.95 GiB and ~6-6.7 min (five runs). TEMPORARY test 2026-12-23 (user): cap 2
/// + libvmaf 6t, to see whether a faster libvmaf drains the queue or the RSS is
/// libvmaf-internal and scales with threads instead.
// Per-input decoder caps, final 2026-12-23 after the matched-rate test: cap 1 on
// both inputs keeps the framesync queue at ~0 for any source codec, and libvmaf at
// 2t keeps its internal memory at ~0.9 GiB. Measured peak RSS: 1/1+2t = 0.86-0.95
// GiB; 2/2+2t = 7.3-11.2; 2/2+4t = 15.0; 4/3+4t (matched-rate) = 14.99 — from 4t up
// libvmaf-internal memory dominates and the caps stop mattering. CHECK_GRAPH_THREADS
// caps the light filtergraph stages.
const CHECK_HEVC_THREADS: usize = 1;
const CHECK_AV1_THREADS: usize = 1;
const CHECK_GRAPH_THREADS: usize = 2;

fn run_vmaf_compare(encoded: &str, ref_path: &str, ten_bit: bool, log: &crate::ffmpeg::CmdLog, cancelled: Option<&std::sync::atomic::AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, cwd: &std::path::Path, vmaf_threads: usize, vmaf_model: Option<&str>, color_flags: &[String], window: Option<(f64, f64)>, denoise: bool, force_filter: bool, fps: f64, sample_every: usize) -> Result<(ChunkScore, DropStats), String> {
    if !fs::exists(encoded).unwrap_or(false) || !fs::exists(ref_path).unwrap_or(false) {
        return Err(format!("reference/encoded chunk missing ({encoded}/{ref_path})"));
    }
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Measurement engine policy: the libvmaf compiled into the vendored ffmpeg embeds the
    // SDR models (v1.0.16 family, 4K and hfr variants), so SDR measurements go through its
    // filter path with no y4m intermediates. The external Netflix CLI (bin/vmaf.exe with the
    // JSON models in bin/models) is kept only for the HDR v1.1.8 models, where the bundled
    // libvmaf historically needed zimg; if the CLI is absent or fails, the filter path takes
    // over as well.
    let content: String = {
        // External CLI only for HDR models (the bundled libvmaf historically needed zimg
        // for v1.1.8); every SDR model is embedded in the bundled libvmaf and measured
        // through the filter path, which avoids the y4m conversions entirely.
        let is_hdr = vmaf_model.map(|m| m.contains("hdr_vmaf")).unwrap_or(false);
        let cli = if force_filter || denoise || !is_hdr {
            None
        } else {
            cli_measure(seq, ref_path, encoded, ten_bit, vmaf_model, log, cancelled, registry, cwd, window)
        };
        match cli {
        Some(Ok(c)) => c,
        _ => {
            // Use a RELATIVE log_path (colon-free): this ffmpeg build rejects absolute
            // paths because the drive-letter colon breaks filter-graph option parsing.
            // The child process runs with its working directory set to `cwd`, so the
            // JSON is written inside the job folder; resolve it against the same dir here.
            let json_rel = format!("vmaf_{}.json", seq);
            let json_abs = cwd.join(&json_rel);
            let ff: String = embed::ffmpeg_path().to_string_lossy().into();
            // Omit the output label [a] (this build leaves libvmaf's default output
            // unconnected when a label is used).
            let vmaf_t = vmaf_threads.max(1);
            // Build the measurement command for one model choice: HDR models demand explicit
            // colorimetry on both inputs (the flags precede each -i); omit the output label [a]
            // (this build leaves libvmaf's default output unconnected when a label is used).
            let build = |model: Option<&str>, use_select: bool| -> Vec<String> {
                let model_seg = match model { Some(m) => format!(":model={m}"), None => String::new() };
                // Light denoise on both sides for the grain-matched diagnostic: separates
                // "grain mismatch" from "quality loss" in the whole-file number.
                let dn = if denoise { ",hqdn3d=2:1:3:2" } else { "" };
                // Whole-file sanity checks may subsample. Prefer libvmaf's native
                // n_subsample: the model's motion feature keeps working on adjacent frames
                // and the subsampling happens inside libvmaf, so the dual-input filter keeps
                // its backpressure. select= in front of the dual-input filter loses it on the
                // faster branch (the AV1 side keeps feeding frames into the queue — measured
                // +3.2 GiB per 20 s of check). Kept as a fallback for builds whose libvmaf
                // wrapper rejects n_subsample.
                let (sel, sub) = if sample_every > 1 {
                    if use_select {
                        (format!("select=not(mod(n\\,{})),", sample_every), String::new())
                    } else {
                        (String::new(), format!(":n_subsample={sample_every}"))
                    }
                } else {
                    (String::new(), String::new())
                };
                // setpts=N/TB on both sides: pair frames by index, not by pts. The pts grid
                // of a decoded/joined MKV can be shifted or quantized (concat millisecond
                // grid, 24000/1001 sources), and pts-based framesync then pairs wrong
                // neighbours — measured on one episode: mean 61.2 by pts vs 97.7 by index,
                // the index number matching the per-chunk ledger.
                // No scale/format stage: both branches already carry the encode's pixel
                // format and even dimensions (the per-chunk verify path runs libvmaf on the
                // same pair without them); swscale would otherwise copy every 10-bit frame
                // through an extra frame pool before libvmaf sees it.
                let fc = format!(
                    "[0:v]{sel}setpts=N/TB{dn}[vref];[1:v]{sel}setpts=N/TB{dn}[vdist];[vref][vdist]libvmaf=log_fmt=json{seg}:log_path={json_rel}:n_threads={vmaf_t}{sub}",
                    sel = sel, dn = dn, seg = model_seg, json_rel = json_rel, vmaf_t = vmaf_t, sub = sub
                );
                let mut cmd: Vec<String> = vec![
                    ff.clone(), "-hide_banner".into(), "-loglevel".into(), "error".into(), "-y".into(),
                    // Graph-level thread cap: the filtergraph stages are light; libvmaf
                    // keeps its own parallelism via n_threads inside the filter chain.
                    "-filter_complex_threads".into(), CHECK_GRAPH_THREADS.to_string(),
                ];
                for (i, p) in [ref_path, encoded].into_iter().enumerate() {
                    // Per-input decoder cap, matched-rate pair (see CHECK_HEVC_THREADS):
                    // input 0 is the HEVC source, input 1 the encoded AV1. The check pairs
                    // two decoded streams through framesync: when the fast side outruns the
                    // slow one framesync queues the unpaired frames as raw YUV (1080p10
                    // ~6.2 MB/frame). Capping both to matched production rates bounds the
                    // queue; libvmaf parallelism stays at the policy-chosen n_threads.
                    let cap = if i == 0 { CHECK_HEVC_THREADS } else { CHECK_AV1_THREADS };
                    cmd.push("-threads".into());
                    cmd.push(cap.to_string());
                    cmd.extend(color_flags.iter().cloned());
                    // Time-window seek (input option before -i): the grain-matched
                    // diagnostic measures only the drop regions, not the whole episode.
                    if let Some((s, e)) = window {
                        cmd.push("-ss".into());
                        cmd.push(format!("{s:.3}"));
                        cmd.push("-t".into());
                        cmd.push(format!("{:.3}", (e - s).max(0.001)));
                    }
                    cmd.push("-i".into());
                    cmd.push((*p).into());
                }
                cmd.extend(["-filter_complex".into(), fc, "-f".into(), "null".into(), "-".to_string()]);
                cmd
            };
            if let Some(c) = cancelled && c.load(std::sync::atomic::Ordering::Relaxed) { return Err("cancelled".into()); }
            crate::ffmpeg::set_proc_label(if denoise { "grain-matched VMAF check".to_string() } else { "measuring VMAF".to_string() });
            let (mut ok, _, mut err) = crate::ffmpeg::run_cmd_cancelled(&build(vmaf_model, false), log, cancelled, registry, Some(cwd));
            // The bundled libvmaf only loads built-in or parseable model configs: external CLI
            // model names fail with "could not parse model config" and zimg-dependent HDR models
            // fail with a zimg error. Fall back to the default model; the denoise diagnostic
            // always runs on the bundled libvmaf, so for it a failed named model must not kill
            // the measurement at all.
            let model_unusable = err.contains("zimg")
                || err.contains("could not parse model")
                || err.contains("model config");
            if !ok && fs::read_to_string(&json_abs).is_err() && vmaf_model.is_some() && (model_unusable || denoise) {
                if denoise {
                    crate::ffmpeg::log_push(
                        log,
                        "[VMAF] grain-matched check: bundled libvmaf cannot load the named model, measuring with the default model".into(),
                    );
                }
                // The bundled libvmaf lacks zimg, so the v1.1.8 HDR models cannot run on it: fall
                // back to the default SDR model (scores stay on the SDR scale) instead of failing
                // every chunk verification on HDR sources.
                crate::ffmpeg::set_proc_label("measuring VMAF (default model)");
                let (ok2, _, err2) = crate::ffmpeg::run_cmd_cancelled(&build(None, false), log, cancelled, registry, Some(cwd));
                ok = ok2;
                err = err2;
            }
            // Builds whose libvmaf wrapper predates n_subsample reject the option at filter
            // init: retry once with the select= based subsampling (loses in-filter
            // backpressure but still measures).
            if !ok && fs::read_to_string(&json_abs).is_err()
                && (err.contains("n_subsample") || err.contains("Unknown option") || err.contains("Option not found"))
            {
                crate::ffmpeg::log_push(
                    log,
                    "[VMAF] libvmaf rejects n_subsample, retrying with select= subsampling".into(),
                );
                let (ok2, _, err2) = crate::ffmpeg::run_cmd_cancelled(&build(vmaf_model, true), log, cancelled, registry, Some(cwd));
                ok = ok2;
                err = err2;
            }
            if !ok && fs::read_to_string(&json_abs).is_err() {
                // No output file at all -> the filter likely failed.
                let _ = fs::remove_file(&json_abs);
                return Err(format!(
                    "vmaf compare failed (exit non-zero): {}",
                    err.lines().last().map(|l| l.trim()).unwrap_or("no stderr")
                ));
            }
            match fs::read_to_string(&json_abs) {
                Ok(c) => c,
                Err(e) => {
                    let _ = fs::remove_file(&json_abs);
                    return Err(e.to_string());
                }
            }
        }
        }
    };
    let _ = fs::remove_file(cwd.join(format!("vmaf_{}.json", seq))); // Fallback-path cleanup if present.
    let (ordered, score) = parse_vmaf_json(&content)?;
    Ok((score, drop_stats(&ordered, 50.0, fps)))
}

/// Run the bundled Netflix VMAF CLI (bin/vmaf.exe) on y4m copies of the pair, using the
/// external model files in bin/models when present. Returns Some(Ok(json)) on success,
/// Some(Err(..)) when the CLI ran but failed, None when the CLI is absent (the caller then
/// falls back to the ffmpeg libvmaf filter). The CLI only reads y4m/yuv inputs and parses
/// its `-m` value as colon-delimited params, so everything is passed relative to the exe
/// directory (drive-letter colons would break the option string).
fn cli_measure(seq: u64, ref_path: &str, encoded: &str, ten_bit: bool, vmaf_model: Option<&str>, log: &crate::ffmpeg::CmdLog, cancelled: Option<&std::sync::atomic::AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, cwd: &std::path::Path, window: Option<(f64, f64)>) -> Option<Result<String, String>> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    // The CLI ships as vmaf.exe on Windows and as a plain ELF (vmaf) on Linux.
    let vexe_name = if cfg!(windows) { "vmaf.exe" } else { "vmaf" };
    // Packaged/dev-from-exe layouts keep the CLI at <exe_dir>/bin; dev and test builds
    // keep it in OUT_DIR/bin (build.rs mirrors vendor/ there). Pick whichever exists.
    let dir = if exe_dir.join("bin").join(vexe_name).exists() {
        exe_dir
    } else {
        std::path::Path::new(env!("OUT_DIR")).to_path_buf()
    };
    let vexe = dir.join("bin").join(vexe_name);
    if !vexe.exists() { return None; }
    let model_arg: String = match vmaf_model {
        Some(m) => {
            let name = m.strip_prefix("version=").unwrap_or(m);
            let f = dir.join("bin").join("models").join(format!("{name}.json"));
            if f.exists() {
                format!("path=bin/models/{name}.json")
            } else {
                // No external model file: tell the user and let the caller fall back to
                // the ffmpeg-internal libvmaf model of the same name.
                crate::ffmpeg::log_warning(
                    log,
                    format!("[VMAF] external model {name}.json missing: switched to ffmpeg internal {name}"),
                );
                return None;
            }
        }
        None => String::new(),
    };
    let pix = if ten_bit { "yuv420p10le" } else { "yuv420p" };
    let ref_y4m = format!("vmaf_{}_{}_ref.y4m", std::process::id(), seq);
    let enc_y4m = format!("vmaf_{}_{}_enc.y4m", std::process::id(), seq);
    let out_json = format!("vmaf_{}_{}.json", std::process::id(), seq);
    let ff: String = embed::ffmpeg_path().to_string_lossy().into();
    // The y4m copies live in RAM-backed tmpfs when available (/dev/shm on Linux): a
    // whole-file conversion is tens of GB, and keeping it off the job disk removes both
    // the wear and the wait. A pair that does not fit falls back to the OS temp dir.
    let mut work_dirs: Vec<std::path::PathBuf> = Vec::new();
    if cfg!(unix) {
        let shm = std::path::Path::new("/dev/shm");
        if shm.is_dir() { work_dirs.push(shm.to_path_buf()); }
    }
    // Prefer the job's own hidden scratch (same NAS/mechanical disk as the work files)
    // over the system SSD; the OS temp dir stays only as the last resort.
    if cwd.is_dir() { work_dirs.push(cwd.to_path_buf()); }
    work_dirs.push(std::env::temp_dir());
    let last = work_dirs.len() - 1;
    let mut attempt = 0usize;
    loop {
        let dir = work_dirs[attempt].clone();
        let mut conv_err: Option<String> = None;
        for (src, dst) in [(ref_path, ref_y4m.as_str()), (encoded, enc_y4m.as_str())] {
            let mut cmd: Vec<String> = vec![
                ff.clone(), "-hide_banner".into(), "-loglevel".into(), "error".into(), "-y".into(),
            ];
            // Time-window seek: convert only the requested slice of both sides.
            if let Some((s, e)) = window {
                cmd.push("-ss".into());
                cmd.push(format!("{s:.3}"));
                cmd.push("-t".into());
                cmd.push(format!("{:.3}", (e - s).max(0.001)));
            }
            cmd.extend([
                "-i".into(), src.into(), "-pix_fmt".into(), pix.into(), "-strict".into(), "-1".into(),
                // passthrough: never resample to a CFR grid. A constant start offset in the encoded
                // file (a few ms, e.g. introduced by the remux stage) would otherwise make the muxer
                // duplicate the first frame to fill the empty t=0 slot, shifting every frame by one
                // against the reference and collapsing the measurement (21.7 instead of ~97).
                "-fps_mode".into(), "passthrough".into(), dst.into(),
            ]);
            crate::ffmpeg::set_proc_label("converting to y4m for VMAF CLI");
            let (ok, _, err) = crate::ffmpeg::run_cmd_cancelled(&cmd, log, cancelled, registry, Some(&dir));
            if !ok {
                conv_err = Some(format!("y4m conversion failed: {}", err.lines().last().map(|l| l.trim()).unwrap_or("no stderr")));
                break;
            }
        }
        let _ = fs::remove_file(dir.join(&ref_y4m));
        let _ = fs::remove_file(dir.join(&enc_y4m));
        if let Some(e) = conv_err {
            if attempt < last { attempt += 1; continue; }
            return Some(Err(e));
        }
        let mut cmd: Vec<String> = vec![
            vexe.to_string_lossy().into(), "-r".into(), ref_y4m.clone(), "-d".into(), enc_y4m.clone(),
        ];
        if !model_arg.is_empty() {
            cmd.push("-m".into());
            cmd.push(model_arg);
        }
        cmd.extend(["-o".into(), out_json.clone(), "--json".into()]);
        crate::ffmpeg::set_proc_label("running VMAF CLI");
        let (ok, _, err) = crate::ffmpeg::run_cmd_cancelled(&cmd, log, cancelled, registry, Some(&dir));
        let content = fs::read_to_string(dir.join(&out_json)).ok();
        let _ = fs::remove_file(dir.join(&out_json));
        let _ = fs::remove_file(dir.join(&ref_y4m));
        let _ = fs::remove_file(dir.join(&enc_y4m));
        return Some(match (ok, content) {
            (true, Some(c)) => Ok(c),
            (true, None) => Err("vmaf CLI produced no json".into()),
            (false, _) => Err(format!("vmaf CLI failed: {}", err.lines().last().map(|l| l.trim()).unwrap_or("no stderr"))),
        });
    }
}

/// XPSNR: run the dedicated `xpsnr` filter (INFO-level av_log output carries the
/// per-frame "XPSNR  y: .. u: .. v: .." lines) and combine Y/U/V with 6:2:2
/// weighting. Scores stay in dB: the report and the retry target use the same
/// unit, converted from the 0..100 intent scale via `xpsnr_to_vmaf_target`.
fn run_xpsnr_compare(encoded: &str, ref_path: &str, log: &crate::ffmpeg::CmdLog, cancelled: Option<&std::sync::atomic::AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, cwd: &std::path::Path, vmaf_threads: usize) -> Result<ChunkScore, String> {
    if !fs::exists(encoded).unwrap_or(false) || !fs::exists(ref_path).unwrap_or(false) {
        return Err(format!("reference/encoded chunk missing ({encoded}/{ref_path})"));
    }
    let ff = embed::ffmpeg_path().to_string_lossy().into();
    let vt = vmaf_threads.max(1);
    let args: Vec<String> = vec![
        ff, "-hide_banner".into(), "-loglevel".into(), "info".into(),
        "-threads".into(), vt.to_string(), "-filter_complex_threads".into(), vt.to_string(),
        "-i".into(), ref_path.into(), "-i".into(), encoded.into(),
        "-filter_complex".into(), "[0:v][1:v]xpsnr".into(),
        "-f".into(), "null".into(), "-".into(),
    ];
    if let Some(c) = cancelled && c.load(std::sync::atomic::Ordering::Relaxed) { return Err("cancelled".into()); }
    crate::ffmpeg::set_proc_label("measuring XPSNR");
    let (ok, _, err) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, Some(cwd));
    let mut scores: Vec<f64> = Vec::new();
    for line in err.lines() {
        if let Some(rest) = line.split("XPSNR").nth(1) {
            let mut nums = rest.split(|c: char| !c.is_ascii_digit() && c != '.').filter_map(|t| t.parse::<f64>().ok());
            if let (Some(y), Some(u), Some(v)) = (nums.next(), nums.next(), nums.next()) {
                scores.push((6.0 * y + 2.0 * u + 2.0 * v) / 10.0);
            }
        }
    }
    if scores.is_empty() {
        return Err(if ok { "xpsnr produced no per-frame values".into() } else { "xpsnr filter failed".into() });
    }
    scores.sort_by(f64::total_cmp);
    let mean = scores.iter().sum::<f64>() / scores.len() as f64;
    let p5 = percentile_p(&scores, 0.05);
    Ok(ChunkScore { mean, p5 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_metric_picks_model_per_resolution_and_frame_rate() {
        // SD stays on XPSNR: no VMAF model at all.
        let d = auto_metric_for_source(480, 25.0);
        assert!(matches!(d.backend, MetricBackend::Xpsnr));
        assert_eq!(d.vmaf_model, None);
        // HD classes map to the v1.0.16 3d0h family.
        assert_eq!(auto_metric_for_source(1080, 25.0).vmaf_model, Some("version=vmaf_v1.0.16_3d0h"));
        assert_eq!(auto_metric_for_source(1080, 60.0).vmaf_model, Some("version=vmaf_v1.0.16_hfr_3d0h"));
        // UHD classes map to the 2160p variants.
        assert_eq!(auto_metric_for_source(2160, 25.0).vmaf_model, Some("version=vmaf_v1.0.16_3d0h_2160"));
        assert_eq!(auto_metric_for_source(2160, 60.0).vmaf_model, Some("version=vmaf_v1.0.16_hfr_3d0h_2160"));
        assert!(matches!(auto_metric_for_source(2160, 25.0).backend, MetricBackend::VmaF));
    }

    #[test]
    fn default_target_is_91_except_for_2160p_variants() {
        assert_eq!(default_target_for_model(Some("version=vmaf_v1.0.16_3d0h")), Some(91.0));
        assert_eq!(default_target_for_model(Some("version=vmaf_v1.0.16_hfr_3d0h")), Some(91.0));
        assert_eq!(default_target_for_model(Some("version=vmaf_v1.0.16_3d0h_2160")), Some(101.0));
        assert_eq!(default_target_for_model(Some("version=vmaf_v1.0.16_hfr_3d0h_2160")), Some(101.0));
        assert_eq!(default_target_for_model(Some("version=hdr_vmaf_v1.1.8_3d0h")), Some(91.0));
        assert_eq!(default_target_for_model(Some("version=hdr_vmaf_v1.1.8_3d0h_2160")), Some(101.0));
        // Legacy and unknown models keep the user-saved target.
        assert_eq!(default_target_for_model(Some("version=vmaf_v0.6.1")), None);
        assert_eq!(default_target_for_model(None), None);
        // The slider window follows the model family (default centred, legacy saturates at 100).
        assert_eq!(slider_range_for_model(Some("version=vmaf_v1.0.16_3d0h")), (80.0, 100.0));
        assert_eq!(slider_range_for_model(Some("version=vmaf_v1.0.16_hfr_3d0h_2160")), (90.0, 110.0));
        assert_eq!(slider_range_for_model(Some("version=hdr_vmaf_v1.1.8_3d0h")), (80.0, 100.0));
        assert_eq!(slider_range_for_model(Some("version=hdr_vmaf_v1.1.8_3d0h_2160")), (90.0, 110.0));
        assert_eq!(slider_range_for_model(Some("version=vmaf_v0.6.1")), (70.0, 100.0));
        assert_eq!(slider_range_for_model(None), (80.0, 100.0));
    }
}
