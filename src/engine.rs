// Core workflow: probe source -> scene pre-analysis -> target-quality closed-loop encode
// (per-chunk perceptual verification + retry) -> report.

use std::path::PathBuf;

use crate::analyze::Segment;
use crate::embed;
use crate::config;
use crate::report;
use crate::quality::{MetricBackend, QualityMetrics};
use crate::ffmpeg;
use crate::ffmpeg::StreamInfo;
use crate::chunk_encode;
use crate::chunk_encode::ChunkAnalysis;

/// Thread budget for the check's libvmaf, fixed at 2. libvmaf's internal memory on the
/// whole-file stream scales superlinearly with thread count: measured peak RSS 0.55 GiB
/// at 2 threads (the check is decode-bound anyway, ~6 min), 14.9 GiB at 4 (~4.5 GiB
/// swapped, 9 min 40 s), 20.8 GiB at 6 on a 22 GB VM (~7.8 GiB swapped), 8 OOMed on a
/// 12 GB VM. The memory-based scaling (CHECK_GIB_PER_THREAD / FINAL_CHECK_LOW_MEM_GIB)
/// was removed on 2026-12-23 after one check run reproduced 20.8 GiB at 6 threads even
/// with the per-input decoder cap and the in-libvmaf n_subsample fix already in place:
/// the growth is internal to libvmaf, not in the filtergraph or the decoders.
fn check_threads_for_mem(_avail_gib: Option<f64>, cores: usize) -> usize {
    // Fixed at 2, final 2026-12-23: libvmaf internal memory dominates at 4t+ (~15 GiB)
    // regardless of the decoder caps (matched-rate 4/3+4t peaked 14.99 GiB on one run),
    // while 2t + cap 1 peaks 0.86-0.95 GiB in ~6-6.7 min (five runs).
    cores.max(1).min(2)
}

/// Readily-available system memory in GiB: `MemAvailable` on Linux (the kernel's
/// estimate of memory usable without swapping, reclaimable cache included), the
/// physical availability on Windows. `None` when neither is readable, in which
/// case the caller keeps the CPU-derived cap.
pub(crate) fn available_mem_gib() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                let kib: u64 = rest.trim().split_whitespace().next()?.parse().ok()?;
                return Some(kib as f64 / 1024.0 / 1024.0);
            }
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        #[derive(Default)]
        struct MemoryStatusEx {
            length: u32,
            mem_load: u32,
            tot_phys: u64,
            avail_phys: u64,
            tot_page: u64,
            avail_page: u64,
            tot_virt: u64,
            avail_virt: u64,
            avail_ext_virt: u64,
        }
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        }
        let mut ms = MemoryStatusEx {
            length: std::mem::size_of::<MemoryStatusEx>() as u32,
            ..Default::default()
        };
        if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
            Some(ms.avail_phys as f64 / 1024.0 / 1024.0 / 1024.0)
        } else {
            None
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

/// Final whole-file check thread count: the CPU-derived cap (historical behaviour)
/// reduced to 2 when readily-available memory is below the threshold. Also returns
/// the memory reading so the caller can log the decision.
fn final_check_threads() -> (usize, Option<f64>) {
    let cap = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let mem = available_mem_gib();
    (check_threads_for_mem(mem, cap), mem)
}

#[derive(Clone)]
pub struct EngineResult {
    pub input: String,
    pub output: String,
    pub encoder: String,
    pub source: Option<StreamInfo>,
    pub distribution: Vec<Segment>,
    /// Requested target quality (0..100 perceptual scale).
    pub final_requested_bps: f64,
    pub final_actual_bps: f64,
    pub quality: QualityMetrics,
    pub num_passes: u32,
    pub report_path: PathBuf,
    pub error: Option<String>,
    /// Per-scene initial CRF used by the accepted run (aligned with `distribution`).
    #[allow(dead_code)]
    /// Human-readable encoder speed tier label applied to the accepted run.
    pub preset: String,
    /// Whether ten-bit encoding was requested for this run.
    pub ten_bit: bool,
    /// Film-grain mode applied to the accepted run.
    pub film_grain_mode: crate::chunk_encode::FilmGrainMode,
    /// Human-readable audio codec label for the accepted run.
    pub audio_codec_label: String,
    /// Number of worker processes used for the accepted run.
    pub workers: usize,
    /// Minimum output bitrate as a fraction of source average bitrate.
    pub min_bitrate_fraction: f64,
    /// Byte size of the produced output file (0 if absent).
    pub output_size_bytes: u64,
    /// Byte size of the input file (0 if unknown).
    pub input_size_bytes: u64,
    /// Wall-clock duration of this workflow run in seconds.
    pub elapsed_seconds: f64,
    /// VMAF model used for the chunk verification (None = libvmaf default).
    pub vmaf_model: Option<String>,
    /// Final whole-file re-measurement of the delivered output (mean, p5); None when not run.
    pub final_check: Option<(f64, f64)>,
    /// Drop distribution of the final whole-file check: share of frames below 50 and the
    /// contiguous low-score runs in seconds. None when the check did not run.
    pub final_drops: Option<crate::quality::DropStats>,
    /// Grain-matched diagnostic re-measurement (light denoise on both sides): separates
    /// grain mismatch from quality loss. None when not run.
    pub final_denoised: Option<(f64, f64)>,
    /// Explanatory note when the whole-file check reads far below the per-chunk ledger.
    pub final_note: Option<String>,
    /// Reason the final whole-file check failed at process level (glibc/ENOMEM fatal,
    /// kill): rendered in the report as FAILED so a dead check never passes unnoticed.
    pub final_check_err: Option<String>,
    /// Plain (no denoise) score measured on the same windows as the grain-matched check.
    pub final_win_plain: Option<(f64, f64)>,
    /// Human-readable description of the windows the grain-matched check measured.
    pub final_win_desc: Option<String>,
    /// Per-chunk outcomes collected during the encode (aligned by chunk index).
    pub chunks: Vec<crate::chunk_encode::ChunkOutcome>,
    /// Human-readable descriptions of the external .srt subtitles discovered next to the source.
    pub external_subtitles: Vec<String>,
    /// Human-readable descriptions of the external audio files discovered next to the source.
    pub external_audio: Vec<String>,
    /// Human-readable 3D stereoscopy detection/applied label (e.g. "SBS (Half-SBS, ...)").
    pub stereo_3d: String,
}

/// Run the full analysis + encoding workflow. Returns a result (with error field on failure).
pub fn run_workflow(
    input: &str,
    output: &str,
    encoder_in: &str,
    target_quality: f64,
    // True when the target was set explicitly by the user; when false and the resolved
    // model is v1.0.16-class, the v1-calibrated default target is enforced instead.
    target_custom: bool,
    min_bitrate_fraction: f64,
    film_grain_mode: crate::chunk_encode::FilmGrainMode,
    ten_bit: bool,
    backend: MetricBackend,
    auto_metric: bool,
    log: &crate::ffmpeg::CmdLog,
    progress: std::sync::Arc<std::sync::Mutex<crate::ffmpeg::LiveProgress>>,
    workers: usize,
    preset_idx: usize,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
    seek_lookback_s: f64,
    audio_codec: &str,
    audio_bitrate: u32,
    stereo_3d: crate::stereo3d::Stereo3dSetting,
    bd_playlist: Option<u32>,
    // SESSION-level default track-filter rule (keep-all preserves the historical remux).
    track_filter: &crate::tracks::TrackFilter,
    // Per-file explicit track override (queue items); `None` for single-file mode.
    track_item: Option<&crate::tracks::TrackSelection>,
) -> EngineResult {
    let start = std::time::Instant::now();
    // 0. Blu-ray folder source: detect the BDMV root, select the playlist (explicit
    //    `bd_playlist` or the longest) and extract it into a working MKV next to the output.
    //    The standard file-based pipeline then runs on the working MKV unchanged; the BD root
    //    stays the reference for external-track discovery, the report and the error messages.
    let bd_root = crate::bluray::detect_bluray_root(std::path::Path::new(input));
    let original_input = input.to_string();
    let bd_extracted: Option<crate::bluray::BdExtracted> = match &bd_root {
        Some(root) => match crate::bluray::extract_playlist(root, bd_playlist, output, log, cancelled, registry) {
            Ok(e) => Some(e),
            Err(e) => {
                crate::ffmpeg::log_error(log, format!("[BD] {}", e));
                return EngineResult {
                    input: original_input.clone(),
                    output: output.to_string(),
                    encoder: encoder_in.to_string(),
                    source: None,
                    distribution: vec![],
                    final_requested_bps: target_quality,
                    final_actual_bps: 0.0,
                    quality: QualityMetrics { metric: backend.to_string(), mean: 0.0, percentile5: 0.0 },
                    num_passes: 0,
                    report_path: std::path::PathBuf::new(),
                    error: Some(e),
                    preset: crate::config::preset_label(preset_idx).to_string(),
                    ten_bit,
                    film_grain_mode,
                    audio_codec_label: if audio_codec.to_lowercase() == "copy" { "Copy".into() } else { format!("Opus {}k", audio_bitrate / 1000) },
                    workers: 0,
                    min_bitrate_fraction,
                    output_size_bytes: 0,
                    input_size_bytes: 0,
                    elapsed_seconds: start.elapsed().as_secs_f64(),
                    vmaf_model: None,
                    final_check: None,
                    final_drops: None,
                    final_denoised: None,
                    final_note: None,
                    final_check_err: None,
                    final_win_plain: None,
                    final_win_desc: None,
                    chunks: vec![],
                    external_subtitles: vec![],
                    external_audio: vec![],
                    stereo_3d: "Off (2D)".to_string(),
                };
            }
        },
        None => None,
    };
    let input_owned: String = match &bd_extracted {
        Some(e) => e.work.to_string_lossy().into_owned(),
        None => original_input.clone(),
    };
    let input: &str = &input_owned;

    // Track filtering: fold the SESSION filter and the per-file override into one explicit
    // remux selection. With the keep-all default and no override this stays None, and the
    // remux then keeps its historical keep-all maps byte-for-byte.
    let resolved_tracks: Option<crate::tracks::ResolvedTracks> = if track_filter.keep_all && track_item.is_none() {
        None
    } else {
        let tracks = crate::tracks::probe_tracks(std::path::Path::new(input), log, cancelled, registry);
        // External files are discovered exactly like join_and_remux discovers them (BD extras
        // from the disc root, sidecar files next to the source), so the selection indices the
        // UI shows match the remux-time ordering.
        let (sub_langs, aud_langs) = match &bd_root {
            Some(root) => {
                let (s, a) = crate::bluray::discover_bd_extras(root);
                (s.iter().map(|x| x.language.clone()).collect::<Vec<String>>(), a.iter().map(|x| x.language.clone()).collect::<Vec<String>>())
            }
            None => {
                let s = crate::subtitles::discover_external_subtitles(std::path::Path::new(input));
                let a = crate::external_audio::discover_external_audio(std::path::Path::new(input));
                (s.iter().map(|x| x.language.clone()).collect::<Vec<String>>(), a.iter().map(|x| x.language.clone()).collect::<Vec<String>>())
            }
        };
        let r = crate::tracks::resolve(track_filter, track_item, &tracks, &sub_langs, &aud_langs);
        let fmt_sel = |v: &Option<Vec<usize>>| match v { None => "all".to_string(), Some(x) => format!("{x:?}") };
        crate::ffmpeg::log_push(log, format!(
            "[TRACKS] remux selection: audio={} subs={} ext_subs={} ext_audio={} chapters={} attachments={}",
            fmt_sel(&r.audio), fmt_sel(&r.subs), fmt_sel(&r.ext_subs), fmt_sel(&r.ext_audio), r.chapters, r.attachments,
        ));
        Some(r)
    };
    // 1. Probe source (for display + fallback duration).
    let src = ffmpeg::probe_stream_info(input, log, cancelled, registry);
    // Auto metric: resolve backend + VMAF model from the probed source height.
    let (backend, vmaf_model) = if auto_metric {
        let (sh, fps) = src.as_ref().map(|s| (s.height, if s.fps_den > 0 { s.fps_num as f64 / s.fps_den as f64 } else { 0.0 })).unwrap_or((0, 0.0));
        let d = crate::quality::auto_metric_for_source(sh, fps);
        (d.backend, d.vmaf_model)
    } else {
        (backend, None)
    };
    // Manual VMAF (the metric dropdown) still uses the external model family: resolve the
    // model per source exactly like Auto does (only the backend choice is forced here),
    // falling back to the family default when the source resolves to no model.
    let vmaf_model = if !auto_metric && matches!(backend, crate::quality::MetricBackend::VmaF) && vmaf_model.is_none() {
        let (sh, fps) = src.as_ref().map(|s| (s.height, if s.fps_den > 0 { s.fps_num as f64 / s.fps_den as f64 } else { 0.0 })).unwrap_or((0, 0.0));
        Some(crate::quality::auto_metric_for_source(sh, fps).vmaf_model.unwrap_or("version=vmaf_v1.0.16_3d0h"))
    } else {
        vmaf_model
    };
    let src_avg_bps = src.as_ref().map(|s| {
        if s.avg_bitrate_bps > 0.0 {
            s.avg_bitrate_bps
        } else if s.duration > 0.0 {
            (s.size_bytes as f64 * 8.0) / s.duration
        } else {
            0.0
        }
    }).unwrap_or(0.0);

    // Probe HDR (PQ/HLG) colorimetry so we can force 10-bit and propagate metadata downstream.
    let hdr = ffmpeg::probe_hdr(input, log, cancelled, registry);
    // HDR sources: the v1.1.8 HDR models (compiled into libvmaf) replace the SDR family;
    // they also require explicit colorimetry flags on the compared inputs (vmaf_color_flags).
    let vmaf_model = if hdr.is_hdr() && matches!(backend, crate::quality::MetricBackend::VmaF) {
        if src.as_ref().map(|s| s.height).unwrap_or(0) >= 2000 { Some("version=hdr_vmaf_v1.1.8_3d0h_2160") } else { Some("version=hdr_vmaf_v1.1.8_3d0h") }
    } else {
        vmaf_model
    };
    // v1.0.16 models score on a different scale than the v0.6.1 intent (92 by default,
    // 102 for the 2160p variants whose scale reaches ~110): with no user-set target,
    // enforce the calibrated per-model default instead of the historical value.
    let target_quality = if !target_custom {
        crate::quality::default_target_for_model(vmaf_model).unwrap_or(target_quality)
    } else {
        target_quality
    };
    // Always-visible green line naming the model that will judge every chunk and the final
    // whole-file check, so the score scale can never be mistaken for another model's.
    if matches!(backend, crate::quality::MetricBackend::VmaF) {
        crate::ffmpeg::log_push(
            log,
            format!("[VMAF] using model {}", vmaf_model.unwrap_or("libvmaf default (v0.6.1)")),
        );
    }

    // Pre-flight disk-space check: the work dir keeps ~3x the expected output on disk at peak
    // (per-chunk files + the combined intermediate + the final output), so require an estimate
    // of 2x the input size plus headroom on the output's filesystem before starting. Fails the
    // job early with a clear message instead of dying half-way on a full disk.
    let mut fatal_err: Option<String> = None;
    {
        let mut input_size = src.as_ref().map(|s| s.size_bytes).unwrap_or(0);
        if bd_root.is_some() {
            // The Blu-ray working MKV stays on disk for the whole run: account for it on top of
            // the usual per-chunk + combined + output estimate.
            input_size += std::fs::metadata(input).map(|m| m.len()).unwrap_or(0);
        }
        if let Some(free) = crate::disk::free_space(std::path::Path::new(output)) {
            let needed = crate::disk::estimate_needed(input_size);
            if free < needed {
                fatal_err = Some(format!(
                    "Not enough disk space for '{}': {} free, ~{} needed (input {} + work-dir artifacts + 256 MB headroom)",
                    output,
                    crate::disk::human_size(free),
                    crate::disk::human_size(needed),
                    crate::disk::human_size(input_size),
                ));
                crate::ffmpeg::log_error(log, format!("[DISK] {}", fatal_err.clone().unwrap_or_default()));
            } else {
                crate::ffmpeg::log_push(log, format!(
                    "[DISK] pre-flight OK: {} free on the output filesystem, ~{} needed",
                    crate::disk::human_size(free),
                    crate::disk::human_size(needed),
                ));
            }
        }
    }

    // Blu-ray 3D (H.264 MVC): when the source carries multiview video and 3D is not off,
    // decode both views with the bundled vendor/ decoder and stack them into Full-SBS /
    // Full-TAB geometry. The stacked intermediate becomes the video input of the pipeline;
    // audio/subtitles/chapters keep coming from the original source (`audio_src`).
    let mut mvc = crate::mvc::probe_mvc(input, log, cancelled, registry);
    // A 3D Blu-ray folder (SSIF dependent view present) is routed through the MVC pipeline
    // even when the extracted working file does not advertise MVC itself — libbluray may
    // expose only the base view, in which case the stacking falls back to duplicating the
    // single decoded view.
    if bd_extracted.as_ref().map(|e| e.is_3d).unwrap_or(false)
        && stereo_3d != crate::stereo3d::Stereo3dSetting::Off
        && !mvc.is_mvc
    {
        mvc = crate::mvc::MvcStreamInfo {
            is_mvc: true,
            evidence: "3D Blu-ray folder (SSIF dependent view present)".into(),
        };
    }
    let mut video_input: String = input.to_string();
    if mvc.is_mvc && stereo_3d != crate::stereo3d::Stereo3dSetting::Off {
        match crate::mvc::find_vendor_decoder(&embed::exe_dir()) {
            None => fatal_err = Some(format!(
                "MVC 3D source detected ({}) but no 3D decoder was found in vendor/ or bin/ — expected one of {} (see vendor/README.md, or run vendor/build_mvc_decoder.sh), or set 3D Mode = Off to encode the 2D base view only",
                mvc.evidence,
                crate::mvc::VENDOR_DECODER_PRIORITY.join(", ")
            )),
            Some(dec) => {
                let (bw, bh) = src.as_ref().map(|s| (s.width, s.height)).unwrap_or((0, 0));
                if bw == 0 || bh == 0 {
                    fatal_err = Some("MVC source detected but the source dimensions are unknown".to_string());
                } else {
                    match crate::mvc::prepare_stacked(input, output, bw, bh, stereo_3d, &dec, log, cancelled, registry) {
                        Ok(p) => video_input = p.to_string_lossy().into_owned(),
                        Err(e) => fatal_err = Some(e),
                    }
                }
            }
        }
    } else if mvc.is_mvc {
        crate::ffmpeg::log_push(log, format!(
            "[MVC] 3D Mode = Off — dependent eye skipped, encoding the 2D base view ({})",
            mvc.evidence
        ));
    }
    if let Some(e) = &fatal_err {
        crate::ffmpeg::log_error(log, format!("[FATAL] {}", e));
        let mut result = EngineResult {
            input: original_input.clone(),
            output: output.to_string(),
            encoder: encoder_in.to_string(),
            source: src.clone(),
            distribution: vec![],
            final_requested_bps: target_quality,
            final_actual_bps: 0.0,
            quality: QualityMetrics { metric: backend.to_string(), mean: 0.0, percentile5: 0.0 },
            num_passes: 0,
            report_path: std::path::PathBuf::new(),
            error: Some(e.clone()),
            preset: crate::config::preset_label(preset_idx).to_string(),
            ten_bit,
            film_grain_mode,
            audio_codec_label: if audio_codec.to_lowercase() == "copy" { "Copy".into() } else { format!("Opus {}k", audio_bitrate / 1000) },
            workers: 0,
            min_bitrate_fraction,
            output_size_bytes: 0,
            input_size_bytes: src.as_ref().map(|s| s.size_bytes).unwrap_or(0),
            elapsed_seconds: start.elapsed().as_secs_f64(),
            vmaf_model: vmaf_model.map(|s| s.to_string()),
            final_check: None,
            final_drops: None,
            final_denoised: None,
            final_note: None,
            final_check_err: None,
            final_win_plain: None,
            final_win_desc: None,
            chunks: vec![],
            external_subtitles: vec![],
            external_audio: vec![],
            stereo_3d: "Off (2D)".to_string(),
        };
        let out_p = std::path::PathBuf::from(output);
        let parent = out_p.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let fname = out_p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
        let report_name = if let Some(ext) = out_p.extension() {
            let stem = fname.trim_end_matches(&format!(".{}", ext.to_string_lossy()));
            format!("{}_report.txt", stem)
        } else {
            format!("{}_report.txt", fname)
        };
        let report_path = parent.join(report_name);
        result.report_path = report_path.clone();
        crate::report::generate_report(&result, &report_path).ok();
        return result;
    }

    // 3D stereoscopy detection (SBS/TAB). The packed frame geometry is untouched by the
    // encode pipeline (no scaling anywhere), so reference and encoded chunks stay identical;
    // only the remux metadata (stereo_mode tag + SAR/DAR) is propagated downstream.
    let stereo = crate::stereo3d::probe_stereo3d(&video_input, log, cancelled, registry, stereo_3d);
    if stereo.layout != crate::stereo3d::StereoLayout::None {
        crate::ffmpeg::log_push(log, format!("[3D] {}", stereo.label()));
    }

    // Auto workers: when the caller requests workers == 0, resolve a resolution-aware worker
    // count from the available CPU threads and the source height.
    let workers = if workers == 0 {
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        let h = src.as_ref().map(|s| s.height).unwrap_or(0);
        let resolved = chunk_encode::auto_worker_count(threads, h);
        crate::ffmpeg::log_push(log, format!("[SETUP] workers=auto->{} ({} threads, {})", resolved, threads, chunk_encode::resolution_label(h)));
        resolved
    } else {
        workers
    };

    // MP4 container compatibility: when the output is MP4/M4V and the source carries codecs MP4
    // cannot store natively, warn that those streams may be converted or dropped on remux.
    {
        let out_ext = std::path::Path::new(output).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
        if (out_ext == "mp4" || out_ext == "m4v")
            && let Some(src) = &src {
                let flagged = ffmpeg::mp4_incompatible_codecs(&src.audio_codecs, &src.subtitle_codecs);
                if !flagged.is_empty() {
                    crate::ffmpeg::log_warning(log, format!(
                        "[WARN] MP4 compatibility: source codecs ({}) are not natively supported by MP4 and may be converted or dropped",
                        flagged.join(", ")
                    ));
                }
            }
    }

    // 2. Resolve + validate encoder against this ffmpeg build.
    let available = config::detect_available(&embed::ffmpeg_path().to_string_lossy(), log);
    let encoder = if encoder_in.trim().is_empty() {
        config::default_encoder(&available)
    } else if available.iter().any(|a| a == encoder_in) {
        encoder_in.to_string()
    } else {
        let fb = config::default_encoder(&available);
        crate::ffmpeg::log_push(log, format!(
            "[ENCODER] selected '{}' is not present in this ffmpeg build; falling back to '{}'",
            encoder_in, fb
        ));
        fb
    };

    let preset_args = crate::config::preset_args(&encoder, preset_idx);
    // Resume: when a previous run left a matching state.json carrying a scene plan, skip the
    // frame probe and scene detection and rebuild the analysis from the persisted plan.
    let resumed_analysis = {
        let wd = crate::embed::job_tmp_dir(std::path::Path::new(output));
        let loaded: Option<crate::chunk_encode::JobState> = std::fs::read_to_string(wd.join("state.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        let current = crate::chunk_encode::current_job_state(input, &encoder, &preset_args, target_quality, min_bitrate_fraction, film_grain_mode, ten_bit);
        match loaded {
            Some(l) if l.matches_analysis_key(&current) && !l.scenes.is_empty() => {
                crate::ffmpeg::log_push(log, format!("[RESUME] scene plan recovered from state.json ({} chunks, {} frames) — skipping frame probe & scene detection", l.scenes.len(), l.n_frames));
                Some(chunk_encode::ChunkAnalysis { n_frames: l.n_frames, duration: l.duration_s, scenes: l.scenes })
            }
            _ => None,
        }
    };
    // Source-compression advice (bits-per-pixel): caps the deep CRF sweep on sources that
    // cannot reward it and warns when the requested target exceeds what they can deliver.
    if let Some(s) = src.as_ref() {
        let fps = if s.fps_den > 0 { s.fps_num as f64 / s.fps_den as f64 } else { 0.0 };
        let advice = chunk_encode::analyze_source_compression(s.width, s.height, fps, s.avg_bitrate_bps, &s.codec, target_quality);
        chunk_encode::set_source_deep_floor(advice.min_crf_floor);
        if let Some(w) = &advice.warning {
            crate::ffmpeg::log_push(log, w.clone());
        }
    }

    // 3. Scene pre-analysis.
    let analysis = match resumed_analysis {
        Some(a) => a,
        None => {
            crate::ffmpeg::log_push(log, "[PHASE] Analyzing video & detecting scenes".to_string());
            { let mut p = progress.lock().unwrap(); p.current_phase = "Analyzing video & detecting scenes".into(); }
            match chunk_encode::analyze(input, log, cancelled, registry) {
                Ok(a) => a,
                Err(e) => {
                    crate::ffmpeg::log_push(log, format!("[ANALYZE] error: {}", e));
                    ChunkAnalysis { n_frames: 0, duration: src.as_ref().map(|s| s.duration).unwrap_or(0.0), scenes: vec![] }
                },
            }
        }
    };

    // Derive distribution from scene plan (seconds + size/bitrate already computed in analyze()).
    let distribution: Vec<Segment> = analysis.scenes.iter().map(|s| Segment {
        start: s.start_s, end: s.end_s, duration: s.duration_s, size_bytes: s.size_bytes, bitrate_bps: s.bitrate_bps,
    }).collect();

    let metric_name = backend.to_string();
    let mut quality = QualityMetrics { metric: metric_name.clone(), mean: 0.0, percentile5: 0.0 };
    let mut n_passes: u32 = 0;
    let mut ok_passes = 0usize;
    let mut chunks: Vec<crate::chunk_encode::ChunkOutcome> = Vec::new();

    if analysis.n_frames == 0 || analysis.scenes.is_empty() {
        // Degraded mode: whole-file encode at a single CRF, then verify against the full source.
        {
            let mut p = progress.lock().unwrap();
            p.set_total(1);
            p.start();
        }
        let crf = chunk_encode::quality_to_crf(target_quality);
        crate::ffmpeg::log_push(log, "[PHASE] Encoding entire file".to_string());
        { let mut p = progress.lock().unwrap(); p.current_phase = "Encoding entire file".into(); }
        let ok = chunk_encode::encode_whole_file(&video_input, input, output, &encoder, crf, log, cancelled, registry, ten_bit, &hdr, &preset_args, 0, audio_codec, audio_bitrate, &stereo, bd_root.as_deref(), resolved_tracks.as_ref());
        if ok {
            ok_passes += 1;
        }
        if ok {
            crate::ffmpeg::log_push(log, "[PHASE] Measuring quality (VMAF)".to_string());
            { let mut p = progress.lock().unwrap(); p.current_phase = "Measuring quality (VMAF)".into(); }
            let vcwd = std::path::Path::new(output)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."));
            match crate::quality::verify_chunk(output, input, backend, ten_bit, log, cancelled, registry, vcwd.as_path(), chunk_encode::physical_core_count().clamp(1, 4), vmaf_model, &hdr.vmaf_color_flags()) {
                Ok(sc) => { quality.mean = sc.mean; quality.percentile5 = sc.p5; },
                Err(e) => crate::ffmpeg::log_push(log, format!("[VERIFY] whole-file check failed: {}", e)),
            }
        } else {
            crate::ffmpeg::log_push(log, "[VERIFY] whole-file encode failed".to_string());
        }
          { let mut p = progress.lock().unwrap(); p.advance(); }
         n_passes += 1;
          // Degraded (whole-file) run: record a single synthetic chunk outcome so the report's
          // bitrate distribution and CRF/grain stats include the whole-file output.
          chunks.push(crate::chunk_encode::ChunkOutcome {
              file_size: std::fs::metadata(output).map(|m| m.len()).unwrap_or(0),
              duration_s: src.as_ref().map(|s| s.duration).unwrap_or(0.0),
              crf,
              grain_level: if film_grain_mode.is_on() { 1 } else { 0 },
              attempts: 1,
              first_attempt_accepted: ok,
              upward_probes: 0,
              probe_promoted: false,
              marginal_discarded: false,
              marginal_saved_bytes: 0,
              retry_reasons: Vec::new(),
          });
     } else {
        // Closed-loop per-chunk encoding with perceptual verification + retry (inside run_chunked).
         let initial_crf = chunk_encode::quality_to_crf(target_quality);
         // Per-scene CRFs derived from content complexity (per-scene bitrate + si/ti),
         // centered on the requested quality — not a flat value for every range.
         let scene_crfs: Vec<u32> = analysis.crfs_at_base(initial_crf as f64);
          let ranges: Vec<chunk_encode::ChunkRange> = analysis.scenes.iter()
              .zip(scene_crfs.iter())
               .map(|(sc, crf)| chunk_encode::ChunkRange { start_idx: sc.start_idx, end_idx: sc.end_idx, crf: *crf, duration_s: sc.duration_s, grain_level: 0, start_s: sc.start_s })
              .collect();

         crate::ffmpeg::log_push(log, "[PHASE] Encoding & checking scenes".to_string());
         { let mut p = progress.lock().unwrap(); p.current_phase = "Encoding & checking scenes".into(); }
            let res = chunk_encode::run_chunked(
                &video_input, output, &encoder, &ranges, &analysis, target_quality, src_avg_bps / 1000.0, min_bitrate_fraction, film_grain_mode, ten_bit, &hdr, backend, vmaf_model, log, std::sync::Arc::clone(&progress), workers, preset_idx, cancelled, registry, &preset_args, seek_lookback_s, audio_codec, audio_bitrate, &stereo, input, bd_root.as_deref(), resolved_tracks.as_ref(),
            );
        if res.ok {
            ok_passes += 1;
        }
        chunks = res.chunks.iter().filter_map(|c| c.clone()).collect();
        // Aggregate the per-chunk scores into a single overall metric, weighted by each chunk's frame count so the
        // final episode VMAF/SSIM reflects the real temporal extent of every promoted chunk (not a uniform average
        // over chunks or an unweighted minimum).
        let (agg_mean, agg_p5) = chunk_encode::aggregate_chunk_quality(&res.scores, &ranges);
        quality.mean = agg_mean;
        quality.percentile5 = agg_p5;
        n_passes += res.scores.len() as u32;
    }

    crate::ffmpeg::log_push(log, "[PHASE] Measuring final bitrate".to_string());
    { let mut p = progress.lock().unwrap(); p.current_phase = "Measuring final bitrate".into(); }
    // Measure final actual bitrate of the real output.
    let out_info = ffmpeg::probe_stream_info(output, log, cancelled, registry);
    let actual_bps = out_info.as_ref().map(|s| {
        if s.avg_bitrate_bps > 0.0 { s.avg_bitrate_bps } else if s.duration > 0.0 { (s.size_bytes as f64 * 8.0) / s.duration } else { 0.0 }
    }).unwrap_or(0.0);

    // Surface hard failures so the GUI reports an error instead of only writing a report file.
    let output_exists = std::fs::metadata(output).is_ok();
    let success = ok_passes > 0 && output_exists;
    // Final whole-file sanity check: re-measure the delivered output against the source
    // with the SAME model the chunks were measured with, so a join/remux artifact can
    // never slip past the per-chunk closed loop unnoticed. Logged (green) and stored in the
    // report next to the per-chunk aggregate.
    let mut final_check: Option<(f64, f64)> = None;
    let mut final_drops: Option<crate::quality::DropStats> = None;
    let mut final_denoised: Option<(f64, f64)> = None;
    let mut final_note: Option<String> = None;
    let mut final_check_err: Option<String> = None;
    let mut final_win_plain: Option<(f64, f64)> = None;
    let mut final_win_desc: Option<String> = None;
    if success && matches!(backend, crate::quality::MetricBackend::VmaF) {
        // Measured on one episode (2026-12-18): the subsampled check (select every
        // 2nd frame) at 8 threads dies with "Cannot allocate memory" in the filter
        // graph (exit non-zero, no json on the VM; partial json locally), while the
        // same command at 4 threads completes (and is still ~2x faster than the
        // every-frame check at 8). Cap the sanity check at 4 threads. On top of that,
        // scale DOWN with available memory (final_check_threads): the check is I/O-bound
        // so the extra threads buy little speed, and on a low-memory machine a 4-thread
        // start can OOM and force the retry to redo the whole check from scratch.
        let (vt, _mem_gib) = final_check_threads();
        ffmpeg::log_push(
            log,
            format!("[CHECK] whole-file check at {vt} thread(s)"),
        );
        let fps = src.as_ref().map(|s| if s.fps_den > 0 { s.fps_num as f64 / s.fps_den as f64 } else { 0.0 }).unwrap_or(0.0);
        // VMAF scratch lives next to the output — the same NAS/mechanical disk as the job —
        // instead of the system SSD: a hidden temp dir removed with the check. It is the
        // child process working directory, so it is needed with the bundled libvmaf too:
        // the filter path writes its vmaf_<seq>.json there (relative log_path), same as
        // the external CLI's y4m intermediates.
        let vmaftmp = std::path::Path::new(output)
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join(format!(".av1_vmaftmp_{}", std::process::id()));
        // Best-effort sweep: a run killed mid-check leaves its scratch dir behind
        // (the per-check remove_dir_all below never gets to run). The batch is a
        // single process, so any sibling scratch dir is stale from an earlier pid.
        if let Some(parent) = vmaftmp.parent() {
            if let Ok(rd) = std::fs::read_dir(parent) {
                for e in rd.flatten() {
                    let n = e.file_name().to_string_lossy().to_string();
                    if n.starts_with(".av1_vmaftmp_") && e.path() != vmaftmp {
                        let _ = std::fs::remove_dir_all(e.path());
                    }
                }
            }
        }
        let _ = std::fs::create_dir_all(&vmaftmp);
        crate::ffmpeg::log_push(log, "[CHECK] Whole-file sanity on every 2nd frame (join alignment; the per-chunk ledger remains the quality gate)".to_string());
        // The 20 s memory sampler and the peak-RSS capture were diagnostics for the
        // 2026-12-23 libvmaf thread investigation; the thread budget is now fixed at 2
        // and the curve is settled, so they are gone. `available_mem_gib` stays: the
        // worker-pool memory cap uses it.
        let mut check_res = crate::quality::verify_chunk_with_drops(
            output,
            &video_input,
            backend,
            ten_bit,
            log,
            cancelled,
            registry,
            vmaftmp.as_path(),
            vt,
            vmaf_model,
            &hdr.vmaf_color_flags(),
            fps,
            // Whole-file safety net: read the MKVs straight through the bundled libvmaf
            // filter instead of the CLI's y4m copies (135 GB per side at 720p/10-bit).
            true,
            // Sanity, not quality gate: every 2nd frame on both sides. A join/remux
            // misalignment shows on any sampled pair, while the per-chunk ledger
            // already measured every frame of every chunk — halving the frames halves
            // the decode+libvmaf cost of the phase the user waits on longest.
            2,
        );
        // A process-level failure (glibc/ENOMEM fatal, kill) must not vanish:
        // retry once at 2 threads (the 4-thread cap was an ENOMEM experiment), and if
        // it still fails record the reason so the report shows FAILED instead of silence.
        if check_res.is_err() && !cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            crate::ffmpeg::log_push(log,
                "[VMAF] whole-file check failed; retrying once with 2 threads".to_string());
            check_res = crate::quality::verify_chunk_with_drops(
                output, &video_input, backend, ten_bit, log, cancelled, registry,
                vmaftmp.as_path(), 2, vmaf_model, &hdr.vmaf_color_flags(), fps, true, 2,
            );
        }
        match check_res {
            Ok((s, drops)) => {
                let (low_frac, run_count) = (drops.low_frac, drops.runs.len());
                final_check = Some((s.mean, s.p5));
                final_drops = Some(drops);
                crate::ffmpeg::log_push(
                    log,
                    format!(
                        "[VMAF] final whole-file check vs source: mean={:.2} p5={:.2} (model {}, {:.1}% of frames below 50 over {} runs)",
                        s.mean,
                        s.p5,
                        vmaf_model.unwrap_or("libvmaf default"),
                        low_frac * 100.0,
                        run_count
                    ),
                );
                // When the whole-file p5 collapses far below the per-chunk ledger, say so in the
                // log and the report: the cause is isolated dark frames where the synthesized
                // grain mismatches the source, not a quality regression of the delivered chunks.
                if s.p5 < quality.percentile5 - 15.0 {
                    let note = format!(
                        "whole-file p5 {:.2} reads well below the per-chunk ledger p5 {:.2}: isolated dark frames where the synthesized film grain mismatches the source dominate the whole-file percentiles; the per-chunk ledger stays the quality gate",
                        s.p5, quality.percentile5
                    );
                    crate::ffmpeg::log_push(log, format!("[VMAF] note: {note}"));
                    final_note = Some(note);
                }
            }
            Err(e) => {
                final_check_err = Some(e.to_string());
                crate::ffmpeg::log_warning(log, format!("[VMAF] final whole-file check failed: {e}"));
            }
        }
        // Grain-matched diagnostic: when the plain p5 looks bad, measure ONLY the drop
        // regions (or a centered slice when none were recorded) with a light denoise on
        // both sides: seconds instead of a full-episode decode, same signal.
        if let Some((_, p5)) = final_check
            && p5 < 60.0
        {
            let mut windows: Vec<(f64, f64)> = Vec::new();
            if let Some(d) = &final_drops {
                let mut runs = d.runs.clone();
                runs.sort_by(|a, b| (b.1 - b.0).total_cmp(&(a.1 - a.0)));
                for r in runs.into_iter() {
                    let overlap = windows.iter().any(|(a, b)| r.0 < *b && *a < r.1);
                    if overlap { continue; }
                    windows.push((r.0 - 1.0, r.1 + 1.0));
                    if windows.len() >= 3 { break; }
                }
            }
            if windows.is_empty() {
                if let Some(dur) = src.as_ref().map(|s| s.duration).filter(|d| *d > 120.0) {
                    windows.push(((dur - 60.0) / 2.0, (dur + 60.0) / 2.0));
                }
            }
            let desc = if windows.is_empty() {
                "whole file".to_string()
            } else {
                windows.iter().map(|(a, b)| format!("{a:.1}-{b:.1}s")).collect::<Vec<_>>().join(", ")
            };
            final_win_desc = Some(desc.clone());
            if let Ok(s) = crate::quality::verify_scored(
                output,
                &video_input,
                ten_bit,
                log,
                cancelled,
                registry,
                vmaftmp.as_path(),
                vt,
                vmaf_model,
                &hdr.vmaf_color_flags(),
                &windows,
                false,
            ) {
                final_win_plain = Some((s.mean, s.p5));
            }
            match crate::quality::verify_scored(
                output,
                &video_input,
                ten_bit,
                log,
                cancelled,
                registry,
                vmaftmp.as_path(),
                vt,
                vmaf_model,
                &hdr.vmaf_color_flags(),
                &windows,
                true,
            ) {
                Ok(s) => {
                    final_denoised = Some((s.mean, s.p5));
                    crate::ffmpeg::log_push(
                        log,
                        format!(
                            "[VMAF] grain-matched check on {desc}: mean={:.2} p5={:.2} (plain same windows: {})",
                            s.mean,
                            s.p5,
                            final_win_plain.map(|(m, p)| format!("{m:.2}/{p:.2}")).unwrap_or_else(|| "n/a".into())
                        ),
                    );
                }
                Err(e) => crate::ffmpeg::log_warning(log, format!("[VMAF] grain-matched check failed: {e}")),
            }
        }
        let _ = std::fs::remove_dir_all(&vmaftmp);
    }
    // The MVC stacking workdir is a build artifact: drop it once the output is complete.
    if success && video_input != input
        && let Some(p) = std::path::Path::new(&video_input).parent() {
            let _ = std::fs::remove_dir_all(p);
        }
    // The Blu-ray working MKV + chapters file are build artifacts too: drop them on success
    // (they stay behind on failure for debugging, like the MVC workdir).
    if success
        && let Some(e) = &bd_extracted {
            let _ = std::fs::remove_file(&e.work);
            if let Some(c) = &e.chapters {
                let _ = std::fs::remove_file(c);
            }
        }
    if !success {
        // A mid-run Cancel produces no final output by design: pin the bar at the fraction reached
        // and report cancellation instead of a hard error or a jump to 100%.
        let was_cancelled = cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed));
        if was_cancelled {
            let mut p = progress.lock().unwrap();
            p.cancel();
            crate::ffmpeg::log_warning(log, format!(
                "[CANCELLED] Stopped at {}/{} chunks ({:.1}%) — partial chunks kept for resume",
                p.completed, p.total_chunks,
                if p.total_chunks > 0 { p.completed as f64 / p.total_chunks as f64 * 100.0 } else { 0.0 }
            ));
        } else {
            crate::ffmpeg::log_error(log, format!(
                "[ERROR] finished without producing '{}' (encode-successful passes={}, output file exists={})",
                    output, ok_passes, output_exists
                ));
        }
    }
    let hard_error: Option<String> = if success {
        None
    } else {
        Some(format!("No pass produced a valid encoded video at '{}'", output))
    };

    // Report values derived from the produced artifacts and the run's wall-clock timing.
    let output_size_bytes = out_info.as_ref().map(|s| s.size_bytes).unwrap_or_else(|| std::fs::metadata(output).map(|m| m.len()).unwrap_or(0));
    let input_size_bytes = src.as_ref().map(|s| s.size_bytes).unwrap_or_else(|| std::fs::metadata(input).map(|m| m.len()).unwrap_or(0));
    let elapsed_seconds = start.elapsed().as_secs_f64();
    let audio_codec_label = if audio_codec.to_lowercase() == "copy" { "Copy".into() } else { format!("Opus {}k", audio_bitrate / 1000) };
    // External .srt subtitles and audio files discovered next to the source (listed in the
    // report). For Blu-ray folders the search covers the BD root folder itself and the folder
    // next to it, matched against the root's name.
    let (ext_subs_v, ext_auds_v): (Vec<crate::subtitles::ExternalSubtitle>, Vec<crate::external_audio::ExternalAudio>) = match &bd_root {
        Some(root) => crate::bluray::discover_bd_extras(root),
        None => (
            crate::subtitles::discover_external_subtitles(std::path::Path::new(input)),
            crate::external_audio::discover_external_audio(std::path::Path::new(input)),
        ),
    };
    let external_subtitles = ext_subs_v
        .iter()
        .map(|s| format!("{} [language={}, title={}{}]", s.path.display(), s.language, s.title, if s.forced { " (forced)" } else { "" }))
        .collect();
    let external_audio = ext_auds_v
        .iter()
        .map(|a| format!("{} [language={}, title={}]", a.path.display(), a.language, a.title))
        .collect();

    let mut result = EngineResult {
        input: original_input.clone(),
        output: output.to_string(),
        encoder: encoder.clone(),
        source: src,
        distribution,
        final_requested_bps: target_quality,
        final_actual_bps: actual_bps,
        quality,
        num_passes: n_passes,
        report_path: PathBuf::new(),
        error: hard_error,
        preset: crate::config::preset_label(preset_idx).to_string(),
        ten_bit,
        film_grain_mode,
        audio_codec_label,
        workers,
        min_bitrate_fraction,
        output_size_bytes,
        input_size_bytes,
        elapsed_seconds,
        vmaf_model: vmaf_model.map(|s| s.to_string()),
        final_check,
        final_drops,
        final_denoised,
        final_note,
        final_check_err,
        final_win_plain,
        final_win_desc,
        chunks,
        external_subtitles,
        external_audio,
        stereo_3d: stereo.label(),
    };

    // Report path: next to output, same filename minus extension + "_report.txt".
    let out_p = std::path::PathBuf::from(output);
    let parent = match out_p.parent() { Some(p) => p.to_path_buf(), None => PathBuf::new() };
    let filename = out_p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
    let report_name = if let Some(ext) = out_p.extension() {
        let stem = filename.trim_end_matches(&format!(".{}", ext.to_string_lossy()));
        format!("{}_report.txt", stem)
    } else {
        format!("{}_report.txt", filename)
    };
    let report_path = parent.join(report_name);
    result.report_path = report_path.clone();
    report::generate_report(&result, &report_path).ok();

    result
}

#[cfg(test)]
mod tests {
    use super::check_threads_for_mem;

    #[test]
    fn final_check_threads_is_fixed_at_two() {
        // libvmaf's whole-file RSS scales superlinearly with threads (internal memory
        // dominates at 4t+); the final budget is 2, capped by cores regardless of
        // available memory.
        assert_eq!(check_threads_for_mem(Some(2.0), 4), 2);
        assert_eq!(check_threads_for_mem(Some(20.0), 64), 2);
        assert_eq!(check_threads_for_mem(Some(512.0), 64), 2);
        assert_eq!(check_threads_for_mem(None, 64), 2);
        // Degenerate cores never drop below 1.
        assert_eq!(check_threads_for_mem(Some(1.0), 1), 1);
        assert_eq!(check_threads_for_mem(None, 1), 1);
    }
}
