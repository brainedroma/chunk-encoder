// Blu-ray 3D (H.264 MVC) support: stream detection, bundled vendor/ decoder resolution
// and base+dependent view stacking into Full-SBS / Full-TAB geometry so the standard
// closed-loop AV1 pipeline can encode stereoscopic sources with full quality control.
//
// The bundled reference decoder is JM `ldecod` (built by vendor/build_mvc_decoder.sh).
// Faster drop-in decoders are honoured when present, in priority order:
//   FRIMDecode64.exe / FRIMDecode.exe  ->  sample_decode  ->  ldecod.exe / ldecod

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use crate::stereo3d::{self, Stereo3dSetting, StereoLayout};

/// Decoder file names in preference order. The first name found in the search
/// directories wins: FRIM's fast decoder first, then Intel's sample_decode, then the
/// JM reference ldecod (Windows carries the .exe suffix on both names).
pub const VENDOR_DECODER_PRIORITY: [&str; 8] = [
    "FRIMDecode64.exe", "FRIMDecode.exe", "FRIMDecode64", "FRIMDecode",
    "sample_decode", "sample_decode.exe", "ldecod.exe", "ldecod",
];

/// Search directories for a bundled decoder, in order: the `vendor/` folder next to the
/// executable, the packaged `bin/` folder, and (for development runs) the `vendor/` folder
/// of the source tree baked in at compile time.
pub fn decoder_search_dirs(exe_dir: &Path) -> Vec<PathBuf> {
    vec![
        exe_dir.join("vendor"),
        exe_dir.join("bin"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vendor"),
    ]
}

/// Resolve the bundled 3D decoder by priority order across the given directories.
/// Returns None when no known decoder binary is present.
pub fn find_vendor_decoder_in(dirs: &[PathBuf]) -> Option<PathBuf> {
    for name in VENDOR_DECODER_PRIORITY {
        for dir in dirs {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Resolve the bundled 3D decoder from the standard search directories.
pub fn find_vendor_decoder(exe_dir: &Path) -> Option<PathBuf> {
    find_vendor_decoder_in(&decoder_search_dirs(exe_dir))
}

/// Result of inspecting a source for H.264 MVC (multiview) content.
#[derive(Clone, Debug)]
pub struct MvcStreamInfo {
    pub is_mvc: bool,
    /// Human-readable evidence of why the source was (or was not) classified as MVC.
    pub evidence: String,
}

/// Classify a source from ffprobe JSON (`stream=codec_name,profile` + stream tags) and
/// the file name. MVC sources are recognised by:
///   - H.264 with the Stereo High / Multiview High profile (MakeMKV 3D rips, BD rips);
///   - a `views` stream field >= 2 (multiview containers);
///   - an MKV `stereo_mode` tag (side_by_side / top_bottom);
///   - a `.ssif` file name (the MVC dependent-view extension stream).
pub fn detect_mvc_from_probe_json(json: &str, path: &str) -> MvcStreamInfo {
    let ext = Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "ssif" {
        return MvcStreamInfo { is_mvc: true, evidence: "filename extension .ssif (MVC dependent view)".into() };
    }
    let ok: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return MvcStreamInfo { is_mvc: false, evidence: "probe unavailable".into() },
    };
    let streams = ok["streams"].as_array().cloned().unwrap_or_default();
    for s in &streams {
        let codec = s.get("codec_name").and_then(|v| v.as_str()).unwrap_or("");
        if codec != "h264" {
            continue;
        }
        let profile = s.get("profile").and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase();
        if profile.contains("multiview") || profile.contains("stereo") {
            return MvcStreamInfo { is_mvc: true, evidence: format!("H.264 profile '{}'", profile) };
        }
        if let Some(views) = s.get("views").and_then(|v| v.as_u64()) {
            if views >= 2 {
                return MvcStreamInfo { is_mvc: true, evidence: format!("{} views", views) };
            }
        }
        if let Some(tag) = s.pointer("/tags/stereo_mode").and_then(|v| v.as_str()) {
            let t = tag.to_ascii_lowercase();
            if t.contains("side_by_side") || t.contains("top_bottom") || t.contains("left_right") {
                return MvcStreamInfo { is_mvc: true, evidence: format!("stereo_mode tag '{}'", tag) };
            }
        }
    }
    // M2TS/SSIF containers carry MVC only via the private metadata; a .m2ts with a 3D
    // name token is treated as MVC because the base-view-only fallback would lose it.
    if ext == "m2ts" {
        if let Some((layout, _)) = stereo3d::detect_from_filename(path) {
            return MvcStreamInfo { is_mvc: true, evidence: format!(".m2ts with 3D filename token ({})", layout == StereoLayout::Tab) };
        }
    }
    MvcStreamInfo { is_mvc: false, evidence: "no MVC indicators".into() }
}

/// Probe the source for MVC indicators. Returns a non-MVC info when ffprobe fails.
pub fn probe_mvc(
    input: &str,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> MvcStreamInfo {
    let ff = crate::embed::ffprobe_path();
    let args: Vec<String> = vec![
        ff.to_string_lossy().to_string(),
        "-v".into(), "error".into(),
        "-select_streams".into(), "v:0".into(),
        "-show_entries".into(), "stream=codec_name,profile:stream_tags".into(),
        "-of".into(), "json".into(),
        input.into(),
    ];
    let out = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
    if !out.0 || out.1.trim().is_empty() {
        return MvcStreamInfo { is_mvc: false, evidence: "probe failed".into() };
    }
    detect_mvc_from_probe_json(&out.1, input)
}

/// Full-SBS / Full-TAB geometry for an MVC base view of `base_w` x `base_h`:
///   - SBS: the two eyes side by side double the width; SAR 1:2 restores the DAR
///     (3840x1080 with SAR 1:2 displays as 16:9);
///   - TAB: the two eyes stacked double the height; SAR 2:1 restores the DAR
///     (1920x2160 with SAR 2:1 displays as 16:9).
/// `mode` selects the layout (Auto behaves as SBS); Off yields no stacking.
pub fn mvc_geometry(base_w: u32, base_h: u32, mode: Stereo3dSetting) -> Option<(StereoLayout, u32, u32, (i64, i64))> {
    match mode {
        Stereo3dSetting::Off => None,
        Stereo3dSetting::Tab => Some((StereoLayout::Tab, base_w, base_h * 2, (2, 1))),
        _ => Some((StereoLayout::Sbs, base_w * 2, base_h, (1, 2))),
    }
}

/// The ffmpeg raw-YUV pixel format matching JM ldecod's 8-bit 4:2:0 output.
const RAW_PIX_FMT: &str = "yuv420p";

/// Decode both MVC views with the bundled decoder and stack them into a single
/// Full-SBS / Full-TAB MKV (with the stereo_mode tag and the SAR that preserves the
/// display aspect ratio). The stacked file is written to `.av1_work_mvc_<stem>` next to
/// the output and returned as the video input for the closed-loop encode pipeline.
/// Err(...) carries the message shown when no vendor/ decoder is available.
pub fn prepare_stacked(
    input: &str,
    output: &str,
    base_w: u32,
    base_h: u32,
    mode: Stereo3dSetting,
    decoder: &Path,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> Result<PathBuf, String> {
    let (layout, sw, sh, sar) = match mvc_geometry(base_w, base_h, mode) {
        Some(g) => g,
        None => return Err("3D mode Off: nothing to stack".into()),
    };
    let out_p = Path::new(output);
    let parent = out_p.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_path_buf();
    let stem = out_p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "mvc".into());
    let wd = parent.join(format!(".av1_work_mvc_{stem}"));
    if wd.is_dir() {
        let _ = std::fs::remove_dir_all(&wd);
    }
    std::fs::create_dir_all(&wd).map_err(|e| format!("cannot create {}: {e}", wd.display()))?;
    let ff = crate::embed::ffmpeg_path();

    // 1. Extract the H.264 MVC Annex-B bitstream (base + dependent views).
    let base_bs = wd.join("base.264");
    let args: Vec<String> = vec![
        ff.to_string_lossy().into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
        "-y".into(), "-i".into(), input.into(), "-map".into(), "0:v:0".into(),
        "-c:v".into(), "copy".into(), "-an".into(),
        base_bs.display().to_string(),
    ];
    let (ok, _so, se) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, Some(&wd));
    if !ok || !base_bs.is_file() {
        return Err(format!("MVC bitstream extraction failed: {}", crate::chunk_encode::stderr_excerpt(&se, 4)));
    }

    // 2. Decode both views with the bundled decoder. JM ldecod reads a decoder.cfg from
    // its working directory; drop-in decoders are invoked with -i/-o instead.
    let is_ldecod = decoder.file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase().starts_with("ldecod")).unwrap_or(false);
    let mut dargs: Vec<String> = Vec::new();
    if is_ldecod {
        let cfg = wd.join("decoder.cfg");
        std::fs::write(&cfg, format!(
            "InputFile             = \"base.264\"\nOutputFile            = \"dec.yuv\"\nFileFormat            = 0\nWriteUV               = 1\n"
        )).map_err(|e| format!("cannot write decoder.cfg: {e}"))?;
        dargs.push(decoder.to_string_lossy().into());
        dargs.push("-d".into());
        dargs.push("decoder.cfg".into());
    } else {
        dargs.push(decoder.to_string_lossy().into());
        dargs.push("-i".into());
        dargs.push(base_bs.display().to_string());
        dargs.push("-o".into());
        dargs.push(wd.display().to_string());
    }
    let (ok, _so, se) = crate::ffmpeg::run_cmd_cancelled(&dargs, log, cancelled, registry, Some(&wd));
    let mut yuvs: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&wd) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x.to_string_lossy().to_ascii_lowercase()) == Some("yuv".into()) {
                yuvs.push(p);
            }
        }
    }
    yuvs.sort();
    if !ok && yuvs.is_empty() {
        return Err(format!("3D decoder {} failed: {}", decoder.display(), crate::chunk_encode::stderr_excerpt(&se, 4)));
    }
    // Two YUVs = base + dependent view. A single YUV (single-view stream carrying the
    // MVC/stereo tag) is duplicated so the stacking step still produces 3D geometry.
    let (left, right) = match yuvs.len() {
        0 => return Err(format!("3D decoder {} produced no YUV output", decoder.display())),
        1 => (yuvs[0].clone(), yuvs[0].clone()),
        _ => (yuvs[0].clone(), yuvs[1].clone()),
    };

    // 3. Stack the views and bake the stereo_mode tag + SAR that preserves the DAR.
    let stacked = wd.join("stacked.mkv");
    let aspect = stereo3d::compute_aspect(sw, sh, Some(sar));
    let mut args: Vec<String> = vec![
        ff.to_string_lossy().into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
        "-y".into(),
        "-s".into(), format!("{base_w}x{base_h}"), "-pix_fmt".into(), RAW_PIX_FMT.into(),
        "-i".into(), left.display().to_string(),
        "-s".into(), format!("{base_w}x{base_h}"), "-pix_fmt".into(), RAW_PIX_FMT.into(),
        "-i".into(), right.display().to_string(),
        "-filter_complex".into(),
        format!("[0:v][1:v]{}=inputs=2", if layout == StereoLayout::Sbs { "hstack" } else { "vstack" }),
        "-c:v".into(), "libx264".into(), "-preset".into(), "ultrafast".into(), "-crf".into(), "10".into(),
        "-pix_fmt".into(), RAW_PIX_FMT.into(),
    ];
    if let Some(tag) = layout.stereo_mode_tag("mkv") {
        args.push("-metadata:s:v:0".into());
        args.push(tag);
    }
    if let Some(a) = &aspect {
        args.push("-aspect".into());
        args.push(a.clone());
    }
    args.push(stacked.display().to_string());
    let (ok, _so, se) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, Some(&wd));
    if !ok || !stacked.is_file() {
        return Err(format!("3D view stacking failed: {}", crate::chunk_encode::stderr_excerpt(&se, 4)));
    }
    crate::ffmpeg::log_push(log, format!(
        "[MVC] stacked {}x{} -> {}x{} ({})",
        base_w, base_h, sw, sh, if layout == StereoLayout::Sbs { "Full-SBS" } else { "Full-TAB" }
    ));
    Ok(stacked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mvc_detection_reads_profile_views_and_tags() {
        // Stereo High / Multiview High profiles are the MakeMKV/BD 3D signature.
        let j = r#"{"streams":[{"codec_name":"h264","profile":"Stereo High","width":1920,"height":1080}]}"#;
        assert!(detect_mvc_from_probe_json(j, "movie.mkv").is_mvc);
        let j = r#"{"streams":[{"codec_name":"h264","profile":"Multiview High"}]}"#;
        assert!(detect_mvc_from_probe_json(j, "movie.mkv").is_mvc);
        // A views field >= 2 marks multiview containers.
        let j = r#"{"streams":[{"codec_name":"h264","profile":"High","views":2}]}"#;
        assert!(detect_mvc_from_probe_json(j, "movie.m2ts").is_mvc);
        // MKV stereo_mode tags imply MVC even when ffprobe hides the profile.
        let j = r#"{"streams":[{"codec_name":"h264","profile":"High","tags":{"stereo_mode":"side_by_side_left"}}]}"#;
        assert!(detect_mvc_from_probe_json(j, "movie.mkv").is_mvc);
        // .ssif files are the MVC dependent-view extension stream by definition.
        assert!(detect_mvc_from_probe_json("{}", "movie.ssif").is_mvc);
        // Plain 2D streams are not MVC.
        let j = r#"{"streams":[{"codec_name":"h264","profile":"High"}]}"#;
        assert!(!detect_mvc_from_probe_json(j, "movie.mkv").is_mvc);
        let j = r#"{"streams":[{"codec_name":"hevc","profile":"Main 10"}]}"#;
        assert!(!detect_mvc_from_probe_json(j, "movie.mkv").is_mvc);
        let j = r#"{"streams":[{"codec_name":"h264","profile":"High","views":1}]}"#;
        assert!(!detect_mvc_from_probe_json(j, "movie.mkv").is_mvc);
        // Broken JSON degrades to non-MVC instead of panicking.
        assert!(!detect_mvc_from_probe_json("not json", "movie.mkv").is_mvc);
    }

    #[test]
    fn vendor_decoder_resolution_follows_priority_order() {
        let dir = std::env::temp_dir().join(format!("mvc_vendor_test_{}", std::process::id()));
        let vendor = dir.join("vendor");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&vendor).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let dirs = [vendor.clone(), bin.clone()];
        // Nothing bundled yet: no decoder.
        assert!(find_vendor_decoder_in(&dirs).is_none());
        // ldecod alone is found.
        std::fs::write(vendor.join("ldecod.exe"), b"x").unwrap();
        assert_eq!(find_vendor_decoder_in(&dirs), Some(vendor.join("ldecod.exe")));
        // A faster drop-in in vendor/ outranks ldecod even in bin/.
        std::fs::write(vendor.join("FRIMDecode64.exe"), b"x").unwrap();
        std::fs::write(bin.join("ldecod.exe"), b"x").unwrap();
        assert_eq!(find_vendor_decoder_in(&dirs), Some(vendor.join("FRIMDecode64.exe")));
        // The packaged bin/ layout is honoured when vendor/ is absent.
        std::fs::remove_file(vendor.join("FRIMDecode64.exe")).unwrap();
        std::fs::remove_file(vendor.join("ldecod.exe")).unwrap();
        std::fs::write(bin.join("sample_decode"), b"x").unwrap();
        assert_eq!(find_vendor_decoder_in(&dirs), Some(bin.join("sample_decode")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mvc_geometry_preserves_16_9_dar_for_sbs_and_tab() {
        // 1080p base view -> Full-SBS 3840x1080 with SAR 1:2, or Full-TAB 1920x2160 with SAR 2:1.
        let (layout, w, h, sar) = mvc_geometry(1920, 1080, Stereo3dSetting::Auto).unwrap();
        assert_eq!(layout, StereoLayout::Sbs);
        assert_eq!((w, h, sar), (3840, 1080, (1, 2)));
        assert_eq!(stereo3d::compute_aspect(w, h, Some(sar)).unwrap(), "1.777778");
        let (layout, w, h, sar) = mvc_geometry(1920, 1080, Stereo3dSetting::Tab).unwrap();
        assert_eq!(layout, StereoLayout::Tab);
        assert_eq!((w, h, sar), (1920, 2160, (2, 1)));
        assert_eq!(stereo3d::compute_aspect(w, h, Some(sar)).unwrap(), "1.777778");
        // Explicit SBS behaves like Auto; Off stacks nothing.
        assert!(mvc_geometry(1920, 1080, Stereo3dSetting::Sbs).is_some());
        assert!(mvc_geometry(1920, 1080, Stereo3dSetting::Off).is_none());
    }

    #[test]
    fn mvc_stereo_layout_tags_match_remux_expectations() {
        // The stacked MKV and the final remux both use the numeric StereoMode element.
        assert_eq!(StereoLayout::Sbs.stereo_mode_tag("mkv").as_deref(), Some("stereo_mode=1"));
        assert_eq!(StereoLayout::Tab.stereo_mode_tag("mkv").as_deref(), Some("stereo_mode=3"));
    }
}