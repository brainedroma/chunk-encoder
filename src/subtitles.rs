// Automatic external `.srt` subtitle discovery and muxing support.
//
// ChunkEncoder looks for `.srt` files next to the source video whose name starts with the
// source's stem (e.g. `Movie.mkv` -> `Movie.srt`, `Movie.it.srt`, `Movie.it.forced.srt`,
// `Movie.en.sdh.srt`). The suffix tags are parsed into an ISO-639-2 language code, a
// human-readable stream title and an optional `forced` disposition, which the final remux
// attaches to each external subtitle stream.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// One discovered external `.srt` file, with the metadata to attach when muxing it.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalSubtitle {
    pub path: PathBuf,
    /// ISO-639-2 3-letter language code (`und` when unknown).
    pub language: String,
    /// Human-readable stream title, e.g. `"Italiano"`, `"English (SDH)"`, `"Italiano (Forced)"`.
    pub title: String,
    /// True when the filename carries a `forced` tag.
    pub forced: bool,
}

impl ExternalSubtitle {
    /// Lowercased file name, used for deterministic ordering.
    pub fn file_name_lower(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
    }
}

/// Common 2-letter -> ISO-639-2 3-letter language codes accepted in filename tags.
const TWO_TO_THREE: [(&str, &str); 12] = [
    ("it", "ita"), ("en", "eng"), ("es", "spa"), ("fr", "fre"), ("de", "ger"), ("pt", "por"),
    ("ja", "jpn"), ("ko", "kor"), ("zh", "chi"), ("ru", "rus"), ("nl", "dut"), ("pl", "pol"),
];

/// 3-letter codes accepted verbatim as language tags (ISO-639-2 T/B variants plus extras).
pub(crate) const KNOWN_THREE: [&str; 34] = [
    "ita", "eng", "spa", "fre", "fra", "ger", "deu", "por", "jpn", "kor", "chi", "zho",
    "rus", "dut", "nld", "pol", "tur", "swe", "nor", "dan", "fin", "ell", "gre", "heb",
    "ara", "hin", "tha", "ces", "cze", "hun", "ron", "srp", "hrv", "ukr",
];

/// Human-readable title for a known ISO-639-2 language code.
pub fn language_title(code: &str) -> &'static str {
    match code {
        "ita" => "Italiano",
        "eng" => "English",
        "spa" => "Spanish",
        "fre" | "fra" => "French",
        "ger" | "deu" => "German",
        "por" => "Portuguese",
        "jpn" => "Japanese",
        "kor" => "Korean",
        "chi" | "zho" => "Chinese",
        "rus" => "Russian",
        "dut" | "nld" => "Dutch",
        "pol" => "Polish",
        _ => "Unknown",
    }
}

/// Map a 2-letter code to its ISO-639-2 3-letter equivalent, if known.
pub(crate) fn two_letter_to_three(code: &str) -> Option<&'static str> {
    TWO_TO_THREE.iter().find(|(a, _)| *a == code).map(|(_, b)| *b)
}

/// Parse the dot-separated suffix tags of an external subtitle filename into
/// `(language, title, forced)`. Recognises language tokens (2-letter mapped or known
/// 3-letter), the `forced` disposition tag and the `sdh`/`hi` hearing-impaired tag.
pub fn parse_subtitle_tags(tokens: &[String]) -> (String, String, bool) {
    let mut lang: Option<String> = None;
    let mut forced = false;
    let mut sdh = false;
    for t in tokens {
        let l = t.to_lowercase();
        if l == "forced" { forced = true; continue; }
        if l == "sdh" || l == "hi" { sdh = true; continue; }
        if lang.is_none() {
            if let Some(three) = two_letter_to_three(&l) {
                lang = Some(three.to_string());
            } else if l.len() == 3 && l.chars().all(|c| c.is_ascii_alphabetic()) && KNOWN_THREE.contains(&l.as_str()) {
                lang = Some(l);
            }
        }
    }
    let code = lang.as_deref().unwrap_or("und");
    let mut title = if lang.is_some() {
        language_title(code).to_string()
    } else {
        "Unknown".to_string()
    };
    let mut parts: Vec<String> = Vec::new();
    if sdh { parts.push("SDH".to_string()); }
    if forced { parts.push("Forced".to_string()); }
    if !parts.is_empty() {
        title = format!("{} ({})", title, parts.join(", "));
    }
    (code.to_string(), title, forced)
}

/// Scan the source's folder for external `.srt` files whose name matches the source stem,
/// either exactly (`Movie.srt`) or with dot-separated language/tag suffixes
/// (`Movie.it.srt`, `Movie.eng.srt`, `Movie.it.forced.srt`, `Movie.en.sdh.srt`).
/// Matching is case-insensitive; results are sorted deterministically by file name.
pub fn discover_external_subtitles(source_path: &Path) -> Vec<ExternalSubtitle> {
    let dir = match source_path.parent() { Some(d) => d, None => return Vec::new() };
    let stem = match source_path.file_stem() {
        Some(s) => s.to_string_lossy().to_lowercase(),
        None => return Vec::new(),
    };
    if stem.is_empty() { return Vec::new(); }
    let prefix = format!("{}.", stem);
    let exact = format!("{}.srt", stem);
    let mut out: Vec<ExternalSubtitle> = Vec::new();
    let rd = match std::fs::read_dir(dir) { Ok(r) => r, Err(_) => return Vec::new() };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if !name.ends_with(".srt") { continue; }
        if !entry.metadata().map(|m| m.is_file()).unwrap_or(false) { continue; }
        if name == exact {
            out.push(ExternalSubtitle {
                path: entry.path(),
                language: "und".to_string(),
                title: "External".to_string(),
                forced: false,
            });
        } else if name.starts_with(&prefix) {
            // Strip the "<stem>." prefix and the ".srt" suffix; the middle is the tag list.
            let mid = &name[stem.len() + 1..name.len() - 4];
            let tokens: Vec<String> = mid.split('.').filter(|t| !t.is_empty()).map(|t| t.to_string()).collect();
            let (language, title, forced) = parse_subtitle_tags(&tokens);
            out.push(ExternalSubtitle { path: entry.path(), language, title, forced });
        }
    }
    out.sort_by(|a, b| a.file_name_lower().cmp(&b.file_name_lower()));
    out
}

/// Subtitle codec to use for external `.srt` muxing per output container.
/// WebM converts them to WebVTT (ffmpeg's webvtt codec, carried by the Matroska-based
/// WebM muxer); `None` means the container cannot carry the subtitles (e.g. AVI), so
/// they are skipped.
pub fn subtitle_codec_for_container(ext: &str) -> Option<&'static str> {
    match ext.to_lowercase().as_str() {
        "mkv" => Some("srt"),
        "mp4" | "m4v" | "mov" => Some("mov_text"),
        "webm" => Some("webvtt"),
        _ => None,
    }
}

/// Build the per-subtitle ffmpeg arguments for the external inputs:
/// - the codec selection (only for MKV, where the global `-c copy` would otherwise try to
///   copy raw SRT into a non-subrip-friendly path), addressed by OUTPUT stream index
///   (`out_base + j`), because output stream specifiers are global indices, not input ones;
/// - `-metadata:s:s:N language/title` and `-disposition:s:N forced` on the OUTPUT subtitle
///   stream index `N = embedded_count + j` (external streams are mapped after the embedded ones).
/// `embedded_count == None` skips the output-index metadata (probe failed; mapping still applies).
pub fn external_sub_args(
    subs: &[ExternalSubtitle],
    out_base: usize,
    codec: &str,
    per_stream_codec: bool,
    embedded_count: Option<usize>,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    for (j, s) in subs.iter().enumerate() {
        if per_stream_codec {
            // The stream specifier must live in the same argv element as the option name.
            args.push(format!("-c:{}", out_base + j));
            args.push(codec.to_string());
        }
        if let Some(count) = embedded_count {
            let out_idx = count + j;
            args.push(format!("-metadata:s:s:{}", out_idx));
            args.push(format!("language={}", s.language));
            args.push(format!("-metadata:s:s:{}", out_idx));
            args.push(format!("title={}", s.title));
            if s.forced {
                args.push(format!("-disposition:s:{}", out_idx));
                args.push("forced".to_string());
            }
        }
    }
    args
}

/// Probe the source and return `(audio_streams, subtitle_streams)` counts, or None on failure.
/// Used to compute the OUTPUT stream indexes for per-stream codec, metadata and disposition
/// arguments (output stream 0 is the mapped video; audio and subtitle streams follow).
pub fn probe_stream_type_counts(
    input: &str,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> Option<(usize, usize)> {
    let ff = crate::embed::ffprobe_path();
    let args: Vec<String> = vec![
        ff.to_string_lossy().into(), "-v".into(), "error".into(),
        "-show_entries".into(), "stream=codec_type".into(),
        "-of".into(), "json".into(), input.into(),
    ];
    let (ok, stdout, _stderr) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
    if !ok || stdout.trim().is_empty() { return None; }
    let json: serde_json::Value = serde_json::from_str(&stdout).ok()?;
    let streams = json["streams"].as_array()?;
    let audio = streams.iter().filter(|s| s["codec_type"].as_str() == Some("audio")).count();
    let subs = streams.iter().filter(|s| s["codec_type"].as_str() == Some("subtitle")).count();
    Some((audio, subs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_sub_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("chunkenc_subtitles_{}_{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        // A few unrelated files that must be ignored.
        std::fs::write(dir.join("Movie.mkv"), b"").unwrap();
        std::fs::write(dir.join("Other.srt"), "1\n00:00:01,000 --> 00:00:02,000\nUnrelated\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        dir
    }

    fn write_srt(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, "1\n00:00:01,000 --> 00:00:02,000\nCiao\n").unwrap();
        p
    }

    fn find<'a>(subs: &'a [ExternalSubtitle], suffix: &str) -> Option<&'a ExternalSubtitle> {
        subs.iter().find(|s| s.path.file_name().map(|n| n.to_string_lossy().to_lowercase()) == Some(suffix.to_string()))
    }

    #[test]
    fn discovers_exact_and_tagged_srt_files_and_ignores_unrelated() {
        let dir = temp_sub_dir("discover");
        write_srt(&dir, "Movie.srt");
        write_srt(&dir, "Movie.it.srt");
        write_srt(&dir, "Movie.eng.srt");
        write_srt(&dir, "Movie.it.forced.srt");
        write_srt(&dir, "Movie.en.sdh.srt");

        let subs = discover_external_subtitles(&dir.join("Movie.mkv"));
        let names: Vec<String> = subs.iter().map(|s| s.file_name_lower()).collect();
        assert_eq!(names, vec![
            "movie.en.sdh.srt", "movie.eng.srt", "movie.it.forced.srt", "movie.it.srt", "movie.srt",
        ], "matching set and deterministic sort");
        // Unrelated .srt files in the same folder are ignored.
        assert!(find(&subs, "other.srt").is_none());

        let exact = find(&subs, "movie.srt").unwrap();
        assert_eq!(exact.language, "und");
        assert_eq!(exact.title, "External");
        assert!(!exact.forced);

        let it = find(&subs, "movie.it.srt").unwrap();
        assert_eq!(it.language, "ita");
        assert_eq!(it.title, "Italiano");
        assert!(!it.forced);

        let eng = find(&subs, "movie.eng.srt").unwrap();
        assert_eq!(eng.language, "eng");
        assert_eq!(eng.title, "English");

        let forced = find(&subs, "movie.it.forced.srt").unwrap();
        assert_eq!(forced.language, "ita");
        assert!(forced.forced);
        assert_eq!(forced.title, "Italiano (Forced)");

        let sdh = find(&subs, "movie.en.sdh.srt").unwrap();
        assert_eq!(sdh.language, "eng");
        assert!(!sdh.forced);
        assert_eq!(sdh.title, "English (SDH)");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_letter_codes_map_to_iso6392_and_titles_are_human_readable() {
        for (two, three) in [
            ("it", "ita"), ("en", "eng"), ("es", "spa"), ("fr", "fre"), ("de", "ger"), ("pt", "por"),
            ("ja", "jpn"), ("ko", "kor"), ("zh", "chi"), ("ru", "rus"), ("nl", "dut"), ("pl", "pol"),
        ] {
            assert_eq!(two_letter_to_three(two), Some(three));
            let tokens = vec![two.to_string()];
            let (lang, title, forced) = parse_subtitle_tags(&tokens);
            assert_eq!(lang, three, "language for {}", two);
            assert!(!forced);
            assert_ne!(title, "Unknown", "title for {}", two);
        }
        // 3-letter codes are accepted verbatim; unknown tags fall back to "und".
        let (lang, _, _) = parse_subtitle_tags(&["fra".to_string()]);
        assert_eq!(lang, "fra");
        let (lang, title, forced) = parse_subtitle_tags(&["xyz".to_string()]);
        assert_eq!(lang, "und");
        assert_eq!(title, "Unknown");
        assert!(!forced);
        // Case-insensitive tags.
        let (lang, title, forced) = parse_subtitle_tags(&["IT".to_string(), "FORCED".to_string()]);
        assert_eq!(lang, "ita");
        assert!(forced);
        assert_eq!(title, "Italiano (Forced)");
    }

    #[test]
    fn container_subtitle_codec_mapping() {
        assert_eq!(subtitle_codec_for_container("mkv"), Some("srt"));
        assert_eq!(subtitle_codec_for_container("MP4"), Some("mov_text"));
        assert_eq!(subtitle_codec_for_container("m4v"), Some("mov_text"));
        // WebM converts external SRT to WebVTT (Matroska-based muxer, webvtt codec).
        assert_eq!(subtitle_codec_for_container("webm"), Some("webvtt"));
        // AVI carries no text-subtitle codec at all: external subs are skipped.
        assert_eq!(subtitle_codec_for_container("avi"), None);
    }

    #[test]
    fn external_sub_args_emit_metadata_disposition_and_codec() {
        let subs = vec![
            ExternalSubtitle { path: PathBuf::from("a.srt"), language: "ita".into(), title: "Italiano".into(), forced: false },
            ExternalSubtitle { path: PathBuf::from("b.srt"), language: "eng".into(), title: "English (Forced)".into(), forced: true },
        ];
        // 2 embedded streams already mapped: external output indexes are 2 and 3;
        // out_base 2 means the first external sub is output stream 2.
        let args = external_sub_args(&subs, 2, "srt", true, Some(2));
        let joined = args.join(" ");
        assert!(joined.contains("-c:2 srt"), "per-stream codec for MKV");
        assert!(joined.contains("-metadata:s:s:2 language=ita"));
        assert!(joined.contains("-metadata:s:s:2 title=Italiano"));
        assert!(joined.contains("-metadata:s:s:3 language=eng"));
        assert!(joined.contains("-disposition:s:3 forced"));
        // No global codec args when per-stream selection is not needed (MP4 global -c:s mov_text).
        let args = external_sub_args(&subs, 2, "mov_text", false, None);
        let joined = args.join(" ");
        assert!(!joined.contains("-c:2"));
        assert!(!joined.contains("metadata"), "metadata skipped when probe failed");
        assert!(args.is_empty());
    }

    #[test]
    fn subtitle_stream_count_parses_probe_json() {
        // The probe counts codec_type entries; mirror the counting logic on a parsed document.
        let json: serde_json::Value = serde_json::from_str(
            r#"{"streams":[{"codec_type":"video"},{"codec_type":"audio"},{"codec_type":"subtitle"},{"codec_type":"subtitle"}]}"#
        ).unwrap();
        let streams = json["streams"].as_array().unwrap();
        let audio = streams.iter().filter(|s| s["codec_type"].as_str() == Some("audio")).count();
        let subs = streams.iter().filter(|s| s["codec_type"].as_str() == Some("subtitle")).count();
        assert_eq!((audio, subs), (1, 2));
        let json: serde_json::Value = serde_json::from_str(r#"{"streams":[{"codec_type":"video"}]}"#).unwrap();
        let streams = json["streams"].as_array().unwrap();
        assert_eq!(streams.iter().filter(|s| s["codec_type"].as_str() == Some("subtitle")).count(), 0);
    }
}