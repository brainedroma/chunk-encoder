// Scene-aware Chunked Encoding pipeline.
//
//   pre-analysis (ffprobe lavfi scdet+siti) -> scene boundaries ->
//   target-quality based CRF -> parallel frame-exact re-encode of each scene via
//   `trim` -> per-chunk perceptual verification (VMAF/SSIM) with closed-loop retry ->
//   lossless concat-demuxer join -> remux with original non-video streams.

use std::fs;
use std::path::{Path, PathBuf};

use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::thread;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use crate::closed_loop::{apply_warm_start_crf, compute_upward_probe_crf, crf_to_record, grain_warm_start_offset, length_aware_retry_step, warm_start_crf, warm_tolerance, would_accept, CrfHistory};

use crate::config;
use crate::embed;
use crate::quality::MetricBackend;

pub struct FrameData {
    pub pts: f64,
    pub size_bytes: u64,
    pub si: f64,
    pub ti: f64,
    pub score: f64,
}

/// Per-scene plan entry: half-open [start_idx .. end_idx) over the input's frame index space.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChunkScene {
    pub start_idx: usize,
    pub end_idx: usize,
    /// 0..1 normalized complexity (kept for reporting).
    pub complexity: f64,
    #[allow(dead_code)]
    pub crf: u32,
    // Seconds (from real pts_time), used for reporting only.
    pub start_s: f64,
    pub end_s: f64,
    pub duration_s: f64,
    pub size_bytes: u64,
    pub bitrate_bps: f64,
}

/// Result of a single pre-analysis pass (frame probe + scene detection).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChunkAnalysis {
    pub n_frames: usize,
    #[allow(dead_code)]
    pub duration: f64,
    pub scenes: Vec<ChunkScene>,
}

/// Per-scene film grain synthesis mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum FilmGrainMode {
    #[default]
    Auto,
    Off,
    Fixed(u32),
}

impl FilmGrainMode {
    /// True when grain synthesis should be applied (Auto or Fixed).
    pub fn is_on(&self) -> bool {
        !matches!(self, FilmGrainMode::Off)
    }
    /// Human-readable label for the report / UI.
    pub fn label(&self) -> String {
        match self {
            FilmGrainMode::Off => "Off".into(),
            FilmGrainMode::Auto => "Auto".into(),
            FilmGrainMode::Fixed(level) => format!("Fixed (level {})", level),
        }
    }
}

/// One half-open frame-index range to encode at a given CRF (initial value; retries adjust it).
#[derive(Clone)]
pub struct ChunkRange {
    pub start_idx: usize,
    pub end_idx: usize,
    pub crf: u32,
    /// Seconds (from real pts_time), needed to measure per-chunk output bitrate.
    pub duration_s: f64,
    /// SVT-AV1 film-grain level (0 = off). Set during the noise-estimation pre-pass.
    pub grain_level: u32,
    /// Real pts_time (seconds) of the chunk's first frame — VFR-safe seek anchor for reference
    /// extraction (independent of a constant frame rate).
    pub start_s: f64,
}

const SCORE_THRESHOLD: f64 = 4.0;   // real cuts are high outliers (~>=4); uniform motion stays low
const MIN_SCENE_SECONDS: f64 = 0.5;
/// Retry scene detection at half the threshold only when the primary pass found no cuts on a video
/// longer than this (soft fades / low-contrast animation often register as cuts below the default).
const SCDET_RETRY_DURATION_S: f64 = 20.0;
/// Fixed-duration chunk size used when no scene cuts can be detected at all (regular slicing).
const FIXED_CHUNK_SECONDS: f64 = 12.0;
/// Default lookback (seconds before a chunk start) used by two-stage fast keyframe seeking when
/// extracting lossless reference clips. Per chunk the fast seek decodes `lookback + keyframe
/// misalignment` extra seconds on top of the chunk itself, and the NAS re-reads the same span:
/// with 10 s of lookback against typical ~2 s chunks that was 5-7x redundant decode and ~6x the
/// source size per episode. Lowered to 2 s on 2026-12-22 (still >= one typical GOP slack, and the
/// exact-seek fallback stays as the safety net for containers whose keyframes/PTS misalign).
pub const DEFAULT_SEEK_LOOKBACK_S: f64 = 2.0;
pub const CRF_FLOOR: f64 = 20.0;
pub const CRF_CEIL: f64 = 48.0;
/// Minimum output as a fraction of source average bitrate (keeps simple content from being over-compressed).
pub const MIN_BITRATE_FRACTION: f64 = 0.6;

/// Log macro for per-chunk lines: the chunk index is right-aligned in a 4-char field, so message
/// columns stay vertically aligned in the console, the saved .log and the Copy buffer no matter
/// how many digits the index has.
#[macro_export]
macro_rules! chunk_line {
    ($idx:expr, $($t:tt)*) => {
        format!("[CHUNK {:>4}] {}", $idx, format!($($t)*))
    };
}

/// Grain levels rendered with at least two digits so probe / warm-start columns line up.
fn grain_str(g: impl std::fmt::Display) -> String {
    format!("{g:02}")
}
    // Closed-loop retry parameters. Budget must let CRF sweep from CRF_CEIL down to HARD_CRF_FLOOR
    // before giving up, so the per-chunk bitrate floor has a real chance to be reached.
    const MAX_RETRIES: usize = 12;
    const RETRY_STEP: f64 = 4.0;
pub const HARD_CRF_FLOOR: f64 = 14.0;
/// Deeper CRF floor used only when the min-bitrate floor is enabled and the current
/// attempt misses it: on low-res noisy sources CRF alone cannot reach the floor at
/// HARD_CRF_FLOOR, so the retry sweep extends here instead of breaking and accepting
/// a floor-violating best attempt.
pub const FLOOR_CRF_FLOOR: f64 = 8.0;
// Marginal-gain discard (user rule, 2026-12-21, variant B; generalized 21/12 ~13:20):
// on a chunk that never cleared the gate, the last attempt is dropped in favour of the
// SMALLEST earlier attempt when it bought at most DISCARD_MAX_P5_GAIN p5 points over it
// and cost at least DISCARD_MIN_SIZE_RATIO more bytes (much cost, little gain).
// Generalized from the pairwise last-vs-previous comparison after the episode logs
// analysis (~100 chunks/episode only reachable by looking further back).
// Raised 2.0 -> 3.0 on 21/12 ~11:30 after the full-episode accounting (one episode):
// band 2-3 adds ~77 MB/episode at ~2.4 p5 cost per touched chunk.
pub const DISCARD_MAX_P5_GAIN: f64 = 3.0;
pub const DISCARD_MIN_SIZE_RATIO: f64 = 1.25;

/// Source-compression classification: bits-per-pixel bands that cap the deep CRF sweep.
/// A heavily compressed source cannot reward a CRF 8 sweep — the extra bits come back as
/// size, not quality — so the sweep floor rises with the source's own bpp.
pub struct SourceCompressionAdvice {
    /// Deep-sweep CRF floor recommended for this source (8 = current default).
    pub min_crf_floor: u32,
    /// Warning for the log / --dry-run when the requested target exceeds what the
    /// source can reward. None when the target is already conservative.
    pub warning: Option<String>,
}

/// Codec-efficiency factor applied to the source bitrate before the bpp calculation: at
/// equal bitrate HEVC carries ~35-40% more information than H.264, so an HEVC rip must be
/// judged on its H.264-equivalent bitrate or a good HEVC source is misread as mediocre.
fn codec_efficiency(codec: &str) -> f64 {
    match codec.to_ascii_lowercase().as_str() {
        "hevc" | "h265" => 1.35,
        _ => 1.0,
    }
}

/// Classify a source by bits-per-pixel (< 0.065 heavily compressed, < 0.110 moderate,
/// else generous) and return the deep-sweep floor and advisory message it deserves. The
/// bitrate is first scaled to its H.264-equivalent via `codec_efficiency`. A zero/unknown
/// bitrate falls back to the generous band (floor 8, no warning).
pub fn analyze_source_compression(width: u32, height: u32, fps: f64, bitrate_bps: f64, codec: &str, requested_vmaf: f64) -> SourceCompressionAdvice {
    let pps = (width as f64) * (height as f64) * fps.max(1.0);
    let bpp = if pps > 0.0 && bitrate_bps > 0.0 { (bitrate_bps * codec_efficiency(codec)) / pps } else { 0.0 };
    if bpp > 0.0 && bpp < 0.065 {
        let warning = if requested_vmaf > 89.0 {
            Some(format!(
                "[ADVICE] source already heavily compressed ({bpp:.3} bpp): target VMAF {requested_vmaf:.0} may buy size instead of quality; deep CRF sweep capped at 14, 88-89 recommended"
            ))
        } else {
            None
        };
        SourceCompressionAdvice { min_crf_floor: 14, warning }
    } else if bpp > 0.0 && bpp < 0.110 {
        SourceCompressionAdvice { min_crf_floor: 12, warning: None }
    } else {
        SourceCompressionAdvice { min_crf_floor: 8, warning: None }
    }
}

/// Per-job deep-sweep floor derived from the source's bpp (see `analyze_source_compression`);
/// set once by the engine before the chunk loop starts, 8 (no cap) by default.
static SOURCE_DEEP_FLOOR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(8);

pub fn set_source_deep_floor(floor: u32) {
    SOURCE_DEEP_FLOOR.store(floor.max(1), Ordering::Relaxed);
}

pub fn source_deep_floor() -> f64 {
    SOURCE_DEEP_FLOOR.load(Ordering::Relaxed) as f64
}

/// Parse a numeric field value that follows `key` in a line of ffmpeg stderr output.
fn num_after(s: &str, key: &str) -> Option<f64> {
    let i = s.find(key)?;
    let rest = s[i + key.len()..].trim_start();
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    if num.is_empty() { return None }
    num.parse::<f64>().ok()
}

/// Job working folder next to the output file. The directory outlives the run (Drop is a
/// no-op) so chunks completed by a previous, cancelled or failed run can be resumed; call
/// `finish()` explicitly to remove it once the final output has been written.
struct WorkDir {
    path: PathBuf,
}
impl Drop for WorkDir {
    fn drop(&mut self) {}
}
impl WorkDir {
    /// Remove the working directory (only called on successful runs).
    fn finish(self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
/// Create the job's temp working folder next to the output file:
/// <output_parent>/.av1_work_<output_stem>/; kept across runs so chunks can be resumed.
fn new_workdir(output: &str, log: &crate::ffmpeg::CmdLog) -> WorkDir {
    let d = embed::job_tmp_dir(Path::new(output));
    // A swallowed create_dir_all error turned into a generic spawn failure far away;
    // surface it here where the cause is still obvious.
    if let Err(e) = fs::create_dir_all(&d) {
        crate::ffmpeg::log_warning(log, format!("[WORK] could not create working dir {}: {e}", d.display()));
    }
    WorkDir { path: d }
}

/// Fingerprint of the current job (input identity + encoding parameters), persisted to state.json so
/// cached chunks can be validated before a resume run reuses them.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct JobState {
    pub input_path: String,
    pub input_size: u64,
    /// Source mtime (unix secs, 0 when unknown): an in-place edit that keeps the file
    /// size would otherwise slip past the size check and resume stale chunks.
    #[serde(default)]
    pub input_mtime: u64,
    /// Persisted scene plan (analyze() output): a resumed run skips the frame probe and
    /// scene detection and rebuilds the chunk ranges from these entries. Excluded from
    /// the fingerprint like completed_chunks.
    #[serde(default)]
    pub n_frames: usize,
    #[serde(default)]
    pub duration_s: f64,
    #[serde(default)]
    pub scenes: Vec<ChunkScene>,
    pub encoder: String,
    pub preset_args: Vec<String>,
    pub target_quality: f64,
    pub min_bitrate_fraction: f64,
    pub film_grain_mode: FilmGrainMode,
    pub ten_bit: bool,
    /// Chunks verified in previous runs, keyed by chunk index. Persisted so a resumed run can skip
    /// both `extract_reference` and the VMAF/SSIM verification for these chunks (zero recompute).
    #[serde(default)]
    pub completed_chunks: std::collections::BTreeMap<usize, VerifiedChunk>,
}

/// Verified metadata recorded for a chunk that was already encoded + checked in a previous run.
/// The on-disk file is only trusted when its size and frame count match this record.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct VerifiedChunk {
    pub file_size: u64,
    pub frames: usize,
    pub mean_score: f64,
    pub p5_score: f64,
    pub crf: f64,
    #[serde(default)]
    pub grain_level: u32,
}

impl JobState {
    /// Fingerprint for the state file — the same fields the workers use to decide
    /// whether the cache from a previous run is still valid.
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "input_path": self.input_path,
            "input_size": self.input_size,
            "input_mtime": self.input_mtime,
            "encoder": self.encoder,
            "preset_args": self.preset_args,
            "target_quality": self.target_quality,
            "min_bitrate_fraction": self.min_bitrate_fraction,
            "film_grain_mode": self.film_grain_mode,
            "ten_bit": self.ten_bit,
        })
    }

    /// True when `other` has the identical fingerprint (the 9 job-identity fields). `completed_chunks`
    /// is intentionally excluded so a richer persisted ledger never invalidates an otherwise matching job.
    pub fn matches_job_params(&self, other: &JobState) -> bool {
        // A persisted state written before the mtime existed carries input_mtime == 0:
        // compare without the mtime key so an upgrade does not force a full recompute
        // on the first resume. New states keep the strict comparison.
        if self.input_mtime == 0 {
            let mut a = self.to_json();
            let mut b = other.to_json();
            if let (Some(oa), Some(ob)) = (a.as_object_mut(), b.as_object_mut()) {
                oa.remove("input_mtime");
                ob.remove("input_mtime");
            }
            return a == b;
        }
        self.to_json() == other.to_json()
    }

    /// Analysis-resume key: the persisted scene plan (frame probe + scene detection) depends
    /// only on the source file and the requested target — not on the encoder, preset, grain
    /// or 10-bit settings, which the workers apply per chunk. A resume that keeps the source
    /// and the target may therefore reuse the scene plan even when the encode parameters
    /// changed (only the cached *chunks* still require the full fingerprint).
    pub fn matches_analysis_key(&self, other: &Self) -> bool {
        let key = |s: &JobState| {
            let mut m = serde_json::json!({
                "input_path": s.input_path,
                "input_size": s.input_size,
                "target_quality": s.target_quality,
            });
            if s.input_mtime != 0 {
                m.as_object_mut().expect("json object").insert("input_mtime".into(), serde_json::json!(s.input_mtime));
            }
            m
        };
        key(self) == key(other)
    }

    /// Atomically persist this state to `<wd>/state.json` (write tmp, then rename over the target).
    pub fn save(wd: &Path, state: &Self, log: Option<&crate::ffmpeg::CmdLog>) {
        let tmp = wd.join("state.json.tmp");
        if let Ok(json) = serde_json::to_string_pretty(state) {
            let renamed = fs::write(&tmp, json).and_then(|()| fs::rename(&tmp, wd.join("state.json")));
            if renamed.is_err()
                && let Some(log) = log {
                crate::ffmpeg::log_warning(log, format!("[STATE] could not persist state.json in {} - a resume will recompute", wd.display()));
            }
        }
    }
}

/// Build the JobState for the current run from the given parameters + on-disk input size.
pub fn current_job_state(input: &str, encoder: &str, preset_args: &[String], target_quality: f64, min_bitrate_fraction: f64, film_grain_mode: FilmGrainMode, ten_bit: bool) -> JobState {
    let meta = fs::metadata(input).ok();
    let input_size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let input_mtime = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    JobState {
        input_path: input.to_string(),
        input_size,
        input_mtime,
        encoder: encoder.to_string(),
        preset_args: preset_args.to_vec(),
        target_quality,
        min_bitrate_fraction,
        film_grain_mode,
        ten_bit,
        completed_chunks: std::collections::BTreeMap::new(),
        n_frames: 0,
        duration_s: 0.0,
        scenes: Vec::new(),
    }
}

/// Remove orphaned temp files (references, per-attempt chunk files, .tmp.mp4) left by a previous
/// run that crashed/cancelled — but keep canonical chunks so they can be reused.
/// Set by the UI when the run is stopped with the non-destructive "Stop": workers then keep
/// the in-flight chunk's reference clip so a resume does not re-extract it. The destructive
/// "Cancel" clears it. A plain global by design: the flag lives for the app session and is
/// reset on every start.
pub static STOP_PRESERVE_REFS: AtomicBool = AtomicBool::new(false);

/// When true, run_chunked flushes the job log to `<output>.log` after every completed
/// chunk so the per-episode log grows while the batch runs instead of appearing only
/// at job end. save_job_log dedupes by entry id, so the end-of-job flush stays exact.
pub static SAVE_JOB_LOG: AtomicBool = AtomicBool::new(false);

fn clean_orphan_files(wd: &Path, keep_refs: bool) {
    if let Ok(entries) = fs::read_dir(wd) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_ref = name.starts_with("ref_") && name.ends_with(".mp4");
            let is_attempt = name.starts_with("chunk_") && name.ends_with(".mp4")
                && name["chunk_".len()..name.len() - 4].contains('_');
            if (is_ref && !keep_refs) || is_attempt || name.ends_with(".tmp.mp4") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Record a verified chunk in the shared job-state ledger and persist it atomically so the next run
/// can resume instantly (zero recompute).
fn record_chunk(job_state: &Arc<Mutex<JobState>>, wd: &Path, idx: usize, file_size: u64, frames: usize, mean_score: f64, p5_score: f64, crf: f64, grain_level: u32, log: &crate::ffmpeg::CmdLog) {
    let mut st = job_state.lock().unwrap_or_else(|e| e.into_inner());
    st.completed_chunks.insert(idx, VerifiedChunk { file_size, frames, mean_score, p5_score, crf, grain_level });
    JobState::save(wd, &st, Some(log));
}

/// Query the decoded packet/frame count of a cached chunk via ffprobe. Returns None when the file
/// cannot be probed or exposes no readable frame/packet count.
fn probe_chunk_frame_count(canonical: &Path, log: &crate::ffmpeg::CmdLog) -> Option<usize> {
    // Prefer packet counting (no full decode).
    let args = vec![
        embed::ffprobe_path().to_string_lossy().into(),
        "-v".into(), "error".into(),
        "-count_packets".into(),
        "-select_streams".into(), "v:0".into(),
        "-show_entries".into(), "stream=nb_read_packets".into(),
        "-of".into(), "default=noprint_wrappers=1:nokey=1".into(),
        canonical.to_string_lossy().into(),
    ];
    crate::ffmpeg::set_proc_label("counting frames (packets)");
    let out = crate::ffmpeg::run_cmd(&args, log);
    if let Some(n) = parse_count(&out.1) {
        return Some(n);
    }
    // Fallback: full frame counting.
    let args = vec![
        embed::ffprobe_path().to_string_lossy().into(),
        "-v".into(), "error".into(),
        "-count_frames".into(),
        "-select_streams".into(), "v:0".into(),
        "-show_entries".into(), "stream=nb_read_frames".into(),
        "-of".into(), "default=noprint_wrappers=1:nokey=1".into(),
        canonical.to_string_lossy().into(),
    ];
    crate::ffmpeg::set_proc_label("counting frames (decode)");
    let out = crate::ffmpeg::run_cmd(&args, log);
    parse_count(&out.1)
}

/// Parse the first decimal integer (frame/packet count) from ffprobe's single-line output.
fn parse_count(text: &str) -> Option<usize> {
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("n/a") { continue; }
        if let Ok(v) = t.parse::<usize>() {
            return Some(v);
        }
    }
    None
}

pub fn probe_frames(input: &str, log: &crate::ffmpeg::CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>) -> Vec<FrameData> {
    let file = Path::new(input);
    let cwd = match file.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => PathBuf::from("."),
    };
    let base = match file.file_name() {
        Some(b) => b.to_string_lossy().to_string(),
        None => String::new(),
    };
    if base.is_empty() {
        return vec![];
    }
    // Single ffprobe pass: the bundled ffprobe build has no -ss/-to/-copyts, so
    // the frame probe cannot be segmented (the scdet pass below can, it runs
    // through ffmpeg).
    // The scdet pass is a second full-source decode: run it concurrently with the frame
    // probe so the two overlaps instead of stacking (the analysis wall time roughly
    // halves). Both passes share the log and the cancellation flag.
    let scdet_base = base.clone();
    let scdet_cwd = cwd.clone();
    let ff = embed::ffprobe_path();
    let args: Vec<String> = vec![
        ff.to_string_lossy().into(),
        "-v".into(), "error".into(),
        "-i".into(), base,
        "-select_streams".into(), "v:0".into(),
        "-show_entries".into(), "frame=pts_time,pkt_size,tags:frame_tags".into(),
        "-of".into(), "json".into(),
    ];
    std::thread::scope(|scope| {
        let scdet = scope.spawn(move || {
            let args = scdet_args(&scdet_base, SCORE_THRESHOLD);
            crate::ffmpeg::set_proc_label("running scene detection");
            let (ok, _, stderr) =
                crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, Some(&scdet_cwd));
            (ok, stderr)
        });
        crate::ffmpeg::set_proc_label("probing source frames");
        let (ok, stdout, _) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, Some(&cwd));
        let mut json = stdout;
        let _ = ok;
        if json.trim().is_empty() && file.metadata().map(|m| m.len()).unwrap_or(0) > 0 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            crate::ffmpeg::set_proc_label("probing source frames (retry)");
            let (_, retry_stdout, _) =
                crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, Some(&cwd));
            if !retry_stdout.trim().is_empty() {
                json = retry_stdout;
            }
        }
        let mut frames: Vec<FrameData> = Vec::new();
        if !json.trim().is_empty() {
            // Stream-parse the "frames" array one entry at a time (serde walks the JSON
            // token by token) so the full document tree is never held in memory alongside
            // the parsed frame list. Double-Option fields tolerate ffprobe emitting
            // `null` for absent values.
            #[derive(serde::Deserialize)]
            struct FrameEntry {
                pts_time: Option<Option<String>>,
                pkt_size: Option<Option<String>>,
                tags: Option<Option<Tags>>,
            }
            #[derive(serde::Deserialize)]
            struct Tags {
                #[serde(rename = "lavfi.siti.si")]
                si: Option<Option<String>>,
                #[serde(rename = "lavfi.siti.ti")]
                ti: Option<Option<String>>,
                #[serde(rename = "lavfi.scd.score")]
                score: Option<Option<String>>,
            }
            #[derive(serde::Deserialize)]
            struct FrameProbeRoot {
                frames: Vec<FrameEntry>,
            }
            for json in [json].iter().filter(|j| !j.trim().is_empty()) {
                if let Ok(root) = serde_json::from_str::<FrameProbeRoot>(json) {
                    let parse_f64 = |o: Option<String>| o.as_deref().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                    let parse_u64 = |o: Option<String>| o.as_deref().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                    for f in root.frames {
                        let pts = parse_f64(f.pts_time.flatten());
                        let sz = parse_u64(f.pkt_size.flatten());
                        let (si, ti, score) = match f.tags.flatten() {
                            Some(t) => (
                                parse_f64(t.si.flatten()),
                                parse_f64(t.ti.flatten()),
                                parse_f64(t.score.flatten()),
                            ),
                            None => (0.0, 0.0, 0.0),
                        };
                        frames.push(FrameData { pts, size_bytes: sz, si, ti, score });
                    }
                }
            }
        }
        // Segment passes can repeat a boundary frame; keep one entry per pts.
        frames.sort_by(|a, b| a.pts.total_cmp(&b.pts));
        frames.dedup_by(|a, b| (a.pts - b.pts).abs() < 1e-4);
        // Merge the scdet scores onto the frames (the pass ran concurrently above).
        let (ok, stderr) = scdet.join().unwrap_or((false, String::new()));
        if !frames.is_empty() {
            let n_events = merge_scdet_events(&mut frames, ok, &stderr);
            if !ok {
                crate::ffmpeg::log_push(log, format!("[SCDET] scdet pass exited abnormally; stderr tail: {}", stderr_excerpt(&stderr, 5)));
            } else if n_events == 0 {
                crate::ffmpeg::log_push(log, format!("[SCDET] scdet found no scene changes above threshold {:.1}; the video may lack hard cuts", SCORE_THRESHOLD));
            }
        }
        frames
    })
}

/// Build the ffmpeg `scdet` command line for `base` at the given threshold.
fn scdet_args(base: &str, threshold: f64) -> Vec<String> {
    let ff = embed::ffmpeg_path();
    vec![
        ff.to_string_lossy().into(),
        "-hide_banner".into(),
        "-v".into(), "info".into(),
        "-i".into(), base.to_string(),
        "-vf".into(), format!("scdet=threshold={threshold}"),
        "-an".into(),
        "-f".into(), "null".into(),
        "-".into(),
    ]
}

/// Parse the scdet events from the ffmpeg stderr and merge each event's score onto the
/// matching frame (by pts) of `frames` in place. Returns the number of raw events the
/// filter reported before frame alignment.
fn merge_scdet_events(frames: &mut Vec<FrameData>, ok: bool, stderr: &str) -> usize {
    let mut events: Vec<(f64, f64)> = Vec::new();
    for line in stderr.lines() {
        if !line.contains("[Parsed_scdet") { continue; }
        let t = num_after(line, "lavfi.scd.time:");
        let s = num_after(line, "lavfi.scd.score:");
        if let (Some(t), Some(s)) = (t, s) { events.push((t, s)); }
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let n_events = events.len();
    if ok && !events.is_empty() {
        let pts: Vec<f64> = frames.iter().map(|fr| fr.pts).collect();
        let fd = frame_duration_from_frames(frames);
        let eps = if fd > 0.005 { fd * 2.0 } else { 0.03 };
        for (t, s) in events {
            let lo = pts.partition_point(|&p| p < t);
            let mut chosen: Option<usize> = None;
            let mut bestd = f64::INFINITY;
            for j in [lo.saturating_sub(1), lo] {
                if j >= pts.len() || j >= frames.len() { continue; }
                let d = (pts[j] - t).abs();
                if d <= eps && d < bestd {
                    bestd = d;
                    chosen = Some(j);
                }
            }
            if let Some(idx) = chosen { frames[idx].score = s; }
        }
    }
    n_events
}

/// Run the ffmpeg `scdet` pass at `threshold` over `input`, merging each emitted score onto
/// its matching frame (by PTS) in place. Returns `(ok, stderr, event_count)` where
/// `event_count` is the number of raw scene-change events the filter reported before frame
/// alignment.
///
/// Single full-source pass, exactly as in the pre-segmentation build: the segmented
/// variant (7bcdbe8) lost the scene cuts (with -copyts an output -t is an absolute pts
/// cap, so segments decoded ~0 frames), and the cut parameters are the user's tested
/// values - keep this path bit-identical to the build that produced the 1113-chunk cuts
/// on one episode.
fn run_scdet_pass(
    frames: &mut Vec<FrameData>,
    input: &str,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
    threshold: f64,
) -> (bool, String, usize) {
    let file = Path::new(input);
    let cwd = match file.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        Some(_) | None => PathBuf::from("."),
    };
    let base = match file.file_name() {
        Some(b) => b.to_string_lossy().to_string(),
        None => String::new(),
    };
    if base.is_empty() {
        return (false, String::new(), 0);
    }
    let args = scdet_args(&base, threshold);
    crate::ffmpeg::set_proc_label("running scene detection");
    let (ok, _, stderr) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, Some(&cwd));
    let n_events = merge_scdet_events(frames, ok, &stderr);
    (ok, stderr, n_events)
}

/// Compact excerpt of ffmpeg stderr for logging: every line mentioning an error or warning, plus a
/// short tail when there is nothing notable — enough to show why scene detection failed without a wall.
pub(crate) fn stderr_excerpt(stderr: &str, tail_lines: usize) -> String {
    let lines: Vec<&str> = stderr.lines().collect();
    let notable: Vec<&str> = lines.iter().copied().filter(|l| {
        l.to_ascii_lowercase().contains("error")
            || l.contains("warn")
            || l.contains("Failed")
            || l.contains("Could not")
    }).collect();
    if notable.is_empty() {
        let mut tail = lines.iter().rev().take(tail_lines).copied().collect::<Vec<_>>();
        tail.reverse();
        tail.join("\n")
    } else {
        notable.join("\n")
    }
}

fn frame_duration_from_frames(frames: &[FrameData]) -> f64 {
    if frames.len() >= 2 {
        (frames[1].pts - frames[0].pts).max(0.001)
    } else {
        1.0 / 30.0
    }
}

/// Build the list of half-open scene boundaries from per-frame data using the given score threshold.
fn detect_scenes_at(frames: &[FrameData], fd: f64, threshold: f64) -> Vec<usize> {
    let n = frames.len();
    if n == 0 {
        return vec![];
    }
    let cand: Vec<(usize, f64)> = frames
        .iter()
        .enumerate()
        .filter_map(|(i, fr)| {
            if fr.score >= threshold {
                Some((i, fr.score))
            } else {
                None
            }
        })
        .collect();
    if cand.is_empty() {
        return vec![];
    }
    let min_gap_fr = ((MIN_SCENE_SECONDS / fd) as usize).max(1);
    let mut merged: Vec<(usize, f64)> = Vec::new();
    for (idx, sc) in cand {
        if let Some(m) = merged.last_mut() {
            if idx - m.0 < min_gap_fr && sc > m.1 {
                *m = (idx, sc);
            } else if idx - m.0 >= min_gap_fr {
                merged.push((idx, sc));
            }
        } else {
            merged.push((idx, sc));
        }
    }
    let mut ok = 0usize;
    while ok < merged.len() && merged[ok].0 < min_gap_fr {
        ok += 1;
    }
    let mut tail = merged.len();
    while tail > ok && merged[tail - 1].0 >= n - min_gap_fr {
        tail -= 1;
    }
    let mut kept = Vec::new();
    for (b, _) in &merged[ok..tail] {
        kept.push(*b);
    }
    kept
}

/// Build the list of half-open scene boundaries from per-frame data at the default threshold.
fn detect_scenes(frames: &[FrameData], fd: f64) -> Vec<usize> {
    detect_scenes_at(frames, fd, SCORE_THRESHOLD)
}

/// When no scene cuts are detected, split the video into fixed-duration chunks of `chunk_seconds`.
/// Boundaries fall on real frame PTS; the final chunk absorbs any remainder. Returns internal frame
/// indices (strictly increasing, within (0, n)).
fn fixed_interval_boundaries(frames: &[FrameData], chunk_seconds: f64) -> Vec<usize> {
    let n = frames.len();
    if n <= 1 || chunk_seconds <= 0.0 {
        return vec![];
    }
    let t0 = frames[0].pts;
    let mut bounds: Vec<usize> = Vec::new();
    let mut target = chunk_seconds;
    for i in 1..n {
        let elapsed = (frames[i].pts - t0).max(0.0);
        while elapsed >= target {
            bounds.push(i);
            target += chunk_seconds;
        }
    }
    bounds
}

fn normalize(vals: &[f64]) -> Vec<f64> {
    if vals.is_empty() {
        return vec![];
    }
    let mn = vals.iter().fold(f64::INFINITY, |a, b| a.min(*b));
    let mx = vals.iter().fold(f64::NEG_INFINITY, |a, b| a.max(*b));
    if (mx - mn).abs() < 1e-9 {
        vals.iter().map(|_| 0.5).collect()
    } else {
        vals.iter().map(|v| ((v - mn) / (mx - mn)).clamp(0.0, 1.0)).collect()
    }
}

/// Load the workdir state.json for `output` and return it when its fingerprint matches the
/// current parameters (and source). The UI uses this to label the start button "Resume" and
/// to report how many chunks a resume would skip.
pub fn matching_state(output: &str, input: &str, encoder: &str, preset_args: &[String], target_quality: f64, min_bitrate_fraction: f64, film_grain_mode: FilmGrainMode, ten_bit: bool) -> Option<JobState> {
    let wd = crate::embed::job_tmp_dir(std::path::Path::new(output));
    let text = std::fs::read_to_string(wd.join("state.json")).ok()?;
    let loaded: JobState = serde_json::from_str(&text).ok()?;
    let current = current_job_state(input, encoder, preset_args, target_quality, min_bitrate_fraction, film_grain_mode, ten_bit);
    if loaded.matches_job_params(&current) { Some(loaded) } else { None }
}

/// Map a target quality score (0..100) to an initial CRF. Higher quality -> lower CRF.
pub fn quality_to_crf(q: f64) -> u32 {
    let crf = (60.0 - q * 0.3).clamp(HARD_CRF_FLOOR, 52.0);
    crf as u32
}

fn encoder_flags(encoder: &str, crf: u32) -> Vec<String> {
    match encoder {
        "libsvtav1" => vec!["-crf".into(), format!("{crf}")],
        "librav1e" => vec!["-crf".into(), format!("{crf}")],
        "libaom-av1" => vec!["-crf".into(), format!("{crf}"), "-b:v".into(), "0".into()],
        "av1_nvenc" => vec![
            "-rc".into(), "vbr".into(), "-cq".into(), format!("{crf}"), "-b:v".into(), "0".into(),
        ],
        "av1_qsv" => vec!["-global_quality".into(), format!("{crf}")],
        "av1_amf" => vec![
            "-qp_i".into(), format!("{crf}"),
            "-qp_p".into(), format!("{crf}"),
            "-qp_b".into(), format!("{crf}"),
        ],
        _ => vec!["-crf".into(), format!("{crf}")],
    }
}

/// Encode one scene's reference clip to `out`. The input is the lossless reference extracted for
/// the chunk's exact frame range, so no re-trim is needed (avoids re-decoding the whole source).
/// Video only.
fn encode_one(input: &str, encoder: &str, crf: u32, out: PathBuf, log: &crate::ffmpeg::CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, ten_bit: bool, hdr: &crate::ffmpeg::HdrMetadata, preset_args: &[String], threads_per_worker: usize, grain_level: u32, grain_enabled: bool) -> bool {
    let ff = embed::ffmpeg_path();
    let mut a: Vec<String> = vec![
        ff.to_string_lossy().into(),
        "-hide_banner".into(), "-loglevel".into(), "error".into(),
        "-y".into(),
        "-threads".into(), threads_per_worker.to_string(),
        "-i".into(), input.into(),
        "-c:v".into(), encoder.into(),
    ];
    if encoder == "libsvtav1" {
        for p in &svtav1_params(preset_args, threads_per_worker, hdr, grain_level, grain_enabled) { a.push(p.clone()); }
    } else {
        for p in preset_args { a.push(p.clone()); }
    }
    a.extend(encoder_flags(encoder, crf));
    a.extend(hdr.container_color_flags());
    a.push("-pix_fmt".into());
    a.push(if ten_bit || hdr.force_ten_bit() { "yuv420p10le".to_string() } else { "yuv420p".to_string() });
    a.push("-an".into());
    a.push(out.display().to_string());
    crate::ffmpeg::set_proc_label(format!("encoding {} at crf {crf}", out.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default()));
    crate::ffmpeg::run_cmd_cancelled(&a, log, cancelled, registry, None).0
}

/// Extract the exact reference segment from the source, re-encoded losslessly (x264 crf 0), using
/// the same two-stage fast keyframe seeking as the pre-extraction pass so only the requested frame
/// range is decoded. Video only.
fn extract_reference(input: &str, start_s: f64, frames: usize, out: PathBuf, log: &crate::ffmpeg::CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, threads_per_worker: usize, lookback_s: f64) -> bool {
    if !fs::exists(input).unwrap_or(false) || frames == 0 {
        return false;
    }
    let args = reference_extraction_args(input, start_s, frames, lookback_s, threads_per_worker, &out);
    crate::ffmpeg::set_proc_label("extracting reference clip");
    crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None).0 && fs::exists(&out).unwrap_or(false)
}

/// Build the ffmpeg argument list that extracts one lossless reference clip with two-stage fast
/// keyframe seeking: `-ss` before `-i` jumps near the chunk start via the container index, and the
/// second (output-side) `-ss` plus `-frames:v` decode exactly the requested frame range. `start_s`
/// is the real pts_time of the chunk's first frame, so the seek stays correct on VFR content.
fn reference_extraction_args(input: &str, start_s: f64, frames: usize, lookback_s: f64, threads: usize, out: &Path) -> Vec<String> {
    let coarse = (start_s - lookback_s).max(0.0);
    let fine = start_s - coarse;
    vec![
        embed::ffmpeg_path().to_string_lossy().into(),
        "-hide_banner".into(), "-loglevel".into(), "error".into(),
        "-y".into(),
        "-threads".into(), threads.to_string(),
        "-ss".into(), format!("{coarse:.6}"),
        "-i".into(), input.into(),
        "-ss".into(), format!("{fine:.6}"),
        "-frames:v".into(), frames.to_string(),
        "-c:v".into(), "libx264".into(),
        "-crf".into(), "0".into(),
        "-preset".into(), "ultrafast".into(),
        "-an".into(),
        out.display().to_string(),
    ]
}

/// Build the ffmpeg argument list that extracts one lossless reference clip using exact
/// frame-accurate seeking: `-i <source> -ss <start_s>` (output-side seek only, no fast input-side
/// `-ss`) decodes up to `start_s` and lands exactly on the chunk's first frame, staying correct even
/// when the source container has a keyframe/PTS discontinuity that misaligns the fast two-stage seek.
fn reference_extraction_args_exact_seek(input: &str, start_s: f64, frames: usize, threads: usize, out: &Path) -> Vec<String> {
    vec![
        embed::ffmpeg_path().to_string_lossy().into(),
        "-hide_banner".into(), "-loglevel".into(), "error".into(),
        "-y".into(),
        "-threads".into(), threads.to_string(),
        "-i".into(), input.into(),
        "-ss".into(), format!("{start_s:.6}"),
        "-frames:v".into(), frames.to_string(),
        "-c:v".into(), "libx264".into(),
        "-crf".into(), "0".into(),
        "-preset".into(), "ultrafast".into(),
        "-an".into(),
        out.display().to_string(),
    ]
}

/// Extract one lossless reference clip with exact frame-accurate decoding (output-side seek only),
/// used as a fallback when the fast two-stage seek produces an empty or PTS-misaligned reference.
fn extract_reference_exact_seek(input: &str, start_s: f64, frames: usize, out: PathBuf, log: &crate::ffmpeg::CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, threads_per_worker: usize) -> bool {
    if !fs::exists(input).unwrap_or(false) || frames == 0 {
        return false;
    }
    let args = reference_extraction_args_exact_seek(input, start_s, frames, threads_per_worker, &out);
    crate::ffmpeg::set_proc_label("re-extracting reference (exact seek)");
    crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None).0 && fs::exists(&out).unwrap_or(false)
}

/// A fast two-stage seeked reference is suspect when the initial encoded quality against it is
/// abnormally low — the signature of a keyframe/PTS discontinuity in the source container that
/// misaligns the reference relative to the chunk being encoded.
fn should_reextract_reference(mean: f64, p5: f64) -> bool {
    mean < 65.0 || p5 < 20.0
}

/// Pre-extraction of every pending chunk's lossless reference clip (x264 crf 0) so each SVT-AV1
/// encode decodes a short segment instead of re-decoding the whole source from frame 0: each
/// pending chunk is extracted with two-stage fast keyframe seeking (container-index seek to a
/// point `lookback_s` seconds before the chunk start, then an exact output-side seek). Chunks
/// already trusted via state.json resume immediately and skip extraction; existing reference
/// clips (> 1 KB) are reused as-is. Progress is reported to `progress` per extracted chunk.
/// Returns the number of clips extracted now.
fn pre_extract_references(input: &str, ranges: &[ChunkRange], wd: &Path, job_state: &Arc<Mutex<JobState>>, log: &crate::ffmpeg::CmdLog, output: &str, cancelled: Option<&AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, threads_per_worker: usize, lookback_s: f64, progress: Arc<std::sync::Mutex<crate::ffmpeg::LiveProgress>>) -> usize {
    // Collect the pending chunks (untrusted, no usable reference) in index order.
    let mut pending: Vec<usize> = Vec::new();
    for idx in 0..ranges.len() {
        // Stop claiming new extractions once cancellation is requested.
        if let Some(c) = cancelled
            && c.load(Ordering::Relaxed) { break; }
        let r = &ranges[idx];
        let expected_frames = r.end_idx.saturating_sub(r.start_idx);
        // A chunk is trusted when it is recorded in state.json with a matching on-disk file, so its
        // reference is never needed (the resume path skips verification entirely).
        let trusted = job_state.lock().unwrap().completed_chunks.get(&idx).is_some_and(|rec| {
            rec.frames == expected_frames && rec.mean_score > 0.0
                && fs::metadata(wd.join(format!("chunk_{idx}.mp4"))).map(|m| m.len()).unwrap_or(0) == rec.file_size
        });
        if trusted { continue; }
        let ref_path = wd.join(format!("ref_{idx}.mp4"));
        // An existing ref is trusted only when it holds exactly the chunk's frame range:
        // a clip truncated by a Cancel (> 1 KB but short) would otherwise be reused and
        // waste the whole retry loop on misaligned VMAF scores.
        if fs::metadata(&ref_path).map(|m| m.len()).unwrap_or(0) > 1024 {
            let ref_frames = probe_chunk_frame_count(&ref_path, log).unwrap_or(0);
            if ref_frames == expected_frames { continue; }
            crate::ffmpeg::log_push(log, format!("[PHASE] stale reference for chunk {idx} ({ref_frames}/{expected_frames} frames) — re-extracting"));
            let _ = fs::remove_file(&ref_path);
        }
        if expected_frames > 0 { pending.push(idx); }
    }
    let total = pending.len();
    if total == 0 { return 0; }
    crate::ffmpeg::log_push(log, format!("[PHASE] Pre-extracting {} reference chunks via fast keyframe seeking...", total));
    // Parallel extractions: the serial loop left the CPU mostly idle during this
    // phase (one ffmpeg at a time on an 8-core VM). Chunks are independent, so
    // spread them over a small thread pool; each ffmpeg keeps its own threads.
    let par = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 4);
    let par_count = par.min(total.max(1));
    let extracted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let progress = progress.clone();
    std::thread::scope(|s| {
        for grp in pending.chunks((total + par_count - 1) / par_count) {
            let extracted_c = extracted.clone();
            let progress_c = progress.clone();
            s.spawn(move || {
                for &idx in grp {
                    // Stop claiming new extractions once cancellation is requested.
                    if let Some(c) = cancelled
                        && c.load(Ordering::Relaxed) { break; }
                    let r = &ranges[idx];
                    let ref_path = wd.join(format!("ref_{idx}.mp4"));
                    let args = reference_extraction_args(input, r.start_s, r.end_idx.saturating_sub(r.start_idx), lookback_s, threads_per_worker, &ref_path);
                    crate::ffmpeg::set_proc_label(format!("pre-extracting reference for chunk {idx}"));
                    if crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None).0 && fs::exists(&ref_path).unwrap_or(false) {
                        let done = extracted_c.fetch_add(1, Ordering::Relaxed) + 1;
                        // Flush the job log periodically: the 500-entry console buffer would
                        // otherwise evict these pre-extraction lines before they reach the file.
                        if SAVE_JOB_LOG.load(Ordering::Relaxed) && done % 50 == 0 {
                            crate::ffmpeg::save_job_log(log, output);
                        }
                    } else {
                        // Drop partial clips so a stale file isn't mistaken for a valid reference.
                        let _ = fs::remove_file(&ref_path);
                    }
                    // Report per-chunk extraction progress to the UI.
                    {
                        let mut p = progress_c.lock().unwrap();
                        if p.completed < p.total_chunks {
                            p.completed += 1;
                        }
                    }
                }
            });
        }
    });
    let extracted = extracted.load(Ordering::Relaxed);
    crate::ffmpeg::log_push(log, format!("[REF] Extracted {extracted}/{total} reference chunks"));
    extracted
}

/// Parallel worker count based on encoder kind (GPU encoders are single-stream).
fn worker_count(encoder: &str) -> usize {
    let is_gpu = config::encoders()
        .iter()
        .any(|e| e.name == encoder && e.kind == config::EncKind::Gpu);
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    if is_gpu {
        cpus.min(2)
    } else {
        cpus.min(8)
    }.max(1)
}

static PHYS_CORES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

/// Count unique physical cores in `/proc/cpuinfo` text by pairing each processor block's
/// `physical id` with its `core id`. Returns the number of distinct `(physical id, core id)`
/// pairs (i.e. physical cores across all sockets). Returns 0 when the sample contains no
/// complete pair (e.g. hypervisors that omit or zero the `core id`).
#[cfg(any(target_os = "linux", test))]
fn unique_physical_core_count(cpuinfo: &str) -> usize {
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut phys: Option<String> = None;
    let mut core: Option<String> = None;
    for line in cpuinfo.lines() {
        let mut parts = line.splitn(2, ':');
        let k = match parts.next() { Some(k) => k.trim(), None => continue };
        let v = match parts.next() { Some(v) => v.trim().to_string(), None => continue };
        if k == "processor" {
            if let (Some(p), Some(c)) = (phys.take(), core.take()) {
                seen.insert((p, c));
            }
        } else if k == "physical id" {
            phys = Some(v);
        } else if k == "core id" {
            core = Some(v);
        }
    }
    if let (Some(p), Some(c)) = (phys, core) {
        seen.insert((p, c));
    }
    seen.len()
}

/// Physical core count using std only; falls back to `(logical / 2).max(1)` when the OS-specific
/// query fails. Cached so repeated calls don't re-scan /proc or spawn PowerShell.
pub fn physical_core_count() -> usize {
    *PHYS_CORES.get_or_init(|| {
        #[cfg(target_os = "linux")]
        {
            if let Ok(content) = fs::read_to_string("/proc/cpuinfo") {
                let cores = unique_physical_core_count(&content);
                if cores > 1 {
                    return cores;
                }
                // Fewer than two distinct physical cores — typical on single-socket machines and
                // hypervisors/VMs where every vCPU reports `core id : 0` or omits it entirely.
                // Prefer the real parallelism count so a 4-vCPU VM reports 4 cores rather than 1.
                return std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1)
                    .max(1);
            }
        }
        #[cfg(target_os = "macos")]
        {
            if let Ok(out) = std::process::Command::new("sysctl").arg("-n").arg("hw.physicalcpu").output() {
                if let Ok(s) = String::from_utf8(out.stdout) {
                    if let Ok(n) = s.trim().parse::<usize>() {
                        if n > 0 { return n; }
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            let mut ps = std::process::Command::new("powershell");
            ps.args(["-NoProfile", "-Command", "& (Get-CimInstance Win32_Processor | Select -ExpandProperty NumberOfCores)"]);
            // CREATE_NO_WINDOW: this GUI app must not flash a console window when the
            // physical-core probe runs (it fires lazily on the first encode).
            #[cfg(windows)]
            ps.creation_flags(0x08000000);
            if let Ok(out) = ps.output()
                && let Ok(s) = String::from_utf8(out.stdout) {
                    let n: usize = s.lines().filter_map(|l| l.trim().parse::<usize>().ok()).sum();
                    if n > 0 { return n; }
                }
        }
        let fallback = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        (fallback / 2).max(1)
    })
}

/// Worker count for Auto mode: derived from available CPU threads and source resolution, so
/// heavy 4K/UHD workloads get fewer (heavier) workers while HD and lower content can be encoded
/// in more parallel streams. Capped at 8 to stay within `WORKER_OPTIONS`; on big servers the
/// extra cores are used by raising `threads_per_worker` (see `run_chunked`), not by spawning
/// more workers. The memory cap in `run_chunked` pulls the count back down on low-RAM machines.
pub fn auto_worker_count(threads: usize, height: u32) -> usize {
    if height >= 2160 {
        match threads {
            0..=8 => 1,
            9..=16 => 2,
            17..=24 => 3,
            25..=40 => 6,
            _ => 8,
        }
    } else {
        match threads {
            0..=4 => 1,
            5..=8 => 2,
            9..=14 => 3,
            15..=24 => 4,
            _ => 8,
        }
    }
}

/// Human-readable resolution label for log messages (e.g. "1080p", "4K").
pub fn resolution_label(height: u32) -> String {
    if height == 0 {
        "unknown".to_string()
    } else if height >= 2160 {
        "4K".to_string()
    } else {
        format!("{height}p")
    }
}

/// Build the `-svtav1-params` argument list: clone `preset_args`, then merge an `lp=<threads>`
/// thread count into the params string (SVT-AV1 per-thread worker count). If an existing
/// `-svtav1-params` entry is present its value is extended with `:lp=...` (unless already set);
/// otherwise a fresh `-svtav1-params lp=...` pair is appended.
fn svtav1_params(preset_args: &[String], threads: usize, hdr: &crate::ffmpeg::HdrMetadata, grain_level: u32, grain_enabled: bool) -> Vec<String> {
    let mut out: Vec<String> = preset_args.to_vec();
    let hdr_flags: Vec<String> = hdr.svtav1_flags();
    match out.iter().position(|a| a == "-svtav1-params") {
        Some(i) => {
            let val = out.get(i + 1).cloned().unwrap_or_default();
            let mut frags: Vec<String> = if val.is_empty() {
                Vec::new()
            } else {
                val.split(':').map(str::to_string).collect()
            };
            // Preserve an existing lp= (original behavior); otherwise inject our own.
            if !frags.iter().any(|f| f.starts_with("lp=")) {
                frags.push(format!("lp={threads}"));
            }
            // Merge in HDR flags, dedup by exact fragment match.
            for flag in &hdr_flags {
                if !frags.iter().any(|f| f == flag) {
                    frags.push(flag.clone());
                }
            }
            // Inject per-scene film grain (overrides any preset-level setting).
            if grain_enabled {
                frags.retain(|f| !f.starts_with("film-grain=") && !f.starts_with("film-grain-denoise="));
                frags.push(format!("film-grain={grain_level}"));
                frags.push("film-grain-denoise=0".to_string());
            }
            // Quality tuning: force tune=0 (quality mode) and enable the quantization matrix with
            // qm-min=0. Merged cleanly with existing params (e.g. film-grain, HDR flags): an
            // existing fragment with the same key is replaced.
            for kv in ["tune=0", "enable-qm=1", "qm-min=0"] {
                let key = kv.split('=').next().unwrap();
                if let Some(i) = frags.iter().position(|f| f.starts_with(&format!("{key}="))) {
                    frags[i] = kv.to_string();
                } else {
                    frags.push(kv.to_string());
                }
            }
            let merged = frags.join(":");
            if let Some(n) = out.get_mut(i + 1) {
                *n = merged;
            } else {
                out.push(merged);
            }
        }
        None => {
            let mut frags = vec![format!("lp={threads}")];
            for flag in &hdr_flags {
                if !frags.iter().any(|f| f == flag) {
                    frags.push(flag.clone());
                }
            }
            if grain_enabled {
                frags.push(format!("film-grain={grain_level}"));
                frags.push("film-grain-denoise=0".to_string());
            }
            // Quality tuning: force tune=0 (quality mode) and enable the quantization matrix with
            // qm-min=0. An existing fragment with the same key replaces it.
            for kv in ["tune=0", "enable-qm=1", "qm-min=0"] {
                let key = kv.split('=').next().unwrap();
                if let Some(i) = frags.iter().position(|f| f.starts_with(&format!("{key}="))) {
                    frags[i] = kv.to_string();
                } else {
                    frags.push(kv.to_string());
                }
            }
            out.push("-svtav1-params".into());
            out.push(frags.join(":"));
        }
    }
    out
}

impl ChunkAnalysis {
    /// Re-derive per-scene CRFs at a given base CRF (kept for reporting).
    pub fn crfs_at_base(&self, base_crf: f64) -> Vec<u32> {
        self.scenes.iter().map(|s| recompute_crf(s.complexity, base_crf)).collect()
    }
}

fn recompute_crf(complexity: f64, base_crf: f64) -> u32 {
    let adj = (0.5 - complexity) * 8.0;
    let crf = (base_crf + adj).clamp(CRF_FLOOR, CRF_CEIL);
    crf as u32
}

/// Per-chunk outcome captured during the chunked encode+verify loop (indexed by chunk index).
#[derive(Debug, Default, Clone)]
pub struct ChunkOutcome {
    /// Byte size of the final encoded chunk file on disk.
    pub file_size: u64,
    /// Duration of this chunk in seconds.
    pub duration_s: f64,
    /// CRF used by the accepted (best) attempt for this chunk.
    pub crf: u32,
    /// SVT-AV1 film-grain level applied to this chunk (0 = off).
    pub grain_level: u32,
    /// Number of actual encode attempts made for this chunk.
    pub attempts: usize,
    /// True when the chunk was accepted on its very first encode attempt.
    pub first_attempt_accepted: bool,
    /// Number of upward probes run for this chunk (0 or 1).
    pub upward_probes: u8,
    /// True when an upward probe was promoted as the winning encode.
    pub probe_promoted: bool,
    /// True when the marginal-gain discard rule dropped the last attempt and kept an
    /// earlier one for this chunk.
    pub marginal_discarded: bool,
    /// Bytes saved by the marginal-gain discard rule on this chunk (0 when it did not fire).
    pub marginal_saved_bytes: u64,
    /// Primary reason of every failed attempt of this chunk ("quality", "bitrate-floor" or
    /// "p5"), in attempt order — feeds the report's retry breakdown.
    pub retry_reasons: Vec<String>,
}

/// Result of running the chunked encode+verify loop over all scenes.
#[derive(Default)]
pub struct ChunkRunResult {
    pub ok: bool,
    pub scores: Vec<Option<crate::quality::ChunkScore>>,
    /// Per-chunk outcomes (indexed by chunk index).
    pub chunks: Vec<Option<ChunkOutcome>>,
}

/// Frame/duration-weighted aggregate of per-chunk verification scores into a single episode metric.
/// Each chunk contributes proportionally to its frame count (`end_idx - start_idx`), so the result reflects the real
/// temporal extent of every promoted chunk rather than a uniform average over chunks or an unweighted minimum.
/// Returns `(mean, p5)` on the 0..100 scale; `(0.0, 0.0)` when no verified chunk carries frames.
pub fn aggregate_chunk_quality(scores: &[Option<crate::quality::ChunkScore>], ranges: &[ChunkRange]) -> (f64, f64) {
    let mut total_frames = 0u64;
    let mut weighted_mean = 0.0f64;
    let mut weighted_p5 = 0.0f64;
    for (i, score) in scores.iter().enumerate() {
        if i >= ranges.len() { break; }
        if let Some(sc) = score {
            let frames = ranges[i].end_idx.saturating_sub(ranges[i].start_idx) as u64;
            if frames > 0 {
                total_frames += frames;
                weighted_mean += sc.mean * frames as f64;
                weighted_p5 += sc.p5 * frames as f64;
            }
        }
    }
    if total_frames > 0 {
        (weighted_mean / total_frames as f64, weighted_p5 / total_frames as f64)
    } else {
        (0.0, 0.0)
    }
}

/// Run the pre-analysis: frame probe + scene detection + complexity + CRF assignment.
pub fn analyze(input: &str, log: &crate::ffmpeg::CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>) -> Result<ChunkAnalysis, String> {
    let mut frames = probe_frames(input, log, cancelled, registry);
    if frames.is_empty() {
        return Ok(ChunkAnalysis { n_frames: 0, duration: 0.0, scenes: vec![] });
    }
    let fd = frame_duration_from_frames(&frames);
    let total_dur = frames.last().unwrap().pts + fd;
    let mut boundaries = detect_scenes(&frames, fd);
    if boundaries.is_empty() && total_dur > SCDET_RETRY_DURATION_S {
        // Primary scdet found no cuts on a long video: retry once at half the threshold to catch
        // soft fades / low-contrast transitions that the default threshold misses.
        crate::ffmpeg::log_push(log, format!("[SCDET] 0 cuts on {:.1}s video (>{:.1}s): retrying scdet at half threshold ({:.1})", total_dur, SCDET_RETRY_DURATION_S, SCORE_THRESHOLD / 2.0));
        let (_ok, _stderr, _n) = run_scdet_pass(&mut frames, input, log, cancelled, registry, SCORE_THRESHOLD / 2.0);
        boundaries = detect_scenes_at(&frames, fd, SCORE_THRESHOLD / 2.0);
    }
    if boundaries.is_empty() && total_dur > SCDET_RETRY_DURATION_S {
        // Still no cuts after the retry: split into regular fixed-duration chunks rather than one monolithic pass.
        boundaries = fixed_interval_boundaries(&frames, FIXED_CHUNK_SECONDS);
        crate::ffmpeg::log_push(log, format!("[SCDET] still 0 cuts after low-threshold retry: splitting into {:.0}s fixed-duration chunks ({} internal boundaries)", FIXED_CHUNK_SECONDS, boundaries.len()));
    } else if boundaries.is_empty() {
        // Short video with no cuts: keep a single chunk (existing behavior).
        crate::ffmpeg::log_push(log, format!("[SCDET] 0 cuts on {:.1}s video (<={}s): using a single pass", total_dur, SCDET_RETRY_DURATION_S));
    }
    // Scene sizes come from the frame probe's pkt_size: ffprobe's per-frame
    // pkt_size is the real compressed packet size (the old "constant 424 B"
    // problem belonged to the lavfi `movie=` path, not this one), so the
    // separate packet-demux pass is no longer needed.
    let mut bounds = vec![0usize];
    for b in boundaries {
        if b <= *bounds.last().unwrap() || b >= frames.len() {
            continue;
        }
        bounds.push(b);
    }
    bounds.push(frames.len());

    let mut scenes: Vec<ChunkScene> = Vec::new();
    for w in bounds.windows(2) {
        let start = w[0];
        let end = w[1];
        if start == end {
            continue;
        }
        let count = end - start;
        let dur_s = (count as f64 * fd).max(0.0);
        let sz_sum: u64 = frames[start..end].iter().map(|f| f.size_bytes).sum();
        let density_bps = if dur_s > 0.0 {
            (sz_sum as f64 * 8.0) / dur_s
        } else {
            0.0
        };
        scenes.push(ChunkScene {
            start_idx: start,
            end_idx: end,
            complexity: 0.5,
            crf: recompute_crf(0.5, 28.0),
            start_s: frames[start].pts,
            end_s: if end < frames.len() { frames[end].pts } else { total_dur },
            duration_s: dur_s,
            size_bytes: sz_sum,
            bitrate_bps: density_bps,
        });
    }

    if !scenes.is_empty() {
        let s_i: Vec<f64> = scenes.iter().map(|s| {
            let c = s.end_idx - s.start_idx;
            if c == 0 { return 0.0; }
            let mut x = 0.0;
            for i in s.start_idx..s.end_idx { x += frames[i].si; }
            x / c as f64
        }).collect();
        let t_i: Vec<f64> = scenes.iter().map(|s| {
            let c = s.end_idx - s.start_idx;
            if c == 0 { return 0.0; }
            let mut x = 0.0;
            for i in s.start_idx..s.end_idx { x += frames[i].ti; }
            x / c as f64
        }).collect();
        let d_i: Vec<f64> = scenes.iter().map(|s| s.bitrate_bps).collect();
        let ns = normalize(&s_i);
        let nt = normalize(&t_i);
        let nd = normalize(&d_i);
        for (i, sc) in scenes.iter_mut().enumerate() {
            let comp = ((ns.get(i).copied().unwrap_or(0.5))
                + (nt.get(i).copied().unwrap_or(0.5))
                + (nd.get(i).copied().unwrap_or(0.5))) / 3.0;
            sc.complexity = comp;
        }
    }

    Ok(ChunkAnalysis { n_frames: frames.len(), duration: total_dur, scenes })
}

/// Map a per-frame noise metric (`(1 - SSIM_All) * 100`, higher = noisier) to an SVT-AV1
/// film-grain level, interpolating linearly within each calibration band.
pub fn estimate_svtav1_grain(noise_metric: f64) -> u32 {
    let m = noise_metric.max(0.0);
    let level = if m < 0.25 {
        0.0
    } else if m < 0.55 {
        4.0 + (m - 0.25) / 0.30 * 4.0
    } else if m < 1.10 {
        10.0 + (m - 0.55) / 0.55 * 8.0
    } else {
        (20.0 + (m - 1.10) / 9.9 * 15.0).min(35.0)
    };
    level.round() as u32
}

/// Estimate high-frequency spatial noise (photon/ISO grain) in a chunk by comparing each sampled
/// frame of its reference clip against a Gaussian-blurred copy via SSIM. Returns `(1 - SSIM_All) * 100`
/// at the 25th percentile (higher = noisier); 0.0 when nothing could be parsed. Extracts the
/// reference clip first so the probe decodes a short segment instead of the whole input file.
fn probe_ref_noise_luma_motion(input: &str, start_s: f64, frames: usize, ref_path: &Path, log: &crate::ffmpeg::CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, threads_per_worker: usize, lookback_s: f64) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    if fs::metadata(ref_path).map(|m| m.len()).unwrap_or(0) <= 1024 {
        extract_reference(input, start_s, frames, ref_path.to_path_buf(), log, cancelled, registry, threads_per_worker, lookback_s);
    }
    probe_clip_noise_luma_motion(ref_path, log)
}

/// Probe an existing reference clip in a single decode for three per-frame series: noise (SSIM
/// against a Gaussian-blurred copy), luma (`signalstats` YAVG) and inter-frame motion (YAVG of the
/// frame difference). Scratch files follow a priority order — RAM (`/dev/shm` on Linux), then the
/// job's working directory (NAS), then the folder the program was launched from; never the system
/// temp directory (project rule). The first root that accepts a writable scratch location wins.
/// Filtergraph values stay relative (no colon/backslash trap) and the clip is passed as a plain
/// argument, so any root works. Returns (luma samples, motion samples, noise samples); each series
/// is empty when its branch failed to produce parsable output.
fn probe_clip_noise_luma_motion(ref_path: &Path, log: &crate::ffmpeg::CmdLog) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let ff = embed::ffmpeg_path();
    let base = ref_path.file_name().map(|b| b.to_string_lossy().to_string()).unwrap_or_default();
    if base.is_empty() {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let noise_file = format!("{base}.noise.tmp");
    let luma_file = format!("{base}.luma.tmp");
    let motion_file = format!("{base}.motion.tmp");
    // Scratch priority: RAM -> job working directory (NAS) -> launch folder (never the system
    // temp, project rule). Shared roots (RAM, launch folder) get a per-job+clip subdirectory;
    // the working directory is already per-job and holds the clip, so files go next to it.
    let job = ref_path.parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "probe".to_string());
    let mut roots: Vec<(PathBuf, bool)> = Vec::new(); // (root, needs_subdir)
    if cfg!(target_os = "linux") && Path::new("/dev/shm").is_dir() {
        roots.push((PathBuf::from("/dev/shm"), true));
    }
    if let Some(p) = ref_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        roots.push((p.to_path_buf(), false));
    }
    if let Ok(launch) = std::env::current_dir() {
        roots.push((launch, true));
    }
    let mut cwd: Option<PathBuf> = None;
    let mut made_subdir = false;
    for (root, needs_sub) in roots {
        let dir = if needs_sub { root.join(format!("{job}-{base}")) } else { root.clone() };
        let ok = if needs_sub {
            fs::create_dir_all(&dir).is_ok() && {
                let t = dir.join(".wtest");
                let writable = fs::write(&t, b"x").is_ok();
                let _ = fs::remove_file(&t);
                writable
            }
        } else {
            dir.is_dir()
        };
        if ok { cwd = Some(dir); made_subdir = needs_sub; break; }
    }
    let Some(cwd) = cwd else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let _ = fs::remove_file(cwd.join(&noise_file));
    let _ = fs::remove_file(cwd.join(&luma_file));
    let _ = fs::remove_file(cwd.join(&motion_file));
    let fc = format!("[0:v]select='not(mod(n,3))',setpts=PTS-STARTPTS,split=3[n0][l0][m0];[n0]split=2[na][nb];[nb]gblur=sigma=1.2[nbl];[na][nbl]ssim=stats_file={noise_file},nullsink;[l0]signalstats,metadata=print:key=lavfi.signalstats.YAVG:file={luma_file};[m0]tblend=all_mode=difference,signalstats,metadata=print:key=lavfi.signalstats.YAVG:file={motion_file},nullsink");
    let args: Vec<String> = vec![
        ff.to_string_lossy().to_string(),
        "-hide_banner".into(),
        "-loglevel".into(), "error".into(),
        "-i".into(), ref_path.to_string_lossy().to_string(),
        "-filter_complex".into(), fc,
        "-f".into(), "null".into(), "-".into(),
    ];
    crate::ffmpeg::set_proc_label(format!("probing {base} (luma, motion, noise)"));
    let (ok, _, _) = crate::ffmpeg::run_cmd_cancelled(&args, log, None, None, Some(&cwd));
    let read_series = |name: &str, f: fn(&str) -> Vec<f64>| -> Vec<f64> {
        let path = cwd.join(name);
        match fs::read_to_string(&path) {
            Ok(text) => { let _ = fs::remove_file(&path); f(&text) }
            Err(_) => Vec::new(),
        }
    };
    let noise = read_series(&noise_file, parse_ssim_noise_metrics);
    let luma = read_series(&luma_file, parse_signalstats_yavg);
    let motion = read_series(&motion_file, parse_signalstats_yavg);
    if made_subdir {
        let _ = fs::remove_dir(&cwd);
    }
    if !ok {
        crate::ffmpeg::log_push(log, format!("[PROBE] noise/luma/motion probe on {base} exited abnormally"));
    }
    (luma, motion, noise)
}

/// Parse ffmpeg's per-frame SSIM stats output. For every line containing `All:<score>`, returns the
/// noise metric `(1 - score) * 100` (higher = noisier).
fn parse_ssim_noise_metrics(text: &str) -> Vec<f64> {
    let mut out = Vec::new();
    for line in text.lines() {
        let up = line.to_uppercase();
        if let Some(pos) = up.find("ALL:")
            && let Some(v) = parse_leading_number(&line[pos + 4..]) {
                out.push((1.0 - v).clamp(0.0, 1.0) * 100.0);
            }
    }
    out
}


/// Parse `lavfi.signalstats.YAVG=<v>` lines produced by `metadata=print`.
fn parse_signalstats_yavg(text: &str) -> Vec<f64> {
    const KEY: &str = "lavfi.signalstats.YAVG=";
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(pos) = line.find(KEY)
            && let Some(v) = parse_leading_number(&line[pos + KEY.len()..]) {
                out.push(v);
            }
    }
    out
}

/// Aggregate per-frame luma samples into (mean luma 0..255, fraction of frames under the dark
/// threshold 48) plus the mean inter-frame motion energy. Empty input yields zeros.
fn aggregate_luma_stats(yavg: &[f64], motion: &[f64]) -> (f64, f64, f64) {
    let mean = |v: &[f64]| if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 };
    let dark_frac = if yavg.is_empty() {
        0.0
    } else {
        yavg.iter().filter(|v| **v < 48.0).count() as f64 / yavg.len() as f64
    };
    (mean(yavg), dark_frac, mean(motion))
}

/// Warm-start CRF offset (negative = start closer to lossless) for dark chunks: shadows amplify
/// banding and noise, so the closed loop needs more quality headroom up front and burns fewer
/// retries. Pure logic so it is unit-testable without ffmpeg.
fn darkness_offset(luma_avg: f64, dark_frac: f64) -> f64 {
    if dark_frac >= 0.8 || luma_avg < 25.0 {
        -4.0
    } else if dark_frac >= 0.5 || luma_avg < 40.0 {
        -2.0
    } else {
        0.0
    }
}

/// Parse the leading decimal number of a string, e.g. `"0.967866 (14.93)"` -> `Some(0.967866)`.
fn parse_leading_number(s: &str) -> Option<f64> {
    let digits: String = s.trim_start().chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    digits.parse::<f64>().ok()
}

/// Return the 25th percentile of a slice of values (0.0 for an empty slice).
fn percentile_25(vals: &[f64]) -> f64 {
    if vals.is_empty() { return 0.0; }
    let mut v = vals.to_vec();
    v.sort_by(f64::total_cmp);
    let p = ((v.len() - 1) as f64 * 0.25) as usize;
    v[p.min(v.len() - 1)]
}

/// Encode an explicit list of ChunkRanges in parallel with per-chunk verification and closed-loop
/// retry, then join via concat demuxer and remux with the source's non-video streams into `output`.
    pub fn run_chunked(input: &str, output: &str, encoder: &str, ranges: &[ChunkRange], analysis: &ChunkAnalysis, target_quality: f64, source_avg_kbps: f64, min_bitrate_fraction: f64, film_grain_mode: FilmGrainMode, ten_bit: bool, hdr: &crate::ffmpeg::HdrMetadata, backend: MetricBackend, vmaf_model: Option<&str>, log: &crate::ffmpeg::CmdLog, progress: Arc<std::sync::Mutex<crate::ffmpeg::LiveProgress>>, workers: usize, _preset_idx: usize, cancelled: Option<&AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, preset_args: &[String], lookback_s: f64, audio_codec: &str, audio_bitrate: u32, stereo: &crate::stereo3d::Detection, audio_src: &str, bd_root: Option<&std::path::Path>, tracks: Option<&crate::tracks::ResolvedTracks>) -> ChunkRunResult {
    let wd_owner = new_workdir(output, log);
    let wd = wd_owner.path.clone();
    let n = ranges.len();
    if n == 0 {
        return ChunkRunResult::default();
    }
    // Pre-pass: set the baseline film-grain level on each range. Fixed mode applies the user's level
    // directly. Auto mode defers per-chunk noise measurement to the workers (on the short reference
    // clip) so it runs in parallel with encoding instead of up-front over the whole input file.
    let mut ranges_owned: Vec<ChunkRange> = ranges.to_vec();
    if film_grain_mode.is_on() {
        match film_grain_mode {
            FilmGrainMode::Auto => {
                crate::ffmpeg::log_push(log, "[SETUP] film-grain auto — measuring noise per chunk".into());
            }
            FilmGrainMode::Fixed(level) => {
                for r in ranges_owned.iter_mut() {
                    r.grain_level = level;
                }
                crate::ffmpeg::log_push(log, format!("[SETUP] film-grain fixed level={level}"));
            }
            FilmGrainMode::Off => {}
        }
    }
    // Job-state fingerprint: validate cached chunks against encoding parameters + input identity
    // before resuming; clear the stale cache when anything changed and write state.json atomically.
    // Score comparisons happen in the metric's own unit (dB for XPSNR).
    let thr = crate::quality::metric_threshold(backend, target_quality);
    let unit = if matches!(backend, MetricBackend::Xpsnr) { "dB" } else { "pts" };
    let mut current_state = current_job_state(input, encoder, preset_args, target_quality, min_bitrate_fraction, film_grain_mode, ten_bit);
    // Persist the scene plan with the job state so a resumed run can skip the frame
    // probe and scene detection (see the resume check in the engine).
    current_state.n_frames = analysis.n_frames;
    current_state.duration_s = analysis.duration;
    current_state.scenes = analysis.scenes.clone();
    let state_path = wd.join("state.json");
    // Resume only when the input/encoder/quality fingerprint matches. Parse the persisted ledger so
    // we can trust its completed_chunks (a richer ledger never invalidates an otherwise-matching job).
    let loaded = fs::read_to_string(&state_path)
        .ok()
        .and_then(|s| serde_json::from_str::<JobState>(&s).ok());
    let matched = loaded.as_ref().is_some_and(|l| l.matches_job_params(&current_state));
    if matched {
        if let Some(loaded) = loaded {
            crate::ffmpeg::log_push(log, "[RESUME] state.json matches — keeping cached chunks".into());
            // Import the verified-chunk ledger from the previous run so this resume can skip both
            // reference extraction and verification for those chunks (zero recompute).
            current_state.completed_chunks.extend(loaded.completed_chunks);
            clean_orphan_files(&wd, true);
        }
    } else {
        crate::ffmpeg::log_push(log, "[RESUME] Parameters changed or state missing — clearing stale cache".into());
        if let Ok(entries) = fs::read_dir(&wd) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("chunk_") || name.starts_with("ref_") || name.ends_with(".tmp.mp4") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        JobState::save(&wd, &current_state, Some(log));
    }
    // Shared, mutable job-state ledger (completed_chunks) that the workers update as they verify
    // chunks, so resume is instant. An Arc lets every worker read + write the same copy.
    let job_state = Arc::new(Mutex::new(current_state));
    // LPT (longest-processing-time) scheduling: process the longest scene first so the slowest
    // chunk does not straddle the tail of the batch. Workers claim a position and map it back to
    // the chronological chunk index so concat/resume ordering stays 0..n.
    let mut schedule: Vec<usize> = (0..n).collect();
    schedule.sort_by(|&a, &b| {
        ranges_owned[b].duration_s.total_cmp(&ranges_owned[a].duration_s)
            .then_with(|| a.cmp(&b))
    });
    // Per-chunk bitrate floor: never compress below this fraction of source average bitrate.
    let min_kbps = if source_avg_kbps > 0.0 && min_bitrate_fraction > 0.0 { source_avg_kbps * min_bitrate_fraction } else { 0.0 };
    crate::ffmpeg::log_push(log, format!("[SETUP] source_avg_kbps={source_avg_kbps:.0}k min_bitrate_floor({MIN_BITRATE_FRACTION})={min_kbps:.0}k"));
    let avail = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let cpu_workers = if workers > 0 {
        workers.clamp(1, 32).min(avail.max(1))
    } else {
        worker_count(encoder)
    }.max(1);
    // The worker pool is NOT capped by memory any more: WORKER_GIB (3 GiB per worker)
    // proved over-conservative — on an 8 GB VM it shrank the pool from 3 to 2 workers
    // while the encode phase used well under that. The job-level [MEM] sampler that
    // collected RAM/swap in the validation build (engine.rs, Linux) is removed for the
    // release; the decision can be re-taken from log data if a machine needs it.
    let threads = cpu_workers.max(1);
    // Per-worker thread budget: never oversubscribe physical cores across the parallel workers.
    let phys_cores = physical_core_count();
    let threads_per_worker = (phys_cores / threads).clamp(1, 8);
    let vmaf_threads = threads_per_worker.clamp(1, 8);
    crate::ffmpeg::log_push(log, format!("[SETUP] phys_cores={phys_cores} workers={threads} threads_per_worker={threads_per_worker} vmaf_threads={vmaf_threads}"));
    // Persist the setup lines now: the reference pre-extraction below can log thousands of lines
    // (one set per reference clip), which would overflow the 500-entry in-memory buffer and drop
    // these early lines before the first per-chunk flush.
    if SAVE_JOB_LOG.load(Ordering::Relaxed) {
        crate::ffmpeg::save_job_log(log, output);
    }
    // Initialize live progress before the reference pre-extraction so the UI shows the extraction
    // phase (done/total) while the lossless reference clips are being extracted.
    {
        let mut p = progress.lock().unwrap();
        p.set_total(n);
        p.completed = 0;
        p.total_retries = 0;
        p.current_phase = "Extracting references".into();
        p.start();
    }
    // Single-pass pre-extraction of every pending chunk's lossless reference clip so the per-chunk
    // encodes decode short segments instead of re-decoding the whole source (O(N^2) full decodes).
    let ref_extracted = pre_extract_references(input, &ranges_owned, &wd, &job_state, log, output, cancelled, registry, threads_per_worker, lookback_s, progress.clone());
    crate::ffmpeg::log_push(log, format!("[SETUP] pre-extracted {ref_extracted}/{n} lossless reference clips"));
    // Reset the progress bar for the encoding phase: the extraction phase counted its own
    // completed chunks and each chunk will be advanced again during encoding.
    {
        let mut p = progress.lock().unwrap();
        p.completed = 0;
        p.current_phase = "Encoding & checking scenes".into();
    }
    let final_paths = Arc::new(Mutex::new(vec![None as Option<PathBuf>; n]));
    let scores = Arc::new(Mutex::new(vec![None as Option<crate::quality::ChunkScore>; n]));
    let chunk_outcomes = Arc::new(Mutex::new(vec![None as Option<ChunkOutcome>; n]));
    let claimed = Arc::new(Mutex::new(0usize));
    // Shared history of recent winning CRFs, used to warm-start later chunks near the
    // recently-observed effective compression level.
    let crf_history = Arc::new(CrfHistory::new());
    thread::scope(|s| {
        for _t in 0..threads {
            s.spawn(|| {
                loop {
                    let pos = {
                        let mut c = claimed.lock().unwrap();
                        *c += 1;
                        *c - 1
                    };
                    if pos >= n {
                        break;
                    }
                    // Stop starting new chunks once cancelled.
                    if let Some(c) = cancelled && c.load(Ordering::Relaxed) { break; }
                    // In-job disk monitor: the work dir keeps growing with references and chunk
                    // files, so pause before starting a new chunk while the output filesystem is
                    // low on space instead of letting ffmpeg fail with "No space left on device".
                    crate::disk::wait_for_space_if_low(std::path::Path::new(output), log, cancelled);
                    let idx = schedule[pos];
                    let r = &ranges_owned[idx];
                    // Reference segment (exact same trim+setpts filter as the encoded chunk).
                    let ref_path = wd.join(format!("ref_{idx}.mp4"));
                    // Canonical chunk path used for checkpoint/resume across runs.
                    let canonical = wd.join(format!("chunk_{idx}.mp4"));
                    let mut best_score: Option<crate::quality::ChunkScore> = None;
                    let mut best_enc: Option<PathBuf> = None;
                    let mut did_accept = false;
                    let mut probes_run = 0u8;
                    let mut probe_promoted = false;
                    let mut marginal_discarded = false;
                    let mut marginal_saved_bytes = 0u64;
                    let mut attempts = 0usize;
                    let mut retry_reasons: Vec<String> = Vec::new();
                    let mut cur_crf = r.crf as f64;
                    // CRF of the attempt that produced the current best result — persisted with the
                    // chunk so state.json and the report never carry a CRF from a later, discarded retry.
                    let mut best_crf = cur_crf;
                    // Set when Cancel is observed mid-attempt; drives partial-file cleanup + worker exit.
                    let mut cancelled_mid = false;
                    // Path of the most recent attempt file created in this chunk (for cancel-time cleanup).
                    let mut last_enc: Option<PathBuf> = None;
                    // Set once this chunk's reference has been re-extracted with exact seek (fallback path).
                    let mut ref_exact_seek_done = false;
                    // All attempt measurements of this chunk (attempt#, score, bytes, crf, path),
                    // for the generalized marginal-gain discard rule.
                    let mut attempt_history: Vec<(usize, crate::quality::ChunkScore, f64, f64, PathBuf)> = Vec::new();
                    // Probe measurement carried out of the verify block, for the below-gate log line.
                    let mut probe_score_out: Option<crate::quality::ChunkScore> = None;
                    let mut probe_kbps_out: f64 = 0.0;

                    // Checkpoint/resume: reuse a chunk completed by a previous run instead of
                    // re-encoding it. A chunk recorded in state.json is trusted outright (zero
                    // recompute: no reference extraction, no VMAF/SSIM); an unrecorded on-disk chunk
                    // is verified once against the reference, then recorded for next time.
                    let expected_frames = r.end_idx.saturating_sub(r.start_idx);
                    if let Some(record) = job_state.lock().unwrap().completed_chunks.get(&idx) {
                        if let Ok(m) = fs::metadata(&canonical) {
                            if m.len() > 1024 && m.len() == record.file_size && record.frames == expected_frames {
                                if record.mean_score > 0.0 {
                                    best_enc = Some(canonical.clone());
                                    best_crf = record.crf;
                                    did_accept = true;
                                    best_score = Some(crate::quality::ChunkScore { mean: record.mean_score, p5: record.p5_score });
                                    progress.lock().unwrap().set_last_score(record.mean_score);
                                    crf_history.record(record.crf);
                                    crate::ffmpeg::log_push(log, chunk_line!(idx, "instant resume from state.json ({} bytes, {} frames, mean={:.2}, p5={:.2})", m.len(), expected_frames, record.mean_score, record.p5_score));
                                } else {
                                    // Legacy entry with no measured score (e.g. old grain-bypass chunks): don't trust it — leave best_enc unset so the cached-chunk path below re-verifies on disk and re-persists real mean/p5.
                                    crate::ffmpeg::log_push(log, chunk_line!(idx, "legacy state.json entry (mean={:.2}, p5={:.2}) — re-verifying cached chunk", record.mean_score, record.p5_score));
                                }
                            } else {
                                crate::ffmpeg::log_push(log, chunk_line!(idx, "state.json entry does not match on-disk file (size {} vs {}) — re-verifying", m.len(), record.file_size));
                            }
                        } else {
                            crate::ffmpeg::log_push(log, chunk_line!(idx, "state.json entry present but canonical missing — re-encoding"));
                        }
                    }
                    // Probe results shared between the grain decision below and the warm-start
                    // offset further down: the auto-grain path measures noise + luma + motion in
                    // one decode, and the warm-start reuses that decode instead of re-measuring.
                    let mut probe_cache: Option<(Vec<f64>, Vec<f64>)> = None;
                    // Single merged log line for the probe/warm-start decision (one ffmpeg
                    // decode feeds all of it): collected here, emitted once below.
                    let mut warm_log: Vec<String> = Vec::new();
                    // Determine this chunk's film-grain level. Auto mode measures high-frequency noise on
                    // the reference clip and calibrates a level; Fixed uses the user's value; Off stays 0.
                    let grain: u32 = match &film_grain_mode {
                        FilmGrainMode::Fixed(level) => *level,
                        FilmGrainMode::Off => 0,
                        FilmGrainMode::Auto => {
                            // Reuse the level persisted for this chunk when its on-disk file still matches
                            // (instant resume / unchanged cache); otherwise probe the reference clip.
                            let reuse = match (job_state.lock().unwrap().completed_chunks.get(&idx), fs::metadata(&canonical)) {
                                (Some(rec), Ok(m)) if m.len() == rec.file_size && rec.frames == expected_frames => Some(rec.grain_level),
                                _ => None,
                            };
                            match reuse {
                                Some(level) => level,
                                None => {
                                    let (luma, motion, noise_series) = probe_ref_noise_luma_motion(input, r.start_s, r.end_idx.saturating_sub(r.start_idx), &ref_path, log, cancelled, registry, threads_per_worker, lookback_s);
                                    probe_cache = Some((luma, motion));
                                    let noise = percentile_25(&noise_series);
                                    let level = estimate_svtav1_grain(noise);
                                    warm_log.push(format!("grain={} (noise={noise:.3})", grain_str(level)));
                                    level
                                }
                            }
                        }
                    };
                    // Synthesized grain that never pixel-matches the master can keep failing the
                    // perceptual floor even at the CRF floor; `grain_eff` halves then drops the
                    // grain on deep retries so the chunk converges instead of burning the whole
                    // budget. The effective level is what gets recorded and reported.
                    let mut grain_eff = grain;
                    if best_enc.is_none() {
                        // Frame-count integrity: only reuse the cached chunk when its decoded
                        // frame/packet count exactly matches the expected scene length.
                        if let Ok(m) = fs::metadata(&canonical)
                            && m.len() > 1024 {
                                match probe_chunk_frame_count(&canonical, log) {
                                    Some(actual) if expected_frames > 0 && actual == expected_frames => {
                                        best_enc = Some(canonical.clone());
                                        best_crf = r.crf as f64;
                                        did_accept = true;
                                        crate::ffmpeg::log_push(log, chunk_line!(idx, "Resuming from cached chunk ({} bytes, {} frames)", m.len(), expected_frames));
                                        let have_ref = fs::metadata(&ref_path).map(|m| m.len()).unwrap_or(0) > 1024
                                            || extract_reference(input, r.start_s, r.end_idx.saturating_sub(r.start_idx), ref_path.clone(), log, cancelled, registry, threads_per_worker, lookback_s);
                                        if have_ref {
                                            match crate::quality::verify_chunk(&canonical.to_string_lossy(), &ref_path.to_string_lossy(), backend, ten_bit, log, cancelled, registry, &wd, vmaf_threads, vmaf_model, &hdr.vmaf_color_flags()) {
                                                Ok(sc) => {
                                                    let m = sc.mean;
                                                    let p = sc.p5;
                                                    best_score = Some(sc);
                                                    progress.lock().unwrap().set_last_score(m);
                                                    crate::ffmpeg::log_push(log, chunk_line!(idx, "cached chunk verified mean={:.2} p5={:.2}", m, p));
                                                }
                                                Err(e) => crate::ffmpeg::log_push(log, chunk_line!(idx, "cached chunk verify failed ({e}) — keeping cached result")),
                                            }
                                        }
                                        // Record the verified chunk so the next run resumes instantly.
                                        if let Ok(mm) = fs::metadata(&canonical) {
                                            let mean = best_score.as_ref().map(|s| s.mean).unwrap_or(0.0);
                                            let p5 = best_score.as_ref().map(|s| s.p5).unwrap_or(0.0);
                                            record_chunk(&job_state, &wd, idx, mm.len(), expected_frames, mean, p5, r.crf as f64, grain, log);
                                        }
                                        crf_history.record(r.crf as f64);
                                        if !warm_log.is_empty() {
                                            crate::ffmpeg::log_push(log, chunk_line!(idx, "{}", warm_log.join(" | ")));
                                        }
                                    }
                                    other => {
                                        let actual = other.unwrap_or(0);
                                        let _ = fs::remove_file(&canonical);
                                        crate::ffmpeg::log_push(log, chunk_line!(idx, "Cached chunk corrupt/incomplete (got {actual}/{expected_frames} frames) — re-encoding"));
                                    }
                                }
                            }
                    }

                    let will_encode = best_enc.is_none();
                    if best_enc.is_none() {
                        // Reference segment must exist before the first verification.
                        let _have_ref = fs::metadata(&ref_path).map(|m| m.len()).unwrap_or(0) > 1024 || extract_reference(input, r.start_s, r.end_idx.saturating_sub(r.start_idx), ref_path.clone(), log, cancelled, registry, threads_per_worker, lookback_s);
                        // Fallback: if the fast two-stage seek produced an empty or truncated
                        // reference (frame count != the chunk's range, e.g. killed mid-extraction
                        // by Cancel), re-extract it with exact frame-accurate decoding so the
                        // encode starts from a correctly-aligned reference.
                        let expected_ref_frames = r.end_idx.saturating_sub(r.start_idx);
                        let ref_frames = probe_chunk_frame_count(&ref_path, log).unwrap_or(0);
                        if ref_frames != expected_ref_frames {
                            if extract_reference_exact_seek(input, r.start_s, expected_ref_frames, ref_path.clone(), log, cancelled, registry, threads_per_worker) {
                                crate::ffmpeg::log_push(log, chunk_line!(idx, "reference misaligned/truncated ({ref_frames}/{expected_ref_frames} frames) -> re-extracting ref with exact seek"));
                            }
                            ref_exact_seek_done = true;
                        }
                        // Darkness / motion probe on the reference clip (already extracted):
                        // shadows and heavy inter-frame motion are the content classes the base
                        // CRF under-provisions, so measure them here and start the closed loop
                        // closer to lossless when the chunk is dark. Reuse the single decode the
                        // auto-grain path already ran when possible, otherwise measure luma + motion
                        // in one decode; skipped for chunks reused from cache.
                        let (yavg_samples, motion_samples) = match probe_cache.take() {
                            Some(v) => v,
                            None => {
                                let (l, m, _) = probe_clip_noise_luma_motion(&ref_path, log);
                                (l, m)
                            }
                        };
                        let (luma_avg, dark_frac, motion_avg) = aggregate_luma_stats(&yavg_samples, &motion_samples);
                        let dark_off = darkness_offset(luma_avg, dark_frac);
                        if dark_off != 0.0 {
                            warm_log.push(format!("luma={luma_avg:.1} dark={:.0}% motion={motion_avg:.2} off={dark_off:+.0}", dark_frac * 100.0));
                        }
                        // Warm-start the initial CRF from the rolling mean of recent winning CRFs, blended
                        // with this chunk's relative scene-complexity offset vs. the base CRF.
                        let base_crf = quality_to_crf(target_quality) as f64;
                        let tol = warm_tolerance(thr);
                        if crf_history.len() >= 2
                            && let Some(rolling_avg) = crf_history.rolling_mean() {
                                let warm_crf = warm_start_crf(rolling_avg, r.crf, base_crf);
                                warm_log.push(format!("warm-start crf={warm_crf:.1} (base={base_crf:.1}, rolling_avg={rolling_avg:.1})"));
                                cur_crf = warm_crf;
                            }
                        // High-grain warm-start: start grained chunks closer to lossless so the
                        // closed loop burns fewer retries on noisy scenes. The offset is normalised
                        // against the active model's default target and clamped to the source's
                        // deep-sweep floor (grain_warm_start_offset / source_deep_floor).
                        let model_default = if vmaf_model.map(|m| m.contains("2160")).unwrap_or(false) { 101.0 } else { 91.0 };
                        // Gate-form offset (user base for the knob experiments, 2026-12-19):
                        // the grain+dark SUM is applied only while the history is in warm-up
                        // (total() < 10); afterwards the rolling average already carries the
                        // grained and dark winners and re-subtracting the offsets double-counts
                        // (one collapse: CRF 20-22 where 26-27 was enough). No clamp is
                        // needed here: with the gate the sum never stacks on a converged average.
                        let grain_off = grain_warm_start_offset(grain, target_quality, model_default);
                        let warm = crf_history.total() < 10;
                        let pre_warm_crf = cur_crf;
                        let off = if warm { grain_off + dark_off.abs() } else { 0.0 };
                        cur_crf = apply_warm_start_crf(cur_crf, off, 0.0, source_deep_floor());
                        if cur_crf != pre_warm_crf {
                            crate::ffmpeg::log_push(log, chunk_line!(idx, "warm-start crf={pre_warm_crf:.1} -> {cur_crf:.1} (grain={}, dark={dark_off}, target={target_quality:.0})", grain_str(grain)));
                        }
                        if !warm_log.is_empty() {
                            crate::ffmpeg::log_push(log, chunk_line!(idx, "{}", warm_log.join(" | ")));
                        }
                        
                         for a in 0..=MAX_RETRIES {
                            // Cancel check at the top of every retry iteration.
                            if let Some(c) = cancelled && c.load(Ordering::Relaxed) { cancelled_mid = true; break; }
                          progress.lock().unwrap().set_current_attempt(a as u32 + 1);
                         let enc_path = wd.join(format!("chunk_{idx}_{a}.mp4"));
                            last_enc = Some(enc_path.clone());
                          // Encode from the pre-extracted lossless reference: no re-trim and no full-source decode.
                          attempts += 1;
                          // Grain fallback on deep retries: after four failed attempts halve a high
                          // grain level, after eight drop it entirely, so a chunk whose synthesized
                          // grain never matches the master can still converge.
                          if grain >= 12 && a == 4 && grain_eff > 6 {
                              grain_eff = grain / 2;
                              crate::ffmpeg::log_push(log, chunk_line!(idx, "persistent failures at grain={} -> grain={} for the remaining attempts", grain_str(grain), grain_str(grain_eff)));
                          }
                          if grain >= 12 && a == 8 && grain_eff > 0 {
                              grain_eff = 0;
                              crate::ffmpeg::log_push(log, chunk_line!(idx, "still failing -> grain disabled for the remaining attempts"));
                          }
                           let ok = encode_one(&ref_path.to_string_lossy(), encoder, cur_crf as u32, enc_path.clone(), log, cancelled, registry, ten_bit, hdr, preset_args, threads_per_worker, grain_eff, film_grain_mode.is_on());
                                // (attempt progress is recorded via log_push/log_retry below)
                            // Cancel check right after encoding.
                            if let Some(c) = cancelled && c.load(Ordering::Relaxed) { cancelled_mid = true; break; }
                        if !ok {
                            break;
                        }
                        
                          match crate::quality::verify_chunk(&enc_path.to_string_lossy(), &ref_path.to_string_lossy(), backend, ten_bit, log, cancelled, registry, &wd, vmaf_threads, vmaf_model, &hdr.vmaf_color_flags()) {
Ok(sc) => {
    let m = sc.mean;
    let p = sc.p5;
    progress.lock().unwrap().set_last_score(m);
    // Measure this chunk's real output bitrate against the per-second floor (fraction of source avg).
    let dur = r.duration_s.max(0.001);
    let bytes = fs::metadata(&enc_path).map(|mm| mm.len()).unwrap_or(0);
    let kbps = (bytes as f64 * 8.0) / (dur * 1000.0);
    let met_bits = min_kbps <= 0.0 || kbps >= min_kbps;
    // First-attempt early-exit: accept when the mean is within the adaptive tolerance and the worst-case
    // percentile + bitrate floor are still protected. Retries use the strict acceptance rule.
    // Fallback: the fast two-stage seek can misalign the reference on a container with a
    // keyframe/PTS discontinuity, producing an abnormally low initial quality score. Re-extract
    // this chunk's reference with exact frame-accurate decoding and retry the chunk encode.
    if !ref_exact_seek_done && should_reextract_reference(m, p) {
        ref_exact_seek_done = true;
        if extract_reference_exact_seek(input, r.start_s, r.end_idx.saturating_sub(r.start_idx), ref_path.clone(), log, cancelled, registry, threads_per_worker) {
            crate::ffmpeg::log_push(log, chunk_line!(idx, "low {backend} score ({m:.2}) suspected PTS misalignment -> re-extracting ref with exact seek"));
        }
        continue;
    }
    attempt_history.push((a, sc.clone(), bytes as f64, cur_crf, enc_path.clone()));
                        let accepted = would_accept(m, p, met_bits, a, thr, tol, grain_eff, r.duration_s);
    // (per-attempt mean/p5/bits/accept decision is recorded via log_success/log_retry below)
    if accepted {
        // Gate-extension of the marginal-gain discard rule (2026-12-21, generalized):
        // even when the current attempt passes the gate, drop it in favour of the
        // SMALLEST earlier attempt that still makes the upgrade marginal (same DISCARD
        // thresholds); the chunk then settles sub-gate.
        let mut marginal = false;
        if a >= 1 && attempt_history.len() >= 2 {
            let ls = attempt_history.last().unwrap();
            // Mean guard (2026-12-24, simulated on 40 episode logs): prefer an earlier
            // attempt whose mean already cleared the target and that is cheaper than the
            // rejected one while staying within DISCARD_MAX_P5_GAIN p5; only fall back to
            // the plain marginality test when no such attempt exists.
            let mut keep: Option<&(usize, crate::quality::ChunkScore, f64, f64, PathBuf)> = None;
            for h in &attempt_history[..attempt_history.len() - 1] {
                let guarded = h.1.mean >= thr && h.2 < ls.2 && ls.1.p5 - h.1.p5 <= DISCARD_MAX_P5_GAIN;
                if guarded && keep.map_or(true, |k| h.2 < k.2) {
                    keep = Some(h);
                }
            }
            if keep.is_none() {
                for h in &attempt_history[..attempt_history.len() - 1] {
                    let ok = ls.1.p5 - h.1.p5 <= DISCARD_MAX_P5_GAIN && ls.2 >= DISCARD_MIN_SIZE_RATIO * h.2;
                    if ok && keep.map_or(true, |k| h.2 < k.2) {
                        keep = Some(h);
                    }
                }
            }
            if let Some(k) = keep {
                marginal = true;
                marginal_discarded = true;
                marginal_saved_bytes = (ls.2 - k.2).max(0.0) as u64;
                let pct = (ls.2 / k.2 - 1.0) * 100.0;
                crate::ffmpeg::log_retry(log, chunk_line!(idx, "marginal attempt bought +{:.1} p5 for +{pct:.0}% bytes -> keeping attempt {} (sub-gate, mean={:.2} p5={:.2})", ls.1.p5 - k.1.p5, k.0, k.1.mean, k.1.p5));
                best_score = Some(k.1.clone());
                best_enc = Some(k.4.clone());
                best_crf = k.3;
            }
        }
        if !marginal {
            best_score = Some(sc.clone());
            best_enc = Some(enc_path.clone());
            best_crf = cur_crf;
        }
        did_accept = true;
        let mut rec_crf = if marginal {
            crf_to_record(best_crf, base_crf, false, best_score.as_ref().map(|s| s.mean).unwrap_or(m), thr)
        } else {
            crf_to_record(cur_crf, base_crf, a == 0, m, thr)
        };
        // Log coherence: when the first attempt overshoots into the upward-probe window
        // (the closed loop only ever moves down, so a chunk accepted at mean target+3.5
        // keeps bytes it does not need), the green ACCEPTED line waits for the probe
        // verdict: one green line per chunk, always the one that closes it. The probe is
        // kept only if it still clears the gate; otherwise attempt 0 (already on disk)
        // stands and gets the green line.
        // Fragment-length chunks (sub-1.5 s dissolves/cuts) spend more on the
        // probe encode+measure than they save in bytes: no upward probe for them.
        // The threshold stays low because scene-cut content is all ~2 s chunks
        // (one episode): at 3 s the guard silently disabled the probe everywhere.
        let probe_plan = if a == 0 && r.duration_s >= 1.5 && kbps >= 4000.0 { compute_upward_probe_crf(cur_crf, m, p, thr) } else { None };
        if let Some((probe_crf, probe_step)) = probe_plan {
            probes_run = 1;
            crate::ffmpeg::log_retry(log, chunk_line!(idx, "attempt 0 crf={cur_crf:.0} mean={m:.2} p5={p:.2} bits={kbps:.0}k -> overshoot (+{:.2}), probing upward crf={probe_crf:.0} (+{probe_step})", m - thr));
            let probe_path = wd.join(format!("chunk_{idx}_up.mp4"));
            let probe_ok = encode_one(&ref_path.to_string_lossy(), encoder, probe_crf as u32, probe_path.clone(), log, cancelled, registry, ten_bit, hdr, preset_args, threads_per_worker, grain_eff, film_grain_mode.is_on());
            let mut keep_probe = false;
            let mut probe_measured = false;
            if probe_ok {
                if let Ok(probe_sc) = crate::quality::verify_chunk(&probe_path.to_string_lossy(), &ref_path.to_string_lossy(), backend, ten_bit, log, cancelled, registry, &wd, vmaf_threads, vmaf_model, &hdr.vmaf_color_flags()) {
                    probe_measured = true;
                    let probe_dur = r.duration_s.max(0.001);
                    let probe_bytes = fs::metadata(&probe_path).map(|mm| mm.len()).unwrap_or(0);
                    let probe_kbps = (probe_bytes as f64 * 8.0) / (probe_dur * 1000.0);
                    let probe_met = min_kbps <= 0.0 || probe_kbps >= min_kbps;
                    probe_score_out = Some(probe_sc.clone());
                    probe_kbps_out = probe_kbps;
                    if would_accept(probe_sc.mean, probe_sc.p5, probe_met, 1, thr, tol, grain_eff, r.duration_s) {
                        crate::ffmpeg::log_success(log, chunk_line!(idx, "upward probe crf={probe_crf:.0} mean={:.2} p5={:.2} bits={probe_kbps:.0}k ACCEPTED — lighter, replaces attempt 0 (mean={m:.2})", probe_sc.mean, probe_sc.p5));
                        best_score = Some(probe_sc);
                        best_enc = Some(probe_path.clone());
                        best_crf = probe_crf;
                        keep_probe = true;
                    }
                }
            }
            if keep_probe {
                rec_crf = probe_crf;
                probe_promoted = true;
            } else {
                let _ = fs::remove_file(&probe_path);
                if probe_measured {
                    crate::ffmpeg::log_retry(log, chunk_line!(idx, "upward probe crf={probe_crf:.0} below gate (mean={:.2} p5={:.2} bits={:.0}k) -> keeping attempt 0",
                    probe_score_out.as_ref().map(|s| s.mean).unwrap_or(0.0),
                    probe_score_out.as_ref().map(|s| s.p5).unwrap_or(0.0),
                    probe_kbps_out));
                } else {
                    crate::ffmpeg::log_retry(log, chunk_line!(idx, "upward probe crf={probe_crf:.0} failed to encode -> keeping attempt 0"));
                }
                crate::ffmpeg::log_success(log, chunk_line!(idx, "attempt 0 crf={cur_crf:.0} mean={m:.2} p5={p:.2} bits={kbps:.0}k ACCEPTED (within -{tol:.2} mean / -0.20 p5 tolerance)"));
            }
        } else if a == 0 {
            crate::ffmpeg::log_success(log, chunk_line!(idx, "attempt 0 crf={cur_crf:.0} mean={m:.2} p5={p:.2} bits={kbps:.0}k ACCEPTED (within -{tol:.2} mean / -0.20 p5 tolerance)"));
        } else if !marginal {
            crate::ffmpeg::log_success(log, chunk_line!(idx, "attempt {a} crf={cur_crf:.0} mean={m:.2} p5={p:.2} bits={kbps:.0}k ACCEPTED"));
        }
        // Record the winning CRF into the shared history (with upward recovery when the first attempt
        // already overshoots the target) so the next chunk's warm start does not drift lower than what
        // this chunk actually required.
        crf_history.record(rec_crf);
        break;
    } else {
                                    // Keep this attempt as the current best while retrying lower-CRF variants.
                                     let prev_mean = match &best_score { Some(s) => s.mean, None => f64::MIN };
                                     if best_score.is_none() || m > prev_mean {
                                         best_score = Some(sc.clone());
                                        best_enc = Some(enc_path.clone());
                                        best_crf = cur_crf;
                                    }
        // Classify the failed attempt for the report's retry breakdown (primary
        // reason): quality deficit first, then the bitrate floor, then p5.
        let q_fail = if a == 0 { m < thr - tol } else { m < thr };
        let reason = if q_fail { "quality" } else if !met_bits { "bitrate-floor" } else { "p5" };
        retry_reasons.push(reason.to_string());
                                      let step = length_aware_retry_step(m, p, thr, met_bits, r.duration_s);
                                      let floor_crf = if (min_bitrate_fraction > 0.0 && !met_bits) || m < thr { FLOOR_CRF_FLOOR.max(source_deep_floor()) } else { HARD_CRF_FLOOR };
                                      let next_crf = (cur_crf - step).clamp(floor_crf, 52.0);
                                      // Anti-duplicate guard: once CRF has hit HARD_CRF_FLOOR the next value clamps back to the
                                      // same CRF, so break out and keep the best attempt instead of re-encoding identical files.
                                      if (next_crf as u32) >= (cur_crf as u32) {
                                          crate::ffmpeg::log_retry(log, chunk_line!(idx, "attempt {a} mean={m:.2} p5={p:.2} bits={kbps:.0}k (floor {min_kbps:.0}k) -> CRF at floor {cur_crf:.0}, stopping retries (best kept)"));
                                          break;
                                      }
                                      cur_crf = next_crf;
                                      progress.lock().unwrap().retry();
                                       crate::ffmpeg::log_retry(log, chunk_line!(idx, "attempt {a} mean={m:.2} p5={p:.2} bits={kbps:.0}k (floor {min_kbps:.0}k) -> retry crf={cur_crf:.0} (step -{step:.0}, target {thr:.1} {unit})"));
                                }
                            }
                            Err(e) => {
                                if best_score.is_none() || true {
                                    // A failed verification still leaves a valid encoded file; keep it as candidate best.
                                    if best_enc.is_none() {
                                        best_score = None;
                                        best_enc = Some(enc_path.clone());
                                        best_crf = cur_crf;
                                    }
                                }
                                 progress.lock().unwrap().retry();
                                 crate::ffmpeg::log_retry(log, chunk_line!(idx, "attempt {a} verify failed ({e}) -> retry"));
                                cur_crf = (cur_crf - RETRY_STEP).clamp(HARD_CRF_FLOOR, 52.0);
                            }
                        }
                        }
                    }
                    // Cancelled mid-attempt: drop the partial attempt file and stop this worker.
                    // The reference clip survives when the run was stopped with the
                    // non-destructive "Stop" (STOP_PRESERVE_REFS), so a resume reuses it.
                    if cancelled_mid {
                        if let Some(pe) = &last_enc { let _ = fs::remove_file(pe); }
                        let kept = STOP_PRESERVE_REFS.load(Ordering::Relaxed);
                        if !kept {
                            let _ = fs::remove_file(&ref_path);
                        }
                        crate::ffmpeg::log_push(log, chunk_line!(idx, "stopped mid-attempt — removed partial files{}", if kept { " (reference kept)" } else { "" }));
                        break;
                    }
                    // Marginal-gain discard, generalized (user rule, 2026-12-21, variant B):
                    // on a chunk that never cleared the gate, drop the last attempt in favour
                    // of the SMALLEST earlier attempt that still satisfies the marginality test
                    // (the last attempt bought at most DISCARD_MAX_P5_GAIN p5 points over it
                    // while costing at least DISCARD_MIN_SIZE_RATIO more bytes).
                    if !did_accept
                        && let Some(ls) = attempt_history.last()
                        && best_enc.as_deref() == Some(ls.4.as_path())
                        && ls.1.p5 < thr
                    {
                        // Mean guard, same rule as the accepted path above.
                        let mut keep: Option<&(usize, crate::quality::ChunkScore, f64, f64, PathBuf)> = None;
                        for h in &attempt_history[..attempt_history.len().saturating_sub(1)] {
                            let guarded = h.1.mean >= thr && h.2 < ls.2 && ls.1.p5 - h.1.p5 <= DISCARD_MAX_P5_GAIN;
                            if guarded && keep.map_or(true, |k| h.2 < k.2) {
                                keep = Some(h);
                            }
                        }
                        if keep.is_none() {
                            for h in &attempt_history[..attempt_history.len().saturating_sub(1)] {
                                let ok = ls.1.p5 - h.1.p5 <= DISCARD_MAX_P5_GAIN && ls.2 >= DISCARD_MIN_SIZE_RATIO * h.2;
                                if ok && keep.map_or(true, |k| h.2 < k.2) {
                                    keep = Some(h);
                                }
                            }
                        }
                        if let Some(k) = keep {
                            marginal_discarded = true;
                            marginal_saved_bytes = (ls.2 - k.2).max(0.0) as u64;
                            let pct = (ls.2 / k.2 - 1.0) * 100.0;
                            crate::ffmpeg::log_retry(log, chunk_line!(idx, "marginal attempt bought +{:.1} p5 for +{pct:.0}% bytes -> keeping attempt {} (mean={:.2} p5={:.2})", ls.1.p5 - k.1.p5, k.0, k.1.mean, k.1.p5));
                            best_score = Some(k.1.clone());
                            best_enc = Some(k.4.clone());
                            best_crf = k.3;
                        }
                    }
                    // Atomic promotion: stage the winning attempt as chunk_{idx}.tmp.mp4 then rename to the
                    // canonical checkpoint so a crash/cancel never leaves a half-written chunk_{idx}.mp4.
                    if let Some(pe) = &best_enc {
                        if pe != &canonical {
                            // Atomically promote the winning attempt into the canonical checkpoint so a
                            // crash/cancel never leaves a half-written chunk; the helper verifies it is non-empty.
                            match promote_chunk_file(pe, &canonical) {
                                Ok(len) => crate::ffmpeg::log_push(log, chunk_line!(idx, "promoted {} bytes -> {}", len, canonical.display())),
                                Err(e) => crate::ffmpeg::log_push(log, chunk_line!(idx, "promotion failed: {}", e)),
                            }
                            // Immediate cleanup: drop every discarded attempt (and the tmp stage).
                            for a in 0..=MAX_RETRIES {
                                let ap = wd.join(format!("chunk_{idx}_{a}.mp4"));
                                let _ = fs::remove_file(&ap);
                            }
                            let tmp = wd.join(format!("chunk_{idx}.tmp.mp4"));
                            let _ = fs::remove_file(&tmp);
                        }
                        // Remove the reference clip once the chunk is finalized.
                        let _ = fs::remove_file(&ref_path);
                        // Immediately persist freshly-encoded chunks so a resumed run can skip recompute.
                        if will_encode
                            && let Ok(mm) = fs::metadata(&canonical) {
                                let mean = best_score.as_ref().map(|s| s.mean).unwrap_or(0.0);
                                let p5 = best_score.as_ref().map(|s| s.p5).unwrap_or(0.0);
                                record_chunk(&job_state, &wd, idx, mm.len(), expected_frames, mean, p5, best_crf, grain_eff, log);
                            }
                    }
                    // Warn when we had to settle for best-effort without fully meeting quality + bitrate floor.
                    if !did_accept && best_enc.is_some() {
                        let dur = r.duration_s.max(0.001);
                        // The winning attempt has already been promoted to the canonical
                        // checkpoint and the transient attempt files deleted at this point:
                        // size the canonical file, not the stale attempt path, or the line
                        // reports bits=0k.
                        let bytes = fs::metadata(&canonical).map(|mm| mm.len()).unwrap_or(0);
                        let kbps = (bytes as f64 * 8.0) / (dur * 1000.0);
                        let mean = match &best_score { Some(s) => s.mean, None => f64::MIN };
                        let p5 = match &best_score { Some(s) => s.p5, None => f64::MIN };
                        crate::ffmpeg::log_warning(log, chunk_line!(idx,
                            "max retries exhausted — accepted best-effort crf={best_crf:.0} mean={mean:.2} p5={p5:.2} bits={kbps:.0}k (target {:.0}, floor {:.0}k)",
                            target_quality, min_kbps));
                    }
                    { let mut p = progress.lock().unwrap(); p.advance(); }
                    scores.lock().unwrap()[idx] = best_score;
                    // Canonical holds the chunk after promotion (or was reused from cache); point the
                    // concat list at the file that actually exists on disk, not the transient attempt path.
                    final_paths.lock().unwrap()[idx] = if canonical.exists() { Some(canonical.clone()) } else if best_enc.is_some() { best_enc.clone() } else { None };
                    // Record this chunk's outcome for the report (bitrate distribution, CRF/retry/grain stats).
                    let final_path = final_paths.lock().unwrap()[idx].clone();
                    let file_size = final_path.as_ref().and_then(|p| fs::metadata(p).ok().map(|m| m.len())).unwrap_or(0);
                    chunk_outcomes.lock().unwrap()[idx] = Some(ChunkOutcome {
                        file_size,
                        duration_s: r.duration_s,
                        crf: best_crf as u32,
                        grain_level: grain_eff,
                        attempts,
                        first_attempt_accepted: did_accept && attempts <= 1,
                        upward_probes: probes_run,
                        probe_promoted,
                        marginal_discarded,
                        marginal_saved_bytes,
                        retry_reasons,
                    });
                    // Incremental flush: the per-episode log file grows while the
                    // batch runs instead of appearing only at job end.
                    if SAVE_JOB_LOG.load(Ordering::Relaxed) {
                        crate::ffmpeg::save_job_log(log, output);
                    }
                }
            });
        }
    });

    let mut all_ok = true;
    for i in 0..n {
        if !final_paths.lock().unwrap()[i].as_ref().is_none_or(|p| fs::exists(p).unwrap_or(false)) {
            all_ok = false;
        }
    }
    let _ok_flags_ok = all_ok;

    if let Some(c) = cancelled
        && c.load(Ordering::Relaxed) {
            crate::ffmpeg::log_push(log, "[PHASE] Cancelled — skipping join & remux".to_string());
            return ChunkRunResult { ok: false, scores: scores.lock().unwrap().clone(), chunks: chunk_outcomes.lock().unwrap().clone() };
        }
    crate::ffmpeg::log_push(log, "[PHASE] Joining segments & remuxing".to_string());
    { let mut p = progress.lock().unwrap(); p.current_phase = "Joining segments & remuxing".into(); }
    // Build the concat-demuxer list from each chunk's BEST-scoring attempt path.
    let mut lines: Vec<String> = Vec::new();
    let mut missing = 0usize;
    for i in 0..n {
        match &final_paths.lock().unwrap()[i] {
            Some(p) => match fs::metadata(p) {
                Ok(m) if m.len() > 0 => {
                    // Chunk-relative filename: list.txt shares the workdir, so the concat demuxer resolves
                    // the entry against that directory; the workdir's own name (which may contain apostrophes
                    // or other special characters) never appears in the entry and needs no escaping.
                    lines.push(concat_list_line(p));
                }
                Ok(m) => {
                    missing += 1;
                    crate::ffmpeg::log_push(log, format!("[CONCAT] chunk {} is empty ({} bytes)", p.display(), m.len()));
                }
                Err(e) => {
                    missing += 1;
                    crate::ffmpeg::log_push(log, format!("[CONCAT] chunk {} missing: {}", p.display(), e));
                }
            },
            None => { missing += 1; }
        }
    }
    if missing > 0 {
        return ChunkRunResult { ok: false, scores: scores.lock().unwrap().clone(), chunks: chunk_outcomes.lock().unwrap().clone() };
    }
    let list_path = wd.join("list.txt");
    fs::write(&list_path, lines.join("\n")).ok();

    let ff = embed::ffmpeg_path();
    let combined = wd.join("combined_video.mkv");
    let (concat_ok, _stdout, concat_stderr) = {
        crate::ffmpeg::set_proc_label("concatenating chunks");
        let args = concat_args(&ff, &list_path, &combined);
        crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, Some(&wd))
    };
    // A failing concat is logged with its captured stderr instead of failing silently.
    if !concat_ok && !concat_stderr.is_empty() {
        crate::ffmpeg::log_error(log, format!("[CONCAT] ffmpeg failed: {}", concat_stderr));
    }
    if !file_non_empty(&combined) {
        return ChunkRunResult { ok: false, scores: scores.lock().unwrap().clone(), chunks: chunk_outcomes.lock().unwrap().clone() };
    }

    // `audio_src` is the original source (audio/subtitles/chapters + .srt discovery); for
    // MVC sources `input` is the stacked intermediate and carries no audio at all.
    let ok = join_and_remux(&combined, audio_src, output, log, cancelled, registry, hdr, audio_codec, audio_bitrate, stereo, bd_root, tracks);
    // Remove the working directory only on success; failed/cancelled runs keep their
    // chunk artifacts so a later run can resume instead of re-encoding.
    if ok { wd_owner.finish(); }
    ChunkRunResult { ok, scores: scores.lock().unwrap().clone(), chunks: chunk_outcomes.lock().unwrap().clone() }
}

/// Atomically promote an encoded chunk (`src`) to its canonical path (`dst`) so a torn, partial
/// file is never visible as the final artifact: copy to a `.tmp` sibling, fsync it, then rename
/// into place. Falls back to a direct copy when the rename cannot be performed; verifies the
/// result is present and non-empty, returning its byte length.
fn promote_chunk_file(src: &Path, dst: &Path) -> std::io::Result<u64> {
    // Source must exist and be non-empty.
    let src_meta = fs::metadata(src)?;
    if src_meta.len() == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("source {} is empty", src.display()),
        ));
    }

    // Fast path: a single rename is atomic and avoids copying the (potentially large) chunk. On
    // WSL /mnt/* (DrvFs/9P NTFS) `fs::copy` calls `fchmod` and `sync_all` calls `fsync`, both of
    // which return EPERM there; a plain rename sidesteps those entirely. Only when the rename is
    // not possible do we fall back to the byte-streaming copy below.
    let renamed = if fs::metadata(dst).is_ok() {
        // Destination present: remove it first so the rename can take its place.
        let _ = fs::remove_file(dst);
        fs::rename(src, dst).is_ok()
    } else {
        fs::rename(src, dst).is_ok()
    };
    if renamed {
        return verify_promoted(dst);
    }

    // Fallback: stream the bytes into a temp sibling without `fs::copy` (no internal `fchmod`),
    // flush with a tolerant sync, then rename into place. Derive the temp name to match the
    // cleanup convention.
    let tmp = match dst.file_name().and_then(|n| n.to_str()) {
        Some(name) => match name.rsplit_once('.') {
            Some((stem, ext)) => dst.with_file_name(format!("{}.tmp.{}", stem, ext)),
            None => dst.with_file_name(format!("{}.tmp", name)),
        },
        None => dst.with_file_name("tmp"),
    };

    // Stream src -> tmp (avoids `fs::copy`'s internal `fchmod`, which fails with EPERM on WSL).
    let mut src_file = fs::File::open(src)?;
    let mut tmp_file = fs::File::create(&tmp)?;
    let _ = std::io::copy(&mut src_file, &mut tmp_file)?;
    // Flush to disk, but tolerate EPERM on non-POSIX mounts (WSL Drvfs/NTFS).
    let _ = tmp_file.sync_all();
    // Close the handles before renaming (some filesystems reject renaming open files).
    drop(src_file);
    drop(tmp_file);

    match fs::rename(&tmp, dst) {
        Ok(()) => {}
        Err(_) => {
            // Rename failed again (e.g. cross-device or EPERM): stream directly into dst.
            let _ = fs::remove_file(dst);
            let mut src_file = fs::File::open(src)?;
            let mut dst_file = fs::File::create(dst)?;
            let _ = std::io::copy(&mut src_file, &mut dst_file)?;
            let _ = dst_file.sync_all();
            drop(dst_file);
            drop(src_file);
            let _ = fs::remove_file(&tmp);
        }
    }

    verify_promoted(dst)
}

fn verify_promoted(dst: &Path) -> std::io::Result<u64> {
    // Verify the promoted file is present and non-empty.
    let final_len = fs::metadata(dst)?.len();
    if final_len == 0 {
        let _ = fs::remove_file(dst);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("promoted {} is empty", dst.display()),
        ));
    }
    Ok(final_len)
}

/// Build the concat-demuxer arguments that join per-chunk MP4 files into one intermediate MKV.
/// `-fflags +igndts` is applied to the input so the demuxer ignores stale/absent timestamps and
/// keeps the stream monotonic across chunk boundaries; the output-side `+genpts` (which re-stamped
/// the copied packets) is dropped so it does not disturb their interleaving in the container.
/// Build one concat-demuxer list entry for a chunk path. The entry uses only the chunk's filename
/// (list.txt lives in the same directory as the chunks), so the workdir's own name — which may
/// contain apostrophes or other special characters — never appears in the entry and needs no
/// escaping; this keeps the concat list portable and robust to quirky path characters.
fn concat_list_line(chunk: &Path) -> String {
    let name = chunk.file_name().map(|n| n.to_string_lossy()).unwrap_or_else(|| chunk.to_string_lossy());
    format!("file '{}'", name.replace('\\', "/"))
}

/// True when the file exists and is non-empty, i.e. a successful, complete output.
fn file_non_empty(path: impl AsRef<std::path::Path>) -> bool {
    fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

fn concat_args(ff: &Path, list_path: &Path, combined: &Path) -> Vec<String> {
    vec![
        ff.to_string_lossy().into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
        "-y".into(),
        "-fflags".into(), "+igndts".into(),
        "-f".into(), "concat".into(), "-safe".into(), "0".into(),
        "-i".into(), list_path.display().to_string(),
        "-c".into(), "copy".into(),
        combined.display().to_string(),
    ]
}

/// Build the remux arguments that re-attach the source's non-video streams to the encoded video.
/// Optional stream mapping (`a?` / `s?`) keeps every audio and subtitle track when present and
/// gracefully skips it when the source has none; `-map_chapters 1` carries chapters over.
/// Falls back progressively (audio+subtitles -> audio -> video only) rather than dropping tracks.
/// `-avoid_negative_ts make_zero` (MKV/WebM only) normalizes negative timestamps to zero; MP4-family
/// outputs disable it: with an audio stream present it spuriously shifts the video track by the
/// B-frame composition offset (first video pts lands at ~0.02-0.05 s instead of 0, mispairing frames
/// for pts-sensitive consumers like the whole-file VMAF check). `-start_at_zero` +
/// `-max_interleave_delta 0` bound the interleave gap so
/// the first frame is immediately playable, and `-movflags +faststart` writes the moov atom up
/// front for MP4/MOV output.
fn remux_args(ff: &Path, combined: &Path, input: &str, maps: &[String], ext: &str, hdr: &crate::ffmpeg::HdrMetadata, output: &str, audio_codec: &str, audio_bitrate: u32, ext_subs: &[crate::subtitles::ExternalSubtitle], src_stream_counts: Option<(usize, usize)>, ext_inputs: bool, stereo: &crate::stereo3d::Detection, ext_audios: &[crate::external_audio::ExternalAudio], ext_audio_copy_safe: &[bool], fps: Option<(u32, u32)>) -> Vec<String> {
    let mut args: Vec<String> = vec![
        ff.to_string_lossy().into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
        "-y".into(),
        "-i".into(), combined.display().to_string(),
        "-i".into(), input.to_string(),
    ];
    // External audio and .srt inputs follow the source, and only on the attempt that maps
    // them: an unopenable file would otherwise fail every attempt. ALL inputs must precede
    // any -map/option: an option placed between two -i flags is parsed as belonging to the
    // next input. External audio inputs come first (input index 2+j), then the subtitles.
    if ext_inputs {
        for a in ext_audios {
            args.extend(["-i".into(), a.path.display().to_string()]);
        }
        for s in ext_subs {
            args.extend(["-i".into(), s.path.display().to_string()]);
        }
    }
    args.push("-map".into());
    args.push("0:v:0".into());
    args.extend(maps.iter().cloned());
    args.extend(hdr.container_color_flags());
    // A .m4v filename makes ffmpeg pick the restrictive IPoD muxer, which rejects AV1;
    // force the permissive MP4 muxer instead (identical MOV-family layout). Same for
    // MKV: name the target muxer explicitly so the final write always uses the same
    // matroska path as a clean copy-remux of the encoded MP4.
    match ext {
        "m4v" => { args.push("-f".into()); args.push("mp4".into()); },
        "mkv" => { args.push("-f".into()); args.push("matroska".into()); },
        _ => {}
    }
    // MP4/MOV output: write the moov atom up front so playback starts without buffering.
    if ext == "mp4" || ext == "mov" {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.push("-c".into());
    args.push("copy".into());
    // The concat demuxer quantizes timestamps to whole milliseconds (0.033 s steps for a
    // 30 fps source); pts-sensitive consumers (libvmaf/framesync, players) then mispair
    // frames against the source and whole-file measurements disagree with the per-chunk
    // scores. Re-stamp the video onto the exact source-rate grid without re-encoding.
    if let Some((num, den)) = fps {
        args.push("-bsf:v".into());
        args.push(format!("setts=pts=round(PTS):time_base={den}/{num}:prescale=true"));
    }
    // Optional audio re-encode (e.g. Opus) overrides the global -c copy for audio only.
    if audio_codec != "copy" {
        args.push("-c:a".into());
        args.push(audio_codec.to_string());
        args.push("-b:a".into());
        args.push(audio_bitrate.to_string());
    }
    if matches!(ext, "mp4" | "m4v" | "mov") {
        // make_zero misbehaves on MP4-family muxers when an audio stream is present: it shifts
        // the video track by the B-frame composition offset, so the first video pts lands at
        // ~0.02-0.05 s instead of 0 and pts-sensitive consumers (whole-file VMAF/PSNR reads,
        // some players) mispair frames. -start_at_zero below already normalizes the first
        // timestamp to zero.
        args.push("-avoid_negative_ts".into());
        args.push("disabled".into());
    } else {
        args.push("-avoid_negative_ts".into());
        args.push("make_zero".into());
    }
    // Normalize to start at t=0 and bound the interleaving gap so the first frame is playable
    // immediately (fixes the 00:00 stall when A/V packets are out of order after concat).
    args.push("-start_at_zero".into());
    args.push("-max_interleave_delta".into());
    args.push("0".into());

    // Raw SRT/ASS can't be copied into MP4/M4V or WebM; convert subtitles so they're
    // kept with the video instead of silently dropping to a video-only remux.
    match ext {
        "mp4" | "m4v" => args.extend(["-c:s".into(), "mov_text".into()]),
        "webm" => args.extend(["-c:s".into(), "srt".into()]),
        _ => {}
    }
    // External subtitle metadata/disposition (and, for MKV where the global `-c copy` would
    // otherwise try to copy raw SRT, an explicit per-stream SRT encode). Output stream 0 is the
    // mapped video; embedded audio, then the external audio tracks, then the embedded subtitles
    // follow, so the first external subtitle lands at output index 1 + audio + ext_audio + embedded_count.
    if ext_inputs && !ext_subs.is_empty()
        && let Some(codec) = crate::subtitles::subtitle_codec_for_container(ext) {
            let out_base = src_stream_counts.map(|(a, s)| 1 + a + ext_audios.len() + s).unwrap_or(0);
            // Per-stream codec selection for MKV (SubRip) and WebM (SRT -> WebVTT): the global
            // `-c copy` must not carry the raw SRT into those containers unchanged.
            args.extend(crate::subtitles::external_sub_args(
                ext_subs, out_base, codec, matches!(ext, "mkv" | "webm"), src_stream_counts.map(|(_, s)| s),
            ));
        }
    // External audio metadata + container/codec-aware transcoding (MP4: AAC for the codecs it
    // cannot store; WebM: libopus; MKV/Opus modes: nothing beyond the global audio handling).
    if ext_inputs && !ext_audios.is_empty() {
        args.extend(crate::external_audio::external_audio_args(
            ext_audios, ext_audio_copy_safe, ext, audio_codec, src_stream_counts.map(|(a, _)| a),
        ));
    }
    // 3D stereoscopy metadata: propagate the stereo_mode tag on the output video stream
    // (MKV/WebM carry the native StereoMode element, MP4/M4V the descriptive string) and
    // re-state the display aspect so SAR/DAR survive the remux — 3D TVs and VR players
    // read these to switch to 3D mode automatically.
    if let Some(tag) = stereo.layout.stereo_mode_tag(ext) {
        args.push("-metadata:s:v:0".into());
        args.push(tag);
    }
    if let Some(aspect) = &stereo.aspect {
        args.push("-aspect".into());
        args.push(aspect.clone());
    }
    args.push(output.to_string());
    args
}

/// Run `join_and_remux` over the candidate stream maps and return true when the output exists and is non-empty.
/// `bd_root` is the Blu-ray folder root when the source is a BD: external subtitle/audio
/// discovery then covers the root folder and its parent (matched against the root's name)
/// instead of the working file's folder.
fn join_and_remux(combined: &PathBuf, input: &str, output: &str, log: &crate::ffmpeg::CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, hdr: &crate::ffmpeg::HdrMetadata, audio_codec: &str, audio_bitrate: u32, stereo: &crate::stereo3d::Detection, bd_root: Option<&std::path::Path>, tracks: Option<&crate::tracks::ResolvedTracks>) -> bool {
    let ff = embed::ffmpeg_path();
    let ext = output.rsplit_once('.').map(|(_, p)| p.to_lowercase()).unwrap_or_default();

    // External .srt files next to the source are auto-discovered and muxed as extra subtitle
    // inputs. The container decides the codec: MKV keeps them as SRT, MP4/M4V/MOV convert them
    // to mov_text, WebM converts them to WebVTT; containers without a text-subtitle codec
    // (e.g. AVI) skip them with an info log.
    // Empty .srt files are dropped up front: ffmpeg fails to OPEN them ("Invalid data"), and an
    // unopenable input would otherwise take down every remux attempt, fallbacks included.
    let (bd_subs, bd_auds) = match bd_root {
        Some(root) => crate::bluray::discover_bd_extras(root),
        None => (Vec::new(), Vec::new()),
    };
    let discovered_subs = if bd_root.is_some() {
        bd_subs
    } else {
        crate::subtitles::discover_external_subtitles(std::path::Path::new(input))
    };
    // Per-file track selection: drop deselected external subtitle files BEFORE the
    // empty/container filters, so selection indices (discovery order) stay meaningful.
    let discovered_subs: Vec<crate::subtitles::ExternalSubtitle> = discovered_subs
        .into_iter()
        .enumerate()
        .filter(|(i, _)| tracks.and_then(|t| t.ext_subs.as_ref()).map(|keep| keep.contains(i)).unwrap_or(true))
        .map(|(_, s)| s)
        .collect();
    let all_ext_subs: Vec<crate::subtitles::ExternalSubtitle> = discovered_subs
        .into_iter()
        .filter(|s| {
            let non_empty = fs::metadata(&s.path).map(|m| m.len() > 0).unwrap_or(false);
            if !non_empty {
                crate::ffmpeg::log_push(log, format!("[SUBS] skipping empty subtitle file: {}", s.path.display()));
            }
            non_empty
        })
        .collect();
    let ext_subs: Vec<crate::subtitles::ExternalSubtitle> = if all_ext_subs.is_empty() {
        Vec::new()
    } else if let Some(_codec) = crate::subtitles::subtitle_codec_for_container(&ext) {
        for s in &all_ext_subs {
            crate::ffmpeg::log_push(log, format!(
                "[SUBS] external subtitle: {} (language={}, title={}{})",
                s.path.display(), s.language, s.title, if s.forced { ", forced" } else { "" }
            ));
        }
        all_ext_subs
    } else {
        crate::ffmpeg::log_push(log, format!(
            "[SUBS] container '.{}' does not support SRT — skipping {} external subtitle(s)",
            ext, all_ext_subs.len()
        ));
        Vec::new()
    };
    // External audio files next to the source are auto-discovered exactly like the external
    // .srt subtitles and muxed as extra audio inputs right after the embedded audio streams.
    // Empty files are dropped up front (ffmpeg fails to OPEN them); the container/codec
    // compatibility is handled per-stream in remux_args/external_audio_args.
    let discovered_audio = if bd_root.is_some() {
        bd_auds
    } else {
        crate::external_audio::discover_external_audio(std::path::Path::new(input))
    };
    // Same deselection filter for external audio files (indices in discovery order).
    let discovered_audio: Vec<crate::external_audio::ExternalAudio> = discovered_audio
        .into_iter()
        .enumerate()
        .filter(|(i, _)| tracks.and_then(|t| t.ext_audio.as_ref()).map(|keep| keep.contains(i)).unwrap_or(true))
        .map(|(_, a)| a)
        .collect();
    let all_ext_audio: Vec<crate::external_audio::ExternalAudio> = discovered_audio
        .into_iter()
        .filter(|a| {
            let non_empty = fs::metadata(&a.path).map(|m| m.len() > 0).unwrap_or(false);
            if !non_empty {
                crate::ffmpeg::log_push(log, format!("[AUDIO] skipping empty audio file: {}", a.path.display()));
            }
            non_empty
        })
        .collect();
    for a in &all_ext_audio {
        crate::ffmpeg::log_push(log, format!(
            "[AUDIO] external audio: {} (language={}, title={})",
            a.path.display(), a.language, a.title
        ));
    }
    // MP4/MOV copy mode: probe each external file's audio codec; anything MP4 cannot store
    // (dts/dca, raw PCM, ...) is transcoded to AAC instead of failing the remux header write.
    // Other containers/modes need no probing (WebM always transcodes; MKV/Opus copy/encode all).
    let ext_audio_copy_safe: Vec<bool> = if audio_codec == "copy" && matches!(ext.as_str(), "mp4" | "m4v" | "mov") {
        all_ext_audio.iter().map(|a| {
            let codec = crate::external_audio::probe_audio_codec(&a.path, log, cancelled, registry);
            crate::external_audio::mp4_copy_safe(codec.as_deref().unwrap_or("unknown"))
        }).collect()
    } else {
        vec![true; all_ext_audio.len()]
    };

    // OUTPUT stream indexes for per-stream codec/metadata/disposition depend on how many audio
    // and subtitle streams the source already carries; probe them once (None -> metadata skipped).
    let src_stream_counts = if ext_subs.is_empty() && all_ext_audio.is_empty() {
        None
    } else {
        crate::subtitles::probe_stream_type_counts(input, log, cancelled, registry)
    };

    // Candidate stream maps, richest first; run until one succeeds. The richest attempt also
    // maps every external audio track right after the embedded audio and every external
    // subtitle after the embedded ones. The external inputs are passed ONLY to that attempt:
    // a malformed file fails at input-open time, so attaching it to the fallback attempts too
    // would make them fail as well — instead they degrade to the embedded-only / audio-only /
    // video-only chains without ever touching the bad file.
    // With an explicit track selection the maps are built from it (one `-map 1:a:<n>?` per kept
    // audio ordinal, `1:s:<n>?` per kept subtitle, `1:t?` for attachments, `-map_chapters 1`
    // for chapters — each omitted when deselected); `None` fields keep the `?` keep-all form.
    // Without a selection the historical keep-all chain is used unchanged.
    let mut candidates: Vec<Vec<String>> = match tracks {
        None => vec![
            vec!["-map".into(), "1:a?".into(), "-map".into(), "1:s?".into(), "-map".into(), "1:t?".into(), "-map_chapters".into(), "1".into()],
            vec!["-map".into(), "1:a?".into(), "-map".into(), "1:s?".into(), "-map_chapters".into(), "1".into()],
            vec!["-map".into(), "1:a?".into(), "-map_chapters".into(), "1".into()],
            vec!["-map_chapters".into(), "1".into()],
            Vec::new(),
        ],
        Some(t) => {
            // One `-map` pair per category: keep-all (`1:a?`) when the field is None, otherwise
            // exactly the selected ordinals (`1:a:0?` …). The `?` keeps a missing stream from
            // failing the attempt, so the fallback chain still degrades gracefully.
            let cat_maps = |ordinals: &Option<Vec<usize>>, kind: char| -> Vec<String> {
                let mut v = Vec::new();
                match ordinals {
                    None => { v.push("-map".into()); v.push(format!("1:{kind}?")); }
                    Some(list) => for k in list { v.push("-map".into()); v.push(format!("1:{kind}:{k}?")); },
                }
                v
            };
            let audio_maps = cat_maps(&t.audio, 'a');
            let sub_maps = cat_maps(&t.subs, 's');
            let attach_maps: Vec<String> = if t.attachments { vec!["-map".into(), "1:t?".into()] } else { Vec::new() };
            let chap_maps: Vec<String> = if t.chapters { vec!["-map_chapters".into(), "1".into()] } else { Vec::new() };
            // Same degradation order as the keep-all chain: full -> drop subs -> audio(+chapters)
            // -> chapters only -> video only.
            let mut full = audio_maps.clone(); full.extend(sub_maps.clone()); full.extend(attach_maps.clone()); full.extend(chap_maps.clone());
            let mut no_subs = audio_maps.clone(); no_subs.extend(attach_maps.clone()); no_subs.extend(chap_maps.clone());
            let mut audio_ch = audio_maps.clone(); audio_ch.extend(chap_maps.clone());
            vec![full, no_subs, audio_ch, chap_maps, Vec::new()]
        }
    };
    let ea = all_ext_audio.len();
    if ea > 0 {
        // External audio inputs follow the combined (0) and source (1) inputs; map each one
        // right after the embedded audio streams (candidate[0] order: video, embedded audio,
        // external audio, embedded subs, chapters, external subs).
        for j in 0..ea {
            candidates[0].extend(["-map".into(), format!("{}:a", 2 + j)]);
        }
    }
    if !ext_subs.is_empty() {
        // External subtitle inputs follow the external audio inputs.
        for j in 0..ext_subs.len() {
            candidates[0].extend(["-map".into(), format!("{}:0", 2 + ea + j)]);
        }
    }

    // Exact frame-rate grid for the joined video: probe the source rate so the remux can
    // re-stamp the concat-quantized timestamps (see remux_args).
    let fps = crate::ffmpeg::probe_stream_info(input, log, cancelled, registry)
        .map(|s| (s.fps_num, s.fps_den))
        .filter(|(n, d)| *n > 0 && *d > 0);
    if fps.is_none() {
        // Without the fps grid the concat millisecond timestamps stay quantized and
        // pts-synced consumers (whole-file VMAF, some players) can mispair frames.
        crate::ffmpeg::log_warning(log, "[REMUX] source fps probe failed - timestamps stay on the concat millisecond grid; whole-file VMAF may mispair frames".to_string());
    }

    for (ci, maps) in candidates.iter().enumerate() {
        let ext_inputs = ci == 0 && (!ext_subs.is_empty() || !all_ext_audio.is_empty());
        let args = remux_args(&ff, combined, input, maps, &ext, hdr, output, audio_codec, audio_bitrate, &ext_subs, src_stream_counts, ext_inputs, stereo, &all_ext_audio, &ext_audio_copy_safe, fps);
        if let Some(c) = cancelled && c.load(Ordering::Relaxed) { return false; }
        crate::ffmpeg::set_proc_label("remuxing output");
        let (ok, _stdout, stderr) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
        if ok && file_non_empty(output) {
            return true;
        }
        // A failed remux attempt is logged with its captured stderr instead of failing silently.
        if !stderr.is_empty() {
            crate::ffmpeg::log_error(log, format!("[REMUX] ffmpeg failed: {}", stderr));
        }
    }

    false
}

/// Encode the entire input at a CRF (no trim), then remux non-video streams into `output`.
pub fn encode_whole_file(input: &str, audio_src: &str, output: &str, encoder: &str, crf: u32, log: &crate::ffmpeg::CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>, ten_bit: bool, hdr: &crate::ffmpeg::HdrMetadata, preset_args: &[String], grain_level: u32, audio_codec: &str, audio_bitrate: u32, stereo: &crate::stereo3d::Detection, bd_root: Option<&std::path::Path>, tracks: Option<&crate::tracks::ResolvedTracks>) -> bool {
    let wd_owner = new_workdir(output, log);
    let wd = wd_owner.path.clone();
    let ff = embed::ffmpeg_path();
    let combined = wd.join("combined_video.mp4");
    // Checkpoint/resume: reuse the combined video from a previous run only when the encoding
    // fingerprint (input identity + encoder + CRF + grain level) matches. Without this check a
    // second run with different parameters would silently reuse the stale combined video.
    let cache_len = fs::metadata(&combined).map(|m| m.len()).unwrap_or(0);
    let fingerprint = serde_json::json!({
        "input_path": input,
        "input_size": fs::metadata(input).map(|m| m.len()).unwrap_or(0),
        "encoder": encoder,
        "crf": crf,
        "grain_level": grain_level,
    });
    let cache_matches = cache_len > 1024
        && fs::read_to_string(wd.join("whole_state.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .map(|old| old == fingerprint)
            .unwrap_or(false);
    if cache_len > 1024 && !cache_matches {
        crate::ffmpeg::log_push(log, "[WHOLE] Encoding parameters changed — discarding stale cached combined video".to_string());
        let _ = fs::remove_file(&combined);
    }
    if cache_len <= 1024 || !cache_matches {
        let threads = physical_core_count();
        let mut a: Vec<String> = vec![
            ff.to_string_lossy().into(),
            "-hide_banner".into(), "-loglevel".into(), "error".into(),
            "-y".into(),
            "-threads".into(), threads.to_string(),
            "-i".into(), input.into(),
            "-c:v".into(), encoder.into(),
        ];
        if encoder == "libsvtav1" {
            for p in &svtav1_params(preset_args, threads, hdr, grain_level, grain_level > 0) { a.push(p.clone()); }
        } else {
            for p in preset_args { a.push(p.clone()); }
        }
        a.extend(encoder_flags(encoder, crf));
        a.extend(hdr.container_color_flags());
        a.push("-pix_fmt".into());
        a.push(if ten_bit || hdr.force_ten_bit() { "yuv420p10le".to_string() } else { "yuv420p".to_string() });
        a.push("-an".into());
        a.push(combined.display().to_string());
        if let Some(c) = cancelled && c.load(Ordering::Relaxed) { return false; }
        crate::ffmpeg::set_proc_label(format!("encoding whole file at crf {crf}"));
        if !crate::ffmpeg::run_cmd_cancelled(&a, log, cancelled, registry, None).0 || !file_non_empty(&combined) {
            return false;
        }
        // Persist the fingerprint so a future resume only reuses this cache when parameters match.
        if let Ok(json) = serde_json::to_string_pretty(&fingerprint) {
            if fs::write(wd.join("whole_state.json"), json).is_err() {
                crate::ffmpeg::log_warning(log, "[WHOLE] could not persist whole_state.json - resume will re-encode the combined video".to_string());
            }
        }
    } else {
        crate::ffmpeg::log_push(log, format!("[WHOLE] Resuming from cached combined video ({} bytes)", cache_len));
    }
    let ok = join_and_remux(&combined, audio_src, output, log, cancelled, registry, hdr, audio_codec, audio_bitrate, stereo, bd_root, tracks);
    if ok { wd_owner.finish(); }
    ok
}

    #[cfg(test)]
    mod tests {
use std::sync::{Arc, Mutex};
    use super::{ChunkRange, FilmGrainMode, FrameData};

    fn fixture_input() -> String {
        crate::test_utils::test_video().to_string_lossy().into_owned()
    }

    fn fixture_output(stem: &str) -> String {
        crate::test_utils::temp_output(stem).to_string_lossy().into_owned()
    }

    #[test]
    fn source_compression_bands_and_fallback() {
        // 1080p25 @ 3022 kbps -> 0.058 bpp: heavily compressed band, floor 14, warning
        // above a 89 target, silent at/below it.
        let a = super::analyze_source_compression(1920, 1080, 25.0, 3022.0 * 1000.0, "h264", 92.0);
        assert_eq!(a.min_crf_floor, 14);
        assert!(a.warning.is_some());
        let quiet = super::analyze_source_compression(1920, 1080, 25.0, 3022.0 * 1000.0, "h264", 88.0);
        assert_eq!(quiet.min_crf_floor, 14);
        assert!(quiet.warning.is_none());
        // 1080p24 @ 4500 kbps -> moderate band, floor 12.
        let m = super::analyze_source_compression(1920, 1080, 24.0, 4500.0 * 1000.0, "h264", 92.0);
        assert_eq!(m.min_crf_floor, 12);
        assert!(m.warning.is_none());
        // 1080p24 @ 14000 kbps (Blu-ray) -> generous band, floor 8.
        let h = super::analyze_source_compression(1920, 1080, 24.0, 14000.0 * 1000.0, "h264", 92.0);
        assert_eq!(h.min_crf_floor, 8);
        assert!(h.warning.is_none());
        // Unknown bitrate falls back to the generous band.
        let z = super::analyze_source_compression(1920, 1080, 24.0, 0.0, "h264", 92.0);
        assert_eq!(z.min_crf_floor, 8);
        assert!(z.warning.is_none());
        // HEVC carries more information per bit: a 4 Mbps HEVC rip is judged on its
        // ~5.4 Mbps H.264-equivalent bitrate (moderate band), an 8 Mbps one on ~10.8
        // (generous band) - the codec factor must not flip a good HEVC into a warning.
        let hevc4 = super::analyze_source_compression(1920, 1080, 24.0, 4000.0 * 1000.0, "hevc", 92.0);
        assert_eq!(hevc4.min_crf_floor, 12);
        let hevc8 = super::analyze_source_compression(1920, 1080, 24.0, 8000.0 * 1000.0, "hevc", 92.0);
        assert_eq!(hevc8.min_crf_floor, 8);
    }

    #[test]
    fn parses_signalstats_yavg_and_darkness_tiers() {
        let text = "frame:0    pts:0       pts_time:0\nlavfi.signalstats.YAVG=181.426\nlavfi.signalstats.YMIN=102\nlavfi.signalstats.YAVG=12.5\n";
        let v = super::parse_signalstats_yavg(text);
        assert_eq!(v, vec![181.426, 12.5]);
        assert_eq!(super::darkness_offset(90.0, 0.1), 0.0);
        assert_eq!(super::darkness_offset(35.0, 0.2), -2.0);
        assert_eq!(super::darkness_offset(80.0, 0.6), -2.0);
        assert_eq!(super::darkness_offset(20.0, 0.3), -4.0);
        assert_eq!(super::darkness_offset(80.0, 0.9), -4.0);
        let (luma, dark, motion) = super::aggregate_luma_stats(&[10.0, 20.0, 200.0], &[5.0, 5.0]);
        assert!((luma - 76.6667).abs() < 0.001);
        assert!((dark - 2.0 / 3.0).abs() < 0.001);
        assert!((motion - 5.0).abs() < 1e-9);
        let (luma, dark, motion) = super::aggregate_luma_stats(&[], &[]);
        assert_eq!((luma, dark, motion), (0.0, 0.0, 0.0));
    }

    #[test]
    fn warm_start_crf_and_adaptive_tolerance_work() {
        // CrfHistory: rolling mean computed over the retained window, oldest entries evict first.
        let history = super::CrfHistory::new();
        assert_eq!(history.len(), 0);
        assert_eq!(history.rolling_mean(), None);

        // Record more than the window size; only the last 6 must remain and their mean is returned.
        for i in 1..=8 {
            history.record(i as f64);
        }
        assert_eq!(history.len(), super::CrfHistory::WINDOW);
        assert_eq!(history.rolling_mean(), Some(5.5));

        // Warm-start CRF clamps the blended value into [CRF_FLOOR, CRF_CEIL].
        assert_eq!(super::warm_start_crf(10.0, 20, 30.0), super::CRF_FLOOR);
        assert_eq!(super::warm_start_crf(40.0, 38, 33.0), 45.0);
        assert_eq!(super::warm_start_crf(50.0, 38, 33.0), super::CRF_CEIL);
        assert_eq!(super::warm_start_crf(30.0, 33, 33.0), 30.0);

        // Adaptive tolerance tightens near the top of the VMAF scale.
        assert_eq!(super::warm_tolerance(95.0), 0.40);
        assert_eq!(super::warm_tolerance(97.0), 0.25);
    }

    #[test]
    fn grain_warm_start_offset_works() {
        // Below the active model default minus 2: no warm-start at all.
        assert_eq!(super::grain_warm_start_offset(30.0 as u32, 89.0, 92.0), 0.0);
        assert_eq!(super::grain_warm_start_offset(30, 99.0, 102.0), 0.0);
        // Light grain never warms up, even at the model default.
        assert_eq!(super::grain_warm_start_offset(5, 92.0, 92.0), 0.0);
        // Band boundaries against the 92.0 default: 8-11 -> 2, 12-17 -> 3, >=18 -> 4.
        assert_eq!(super::grain_warm_start_offset(8, 92.0, 92.0), 2.0);
        assert_eq!(super::grain_warm_start_offset(11, 92.0, 92.0), 2.0);
        assert_eq!(super::grain_warm_start_offset(12, 92.0, 92.0), 3.0);
        assert_eq!(super::grain_warm_start_offset(17, 92.0, 92.0), 3.0);
        assert_eq!(super::grain_warm_start_offset(22, 92.0, 92.0), 4.0);
        // One extra point once the target exceeds the model default.
        assert_eq!(super::grain_warm_start_offset(15, 93.0, 92.0), 4.0);
        assert_eq!(super::grain_warm_start_offset(20, 95.0, 92.0), 5.0);
        // The 2160p family defaults to 102.0: same bands, shifted.
        assert_eq!(super::grain_warm_start_offset(15, 102.0, 102.0), 3.0);
        assert_eq!(super::grain_warm_start_offset(20, 103.0, 102.0), 5.0);
    }

    #[test]
    fn would_accept_widens_p5_on_grained_chunks() {
        let target = 92.0;
        // Grain >= 8 with the mean clearing target+0.5: the p5 margin widens by 1.5, so a
        // p5 of target-1.4 (90.6) is accepted where the plain gate would reject it.
        assert!(super::would_accept(93.6, 90.6, true, 3, target, 0.4, 10, 30.0));
        assert!(super::would_accept(93.6, 90.6, true, 3, target, 1.0, 0, 30.0));
        // Grain < 8 with mean below target+1 keeps the plain margin: 90.6 fails.
        assert!(!super::would_accept(92.5, 90.6, true, 3, target, 0.0, 6, 30.0));
        // Grain-free relief: mean >= target+1 widens the p5 window on clean content.
        assert!(super::would_accept(93.1, 90.6, true, 3, target, 0.0, 0, 30.0));
        // Mean below the target: only the 0.75 bridge applies and 90.6 still fails it.
        assert!(!super::would_accept(91.9, 90.6, true, 3, target, 0.0, 10, 30.0));
    }

    #[test]
    fn apply_warm_start_combines_offsets_and_respects_floor() {
        // Grain offset alone: 27 - 3 = 24, above the floor.
        assert_eq!(super::apply_warm_start_crf(27.0, 3.0, 0.0, 8.0), 24.0);
        // Grain + dark offsets combine: 20 - 3 - 4 = 13.
        assert_eq!(super::apply_warm_start_crf(20.0, 3.0, -4.0, 8.0), 13.0);
        // Clamped at the dynamic floor (14, heavily compressed source).
        assert_eq!(super::apply_warm_start_crf(18.0, 3.0, -4.0, 14.0), 14.0);
        assert_eq!(super::apply_warm_start_crf(16.0, 3.0, -2.0, 12.0), 12.0);
        // No offsets: unchanged.
        assert_eq!(super::apply_warm_start_crf(25.0, 0.0, 0.0, 8.0), 25.0);
    }

    #[test]
    fn crf_history_total_counts_past_the_window_cap() {
        let h = super::CrfHistory::new();
        for i in 0..12 {
            h.record(20.0 + i as f64);
        }
        // The rolling window caps at WINDOW, the cumulative count does not: the
        // warm-up gate keys on total(), not len() (len() < 10 was always true).
        assert_eq!(h.len(), super::CrfHistory::WINDOW);
        assert_eq!(h.total(), 12);
        assert_eq!(h.rolling_mean().unwrap_or(0.0) > 0.0, true);
    }

    #[test]
    fn upward_probe_scales_with_overshoot_and_protects_p5() {
        // Mean +3.2 with p5 +2.0: both margins cleared (trigger-3, p5 +1.5) -> probe.
        assert_eq!(super::compute_upward_probe_crf(22.0, 94.2, 93.0, 91.0), Some((27.0, 5)));
        // High mean but p5 too close to the target (+1.0 < 1.5): no probe.
        assert_eq!(super::compute_upward_probe_crf(22.0, 96.0, 92.0, 91.0), None);
        // p5 margin boundary: +1.4 does not probe, +1.5 does.
        assert_eq!(super::compute_upward_probe_crf(22.0, 94.0, 92.4, 91.0), None);
        assert_eq!(super::compute_upward_probe_crf(22.0, 94.0, 92.5, 91.0), Some((27.0, 5)));
        // Trigger-3: +3.8 mean with +2.0 p5 -> probe (+5 CRF).
        assert_eq!(super::compute_upward_probe_crf(22.0, 94.8, 93.0, 91.0), Some((27.0, 5)));
        // +5.1 mean with +2.8 p5 -> probe (+5 CRF).
        assert_eq!(super::compute_upward_probe_crf(21.0, 96.1, 93.8, 91.0), Some((26.0, 5)));
        // Boundary: +6.0 mean, +3.5 p5 -> +5 CRF.
        assert_eq!(super::compute_upward_probe_crf(22.0, 97.0, 94.5, 91.0), Some((27.0, 5)));
        // Trigger-3 boundary: +3.0 mean with +3.5 p5 probes (+5 CRF).
        assert_eq!(super::compute_upward_probe_crf(22.0, 94.0, 94.5, 91.0), Some((27.0, 5)));
        // Just below the +3 mean margin: no probe.
        assert_eq!(super::compute_upward_probe_crf(22.0, 93.9, 94.5, 91.0), None);
        // Real CHUNK 529 (mean 97.21, p5 95.80 at target 91) -> +5 CRF.
        assert_eq!(super::compute_upward_probe_crf(19.0, 97.21, 95.80, 91.0), Some((24.0, 5)));
        // Real CHUNK 395 (mean 99.80, p5 97.75 at target 91) -> +6 CRF.
        assert_eq!(super::compute_upward_probe_crf(22.0, 99.80, 97.75, 91.0), Some((28.0, 6)));
        // Ceiling respected; start above 31 never probes (gate lifted 28 -> 31, 2026-12-21).
        assert_eq!(super::compute_upward_probe_crf(28.0, 99.80, 97.75, 91.0), Some((34.0, 6)));
        assert_eq!(super::compute_upward_probe_crf(31.0, 99.80, 97.75, 91.0), Some((35.0, 4)));
        assert_eq!(super::compute_upward_probe_crf(32.0, 99.80, 97.75, 91.0), None);
    }

    #[test]
    fn grain_p5_relief_accepts_real_grained_chunk() {
        // CHUNK 173: target 91, grain 10, mean 91.55, p5 90.31. Synthesized
        // grain oscillates the 5th percentile at full visual quality, so the widened
        // p5 window accepts it; the same measurement on a clean chunk fails the gate.
        assert!(super::would_accept(91.55, 90.31, true, 3, 91.0, 0.0, 10, 30.0));
        assert!(!super::would_accept(91.55, 90.31, true, 3, 91.0, 0.0, 0, 30.0));
        // CHUNK 325: target 91, grain 15, mean 91.27 (at target, not above),
        // p5 89.66 — the mean gate already proves the chunk cleared the target, so the
        // full 1.5 p5 window applies; a clean chunk with the same numbers fails.
        assert!(super::would_accept(91.27, 89.66, true, 2, 91.0, 0.0, 15, 30.0));
        assert!(!super::would_accept(91.27, 89.66, true, 2, 91.0, 0.0, 0, 30.0));
    }

    #[test]
    fn crf_to_record_upward_recovery() {
        // Attempt-0 overshoot: the recorded CRF nudges up so the next chunk does not warm-start lower
        // than what this chunk actually required (clamped to [CRF_FLOOR, CRF_CEIL]). The upward step
        // scales with the VMAF overshoot above the target.
        // Overshoot in (1.5, 2.0] -> +2.0.
        assert_eq!(super::crf_to_record(30.0, 34.0, true, 97.8, 96.0), 32.0);
        // Overshoot in (2.0, 4.0] -> +3.0; rises above the base CRF (no cap) — the rolling average
        // may climb above base_crf.
        assert_eq!(super::crf_to_record(35.0, 36.0, true, 98.5, 96.0), 38.0);
        // Overshoot > 4.0 -> +4.0.
        assert_eq!(super::crf_to_record(32.0, 32.0, true, 100.5, 96.0), 36.0);
        // Boundary: overshoot exactly 4.0 is still the +3.0 tier.
        assert_eq!(super::crf_to_record(30.0, 34.0, true, 100.0, 96.0), 33.0);
        // Clamped to CRF_CEIL.
        assert_eq!(super::crf_to_record(47.0, 40.0, true, 100.5, 96.0), super::CRF_CEIL);
        // No upward adjustment when the mean is within tolerance of the target (no overshoot).
        assert_eq!(super::crf_to_record(30.0, 34.0, true, 96.0, 96.0), 30.0);
        // No upward adjustment on a retry attempt (only the first attempt qualifies).
        assert_eq!(super::crf_to_record(30.0, 34.0, false, 98.0, 96.0), 30.0);
    }

    #[test]
    fn adaptive_retry_step_scales_with_vmaf_deficit() {
        // Within 0.6 VMAF of target and the bitrate floor is met: surgical CRF nudge.
        assert_eq!(crate::closed_loop::adaptive_retry_step(95.5, 95.5, 96.0, true), 2.0);
        // Quality already at target but only the bitrate floor failed: a 4.0 step.
        assert_eq!(crate::closed_loop::adaptive_retry_step(96.0, 96.0, 96.0, false), 4.0);
        // Deficit in (0.6, 2.0] -> 4.0.
        assert_eq!(crate::closed_loop::adaptive_retry_step(94.0, 94.0, 96.0, true), 4.0);
        // Deficit in (2.5, 4.5] -> 6.0 (cap lifted 2026-12-18; overshoot recovered by probes).
        assert_eq!(crate::closed_loop::adaptive_retry_step(92.0, 92.0, 96.0, true), 6.0);
        // Deficit > 4.5 -> 8.0.
        assert_eq!(crate::closed_loop::adaptive_retry_step(91.0, 91.0, 96.0, true), 8.0);
        // Boundary: deficit 2.5 -> 4.0.
        assert_eq!(crate::closed_loop::adaptive_retry_step(93.5, 93.5, 96.0, true), 4.0);
        // p5-only failure with mean at target: the full p5 gap drives the step
        // (2026-12-20, overnight soak): p5 85 vs target 91 with mean 93 -> deficit 6 -> 8.0.
        assert_eq!(crate::closed_loop::adaptive_retry_step(93.0, 85.0, 91.0, true), 8.0);
        // Small p5-only gap stays surgical.
        assert_eq!(crate::closed_loop::adaptive_retry_step(92.0, 90.0, 91.0, true), 4.0);
    }

    #[test]
    fn length_aware_retry_step_caps_long_spans() {
        // Short spans keep the adaptive table step untouched.
        assert_eq!(super::length_aware_retry_step(93.5, 93.5, 96.0, true, 30.0), 4.0);
        assert_eq!(super::length_aware_retry_step(93.5, 93.5, 96.0, true, 60.0), 4.0);
        // Long span, mean 2 points below target (the film chunk-354 case):
        // interpolate to -2 instead of the table's -6.
        assert_eq!(super::length_aware_retry_step(89.0, 89.0, 91.0, true, 300.0), 2.0);
        // Long span with a large deficit: clamped to the 3.0 ceiling.
        assert_eq!(super::length_aware_retry_step(85.0, 85.0, 91.0, true, 300.0), 3.0);
        // Long span, p5-only failure: adaptive 8.0 clamped to 3.0.
        assert_eq!(super::length_aware_retry_step(93.0, 85.0, 91.0, true, 300.0), 3.0);
        // Long span with a tiny deficit: the -2 floor keeps it at 2 instead of 1.
        assert_eq!(super::length_aware_retry_step(90.8, 90.8, 91.0, true, 300.0), 2.0);
    }
    #[test]
    fn long_span_p5_relief_only_when_mean_cleared() {
        // Chunk-354 case: mean cleared the target, p5 six points below on a 5-minute
        // span -> accepted with the long-span relief, rejected without it.
        assert!(super::would_accept(92.0, 85.0, true, 1, 91.0, 0.0, 0, 300.0));
        assert!(!super::would_accept(92.0, 85.0, true, 1, 91.0, 0.0, 0, 30.0));
        // Mean below target: no relief even on a long span.
        assert!(!super::would_accept(90.5, 85.0, true, 1, 91.0, 0.0, 0, 300.0));
        // p5 at or above the relaxed floor accepted; below it rejected.
        assert!(super::would_accept(92.0, 85.5, true, 1, 91.0, 0.0, 0, 300.0));
        assert!(!super::would_accept(92.0, 84.5, true, 1, 91.0, 0.0, 0, 300.0));
    }

    #[test]
    fn retry_loop_breaks_at_crf_floor_without_duplicates() {
        // Starting already at the floor: the first attempt's next CRF clamps back to the floor, so the
        // guard breaks immediately and exactly one encode happens (no duplicate CRF).
        let target = 94.0;
        let mut cur_crf = super::HARD_CRF_FLOOR;
        let mut crfs = Vec::new();
        for _ in 0..=super::MAX_RETRIES {
            crfs.push(cur_crf);
            let step = crate::closed_loop::adaptive_retry_step(target - 0.5, target - 0.5, target, false);
            let next_crf = (cur_crf - step).clamp(super::HARD_CRF_FLOOR, 52.0);
            if (next_crf as u32) >= (cur_crf as u32) {
                break;
            }
            cur_crf = next_crf;
        }
        assert_eq!(crfs.len(), 1, "must encode once at the floor, not repeat the same CRF");
        assert_eq!(crfs[0], super::HARD_CRF_FLOOR);

        // Starting one retry-step above the floor still terminates exactly at the floor with no duplicate
        // consecutive CRF.
        let mut cur_crf = super::HARD_CRF_FLOOR + 2.0;
        let mut crfs = Vec::new();
        for _ in 0..=super::MAX_RETRIES {
            crfs.push(cur_crf);
            let step = crate::closed_loop::adaptive_retry_step(target - 0.5, target - 0.5, target, false);
            let next_crf = (cur_crf - step).clamp(super::HARD_CRF_FLOOR, 52.0);
            if (next_crf as u32) >= (cur_crf as u32) {
                break;
            }
            cur_crf = next_crf;
        }
        for w in crfs.windows(2) {
            assert_ne!(w[0] as u32, w[1] as u32, "duplicate consecutive CRF encode detected");
        }
        assert_eq!(*crfs.last().unwrap(), super::HARD_CRF_FLOOR, "must terminate exactly at the floor");
    }

    #[test]
    fn high_mean_chunks_accept_minor_p5_dips() {
        let target = 94.0;
        // Mean well above the target with only a minor p5 dip: accepted on both attempt 0 and retries.
        assert!(super::would_accept(97.74, 90.90, true, 0, target, 1.0, 0, 30.0));
        assert!(super::would_accept(97.74, 90.90, true, 3, target, 1.0, 0, 30.0));
        // A p5 dipping to exactly target - 4 is the widened acceptance boundary: still accepted.
        assert!(super::would_accept(97.74, 90.0, true, 0, target, 1.0, 0, 30.0));
        // A p5 dipping below target - 4 is rejected even when the mean is high.
        assert!(!super::would_accept(97.74, 89.9, true, 0, target, 1.0, 0, 30.0));
        // Low-mean chunks keep the strict thresholds (attempt 0: -0.2, retries: 0).
        assert!(!super::would_accept(93.5, 93.5, true, 0, target, 1.0, 0, 30.0));
        assert!(!super::would_accept(93.5, 93.5, true, 3, target, 1.0, 0, 30.0));
    }

    #[test]
    fn whole_file_mk_generation_produces_valid_matroska() {
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> =
            Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));

        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source '{}' missing", input);
        let output = fixture_output("_codegen_test.mkv");

        // Mirror the app's default target-quality -> CRF mapping.
        let crf = crate::chunk_encode::quality_to_crf(90.0);
        let ok = crate::chunk_encode::encode_whole_file(&input, &input, &output, "libsvtav1", crf, &log, None, None, false, &crate::ffmpeg::HdrMetadata::default(), &[], 0, "copy", 0, &crate::stereo3d::Detection::off(), None, None);
        let dump = if !ok {
            log.lock().unwrap()
                .entries
                .iter()
                .map(|e| format!("{} {}", e.level.label(), e.msg))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            String::from("OK")
        };
        assert!(ok, "encode_whole_file failed (crf={})\n{}", crf, dump);

        let meta = std::fs::metadata(&output).expect("output file missing after encode");
        assert!((meta.len() as u64) > 10_000, "output too small: {} bytes", meta.len());

        // Full sequential decode of the generated MKV must complete without error — this is
        // the same start-to-finish path a player walks when it 'plays from t=0'.
        let ff = crate::embed::ffmpeg_path();
        let (dec_ok, _, _) = crate::ffmpeg::run_cmd(
            &[
                ff.to_string_lossy().into(),
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-i".into(),
                output.to_string(),
                "-f".into(),
                "null".into(),
                "-".into(),
            ],
            &log,
        );
        assert!(
            dec_ok,
            "full decode of '{}' returned non-zero; log:\n{}",
            output,
            log.lock().unwrap()
                .entries
                .iter()
            .map(|e| format!("{} {}", e.level.label(), e.msg))
            .collect::<Vec<_>>()
            .join("\n")
        );
    }

    #[test]
    fn cut_clip_detects_scene_boundaries() {
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> =
            Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source '{}' missing", input);

        let frames = crate::chunk_encode::probe_frames(&input, &log, None, None);
        assert!(!frames.is_empty(), "no frames parsed");

        // The active detector must now see real per-frame scores (not all-zero),
        // otherwise every clip would fall back to whole-file encoding.
        let scored = frames.iter().filter(|f| f.score >= 1.0).count();
        let max_score = frames.iter().fold(0.0f64, |m, f| m.max(f.score));
        assert!(scored > 0, "expected at least one frame with score >= 1.0; got {} (max={})", scored, max_score);

        // With real scores present the boundary finder must emit scene cuts.
        let fd = crate::chunk_encode::frame_duration_from_frames(&frames);
        let scenes = crate::chunk_encode::detect_scenes(&frames, fd);
        assert!(!scenes.is_empty(), "expected scene boundaries but got {}", scenes.len());
    }

    #[test]
    fn probe_frames_parses_file_with_bracketed_name() {
        // A filename containing [ ] must survive the lavfi movie= escaping: before the fix
        // ffprobe failed to parse the filter graph and returned zero frames.
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> =
            Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        let base = std::env::temp_dir().join(format!("chunk_encoder_brackets_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("Geronimo Stilton - 1x01 [WEBRip 1080p x264 AC3 ITA-ENG SUBS] Tiger.mp4");
        std::fs::copy(input, &target).expect("copy tA.mp4 to bracketed name");
        let frames = crate::chunk_encode::probe_frames(&target.to_string_lossy(), &log, None, None);
        assert!(!frames.is_empty(), "no frames parsed for bracketed filename");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn concat_list_uses_relative_filename_for_apostrophe_workdir() {
        // Regression test: workdirs whose names contain apostrophes/special chars used to emit
        // absolute paths into the concat list, which the demuxer mangled on the apostrophe. The
        // fix emits chunk-relative filenames (list.txt shares the workdir, so they resolve) and
        // only removes the workdir after a verified, non-empty final output.
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> =
            Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        let base = std::env::temp_dir().join(format!("chunk_encoder_concat_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        std::fs::create_dir_all(&base).unwrap();
        // Workdir name with an apostrophe (the realistic failure case).
        let wd = base.join(".av1_work_L'amore!");
        std::fs::create_dir_all(&wd).unwrap();
        let chunk = wd.join("chunk_0.mp4");
        std::fs::copy(input, &chunk).expect("copy tA.mp4 to chunk");

        // The generated list entry must be a clean relative filename: no workdir name, no backslashes.
        let line = super::concat_list_line(&chunk);
        assert_eq!(line, "file 'chunk_0.mp4'");
        assert!(!line.contains('\\'), "list entry must not contain backslashes");
        assert!(!line.contains("amore"), "workdir name must not leak into the list entry");

        // End-to-end: the real concat demuxer must accept the generated list and produce output.
        let list_path = wd.join("list.txt");
        std::fs::write(&list_path, line).unwrap();
        let combined = wd.join("combined_video.mkv");
        let ff = crate::embed::ffmpeg_path();
        let args = super::concat_args(&ff, &list_path, &combined);
        let (ok, _, stderr) = crate::ffmpeg::run_cmd(&args, &log);
        assert!(ok, "concat failed: {}", stderr);
        let len = std::fs::metadata(&combined).map(|m| m.len()).unwrap_or(0);
        assert!(len > 0, "concat produced empty output");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn reproduce_verify_chunk_paths() {
        use std::fs;
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        let wd_owner = super::new_workdir(&fixture_output("_repro_out.mp4"), &crate::ffmpeg::CmdLog::default());
        let wd = wd_owner.path.clone();
        let refp = wd.join("ref_repro_0.mp4");
        let encp = wd.join("enc_repro_0.mp4");
        for p in [refp.clone(), encp.clone()] {
            let _ = fs::remove_file(p);
        }
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> =
            Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let ok_ref = super::extract_reference(&input, 0.0, 52, refp.clone(), &log, None, None, 1, super::DEFAULT_SEEK_LOOKBACK_S);
        println!(
            "REF created? {} | ref_exists={}",
            ok_ref,
            std::fs::metadata(&refp).map(|m| m.is_file()).unwrap_or(false)
        );
        // Encode from the reference clip (no re-trim), mirroring the production path.
        super::encode_one(&refp.to_string_lossy(), "libsvtav1", 31, encp.clone(), &log, None, None, false, &crate::ffmpeg::HdrMetadata::default(), &[], 1, 0, false);
        println!("ENC enc_exists={}", std::fs::metadata(&encp).map(|m| m.is_file()).unwrap_or(false));
        match crate::quality::verify_chunk(
            &encp.to_string_lossy(),
            &refp.to_string_lossy(),
            crate::quality::MetricBackend::VmaF,
            false,
            &log,
            None,
            None,
            &wd,
            1,
            None,
            &[],
        ) {
            Ok(s) => println!("VERIFY OK mean={} p5={}", s.mean, s.p5),
            Err(e) => println!("VERIFY ERR {}", e),
        }
        wd_owner.finish();
    }

    #[test]
    fn run_chunked_end_to_end_produces_score_and_isolates_temp() {
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> =
            Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        // Drive scene detection exactly like the GUI/engine path does, then feed real ranges.
        let analysis = crate::chunk_encode::analyze(&input, &log, None, None).expect("pre-analysis failed");
        assert!(!analysis.scenes.is_empty(), "expected detected scenes for tA.mp4");
        // Validate the per-scene CRF path the engine now uses (crfs_at_base):
        // length must match scene count and every value stay within [CRF_FLOOR..=CRF_CEIL].
        {
            let probe_crfs = analysis.crfs_at_base(crate::chunk_encode::quality_to_crf(90.0) as f64);
            assert_eq!(probe_crfs.len(), analysis.scenes.len());
            for c in &probe_crfs {
                assert!((20..=48).contains(c), "scene crf out of bounds: {}", c);
            }
        }
        let initial_crf = crate::chunk_encode::quality_to_crf(90.0);
        let ranges: Vec<ChunkRange> = analysis.scenes.iter().map(|sc| ChunkRange {
            start_idx: sc.start_idx,
            end_idx: sc.end_idx,
            crf: initial_crf,
            duration_s: sc.duration_s,
            grain_level: 0,
            start_s: sc.start_s,
        }).collect();
        let backend = crate::quality::detect_metric_backend(&log);
        let output = fixture_output("_codegen_chunk_e2e.mp4");
        if std::fs::metadata(&output).is_ok() { let _ = std::fs::remove_file(&output); }
        let progress = Arc::new(Mutex::new(crate::ffmpeg::LiveProgress::new(ranges.len())));
        // Source average bitrate (bps) for the min-bitrate-floor check in run_chunked.
        let src_bps = crate::ffmpeg::probe_stream_info(&input, &log, None, None)
            .map(|s| {
                if s.avg_bitrate_bps > 0.0 { s.avg_bitrate_bps }
                else if s.duration > 0.0 { (s.size_bytes as f64 * 8.0) / s.duration }
                else { 0.0 }
            })
            .unwrap_or(0.0);

        let res = crate::chunk_encode::run_chunked(
            &input, &output, "libsvtav1", &ranges, &crate::chunk_encode::ChunkAnalysis { n_frames: 0, duration: 0.0, scenes: vec![] }, 90.0, src_bps / 1000.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false, &crate::ffmpeg::HdrMetadata::default(), backend, None, &log, progress.clone(), 2, 1, None, None, &[], crate::chunk_encode::DEFAULT_SEEK_LOOKBACK_S, "copy", 0, &crate::stereo3d::Detection::off(), &input, None, None,
        );
        let dump = log.lock().unwrap()
            .entries.iter().map(|e| format!("{} {}", e.level.label(), e.msg))
            .collect::<Vec<_>>().join("\n");
        assert!(res.ok, "run_chunked failed (panic-free?)\n{}", dump);
        assert!(std::fs::metadata(&output).is_ok(), "output file missing after chunked encode");
        // Scores vec must be sized to n and populated — this is the path that previously panicked.
        assert_eq!(res.scores.len(), ranges.len());
        assert!(!res.scores.iter().all(|s| s.is_none()), "no per-chunk VMAF scores recorded");
        // Full sequential decode of the joined output (same start-to-finish path a player walks).
        let ff = crate::embed::ffmpeg_path();
        let (dec_ok, _, _) = crate::ffmpeg::run_cmd(
            &[
                ff.to_string_lossy().into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
                "-i".into(), output.to_string(), "-f".into(), "null".into(), "-".into(),
            ], &log,
        );
        assert!(dec_ok, "full decode of '{}' returned non-zero; log:\n{}", output,
            log.lock().unwrap().entries.iter()
                .map(|e| format!("{} {}", e.level.label(), e.msg))
                .collect::<Vec<_>>().join("\n"));
    }

    #[test]
    fn run_chunked_resumes_from_cached_chunks() {
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> =
            Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        // Drive scene detection exactly like the GUI/engine path does.
        let analysis = crate::chunk_encode::analyze(&input, &log, None, None).expect("pre-analysis failed");
        assert!(!analysis.scenes.is_empty(), "expected detected scenes for tA.mp4");
        let initial_crf = crate::chunk_encode::quality_to_crf(90.0);
        let ranges: Vec<ChunkRange> = analysis.scenes.iter().map(|sc| ChunkRange {
            start_idx: sc.start_idx,
            end_idx: sc.end_idx,
            crf: initial_crf,
            duration_s: sc.duration_s,
            grain_level: 0,
            start_s: sc.start_s,
        }).collect();
        let backend = crate::quality::detect_metric_backend(&log);
        let output = fixture_output("_codegen_resume_test.mp4");
        if std::fs::metadata(&output).is_ok() { let _ = std::fs::remove_file(&output); }
        let src_bps = crate::ffmpeg::probe_stream_info(&input, &log, None, None)
            .map(|s| {
                if s.avg_bitrate_bps > 0.0 { s.avg_bitrate_bps }
                else if s.duration > 0.0 { (s.size_bytes as f64 * 8.0) / s.duration }
                else { 0.0 }
            })
            .unwrap_or(0.0);

        // Pre-populate the workdir with completed chunks + references, exactly as a previous
        // (cancelled) run would have left them: chunk_{idx}.mp4 / ref_{idx}.mp4.
        let wd = crate::embed::job_tmp_dir(std::path::Path::new(&output));
        std::fs::create_dir_all(&wd).ok();
        for (i, r) in ranges.iter().enumerate() {
            let canonical = wd.join(format!("chunk_{i}.mp4"));
            let refp = wd.join(format!("ref_{i}.mp4"));
            assert!(super::extract_reference(&input, r.start_s, r.end_idx.saturating_sub(r.start_idx), refp.clone(), &log, None, None, 1, super::DEFAULT_SEEK_LOOKBACK_S), "pre-reference failed for chunk {i}");
            assert!(super::encode_one(&refp.to_string_lossy(), "libsvtav1", initial_crf, canonical.clone(), &log, None, None, false, &crate::ffmpeg::HdrMetadata::default(), &[], 1, 0, false), "pre-encode failed for chunk {i}");
            assert!(std::fs::metadata(&canonical).map(|m| m.len()).unwrap_or(0) > 1024, "cached chunk too small");
        }
        // Write the matching job-state fingerprint so the resume run keeps (rather than clears) the cache.
        let state = super::current_job_state(&input, "libsvtav1", &[], 90.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false);
        let _ = std::fs::write(wd.join("state.json"), serde_json::to_string_pretty(&state.to_json()).unwrap());

        // Second run over the same ranges must resume from the cached chunks and produce valid output.
        let progress = Arc::new(Mutex::new(crate::ffmpeg::LiveProgress::new(ranges.len())));
        let res = crate::chunk_encode::run_chunked(
            &input, &output, "libsvtav1", &ranges, &crate::chunk_encode::ChunkAnalysis { n_frames: 0, duration: 0.0, scenes: vec![] }, 90.0, src_bps / 1000.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false, &crate::ffmpeg::HdrMetadata::default(), backend, None, &log, progress, 2, 1, None, None, &[], crate::chunk_encode::DEFAULT_SEEK_LOOKBACK_S, "copy", 0, &crate::stereo3d::Detection::off(), &input, None, None,
        );
        let dump = log.lock().unwrap()
            .entries.iter().map(|e| format!("{} {}", e.level.label(), e.msg))
            .collect::<Vec<_>>().join("\n");
        assert!(res.ok, "resume run failed\n{}", dump);
        assert!(std::fs::metadata(&output).is_ok(), "output file missing after resume run");
        let resume_lines = dump.lines().filter(|l| l.contains("Resuming from cached chunk")).count();
        assert_eq!(resume_lines, ranges.len(), "expected resume from every cached chunk, got {}/{}", resume_lines, ranges.len());
        // Full sequential decode of the joined output (same start-to-finish path a player walks).
        let ff = crate::embed::ffmpeg_path();
        let (dec_ok, _, _) = crate::ffmpeg::run_cmd(
            &[
                ff.to_string_lossy().into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
                "-i".into(), output.to_string(), "-f".into(), "null".into(), "-".into(),
            ], &log,
        );
        assert!(dec_ok, "full decode of '{}' returned non-zero; log:\n{}", output,
            log.lock().unwrap().entries.iter()
                .map(|e| format!("{} {}", e.level.label(), e.msg))
                .collect::<Vec<_>>().join("\n"));
    }

    #[test]
    fn job_state_round_trips_completed_chunks() {
        // state.json must survive a serialize/deserialize round-trip with the completed_chunks
        // ledger intact — this is what makes instant resume work across runs.
        let mut state = super::current_job_state(
            &fixture_input(), "libsvtav1", &[], 90.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false);
        state.completed_chunks.insert(0, super::VerifiedChunk { file_size: 12345, frames: 48, mean_score: 91.5, p5_score: 70.0, crf: 26.0, grain_level: 12 });
        let json = serde_json::to_string_pretty(&state).unwrap();
        let parsed: super::JobState = serde_json::from_str(&json).expect("deserialization failed");
        assert_eq!(parsed.completed_chunks.len(), 1);
        let rec = &parsed.completed_chunks[&0];
        assert_eq!(rec.file_size, 12345);
        assert_eq!(rec.frames, 48);
        assert!((rec.mean_score - 91.5).abs() < 1e-6);
        assert!((rec.p5_score - 70.0).abs() < 1e-6);
        assert!((rec.crf - 26.0).abs() < 1e-6);
        assert_eq!(rec.grain_level, 12);
        // The fingerprint (9 job-identity fields) must survive the round-trip too.
        assert!(parsed.matches_job_params(&state), "fingerprint must round-trip");
    }

    #[test]
    fn analysis_key_ignores_encode_params_but_tracks_target() {
        // The scene plan depends only on the source and the target: changing encoder,
        // preset, grain or 10-bit must not force a re-analysis (the workers apply those
        // per chunk), while a target or source change must.
        let a = super::current_job_state("/nowhere/src.mp4", "libsvtav1", &[], 94.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, true);
        let b = super::current_job_state("/nowhere/src.mp4", "libsvtav1e", &["-extra".into()], 94.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Auto, false);
        assert!(a.matches_analysis_key(&b), "encode params must not invalidate the scene plan");
        assert!(!a.matches_job_params(&b), "the full fingerprint still differs");
        let c = super::current_job_state("/nowhere/src.mp4", "libsvtav1", &[], 92.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, true);
        assert!(!a.matches_analysis_key(&c), "a target change must re-run the analysis");
        let d = super::current_job_state("/nowhere/other.mp4", "libsvtav1", &[], 94.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, true);
        assert!(!a.matches_analysis_key(&d), "a source change must re-run the analysis");
    }

    #[test]
    fn source_mtime_change_invalidates_resume_cache() {
        // An in-place edit that keeps the file size must still invalidate the cached
        // chunks: the fingerprint carries the source mtime next to the size.
        let dir = std::env::temp_dir().join(format!("chunk_enc_mtime_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("src.mp4");
        std::fs::write(&input, vec![7u8; 256]).unwrap();
        let before = super::current_job_state(input.to_str().unwrap(), "libsvtav1", &[], 90.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(&input, vec![7u8; 256]).unwrap();
        let after = super::current_job_state(input.to_str().unwrap(), "libsvtav1", &[], 90.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false);
        assert_eq!(before.input_size, after.input_size, "size must not change");
        assert_ne!(before.input_mtime, after.input_mtime, "mtime must move");
        assert!(!before.matches_job_params(&after), "same-size edit must invalidate the cache");
        let untouched = super::current_job_state(input.to_str().unwrap(), "libsvtav1", &[], 90.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false);
        assert!(after.matches_job_params(&untouched), "unchanged source must still resume");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_state_without_mtime_still_matches_and_scenes_round_trip() {
        let dir = std::env::temp_dir().join(format!("chunk_enc_legacy_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("src.mp4");
        std::fs::write(&input, vec![7u8; 256]).unwrap();
        let cur = super::current_job_state(input.to_str().unwrap(), "libsvtav1", &[], 90.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false);
        // A state.json written before the mtime field existed deserializes with 0 and must
        // keep resuming instead of forcing a full recompute after an upgrade.
        let mut legacy = cur.clone();
        legacy.input_mtime = 0;
        assert!(legacy.matches_job_params(&cur), "legacy state (no mtime) must still resume");
        // The scene plan is payload, not fingerprint: it persists and never invalidates.
        let mut with_scenes = cur.clone();
        with_scenes.scenes = vec![super::ChunkScene {
            start_idx: 0, end_idx: 10, complexity: 0.5, crf: 28,
            start_s: 0.0, end_s: 1.0, duration_s: 1.0, size_bytes: 100, bitrate_bps: 800.0,
        }];
        with_scenes.n_frames = 30;
        with_scenes.duration_s = 3.0;
        let json = serde_json::to_string(&with_scenes).unwrap();
        let back: super::JobState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.scenes.len(), 1);
        assert_eq!(back.n_frames, 30);
        assert!((back.duration_s - 3.0).abs() < 1e-9);
        assert!(back.matches_job_params(&cur), "scene plan is payload, not fingerprint");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_chunked_instant_resume_from_state_json() {
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> =
            Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        // Drive scene detection exactly like the GUI/engine path does.
        let analysis = crate::chunk_encode::analyze(&input, &log, None, None).expect("pre-analysis failed");
        assert!(!analysis.scenes.is_empty(), "expected detected scenes for tA.mp4");
        let initial_crf = crate::chunk_encode::quality_to_crf(90.0);
        let ranges: Vec<ChunkRange> = analysis.scenes.iter().map(|sc| ChunkRange {
            start_idx: sc.start_idx,
            end_idx: sc.end_idx,
            crf: initial_crf,
            duration_s: sc.duration_s,
            grain_level: 0,
            start_s: sc.start_s,
        }).collect();
        let backend = crate::quality::detect_metric_backend(&log);
        let output = fixture_output("_codegen_instant_resume_test.mp4");
        if std::fs::metadata(&output).is_ok() { let _ = std::fs::remove_file(&output); }
        let src_bps = crate::ffmpeg::probe_stream_info(&input, &log, None, None)
            .map(|s| {
                if s.avg_bitrate_bps > 0.0 { s.avg_bitrate_bps }
                else if s.duration > 0.0 { (s.size_bytes as f64 * 8.0) / s.duration }
                else { 0.0 }
            })
            .unwrap_or(0.0);

        // Pre-encode every chunk (no references needed — instant resume skips those) and record each
        // in the job-state ledger with its real on-disk size + expected frame count.
        let wd = crate::embed::job_tmp_dir(std::path::Path::new(&output));
        std::fs::create_dir_all(&wd).ok();
        for (i, r) in ranges.iter().enumerate() {
            let canonical = wd.join(format!("chunk_{i}.mp4"));
            let refp = wd.join(format!("ref_{i}.mp4"));
            assert!(super::extract_reference(&input, r.start_s, r.end_idx.saturating_sub(r.start_idx), refp.clone(), &log, None, None, 1, super::DEFAULT_SEEK_LOOKBACK_S), "pre-reference failed for chunk {i}");
            assert!(super::encode_one(&refp.to_string_lossy(), "libsvtav1", initial_crf, canonical.clone(), &log, None, None, false, &crate::ffmpeg::HdrMetadata::default(), &[], 1, 0, false), "pre-encode failed for chunk {i}");
            assert!(std::fs::metadata(&canonical).map(|m| m.len()).unwrap_or(0) > 1024, "cached chunk too small");
        }
        let mut state = super::current_job_state(&input, "libsvtav1", &[], 90.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false);
        for (i, r) in ranges.iter().enumerate() {
            let canonical = wd.join(format!("chunk_{i}.mp4"));
            let size = std::fs::metadata(&canonical).map(|m| m.len()).unwrap_or(0);
            let frames = r.end_idx.saturating_sub(r.start_idx);
            state.completed_chunks.insert(i, super::VerifiedChunk { file_size: size, frames, mean_score: 91.5, p5_score: 70.0, crf: r.crf as f64, grain_level: 0 });
        }
        super::JobState::save(&wd, &state, None);

        // Second run must take the instant-resume path for every chunk (no reference extraction, no
        // VMAF verification) and produce valid output.
        let progress = Arc::new(Mutex::new(crate::ffmpeg::LiveProgress::new(ranges.len())));
        let res = crate::chunk_encode::run_chunked(
            &input, &output, "libsvtav1", &ranges, &crate::chunk_encode::ChunkAnalysis { n_frames: 0, duration: 0.0, scenes: vec![] }, 90.0, src_bps / 1000.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false, &crate::ffmpeg::HdrMetadata::default(), backend, None, &log, progress, 2, 1, None, None, &[], crate::chunk_encode::DEFAULT_SEEK_LOOKBACK_S, "copy", 0, &crate::stereo3d::Detection::off(), &input, None, None,
        );
        let dump = log.lock().unwrap()
            .entries.iter().map(|e| format!("{} {}", e.level.label(), e.msg))
            .collect::<Vec<_>>().join("\n");
        assert!(res.ok, "instant-resume run failed\n{}", dump);
        assert!(std::fs::metadata(&output).is_ok(), "output file missing after instant-resume run");
        let instant_lines = dump.lines().filter(|l| l.contains("instant resume from state.json")).count();
        assert_eq!(instant_lines, ranges.len(), "expected instant resume for every chunk, got {}/{}", instant_lines, ranges.len());
        // No chunk should fall through to the verify-based resume path on a clean instant resume.
        let fallback_lines = dump.lines().filter(|l| l.contains("Resuming from cached chunk")).count();
        assert_eq!(fallback_lines, 0, "no chunk should go through the verify-based resume path");
    }

    #[test]
    fn grain_chunks_persist_real_vmaf_scores() {
        // With film-grain fixed, every chunk is verified against its reference and must persist a
        // real VMAF mean/p5 score in state.json — never the legacy 0.0 placeholder that the old
        // grain bypass produced.
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> =
            Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        let analysis = crate::chunk_encode::analyze(&input, &log, None, None).expect("pre-analysis failed");
        assert!(!analysis.scenes.is_empty(), "expected detected scenes for tA.mp4");
        let initial_crf = crate::chunk_encode::quality_to_crf(90.0);
        let ranges: Vec<ChunkRange> = analysis.scenes.iter().map(|sc| ChunkRange {
            start_idx: sc.start_idx,
            end_idx: sc.end_idx,
            crf: initial_crf,
            duration_s: sc.duration_s,
            grain_level: 0,
            start_s: sc.start_s,
        }).collect();
        let backend = crate::quality::detect_metric_backend(&log);
        let output = fixture_output("_codegen_grain_score_test.mp4");
        if std::fs::metadata(&output).is_ok() { let _ = std::fs::remove_file(&output); }
        let src_bps = crate::ffmpeg::probe_stream_info(&input, &log, None, None)
            .map(|s| {
                if s.avg_bitrate_bps > 0.0 { s.avg_bitrate_bps }
                else if s.duration > 0.0 { (s.size_bytes as f64 * 8.0) / s.duration }
                else { 0.0 }
            })
            .unwrap_or(0.0);

        let progress = Arc::new(Mutex::new(crate::ffmpeg::LiveProgress::new(ranges.len())));
        let res = crate::chunk_encode::run_chunked(
            &input, &output, "libsvtav1", &ranges, &crate::chunk_encode::ChunkAnalysis { n_frames: 0, duration: 0.0, scenes: vec![] }, 90.0, src_bps / 1000.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Fixed(4), false, &crate::ffmpeg::HdrMetadata::default(), backend, None, &log, progress, 2, 1, None, None, &[], crate::chunk_encode::DEFAULT_SEEK_LOOKBACK_S, "copy", 0, &crate::stereo3d::Detection::off(), &input, None, None,
        );
        let dump = log.lock().unwrap()
            .entries.iter().map(|e| format!("{} {}", e.level.label(), e.msg))
            .collect::<Vec<_>>().join("\n");
        assert!(res.ok, "grain encode run failed\n{}", dump);
        // No chunk may fall through to the legacy bypass (which skipped verification).
        let bypass_lines = dump.lines().filter(|l| l.contains("grain bypass - no strict loop")).count();
        assert_eq!(bypass_lines, 0, "grain chunks must not bypass verification");

        // Every grain chunk must carry a real (non-zero) VMAF score — the old bypass left it None/0.0.
        // These are exactly the values record_chunk persists to state.json.
        assert_eq!(res.scores.len(), ranges.len());
        for s in &res.scores {
            assert!(s.is_some(), "every grain chunk must have a measured VMAF score");
            let sc = s.as_ref().unwrap();
            assert!(sc.mean > 0.0, "mean_score must be a real VMAF score, got {}", sc.mean);
            assert!(sc.p5 > 0.0, "p5_score must be a real VMAF score, got {}", sc.p5);
        }
    }

    #[test]
    fn legacy_zero_score_chunks_are_reverified_on_resume() {
        // Chunks recorded with the legacy 0.0 placeholder (from old grain-bypass runs) must not be
        // trusted blindly on resume: they are re-verified on disk and their real mean/p5 scores are
        // persisted, so the overall video average never feeds 0.0.
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> =
            Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        let analysis = crate::chunk_encode::analyze(&input, &log, None, None).expect("pre-analysis failed");
        assert!(!analysis.scenes.is_empty(), "expected detected scenes for tA.mp4");
        let initial_crf = crate::chunk_encode::quality_to_crf(90.0);
        let ranges: Vec<ChunkRange> = analysis.scenes.iter().map(|sc| ChunkRange {
            start_idx: sc.start_idx,
            end_idx: sc.end_idx,
            crf: initial_crf,
            duration_s: sc.duration_s,
            grain_level: 0,
            start_s: sc.start_s,
        }).collect();
        let backend = crate::quality::detect_metric_backend(&log);
        let output = fixture_output("_codegen_legacy_zero_resume_test.mp4");
        if std::fs::metadata(&output).is_ok() { let _ = std::fs::remove_file(&output); }
        let src_bps = crate::ffmpeg::probe_stream_info(&input, &log, None, None)
            .map(|s| {
                if s.avg_bitrate_bps > 0.0 { s.avg_bitrate_bps }
                else if s.duration > 0.0 { (s.size_bytes as f64 * 8.0) / s.duration }
                else { 0.0 }
            })
            .unwrap_or(0.0);

        // Pre-encode every chunk plus its reference (as a cancelled run would leave them), then write
        // the job-state ledger with legacy 0.0 scores but correct sizes/frames.
        let wd = crate::embed::job_tmp_dir(std::path::Path::new(&output));
        std::fs::create_dir_all(&wd).ok();
        for (i, r) in ranges.iter().enumerate() {
            let canonical = wd.join(format!("chunk_{i}.mp4"));
            let refp = wd.join(format!("ref_{i}.mp4"));
            assert!(super::extract_reference(&input, r.start_s, r.end_idx.saturating_sub(r.start_idx), refp.clone(), &log, None, None, 1, super::DEFAULT_SEEK_LOOKBACK_S), "pre-reference failed for chunk {i}");
            assert!(super::encode_one(&refp.to_string_lossy(), "libsvtav1", initial_crf, canonical.clone(), &log, None, None, false, &crate::ffmpeg::HdrMetadata::default(), &[], 1, 0, false), "pre-encode failed for chunk {i}");
            assert!(std::fs::metadata(&canonical).map(|m| m.len()).unwrap_or(0) > 1024, "cached chunk too small");
        }
        let mut state = super::current_job_state(&input, "libsvtav1", &[], 90.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Fixed(4), false);
        for (i, r) in ranges.iter().enumerate() {
            let canonical = wd.join(format!("chunk_{i}.mp4"));
            let size = std::fs::metadata(&canonical).map(|m| m.len()).unwrap_or(0);
            let frames = r.end_idx.saturating_sub(r.start_idx);
            state.completed_chunks.insert(i, super::VerifiedChunk { file_size: size, frames, mean_score: 0.0, p5_score: 0.0, crf: r.crf as f64, grain_level: 4 });
        }
        super::JobState::save(&wd, &state, None);

        // Resume run with the same fixed grain level: every legacy-0.0 chunk must be re-verified and
        // re-persisted with a real score.
        let progress = Arc::new(Mutex::new(crate::ffmpeg::LiveProgress::new(ranges.len())));
        let res = crate::chunk_encode::run_chunked(
            &input, &output, "libsvtav1", &ranges, &crate::chunk_encode::ChunkAnalysis { n_frames: 0, duration: 0.0, scenes: vec![] }, 90.0, src_bps / 1000.0, crate::chunk_encode::MIN_BITRATE_FRACTION, FilmGrainMode::Fixed(4), false, &crate::ffmpeg::HdrMetadata::default(), backend, None, &log, progress, 2, 1, None, None, &[], crate::chunk_encode::DEFAULT_SEEK_LOOKBACK_S, "copy", 0, &crate::stereo3d::Detection::off(), &input, None, None,
        );
        let dump = log.lock().unwrap()
            .entries.iter().map(|e| format!("{} {}", e.level.label(), e.msg))
            .collect::<Vec<_>>().join("\n");
        assert!(res.ok, "legacy-zero resume run failed\n{}", dump);
        let legacy_lines = dump.lines().filter(|l| l.contains("legacy state.json entry")).count();
        assert_eq!(legacy_lines, ranges.len(), "expected legacy-entry path for every chunk, got {}/{}", legacy_lines, ranges.len());
        let resume_lines = dump.lines().filter(|l| l.contains("Resuming from cached chunk")).count();
        assert_eq!(resume_lines, ranges.len(), "expected resume from every cached chunk, got {}/{}", resume_lines, ranges.len());

        // Every legacy-0.0 chunk must now carry a real (non-zero) score — these are the values
        // record_chunk persists back into state.json after re-verification.
        assert_eq!(res.scores.len(), ranges.len());
        for s in &res.scores {
            assert!(s.is_some(), "every legacy chunk must have been re-verified and scored");
            let sc = s.as_ref().unwrap();
            assert!(sc.mean > 0.0, "mean_score must be re-verified and non-zero, got {}", sc.mean);
            assert!(sc.p5 > 0.0, "p5_score must be re-verified and non-zero, got {}", sc.p5);
        }
    }

    #[test]
    fn ssim_noise_metrics_parse_and_calibrate() {
        // A realistic per-frame SSIM stats line as emitted by `ssim=stats_file=-`.
        let text = "n:1 Y:0.953276 U:0.997206 V:0.996887 All:0.967866 (14.930368)";
        let metrics = super::parse_ssim_noise_metrics(text);
        assert_eq!(metrics.len(), 1);
        assert!((metrics[0] - ((1.0 - 0.967866) * 100.0)).abs() < 1e-6);
        // Empty / non-matching lines are ignored.
        assert!(super::parse_ssim_noise_metrics("").is_empty());
        assert!(super::parse_ssim_noise_metrics("n/a\nno score here").is_empty());

        // Calibration: below the light-noise threshold maps to off; band boundaries map linearly.
        assert_eq!(super::estimate_svtav1_grain(0.0), 0);
        assert_eq!(super::estimate_svtav1_grain(0.24), 0);
        assert_eq!(super::estimate_svtav1_grain(0.25), 4);
        assert_eq!(super::estimate_svtav1_grain(0.55), 10);
        assert_eq!(super::estimate_svtav1_grain(1.10), 20);
        assert_eq!(super::estimate_svtav1_grain(11.0), 35);
        assert_eq!(super::estimate_svtav1_grain(100.0), 35);

        // Percentile behavior.
        assert!((super::percentile_25(&[0.0, 0.2, 0.4, 0.6, 0.8]) - 0.2).abs() < 1e-9);
        assert_eq!(super::percentile_25(&[]), 0.0);
    }

    #[test]
    fn svtav1_params_grain_enabled_consistency() {
        // When grain is enabled, the film-grain parameter is always present (even at level 0) so
        // every chunk in a job carries an identical sequence-header structure after concat.
        let params = super::svtav1_params(&[], 4, &crate::ffmpeg::HdrMetadata::default(), 0, true);
        let joined = params.join(" ");
        assert!(joined.contains("film-grain=0"), "enabled grain must emit film-grain=0: {}", joined);
        assert!(joined.contains("film-grain-denoise=0"), "enabled grain must emit film-grain-denoise=0: {}", joined);

        // A non-zero level still emits the concrete value.
        let params = super::svtav1_params(&[], 4, &crate::ffmpeg::HdrMetadata::default(), 7, true);
        let joined = params.join(" ");
        assert!(joined.contains("film-grain=7"), "expected film-grain=7: {}", joined);

        // Disabled grain emits no film-grain parameter at all.
        let params = super::svtav1_params(&[], 4, &crate::ffmpeg::HdrMetadata::default(), 0, false);
        let joined = params.join(" ");
        assert!(!joined.contains("film-grain="), "disabled grain must omit film-grain: {}", joined);

        // A preset already carrying film-grain must have it overridden when enabled.
        let params = super::svtav1_params(&["-svtav1-params".into(), "film-grain=3".into()], 4, &crate::ffmpeg::HdrMetadata::default(), 5, true);
        let joined = params.join(" ");
        assert!(joined.contains("film-grain=5"), "enabled grain must override preset film-grain: {}", joined);
        assert!(!joined.contains("film-grain=3"), "old preset film-grain=3 must be replaced: {}", joined);
    }

    #[test]
    fn auto_worker_count_scales_with_resolution_and_threads() {
        // HD (< 2160p): more threads means more workers, capped at 8 (WORKER_OPTIONS max).
        assert_eq!(super::auto_worker_count(0, 1080), 1);
        assert_eq!(super::auto_worker_count(4, 1080), 1);
        assert_eq!(super::auto_worker_count(5, 1080), 2);
        assert_eq!(super::auto_worker_count(7, 1080), 2);
        assert_eq!(super::auto_worker_count(9, 1080), 3);
        assert_eq!(super::auto_worker_count(11, 1080), 3);
        assert_eq!(super::auto_worker_count(14, 1080), 3);
        assert_eq!(super::auto_worker_count(15, 1080), 4);
        assert_eq!(super::auto_worker_count(16, 1080), 4);
        assert_eq!(super::auto_worker_count(24, 1080), 4);
        assert_eq!(super::auto_worker_count(25, 1080), 8);
        assert_eq!(super::auto_worker_count(32, 1080), 8);
        // 4K (>= 2160p): fewer, heavier workers.
        assert_eq!(super::auto_worker_count(0, 2160), 1);
        assert_eq!(super::auto_worker_count(4, 2160), 1);
        assert_eq!(super::auto_worker_count(7, 2160), 1);
        assert_eq!(super::auto_worker_count(8, 2160), 1);
        assert_eq!(super::auto_worker_count(9, 2160), 2);
        assert_eq!(super::auto_worker_count(11, 2160), 2);
        assert_eq!(super::auto_worker_count(16, 2160), 2);
        assert_eq!(super::auto_worker_count(17, 2160), 3);
        assert_eq!(super::auto_worker_count(24, 2160), 3);
        assert_eq!(super::auto_worker_count(32, 2160), 6);
        assert_eq!(super::auto_worker_count(41, 2160), 8);
        // The result must always be within the UI worker options.
        for threads in [0usize, 4, 7, 11, 16, 32] {
            for height in [720u32, 1080, 2160, 4320] {
                let w = super::auto_worker_count(threads, height);
                assert!([0usize, 1, 2, 3, 4, 6, 8].contains(&w), "worker count {w} not in allowed options (threads={threads}, height={height})");
            }
        }
    }

    #[test]
    fn svtav1_params_enable_tune_zero_and_qm() {
        // No preset params: tune=0/enable-qm=1/qm-min=0 must be present exactly once.
        let params = super::svtav1_params(&[], 4, &crate::ffmpeg::HdrMetadata::default(), 0, false);
        let joined = params.join(" ");
        assert!(joined.contains("tune=0"), "tune=0 missing: {}", joined);
        assert!(joined.contains("enable-qm=1"), "enable-qm=1 missing: {}", joined);
        assert!(joined.contains("qm-min=0"), "qm-min=0 missing: {}", joined);
        assert_eq!(joined.matches("tune=").count(), 1, "tune=0 must appear exactly once: {}", joined);
        assert_eq!(joined.matches("enable-qm=").count(), 1, "enable-qm=1 must appear exactly once: {}", joined);
        assert_eq!(joined.matches("qm-min=").count(), 1, "qm-min=0 must appear exactly once: {}", joined);

        // With an existing -svtav1-params preset: same-key fragments are replaced, others preserved.
        let params = super::svtav1_params(&["-svtav1-params".into(), "tune=2:film-grain=5".into()], 4, &crate::ffmpeg::HdrMetadata::default(), 0, false);
        let joined = params.join(" ");
        assert!(joined.contains("tune=0"), "preset tune=2 must be replaced by tune=0: {}", joined);
        assert!(!joined.contains("tune=2"), "stale tune=2 must be removed: {}", joined);
        assert!(joined.contains("film-grain=5"), "existing film-grain=5 must be preserved: {}", joined);
        assert!(joined.contains("enable-qm=1"), "enable-qm=1 missing: {}", joined);
        assert!(joined.contains("qm-min=0"), "qm-min=0 missing: {}", joined);
    }

    #[test]
    fn concat_args_emit_mkv_with_igndts() {
        let ff = std::path::PathBuf::from("ffmpeg");
        let list = std::path::PathBuf::from("list.txt");
        let combined = std::path::PathBuf::from("combined_video.mkv");
        let args = super::concat_args(&ff, &list, &combined);
        let joined = args.join(" ");
        assert!(joined.contains("combined_video.mkv"), "intermediate must be mkv: {}", joined);
        assert!(joined.contains("-fflags"), "concat must set -fflags: {}", joined);
        assert!(joined.contains("+igndts"), "concat must set +igndts before -f concat: {}", joined);
        assert!(!joined.contains("+genpts"), "concat must not set output +genpts: {}", joined);
        assert!(joined.contains("-c"), "concat must use copy: {}", joined);
        assert!(joined.contains("copy"), "concat must use copy: {}", joined);
        // +igndts is an input flag and must precede the concat demuxer (-f concat).
        let igndts = joined.find("+igndts").expect("+igndts present");
        let f_concat = joined.find("-f concat").expect("-f concat present");
        assert!(igndts < f_concat, "+igndts must precede -f concat: {}", joined);
    }

    #[test]
    fn remux_args_setts_restamp_present_only_when_fps_known() {
        let ff = std::path::PathBuf::from("ffmpeg");
        let combined = std::path::PathBuf::from("combined_video.mkv");
        let mk = |fps: Option<(u32, u32)>| super::remux_args(&ff, &combined, "input.mp4", &[], "mp4", &crate::ffmpeg::HdrMetadata::default(), "out.mp4", "copy", 0, &[], None, false, &crate::stereo3d::Detection::off(), &[], &[], fps);
        let joined = mk(Some((24, 1))).join(" ");
        assert!(joined.contains("setts=pts=round(PTS):time_base=1/24:prescale=true"), "setts re-stamp missing: {}", joined);
        assert!(!mk(None).join(" ").contains("setts="), "setts must be absent when the fps probe failed");
    }

    #[test]
    fn remux_args_set_avoid_negative_ts_and_container_flags() {
        let ff = std::path::PathBuf::from("ffmpeg");
        let combined = std::path::PathBuf::from("combined_video.mkv");
        // MP4 output forces the mp4 muxer (no explicit -f) plus mov_text subtitle conversion.
        let args = super::remux_args(&ff, &combined, "input.mp4", &[], "mp4", &crate::ffmpeg::HdrMetadata::default(), "out.mp4", "copy", 0, &[], None, false, &crate::stereo3d::Detection::off(), &[], &[], None);
        let joined = args.join(" ");
        assert!(joined.contains("-avoid_negative_ts"), "remux must set -avoid_negative_ts: {}", joined);
        assert!(joined.contains("disabled"), "mp4 remux must disable make_zero (spurious video shift with audio): {}", joined);
        assert!(!joined.contains("make_zero"), "mp4 remux must not set make_zero: {}", joined);
        assert!(joined.contains("-map"), "remux must map video: {}", joined);
        assert!(joined.contains("0:v:0"), "remux must map 0:v:0: {}", joined);
        assert!(joined.contains("mov_text"), "mp4 remux must convert subtitles to mov_text: {}", joined);
        assert!(joined.contains("-start_at_zero"), "remux must set -start_at_zero: {}", joined);
        assert!(joined.contains("-max_interleave_delta"), "remux must set -max_interleave_delta: {}", joined);
        assert!(joined.contains("+faststart"), "mp4 remux must set -movflags +faststart: {}", joined);

        // MKV output forces the matroska muxer and skips subtitle conversion.
        let args = super::remux_args(&ff, &combined, "input.mp4", &[], "mkv", &crate::ffmpeg::HdrMetadata::default(), "out.mkv", "copy", 0, &[], None, false, &crate::stereo3d::Detection::off(), &[], &[], None);
        let joined = args.join(" ");
        assert!(joined.contains("matroska"), "mkv remux must force matroska muxer: {}", joined);
        assert!(joined.contains("make_zero"), "mkv remux must keep make_zero: {}", joined);
        assert!(!joined.contains("mov_text"), "mkv remux must not convert to mov_text: {}", joined);
        assert!(!joined.contains("+faststart"), "mkv remux must not set +faststart: {}", joined);

        // MKV with an external .srt: the extra input is attached and encoded per-stream as SRT
        // with language/title metadata and a forced disposition on the output sub stream.
        let ext = vec![
            crate::subtitles::ExternalSubtitle { path: std::path::PathBuf::from("input.it.srt"), language: "ita".into(), title: "Italiano".into(), forced: true },
        ];
        // Source has no audio and no embedded subs: the external sub is output stream 1.
        let args = super::remux_args(&ff, &combined, "input.mp4", &["-map".into(), "2:0".into()], "mkv", &crate::ffmpeg::HdrMetadata::default(), "out.mkv", "copy", 0, &ext, Some((0, 0)), true, &crate::stereo3d::Detection::off(), &[], &[], None);
        let joined = args.join(" ");
        assert!(joined.contains("-i input.it.srt"), "external sub must be an extra input: {}", joined);
        assert!(joined.contains("-c:1 srt"), "mkv external sub must encode per-stream srt: {}", joined);
        assert!(joined.contains("-metadata:s:s:0 language=ita"), "external sub language metadata: {}", joined);
        assert!(joined.contains("-metadata:s:s:0 title=Italiano"), "external sub title metadata: {}", joined);
        assert!(joined.contains("-disposition:s:0 forced"), "forced disposition: {}", joined);

        // WebM output: the external .srt is converted to WebVTT per-stream (the WebM muxer is
        // Matroska-based and carries the webvtt codec), with the same language/title metadata.
        let args = super::remux_args(&ff, &combined, "input.mp4", &["-map".into(), "2:0".into()], "webm", &crate::ffmpeg::HdrMetadata::default(), "out.webm", "copy", 0, &ext, Some((0, 0)), true, &crate::stereo3d::Detection::off(), &[], &[], None);
        let joined = args.join(" ");
        assert!(joined.contains("-c:1 webvtt"), "webm external sub must encode per-stream webvtt: {}", joined);
        assert!(joined.contains("-metadata:s:s:0 language=ita"), "webm external sub language metadata: {}", joined);
        assert!(joined.contains("-metadata:s:s:0 title=Italiano"), "webm external sub title metadata: {}", joined);

        // Opus audio override appends -c:a opus and -b:a with the chosen bitrate.
        let args = super::remux_args(&ff, &combined, "input.mp4", &[], "mp4", &crate::ffmpeg::HdrMetadata::default(), "out.mp4", "opus", 128000, &[], None, false, &crate::stereo3d::Detection::off(), &[], &[], None);
        let joined = args.join(" ");
        assert!(joined.contains("-c:a opus"), "opus remux must set -c:a opus: {}", joined);
        assert!(joined.contains("-b:a 128000"), "opus remux must set -b:a 128000: {}", joined);
    }

    #[test]
    fn remux_args_attach_external_audio_with_container_aware_transcode() {
        let ff = std::path::PathBuf::from("ffmpeg");
        let combined = std::path::PathBuf::from("combined_video.mkv");
        let audios = vec![
            crate::external_audio::ExternalAudio { path: std::path::PathBuf::from("input.it.ac3"), language: "ita".into(), title: "Italiano".into() },
            crate::external_audio::ExternalAudio { path: std::path::PathBuf::from("input.eng.dts"), language: "eng".into(), title: "English".into() },
        ];
        // MKV copy: both inputs are attached and the global -c copy carries them; only
        // language/title metadata is added (after the 1 embedded audio stream).
        let args = super::remux_args(&ff, &combined, "input.mp4", &["-map".into(), "1:a?".into(), "-map".into(), "2:a".into(), "-map".into(), "3:a".into()], "mkv", &crate::ffmpeg::HdrMetadata::default(), "out.mkv", "copy", 0, &[], Some((1, 0)), true, &crate::stereo3d::Detection::off(), &audios, &[true, false], None);
        let joined = args.join(" ");
        assert!(joined.contains("-i input.it.ac3"), "external audio must be an extra input: {}", joined);
        assert!(joined.contains("-i input.eng.dts"), "second external audio must be an extra input: {}", joined);
        assert!(joined.contains("-metadata:s:a:1 language=ita"), "external audio metadata after embedded: {}", joined);
        assert!(joined.contains("-metadata:s:a:2 title=English"), "second external audio title: {}", joined);
        assert!(!joined.contains("-c:a:"), "mkv copy needs no per-stream audio codec: {}", joined);

        // MP4 copy with 1 embedded audio: the dts track (not copy-safe) is transcoded to AAC
        // at global output index 1+1+1=3; the copy-safe ac3 track stays on the global copy.
        let args = super::remux_args(&ff, &combined, "input.mp4", &[], "mp4", &crate::ffmpeg::HdrMetadata::default(), "out.mp4", "copy", 0, &[], Some((1, 0)), true, &crate::stereo3d::Detection::off(), &audios, &[true, false], None);
        let joined = args.join(" ");
        assert!(joined.contains("-c:a:3 aac"), "dts must be transcoded to AAC at the shifted index: {}", joined);
        assert!(!joined.contains("-c:a:2 "), "ac3 is copy-safe and must not be re-encoded: {}", joined);

        // WebM copy: every external track is transcoded to libopus 128k.
        let args = super::remux_args(&ff, &combined, "input.mp4", &[], "webm", &crate::ffmpeg::HdrMetadata::default(), "out.webm", "copy", 0, &[], Some((0, 0)), true, &crate::stereo3d::Detection::off(), &audios, &[true, true], None);
        let joined = args.join(" ");
        assert!(joined.contains("-c:a:1 libopus"), "webm must transcode track 0: {}", joined);
        assert!(joined.contains("-b:a:1 128k"), "webm transcode bitrate: {}", joined);
        assert!(joined.contains("-c:a:2 libopus"), "webm must transcode track 1: {}", joined);

        // Opus mode: the global -c:a opus -b:a re-encodes the external tracks too; only the
        // metadata is added, no per-stream codec.
        let args = super::remux_args(&ff, &combined, "input.mp4", &[], "mp4", &crate::ffmpeg::HdrMetadata::default(), "out.mp4", "opus", 128000, &[], Some((0, 0)), true, &crate::stereo3d::Detection::off(), &audios, &[true, true], None);
        let joined = args.join(" ");
        assert!(joined.contains("-c:a opus"), "global opus override applies: {}", joined);
        assert!(joined.contains("-metadata:s:a:0 language=ita"), "opus mode keeps the metadata: {}", joined);
        assert!(!joined.contains("-c:a:"), "no per-stream audio codec in opus mode: {}", joined);
    }

    #[test]
    fn remux_args_propagate_3d_stereo_metadata_and_aspect() {
        let ff = std::path::PathBuf::from("ffmpeg");
        let combined = std::path::PathBuf::from("combined_video.mkv");

        // SBS detection: stereo_mode=side_by_side_left on the output video stream.
        let sbs = crate::stereo3d::Detection {
            layout: crate::stereo3d::StereoLayout::Sbs, half: true,
            sar: None, aspect: None, evidence: "test".into(),
        };
        let args = super::remux_args(&ff, &combined, "input.mkv", &[], "mkv", &crate::ffmpeg::HdrMetadata::default(), "out.mkv", "copy", 0, &[], None, false, &sbs, &[], &[], None);
        let joined = args.join(" ");
        // MKV carries the native StereoMode element: numeric value 1 = side-by-side.
        assert!(joined.contains("-metadata:s:v:0 stereo_mode=1"), "SBS mkv remux must set the StereoMode element: {}", joined);
        assert!(!joined.contains("-aspect "), "no -aspect when SAR is trivial: {}", joined);

        // TAB detection with an anamorphic SAR: stereo_mode=top_bottom_left AND -aspect DAR.
        let tab = crate::stereo3d::Detection {
            layout: crate::stereo3d::StereoLayout::Tab, half: false,
            sar: Some((4, 3)), aspect: Some("1.777778".into()), evidence: "test".into(),
        };
        let args = super::remux_args(&ff, &combined, "input.mkv", &[], "mp4", &crate::ffmpeg::HdrMetadata::default(), "out.mp4", "copy", 0, &[], None, false, &tab, &[], &[], None);
        let joined = args.join(" ");
        assert!(joined.contains("-metadata:s:v:0 stereo_mode=top_bottom_left"), "TAB remux must set stereo_mode tag: {}", joined);
        assert!(joined.contains("-aspect 1.777778"), "TAB remux must preserve the display aspect: {}", joined);

        // 2D / off: neither flag appears.
        let args = super::remux_args(&ff, &combined, "input.mkv", &[], "mkv", &crate::ffmpeg::HdrMetadata::default(), "out.mkv", "copy", 0, &[], None, false, &crate::stereo3d::Detection::off(), &[], &[], None);
        let joined = args.join(" ");
        assert!(!joined.contains("stereo_mode"), "2D remux must not set stereo_mode: {}", joined);
        assert!(!joined.contains("-aspect"), "2D remux must not set -aspect: {}", joined);
    }

    #[test]
    fn remux_args_carry_mvc_stereo_metadata_and_aspect() {
        // An MVC source stacked to Full-SBS yields stereo_mode=1 plus the SAR-derived DAR.
        let (layout, w, h, sar) = crate::mvc::mvc_geometry(1920, 1080, crate::stereo3d::Stereo3dSetting::Auto).unwrap();
        let det = crate::stereo3d::Detection {
            layout, half: false, sar: Some(sar),
            aspect: crate::stereo3d::compute_aspect(w, h, Some(sar)),
            evidence: "mvc".into(),
        };
        let ff = std::path::PathBuf::from("ffmpeg");
        let combined = std::path::PathBuf::from("combined.mkv");
        let args = super::remux_args(&ff, &combined, "in.mkv", &[], "mkv", &crate::ffmpeg::HdrMetadata::default(), "out.mkv", "copy", 0, &[], None, false, &det, &[], &[], None);
        let joined = args.join(" ");
        assert!(joined.contains("-metadata:s:v:0 stereo_mode=1"), "MVC SBS remux must set the StereoMode element: {}", joined);
        assert!(joined.contains("-aspect 1.777778"), "MVC remux must preserve the 16:9 display aspect: {}", joined);
    }

    #[test]
    fn unique_physical_core_count_parses_proc_cpuinfo() {
        // A real 4-core single-socket system (no HT): each processor block has a distinct
        // (physical id, core id). The old code counted unique `physical id` values (sockets)
        // and returned 1 here; the fixed parser must return the physical core count (4).
        let four_core = "processor\t: 0\ncore id\t: 0\nphysical id\t: 0\nsiblings\t: 4\nprocessor\t: 1\ncore id\t: 1\nphysical id\t: 0\nsiblings\t: 4\nprocessor\t: 2\ncore id\t: 2\nphysical id\t: 0\nsiblings\t: 4\nprocessor\t: 3\ncore id\t: 3\nphysical id\t: 0\nsiblings\t: 4\n";
        assert_eq!(super::unique_physical_core_count(four_core), 4, "must count distinct (physical id, core id) pairs");

        // A hypervisor/VM where every vCPU reports the same `core id : 0`: only one distinct pair,
        // so the caller falls back to available_parallelism() (see physical_core_count).
        let vm_zero_core_id = "processor\t: 0\ncore id\t: 0\nphysical id\t: 0\nprocessor\t: 1\ncore id\t: 0\nphysical id\t: 0\nprocessor\t: 2\ncore id\t: 0\nphysical id\t: 0\nprocessor\t: 3\ncore id\t: 0\nphysical id\t: 0\n";
        assert_eq!(super::unique_physical_core_count(vm_zero_core_id), 1, "all-zero core ids collapse to a single pair");

        // A VM that omits `core id` entirely: no complete (physical id, core id) pairs at all.
        let vm_no_core_id = "processor\t: 0\nphysical id\t: 0\nprocessor\t: 1\nphysical id\t: 0\n";
        assert_eq!(super::unique_physical_core_count(vm_no_core_id), 0, "missing core id yields no pairs");
    }

    #[test]
    fn pre_extract_references_skips_trusted_and_reuses_existing() {
        let base = std::env::temp_dir().join(format!("chunk_encoder_ref_test_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        std::fs::create_dir_all(&base).unwrap();

        // Chunk 0 is trusted: its on-disk file size matches the state.json record.
        let chunk0 = base.join("chunk_0.mp4");
        std::fs::write(&chunk0, vec![0u8; 2000]).unwrap();
        let log: crate::ffmpeg::CmdLog = Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        // Chunk 1 has an existing reference clip with the full frame range and must be
        // reused as-is (the frame-count validation accepts it without re-extraction).
        let ref1 = base.join("ref_1.mp4");
        assert!(super::extract_reference(&fixture_input(), 1.0, 10, ref1.clone(), &log, None, None, 1, super::DEFAULT_SEEK_LOOKBACK_S), "fixture must yield chunk 1's reference");
        let ref1_bytes = std::fs::read(&ref1).unwrap();

        let ranges = vec![
            ChunkRange { start_idx: 0, end_idx: 10, crf: 30, duration_s: 1.0, grain_level: 0, start_s: 0.0 },
            ChunkRange { start_idx: 10, end_idx: 20, crf: 30, duration_s: 1.0, grain_level: 0, start_s: 1.0 },
            ChunkRange { start_idx: 20, end_idx: 30, crf: 30, duration_s: 1.0, grain_level: 0, start_s: 2.0 },
        ];
        let job_state = super::current_job_state(&fixture_input(), "libsvtav1", &[], 90.0, super::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false);
        let mut job_state = job_state;
        job_state.completed_chunks.insert(0, super::VerifiedChunk { file_size: 2000, frames: 10, mean_score: 90.0, p5_score: 80.0, crf: 30.0, grain_level: 0 });
        let job_state = Arc::new(Mutex::new(job_state));

        let progress = Arc::new(Mutex::new(crate::ffmpeg::LiveProgress::new(3)));
        let extracted = super::pre_extract_references(&fixture_input(), &ranges, &base, &job_state, &log, "", None, None, 1, super::DEFAULT_SEEK_LOOKBACK_S, progress);
        assert_eq!(extracted, 1, "only chunk 2's reference should be newly extracted (got {extracted})");
        assert!(!base.join("ref_0.mp4").exists(), "trusted chunk 0 must not get a new reference");
        assert!(base.join("ref_1.mp4").exists(), "existing reference for chunk 1 must be reused");
        assert_eq!(std::fs::read(&ref1).unwrap(), ref1_bytes, "reused reference must stay unmodified");
        assert!(base.join("ref_2.mp4").exists(), "chunk 2 reference must be extracted");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pre_extract_references_replaces_truncated_reference() {
        let base = std::env::temp_dir().join(format!("chunk_encoder_reftrunc_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        std::fs::create_dir_all(&base).unwrap();
        // A reference killed by a Cancel stays on disk above the 1 KB trust threshold but
        // decodes too few frames: it must not be reused as-is, or the encode verifies
        // against a short/misaligned reference and burns the retry loop.
        let ref0 = base.join("ref_0.mp4");
        std::fs::write(&ref0, vec![7u8; 3000]).unwrap();
        let ranges = vec![
            ChunkRange { start_idx: 0, end_idx: 10, crf: 30, duration_s: 1.0, grain_level: 0, start_s: 0.0 },
        ];
        let job_state = super::current_job_state(&fixture_input(), "libsvtav1", &[], 90.0, super::MIN_BITRATE_FRACTION, FilmGrainMode::Off, false);
        let job_state = Arc::new(Mutex::new(job_state));
        let log: crate::ffmpeg::CmdLog = Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let progress = Arc::new(Mutex::new(crate::ffmpeg::LiveProgress::new(1)));
        let extracted = super::pre_extract_references(&fixture_input(), &ranges, &base, &job_state, &log, "", None, None, 1, super::DEFAULT_SEEK_LOOKBACK_S, progress);
        assert_eq!(extracted, 1, "the truncated reference must be re-extracted");
        let frames = super::probe_chunk_frame_count(&ref0, &log).unwrap_or(0);
        assert_eq!(frames, 10, "re-extracted reference must hold the full frame range");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn get_video_packets_parses_fixture_sizes() {
        let log: crate::ffmpeg::CmdLog = Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let pkts = crate::analyze::get_video_packets(&fixture_input(), &log, None, None);
        assert!(!pkts.is_empty(), "fixture must yield video packets (csv parse path)");
        assert!(pkts.iter().all(|(pt, sz)| *pt >= 0.0 && *sz > 0), "csv fields must parse to sane pts/size");
    }

    #[test]
    fn reference_extraction_args_use_two_stage_fast_seek() {
        let out = std::path::PathBuf::from("ref_2.mp4");
        let args = super::reference_extraction_args("in.mp4", 0.833333, 10, 10.0, 1, &out);
        let joined = args.join(" ");
        // Exactly two -ss flags: the coarse (input-side, container-index) seek must precede -i,
        // the fine (output-side) seek must follow it.
        let ss_positions: Vec<usize> = args.iter().enumerate().filter(|(_, a)| a.as_str() == "-ss").map(|(i, _)| i).collect();
        assert_eq!(ss_positions.len(), 2, "two-stage seek expected: {}", joined);
        let i_pos = args.iter().position(|a| a.as_str() == "-i").unwrap();
        assert!(ss_positions[0] < i_pos && ss_positions[1] > i_pos, "coarse -ss before -i, fine -ss after: {}", joined);
        assert!(joined.contains("-frames:v 10"), "exact frame count must be requested: {}", joined);
        assert!(joined.contains("-c:v libx264"), "lossless codec: {}", joined);
        assert!(joined.contains("-crf 0"), "crf 0: {}", joined);
        assert!(joined.contains("-preset ultrafast"), "ultrafast preset: {}", joined);
        assert!(joined.contains("-an"), "video only: {}", joined);
        assert!(joined.contains("ref_2.mp4"), "output path: {}", joined);
    }

    #[test]
    fn reference_extraction_args_use_exact_seek_without_fast_input() {
        let out = std::path::PathBuf::from("ref_exact.mp4");
        // Exact-seek extraction must use a single output-side -ss (no fast input-side -ss before -i),
        // so the first frame lands exactly on start_s even when the container has PTS discontinuities.
        let args = super::reference_extraction_args_exact_seek("in.mp4", 10.0, 30, 4, &out);
        let joined = args.join(" ");
        // Exactly one -ss, and it must come AFTER -i (output-side seek only).
        let ss_positions: Vec<usize> = args.iter().enumerate().filter(|(_, a)| a.as_str() == "-ss").map(|(i, _)| i).collect();
        assert_eq!(ss_positions.len(), 1, "single output-side seek expected: {}", joined);
        let i_pos = args.iter().position(|a| a.as_str() == "-i").unwrap();
        assert!(ss_positions[0] > i_pos, "-ss must be output-side (after -i): {}", joined);
        assert!(joined.contains("-ss 10.000000"), "exact seek to the chunk's first frame: {}", joined);
        assert!(joined.contains("-frames:v 30"), "exact frame count must be requested: {}", joined);
        assert!(joined.contains("-c:v libx264"), "lossless codec: {}", joined);
        assert!(joined.contains("-crf 0"), "crf 0: {}", joined);
        assert!(joined.contains("-preset ultrafast"), "ultrafast preset: {}", joined);
        assert!(joined.contains("-an"), "video only: {}", joined);
        assert!(joined.contains("ref_exact.mp4"), "output path: {}", joined);
    }

    #[test]
    fn reextract_reference_fallback_trigger_condition() {
        // The fallback triggers when the initial encoded quality is abnormally low: mean < 65.0 or p5 < 20.0.
        assert!(super::should_reextract_reference(64.9, 90.0), "low mean alone must trigger");
        assert!(super::should_reextract_reference(80.0, 19.9), "low p5 alone must trigger");
        assert!(super::should_reextract_reference(50.0, 10.0), "both low must trigger");
        assert!(!super::should_reextract_reference(70.0, 80.0), "good score must not trigger");
        assert!(!super::should_reextract_reference(100.0, 95.0), "strong score must not trigger");
        // Boundary values: exactly at the thresholds does not trigger (strictly below).
        assert!(!super::should_reextract_reference(65.0, 65.0), "boundary mean must not trigger");
        assert!(!super::should_reextract_reference(90.0, 20.0), "boundary p5 must not trigger");
    }

    #[test]
    fn reference_extraction_args_seek_calculation() {
        let out = std::path::PathBuf::from("ref_3.mp4");
        // The chunk starts at t=3.333333s and the lookback (10.0s) exceeds that, so the coarse seek
        // clamps to 0 and the fine seek covers the whole offset.
        let args = super::reference_extraction_args("in.mp4", 3.333333, 30, 10.0, 4, &out);
        let joined = args.join(" ");
        assert!(joined.contains("-ss 0.000000"), "coarse seek must clamp to 0 for early chunks: {}", joined);
        assert!(joined.contains("-ss 3.333333"), "fine seek must be exact: {}", joined);
        assert!(joined.contains("-frames:v 30"), "frame count must be requested: {}", joined);
        // The chunk starts at t=40s: coarse seek jumps to t-10s, fine seek stays 10s.
        let args = super::reference_extraction_args("in.mp4", 40.0, 30, 10.0, 4, &out);
        let joined = args.join(" ");
        assert!(joined.contains("-ss 30.000000"), "coarse seek must be start-lookback: {}", joined);
        assert!(joined.contains("-ss 10.000000"), "fine seek must be the remaining offset: {}", joined);
    }

    #[test]
    fn aggregate_chunk_quality_weights_by_frame_count() {
        use crate::quality::ChunkScore;
        // Chunk 0 covers 10 frames (0..10) with a strong score; chunk 1 covers 20 frames (10..30) with a weaker
        // score. The frame-weighted mean must be 70.0, not the unweighted average of (90 + 60) / 2 = 75.0, proving the
        // result is weighted by each chunk's temporal extent.
        let scores = vec![
            Some(ChunkScore { mean: 90.0, p5: 80.0 }),
            Some(ChunkScore { mean: 60.0, p5: 50.0 }),
        ];
        let ranges = vec![
            ChunkRange { start_idx: 0, end_idx: 10, crf: 30, duration_s: 1.0, grain_level: 0, start_s: 0.0 },
            ChunkRange { start_idx: 10, end_idx: 30, crf: 30, duration_s: 1.0, grain_level: 0, start_s: 1.0 },
        ];
        let (mean, p5) = super::aggregate_chunk_quality(&scores, &ranges);
        assert!((mean - 70.0).abs() < 1e-9, "weighted mean should be 70.0, got {}", mean);
        assert!((p5 - 60.0).abs() < 1e-9, "weighted p5 should be 60.0, got {}", p5);
    }

    #[test]
    fn aggregate_chunk_quality_ignores_missing_and_zero_frame_chunks() {
        use crate::quality::ChunkScore;
        // A None score must not contribute at all; a zero-frame chunk must not divide by zero.
        let scores = vec![Some(ChunkScore { mean: 90.0, p5: 80.0 }), None];
        let ranges = vec![
            ChunkRange { start_idx: 0, end_idx: 10, crf: 30, duration_s: 1.0, grain_level: 0, start_s: 0.0 },
            ChunkRange { start_idx: 10, end_idx: 20, crf: 30, duration_s: 1.0, grain_level: 0, start_s: 1.0 },
        ];
        let (mean, p5) = super::aggregate_chunk_quality(&scores, &ranges);
        assert!((mean - 90.0).abs() < 1e-9, "only the verified chunk should count, got {}", mean);
        assert!((p5 - 80.0).abs() < 1e-9, "only the verified chunk should count, got {}", p5);

        assert_eq!(super::aggregate_chunk_quality(&[], &[]), (0.0, 0.0));
    }

    #[test]
    fn fixed_interval_boundaries_splits_at_real_pts() {
        // 30 fps video, 30 s long → fixed 12 s chunks must land boundaries on frame 360 and 720.
        let frames: Vec<FrameData> = (0..900)
            .map(|i| FrameData { pts: i as f64 / 30.0, size_bytes: 0, si: 0.5, ti: 0.5, score: 0.0 })
            .collect();
        assert_eq!(super::fixed_interval_boundaries(&frames, 12.0), vec![360, 720], "boundaries must fall on 12s frame multiples");
    }

    #[test]
    fn fixed_interval_boundaries_short_video_no_split() {
        // A 5 s video (< 12 s chunk) cannot be split and returns no internal boundaries.
        let frames: Vec<FrameData> = (0..150)
            .map(|i| FrameData { pts: i as f64 / 30.0, size_bytes: 0, si: 0.5, ti: 0.5, score: 0.0 })
            .collect();
        assert!(super::fixed_interval_boundaries(&frames, 12.0).is_empty(), "short video must not be split");
    }

    #[test]
    fn fixed_interval_boundaries_edge_cases() {
        // Fewer than two frames or a non-positive chunk size never yields a boundary.
        let single = vec![FrameData { pts: 0.0, size_bytes: 0, si: 0.5, ti: 0.5, score: 0.0 }];
        assert!(super::fixed_interval_boundaries(&single, 12.0).is_empty());
        assert!(super::fixed_interval_boundaries(&[], 12.0).is_empty());
        assert!(super::fixed_interval_boundaries(&single, 0.0).is_empty());
    }

    #[test]
    fn low_threshold_retry_catches_soft_cuts() {
        // Every frame scores below the default threshold (4.0) but above half of it (2.0), so the
        // default pass finds no cuts while the half-threshold retry must recover them.
        let frames: Vec<FrameData> = (0..300)
            .map(|i| FrameData { pts: i as f64 / 30.0, size_bytes: 0, si: 0.5, ti: 0.5, score: 3.0 })
            .collect();
        assert!(super::detect_scenes(&frames, 1.0 / 30.0).is_empty(), "default threshold must ignore 3.0 scores");
        let at_half = super::detect_scenes_at(&frames, 1.0 / 30.0, 2.0);
        assert!(!at_half.is_empty(), "half-threshold pass must detect the soft cuts");
    }

    #[test]
    fn stderr_excerpt_prefers_notable_lines() {
        let raw = "line one\n[info] ok\nERROR: something failed\ntail a\ntail b\n";
        let ex = super::stderr_excerpt(raw, 5);
        assert!(ex.contains("ERROR: something failed"), "notable error line must be included: {}", ex);
        assert!(!ex.contains("line one"), "unrelated normal line should not fill the excerpt");
    }

    #[test]
    fn stderr_excerpt_falls_back_to_tail_when_no_errors() {
        let raw = "a\nb\nc\nd\ne\n";
        let ex = super::stderr_excerpt(raw, 2);
        assert_eq!(ex, "d\ne", "without notable lines only the tail may be returned: {}", ex);
    }
}
