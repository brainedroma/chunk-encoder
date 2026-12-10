// 3D stereoscopy support: Side-by-Side (SBS) / Top-and-Bottom (TAB) auto-detection,
// Half/Full classification and remux metadata propagation so 3D TVs and VR players
// (Bigscreen, Skybox, Kodi, VLC) automatically switch to 3D mode.
//
// Detection sources, in priority order (see `probe_stereo3d`):
//   1. Container/stream tag `stereo_mode` (MKV: side_by_side_left, top_bottom_*, block_*).
//   2. H.264/HEVC frame-packing side data visible in the raw ffprobe JSON.
//   3. Case-insensitive filename tokens (hsbs/sbs/full-sbs/htab/tab/hou/ou/3d.sbs/3d.tab).

use std::sync::atomic::AtomicBool;

/// User-facing 3D mode selection (settings.json / `--stereo-3d` / GUI dropdown).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stereo3dSetting {
    /// Detect SBS/TAB automatically from container tags, frame packing and filename.
    #[default]
    Auto,
    /// Never treat the source as 3D (no metadata written, no detection).
    Off,
    /// Force Side-by-Side packing.
    Sbs,
    /// Force Top-and-Bottom packing.
    Tab,
}

/// GUI/CLI label list for the setting (index matches `Stereo3dSetting` order).
pub const STEREO_3D_LABELS: [&str; 4] = ["Auto", "Off", "SBS", "TAB"];

/// The packed 3D layout found (or forced) for a source.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StereoLayout {
    /// Plain 2D (or 3D disabled): no stereo metadata is written.
    None,
    /// Left/right halves packed side by side.
    Sbs,
    /// Left/top + right/bottom halves packed top and bottom (a.k.a. over-under).
    Tab,
}

impl StereoLayout {
    /// The `stereo_mode` metadata value describing this layout for the given output
    /// container. MKV/WebM carry the native Matroska StereoMode ELEMENT, which ffmpeg
    /// only accepts as an integer (1 = side-by-side left-first, 3 = top-bottom); other
    /// containers (MP4/M4V/MOV) get the descriptive string form, which muxers that
    /// accept arbitrary text tags store verbatim.
    pub fn stereo_mode_tag(self, ext: &str) -> Option<String> {
        match self {
            StereoLayout::None => None,
            StereoLayout::Sbs => Some(match ext {
                "mkv" | "webm" => "stereo_mode=1".to_string(),
                _ => "stereo_mode=side_by_side_left".to_string(),
            }),
            StereoLayout::Tab => Some(match ext {
                "mkv" | "webm" => "stereo_mode=3".to_string(),
                _ => "stereo_mode=top_bottom_left".to_string(),
            }),
        }
    }
}

/// Parse a `--stereo-3d` CLI value (case-insensitive). Returns None for unknown values.
pub fn parse_stereo3d_arg(s: &str) -> Option<Stereo3dSetting> {
    match s.to_ascii_lowercase().as_str() {
        "auto" => Some(Stereo3dSetting::Auto),
        "off" | "none" | "2d" => Some(Stereo3dSetting::Off),
        "sbs" | "side_by_side" | "side-by-side" => Some(Stereo3dSetting::Sbs),
        "tab" | "top_bottom" | "top-and-bottom" | "ou" | "over_under" | "over-under" => Some(Stereo3dSetting::Tab),
        _ => None,
    }
}

/// Result of probing one source for 3D packing.
#[derive(Clone, Debug)]
pub struct Detection {
    /// The layout to propagate (None = 2D / disabled).
    pub layout: StereoLayout,
    /// True when each eye carries half the resolution (Half-SBS / Half-TAB).
    pub half: bool,
    /// Source sample aspect ratio (num, den) as reported by ffprobe, when non-trivial.
    /// Kept on the detection for future reporting; the remux path consumes `aspect`.
    #[allow(dead_code)]
    pub sar: Option<(i64, i64)>,
    /// Display-aspect value (`-aspect`) to pass to the remux so SAR/DAR survive, when known.
    pub aspect: Option<String>,
    /// Human-readable evidence of how the layout was detected (for the log + report).
    pub evidence: String,
}

impl Detection {
    /// An "off" detection: no layout, no metadata, no log noise.
    pub fn off() -> Self {
        Detection { layout: StereoLayout::None, half: false, sar: None, aspect: None, evidence: "off".into() }
    }

    /// Human-readable label for the console and the report, e.g.
    /// "SBS (Half-SBS, detected via container tag stereo_mode)" or "Off (2D)".
    pub fn label(&self) -> String {
        match self.layout {
            StereoLayout::None => "Off (2D)".to_string(),
            layout => {
                let name = if layout == StereoLayout::Sbs { "SBS" } else { "TAB" };
                let half = if self.half { "Half-" } else { "Full-" };
                format!("{} ({}{}, {})", name, half, name, self.evidence)
            }
        }
    }
}

/// Map a container `stereo_mode` tag value (case-insensitive substring) to a layout.
/// Recognises side_by_side_left/right, top_bottom_left/right and block_lr/block_rl.
pub fn detect_from_stereo_tag(tag: &str) -> Option<StereoLayout> {
    let t = tag.to_ascii_lowercase();
    // block_lr / block_rl are both horizontal block interleavings (left-right order),
    // i.e. Side-by-Side variants. "left_right"/"right_left"/"bottom_top"/"top_bottom"
    // are the canonical Matroska StereoMode element strings ffprobe reports back.
    if t.contains("side_by_side") || t.contains("side-by-side") || t == "block_lr" || t == "block_rl"
        || t.contains("left_right") || t.contains("right_left") {
        Some(StereoLayout::Sbs)
    } else if t.contains("top_bottom") || t.contains("bottom_top") || t.contains("top-and-bottom") || t.contains("top and bottom") {
        Some(StereoLayout::Tab)
    } else {
        None
    }
}

/// Scan raw ffprobe JSON text for H.264/HEVC frame-packing side data. Some ffprobe
/// versions surface the packing arrangement as a descriptive string inside the side
/// data list; matching is deliberately text-based so it survives JSON schema drift.
pub fn detect_from_side_data_text(text: &str) -> Option<StereoLayout> {
    let t = text.to_ascii_lowercase();
    if t.contains("side by side") || t.contains("side_by_side") || t.contains("frame_packing") && (t.contains("left_right") || t.contains("sbs")) {
        Some(StereoLayout::Sbs)
    } else if t.contains("top bottom") || t.contains("top_and_bottom") || t.contains("top and bottom") || (t.contains("frame_packing") && (t.contains("top_bottom") || t.contains("over_under"))) {
        Some(StereoLayout::Tab)
    } else {
        None
    }
}

/// Split a filename stem into lowercase alphanumeric tokens on every non-alphanumeric
/// character, so "Movie.full-sbs.mkv" -> ["movie", "full", "sbs"] and "3d.tab" -> ["3d", "tab"].
fn filename_tokens(path: &str) -> Vec<String> {
    let name = std::path::Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string());
    let mut toks: Vec<String> = name
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect();
    // Drop a trailing plain container extension ("3d.sbs" must keep its "sbs" token,
    // while "Movie.mkv" loses only "mkv").
    const CONTAINER_EXTS: [&str; 8] = ["mkv", "mp4", "m4v", "mov", "webm", "avi", "ts", "mpg"];
    if let Some(last) = toks.last() {
        if CONTAINER_EXTS.contains(&last.as_str()) {
            toks.pop();
        }
    }
    toks
}

/// Detect the 3D layout from case-insensitive filename tokens (fallback when the
/// container carries no tag). Returns (layout, half).
///   - full-SBS: fsbs / fullsbs / full+sbs / full_sbs
///   - half-SBS: sbs / hsbs (the bare "SBS" conventionally means half-SBS)
///   - full-TAB: ftab / fulltab / full+tab / full_tab
///   - half-TAB: tab / htab / hou / ou (over-under; bare "OU"/"HOU" are half-height eyes)
pub fn detect_from_filename(path: &str) -> Option<(StereoLayout, bool)> {
    let toks = filename_tokens(path);
    let has = |t: &str| toks.iter().any(|x| x == t);
    // Full-SBS tokens (checked before the bare "sbs" so "full" + "sbs" wins).
    if has("fsbs") || has("fullsbs") || (has("full") && (has("sbs") || has("hsbs"))) {
        return Some((StereoLayout::Sbs, false));
    }
    if has("sbs") || has("hsbs") {
        return Some((StereoLayout::Sbs, true));
    }
    // Full-TAB tokens.
    if has("ftab") || has("fulltab") || (has("full") && (has("tab") || has("htab"))) {
        return Some((StereoLayout::Tab, false));
    }
    if has("tab") || has("htab") || has("hou") || has("ou") {
        return Some((StereoLayout::Tab, true));
    }
    None
}

/// Classify Half vs Full from the coded geometry + SAR (heuristic, used when the
/// container tag / filename carries no half/full information):
///   - SBS: each eye is (w/2) x h. If that eye's aspect looks like a normal movie
///     frame (1.3 ..= 2.9, covering 4:3 up to 2.76:1) the packing is FULL; otherwise
///     the eyes are squashed to ~half width, i.e. HALF-SBS.
///   - TAB: each eye is w x (h/2). If the eye aspect looks like a normal movie frame
///     the packing is FULL; if it looks twice as wide (eyes compressed to half height)
///     it is HALF-TAB.
/// SAR (when present) is folded into the aspect so anamorphic sources classify correctly.
pub fn classify_half_full(layout: StereoLayout, width: u32, height: u32, sar: Option<(i64, i64)>) -> bool {
    let (w, h) = (width as f64, height as f64);
    if w <= 0.0 || h <= 0.0 {
        return true; // unknown geometry: assume half (conservative, still preserves DAR)
    }
    let r = match sar {
        Some((n, d)) if n > 0 && d > 0 => (n as f64) / (d as f64),
        _ => 1.0,
    };
    match layout {
        StereoLayout::Sbs => {
            let eye = 0.5 * w * r / h;
            !(1.3..=2.9).contains(&eye) // full when each half already looks like a movie frame
        }
        StereoLayout::Tab => {
            // Each eye is w x (h/2): its aspect is 2*w/h. FULL when that looks like a
            // normal movie frame (1.3 ..= 2.9); HALF when the eyes are squashed to half
            // height, which doubles the eye aspect (~3.56 for 16:9).
            let eye = 2.0 * w * r / h;
            !((1.3)..=2.9).contains(&eye)
        }
        StereoLayout::None => true,
    }
}

/// Compute the display-aspect (`-aspect`) string that preserves the source DAR through
/// the remux. Returns None when the SAR is trivial/unset (the coded aspect already is
/// the display aspect).
pub fn compute_aspect(width: u32, height: u32, sar: Option<(i64, i64)>) -> Option<String> {
    let (n, d) = sar?;
    if n <= 0 || d <= 0 { return None; }
    if (n, d) == (1, 1) || (n, d) == (0, 1) { return None; }
    let w = width as f64;
    let h = height as f64;
    if h <= 0.0 { return None; }
    let dar = w * (n as f64) / (d as f64) / h;
    Some(format!("{:.6}", dar))
}

/// Parse an ffprobe "num/den" SAR string ("0:1"/"0/1" = unset). Returns None when unset.
fn parse_sar(s: &str) -> Option<(i64, i64)> {
    let s = s.trim();
    let (ns, ds) = if let Some(pos) = s.find(|c| c == '/' || c == ':') {
        (&s[..pos], &s[pos + 1..])
    } else {
        // Bare decimal SAR is unusual; treat as 1:1 only when it parses.
        if let Ok(v) = s.parse::<f64>() {
            if (v - 1.0).abs() < 1e-6 { return None; }
            return Some((1, 1));
        }
        return None;
    };
    let n: i64 = ns.trim().parse().ok()?;
    let d: i64 = ds.trim().parse().ok()?;
    if n <= 0 || d <= 0 || n == d { None } else { Some((n, d)) }
}

/// Probe the source and resolve the effective 3D detection for `mode`.
/// In Auto mode the container tag wins over frame-packing side data, which wins over
/// filename tokens. Explicit SBS/TAB modes force the layout (half/full still comes
/// from the filename when available, else from the geometry heuristic).
pub fn probe_stereo3d(
    input: &str,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
    mode: Stereo3dSetting,
) -> Detection {
    if mode == Stereo3dSetting::Off {
        return Detection::off();
    }
    // One ffprobe pass: geometry + SAR + the stereo_mode tag + format tags.
    let ff = crate::embed::ffprobe_path();
    let args: Vec<String> = vec![
        ff.to_string_lossy().to_string(),
        "-v".into(), "error".into(),
        "-select_streams".into(), "v:0".into(),
        "-show_entries".into(),
        "stream=width,height,sample_aspect_ratio:stream_tags:format_tags".into(),
        "-of".into(), "json".into(),
        input.into(),
    ];
    let out = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
    let raw = if out.0 { out.1 } else { String::new() };

    // Geometry + SAR from the probe JSON (best effort; detection still works without).
    let mut width = 0u32;
    let mut height = 0u32;
    let mut sar: Option<(i64, i64)> = None;
    let mut tag_layout: Option<StereoLayout> = None;
    if !raw.trim().is_empty() {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(stream) = json["streams"].as_array().and_then(|a| a.first()) {
                width = stream.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                height = stream.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                if let Some(s) = stream.get("sample_aspect_ratio").and_then(|v| v.as_str()) {
                    sar = parse_sar(s);
                }
            }
            if let Some(arr) = json["streams"].as_array() {
                if let Some(stream) = arr.first() {
                    if let Some(tag) = stream.pointer("/tags/stereo_mode").and_then(|v| v.as_str()) {
                        tag_layout = detect_from_stereo_tag(tag);
                    }
                }
            }
            // MKV sometimes carries stereo_mode as a format-level tag too.
            if tag_layout.is_none() {
                if let Some(tag) = json["format"]["tags"]["stereo_mode"].as_str() {
                    tag_layout = detect_from_stereo_tag(tag);
                }
            }
        }
        // Frame-packing side data (H.264/HEVC) is not always exposed as a structured
        // field; scanning the raw JSON text catches every ffprobe schema variant.
        if tag_layout.is_none() {
            tag_layout = detect_from_side_data_text(&raw);
        }
    }

    // Explicit mode: force the layout; half/full from filename tokens else geometry.
    if mode == Stereo3dSetting::Sbs || mode == Stereo3dSetting::Tab {
        let layout = if mode == Stereo3dSetting::Sbs { StereoLayout::Sbs } else { StereoLayout::Tab };
        let (half, ev) = match detect_from_filename(input) {
            Some((_, h)) => (h, "forced by --stereo-3d, half/full from filename"),
            None => (classify_half_full(layout, width, height, sar), "forced by --stereo-3d"),
        };
        return Detection { layout, half, sar, aspect: compute_aspect(width, height, sar), evidence: ev.to_string() };
    }

    // Auto mode: container tag first, then frame packing, then filename tokens.
    if let Some(layout) = tag_layout {
        let half = classify_half_full(layout, width, height, sar);
        return Detection { layout, half, sar, aspect: compute_aspect(width, height, sar), evidence: "detected via container tag stereo_mode / frame packing".into() };
    }
    if let Some((layout, half)) = detect_from_filename(input) {
        let half = if width > 0 && height > 0 { classify_half_full(layout, width, height, sar) } else { half };
        return Detection { layout, half, sar, aspect: compute_aspect(width, height, sar), evidence: "detected via filename tokens".into() };
    }
    Detection::off()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_stereo3d_arg_accepts_aliases_case_insensitively() {
        assert_eq!(parse_stereo3d_arg("Auto"), Some(Stereo3dSetting::Auto));
        assert_eq!(parse_stereo3d_arg("off"), Some(Stereo3dSetting::Off));
        assert_eq!(parse_stereo3d_arg("2D"), Some(Stereo3dSetting::Off));
        assert_eq!(parse_stereo3d_arg("SBS"), Some(Stereo3dSetting::Sbs));
        assert_eq!(parse_stereo3d_arg("side-by-side"), Some(Stereo3dSetting::Sbs));
        assert_eq!(parse_stereo3d_arg("tab"), Some(Stereo3dSetting::Tab));
        assert_eq!(parse_stereo3d_arg("OU"), Some(Stereo3dSetting::Tab));
        assert_eq!(parse_stereo3d_arg("over-under"), Some(Stereo3dSetting::Tab));
        assert_eq!(parse_stereo3d_arg("bogus"), None);
    }

    #[test]
    fn stereo_mode_tag_values_map_to_layouts() {
        assert_eq!(detect_from_stereo_tag("side_by_side_left"), Some(StereoLayout::Sbs));
        assert_eq!(detect_from_stereo_tag("side_by_side_right"), Some(StereoLayout::Sbs));
        assert_eq!(detect_from_stereo_tag("SIDE_BY_SIDE_LEFT"), Some(StereoLayout::Sbs));
        assert_eq!(detect_from_stereo_tag("block_lr"), Some(StereoLayout::Sbs));
        assert_eq!(detect_from_stereo_tag("top_bottom_left"), Some(StereoLayout::Tab));
        assert_eq!(detect_from_stereo_tag("top_bottom_right"), Some(StereoLayout::Tab));
        // block_rl is a horizontal (right-left) block interleaving: still Side-by-Side.
        assert_eq!(detect_from_stereo_tag("block_rl"), Some(StereoLayout::Sbs));
        assert_eq!(detect_from_stereo_tag("inverted_side_by_side"), Some(StereoLayout::Sbs));
        assert_eq!(detect_from_stereo_tag("mono"), None);
        assert_eq!(detect_from_stereo_tag(""), None);
    }

    #[test]
    fn frame_packing_side_data_text_is_detected() {
        // Raw ffprobe JSON fragments mentioning the packing arrangement.
        assert_eq!(detect_from_side_data_text(r#"{"side_data_type":"Frame packing","arrangement":"side by side"}"#), Some(StereoLayout::Sbs));
        assert_eq!(detect_from_side_data_text(r#"{"frame_packing":{"side":"top_bottom"}}"#), Some(StereoLayout::Tab));
        assert_eq!(detect_from_side_data_text(r#"{"stereo_mode":"top and bottom"}"#), Some(StereoLayout::Tab));
        assert_eq!(detect_from_side_data_text(r#"{"color_primaries":"bt709"}"#), None);
    }

    #[test]
    fn filename_tokens_cover_all_3d_naming_conventions() {
        // Half-SBS conventions.
        assert_eq!(detect_from_filename(r"G:\v\Movie.hsbs.mkv"), Some((StereoLayout::Sbs, true)));
        assert_eq!(detect_from_filename("Movie.SBS.mkv"), Some((StereoLayout::Sbs, true)));
        assert_eq!(detect_from_filename("movie_full-sbs.mp4"), Some((StereoLayout::Sbs, false)));
        assert_eq!(detect_from_filename("Movie.Full_SBS.1080p.mkv"), Some((StereoLayout::Sbs, false)));
        assert_eq!(detect_from_filename("3d.sbs"), Some((StereoLayout::Sbs, true)));
        // Half-TAB / over-under conventions.
        assert_eq!(detect_from_filename("Movie.htab.mkv"), Some((StereoLayout::Tab, true)));
        assert_eq!(detect_from_filename("Movie.TAB.mkv"), Some((StereoLayout::Tab, true)));
        assert_eq!(detect_from_filename("Movie.HOU.mkv"), Some((StereoLayout::Tab, true)));
        assert_eq!(detect_from_filename("Movie.OU.mp4"), Some((StereoLayout::Tab, true)));
        assert_eq!(detect_from_filename("3d.tab"), Some((StereoLayout::Tab, true)));
        assert_eq!(detect_from_filename("Movie.full-tab.mkv"), Some((StereoLayout::Tab, false)));
        // Plain 2D names (including words that merely contain "tab"/"sbs" inside
        // other tokens must NOT match: token matching, not substring matching).
        assert_eq!(detect_from_filename("Table.Readings.1080p.mkv"), None);
        assert_eq!(detect_from_filename("Subtitles.mp4"), None);
        assert_eq!(detect_from_filename("movie.2026.BDRip.x264.mkv"), None);
    }

    #[test]
    fn half_full_classification_from_geometry() {
        // Full SBS: 3840x1080 -> each half 1920x1080 looks like a 16:9 movie frame.
        assert!(!classify_half_full(StereoLayout::Sbs, 3840, 1080, None));
        // Half-SBS: 1920x1080 -> each half 960x1080 is squashed (not a movie aspect).
        assert!(classify_half_full(StereoLayout::Sbs, 1920, 1080, None));
        // Full SBS of a 2.35:1 movie: each eye 2538x1080 (2.35:1) -> frame 5076x1080.
        assert!(!classify_half_full(StereoLayout::Sbs, 5076, 1080, None));
        // Anamorphic half-SBS: 1920x1080 with SAR 2:1 -> eye DAR = 0.5*1920*2/1080 = 1.78 -> full.
        assert!(!classify_half_full(StereoLayout::Sbs, 1920, 1080, Some((2, 1))));
        // Full TAB: 1920x2160 -> each half 1920x1080 is a movie frame.
        assert!(!classify_half_full(StereoLayout::Tab, 1920, 2160, None));
        // Half-TAB: 1920x1080 -> each half 1920x540 is twice as wide as a movie frame.
        assert!(classify_half_full(StereoLayout::Tab, 1920, 1080, None));
        // Degenerate geometry stays conservative (half).
        assert!(classify_half_full(StereoLayout::Sbs, 0, 0, None));
    }

    #[test]
    fn aspect_computation_preserves_dar() {
        // Square-pixel 16:9: no -aspect needed (coded aspect already correct).
        assert_eq!(compute_aspect(1920, 1080, None), None);
        assert_eq!(compute_aspect(1920, 1080, Some((1, 1))), None);
        assert_eq!(compute_aspect(1920, 1080, Some((0, 1))), None);
        // Anamorphic 1440x1080 with SAR 4:3 -> DAR = 1440*4/3/1080 = 1.777778.
        assert_eq!(compute_aspect(1440, 1080, Some((4, 3))).unwrap(), "1.777778");
        // Unparseable/invalid SAR yields None.
        assert_eq!(compute_aspect(1920, 1080, Some((-1, 2))), None);
    }

    #[test]
    fn sar_parsing_handles_ffprobe_forms() {
        assert_eq!(parse_sar("1:1"), None);
        assert_eq!(parse_sar("0:1"), None);
        assert_eq!(parse_sar("4:3"), Some((4, 3)));
        assert_eq!(parse_sar("5529/4096"), Some((5529, 4096)));
        assert_eq!(parse_sar("garbage"), None);
    }

    #[test]
    fn detection_label_is_readable() {
        let d = Detection { layout: StereoLayout::Sbs, half: true, sar: None, aspect: None, evidence: "detected via filename tokens".into() };
        assert_eq!(d.label(), "SBS (Half-SBS, detected via filename tokens)");
        let d2 = Detection { layout: StereoLayout::Tab, half: false, sar: None, aspect: None, evidence: "forced by --stereo-3d".into() };
        assert_eq!(d2.label(), "TAB (Full-TAB, forced by --stereo-3d)");
        assert_eq!(Detection::off().label(), "Off (2D)");
    }

    #[test]
    fn stereo_mode_tag_emitted_for_each_layout_and_container() {
        // MKV/WebM: native StereoMode element values (1 = SBS, 3 = TAB).
        assert_eq!(StereoLayout::Sbs.stereo_mode_tag("mkv").as_deref(), Some("stereo_mode=1"));
        assert_eq!(StereoLayout::Tab.stereo_mode_tag("webm").as_deref(), Some("stereo_mode=3"));
        // MP4/M4V/MOV: descriptive string form.
        assert_eq!(StereoLayout::Sbs.stereo_mode_tag("mp4").as_deref(), Some("stereo_mode=side_by_side_left"));
        assert_eq!(StereoLayout::Tab.stereo_mode_tag("m4v").as_deref(), Some("stereo_mode=top_bottom_left"));
        assert_eq!(StereoLayout::None.stereo_mode_tag("mkv"), None);
    }

    #[test]
    fn canonical_matroska_element_strings_are_detected() {
        // ffprobe reports the MKV StereoMode element back as these canonical strings.
        assert_eq!(detect_from_stereo_tag("left_right"), Some(StereoLayout::Sbs));
        assert_eq!(detect_from_stereo_tag("right_left"), Some(StereoLayout::Sbs));
        assert_eq!(detect_from_stereo_tag("top_bottom"), Some(StereoLayout::Tab));
        assert_eq!(detect_from_stereo_tag("bottom_top"), Some(StereoLayout::Tab));
    }
}