use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

/// Color-coded log entry for the GUI console.
#[derive(Debug, Clone)]
pub struct LogEntry { pub msg: String, pub level: LogLevel, pub id: u64, pub ts_ms: u64 }

/// Format a unix-millis timestamp as local wall clock "HH:MM:SS.mmm" (DST-aware) for the log
/// line prefixes. Falls back to a raw "+Nms" marker when the clock is out of range.
pub fn fmt_log_ts(ts_ms: u64) -> String {
    let secs = (ts_ms / 1000) as i64;
    let ms = ts_ms % 1000;
    match time::OffsetDateTime::from_unix_timestamp(secs) {
        Ok(dt) => {
            let off = time::UtcOffset::local_offset_at(dt).unwrap_or(time::UtcOffset::UTC);
            let local = dt.to_offset(off);
            format!("{:02}:{:02}:{:02}.{:03}", local.hour(), local.minute(), local.second(), ms)
        }
        Err(_) => format!("+{ts_ms}ms"),
    }
}

#[derive(Debug, Clone, PartialEq, Copy)]
pub enum LogLevel { Info, Warning, Retry, Error, Success }

impl LogLevel {
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            LogLevel::Info => "INFO",
            LogLevel::Warning => "WARN",
            LogLevel::Retry => "RETRY",
            LogLevel::Error => "ERR ",
            LogLevel::Success => "OK  ",
        }
    }
}

/// Thread-safe in-memory log store backing the GUI console.
#[derive(Default)]
pub struct LogStore {
    pub entries: VecDeque<LogEntry>,
    /// Monotonically increasing id assigned on push (never reset on clear/take) so that
    /// save_job_log can append only the entries it has not written to a file yet.
    next_id: u64,
    /// Maximum entry id already written to each per-job log file (for save_job_log dedup).
    written_to: HashMap<std::path::PathBuf, u64>,
}

impl LogStore {
    pub fn push(&mut self, level: LogLevel, msg: &str) {
        if self.entries.len() > 500 {
            let mut drop = (self.entries.len() - 500).max(1);
            while drop > 0 && !self.entries.is_empty() {
                self.entries.pop_front();
                drop -= 1;
            }
        }
        self.next_id += 1;
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.entries.push_back(LogEntry { msg: msg.to_string(), level, id: self.next_id, ts_ms });
    }
}

// Type alias: thread-shared log used across all modules and spawned threads.
pub type CmdLog = Arc<Mutex<LogStore>>;

pub fn clear_log(log: &CmdLog) {
    let mut s = log.lock().unwrap();
    s.entries.clear();
}

pub fn drain_dirty(log: &CmdLog) -> bool {
    let s = log.lock().unwrap();
    !s.entries.is_empty()
}

/// Takes and returns all pending log entries (headless CLI mode streams these to stdout).
pub fn take_entries(log: &CmdLog) -> Vec<LogEntry> {
    let mut s = log.lock().unwrap();
    std::mem::take(&mut s.entries).into_iter().collect()
}

pub fn log_push(log: &CmdLog, msg: String) {
    let mut s = log.lock().unwrap();
    s.push(LogLevel::Info, &msg);
}
pub fn log_warning(log: &CmdLog, msg: String) {
    let mut s = log.lock().unwrap();
    s.push(LogLevel::Warning, &msg);
}
pub fn log_error(log: &CmdLog, msg: String) {
    let mut s = log.lock().unwrap();
    s.push(LogLevel::Error, &msg);
}
pub fn log_retry(log: &CmdLog, msg: String) {
    let mut s = log.lock().unwrap();
    s.push(LogLevel::Retry, &msg);
}
pub fn log_success(log: &CmdLog, msg: String) {
    let mut s = log.lock().unwrap();
    s.push(LogLevel::Success, &msg);
}

/// Per-job log file path: `<output_path>.log` next to the output file itself
/// (e.g. `Episode.mkv` -> `Episode.mkv.log`).
pub fn job_log_path(output_path: &std::path::Path) -> std::path::PathBuf {
    let p = std::path::Path::new(output_path);
    let name = match p.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => p.to_string_lossy().into_owned(),
    };
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(format!("{name}.log")),
        _ => std::path::PathBuf::from(format!("{name}.log")),
    }
}

/// Persist every log entry for a job to `<output_path>.log` (created as needed, appended when
/// the file already exists). Non-fatal: missing parents and I/O errors are ignored so log
/// writing never interrupts an encode. Entries already written to this file are skipped so a
/// batch queue writes each job's own lines to its own log exactly once.
pub fn save_job_log(log: &CmdLog, output_path: &str) {
    let path = job_log_path(std::path::Path::new(output_path));
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    let mut file = match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let mut s = log.lock().unwrap();
    let mut max_written = s.written_to.get(&path).copied().unwrap_or(0);
    for e in &s.entries {
        if e.id > max_written {
            // Timestamp every saved line (local wall clock, same format as the console
            // prefixes): the job log is the forensic artifact, and phase timing (analysis
            // vs encode vs check) is only reconstructable from it when lines carry a clock.
            let _ = writeln!(file, "{} {}", fmt_log_ts(e.ts_ms), e.msg);
            max_written = e.id;
        }
    }
    s.written_to.insert(path, max_written);
}

/// True when the log line is a raw ffmpeg/ffprobe command invocation (the full executable
/// path as first token followed by arguments), as logged by `run_cmd_cancelled`. Status lines
/// such as `[CHUNK ...]`, `[CONCAT]`, warnings and errors start with their tag instead.
pub fn is_ffmpeg_command_line(msg: &str) -> bool {
    let toks: Vec<&str> = msg.split_whitespace().collect();
    let is_exe = |t: &str| {
        let base = t.rsplit(['/', '\\']).next().unwrap_or(t).to_lowercase();
        let stem = base.strip_suffix(".exe").unwrap_or(&base);
        stem == "ffmpeg" || stem == "ffprobe" || stem == "vmaf"
    };
    match toks.first() {
        // Bare invocation: "ffmpeg -hide_banner ..." (executable basename, then an argument).
        Some(first) if is_exe(first) && !first.contains('/') && !first.contains('\\') => {
            return toks.get(1).map(|t| t.starts_with('-')).unwrap_or(false);
        }
        // Executable as first token with a path (no spaces in the path).
        Some(first) if is_exe(first) => return true,
        _ => {}
    }
    // Paths WITH spaces: the executable basename lands on a later token
    // (e.g. ".../chunk-encoder-v0.99.5-linux (copy 1)/bin/ffprobe ..."). Accept it when it
    // is a path token and no argument dash precedes it, so status lines that merely mention
    // ffmpeg in prose stay unhidden.
    for (i, t) in toks.iter().enumerate().take(8) {
        if i == 0 || !t.contains('/') { continue; }
        if is_exe(t) && toks[..i].iter().all(|p| !p.starts_with('-')) { return true; }
    }
    false
}

/// Sliding-window size for the ETA estimators: the last N chunk (or file) durations feed a
/// median that is blended with the overall mean, so the ETA follows the recent pace without
/// collapsing on a single outlier.
const ETA_WINDOW: usize = 50;

/// Median of the windowed durations blended 50/50 with the overall mean: the window tracks
/// the recent pace (chunk lengths vary with content), the mean keeps the estimate stable
/// while the window is short or noisy.
fn blend_window(window: &VecDeque<f64>, mean: f64) -> f64 {
    if window.is_empty() {
        return mean;
    }
    let mut s: Vec<f64> = window.iter().copied().collect();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = s.len();
    let med = if n % 2 == 1 { s[n / 2] } else { (s[n / 2 - 1] + s[n / 2]) / 2.0 };
    0.5 * med + 0.5 * mean
}

/// Live progress state shared between the encode worker thread(s) and the GUI.
#[derive(Default, Clone)]
pub struct LiveProgress {
    pub total_chunks: usize,
    pub completed: usize,
    pub total_retries: usize,
    pub started_at: Option<Instant>,
    pub current_phase: String,
    pub eta_secs: f64,
    pub last_score: Option<f64>,
    pub finished: bool,
    pub current_attempt: u32,
    pub current_file: usize,
    pub total_files: usize,
    /// Number of queue files finished during the current queue run (for the total-queue ETA).
    pub files_done: usize,
    /// When the current queue run started (timer base for the total-queue ETA).
    pub queue_started_at: Option<Instant>,
    /// Remaining time until every queued file is expected to finish.
    pub queue_eta_secs: f64,
    /// Aggregate "[QUEUE DONE]" summary of a finished queue run; the UI surfaces it in
    /// the progress bar's final-summary line (set by the worker, cleared at run start).
    pub queue_summary: Option<String>,
    /// Sliding window of the last `ETA_WINDOW` per-chunk durations (median blended with the
    /// mean for the file ETA).
    chunk_window: VecDeque<f64>,
    /// Timestamp of the previous chunk completion (base for the next duration sample).
    last_chunk_ts: Option<Instant>,
    /// Sliding window of the last `ETA_WINDOW` queue-file durations (same blend).
    file_window: VecDeque<f64>,
    /// Timestamp of the previous queue-file completion.
    last_file_ts: Option<Instant>,
}

impl LiveProgress {
    pub fn new(total: usize) -> Self {
        Self { total_chunks: total, completed: 0, total_retries: 0, started_at: None, current_phase: String::new(), eta_secs: 0.0, last_score: None, finished: false, current_attempt: 1, current_file: 0, total_files: 0, files_done: 0, queue_started_at: None, queue_eta_secs: 0.0, queue_summary: None, chunk_window: VecDeque::new(), last_chunk_ts: None, file_window: VecDeque::new(), last_file_ts: None }
    }

    /// Set the total number of chunks (resets progress counters and the ETA windows).
    pub fn set_total(&mut self, n: usize) {
        self.total_chunks = n;
        self.completed = 0;
        self.eta_secs = 0.0;
        self.finished = false;
        self.current_attempt = 1;
        self.chunk_window.clear();
        self.last_chunk_ts = None;
        self.file_window.clear();
        self.last_file_ts = None;
    }

    /// Mark that encoding has begun (starts the timer for ETA calculation).
    pub fn start(&mut self) {
        self.started_at = Some(Instant::now());
        self.last_chunk_ts = Some(Instant::now());
    }

    /// Mark the start of a queue run: timer base for the queue ETA, fresh file window.
    pub fn queue_start(&mut self) {
        self.queue_started_at = Some(Instant::now());
        self.last_file_ts = None;
        self.file_window.clear();
        self.queue_eta_secs = 0.0;
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.started_at.map_or(0.0, |t| t.elapsed().as_secs_f64())
    }

    /// Record one more chunk as complete (called only when its final accepted attempt is done)
    /// and recompute ETA from remaining work. The per-chunk estimate blends the median of the
    /// last `ETA_WINDOW` chunk durations with the overall mean (see `blend_window`).
    pub fn advance(&mut self) {
        if self.total_chunks == 0 { return; }
        let now = Instant::now();
        if let Some(t) = self.last_chunk_ts {
            self.chunk_window.push_back(t.elapsed().as_secs_f64());
            while self.chunk_window.len() > ETA_WINDOW {
                self.chunk_window.pop_front();
            }
        }
        self.last_chunk_ts = Some(now);
        if self.completed < self.total_chunks {
            self.completed += 1;
        }
        let remaining = self.total_chunks.saturating_sub(self.completed);
        if remaining > 0 && self.completed > 0 {
            let mean = self.elapsed_secs() / self.completed as f64;
            let per_chunk = blend_window(&self.chunk_window, mean);
            self.eta_secs = per_chunk * remaining as f64;
        } else {
            self.eta_secs = 0.0;
        }
    }

    /// Record that one queued file has finished and recompute the ETA for the remaining queue.
    /// Same estimator as the per-chunk one: the median of the last `ETA_WINDOW` file
    /// durations blended with the overall mean.
    pub fn queue_file_completed(&mut self) {
        let now = Instant::now();
        if let Some(t) = self.last_file_ts {
            self.file_window.push_back(t.elapsed().as_secs_f64());
            while self.file_window.len() > ETA_WINDOW {
                self.file_window.pop_front();
            }
        }
        self.last_file_ts = Some(now);
        self.files_done += 1;
        let remaining = self.total_files.saturating_sub(self.files_done);
        if remaining > 0 && self.files_done > 0 {
            let mean = self.elapsed_queue_secs() / self.files_done as f64;
            let per_file = blend_window(&self.file_window, mean);
            self.queue_eta_secs = per_file * remaining as f64;
        } else {
            self.queue_eta_secs = 0.0;
        }
    }

    /// Elapsed time since the current queue run started (the base for the total-queue ETA).
    pub fn elapsed_queue_secs(&self) -> f64 {
        self.queue_started_at.map_or(0.0, |t| t.elapsed().as_secs_f64())
    }

    /// Set the attempt number currently being processed for the active chunk.
    pub fn set_current_attempt(&mut self, attempt: u32) { self.current_attempt = attempt; }

    /// Record the latest VMAF score for display in the progress bar.
    pub fn set_last_score(&mut self, score: f64) { self.last_score = Some(score); }

    /// Mark the whole run finished (called only when the EngineResult is produced):
    /// completes every remaining chunk, pins the bar at 100% and clears the ETA.
    pub fn finish(&mut self) {
        self.completed = self.total_chunks;
        self.eta_secs = 0.0;
        self.finished = true;
        self.current_phase.clear();
    }

    /// Mark the whole run as cancelled: keep the bar pinned at the exact fraction of chunks
    /// completed before Cancel (no jump to 100%), clear the ETA and label the phase.
    pub fn cancel(&mut self) {
        self.eta_secs = 0.0;
        self.finished = true;
        self.current_phase = "Cancelled".into();
    }

    /// Fill fraction of the progress bar. While a run is active this is the strict completed/total
    /// fraction capped at 99% so the bar only reaches 100% once the run has finished. On success it
    /// returns 1.0; on cancel it returns the exact fraction of chunks completed before Cancel (no
    /// jump to 100%).
    pub fn fraction(&self) -> f32 {
        let total = self.total_chunks.max(1);
        if self.finished {
            if self.current_phase == "Cancelled" {
                return (self.completed as f32 / total as f32).clamp(0.0, 1.0);
            }
            return 1.0f32;
        }
        (self.completed as f32 / total as f32).clamp(0.0, 0.99)
    }

    /// Increment retry counter (called when a chunk fails VMAF check and is retried).
    pub fn retry(&mut self) {
        self.total_retries += 1;
    }
}

/// Estimated remaining time until every queued file is expected to finish, derived while a file is
/// still encoding from the active file's projected total duration (elapsed + file ETA) times the
/// number of still-pending items, plus the active file's own remaining ETA. Keeping this estimate
/// lets the "Queue ETA" indicator stay non-zero for the first active file of a run (before any item
/// has completed) instead of showing 00:00.
pub fn estimated_queue_eta(elapsed_secs: f64, file_eta_secs: f64, remaining_pending: usize) -> f64 {
    (elapsed_secs + file_eta_secs) * remaining_pending as f64 + file_eta_secs
}

/// HDR (PQ / HLG) metadata probed from the source stream. Missing fields are `None`.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct HdrMetadata {
    pub color_primaries: Option<String>,
    pub color_transfer: Option<String>,
    pub color_space: Option<String>,
    pub color_range: Option<String>,
    /// Formatted for SVT-AV1: `G(x,y)B(x,y)R(x,y)WP(x,y)L(min,max)`.
    pub mastering_display: Option<String>,
    /// Formatted for SVT-AV1: `MaxCLL,MaxFALL` (e.g. `"1000,400"`).
    pub content_light: Option<String>,
}

impl HdrMetadata {
    /// True when PQ or HLG transfer is present (10-bit HDR).
    pub fn is_hdr(&self) -> bool {
        matches!(self.color_transfer.as_deref(), Some("smpte2084") | Some("arib-std-b67"))
    }

    /// HDR must be encoded in 10-bit so it is never truncated to 8-bit.
    pub fn force_ten_bit(&self) -> bool {
        self.is_hdr()
    }

    /// Container-level color flags to attach to any ffmpeg output stream.
    pub fn container_color_flags(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(v) = &self.color_primaries {
            out.extend(["-color_primaries".to_string(), v.clone()]);
        }
        if let Some(v) = &self.color_transfer {
            out.extend(["-color_trc".to_string(), v.clone()]);
        }
        if let Some(v) = &self.color_space {
            out.extend(["-colorspace".to_string(), v.clone()]);
        }
        if let Some(v) = &self.color_range {
            out.extend(["-color_range".to_string(), v.clone()]);
        }
        out
    }

    /// Per-input colorimetry overrides for libvmaf: the v1.1.8 HDR models refuse pictures
    /// without explicit primaries/transfer/matrix, so force the source's own tags (with
    /// bt2020 fallbacks) on both compared inputs. Empty for SDR sources.
    pub fn vmaf_color_flags(&self) -> Vec<String> {
        if !self.is_hdr() { return Vec::new(); }
        let mut out = Vec::new();
        out.extend(["-color_primaries".to_string(), self.color_primaries.clone().unwrap_or_else(|| "bt2020".into())]);
        out.extend(["-color_trc".to_string(), self.color_transfer.clone().unwrap_or_else(|| "smpte2084".into())]);
        out.extend(["-colorspace".to_string(), self.color_space.clone().unwrap_or_else(|| "bt2020nc".into())]);
        out.extend(["-color_range".to_string(), self.color_range.clone().unwrap_or_else(|| "tv".into())]);
        out
    }

    /// `-svtav1-params` fragments for this metadata (merged with `:` by the caller).
    pub fn svtav1_flags(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.is_hdr() {
            out.push("enable-hdr=1".into());
        }
        if self.color_primaries.as_deref() == Some("bt2020") {
            out.push("color-primaries=9".into());
        }
        match self.color_transfer.as_deref() {
            Some("smpte2084") => out.push("transfer-characteristics=16".into()),
            Some("arib-std-b67") => out.push("transfer-characteristics=18".into()),
            _ => {}
        }
        if self.color_space.as_deref() == Some("bt2020nc") {
            out.push("matrix-coefficients=9".into());
        }
        if let Some(v) = &self.mastering_display {
            out.push(format!("mastering-display={v}"));
        }
        if let Some(v) = &self.content_light {
            out.push(format!("content-light={v}"));
        }
        out
    }
}

/// Parse a mastering display side-data entry into the SVT-AV1 string format.
fn parse_mastering_display(entry: &serde_json::Value) -> Option<String> {
    let rx = entry["red_x"].as_f64()?;
    let ry = entry["red_y"].as_f64()?;
    let gx = entry["green_x"].as_f64()?;
    let gy = entry["green_y"].as_f64()?;
    let bx = entry["blue_x"].as_f64()?;
    let by = entry["blue_y"].as_f64()?;
    let wx = entry["white_point_x"].as_f64()?;
    let wy = entry["white_point_y"].as_f64()?;
    let min_lum = entry["min_luminance"].as_f64()?;
    let max_lum = entry["max_luminance"].as_f64()?;
    Some(format!(
        "G({gx:.5},{gy:.5})B({bx:.5},{by:.5})R({rx:.5},{ry:.5})WP({wx:.5},{wy:.5})L({min_lum:.5},{max_lum:.5})"
    ))
}

/// Parse a content light level side-data entry into `MaxCLL,MaxFALL`.
fn parse_content_light(entry: &serde_json::Value) -> Option<String> {
    let max_content = entry["max_content"].as_f64()?;
    let max_average = entry["max_average"].as_f64()?;
    Some(format!("{:.0},{:.0}", max_content, max_average))
}

/// Collect every frame-side-data entry under any stream or frame (across ffprobe versions).
fn find_side_data_entries(json: &serde_json::Value) -> Vec<&serde_json::Value> {
    let mut out = Vec::new();
    if let Some(arr) = json["streams"].as_array() {
        for s in arr.iter() {
            for key in ["side_data_list", "frame_side_data_list", "side_data"] {
                if let Some(l) = s.get(key).and_then(|v| v.as_array()) {
                    out.extend(l.iter());
                }
            }
        }
        if let Some(arr) = json["frames"].as_array() {
            for f in arr.iter() {
                if let Some(l) = f.get("side_data_list").and_then(|v| v.as_array()) {
                    out.extend(l.iter());
                }
            }
        }
    }
    out
}

/// Probe the source's HDR10 colorimetry + mastering display / content light level via ffprobe.
pub fn probe_hdr(input: &str, log: &CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&ProcessRegistry>) -> HdrMetadata {
    let ff = crate::embed::ffprobe_path();
    let args: Vec<String> = vec![
        ff.to_string_lossy().to_string(),
        "-v".into(),
        "error".into(),
        "-select_streams".into(),
        "v:0".into(),
        "-show_entries".into(),
        "stream=color_primaries,color_transfer,color_space,color_range:frame_side_data_list".into(),
        "-read_intervals".into(),
        "%+#1".into(),
        "-of".into(),
        "json".into(),
        input.into(),
    ];
    let out = run_cmd_cancelled(&args, log, cancelled, registry, None);
    if !out.0 || out.1.trim().is_empty() {
        return HdrMetadata::default();
    }
    let json: serde_json::Value = match serde_json::from_str::<serde_json::Value>(&out.1) {
        Ok(v) => v,
        Err(_) => return HdrMetadata::default(),
    };
    let mut meta = HdrMetadata::default();
    if let Some(arr) = json["streams"].as_array()
        && let Some(stream) = arr.first() {
            meta.color_primaries = stream.get("color_primaries").and_then(|v| v.as_str()).map(|s| s.to_string());
            meta.color_transfer = stream.get("color_transfer").and_then(|v| v.as_str()).map(|s| s.to_string());
            meta.color_space = stream.get("color_space").and_then(|v| v.as_str()).map(|s| s.to_string());
            meta.color_range = stream.get("color_range").and_then(|v| v.as_str()).map(|s| s.to_string());
            for entry in find_side_data_entries(&json) {
                if let Some(md) = parse_mastering_display(entry)
                    && meta.mastering_display.is_none() {
                        meta.mastering_display = Some(md);
                    }
                if let Some(cl) = parse_content_light(entry)
                    && meta.content_light.is_none() {
                        meta.content_light = Some(cl);
                    }
            }
        }
    meta
}

/// Stream + format metadata extracted from ffprobe.
#[derive(Debug, Clone)]
pub struct StreamInfo {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub duration: f64,     // seconds
    pub avg_bitrate_bps: f64,  // bits/sec (format level)
    pub size_bytes: u64,
    /// Codec names of every audio stream (for container-compatibility checks).
    pub audio_codecs: Vec<String>,
    /// Codec names of every subtitle stream (for container-compatibility checks).
    pub subtitle_codecs: Vec<String>,
}

/// Probe stream info for a single file. Returns None on error.
pub fn probe_stream_info(path: &str, log: &CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&ProcessRegistry>) -> Option<StreamInfo> {
    let ff = crate::embed::ffprobe_path();
    let args: Vec<String> = vec![
        ff.to_string_lossy().to_string(), "-v".into(), "error".into(),
        "-show_entries".into(), "stream=codec_type,codec_name,width,height,r_frame_rate,duration:format=duration".into(),
        "-of".into(), "json".into(), path.into(),
    ];
    let out = run_cmd_cancelled(&args, log, cancelled, registry, None);
    if !out.0 || out.1.trim().is_empty() { return None; }
    let json: serde_json::Value = match serde_json::from_str::<serde_json::Value>(&out.1) {
        Ok(v) => v,
        Err(_) => return None,
    };
    // Pick the first stream carrying numeric dimensions (the video stream); fall back to the
    // first stream so a probe still returns metadata when no stream exposes width/height.
    let streams = json["streams"].as_array()?;
    let stream = streams.iter()
        .find(|s| s.get("width").is_some_and(|w| w.is_u64()) && s.get("height").is_some_and(|h| h.is_u64()))
        .or_else(|| streams.first())?;
    let codec = stream["codec_name"].as_str().unwrap_or("unknown").to_string();
    let width = stream["width"].as_u64().unwrap_or(0) as u32;
    let height = stream["height"].as_u64().unwrap_or(0) as u32;
    let (fps_num, fps_den) = parse_fraction(stream["r_frame_rate"].as_str().unwrap_or(""));
    let duration = json_duration(&stream["duration"]).or_else(|| json_duration(&json["format"]["duration"])).unwrap_or(0.0);
    let size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    // Collect every audio/subtitle codec name (the first video stream above is picked out only
    // for the dimension fields; the compatibility check needs all the other streams too).
    let mut audio_codecs = Vec::new();
    let mut subtitle_codecs = Vec::new();
    for s in streams.iter() {
        let ct = s.get("codec_type").and_then(|t| t.as_str()).unwrap_or("");
        let cn = s.get("codec_name").and_then(|n| n.as_str()).unwrap_or("unknown");
        if ct == "audio" { audio_codecs.push(cn.to_string()); }
        else if ct == "subtitle" { subtitle_codecs.push(cn.to_string()); }
    }
    Some(StreamInfo { codec, width, height, fps_num, fps_den, duration, avg_bitrate_bps: size_bytes as f64 * 8.0 / duration.max(0.001), size_bytes, audio_codecs, subtitle_codecs })
}

/// Codec names from the source's audio/subtitle streams that the MP4 container cannot store
/// natively (they may be converted or dropped during remux). Case-insensitive matching.
pub fn mp4_incompatible_codecs(audio: &[String], subtitle: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for c in audio {
        let l = c.to_ascii_lowercase();
        if matches!(l.as_str(), "ac3" | "eac3" | "dts" | "truehd" | "flac") || l.starts_with("pcm_") {
            out.push(c.clone());
        }
    }
    for c in subtitle {
        let l = c.to_ascii_lowercase();
        if matches!(l.as_str(), "pgs" | "hdmv_pgs_subtitle" | "dvd_subtitle" | "vobsub" | "ass" | "ssa") {
            out.push(c.clone());
        }
    }
    out
}

/// Read a duration that ffprobe emits either as a JSON number or a quoted string ("8.000000").
fn json_duration(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Parse a ffprobe `"num/den"` fraction string (e.g. r_frame_rate). Returns (num, den); den >= 1.
fn parse_fraction(s: &str) -> (u32, u32) {
    let s = s.trim();
    if let Some(pos) = s.find('/') {
        let n = s[..pos].trim().parse::<u32>().unwrap_or(0);
        let d = s[pos + 1..].trim().parse::<u32>().unwrap_or(1);
        (n, d.max(1))
    } else {
        (0, 1)
    }
}

/// A tracked child process so an active encode can be terminated cleanly on Cancel.
pub struct TrackedCmd { pid: u32 }
pub type ProcessRegistry = Arc<Mutex<Vec<TrackedCmd>>>;

#[cfg(windows)]
unsafe extern "system" {
    fn OpenProcess(dwDesiredAccess: u32, dwInheritHandle: i32, dwProcessId: u32) -> *mut std::ffi::c_void;
    fn TerminateProcess(hProcess: *mut std::ffi::c_void, exitCode: u32) -> i32;
    fn CloseHandle(hObject: *mut std::ffi::c_void) -> i32;
}

/// Kills a single process: TerminateProcess on Windows, `kill -9` on Unix.
fn kill_pid(pid: u32) {
    #[cfg(windows)]
    unsafe {
        let handle = OpenProcess(0x0001u32, 0, pid); // PROCESS_TERMINATE
        if !handle.is_null() {
            let _ = TerminateProcess(handle, 1);
            let _ = CloseHandle(handle);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
}

/// Terminate every tracked process still running (used by the GUI Cancel button and CLI Ctrl+C).
pub fn kill_active(registry: &ProcessRegistry) {
    for t in registry.lock().unwrap().iter() {
        kill_pid(t.pid);
    }
}

/// Spawn a child process that never shows a console window on Windows
/// (CREATE_NO_WINDOW), so ffmpeg/ffprobe don't flash a background cmd.exe
/// while encoding runs.
pub fn spawn_cmd(args: &[String], cwd: Option<&std::path::Path>) -> Result<std::process::Child, std::io::Error> {
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // Run ffmpeg/ffprobe at below-normal OS priority so the GUI thread (normal priority) is
    // preempted first and the window never goes "Not Responding" when ffmpeg hits 100% CPU.
    #[cfg(windows)]
    cmd.creation_flags(0x08000000 | 0x00004000); // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe extern "C" { fn setpriority(priority: i32, pid: i32, nice: i32) -> i32; }
        unsafe {
            cmd.pre_exec(|| {
                let _ = setpriority(0, 0, 10);
                Ok(())
            });
        }
    }
    cmd.spawn()
}

/// Run a command that is cancellable/tracked; returns (success, stdout, stderr). Every call is logged.
/// `cwd` sets the working directory of the child process (relative output paths resolve against it).
pub fn run_cmd_cancelled(args: &[String], log: &CmdLog, cancelled: Option<&AtomicBool>, registry: Option<&ProcessRegistry>, cwd: Option<&std::path::Path>) -> (bool, String, String) {
    log_push(log, format!("{} ", args.join(" ")));
    let mut child_opt = match spawn_cmd(args, cwd)
    {
        Ok(c) => c,
        Err(e) => return (false, String::new(), e.to_string()),
    };
    let pid = child_opt.id();
    // Process lifetime tracking: start/end lines per spawned child so the console (and the
    // saved log) shows exactly what htop shows — which process, when it started and how long
    // it lived — without needing the terminal next to the app.
    let t0 = Instant::now();
    let proc_label = NEXT_PROC_LABEL.with(|c| c.borrow_mut().take());
    log_push(log, match proc_label {
        Some(l) => format!("[PROC] pid={pid} start: {l}"),
        None => format!("[PROC] pid={pid} start"),
    });
    if let Some(reg) = registry { reg.lock().unwrap().push(TrackedCmd { pid }); }
    // Take the pipes out of the Child so they can be drained on dedicated threads concurrently with
    // the try_wait() polling loop. If we only drained after the child exited, any child that writes more
    // than the OS pipe buffer (4KB on Windows) would block on write before it ever exits → the poll loop
    // would never observe an exit and deadlock.
    let stdout = child_opt.stdout.take();
    let stderr = child_opt.stderr.take();
    let stdout_thread = stdout.map(|mut s| std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut s, &mut buf);
        buf
    }));
    let stderr_thread = stderr.map(|mut e| std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut e, &mut buf);
        buf
    }));
    // Responsive wait loop: poll every 25 ms and react to Cancel as soon as it is observed. Cancellation
    // kills the child by PID (rather than via Child::kill) so the ProcessRegistry bookkeeping stays
    // consistent with the process that is actually running. The reader threads above unblock once the
    // child exits and its pipes close; joining them here collects any buffered output.
    loop {
        if let Some(canc) = cancelled
            && canc.load(Ordering::Relaxed) {
                kill_pid(pid);
                let _ = child_opt.wait();
                let out = drain_output(stdout_thread);
                let _err = drain_output(stderr_thread);
                if let Some(reg) = registry { reg.lock().unwrap().retain(|t| t.pid != pid); }
                log_push(log, format!("[PROC] pid={pid} killed after {:.1}s", t0.elapsed().as_secs_f64()));
                return (false, String::from_utf8_lossy(&out).to_string(), "cancelled".into());
            }
        match child_opt.try_wait() {
            Ok(Some(status)) => {
                let out = drain_output(stdout_thread);
                let err = drain_output(stderr_thread);
                if let Some(reg) = registry { reg.lock().unwrap().retain(|t| t.pid != pid); }
                log_push(log, format!("[PROC] pid={pid} done rc={} {:.1}s", status.success(), t0.elapsed().as_secs_f64()));
                return (status.success(),
                    String::from_utf8_lossy(&out).to_string(),
                    String::from_utf8_lossy(&err).to_string());
            }
            Ok(None) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                kill_pid(pid);
                let _out = drain_output(stdout_thread);
                let _err = drain_output(stderr_thread);
                if let Some(reg) = registry { reg.lock().unwrap().retain(|t| t.pid != pid); }
                log_push(log, format!("[PROC] pid={pid} error after {:.1}s: {e}", t0.elapsed().as_secs_f64()));
                return (false, String::new(), e.to_string());
            }
        }
    }
}

thread_local! {
    /// Human-readable purpose tag for the next process this thread spawns; consumed once by
    /// `run_cmd_cancelled` and shown on the `[PROC] ... start` console line.
    static NEXT_PROC_LABEL: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
}

/// Tag the next process spawned on this thread with a purpose that appears on the
/// `[PROC] pid=... start: <label>` console line. Labels are per-thread, so parallel
/// chunk workers never mix them up.
pub fn set_proc_label(label: impl Into<String>) {
    NEXT_PROC_LABEL.with(|c| *c.borrow_mut() = Some(label.into()));
}

/// True for console lines that report a process lifecycle (`[PROC] pid=...`), which the
/// "Hide procs" console filter removes from the view and the copy buffer.
pub fn is_proc_line(msg: &str) -> bool {
    msg.starts_with("[PROC]")
}

/// Join a drained-output reader thread (if any) and return the bytes it captured.
fn drain_output(handle: Option<std::thread::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    handle.map(|h| h.join().unwrap_or_default()).unwrap_or_default()
}

/// Run a command and return (success, stdout, stderr). Every call is logged.
pub fn run_cmd(args: &[String], log: &CmdLog) -> (bool, String, String) {
    run_cmd_cancelled(args, log, None, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_fraction_field_realistic() {
        // Mirrors the r_frame_rate value of real ffprobe -v error -of json output.
        assert_eq!(parse_fraction("30000/1000"), (30000, 1000));
        assert_eq!(parse_fraction("24/1"), (24, 1));
        // No slash / unparseable → (0, 1), no panic.
        assert_eq!(parse_fraction("y"), (0, 1));
        assert_eq!(parse_fraction(""), (0, 1));
    }

    #[test]
    fn probe_stream_info_end_to_end() {
        // Runs the exact code path used when the user picks a file (Browse / drag-and-drop):
        // ffprobe run → JSON parse → fraction/dimensions extraction. A previous off-by-one in
        // parse_fraction_field panicked here on any file with r_frame_rate present.
        // Use the shared fixture resolver (env override → G:\av1test\tA.mp4 → generated clip)
        // so the test runs on any machine, not just one with the fixed dev video present.
        let fixture = crate::test_utils::test_video();
        assert!(std::fs::metadata(&fixture).is_ok(), "fixture missing: {}", fixture.display());
        let log: CmdLog = std::sync::Arc::new(std::sync::Mutex::new(LogStore::default()));
        let info = probe_stream_info(&fixture.to_string_lossy(), &log, None, None).expect("probe returned None (ffprobe failed or empty output)");
        assert!(info.width > 0 && info.height > 0, "expected non-zero dimensions, got {}x{}", info.width, info.height);
        assert!(info.fps_num > 0, "expected non-zero fps_num (r_frame_rate must parse), got {}", info.fps_num);
        // The fixture is ~8s; ffprobe reports duration as a quoted string with leading
        // whitespace ("8.000000"). Parse failure here (pre-fix) yielded 0.0 seconds.
        assert!(info.duration > 1.0, "expected non-trivial duration (fixture is ~8s), got {:.3}", info.duration);
    }

    #[test]
    fn cancel_preserves_completed_fraction() {
        // cancel() pins the bar at the exact fraction reached; it must not jump completed
        // up to total_chunks (no fake 100%), and must clear the ETA + label the phase.
        let mut p = LiveProgress::new(10);
        p.completed = 3;
        p.cancel();
        assert_eq!(p.completed, 3, "completed must be preserved");
        assert_eq!(p.total_chunks, 10);
        assert!(p.completed < p.total_chunks, "bar must stay below 100% after cancel");
        assert!(p.finished, "cancel marks the run finished");
        assert_eq!(p.eta_secs, 0.0, "ETA must be cleared");
        assert_eq!(p.current_phase, "Cancelled");
    }

    #[test]
    fn fraction_on_cancel_returns_exact_fraction() {
        // After cancel(), the progress bar fraction must equal completed/total (no jump to 1.0).
        let mut p = LiveProgress::new(10);
        p.completed = 3;
        p.cancel();
        let frac = p.fraction();
        assert!((frac - 0.3).abs() < 1e-6, "cancel fraction must be exactly 0.3, got {}", frac);
        assert!((frac - 1.0).abs() > 1e-6, "cancel fraction must not reach 1.0");
    }

    #[test]
    fn fraction_on_finish_returns_full() {
        // After finish(), the run is complete and the bar must read 100%.
        let mut p = LiveProgress::new(10);
        p.completed = 4;
        p.finish();
        assert_eq!(p.fraction(), 1.0f32, "finish must pin the bar at 100%");
    }

    #[test]
    fn fraction_while_running_stays_below_full() {
        // While a run is active the fraction is completed/total but never exceeds 0.99.
        // Every chunk done but finish() not yet fired: capped at 0.99 (no fake 100%).
        let mut p = LiveProgress::new(10);
        p.completed = 10;
        assert!((p.fraction() - 0.99).abs() < 1e-6, "running fraction must be capped at 0.99, got {}", p.fraction());
        // An exact partial fraction is reported while running.
        let mut p2 = LiveProgress::new(10);
        p2.completed = 3;
        assert!((p2.fraction() - 0.3).abs() < 1e-6, "running fraction must equal completed/total");
    }

    #[test]
    fn fraction_with_zero_total_does_not_panic() {
        // A fresh/empty run (no chunks) must not divide by zero and must report 0%.
        let p = LiveProgress::new(0);
        assert_eq!(p.fraction(), 0.0f32, "empty run fraction must be 0.0");
    }

    #[test]
    fn hdr_metadata_svtav1_flags() {
        // A full PQ/BT.2020 metadata set must yield the expected SVT-AV1 params.
        let mut hdr = HdrMetadata::default();
        hdr.color_primaries = Some("bt2020".into());
        hdr.color_transfer = Some("smpte2084".into());
        hdr.color_space = Some("bt2020nc".into());
        hdr.mastering_display = Some("G(0.6162,0.1564)B(0.1935,0.0760)R(0.4037,0.5618)WP(0.3128,0.3290)L(0.0,100.0)".into());
        hdr.content_light = Some("1000,400".into());

        assert!(hdr.is_hdr(), "PQ transfer must be flagged as HDR");
        assert!(hdr.force_ten_bit(), "HDR must force 10-bit encoding");

        let flags = hdr.svtav1_flags();
        assert!(flags.contains(&"enable-hdr=1".to_string()), "missing enable-hdr=1: {:?}", flags);
        assert!(flags.contains(&"color-primaries=9".to_string()), "missing color-primaries=9: {:?}", flags);
        assert!(flags.contains(&"transfer-characteristics=16".to_string()), "missing PQ transfer flag: {:?}", flags);
        assert!(flags.contains(&"matrix-coefficients=9".to_string()), "missing matrix-coefficients=9: {:?}", flags);
        assert!(flags.iter().any(|f| f.starts_with("mastering-display=")), "missing mastering display: {:?}", flags);
        assert!(flags.iter().any(|f| f.starts_with("content-light=")), "missing content light: {:?}", flags);
    }
}
