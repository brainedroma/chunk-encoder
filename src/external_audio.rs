// Automatic external audio track discovery and muxing support.
//
// Mirrors the external `.srt` subtitle workflow (src/subtitles.rs): ChunkEncoder looks for
// audio files next to the source video whose name starts with the source's stem (e.g.
// `Movie.mkv` -> `Movie.mka`, `Movie.it.ac3`, `Movie.eng.dts`, `Movie.it.commentary.aac`).
// The suffix tags are parsed into an ISO-639-2 language code and a human-readable stream
// title, which the final remux attaches to each external audio stream. Container and codec
// compatibility is honoured: MP4/M4V copy the codecs they can store (aac/ac3/eac3/flac/opus/
// mp3) and transcode the rest (dts/dtshd/raw PCM/...) to AAC; WebM transcodes to libopus;
// MKV copies everything. A malformed file never fails the job — the remux fallback chain
// in chunk_encode.rs degrades gracefully, exactly like for external subtitles.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// One discovered external audio file, with the metadata to attach when muxing it.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalAudio {
    pub path: PathBuf,
    /// ISO-639-2 3-letter language code (`und` when unknown).
    pub language: String,
    /// Human-readable stream title, e.g. `"Italiano"`, `"English"`, `"Italiano (Commentary)"`.
    pub title: String,
}

impl ExternalAudio {
    /// Lowercased file name, used for deterministic ordering.
    pub fn file_name_lower(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
    }
}

/// External audio file extensions recognised next to the source (case-insensitive).
pub const AUDIO_EXTS: [&str; 12] = [
    "mka", "ac3", "eac3", "dts", "dtshd", "aac", "m4a", "opus", "ogg", "flac", "mp3", "wav",
];

/// Parse the dot-separated suffix tags of an external audio filename into
/// `(language, title)`. Recognises language tokens (2-letter mapped to ISO-639-2 or known
/// 3-letter codes, sharing the subtitle mapping); any other token becomes a capitalised
/// title qualifier (e.g. `commentary` -> `"Italiano (Commentary)"`).
pub fn parse_audio_tags(tokens: &[String]) -> (String, String) {
    let mut lang: Option<String> = None;
    let mut quals: Vec<String> = Vec::new();
    for t in tokens {
        let l = t.to_lowercase();
        if l.is_empty() { continue; }
        if lang.is_none() {
            if let Some(three) = crate::subtitles::two_letter_to_three(&l) {
                lang = Some(three.to_string());
                continue;
            }
            if l.len() == 3 && l.chars().all(|c| c.is_ascii_alphabetic()) && crate::subtitles::KNOWN_THREE.contains(&l.as_str()) {
                lang = Some(l);
                continue;
            }
        }
        // Non-language token: capitalised title qualifier.
        let mut c = l.chars();
        let q: String = match c.next() {
            Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            None => String::new(),
        };
        quals.push(q);
    }
    let code = lang.as_deref().unwrap_or("und");
    let mut title = if lang.is_some() {
        crate::subtitles::language_title(code).to_string()
    } else {
        "Unknown".to_string()
    };
    if !quals.is_empty() {
        title = format!("{} ({})", title, quals.join(", "));
    }
    (code.to_string(), title)
}

/// Scan the source's folder for external audio files whose name matches the source stem,
/// either exactly (`Movie.mka`) or with dot-separated language/tag suffixes
/// (`Movie.it.ac3`, `Movie.eng.dts`, `Movie.it.commentary.aac`). Matching is
/// case-insensitive; the source file itself and unrelated audio files are ignored;
/// results are sorted deterministically by file name.
pub fn discover_external_audio(source_path: &Path) -> Vec<ExternalAudio> {
    let dir = match source_path.parent() { Some(d) => d, None => return Vec::new() };
    let stem = match source_path.file_stem() {
        Some(s) => s.to_string_lossy().to_lowercase(),
        None => return Vec::new(),
    };
    if stem.is_empty() { return Vec::new(); }
    let prefix = format!("{}.", stem);
    let src_name = source_path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut out: Vec<ExternalAudio> = Vec::new();
    let rd = match std::fs::read_dir(dir) { Ok(r) => r, Err(_) => return Vec::new() };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if !entry.metadata().map(|m| m.is_file()).unwrap_or(false) { continue; }
        // The source file itself is never an "external" track (e.g. an audio-only source).
        if name == src_name { continue; }
        let ext = match name.rsplit_once('.') { Some((_, e)) => e, None => continue };
        if !AUDIO_EXTS.contains(&ext) { continue; }
        if name == format!("{}.{}", stem, ext) {
            out.push(ExternalAudio {
                path: entry.path(),
                language: "und".to_string(),
                title: "External".to_string(),
            });
        } else if name.starts_with(&prefix) && name.len() > stem.len() + 1 + ext.len() + 1 {
            // Strip the "<stem>." prefix and the ".<ext>" suffix; the middle is the tag list.
            let mid = &name[stem.len() + 1..name.len() - ext.len() - 1];
            let tokens: Vec<String> = mid.split('.').filter(|t| !t.is_empty()).map(|t| t.to_string()).collect();
            let (language, title) = parse_audio_tags(&tokens);
            out.push(ExternalAudio { path: entry.path(), language, title });
        }
    }
    out.sort_by(|a, b| a.file_name_lower().cmp(&b.file_name_lower()));
    out
}

/// True when the given (ffprobe `codec_name`) audio codec can be copied as-is into an
/// MP4-family container. Everything else (dts/dca, dts-hd, truehd, raw PCM, alac, ...)
/// must be transcoded (to AAC) instead of failing the remux header write.
pub fn mp4_copy_safe(codec: &str) -> bool {
    matches!(codec, "aac" | "ac3" | "eac3" | "flac" | "opus" | "mp3")
}

/// Probe an external audio file and return its first audio stream's codec name, or None
/// on failure (unopenable file, no audio stream, malformed JSON).
pub fn probe_audio_codec(
    path: &Path,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> Option<String> {
    let ff = crate::embed::ffprobe_path();
    let args: Vec<String> = vec![
        ff.to_string_lossy().into(), "-v".into(), "error".into(),
        "-select_streams".into(), "a:0".into(),
        "-show_entries".into(), "stream=codec_name".into(),
        "-of".into(), "json".into(), path.display().to_string(),
    ];
    let (ok, stdout, _stderr) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
    if !ok || stdout.trim().is_empty() { return None; }
    let json: serde_json::Value = serde_json::from_str(&stdout).ok()?;
    json["streams"][0]["codec_name"].as_str().map(|s| s.to_string())
}

/// Build the per-external-audio ffmpeg arguments for the final remux:
/// - `-metadata:s:a:N language/title` on the OUTPUT audio stream index `N = embedded_count + j`
///   (external streams are mapped right after the embedded ones);
/// - codec handling per container and Audio setting:
///   * Copy + MP4/M4V/MOV: codecs MP4 cannot store are transcoded to AAC via a per-stream
///     `-c:a:<global_idx> aac` (the global `-c copy` stays for the compatible ones);
///   * Copy + WebM: every external track is transcoded to `libopus` at 128k (WebM cannot
///     carry ac3/dts/etc.);
///   * Copy + MKV (and any other container): the global `-c copy` carries everything;
///   * Opus 128k/96k: the global `-c:a opus -b:a <bitrate>` in remux_args already re-encodes
///     every mapped audio stream, external ones included — only metadata is added here.
/// `embedded_audio_count == None` skips the output-index-dependent arguments (probe failed).
pub fn external_audio_args(
    audios: &[ExternalAudio],
    copy_safe: &[bool],
    ext: &str,
    audio_codec: &str,
    embedded_audio_count: Option<usize>,
) -> Vec<String> {
    let e = ext.to_lowercase();
    let mp4_like = matches!(e.as_str(), "mp4" | "m4v" | "mov");
    let webm = e == "webm";
    let mut args: Vec<String> = Vec::new();
    for (j, a) in audios.iter().enumerate() {
        if let Some(count) = embedded_audio_count {
            let out_idx = count + j;
            args.push(format!("-metadata:s:a:{}", out_idx));
            args.push(format!("language={}", a.language));
            args.push(format!("-metadata:s:a:{}", out_idx));
            args.push(format!("title={}", a.title));
        }
        if audio_codec == "copy" {
            // Global output index: stream 0 is the mapped video, then the embedded audio.
            if let Some(count) = embedded_audio_count {
                let global_idx = 1 + count + j;
                if mp4_like && !copy_safe.get(j).copied().unwrap_or(false) {
                    args.push(format!("-c:a:{}", global_idx));
                    args.push("aac".to_string());
                } else if webm {
                    args.push(format!("-c:a:{}", global_idx));
                    args.push("libopus".to_string());
                    args.push(format!("-b:a:{}", global_idx));
                    args.push("128k".to_string());
                }
            }
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("chunkenc_extaudio_{}_{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        // Unrelated files that must be ignored: another movie's audio, the source itself,
        // and a non-audio file.
        std::fs::write(dir.join("Movie.mkv"), b"").unwrap();
        std::fs::write(dir.join("Other.aac"), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        dir
    }

    fn write_audio(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, b"audiodata").unwrap();
        p
    }

    fn find<'a>(audios: &'a [ExternalAudio], suffix: &str) -> Option<&'a ExternalAudio> {
        audios.iter().find(|a| a.path.file_name().map(|n| n.to_string_lossy().to_lowercase()) == Some(suffix.to_string()))
    }

    #[test]
    fn discovers_exact_and_tagged_audio_files_and_ignores_unrelated() {
        let dir = temp_dir("discover");
        write_audio(&dir, "Movie.mka");
        write_audio(&dir, "Movie.it.ac3");
        write_audio(&dir, "Movie.eng.dts");
        write_audio(&dir, "Movie.it.commentary.aac");

        let audios = discover_external_audio(&dir.join("Movie.mkv"));
        let names: Vec<String> = audios.iter().map(|a| a.file_name_lower()).collect();
        assert_eq!(names, vec![
            "movie.eng.dts", "movie.it.ac3", "movie.it.commentary.aac", "movie.mka",
        ], "matching set and deterministic sort");
        // Unrelated audio and other files are ignored.
        assert!(find(&audios, "other.aac").is_none());

        let exact = find(&audios, "movie.mka").unwrap();
        assert_eq!(exact.language, "und");
        assert_eq!(exact.title, "External");

        let it = find(&audios, "movie.it.ac3").unwrap();
        assert_eq!(it.language, "ita");
        assert_eq!(it.title, "Italiano");

        let eng = find(&audios, "movie.eng.dts").unwrap();
        assert_eq!(eng.language, "eng");
        assert_eq!(eng.title, "English");

        let com = find(&audios, "movie.it.commentary.aac").unwrap();
        assert_eq!(com.language, "ita");
        assert_eq!(com.title, "Italiano (Commentary)");

        // The source file itself is never reported as external, even when its own
        // extension is an audio extension (e.g. an audio-only "source").
        let self_audios = discover_external_audio(&dir.join("Movie.mka"));
        assert!(find(&self_audios, "movie.mka").is_none());
        // The tagged files are still discovered alongside it.
        assert!(find(&self_audios, "movie.it.ac3").is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn language_codes_map_and_titles_are_human_readable() {
        // 2-letter codes share the subtitle ISO-639-2 mapping.
        let (lang, title) = parse_audio_tags(&["it".to_string()]);
        assert_eq!(lang, "ita");
        assert_eq!(title, "Italiano");
        let (lang, title) = parse_audio_tags(&["en".to_string()]);
        assert_eq!(lang, "eng");
        assert_eq!(title, "English");
        // 3-letter codes are accepted verbatim.
        let (lang, _) = parse_audio_tags(&["eng".to_string()]);
        assert_eq!(lang, "eng");
        // Unknown tokens fall back to "und"; a non-language token becomes a title
        // qualifier. Case-insensitive.
        let (lang, title) = parse_audio_tags(&["xyz".to_string()]);
        assert_eq!(lang, "und");
        assert_eq!(title, "Unknown (Xyz)");
        let (lang, title) = parse_audio_tags(&["IT".to_string()]);
        assert_eq!(lang, "ita");
        assert_eq!(title, "Italiano");
        // Non-language tokens become capitalised title qualifiers.
        let (lang, title) = parse_audio_tags(&["it".to_string(), "commentary".to_string()]);
        assert_eq!(lang, "ita");
        assert_eq!(title, "Italiano (Commentary)");
    }

    #[test]
    fn mp4_copy_safe_codec_classification() {
        for c in ["aac", "ac3", "eac3", "flac", "opus", "mp3"] {
            assert!(mp4_copy_safe(c), "{} must be MP4-copy-safe", c);
        }
        for c in ["dts", "dca", "truehd", "pcm_s16le", "alac", "vorbis", "unknown"] {
            assert!(!mp4_copy_safe(c), "{} must be transcoded for MP4", c);
        }
    }

    #[test]
    fn external_audio_args_cover_copy_and_opus_across_containers() {
        let audios = vec![
            ExternalAudio { path: PathBuf::from("Movie.it.ac3"), language: "ita".into(), title: "Italiano".into() },
            ExternalAudio { path: PathBuf::from("Movie.eng.dts"), language: "eng".into(), title: "English".into() },
        ];
        let safe = vec![true, false]; // first ac3 copy-safe, second dts not

        // Copy + MKV: metadata only, the global -c copy carries both tracks.
        let args = external_audio_args(&audios, &safe, "mkv", "copy", Some(0));
        let joined = args.join(" ");
        assert!(joined.contains("-metadata:s:a:0 language=ita"), "mkv language metadata: {}", joined);
        assert!(joined.contains("-metadata:s:a:0 title=Italiano"), "mkv title metadata: {}", joined);
        assert!(joined.contains("-metadata:s:a:1 language=eng"), "second track metadata: {}", joined);
        assert!(!joined.contains("-c:a:"), "mkv copy needs no per-stream codec: {}", joined);

        // Copy + MP4: per-stream AAC transcode for the copy-unsafe track only. Global output
        // index = 1 (video) + embedded count + j, so the dts track (j=1) lands at index 2.
        let args = external_audio_args(&audios, &safe, "mp4", "copy", Some(0));
        let joined = args.join(" ");
        assert!(joined.contains("-c:a:2 aac"), "dts must be transcoded to AAC for mp4: {}", joined);
        assert!(!joined.contains("-c:a:1 "), "ac3 is copy-safe and must not be re-encoded: {}", joined);

        // Copy + WebM: every external track is transcoded to libopus 128k. Global output
        // indexes: video is 0, so external tracks start at 1 (no embedded audio).
        let args = external_audio_args(&audios, &safe, "webm", "copy", Some(0));
        let joined = args.join(" ");
        assert!(joined.contains("-c:a:1 libopus"), "webm track 0: {}", joined);
        assert!(joined.contains("-b:a:1 128k"), "webm track 0 bitrate: {}", joined);
        assert!(joined.contains("-c:a:2 libopus"), "webm track 1: {}", joined);

        // Opus mode: the global -c:a opus -b:a in remux_args re-encodes everything; here
        // only the metadata is added, no per-stream codec.
        let args = external_audio_args(&audios, &safe, "mp4", "opus", Some(0));
        let joined = args.join(" ");
        assert!(joined.contains("-metadata:s:a:0 language=ita"), "opus mode keeps metadata: {}", joined);
        assert!(!joined.contains("-c:a:"), "opus mode needs no per-stream codec: {}", joined);

        // Embedded audio shifts both the metadata index and the global stream index:
        // metadata at 2+j, global transcode index for the dts track (j=1) at 1+2+1=4.
        let args = external_audio_args(&audios, &safe, "mp4", "copy", Some(2));
        let joined = args.join(" ");
        assert!(joined.contains("-metadata:s:a:2 language=ita"), "shifted metadata index: {}", joined);
        assert!(joined.contains("-metadata:s:a:3 language=eng"), "shifted second metadata: {}", joined);
        assert!(joined.contains("-c:a:4 aac"), "shifted global transcode index (1+2+1): {}", joined);

        // Probe failed (None): mapping-only metadata is skipped, no per-stream args.
        let args = external_audio_args(&audios, &safe, "mp4", "copy", None);
        assert!(args.is_empty(), "no args without the embedded count: {:?}", args);
    }
}