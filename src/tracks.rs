//! Per-file track (stream) filtering for the final remux.
//!
//! Two layers feed the remux stream selection:
//! - [`TrackFilter`]: the SESSION-level default rule (global keep-all, language tokens such as
//!   `ita`/`eng`/`und`, plus Chapters/Attachments toggles). Persisted in `settings.json` under
//!   `"track_filter"`; a missing key deserializes to the keep-all default so old settings files
//!   keep working.
//! - [`TrackSelection`]: a per-file explicit override (internal audio/subtitle stream ordinals,
//!   discovered external .srt / audio file indices, chapters, attachments). Every field is
//!   optional: `None` inherits the SESSION filter. Persisted in `queue_state.json` per item.
//!
//! [`resolve`] folds both layers plus the probed stream list into a concrete [`ResolvedTracks`],
//! which the remux turns into explicit `-map` / `-map_chapters` flags. `None` inside a selection
//! field means "keep all", which reproduces the historical keep-all remux exactly.

use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

/// Internal stream category. The `ordinal` inside [`TrackInfo`] is the 0-based position within
/// its category, which maps directly onto ffmpeg's `1:a:<n>` / `1:s:<n>` stream specifiers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrackKind {
    Audio,
    Subtitle,
}

/// One internal audio/subtitle stream as reported by ffprobe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackInfo {
    pub kind: TrackKind,
    /// ffprobe stream index (from `-show_entries stream=index`); display only (`#N` labels).
    pub index: usize,
    /// 0-based ordinal within its kind (audio and subtitle streams are counted separately).
    pub ordinal: usize,
    /// Normalized lowercase ISO-639 code; `"und"` when the stream has no language tag.
    pub language: String,
    /// Human-readable stream title (may be empty).
    pub title: String,
    pub codec: String,
    /// Channel count for audio streams (0 when unknown or not applicable).
    pub channels: u32,
    /// True for forced subtitle streams (disposition flag or a "forced" title token).
    pub forced: bool,
}

fn yes() -> bool {
    true
}

/// SESSION-level default track-filter rule (the "Tracks" menu in the SESSION card).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct TrackFilter {
    /// Keep every internal audio/subtitle stream and every discovered external file. When
    /// false, only streams whose language matches one of `langs` are kept (an empty `langs`
    /// therefore drops all internal streams). Default true = the historical keep-all behaviour.
    #[serde(default = "yes")]
    pub keep_all: bool,
    /// Language tokens kept when `keep_all` is false (e.g. `["ita", "eng", "und"]`).
    #[serde(default)]
    pub langs: Vec<String>,
    /// Carry chapters into the output (default true).
    #[serde(default = "yes")]
    pub chapters: bool,
    /// Carry attachments (fonts, etc.) into the output (default true).
    #[serde(default = "yes")]
    pub attachments: bool,
}

impl Default for TrackFilter {
    fn default() -> Self {
        Self { keep_all: true, langs: Vec::new(), chapters: true, attachments: true }
    }
}

/// Languages of the tracks a selection keeps, per kind (audio ordinals first, then
/// subtitles). Used to carry a remembered selection across files whose track layout
/// differs: languages travel with the choice, ordinals do not.
pub fn selected_langs(pi: &ItemProbe, sel: &TrackSelection) -> (Vec<String>, Vec<String>) {
    let audio_ord: Vec<usize> = sel.audio.clone().unwrap_or_else(|| {
        (0..pi.tracks.iter().filter(|t| t.kind == TrackKind::Audio).count()).collect()
    });
    let sub_ord: Vec<usize> = sel.subs.clone().unwrap_or_else(|| {
        (0..pi.tracks.iter().filter(|t| t.kind == TrackKind::Subtitle).count()).collect()
    });
    let al: Vec<String> = pi.tracks.iter()
        .filter(|t| t.kind == TrackKind::Audio && audio_ord.contains(&t.ordinal))
        .map(|t| t.language.clone())
        .collect();
    let sl: Vec<String> = pi.tracks.iter()
        .filter(|t| t.kind == TrackKind::Subtitle && sub_ord.contains(&t.ordinal))
        .map(|t| t.language.clone())
        .collect();
    (al, sl)
}

/// Re-derive a selection on a different probe by matching track languages: keeps, per
/// kind, the ordinals whose language is listed. Episodes of the same series differ in
/// extra audio/subtitle tracks, where a fingerprint match would fail but the languages
/// still identify the intended tracks.
pub fn selection_by_langs(pi: &ItemProbe, audio_langs: &[String], sub_langs: &[String]) -> TrackSelection {
    let audio: Vec<usize> = pi.tracks.iter()
        .filter(|t| t.kind == TrackKind::Audio && audio_langs.iter().any(|l| *l == t.language))
        .map(|t| t.ordinal)
        .collect();
    let subs: Vec<usize> = pi.tracks.iter()
        .filter(|t| t.kind == TrackKind::Subtitle && sub_langs.iter().any(|l| *l == t.language))
        .map(|t| t.ordinal)
        .collect();
    TrackSelection { audio: Some(audio), subs: Some(subs), ext_subs: None, ext_audio: None, chapters: None, attachments: None }
}

#[cfg(test)]
mod remembered_langs_tests {
    use super::*;

    fn ti(kind: TrackKind, index: usize, ordinal: usize, language: &str) -> TrackInfo {
        TrackInfo { kind, index, ordinal, language: language.to_string(), title: String::new(), codec: "ac3".into(), channels: 6, forced: false }
    }

    #[test]
    fn selected_langs_and_remap_survive_a_different_layout() {
        // Master layout: audio ita/eng/spa, subs ita/eng/spa/spa.
        let master = ItemProbe {
            tracks: vec![
                ti(TrackKind::Audio, 1, 0, "ita"),
                ti(TrackKind::Audio, 2, 1, "eng"),
                ti(TrackKind::Audio, 3, 2, "spa"),
                ti(TrackKind::Subtitle, 4, 0, "ita"),
                ti(TrackKind::Subtitle, 5, 1, "eng"),
                ti(TrackKind::Subtitle, 6, 2, "spa"),
            ],
            ext_subs: Vec::new(),
            ext_audio: Vec::new(),
        };
        // User keeps ita+eng audio and ita+eng subs (deselects everything spa).
        let sel = TrackSelection {
            audio: Some(vec![0, 1]),
            subs: Some(vec![0, 1]),
            ext_subs: None,
            ext_audio: None,
            chapters: None,
            attachments: None,
        };
        let (al, sl) = selected_langs(&master, &sel);
        assert_eq!(al, vec!["ita".to_string(), "eng".to_string()]);
        assert_eq!(sl, vec!["ita".to_string(), "eng".to_string()]);
        // A sibling episode with an extra audio track and two spa subs: the fingerprint
        // would differ, but the language remap lands on the same intended tracks.
        let sibling = ItemProbe {
            tracks: vec![
                ti(TrackKind::Audio, 1, 0, "ita"),
                ti(TrackKind::Audio, 2, 1, "spa"),
                ti(TrackKind::Audio, 3, 2, "eng"),
                ti(TrackKind::Subtitle, 4, 0, "ita"),
                ti(TrackKind::Subtitle, 5, 1, "eng"),
                ti(TrackKind::Subtitle, 6, 2, "spa"),
                ti(TrackKind::Subtitle, 7, 3, "spa"),
            ],
            ext_subs: Vec::new(),
            ext_audio: Vec::new(),
        };
        let remapped = selection_by_langs(&sibling, &al, &sl);
        assert_eq!(remapped.audio, Some(vec![0, 2]));
        assert_eq!(remapped.subs, Some(vec![0, 1]));
    }
}
/// Every field is optional: `None` inherits from the SESSION [`TrackFilter`] (or keep-all).
/// Per-file explicit track override (the queue "Options…" popup / single-file Tracks).
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct TrackSelection {
    /// Internal audio stream ordinals to keep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<Vec<usize>>,
    /// Internal subtitle stream ordinals to keep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subs: Option<Vec<usize>>,
    /// Discovered external .srt indices to keep (indices into the discovery list order).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ext_subs: Option<Vec<usize>>,
    /// Discovered external audio indices to keep (same indexing rule as `ext_subs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ext_audio: Option<Vec<usize>>,
    /// Chapters on/off; `None` inherits the SESSION default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapters: Option<bool>,
    /// Attachments on/off; `None` inherits the SESSION default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<bool>,
}

/// Fully resolved selection handed to the remux. Inside every field, `None` = keep all and
/// `Some(v)` = keep exactly the listed ordinals/indices; an empty `Some(vec![])` keeps nothing.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ResolvedTracks {
    pub audio: Option<Vec<usize>>,
    pub subs: Option<Vec<usize>>,
    pub ext_subs: Option<Vec<usize>>,
    pub ext_audio: Option<Vec<usize>>,
    pub chapters: bool,
    pub attachments: bool,
}

/// Normalize a language tag: lowercase, empty/`und`/`none`/`mul`/`unknown`/`zxx` collapse to
/// `"und"`, common two-letter codes expand, and ISO-639-2/B bibliographic forms (`fre`, `chi`,
/// `ger`, `dut` — what the Matroska muxer writes) canonicalise to their ISO-639-2/T terminological
/// forms (`fra`, `zho`, `deu`, `nld` — what disc metadata and the UI use) so filter tokens
/// (`ita`, `eng`, `und`) match regardless of how the tag was spelled.
pub fn norm_lang(l: &str) -> String {
    let l = l.trim().to_ascii_lowercase();
    match l.as_str() {
        "" | "und" | "none" | "mul" | "unknown" | "zxx" => "und".to_string(),
        "it" => "ita".to_string(),
        "en" => "eng".to_string(),
        "fr" => "fra".to_string(),
        "de" => "deu".to_string(),
        "es" => "spa".to_string(),
        "pt" => "por".to_string(),
        "ru" => "rus".to_string(),
        "ja" => "jpn".to_string(),
        "ko" => "kor".to_string(),
        "zh" => "zho".to_string(),
        "ar" => "ara".to_string(),
        "nl" => "nld".to_string(),
        // Canonicalise ISO-639-2/B bibliographic codes to their 639-2/T terminological form:
        // the Matroska muxer writes the B forms (fre, chi, ger, dut) while disc metadata and the
        // UI use the T forms (fra, zho, deu, nld), so a language filter must compare them equal.
        "fre" => "fra".to_string(),
        "chi" => "zho".to_string(),
        "ger" => "deu".to_string(),
        "dut" => "nld".to_string(),
        other => other.to_string(),
    }
}

/// True when a stream's language matches any of the filter tokens.
pub fn lang_matches(track_lang: &str, tokens: &[String]) -> bool {
    let t = norm_lang(track_lang);
    tokens.iter().any(|tok| norm_lang(tok) == t)
}

/// Fold the SESSION filter, the per-file override and the probed tracks into one resolved
/// selection. Pure (no I/O) so the mapping rules are unit-testable.
///
/// `ext_sub_langs` / `ext_audio_langs` are the languages of the discovered external files, in
/// discovery order — the same order [`join_and_remux`](crate::chunk_encode) re-discovers them in.
pub fn resolve(
    filter: &TrackFilter,
    item: Option<&TrackSelection>,
    tracks: &[TrackInfo],
    ext_sub_langs: &[String],
    ext_audio_langs: &[String],
) -> ResolvedTracks {
    let pick_internal = |kind: TrackKind| -> Option<Vec<usize>> {
        if let Some(sel) = item {
            let o = if kind == TrackKind::Audio { sel.audio.as_ref() } else { sel.subs.as_ref() };
            if let Some(v) = o {
                return Some(v.clone());
            }
        }
        if filter.keep_all {
            return None;
        }
        Some(
            tracks
                .iter()
                .filter(|t| t.kind == kind && lang_matches(&t.language, &filter.langs))
                .map(|t| t.ordinal)
                .collect(),
        )
    };
    let pick_ext = |override_o: Option<&Vec<usize>>, langs_of_files: &[String]| -> Option<Vec<usize>> {
        if let Some(v) = override_o {
            return Some(v.clone());
        }
        if filter.keep_all {
            return None;
        }
        Some(
            langs_of_files
                .iter()
                .enumerate()
                .filter(|(_, l)| lang_matches(l, &filter.langs))
                .map(|(i, _)| i)
                .collect(),
        )
    };
    ResolvedTracks {
        audio: pick_internal(TrackKind::Audio),
        subs: pick_internal(TrackKind::Subtitle),
        ext_subs: pick_ext(item.and_then(|s| s.ext_subs.as_ref()), ext_sub_langs),
        ext_audio: pick_ext(item.and_then(|s| s.ext_audio.as_ref()), ext_audio_langs),
        chapters: item.and_then(|s| s.chapters).unwrap_or(filter.chapters),
        attachments: item.and_then(|s| s.attachments).unwrap_or(filter.attachments),
    }
}

/// Track listing + discovered external files for one source, captured lazily when the queue
/// "Options…" popup opens (never during a folder drop).
#[derive(Clone, Debug, Default)]
pub struct ItemProbe {
    pub tracks: Vec<TrackInfo>,
    /// `(display path, language, title, forced)` per discovered external .srt file.
    pub ext_subs: Vec<(String, String, String, bool)>,
    /// `(display path, language, title)` per discovered external audio file.
    pub ext_audio: Vec<(String, String, String)>,
}

/// Stable fingerprint of a probe result, used to compare the track *layout* of two sources:
/// kind + language + codec + channels + forced flag per internal stream, plus the number of
/// discovered external files. Two sources with the same fingerprint share the same mapping, so
/// a per-ordinal [`TrackSelection`] is interchangeable between them (the queue's
/// "Apply to folder" stream sync only propagates across matching fingerprints).
pub fn fingerprint(pi: &ItemProbe) -> String {
    let mut s = String::new();
    for t in &pi.tracks {
        let kind = match t.kind { TrackKind::Audio => "a", TrackKind::Subtitle => "s" };
        s.push_str(&format!("{kind}|{}|{}|{}|{}\n", t.language, t.codec, t.channels, t.forced));
    }
    s.push_str(&format!("|ext:{}|{}", pi.ext_subs.len(), pi.ext_audio.len()));
    s
}

/// Probe one source's internal audio/subtitle streams and discover its external files.
/// Runs on the UI's background probe thread; a Blu-ray folder probes the extracted playlist
/// only when given one, so callers pass the file (or MKV) path they want listed.
pub fn probe_item(
    input: &std::path::Path,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> ItemProbe {
    let bd_root = crate::bluray::detect_bluray_root(input);
    let (ext_subs, ext_audio) = match &bd_root {
        Some(root) => crate::bluray::discover_bd_extras(root),
        None => (
            crate::subtitles::discover_external_subtitles(input),
            crate::external_audio::discover_external_audio(input),
        ),
    };
    let tracks = probe_tracks(input, log, cancelled, registry);
    ItemProbe {
        tracks,
        ext_subs: ext_subs.iter().map(|s| (s.path.display().to_string(), s.language.clone(), s.title.clone(), s.forced)).collect(),
        ext_audio: ext_audio.iter().map(|a| (a.path.display().to_string(), a.language.clone(), a.title.clone())).collect(),
    }
}

/// List the internal audio/subtitle streams of one media file via ffprobe (audio and subtitle
/// streams counted separately; the ordinal is what the remux `-map 1:a:<n>` / `1:s:<n>` use).
pub fn probe_tracks(
    input: &std::path::Path,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> Vec<TrackInfo> {
    let ff = crate::embed::ffprobe_path();
    // `stream_tags=` / `stream_disposition=` make ffprobe emit the tag and disposition objects
    // nested under "tags" / "disposition" — parsed case-insensitively (MKV often emits
    // "LANGUAGE" / "TITLE").
    let args: Vec<String> = vec![
        ff.to_string_lossy().into_owned(),
        "-v".into(), "error".into(),
        "-show_entries".into(),
        "stream=index,codec_type,codec_name,channels:stream_tags=language,title:stream_disposition=default,forced".into(),
        "-of".into(), "json".into(),
        input.to_string_lossy().into_owned(),
    ];
    let (ok, stdout, _stderr) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
    if !ok || stdout.trim().is_empty() {
        return Vec::new();
    }
    parse_probe_json(&stdout)
}

/// Parse ffprobe's `-of json` stream list into [`TrackInfo`]s. Pure (no I/O) so the tag and
/// disposition parsing is unit-testable.
pub fn parse_probe_json(json_text: &str) -> Vec<TrackInfo> {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(json_text) else { return Vec::new(); };
    let mut out = Vec::new();
    let mut audio_n = 0usize;
    let mut sub_n = 0usize;
    if let Some(streams) = json.get("streams").and_then(|s| s.as_array()) {
        for st in streams {
            let ctype = st.get("codec_type").and_then(|v| v.as_str()).unwrap_or("");
            let kind = match ctype {
                "audio" => TrackKind::Audio,
                "subtitle" => TrackKind::Subtitle,
                _ => continue,
            };
            let ordinal = if kind == TrackKind::Audio { let o = audio_n; audio_n += 1; o } else { let o = sub_n; sub_n += 1; o };
            let index = st.get("index").and_then(|v| v.as_u64()).unwrap_or(ordinal as u64) as usize;
            let channels = st.get("channels").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let language = norm_lang(&tag_str(st, "language").unwrap_or_default());
            let title = tag_str(st, "title").unwrap_or_default();
            let codec = st.get("codec_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let forced = st.pointer("/disposition/forced").and_then(|v| v.as_u64()).unwrap_or(0) == 1
                || title.to_ascii_lowercase().contains("forced");
            out.push(TrackInfo { kind, index, ordinal, language, title, codec, channels, forced });
        }
    }
    out
}

/// Read one tag from a stream's nested `"tags"` object, matching the key case-insensitively
/// (MKV files often emit `"LANGUAGE"` / `"TITLE"` instead of the lowercase forms).
fn tag_str(st: &serde_json::Value, name: &str) -> Option<String> {
    let tags = st.get("tags")?.as_object()?;
    for (k, v) in tags {
        if k.eq_ignore_ascii_case(name) {
            if let Some(s) = v.as_str() {
                return Some(s.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(kind: TrackKind, ordinal: usize, lang: &str) -> TrackInfo {
        TrackInfo { kind, index: ordinal, ordinal, language: lang.to_string(), title: String::new(), codec: "ac3".to_string(), channels: 0, forced: false }
    }

    #[test]
    fn fingerprint_matches_identical_layouts_and_differs_on_change() {
        let probe = |langs: &[&str]| ItemProbe {
            tracks: langs.iter().enumerate().map(|(i, l)| t(TrackKind::Audio, i, l)).collect(),
            ext_subs: Vec::new(),
            ext_audio: Vec::new(),
        };
        assert_eq!(fingerprint(&probe(&["eng", "ita"])), fingerprint(&probe(&["eng", "ita"])));
        assert_ne!(fingerprint(&probe(&["eng", "ita"])), fingerprint(&probe(&["eng"])), "track count must differ");
        assert_ne!(fingerprint(&probe(&["eng", "ita"])), fingerprint(&probe(&["eng", "fra"])), "language must differ");
    }

    #[test]
    fn parse_probe_json_reads_nested_and_uppercase_tags() {
        // Nested lowercase tags + uppercase "LANGUAGE" (MKV style) + a video stream to skip +
        // a stream with no language tag at all.
        let json = r#"{
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "av1" },
                { "index": 2, "codec_type": "audio", "codec_name": "dts", "channels": 6,
                  "tags": { "language": "jpn", "title": "Main" }, "disposition": { "forced": 0 } },
                { "index": 3, "codec_type": "audio", "codec_name": "ac3", "channels": 6,
                  "tags": { "LANGUAGE": "ita" }, "disposition": { "forced": 0 } },
                { "index": 4, "codec_type": "subtitle", "codec_name": "subrip",
                  "tags": { "language": "eng" }, "disposition": { "forced": 1 } },
                { "index": 5, "codec_type": "subtitle", "codec_name": "subrip",
                  "disposition": { "forced": 0 } }
            ]
        }"#;
        let tracks = parse_probe_json(json);
        assert_eq!(tracks.len(), 4, "the video stream must be skipped, audio+subtitle kept");
        assert_eq!(tracks[0].index, 2);
        assert_eq!(tracks[0].language, "jpn");
        assert_eq!(tracks[0].title, "Main");
        assert_eq!(tracks[0].channels, 6);
        assert_eq!(tracks[0].ordinal, 0);
        assert_eq!(tracks[1].language, "ita", "uppercase LANGUAGE key must be read");
        assert_eq!(tracks[1].title, "");
        assert_eq!(tracks[1].ordinal, 1);
        assert_eq!(tracks[2].language, "eng");
        assert!(tracks[2].forced, "disposition.forced=1 marks the subtitle forced");
        assert_eq!(tracks[3].language, "und", "a missing language tag reports und");
        assert_eq!(tracks[3].index, 5);
        assert!(!tracks[3].forced);
    }

    #[test]
    fn norm_lang_maps_two_letter_codes_and_unknown_values() {
        assert_eq!(norm_lang("it"), "ita");
        assert_eq!(norm_lang("EN"), "eng");
        assert_eq!(norm_lang(""), "und");
        assert_eq!(norm_lang("und"), "und");
        assert_eq!(norm_lang("mul"), "und");
        assert_eq!(norm_lang("ita"), "ita");
        assert_eq!(norm_lang("de"), "deu");
    }

    #[test]
    fn norm_lang_canonicalizes_matroska_b_codes_to_t() {
        // The Matroska muxer writes ISO-639-2/B forms while disc metadata and the UI use the
        // 639-2/T forms; both must normalise to one token so a language filter still matches.
        assert_eq!(norm_lang("fre"), "fra");
        assert_eq!(norm_lang("fra"), "fra");
        assert_eq!(norm_lang("fr"), "fra");
        assert_eq!(norm_lang("chi"), "zho");
        assert_eq!(norm_lang("zho"), "zho");
        assert_eq!(norm_lang("zh"), "zho");
        assert_eq!(norm_lang("ger"), "deu");
        assert_eq!(norm_lang("dut"), "nld");
        // Unaffected codes pass through untouched.
        assert_eq!(norm_lang("eng"), "eng");
        assert_eq!(norm_lang("spa"), "spa");
        assert_eq!(norm_lang("kor"), "kor");
        assert_eq!(norm_lang("tha"), "tha");
        // And a B-form track matches a T-form filter token.
        assert!(crate::tracks::lang_matches("fre", &["fra".to_string()]));
        assert!(crate::tracks::lang_matches("chi", &["zho".to_string()]));
    }

    #[test]
    fn resolve_keep_all_default_is_none_everywhere() {
        let tracks = vec![t(TrackKind::Audio, 0, "ita"), t(TrackKind::Subtitle, 0, "eng")];
        let r = resolve(&TrackFilter::default(), None, &tracks, &["ita".to_string()], &[]);
        assert_eq!(r.audio, None);
        assert_eq!(r.subs, None);
        assert_eq!(r.ext_subs, None);
        assert_eq!(r.ext_audio, None);
        assert!(r.chapters && r.attachments);
    }

    #[test]
    fn resolve_language_filter_selects_matching_ordinals() {
        // Two audio (ita, eng, und) + two subtitle (ita, eng) streams; keep ita + und only.
        let tracks = vec![
            t(TrackKind::Audio, 0, "ita"),
            t(TrackKind::Audio, 1, "eng"),
            t(TrackKind::Audio, 2, "und"),
            t(TrackKind::Subtitle, 0, "ita"),
            t(TrackKind::Subtitle, 1, "eng"),
        ];
        let f = TrackFilter { keep_all: false, langs: vec!["ita".to_string(), "und".to_string()], chapters: true, attachments: true };
        let r = resolve(&f, None, &tracks, &["eng".to_string(), "ita".to_string()], &[]);
        assert_eq!(r.audio, Some(vec![0, 2]));
        assert_eq!(r.subs, Some(vec![0]));
        // External files follow the same language rule: only the ita one (index 1) is kept.
        assert_eq!(r.ext_subs, Some(vec![1]));
        assert_eq!(r.ext_audio, Some(vec![]));
    }

    #[test]
    fn resolve_empty_language_list_drops_internal_and_external() {
        let tracks = vec![t(TrackKind::Audio, 0, "ita")];
        let f = TrackFilter { keep_all: false, langs: vec![], chapters: true, attachments: true };
        let r = resolve(&f, None, &tracks, &["ita".to_string()], &["ita".to_string()]);
        assert_eq!(r.audio, Some(vec![]));
        assert_eq!(r.subs, Some(vec![]));
        assert_eq!(r.ext_subs, Some(vec![]));
        assert_eq!(r.ext_audio, Some(vec![]));
    }

    #[test]
    fn item_override_wins_and_chapters_attach_inherit_or_override() {
        let tracks = vec![t(TrackKind::Audio, 0, "ita"), t(TrackKind::Audio, 1, "eng")];
        let f = TrackFilter { keep_all: false, langs: vec!["ita".to_string()], chapters: true, attachments: true };
        // Per-file override: keep only the eng audio stream; chapters off, attachments inherited.
        let sel = TrackSelection {
            audio: Some(vec![1]),
            chapters: Some(false),
            ..Default::default()
        };
        let r = resolve(&f, Some(&sel), &tracks, &[], &[]);
        assert_eq!(r.audio, Some(vec![1]));
        assert_eq!(r.subs, Some(vec![])); // filter applies (no subtitle streams listed)
        assert!(!r.chapters);
        assert!(r.attachments); // inherited from the filter
        // With keep-all filter and no item override the remux stays on the historical path.
        let r2 = resolve(&TrackFilter::default(), None, &tracks, &[], &[]);
        assert_eq!(r2.audio, None);
    }

    #[test]
    fn item_ext_override_wins_over_language_filter() {
        let f = TrackFilter { keep_all: false, langs: vec!["eng".to_string()], chapters: true, attachments: true };
        let sel = TrackSelection { ext_audio: Some(vec![2]), ..Default::default() };
        let r = resolve(&f, Some(&sel), &[], &["ita".to_string()], &["eng".to_string(), "eng".to_string(), "ita".to_string()]);
        assert_eq!(r.ext_audio, Some(vec![2]));
        assert_eq!(r.ext_subs, Some(vec![]));
    }

    #[test]
    fn track_filter_serde_defaults_and_roundtrip() {
        // A settings.json without "track_filter" (or an empty object) deserializes to keep-all.
        let f: TrackFilter = serde_json::from_str("{}").unwrap();
        assert_eq!(f, TrackFilter::default());
        assert!(f.keep_all && f.chapters && f.attachments && f.langs.is_empty());
        // Round-trip with explicit values.
        let f2 = TrackFilter { keep_all: false, langs: vec!["ita".to_string()], chapters: false, attachments: true };
        let json = serde_json::to_value(&f2).unwrap();
        let back: TrackFilter = serde_json::from_value(json).unwrap();
        assert_eq!(back, f2);
    }

    #[test]
    fn track_selection_omits_none_fields_and_roundtrips() {
        // Default selection serializes to an empty object (queue_state.json stays clean).
        let v = serde_json::to_value(TrackSelection::default()).unwrap();
        assert_eq!(v, serde_json::json!({}));
        let sel = TrackSelection { audio: Some(vec![0, 2]), chapters: Some(false), ..Default::default() };
        let json = serde_json::to_value(&sel).unwrap();
        assert_eq!(json.get("subs"), None);
        assert_eq!(json.get("ext_subs"), None);
        let back: TrackSelection = serde_json::from_value(json).unwrap();
        assert_eq!(back, sel);
        // A legacy entry without the new keys loads as the default (all inherit).
        let legacy: TrackSelection = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy, TrackSelection::default());
    }
}