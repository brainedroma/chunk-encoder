//! Batch queue model and helpers: queue items, per-file overrides, folder sync,
//! `queue_state.json` persistence, video collection and natural sorting.
//! Split out of `main.rs` on 2026-12-19 - pure move, no behavior change.

use std::path::PathBuf;

use crate::chunk_encode::FilmGrainMode;
use crate::embed;
use crate::stereo3d;
use crate::tracks;
use crate::{AUDIO_CODEC_OPTIONS, CONTAINERS, write_text_atomic};

/// Video extensions accepted into the batch queue.
pub(crate) const QUEUE_VIDEO_EXTS: [&str; 10] = [
    "mp4", "mkv", "webm", "m4v", "mov", "avi", "ts", "mts", "wmv", "flv",
];

/// Is this path a recognized video container?
pub(crate) fn is_video_path(p: &std::path::Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
        .is_some_and(|e| QUEUE_VIDEO_EXTS.contains(&e))
}

/// Recursively collect video files under `dir`, skipping already-encoded `.av1.` / `_av1.`
/// outputs and the `.av1_work_*` per-job work folders left next to previous outputs.
pub(crate) fn collect_videos(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let is_work_dir = path
                .file_name()
                .and_then(|f| f.to_str())
                .map(|n| n.starts_with(".av1_work_"))
                .unwrap_or(false);
            if is_work_dir {
                continue;
            }
            // A Blu-ray folder inside the scanned tree becomes a single queue item.
            if crate::bluray::detect_bluray_root(&path).is_some() {
                out.push(path);
                continue;
            }
            collect_videos(&path, out);
        } else if is_video_path(&path) && !is_already_encoded(&path) {
            out.push(path);
        }
    }
}

/// True when two queue inputs point at the same file: exact path match, or same
/// file name and same size. queue_state.json can carry a stale mount alias
/// (e.g. an old /mnt/<alias> prefix), which made exact string comparison miss
/// and re-add already-queued episodes as pending duplicates.
pub(crate) fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    a.file_name() == b.file_name()
        && std::fs::metadata(a).map(|m| m.len()).ok() == std::fs::metadata(b).map(|m| m.len()).ok()
}

/// Is this file an already-encoded AV1 output (`<stem>.av1.<ext>` or legacy `<stem>_av1.<ext>`)?
pub(crate) fn is_already_encoded(p: &std::path::Path) -> bool {
    p.file_name()
        .and_then(|f| f.to_str())
        .map(|n| {
            let n = n.to_ascii_lowercase();
            n.contains(".av1.") || n.contains("_av1.")
        })
        .unwrap_or(false)
}

/// Resolve the output container for the selected format: `"Original"` keeps the source file's
/// own extension (falling back to `.mkv`), explicit containers override it.
pub(crate) fn effective_container(fmt: &str, input: &std::path::Path) -> String {
    match fmt {
        "Original" => input
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_else(|| "mkv".to_string()),
        other => other.to_string(),
    }
}

/// Case-insensitive path comparison (Windows filesystems are case-insensitive).
pub(crate) fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(b.to_string_lossy().as_ref())
}

/// Expand dropped paths into a flat list of video files with their position relative to the
/// dropped root: directories are scanned recursively and their videos sorted by filename (natural
/// order), files pass through unchanged with `None`. The relative path is used to preserve the
/// subfolder structure when writing to the batch output directory.
pub(crate) fn expand_drop_paths(drops: &[std::path::PathBuf]) -> Vec<(std::path::PathBuf, Option<std::path::PathBuf>)> {
    let mut all: Vec<(std::path::PathBuf, Option<std::path::PathBuf>)> = Vec::new();
    for p in drops {
        if p.is_dir() {
            // Blu-ray folder: queue it as a single title instead of dumping its raw .m2ts
            // fragments (the engine navigates the BDMV structure at encode time).
            if let Some(root) = crate::bluray::detect_bluray_root(p) {
                all.push((root, None));
                continue;
            }
            let mut files = Vec::new();
            collect_videos(p, &mut files);
            files.sort_by(|a, b| {
                let na = a.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let nb = b.file_name().and_then(|n| n.to_str()).unwrap_or("");
                natural_cmp(na, nb)
            });
            for f in files {
                let rel = f.strip_prefix(p).unwrap_or(&f).to_path_buf();
                all.push((f, Some(rel)));
            }
        } else {
            all.push((p.clone(), None));
        }
    }
    all
}

/// Split a string into alternating runs of digits and non-digits (for natural sorting).
pub(crate) fn split_natural(s: &str) -> Vec<(bool, String)> {
    let mut parts = Vec::new();
    let mut cur_is_digit = false;
    let mut cur = String::new();
    for ch in s.chars() {
        let d = ch.is_ascii_digit();
        if cur.is_empty() || d == cur_is_digit {
            cur.push(ch);
            cur_is_digit = d;
        } else {
            parts.push((cur_is_digit, std::mem::take(&mut cur)));
            cur.push(ch);
            cur_is_digit = d;
        }
    }
    if !cur.is_empty() {
        parts.push((cur_is_digit, cur));
    }
    parts
}

/// Compare two numeric strings as integers (leading zeros stripped).
pub(crate) fn cmp_digits(a: &str, b: &str) -> std::cmp::Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    match a.len().cmp(&b.len()) {
        std::cmp::Ordering::Equal => a.cmp(b),
        other => other,
    }
}

/// Case-insensitive natural (human) string comparison: numeric runs compare as numbers.
pub(crate) fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let pa = split_natural(a);
    let pb = split_natural(b);
    for i in 0..pa.len().min(pb.len()) {
        let (da, sa) = &pa[i];
        let (db, sb) = &pb[i];
        let ord = if *da == *db {
            if *da {
                cmp_digits(sa, sb)
            } else {
                sa.to_ascii_lowercase().cmp(&sb.to_ascii_lowercase())
            }
        } else {
            // Different token kinds: fall back to raw character order (digits before letters).
            sa.chars().next().cmp(&sb.chars().next())
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    pa.len().cmp(&pb.len())
}

/// Status of a single batch-queue item.
#[derive(Clone, Debug, Default)]
pub(crate) enum QueueStatus {
    #[default]
    Pending,
    Running,
    /// Short completion summary (sizes + metric).
    Done(String),
    /// Error message from the encoding step.
    Failed(String),
    Cancelled,
}

/// A file queued for sequential AV1 encoding with the current settings.
#[derive(Clone, Default)]
pub(crate) struct QueueItem {
    pub(crate) input_path: std::path::PathBuf,
    pub(crate) output_path: std::path::PathBuf,
    /// The source file's position relative to the dropped root (for preserving subfolder
    /// structure when writing to the batch output directory).
    pub(crate) rel_subpath: Option<std::path::PathBuf>,
    /// Single-file queue add: the output lands directly under the batch directory instead of
    /// in a subfolder named after the source's parent folder. Folder/batch adds keep the
    /// mirrored subfolder so series collections stay grouped (2026-12-24, user rule: recreate
    /// the parent folder for TV series, not for movies or single files).
    pub(crate) flat_output: bool,
    pub(crate) status: QueueStatus,
    /// Quality metrics recorded when the item finished (persisted in queue_state.json).
    pub(crate) quality_mean: Option<f64>,
    pub(crate) quality_p5: Option<f64>,
    /// Per-item target VMAF override (persisted in queue_state.json as "target_quality");
    /// `None` follows the global Target quality setting.
    pub(crate) target_override: Option<f32>,
    // Per-file overrides for the FILE DEFAULTS values; `None` = inherit the global setting.
    // Changing format_override immediately recomputes output_path (see item_output_path).
    pub(crate) format_override: Option<usize>,
    pub(crate) preset_override: Option<usize>,
    /// `(mode, level)` film-grain override; the level is only meaningful for `Fixed`.
    pub(crate) film_grain_override: Option<(FilmGrainMode, usize)>,
    pub(crate) ten_bit_override: Option<bool>,
    pub(crate) audio_codec_override: Option<usize>,
    pub(crate) stereo_3d_override: Option<stereo3d::Stereo3dSetting>,
    /// Per-file explicit track selection; `None` = the SESSION Tracks filter applies.
    pub(crate) track_selection: Option<tracks::TrackSelection>,
    /// "Apply to folder": this item is the master of its source folder — every Pending item
    /// from the same directory follows its encoding overrides and its track selection (the
    /// track selection only propagates to items whose probed layout matches); while on, the
    /// other items' Options stay read-only.
    pub(crate) folder_sync: bool,
    /// Per-item Blu-ray playlist override; `None` = inherit the application-level selection
    /// (auto = richest playlist). "+ Queue" carries the source bar's dropdown selection over.
    pub(crate) bd_playlist: Option<u32>,
    /// Cumulative wall-clock encoding time for this item across ALL sessions (stops and
    /// version updates included): added at every job close (Done, Failed or mid-flight
    /// cancel). Persisted in queue_state.json; the report's elapsed line shows this total.
    pub(crate) cum_secs: f64,
}

/// Effective target VMAF for a queue item: the per-item override when set, otherwise the
/// global Target quality setting.
pub(crate) fn effective_target(item: &QueueItem, global: f32) -> f64 {
    f64::from(item.target_override.unwrap_or(global))
}

/// Same override-then-global resolution for the remaining per-file settings, applied in
/// start_encoding / run_queue_worker before calling engine::run_workflow.
pub(crate) fn effective_preset(item: &QueueItem, global: usize) -> usize {
    item.preset_override.unwrap_or(global)
}

pub(crate) fn effective_ten_bit(item: &QueueItem, global: bool) -> bool {
    item.ten_bit_override.unwrap_or(global)
}

pub(crate) fn effective_audio_idx(item: &QueueItem, global: usize) -> usize {
    item.audio_codec_override.unwrap_or(global)
}

pub(crate) fn effective_stereo3d(item: &QueueItem, global: stereo3d::Stereo3dSetting) -> stereo3d::Stereo3dSetting {
    item.stereo_3d_override.unwrap_or(global)
}

/// Effective film-grain mode for an item: the override when set, otherwise the global mode
/// (with the global Fixed level materialized, mirroring start_encoding).
pub(crate) fn effective_grain(item: &QueueItem, global_mode: &FilmGrainMode, global_level: usize) -> FilmGrainMode {
    match &item.film_grain_override {
        Some((FilmGrainMode::Off, _)) => FilmGrainMode::Off,
        Some((FilmGrainMode::Auto, _)) => FilmGrainMode::Auto,
        Some((FilmGrainMode::Fixed(l), _)) => FilmGrainMode::Fixed(*l),
        None => match global_mode {
            FilmGrainMode::Off => FilmGrainMode::Off,
            FilmGrainMode::Auto => FilmGrainMode::Auto,
            FilmGrainMode::Fixed(_) => FilmGrainMode::Fixed(global_level as u32),
        },
    }
}

/// Output path for a queue item, honouring format_override (index into CONTAINERS) when set.
/// Used when the override changes (the item's output_path is recomputed immediately) and
/// defensively inside the queue worker.
pub(crate) fn item_output_path(item: &QueueItem, fmt_idx: usize, add_suffix: bool, batch_dir: &Option<PathBuf>) -> PathBuf {
    let fmt = CONTAINERS[item.format_override.unwrap_or(fmt_idx).min(CONTAINERS.len() - 1)];
    queued_output_path(&item.input_path, &item.rel_subpath, fmt, add_suffix, batch_dir, item.flat_output)
}

/// True when any per-file override (including the target override and the track selection)
/// is set — drives the "Options*" marker on the queue row.
pub(crate) fn options_active(item: &QueueItem) -> bool {
    item.target_override.is_some()
        || item.format_override.is_some()
        || item.preset_override.is_some()
        || item.film_grain_override.is_some()
        || item.ten_bit_override.is_some()
        || item.audio_codec_override.is_some()
        || item.stereo_3d_override.is_some()
        || item.track_selection.is_some()
        || item.folder_sync
}

/// Human-readable summary of the active overrides for the Options button tooltip.
pub(crate) fn options_summary(item: &QueueItem) -> String {
    let mut parts = Vec::new();
    if let Some(v) = item.target_override { parts.push(format!("VMAF {v:.0}")); }
    if let Some(i) = item.format_override { parts.push(format!("Format {}", CONTAINERS[i.min(CONTAINERS.len() - 1)])); }
    if let Some(i) = item.preset_override { parts.push(format!("Preset {}", crate::config::PRESET_LABELS[i.min(7)])); }
    if let Some((m, l)) = &item.film_grain_override {
        parts.push(match m {
            FilmGrainMode::Off => "Grain off".to_string(),
            FilmGrainMode::Auto => "Grain auto".to_string(),
            FilmGrainMode::Fixed(_) => format!("Grain fixed {l}"),
        });
    }
    if let Some(b) = item.ten_bit_override { parts.push(format!("10-bit {b}")); }
    if let Some(i) = item.audio_codec_override { parts.push(format!("Audio {}", AUDIO_CODEC_OPTIONS[i.min(AUDIO_CODEC_OPTIONS.len() - 1)])); }
    if let Some(s) = &item.stereo_3d_override { parts.push(format!("3D {s:?}")); }
    if item.track_selection.is_some() { parts.push("tracks".to_string()); }
    if item.folder_sync { parts.push("folder sync".to_string()); }
    parts.join(", ")
}

/// The folder a queue item belongs to: its source's parent directory. Queue items from the same
/// directory form one "apply to folder" group (e.g. one TV season per folder).
pub(crate) fn folder_master<'a>(items: &'a [QueueItem], folder: &std::path::Path) -> Option<&'a QueueItem> {
    items.iter().find(|it| {
        // A Running master still commands its folder: while it encodes, the dependent
        // rows keep inheriting its settings, so their Options stay read-only instead
        // of flipping back to clickable mid-run.
        matches!(it.status, QueueStatus::Pending | QueueStatus::Running)
            && it.input_path.parent() == Some(folder)
            && it.folder_sync
    })
}

/// Push the folder master's per-file encoding overrides onto every other Pending item that
/// shares its source directory (the "Apply to folder" checkbox on the Encoding defaults
/// section). Each target's output path is recomputed because the format may differ.
pub(crate) fn propagate_folder_enc(
    items: &mut [QueueItem],
    master: &QueueItem,
    fmt_idx: usize,
    add_suffix: bool,
    batch_dir: &Option<PathBuf>,
) {
    for it in items.iter_mut() {
        if it.input_path == master.input_path || !matches!(it.status, QueueStatus::Pending) { continue; }
        if it.input_path.parent() != master.input_path.parent() { continue; }
        it.target_override = master.target_override;
        it.format_override = master.format_override;
        it.preset_override = master.preset_override;
        it.film_grain_override = master.film_grain_override;
        it.audio_codec_override = master.audio_codec_override;
        it.stereo_3d_override = master.stereo_3d_override;
        it.output_path = item_output_path(it, fmt_idx, add_suffix, batch_dir);
    }
}

/// Result of a background "Apply to folder" (Streams) sync: the master's track selection has
/// been applied to every `applied` item (same probed track layout), while `skipped` items have
/// a different layout and keep their own selection. `probes` carries the fresh listings so the
/// UI cache stays warm.
pub(crate) struct FolderSyncReport {
    pub(crate) applied: Vec<PathBuf>,
    pub(crate) skipped: Vec<PathBuf>,
    pub(crate) selection: Option<tracks::TrackSelection>,
    pub(crate) probes: Vec<(PathBuf, tracks::ItemProbe)>,
}

/// Compute the output path for a queued item: under the batch output directory in a subfolder
/// named after the source's own folder when one is set, otherwise next to the source file. With
/// `flat` (single-file add) the subfolder is skipped: the output lands directly under the batch
/// directory. The name is
/// `<stem>.av1.<fmt>` when the ".av1" suffix is enabled or the plain name would equal the input
/// file itself, else `<stem>.<fmt>`; parent directories are created as needed.
pub(crate) fn queued_output_path(
    input: &std::path::Path,
    _rel_subpath: &Option<std::path::PathBuf>,
    fmt: &str,
    add_suffix: bool,
    batch_dir: &Option<std::path::PathBuf>,
    flat: bool,
) -> std::path::PathBuf {
    let stem = input.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "video".to_string());
    let ext = effective_container(fmt, input);
    // rel_subpath is the source's path relative to the dropped root (filename included); only
    // its parent (the relative subfolder) may be recreated under the batch directory, so the
    // output never lands inside a folder named after the source file itself.
    // With a batch output directory, each source folder group writes into its own subfolder
    // named after the source's parent directory (base/<folder>/<file>) — unless the item was
    // added as a single file (flat), which lands directly under the batch directory: a movie
    // or lone file should not gain a parent-folder level, a series folder should (2026-12-24).
    let dir = match (batch_dir, input.parent().and_then(|p| p.file_name())) {
        (Some(bd), Some(name)) if !flat => bd.join(name),
        (Some(bd), _) => bd.clone(),
        (None, _) => match input.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
            _ => PathBuf::from("."),
        },
    };
    // The plain name would overwrite the source only when the output lands in the source's own
    // folder with the same extension — use the `.av1` marker in that case so the output never
    // collides with its input (same naming as the "Add .av1 suffix" option).
    let plain = format!("{stem}.{ext}");
    let filename = if add_suffix || same_path(&dir.join(plain.as_str()), input) {
        format!("{stem}.av1.{ext}")
    } else {
        plain
    };
    let out = dir.join(filename);
    // Create the output's parent directory (never the full output path, which would leave a
    // folder named after the output file behind).
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    out
}

/// True when the output file exists and is non-trivial (> 10 KB), i.e. a previous encoding that
/// can be safely skipped.
pub(crate) fn output_exists_nontrivial(p: &std::path::Path) -> bool {
    matches!(std::fs::metadata(p), Ok(m) if m.len() > 10 * 1024)
}

/// True when the output is a complete, non-trivial file AND no active work directory remains
/// next to it — i.e. a previous run fully finished this item so it can be auto-skipped. A
/// leftover `.av1_work_<stem>/` directory means the previous run was cancelled or failed mid-
/// encoding (the workdir is removed on success), so chunks are resumable instead of skippable.
pub(crate) fn output_complete_for_skip(p: &std::path::Path) -> bool {
    if !output_exists_nontrivial(p) {
        return false;
    }
    // A leftover `.av1_work_<stem>/` directory means the previous run was cancelled or failed
    // mid-encoding (the workdir is removed on success): resume from cached chunks instead of
    // skipping.
    !embed::job_tmp_dir(p).is_dir()
}

pub(crate) fn status_to_str(s: &QueueStatus) -> String {
    match s {
        QueueStatus::Pending => "pending".to_string(),
        QueueStatus::Running => "running".to_string(),
        QueueStatus::Done(m) => format!("done:{m}"),
        QueueStatus::Failed(m) => format!("failed:{m}"),
        QueueStatus::Cancelled => "cancelled".to_string(),
    }
}

pub(crate) fn status_from_str(s: &str) -> QueueStatus {
    match s {
        "pending" | "running" => QueueStatus::Pending,
        "cancelled" => QueueStatus::Cancelled,
        s if s.starts_with("done:") => QueueStatus::Done(s[5..].to_string()),
        s if s.starts_with("failed:") => QueueStatus::Failed(s[7..].to_string()),
        _ => QueueStatus::Pending,
    }
}

/// Test-only override for the queue-state path: when set, save/load use it instead of
/// <exe_dir>/queue_state.json, so the persistence tests work on a private file while
/// orphan queue-worker saves from finished tests keep hitting the shared default.
static QUEUE_STATE_PATH_OVERRIDE: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

pub(crate) fn set_queue_state_path_override(p: Option<std::path::PathBuf>) {
    if let Ok(mut g) = QUEUE_STATE_PATH_OVERRIDE.lock() {
        *g = p;
    }
}

fn queue_state_path() -> std::path::PathBuf {
    QUEUE_STATE_PATH_OVERRIDE
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| embed::exe_dir().join("queue_state.json"))
}

/// Serialize the queue state next to the executable as `queue_state.json` so pending items
/// survive a restart (Running items resume as Pending).
pub(crate) fn save_queue_state(items: &[QueueItem]) {
    let json = serde_json::to_string_pretty(
        &items
            .iter()
            .map(|it| {
        let mut m = serde_json::Map::new();
        m.insert("input_path".into(), serde_json::json!(it.input_path.to_string_lossy()));
        m.insert("output_path".into(), serde_json::json!(it.output_path.to_string_lossy()));
        m.insert("rel_subpath".into(), it.rel_subpath.as_ref().map(|p| serde_json::json!(p.display().to_string())).unwrap_or(serde_json::Value::Null));
        m.insert("status".into(), serde_json::json!(status_to_str(&it.status)));
        m.insert("quality_mean".into(), serde_json::json!(it.quality_mean));
        m.insert("quality_p5".into(), serde_json::json!(it.quality_p5));
        m.insert("target_quality".into(), serde_json::json!(it.target_override));
        // Per-file overrides: only written when set, so queue_state.json stays clean for items
        // that simply inherit the FILE DEFAULTS.
        if let Some(v) = it.format_override { m.insert("format_override".into(), serde_json::json!(v)); }
        if let Some(v) = it.preset_override { m.insert("preset_override".into(), serde_json::json!(v)); }
        if let Some((mode, level)) = &it.film_grain_override {
            m.insert("film_grain_override".into(), serde_json::json!({
                "mode": serde_json::to_value(mode).unwrap_or(serde_json::Value::Null),
                "level": *level,
            }));
        }
        if let Some(v) = it.ten_bit_override { m.insert("ten_bit_override".into(), serde_json::json!(v)); }
        if let Some(v) = it.audio_codec_override { m.insert("audio_codec_override".into(), serde_json::json!(v)); }
        if let Some(s) = &it.stereo_3d_override { m.insert("stereo_3d_override".into(), serde_json::to_value(s).unwrap_or(serde_json::Value::Null)); }
        if let Some(t) = &it.track_selection { m.insert("track_selection".into(), serde_json::to_value(t).unwrap_or(serde_json::Value::Null)); }
        // "Apply to folder" flags: only written when on, so old queue_state.json files stay clean.
        if it.folder_sync { m.insert("folder_sync".into(), serde_json::json!(true)); }
        // Flat (single-file) output placement: only written when on, old files stay clean.
        if it.flat_output { m.insert("flat_output".into(), serde_json::json!(true)); }
        if let Some(v) = it.bd_playlist { m.insert("bd_playlist".into(), serde_json::json!(v)); }
        // Cumulative across-sessions time: only written when non-zero, old files stay clean.
        if it.cum_secs > 0.0 { m.insert("cum_secs".into(), serde_json::json!(it.cum_secs)); }
        m
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_default();
    let qpath = queue_state_path();
    if let Err(e) = write_text_atomic(&qpath, &json) {
        eprintln!("queue save failed ({}): {e}", qpath.display());
    }
}

/// Load the persisted queue (if any) and restore it as Pending items.
pub(crate) fn load_queue_state() -> Vec<QueueItem> {
    let path = queue_state_path();
    let data = match std::fs::read_to_string(&path) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let v: serde_json::Value = match serde_json::from_str(&data) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(arr) = v.as_array() else { return Vec::new() };
    let mut out = Vec::new();
    for item in arr {
        let input_path = item.get("input_path").and_then(|x| x.as_str()).map(PathBuf::from);
        let output_path = item.get("output_path").and_then(|x| x.as_str()).map(PathBuf::from);
        let rel_subpath = item.get("rel_subpath").and_then(|x| x.as_str()).map(PathBuf::from);
        let status = item
            .get("status")
            .and_then(|x| x.as_str())
            .map(status_from_str)
            .unwrap_or(QueueStatus::Pending);
        let quality_mean = item.get("quality_mean").and_then(|x| x.as_f64());
        let quality_p5 = item.get("quality_p5").and_then(|x| x.as_f64());
        let target_override = item.get("target_quality").and_then(|x| x.as_f64()).map(|n| n as f32);
        // Per-file overrides: absent keys (older queue_state.json files) simply stay None.
        let format_override = item.get("format_override").and_then(|x| x.as_u64()).map(|n| n as usize);
        let preset_override = item.get("preset_override").and_then(|x| x.as_u64()).map(|n| n as usize);
        let film_grain_override = item.get("film_grain_override").and_then(|x| {
            let mode = x.get("mode").and_then(|m| serde_json::from_value::<FilmGrainMode>(m.clone()).ok())?;
            let level = x.get("level").and_then(|l| l.as_u64()).map(|n| n as usize).unwrap_or(8);
            Some((mode, level))
        });
        let ten_bit_override = item.get("ten_bit_override").and_then(|x| x.as_bool());
        let audio_codec_override = item.get("audio_codec_override").and_then(|x| x.as_u64()).map(|n| n as usize);
        let stereo_3d_override = item.get("stereo_3d_override").and_then(|x| serde_json::from_value::<stereo3d::Stereo3dSetting>(x.clone()).ok());
        let track_selection = item.get("track_selection").and_then(|x| serde_json::from_value::<tracks::TrackSelection>(x.clone()).ok());
        // Single "folder_sync" flag since 0.99.1; older queue_state.json files carry the two
        // per-section flags — either of them being on keeps the unified flag on.
        let folder_sync = item.get("folder_sync").and_then(|x| x.as_bool()).unwrap_or(false)
            || item.get("folder_sync_enc").and_then(|x| x.as_bool()).unwrap_or(false)
            || item.get("folder_sync_streams").and_then(|x| x.as_bool()).unwrap_or(false);
        let bd_playlist = item.get("bd_playlist").and_then(|x| x.as_u64()).map(|n| n as u32);
        let cum_secs = item.get("cum_secs").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let flat_output = item.get("flat_output").and_then(|x| x.as_bool()).unwrap_or(false);
        if let (Some(ip), Some(op)) = (input_path, output_path) {
            out.push(QueueItem { input_path: ip, output_path: op, rel_subpath, status, quality_mean, quality_p5, target_override, format_override, preset_override, film_grain_override, ten_bit_override, audio_codec_override, stereo_3d_override, track_selection, folder_sync, bd_playlist, cum_secs, flat_output });
        }
    }
    out
}
