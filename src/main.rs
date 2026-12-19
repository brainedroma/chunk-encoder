#![cfg_attr(windows, windows_subsystem = "windows")]
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use rfd::FileDialog;
use eframe::egui::{self, Align, CentralPanel, Color32, Layout, Panel, RichText, Ui, Vec2};
use crate::ffmpeg::{CmdLog, LogLevel, LiveProgress, StreamInfo};
use crate::engine::EngineResult;
use crate::chunk_encode::FilmGrainMode;

mod quality;
mod engine;
mod analyze;
mod chunk_encode;
mod ffmpeg;
mod config;
mod report;
mod subtitles;
mod external_audio;
mod disk;
mod stereo3d;
mod mvc;
mod bluray;
mod embed;
mod tracks;
#[cfg(test)]
mod test_utils;

// First option is the default: keep each source file's own container (derived per file,
// falling back to .mkv). The remaining entries are explicit output containers.
const CONTAINERS: [&str; 5] = ["Original", "mp4", "mkv", "webm", "m4v"];
const METRIC_LABELS: [&str; 4] = ["Auto", "VMAF", "XPSNR", "SSIM"];
// Audio stream handling at remux time: "copy" keeps the source codec untouched, the other
// options re-encode the non-video stream to Opus at the given bitrate (bits per second).
const AUDIO_CODEC_OPTIONS: [&str; 3] = ["Copy", "Opus 128k", "Opus 96k"];

fn audio_codec_args(idx: usize) -> (&'static str, u32) {
    match idx {
        0 => ("copy", 0),
        1 => ("opus", 128_000),
        _ => ("opus", 96_000),
    }
}

fn tier_label(q: f32) -> &'static str {
    if q >= 90.0 { "High" } else if q >= 85.0 { "Medium" } else { "Low" }
}

/// Video extensions accepted into the batch queue.
const QUEUE_VIDEO_EXTS: [&str; 10] = [
    "mp4", "mkv", "webm", "m4v", "mov", "avi", "ts", "mts", "wmv", "flv",
];

/// Is this path a recognized video container?
fn is_video_path(p: &std::path::Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
        .is_some_and(|e| QUEUE_VIDEO_EXTS.contains(&e))
}

/// Recursively collect video files under `dir`, skipping already-encoded `.av1.` / `_av1.`
/// outputs and the `.av1_work_*` per-job work folders left next to previous outputs.
fn collect_videos(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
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
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    a.file_name() == b.file_name()
        && std::fs::metadata(a).map(|m| m.len()).ok() == std::fs::metadata(b).map(|m| m.len()).ok()
}

/// Is this file an already-encoded AV1 output (`<stem>.av1.<ext>` or legacy `<stem>_av1.<ext>`)?
fn is_already_encoded(p: &std::path::Path) -> bool {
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
fn effective_container(fmt: &str, input: &std::path::Path) -> String {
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
fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(b.to_string_lossy().as_ref())
}

/// Expand dropped paths into a flat list of video files with their position relative to the
/// dropped root: directories are scanned recursively and their videos sorted by filename (natural
/// order), files pass through unchanged with `None`. The relative path is used to preserve the
/// subfolder structure when writing to the batch output directory.
fn expand_drop_paths(drops: &[std::path::PathBuf]) -> Vec<(std::path::PathBuf, Option<std::path::PathBuf>)> {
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
fn split_natural(s: &str) -> Vec<(bool, String)> {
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
fn cmp_digits(a: &str, b: &str) -> std::cmp::Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    match a.len().cmp(&b.len()) {
        std::cmp::Ordering::Equal => a.cmp(b),
        other => other,
    }
}

/// Case-insensitive natural (human) string comparison: numeric runs compare as numbers.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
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
enum QueueStatus {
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
struct QueueItem {
    input_path: std::path::PathBuf,
    output_path: std::path::PathBuf,
    /// The source file's position relative to the dropped root (for preserving subfolder
    /// structure when writing to the batch output directory).
    rel_subpath: Option<std::path::PathBuf>,
    status: QueueStatus,
    /// Quality metrics recorded when the item finished (persisted in queue_state.json).
    quality_mean: Option<f64>,
    quality_p5: Option<f64>,
    /// Per-item target VMAF override (persisted in queue_state.json as "target_quality");
    /// `None` follows the global Target quality setting.
    target_override: Option<f32>,
    // Per-file overrides for the FILE DEFAULTS values; `None` = inherit the global setting.
    // Changing format_override immediately recomputes output_path (see item_output_path).
    format_override: Option<usize>,
    preset_override: Option<usize>,
    /// `(mode, level)` film-grain override; the level is only meaningful for `Fixed`.
    film_grain_override: Option<(FilmGrainMode, usize)>,
    ten_bit_override: Option<bool>,
    audio_codec_override: Option<usize>,
    stereo_3d_override: Option<stereo3d::Stereo3dSetting>,
    /// Per-file explicit track selection; `None` = the SESSION Tracks filter applies.
    track_selection: Option<tracks::TrackSelection>,
    /// "Apply to folder": this item is the master of its source folder — every Pending item
    /// from the same directory follows its encoding overrides and its track selection (the
    /// track selection only propagates to items whose probed layout matches); while on, the
    /// other items' Options stay read-only.
    folder_sync: bool,
    /// Per-item Blu-ray playlist override; `None` = inherit the application-level selection
    /// (auto = richest playlist). "+ Queue" carries the source bar's dropdown selection over.
    bd_playlist: Option<u32>,
    /// Cumulative wall-clock encoding time for this item across ALL sessions (stops and
    /// version updates included): added at every job close (Done, Failed or mid-flight
    /// cancel). Persisted in queue_state.json; the report's elapsed line shows this total.
    cum_secs: f64,
}

/// Effective target VMAF for a queue item: the per-item override when set, otherwise the
/// global Target quality setting.
fn effective_target(item: &QueueItem, global: f32) -> f64 {
    f64::from(item.target_override.unwrap_or(global))
}

/// Same override-then-global resolution for the remaining per-file settings, applied in
/// start_encoding / run_queue_worker before calling engine::run_workflow.
fn effective_preset(item: &QueueItem, global: usize) -> usize {
    item.preset_override.unwrap_or(global)
}

fn effective_ten_bit(item: &QueueItem, global: bool) -> bool {
    item.ten_bit_override.unwrap_or(global)
}

fn effective_audio_idx(item: &QueueItem, global: usize) -> usize {
    item.audio_codec_override.unwrap_or(global)
}

fn effective_stereo3d(item: &QueueItem, global: stereo3d::Stereo3dSetting) -> stereo3d::Stereo3dSetting {
    item.stereo_3d_override.unwrap_or(global)
}

/// Effective film-grain mode for an item: the override when set, otherwise the global mode
/// (with the global Fixed level materialized, mirroring start_encoding).
fn effective_grain(item: &QueueItem, global_mode: &FilmGrainMode, global_level: usize) -> FilmGrainMode {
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
fn item_output_path(item: &QueueItem, fmt_idx: usize, add_suffix: bool, batch_dir: &Option<PathBuf>) -> PathBuf {
    let fmt = CONTAINERS[item.format_override.unwrap_or(fmt_idx).min(CONTAINERS.len() - 1)];
    queued_output_path(&item.input_path, &item.rel_subpath, fmt, add_suffix, batch_dir)
}

/// True when any per-file override (including the target override and the track selection)
/// is set — drives the "Options*" marker on the queue row.
fn options_active(item: &QueueItem) -> bool {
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
fn options_summary(item: &QueueItem) -> String {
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
fn folder_master<'a>(items: &'a [QueueItem], folder: &std::path::Path) -> Option<&'a QueueItem> {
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
fn propagate_folder_enc(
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
struct FolderSyncReport {
    applied: Vec<PathBuf>,
    skipped: Vec<PathBuf>,
    selection: Option<tracks::TrackSelection>,
    probes: Vec<(PathBuf, tracks::ItemProbe)>,
}

/// Fixed ladder of per-item VMAF overrides offered by the queue row selector. The entry
/// equal to the global target is omitted at render time ("Global" already covers it).
const QUEUE_VMAF_LADDER: [f32; 11] = [80.0, 85.0, 88.0, 90.0, 92.0, 94.0, 95.0, 96.0, 97.0, 98.0, 99.0];

/// Build the queue-row VMAF selector options: `(label, override_value)` pairs, the first
/// entry being the global default. Pure so the UI and the tests share one definition.
fn queue_vmaf_options(global: f32) -> Vec<(String, Option<f32>)> {
    let mut out = vec![(format!("VMAF global ({:.0})", global), None)];
    for v in QUEUE_VMAF_LADDER {
        if (v - global).abs() > 0.05 {
            out.push((format!("VMAF {:.0}", v), Some(v)));
        }
    }
    out
}

/// Add a language token to the discovered-languages list (unique, sorted).
fn merge_languages(into: &mut Vec<String>, lang: &str) {
    if lang.is_empty() {
        return;
    }
    if !into.iter().any(|t| t == lang) {
        into.push(lang.to_string());
        into.sort();
    }
}

/// Button label of the GLOBAL ENGINE "Tracks" menu: summarizes what the menu edits — the
/// global language filter when several distinct queue files exist, otherwise the loaded
/// source's stream selection.
fn tracks_button_label(f: &tracks::TrackFilter, sel: &Option<tracks::TrackSelection>, multi: bool) -> String {
    if multi {
        if f.keep_all {
            "Keep all".to_string()
        } else if f.langs.is_empty() {
            "No languages".to_string()
        } else {
            f.langs.join(", ")
        }
    } else if sel.is_some() {
        "Custom".to_string()
    } else {
        "All streams".to_string()
    }
}

/// Quick language toggles shown above the detailed stream list in the Tracks menu, only when
/// several distinct queue files exist: the global keep-all flag plus one checkbox per
/// discovered language, editing the global [`tracks::TrackFilter`]. Unchecking any language
/// automatically drops out of "Keep all" (all other languages stay checked); re-checking
/// "Keep all" re-enables everything.
fn draw_language_filter_menu(ui: &mut egui::Ui, f: &mut tracks::TrackFilter, langs: &[String]) {
    let mut keep_all = f.keep_all;
    if ui.checkbox(&mut keep_all, "Keep all tracks")
        .on_hover_text("Keep every audio/subtitle stream and every sidecar file. Unchecking a language below switches to an explicit language filter; re-checking restores keep-all.")
        .changed()
    {
        f.keep_all = keep_all;
        // Toggling keep-all keeps every language checked either way: the explicit filter then
        // matches exactly what keep-all would keep, until a language is unchecked.
        f.langs = langs.to_vec();
    }
    if langs.is_empty() {
        ui.label(RichText::new("No languages discovered yet.\nLoad a source or open a queue item's Options… to probe its streams.").small().weak());
    } else {
        for token in langs {
            // With keep-all on, every language shows checked; the stored list only matters
            // once keep-all is off.
            let mut on = f.keep_all || f.langs.iter().any(|t| t == token);
            if ui.checkbox(&mut on, token)
                .on_hover_text(format!("Keep streams whose language is '{token}'."))
                .changed()
            {
                if !on {
                    // Unchecking drops out of keep-all and keeps all other languages checked.
                    f.keep_all = false;
                    f.langs = langs.iter().filter(|t| *t != token).cloned().collect();
                } else if !f.langs.iter().any(|t| t == token) {
                    f.langs.push(token.clone());
                }
            }
        }
    }
}

/// Checkbox label for one probed stream: `#<index> [<lang>] <codec> <channels> — <title>`
/// (title omitted when empty; "[und]" when the stream carries no language tag).
fn stream_label(t: &tracks::TrackInfo) -> String {
    let lang = if t.language.is_empty() { "und" } else { &t.language };
    let ch = if t.channels > 0 { format!(" {}ch", t.channels) } else { String::new() };
    let ti = if t.title.is_empty() { String::new() } else { format!(" — {}", t.title) };
    let fo = if t.forced { " (forced)" } else { "" };
    format!("#{} [{}] {}{}{}{}", t.index, lang, t.codec, ch, ti, fo)
}

/// Checkbox label for one sidecar file: `[<lang>] <kind> — <title>`.
fn sidecar_label(language: &str, title: &str, kind: &str) -> String {
    let lang = if language.is_empty() || language == "und" { "und" } else { language };
    let ti = if title.is_empty() { String::new() } else { format!(" — {title}") };
    format!("[{lang}] {kind}{ti}")
}

/// The shared stream-selection section used by both the queue-row "Options…" popup and the
/// GLOBAL ENGINE → "Tracks" menu: grouped Audio/Subtitles/sidecar checkboxes followed by
/// Chapters and Attachments and a "Reset to defaults" button. `current` is the file's stored
/// selection (`None` = keep everything). Returns the new selection when anything was toggled
/// and whether "Reset to defaults" was clicked; the caller decides what a reset means.
fn draw_stream_selection_menu(
    ui: &mut egui::Ui,
    pi: &tracks::ItemProbe,
    current: &Option<tracks::TrackSelection>,
    // in_footer hides the internal "Reset to defaults" button: the queue Options
    // popup draws it in the footer row instead (item-wide action, not streams-only).
    in_footer: bool,
) -> (Option<tracks::TrackSelection>, bool) {
    let (sa, ss, se, sea, mut ch, mut at) = match current {
        None => (None, None, None, None, true, true),
        Some(t) => (
            t.audio.clone(), t.subs.clone(), t.ext_subs.clone(), t.ext_audio.clone(),
            t.chapters.unwrap_or(true), t.attachments.unwrap_or(true),
        ),
    };
    let audio_tracks: Vec<&tracks::TrackInfo> = pi.tracks.iter().filter(|t| t.kind == tracks::TrackKind::Audio).collect();
    let sub_tracks: Vec<&tracks::TrackInfo> = pi.tracks.iter().filter(|t| t.kind == tracks::TrackKind::Subtitle).collect();
    let mut a_ck: Vec<bool> = (0..audio_tracks.len()).map(|i| sa.as_ref().map(|v| v.contains(&i)).unwrap_or(true)).collect();
    let mut s_ck: Vec<bool> = (0..sub_tracks.len()).map(|i| ss.as_ref().map(|v| v.contains(&i)).unwrap_or(true)).collect();
    let mut es_ck: Vec<bool> = (0..pi.ext_subs.len()).map(|i| se.as_ref().map(|v| v.contains(&i)).unwrap_or(true)).collect();
    let mut ea_ck: Vec<bool> = (0..pi.ext_audio.len()).map(|i| sea.as_ref().map(|v| v.contains(&i)).unwrap_or(true)).collect();
    let mut dirty = false;
    if !audio_tracks.is_empty() {
        ui.label(RichText::new("Audio:").small());
        for (i, t) in audio_tracks.iter().enumerate() {
            if ui.checkbox(&mut a_ck[i], stream_label(t)).changed() { dirty = true; }
        }
    }
    if !sub_tracks.is_empty() {
        ui.label(RichText::new("Subtitles:").small());
        for (i, t) in sub_tracks.iter().enumerate() {
            if ui.checkbox(&mut s_ck[i], stream_label(t)).changed() { dirty = true; }
        }
    }
    if !pi.ext_subs.is_empty() {
        ui.label(RichText::new("Sidecar subtitles:").small());
        for (i, e) in pi.ext_subs.iter().enumerate() {
            if ui.checkbox(&mut es_ck[i], sidecar_label(&e.1, &e.2, "srt")).changed() { dirty = true; }
        }
    }
    if !pi.ext_audio.is_empty() {
        ui.label(RichText::new("Sidecar audio:").small());
        for (i, e) in pi.ext_audio.iter().enumerate() {
            if ui.checkbox(&mut ea_ck[i], sidecar_label(&e.1, &e.2, "audio")).changed() { dirty = true; }
        }
    }
    if ui.checkbox(&mut ch, "Chapters")
        .on_hover_text("Copy the source's chapters into the output.")
        .changed()
    {
        dirty = true;
    }
    if ui.checkbox(&mut at, "Attachments")
        .on_hover_text("Copy embedded attachments (fonts, cover art) into the output.")
        .changed()
    {
        dirty = true;
    }
    let mut reset = false;
    if !in_footer {
        ui.add_space(4.0);
        if ui.button(RichText::new("Reset to defaults").small()).clicked() {
            reset = true;
        }
    }
    let new_sel = if dirty {
        let pick = |v: &Vec<bool>| -> Vec<usize> { (0..v.len()).filter(|&i| v[i]).collect() };
        Some(tracks::TrackSelection {
            audio: Some(pick(&a_ck)),
            subs: Some(pick(&s_ck)),
            ext_subs: Some(pick(&es_ck)),
            ext_audio: Some(pick(&ea_ck)),
            chapters: Some(ch),
            attachments: Some(at),
        })
    } else {
        None
    };
    (new_sel, reset)
}
/// Dropdown entry label for an encoder: the catalogue label, or the same with a
/// "(not detected)" suffix when this ffmpeg build cannot use it (v0.95 availability marker).
fn encoder_entry_label(label: &str, detected: bool) -> String {
    if detected { label.to_string() } else { format!("{}  (not detected)", label) }
}

/// Human-readable preview label for an external audio file: `<title> (<ext>)`,
/// e.g. "Italiano (ac3)". Shared by the GUI preview line and the --dry-run plan.
fn audio_preview_label(a: &crate::external_audio::ExternalAudio) -> String {
    let ext = a.path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    format!("{} ({})", a.title, ext)
}

/// Map the 3D Mode dropdown index onto the stereo setting (shared by start_encoding,
/// start_queue and the --dry-run plan).
fn stereo3d_setting_of(idx: usize) -> stereo3d::Stereo3dSetting {
    match idx {
        1 => stereo3d::Stereo3dSetting::Off,
        2 => stereo3d::Stereo3dSetting::Sbs,
        3 => stereo3d::Stereo3dSetting::Tab,
        _ => stereo3d::Stereo3dSetting::Auto,
    }
}

/// Worker values accepted by the UI/CLI: 0 = Auto (resolution-aware worker count), otherwise a fixed 1-8.
const WORKER_OPTIONS: [usize; 7] = [0, 1, 2, 3, 4, 6, 8];

/// Map any worker value onto the accepted set; unknown values (e.g. from an old
/// settings.json) fall back to Auto.
fn normalize_workers(v: usize) -> usize {
    WORKER_OPTIONS.iter().copied().find(|&w| w == v).unwrap_or(0)
}

/// Persisted UI settings (saved next to the executable as `settings.json`).
#[derive(Clone, PartialEq, Debug)]
struct SavedPrefs {
    format_idx: usize,
    encoder_idx: usize,
    preset_idx: usize,
    workers: usize,
    metric_idx: usize,
    target_quality: f32,
    /// True once the user set the target explicitly; disables the v1.0.16 default target.
    target_custom: bool,
    film_grain_mode: FilmGrainMode,
    film_grain_level: usize,
    ten_bit: bool,
    floor_enabled: bool,
    floor_pct: f32,
    theme_mode: ThemeMode,
    batch_output_dir: String,
    add_av1_suffix: bool,
    skip_existing: bool,
    save_log: bool,
    hide_ffmpeg_cmds: bool,
    /// Also hide the `[PROC] pid=...` process-lifecycle lines in the console view (persisted).
    hide_proc_lines: bool,
    /// Prefix every console line with its local wall-clock time (persisted).
    log_timestamps: bool,
    /// Last track selection made in an Options window, plus the fingerprint of the probed
    /// layout it was made on: newly queued items whose layout matches get it pre-applied, so
    /// the choice survives restarts and re-queued batches of the same series.
    last_track_selection: Option<tracks::TrackSelection>,
    last_track_fingerprint: String,
    /// Languages of the tracks the remembered selection keeps (audio, subs): carried
    /// across files whose track layout differs from the source it was made on.
    last_track_langs: (Vec<String>, Vec<String>),
    audio_codec_idx: usize,
    /// 3D stereoscopy mode: Auto / Off / SBS / TAB (persisted as "stereo_3d_mode").
    stereo_3d: stereo3d::Stereo3dSetting,
    /// SESSION-level default track-filter rule (persisted as "track_filter"; absent keys in
    /// older settings.json fall back to the keep-all default).
    track_filter: tracks::TrackFilter,
    /// Last folder used in a file/folder dialog; the next dialog opens there when it still exists.
    last_folder: String,
}

/// Theme selection for the window. `Auto` follows the operating system's preferred color scheme at
/// runtime; `Dark` / `Light` force a fixed theme regardless of the OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Auto,
    Dark,
    Light,
}

fn load_settings() -> Option<SavedPrefs> {
    let path = embed::exe_dir().join("settings.json");
    let data = std::fs::read_to_string(&path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&data).ok()?;
    Some(SavedPrefs {
        format_idx: v.get("format_idx").and_then(|x| x.as_u64()).map(|n| n as usize).unwrap_or(0).min(CONTAINERS.len() - 1),
        encoder_idx: v.get("encoder_idx").and_then(|x| x.as_u64()).map(|n| n as usize).unwrap_or(0).min(crate::config::encoders().len() - 1),
        preset_idx: v.get("preset_idx").and_then(|x| x.as_u64()).map(|n| n as usize).unwrap_or(crate::config::DEFAULT_PRESET_IDX).min(7),
        workers: v.get("workers").and_then(|x| x.as_u64()).map(|n| normalize_workers(n as usize)).unwrap_or(0),
        metric_idx: {
            // v0.99.2 and earlier stored 0=VMAF 1=XPSNR 2=SSIM; the Auto scheme inserts
            // Auto at the head, so old values shift by one (0 -> Auto, kept as default).
            let raw = v.get("metric_idx").and_then(|x| x.as_u64()).map(|n| n as usize).unwrap_or(0);
            let migrated = if raw <= 2 && v.get("metric_scheme").is_none() { if raw == 0 { 0 } else { raw + 1 } } else { raw };
            migrated.min(METRIC_LABELS.len() - 1)
        },
        target_quality: v.get("target_quality").and_then(|x| x.as_f64()).map(|n| n as f32).unwrap_or(94.0).clamp(70.0, 110.0),
        target_custom: v.get("target_custom").and_then(|x| x.as_bool()).unwrap_or(false),
        film_grain_mode: match v.get("film_grain_mode") {
            Some(m) => serde_json::from_value::<FilmGrainMode>(m.clone()).ok().unwrap_or(FilmGrainMode::Auto),
            None => if v.get("enable_film_grain").and_then(|x| x.as_bool()).unwrap_or(false) {
                FilmGrainMode::Auto
            } else {
                FilmGrainMode::Auto
            },
        },
        film_grain_level: v.get("film_grain_level").and_then(|x| x.as_u64()).map(|n| n as usize).unwrap_or(8).clamp(1, 35),
        ten_bit: v.get("ten_bit").and_then(|x| x.as_bool()).unwrap_or(true),
        floor_enabled: v.get("floor_enabled").and_then(|x| x.as_bool()).unwrap_or(false),
        floor_pct: v.get("floor_pct").and_then(|x| x.as_f64()).map(|n| n as f32).unwrap_or(60.0).clamp(10.0, 100.0),
        theme_mode: match v.get("theme") {
            Some(t) => match t.as_str().map(|s| s.to_ascii_lowercase()).as_deref() {
                Some("auto") => ThemeMode::Auto,
                Some("dark") => ThemeMode::Dark,
                Some("light") => ThemeMode::Light,
                _ => ThemeMode::Auto,
            },
            None => match v.get("theme_dark").and_then(|x| x.as_bool()) {
                Some(true) => ThemeMode::Dark,
                Some(false) => ThemeMode::Light,
                None => ThemeMode::Auto,
            },
        },
        batch_output_dir: v.get("batch_output_dir").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
        // Read the new "add_av1_suffix" key, falling back to the legacy "keep_av1_suffix" for old settings.json files.
        add_av1_suffix: v.get("add_av1_suffix").and_then(|x| x.as_bool())
            .or_else(|| v.get("keep_av1_suffix").and_then(|x| x.as_bool()))
            .unwrap_or(false),
        skip_existing: v.get("skip_existing").and_then(|x| x.as_bool()).unwrap_or(true),
        save_log: v.get("save_log").and_then(|x| x.as_bool()).unwrap_or(false),
        hide_ffmpeg_cmds: v.get("hide_ffmpeg_cmds").and_then(|x| x.as_bool()).unwrap_or(true),
        hide_proc_lines: v.get("hide_proc_lines").and_then(|x| x.as_bool()).unwrap_or(false),
        log_timestamps: v.get("log_timestamps").and_then(|x| x.as_bool()).unwrap_or(true),
        last_track_selection: v.get("last_track_selection").and_then(|x| serde_json::from_value::<tracks::TrackSelection>(x.clone()).ok()),
        last_track_fingerprint: v.get("last_track_fingerprint").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        last_track_langs: {
            let mut al: Vec<String> = Vec::new();
            let mut sl: Vec<String> = Vec::new();
            if let Some(arr) = v.get("last_track_langs").and_then(|x| x.as_array())
                && arr.len() == 2
            {
                al = arr[0].as_array().map(|a| a.iter().filter_map(|s| s.as_str()).map(|s| s.to_string()).collect()).unwrap_or_default();
                sl = arr[1].as_array().map(|a| a.iter().filter_map(|s| s.as_str()).map(|s| s.to_string()).collect()).unwrap_or_default();
            }
            (al, sl)
        },
        audio_codec_idx: v.get("audio_codec_idx").and_then(|x| x.as_u64()).map(|n| n as usize).unwrap_or(0).min(AUDIO_CODEC_OPTIONS.len() - 1),
        stereo_3d: v.get("stereo_3d_mode")
            .and_then(|x| x.as_str())
            .and_then(stereo3d::parse_stereo3d_arg)
            .unwrap_or_default(),
        // Older settings.json files have no "track_filter" key: fall back to keep-all.
        track_filter: v.get("track_filter")
            .and_then(|x| serde_json::from_value::<tracks::TrackFilter>(x.clone()).ok())
            .unwrap_or_default(),
        last_folder: v.get("last_folder").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
    })
}

/// Write `text` to `path` atomically: serialize into a temporary sibling first, then rename it
/// over the target. A crash mid-write can then never leave a half-written settings.json /
/// queue_state.json behind — on restart the previous complete file is still there. Falls back
/// to a direct write when the rename is not possible (e.g. cross-device).
fn write_text_atomic(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Rename failed (should not happen for a same-directory sibling): fall back to a
            // direct write so the state is never lost entirely.
            std::fs::write(path, text)?;
            let _ = std::fs::remove_file(&tmp);
            let _ = e;
            Ok(())
        }
    }
}

fn save_settings(p: &SavedPrefs) {
    let path = embed::exe_dir().join("settings.json");
    let json = serde_json::json!({
        "format_idx": p.format_idx,
        "encoder_idx": p.encoder_idx,
        "preset_idx": p.preset_idx,
        "workers": p.workers,
        "metric_idx": p.metric_idx,
        "metric_scheme": 1,
        "target_quality": p.target_quality,
        "target_custom": p.target_custom,
        "film_grain_mode": serde_json::to_value(p.film_grain_mode).unwrap_or(serde_json::Value::Null),
        "film_grain_level": p.film_grain_level,
        "ten_bit": p.ten_bit,
        "floor_enabled": p.floor_enabled,
        "floor_pct": p.floor_pct,
        "theme": serde_json::to_value(p.theme_mode).unwrap_or(serde_json::Value::String("auto".into())),
        "batch_output_dir": p.batch_output_dir,
        "add_av1_suffix": p.add_av1_suffix,
        "skip_existing": p.skip_existing,
        "save_log": p.save_log,
        "hide_ffmpeg_cmds": p.hide_ffmpeg_cmds,
        "hide_proc_lines": p.hide_proc_lines,
        "log_timestamps": p.log_timestamps,
        "audio_codec_idx": p.audio_codec_idx,
        "stereo_3d_mode": serde_json::to_value(p.stereo_3d).unwrap_or(serde_json::Value::String("auto".into())),
        "track_filter": serde_json::to_value(&p.track_filter).unwrap_or(serde_json::Value::Null),
        "last_folder": p.last_folder,
        "last_track_selection": p.last_track_selection.as_ref().map(|t| serde_json::to_value(t).unwrap_or(serde_json::Value::Null)).unwrap_or(serde_json::Value::Null),
        "last_track_fingerprint": p.last_track_fingerprint,
        "last_track_langs": serde_json::json!([p.last_track_langs.0, p.last_track_langs.1]),
    });
    if let Err(e) = write_text_atomic(&path, &serde_json::to_string_pretty(&json).unwrap_or_default()) {
        eprintln!("settings save failed ({}): {e}", path.display());
    }
}

/// Compute the output path for a queued item: under the batch output directory in a subfolder
/// named after the source's own folder when one is set, otherwise next to the source file. The name is
/// `<stem>.av1.<fmt>` when the ".av1" suffix is enabled or the plain name would equal the input
/// file itself, else `<stem>.<fmt>`; parent directories are created as needed.
fn queued_output_path(
    input: &std::path::Path,
    _rel_subpath: &Option<std::path::PathBuf>,
    fmt: &str,
    add_suffix: bool,
    batch_dir: &Option<std::path::PathBuf>,
) -> std::path::PathBuf {
    let stem = input.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "video".to_string());
    let ext = effective_container(fmt, input);
    // rel_subpath is the source's path relative to the dropped root (filename included); only
    // its parent (the relative subfolder) may be recreated under the batch directory, so the
    // output never lands inside a folder named after the source file itself.
    // With a batch output directory, each source folder group writes into its own subfolder
    // named after the source's parent directory (base/<folder>/<file>).
    let dir = match (batch_dir, input.parent().and_then(|p| p.file_name())) {
        (Some(bd), Some(name)) => bd.join(name),
        (Some(bd), None) => bd.clone(),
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
fn output_exists_nontrivial(p: &std::path::Path) -> bool {
    matches!(std::fs::metadata(p), Ok(m) if m.len() > 10 * 1024)
}

/// True when the output is a complete, non-trivial file AND no active work directory remains
/// next to it — i.e. a previous run fully finished this item so it can be auto-skipped. A
/// leftover `.av1_work_<stem>/` directory means the previous run was cancelled or failed mid-
/// encoding (the workdir is removed on success), so chunks are resumable instead of skippable.
fn output_complete_for_skip(p: &std::path::Path) -> bool {
    if !output_exists_nontrivial(p) {
        return false;
    }
    // A leftover `.av1_work_<stem>/` directory means the previous run was cancelled or failed
    // mid-encoding (the workdir is removed on success): resume from cached chunks instead of
    // skipping.
    !embed::job_tmp_dir(p).is_dir()
}

fn status_to_str(s: &QueueStatus) -> String {
    match s {
        QueueStatus::Pending => "pending".to_string(),
        QueueStatus::Running => "running".to_string(),
        QueueStatus::Done(m) => format!("done:{m}"),
        QueueStatus::Failed(m) => format!("failed:{m}"),
        QueueStatus::Cancelled => "cancelled".to_string(),
    }
}

fn status_from_str(s: &str) -> QueueStatus {
    match s {
        "pending" | "running" => QueueStatus::Pending,
        "cancelled" => QueueStatus::Cancelled,
        s if s.starts_with("done:") => QueueStatus::Done(s[5..].to_string()),
        s if s.starts_with("failed:") => QueueStatus::Failed(s[7..].to_string()),
        _ => QueueStatus::Pending,
    }
}

/// Serialize the queue state next to the executable as `queue_state.json` so pending items
/// survive a restart (Running items resume as Pending).
fn save_queue_state(items: &[QueueItem]) {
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
        if let Some(v) = it.bd_playlist { m.insert("bd_playlist".into(), serde_json::json!(v)); }
        // Cumulative across-sessions time: only written when non-zero, old files stay clean.
        if it.cum_secs > 0.0 { m.insert("cum_secs".into(), serde_json::json!(it.cum_secs)); }
        m
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_default();
    let qpath = embed::exe_dir().join("queue_state.json");
    if let Err(e) = write_text_atomic(&qpath, &json) {
        eprintln!("queue save failed ({}): {e}", qpath.display());
    }
}

/// Load the persisted queue (if any) and restore it as Pending items.
fn load_queue_state() -> Vec<QueueItem> {
    let path = embed::exe_dir().join("queue_state.json");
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
        if let (Some(ip), Some(op)) = (input_path, output_path) {
            out.push(QueueItem { input_path: ip, output_path: op, rel_subpath, status, quality_mean, quality_p5, target_override, format_override, preset_override, film_grain_override, ten_bit_override, audio_codec_override, stereo_3d_override, track_selection, folder_sync, bd_playlist, cum_secs });
        }
    }
    out
}

/// Format a duration in seconds as `MM:SS` (or `HH:MM:SS` when one hour or more).
fn fmt_duration(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let d = total / 86400;
    let h = (total % 86400) / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if d > 0 {
        // Past 24 hours the cumulative-hours field stops being scannable; switch to a
        // days-based format so long queue ETAs stay readable (e.g. "47d 23:43:39").
        format!("{d}d {h:02}:{m:02}:{s:02}")
    } else if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Color for a single console log line. In Light mode the colors are content-based and high-contrast
/// on the light card background; in Dark mode we fall back to the level-based palette.
fn log_line_color(msg: &str, level: LogLevel, dark: bool) -> Color32 {
    // Executable command lines (ffmpeg.exe / ffprobe.exe ...) render as neutral slate gray,
    // so flags like "-loglevel error" inside them aren't mistaken for real errors.
    let lower = msg.to_lowercase();
    if lower.contains("ffmpeg.exe") || lower.contains("ffprobe.exe") {
        return if dark {
            Color32::from_rgb(185, 195, 210)
        } else {
            Color32::from_rgb(55, 65, 81)
        };
    }
    // VMAF measurement verdicts (model in use, final whole-file check) render in the green
    // Success color: they are the quality conclusions the user wants to spot at a glance,
    // and they stay visible even with the "Hide cmds" console filter active.
    if lower.starts_with("[vmaf]") {
        if lower.contains("failed") || lower.contains("missing") {
            return if dark {
                Color32::from_rgb(235, 195, 80)
            } else {
                Color32::from_rgb(180, 83, 9)
            };
        }
        return if dark {
            Color32::from_rgb(90, 220, 120)
        } else {
            Color32::from_rgb(16, 135, 65)
        };
    }
    // The "[ENCODERS] Available: ..." summary is logged at Info level by config::detect_available;
    // render it in the green Success color so the positive result reads clearly.
    if lower.starts_with("[encoders] available") {
        return if dark {
            Color32::from_rgb(90, 220, 120)
        } else {
            Color32::from_rgb(16, 135, 65)
        };
    }
    // The single muted "[ENCODERS] Not available on this system" summary line renders in neutral
    // gray (informational, not a warning); the matching "Available" summary is handled above.
    if lower.starts_with("[encoders] not available") {
        return if dark {
            Color32::from_rgb(130, 140, 150)
        } else {
            Color32::from_rgb(107, 114, 128)
        };
    }
    if dark {
        // Neutral [CHUNK ...] / [REF ...] status lines (warm-start, promoted, instant resume, scene noise, …)
        // get a distinct cyan accent; level-based colors keep their precedence for the rest.
        if level == LogLevel::Info && (lower.starts_with("[chunk") || lower.starts_with("[ref")) {
            return Color32::from_rgb(80, 220, 255);
        }
        match level {
            LogLevel::Info => Color32::from_rgb(160, 175, 190),
            LogLevel::Warning => Color32::from_rgb(235, 195, 80),
            LogLevel::Retry => Color32::from_rgb(120, 180, 235),
            LogLevel::Error => Color32::from_rgb(235, 90, 90),
            LogLevel::Success => Color32::from_rgb(90, 220, 120),
        }
    } else {
        if lower.contains("[error]") || lower.contains("error:") || lower.contains("failed") || lower.contains("max retries exhausted") {
            Color32::from_rgb(185, 28, 28)
        } else if lower.contains("accepted") || level == LogLevel::Success {
            // Positive status lines (chunk ACCEPTED, "Detected quality metric… Ready", "[DONE] Finished"):
            // vivid emerald in Light mode.
            Color32::from_rgb(16, 135, 65)
        } else if lower.contains("retry") || level == LogLevel::Warning {
            Color32::from_rgb(180, 83, 9)
        } else if lower.contains("[phase]") || lower.contains("[setup]") {
            Color32::from_rgb(29, 78, 216)
        } else if lower.starts_with("[chunk") || lower.starts_with("[ref") {
            // Neutral [CHUNK ...] / [REF ...] status lines (warm-start, promoted, instant resume, scene noise, …):
            // distinct light-blue accent on the light card, keeping green/amber/red for the levels above.
            Color32::from_rgb(0, 124, 206)
        } else {
            Color32::from_rgb(31, 41, 55)
        }
    }
}

/// Per-theme visual overrides applied on top of egui's defaults every frame. The Light theme
/// gets softer, less-glaring surfaces and a subtle border around interactive widgets; the Dark
/// theme uses a cohesive dark-slate charcoal with distinctly darker input/log surfaces.
fn custom_visuals(dark: bool) -> egui::Visuals {
    let mut v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    if dark {
        // Dark theme: near-black body, slightly lighter panels, clearly-bordered widgets.
        v.panel_fill = Color32::from_rgb(23, 25, 28);
        v.window_fill = Color32::from_rgb(23, 25, 28);
        v.extreme_bg_color = Color32::from_rgb(42, 47, 52);
        v.faint_bg_color = Color32::from_rgb(34, 38, 42);
        v.widgets.inactive.bg_fill = Color32::from_rgb(42, 47, 52);
        v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, Color32::from_rgb(92, 100, 108));
    } else {
        // Light theme: neutral body, white input fields, medium-gray buttons with firm borders.
        v.panel_fill = Color32::from_rgb(236, 236, 236);
        v.window_fill = Color32::from_rgb(236, 236, 236);
        v.extreme_bg_color = Color32::from_rgb(255, 255, 255);
        v.faint_bg_color = Color32::from_rgb(242, 242, 242);
        v.widgets.inactive.bg_fill = Color32::from_rgb(232, 232, 232);
        v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, Color32::from_rgb(168, 168, 168));
    }
    // Selected rows inside dropdowns / active checkboxes: high-contrast fills with a dark
    // (dark theme) or white (light theme) stroke, so selections never render light-on-amber.
    if dark {
        v.selection.bg_fill = Color32::from_rgb(245, 166, 35);
        v.selection.stroke = egui::Stroke::new(1.0, Color32::from_rgb(20, 22, 26));
    } else {
        v.selection.bg_fill = Color32::from_rgb(194, 65, 12);
        v.selection.stroke = egui::Stroke::new(1.0, Color32::WHITE);
    }
    v
}

/// Screenshot mode: capture the window's full rect to `path` as a PNG (PrintWindow + GetDIBits,
/// no extra runtime dependencies) and exit. Only used by the CHUNKENCODER_SHOT hook.
#[cfg(windows)]
mod shot_capture {
    use std::ffi::c_void;

    #[repr(C)]
    pub(super) struct POINT {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub(super) struct RECT {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    #[repr(C)]
    pub(super) struct BITMAPINFOHEADER {
        pub bi_size: u32,
        pub bi_width: i32,
        pub bi_height: i32,
        pub bi_planes: u16,
        pub bi_bitcount: u16,
        pub bi_compression: u32,
        pub bi_sizeimage: u32,
        pub bi_xppm: i32,
        pub bi_yppm: i32,
        pub bi_clrused: u32,
        pub bi_clrimp: u32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn GetWindowRect(hwnd: isize, rect: *mut RECT) -> i32;
        pub fn PrintWindow(hwnd: isize, hdc: *mut c_void, flags: u32) -> i32;
        pub fn GetClientRect(hwnd: isize, rect: *mut RECT) -> i32;
        pub fn ClientToScreen(hwnd: isize, point: *mut POINT) -> i32;
        pub fn GetDC(hwnd: isize) -> *mut c_void;
        pub fn ReleaseDC(hwnd: isize, hdc: *mut c_void) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        pub fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
        pub fn CreateCompatibleBitmap(hdc: *mut c_void, w: i32, h: i32) -> *mut c_void;
        pub fn SelectObject(hdc: *mut c_void, o: *mut c_void) -> *mut c_void;
        pub fn BitBlt(
            d: *mut c_void, x: i32, y: i32, w: i32, h: i32,
            s: *mut c_void, sx: i32, sy: i32, rop: u32,
        ) -> i32;
        pub fn GetDIBits(
            hdc: *mut c_void, bmp: *mut c_void, start: u32, lines: u32,
            bits: *mut u8, bmi: *mut BITMAPINFOHEADER, usage: u32,
        ) -> i32;
        pub fn DeleteDC(hdc: *mut c_void) -> i32;
        pub fn DeleteObject(o: *mut c_void) -> i32;
    }
}

#[cfg(windows)]
fn capture_window_to_png(frame: &eframe::Frame, path: &std::path::Path) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let wh = match frame.window_handle() {
        Ok(h) => h,
        Err(_) => { eprintln!("shot: no window handle"); std::process::exit(1); }
    };
    let RawWindowHandle::Win32(w) = wh.as_raw() else {
        eprintln!("shot: not a Windows window");
        std::process::exit(1);
    };
    let hwnd = w.hwnd.get() as isize;

    unsafe {
        let mut r = shot_capture::RECT::default();
        shot_capture::GetWindowRect(hwnd, &mut r);
        let mut rc = shot_capture::RECT::default();
        shot_capture::GetClientRect(hwnd, &mut rc);
        let mut cp = shot_capture::POINT { x: 0, y: 0 };
        shot_capture::ClientToScreen(hwnd, &mut cp);
        let w = (rc.right - rc.left).max(0) as u32;
        let h = (rc.bottom - rc.top).max(0) as u32;
        eprintln!("shot: win {}x{} client {}x{} client_origin {}x{}", w, h, (rc.right - rc.left) as u32, (rc.bottom - rc.top) as u32, cp.x - r.left, cp.y - r.top);
        if w == 0 || h == 0 { eprintln!("shot: empty window rect"); std::process::exit(1); }
        let hdc = shot_capture::GetDC(hwnd);
        let mem = shot_capture::CreateCompatibleDC(hdc);
        let bmp = shot_capture::CreateCompatibleBitmap(hdc, w as i32, h as i32);
        let old = shot_capture::SelectObject(mem, bmp);
        // PrintWindow renders the window's own surface (PW_RENDERFULLCONTENT for
        // DWM-composed content): overlapping topmost windows (agent overlays, toasts)
        // never bleed into the capture the way a BitBlt of the screen region would.
        // Its surface originates at the WINDOW top-left (frame included), so the client
        // area sits at the frame offset (ox, oy) inside it: render the whole window into
        // a second DC first, then crop the client rectangle out of it. Grabbing the
        // client size from (0,0) directly instead yields the border strips on the left/
        // top and cuts the bottom/right of the client.
        let ww = (r.right - r.left).max(0);
        let hh = (r.bottom - r.top).max(0);
        let (ox, oy) = (cp.x - r.left, cp.y - r.top);
        let memw = shot_capture::CreateCompatibleDC(hdc);
        let bmpw = shot_capture::CreateCompatibleBitmap(hdc, ww, hh);
        let oldw = shot_capture::SelectObject(memw, bmpw);
        shot_capture::PrintWindow(hwnd, memw, 2);
        let crop_ok = ox >= 0 && oy >= 0 && ox + w as i32 <= ww && oy + h as i32 <= hh;
        if crop_ok {
            shot_capture::BitBlt(mem, 0, 0, w as i32, h as i32, memw, ox, oy, 0x00CC0020); // SRCCOPY
        } else {
            eprintln!("shot: unexpected frame geometry ox={ox} oy={oy} ww={ww} hh={hh}");
            shot_capture::BitBlt(mem, 0, 0, w as i32, h as i32, memw, 0, 0, 0x00CC0020);
        }
        let mut bmi = shot_capture::BITMAPINFOHEADER {
            bi_size: std::mem::size_of::<shot_capture::BITMAPINFOHEADER>() as u32,
            bi_width: w as i32,
            bi_height: -(h as i32), // top-down DIB
            bi_planes: 1,
            bi_bitcount: 32,
            bi_compression: 0, // BI_RGB
            bi_sizeimage: 0,
            bi_xppm: 0,
            bi_yppm: 0,
            bi_clrused: 0,
            bi_clrimp: 0,
        };
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        shot_capture::GetDIBits(mem, bmp, 0, h, buf.as_mut_ptr(), &mut bmi, 0); // DIB_RGB_COLORS
        shot_capture::SelectObject(mem, old);
        shot_capture::DeleteObject(bmp);
        shot_capture::DeleteDC(mem);
        shot_capture::SelectObject(memw, oldw);
        shot_capture::DeleteObject(bmpw);
        shot_capture::DeleteDC(memw);
        shot_capture::ReleaseDC(hwnd, hdc);
        // GetDIBits yields BGRA; PNG wants RGBA.
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        if let Err(e) = image::save_buffer(path, &buf, w, h, image::ColorType::Rgba8) {
            eprintln!("shot: save failed: {e}");
            std::process::exit(1);
        }
    }
    eprintln!("shot: wrote {}", path.display());
    std::process::exit(0);
}

/// Non-Windows builds: screenshot mode is a no-op (the captures are produced on Windows).
#[cfg(not(windows))]
fn capture_window_to_png(_frame: &eframe::Frame, _path: &std::path::Path) {}

pub struct ChunkEncoderApp {
    source_path: String,
    output_path: String,
    encoder_idx: usize,
    /// Encoder ids this ffmpeg build actually supports (from `config::detect_available`),
    /// used to mark the dropdown entries and warn when the selection is unavailable.
    /// Filled in by the background startup probes (empty until they complete).
    available_encoders: Vec<String>,
    /// Receives the background startup-probe results (encoder availability + quality-metric
    /// backend). The GUI polls it every frame; the headless CLI blocks on it once.
    startup_probe_rx: Option<std::sync::mpsc::Receiver<(Vec<String>, crate::quality::MetricBackend)>>,
    /// Receives the one-shot GitHub "latest release" tag (None = same version or check failed).
    update_rx: Option<std::sync::mpsc::Receiver<Option<String>>>,
    /// Tag of a newer release when the background check found one (drives the bottom banner).
    update_tag: Option<String>,
    format_idx: usize,
    metric_idx: usize,
    target_quality: f32,
    /// True once the user set the target explicitly; disables the v1.0.16 default target.
    target_custom: bool,
    film_grain_mode: FilmGrainMode,
    film_grain_level: usize,
    ten_bit: bool,
    floor_enabled: bool,
    floor_pct: f32,
    theme_dark: bool,
    theme_mode: ThemeMode,
    preset_idx: usize,
    workers: usize,
    output_is_auto: bool,
    cancel_registry: Option<crate::ffmpeg::ProcessRegistry>,
    shared_log: CmdLog,
    result_store: Arc<Mutex<Option<EngineResult>>>,
    cached_result: Option<EngineResult>,
    progress: Arc<Mutex<LiveProgress>>,
    busy: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    /// Pause the batch queue once the current file finishes (checked by the worker per item).
    stop_after_current: Arc<AtomicBool>,
    startup_repainted: bool,
    source_info: Option<StreamInfo>,
    probed_source_path: String,
    /// Human-readable titles of the external .srt subtitles discovered next to the source,
    /// shown as a preview on the source card before launching (empty when none/unknown).
    detected_subs: Vec<String>,
    /// Preview labels of the external audio files discovered next to the source
    /// (e.g. "Italiano (ac3)"), shown alongside the .srt preview line.
    detected_audio: Vec<String>,
    // Blu-ray folder state: the playlists detected on the current BD source (empty when the
    // source is not a BD folder) and the playlist dropdown selection index (0 = auto/richest).
    bd_playlists: Vec<crate::bluray::BdPlaylist>,
    bd_playlist_idx: usize,
    /// Playlist number whose streams are currently listed in `source_probe` (BD sources only).
    /// Used to re-probe the Tracks stream list when the user switches the selected playlist.
    bd_tracks_for: Option<u32>,
    /// True when the current BD source carries an SSIF dependent view (3D MVC disc).
    bd_is_3d: bool,
    /// CLI `--bd-playlist <N>` override: forces this playlist number for every BD job
    /// (bypasses the source-card dropdown). None = use the dropdown / auto selection.
    bd_playlist_force: Option<u32>,
    // Pending "BD Folder..." dialog result, resolved on a background thread and polled each frame.
    bd_folder_dialog: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
    encode_started_at: Option<std::time::Instant>,
    final_elapsed: Option<std::time::Duration>,
    // Pending file-dialog results, resolved on a background thread and polled each frame.
    source_dialog: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
    output_dialog: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
    // Last persisted UI settings (kept in sync via save_settings whenever controls change).
    saved_prefs: SavedPrefs,
    // Savings summary for the most recent completed run (shown on the progress bar).
    final_summary: Option<String>,
    // Batch queue: files to encode sequentially with the current settings.
    queue: Arc<Mutex<Vec<QueueItem>>>,
    // One-shot guard: the remembered track selection is armed once at startup.
    remembered_armed: bool,
    // Pending multi-file dialog result, resolved on a background thread and polled each frame.
    queue_dialog: Option<std::sync::mpsc::Receiver<Option<Vec<PathBuf>>>>,
    // Pending folder dialog result (Add Folder), resolved on a background thread and polled each frame.
    queue_folder_dialog: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
    // Batch output directory (when set, queued outputs are written under it preserving their
    // relative subfolder structure).
    batch_output_dir: Option<PathBuf>,
    // Add the ".av1" suffix to auto-generated output names.
    add_av1_suffix: bool,
    // Skip queue items whose output file already exists (> 10 KB).
    skip_existing: bool,
    // Persist the full job log to `<output_path>.log` next to each output.
    save_log: bool,
    // Seconds to seek back before a chunk's start when extracting reference frames.
    seek_lookback_s: f64,
    // Hide raw ffmpeg/ffprobe command lines in the console view.
    hide_ffmpeg_cmds: bool,
    // Also hide the `[PROC] pid=...` process-lifecycle lines in the console view (persisted).
    hide_proc_lines: bool,
    /// Prefix every console line with its local wall-clock time (persisted).
    log_timestamps: bool,
    /// Last track selection made in an Options window, plus the fingerprint of the probed
    /// layout it was made on: newly queued items whose layout matches get it pre-applied, so
    /// the choice survives restarts and re-queued batches of the same series.
    last_track_selection: Option<tracks::TrackSelection>,
    last_track_fingerprint: String,
    /// Languages of the tracks the remembered selection keeps (audio, subs): carried
    /// across files whose track layout differs from the source it was made on.
    last_track_langs: (Vec<String>, Vec<String>),
    // Index into AUDIO_CODEC_OPTIONS for the non-video stream's remux codec.
    audio_codec_idx: usize,
    // Index into stereo3d::STEREO_3D_LABELS for the 3D mode selection (Auto/Off/SBS/TAB).
    stereo_3d_idx: usize,
    // SESSION-level default track-filter rule (the "Tracks" menu in the SESSION card).
    track_filter: tracks::TrackFilter,
    // Lazy per-item track listings, probed only when a queue item's "Options…" popup opens.
    track_probe_cache: std::collections::HashMap<PathBuf, tracks::ItemProbe>,
    // In-flight probe: (item input path, receiver) — polled each frame by poll_track_probes.
    track_probe_rx: Option<(PathBuf, std::sync::mpsc::Receiver<tracks::ItemProbe>)>,
    // In-flight "Apply to folder" (Streams) sync job — polled each frame by poll_track_probes.
    folder_sync_rx: Option<std::sync::mpsc::Receiver<FolderSyncReport>>,
    // Unique audio/subtitle language tags discovered from the loaded source and from probed
    // queue items — feeds the dynamic language list of the GLOBAL ENGINE → Tracks menu.
    discovered_languages: Vec<String>,
    // Probe of the loaded source file (single-file mode): feeds the detailed stream-selection
    // list of the GLOBAL ENGINE → Tracks menu.
    source_probe: Option<tracks::ItemProbe>,
    // Stream selection for the loaded source, edited from the Tracks menu; passed to the
    // engine as the per-item override when encoding the single file. None = keep everything.
    source_track_selection: Option<tracks::TrackSelection>,
    // Input path of the queue item whose persistent "Options…" window is open (None = closed).
    open_options_item: Option<PathBuf>,
    // Screen rect of the queue "Options…" button that opened the window: the window is anchored
    // to its right (flipped left near the screen edge) on the first frame after opening.
    options_anchor: Option<egui::Rect>,
    // False until the anchor position has been applied once (allows dragging afterwards).
    options_posed: bool,
    // Last folder used in a dialog; new dialogs open there (persisted in settings.json).
    last_folder: String,
    // True while a queue run is in flight; the window title flashes a completion summary when
    // the last item settles, and is restored when the next run starts.
    queue_run_active: bool,
    title_notice: bool,
    // Manual drag-reorder state for queue rows (egui's widget-drag semantics proved too
    // fragile here): the row dragged last, the row currently hovered as drop target, and the
    // painted rects used to hit-test press/release positions.
    drag_from: Option<PathBuf>,
    // Last user interaction with the queue card (press/wheel inside it): the keep-center
    // follows the running row only while the queue stays idle for 60 s.
    queue_last_user_action: Option<std::time::Instant>,
    // Screen rect of the queue card, used to scope interaction detection.
    queue_card_rect: Option<egui::Rect>,
    row_rects: std::collections::HashMap<PathBuf, egui::Rect>,
    // Rects of the buttons inside a row (×, Options, Retry) that must not start a drag.
    no_drag_rects: Vec<(PathBuf, egui::Rect)>,
    // Screenshot mode (CHUNKENCODER_SHOT=<name>): (name, frames drawn, start time) — once the
    // UI has settled (lazy probes included) the window is captured to assets/ and the app exits.
    shot: Option<(String, u32, std::time::Instant)>,
    // Pending batch-directory dialog result, resolved on a background thread and polled each frame.
    batch_dir_dialog: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
    // Render-path snapshots: cached copies read by draw_* via try_lock(), so the UI never blocks
    // on a worker-held mutex (avoids "Not Responding" when ffmpeg runs at 100% CPU).
    progress_snapshot: LiveProgress,
    log_snapshot: std::collections::VecDeque<crate::ffmpeg::LogEntry>,
}

/// Shared layout parameters for the settings panels (also used by the UI regression tests).
const QUALITY_LABEL_W: f32 = 60.0;
const OUTPUT_LABEL_W: f32 = 48.0;
const CELL_SPACING_X: f32 = 6.0;
const SLIDER_W: f32 = 68.0;
/// Fixed cell width shared by the Target label and the Min bitrate checkbox so both of their
/// sliders start at the same x and line up pixel-for-pixel. Must be >= the checkbox's natural
/// width (~82 px: box + "Min bitrate" text), or the row-2 slider gets pushed right.
const TARGET_CELL_W: f32 = 82.0;
const PANEL_GAP: f32 = 8.0;
/// Card inner margin (per side) for the two settings panels.
const CARD_MARGIN: f32 = 12.0;
/// Minimum content width of the grid columns (labels + controls), used to scale the column
/// gap into the spare card width instead of leaving one wide empty gap.
/// Share of the pair's width given to the GLOBAL ENGINE card (~30%, never below
/// LEFT_CARD_MIN_OUTER px outer); FILE DEFAULTS takes the rest.
const LEFT_CARD_FRAC: f32 = 0.30;
const LEFT_CARD_MIN_OUTER: f32 = 336.0;
/// Fixed inner height of both cards, so their top/bottom edges always match exactly.
const CARD_INNER_H: f32 = 78.0;
/// Minimum content width of the GLOBAL ENGINE card grid (Encoder label+135px combo, gap,
/// Workers/10-bit column).
const SESSION_MIN_W: f32 = 325.0;
/// Minimum content width of the FILE DEFAULTS card grid (clean 2×4 rows: Format / Target /
/// 10-bit / Audio over Preset / Min bitrate / Film grain / 3D).
const FILE_MIN_W: f32 = 740.0;
/// Bounds for the dynamic grid column gap.
const GRID_GAP_MIN: f32 = 8.0;
const GRID_GAP_MAX: f32 = 48.0;
/// Upper cap for the combined width of the two settings cards; wider windows centre the pair
/// instead of stretching it to the full content width.
const MAX_GROUP_W: f32 = 1380.0;

impl ChunkEncoderApp {
    /// When Auto resolves to a v1.0.16 model and the user never set the target
    /// explicitly, adopt the v1-calibrated default target instead of the v0.6.1-era value.
    fn apply_v1_default_target(&mut self) {
        if self.metric_idx != 0 || self.target_custom { return; }
        let si = match &self.source_info { Some(s) => s, None => return };
        let fps = if si.fps_den > 0 { si.fps_num as f64 / si.fps_den as f64 } else { 0.0 };
        let d = quality::auto_metric_for_source(si.height, fps);
        if let Some(t) = quality::default_target_for_model(d.vmaf_model) { self.target_quality = t as f32; }
    }

    pub fn new(_ctx: &eframe::CreationContext<'_>) -> Self {
        let log: CmdLog = Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        // Startup probes (parallel 1-frame encoder candidate probes + the `-filters` metric
        // probe) run on a background thread so the window opens immediately and their
        // [ENCODERS] / "Detected quality metric" lines land cleanly inside the GUI log panel
        // instead of blocking UI initialisation. The GUI polls the receiver every frame
        // (`poll_startup_probes`); the headless CLI blocks on it once (`wait_startup_probes`).
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        {
            let log = log.clone();
            let ff = embed::ffmpeg_path().to_string_lossy().into_owned();
            std::thread::spawn(move || {
                let available = crate::config::detect_available(&ff, &log);
                let backend = quality::detect_metric_backend(&log);
                let _ = probe_tx.send((available, backend));
            });
        }
        // "New version" notice: one unauthenticated GitHub releases/latest query per session
        // on a background thread; the GUI polls it like the startup probes and shows a centred
        // banner at the bottom of the window when a newer tag exists. Silent on failure.
        let (update_tx, update_rx) = std::sync::mpsc::channel::<Option<String>>();
        std::thread::spawn(move || {
            // CHUNKENCODER_FAKE_UPDATE previews the banner without waiting for a real release.
            let forced = std::env::var("CHUNKENCODER_FAKE_UPDATE").ok().filter(|s| !s.is_empty());
            let _ = update_tx.send(forced.or_else(fetch_latest_release_tag));
        });
        // Default until the probe completes; `apply_startup_probes` refines it.
        let metric_idx = 0;
        // Restore persisted UI settings from settings.json next to the executable (if present).
        let saved = load_settings();
        let (encoder_idx, format_idx, target_quality, target_custom, film_grain_mode, film_grain_level, ten_bit, floor_enabled, floor_pct,
            theme_mode, preset_idx, workers, batch_output_dir, add_av1_suffix, skip_existing, save_log, hide_ffmpeg_cmds, hide_proc_lines, log_timestamps, last_track_selection, last_track_fingerprint, last_track_langs, audio_codec_idx, stereo_3d, saved_prefs) =
            match saved {
                Some(p) => {
                    let batch_output_dir = if p.batch_output_dir.is_empty() { None } else { Some(PathBuf::from(p.batch_output_dir.clone())) };
                    (p.encoder_idx, p.format_idx, p.target_quality, p.target_custom, p.film_grain_mode, p.film_grain_level, p.ten_bit, p.floor_enabled,
                        p.floor_pct, p.theme_mode, p.preset_idx, p.workers,
                        batch_output_dir, p.add_av1_suffix, p.skip_existing, p.save_log, p.hide_ffmpeg_cmds, p.hide_proc_lines, p.log_timestamps, p.last_track_selection.clone(), p.last_track_fingerprint.clone(), p.last_track_langs.clone(), p.audio_codec_idx, p.stereo_3d, p,
                    )
                }
                None => (
                    0, 0, 94.0, false, FilmGrainMode::Auto, 8, true, false, 60.0, ThemeMode::Auto, crate::config::DEFAULT_PRESET_IDX, 0, None, false, true, false, false, false, true, None, String::new(), (Vec::new(), Vec::new()), 0, stereo3d::Stereo3dSetting::Auto,
                    SavedPrefs {
                        format_idx: 0,
                        encoder_idx: 0,
                        preset_idx: crate::config::DEFAULT_PRESET_IDX,
                        workers: 0,
                        metric_idx,
                        target_quality: 94.0,
                        target_custom: false,
                        film_grain_mode: FilmGrainMode::Auto,
                        film_grain_level: 8,
                        ten_bit: true,
                        floor_enabled: false,
                        floor_pct: 60.0,
                        theme_mode: ThemeMode::Auto,
                        batch_output_dir: String::new(),
                        add_av1_suffix: false,
                        skip_existing: true,
                        save_log: false,
                        hide_ffmpeg_cmds: true,
                        hide_proc_lines: false,
                        log_timestamps: true,
            last_track_selection: None,
            last_track_fingerprint: String::new(),
            last_track_langs: (Vec::new(), Vec::new()),
                        audio_codec_idx: 0,
                        stereo_3d: stereo3d::Stereo3dSetting::Auto,
                        track_filter: tracks::TrackFilter::default(),
                        last_folder: String::new(),
                    },
                ),
            };
        let stereo_3d_idx = match stereo_3d {
            stereo3d::Stereo3dSetting::Auto => 0,
            stereo3d::Stereo3dSetting::Off => 1,
            stereo3d::Stereo3dSetting::Sbs => 2,
            stereo3d::Stereo3dSetting::Tab => 3,
        };
        // The "Detected quality metric … — Ready" line is logged by `apply_startup_probes`
        // once the background metric probe completes.
        // Verify ffmpeg/ffprobe resolve (bin/ folder next to the executable or the system PATH)
        // and report a startup error when missing instead of failing later mid-run.
        let ff = embed::ffmpeg_path();
        let fp = embed::ffprobe_path();
        if !ff.exists() {
            crate::ffmpeg::log_error(&log, format!("[ERROR] ffmpeg.exe not found (looked in {} and PATH)", embed::bin_dir().display()));
        }
        if !fp.exists() {
            crate::ffmpeg::log_error(&log, format!("[ERROR] ffprobe.exe not found (looked in {} and PATH)", embed::bin_dir().display()));
        }
        ChunkEncoderApp {

            source_path: String::new(),
            output_path: String::new(),
            encoder_idx,
            available_encoders: Vec::new(),
            startup_probe_rx: Some(probe_rx),
            update_rx: Some(update_rx),
            update_tag: None,
            format_idx,
            metric_idx,
            target_quality,
            target_custom,
            film_grain_mode,
            film_grain_level,
            ten_bit,
            floor_enabled,
            floor_pct,
            theme_mode,
            theme_dark: matches!(theme_mode, ThemeMode::Dark),
            preset_idx,
            workers,
            output_is_auto: true,
            cancel_registry: None,
            shared_log: log,
            result_store: Arc::new(Mutex::new(None)),
            cached_result: None,
            progress: Arc::new(Mutex::new(LiveProgress::new(0))),
            busy: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            stop_after_current: Arc::new(AtomicBool::new(false)),
            startup_repainted: false,
            source_info: None,
            probed_source_path: String::new(),
            detected_subs: Vec::new(),
            detected_audio: Vec::new(),
            bd_playlists: Vec::new(),
            bd_playlist_idx: 0,
            bd_tracks_for: None,
            bd_is_3d: false,
            bd_playlist_force: None,
            bd_folder_dialog: None,
            encode_started_at: None,
            final_elapsed: None,
            source_dialog: None,
            output_dialog: None,
            batch_output_dir,
            add_av1_suffix,
            skip_existing,
            save_log,
            seek_lookback_s: chunk_encode::DEFAULT_SEEK_LOOKBACK_S,
            hide_ffmpeg_cmds,
            hide_proc_lines,
            log_timestamps,
            last_track_selection,
            last_track_fingerprint,
            last_track_langs,
            audio_codec_idx,
            stereo_3d_idx,
            track_filter: saved_prefs.track_filter.clone(),
            track_probe_cache: std::collections::HashMap::new(),
            track_probe_rx: None,
            folder_sync_rx: None,
            discovered_languages: Vec::new(),
            source_probe: None,
            source_track_selection: None,
            open_options_item: None,
            options_anchor: None,
            options_posed: false,
            last_folder: saved_prefs.last_folder.clone(),
            queue_run_active: false,
            title_notice: false,
            drag_from: None,
            queue_last_user_action: None,
            queue_card_rect: None,
            row_rects: std::collections::HashMap::new(),
            no_drag_rects: Vec::new(),
            shot: None,
            batch_dir_dialog: None,
            saved_prefs,
            final_summary: None,
            queue: Arc::new(Mutex::new(load_queue_state())),
            remembered_armed: false,
            queue_dialog: None,
            queue_folder_dialog: None,
            progress_snapshot: LiveProgress::default(),
            log_snapshot: std::collections::VecDeque::new(),
        }
    }

    /// Apply the background startup-probe results (encoder availability + quality backend).
    /// Called once, when the probe thread delivers its message.
    fn apply_startup_probes(&mut self, available: Vec<String>, backend: quality::MetricBackend) {
        self.available_encoders = available;
        // Keep an explicit user/CLI selection; only fall back to the detected backend
        // when the choice is still Auto or the build lacks a VMAF filter.
        if !matches!(backend, quality::MetricBackend::VmaF) || self.metric_idx == 0 {
            self.metric_idx = match backend {
                quality::MetricBackend::VmaF => 0,
                quality::MetricBackend::Xpsnr => 2,
                quality::MetricBackend::Ssim => 3,
            };
        }
        crate::ffmpeg::log_success(&self.shared_log, format!(
            "Detected quality metric: {} — Ready",
            METRIC_LABELS[self.metric_idx],
        ));
    }

    /// GUI hook: non-blocking poll of the startup-probe results, called every frame from
    /// `logic()`. The receiver is kept alive until the probe thread delivers.
    fn poll_startup_probes(&mut self) {
        if let Some(urx) = self.update_rx.take() {
            match urx.try_recv() {
                Ok(Some(tag)) => {
                    // Only announce when the tag is actually newer than the running build:
                    // releasing 0.99.4 must not announce "new version v0.99.4" to 0.99.4.
                    if version_is_newer(&tag, env!("CARGO_PKG_VERSION")) {
                        self.update_tag = Some(tag);
                    }
                    self.update_rx = None;
                }
                Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => { self.update_rx = None; }
                Err(std::sync::mpsc::TryRecvError::Empty) => self.update_rx = Some(urx),
            }
        }
        let rx = match self.startup_probe_rx.take() {
            Some(rx) => rx,
            None => return,
        };
        match rx.try_recv() {
            Ok((available, backend)) => self.apply_startup_probes(available, backend),
            Err(std::sync::mpsc::TryRecvError::Empty) => self.startup_probe_rx = Some(rx),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
        }
    }

    /// Screenshot mode (CHUNKENCODER_SHOT=<name>): seed a deterministic demo state so the
    /// README screenshots show real content — a probeable clip with sidecars, one completed
    /// and one pending queue row, and (for the queue/options shots) the persistent Options
    /// window open on the pending item with a per-item VMAF override. The demo files live in
    /// the working directory (the app is launched from target/shot_demo for the captures).
    fn apply_shot_mode(&mut self) {
        let Ok(shot) = std::env::var("CHUNKENCODER_SHOT") else { return };
        if shot.is_empty() {
            return;
        }
        // "demo.mkv" carries two 5.1 audio tracks (ita/eng) + an embedded English subtitle;
        // "demo.it.ac3" and "demo.eng.srt" sit beside it as discovered sidecars.
        self.source_path = "demo.mkv".to_string();
        self.output_path = "demo.av1.mkv".to_string();
        // A neutral demo destination: the captures must not leak the real local paths.
        self.batch_output_dir = Some(PathBuf::from("//nas/rustz1/av1"));
        // CHUNKENCODER_SHOT_DEST overrides the demo destination (long-path checks).
        if let Ok(d) = std::env::var("CHUNKENCODER_SHOT_DEST") {
            self.batch_output_dir = Some(PathBuf::from(d));
        }
        let trip = QueueItem {
            input_path: PathBuf::from("trip.mkv"),
            output_path: PathBuf::from("trip.av1.mkv"),
            status: QueueStatus::Done("VMAF=94.12 p5=93.85".to_string()),
            quality_mean: Some(94.12),
            quality_p5: Some(93.85),
            ..Default::default()
        };
        let demo = QueueItem {
            input_path: PathBuf::from("demo.mkv"),
            output_path: PathBuf::from("demo.av1.mkv"),
            status: QueueStatus::Pending,
            target_override: Some(90.0),
            ..Default::default()
        };
        // A failed row at the bottom: failed items sink to the end and get a Retry button.
        let busted = QueueItem {
            input_path: PathBuf::from("broken.mkv"),
            output_path: PathBuf::from("broken.av1.mkv"),
            status: QueueStatus::Failed("ffmpeg exited with -22".to_string()),
            ..Default::default()
        };
        if let Ok(mut q) = self.queue.lock() {
            q.clear();
            q.push(trip);
            q.push(demo);
            q.push(busted);
        }
        if shot == "options" || shot == "queue" {
            self.open_options_item = Some(PathBuf::from("demo.mkv"));
        }
        self.shot = Some((shot, 0, std::time::Instant::now()));
    }

    /// CLI hook: block until the startup probes complete, then apply their results.
    fn wait_startup_probes(&mut self) {
        let rx = match self.startup_probe_rx.take() {
            Some(rx) => rx,
            None => return,
        };
        if let Ok((available, backend)) = rx.recv() {
            self.apply_startup_probes(available, backend);
        }
    }

    /// Poll the background per-item track probe results (queue "Options..." popups), called
    /// every frame from `logic()`. The receiver stays alive until the probe delivers.
    fn poll_track_probes(&mut self) {
        let Some((path, rx)) = self.track_probe_rx.take() else { return };
        match rx.try_recv() {
            Ok(probe) => {
                // Languages discovered from this queue item feed the Tracks menu's language list.
                for t in &probe.tracks {
                    merge_languages(&mut self.discovered_languages, &t.language);
                }
                self.track_probe_cache.insert(path, probe);
                self.track_probe_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => self.track_probe_rx = Some((path, rx)),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => { self.track_probe_rx = None; }
        }
        // "Apply to folder" (Streams) sync results: apply the master's selection to the items
        // with a matching track layout, cache the fresh probes and report the outcome.
        if let Some(rx) = self.folder_sync_rx.take() {
            match rx.try_recv() {
                Ok(report) => {
                    for (p, pi) in &report.probes {
                        for t in &pi.tracks { merge_languages(&mut self.discovered_languages, &t.language); }
                        self.track_probe_cache.insert(p.clone(), pi.clone());
                    }
                    {
                        let mut q = self.queue.lock().unwrap();
                        for p in &report.applied {
                            if let Some(it) = q.iter_mut().find(|x| &x.input_path == p) {
                                it.track_selection = report.selection.clone();
                            }
                        }
                        save_queue_state(&q);
                    }
                    if !report.applied.is_empty() || !report.skipped.is_empty() {
                        let msg = format!(
                            "[QUEUE] Apply to folder (streams): applied to {} item(s){}",
                            report.applied.len(),
                            if report.skipped.is_empty() {
                                String::new()
                            } else {
                                format!(", skipped {} (different tracks)", report.skipped.len())
                            },
                        );
                        self.shared_log.lock().unwrap().push(crate::ffmpeg::LogLevel::Info, &msg);
                    }
                    self.folder_sync_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => self.folder_sync_rx = Some(rx),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => { self.folder_sync_rx = None; }
            }
        }
    }

    /// "Apply to folder" (Streams): push this item's track selection to every other Pending item
    /// from the same source directory whose probed track layout matches (fingerprint). The
    /// probing runs on a background thread; poll_track_probes applies the result and logs it.
    fn trigger_folder_streams_sync(&mut self, master_path: PathBuf) {
        let (others, selection, cache) = {
            let q = self.queue.lock().unwrap();
            let Some(master) = q.iter().find(|it| it.input_path == master_path) else { return };
            let selection = master.track_selection.clone();
            let others = q
                .iter()
                .filter(|it| {
                    matches!(it.status, QueueStatus::Pending)
                        && it.input_path != master_path
                        && it.input_path.parent() == master_path.parent()
                })
                .map(|it| it.input_path.clone())
                .collect::<Vec<_>>();
            (others, selection, self.track_probe_cache.clone())
        };
        if others.is_empty() { return; }
        let (tx, rx) = std::sync::mpsc::channel();
        let log = Arc::clone(&self.shared_log);
        // Last writer wins: a newer trigger replaces an in-flight one.
        self.folder_sync_rx = Some(rx);
        std::thread::spawn(move || {
            let mut probes = Vec::new();
            let master_fp = match cache.get(&master_path) {
                Some(pi) => tracks::fingerprint(pi),
                None => {
                    let pi = tracks::probe_item(&master_path, &log, None, None);
                    probes.push((master_path.clone(), pi.clone()));
                    tracks::fingerprint(&pi)
                }
            };
            let mut applied = Vec::new();
            let mut skipped = Vec::new();
            for p in &others {
                let pi = match cache.get(p) {
                    Some(pi) => pi.clone(),
                    None => tracks::probe_item(p, &log, None, None),
                };
                probes.push((p.clone(), pi.clone()));
                if tracks::fingerprint(&pi) == master_fp { applied.push(p.clone()); } else { skipped.push(p.clone()); }
            }
            let _ = tx.send(FolderSyncReport { applied, skipped, selection, probes });
        });
    }

    /// Single-file auto-named output path, or the user-typed path when one is set.
    /// Delegates to the same helper used by the batch queue so both stay in sync.
    fn resolved_output(&self, src: &str, fmt: &str, typed_out: &str) -> String {
        if !typed_out.trim().is_empty() { return typed_out.trim().into(); }
        queued_output_path(&PathBuf::from(src), &None, fmt, self.add_av1_suffix, &None).display().to_string()
    }

    /// The single-file encode can start only when a source video is set AND exists on disk.
    fn source_valid(&self) -> bool {
        !self.source_path.trim().is_empty() && std::fs::metadata(&self.source_path).is_ok()
    }

    pub fn start_encoding(&mut self) -> bool {
        if self.busy.load(Ordering::Relaxed) || !self.source_valid() { return false; }
        self.encode_started_at = Some(std::time::Instant::now());
        self.final_elapsed = None;
        self.final_summary = None;
        crate::ffmpeg::clear_log(&self.shared_log);
        {
            let mut p = self.progress.lock().unwrap();
            p.set_total(0); p.completed = 0; p.total_retries = 0; p.started_at = None; p.last_score = None; p.current_phase = String::new(); p.current_file = 0; p.total_files = 0; p.files_done = 0; p.queue_started_at = None; p.queue_eta_secs = 0.0;
        }
        self.result_store.lock().unwrap().take();
        self.cached_result = None;
        let enc_list = crate::config::encoders();
        let input = self.source_path.clone();
        let output = self.resolved_output(self.source_path.as_str(), CONTAINERS[self.format_idx], &self.output_path);
        let encoder_name = String::from(enc_list[self.encoder_idx].name);
        let tq = f64::from(self.target_quality);
        let grain = match &self.film_grain_mode {
            FilmGrainMode::Off => FilmGrainMode::Off,
            FilmGrainMode::Auto => FilmGrainMode::Auto,
            FilmGrainMode::Fixed(_) => FilmGrainMode::Fixed(self.film_grain_level as u32),
        };
        let ten_bit = self.ten_bit;
        let frac = if self.floor_enabled { f64::from(self.floor_pct) / 100.0 } else { 0.0 };
        let auto_metric = self.metric_idx == 0;
        let target_custom = self.target_custom;
        let backend = match self.metric_idx {
            1 => quality::MetricBackend::VmaF,
            2 => quality::MetricBackend::Xpsnr,
            3 => quality::MetricBackend::Ssim,
            _ => quality::MetricBackend::VmaF,
        };
        let log = Arc::clone(&self.shared_log);
        let progress = Arc::clone(&self.progress);
        let store = Arc::clone(&self.result_store);
        let busy = Arc::clone(&self.busy);
        let cancelled = Arc::clone(&self.cancelled);
        // Fresh process registry for this encode run so Cancel can kill every child ffmpeg.
        let reg: crate::ffmpeg::ProcessRegistry = Arc::new(Mutex::new(Vec::new()));
        self.cancel_registry = Some(reg.clone());
        let workers = self.workers;
        let preset_idx = self.preset_idx;
        let save_log = self.save_log;
        let seek_lookback_s = self.seek_lookback_s;
        let (audio_codec, audio_bitrate) = audio_codec_args(self.audio_codec_idx);
        let stereo_3d = match self.stereo_3d_idx {
            1 => stereo3d::Stereo3dSetting::Off,
            2 => stereo3d::Stereo3dSetting::Sbs,
            3 => stereo3d::Stereo3dSetting::Tab,
            _ => stereo3d::Stereo3dSetting::Auto,
        };
        let bd_playlist = self.selected_bd_playlist();
        // SESSION-level track filter plus the loaded source's stream selection (edited from
        // the GLOBAL ENGINE → Tracks menu; None keeps everything, reproducing the historical
        // remux exactly).
        let track_filter = self.track_filter.clone();
        let source_track_selection = self.source_track_selection.clone();
        self.cancelled.store(false, Ordering::Relaxed);
        crate::chunk_encode::STOP_PRESERVE_REFS.store(false, Ordering::Relaxed);
        self.busy.store(true, Ordering::Relaxed);
        std::thread::spawn(move || {
            let _ = embed::ffmpeg_path();
            let _ = embed::ffprobe_path();
            let progress_for_finish = Arc::clone(&progress);
            crate::chunk_encode::SAVE_JOB_LOG.store(save_log, Ordering::Relaxed);
            let res = engine::run_workflow(&input, &output, &encoder_name, tq, target_custom, frac, grain, ten_bit, backend, auto_metric, &log, progress, workers, preset_idx, Some(&cancelled), Some(&reg), seek_lookback_s, audio_codec, audio_bitrate, stereo_3d, bd_playlist, &track_filter, source_track_selection.as_ref());
            // Persist the complete job log next to the output file when the option is enabled.
            if save_log { crate::ffmpeg::save_job_log(&log, &output); }
            {
                let mut p = progress_for_finish.lock().unwrap();
                if cancelled.load(Ordering::Relaxed) { p.cancel(); } else { p.finish(); }
            }
            if !cancelled.load(Ordering::Relaxed) { *store.lock().unwrap() = Some(res); }
            busy.store(false, Ordering::Relaxed);
        });
        true
    }

    pub fn reset_encoding(&mut self) {
        crate::ffmpeg::clear_log(&self.shared_log);
        {
            let mut p = self.progress.lock().unwrap();
            p.set_total(0); p.completed = 0; p.total_retries = 0; p.started_at = None; p.last_score = None; p.current_phase = String::new(); p.current_file = 0; p.total_files = 0; p.files_done = 0; p.queue_started_at = None; p.queue_eta_secs = 0.0;
        }
        self.result_store.lock().unwrap().take();
        self.cached_result = None;
        self.busy.store(false, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
        crate::chunk_encode::STOP_PRESERVE_REFS.store(false, Ordering::Relaxed);
        self.encode_started_at = None;
        self.final_elapsed = None;
        self.final_summary = None;
    }

    /// Append files to the batch queue: keeps video containers, dedupes by input path, and
    /// auto-generates the output path using the selected format (original = keep the source's
    /// own container), under the batch output directory (preserving subfolders) when one is set.
    /// The Blu-ray playlist selected in the source-card dropdown: `None` = auto (the richest
    /// candidate — most audio+subtitle streams); otherwise the dropdown's playlist number.
    /// The CLI `--bd-playlist` override takes precedence over the dropdown.
    fn selected_bd_playlist(&self) -> Option<u32> {
        if let Some(n) = self.bd_playlist_force {
            return Some(n);
        }
        if self.bd_playlist_idx == 0 {
            None
        } else {
            self.bd_playlists.get(self.bd_playlist_idx - 1).map(|p| p.number)
        }
    }

    fn append_to_queue(&mut self, items: &[(PathBuf, Option<PathBuf>)]) {
        for (p, rel_subpath) in items {
            // Blu-ray folders are queued as single titles (the engine navigates the BDMV
            // structure); everything else must be a recognized video container.
            if !is_video_path(p) && crate::bluray::detect_bluray_root(p).is_none() { continue; }
            let p = p.canonicalize().unwrap_or_else(|_| p.clone());
            if self.queue.lock().unwrap().iter().any(|it| same_file(&it.input_path, &p)) {
                // Silent no-ops confuse: the user just picked the file and expects
                // something to happen, so make the dedup skip visible in the log.
                crate::ffmpeg::log_push(
                    &self.shared_log,
                    format!(
                        "[QUEUE] {} already in queue, skipped",
                        p.file_name().map(|f| f.to_string_lossy()).unwrap_or_default()
                    ),
                );
                continue;
            }
            // The queued output extension follows the Format selection so the batch output
            // container is explicit (or, for "Original", equals each source file's own container).
            let fmt = CONTAINERS[self.format_idx];
            let out = queued_output_path(&p, rel_subpath, fmt, self.add_av1_suffix, &self.batch_output_dir);
            self.queue.lock().unwrap().push(QueueItem {
                input_path: p,
                output_path: out,
                rel_subpath: rel_subpath.clone(),
                status: QueueStatus::Pending,
                quality_mean: None,
                quality_p5: None,
                target_override: None,
                format_override: None,
                preset_override: None,
                film_grain_override: None,
                ten_bit_override: None,
                audio_codec_override: None,
                stereo_3d_override: None,
                track_selection: None,
                folder_sync: false,
                bd_playlist: None,
                cum_secs: 0.0,
            });
        }
        // Remembered track selection: probe the still-unselected items (newly added here
        // or restored at startup) in the background and pre-apply the choice so the
        // deselection survives restarts and re-queued batches without touching Options.
        self.apply_remembered_selection();
        // Queue added with no single source loaded: the target slider stays greyed out and
        // the metric/model probe never runs ("riconoscimento" missing), so the per-item
        // Options window would show a stale global target. Adopt the first queued video as
        // the representative source; the probe-on-change block then sets source_info and
        // applies the v1 default target (e.g. 92 for 720p/1080p) exactly like the
        // single-file flow.
        if self.source_info.is_none() {
            let first = self.queue.lock().unwrap().first().map(|it| it.input_path.clone());
            if let Some(p) = first {
                self.set_source_from_path(&p.display().to_string());
            }
        }
        self.persist_queue();
    }

    /// "+ Queue": move the loaded Source file / Blu-ray folder into the batch queue carrying
    /// its active track selection and BD playlist, then clear the source bar so it is ready
    /// for the next pick. Returns false when the source is empty or already queued.
    fn push_source_to_queue(&mut self) -> bool {
        if self.source_path.is_empty() { return false; }
        let p = PathBuf::from(&self.source_path);
        if !p.is_file() && crate::bluray::detect_bluray_root(&p).is_none() { return false; }
        let tracks = self.source_track_selection.clone();
        let bd = self.selected_bd_playlist();
        let before = self.queue.lock().unwrap().len();
        self.append_to_queue(&[(p, None)]);
        let mut q = self.queue.lock().unwrap();
        let grew = q.len() > before;
        if grew {
            if let Some(it) = q.last_mut() {
                it.track_selection = tracks;
                it.bd_playlist = bd;
            }
        }
        save_queue_state(&q);
        drop(q);
        if grew {
            self.source_path.clear();
            if self.output_is_auto { self.output_path.clear(); }
            self.source_info = None;
            self.bd_playlists.clear();
            self.bd_playlist_idx = 0;
            self.source_track_selection = None;
        }
        grew
    }

    /// Persist the current queue state next to the executable (queue_state.json) for recovery.
    /// Background-apply the remembered track selection to every pending item that has
    /// none yet (newly added or restored at startup). An exact layout match carries the
    /// selection as-is; a different layout receives it re-derived by language, so other
    /// episodes of the same series never end up with every track selected again.
    fn apply_remembered_selection(&self) {
        if self.last_track_selection.is_none() || self.last_track_fingerprint.is_empty() {
            return;
        }
        let sel = self.last_track_selection.clone().unwrap();
        let fp = self.last_track_fingerprint.clone();
        let new_paths: Vec<PathBuf> = self
            .queue
            .lock()
            .unwrap()
            .iter()
            .filter(|it| it.track_selection.is_none())
            .map(|it| it.input_path.clone())
            .collect();
        if new_paths.is_empty() {
            return;
        }
        let langs = self.last_track_langs.clone();
        let queue = self.queue.clone();
        let log = self.shared_log.clone();
        std::thread::spawn(move || {
            for p in new_paths {
                let pi = tracks::probe_item(&p, &log, None, None);
                let (applied, label) = if tracks::fingerprint(&pi) == fp {
                    (Some(sel.clone()), String::new())
                } else if langs.0.is_empty() && langs.1.is_empty() {
                    continue;
                } else {
                    (Some(tracks::selection_by_langs(&pi, &langs.0, &langs.1)), " (by language)".to_string())
                };
                let mut q = queue.lock().unwrap();
                if let Some(it) = q.iter_mut().find(|it| it.input_path == p && it.track_selection.is_none()) {
                    it.track_selection = applied;
                    save_queue_state(&q);
                    crate::ffmpeg::log_push(
                        &log,
                        format!(
                            "[QUEUE] remembered track selection{} applied to {}",
                            label,
                            p.file_name().map(|f| f.to_string_lossy()).unwrap_or_default()
                        ),
                    );
                }
            }
        });
    }

    fn persist_queue(&self) {
        let items = self.queue.lock().unwrap().clone();
        save_queue_state(&items);
    }

    /// Open the multi-file picker on a background thread; the selection arrives via mpsc and is
    /// handled in ui() the same way as source/output dialogs.
    fn choose_files(&mut self, ctx: &egui::Context) {
        let dir = self.dialog_start_dir();
        let (tx, rx) = std::sync::mpsc::channel::<Option<Vec<PathBuf>>>();
        self.queue_dialog = Some(rx);
        std::thread::spawn(move || {
            let p = FileDialog::new()
                .set_title("Add videos to queue")
                .add_filter("Video files", &QUEUE_VIDEO_EXTS)
                .set_directory(&dir)
                .pick_files();
            let _ = tx.send(p);
        });
        ctx.request_repaint();
    }

    /// Open the folder picker for "Add Folder…" on a background thread; the selected folder is
    /// scanned recursively (via expand_drop_paths) and its videos are queued with their relative
    /// subfolder structure preserved.
    fn choose_folder(&mut self, ctx: &egui::Context) {
        let dir = self.dialog_start_dir();
        let (tx, rx) = std::sync::mpsc::channel::<Option<PathBuf>>();
        self.queue_folder_dialog = Some(rx);
        std::thread::spawn(move || {
            let p = FileDialog::new()
                .set_title("Add folder to queue")
                .set_directory(&dir)
                .pick_folder();
            let _ = tx.send(p);
        });
        ctx.request_repaint();
    }

    /// Open the folder picker for "BD Folder…" on a background thread; the selected folder is
    /// checked for a BDMV structure and, when recognized, becomes the single-file source.
    fn choose_bd_folder(&mut self, ctx: &egui::Context) {
        let dir = self.dialog_start_dir();
        let (tx, rx) = std::sync::mpsc::channel::<Option<PathBuf>>();
        self.bd_folder_dialog = Some(rx);
        std::thread::spawn(move || {
            let p = FileDialog::new()
                .set_title("Select Blu-ray folder (BDMV)")
                .set_directory(&dir)
                .pick_folder();
            let _ = tx.send(p);
        });
        ctx.request_repaint();
    }

    /// Starting directory for file/folder dialogs: the last folder used, when it still exists,
    /// otherwise the current directory.
    fn dialog_start_dir(&self) -> PathBuf {
        if !self.last_folder.is_empty() && PathBuf::from(&self.last_folder).is_dir() {
            return PathBuf::from(&self.last_folder);
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    /// Remember the folder a dialog resolved to, so the next dialog opens there.
    fn remember_folder(&mut self, folder: &std::path::Path) {
        self.last_folder = folder.display().to_string();
    }

    /// Remove finished items only (terminal_only=true) or every item (terminal_only=false).
    fn clear_queue(&mut self, terminal_only: bool) {
        let mut q = self.queue.lock().unwrap();
        if terminal_only {
            q.retain(|it| !matches!(it.status, QueueStatus::Done(_) | QueueStatus::Failed(_)));
        } else {
            q.clear();
            // Clear All also resets the batch output directory selection.
            self.batch_output_dir = None;
        }
        save_queue_state(&q);
    }

    /// Re-derive output paths for the newly selected container: the single file's auto-named
    /// output plus every Pending queue item. Used when Auto-name is active and the Format changed,
    /// or when the batch output directory / suffix setting changes.
    fn sync_outputs_to_format(&mut self) {
        let fmt = CONTAINERS[self.format_idx];
        if !self.source_path.trim().is_empty() {
            self.output_path = self.resolved_output(self.source_path.as_str(), fmt, "");
        }
        let mut q = self.queue.lock().unwrap();
        for it in q.iter_mut() {
            if matches!(it.status, QueueStatus::Pending) {
                // item_output_path honours each item's format_override, so a per-file format
                // change re-derives just that item's output container.
                it.output_path = item_output_path(it, self.format_idx, self.add_av1_suffix, &self.batch_output_dir);
            }
        }
        save_queue_state(&q);
    }

    /// Start sequential encoding of every pending queue item with the current settings.
    pub fn start_queue(&mut self) -> bool {
        if self.busy.load(Ordering::Relaxed) { return false; }
        // Pre-pass: auto-skip Pending items whose output is already complete (non-trivial file
        // plus no leftover workdir). Skipped items are marked Done so they survive a restart.
        {
            let mut q = self.queue.lock().unwrap();
            let mut skipped = 0usize;
            for it in q.iter_mut() {
                if matches!(it.status, QueueStatus::Pending) && output_complete_for_skip(&it.output_path) {
                    it.status = QueueStatus::Done("Skipped (already exists)".to_string());
                    skipped += 1;
                }
            }
            if skipped > 0 {
                crate::ffmpeg::log_push(&self.shared_log, format!("[QUEUE] auto-skipped {} item(s): output already complete", skipped));
                save_queue_state(&q);
            }
        }
        let pending = self.queue.lock().unwrap()
            .iter()
            .filter(|it| matches!(it.status, QueueStatus::Pending))
            .count();
        if pending == 0 { return false; }
        // Arm the completion notice: the window title flashes the summary when the last item
        // settles (see the queue polling block in ui()).
        self.queue_run_active = true;
        self.encode_started_at = Some(std::time::Instant::now());
        self.final_elapsed = None;
        self.final_summary = None;
        crate::ffmpeg::clear_log(&self.shared_log);
        {
            let mut p = self.progress.lock().unwrap();
            p.set_total(pending);
            p.completed = 0;
            p.total_retries = 0;
            p.started_at = None;
            p.last_score = None;
            p.current_phase = format!("Queue ({} items)", pending);
            p.total_files = pending;
            p.current_file = 0;
            p.files_done = 0;
            p.queue_started_at = Some(std::time::Instant::now());
            p.queue_eta_secs = 0.0;
        }
        self.result_store.lock().unwrap().take();
        self.cached_result = None;
        let encoder_name = String::from(crate::config::encoders()[self.encoder_idx].name);
        let tq = f64::from(self.target_quality);
        let target_custom = self.target_custom;
        // Global film-grain mode + level: the worker materializes each item's effective grain
        // (per-item override wins) via effective_grain before calling the engine.
        let grain_mode = self.film_grain_mode;
        let grain_level = self.film_grain_level;
        let ten_bit = self.ten_bit;
        let frac = if self.floor_enabled { f64::from(self.floor_pct) / 100.0 } else { 0.0 };
        let backend = match self.metric_idx {
            1 => quality::MetricBackend::VmaF,
            2 => quality::MetricBackend::Xpsnr,
            3 => quality::MetricBackend::Ssim,
            _ => quality::MetricBackend::VmaF,
        };
        let log = Arc::clone(&self.shared_log);
        let progress = Arc::clone(&self.progress);
        let store = Arc::clone(&self.result_store);
        let busy = Arc::clone(&self.busy);
        let cancelled = Arc::clone(&self.cancelled);
        // Fresh process registry for this queue run so Cancel can kill every child ffmpeg.
        let reg: crate::ffmpeg::ProcessRegistry = Arc::new(Mutex::new(Vec::new()));
        self.cancel_registry = Some(reg.clone());
        let queue = Arc::clone(&self.queue);
        let workers = self.workers;
        let preset_idx = self.preset_idx;
        let total_files = pending;
        let skip_existing = self.skip_existing;
        let save_log = self.save_log;
        let seek_lookback_s = self.seek_lookback_s;
        let stop_after_current = Arc::clone(&self.stop_after_current);
        let stereo_3d = match self.stereo_3d_idx {
            1 => stereo3d::Stereo3dSetting::Off,
            2 => stereo3d::Stereo3dSetting::Sbs,
            3 => stereo3d::Stereo3dSetting::Tab,
            _ => stereo3d::Stereo3dSetting::Auto,
        };
        let bd_playlist = self.selected_bd_playlist();
        // Audio is resolved per item inside the worker (audio_codec_override wins); the SESSION
        // track filter and the per-file output naming inputs are passed through as well.
        let audio_codec_idx = self.audio_codec_idx;
        let fmt_idx = self.format_idx;
        let add_suffix = self.add_av1_suffix;
        let batch_dir = self.batch_output_dir.clone();
        let track_filter = self.track_filter.clone();
        self.stop_after_current.store(false, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
        crate::chunk_encode::STOP_PRESERVE_REFS.store(false, Ordering::Relaxed);
        self.busy.store(true, Ordering::Relaxed);
        self.progress.lock().unwrap().queue_summary = None;
        let metric_idx = self.metric_idx;
        let remembered_langs = self.last_track_langs.clone();
        std::thread::spawn(move || {
                run_queue_worker(
                    queue, log, progress, store, busy, cancelled, reg,
                    encoder_name, tq, target_custom, frac, grain_mode, grain_level, ten_bit, backend, metric_idx, workers, preset_idx,
                    total_files, skip_existing, save_log, seek_lookback_s, stop_after_current, audio_codec_idx, stereo_3d, bd_playlist,
                    fmt_idx, add_suffix, batch_dir, track_filter, remembered_langs,
                );
        });
        true
    }
}

    impl eframe::App for ChunkEncoderApp {
        // On window close, mark the run as cancelled and stop active work so no ffmpeg process
        // leaks when the window goes away — mirrors the Cancel button behavior.
        fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            // Pick up the background startup-probe results as soon as they arrive so the
            // encoder dropdown markers and the quality metric update without a restart.
            self.poll_startup_probes();
            // Arm the remembered track selection once at startup so pending items
            // restored from queue_state.json receive it without touching Options.
            if !self.remembered_armed {
                self.remembered_armed = true;
                self.apply_remembered_selection();
            }
            // Same for the lazy per-item track probes opened from the queue "Options..." popups.
            if self.track_probe_rx.is_some() { self.poll_track_probes(); }
            // Queue-run completion notice: flash the window title with the ok/failed counts when
            // the last item settles; a new run restores the plain title.
            if self.title_notice && self.queue_run_active {
                self.title_notice = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("ChunkEncoder {}", display_version())));
            }
            if self.queue_run_active {
                let (done, failed, active) = {
                    let q = self.queue.lock().unwrap();
                    (
                        q.iter().filter(|it| matches!(it.status, QueueStatus::Done(_))).count(),
                        q.iter().filter(|it| matches!(it.status, QueueStatus::Failed(_))).count(),
                        q.iter().any(|it| matches!(it.status, QueueStatus::Pending | QueueStatus::Running)),
                    )
                };
                if !active {
                    self.queue_run_active = false;
                    self.title_notice = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                        "✔ ChunkEncoder {} — queue completed: {} ok / {} failed", display_version(), done, failed)));
                }
            }
            if ctx.input(|i| i.viewport().close_requested()) {
                self.cancelled.store(true, Ordering::Relaxed);
                if let Some(reg) = &self.cancel_registry { crate::ffmpeg::kill_active(reg); }
                // The queue worker detects the cancel and persists the updated status; persist
                // now as well so the on-disk queue matches the UI even if we exit before the
                // worker runs. Pending items stay Pending and resume across restarts.
                save_queue_state(&self.queue.lock().unwrap());
            }
        }
        fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
            // Screenshot mode: keep frames flowing until the lazy probes have settled, then
            // capture the window to assets/screenshot-<name>.png and exit (see CHUNKENCODER_SHOT).
            if let Some((name, frames, started)) = self.shot.as_mut() {
                *frames += 1;
                ui.ctx().request_repaint();
                if *frames <= 5 {
                    // The capture grabs the window's screen region: keep it on top while the
                    // shot settles so overlapping windows never end up in the PNG.
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                let elapsed = started.elapsed().as_secs_f64();
                if *frames >= 10 && elapsed >= 2.5 {
                    let name = name.clone();
                    // Demo log tail for the capture: the external-VMAF verdict lines the
                    // current builds print (model in use, final whole-file check) plus the
                    // completion summary, so the screenshots show the real log format.
                    crate::ffmpeg::log_push(&self.shared_log, "[PHASE] Encoding entire file".to_string());
                    crate::ffmpeg::log_push(&self.shared_log, "[VMAF] using model version=vmaf_v1.0.16_3d0h".to_string());
                    crate::ffmpeg::log_success(&self.shared_log, "[CHUNK 0] attempt 0 crf=34 mean=98.41 p5=97.88 bits=4102k ACCEPTED (within -0.00 mean / -0.20 p5 tolerance)".to_string());
                    crate::ffmpeg::log_success(&self.shared_log, "[CHUNK 1] attempt 0 crf=33 mean=98.62 p5=97.10 bits=5231k ACCEPTED (within -0.00 mean / -0.20 p5 tolerance)".to_string());
                    crate::ffmpeg::log_push(&self.shared_log, "[VMAF] final whole-file check vs source: mean=98.20 p5=96.51 (model version=vmaf_v1.0.16_3d0h)".to_string());
                    crate::ffmpeg::log_success(&self.shared_log, "[DONE] 28.87 MB -> 17.34 MB (60.1% of source) | vmaf_v1.0.16_3d0h mean=98.20 | Total: 00:53".to_string());
                    // Debug line (stderr) proving the demo state at capture time.
                    eprintln!(
                        "shot[{name}]: frames={frames} elapsed={elapsed:.2}s options_open={:?} cached_streams={}",
                        self.open_options_item,
                        self.track_probe_cache.values().map(|p| p.tracks.len()).sum::<usize>(),
                    );
                    let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
                    capture_window_to_png(frame, &assets.join(format!("screenshot-{name}.png")));
                }
            }
            let ctx = &ui.ctx();
            // Resolve the effective theme each frame: in Auto mode follow the OS color preference,
            // otherwise apply the explicitly selected fixed theme.
            self.theme_dark = match self.theme_mode {
                ThemeMode::Auto => ctx.system_theme() == Some(egui::Theme::Dark),
                ThemeMode::Dark => true,
                ThemeMode::Light => false,
            };
            ctx.set_theme(if self.theme_dark { egui::ThemePreference::Dark } else { egui::ThemePreference::Light });
            // Apply the per-theme visual overrides on top of egui's defaults (must follow set_theme).
            ctx.set_visuals(custom_visuals(self.theme_dark));
            // Persistent per-item "Options…" window, toggled from the queue row. Non-collapsible
            // and auto-sized so picking a nested ComboBox entry never closes it; closes via its
            // Close button, Esc, or when the item leaves the queue / stops being Pending.
            if let Some(path) = self.open_options_item.clone() {
                let still_pending = self.queue.lock().unwrap()
                    .iter().any(|it| it.input_path == path && matches!(it.status, QueueStatus::Pending));
                if !still_pending {
                    self.open_options_item = None;
                } else {
                    let file_name = std::path::Path::new(&path)
                        .file_name().map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.to_string_lossy().into_owned());
                    let mut keep_open = true;
                    let mut win = egui::Window::new(format!("Options — {file_name}"))
                        .collapsible(false)
                        .resizable(false)
                        .open(&mut keep_open);
                    // First frame after opening: anchor the window to the right of the queue
                    // button that opened it (flipped left near the screen edge). Later frames keep
                    // whatever position egui stored, so the window stays draggable.
                    if !self.options_posed {
                        self.options_posed = true;
                        if let Some(anchor) = self.options_anchor {
                            let screen = ctx.viewport_rect();
                            const WIN_W: f32 = 280.0;
                            let mut x = anchor.right() + 8.0;
                            if x + WIN_W > screen.right() {
                                x = (anchor.left() - WIN_W - 8.0).max(screen.left() + 8.0);
                            }
                            let y = anchor.top().clamp(screen.top() + 8.0, screen.bottom() - 120.0);
                            win = win.current_pos(egui::pos2(x, y));
                        }
                    }
                    win.show(ctx, |ui| {
                        let close = self.draw_item_options(ui, &path);
                        if close || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                            self.open_options_item = None;
                        }
                    });
                    if !keep_open {
                        self.open_options_item = None;
                    }
                }
            }
            // Persist UI settings whenever any control changed (covers every widget that mutates them).
            let prefs = SavedPrefs {
                format_idx: self.format_idx,
                encoder_idx: self.encoder_idx,
                preset_idx: self.preset_idx,
                workers: self.workers,
                metric_idx: self.metric_idx,
                target_quality: self.target_quality,
                target_custom: self.target_custom,
                film_grain_mode: self.film_grain_mode,
                film_grain_level: self.film_grain_level,
                ten_bit: self.ten_bit,
                floor_enabled: self.floor_enabled,
                floor_pct: self.floor_pct,
                theme_mode: self.theme_mode,
                batch_output_dir: self.batch_output_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                add_av1_suffix: self.add_av1_suffix,
                skip_existing: self.skip_existing,
                save_log: self.save_log,
                hide_ffmpeg_cmds: self.hide_ffmpeg_cmds,
                hide_proc_lines: self.hide_proc_lines,
            log_timestamps: self.log_timestamps,
            last_track_selection: self.last_track_selection.clone(),
            last_track_fingerprint: self.last_track_fingerprint.clone(),
            last_track_langs: self.last_track_langs.clone(),
                audio_codec_idx: self.audio_codec_idx,
                stereo_3d: match self.stereo_3d_idx {
                    1 => stereo3d::Stereo3dSetting::Off,
                    2 => stereo3d::Stereo3dSetting::Sbs,
                    3 => stereo3d::Stereo3dSetting::Tab,
                    _ => stereo3d::Stereo3dSetting::Auto,
                },
                track_filter: self.track_filter.clone(),
                last_folder: self.last_folder.clone(),
            };
            if self.saved_prefs != prefs {
                self.saved_prefs = prefs;
                save_settings(&self.saved_prefs);
            }
            // Poll file-dialog results that resolved on a background thread. While a dialog is
            // still open the receiver holds no message yet, so we keep it alive and repaint until
            // it resolves; once a result arrives (Some or None) we drop the receiver to stop.
            if let Some(rx) = self.source_dialog.take() {
                match rx.try_recv() {
                    Ok(Some(p)) => {
                        self.set_source_from_path(&p.display().to_string());
                        ctx.request_repaint();
                    }
                    Ok(None) => {
                        ctx.request_repaint();
                    }
                    Err(_) => {
                        self.source_dialog = Some(rx);
                        ctx.request_repaint();
                    }
                }
            }
            if let Some(rx) = self.output_dialog.take() {
                match rx.try_recv() {
                    Ok(Some(p)) => {
                        self.output_path = p.display().to_string();
                        ctx.request_repaint();
                    }
                    Ok(None) => {
                        ctx.request_repaint();
                    }
                    Err(_) => {
                        self.output_dialog = Some(rx);
                        ctx.request_repaint();
                    }
                }
            }
            if let Some(rx) = self.queue_dialog.take() {
                match rx.try_recv() {
                    Ok(Some(paths)) => {
                        if let Some(first) = paths.first() {
                            if let Some(parent) = first.parent() { self.remember_folder(parent); }
                        }
                        self.append_to_queue(&paths.iter().map(|p| (p.clone(), None)).collect::<Vec<_>>());
                        ctx.request_repaint();
                    }
                    Ok(None) => {
                        ctx.request_repaint();
                    }
                    Err(_) => {
                        self.queue_dialog = Some(rx);
                        ctx.request_repaint();
                    }
                }
            }
            if let Some(rx) = self.queue_folder_dialog.take() {
                match rx.try_recv() {
                    Ok(Some(dir)) => {
                        self.remember_folder(&dir);
                        self.append_to_queue(&expand_drop_paths(&[dir]));
                        ctx.request_repaint();
                    }
                    Ok(None) => {
                        ctx.request_repaint();
                    }
                    Err(_) => {
                        self.queue_folder_dialog = Some(rx);
                        ctx.request_repaint();
                    }
                }
            }
            if let Some(rx) = self.bd_folder_dialog.take() {
                match rx.try_recv() {
                    Ok(Some(dir)) => {
                        self.remember_folder(&dir);
                        match crate::bluray::detect_bluray_root(&dir) {
                            Some(root) => self.set_source_from_path(&root.to_string_lossy()),
                            None => crate::ffmpeg::log_warning(&self.shared_log, format!(
                                "[BD] '{}' is not a Blu-ray folder (expected a BDMV/index.bdmv structure)",
                                dir.display()
                            )),
                        }
                        ctx.request_repaint();
                    }
                    Ok(None) => {
                        ctx.request_repaint();
                    }
                    Err(_) => {
                        self.bd_folder_dialog = Some(rx);
                        ctx.request_repaint();
                    }
                }
            }
            if let Some(rx) = self.batch_dir_dialog.take() {
                match rx.try_recv() {
                    Ok(Some(p)) => {
                        self.remember_folder(&p);
                        self.batch_output_dir = Some(p);
                        self.sync_outputs_to_format();
                        ctx.request_repaint();
                    }
                    Ok(None) => {
                        ctx.request_repaint();
                    }
                    Err(_) => {
                        self.batch_dir_dialog = Some(rx);
                        ctx.request_repaint();
                    }
                }
            }
            // Handle drag-and-drop of video files onto the window: a single drop into an empty
            // queue acts as the primary source; otherwise everything lands in the batch queue.
            {
                let mut drops = Vec::new();
                ui.ctx().input(|i| {
                    for f in &i.raw.dropped_files {
                        let p = f.path();
                        drops.push(p.to_path_buf());
                    }
                });
                let single_bd = drops.len() == 1 && crate::bluray::detect_bluray_root(&drops[0]).is_some();
                if drops.len() == 1
                    && (drops[0].is_file() || single_bd)
                    && self.queue.lock().unwrap().is_empty()
                {
                    self.set_source_from_path(&drops[0].display().to_string());
                } else if !drops.is_empty() {
                    self.append_to_queue(&expand_drop_paths(&drops));
                }
                if !drops.is_empty() { ctx.request_repaint(); }
            }
            // Probe the source once when its path changes (for the compact source-info label).
            if self.source_path != self.probed_source_path {
                self.probed_source_path = self.source_path.clone();
                let bd_root = crate::bluray::detect_bluray_root(std::path::Path::new(&self.source_path));
                // Blu-ray folder: enumerate the disc's playlists, probe the long feature
                // candidates' track richness, rank them (richest first) and reset the selection
                // to auto; probe the bluray: URL instead of the folder itself.
                self.bd_playlists = match &bd_root {
                    Some(root) => {
                        let pl = crate::bluray::list_playlists(root);
                        let enriched = crate::bluray::enrich_playlists(root, &pl, &self.shared_log, None, None);
                        crate::bluray::rank_playlists(&enriched)
                    }
                    None => Vec::new(),
                };
                self.bd_playlist_idx = 0;
                self.bd_is_3d = match &bd_root {
                    Some(root) => crate::bluray::has_ssif(root),
                    None => false,
                };
                let probe_target: String = match &bd_root {
                    Some(root) => crate::bluray::bd_input_url(root),
                    None => self.source_path.clone(),
                };
                self.source_info = if !self.source_path.trim().is_empty() && std::fs::metadata(&self.source_path).is_ok() {
                    crate::ffmpeg::probe_stream_info(&probe_target, &self.shared_log, None, None)
                } else {
                    None
                };
                // The auto-resolved model (and therefore the v1.0.16 default target) depends
                // on the probed source: re-apply the default once the probe lands.
                self.apply_v1_default_target();
                // Probe the loaded source: feeds the detailed stream-selection list of the
                // GLOBAL ENGINE → Tracks menu and the discovered-language list of the quick
                // language toggles. For a BD folder the internal streams are listed through the
                // bluray: protocol for the selected (auto = richest candidate) playlist, so the
                // Tracks menu works for Blu-ray sources too; sidecar discovery is unchanged.
                self.source_track_selection = None;
                self.bd_tracks_for = None;
                if !self.source_path.trim().is_empty() && std::fs::metadata(&self.source_path).is_ok() {
                    let mut pi = tracks::probe_item(std::path::Path::new(&self.source_path), &self.shared_log, None, None);
                    if let (Some(root), Some(top)) = (&bd_root, self.bd_playlists.first()) {
                        let top_num = top.number;
                        pi.tracks = crate::bluray::probe_bd_playlist_streams(root, top, &self.shared_log, None, None);
                        self.bd_tracks_for = Some(top_num);
                    }
                    for t in &pi.tracks {
                        merge_languages(&mut self.discovered_languages, &t.language);
                    }
                    self.source_probe = Some(pi);
                } else {
                    self.source_probe = None;
                }
                // The bluray: protocol stream reports an unreliable duration (the demuxer only
                // sees the opening packets); replace it with the MPLS playlist duration
                // (auto = the richest candidate) so the source-info badge stays truthful.
                if bd_root.is_some()
                    && let (Some(info), Some(pl)) = (self.source_info.as_mut(), crate::bluray::select_playlist(&self.bd_playlists, None)) {
                        info.duration = pl.duration_secs;
                    }
                // Preview of the external .srt subtitles and audio files discovered next to
                // the source (the same discovery the final remux uses), shown on the source
                // card before launching. Blu-ray folders search inside the root folder and
                // beside it, matched against the root's name.
                if !self.source_path.trim().is_empty() && std::fs::metadata(&self.source_path).is_ok() {
                    let (subs, auds) = match &bd_root {
                        Some(root) => crate::bluray::discover_bd_extras(root),
                        None => {
                            let sp = std::path::Path::new(&self.source_path);
                            (
                                crate::subtitles::discover_external_subtitles(sp),
                                crate::external_audio::discover_external_audio(sp),
                            )
                        }
                    };
                    self.detected_subs = subs.into_iter().map(|s| s.title).collect();
                    self.detected_audio = auds.into_iter().map(|a| audio_preview_label(&a)).collect();
                } else {
                    self.detected_subs = Vec::new();
                    self.detected_audio = Vec::new();
                }
            }
            // BD source: when the user switches the selected playlist, re-probe its stream list
            // so the Tracks menu reflects the newly selected playlist (auto = richest candidate).
            if !self.bd_playlists.is_empty() {
                if let Some(root) = crate::bluray::detect_bluray_root(std::path::Path::new(&self.source_path)) {
                    let sel_num = self
                        .selected_bd_playlist()
                        .or_else(|| self.bd_playlists.first().map(|p| p.number));
                    if let Some(n) = sel_num {
                        if self.bd_tracks_for != Some(n) {
                            if let Some(pl) = self.bd_playlists.iter().find(|p| p.number == n) {
                                if let Some(pi) = self.source_probe.as_mut() {
                                    pi.tracks = crate::bluray::probe_bd_playlist_streams(&root, pl, &self.shared_log, None, None);
                                }
                            }
                            self.bd_tracks_for = Some(n);
                        }
                    }
                }
            }
            if self.busy.load(Ordering::Relaxed) { ctx.request_repaint_after(std::time::Duration::from_millis(100)); }
            // Force one immediate repaint right after launch so the startup probe log is visible.
            if !self.startup_repainted && !self.busy.load(Ordering::Relaxed) {
                self.startup_repainted = true;
        ctx.request_repaint();
    }

            if !self.busy.load(Ordering::Relaxed) {
                let r = self.result_store.lock().unwrap().take();
                if let Some(res) = r {
                    // Worker has finished (it sets busy=false before pushing the result): record
                    // total encode time measured from the Start click, so we can show it on completion.
                    if let Some(start) = self.encode_started_at.take() {
                        self.final_elapsed = Some(start.elapsed());
                        crate::ffmpeg::log_success(&self.shared_log, "[DONE] Finished".to_string());
                    }
                    // Savings summary for the last completed run: compare source and output sizes.
                    if let (Ok(src), Ok(out)) = (std::fs::metadata(&res.input), std::fs::metadata(&res.output)) {
                        let src_mb = src.len() as f64 / (1024.0 * 1024.0);
                        let out_mb = out.len() as f64 / (1024.0 * 1024.0);
                        let pct = if src_mb > 0.0 { out_mb / src_mb * 100.0 } else { 0.0 };
                        let secs = self.final_elapsed.map(|d| d.as_secs_f64()).unwrap_or(0.0);
                        // Show the exact VMAF model used for this file: the measurement engine is
                        // the bundled VMAF CLI with an external model, not necessarily libvmaf.
                        // Falls back to the metric family name when no model was resolved.
                        let metric_label = res.vmaf_model.as_deref()
                            .map(|m| m.strip_prefix("version=").unwrap_or(m))
                            .unwrap_or(res.quality.metric.as_str());
                        let summary = format!(
                            "[DONE] {:.2} MB -> {:.2} MB ({:.1}% of source) | {} mean={:.2} | Total: {}",
                            src_mb, out_mb, pct, metric_label, res.quality.mean, fmt_duration(secs),
                        );
                        self.final_summary = Some(summary.clone());
                        crate::ffmpeg::log_success(&self.shared_log, summary);
                    }
                    // The worker's aggregate "[QUEUE DONE]" line wins over the per-item
                    // summary whenever a queue run finished completely.
                    if let Some(qs) = self.progress.lock().unwrap().queue_summary.clone() {
                        self.final_summary = Some(qs);
                    }
                    self.cached_result = Some(res);
                }
            }
            // Bottom action bar (Start / Cancel / Reset) as a dedicated panel before the central content.
            // Base the frame on side_top_panel so the fill tracks the active theme's panel_fill
            // (Frame::default() would leave it transparent, exposing the window clear color).
            Panel::bottom("action_bar")
                .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(12, 10)))
                .show(ui, |s| {
                    self.draw_bottom_buttons(s);
                });
            // Symmetric margins matching the action bar's 12 px horizontal inset.
            CentralPanel::default()
                .frame(egui::Frame::central_panel(ui.style()).inner_margin(egui::Margin::symmetric(12, 8)))
                .show(ui, |s| {
                self.draw_controls(s);
                s.separator();
                self.draw_queue_panel(s);
                s.separator();
                self.draw_progress_bar(s);
                s.separator();
                self.draw_console(s);
            });
        }
    }

impl ChunkEncoderApp {
    /// Shared path for file-dialog picks AND drop events: sets source, auto-selects container,
    /// and (when enabled) pre-fills the output as `<stem>.av1.<fmt>` in the current folder.
    fn set_source_from_path(&mut self, p: &str) {
        self.source_path = p.to_string();
        // Default to "Original" so the output keeps the source file's own container.
        self.format_idx = 0;
        if self.output_is_auto {
            self.output_path = self.resolved_output(self.source_path.as_str(), CONTAINERS[self.format_idx], "");
        }
    }

    fn draw_controls(&mut self, s: &mut Ui) {
        let encs = crate::config::encoders();
        // Source / Output rows. Labels sit flush-left in a fixed-width first column so both text
        // inputs start at the same x; the Auto-name checkbox trails the Browse button on the
        // Output row, keeping both Browse buttons and inputs vertically aligned.
        s.vertical(|s| {
            s.style_mut().spacing.item_spacing.y = 2.0;
            let avail = s.available_width();
            let label_col_w = 84.0;
            // Shared width budget for the trailing control column on the Source/Output rows:
            // Browse (browse_w) + second control (second_w) + item spacing ≈ right_col_w, so the
            // text inputs stretch to fill the window with no dead space on the right edge.
            let right_col_w = 176.0;
            let browse_w = 82.0;
            let second_w = 88.0;
            let cb_box_h = 28.0;
            let input_w = (avail - label_col_w - right_col_w - 18.0).max(120.0);
            s.horizontal(|h| {
                h.with_layout(egui::Layout::left_to_right(Align::Center), |inner| {
                    inner.add_sized(egui::Vec2::new(label_col_w, cb_box_h), egui::Label::new("Source file").halign(Align::Min))
                        .on_hover_text("Single-file mode: the source file (or a Blu-ray folder) to encode. Output is written to the path below (or auto-named next to the source when Auto-name is on).");
                    inner.add(egui::TextEdit::singleline(&mut self.source_path)
                        .desired_width(input_w));
                    let browse_resp = inner.add(egui::Button::new("Browse...").min_size(egui::Vec2::new(browse_w, cb_box_h)))
                        .on_hover_text("Pick the source file in a file dialog.");
                    if browse_resp.clicked() { self.choose_source(inner.ctx()); }
                    let bd_resp = inner.add(egui::Button::new("BD Folder...").min_size(egui::Vec2::new(second_w, cb_box_h)))
                        .on_hover_text("Pick a Blu-ray folder (a directory containing BDMV/index.bdmv). The playlist with the richest audio+subtitle tracks (the main movie) is selected automatically; 3D MVC discs route through the MVC pipeline.");
                    if bd_resp.clicked() { self.choose_bd_folder(inner.ctx()); }
                });
            });
            // Blu-ray folder info + playlist selection (only when the source is a BD folder).
            if !self.bd_playlists.is_empty() {
                s.horizontal(|h| {
                    h.with_layout(egui::Layout::left_to_right(Align::Center), |inner| {
                        inner.add_sized(egui::Vec2::new(label_col_w, cb_box_h), egui::Label::new("BD playlist").halign(Align::Min))
                            .on_hover_text("Playlists found on the Blu-ray folder. Auto selects the playlist with the richest audio+subtitle track list (the main movie); likely candidates are ranked on top with their track counts.");
                        let bd3d_tag = if self.bd_is_3d { "  ·  3D disc (SSIF)" } else { "" };
                        let sel_label = match self.bd_playlist_idx {
                            0 => match crate::bluray::select_playlist(&self.bd_playlists, None) {
                                Some(p) => format!("Auto — {:05} · {}{}", p.number, crate::bluray::fmt_bd_duration(p.duration_secs), bd3d_tag),
                                None => format!("Auto{}", bd3d_tag),
                            },
                            i => match self.bd_playlists.get(i - 1) {
                                Some(p) => format!("{:05} · {}{}", p.number, crate::bluray::fmt_bd_duration(p.duration_secs), bd3d_tag),
                                None => format!("Auto{}", bd3d_tag),
                            },
                        };
                        egui::ComboBox::from_id_salt("bd_playlist_combo")
                            .selected_text(sel_label)
                            .width(300.0)
                            .show_ui(inner, |ui| {
                                ui.selectable_value(&mut self.bd_playlist_idx, 0, "Auto (richest playlist)".to_string());
                                ui.separator();
                                for (i, p) in self.bd_playlists.iter().enumerate() {
                                    // The top candidate (what Auto picks) is starred; probed
                                    // candidates show their audio/subtitle track counts.
                                    let mark = if i == 0 { "★ " } else { "   " };
                                    let label = match p.richness {
                                        Some((a, s)) => format!("{mark}{:05} — {} — {}A/{}S", p.number, crate::bluray::fmt_bd_duration(p.duration_secs), a, s),
                                        None => format!("{mark}{:05} — {}", p.number, crate::bluray::fmt_bd_duration(p.duration_secs)),
                                    };
                                    ui.selectable_value(&mut self.bd_playlist_idx, i + 1, label);
                                }
                            });
                        if self.bd_playlist_idx > self.bd_playlists.len() {
                            self.bd_playlist_idx = 0;
                        }
                    });
                });
            }
            s.horizontal(|h| {
                h.with_layout(egui::Layout::left_to_right(Align::Center), |inner| {
                    inner.add_sized(egui::Vec2::new(label_col_w, cb_box_h), egui::Label::new("Output file").halign(Align::Min))
                        .on_hover_text("Where to write the encoded output. Keep it auto-named to derive the path from the source filename and format.");
                    inner.add(egui::TextEdit::singleline(&mut self.output_path)
                        .desired_width(input_w));
                    let browse_resp = inner.add(egui::Button::new("Browse...").min_size(egui::Vec2::new(browse_w, cb_box_h)))
                        .on_hover_text("Pick the output path in a file dialog.");
                    if browse_resp.clicked() { self.choose_output(inner.ctx()); }
                    let auto_name_resp = inner.add_sized(egui::Vec2::new(second_w, cb_box_h), egui::Checkbox::new(&mut self.output_is_auto, "Auto-name"))
                        .on_hover_text("When on, the output path is derived automatically from the source filename and the selected format (e.g. video.av1.mkv). When off, edit the path manually.");
                    if auto_name_resp.clicked() {
                        // Default to "Original" so each output keeps the source's own container,
                        // then regenerate every auto-named output.
                        self.format_idx = 0;
                        self.sync_outputs_to_format();
                        inner.ctx().request_repaint();
                    }
                });
            });
        // MP4/M4V compatibility warning: source codecs that the MP4 container cannot store natively
        // (e.g. AC3, DTS, ASS subtitles) may be converted or dropped during remux.
        if let Some(info) = &self.source_info {
            let out_ext = effective_container(CONTAINERS[self.format_idx], std::path::Path::new(&self.source_path));
            if out_ext == "mp4" || out_ext == "m4v" {
                let flagged = crate::ffmpeg::mp4_incompatible_codecs(&info.audio_codecs, &info.subtitle_codecs);
                if !flagged.is_empty() {
                    s.horizontal(|h| {
                        Self::row_label(h, RichText::new(format!(
                            "MP4 compatibility: source codecs ({}) are not natively supported by MP4 and may be converted or dropped",
                            flagged.join(", ")
                        )).color(Color32::from_rgb(180, 83, 9)));
                    });
                }
            }
        }
        // External .srt subtitle preview: the files discovered next to the source are auto-muxed
        // into the final remux; warn when the selected output container cannot carry them.
        if !self.detected_subs.is_empty() {
            let out_ext = effective_container(CONTAINERS[self.format_idx], std::path::Path::new(&self.source_path));
            let carried = crate::subtitles::subtitle_codec_for_container(&out_ext).is_some();
            let text = if carried {
                format!(
                    "{} external .srt detected: {} — will be muxed into the output",
                    self.detected_subs.len(), self.detected_subs.join(", ")
                )
            } else {
                format!(
                    "{} external .srt detected: {} — container '.{}' does not support subtitles, they will be skipped",
                    self.detected_subs.len(), self.detected_subs.join(", "), out_ext
                )
            };
            let color = if carried { Color32::from_rgb(22, 101, 52) } else { Color32::from_rgb(180, 83, 9) };
            s.horizontal(|h| {
                h.label(RichText::new(text).color(color));
            });
        }
        // External audio preview: the files discovered next to the source are auto-muxed into
        // the final remux (container/codec aware), so they are always carried.
        if !self.detected_audio.is_empty() {
            s.horizontal(|h| {
                Self::row_label(h, RichText::new(format!(
                    "{} external audio detected: {} — will be muxed into the output",
                    self.detected_audio.len(), self.detected_audio.join(", ")
                )).color(Color32::from_rgb(22, 101, 52)));
            });
        }
        // Encoder availability: when the selected encoder is missing from this ffmpeg build,
        // make the runtime fallback explicit instead of letting it happen silently.
        if !self.available_encoders.is_empty()
            && !self.available_encoders.iter().any(|a| a == encs[self.encoder_idx].name)
        {
            let fallback = crate::config::default_encoder(&self.available_encoders);
            s.horizontal(|h| {
                Self::row_label(h, RichText::new(format!(
                    "Selected encoder ({}) is not available in this ffmpeg build — the job will fall back to '{}'",
                    encs[self.encoder_idx].label, fallback
                )).color(Color32::from_rgb(180, 83, 9)));
            });
        }
        // Two equal-height panels side by side, each with two compact rows of controls, sharing
        // the same outer left/right edges as the rows above and below.
        let panel_fill = if self.theme_dark {
            Color32::from_rgb(34, 38, 42)
        } else {
            Color32::from_rgb(247, 248, 249)
        };
        let panel_stroke = if self.theme_dark {
            Color32::from_rgb(58, 64, 70)
        } else {
            Color32::from_rgb(190, 195, 205)
        };
        let accent = if self.theme_dark {
            Color32::from_rgb(249, 115, 22)
        } else {
            Color32::from_rgb(194, 65, 12)
        };
        let row_h = 26.0;
        let label_cell = |ui: &mut Ui, w: f32, t: &str| {
            ui.add_sized(Vec2::new(w, row_h), egui::Label::new(RichText::new(t)).halign(Align::RIGHT))
        };
        let mk_frame = || {
            egui::Frame::default()
                .fill(panel_fill)
                .stroke(egui::Stroke::new(1.0, panel_stroke))
                .inner_margin(egui::Margin::same(CARD_MARGIN as i8))
        };
        // The two cards sit in one top-aligned horizontal row with PANEL_GAP between them:
        // GLOBAL ENGINE takes ~31% of the pair's width (min 345 px outer), FILE DEFAULTS the
        // rest. On ultrawide windows the pair is centred by padding the row itself — a
        // set_width inside vertical_centered would corrupt the parent container width used
        // afterwards by draw_queue_panel, draw_progress_bar and draw_console. Both cards
        // share the same fixed inner height, so their top/bottom edges always match exactly.
        let group_w = avail.min(MAX_GROUP_W);
        let side_pad = ((avail - group_w) * 0.5).max(0.0);
        let left_outer = (group_w * LEFT_CARD_FRAC).max(LEFT_CARD_MIN_OUTER);
        // -2.0 keeps the 1 px card stroke from touching the window's right edge at minimum
        // width (1260 px).
        let right_outer = (group_w - left_outer - PANEL_GAP - 2.0).max(0.0);
        // Inner content widths, used only to scale the grids' column gaps.
        let left_inner = left_outer - 2.0 * (CARD_MARGIN + 1.0);
        let right_inner = right_outer - 2.0 * (CARD_MARGIN + 1.0);
        let mut draw_cards = |s: &mut Ui| {
            s.horizontal_top(|h| {
                // Cap the row so no child can widen CentralPanel's max_rect past the panel
                // margins or push FILE DEFAULTS beyond right_outer.
                h.set_max_width(group_w);
                if side_pad > 0.0 {
                    h.add_space(side_pad);
                }
                h.horizontal(|lh| {
                    lh.set_width(left_outer);
                    mk_frame().show(lh, |fq| {
                        fq.set_min_height(CARD_INNER_H);
                        fq.vertical(|fq| {
                            fq.horizontal(|t| { t.label(RichText::new("GLOBAL ENGINE").strong().color(accent)); });
                            fq.add_space(2.0);
                            // Machine-wide defaults: they apply to single-file encodes and to
                            // every queued item, which can override any of them individually
                            // from its "Options…" menu. Align the grid from the left and spread
                            // its columns into the spare card width (clamped).
                            let col_gap = ((left_inner - SESSION_MIN_W) / 3.0).clamp(GRID_GAP_MIN, GRID_GAP_MAX);
                            egui::Grid::new("global_engine_grid").num_columns(2).spacing(egui::vec2(col_gap, 6.0)).min_row_height(26.0).show(fq, |g| {
                                // Row 1, cell 1: Encoder.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    label_cell(r, OUTPUT_LABEL_W, "Encoder");
                                    // Mark the entries this ffmpeg build does not support so an
                                    // unavailable selection is visible before launch instead of
                                    // falling back silently at runtime.
                                    let enc_detected: Vec<bool> = encs.iter()
                                        .map(|e| self.available_encoders.iter().any(|a| a == e.name))
                                        .collect();
                                    egui::ComboBox::from_id_salt("Encoder")
                                        // Strictly 135 px closed button: the "(SW)" labels are
                                        // short enough ("SVT-AV1 (SW)" ~130 px) that the selected
                                        // entry never truncates. width() caps the button and
                                        // wrap_mode(Truncate) clips the selected label instead of
                                        // letting it grow the button; the hover tooltip always
                                        // carries the full selected label.
                                        .width(135.0)
                                        .wrap_mode(egui::TextWrapMode::Truncate)
                                        .show_index(r, &mut self.encoder_idx, encs.len(), |i| {
                                            let text = encoder_entry_label(encs[i].label, enc_detected[i]);
                                            if enc_detected[i] {
                                                RichText::new(text)
                                            } else {
                                                RichText::new(text).color(Color32::from_rgb(140, 140, 140))
                                            }
                                        })
                                        .on_hover_text(format!(
                                            "Video encoder. SVT-AV1 is the software reference encoder; hardware encoders (NVENC, QSV, AMF, ...) are faster but less efficient. Entries marked '(not detected)' are missing from this ffmpeg build.\nSelected: {}\n{}",
                                            encoder_entry_label(encs[self.encoder_idx].label, enc_detected[self.encoder_idx]),
                                            encs[self.encoder_idx].desc
                                        ));
                                });
                                // Row 1, cell 2: Workers.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    label_cell(r, OUTPUT_LABEL_W, "Workers");
                                    let worker_labels = ["Auto", "1", "2", "3", "4", "6", "8"];
                                    let mut worker_idx = WORKER_OPTIONS.iter().position(|&w| w == self.workers).unwrap_or(0);
                                    let old_worker_idx = worker_idx;
                                    egui::ComboBox::from_id_salt("Workers")
                                        .width(82.0)
                                        .show_index(r, &mut worker_idx, WORKER_OPTIONS.len(), |i| RichText::new(worker_labels[i]))
                                        .on_hover_text("Parallel chunk workers. 'Auto' picks the optimal count based on CPU threads and video resolution (1080p vs 4K).");
                                    if worker_idx != old_worker_idx {
                                        self.workers = WORKER_OPTIONS[worker_idx];
                                    }
                                });
                                g.end_row();
                                // Row 2, cell 1: Metric.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    label_cell(r, OUTPUT_LABEL_W, "Metric");
                                    let old_metric_idx = self.metric_idx;
                                    egui::ComboBox::from_id_salt("Metric")
                                        .width(135.0)
                                        .show_index(r, &mut self.metric_idx, METRIC_LABELS.len(), |i| RichText::new(METRIC_LABELS[i]))
                                        .on_hover_text("Perceptual quality metric enforced per scene chunk (mean and p5 worst-frame floor). VMAF is the recommended default.");
                                    if self.metric_idx != old_metric_idx { self.apply_v1_default_target(); }
                                });
                                // Row 2, cell 2: 10-bit. Session-level setting: every queued
                                // item inherits it (old queue files may still carry a
                                // ten_bit_override, which keeps deserializing and applying).
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    // Empty label cell so the checkbox starts at the exact x of
                                    // the Workers combo above it.
                                    label_cell(r, OUTPUT_LABEL_W, "");
                                    r.add(egui::Checkbox::new(&mut self.ten_bit, "10-bit"))
                                        .on_hover_text("Encode in 10-bit color depth. Strongly recommended to prevent color banding in gradients and animation.");
                                });
                                g.end_row();
                            });
                        });
                    });
                });
                h.add_space(PANEL_GAP);
                h.horizontal(|rh| {
                    rh.set_width(right_outer);
                    mk_frame().show(rh, |fo| {
                        fo.set_min_height(CARD_INNER_H);
                        fo.spacing_mut().slider_width = SLIDER_W;
                        fo.vertical(|fo| {
                            fo.horizontal(|t| { t.label(RichText::new("FILE DEFAULTS").strong().color(accent)); });
                            fo.add_space(2.0);
                            // Per-file defaults: every queued item inherits these values, and
                            // each item's "Options…" menu can override them individually.
                            // Align the grid from the left and spread its columns into the
                            // spare card width (clamped).
                            let col_gap = ((right_inner - FILE_MIN_W) / 3.0).clamp(GRID_GAP_MIN, GRID_GAP_MAX);
                            egui::Grid::new("file_defaults_grid").num_columns(4).spacing(egui::vec2(col_gap, 6.0)).min_row_height(26.0).show(fo, |g| {
                                // Row 1, col 1: Format.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    label_cell(r, OUTPUT_LABEL_W, "Format");
                                    let old_fmt = self.format_idx;
                                    egui::ComboBox::from_id_salt("Format")
                                        .width(76.0)
                                        .wrap_mode(egui::TextWrapMode::Truncate)
                                        .show_index(r, &mut self.format_idx, CONTAINERS.len(), |i| RichText::new(CONTAINERS[i]))
                                        .on_hover_text("Output container. 'Original' preserves the source extension; 'mkv' is recommended when the source has AC3/DTS/ASS/PGS streams that MP4 cannot store natively.");
                                    if self.format_idx != old_fmt && self.output_is_auto {
                                        self.sync_outputs_to_format();
                                    }
                                });
                                // XPSNR (dB) target mode: explicit XPSNR, or Auto only once a
                                // probed source proves it is low-res. With no source the row must
                                // stay on the VMAF scale: the program's centre of gravity is VMAF,
                                // and an absent source must not imply the XPSNR branch.
                                let xpsnr_mode = self.metric_idx == 2
                                    || (self.metric_idx == 0
                                        && self.source_info.as_ref().is_some()
                                        && self.source_info.as_ref().map(|s| s.height).unwrap_or(0) < 576);
                                // Row 1, col 2: Target. The fixed TARGET_CELL_W label cell keeps
                                // this slider aligned with the Min bitrate slider on row 2.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    label_cell(r, TARGET_CELL_W, "Target");
                                    // The target only becomes meaningful once a source is loaded
                                    // (the auto metric and its calibrated range depend on it) or
                                    // once the user picks an explicit metric instead of Auto.
                                    let target_on = self.source_info.is_some() || self.metric_idx != 0;
                                    if xpsnr_mode {
                                        let mut db = quality::vmaf_target_to_xpsnr(f64::from(self.target_quality)) as f32;
                                        r.add_enabled(target_on, egui::Slider::new(&mut db, 25.0..=55.0).fixed_decimals(1))
                                            .on_hover_text("XPSNR target in dB (converted from the 0-100 intent scale) for this low-res source.");
                                        // Tolerant compare: with fixed_decimals(1) egui rounds the
                                        // stored value to a 0.1 dB grid on the first frame, so an
                                        // idle slider differs from the f64 conversion by up to
                                        // 0.05 dB. Only a real move (one grid step, 0.1 dB) may
                                        // write back and mark the target as user-customized.
                                        if ((db as f64) - quality::vmaf_target_to_xpsnr(f64::from(self.target_quality))).abs() > 0.075 {
                                            self.target_quality = quality::xpsnr_to_vmaf_target(db as f64) as f32;
                                            self.target_custom = true;
                                        }
                                        r.add_enabled(target_on, egui::Label::new(RichText::new(format!("{:.1} dB", db)).weak()));
                                    } else {
                                        let old_tq = self.target_quality;
                                        r.add_enabled(target_on, egui::Slider::new(&mut self.target_quality, 70.0..=110.0).fixed_decimals(1))
                                            .on_hover_text("Quality score target to enforce per scene chunk; the encoder raises CRF until both mean and p5 worst-frame scores reach it.");
                                        if self.target_quality != old_tq { self.target_custom = true; }
                                        r.add_enabled(target_on, egui::Label::new(RichText::new(tier_label(self.target_quality)).weak()));
                                    }
                                });
                                // Row 1, col 3: Tracks, directly above Film grain. Stream
                                // selection for the loaded source; the menu stays open while its
                                // checkboxes are toggled. Quick language toggles are added above
                                // only when several distinct queue files exist.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    label_cell(r, QUALITY_LABEL_W, "Tracks");
                                    let multi = self.queue.lock().unwrap().len() > 1;
                                    let tracks_label = tracks_button_label(&self.track_filter, &self.source_track_selection, multi);
                                    // Fixed 96×24 child (same width as the FilmGrain combo
                                    // directly below) keeps the button cell width stable.
                                    let rect = egui::Rect::from_min_size(r.cursor().min, egui::vec2(96.0, 24.0));
                                    let mut child = r.new_child(egui::UiBuilder::new().max_rect(rect));
                                    let trk_resp = child.menu_button(tracks_label, |ui| {
                                        if multi {
                                            // Quick language toggles: languages discovered from
                                            // the source and from probed queue items, plus any
                                            // stored filter token, edit the global track filter.
                                            let mut lang_list: Vec<String> = self.discovered_languages.clone();
                                            for l in &self.track_filter.langs {
                                                if !lang_list.contains(l) { lang_list.push(l.clone()); }
                                            }
                                            lang_list.sort();
                                            draw_language_filter_menu(ui, &mut self.track_filter, &lang_list);
                                            ui.add_space(4.0);
                                            ui.separator();
                                        }
                                        match self.source_probe.clone() {
                                            None => {
                                                ui.label(RichText::new("No probed source yet.\nLoad a source file to pick its streams.").small().weak());
                                            }
                                            Some(pi) => {
                                                let (new_sel, reset) = draw_stream_selection_menu(ui, &pi, &self.source_track_selection, false);
                                                if let Some(ns) = new_sel { self.source_track_selection = Some(ns); }
                                                if reset {
                                                    self.source_track_selection = None;
                                                    self.track_filter = tracks::TrackFilter::default();
                                                }
                                            }
                                        }
                                    });
                                    trk_resp.response.on_hover_text("Which audio / subtitle streams and sidecar files to keep in the output, plus chapters and attachments. 'Keep all' preserves the historical behaviour; otherwise only streams whose language matches the checked tags are kept.");
                                });
                                // Row 1, col 4: Audio.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    label_cell(r, OUTPUT_LABEL_W, "Audio");
                                    egui::ComboBox::from_id_salt("Audio")
                                        .width(76.0)
                                        .wrap_mode(egui::TextWrapMode::Truncate)
                                        .show_index(r, &mut self.audio_codec_idx, AUDIO_CODEC_OPTIONS.len(), |i| RichText::new(AUDIO_CODEC_OPTIONS[i]))
                                        .on_hover_text("How the non-video stream is handled in the output: keep it as-is or re-encode to Opus at a fixed bitrate.");
                                });
                                g.end_row();
                                // Row 2, col 1: Preset.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    label_cell(r, OUTPUT_LABEL_W, "Preset");
                                    let preset_labels = crate::config::PRESET_LABELS;
                                    egui::ComboBox::from_id_salt("Preset")
                                        .width(96.0)
                                        .wrap_mode(egui::TextWrapMode::Truncate)
                                        .show_index(r, &mut self.preset_idx, preset_labels.len(), |i| RichText::new(preset_labels[i]))
                                        .on_hover_text("Encoding speed vs compression efficiency: 'Slow' gives the best compression and motion detail; 'Ultra Fast' encodes quickest with larger files.");
                                });
                                // Row 2, col 2: Min bitrate. The fixed TARGET_CELL_W checkbox cell
                                // keeps the slider aligned pixel-for-pixel with the Target slider
                                // above.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    r.add_sized(egui::Vec2::new(TARGET_CELL_W, 26.0), egui::Checkbox::new(&mut self.floor_enabled, "Min bitrate"))
                                        .on_hover_text("Enforce a minimum bitrate as a percentage of the source video's bitrate. Helpful for dark or low-motion scenes.");
                                    r.add_enabled(self.floor_enabled, egui::Slider::new(&mut self.floor_pct, 10.0..=100.0)
                                        .format(egui::ValueFormat::default().suffix("%").max_decimals(0)))
                                        .on_hover_text("Minimum bitrate as a percentage of the source video's bitrate (10-100%).");
                                });
                                // Row 2, col 3: Film grain.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    label_cell(r, QUALITY_LABEL_W, "Film grain");
                                    let mut film_grain_idx = match &self.film_grain_mode {
                                        FilmGrainMode::Off => 0,
                                        FilmGrainMode::Auto => 1,
                                        FilmGrainMode::Fixed(_) => 2,
                                    };
                                    let grain_labels = ["Off", "Auto (ISO)", "Fixed"];
                                    egui::ComboBox::from_id_salt("FilmGrain")
                                        .width(96.0)
                                        .wrap_mode(egui::TextWrapMode::Truncate)
                                        .show_index(r, &mut film_grain_idx, grain_labels.len(), |i| RichText::new(grain_labels[i]))
                                        .on_hover_text("AV1 film grain synthesis. 'Off' is recommended for clean animation; 'Auto' estimates per-scene noise for live-action film; 'Fixed' uses a constant level.");
                                    match film_grain_idx {
                                        0 => self.film_grain_mode = FilmGrainMode::Off,
                                        1 => self.film_grain_mode = FilmGrainMode::Auto,
                                        _ => self.film_grain_mode = FilmGrainMode::Fixed(self.film_grain_level as u32),
                                    }
                                    if matches!(self.film_grain_mode, FilmGrainMode::Fixed(_)) {
                                        r.add(egui::DragValue::new(&mut self.film_grain_level).range(1..=35))
                                            .on_hover_text("Constant film-grain level (1-35) used in Fixed mode.");
                                    }
                                });
                                // Row 2, col 4: 3D.
                                g.horizontal(|r| {
                                    r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                                    label_cell(r, OUTPUT_LABEL_W, "3D");
                                    egui::ComboBox::from_id_salt("Stereo3d")
                                        .width(76.0)
                                        .wrap_mode(egui::TextWrapMode::Truncate)
                                        .show_index(r, &mut self.stereo_3d_idx, stereo3d::STEREO_3D_LABELS.len(), |i| RichText::new(stereo3d::STEREO_3D_LABELS[i]))
                                        .on_hover_text("3D stereoscopy. 'Auto' detects Side-by-Side / Top-and-Bottom packing from container tags, frame-packing side data or filename tokens and propagates stereo metadata so 3D TVs and VR players switch to 3D mode automatically.");
                                });
                                g.end_row();
                            });
                        });
                    });
                });
            });
        };
        // The pair spans [side_pad, side_pad + group_w] — flush with the right edge of the
        // Source/Output, Queue, progress bar and console rows whenever the window is at or
        // below MAX_GROUP_W, and centred otherwise. The 6 px space keeps the cards from
        // crowding the Output file row above.
        s.add_space(6.0);
        draw_cards(s);
        });
    }

    /// Compact batch-queue panel: header with counts + clear actions, and a scrollable list of
    /// items with their status. Always visible so "Add Files..." picks are discoverable; the item
    /// list only takes vertical space while items exist.
    fn draw_queue_panel(&mut self, s: &mut Ui) {
        // Track user interaction with the queue card (press or wheel inside it): the
        // keep-center follows the running row only while the queue stays idle.
        let interacted = s.input(|i| {
            i.pointer.button_pressed(egui::PointerButton::Primary)
                || i.smooth_scroll_delta().length_sq() > 0.0
        });
        if interacted {
            if let (Some(card), Some(p)) = (self.queue_card_rect, s.input(|i| i.pointer.latest_pos())) {
                if card.contains(p) {
                    self.queue_last_user_action = Some(std::time::Instant::now());
                }
            }
        }
        let queue = self.queue.lock().unwrap();
        let count = queue.len();
        let completed = queue
            .iter()
            .filter(|it| matches!(it.status, QueueStatus::Done(_) | QueueStatus::Failed(_)))
            .count();
        drop(queue);
        // Match the console card's styling so the queue reads as part of the same surface.
        let frame = if self.theme_dark {
            egui::Frame::default()
                .fill(Color32::from_rgb(24, 26, 30))
                .stroke(egui::Stroke::new(1.0, Color32::from_rgb(45, 48, 55)))
                .inner_margin(6.0)
        } else {
            egui::Frame::default()
                .fill(Color32::from_rgb(238, 240, 243))
                .stroke(egui::Stroke::new(1.0, Color32::from_rgb(209, 213, 219)))
                .inner_margin(6.0)
        };
        let card_inner = frame.show(s, |c| {
            c.horizontal_wrapped(|h| {
                // At the minimum window width the toolbar has no room for the verbose
                // label: keep it compact there (full text on hover) so the clear buttons
                // stay on the first row.
                let narrow = h.ctx().viewport_rect().width() < 1300.0;
                let qlabel = if narrow { format!("Queue {completed}/{count}") } else { format!("Queue ({} done / {} total)", completed, count) };
                Self::row_label(h, RichText::new(qlabel).strong()).on_hover_text(format!("{} done / {} total", completed, count));
                h.add_space(8.0);
                h.separator();
                // Inputs first: pick files/folders, then move the loaded source into the queue.
                let add_files_resp = h.button("Add Files…").on_hover_text("Add specific video files to the queue.");
                if add_files_resp.clicked() {
                    self.choose_files(h.ctx());
                }
                let add_folder_resp = h.button("Add Folder…").on_hover_text("Add an entire folder of videos to the queue (recursive).");
                if add_folder_resp.clicked() {
                    self.choose_folder(h.ctx());
                }
                // Thin vertical separators keep the four toolbar groups readable:
                // inputs | destination | output options | queue management.
                let sep = |h: &mut egui::Ui| {
                    h.add_space(1.0);
                    h.add_sized(egui::Vec2::new(4.0, 18.0), |r: &mut egui::Ui| r.separator());
                    h.add_space(1.0);
                };
                let q_resp = h.add_enabled(self.source_valid(), egui::Button::new("+ Queue"))
                    .on_hover_text("Move the loaded Source file / Blu-ray folder into the batch queue, carrying over its selected Tracks and BD playlist.");
                if q_resp.clicked() {
                    self.push_source_to_queue();
                    h.ctx().request_repaint();
                }
                sep(h);
                // Then the destination (optional): queued outputs go under it, preserving the
                // relative folder structure of the source files.
                let out_dir_resp = h.button("Output Dir...")
                    .on_hover_text("Set the destination directory for queued outputs. The relative folder structure of source files is preserved (recursive mirroring).");
                if out_dir_resp.clicked() {
                    self.choose_batch_dir(h.ctx());
                }
                if self.batch_output_dir.is_some() {
                    let clear_dir_resp = h.button(egui::RichText::new(" ")).on_hover_text("Clear the selected output directory.");
                    if clear_dir_resp.clicked() {
                        self.batch_output_dir = None;
                        self.sync_outputs_to_format();
                        h.ctx().request_repaint();
                    }
                    // The x glyph sits off-center in the UI fonts, so draw the cross on a
                    // centered 8x8 box over the fixed-size button instead of using a glyph.
                    {
                        let ctr = clear_dir_resp.rect.center();
                        let col = if h.visuals().dark_mode { Color32::from_gray(190) } else { Color32::from_gray(80) };
                        let stroke = egui::Stroke::new(1.4, col);
                        h.painter().line_segment([egui::pos2(ctr.x - 4.0, ctr.y - 4.0), egui::pos2(ctr.x + 4.0, ctr.y + 4.0)], stroke);
                        h.painter().line_segment([egui::pos2(ctr.x - 4.0, ctr.y + 4.0), egui::pos2(ctr.x + 4.0, ctr.y - 4.0)], stroke);
                    }
                    if let Some(dir) = &self.batch_output_dir {
                        h.add_space(4.0);
                        // Fixed-width label, vertically centered like the buttons: long NAS
                        // paths must not push the toolbar onto a second line; the full text
                        // stays on hover. Open Dest follows the path: set, clear, read, act.
                        // Row budget for the label (measured headroom: ~100px at the 1260px
                        // minimum window, ~110px at 1330px) so the clear buttons never wrap to
                        // a second row. The slot follows the displayed text width (~6.3px/char)
                        // and anything longer is middle-truncated; the tooltip carries the full
                        // path. egui labels overflow their slot instead of clipping, hence the
                        // string-level truncation.
                        let full = dir.display().to_string();
                        let head_w: f32 = if narrow { 100.0 } else { 110.0 };
                        let cap = (((head_w - 8.0) / 6.0) as usize).max(8);
                        let shown = if full.chars().count() > cap {
                            let cs: Vec<char> = full.chars().collect();
                            let head = (cap - 1) * 2 / 3;
                            let tail = cap - 1 - head;
                            format!("{}…{}", cs[..head].iter().collect::<String>(), cs[cs.len() - tail..].iter().collect::<String>())
                        } else {
                            full.clone()
                        };
                        let slot_w = ((shown.chars().count() as f32) * 6.0 + 10.0).min(head_w).max(40.0);
                        // Only the outer slot carries the full-path tooltip: the inner
                        // label rect sits inside it, so a second .on_hover_text stacked
                        // the same tooltip twice (two rows) on hover.
                        h.add_sized(
                            egui::Vec2::new(slot_w, 18.0),
                            |r: &mut egui::Ui| r.add(egui::Label::new(RichText::new(shown.clone()).color(Color32::from_rgb(150, 150, 150)))),
                        )
                        .on_hover_text(full.clone());
                        if h.add_enabled(std::fs::metadata(dir).is_ok(), egui::Button::new("Open Dest"))
                            .on_hover_text("Open the selected output directory in the file explorer.")
                            .clicked()
                        {
                            open_folder(dir.display().to_string().as_str());
                        }
                    }
                }
                sep(h);
                if h.checkbox(&mut self.add_av1_suffix, "Add .av1 suffix")
                    .on_hover_text("Force '.av1' into output filenames (e.g. video.av1.mkv) so encoded files are easy to spot; off names outputs <stem>.<fmt> unless that would equal the source filename.")
                    .clicked()
                {
                    self.sync_outputs_to_format();
                    h.ctx().request_repaint();
                }
                let mut stop_after_current = self.stop_after_current.load(Ordering::Relaxed);
                if h.checkbox(&mut stop_after_current, "Stop after current file")
                    .on_hover_text("Pause the queue once the file currently being processed is complete; remaining items stay in the queue.")
                    .clicked()
                {
                    self.stop_after_current.store(stop_after_current, Ordering::Relaxed);
                }
                sep(h);
                if completed > 0 {
                    let clear_completed_resp = h.button("Clear Completed")
                        .on_hover_text("Remove Done/Failed items from the queue (Pending/Running are kept).");
                    if clear_completed_resp.clicked() {
                        self.clear_queue(true);
                        h.ctx().request_repaint();
                    }
                }
                if count > 0 {
                    let clear_all_resp = h.button("Clear All")
                        .on_hover_text("Remove all items from the queue and reset the output directory.");
                    if clear_all_resp.clicked() {
                        self.clear_queue(false);
                        h.ctx().request_repaint();
                    }
                }
            });
            if count > 0 {
                // Manual drag-reorder: egui's widget-drag hit-testing proved unreliable for
                // these rows, so press/release positions are hit-tested against the row rects
                // painted on the previous frame.
                if let Some(p) = c.ctx().input(|i| i.pointer.latest_pos()) {
                    let pressed = c.ctx().input(|i| i.pointer.button_pressed(egui::PointerButton::Primary));
                    let released = c.ctx().input(|i| i.pointer.any_released());
                    if pressed {
                        let over = self.row_rects.iter().find(|(_, r)| r.contains(p)).map(|(k, _)| k.clone());
                        let on_button = self
                            .no_drag_rects
                            .iter()
                            .any(|(rp, r)| Some(rp) == over.as_ref() && r.contains(p));
                        if let Some(path) = over {
                            if !on_button { self.drag_from = Some(path); }
                        }
                    } else if released {
                        if let Some(from) = self.drag_from.take() {
                            let to = self.row_rects.iter().find(|(_, r)| r.contains(p)).map(|(k, _)| k.clone());
                            if let Some(to) = to {
                                if to != from {
                                    let mut q = self.queue.lock().unwrap();
                                    if let Some(si) = q.iter().position(|it| it.input_path == from) {
                                        if let Some(ti) = q.iter().position(|it| it.input_path == to) {
                                            let item = q.remove(si);
                                            q.insert(ti, item);
                                            save_queue_state(&q);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                // Re-arm the button rects after the press check: the check above uses the
                // previous frame's rects, so presses on row buttons never start a drag.
                self.no_drag_rects.clear();
                let items = self.queue.lock().unwrap().clone();
                // Insertion indicator: while dragging, the first row whose vertical center
                // is below the pointer is where the dragged row would land.
                let mut insert_at: Option<usize> = None;
                if self.drag_from.is_some() {
                    if let Some(p) = c.ctx().input(|i| i.pointer.latest_pos()) {
                        for (i, it) in items.iter().enumerate() {
                            if self.row_rects.get(&it.input_path).is_some_and(|r| p.y < r.center().y) {
                                insert_at = Some(i);
                                break;
                            }
                        }
                        if insert_at.is_none() {
                            insert_at = Some(items.len());
                        }
                    }
                }
                egui::ScrollArea::vertical()
                    .id_salt("queue_scroll")
                    .max_height(155.0)
                    .auto_shrink([false, true])
                    .show(c, |inner| {
                        for (idx, it) in items.iter().enumerate() {
                            if insert_at == Some(idx) {
                                let w = inner.available_size_before_wrap().x;
                                let (_, lr) = inner.allocate_space(egui::vec2(w, 3.0));
                                inner.painter().rect_filled(lr, 1.5, Color32::from_rgb(255, 170, 60));
                            }
                            // The dragged row itself carries the orange highlight; the drop
                            // point is shown by the insertion line instead.
                            let is_source = self.drag_from.as_ref() == Some(&it.input_path);
                            let frame = egui::Frame::NONE
                                .fill(if is_source {
                                    Color32::from_rgba_unmultiplied(255, 170, 60, 56)
                                } else {
                                    Color32::TRANSPARENT
                                })
                                .stroke(if is_source {
                                    egui::Stroke::new(1.0, Color32::from_rgb(255, 170, 60))
                                } else {
                                    egui::Stroke::NONE
                                })
                                .inner_margin(1.0);
                            let row = frame.show(inner, |ui| {
                                // Vertically centered row: the × button and the drag grip sit on
                                // the same optical line as the texts.
                                ui.horizontal(|h| {
                                    // Grip: fixed 22 px cell with the glyph painted optically centered,
                                    // matching the × button height.
                                    let (_, grip_rect) = h.allocate_space(egui::vec2(14.0, 22.0));
                                    h.interact(grip_rect, h.make_persistent_id(("grip", idx)), egui::Sense::hover())
                                        .on_hover_text("Drag the row to reorder the queue.");
                                    h.painter().text(
                                        grip_rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        "⋮",
                                        egui::FontId::proportional(11.0),
                                        h.visuals().weak_text_color.unwrap_or(Color32::GRAY),
                                    );
                                    Self::queue_row_body(h, self, it, &items, idx);
                                })
                            });
                            self.row_rects.insert(it.input_path.clone(), row.response.rect);
                            // Keep the running item visible while it encodes.
                            if matches!(it.status, QueueStatus::Running) {
                                // Keep the running row centred only for the first minute of a
                                // run: afterwards the user must be free to scroll (or reorder)
                                // while the encode continues.
                                let idle = self
                                    .queue_last_user_action
                                    .map_or(true, |t| t.elapsed().as_secs() >= 60);
                                if idle {
                                    row.response.scroll_to_me(Some(egui::Align::Center));
                                }
                            }
                        }
                        if insert_at == Some(items.len()) && !items.is_empty() {
                            let w = inner.available_size_before_wrap().x;
                            let (_, lr) = inner.allocate_space(egui::vec2(w, 3.0));
                            inner.painter().rect_filled(lr, 1.5, Color32::from_rgb(255, 170, 60));
                        }
                    });
            }
        });
        self.queue_card_rect = Some(card_inner.response.rect);
    }

    /// Non-selectable row label: dragging a queue row must not select its texts.
    fn row_label(h: &mut egui::Ui, text: egui::RichText) -> egui::Response {
        h.add(egui::Label::new(text).selectable(false))
    }

    /// One queue row: remove button, status badge, filename, live progress when running, the
    /// Options… button (with the folder-master logic) and any terminal status message.
    #[allow(clippy::too_many_arguments)]
    fn queue_row_body(
        h: &mut egui::Ui,
        self_: &mut ChunkEncoderApp,
        it: &QueueItem,
        items: &[QueueItem],
        _idx: usize,
    ) {
        let (badge, color) = match &it.status {
            QueueStatus::Pending => ("Pending", Color32::from_rgb(235, 195, 80)),
            QueueStatus::Running => ("Running", Color32::from_rgb(120, 180, 235)),
            QueueStatus::Done(_) => ("Done", Color32::from_rgb(90, 220, 120)),
            QueueStatus::Failed(_) => ("Failed", Color32::from_rgb(235, 90, 90)),
            QueueStatus::Cancelled => ("Cancelled", Color32::from_rgb(150, 150, 150)),
        };
        // Delete cell: fixed 22 px with the × painted optically centred (the glyph sits
        // high in small fonts otherwise); only Pending items can be removed.
        let (remove_id, remove_rect) = h.allocate_space(Vec2::new(22.0, 22.0));
        let remove_resp = h.interact(remove_rect, remove_id, egui::Sense::click());
        self_.no_drag_rects.push((it.input_path.clone(), remove_rect));
        let removable = matches!(it.status, QueueStatus::Pending);
        if removable && remove_resp.hovered() {
            h.painter()
                .rect_filled(remove_rect, 3.0, h.visuals().widgets.hovered.weak_bg_fill);
        }
        h.painter().text(
            remove_rect.center(),
            egui::Align2::CENTER_CENTER,
            "×",
            egui::FontId::proportional(13.0),
            h.visuals().weak_text_color.unwrap_or(Color32::GRAY),
        );
        if removable && remove_resp.clicked() {
            let path = it.input_path.clone();
            let mut q = self_.queue.lock().unwrap();
            q.retain(|it2| it2.input_path != path);
            save_queue_state(&q);
            h.ctx().request_repaint();
        }
        h.add_space(4.0);
        Self::row_label(h, RichText::new(badge).color(color));
        h.add_space(8.0);
        Self::row_label(
            h,
            RichText::new(
            it.output_path
                .file_name()
                .and_then(|f| f.to_str())
                .unwrap_or("?")
                .to_string(),
            ).monospace(),
        );
        // Live per-file progress while this row is the running one.
        if matches!(it.status, QueueStatus::Running) {
            if let Ok(p) = self_.progress.try_lock() {
                h.add_space(6.0);
                Self::row_label(h, RichText::new(format!(
                    "{:.0}% — ETA {}",
                    p.fraction() * 100.0,
                    fmt_duration(p.eta_secs),
                )).color(Color32::from_rgb(120, 180, 235)),);
            }
        }
        // Per-file "Options…" panel (Pending items only): toggles a
        // persistent, auto-sized window (rendered in ChunkEncoderApp::ui)
        // so picking a nested ComboBox entry never closes it. Shows
        // "Options*" once anything is overridden.
        let opts_pending = matches!(it.status, QueueStatus::Pending);
        let opts_active = options_active(it);
        let opts_label = if opts_active { "Options*" } else { "Options…" };
        // "Apply to folder" master state: when another Pending item from
        // the same folder holds the checkbox, this row's Options are
        // read-only (the master commands the folder); the master's own
        // button is highlighted so the group's owner is visible.
        let folder = it.input_path.parent();
        let folder_master_path = folder.and_then(|f| folder_master(items, f)).map(|m| m.input_path.clone());
        let controlled_by = folder_master_path.as_ref()
            .filter(|m| *m != &it.input_path)
            .and_then(|m| m.file_name().map(|f| f.to_string_lossy().into_owned()));
        let is_folder_master = folder_master_path.as_ref().map(|m| *m == it.input_path).unwrap_or(false);
        let opts_tip = if let Some(m) = &controlled_by {
            format!("Options controlled by {m} (its \"Apply to folder\" is on). Open that item's Options to change the folder's settings.")
        } else if opts_active {
            format!("Per-file overrides active ({}). Click to review or reset them.", options_summary(it))
        } else {
            "Per-file options: override this item's Format / Preset / Film grain / Audio / 3D defaults and pick its exact audio, subtitle, sidecar, chapter and attachment streams. Unset values inherit the GLOBAL ENGINE settings.".to_string()
        };
        if opts_pending && controlled_by.is_none() {
            let path = it.input_path.clone();
            let is_open = self_.open_options_item.as_deref() == Some(path.as_path());
            let label = RichText::new(opts_label).small();
            let label = if is_folder_master { label.color(Color32::from_rgb(255, 170, 60)) } else { label };
            let resp = h.button(label).on_hover_text(opts_tip);
            self_.no_drag_rects.push((path.clone(), resp.rect));
            if resp.clicked() {
                if is_open {
                    self_.open_options_item = None;
                } else {
                    self_.open_options_item = Some(path);
                    // Anchor the window next to the button that opened it.
                    self_.options_anchor = Some(resp.rect);
                    self_.options_posed = false;
                }
            }
        } else {
            let resp = h
                .add_enabled(false, egui::Button::new(RichText::new(opts_label).small()))
                .on_hover_text(opts_tip);
            self_.no_drag_rects.push((it.input_path.clone(), resp.rect));
        }
        // Failed items get an explicit re-queue button: the item goes back to Pending keeping
        // its overrides, so its options can be adjusted before trying again.
        if matches!(it.status, QueueStatus::Failed(_)) {
            let path = it.input_path.clone();
            let resp = h
                .button(RichText::new("Retry").small())
                .on_hover_text("Put this item back in the queue (Pending) so you can adjust its options and encode it again.");
            self_.no_drag_rects.push((path.clone(), resp.rect));
            if resp.clicked() {
                let mut q = self_.queue.lock().unwrap();
                if let Some(it2) = q.iter_mut().find(|x| x.input_path == path) {
                    it2.status = QueueStatus::Pending;
                }
                save_queue_state(&q);
                self_.drag_from = None;
            }
        }
        if let Some(msg) = match &it.status {
            QueueStatus::Done(m) => Some(m.clone()),
            QueueStatus::Failed(m) => Some(m.clone()),
            _ => None,
        } {
            h.add_space(4.0);
            Self::row_label(h, RichText::new(msg).color(Color32::from_rgb(150, 150, 150)));
        }
    }

    /// Per-item "Options…" window: override any FILE DEFAULTS value for this queued item and
    /// pick its exact stream selection. Overrides left unset stay None (they inherit the
    /// GLOBAL ENGINE values). The stream list is probed on a background thread the first time
    /// the window opens, so dropping a folder of many files never blocks the UI.
    fn draw_item_options(&mut self, ui: &mut egui::Ui, path: &std::path::Path) -> bool {
        // Effective current values (override ?? global); the clone keeps the queue lock from
        // being held across widget calls.
        let (fmt_idx, preset_idx, grain, audio_idx, stereo_idx, folder_sync, target_ovr) = {
            let q = self.queue.lock().unwrap();
            match q.iter().find(|it| it.input_path == path) {
                None => {
                    ui.label(RichText::new("Item removed from the queue.").small());
                    return false;
                }
                Some(it) => (
                    it.format_override.unwrap_or(self.format_idx),
                    it.preset_override.unwrap_or(self.preset_idx),
                    it.film_grain_override.as_ref().map(|(m, l)| (m.clone(), *l)).unwrap_or((self.film_grain_mode, self.film_grain_level)),
                    it.audio_codec_override.unwrap_or(self.audio_codec_idx),
                    match it.stereo_3d_override {
                        Some(stereo3d::Stereo3dSetting::Auto) => 0,
                        Some(stereo3d::Stereo3dSetting::Off) => 1,
                        Some(stereo3d::Stereo3dSetting::Sbs) => 2,
                        Some(stereo3d::Stereo3dSetting::Tab) => 3,
                        None => self.stereo_3d_idx,
                    },
                    it.folder_sync,
                    it.target_override,
                ),
            }
        };
        // Per-item VMAF target lives in this popup (after Format), not on the queue row.
        let vmaf_opts = queue_vmaf_options(self.target_quality);
        let vmaf_cur = vmaf_opts.iter().position(|(_, v)| *v == target_ovr).unwrap_or(0);
        let mut vmaf_sel = vmaf_cur;
        let (grain_mode, grain_level) = grain;
        ui.set_min_width(240.0);
        let mut folder_sync = folder_sync;
        ui.strong("Encoding defaults");
        ui.add_space(2.0);
        // Effective-current selections; the change handlers run after the grid so every
        // widget has settled. Format changes also re-derive this item's output path.
        let mut fmt_sel = fmt_idx;
        let mut pre_sel = preset_idx;
        let old_fg_idx = match grain_mode {
            FilmGrainMode::Off => 0,
            FilmGrainMode::Auto => 1,
            FilmGrainMode::Fixed(_) => 2,
        };
        let mut fg_idx = old_fg_idx;
        let mut fg_level = grain_level;
        let mut au_sel = audio_idx;
        let mut st_sel = stereo_idx;
        // Two-column grid: right-aligned label in col 1, uniform 110 px combo in col 2.
        // 10-bit is not here: it is a session-level GLOBAL ENGINE setting.
        egui::Grid::new("item_options_grid")
            .num_columns(2)
            .spacing(egui::vec2(6.0, 4.0))
            .show(ui, |g| {
                let label = |r: &mut egui::Ui, t: &str| {
                    r.add_sized(egui::Vec2::new(QUALITY_LABEL_W, 20.0), egui::Label::new(RichText::new(t).small()).halign(Align::RIGHT));
                };
                g.horizontal(|r| label(r, "Format"));
                g.horizontal(|r| {
                    egui::ComboBox::from_id_salt("io_fmt")
                        .width(140.0)
                        .wrap_mode(egui::TextWrapMode::Truncate)
                        .show_index(r, &mut fmt_sel, CONTAINERS.len(), |i| RichText::new(CONTAINERS[i]));
                });
                g.end_row();
                g.horizontal(|r| label(r, "VMAF"));
                g.horizontal(|r| {
                    egui::ComboBox::from_id_salt("io_vmaf")
                        .width(140.0)
                        .wrap_mode(egui::TextWrapMode::Truncate)
                        .show_index(r, &mut vmaf_sel, vmaf_opts.len(), |i| RichText::new(vmaf_opts[i].0.clone()));
                });
                g.end_row();
                g.horizontal(|r| label(r, "Preset"));
                g.horizontal(|r| {
                    let labels = crate::config::PRESET_LABELS;
                    egui::ComboBox::from_id_salt("io_preset")
                        .width(140.0)
                        .wrap_mode(egui::TextWrapMode::Truncate)
                        .show_index(r, &mut pre_sel, labels.len(), |i| RichText::new(labels[i]));
                });
                g.end_row();
                // Film grain (+ Fixed level DragValue beside the combo).
                g.horizontal(|r| label(r, "Film grain"));
                g.horizontal(|r| {
                    let labels = ["Off", "Auto (ISO)", "Fixed"];
                    egui::ComboBox::from_id_salt("io_grain")
                        .width(140.0)
                        .wrap_mode(egui::TextWrapMode::Truncate)
                        .show_index(r, &mut fg_idx, labels.len(), |i| RichText::new(labels[i]));
                    if fg_idx == 2 {
                        r.add(egui::DragValue::new(&mut fg_level).range(1..=35));
                    }
                });
                g.end_row();
                g.horizontal(|r| label(r, "Audio"));
                g.horizontal(|r| {
                    egui::ComboBox::from_id_salt("io_audio")
                        .width(140.0)
                        .wrap_mode(egui::TextWrapMode::Truncate)
                        .show_index(r, &mut au_sel, AUDIO_CODEC_OPTIONS.len(), |i| RichText::new(AUDIO_CODEC_OPTIONS[i]));
                });
                g.end_row();
                g.horizontal(|r| label(r, "3D"));
                g.horizontal(|r| {
                    egui::ComboBox::from_id_salt("io_3d")
                        .width(140.0)
                        .wrap_mode(egui::TextWrapMode::Truncate)
                        .show_index(r, &mut st_sel, stereo3d::STEREO_3D_LABELS.len(), |i| RichText::new(stereo3d::STEREO_3D_LABELS[i]));
                });
                g.end_row();
            });
        let mut enc_changed = false;
        if vmaf_sel != vmaf_cur {
            let mut q = self.queue.lock().unwrap();
            if let Some(it) = q.iter_mut().find(|x| x.input_path == path) { it.target_override = vmaf_opts[vmaf_sel].1; }
            save_queue_state(&q);
            enc_changed = true;
        }
        if fmt_sel != fmt_idx {
            let mut q = self.queue.lock().unwrap();
            if let Some(it) = q.iter_mut().find(|x| x.input_path == path) {
                it.format_override = Some(fmt_sel);
                it.output_path = item_output_path(it, self.format_idx, self.add_av1_suffix, &self.batch_output_dir);
            }
            save_queue_state(&q);
            enc_changed = true;
        }
        if pre_sel != preset_idx {
            let mut q = self.queue.lock().unwrap();
            if let Some(it) = q.iter_mut().find(|x| x.input_path == path) { it.preset_override = Some(pre_sel); }
            save_queue_state(&q);
            enc_changed = true;
        }
        if fg_idx != old_fg_idx || (fg_idx == 2 && fg_level != grain_level) {
            let mode = match fg_idx {
                0 => FilmGrainMode::Off,
                1 => FilmGrainMode::Auto,
                _ => FilmGrainMode::Fixed(fg_level as u32),
            };
            let mut q = self.queue.lock().unwrap();
            if let Some(it) = q.iter_mut().find(|x| x.input_path == path) { it.film_grain_override = Some((mode, fg_level)); }
            save_queue_state(&q);
            enc_changed = true;
        }
        if au_sel != audio_idx {
            let mut q = self.queue.lock().unwrap();
            if let Some(it) = q.iter_mut().find(|x| x.input_path == path) { it.audio_codec_override = Some(au_sel); }
            save_queue_state(&q);
            enc_changed = true;
        }
        if st_sel != stereo_idx {
            let setting = match st_sel {
                1 => stereo3d::Stereo3dSetting::Off,
                2 => stereo3d::Stereo3dSetting::Sbs,
                3 => stereo3d::Stereo3dSetting::Tab,
                _ => stereo3d::Stereo3dSetting::Auto,
            };
            let mut q = self.queue.lock().unwrap();
            if let Some(it) = q.iter_mut().find(|x| x.input_path == path) { it.stereo_3d_override = Some(setting); }
            save_queue_state(&q);
            enc_changed = true;
        }
        // "Apply to folder" (Encoding defaults): persist the toggle and push this item's
        // overrides to the rest of its folder whenever the section changed or the toggle flipped.
        if enc_changed {
            let mut q = self.queue.lock().unwrap();
            if let Some(it) = q.iter_mut().find(|x| x.input_path == path) {
                if it.folder_sync {
                    let m = it.clone();
                    propagate_folder_enc(&mut q, &m, self.format_idx, self.add_av1_suffix, &self.batch_output_dir);
                }
            }
            save_queue_state(&q);
        }
        // Stream selection (probed lazily on first open): the same shared section is used by
        // the GLOBAL ENGINE → Tracks menu.
        ui.add_space(4.0);
        ui.separator();
        ui.strong("Streams");
        let probe = self.track_probe_cache.get(path).cloned();
        let probing = self.track_probe_rx.as_ref().map(|(p, _)| p == path).unwrap_or(false);
        if probe.is_none() && !probing {
            let (tx, rx) = std::sync::mpsc::channel();
            let p = path.to_path_buf();
            let log = Arc::clone(&self.shared_log);
            std::thread::spawn(move || {
                let item = tracks::probe_item(&p, &log, None, None);
                let _ = tx.send(item);
            });
            self.track_probe_rx = Some((path.to_path_buf(), rx));
        }
        let mut reset_all = false;
        let mut streams_sel_changed = false;
        if let Some(pi) = probe {
            let current = self.queue.lock().unwrap()
                .iter().find(|x| x.input_path == path)
                .and_then(|x| x.track_selection.clone());
            let (new_sel, reset) = draw_stream_selection_menu(ui, &pi, &current, true);
            if let Some(ns) = new_sel {
                let mut q = self.queue.lock().unwrap();
                if let Some(it) = q.iter_mut().find(|x| x.input_path == path) { it.track_selection = Some(ns.clone()); }
                save_queue_state(&q);
                streams_sel_changed = true;
                // Remember the choice plus the layout fingerprint it was made on: re-added
                // batches with the same track layout get it pre-applied (see append_to_queue).
                self.last_track_selection = Some(ns.clone());
                self.last_track_fingerprint = tracks::fingerprint(&pi);
                self.last_track_langs = tracks::selected_langs(&pi, &ns);
                // The memory just changed: arm the pending items that have none right away
                // instead of waiting for the next startup.
                drop(q);
                self.apply_remembered_selection();
            }
            reset_all = reset;
        } else {
            ui.horizontal(|r| { r.spinner(); r.label(RichText::new(" Detecting streams…").small()); });
            ui.ctx().request_repaint();
        }
        // "Apply to folder" (Streams): persist the toggle and (re)run the background sync that
        // pushes this selection to the folder items with a matching track layout.
        if streams_sel_changed && folder_sync {
            self.trigger_folder_streams_sync(path.to_path_buf());
        }
        // "Reset to defaults" clears every override of this item (streams included).
        if reset_all {
            self.reset_item_overrides(path);
        }
        // Bottom row: the single "Apply to folder" checkbox, right-aligned, next to Close.
        // Switching it on makes this item the master of its source folder: the encoding
        // overrides and the track selection are pushed to the other pending items right away
        // (the track selection only to items whose probed layout matches).
        ui.add_space(6.0);
        let mut close = false;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |r| {
            if r
                .checkbox(&mut folder_sync, "Apply to folder")
                .on_hover_text("Make this item the master of its source folder: the other pending items from the same directory follow its encoding overrides and its track selection (the track selection only to items whose probed track layout matches; the others are skipped and reported in the console). Their Options stay read-only while this is on.")
                .changed()
            {
                {
                    let mut q = self.queue.lock().unwrap();
                    if let Some(it) = q.iter_mut().find(|x| x.input_path == path) { it.folder_sync = folder_sync; }
                    if folder_sync {
                        if let Some(m) = q.iter().find(|x| x.input_path == path).cloned() {
                            propagate_folder_enc(&mut q, &m, self.format_idx, self.add_av1_suffix, &self.batch_output_dir);
                        }
                    }
                    save_queue_state(&q);
                }
                if folder_sync { self.trigger_folder_streams_sync(path.to_path_buf()); }
            }
            r.add_space(10.0);
            close = r.button(RichText::new("Close").small()).clicked();
            // "Reset to defaults" joins the same footer row, separated by a clear gap.
            r.add_space(24.0);
            if r
                .button(RichText::new("Reset to defaults").small())
                .on_hover_text("Clear every per-file override of this item: encoding defaults, VMAF target and track selection.")
                .clicked()
            {
                self.reset_item_overrides(path);
            }
        });
        close
    }

    /// Clear every per-file override of one queue item (the "Reset to defaults" action).
    fn reset_item_overrides(&mut self, path: &std::path::Path) {
        let mut q = self.queue.lock().unwrap();
        if let Some(it) = q.iter_mut().find(|x| x.input_path == path) {
            it.target_override = None;
            it.format_override = None;
            it.preset_override = None;
            it.film_grain_override = None;
            it.ten_bit_override = None;
            it.audio_codec_override = None;
            it.stereo_3d_override = None;
            it.track_selection = None;
            it.output_path = item_output_path(it, self.format_idx, self.add_av1_suffix, &self.batch_output_dir);
        }
        save_queue_state(&q);
    }
    fn draw_progress_bar(&mut self, s: &mut Ui) {
        // Read live progress without blocking: fall back to the last cached snapshot when the
        // worker thread briefly holds the progress mutex so the UI stays responsive at 100% CPU.
        if let Ok(guard) = self.progress.try_lock() { self.progress_snapshot = (*guard).clone(); }
        let p = &self.progress_snapshot;
        let (frac, total, completed, finished, phase, last_score, current_file, total_files, queue_eta_secs) =
            (p.fraction(), p.total_chunks, p.completed, p.finished, p.current_phase.clone(), p.last_score, p.current_file, p.total_files, p.queue_eta_secs);
        let busy = self.busy.load(Ordering::Relaxed);
        // Live elapsed time measured from the Start click; falls back to the worker's clock
        // when the app-level timer is not set (e.g. before a run starts).
        let elapsed_secs = self.encode_started_at
            .map(|start| start.elapsed().as_secs_f64())
            .unwrap_or_else(|| p.elapsed_secs());
        // Total time of the last run, captured in ui() the moment the result was taken.
        let total_secs = self.final_elapsed.map(|d| d.as_secs_f64()).unwrap_or(0.0);
        // Surface the sub-phase name (e.g. extraction) so users can tell they're not mid-encoding.
        let phase_prefix = if !phase.is_empty() && phase != "Encoding & checking scenes" {
            format!("[{}] ", phase)
        } else {
            String::new()
        };
        // While a file is still encoding, prefer the worker-maintained queue ETA; when that has not
        // yet been populated (first active file of the run), fall back to an estimate derived from
        // the active file's projected total duration so "Queue ETA" never shows 00:00.
        let remaining_pending = self.queue.lock().unwrap().iter().filter(|it| matches!(it.status, QueueStatus::Pending)).count();
        let queue_eta = if queue_eta_secs > 0.0 {
            queue_eta_secs
        } else {
            crate::ffmpeg::estimated_queue_eta(elapsed_secs, p.eta_secs, remaining_pending)
        };
        let status = if finished {
            if phase == "Cancelled" {
                // Cancelled: show the real fraction of chunks completed before Cancel (no jump to 100%).
                format!("Cancelled — {}/{} chunks ({:.0}%)", completed, total, frac * 100.0)
            } else {
                match &self.final_summary {
                    Some(s) => format!("100% — {}/{} chunks completed · {}", total, total, s),
                    None => format!("100% — {}/{} chunks completed · Total: {}", total, total, fmt_duration(total_secs)),
                }
            }
        } else if busy && total > 0 && !phase.starts_with("Queue") && !phase.starts_with("Analyzing") {
            // While the run is still in the queue/analysis phase the "total" is the file count,
            // not a chunk count: show the phase text instead of a misleading "0/N chunks".
            if total_files > 1 {
                format!("{}[File {}/{}] {:.0}% — {}/{} chunks | Elapsed: {} | File ETA: {} | Queue ETA: {}", phase_prefix, current_file, total_files, frac * 100.0, completed, total, fmt_duration(elapsed_secs), fmt_duration(p.eta_secs), fmt_duration(queue_eta))
            } else {
                format!("{}{:.0}% — {}/{} chunks (Last VMAF: {:.1} | Elapsed: {} | ETA: {})", phase_prefix, frac * 100.0, completed, total, last_score.unwrap_or(0.0), fmt_duration(elapsed_secs), fmt_duration(p.eta_secs))
            }
        } else if busy {
            if !phase.is_empty() { phase.clone() } else { "Analyzing scenes...".to_string() }
        } else {
            "Ready".to_string()
        };
        s.horizontal(|h| {
            // The default fill (selection bg_fill) has weak contrast on the light background, so
            // use an explicit amber fill matching the primary action button in both themes.
            let resp = h.add(egui::ProgressBar::new(frac)
                // Keep the bar strictly inside the right margin at every window width.
                .desired_width(h.available_width())
                .fill(if frac > 0.0 {
                    if self.theme_dark {
                        Color32::from_rgb(230, 126, 34)
                    } else {
                        Color32::from_rgb(217, 119, 6)
                    }
                } else {
                    // At 0% the amber fill would draw a stray sliver behind the "0%" text.
                    Color32::TRANSPARENT
                }));
            let rect = resp.rect;
            // Overlay a dark rounded chip carrying the status text so the label is legible over the
            // fill in both themes (the default foreground has weak contrast against the amber).
            if !status.is_empty() && rect.height() > 0.0 {
                let galley = egui::WidgetText::from(
                    RichText::new(status.clone()).color(Color32::WHITE).strong(),
                )
                .into_galley(h, Some(egui::TextWrapMode::Extend), f32::INFINITY, egui::FontSelection::default());
                let text_size = galley.size();
                let pad_x = 14.0;
                let pad_y = 4.0;
                let badge_w = (text_size.x + pad_x * 2.0).min(rect.width());
                // Keep the chip inside the bar's height so it reads as one element instead of
                // spilling above/below it; never shrink below the text so glyphs are not clipped.
                let badge_h = (text_size.y + pad_y * 2.0).min(rect.height()).max(text_size.y);
                let center_x = rect.min.x + rect.width() / 2.0;
                let center_y = rect.min.y + rect.height() / 2.0;
                let badge = egui::Rect::from_min_size(
                    egui::Pos2::new(center_x - badge_w / 2.0, center_y - badge_h / 2.0),
                    egui::Vec2::new(badge_w, badge_h),
                );
                h.painter().rect_filled(badge, 6.0, Color32::from_black_alpha(165));
                let pos = egui::Pos2::new(
                    center_x - text_size.x / 2.0,
                    center_y - text_size.y / 2.0,
                );
                h.painter().with_clip_rect(badge).galley(pos, galley, Color32::WHITE);
            }
        });
    }

    fn draw_bottom_buttons(&mut self, s: &mut Ui) {
        let busy = self.busy.load(Ordering::Relaxed);
        let src_label = self.source_info_label();
        // Left group: Start / Cancel / Reset. Right group: Open Output Folder + source info,
        // pushed to the right edge of the bar.
        // Queue mode: while pending items exist the Start button drives the batch queue.
        let queue_pending = self.queue.lock().unwrap()
            .iter()
            .filter(|it| matches!(it.status, QueueStatus::Pending))
            .count();
        // Both cells use with_layout (not g.horizontal) so they are measured against the same
        // cell rect; combined with Align::Center this makes every widget share one vertical
        // midline and keeps the left group left-aligned and the right group right-aligned.
        let grid_resp = egui::Grid::new("bottom_bar").num_columns(2).show(s, |g| {
            g.with_layout(Layout::left_to_right(Align::Center), |h| {
                if !busy {
                    // Amber accent button: an explicit fill overrides egui's hover/press states,
                    // so the slight brighten on hover is drawn as a translucent overlay on top.
                    // The label flips to "Resume Queue" when the first pending item has a
                    // resumable state: completed chunks and the scene plan are kept.
                    let resumable_chunks = if queue_pending > 0 {
                        let first = self.queue.lock().unwrap().iter()
                            .find(|it| matches!(it.status, QueueStatus::Pending))
                            .map(|it| (it.input_path.display().to_string(), it.output_path.display().to_string()));
                        match first {
                            Some((ip, op)) => {
                                let enc = String::from(crate::config::encoders()[self.encoder_idx].name);
                                let pa = crate::config::preset_args(&enc, self.preset_idx);
                                let frac = if self.floor_enabled { f64::from(self.floor_pct) / 100.0 } else { 0.0 };
                                crate::chunk_encode::matching_state(&op, &ip, &enc, &pa, f64::from(self.target_quality), frac, self.film_grain_mode, self.ten_bit)
                                    .map(|s| s.completed_chunks.len())
                                    .unwrap_or(0)
                            }
                            None => 0,
                        }
                    } else {
                        0
                    };
                    let start_label = if queue_pending > 0 {
                        if resumable_chunks > 0 { "Resume Queue" } else { "Start Queue" }
                    } else {
                        "Start Encode"
                    };
                    // Single-file encode needs a source video that exists; the queue path only needs pending items.
                    let start_enabled = queue_pending > 0 || self.source_valid();
                    let response = h.add_enabled(start_enabled, egui::Button::new(RichText::new(start_label).color(Color32::from_rgb(23, 25, 28)).strong())
                        .fill(if self.theme_dark {
                            Color32::from_rgb(245, 166, 35)
                        } else {
                            Color32::from_rgb(217, 119, 6)
                        })
                        .min_size(Vec2::new(130.0, 32.0)))
                    .on_hover_text(if queue_pending > 0 && resumable_chunks > 0 {
                        format!("Resume queued items: {resumable_chunks} chunks are already encoded and will be skipped (scene plan and reference clips kept).")
                    } else if queue_pending > 0 {
                        "Process queued items. Pending items resume their state after a Stop.".to_string()
                    } else {
                        "Encode the source video to the output path with the selected settings.".to_string()
                    });
                    if response.hovered() {
                        h.painter().rect_filled(response.rect, 6.0, Color32::from_white_alpha(30));
                    }
                    if response.clicked() && (if queue_pending > 0 { self.start_queue() } else { self.start_encoding() }) {
                        h.ctx().request_repaint();
                    }
                } else {
                    // Non-destructive stop: chunks, state.json and the in-flight reference clip
                    // survive, so "Resume Queue" continues without re-extracting anything.
                    if h.add(egui::Button::new(RichText::new("Stop").color(Color32::WHITE).strong())
                        .fill(Color32::from_rgb(70, 70, 70))
                        .min_size(Vec2::new(130.0, 32.0)))
                    .on_hover_text("Pause the run keeping chunks, state and reference clips; resume with \"Resume Queue\".")
                    .clicked() {
                        crate::chunk_encode::STOP_PRESERVE_REFS.store(true, Ordering::Relaxed);
                        self.cancelled.store(true, Ordering::Relaxed);
                        if let Some(reg) = &self.cancel_registry { crate::ffmpeg::kill_active(reg); }
                        // Remaining pending items keep their status (the worker marks the in-flight
                        // item Pending once it notices the stop), so they resume on the next
                        // Resume Queue. Persist now for consistency with the UI.
                        save_queue_state(&self.queue.lock().unwrap());
                        h.ctx().request_repaint();
                    }
                }
                if h.add(egui::Button::new("Reset").min_size(Vec2::new(64.0, 32.0)))
                    .on_hover_text("Reset the encode to its initial state.")
                    .clicked()
                {
                    self.reset_encoding();
                    h.ctx().request_repaint();
                }
            });
            g.with_layout(Layout::right_to_left(Align::Center), |h| {
                // Destructive stop moved here (the old Open Output Folder slot): drops the
                // in-flight chunk's reference clip too, on top of the partial attempt.
                if busy {
                    if h.add(egui::Button::new(RichText::new("Cancel").color(Color32::WHITE).strong())
                        .fill(Color32::from_rgb(185, 28, 28))
                        .min_size(Vec2::new(90.0, 32.0)))
                    .on_hover_text("Destructive stop: also drops the in-flight chunk's reference clip. Completed chunks stay resumable.")
                    .clicked() {
                        crate::chunk_encode::STOP_PRESERVE_REFS.store(false, Ordering::Relaxed);
                        self.cancelled.store(true, Ordering::Relaxed);
                        if let Some(reg) = &self.cancel_registry { crate::ffmpeg::kill_active(reg); }
                        save_queue_state(&self.queue.lock().unwrap());
                        h.ctx().request_repaint();
                    }
                }
                if !src_label.is_empty() {
                    // Exactly 32px tall like the buttons; text centers within that height.
                    h.label(RichText::new(src_label).color(Color32::from_rgb(150, 150, 150)).line_height(Some(32.0)));
                }
            });
            g.end_row();
        });
        // "New version" notice: plain text centred over the free middle of the bar
        // (between the two button groups), highlighted on hover, click opens the releases page. Only
        // present when the startup check found a newer release.
        if let Some(tag) = self.update_tag.clone() {
            let label = format!("New version {tag} available");
            let notice = egui::Ui::new(s.ctx().clone(), s.scope_id().with("update_notice"), egui::UiBuilder::new().max_rect(grid_resp.response.rect));
            let galley = egui::WidgetText::from(RichText::new(&label))
                .into_galley(&notice, None, f32::INFINITY, egui::FontSelection::default());
            let rect = egui::Rect::from_center_size(grid_resp.response.rect.center(), galley.size());
            let resp = notice.interact(rect, s.scope_id().with("update_notice_click"), egui::Sense::click());
            if resp.clicked() {
                open_url("https://github.com/brainedroma/chunk-encoder/releases");
            }
            // Same accent as the GLOBAL ENGINE / FILE DEFAULTS card headers; the hover
            // highlight brightens it and adds the underline.
            let accent = if self.theme_dark {
                Color32::from_rgb(249, 115, 22)
            } else {
                Color32::from_rgb(194, 65, 12)
            };
            let hover = if self.theme_dark {
                Color32::from_rgb(251, 146, 60)
            } else {
                Color32::from_rgb(234, 88, 12)
            };
            let (color, underlined) = if resp.hovered() { (hover, true) } else { (accent, false) };
            notice.painter().galley(rect.min, galley, color);
            if underlined {
                let y = rect.max.y + 1.0;
                notice.painter().line_segment(
                    [egui::pos2(rect.min.x, y), egui::pos2(rect.max.x, y)],
                    egui::Stroke::new(1.0, color),
                );
            }
        }
    }

    fn source_info_label(&self) -> String {
        match &self.source_info {
            // Show the badge only when both dimensions were parsed; otherwise fall back to the
            // plain "hide" path so a misparse (e.g. width==0) never renders "1080x1".
            Some(info) if info.width > 0 && info.height > 0 => {
                let fps = if info.fps_den > 0 && info.fps_num > 0 { info.fps_num as f64 / info.fps_den as f64 } else { 0.0 };
                let fps_str = if fps > 0.0 { format!("{:.1} fps", fps) } else { String::new() };
                if !fps_str.is_empty() {
                    format!("{}x{} · {} · {}", info.width, info.height, fps_str, fmt_duration(info.duration))
                } else {
                    format!("{}x{} · {}", info.width, info.height, fmt_duration(info.duration))
                }
            }
            _ => String::new(),
        }
    }

    // New-source runs default to MP4 (plays reliably across players); the dropdown still
    // lets you pick mkv / webm / m4v per run.

    fn choose_source(&mut self, ctx: &egui::Context) {
        let dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        // Run the native file dialog on a background thread to avoid re-entrant Win32 message
        // loops while eframe/winit is pumping its own loop; deliver the pick back over an mpsc.
        let (tx, rx) = std::sync::mpsc::channel::<Option<PathBuf>>();
        self.source_dialog = Some(rx);
        std::thread::spawn(move || {
            let p = FileDialog::new()
                .set_title("Select source video")
                .add_filter("Video files", &QUEUE_VIDEO_EXTS)
                .set_directory(&dir)
                .pick_file();
            let _ = tx.send(p);
        });
        ctx.request_repaint();
    }

    fn choose_output(&mut self, ctx: &egui::Context) {
        let fmt = CONTAINERS[self.format_idx];
        let out_ext = effective_container(fmt, std::path::Path::new(&self.source_path));
        let default_out = self.resolved_output(self.source_path.as_str(), fmt, &self.output_path);
        let pbuf = PathBuf::from(&default_out);
        let dir = pbuf.parent().map_or(PathBuf::from("."), |d| d.to_path_buf());
        let fname = pbuf.file_name().and_then(|f| f.to_str()).map(|s| s.to_string()).unwrap_or_default();
        let (tx, rx) = std::sync::mpsc::channel::<Option<PathBuf>>();
        self.output_dialog = Some(rx);
        std::thread::spawn(move || {
            let p = FileDialog::new()
                .set_title("Choose output file")
                .set_can_create_directories(true)
                .add_filter(format!("{} files", out_ext), &[out_ext])
                .set_directory(&dir)
                .set_file_name(fname)
                .save_file();
            let _ = tx.send(p);
        });
        ctx.request_repaint();
    }

    /// Open the folder picker for the batch output directory on a background thread; the selection
    /// arrives via mpsc and is handled in ui() the same way as source/output dialogs.
    fn choose_batch_dir(&mut self, ctx: &egui::Context) {
        let dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let (tx, rx) = std::sync::mpsc::channel::<Option<PathBuf>>();
        self.batch_dir_dialog = Some(rx);
        std::thread::spawn(move || {
            let p = FileDialog::new()
                .set_title("Choose batch output directory")
                .set_can_create_directories(true)
                .set_directory(&dir)
                .pick_folder();
            let _ = tx.send(p);
        });
        ctx.request_repaint();
    }

    fn draw_console(&mut self, s: &mut Ui) {
        // Read log entries without blocking: fall back to the last cached snapshot when the worker
        // thread briefly holds the log mutex so the UI stays responsive at 100% CPU.
        let entries = match self.shared_log.try_lock() {
            Ok(guard) => { self.log_snapshot = guard.entries.clone(); self.log_snapshot.clone() }
            Err(_) => self.log_snapshot.clone(),
        };
        let dirty = crate::ffmpeg::drain_dirty(&self.shared_log);
        if self.busy.load(Ordering::Relaxed) || dirty { s.ctx().request_repaint_after(std::time::Duration::from_millis(100)); }
        // Console toolbar: copy all entries / clear log on the left, theme toggle on the right.
        // "Hide cmds" filters raw command lines (ffmpeg and the VMAF CLI) out of both the view and the copy buffer.
        let copy_text = entries.iter()
            .filter(|e| (!self.hide_ffmpeg_cmds || !crate::ffmpeg::is_ffmpeg_command_line(&e.msg)) && (!self.hide_proc_lines || !crate::ffmpeg::is_proc_line(&e.msg)))
            .map(|e| {
                if self.log_timestamps {
                    format!("{} {}", crate::ffmpeg::fmt_log_ts(e.ts_ms), e.msg)
                } else {
                    e.msg.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        s.horizontal(|h| {
            if h.button("Copy").clicked() { h.ctx().copy_text(copy_text.clone()); }
            if h.button("Clear").clicked() { crate::ffmpeg::clear_log(&self.shared_log); h.ctx().request_repaint(); }
            h.checkbox(&mut self.save_log, "Save log")
                .on_hover_text("Stream the full job log to <output>.log next to the output file.");
            h.checkbox(&mut self.hide_ffmpeg_cmds, "Hide cmds")
                .on_hover_text("Filter raw ffmpeg/ffprobe and VMAF CLI command lines off the console view.");
            h.checkbox(&mut self.hide_proc_lines, "Hide procs")
                .on_hover_text("Also filter the [PROC] pid=... process-lifecycle lines (start/done/killed) off the console view and the copy buffer.");
            h.checkbox(&mut self.log_timestamps, "Timestamps")
                .on_hover_text("Prefix every console line with its local wall-clock time, to measure how long operations take.");
            let mode_label = match self.theme_mode {
                ThemeMode::Auto => if self.theme_dark { "Auto (Dark)" } else { "Auto (Light)" },
                ThemeMode::Dark => "Dark",
                ThemeMode::Light => "Light",
            };
            // Right-anchor the theme toggle: with_layout fills the remaining width, so the
            // button stays flush with the right margin for any label width.
            h.with_layout(egui::Layout::right_to_left(egui::Align::Center), |tr| {
                tr.add_space(4.0);
                if tr.button(mode_label)
                    .on_hover_text("Cycles the theme: Auto (follows OS) -> Dark -> Light -> Auto.")
                    .clicked()
                {
                    self.theme_mode = match self.theme_mode {
                        ThemeMode::Auto => ThemeMode::Dark,
                        ThemeMode::Dark => ThemeMode::Light,
                        ThemeMode::Light => ThemeMode::Auto,
                    };
                    tr.ctx().request_repaint();
                }
            });
        });
        // Wrap the console in a subtle card so it reads as a distinct panel. In Light theme this
        // is a lighter surface + 1px border; in Dark theme a darker charcoal fill + subtle border.
        // Log colors are content-based and high-contrast in Light mode (level-based in Dark).
        egui::Frame::canvas(s.style())
            .inner_margin(egui::Margin::same(8))
            .show(s, |c| {
                egui::ScrollArea::vertical()
                    .auto_shrink(egui::Vec2b::FALSE)
                    .stick_to_bottom(true)
                    .show(c, |inner| {
                        for e in entries.into_iter().filter(|e| (!self.hide_ffmpeg_cmds || !crate::ffmpeg::is_ffmpeg_command_line(&e.msg)) && (!self.hide_proc_lines || !crate::ffmpeg::is_proc_line(&e.msg))) {
                            let color = log_line_color(&e.msg, e.level, self.theme_dark);
                            let text = if self.log_timestamps {
                                format!("{} {}", crate::ffmpeg::fmt_log_ts(e.ts_ms), e.msg)
                            } else {
                                e.msg.clone()
                            };
                            inner.label(RichText::new(text).monospace().color(color));
                        }
                    });
            });
    }
}

/// Encode every pending queue item sequentially with the given settings. Runs on a background
/// thread and writes each item's outcome back into the shared queue. The last successful result
/// is pushed to the result store so the UI can show total time and savings summary.
fn run_queue_worker(
    queue: Arc<Mutex<Vec<QueueItem>>>,
    log: CmdLog,
    progress: Arc<Mutex<LiveProgress>>,
    store: Arc<Mutex<Option<EngineResult>>>,
    busy: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    reg: crate::ffmpeg::ProcessRegistry,
    encoder_name: String,
    target_quality: f64,
    // True when the global target was set explicitly (see ChunkEncoderApp::target_custom).
    target_custom: bool,
    min_bitrate_fraction: f64,
    grain_mode: crate::chunk_encode::FilmGrainMode,
    grain_level: usize,
    ten_bit: bool,
    backend: quality::MetricBackend,
    metric_idx: usize,
    workers: usize,
    preset_idx: usize,
    total_files: usize,
    skip_existing: bool,
    save_log: bool,
    seek_lookback_s: f64,
    stop_after_current: Arc<AtomicBool>,
    audio_codec_idx: usize,
    stereo_3d: stereo3d::Stereo3dSetting,
    bd_playlist: Option<u32>,
    fmt_idx: usize,
    add_suffix: bool,
    batch_dir: Option<PathBuf>,
    track_filter: tracks::TrackFilter,
    remembered_langs: (Vec<String>, Vec<String>),
) {
    let run_start = std::time::Instant::now();
    let mut agg_ok: usize = 0;
    let mut agg_fail: usize = 0;
    let mut agg_in: u64 = 0;
    let mut agg_out: u64 = 0;
    loop {
        // Pick the next pending item (FIFO order), if any.
        let idx = {
            let q = queue.lock().unwrap();
            q.iter().position(|it| matches!(it.status, QueueStatus::Pending))
        };
        let Some(idx) = idx else { break };
        let (input, output, item_target, item_custom, item_grain, item_ten_bit, item_preset, item_audio, item_stereo, item_tracks, item_bd) = {
            let mut q = queue.lock().unwrap();
            // Folder-master stream selection for the encode-time inheritance fallback below.
            let (my_path, my_parent) = match q.get(idx) {
                Some(it) => (it.input_path.clone(), it.input_path.parent().map(|p| p.to_path_buf())),
                None => continue,
            };
            let master_sel: Option<(PathBuf, tracks::TrackSelection)> = q
                .iter()
                .find(|m| {
                    m.input_path != my_path
                        && m.folder_sync
                        && m.track_selection.is_some()
                        && my_parent
                            .as_ref()
                            .is_some_and(|p| m.input_path.parent() == Some(p.as_path()))
                })
                .map(|m| (m.input_path.clone(), m.track_selection.clone().unwrap()));
            let it = match q.get_mut(idx) {
                Some(it) => it,
                None => continue,
            };
            // Report the current file so the progress bar can show [File X/Y] in multi-file queues.
            {
                let mut p = progress.lock().unwrap();
                p.current_file = idx + 1;
                p.total_files = total_files;
            }
            // Auto-skip items whose output already exists and is non-trivial (> 10 KB).
            if skip_existing && output_exists_nontrivial(&it.output_path) {
                it.status = QueueStatus::Done("Skipped (already exists)".to_string());
                save_queue_state(&q);
                {
                    let mut p = progress.lock().unwrap();
                    p.queue_file_completed();
                }
                continue;
            }
            it.status = QueueStatus::Running;
            // Resolve every per-file override against the global settings BEFORE launching, so
            // the workflow receives this item's effective configuration (same pattern as the
            // per-item target VMAF override).
            let item_target = effective_target(it, target_quality as f32);
            let item_custom = it.target_override.is_some() || target_custom;
            let item_grain = effective_grain(it, &grain_mode, grain_level);
            let item_ten_bit = effective_ten_bit(it, ten_bit);
            let item_preset = effective_preset(it, preset_idx);
            let item_audio = audio_codec_args(effective_audio_idx(it, audio_codec_idx));
            let item_stereo = effective_stereo3d(it, stereo_3d);
            let mut item_tracks = it.track_selection.clone();
            if item_tracks.is_none() {
                // Inherit the folder master's stream selection when the background
                // "Apply to folder" sync never reached this item (Start pressed before it
                // finished, or the item added after the selection was made). The fingerprint
                // check keeps the indices meaningful on different track layouts.
                if let Some((mpath, msel)) = &master_sel {
                    let pi = tracks::probe_item(&it.input_path, &log, None, None);
                    let mi = tracks::probe_item(mpath, &log, None, None);
                    if tracks::fingerprint(&pi) == tracks::fingerprint(&mi) {
                        crate::ffmpeg::log_push(
                            &log,
                            format!(
                                "[QUEUE] inherited folder-master stream selection for {}",
                                it.input_path.file_name().map(|f| f.to_string_lossy()).unwrap_or_default()
                            ),
                        );
                        item_tracks = Some(msel.clone());
                    }
                }
                // Last resort: the remembered selection re-derived by language, so episodes
                // with a different track layout still get the intended tracks at encode time.
                if item_tracks.is_none() && !(remembered_langs.0.is_empty() && remembered_langs.1.is_empty()) {
                    let pi = tracks::probe_item(&it.input_path, &log, None, None);
                    item_tracks = Some(tracks::selection_by_langs(&pi, &remembered_langs.0, &remembered_langs.1));
                    crate::ffmpeg::log_push(
                        &log,
                        format!(
                            "[QUEUE] remembered track selection (by language) applied to {}",
                            it.input_path.file_name().map(|f| f.to_string_lossy()).unwrap_or_default()
                        ),
                    );
                }
            }
            let item_bd = it.bd_playlist.or(bd_playlist);
            if it.format_override.is_some() {
                // Defensive re-derivation: the UI already recomputes output_path when the
                // override changes; honour it here too so a stale path can never leak.
                it.output_path = item_output_path(it, fmt_idx, add_suffix, &batch_dir);
            }
            let input = it.input_path.to_string_lossy().into_owned();
            let output = it.output_path.to_string_lossy().into_owned();
            save_queue_state(&q);
            (input, output, item_target, item_custom, item_grain, item_ten_bit, item_preset, item_audio, item_stereo, item_tracks, item_bd)
        };
        crate::chunk_encode::SAVE_JOB_LOG.store(save_log, Ordering::Relaxed);
        let res = engine::run_workflow(
            &input, &output, &encoder_name, item_target, item_custom, min_bitrate_fraction, item_grain, item_ten_bit, backend, metric_idx == 0,
            &log, Arc::clone(&progress), workers, item_preset, Some(&cancelled), Some(&reg), seek_lookback_s,
            item_audio.0, item_audio.1, item_stereo, item_bd, &track_filter, item_tracks.as_ref(),
        );
        // Persist this job's complete log next to its output file when the option is enabled.
        if save_log { crate::ffmpeg::save_job_log(&log, &output); }
        // Mark the item: cancel (if requested while in flight) wins over a failed result. A
        // mid-flight cancel returns the item to Pending so its partial chunk progress (kept in
        // the .av1_work_<stem> directory) carries over to the next Start Queue.
        let status = if cancelled.load(Ordering::Relaxed) && res.error.is_some() {
            QueueStatus::Pending
        } else if res.error.is_some() {
            QueueStatus::Failed(res.error.clone().unwrap_or_default())
        } else {
            let summary = match (std::fs::metadata(&res.input), std::fs::metadata(&res.output)) {
                (Ok(src), Ok(out)) => {
                    let src_mb = src.len() as f64 / (1024.0 * 1024.0);
                    let out_mb = out.len() as f64 / (1024.0 * 1024.0);
                    format!("{:.2}->{:.2} MB {}", src_mb, out_mb, quality_summary(res.quality.metric.as_str(), res.quality.mean, res.quality.percentile5))
                }
                _ => quality_summary(res.quality.metric.as_str(), res.quality.mean, res.quality.percentile5),
            };
            QueueStatus::Done(summary)
        };
        let is_done = matches!(status, QueueStatus::Done(_));
        if is_done {
            agg_ok += 1;
            // Blu-ray folders: the playlist's clip files stand in for the input size, exactly
            // like the per-item dry-run pre-flight; plain files use the probed source size.
            let in_bytes = match crate::bluray::detect_bluray_root(std::path::Path::new(&input)) {
                Some(root) => {
                    let pls = crate::bluray::list_playlists(&root);
                    crate::bluray::select_playlist(&pls, bd_playlist)
                        .map(|sel| crate::bluray::playlist_size_bytes(&root, sel))
                        .unwrap_or(res.input_size_bytes)
                }
                None => res.input_size_bytes,
            };
            agg_in += in_bytes;
            agg_out += res.output_size_bytes;
        } else if matches!(status, QueueStatus::Failed(_)) {
            agg_fail += 1;
        }
        let (quality_mean, quality_p5) = if is_done {
            (Some(res.quality.mean), Some(res.quality.percentile5))
        } else {
            (None, None)
        };
        // Cumulative wall-clock: every job close (Done, Failed or mid-flight cancel) adds its
        // session time to the item, so stops for version updates never lose time from the record.
        let prev_cum = { queue.lock().unwrap()[idx].cum_secs };
        {
            let mut q = queue.lock().unwrap();
            if let Some(it) = q.get_mut(idx) {
                it.status = status;
                it.quality_mean = quality_mean;
                it.quality_p5 = quality_p5;
                it.cum_secs = prev_cum + res.elapsed_seconds;
            }
            // Failed items sink to the bottom of the queue: once the run settles they form a
            // visible "problem list" instead of sitting among the finished items.
            if matches!(q[idx].status, QueueStatus::Failed(_)) {
                let item = q.remove(idx);
                q.push(item);
            }
            save_queue_state(&q);
        }
        // The report's elapsed line carries the cumulative across-sessions total when the item
        // had previous sessions; a single-session report already equals the cumulative.
        if prev_cum > 0.0 && !res.report_path.as_os_str().is_empty() {
            if let Ok(txt) = std::fs::read_to_string(&res.report_path) {
                let line = format!("  Elapsed time: {}\n", crate::report::format_elapsed(prev_cum + res.elapsed_seconds));
                let mut out = String::with_capacity(txt.len() + 16);
                let mut done = false;
                for l in txt.lines() {
                    if !done && l.starts_with("  Elapsed time:") {
                        out.push_str(&line);
                        done = true;
                    } else {
                        out.push_str(l);
                        out.push('\n');
                    }
                }
                if done { let _ = std::fs::write(&res.report_path, out); }
            }
        }
        // This file has been processed: refresh the total-queue ETA for the remaining items.
        {
            let mut p = progress.lock().unwrap();
            p.queue_file_completed();
        }
        // Surface the most recent successful result so the UI can show total time + summary.
        if is_done {
            *store.lock().unwrap() = Some(res);
        }
        // If cancel was requested mid-run, leave every remaining Pending item untouched so the
        // next Start Queue resumes where this run left off (no further items are picked up).
        if cancelled.load(Ordering::Relaxed) { break; }
        // "Stop after current file" pauses the queue once the current item finishes.
        if stop_after_current.load(Ordering::Relaxed) { break; }
    }
    // Aggregate completion summary for a fully finished, non-cancelled run with at least one
    // success: green log line + the same text surfaced by the UI in final_summary.
    let remaining_pending = {
        let q = queue.lock().unwrap();
        q.iter().any(|it| matches!(it.status, QueueStatus::Pending))
    };
    if !cancelled.load(Ordering::Relaxed) && agg_ok > 0 && !remaining_pending {
        let summary = queue_done_summary(agg_ok, agg_ok + agg_fail, agg_in, agg_out, run_start.elapsed().as_secs_f64());
        crate::ffmpeg::log_success(&log, summary.clone());
        let mut p = progress.lock().unwrap();
        p.queue_summary = Some(summary);
    }
    {
        let mut p = progress.lock().unwrap();
        if cancelled.load(Ordering::Relaxed) { p.cancel(); } else { p.finish(); }
    }
    busy.store(false, Ordering::Relaxed);
}

/// Open a URL in the default browser (ShellExecute on Windows with a browser-path
/// fallback, xdg-open elsewhere).
fn open_url(url: &str) {
    #[cfg(windows)]
    {
        // ShellExecute honours the default-browser association. On machines where that
        // association points at a missing executable it fails (<= 32) and the shell shows
        // "Application not found", so fall back to well-known browser paths.
        unsafe extern "system" {
            fn ShellExecuteW(hwnd: *mut std::ffi::c_void, verb: *const u16, file: *const u16, params: *const u16, dir: *const u16, show: i32) -> i32;
        }
        let utf16: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        let ok = unsafe { ShellExecuteW(std::ptr::null_mut(), std::ptr::null(), utf16.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
        if ok > 32 {
            return;
        }
        for cand in [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files\Mozilla Firefox\firefox.exe",
        ] {
            if std::path::Path::new(cand).exists() {
                let _ = std::process::Command::new(cand).arg(url).status();
                return;
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).status();
    }
}

/// Numeric comparison of dotted versions: true when `latest` is newer than `current`.
/// A leading "v" is ignored; missing trailing parts count as 0.
fn version_is_newer(latest: &str, current: &str) -> bool {
    let parts = |v: &str| v.trim_start_matches(['v', 'V']).split('.').map(|p| p.trim().parse::<u64>().unwrap_or(0)).collect::<Vec<u64>>();
    let a = parts(latest);
    let b = parts(current);
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        if x != y { return x > y; }
    }
    false
}

/// One unauthenticated query of the GitHub releases API (5 s timeout). Returns the
/// tag_name of the latest release; None on any network/parse failure (silent by design).
fn fetch_latest_release_tag() -> Option<String> {
    let resp = ureq::get("https://api.github.com/repos/brainedroma/chunk-encoder/releases/latest")
        .set("User-Agent", "chunk-encoder")
        .set("Accept", "application/vnd.github+json")
        .timeout(std::time::Duration::from_secs(5))
        .call()
        .ok()?;
    let body: serde_json::Value = resp.into_json().ok()?;
    body.get("tag_name")?.as_str().map(|s| s.to_string())
}

/// Open a folder in the OS file manager (Explorer on Windows, xdg-open elsewhere).
fn open_folder(path: &str) {
    if path.is_empty() { return; }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(path).status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).status();
    }
}

/// Build the crash.log entry for a panic: epoch timestamp, payload, location and thread name.
fn crash_entry(msg: &str, loc: Option<&std::panic::Location<'_>>, thread: &str, ts_secs: u64) -> String {
    let loc_str = match loc {
        Some(l) => format!("{}:{}:{}", l.file(), l.line(), l.column()),
        None => "unknown".to_string(),
    };
    format!("[{}] PANIC: {}\n  location: {}\n  thread: {:?}\n", ts_secs, msg, loc_str, thread)
}

/// Register a panic hook that appends the panic payload, location and backtrace to `crash.log`
/// next to the executable, so panics are visible even with `windows_subsystem = "windows"`
/// (which hides the console window) — otherwise the app would close silently. The backtrace is
/// captured with `force_capture()` so it is present regardless of RUST_BACKTRACE.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let payload = info.payload();
        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            format!("{:?}", payload)
        };
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut entry = crash_entry(&msg, info.location(), std::thread::current().name().unwrap_or(""), ts);
        entry.push_str(&format!("  backtrace:\n{}\n\n", std::backtrace::Backtrace::force_capture()));
        if let Ok(exe) = std::env::current_exe() {
            let parent = exe.parent().unwrap_or(std::path::Path::new("."));
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(parent.join("crash.log"))
            {
                let _ = writeln!(f, "{}", entry);
            }
        }
        eprintln!("{}", entry);
    }));
}

/// Format the per-file quality summary shown on completed queue rows: `<metric>=<mean> p5=<p5>`.
fn quality_summary(metric_label: &str, mean: f64, p5: f64) -> String {
    format!("{}={:.2} p5={:.2}", metric_label, mean, p5)
}

// ---------------------------------------------------------------------------
// Headless CLI mode (no GUI) — see `--help` for the flag reference.
// ---------------------------------------------------------------------------

/// Options parsed from the command line.
struct CliOpts {
    help: bool,
    inputs: Vec<PathBuf>,
    output: Option<String>,
    resume: bool,
    dry_run: bool,
    format: Option<String>,
    encoder: Option<String>,
    preset: Option<String>,
    target: Option<f64>,
    metric: Option<String>,
    floor: Option<f64>,
    seek_lookback: Option<f64>,
    workers: Option<usize>,
    film_grain: Option<usize>,
    ten_bit: Option<bool>,
    no_av1_suffix: bool,
    no_skip_existing: bool,
    stereo_3d: Option<String>,
    bd_playlist: Option<String>,
    langs: Option<String>,
    no_chapters: bool,
    no_attachments: bool,
    audio: Option<String>,
}

fn parse_cli_args(args: &[String]) -> Result<CliOpts, String> {
    let mut opts = CliOpts {
        help: false,
        inputs: Vec::new(),
        output: None,
        resume: false,
        dry_run: false,
        format: None,
        encoder: None,
        preset: None,
        target: None,
        metric: None,
        floor: None,
        seek_lookback: None,
        workers: None,
        film_grain: None,
        ten_bit: None,
        no_av1_suffix: false,
        no_skip_existing: false,
        stereo_3d: None,
        bd_playlist: None,
        langs: None,
        no_chapters: false,
        no_attachments: false,
        audio: None,
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--cli" => {}
            "-h" | "--help" => { opts.help = true; }
            "-i" | "--input" => {
                i += 1;
                if i >= args.len() { return Err("missing value for -i/--input".into()); }
                opts.inputs.push(PathBuf::from(&args[i]));
            }
            "-o" | "--output" => {
                i += 1;
                if i >= args.len() { return Err("missing value for -o/--output".into()); }
                opts.output = Some(args[i].clone());
            }
            "--resume" => { opts.resume = true; }
            "--dry-run" => { opts.dry_run = true; }
            "--format" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --format".into()); }
                opts.format = Some(args[i].clone());
            }
            "--encoder" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --encoder".into()); }
                opts.encoder = Some(args[i].clone());
            }
            "--preset" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --preset".into()); }
                opts.preset = Some(args[i].clone());
            }
            "--target" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --target".into()); }
                match args[i].parse::<f64>() {
                    Ok(v) => opts.target = Some(v),
                    Err(_) => return Err(format!("invalid --target '{}': expected a number", args[i])),
                }
            }
            "--metric" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --metric".into()); }
                opts.metric = Some(args[i].clone());
            }
            "--floor" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --floor".into()); }
                match args[i].parse::<f64>() {
                    Ok(v) => opts.floor = Some(v),
                    Err(_) => return Err(format!("invalid --floor '{}': expected a number", args[i])),
                }
            }
            "--seek-lookback" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --seek-lookback".into()); }
                match args[i].parse::<f64>() {
                    Ok(v) => opts.seek_lookback = Some(v),
                    Err(_) => return Err(format!("invalid --seek-lookback '{}': expected a number", args[i])),
                }
            }
            "--workers" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --workers".into()); }
                let w = match args[i].to_ascii_lowercase().as_str() {
                    "auto" | "none" => 0,
                    other => match other.parse::<usize>() {
                        Ok(v) => v,
                        Err(_) => return Err(format!("invalid --workers '{}': expected an integer or 'auto'", args[i])),
                    },
                };
                opts.workers = Some(normalize_workers(w));
            }
            "--film-grain" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --film-grain".into()); }
                match args[i].parse::<usize>() {
                    Ok(v) => opts.film_grain = Some(v),
                    Err(_) => return Err(format!("invalid --film-grain '{}': expected an integer", args[i])),
                }
            }
            "--stereo-3d" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --stereo-3d".into()); }
                opts.stereo_3d = Some(args[i].clone());
            }
            "--bd-playlist" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --bd-playlist".into()); }
                opts.bd_playlist = Some(args[i].clone());
            }
            "--langs" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --langs".into()); }
                opts.langs = Some(args[i].clone());
            }
            "--no-chapters" => { opts.no_chapters = true; }
            "--no-attachments" => { opts.no_attachments = true; }
            "--audio" => {
                i += 1;
                if i >= args.len() { return Err("missing value for --audio".into()); }
                opts.audio = Some(args[i].clone());
            }
            "--8bit" => { opts.ten_bit = Some(false); }
            "--10bit" => { opts.ten_bit = Some(true); }
            "--no-av1-suffix" => { opts.no_av1_suffix = true; }
            "--no-skip-existing" => { opts.no_skip_existing = true; }
            other if !other.starts_with('-') => opts.inputs.push(PathBuf::from(other)),
            other => return Err(format!("unknown flag '{}': try --help", other)),
        }
        i += 1;
    }
    Ok(opts)
}

/// Parse a `--preset` argument into a tier index. Accepts numeric 0..=7 (clamped),
/// tier labels case-insensitively (e.g. "Very Fast"), plus the "balanced_plus" alias
/// for the "Balanced+" tier. Returns None for unknown values.
fn parse_preset_arg(p: &str) -> Option<usize> {
    let lower = p.to_ascii_lowercase();
    if lower == "balanced_plus" {
        return Some(3);
    }
    if let Some(idx) = crate::config::PRESET_LABELS.iter().position(|&l| l.to_ascii_lowercase() == lower.as_str()) {
        return Some(idx);
    }
    p.parse::<usize>().ok().map(|n| n.min(7))
}

fn print_usage() {
    println!(r#"ChunkEncoder — headless CLI mode (no GUI)

Usage: chunk-encoder [options] [inputs...]

Options:
  --cli                    Run headless CLI mode (no GUI)
  -i, --input <PATH>       Video file, Blu-ray folder (BDMV) or directory (scanned
                            recursively); repeatable
                           (positional arguments are also treated as inputs)
  -o, --output <PATH>      Single output file (for one input), or the batch output
                           directory when the input is a directory or multiple files
  --resume                 Continue the persisted queue (queue_state.json next to the executable)
  --dry-run                Probe, detect and plan without encoding: prints a per-file summary
                           (output path, encoder/preset, VMAF, external tracks, disk pre-flight)
                           and exits 0
  --format <original|mp4|mkv|webm|m4v>  Output container (default: original = keep source extension)
  --encoder <libsvtav1|libaom-av1|av1_nvenc|av1_qsv>   Encoder (default: from settings.json)
   --preset <0..7|Slow|Quality|Balanced|Balanced+|Medium|Fast|Very Fast|Ultra Fast>  Encoder speed tier (default: Balanced+ = 3)
  --target <FLOAT>         Target quality, 70.0-99.0 (default: from settings.json)
  --metric <auto|vmaf|xpsnr|ssim>  Quality metric (default: from settings.json)
   --floor <PCT>            Minimum bitrate floor percent (enables floor; default: from settings.json)
   --seek-lookback <S>      Seconds to look back before a chunk's start when extracting references (default: 10)
   --workers <auto|N>       Parallel workers: auto = resolution-aware default, or a fixed 1-8 (default: from settings.json)
   --film-grain <N>         Use a fixed film-grain level of N (0 disables, range 1..=35)
   --10bit / --8bit         Force 10-bit (yuv420p10le) or 8-bit (yuv420p) encoding
    --stereo-3d <auto|off|sbs|tab>   3D stereoscopy: auto-detect or force SBS/TAB packing
                           (propagates stereo_mode metadata + SAR/DAR to the output)
    --bd-playlist <N|auto> Blu-ray folder playlist to encode (e.g. 888); auto = the
                            richest playlist (main movie), the default
    --langs <CODES>         Comma-separated language codes to keep (e.g. ita,eng,und);
                            overrides the session Tracks filter for this CLI run
    --audio <copy|opus128|opus96|0..2>  Audio codec: keep the source track or re-encode
                           to Opus at 128k/96k (default: from settings.json)
    --no-chapters           Do not copy chapters into the output
    --no-attachments        Do not copy embedded attachments (fonts, cover art) into the output
   --no-av1-suffix          Do not append the .av1 suffix to auto-generated output names
  --no-skip-existing       Re-encode even if the output file already exists
  -h, --help               Show this help and exit

Options not specified here inherit defaults from settings.json next to the executable.
Log lines and chunk progress are streamed to stdout in real time. Ctrl+C cancels the
queue (killing active ffmpeg children; the queue stays persisted for --resume).
Exit codes: 0 = all successful, 1 = error or cancellation.

Examples:
  chunk-encoder --cli -i video.mp4 -o out.mp4
  chunk-encoder --cli -i ./videos -o ./encoded --encoder libsvtav1 --preset fast --target 90
  chunk-encoder --cli --resume --no-skip-existing
"#);
}

/// Shared state used by the headless CLI Ctrl+C handler.
struct CliCtrlCState {
    cancelled: Arc<AtomicBool>,
    registry: Option<crate::ffmpeg::ProcessRegistry>,
}

static CLI_CTRL_C_STATE: OnceLock<Arc<Mutex<CliCtrlCState>>> = OnceLock::new();

#[cfg(unix)]
unsafe extern "C" fn cli_signal_handler() {
    if let Some(state) = CLI_CTRL_C_STATE.get() {
        let guard = state.lock().unwrap();
        guard.cancelled.store(true, Ordering::Relaxed);
        if let Some(reg) = &guard.registry {
            crate::ffmpeg::kill_active(reg);
        }
    }
}

#[cfg(windows)]
unsafe extern "C" fn cli_ctrl_c_handler(_ctrl_type: u32, _dw_handle: u32) {
    if let Some(state) = CLI_CTRL_C_STATE.get() {
        let guard = state.lock().unwrap();
        guard.cancelled.store(true, Ordering::Relaxed);
        if let Some(reg) = &guard.registry {
            crate::ffmpeg::kill_active(reg);
        }
    }
}

/// Install a Ctrl+C (SIGINT / console ctrl-C) handler that sets the cancel flag and
/// kills every tracked ffmpeg child process.
fn install_cli_ctrl_c(cancelled: &Arc<AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>) {
    let state = Arc::new(Mutex::new(CliCtrlCState { cancelled: Arc::clone(cancelled), registry: registry.cloned() }));
    CLI_CTRL_C_STATE.get_or_init(|| state.clone());
    #[cfg(unix)]
    unsafe {
        unsafe extern "C" {
            fn signal(signum: i32, handler: Option<unsafe extern "C" fn()>) -> Option<unsafe extern "C" fn()>;
        }
        let _ = signal(2, Some(cli_signal_handler)); // SIGINT
    }
    #[cfg(windows)]
    unsafe {
        unsafe extern "C" {
            fn SetConsoleCtrlHandler(handler: Option<unsafe extern "C" fn(u32, u32)>, inherit: i32) -> i32;
        }
        let _ = SetConsoleCtrlHandler(Some(cli_ctrl_c_handler), 0);
    }
}

fn fmt_secs(s: f64) -> String {
    let m = (s / 60.0).floor() as u64;
    let r = s - (m as f64) * 60.0;
    if m == 0 { format!("{:.1}s", r) } else { format!("{}m{:.0}s", m, r) }
}

/// Runs headless CLI mode and returns the process exit code.
/// Build the human-readable `--dry-run` plan for one input file: source probing, 3D SBS/TAB
/// and MVC detection, external .srt/audio discovery, encoder availability and the disk
/// pre-flight — everything the real job would inspect, minus the encoding itself.
/// One-line description of the session track filter (dry-run summary; unit-tested).
fn track_filter_summary(f: &tracks::TrackFilter) -> String {
    if f.keep_all {
        format!("keep all | chapters={} | attachments={}", f.chapters, f.attachments)
    } else {
        format!("langs=[{}] | chapters={} | attachments={}", f.langs.join(", "), f.chapters, f.attachments)
    }
}

/// Aggregate completion line of a finished queue run (worker log + final_summary; unit-tested).
fn queue_done_summary(ok: usize, total: usize, in_bytes: u64, out_bytes: u64, elapsed_secs: f64) -> String {
    let pct = if in_bytes > 0 { out_bytes as f64 / in_bytes as f64 * 100.0 } else { 0.0 };
    format!(
        "[QUEUE DONE] {ok}/{total} succeeded | {ins} -> {outs} ({pct:.1}% of source) | Elapsed: {el}",
        ok = ok, total = total, ins = crate::disk::human_size(in_bytes), outs = crate::disk::human_size(out_bytes),
        pct = pct, el = fmt_duration(elapsed_secs),
    )
}

fn dry_run_plan(app: &ChunkEncoderApp, input: &std::path::Path, output: &std::path::Path) -> String {
    let log = &app.shared_log;
    let mut s = String::new();
    s.push_str(&format!("=== DRY RUN: {} ===\n", input.display()));
    // Blu-ray folder: detect the disc, enumerate its playlists and resolve the selection the
    // same way the engine will (explicit --bd-playlist, or auto = the richest candidate). The
    // bluray: URL replaces the folder path for every probe below.
    let bd_root = crate::bluray::detect_bluray_root(input);
    let (bd_playlists, bd_sel, probe_target) = match &bd_root {
        Some(root) => {
            let pls = crate::bluray::list_playlists(root);
            // Match the engine: auto-selection ranks by feature richness, so probe the long
            // candidates before selecting; an explicit --bd-playlist needs no probing.
            let pls = if app.bd_playlist_force.is_none() {
                crate::bluray::enrich_playlists(root, &pls, &app.shared_log, None, None)
            } else {
                pls
            };
            let sel = crate::bluray::select_playlist(&pls, app.bd_playlist_force).cloned();
            (pls, sel, crate::bluray::bd_input_url(root))
        }
        None => (Vec::new(), None, input.to_string_lossy().into_owned()),
    };
    if let Some(root) = &bd_root {
        s.push_str(&format!(
            "  BD folder:          {} ({})\n",
            root.display(),
            if crate::bluray::has_ssif(root) { "3D MVC — SSIF dependent view present" } else { "2D" }
        ));
        s.push_str(&format!(
            "  BD playlists:       {}\n",
            if bd_playlists.is_empty() {
                "(none found)".to_string()
            } else {
                bd_playlists.iter().map(|p| format!("{:05} ({})", p.number, crate::bluray::fmt_bd_duration(p.duration_secs))).collect::<Vec<_>>().join(", ")
            }
        ));
        s.push_str(&format!(
            "  BD playlist:        {}\n",
            match &bd_sel {
                Some(p) => format!(
                    "{:05} ({}) — {}",
                    p.number,
                    crate::bluray::fmt_bd_duration(p.duration_secs),
                    if app.bd_playlist_force.is_some() { "explicit (--bd-playlist)" } else { "auto (richest)" }
                ),
                None => "(no playlists found)".to_string(),
            }
        ));
        // The internal audio/subtitle streams the Tracks menu would offer; languages are
        // resolved from the CLIPINF STN tables because the bluray: probe reports none.
        if let Some(p) = &bd_sel {
            let tracks = crate::bluray::probe_bd_playlist_streams(root, p, log, None, None);
            let list = |kind: crate::tracks::TrackKind| -> String {
                tracks
                    .iter()
                    .filter(|t| t.kind == kind)
                    .map(|t| format!("{}:{}", t.codec, t.language))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            s.push_str(&format!("  BD audio:           {}\n", list(crate::tracks::TrackKind::Audio)));
            s.push_str(&format!("  BD subs:            {}\n", list(crate::tracks::TrackKind::Subtitle)));
        }
    }
    // Resolved output and the settings this job would run with.
    let enc = crate::config::encoders()[app.encoder_idx];
    let enc_ok = app.available_encoders.iter().any(|a| a == enc.name);
    s.push_str(&format!("  Output:             {}\n", output.display()));
    s.push_str(&format!("  Container:          {}\n", CONTAINERS[app.format_idx]));
    s.push_str(&format!(
        "  Encoder:          {}{}{}\n",
        enc.label,
        if enc_ok { String::new() } else { "  (NOT DETECTED)".to_string() },
        if enc_ok { String::new() } else { format!(" -> falls back to '{}'", crate::config::default_encoder(&app.available_encoders)) },
    ));
    s.push_str(&format!("  Preset:             {}\n", crate::config::preset_label(app.preset_idx)));
    s.push_str(&format!("  Target VMAF:        {:.0}\n", app.target_quality));
    let (ac, ab) = audio_codec_args(app.audio_codec_idx);
    s.push_str(&format!(
        "  Audio:              {}\n",
        if ac == "copy" { "Copy".to_string() } else { format!("Opus {}k", ab / 1000) }
    ));
    // Source probe (the bluray: URL for a BD folder).
    match crate::ffmpeg::probe_stream_info(&probe_target, log, None, None) {
        Some(info) => {
            // The bluray: protocol stream reports an unreliable duration (the demuxer only
            // sees the opening packets); for BD sources use the MPLS playlist duration.
            let dur = match &bd_sel { Some(p) => p.duration_secs, None => info.duration };
            s.push_str(&format!(
                "  Source:             {}x{} {:.3}fps {} {:.1}s\n",
                info.width, info.height,
                info.fps_num as f64 / (info.fps_den as f64).max(1.0),
                info.codec, dur
            ));
            let fps = if info.fps_den > 0 { info.fps_num as f64 / info.fps_den as f64 } else { 0.0 };
            let advice = crate::chunk_encode::analyze_source_compression(info.width, info.height, fps, info.avg_bitrate_bps, &info.codec, app.target_quality as f64);
            if let Some(w) = &advice.warning {
                s.push_str(&format!("  Advice:             {}\n", w));
            }
        }
        None => s.push_str("  Source:             (probe failed — not a readable video?)\n"),
    }
    // 3D SBS/TAB + MVC detection (same probes the real job runs).
    let stereo = stereo3d::probe_stereo3d(&probe_target, log, None, None, stereo3d_setting_of(app.stereo_3d_idx));
    s.push_str(&format!(
        "  3D:                 {}\n",
        if stereo.layout == stereo3d::StereoLayout::None { "2D".to_string() } else { stereo.label() }
    ));
    let mvc = crate::mvc::probe_mvc(&probe_target, log, None, None);
    s.push_str(&format!(
        "  MVC:                {}\n",
        if mvc.is_mvc { format!("H.264 MVC ({})", mvc.evidence) } else { "no".to_string() }
    ));
    // External subtitles + audio that the final remux would mux (BD folders search inside the
    // root folder and beside it, matched against the root's name).
    let (subs, auds) = match &bd_root {
        Some(root) => crate::bluray::discover_bd_extras(root),
        None => (
            crate::subtitles::discover_external_subtitles(input),
            crate::external_audio::discover_external_audio(input),
        ),
    };
    s.push_str(&format!(
        "  External subtitles: {}\n",
        if subs.is_empty() { "none".to_string() } else { subs.iter().map(|x| format!("{} ({})", x.title, x.language)).collect::<Vec<_>>().join(", ") }
    ));
    s.push_str(&format!(
        "  External audio:     {}\n",
        if auds.is_empty() { "none".to_string() } else { auds.iter().map(audio_preview_label).collect::<Vec<_>>().join(", ") }
    ));
    s.push_str(&format!("  Track filter:       {}\n", track_filter_summary(&app.track_filter)));
    // Disk pre-flight (same estimate the engine applies before starting). For BD folders the
    // playlist's clip files stand in for the input size (the folder itself has no size).
    let input_size = match (&bd_root, &bd_sel) {
        (Some(root), Some(sel)) => crate::bluray::playlist_size_bytes(root, sel),
        _ => std::fs::metadata(input).map(|m| m.len()).unwrap_or(0),
    };
    match crate::disk::space_info(output) {
        Some((free, total)) => {
            let needed = crate::disk::estimate_needed(input_size);
            let verdict = if crate::disk::low_space(free, total) {
                "LOW — the job would pause/fail mid-run"
            } else if free < needed {
                "INSUFFICIENT for the pre-flight estimate"
            } else {
                "OK"
            };
            s.push_str(&format!(
                "  Disk:               {} free of {} — need ~{} — {}\n",
                crate::disk::human_size(free), crate::disk::human_size(total), crate::disk::human_size(needed), verdict
            ));
        }
        None => s.push_str("  Disk:               (unknown)\n"),
    }
    s
}

fn run_cli(args: &[String]) -> i32 {
    let opts = match parse_cli_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("[ERROR] {}", e);
            return 1;
        }
    };
    if opts.help {
        print_usage();
        return 0;
    }

    // Build the app: loads settings.json + queue_state.json next to the executable.
    let ctx = eframe::CreationContext::_new_kittest(egui::Context::default());
    let mut app = ChunkEncoderApp::new(&ctx);
    // The startup encoder/metric probes run on a background thread: wait for them here so
    // their [ENCODERS] / "Detected quality metric" lines are in the store before we print,
    // and so the availability detection is ready before any CLI override is validated.
    app.wait_startup_probes();

    // Print startup log entries (e.g. missing ffmpeg/ffprobe).
    for e in crate::ffmpeg::take_entries(&app.shared_log) {
        println!("{}", if app.log_timestamps { format!("{} {}", crate::ffmpeg::fmt_log_ts(e.ts_ms), e.msg) } else { e.msg.clone() });
    }

    // Apply CLI overrides on top of the settings.json defaults.
    if let Some(f) = &opts.format {
        match CONTAINERS.iter().position(|&c| c.eq_ignore_ascii_case(f)) {
            Some(idx) => { app.format_idx = idx; app.output_is_auto = false; }
            None => { eprintln!("[ERROR] unknown format '{}': expected original/mp4/mkv/webm/m4v", f); return 1; }
        }
    }
    if let Some(e) = &opts.encoder {
        match crate::config::encoders().iter().position(|enc| enc.name == *e) {
            Some(idx) => app.encoder_idx = idx,
            None => {
                let list: Vec<String> = crate::config::encoders().iter().map(|enc| enc.name.to_string()).collect();
                eprintln!("[ERROR] unknown encoder '{}': expected one of {}", e, list.join(", "));
                return 1;
            }
        }
    }
    if let Some(p) = &opts.preset {
        match parse_preset_arg(p) {
            Some(idx) => app.preset_idx = idx,
            None => {
                eprintln!("[ERROR] invalid preset '{}': expected 0-7 or one of {}", p, crate::config::PRESET_LABELS.join(" / "));
                return 1;
            }
        }
    }
    if let Some(t) = opts.target {
        app.target_quality = (t as f32).clamp(0.0, 200.0);
        app.target_custom = true;
    }
    if let Some(m) = &opts.metric {
        match m.to_ascii_lowercase().as_str() {
            "auto" => app.metric_idx = 0,
            "vmaf" => app.metric_idx = 1,
            "xpsnr" => app.metric_idx = 2,
            "ssim" => app.metric_idx = 3,
            _ => { eprintln!("[ERROR] unknown metric '{}': expected auto/vmaf/xpsnr/ssim", m); return 1; }
        }
        // The startup "Detected quality metric" line predates CLI overrides:
        // state the effective selection so the console never looks like VMAF
        // when XPSNR (or anything else) was requested.
        println!("Metric selection: {}", METRIC_LABELS[app.metric_idx]);
    }
    if let Some(f) = opts.floor {
        app.floor_enabled = true;
        app.floor_pct = (f as f32).clamp(10.0, 100.0);
    }
    if let Some(a) = &opts.audio {
        let idx = match a.to_ascii_lowercase().as_str() {
            "copy" | "0" => 0,
            "opus128" | "opus-128" | "opus128k" | "1" => 1,
            "opus96" | "opus-96" | "opus96k" | "2" => 2,
            other => match other.parse::<usize>() {
                Ok(n) if n < AUDIO_CODEC_OPTIONS.len() => n,
                _ => { eprintln!("[ERROR] invalid --audio '{}': expected copy/opus128/opus96 or 0-2", other); return 1; }
            },
        };
        app.audio_codec_idx = idx;
    }
    if let Some(v) = opts.seek_lookback {
        app.seek_lookback_s = v.max(1.0).min(60.0);
    }
    if let Some(w) = opts.workers {
        app.workers = w;
    }
    if let Some(g) = opts.film_grain {
        app.film_grain_level = g.clamp(1, 35);
        app.film_grain_mode = if g > 0 { FilmGrainMode::Fixed(app.film_grain_level as u32) } else { FilmGrainMode::Off };
    }
    if let Some(t) = opts.ten_bit {
        app.ten_bit = t;
    }
    if opts.no_av1_suffix { app.add_av1_suffix = false; }
    if opts.no_skip_existing { app.skip_existing = false; }
    if let Some(s) = &opts.stereo_3d {
        match stereo3d::parse_stereo3d_arg(s) {
            Some(m) => app.stereo_3d_idx = match m {
                stereo3d::Stereo3dSetting::Auto => 0,
                stereo3d::Stereo3dSetting::Off => 1,
                stereo3d::Stereo3dSetting::Sbs => 2,
                stereo3d::Stereo3dSetting::Tab => 3,
            },
            None => { eprintln!("[ERROR] invalid --stereo-3d '{}': expected auto/off/sbs/tab", s); return 1; }
        }
    }
    if let Some(bp) = &opts.bd_playlist {
        match bp.to_ascii_lowercase().as_str() {
            "auto" | "longest" => app.bd_playlist_force = None,
            other => match other.parse::<u32>() {
                Ok(n) => app.bd_playlist_force = Some(n),
                Err(_) => { eprintln!("[ERROR] invalid --bd-playlist '{}': expected a playlist number (e.g. 888) or 'auto'", bp); return 1; }
            },
        }
    }
    if let Some(l) = &opts.langs {
        let langs: Vec<String> = l.split(',').map(|t| tracks::norm_lang(t.trim())).filter(|t| !t.is_empty()).collect();
        if langs.is_empty() {
            eprintln!("[ERROR] invalid --langs '{}': expected a comma-separated list of language codes (e.g. ita,eng)", l);
            return 1;
        }
        app.track_filter.keep_all = false;
        app.track_filter.langs = langs;
    }
    if opts.no_chapters { app.track_filter.chapters = false; }
    if opts.no_attachments { app.track_filter.attachments = false; }

    // Expand inputs: directories are scanned recursively, files are deduplicated by path.
    let expanded = expand_drop_paths(&opts.inputs);
    for (p, _) in &expanded {
        if !p.exists() { eprintln!("[ERROR] input not found: {}", p.display()); return 1; }
    }
    if expanded.is_empty() {
        println!("[ERROR] no video files to encode (use -i/--input or pass file/directory arguments)");
        return 1;
    }
    // --dry-run: probe, detect and plan everything (output path, encoder/preset, VMAF,
    // external tracks, disk pre-flight) without encoding, then exit 0.
    if opts.dry_run {
        for (p, rel) in &expanded {
            let out = queued_output_path(p, rel, CONTAINERS[app.format_idx], app.add_av1_suffix, &app.batch_output_dir);
            println!("{}", dry_run_plan(&app, p, &out));
        }
        return 0;
    }
    // Without --resume: start with a fresh queue, ignoring the persisted one.
    if !opts.resume {
        *app.queue.lock().unwrap() = Vec::new();
        app.persist_queue();
    }
    if expanded.len() == 1 && opts.output.is_some() {
        // Single file + explicit output → encode to exactly that path.
        let (input, _) = &expanded[0];
        let output = PathBuf::from(opts.output.as_ref().unwrap());
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        app.queue.lock().unwrap().push(QueueItem {
            input_path: input.clone(),
            output_path: output,
            rel_subpath: None,
            status: QueueStatus::Pending,
            quality_mean: None,
            quality_p5: None,
            target_override: None,
            ..Default::default()
        });
        app.persist_queue();
    } else {
        if let Some(out) = &opts.output {
            app.batch_output_dir = Some(PathBuf::from(out));
        }
        app.append_to_queue(&expanded.iter().map(|(p, r)| (p.clone(), r.clone())).collect::<Vec<_>>());
    }

    // Start the queue worker.
    if !app.start_queue() {
        println!("[INFO] no pending items in the queue; nothing to do");
        return 0;
    }
    let registry = app.cancel_registry.clone();
    install_cli_ctrl_c(&app.cancelled, registry.as_ref());

    // Polling loop: stream logs and progress to stdout until the worker finishes.
    let metric_label = if app.metric_idx == 0 {
        let si = app.source_info.as_ref();
        let fps = match si { Some(s) if s.fps_den > 0 => s.fps_num as f64 / s.fps_den as f64, _ => 0.0 };
        quality::auto_metric_for_source(si.map(|s| s.height).unwrap_or(0), fps).backend.to_string()
    } else {
        METRIC_LABELS[app.metric_idx].to_string()
    };
    let mut last_status = String::new();
    while app.busy.load(Ordering::Relaxed) {
        for e in crate::ffmpeg::take_entries(&app.shared_log) {
            println!("{}", if app.log_timestamps { format!("{} {}", crate::ffmpeg::fmt_log_ts(e.ts_ms), e.msg) } else { e.msg.clone() });
        }
        let p = app.progress.lock().unwrap();
        let pct = if p.total_chunks > 0 { p.completed as f64 * 100.0 / p.total_chunks as f64 } else { 0.0 };
        // Surface the sub-phase name (e.g. extraction) so users can tell they're not mid-encoding.
        let phase_prefix = if !p.current_phase.is_empty() && p.current_phase != "Encoding & checking scenes" {
            format!("[{}] ", p.current_phase)
        } else {
            String::new()
        };
        let status = if p.total_files > 1 {
            format!("{}[File {}/{}] {:.0}% — {}/{} chunks | Elapsed: {}", phase_prefix, p.current_file, p.total_files, pct, p.completed, p.total_chunks, fmt_secs(p.elapsed_secs()))
        } else {
            let score = p.last_score.map(|s| format!("{:.2}", s)).unwrap_or_else(|| "?".to_string());
            format!("{}{:.0}% — {}/{} chunks (Last {}: {} | Elapsed: {})", phase_prefix, pct, p.completed, p.total_chunks, metric_label, score, fmt_secs(p.elapsed_secs()))
        };
        drop(p);
        if let Some(ref reg) = registry
            && app.cancelled.load(Ordering::Relaxed) {
                crate::ffmpeg::kill_active(reg);
            }
        if last_status != status {
            println!("{}", status);
            last_status = status;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    for e in crate::ffmpeg::take_entries(&app.shared_log) {
        println!("{}", if app.log_timestamps { format!("{} {}", crate::ffmpeg::fmt_log_ts(e.ts_ms), e.msg) } else { e.msg.clone() });
    }

    // Final summary + exit code.
    let q = app.queue.lock().unwrap();
    let done = q.iter().filter(|it| matches!(it.status, QueueStatus::Done(_))).count();
    let failed = q.iter().filter(|it| matches!(it.status, QueueStatus::Failed(_))).count();
    let cancelled_cnt = q.iter().filter(|it| matches!(it.status, QueueStatus::Cancelled)).count();
    drop(q);
    println!("[DONE] {} succeeded · {} failed · {} cancelled", done, failed, cancelled_cnt);
    if failed > 0 || cancelled_cnt > 0 { 1 } else { 0 }
}

fn is_cli_flag(a: &str) -> bool {
    matches!(
        a,
        "--cli" | "-h" | "--help" | "-i" | "--input" | "-o" | "--output" | "--resume" | "--dry-run"
            | "--format" | "--encoder" | "--preset" | "--target" | "--metric" | "--floor"
            | "--workers" | "--film-grain" | "--8bit" | "--10bit" | "--no-av1-suffix" | "--no-skip-existing"
            | "--seek-lookback" | "--stereo-3d" | "--bd-playlist"
            | "--langs" | "--no-chapters" | "--no-attachments"
    )
}

/// Load the embedded app icon (vendor/icon.ico) and return egui icon data for the
/// window title bar. Returns None if the bytes are missing or undecodable.
fn window_icon() -> Option<egui::IconData> {
    use image::{ImageFormat, ImageReader};
    let bytes: &[u8] = include_bytes!("../vendor/icon.ico");
    let img = ImageReader::with_format(std::io::Cursor::new(bytes), ImageFormat::Ico)
        .decode()
        .ok()?;
    let rgba = img.to_rgba8();
    Some(egui::IconData {
        rgba: rgba.as_raw().to_vec(),
        width: rgba.width(),
        height: rgba.height(),
    })
}

/// Short display version for the window title (e.g. Cargo "0.54.0" -> "v0.54"). The patch
/// component is dropped so the title and release assets stay consistent across increments.
fn display_version() -> String {
    let v = env!("CARGO_PKG_VERSION");
    format!("v{}", v.strip_suffix(".0").unwrap_or(v))
}

fn main() -> eframe::Result {
    install_panic_hook();
    // On WSLg, winit's Wayland backend can drop the compositor socket during rapid surface
    // resize events ("Io error: Broken pipe (os error 32)"), terminating the window. Route
    // through X11/XWayland instead, which handles resizing cleanly. Only override when the
    // user has not already pinned the Unix backend via WINIT_UNIX_BACKEND.
    #[cfg(target_os = "linux")]
    {
        let wsl = std::env::var_os("WSL_DISTRO_NAME").is_some()
            || std::fs::read_to_string("/proc/version")
                .ok()
                .map(|v| v.to_ascii_lowercase())
                .is_some_and(|v| v.contains("microsoft") || v.contains("wsl"));
        if wsl && std::env::var("WINIT_UNIX_BACKEND").is_err() {
            unsafe {
                std::env::set_var("WINIT_UNIX_BACKEND", "x11");
                std::env::remove_var("WAYLAND_DISPLAY");
            }
        }
    }
    let args: Vec<String> = std::env::args().collect();
    // Headless CLI mode: any known CLI flag bypasses GUI initialization and runs the
    // queue against the attached console (Windows).
    if args.iter().any(|a| is_cli_flag(a)) {
        #[cfg(windows)]
        unsafe {
            unsafe extern "C" {
                fn AttachConsole(dwProcessId: u32) -> i32;
            }
            // ATTACH_PARENT_PROCESS: attach to the console of the invoking shell.
            let _ = AttachConsole(0xFFFF_FFFF);
        }
        std::process::exit(run_cli(&args[1..]));
    }
    let mut native_options = eframe::NativeOptions::default();
    // CHUNKENCODER_SHOT_SIZE=WxH overrides the inner size for screenshot captures
    // (e.g. 1260x560 verifies the toolbar at the minimum window size).
    let (shot_w, shot_h) = std::env::var("CHUNKENCODER_SHOT_SIZE").ok()
        .and_then(|s| { let (w, h) = s.split_once('x')?; Some((w.parse().ok()?, h.parse().ok()?)) })
        .unwrap_or((1330.0, 620.0));
    native_options.viewport =
        native_options.viewport.with_inner_size([shot_w, shot_h]).with_min_inner_size([1260.0, 560.0]);
    if let Some(icon) = window_icon() {
        native_options.viewport = native_options.viewport.with_icon(icon);
    }
    // On Linux (including WSLg and virtualized GPUs) the wgpu backend can panic with
    // "The surface isn't supported by this adapter". Fall back to the OpenGL-based glow
    // renderer, which uses software rendering (llvmpipe) when needed.
    #[cfg(target_os = "linux")]
    {
        native_options.renderer = eframe::Renderer::Glow;
    }
    let app_title = format!("ChunkEncoder {}", display_version());
    let result = eframe::run_native(app_title.as_str(), native_options, Box::new(|cc| {
        let mut app = ChunkEncoderApp::new(cc);
        // Screenshot mode (CHUNKENCODER_SHOT) seeds a demo state before the first frame.
        app.apply_shot_mode();
        Ok(Box::new(app))
    }));
    // On Linux/WSLg, closing the window (or a compositor broken pipe during teardown) surfaces as a
    // winit event-loop error rather than a clean return. Treat it as normal shutdown instead of a
    // spurious failure so the app exits with status 0.
    #[cfg(target_os = "linux")]
    if let Err(ref e) = result {
        if matches!(e, eframe::Error::WinitEventLoop(_)) {
            return Ok(());
        }
    }
    result
}

#[cfg(test)]
mod tests {

    /// queue_state.json is a single file next to the exe: the tests that write it
    /// must not race with each other.
    static QUEUE_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn encoder_summary_lines_render_green_and_muted_gray() {
        // The single "[ENCODERS] Not available on this system" summary line is informational:
        // muted neutral gray in both themes, never the orange warning color.
        let miss_dark = super::log_line_color(
            "[ENCODERS] Not available on this system: NVENC, QSV",
            super::LogLevel::Info,
            true,
        );
        let miss_light = super::log_line_color(
            "[ENCODERS] Not available on this system: NVENC, QSV",
            super::LogLevel::Info,
            false,
        );
        assert_eq!(miss_dark, Color32::from_rgb(130, 140, 150));
        assert_eq!(miss_light, Color32::from_rgb(107, 114, 128));
        // The matching "Available" summary is logged at Info level by config::detect_available,
        // but renders in the green success color in both themes (explicit branch in log_line_color).
        for level in [super::LogLevel::Info, super::LogLevel::Success] {
            let ok_dark = super::log_line_color("[ENCODERS] Available: SVT-AV1 (libsvtav1)", level, true);
            let ok_light = super::log_line_color("[ENCODERS] Available: SVT-AV1 (libsvtav1)", level, false);
            assert_eq!(ok_dark, Color32::from_rgb(90, 220, 120));
            assert_eq!(ok_light, Color32::from_rgb(16, 135, 65));
        }
    }

    #[test]
    fn crash_entry_contains_payload_location_and_timestamp() {
        let entry = super::crash_entry("boom", None, "worker", 1_796_590_000);
        assert!(entry.contains("1796590000"), "timestamp missing: {}", entry);
        assert!(entry.contains("PANIC: boom"), "payload missing: {}", entry);
        assert!(entry.contains("location: unknown"), "location placeholder missing: {}", entry);
        assert!(entry.contains("thread: \"worker\""), "thread name missing: {}", entry);
    }

    #[test]
    fn panic_hook_writes_crash_log_with_backtrace_next_to_exe() {
        // End-to-end: install the hook, panic inside catch_unwind, verify crash.log.
        let exe = std::env::current_exe().expect("current exe");
        let dir = exe.parent().expect("exe parent").to_path_buf();
        let path = dir.join("crash.log");
        let _ = std::fs::remove_file(&path);
        let prev = std::panic::take_hook();
        super::install_panic_hook();
        let _ = std::panic::catch_unwind(|| panic!("hook smoke test payload"));
        std::panic::set_hook(prev);
        let content = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(content.contains("hook smoke test payload"), "payload missing from crash.log: {}", content);
        assert!(content.contains("backtrace:"), "backtrace missing from crash.log");
    }

    #[test]
    fn queue_vmaf_options_and_effective_target() {
        let opts = super::queue_vmaf_options(94.0);
        assert_eq!(opts[0], ("VMAF global (94)".to_string(), None));
        assert!(opts.iter().any(|(l, v)| l == "VMAF 90" && *v == Some(90.0)), "ladder entry missing");
        // The value equal to the global target is not duplicated in the ladder.
        assert!(!opts.iter().any(|(l, _)| l == "VMAF 94"), "global value duplicated: {:?}", opts);
        // Per-item override wins over the global setting; None follows it.
        let mut item = super::QueueItem {
            input_path: "a.mkv".into(), output_path: "a.av1.mkv".into(), rel_subpath: None,
            status: super::QueueStatus::Pending, quality_mean: None, quality_p5: None,
            target_override: Some(95.0),
            ..Default::default()
        };
        assert_eq!(super::effective_target(&item, 94.0), 95.0);
        item.target_override = None;
        assert_eq!(super::effective_target(&item, 94.0), 94.0);
    }

    #[test]
    fn append_to_queue_adopts_first_item_as_representative_source() {
        let _qs_guard = QUEUE_STATE_LOCK.lock().unwrap();
        let mut app = test_app();
        let base = std::env::temp_dir().join(format!("chunk_enc_queue_adopt_{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let a = base.join("a.mp4");
        let b = base.join("b.mp4");
        std::fs::write(&a, vec![0u8; 64]).unwrap();
        std::fs::write(&b, vec![0u8; 64]).unwrap();
        assert!(app.source_info.is_none());
        app.append_to_queue(&[(a.clone(), None), (b.clone(), None)]);
        assert_eq!(
            app.source_path,
            a.canonicalize().unwrap().display().to_string(),
            "the first queued video must become the representative source so the metric probe runs"
        );
        assert_eq!(app.queue.lock().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn folder_sync_flags_mark_active_and_persist() {
        let _qs_guard = QUEUE_STATE_LOCK.lock().unwrap();
        let mut item = super::QueueItem {
            input_path: "a.mkv".into(), output_path: "a.av1.mkv".into(),
            ..Default::default()
        };
        assert!(!super::options_active(&item), "clean item is not active");
        item.folder_sync = true;
        assert!(super::options_active(&item), "folder sync marks the item active");
        // The flag survives the queue_state.json roundtrip.
        super::save_queue_state(std::slice::from_ref(&item));
        let loaded = super::load_queue_state();
        assert_eq!(loaded.len(), 1);
        assert!(loaded[0].folder_sync, "flag must persist");
        // Legacy per-section flags from older queue_state.json files keep it on.
        let _ = std::fs::write(
            embed::exe_dir().join("queue_state.json"),
            "[{\"input_path\":\"b.mkv\",\"output_path\":\"b.mkv\",\"folder_sync_enc\":true}]",
        );
        let loaded = super::load_queue_state();
        assert_eq!(loaded.len(), 1);
        assert!(loaded[0].folder_sync, "legacy enc flag migrates to the unified one");
    }

    #[test]
    fn folder_master_is_per_folder_and_pending_only() {
        let items = vec![
            super::QueueItem {
                input_path: "s1/ep01.mkv".into(), output_path: "o1".into(),
                folder_sync: true, ..Default::default()
            },
            super::QueueItem {
                input_path: "s1/ep02.mkv".into(), output_path: "o2".into(),
                ..Default::default()
            },
            super::QueueItem {
                input_path: "s2/ep01.mkv".into(), output_path: "o3".into(),
                folder_sync: true, ..Default::default()
            },
            // A Running master still commands: dependent rows must keep their
            // read-only Options while the folder's encode is in flight.
            super::QueueItem {
                input_path: "s4/ep01.mkv".into(), output_path: "o4".into(),
                status: super::QueueStatus::Running,
                folder_sync: true, ..Default::default()
            },
            // A finished item keeps its flag but must not command the folder anymore.
            super::QueueItem {
                input_path: "s3/ep01.mkv".into(), output_path: "o5".into(),
                status: super::QueueStatus::Done("ok".into()),
                folder_sync: true, ..Default::default()
            },
        ];
        let m = super::folder_master(&items, std::path::Path::new("s1")).expect("s1 master");
        assert_eq!(m.input_path, std::path::Path::new("s1/ep01.mkv"));
        assert!(super::folder_master(&items, std::path::Path::new("s2")).is_some(), "other folder has its own master");
        let m4 = super::folder_master(&items, std::path::Path::new("s4")).expect("running master commands");
        assert_eq!(m4.input_path, std::path::Path::new("s4/ep01.mkv"));
        assert!(super::folder_master(&items, std::path::Path::new("s3")).is_none(), "Done item does not command");
    }

    #[test]
    fn propagate_folder_enc_clones_same_folder_pending_items_only() {
        let mut items = vec![
            super::QueueItem {
                input_path: "s1/ep01.mkv".into(), output_path: "o1".into(),
                target_override: Some(95.0),
                format_override: Some(2), preset_override: Some(5),
                audio_codec_override: Some(1), ..Default::default()
            },
            super::QueueItem {
                input_path: "s1/ep02.mkv".into(), output_path: "o2".into(),
                ..Default::default()
            },
            super::QueueItem {
                input_path: "s1/ep03.mkv".into(), output_path: "o3".into(),
                status: super::QueueStatus::Done("ok".into()), ..Default::default()
            },
            super::QueueItem {
                input_path: "s2/ep01.mkv".into(), output_path: "o4".into(),
                ..Default::default()
            },
        ];
        let master = items[0].clone();
        super::propagate_folder_enc(&mut items, &master, 0, false, &None);
        assert_eq!(items[1].target_override, Some(95.0), "VMAF target inherits too");
        assert_eq!(items[1].format_override, Some(2), "same-folder pending item inherits");
        assert_eq!(items[1].preset_override, Some(5));
        assert_eq!(items[1].audio_codec_override, Some(1));
        assert_eq!(items[2].format_override, None, "Done item is untouched");
        assert_eq!(items[3].format_override, None, "other folder is untouched");
        assert_eq!(items[0].format_override, Some(2), "master keeps its own values");
    }

    #[test]
    fn queue_state_roundtrip_preserves_target_override() {
        let _qs_guard = QUEUE_STATE_LOCK.lock().unwrap();
        let items = vec![
            super::QueueItem {
                input_path: "a.mkv".into(), output_path: "a.av1.mkv".into(), rel_subpath: None,
                status: super::QueueStatus::Pending, quality_mean: None, quality_p5: None,
                target_override: Some(95.0),
                format_override: Some(2),
                preset_override: Some(5),
                film_grain_override: Some((FilmGrainMode::Fixed(12), 12)),
                ten_bit_override: Some(false),
                audio_codec_override: Some(1),
                stereo_3d_override: Some(stereo3d::Stereo3dSetting::Tab),
                track_selection: Some(tracks::TrackSelection {
                    audio: Some(vec![0, 2]), subs: Some(vec![]), ext_subs: Some(vec![1]),
                    ext_audio: None, chapters: Some(false), attachments: Some(true),
                }),
                ..Default::default()
            },
            super::QueueItem {
                input_path: "b.mkv".into(), output_path: "b.av1.mkv".into(), rel_subpath: None,
                status: super::QueueStatus::Pending, quality_mean: None, quality_p5: None,
                target_override: None,
                ..Default::default()
            },
        ];
        super::save_queue_state(&items);
        let loaded = super::load_queue_state();
        assert_eq!(loaded.len(), 2, "both items must persist");
        assert_eq!(loaded[0].target_override, Some(95.0), "override must survive the roundtrip");
        assert_eq!(loaded[1].target_override, None, "absent override must stay None");
        // Every new per-item override survives the roundtrip …
        assert_eq!(loaded[0].format_override, Some(2));
        assert_eq!(loaded[0].preset_override, Some(5));
        assert_eq!(loaded[0].film_grain_override, Some((FilmGrainMode::Fixed(12), 12)));
        assert_eq!(loaded[0].ten_bit_override, Some(false));
        assert_eq!(loaded[0].audio_codec_override, Some(1));
        assert_eq!(loaded[0].stereo_3d_override, Some(stereo3d::Stereo3dSetting::Tab));
        let ts = loaded[0].track_selection.as_ref().expect("track selection must roundtrip");
        assert_eq!(ts.audio, Some(vec![0, 2]));
        assert_eq!(ts.subs, Some(vec![]));
        assert_eq!(ts.ext_subs, Some(vec![1]));
        assert_eq!(ts.ext_audio, None);
        assert_eq!(ts.chapters, Some(false));
        assert_eq!(ts.attachments, Some(true));
        // … and an item written without them (legacy queue_state.json shape) loads all-None.
        assert_eq!(loaded[1].format_override, None);
        assert_eq!(loaded[1].preset_override, None);
        assert_eq!(loaded[1].film_grain_override, None);
        assert_eq!(loaded[1].ten_bit_override, None);
        assert_eq!(loaded[1].audio_codec_override, None);
        assert_eq!(loaded[1].stereo_3d_override, None);
        assert_eq!(loaded[1].track_selection, None);
        let _ = std::fs::remove_file(crate::embed::exe_dir().join("queue_state.json"));
    }

    #[test]
    fn effective_overrides_fall_back_to_globals() {
        // Unset overrides inherit the global value; set overrides win.
        let it = super::QueueItem::default();
        assert_eq!(super::effective_preset(&it, 3), 3);
        assert_eq!(super::effective_ten_bit(&it, true), true);
        assert_eq!(super::effective_audio_idx(&it, 1), 1);
        assert_eq!(super::effective_stereo3d(&it, stereo3d::Stereo3dSetting::Auto), stereo3d::Stereo3dSetting::Auto);
        assert!(matches!(super::effective_grain(&it, &FilmGrainMode::Auto, 8), FilmGrainMode::Auto));
        let mut it2 = super::QueueItem::default();
        it2.preset_override = Some(5);
        it2.ten_bit_override = Some(false);
        it2.audio_codec_override = Some(2);
        it2.stereo_3d_override = Some(stereo3d::Stereo3dSetting::Sbs);
        it2.film_grain_override = Some((FilmGrainMode::Fixed(20), 20));
        assert_eq!(super::effective_preset(&it2, 3), 5);
        assert_eq!(super::effective_ten_bit(&it2, true), false);
        assert_eq!(super::effective_audio_idx(&it2, 1), 2);
        assert_eq!(super::effective_stereo3d(&it2, stereo3d::Stereo3dSetting::Auto), stereo3d::Stereo3dSetting::Sbs);
        assert!(matches!(super::effective_grain(&it2, &FilmGrainMode::Auto, 8), FilmGrainMode::Fixed(20)));
        // A global Fixed level materialises when there is no per-item override.
        assert!(matches!(super::effective_grain(&it, &FilmGrainMode::Fixed(7), 7), FilmGrainMode::Fixed(7)));
    }

    #[test]
    fn format_override_recomputes_output_path() {
        // An item with format_override=Some(1) (mp4) gets a .mp4 output even when the global
        // format is "Original" (0); without an override the passed global idx is used.
        let dir = std::env::temp_dir().join("chunkenc_fmt_override_test");
        std::fs::create_dir_all(&dir).ok();
        let input = dir.join("movie.mkv");
        let mut it = super::QueueItem {
            input_path: input.clone(),
            output_path: PathBuf::new(),
            ..Default::default()
        };
        it.format_override = Some(1); // mp4
        let out = super::item_output_path(&it, 0, false, &None);
        assert_eq!(out.extension().and_then(|e| e.to_str()), Some("mp4"), "format_override must drive the output container: {out:?}");
        it.format_override = None;
        let out2 = super::item_output_path(&it, 0, false, &None);
        assert_eq!(out2.extension().and_then(|e| e.to_str()), Some("mkv"), "Original must keep the source container: {out2:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encoder_entry_label_and_audio_preview_formatting() {
        assert_eq!(super::encoder_entry_label("NVENC (NVIDIA GPU)", true), "NVENC (NVIDIA GPU)");
        assert_eq!(super::encoder_entry_label("NVENC (NVIDIA GPU)", false), "NVENC (NVIDIA GPU)  (not detected)");
        let a = crate::external_audio::ExternalAudio {
            path: std::path::PathBuf::from("Movie.it.AC3"), language: "ita".into(), title: "Italiano".into(),
        };
        assert_eq!(super::audio_preview_label(&a), "Italiano (ac3)", "extension must be lowercased");
    }

    #[test]
    fn cli_dry_run_flag_parses_and_is_recognized() {
        assert!(super::is_cli_flag("--dry-run"));
        let opts = super::parse_cli_args(&[
            "--cli".to_string(), "--dry-run".to_string(), "-i".to_string(), "x.mkv".to_string(),
        ]).unwrap();
        assert!(opts.dry_run);
        assert_eq!(opts.inputs.len(), 1);
        let opts2 = super::parse_cli_args(&["--cli".to_string()]).unwrap();
        assert!(!opts2.dry_run, "flag must default to off");
    }

    #[test]
    fn cli_langs_and_track_flags_parse() {
        let args: Vec<String> = ["--cli", "--langs", "ita,eng", "--no-chapters", "--no-attachments"]
            .iter().map(|s| s.to_string()).collect();
        let opts = super::parse_cli_args(&args).unwrap();
        assert_eq!(opts.langs.as_deref(), Some("ita,eng"));
        assert!(opts.no_chapters && opts.no_attachments);
        assert!(super::is_cli_flag("--langs") && super::is_cli_flag("--no-chapters") && super::is_cli_flag("--no-attachments"));
    }

    #[test]
    fn track_filter_summary_matches_filter_state() {
        let f = tracks::TrackFilter::default();
        assert!(super::track_filter_summary(&f).starts_with("keep all"), "{}", super::track_filter_summary(&f));
        let f = tracks::TrackFilter { keep_all: false, langs: vec!["ita".to_string(), "eng".to_string()], chapters: false, attachments: true };
        assert_eq!(super::track_filter_summary(&f), "langs=[ita, eng] | chapters=false | attachments=true");
    }

    #[test]
    fn bd_playlist_override_persists_and_absent_key_stays_none() {
        let _qs_guard = QUEUE_STATE_LOCK.lock().unwrap();
        let mut item = super::QueueItem {
            input_path: "s/ep01.mkv".into(), output_path: "o1".into(),
            bd_playlist: Some(888),
            ..Default::default()
        };
        super::save_queue_state(std::slice::from_ref(&item));
        let loaded = super::load_queue_state();
        assert_eq!(loaded[0].bd_playlist, Some(888));
        item.bd_playlist = None;
        super::save_queue_state(std::slice::from_ref(&item));
        let loaded = super::load_queue_state();
        assert_eq!(loaded[0].bd_playlist, None, "absent key stays None");
    }

    #[test]
    fn queue_done_summary_formats_counts_sizes_and_ratio() {
        let s = super::queue_done_summary(3, 4, 1_000_000_000, 250_000_000, 65.0);
        assert!(s.starts_with("[QUEUE DONE] 3/4 succeeded |"), "{s}");
        assert!(s.contains("25.0% of source"), "{s}");
        assert!(s.contains("Elapsed:"), "{s}");
    }

    #[test]
    fn dry_run_plan_reports_settings_probes_and_disk_for_any_input() {
        let ctx = eframe::CreationContext::_new_kittest(egui::Context::default());
        let app = super::ChunkEncoderApp::new(&ctx);
        let dir = std::env::temp_dir().join(format!("chunkenc_dryrun_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("Movie.mkv");
        std::fs::write(&src, b"not really a video").unwrap();
        // Sidecar files the discovery must pick up.
        std::fs::write(dir.join("Movie.it.srt"), "1\n00:00:01,000 --> 00:00:02,000\nCiao\n").unwrap();
        std::fs::write(dir.join("Movie.en.dts"), b"audiodata").unwrap();
        let out = dir.join("Movie.av1.mkv");
        let plan = super::dry_run_plan(&app, &src, &out);
        assert!(plan.contains("=== DRY RUN:"), "header missing: {}", plan);
        assert!(plan.contains("Output:") && plan.contains(&out.display().to_string()), "output line: {}", plan);
        assert!(plan.contains("Encoder:"), "encoder line: {}", plan);
        assert!(plan.contains("Target VMAF:"), "vmaf line: {}", plan);
        assert!(plan.contains("Audio:"), "audio line: {}", plan);
        assert!(plan.contains("3D:") && plan.contains("MVC:"), "3D/MVC lines: {}", plan);
        assert!(plan.contains("Italiano (ita)"), "discovered subtitle not listed: {}", plan);
        assert!(plan.contains("English (dts)"), "discovered audio not listed: {}", plan);
        assert!(plan.contains("Disk:"), "disk line: {}", plan);
        // A junk "video" still produces a complete plan (the probe degrades gracefully).
        assert!(plan.contains("(probe failed"), "junk source must degrade gracefully: {}", plan);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fmt_duration_switches_to_days_beyond_24h() {
        assert_eq!(super::fmt_duration(0.0), "00:00");
        assert_eq!(super::fmt_duration(65.0), "01:05");
        assert_eq!(super::fmt_duration(3600.0), "01:00:00");
        assert_eq!(super::fmt_duration(86399.0), "23:59:59");
        // 1143h43m39s -> 47 days + remainder, not an unreadable 6-digit hour field.
        assert_eq!(super::fmt_duration(47.0 * 86400.0 + 23.0 * 3600.0 + 43.0 * 60.0 + 39.0), "47d 23:43:39");
    }

    /// Run one headless egui frame and drain the returned `FullOutput`'s texture delta:
    /// epaint (debug builds) panics when a `TexturesDelta` with unapplied deltas is dropped,
    /// and a test context has no renderer integration to apply them.
    fn run_ui_frame(ctx: &egui::Context, input: egui::RawInput, ui: impl FnMut(&mut egui::Ui)) {
        let mut out = ctx.run_ui(input, ui);
        out.textures_delta.clear();
    }

    #[test]
    fn quality_grid_sliders_aligned_and_10bit_right_of_target() {
        // FILE DEFAULTS 4-column grid, one cell per column (mirrors draw_controls): the Target
        // slider (row 1, col 2) and the Min bitrate slider (row 2, col 2) sit behind fixed-width
        // TARGET_CELL_W cells, so they must start at the same x; Tracks sits in col 3 above the
        // Film grain combo; the Audio combo (row 1, col 4) and the 3D combo (row 2, col 4) must
        // share the same x; nothing may overflow the card.
        let mut target = 94.0f32;
        let mut floor = 60.0f32;
        let mut minb = false;
        let mut fmt_idx = 0usize;
        let mut audio_idx = 0usize;
        let mut pre_idx = 0usize;
        let mut fg_idx = 2usize;
        let mut td_idx = 0usize;
        let mut x_target = f32::NAN;
        let mut x_floor = f32::NAN;
        let mut right_target_slider = f32::NAN;
        let mut x_tracks = f32::NAN;
        let mut x_fg = f32::NAN;
        let mut x_audio = f32::NAN;
        let mut audio_right = f32::NAN;
        let mut x_3d = f32::NAN;
        // The first grid frame is a hidden sizing pass, so run two frames and assert on the
        // second one's settled layout.
        let ctx = egui::Context::default();
        for _ in 0..2 {
            run_ui_frame(&ctx, egui::RawInput::default(), |ui| {
                let card_inner = 824.0f32; // FILE DEFAULTS card inner width at the minimum window
                let mut child = ui.new_child(
                    egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(card_inner, 120.0))),
                );
                child.spacing_mut().slider_width = SLIDER_W;
                egui::Grid::new("test_file_defaults_grid").num_columns(4).spacing(egui::vec2(GRID_GAP_MIN, 6.0)).min_row_height(26.0).show(&mut child, |g| {
                    // Row 1, col 1: Format.
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(OUTPUT_LABEL_W, 26.0), egui::Label::new("Format"));
                        egui::ComboBox::from_id_salt("test_fmt")
                            .width(76.0).wrap_mode(egui::TextWrapMode::Truncate)
                            .show_index(r, &mut fmt_idx, CONTAINERS.len(), |i| egui::RichText::new(CONTAINERS[i]));
                    });
                    // Row 1, col 2: Target.
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(TARGET_CELL_W, 26.0), egui::Label::new("Target"));
                        let s = r.add(egui::Slider::new(&mut target, 70.0..=110.0).fixed_decimals(1));
                        x_target = s.rect.min.x;
                        right_target_slider = s.rect.max.x;
                        r.label(egui::RichText::new("High"));
                    });
                    // Row 1, col 3: Tracks (the slot that replaced 10-bit; mirrors draw_controls).
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(QUALITY_LABEL_W, 26.0), egui::Label::new("Tracks"));
                        let rect = egui::Rect::from_min_size(r.cursor().min, egui::vec2(96.0, 24.0));
                        let mut child = r.new_child(egui::UiBuilder::new().max_rect(rect));
                        let trk_resp = child.menu_button("All streams", |_ui| {});
                        x_tracks = trk_resp.response.rect.min.x;
                    });
                    // Row 1, col 4: Audio.
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(OUTPUT_LABEL_W, 26.0), egui::Label::new("Audio"));
                        let aresp = egui::ComboBox::from_id_salt("test_audio")
                            .width(76.0).wrap_mode(egui::TextWrapMode::Truncate)
                            .show_index(r, &mut audio_idx, AUDIO_CODEC_OPTIONS.len(), |i| egui::RichText::new(AUDIO_CODEC_OPTIONS[i]));
                        x_audio = aresp.rect.min.x;
                        audio_right = aresp.rect.max.x;
                    });
                    g.end_row();
                    // Row 2, col 1: Preset.
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(OUTPUT_LABEL_W, 26.0), egui::Label::new("Preset"));
                        egui::ComboBox::from_id_salt("test_preset")
                            .width(96.0).wrap_mode(egui::TextWrapMode::Truncate)
                            .show_index(r, &mut pre_idx, crate::config::PRESET_LABELS.len(), |i| egui::RichText::new(crate::config::PRESET_LABELS[i]));
                    });
                    // Row 2, col 2: Min bitrate.
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(TARGET_CELL_W, 26.0), egui::Checkbox::new(&mut minb, "Min bitrate"));
                        let s = r.add(egui::Slider::new(&mut floor, 10.0..=100.0));
                        x_floor = s.rect.min.x;
                    });
                    // Row 2, col 3: Film grain (layout mirror).
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(QUALITY_LABEL_W, 26.0), egui::Label::new("Film grain"));
                        let fg_resp = egui::ComboBox::from_id_salt("test_fg")
                            .width(96.0).wrap_mode(egui::TextWrapMode::Truncate)
                            .show_index(r, &mut fg_idx, 3, |i| egui::RichText::new(["Off", "Auto (ISO)", "Fixed"][i]));
                        x_fg = fg_resp.rect.min.x;
                    });
                    // Row 2, col 4: 3D.
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(OUTPUT_LABEL_W, 26.0), egui::Label::new("3D"));
                        let tres = egui::ComboBox::from_id_salt("test_3d")
                            .width(76.0).wrap_mode(egui::TextWrapMode::Truncate)
                            .show_index(r, &mut td_idx, stereo3d::STEREO_3D_LABELS.len(), |i| egui::RichText::new(stereo3d::STEREO_3D_LABELS[i]));
                        x_3d = tres.rect.min.x;
                    });
                    g.end_row();
                });
            });
        }
        assert!((x_target - x_floor).abs() <= 1.0, "Target slider x={x_target} vs Min bitrate slider x={x_floor}");
        assert!(right_target_slider > 0.0, "Target slider was not placed");
        assert!((x_tracks - x_fg).abs() <= 1.0, "Tracks control x={x_tracks} vs Film grain combo x={x_fg} must align (same column)");
        assert!((x_audio - x_3d).abs() <= 1.0, "Audio combo x={x_audio} vs 3D combo x={x_3d} must align (same column)");
        assert!(audio_right <= 824.0, "Audio column overflows the FILE DEFAULTS card: right={}", audio_right);
    }

    #[test]
    fn encoder_combo_is_strictly_135px_and_session_row_fits_the_card() {
        // Reproduce the real GLOBAL ENGINE grid with the real constants, one cell per column
        // (mirrors draw_controls): the closed Encoder button must be exactly 135 pt — wide
        // enough for the shortened "SVT-AV1 (SW)" label with no truncation — and both rows
        // must share the same column x-positions without overflowing the card.
        let ctx = egui::Context::default();
        let mut idx = 6usize; // D3D12VA (GPU) — the longest catalogue label, not detected
        let mut worker_idx = 0usize;
        let mut metric_idx = 0usize;
        let mut ten = false;
        let mut btn_w = f32::NAN;
        let mut x_enc = f32::NAN;
        let mut x_metric = f32::NAN;
        let mut x_workers = f32::NAN;
        let mut workers_right = f32::NAN;
        // The first grid frame is a hidden sizing pass; assert on the settled second frame.
        for _ in 0..2 {
            run_ui_frame(&ctx, egui::RawInput::default(), |ui| {
                let card_inner = 347.0f32; // GLOBAL ENGINE card inner width at the minimum window
                let mut child = ui.new_child(
                    egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(card_inner, 80.0))),
                );
                egui::Grid::new("enc_width_grid").num_columns(2).spacing(egui::vec2(GRID_GAP_MIN, 6.0)).min_row_height(26.0).show(&mut child, |g| {
                    // Row 1, cell 1: Encoder.
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(OUTPUT_LABEL_W, 26.0), egui::Label::new("Encoder"));
                        let resp = egui::ComboBox::from_id_salt("enc_width_test")
                            .width(135.0)
                            .wrap_mode(egui::TextWrapMode::Truncate)
                            .show_index(r, &mut idx, 10, |i| {
                                egui::RichText::new(super::encoder_entry_label("D3D12VA (GPU)", i != 3))
                            });
                        btn_w = resp.rect.width();
                        x_enc = resp.rect.min.x;
                    });
                    // Row 1, cell 2: Workers.
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(OUTPUT_LABEL_W, 26.0), egui::Label::new("Workers"));
                        let wresp = egui::ComboBox::from_id_salt("enc_width_workers")
                            .width(82.0)
                            .show_index(r, &mut worker_idx, super::WORKER_OPTIONS.len(), |i| {
                                egui::RichText::new(["Auto", "1", "2", "3", "4", "6", "8"][i])
                            });
                        x_workers = wresp.rect.min.x;
                        workers_right = wresp.rect.max.x;
                    });
                    g.end_row();
                    // Row 2, cell 1: Metric.
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(OUTPUT_LABEL_W, 26.0), egui::Label::new("Metric"));
                        let mresp = egui::ComboBox::from_id_salt("enc_width_metric")
                            .width(135.0)
                            .show_index(r, &mut metric_idx, 4, |i| {
                                egui::RichText::new(["VMAF", "XPSNR", "SSIM"][i])
                            });
                        x_metric = mresp.rect.min.x;
                    });
                    // Row 2, cell 2: 10-bit (the session-level slot that replaced Tracks).
                    // Empty label cell mirrors draw_controls (checkbox aligns under Workers).
                    g.horizontal(|r| {
                        r.style_mut().spacing.item_spacing.x = CELL_SPACING_X;
                        r.add_sized(egui::Vec2::new(OUTPUT_LABEL_W, 26.0), egui::Label::new(""));
                        r.add(egui::Checkbox::new(&mut ten, "10-bit"));
                    });
                    g.end_row();
                });
            });
        }
        assert!((btn_w - 135.0).abs() < 0.75, "closed Encoder button must be strictly 135 px, got {}", btn_w);
        assert!((x_enc - x_metric).abs() <= 1.0, "Encoder combo x={x_enc} vs Metric combo x={x_metric} must align (same column)");
        assert!(
            (x_workers - x_enc - (OUTPUT_LABEL_W + CELL_SPACING_X + 135.0 + GRID_GAP_MIN)).abs() <= 2.0,
            "Workers combo x={x_workers} must start one column after the Encoder combo x={x_enc}"
        );
        assert!(workers_right <= 347.0, "Workers column overflows the GLOBAL ENGINE card: right={}", workers_right);
    }

    #[test]
    fn panels_fit_at_min_window_width() {
        // At the 1260px minimum window width both cards (GLOBAL ENGINE and FILE DEFAULTS)
        // must fit inside their slot even at the minimum column gap: the dynamic gap formula
        // only ever adds space. GLOBAL ENGINE takes ~31% of the pair's width (min 345 px
        // outer); FILE DEFAULTS takes the rest.
        let total: f32 = 1260.0 - 16.0; // CentralPanel default margins
        let left_outer = (total * LEFT_CARD_FRAC).max(LEFT_CARD_MIN_OUTER);
        let right_outer = total - left_outer - PANEL_GAP;
        // The pair must span exactly the group width, so the right border of FILE DEFAULTS
        // sits flush with the Source/Output, Queue, progress bar and console rows.
        assert!(
            (left_outer + PANEL_GAP + right_outer - total).abs() < 0.01,
            "card pair width {left_outer} + {PANEL_GAP} + {right_outer} != {total}"
        );
        let left_inner = left_outer - 2.0 * (CARD_MARGIN + 1.0);
        let right_inner = right_outer - 2.0 * (CARD_MARGIN + 1.0);
        // 2-column grid: one internal gap.
        let col_gap = ((left_inner - SESSION_MIN_W) / 3.0).clamp(GRID_GAP_MIN, GRID_GAP_MAX);
        assert!(SESSION_MIN_W + col_gap <= left_inner, "GLOBAL ENGINE card overflows: {} + {col_gap} > {left_inner}", SESSION_MIN_W);
        // 4-column grid: three internal gaps (epsilon absorbs float rounding of the clamp).
        let col_gap_o = ((right_inner - FILE_MIN_W) / 3.0).clamp(GRID_GAP_MIN, GRID_GAP_MAX);
        assert!(
            FILE_MIN_W + 3.0 * col_gap_o <= right_inner + 0.5,
            "FILE DEFAULTS card overflows: {} + 3*{col_gap_o} > {right_inner}",
            FILE_MIN_W
        );
    }

    #[test]
    fn quality_card_left_edge_matches_full_width_row() {
        // The QUALITY card must start at the very left of the content row (no leading pad), so
        // it shares the same outer edge as the Source/Output rows and the Queue card.
        let mut x_row = f32::NAN;
        let mut x_card = f32::NAN;
        egui::__run_test_ui(|ui| {
            let mut child = ui.new_child(
                egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1104.0, 120.0))),
            );
            let avail = child.available_width();
            let card_w = (avail - 8.0 - PANEL_GAP) / 2.0;
            child.horizontal(|h| {
                x_row = h.cursor().min.x;
                let r1 = egui::Frame::default().show(h, |fq| { fq.set_width(card_w - 2.0 * (CARD_MARGIN + 1.0)); });
                x_card = r1.response.rect.min.x;
            });
        });
        assert!((x_card - x_row).abs() <= 1.0, "card left edge {x_card} vs row left edge {x_row}");
    }

    use super::*;

    fn fixture_input() -> String {
        crate::test_utils::test_video().to_string_lossy().into_owned()
    }

    fn fixture_output(stem: &str) -> PathBuf {
        crate::test_utils::temp_output(stem)
    }

    #[test]
    fn theme_mode_serializes_lowercase_and_roundtrips() {
        // Serialization uses lowercase names regardless of the variant.
        assert_eq!(serde_json::to_string(&ThemeMode::Auto).unwrap(), "\"auto\"");
        assert_eq!(serde_json::to_string(&ThemeMode::Dark).unwrap(), "\"dark\"");
        assert_eq!(serde_json::to_string(&ThemeMode::Light).unwrap(), "\"light\"");

        // Deserialization round-trips every variant.
        assert_eq!(serde_json::from_str::<ThemeMode>("\"auto\"").unwrap(), ThemeMode::Auto);
        assert_eq!(serde_json::from_str::<ThemeMode>("\"dark\"").unwrap(), ThemeMode::Dark);
        assert_eq!(serde_json::from_str::<ThemeMode>("\"light\"").unwrap(), ThemeMode::Light);

        // The default mode is Auto (follows the OS preference when nothing is saved).
        assert_eq!(ThemeMode::default(), ThemeMode::Auto);
    }

    #[test]
    fn estimated_queue_eta_stays_positive_for_first_active_file() {
        use crate::ffmpeg::estimated_queue_eta;
        // With pending items behind a running file the estimate must be non-zero and strictly
        // larger than the active file's own remaining ETA.
        let eta = estimated_queue_eta(60.0, 120.0, 2);
        assert!(eta > 120.0, "estimate should exceed the active file's own ETA: {}", eta);
        assert_eq!(eta, 480.0);

        // No pending items left -> the estimate collapses to the active file's own ETA.
        assert_eq!(estimated_queue_eta(60.0, 120.0, 0), 120.0);
        // Zero elapsed + zero file ETA yields a zero estimate (nothing left to project).
        assert_eq!(estimated_queue_eta(0.0, 0.0, 5), 0.0);
    }

    #[test]
    fn quality_summary_formats_vmaf_and_p5() {
        assert_eq!(quality_summary("VMAF", 96.10, 93.85), "VMAF=96.10 p5=93.85");
        assert_eq!(quality_summary("XPSNR", 75.0, 61.25), "XPSNR=75.00 p5=61.25");
    }

    #[test]
    fn parse_preset_arg_accepts_labels_numbers_and_balanced_plus_aliases() {
        // The new default tier is reachable by label (any case) and by both aliases.
        assert_eq!(parse_preset_arg("balanced+"), Some(3));
        assert_eq!(parse_preset_arg("Balanced+"), Some(3));
        assert_eq!(parse_preset_arg("BALANCED+"), Some(3));
        assert_eq!(parse_preset_arg("balanced_plus"), Some(3));
        assert_eq!(parse_preset_arg("Balanced_Plus"), Some(3));
        // Numeric tiers, clamped to 0..=7.
        assert_eq!(parse_preset_arg("3"), Some(3));
        assert_eq!(parse_preset_arg("0"), Some(0));
        assert_eq!(parse_preset_arg("7"), Some(7));
        assert_eq!(parse_preset_arg("99"), Some(7));
        // Labels are case-insensitive.
        assert_eq!(parse_preset_arg("slow"), Some(0));
        assert_eq!(parse_preset_arg("very fast"), Some(6));
        assert_eq!(parse_preset_arg("ULTRA FAST"), Some(7));
        // Unknown values are rejected.
        assert_eq!(parse_preset_arg("bogus"), None);
        assert_eq!(parse_preset_arg("-1"), None);
    }

    #[test]
    fn settings_round_trip_preserves_values() {
        // Round-trip: save, then read back exactly what was written.
        let p = SavedPrefs {
            format_idx: 3,
            encoder_idx: 1,
            preset_idx: 0,
            workers: 4,
            metric_idx: 2,
            target_quality: 88.5,
            target_custom: false,
            film_grain_mode: FilmGrainMode::Fixed(12),
            film_grain_level: 12,
            ten_bit: false,
            floor_enabled: true,
            floor_pct: 42.0,
            theme_mode: ThemeMode::Dark,
            batch_output_dir: String::new(),
            add_av1_suffix: true,
            skip_existing: false,
            save_log: true,
            hide_ffmpeg_cmds: true,
            hide_proc_lines: false,
            log_timestamps: true,
            last_track_selection: None,
            last_track_fingerprint: String::new(),
            last_track_langs: (Vec::new(), Vec::new()),
            audio_codec_idx: 2,
            stereo_3d: stereo3d::Stereo3dSetting::Sbs,
            track_filter: tracks::TrackFilter { keep_all: false, langs: vec!["ita".to_string()], chapters: false, attachments: true },
            last_folder: "G:\\videos\\season1".to_string(),
        };
        save_settings(&p);
        let loaded = load_settings().expect("settings.json not written");
        assert_eq!(loaded, p);

        // Out-of-range / non-standard values are normalized on load instead of panicking the UI.
        let path = embed::exe_dir().join("settings.json");
        let _ = std::fs::write(&path, "{\"format_idx\": 99, \"workers\": 17, \"target_quality\": 120.0}");
        let loaded = load_settings().expect("should parse");
        assert_eq!(loaded.format_idx, CONTAINERS.len() - 1);
        assert_eq!(loaded.workers, 0, "unknown worker count falls back to Auto");
        assert_eq!(loaded.target_quality, 110.0);
        assert_eq!(loaded.encoder_idx, 0);

        // Legacy fallback: an old settings.json with only the boolean flag maps to Auto.
        let _ = std::fs::write(&path, "{\"enable_film_grain\": true}");
        let loaded = load_settings().expect("should parse");
        assert_eq!(loaded.film_grain_mode, FilmGrainMode::Auto);
        assert_eq!(loaded.film_grain_level, 8);

        // Legacy settings.json with the old "keep_av1_suffix" key still loads (as "add_av1_suffix").
        let _ = std::fs::write(&path, "{\"keep_av1_suffix\": true}");
        let loaded = load_settings().expect("should parse");
        assert!(loaded.add_av1_suffix, "legacy keep_av1_suffix key must be honored");

        // The 3D mode setting round-trips through "stereo_3d_mode"; unknown values fall back to Auto.
        let _ = std::fs::write(&path, "{\"stereo_3d_mode\": \"tab\"}");
        let loaded = load_settings().expect("should parse");
        assert_eq!(loaded.stereo_3d, stereo3d::Stereo3dSetting::Tab);
        let _ = std::fs::write(&path, "{\"stereo_3d_mode\": \"bogus\"}");
        let loaded = load_settings().expect("should parse");
        assert_eq!(loaded.stereo_3d, stereo3d::Stereo3dSetting::Auto);
        let _ = std::fs::write(&path, "{}");
        let loaded = load_settings().expect("should parse");
        assert_eq!(loaded.stereo_3d, stereo3d::Stereo3dSetting::Auto);

        // Garbage JSON degrades to None (defaults used).
        let _ = std::fs::write(&path, "not json");
        assert!(load_settings().is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cli_stereo_3d_flag_parses_and_rejects() {
        let ok = parse_cli_args(&["--stereo-3d".to_string(), "sbs".to_string()]).expect("parse failed");
        assert_eq!(ok.stereo_3d.as_deref(), Some("sbs"));
        let ok = parse_cli_args(&["--stereo-3d".to_string(), "TAB".to_string()]).expect("parse failed");
        assert_eq!(ok.stereo_3d.as_deref(), Some("TAB"));
        // The flag is recognized as a CLI flag so GUI initialization is bypassed.
        assert!(is_cli_flag("--stereo-3d"));
        // A missing value is an error.
        assert!(parse_cli_args(&["--stereo-3d".to_string()]).is_err());
        // The module-level parser accepts every documented value and rejects junk.
        assert_eq!(stereo3d::parse_stereo3d_arg("auto"), Some(stereo3d::Stereo3dSetting::Auto));
        assert_eq!(stereo3d::parse_stereo3d_arg("off"), Some(stereo3d::Stereo3dSetting::Off));
        assert_eq!(stereo3d::parse_stereo3d_arg("sbs"), Some(stereo3d::Stereo3dSetting::Sbs));
        assert_eq!(stereo3d::parse_stereo3d_arg("tab"), Some(stereo3d::Stereo3dSetting::Tab));
        assert_eq!(stereo3d::parse_stereo3d_arg("nonsense"), None);
    }

    #[test]
    fn job_log_path_resolves_next_to_output() {
        // The job log must live next to the output file with the same stem.
        assert_eq!(
            crate::ffmpeg::job_log_path(std::path::Path::new(r"G:\av1test\output\Episode.mkv")),
            std::path::PathBuf::from(r"G:\av1test\output\Episode.mkv.log")
        );
        // A bare filename resolves relative to the CWD.
        assert_eq!(
            crate::ffmpeg::job_log_path(std::path::Path::new("Episode.mkv")),
            std::path::PathBuf::from("Episode.mkv.log")
        );
    }

    #[test]
    fn ffmpeg_command_line_filter() {
        // Raw command invocations: the first token is the executable path (Windows or POSIX form).
        assert!(crate::ffmpeg::is_ffmpeg_command_line(
            r"C:\Users\dev\AppData\Local\Temp\chunk_encoder\ffmpeg.exe -hide_banner -loglevel error -y -i in.mp4"
        ));
        assert!(crate::ffmpeg::is_ffmpeg_command_line(
            r"/usr/bin/ffmpeg -i in.mp4 -c:v libsvtav1 out.mp4"
        ));
        assert!(crate::ffmpeg::is_ffmpeg_command_line(
            r"/path/to/ffprobe -v error -show_entries format=duration in.mp4"
        ));
        // Status lines start with their tag, even when they mention ffmpeg mid-string.
        assert!(!crate::ffmpeg::is_ffmpeg_command_line(
            "[CHUNK 3] warm-start crf=28.5 (base=27.0, rolling_avg=29.0)"
        ));
        assert!(!crate::ffmpeg::is_ffmpeg_command_line("[CONCAT] ffmpeg failed: exit code 1"));
        // A bare executable name as first token (ffmpeg resolved via PATH) is a command line too.
        assert!(crate::ffmpeg::is_ffmpeg_command_line("ffmpeg -hide_banner -y -i in.mp4 out.mp4"));
        // A different executable that merely contains the name is not a command line.
        assert!(!crate::ffmpeg::is_ffmpeg_command_line(
            r"C:\Users\x\temp\myffmpeg.exe -hide_banner -y -i in.mp4"
        ));
        assert!(!crate::ffmpeg::is_ffmpeg_command_line(""));
        // [REF]/[PHASE] status lines must stay visible even with the Hide cmds filter on.
        assert!(!crate::ffmpeg::is_ffmpeg_command_line(
            "[REF] Extracted 5/5 reference chunks"
        ));
        assert!(!crate::ffmpeg::is_ffmpeg_command_line(
            "[PHASE] Pre-extracting 120 reference chunks in a single pass..."
        ));
        // Executable paths WITH spaces: the basename lands on a later token (user folder
        // "chunk-encoder-v0.99.5-linux (copy 1)"), and Hide cmds must still catch them.
        assert!(crate::ffmpeg::is_ffmpeg_command_line(
            "/home/u/Downloads/chunk-encoder-v0.99.5-linux (copy 1)/bin/ffprobe -v error -i in.mkv"
        ));
        assert!(crate::ffmpeg::is_ffmpeg_command_line(
            "/home/u/My Downloads/ffprobe -v error -i in.mkv"
        ));
        // Prose that mentions a bare ffmpeg token (no path separator) stays visible.
        assert!(!crate::ffmpeg::is_ffmpeg_command_line(
            "[SETUP] fell back to ffmpeg -v info after the probe"
        ));
    }

    #[test]
    fn clear_all_resets_output_dir() {
        let mut app = test_app();
        app.batch_output_dir = Some(PathBuf::from("out"));
        app.clear_queue(false);
        assert!(app.batch_output_dir.is_none(), "Clear All must reset the batch output directory");
    }

    #[test]
    fn save_job_log_appends_and_dedupes() {
        let base = std::env::temp_dir().join(format!("chunk_encoder_log_test_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        std::fs::create_dir_all(&base).unwrap();
        let output = base.join("Episode.mkv");
        let log_path = crate::ffmpeg::job_log_path(std::path::Path::new(output.to_str().unwrap()));
        assert_eq!(log_path, base.join("Episode.mkv.log"));
        let log: crate::ffmpeg::CmdLog = Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        // First save writes every entry.
        {
            let mut s = log.lock().unwrap();
            s.push(LogLevel::Info, "[SETUP] workers=2");
            s.push(LogLevel::Info, "C:\\Users\\dev\\AppData\\Local\\Temp\\chunk_encoder\\ffmpeg.exe -hide_banner -y -i in.mp4 out.mp4");
            s.push(LogLevel::Error, "[CHUNK 0] failed");
        }
        crate::ffmpeg::save_job_log(&log, output.to_str().unwrap());
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(content.contains("[SETUP] workers=2"), "first entry missing");
        assert!(content.contains("-i in.mp4 out.mp4"), "command line missing");
        assert!(content.contains("[CHUNK 0] failed"), "error entry missing");
        // Second save appends only new entries (no duplicates).
        {
            let mut s = log.lock().unwrap();
            s.push(LogLevel::Success, "[DONE] Finished");
        }
        crate::ffmpeg::save_job_log(&log, output.to_str().unwrap());
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(content.lines().count(), 4, "expected exactly 4 lines, got {}", content.lines().count());
        assert!(content.contains("[DONE] Finished"), "appended entry missing");
        // Clearing the store does not reset the written id: a third save writes nothing new.
        crate::ffmpeg::clear_log(&log);
        crate::ffmpeg::save_job_log(&log, output.to_str().unwrap());
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(content.lines().count(), 4, "no duplicate lines after clear");
        let _ = std::fs::remove_dir_all(&base);
    }

    fn test_app() -> ChunkEncoderApp {
        let ctx = eframe::CreationContext::_new_kittest(egui::Context::default());
        let app = ChunkEncoderApp::new(&ctx);
        // Start with an empty queue regardless of any state persisted by other tests.
        let _ = std::fs::remove_file(embed::exe_dir().join("queue_state.json"));
        *app.queue.lock().unwrap() = Vec::new();
        app
    }

    #[test]
    fn queue_row_drag_reorders_on_release() {
        // Press row 0, drag over row 1, release: the queue order must swap. The drag is
        // hit-tested manually (see draw_queue_panel), so this exercises the real logic.
        let mut app = test_app();
        let p0 = fixture_output("drag0.mkv");
        let p1 = fixture_output("drag1.mkv");
        app.queue.lock().unwrap().push(QueueItem {
            input_path: p0.clone(), output_path: "o0".into(), ..Default::default()
        });
        app.queue.lock().unwrap().push(QueueItem {
            input_path: p1.clone(), output_path: "o1".into(), ..Default::default()
        });
        let ctx = egui::Context::default();
        // Frame 1 paints the rows and fills row_rects.
        run_ui_frame(&ctx, egui::RawInput::default(), |ui| app.draw_queue_panel(ui));
        let r0 = *app.row_rects.get(&p0).expect("row0 painted");
        let r1 = *app.row_rects.get(&p1).expect("row1 painted");
        let mk = |events: Vec<egui::Event>| egui::RawInput { events, ..Default::default() };
        run_ui_frame(&ctx, mk(vec![
            egui::Event::PointerMoved(r0.center()),
            egui::Event::PointerButton { pos: r0.center(), button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::default() },
        ]), |ui| app.draw_queue_panel(ui));
        run_ui_frame(&ctx, mk(vec![egui::Event::PointerMoved(r1.center())]), |ui| app.draw_queue_panel(ui));
        run_ui_frame(&ctx, mk(vec![
            egui::Event::PointerButton { pos: r1.center(), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::default() },
        ]), |ui| app.draw_queue_panel(ui));
        let order: Vec<PathBuf> = app.queue.lock().unwrap().iter().map(|it| it.input_path.clone()).collect();
        assert_eq!(order, vec![p1, p0], "releasing on the other row must swap the order");
    }

    #[test]
    fn version_is_newer_compares_dotted_versions() {
        assert!(version_is_newer("v0.99.4", "0.99.3"));
        assert!(version_is_newer("v0.100.0", "0.99.3"));
        assert!(version_is_newer("1.0", "0.99.3"));
        assert!(!version_is_newer("v0.99.3", "0.99.3"));
        assert!(!version_is_newer("v0.99.2", "0.99.3"));
        assert!(!version_is_newer("v0.99", "0.99.0"));
    }

    #[test]
    fn queue_append_filters_video_extensions_and_dedupes() {
        let mut app = test_app();
        let p_mp4 = fixture_output("tA.mp4");
        let p_txt = fixture_output("tB.txt"); // non-video extension, filtered out
        let p_mkv = fixture_output("tC.MKV"); // uppercase extension must still match
        app.append_to_queue(&[(p_mp4.clone(), None), (p_txt, None), (p_mkv, None)]);
        {
            let q = app.queue.lock().unwrap();
            assert_eq!(q.len(), 2, "expected video-only items, got: {:?}", q.iter().map(|it| it.input_path.as_path()).collect::<Vec<_>>());
            assert!(q.iter().all(|it| matches!(it.status, QueueStatus::Pending)));
        }
        // Dedupe by input path.
        app.append_to_queue(&[(p_mp4.clone(), None)]);
        assert_eq!(app.queue.lock().unwrap().len(), 2);
        // Output paths are auto-generated next to the source. Default format is "Original"
        // (keep .mp4) with the ".av1" suffix off, so the output keeps the source extension and
        // gets the ".av1" marker because the plain name would equal the input path.
        let first = {
            let q = app.queue.lock().unwrap();
            q.first().cloned().expect("queue empty")
        };
        let out = first.output_path.to_string_lossy().to_string();
        assert_eq!(
            std::path::Path::new(&out).file_name().and_then(|f| f.to_str()).unwrap_or_default(),
            "tA.av1.mp4",
            "unexpected output path: {}", out
        );
    }

    #[test]
    fn queue_cancel_preserves_pending_items() {
        let _qs_guard = QUEUE_STATE_LOCK.lock().unwrap();
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        let mut app = test_app();
        for i in 0..2 {
            app.queue.lock().unwrap().push(QueueItem {
                input_path: PathBuf::from(input.clone()),
                output_path: fixture_output(&format!("_codegen_queue_cancel_{}.mp4", i)),
                rel_subpath: None,
                status: QueueStatus::Pending,
                quality_mean: None,
                quality_p5: None,
                target_override: None,
                ..Default::default()
            });
        }
        assert!(app.start_queue());
        // Wait until the worker picks up the first item (Running). The queue is FIFO and
        // sequential, so while the first item is running the second is guaranteed Pending.
        for _ in 0..300 {
            if app.queue.lock().unwrap().iter().any(|it| matches!(it.status, QueueStatus::Running)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // Mirror the UI cancel handler: set the flag, kill active ffmpeg. Pending items keep
        // their status; the worker marks the in-flight item Pending once it notices cancel.
        app.cancelled.store(true, Ordering::Relaxed);
        if let Some(reg) = &app.cancel_registry {
            crate::ffmpeg::kill_active(reg);
        }
        save_queue_state(&app.queue.lock().unwrap());
        // Wait for the worker to drain the queue.
        for _ in 0..240 {
            if !app.busy.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        let q = app.queue.lock().unwrap();
        assert_eq!(q.len(), 2);
        for it in q.iter() {
            assert!(
                matches!(it.status, QueueStatus::Pending | QueueStatus::Done(_)),
                "item not pending/done after cancel: {:?}",
                it.status
            );
        }
        assert!(
            q.iter().any(|it| matches!(it.status, QueueStatus::Pending)),
            "expected at least one pending item after cancel (queue should resume)"
        );
    }

    #[test]
    fn queue_auto_skips_items_with_existing_output() {
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        let mut app = test_app();
        let output = fixture_output("_codegen_queue_skip.mp4");
        if std::fs::metadata(&output).is_ok() { let _ = std::fs::remove_file(&output); }
        // A non-trivial (> 10 KB) existing output with no leftover workdir must be auto-skipped.
        std::fs::write(&output, vec![0u8; 16 * 1024]).unwrap();
        app.queue.lock().unwrap().push(QueueItem {
            input_path: PathBuf::from(&input),
            output_path: output.clone(),
            rel_subpath: None,
            status: QueueStatus::Pending,
            quality_mean: None,
            quality_p5: None,
            target_override: None,
            ..Default::default()
        });
        assert!(!app.start_queue(), "all items auto-skipped: the queue must not start");
        let q = app.queue.lock().unwrap();
        assert_eq!(q.len(), 1);
        match &q[0].status {
            QueueStatus::Done(m) => assert_eq!(m.as_str(), "Skipped (already exists)", "unexpected skip reason"),
            s => panic!("item must be marked Done with skip reason, got {:?}", s),
        }
        assert!(std::fs::metadata(&output).is_ok(), "skipped output missing");
    }

    #[test]
    fn queue_encodes_pending_items_sequentially() {
        let input = fixture_input();
        assert!(std::path::Path::new(&input).exists(), "short test source missing");
        let mut app = test_app();
        let out1 = fixture_output("_codegen_queue_a.mp4");
        let out2 = fixture_output("_codegen_queue_b.mkv");
        for o in [&out1, &out2] {
            if std::fs::metadata(o).is_ok() { let _ = std::fs::remove_file(o); }
        }
        app.queue.lock().unwrap().push(QueueItem {
            input_path: PathBuf::from(&input),
            output_path: out1.clone(),
            rel_subpath: None,
            status: QueueStatus::Pending,
            quality_mean: None,
            quality_p5: None,
            target_override: None,
            ..Default::default()
        });
        app.queue.lock().unwrap().push(QueueItem {
            input_path: PathBuf::from(&input),
            output_path: out2.clone(),
            rel_subpath: None,
            status: QueueStatus::Pending,
            quality_mean: None,
            quality_p5: None,
            target_override: None,
            ..Default::default()
        });
        assert!(app.start_queue());
        // Wait for the worker to finish the full queue (two sequential full encodes).
        for _ in 0..300 {
            if !app.busy.load(Ordering::Relaxed) { break; }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        assert!(!app.busy.load(Ordering::Relaxed), "queue worker did not finish");
        let q = app.queue.lock().unwrap();
        assert_eq!(q.len(), 2);
        for it in q.iter() {
            assert!(matches!(it.status, QueueStatus::Done(_)), "item not done: {:?}", it.status);
        }
        assert!(std::fs::metadata(out1).is_ok(), "first queued output missing");
        assert!(std::fs::metadata(out2).is_ok(), "second queued output missing");
        // The last successful result must be stored so the UI can show total time + summary.
        assert!(app.result_store.lock().unwrap().is_some(), "result store empty after queue");
    }

    #[test]
    fn queued_output_path_respects_batch_dir_and_subfolders() {
        let base = std::env::temp_dir().join(format!("chunk_encoder_qtest_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        std::fs::create_dir_all(&base).unwrap();
        let input = base.join("sub").join("video.mp4");
        // rel_subpath is the source's path relative to the dropped root (filename included),
        // as produced by expand_drop_paths; only its subfolder part is preserved under the
        // batch output directory.
        // Batch dir set: output goes under it, preserving the source's relative subfolder.
        assert_eq!(
            queued_output_path(&input, &Some(PathBuf::from("sub/video.mp4")), "mp4", true, &Some(base.clone())),
            base.join("sub").join("video.av1.mp4")
        );
        // Batch dir set: the output lands in a subfolder named after the source folder, even
        // when the file sat at the root of the dropped folder or was dropped directly.
        assert_eq!(
            queued_output_path(&input, &Some(PathBuf::from("video.mp4")), "mp4", true, &Some(base.clone())),
            base.join("sub").join("video.av1.mp4")
        );
        assert_eq!(
            queued_output_path(&input, &None, "mkv", true, &Some(base.clone())),
            base.join("sub").join("video.av1.mkv")
        );
        // No batch dir, suffix off, same extension as source: the plain name would equal the
        // input path, so the ".av1" marker is used to avoid overwriting the source.
        assert_eq!(
            queued_output_path(&input, &None, "mp4", false, &None),
            base.join("sub").join("video.av1.mp4")
        );
        // No batch dir, suffix off, different extension: the plain name is kept as-is.
        assert_eq!(
            queued_output_path(&input, &None, "mkv", false, &None),
            base.join("sub").join("video.mkv")
        );
        // "Original" keeps the source file's own extension.
        assert_eq!(
            queued_output_path(&input, &None, "Original", false, &None),
            base.join("sub").join("video.av1.mp4")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn queued_output_path_creates_only_parent_dir() {
        // Regression: create_dir_all must receive the output's PARENT, never the full output
        // file name (which would leave behind a folder named after the output file).
        let base = std::env::temp_dir().join(format!("chunk_encoder_qtest_dirs_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        std::fs::create_dir_all(base.join("sub")).unwrap();
        let input = base.join("sub").join("video.mp4");
        // No batch dir: output next to the source; parent exists, output is a file slot.
        let out = queued_output_path(&input, &None, "mkv", false, &None);
        assert!(out.parent().map(|p| p.is_dir()).unwrap_or(false), "output parent missing");
        assert!(!out.is_dir(), "output path turned into a directory: {}", out.display());
        // Batch dir, no relative path: output under the batch root; parent must be created.
        let out2 = queued_output_path(&input, &None, "mp4", true, &Some(base.clone()));
        assert!(out2.parent().map(|p| p.is_dir()).unwrap_or(false), "batch dir missing");
        assert!(!out2.is_dir(), "output path turned into a directory: {}", out2.display());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn queued_output_path_uses_bd_folder_name_as_stem() {
        // A Blu-ray root DIRECTORY is a valid queue input: the output stem is the folder name
        // and the output lands next to it. "Original" falls back to .mkv (a folder has no
        // extension of its own).
        let base = std::env::temp_dir().join(format!("chunk_encoder_bd_out_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        std::fs::create_dir_all(base.join("Movie_Name")).unwrap();
        let bd_root = base.join("Movie_Name");
        assert_eq!(
            queued_output_path(&bd_root, &None, "mkv", false, &None),
            base.join("Movie_Name.mkv")
        );
        assert_eq!(
            queued_output_path(&bd_root, &None, "Original", false, &None),
            base.join("Movie_Name.mkv")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn expand_drop_paths_queues_bd_folder_as_single_title() {
        // Dropping a Blu-ray folder queues it as ONE title (the engine navigates the BDMV
        // structure) instead of dumping its raw .m2ts fragments; plain files still pass through.
        let base = std::env::temp_dir().join(format!("chunk_encoder_bd_expand_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        let root = base.join("Movie_Name");
        std::fs::create_dir_all(root.join("BDMV").join("PLAYLIST")).unwrap();
        std::fs::create_dir_all(root.join("BDMV").join("STREAM")).unwrap();
        std::fs::write(root.join("BDMV").join("index.bdmv"), b"INDX").unwrap();
        std::fs::write(root.join("BDMV").join("STREAM").join("00888.m2ts"), vec![0u8; 16]).unwrap();
        std::fs::write(base.join("other.mp4"), vec![0u8; 16]).unwrap();
        let expanded = expand_drop_paths(&[root.clone(), base.join("other.mp4")]);
        assert_eq!(expanded.len(), 2, "{:?}", expanded);
        assert_eq!(expanded[0].0, root);
        assert_eq!(expanded[0].1, None);
        assert_eq!(expanded[1].0, base.join("other.mp4"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn collect_videos_treats_bd_subfolder_as_single_item() {
        // A BD folder inside a scanned tree becomes one queue item (no .m2ts fragments).
        let base = std::env::temp_dir().join(format!("chunk_encoder_bd_collect_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        let root = base.join("Movie_Name");
        std::fs::create_dir_all(root.join("BDMV").join("STREAM")).unwrap();
        std::fs::write(root.join("BDMV").join("index.bdmv"), b"INDX").unwrap();
        std::fs::write(root.join("BDMV").join("STREAM").join("00888.m2ts"), vec![0u8; 16]).unwrap();
        std::fs::write(base.join("x.mp4"), vec![0u8; 16]).unwrap();
        let mut out = Vec::new();
        collect_videos(&base, &mut out);
        assert_eq!(out.len(), 2, "{:?}", out);
        assert!(out.contains(&root), "BD folder missing from {:?}", out);
        assert!(out.contains(&base.join("x.mp4")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bd_playlist_cli_flag_is_recognized_and_parsed() {
        let opts = parse_cli_args(&["--bd-playlist".to_string(), "888".to_string()]).unwrap();
        assert_eq!(opts.bd_playlist.as_deref(), Some("888"));
        let opts = parse_cli_args(&["--bd-playlist".to_string(), "auto".to_string()]).unwrap();
        assert_eq!(opts.bd_playlist.as_deref(), Some("auto"));
        // Missing value: a parse error.
        assert!(parse_cli_args(&["--bd-playlist".to_string()]).is_err());
        // The flag alone routes the app into CLI mode.
        assert!(is_cli_flag("--bd-playlist"));
    }

    #[test]
    fn queued_output_extension_follows_format_dropdown() {
        let mut app = test_app();
        let p = fixture_output("tA.mp4");
        app.add_av1_suffix = true;
        // The default format (index 0) is "Original": keep the source file's own container.
        app.format_idx = 0;
        app.append_to_queue(&[(p.clone(), None)]);
        let out = app.queue.lock().unwrap().first().cloned().expect("queue empty").output_path.to_string_lossy().to_string();
        assert!(out.ends_with(".av1.mp4"), "expected mp4 output, got {}", out);
        // Switch the Format dropdown to mkv: newly queued files must get the .mkv extension.
        *app.queue.lock().unwrap() = Vec::new();
        app.format_idx = 2;
        app.append_to_queue(&[(p.clone(), None)]);
        let out = app.queue.lock().unwrap().first().cloned().expect("queue empty").output_path.to_string_lossy().to_string();
        assert!(out.ends_with(".av1.mkv"), "expected mkv output, got {}", out);
        // Changing the dropdown later re-derives every pending item's output path.
        app.format_idx = 0;
        app.sync_outputs_to_format();
        let out = app.queue.lock().unwrap().first().cloned().expect("queue empty").output_path.to_string_lossy().to_string();
        assert!(out.ends_with(".av1.mp4"), "pending item not synced to format change: {}", out);
    }

    #[test]
    fn original_format_keeps_source_extension() {
        // "Original" resolves to the source file's own extension, lowercased.
        assert_eq!(effective_container("Original", std::path::Path::new("clip.mp4")), "mp4");
        assert_eq!(effective_container("Original", std::path::Path::new("clip.MKV")), "mkv");
        assert_eq!(effective_container("Original", std::path::Path::new("clip.webm")), "webm");
        // No extension at all falls back to mkv.
        assert_eq!(effective_container("Original", std::path::Path::new("clip")), "mkv");
        // Explicit containers are never overridden by the source extension.
        assert_eq!(effective_container("mkv", std::path::Path::new("clip.mp4")), "mkv");
        assert_eq!(effective_container("mp4", std::path::Path::new("clip.mkv")), "mp4");
        assert_eq!(effective_container("webm", std::path::Path::new("clip")), "webm");
    }

    #[test]
    fn mp4_incompatible_codecs_detection() {
        // AC3, DTS and ASS subtitles are not natively supported by MP4 (case-insensitive).
        let flagged = crate::ffmpeg::mp4_incompatible_codecs(&["AC3".to_string(), "aac".to_string()], &["ass".to_string()]);
        assert_eq!(flagged, vec!["AC3".to_string(), "ass".to_string()]);
        // Subtitle codecs that MP4 stores fine (e.g. mov_text) stay clean.
        assert!(crate::ffmpeg::mp4_incompatible_codecs(&["eac3".to_string()], &["mov_text".to_string()]).contains(&"eac3".to_string()));
        assert!(crate::ffmpeg::mp4_incompatible_codecs(&["aac".to_string(), "pcm_s16le".to_string()], &["mov_text".to_string()]) == vec!["pcm_s16le".to_string()]);
        // No audio/subtitle streams -> no flags.
        assert!(crate::ffmpeg::mp4_incompatible_codecs(&[], &[]).is_empty());
    }

    #[test]
    fn expand_drop_paths_collects_subfolders_recursively() {
        let base = std::env::temp_dir().join(format!("chunk_encoder_folders_{}", std::process::id()));
        if base.exists() { let _ = std::fs::remove_dir_all(&base); }
        std::fs::create_dir_all(base.join("sub1").join("sub2")).unwrap();
        std::fs::write(base.join("c.webm"), b"").ok();
        std::fs::write(base.join("sub1").join("a.mp4"), b"").ok();
        std::fs::write(base.join("sub1").join("sub2").join("b.mkv"), b"").ok();
        // Already-encoded outputs and .av1_work_* folders are skipped.
        std::fs::write(base.join("d_av1.mp4"), b"").ok();
        std::fs::write(base.join("e.av1.mkv"), b"").ok();
        std::fs::create_dir_all(base.join(".av1_work_d_av1")).unwrap();
        std::fs::write(base.join(".av1_work_d_av1").join("chunk_0.mp4"), b"").ok();
        let expanded = expand_drop_paths(std::slice::from_ref(&base));
        assert_eq!(
            expanded.len(), 3,
            "expected 3 videos (d_av1.mp4, e.av1.mkv and .av1_work_* skipped), got {:?}",
            expanded.iter().map(|(p, _)| p.file_name()).collect::<Vec<_>>()
        );
        // The relative subfolder structure must be preserved for the batch output directory.
        let rels: Vec<std::path::PathBuf> = expanded.iter().filter_map(|(_, r)| r.clone()).collect();
        assert!(rels.iter().any(|r| r.as_path() == std::path::Path::new("sub1/a.mp4")), "sub1/a.mp4 missing: {:?}", rels);
        assert!(rels.iter().any(|r| r.as_path() == std::path::Path::new("sub1/sub2/b.mkv")), "sub1/sub2/b.mkv missing: {:?}", rels);
        assert!(rels.iter().any(|r| r.as_path() == std::path::Path::new("c.webm")), "c.webm missing: {:?}", rels);
        let _ = std::fs::remove_dir_all(&base);
    }

    // Regression: the bottom action bar renders as a two-column grid where BOTH cells use
    // with_layout + Align::Center (not g.horizontal). That makes every widget share one vertical
    // midline while keeping the left group at the left edge and the right group at the right edge.
    // Previously mixing g.horizontal (left cell) with with_layout (right cell) offset the two
    // groups by ~4px vertically. Guards against egui layout regressions.
    #[test]
    fn bottom_bar_widgets_share_vertical_center() {
        let mut centers_y: Vec<f32> = Vec::new();
        let mut left_x: Option<f32> = None;
        let mut right_x: Option<f32> = None;
        egui::__run_test_ui(|ui| {
            Panel::bottom("action_bar_probe")
                .frame(egui::Frame::default().inner_margin(egui::Margin::symmetric(12, 10)))
                .show(ui, |s| {
                    egui::Grid::new("bb").num_columns(2).show(s, |g| {
                        g.with_layout(Layout::left_to_right(Align::Center), |h| {
                            let r1 = h.add(egui::Button::new(RichText::new("Start Encode").color(Color32::WHITE))
                                .fill(Color32::from_rgb(217, 119, 6)).min_size(Vec2::new(130.0, 32.0)));
                            centers_y.push(r1.rect.center().y);
                            left_x = Some(r1.rect.center().x);
                            let r2 = h.add(egui::Button::new("Reset").min_size(Vec2::new(64.0, 32.0)));
                            centers_y.push(r2.rect.center().y);
                        });
                        g.with_layout(Layout::right_to_left(Align::Center), |h| {
                            let r3 = h.add_enabled(true, egui::Button::new("Open Output Folder").min_size(Vec2::new(0.0, 32.0)));
                            centers_y.push(r3.rect.center().y);
                            right_x = Some(r3.rect.center().x);
                            let r4 = h.label(RichText::new("1920x1080 · 30.0 fps · 01:23:45")
                                .color(Color32::from_rgb(150, 150, 150)).line_height(Some(32.0)));
                            centers_y.push(r4.rect.center().y);
                        });
                        g.end_row();
                    });
                });
        });
        // Each layout pass appends the four widget centers in order (start, reset, open-folder, label).
        assert!(centers_y.len() >= 4, "expected at least one layout pass");
        let final_pass = &centers_y[centers_y.len() - 4..];
        let min_y = final_pass.iter().cloned().fold(f32::INFINITY, f32::min);
        let max_y = final_pass.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        assert!(max_y - min_y < 1.0,
            "bottom bar widgets not vertically aligned: min={} max={}", min_y, max_y);
        assert!(left_x.is_some() && right_x.is_some(), "missing widget rects");
        assert!(left_x.unwrap() < right_x.unwrap(), "left group should be left of right group");
    }

    #[test]
    fn probe_labels() {
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::empty());
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1200.0, 580.0)));
        let mut src = String::from("source.mp4");
        let mut out = String::from("output.mp4");
        let mut auto = false;
        let mut src_label_x = f32::NAN;
        let mut out_label_x = f32::NAN;
        let mut src_input_x = f32::NAN;
        let mut out_input_x = f32::NAN;
        run_ui_frame(&ctx, input, |ui| {
            let avail = ui.available_width();
            let label_col_w = 110.0;
            let cb_col_w = 110.0;
            let input_w = (avail - label_col_w - cb_col_w - 90.0).max(120.0);
            ui.horizontal(|h| {
                h.with_layout(egui::Layout::left_to_right(egui::Align::TOP), |inner| {
                    let l = inner.add_sized(egui::Vec2::new(label_col_w, 28.0), egui::Label::new("Source video").halign(egui::Align::Min));
                    src_label_x = l.rect.min.x;
                    inner.add_sized(egui::Vec2::new(cb_col_w, 28.0), egui::Label::new(""));
                    let t = inner.add(egui::TextEdit::singleline(&mut src).desired_width(input_w));
                    src_input_x = t.rect.min.x;
                    println!("SRC label={:?} textedit={:?} inner_max={:?}", l.rect, t.rect, inner.max_rect());
                });
            });
            ui.horizontal(|h| {
                h.with_layout(egui::Layout::left_to_right(egui::Align::TOP), |inner| {
                    let l = inner.add_sized(egui::Vec2::new(label_col_w, 28.0), egui::Label::new("Output file").halign(egui::Align::Min));
                    out_label_x = l.rect.min.x;
                    inner.add_sized(egui::Vec2::new(cb_col_w, 28.0), egui::Checkbox::new(&mut auto, "Auto-name"));
                    let t = inner.add(egui::TextEdit::singleline(&mut out).desired_width(input_w));
                    out_input_x = t.rect.min.x;
                    println!("OUT label={:?} textedit={:?} inner_max={:?}", l.rect, t.rect, inner.max_rect());
                });
            });
        });
        assert!(src_label_x < 20.0, "Source video label not flush with left margin (x={})", src_label_x);
        assert!(out_label_x < 20.0, "Output file label not flush with left margin (x={})", out_label_x);
        assert!((src_label_x - out_label_x).abs() < 1.0, "labels misaligned between rows (src={} out={})", src_label_x, out_label_x);
        assert!((src_input_x - out_input_x).abs() < 1.0, "inputs misaligned between rows (src={} out={})", src_input_x, out_input_x);
    }
}


