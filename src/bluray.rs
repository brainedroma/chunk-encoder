//! Blu-ray folder (BDMV) source support.
//!
//! A "Blu-ray folder" is a directory rip of a disc: it contains `BDMV/index.bdmv` plus the
//! `BDMV/PLAYLIST/*.mpls`, `BDMV/CLIPINF/*.clpi` and `BDMV/STREAM/*.m2ts` structure. Both
//! `detect_bluray_root` and the playlist selection here mirror libbluray's parsers
//! (mpls_parse.c / navigation.c), so the behaviour matches what `ffmpeg "bluray:<root>"`
//! does with the same data.
//!
//! Integration model: the selected playlist is extracted once into a working MKV next to the
//! output (`-playlist <N> -i "bluray:<root>" -map 0 -c copy`, chapters carried over from the
//! MPLS PlayListMark entries through an ffmetadata input). The standard file-based pipeline
//! then runs on the working MKV unchanged — probing, scene analysis, chunk extraction,
//! closed-loop AV1 encoding, quality verification, MVC 3D stacking and the final remux all
//! keep working on a real file (fast seeks, `fs::exists` guards, chapters via
//! `-map_chapters 1`). External `.srt`/audio discovery and the output stem are anchored on
//! the BD root instead of the working file.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// Blu-ray ticks-per-second: MPLS/CLPI time fields are counted in 1/45000 s units.
pub const BD_TICKS_PER_SEC: f64 = 45000.0;

/// Minimum duration (seconds) for a playlist to count as a main-feature candidate. Shorter
/// playlists (menus, trailers, sub-10-minute background loops) are never auto-selected and are
/// listed below the candidates in the playlist dropdown.
pub const CANDIDATE_MIN_SECS: f64 = 600.0;

/// One `.mpls` playlist discovered under `BDMV/PLAYLIST` (or its BACKUP fallback).
#[derive(Debug, Clone, PartialEq)]
pub struct BdPlaylist {
    /// Playlist number: the numeric part of the `.mpls` file name (`00888.mpls` -> 888).
    pub number: u32,
    /// Total duration in seconds (sum of the PlayItem In/Out spans).
    pub duration_secs: f64,
    /// File name, e.g. `00888.mpls`.
    pub file_name: String,
    /// Chapter marks (PlayListMark entries of type "entry"), sorted by time.
    pub marks: Vec<BdMark>,
    /// The playlist's clips in order, with their trimmed In/Out spans (45 kHz ticks).
    pub clips: Vec<BdClip>,
    /// `(audio, subtitle)` stream counts probed through the `bluray:` protocol for feature-
    /// candidate ranking. `None` = not probed (short playlists are never candidates; with no
    /// probed richness anywhere, auto-selection falls back to the longest playlist).
    pub richness: Option<(usize, usize)>,
}

/// A PlayListMark entry usable as a chapter: reference play item (0-based) + time in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BdMark {
    pub play_item_ref: u32,
    pub time_secs: f64,
}

/// One PlayItem's clip reference: clip name (`00888` -> `STREAM/00888.m2ts`) plus the
/// trimmed In/Out span in 45 kHz ticks.
#[derive(Debug, Clone, PartialEq)]
pub struct BdClip {
    pub name: String,
    pub in_ticks: u32,
    pub out_ticks: u32,
}

/// Result of a successful Blu-ray playlist extraction.
#[derive(Debug)]
pub struct BdExtracted {
    /// The working MKV the pipeline encodes from (lives next to the output; deleted on success).
    pub work: PathBuf,
    /// The temporary ffmetadata chapters file (deleted together with the working MKV).
    pub chapters: Option<PathBuf>,
    /// The playlist that was extracted.
    #[allow(dead_code)]
    pub playlist: BdPlaylist,
    /// Every playlist found on the disc (for logs / UI).
    #[allow(dead_code)]
    pub playlists: Vec<BdPlaylist>,
    /// True when the disc carries an SSIF dependent view (3D MVC Blu-ray).
    pub is_3d: bool,
}

/// Recognize a Blu-ray folder root. Accepts either the folder that contains `BDMV/`
/// (`Movie_Name/BDMV/index.bdmv`) or the `BDMV` folder itself (its parent is returned).
pub fn detect_bluray_root(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    let is_bdmv = path
        .file_name()
        .and_then(|f| f.to_str())
        .map(|n| n.eq_ignore_ascii_case("BDMV"))
        .unwrap_or(false);
    if is_bdmv {
        if path.join("index.bdmv").is_file() {
            return path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf());
        }
        return None;
    }
    if path.join("BDMV").join("index.bdmv").is_file() {
        return Some(path.to_path_buf());
    }
    None
}

fn u16be(b: &[u8], off: usize) -> Option<u16> {
    b.get(off..off + 2).map(|s| u16::from_be_bytes([s[0], s[1]]))
}

fn u32be(b: &[u8], off: usize) -> Option<u32> {
    b.get(off..off + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// Parse an MPLS file (address-driven, like libbluray's mpls_parse.c): the PlayList and
/// PlayListMark sections are located through the header addresses, PlayItems are skipped by
/// their length field so multi-angle/STN variations never desynchronize the parse.
pub fn parse_mpls(bytes: &[u8]) -> Option<(Vec<BdClip>, u64, Vec<BdMark>)> {
    if bytes.len() < 16 || &bytes[0..4] != b"MPLS" {
        return None;
    }
    let pl_start = u32be(bytes, 8)? as usize;
    let pm_start = u32be(bytes, 12)? as usize;
    // ---- PlayList section: length u32, reserved u16, num PlayItems u16, num subpaths u16.
    if pl_start + 8 > bytes.len() {
        return None;
    }
    let pl_len = u32be(bytes, pl_start)? as usize;
    if pl_start + 4 + pl_len > bytes.len() {
        return None;
    }
    let mut pos = pl_start + 4 + 2; // skip length + reserved
    let num_items = u16be(bytes, pos)? as usize;
    pos += 2;
    let num_subpaths = u16be(bytes, pos)? as usize;
    pos += 2;
    let mut clips: Vec<BdClip> = Vec::new();
    let mut duration_ticks: u64 = 0;
    for _ in 0..num_items {
        // PlayItem: length u16, then clip name (5), codec id (4), flags (2), STC id (1),
        // In (u32), Out (u32) ... The whole item is skipped by its length field.
        if pos + 2 > bytes.len() {
            break;
        }
        let item_len = u16be(bytes, pos)? as usize;
        if item_len < 18 || pos + 2 + item_len > bytes.len() {
            break;
        }
        let base = pos + 2;
        let name = String::from_utf8_lossy(&bytes[base..base + 5])
            .trim_end_matches('\0')
            .trim()
            .to_string();
        let in_t = u32be(bytes, base + 12)?;
        let out_t = u32be(bytes, base + 16)?;
        if !name.is_empty() {
            clips.push(BdClip { name, in_ticks: in_t, out_ticks: out_t });
            duration_ticks += out_t.saturating_sub(in_t) as u64;
        }
        pos += 2 + item_len;
    }
    let _ = num_subpaths; // subpaths are not needed for selection/extraction
    // ---- PlayListMark section: length u32, count u16, then 14-byte entries.
    // Only "entry" marks (type 1, libbluray's BD_MARK_ENTRY) become chapters.
    let mut marks: Vec<BdMark> = Vec::new();
    if pm_start > 0 && pm_start + 6 <= bytes.len() {
        let mut mpos = pm_start + 4;
        if let Some(mark_count) = u16be(bytes, mpos) {
            mpos += 2;
            for _ in 0..mark_count {
                if mpos + 14 > bytes.len() {
                    break;
                }
                let mark_type = bytes[mpos + 1];
                let play_item_ref = u16be(bytes, mpos + 2).unwrap_or(0) as u32;
                let time = u32be(bytes, mpos + 4).unwrap_or(0);
                if mark_type == 1 {
                    marks.push(BdMark { play_item_ref, time_secs: time as f64 / BD_TICKS_PER_SEC });
                }
                mpos += 14;
            }
        }
    }
    marks.sort_by(|a, b| a.time_secs.partial_cmp(&b.time_secs).unwrap_or(Ordering::Equal));
    Some((clips, duration_ticks, marks))
}

/// Scan `BDMV/PLAYLIST` (falling back to `BDMV/BACKUP/PLAYLIST`) for `.mpls` files and parse
/// each one. Results are sorted by playlist number.
pub fn list_playlists(root: &Path) -> Vec<BdPlaylist> {
    let mut out: Vec<BdPlaylist> = Vec::new();
    let dirs = [
        root.join("BDMV").join("PLAYLIST"),
        root.join("BDMV").join("BACKUP").join("PLAYLIST"),
    ];
    for dir in dirs {
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let is_mpls = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("mpls"))
                .unwrap_or(false);
            if !is_mpls {
                continue;
            }
            let file_name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let number = match path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok()) {
                Some(n) => n,
                None => continue,
            };
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(_) => continue,
            };
            if let Some((clips, duration_ticks, marks)) = parse_mpls(&bytes) {
                out.push(BdPlaylist {
                    number,
                    duration_secs: duration_ticks as f64 / BD_TICKS_PER_SEC,
                    file_name,
                    marks,
                    clips,
                    richness: None,
                });
            }
        }
        if !out.is_empty() {
            break; // the live PLAYLIST wins over BACKUP
        }
    }
    out.sort_by_key(|p| p.number);
    out
}

/// Select the playlist to encode: the explicit `number` when given (None when the disc has no
/// such playlist), otherwise the main-feature candidate with the richest audio+subtitle track
/// list (ties: longest, then lowest number). When no playlist carries a probed `richness` — e.g.
/// a caller that did not run [`enrich_playlists`] — this falls back to the longest playlist, so
/// the historical behaviour is preserved.
pub fn select_playlist(playlists: &[BdPlaylist], number: Option<u32>) -> Option<&BdPlaylist> {
    if let Some(n) = number {
        return playlists.iter().find(|p| p.number == n);
    }
    // A probed candidate beats an unprobed one; among probed playlists the richest wins, then
    // the longest, then the lowest number. With nothing probed this reduces to longest/lowest.
    fn better(p: &BdPlaylist, b: &BdPlaylist) -> bool {
        match (p.richness, b.richness) {
            (Some((pa, ps)), Some((ba, bs))) => {
                let (pr, br) = (pa + ps, ba + bs);
                if pr != br {
                    return pr > br;
                }
            }
            (Some(_), None) => return true,
            (None, Some(_)) => return false,
            (None, None) => {}
        }
        if p.duration_secs != b.duration_secs {
            return p.duration_secs > b.duration_secs;
        }
        p.number < b.number
    }
    let mut best: Option<&BdPlaylist> = None;
    for p in playlists {
        if best.map(|b| better(p, b)).unwrap_or(true) {
            best = Some(p);
        }
    }
    best
}

/// Probe one playlist's `(audio, subtitle)` stream counts through the `bluray:` protocol. A
/// header-level ffprobe (no decode); `None` when the probe fails. The real movie carries many
/// audio/subtitle tracks while a background loop carries few, which is what ranks candidates.
pub fn probe_playlist_richness(
    root: &Path,
    number: u32,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> Option<(usize, usize)> {
    let ff = crate::embed::ffprobe_path();
    let mut args: Vec<String> = vec![
        ff.to_string_lossy().into(),
        "-v".into(),
        "error".into(),
        "-playlist".into(),
        number.to_string(),
        "-show_entries".into(),
        "stream=codec_type".into(),
        "-of".into(),
        "json".into(),
    ];
    args.extend(["-i".into(), bd_input_url(root)]);
    let (ok, stdout, _stderr) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
    if !ok || stdout.trim().is_empty() {
        return None;
    }
    let json: serde_json::Value = serde_json::from_str(&stdout).ok()?;
    let mut audio = 0usize;
    let mut sub = 0usize;
    if let Some(streams) = json.get("streams").and_then(|s| s.as_array()) {
        for st in streams {
            match st.get("codec_type").and_then(|v| v.as_str()) {
                Some("audio") => audio += 1,
                Some("subtitle") => sub += 1,
                _ => {}
            }
        }
    }
    Some((audio, sub))
}

/// Fill `richness` for every playlist at least [`CANDIDATE_MIN_SECS`] long (the feature
/// candidates). Short playlists are left `None` — probing them would only cost time. Returns a
/// new list; the input is untouched.
pub fn enrich_playlists(
    root: &Path,
    playlists: &[BdPlaylist],
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> Vec<BdPlaylist> {
    playlists
        .iter()
        .map(|p| {
            let mut q = p.clone();
            if p.duration_secs >= CANDIDATE_MIN_SECS {
                q.richness = probe_playlist_richness(root, p.number, log, cancelled, registry);
            }
            q
        })
        .collect()
}

/// Reorder playlists for the dropdown: long feature candidates first — richest audio+subtitle
/// list first, then longest, then lowest number — followed by everything else by playlist
/// number. Pure (no I/O); expects [`enrich_playlists`] to have run so candidates carry richness.
pub fn rank_playlists(playlists: &[BdPlaylist]) -> Vec<BdPlaylist> {
    let mut top: Vec<BdPlaylist> = playlists
        .iter()
        .filter(|p| p.duration_secs >= CANDIDATE_MIN_SECS)
        .cloned()
        .collect();
    let mut rest: Vec<BdPlaylist> = playlists
        .iter()
        .filter(|p| p.duration_secs < CANDIDATE_MIN_SECS)
        .cloned()
        .collect();
    top.sort_by(|a, b| {
        let ra = a.richness.map(|(x, y)| x + y).unwrap_or(0);
        let rb = b.richness.map(|(x, y)| x + y).unwrap_or(0);
        rb.cmp(&ra)
            .then(b.duration_secs.partial_cmp(&a.duration_secs).unwrap_or(Ordering::Equal))
            .then(a.number.cmp(&b.number))
    });
    rest.sort_by_key(|p| p.number);
    top.extend(rest);
    top
}

/// List one playlist's streams (codec, language, title, forced) through the `bluray:` protocol
/// so the Tracks menu can offer real stream selection for a Blu-ray source. Parsed with
/// `tracks::parse_probe_json`, so the ordinals match the extracted working MKV the remux maps.
///
/// The `bluray:` demuxer does not expose per-stream languages, so they are injected from the
/// playlist's CLIPINF (.clpi) STN tables, matched by MPEG-TS stream id (0x11xx audio / 0x12xx
/// subtitle). A stream whose id cannot be matched stays `"und"`.
pub fn probe_bd_playlist_streams(
    root: &Path,
    pl: &BdPlaylist,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> Vec<crate::tracks::TrackInfo> {
    let ff = crate::embed::ffprobe_path();
    let mut args: Vec<String> = vec![
        ff.to_string_lossy().into(),
        "-v".into(),
        "error".into(),
        "-playlist".into(),
        pl.number.to_string(),
        "-show_entries".into(),
        "stream=index,codec_type,codec_name,id,channels:stream_tags=language,title:stream_disposition=forced".into(),
        "-of".into(),
        "json".into(),
    ];
    args.extend(["-i".into(), bd_input_url(root)]);
    let (ok, stdout, _stderr) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
    if !ok || stdout.trim().is_empty() {
        return Vec::new();
    }
    let mut tracks = crate::tracks::parse_probe_json(&stdout);
    // Inject the languages from the CLPI STN tables (the bluray: probe reports none). The id list
    // is aligned with `tracks` because both walk the same streams in the same order.
    let ids = probe_stream_ids(&stdout);
    if ids.len() == tracks.len() && !ids.is_empty() {
        let langs = clip_stream_languages(root, &pl.clips);
        for (tr, id) in tracks.iter_mut().zip(ids.iter()) {
            if let Some(l) = langs.get(id) {
                tr.language = crate::tracks::norm_lang(l);
            }
        }
    }
    tracks
}

/// Extract the MPEG-TS stream id (`"0x1100"`) of every audio/subtitle stream from a probe JSON,
/// in the same order `parse_probe_json` keeps them (video/data skipped) so the two lists zip.
/// A stream without a parseable id gets a `u16::MAX` placeholder to preserve alignment.
fn probe_stream_ids(json_text: &str) -> Vec<u16> {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(json_text) else { return Vec::new(); };
    let mut out = Vec::new();
    if let Some(streams) = json.get("streams").and_then(|s| s.as_array()) {
        for st in streams {
            let ctype = st.get("codec_type").and_then(|v| v.as_str()).unwrap_or("");
            if ctype != "audio" && ctype != "subtitle" {
                continue;
            }
            let id = st.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let hex = id.strip_prefix("0x").or_else(|| id.strip_prefix("0X")).unwrap_or(id);
            match u32::from_str_radix(hex, 16) {
                Ok(v) => out.push(v as u16),
                Err(_) => out.push(u16::MAX),
            }
        }
    }
    out
}

/// Map MPEG-TS stream id → ISO-639 language for every stream registered in the CLIPINF (.clpi)
/// files of the given clips. The `bluray:` demuxer reports no languages, but the CLPI STN tables
/// do; this labels the BD tracks in the Tracks menu.
pub fn clip_stream_languages(root: &Path, clips: &[BdClip]) -> std::collections::HashMap<u16, String> {
    let mut map: std::collections::HashMap<u16, String> = std::collections::HashMap::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for clip in clips {
        if clip.name.is_empty() || !seen.insert(clip.name.clone()) {
            continue;
        }
        let clpi = [
            root.join("BDMV").join("CLIPINF").join(format!("{}.clpi", clip.name)),
            root.join("BDMV").join("BACKUP").join("CLIPINF").join(format!("{}.clpi", clip.name)),
        ]
        .into_iter()
        .find(|p| p.is_file());
        if let Some(bytes) = clpi.and_then(|p| std::fs::read(p).ok()) {
            for (sid, lang) in parse_stn_languages(&bytes) {
                map.entry(sid).or_insert(lang);
            }
        }
    }
    map
}

/// Scan a CLPI's bytes for STN-table entries, returning stream id → language. An entry is
/// `[stream_id 2B][0x15 attr][language 4B][pad…]` with stream_id 0x11xx = audio, 0x12xx =
/// subtitle. The 4-byte language field holds a three-letter code; audio entries carry a leading
/// marker byte (e.g. `aeng`) while subtitle entries are null-terminated (`eng\0`) — taking the
/// last three ASCII letters handles both. Pure (no I/O) so it is unit-testable.
fn parse_stn_languages(bytes: &[u8]) -> std::collections::HashMap<u16, String> {
    let mut map: std::collections::HashMap<u16, String> = std::collections::HashMap::new();
    let mut i = 0usize;
    while i + 8 <= bytes.len() {
        if (bytes[i] == 0x11 || bytes[i] == 0x12) && bytes[i + 2] == 0x15 {
            let sid = ((bytes[i] as u16) << 8) | bytes[i + 1] as u16;
            let letters: Vec<char> = bytes[i + 4..i + 8]
                .iter()
                .filter(|b| b.is_ascii_alphabetic())
                .map(|b| *b as char)
                .collect();
            if letters.len() >= 3 {
                let lang: String = letters[letters.len() - 3..].iter().collect();
                map.entry(sid).or_insert(lang.to_ascii_lowercase());
            }
        }
        i += 1;
    }
    map
}

/// True when the disc carries SSIF dependent-view streams (3D MVC Blu-ray).
pub fn has_ssif(root: &Path) -> bool {
    for dir in [root.join("BDMV").join("STREAM"), root.join("BDMV").join("BACKUP").join("STREAM")] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for entry in rd.flatten() {
                let is_ssif = entry
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("ssif"))
                    .unwrap_or(false);
                if is_ssif {
                    return true;
                }
            }
        }
    }
    false
}

/// The `bluray:` input URL for a BD root (the protocol libbluray-backed ffmpeg build exposes).
pub fn bd_input_url(root: &Path) -> String {
    format!("bluray:{}", root.display())
}

/// ffmpeg input arguments for a Blu-ray source: the `-playlist <N>` selection followed by the
/// `bluray:` URL. Both must precede `-i`; the option applies to the input being opened.
pub fn input_args(root: &Path, number: Option<u32>) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    if let Some(n) = number {
        a.push("-playlist".into());
        a.push(n.to_string());
    }
    a.push("-i".into());
    a.push(bd_input_url(root));
    a
}

/// Output stem for a BD root: the root folder's name (`Movie_Name/` -> `Movie_Name`).
pub fn output_stem(root: &Path) -> String {
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Movie".to_string());
    // Windows-style paths can reach this code on a Unix host (queue state or CLI args
    // synced from Windows): backslashes are not separators there, so `file_name()`
    // returns the whole string. Strip everything up to the last separator either way.
    match name.rsplit(['/', '\\']).next() {
        Some(tail) if !tail.is_empty() => tail.to_string(),
        _ => name,
    }
}

/// Format a duration as `HhMMmSSs` / `MmSSs` for logs and UI labels.
pub fn fmt_bd_duration(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{}h{:02}m{:02}s", h, m, s)
    } else {
        format!("{}m{:02}s", m, s)
    }
}

/// Write the chapters ffmetadata file for a playlist's marks. Format verified against the
/// bundled ffmpeg: `;FFMETADATA1` magic, then `[CHAPTER]` blocks with `TIMEBASE=1/1000` and
/// integer-millisecond `START`/`END` (this build's ffmetadata reader ignores anything else).
/// Chapters are built from the sorted mark times; the last one runs to `duration_secs`.
pub fn write_chapters_file(marks: &[BdMark], duration_secs: f64, path: &Path) -> std::io::Result<()> {
    let mut starts: Vec<f64> = marks.iter().map(|m| m.time_secs).collect();
    starts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    starts.dedup_by(|a, b| (*a - *b).abs() < 0.001);
    // Marks at or beyond the playlist duration would produce zero/negative-length chapters.
    starts.retain(|t| *t < duration_secs);
    let mut s = String::from(";FFMETADATA1\n");
    for (i, &start) in starts.iter().enumerate() {
        let end = if i + 1 < starts.len() { starts[i + 1] } else { duration_secs };
        if !(end > start) {
            continue;
        }
        let start_ms = (start * 1000.0).round() as i64;
        let end_ms = (end * 1000.0).round() as i64;
        s.push_str(&format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\n", start_ms, end_ms));
    }
    std::fs::write(path, s)
}

/// Build the extraction command for one playlist: `-playlist <N> -i "bluray:<root>"` plus the
/// optional chapters input, `-map 0 -c copy` into the working MKV. The resolved internal track
/// languages (`audio_langs` / `sub_langs`, in stream order) are written as per-stream metadata
/// because the `bluray:` demuxer reports none — the engine's language filter and the final remux
/// then see real languages. Pure function so tests can assert the exact argument construction.
pub fn extraction_args(
    root: &Path,
    number: u32,
    chapters: Option<&Path>,
    work: &Path,
    audio_langs: &[String],
    sub_langs: &[String],
) -> Vec<String> {
    let mut a: Vec<String> = vec![
        crate::embed::ffmpeg_path().to_string_lossy().into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
    ];
    a.extend(input_args(root, Some(number)));
    if let Some(cp) = chapters {
        a.extend(["-i".into(), cp.display().to_string()]);
        a.extend(["-map".into(), "0".into()]);
        a.extend(["-map_chapters".into(), "1".into()]);
    } else {
        a.extend(["-map".into(), "0".into()]);
    }
    a.extend(["-c".into(), "copy".into()]);
    for (i, lang) in audio_langs.iter().enumerate() {
        if !lang.is_empty() && lang != "und" {
            a.push(format!("-metadata:s:a:{i}"));
            a.push(format!("language={lang}"));
        }
    }
    for (j, lang) in sub_langs.iter().enumerate() {
        if !lang.is_empty() && lang != "und" {
            a.push(format!("-metadata:s:s:{j}"));
            a.push(format!("language={lang}"));
        }
    }
    a.push(work.display().to_string());
    a
}

/// Total size of the clip files a playlist references (for the disk pre-flight before the
/// working copy exists).
pub fn playlist_size_bytes(root: &Path, pl: &BdPlaylist) -> u64 {
    let mut total = 0u64;
    for clip in &pl.clips {
        let p = root.join("BDMV").join("STREAM").join(format!("{}.m2ts", clip.name));
        total += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    }
    total
}

/// Discover the external `.srt` subtitles and audio files that belong to a BD root: files
/// placed INSIDE the root folder or NEXT TO it, matched against the root's folder name
/// (`Movie_Name.it.srt`, `Movie_Name.eng.ac3`, ...). Results are deduplicated by path.
pub fn discover_bd_extras(
    root: &Path,
) -> (Vec<crate::subtitles::ExternalSubtitle>, Vec<crate::external_audio::ExternalAudio>) {
    let stem = output_stem(root);
    // Inside the root: a pseudo source path `<root>/<stem>.srt` makes the discovery scan the
    // root folder itself with the root name as the stem.
    let inside = root.join(format!("{}.srt", stem));
    let mut subs = crate::subtitles::discover_external_subtitles(&inside);
    let mut auds = crate::external_audio::discover_external_audio(&inside);
    // Next to the root: the same rule applied to the parent folder.
    for s in crate::subtitles::discover_external_subtitles(root) {
        if !subs.iter().any(|x| x.path == s.path) {
            subs.push(s);
        }
    }
    for a in crate::external_audio::discover_external_audio(root) {
        if !auds.iter().any(|x| x.path == a.path) {
            auds.push(a);
        }
    }
    subs.sort_by_key(|a| a.file_name_lower());
    auds.sort_by_key(|a| a.file_name_lower());
    (subs, auds)
}

/// Extract the selected playlist of a Blu-ray folder into a working MKV next to the output.
///
/// Flow: list + parse every MPLS, log the playlist table, select (explicit number or longest),
/// pre-flight the disk with the playlist's clip size, then run
/// `-playlist <N> -i "bluray:<root>" [-i <chapters>] -map 0 [-map_chapters 1] -c copy <work>`.
/// When the bluray protocol fails — most commonly a playlist shorter than libbluray's 180 s
/// title floor — the clips are extracted directly from `BDMV/STREAM/*.m2ts` and concatenated
/// instead (same output, no disc navigation needed).
pub fn extract_playlist(
    root: &Path,
    playlist_number: Option<u32>,
    output: &str,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> Result<BdExtracted, String> {
    let playlists = list_playlists(root);
    if playlists.is_empty() {
        return Err(format!(
            "No playable MPLS playlists found under {}",
            root.join("BDMV").join("PLAYLIST").display()
        ));
    }
    crate::ffmpeg::log_push(log, format!("[BD] Blu-ray folder: {}", root.display()));
    // Auto-selection ranks candidates by feature richness (most audio+subtitle streams), so
    // probe the long playlists before selecting; an explicit --bd-playlist needs no probing.
    let playlists = if playlist_number.is_none() {
        enrich_playlists(root, &playlists, log, cancelled, registry)
    } else {
        playlists
    };
    let table = playlists
        .iter()
        .map(|p| format!("{:05} ({})", p.number, fmt_bd_duration(p.duration_secs)))
        .collect::<Vec<_>>()
        .join(", ");
    crate::ffmpeg::log_push(log, format!("[BD] {} playlist(s): {}", playlists.len(), table));
    let sel = match select_playlist(&playlists, playlist_number) {
        Some(p) => p.clone(),
        None => {
            return Err(format!(
                "Playlist {:05} not found on this disc (available: {})",
                playlist_number.unwrap_or(0),
                table
            ))
        }
    };
    crate::ffmpeg::log_push(log, format!(
        "[BD] selected playlist {:05} ({}){}",
        sel.number,
        fmt_bd_duration(sel.duration_secs),
        if playlist_number.is_some() { " (explicit)" } else { " (longest)" }
    ));
    let is_3d = has_ssif(root);
    if is_3d {
        crate::ffmpeg::log_push(log, "[BD] 3D Blu-ray detected (SSIF dependent view present) — the MVC 3D pipeline will be used".to_string());
    }

    // Pre-flight: the working copy plus the usual ~2x work-dir artifacts must fit before the
    // extraction starts writing.
    let clip_size = playlist_size_bytes(root, &sel);
    if let Some(free) = crate::disk::free_space(std::path::Path::new(output)) {
        let needed = crate::disk::estimate_needed(clip_size) + clip_size;
        if free < needed {
            return Err(format!(
                "Not enough disk space for Blu-ray extraction '{}': {} free, ~{} needed (playlist {} + working copy + work-dir artifacts + 256 MB headroom)",
                output,
                crate::disk::human_size(free),
                crate::disk::human_size(needed),
                crate::disk::human_size(clip_size),
            ));
        }
    }

    // Working MKV + chapters file next to the output (hidden dot-files, removed on success).
    let out_path = Path::new(output);
    let stem = out_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "bd".to_string());
    let work_dir = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let work = work_dir.join(format!(".av1_bd_{}.mkv", stem));
    let chapters = if sel.marks.is_empty() {
        None
    } else {
        let cp = work_dir.join(format!(".av1_bd_{}.chapters.ffmetadata", stem));
        write_chapters_file(&sel.marks, sel.duration_secs, &cp)
            .map_err(|e| format!("Cannot write chapters file {}: {}", cp.display(), e))?;
        Some(cp)
    };

    // Resolve the internal track languages (the bluray: demuxer reports none) so the working
    // MKV carries them: the engine's language filter and the final remux then see real languages.
    let bd_tracks = probe_bd_playlist_streams(root, &sel, log, cancelled, registry);
    let audio_langs: Vec<String> = bd_tracks
        .iter()
        .filter(|t| t.kind == crate::tracks::TrackKind::Audio)
        .map(|t| t.language.clone())
        .collect();
    let sub_langs: Vec<String> = bd_tracks
        .iter()
        .filter(|t| t.kind == crate::tracks::TrackKind::Subtitle)
        .map(|t| t.language.clone())
        .collect();
    let args = extraction_args(root, sel.number, chapters.as_deref(), &work, &audio_langs, &sub_langs);
    let (ok, _stdout, _stderr) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
    if !ok || std::fs::metadata(&work).map(|m| m.len()).unwrap_or(0) == 0 {
        // The bluray protocol failed (e.g. the playlist is below libbluray's 180 s title
        // floor, or the disc navigation chokes): fall back to direct clip extraction.
        crate::ffmpeg::log_warning(log, format!(
            "[BD] bluray: extraction failed for playlist {:05} — falling back to direct clip extraction",
            sel.number
        ));
        extract_from_clips(root, &sel, &work, chapters.as_deref(), log, cancelled, registry)?;
    }
    // (!len > 0) parsed as a bitwise NOT of the u64 and was only correct by accident via
    // the second clause; an empty working file must fail the extraction like a missing one.
    let work_len = std::fs::metadata(&work).map(|m| m.len()).unwrap_or(0);
    if work_len == 0 {
        return Err(format!("Blu-ray extraction produced no working file at {}", work.display()));
    }
    if let Some(c) = cancelled
        && c.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Blu-ray extraction cancelled".to_string());
        }
    Ok(BdExtracted { work, chapters, playlist: sel, playlists, is_3d })
}

/// Fallback extraction used when the `bluray:` protocol cannot serve a playlist (short titles,
/// broken navigation): each PlayItem is cut from its `.m2ts` clip with a stream copy
/// (`-ss <in> -t <dur>`), the parts are concatenated with the concat demuxer, and the chapters
/// ffmetadata file is attached the same way as in the primary path.
fn extract_from_clips(
    root: &Path,
    pl: &BdPlaylist,
    work: &Path,
    chapters: Option<&Path>,
    log: &crate::ffmpeg::CmdLog,
    cancelled: Option<&AtomicBool>,
    registry: Option<&crate::ffmpeg::ProcessRegistry>,
) -> Result<(), String> {
    let ff = crate::embed::ffmpeg_path();
    let stream_dir = root.join("BDMV").join("STREAM");
    let stem = work
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "bd".to_string());
    let parts_dir = work
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
        .join(format!(".av1_bd_parts_{}", stem));
    let _ = std::fs::create_dir_all(&parts_dir);

    let mut list = String::new();
    for (i, clip) in pl.clips.iter().enumerate() {
        let src = stream_dir.join(format!("{}.m2ts", clip.name));
        if !src.is_file() {
            let _ = std::fs::remove_dir_all(&parts_dir);
            return Err(format!("Clip file not found: {}", src.display()));
        }
        let in_s = clip.in_ticks as f64 / BD_TICKS_PER_SEC;
        let dur_s = clip.out_ticks.saturating_sub(clip.in_ticks) as f64 / BD_TICKS_PER_SEC;
        if dur_s <= 0.0 {
            continue;
        }
        let part = parts_dir.join(format!("part_{:03}.m2ts", i));
        let args: Vec<String> = vec![
            ff.to_string_lossy().into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-ss".into(),
            format!("{in_s:.6}"),
            "-i".into(),
            src.display().to_string(),
            "-t".into(),
            format!("{dur_s:.6}"),
            "-c".into(),
            "copy".into(),
            part.display().to_string(),
        ];
        let (ok, _o, _e) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
        if !ok || std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0) == 0 {
            let _ = std::fs::remove_dir_all(&parts_dir);
            return Err(format!("Clip extraction failed for {}", src.display()));
        }
        // The list lives in the same directory as the parts: bare file names keep it portable.
        list.push_str(&format!("file '{}'\n", part.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()));
    }
    if list.is_empty() {
        let _ = std::fs::remove_dir_all(&parts_dir);
        return Err(format!("Playlist {:05} references no clips", pl.number));
    }
    let list_path = parts_dir.join("list.txt");
    std::fs::write(&list_path, list).map_err(|e| format!("Cannot write concat list: {}", e))?;
    let mut args: Vec<String> = vec![
        ff.to_string_lossy().into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_path.display().to_string(),
    ];
    if let Some(cp) = chapters {
        args.extend(["-i".into(), cp.display().to_string()]);
        args.extend(["-map".into(), "0".into()]);
        args.extend(["-map_chapters".into(), "1".into()]);
    } else {
        args.extend(["-map".into(), "0".into()]);
    }
    args.extend(["-c".into(), "copy".into()]);
    args.push(work.display().to_string());
    let (ok, _o, _e) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
    let _ = std::fs::remove_dir_all(&parts_dir);
    if !ok {
        return Err(format!("Clip concatenation failed for playlist {:05}", pl.number));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ------------------------------------------------------------ MPLS synthesis
    // Mirrors tools/gen_bd_fixture.py: the byte layout libbluray's mpls_parse.c accepts.

    fn synth_play_item(clip_id: &str, in_ticks: u32, out_ticks: u32) -> Vec<u8> {
        let mut body: Vec<u8> = Vec::new();
        // Clip name: 5 bytes, NUL padded.
        let mut name = [0u8; 5];
        for (i, b) in clip_id.bytes().take(5).enumerate() {
            name[i] = b;
        }
        body.extend_from_slice(&name);
        body.extend_from_slice(b"M2TS"); // codec identifier
        body.extend_from_slice(&[0x00, 0x01]); // 11 reserved + multi-angle 0 + connection condition 0x01
        body.push(0); // RefToSTCId
        body.extend_from_slice(&in_ticks.to_be_bytes());
        body.extend_from_slice(&out_ticks.to_be_bytes());
        body.extend_from_slice(&[0u8; 8]); // UO mask
        body.push(0); // random access flag + reserved
        body.extend_from_slice(&[0, 0]); // still mode + reserved
        // STN table: length 14 + 14 bytes.
        let stn = [0u8; 14];
        body.extend_from_slice(&((stn.len() as u16).to_be_bytes()));
        body.extend_from_slice(&stn);
        let mut item = (body.len() as u16).to_be_bytes().to_vec();
        item.extend_from_slice(&body);
        item
    }

    fn synth_mpls(clip_id: &str, duration_s: f64, marks: &[(u32, u32)]) -> Vec<u8> {
        let ticks = (duration_s * BD_TICKS_PER_SEC) as u32;
        let mut pl: Vec<u8> = Vec::new();
        pl.extend_from_slice(&[0, 0]); // reserved
        pl.extend_from_slice(&1u16.to_be_bytes()); // number of play items
        pl.extend_from_slice(&0u16.to_be_bytes()); // number of subpaths
        pl.extend_from_slice(&synth_play_item(clip_id, 0, ticks));
        let mut pm: Vec<u8> = Vec::new();
        pm.extend_from_slice(&(marks.len() as u16).to_be_bytes());
        for (pi, ts) in marks {
            pm.extend_from_slice(&[0, 1]); // reserved + mark type (entry)
            pm.extend_from_slice(&(*pi as u16).to_be_bytes());
            pm.extend_from_slice(&ts.to_be_bytes());
            pm.extend_from_slice(&0xFFFFu16.to_be_bytes()); // entry ES PID
            pm.extend_from_slice(&0u32.to_be_bytes()); // duration
        }
        let pl_start = 96usize;
        let pm_start = pl_start + 4 + pl.len();
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(b"MPLS");
        data.extend_from_slice(b"0200");
        data.extend_from_slice(&(pl_start as u32).to_be_bytes());
        data.extend_from_slice(&(pm_start as u32).to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes()); // extension data
        data.extend_from_slice(&[0u8; 20]);
        // AppInfoPlayList: length 14 + 14 bytes of fields.
        data.extend_from_slice(&14u32.to_be_bytes());
        data.extend_from_slice(&[0, 1]); // reserved + playback type (standard)
        data.extend_from_slice(&0u16.to_be_bytes()); // playback count
        data.extend_from_slice(&[0u8; 8]); // UO mask
        data.extend_from_slice(&0u16.to_be_bytes()); // misc flags
        data.resize(pl_start, 0);
        data.extend_from_slice(&(pl.len() as u32).to_be_bytes());
        data.extend_from_slice(&pl);
        data.extend_from_slice(&(pm.len() as u32).to_be_bytes());
        data.extend_from_slice(&pm);
        data
    }

    fn write_bd_skeleton(root: &Path) {
        for d in ["BDMV/PLAYLIST", "BDMV/CLIPINF", "BDMV/STREAM"] {
            std::fs::create_dir_all(root.join(d)).ok();
        }
        // index.bdmv: signature + version + index address (content is not parsed here).
        let mut idx: Vec<u8> = Vec::new();
        idx.extend_from_slice(b"INDX");
        idx.extend_from_slice(b"0200");
        idx.extend_from_slice(&80u32.to_be_bytes());
        idx.extend_from_slice(&0u32.to_be_bytes());
        idx.resize(40, 0);
        idx.extend_from_slice(&34u32.to_be_bytes());
        idx.extend_from_slice(&[0x40, 0x44]);
        idx.extend_from_slice(&[0u8; 32]);
        idx.resize(80, 0);
        idx.extend_from_slice(&40u32.to_be_bytes()); // index body length
        idx.extend_from_slice(&[0u8; 40]); // first_play + top_menu + num_titles + title
        std::fs::write(root.join("BDMV").join("index.bdmv"), idx).unwrap();
        // MovieObject.bdmv: required for bd_open.
        let mut mobj: Vec<u8> = Vec::new();
        mobj.extend_from_slice(b"MOBJ");
        mobj.extend_from_slice(b"0200");
        mobj.extend_from_slice(&0u32.to_be_bytes());
        mobj.resize(40, 0);
        mobj.extend_from_slice(&8u32.to_be_bytes()); // body length
        mobj.extend_from_slice(&[0u8; 4]); // reserved
        mobj.extend_from_slice(&1u16.to_be_bytes()); // num titles
        mobj.extend_from_slice(&[0u8; 4]); // flags + num_cmds 0
        std::fs::write(root.join("BDMV").join("MovieObject.bdmv"), mobj).unwrap();
    }

    // ------------------------------------------------------------ detection

    #[test]
    fn detect_bluray_root_recognizes_bd_root_and_bdmv_subfolder() {
        let dir = crate::test_utils::test_dir().join("bd_detect");
        let _ = std::fs::remove_dir_all(&dir);
        // Root folder containing BDMV/index.bdmv.
        let root = dir.join("Movie_Name");
        write_bd_skeleton(&root);
        assert_eq!(detect_bluray_root(&root), Some(root.clone()));
        // The BDMV folder itself normalizes to its parent.
        assert_eq!(detect_bluray_root(&root.join("BDMV")), Some(root.clone()));
        // Case-insensitive BDMV matching.
        let lower = dir.join("lowercase_bd");
        write_bd_skeleton(&lower);
        let bdmv = lower.join("BDMV");
        let renamed = dir.join("lowercase_bd").join("bdmv");
        std::fs::rename(&bdmv, &renamed).ok();
        assert_eq!(detect_bluray_root(&renamed), Some(lower.clone()));
    }

    #[test]
    fn detect_bluray_root_rejects_non_bd_directories_and_files() {
        let dir = crate::test_utils::test_dir().join("bd_detect_neg");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("plain")).unwrap();
        std::fs::create_dir_all(dir.join("empty_bdmv")).unwrap();
        assert_eq!(detect_bluray_root(&dir.join("plain")), None);
        assert_eq!(detect_bluray_root(&dir.join("empty_bdmv")), None);
        assert_eq!(detect_bluray_root(&dir), None);
        // A file is never a BD root.
        let f = dir.join("plain").join("x.txt");
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(detect_bluray_root(&f), None);
    }

    // ------------------------------------------------------------ MPLS parsing

    #[test]
    fn parse_mpls_extracts_duration_clips_and_chapter_marks() {
        let bytes = synth_mpls("00888", 320.0, &[(0, 0), (0, 60 * 45000), (0, 240 * 45000)]);
        let (clips, ticks, marks) = parse_mpls(&bytes).expect("synthetic MPLS must parse");
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].name, "00888");
        assert_eq!(clips[0].in_ticks, 0);
        assert_eq!(clips[0].out_ticks, 320 * 45000);
        assert_eq!(ticks, 320 * 45000);
        assert_eq!(marks.len(), 3);
        assert!((marks[0].time_secs - 0.0).abs() < 0.001);
        assert!((marks[1].time_secs - 60.0).abs() < 0.001);
        assert!((marks[2].time_secs - 240.0).abs() < 0.001);
        assert!(marks[0].play_item_ref == 0);
    }

    #[test]
    fn parse_mpls_rejects_garbage() {
        assert!(parse_mpls(b"not an mpls file at all!!").is_none());
        assert!(parse_mpls(&[]).is_none());
    }

    #[test]
    fn list_playlists_finds_and_numbers_mpls_files() {
        let dir = crate::test_utils::test_dir().join("bd_list");
        let _ = std::fs::remove_dir_all(&dir);
        write_bd_skeleton(&dir);
        let pl_dir = dir.join("BDMV").join("PLAYLIST");
        std::fs::write(pl_dir.join("00888.mpls"), synth_mpls("00888", 320.0, &[])).unwrap();
        std::fs::write(pl_dir.join("00000.mpls"), synth_mpls("00000", 200.0, &[])).unwrap();
        std::fs::write(pl_dir.join("readme.txt"), b"ignore me").unwrap();
        let list = list_playlists(&dir);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].number, 0); // sorted by number
        assert_eq!(list[0].file_name, "00000.mpls");
        assert_eq!(list[1].number, 888);
        assert!((list[1].duration_secs - 320.0).abs() < 0.01);
    }

    // ------------------------------------------------------------ selection

    #[test]
    fn select_playlist_picks_longest_and_honors_override() {
        let playlists = vec![
            BdPlaylist { number: 0, duration_secs: 200.0, file_name: "00000.mpls".into(), marks: vec![], clips: vec![], richness: None },
            BdPlaylist { number: 888, duration_secs: 320.0, file_name: "00888.mpls".into(), marks: vec![], clips: vec![], richness: None },
            BdPlaylist { number: 1234, duration_secs: 5.0, file_name: "01234.mpls".into(), marks: vec![], clips: vec![], richness: None },
        ];
        // No richness probed anywhere: auto falls back to the longest.
        assert_eq!(select_playlist(&playlists, None).map(|p| p.number), Some(888));
        // Explicit override wins over the longest.
        assert_eq!(select_playlist(&playlists, Some(0)).map(|p| p.number), Some(0));
        assert_eq!(select_playlist(&playlists, Some(1234)).map(|p| p.number), Some(1234));
        // Unknown override: None.
        assert_eq!(select_playlist(&playlists, Some(9999)), None);
        // Tie: lowest number wins (deterministic).
        let tie = vec![
            BdPlaylist { number: 7, duration_secs: 100.0, file_name: "00007.mpls".into(), marks: vec![], clips: vec![], richness: None },
            BdPlaylist { number: 3, duration_secs: 100.0, file_name: "00003.mpls".into(), marks: vec![], clips: vec![], richness: None },
        ];
        assert_eq!(select_playlist(&tie, None).map(|p| p.number), Some(3));
        assert_eq!(select_playlist(&[], None), None);
    }

    #[test]
    fn select_playlist_prefers_richest_candidate_over_longest() {
        // The background loop is longest but track-poor; the movie is richer. Auto must pick
        // the movie, not the longest playlist.
        let bg = BdPlaylist { number: 20, duration_secs: (4 * 3600 + 33 * 60) as f64, file_name: "00020.mpls".into(), marks: vec![], clips: vec![], richness: Some((1, 0)) };
        let movie = BdPlaylist { number: 800, duration_secs: (2 * 3600 + 25 * 60) as f64, file_name: "00800.mpls".into(), marks: vec![], clips: vec![], richness: Some((7, 14)) };
        let extra = BdPlaylist { number: 300, duration_secs: 300.0, file_name: "00300.mpls".into(), marks: vec![], clips: vec![], richness: None };
        let playlists = vec![bg.clone(), movie.clone(), extra.clone()];
        assert_eq!(select_playlist(&playlists, None).map(|p| p.number), Some(800));
        // A probed candidate beats an unprobed one even when the unprobed one is longest.
        let mut unprobed_long = bg.clone();
        unprobed_long.richness = None;
        unprobed_long.duration_secs = (9 * 3600) as f64;
        assert_eq!(select_playlist(&vec![unprobed_long, movie.clone()], None).map(|p| p.number), Some(800));
        // Explicit override still wins over the richest.
        assert_eq!(select_playlist(&playlists, Some(20)).map(|p| p.number), Some(20));
    }

    #[test]
    fn rank_playlists_puts_richest_long_candidates_on_top() {
        let movie = BdPlaylist { number: 800, duration_secs: 8700.0, file_name: "00800.mpls".into(), marks: vec![], clips: vec![], richness: Some((7, 14)) };
        let bg = BdPlaylist { number: 20, duration_secs: 16396.0, file_name: "00020.mpls".into(), marks: vec![], clips: vec![], richness: Some((1, 0)) };
        let short = BdPlaylist { number: 300, duration_secs: 300.0, file_name: "00300.mpls".into(), marks: vec![], clips: vec![], richness: None };
        let tiny = BdPlaylist { number: 1, duration_secs: 1.0, file_name: "00001.mpls".into(), marks: vec![], clips: vec![], richness: None };
        // Input in numerical order; output must lead with the rich movie, then the poor long
        // background, then the short extras by number.
        let ranked = rank_playlists(&vec![tiny.clone(), short.clone(), bg.clone(), movie.clone()]);
        let numbers: Vec<u32> = ranked.iter().map(|p| p.number).collect();
        assert_eq!(numbers, vec![800, 20, 1, 300]);
    }

    #[test]
    fn parse_stn_languages_extracts_audio_and_subtitle_codes() {
        // STN entry: [sid 2B][0x15 attr][language 4B][pad]. The audio language carries a leading
        // marker byte ('a'+"eng"); subtitles are null-terminated ("eng\0").
        let mut bytes: Vec<u8> = vec![0x00; 16];
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x11, 0x00, 0x15, 0x83, 0x61, 0x65, 0x6e, 0x67, 0x30, 0x30]);
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x11, 0x03, 0x15, 0x86, 0x61, 0x66, 0x72, 0x61, 0x30, 0x30]);
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x12, 0xa0, 0x15, 0x90, 0x65, 0x6e, 0x67, 0x00, 0x30, 0x30]);
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x12, 0xa2, 0x15, 0x90, 0x7a, 0x68, 0x6f, 0x00, 0x30, 0x30]);
        let map = parse_stn_languages(&bytes);
        assert_eq!(map.get(&0x1100).map(String::as_str), Some("eng"));
        assert_eq!(map.get(&0x1103).map(String::as_str), Some("fra"));
        assert_eq!(map.get(&0x12a0).map(String::as_str), Some("eng"));
        assert_eq!(map.get(&0x12a2).map(String::as_str), Some("zho"));
        // A sid-looking byte whose language field lacks three letters is ignored.
        let noise = vec![0x11, 0x26, 0x15, 0x83, 0x21, 0x2e, 0x2e, 0x2e];
        assert!(parse_stn_languages(&noise).is_empty());
    }

    #[test]
    fn probe_stream_ids_parses_hex_ids_in_stream_order() {
        let json = r#"{"streams":[
            {"codec_type":"video","id":"0x1011"},
            {"codec_type":"audio","id":"0x1100"},
            {"codec_type":"audio","id":"0x1100"},
            {"codec_type":"subtitle","id":"0x12a0"},
            {"codec_type":"audio","id":"bogus"}
        ]}"#;
        let ids = probe_stream_ids(json);
        // Video is skipped; audio/subtitle ids keep their order; an unparseable id becomes u16::MAX.
        assert_eq!(ids, vec![0x1100, 0x1100, 0x12a0, u16::MAX]);
    }

    // ------------------------------------------------------------ arguments / naming

    #[test]
    fn input_args_build_playlist_flag_and_bluray_url() {
        let root = Path::new("G:/movies/Movie_Name");
        let a = input_args(root, Some(888));
        assert_eq!(a, vec!["-playlist".to_string(), "888".to_string(), "-i".to_string(), "bluray:G:/movies/Movie_Name".to_string()]);
        // No override: only the -i URL (ffmpeg auto-selects the longest).
        let b = input_args(root, None);
        assert_eq!(b, vec!["-i".to_string(), "bluray:G:/movies/Movie_Name".to_string()]);
        assert_eq!(bd_input_url(Path::new(r"G:\bd\X")), "bluray:G:\\bd\\X");
    }

    #[test]
    fn extraction_args_contain_selection_mapping_and_work_file() {
        let root = Path::new("G:/bd/TEST_MOVIE");
        let work = Path::new("G:/out/.av1_bd_TEST_MOVIE.mkv");
        let a = extraction_args(root, 888, None, work, &[], &[]);
        let joined = a.join(" ");
        assert!(joined.contains("-playlist 888"), "missing playlist flag: {joined}");
        assert!(joined.contains("bluray:G:/bd/TEST_MOVIE"), "missing bluray url: {joined}");
        assert!(joined.contains("-map 0"), "missing stream mapping: {joined}");
        assert!(joined.ends_with(&work.display().to_string()), "missing work file: {joined}");
        assert!(!joined.contains("-map_chapters"), "chapters mapped without a file: {joined}");
        // With chapters: the ffmetadata input + -map_chapters 1.
        let cp = Path::new("G:/out/.av1_bd_TEST_MOVIE.chapters.ffmetadata");
        let b = extraction_args(root, 888, Some(cp), work, &[], &[]);
        let jb = b.join(" ");
        assert!(jb.contains("-map_chapters 1"), "missing chapter mapping: {jb}");
        assert!(jb.contains(&cp.display().to_string()), "missing chapters input: {jb}");
    }

    #[test]
    fn extraction_args_writes_internal_track_languages() {
        let root = Path::new("G:/bd/TEST_MOVIE");
        let work = Path::new("G:/out/.av1_bd_TEST_MOVIE.mkv");
        let audio = vec!["eng".to_string(), "ita".to_string(), "und".to_string()];
        let subs = vec!["eng".to_string()];
        let a = extraction_args(root, 888, None, work, &audio, &subs);
        let joined = a.join(" ");
        assert!(joined.contains("-metadata:s:a:0 language=eng"), "audio 0 language: {joined}");
        assert!(joined.contains("-metadata:s:a:1 language=ita"), "audio 1 language: {joined}");
        // "und" carries no language and is skipped, leaving the stream indices intact.
        assert!(!joined.contains("-metadata:s:a:2"), "und audio skipped: {joined}");
        assert!(joined.contains("-metadata:s:s:0 language=eng"), "sub 0 language: {joined}");
    }

    #[test]
    fn output_stem_uses_the_bd_root_folder_name() {
        assert_eq!(output_stem(Path::new(r"G:\movies\Movie_Name")), "Movie_Name");
        assert_eq!(output_stem(Path::new("G:/movies/Movie_Name/")), "Movie_Name");
    }

    // ------------------------------------------------------------ chapters

    #[test]
    fn chapters_file_uses_the_verified_ffmetadata_format() {
        let dir = crate::test_utils::test_dir().join("bd_chapters");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let marks = vec![
            BdMark { play_item_ref: 0, time_secs: 0.0 },
            BdMark { play_item_ref: 0, time_secs: 60.0 },
            BdMark { play_item_ref: 0, time_secs: 240.0 },
        ];
        let path = dir.join("c.ffmetadata");
        write_chapters_file(&marks, 320.0, &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(";FFMETADATA1\n"), "missing magic: {text}");
        assert_eq!(text.matches("[CHAPTER]").count(), 3);
        assert!(text.contains("TIMEBASE=1/1000\nSTART=0\nEND=60000\n"), "bad chapter 1: {text}");
        assert!(text.contains("START=60000\nEND=240000\n"), "bad chapter 2: {text}");
        assert!(text.contains("START=240000\nEND=320000\n"), "bad last chapter: {text}");
        // Out-of-range / duplicate marks are collapsed.
        let marks2 = vec![
            BdMark { play_item_ref: 0, time_secs: 10.0 },
            BdMark { play_item_ref: 0, time_secs: 10.0 },
            BdMark { play_item_ref: 0, time_secs: 500.0 }, // beyond the duration
        ];
        let path2 = dir.join("c2.ffmetadata");
        write_chapters_file(&marks2, 100.0, &path2).unwrap();
        let text2 = std::fs::read_to_string(&path2).unwrap();
        assert_eq!(text2.matches("[CHAPTER]").count(), 1, "dedup/out-of-range handling: {text2}");
        assert!(text2.contains("START=10000\nEND=100000\n"), "bad chapter: {text2}");
    }

    // ------------------------------------------------------------ extras discovery

    #[test]
    fn discover_bd_extras_finds_sidecars_inside_and_beside_the_root() {
        let dir = crate::test_utils::test_dir().join("bd_extras");
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("Movie_Name");
        write_bd_skeleton(&root);
        // Inside the root.
        std::fs::write(root.join("Movie_Name.it.srt"), b"1\r\n00:00:01,000 --> 00:00:02,000\r\nhi\r\n").unwrap();
        std::fs::write(root.join("Movie_Name.eng.ac3"), vec![0u8; 2048]).unwrap();
        // Next to the root.
        std::fs::write(dir.join("Movie_Name.forced.srt"), b"1\r\n00:00:01,000 --> 00:00:02,000\r\nx\r\n").unwrap();
        std::fs::write(dir.join("Unrelated.txt"), b"x").unwrap();
        let (subs, auds) = discover_bd_extras(&root);
        let sub_names: Vec<String> = subs.iter().map(|s| s.file_name_lower()).collect();
        assert_eq!(sub_names.len(), 2, "subtitles: {sub_names:?}");
        assert!(sub_names.iter().any(|n| n == "movie_name.it.srt"));
        assert!(sub_names.iter().any(|n| n == "movie_name.forced.srt"));
        let aud_names: Vec<String> = auds.iter().map(|a| a.file_name_lower()).collect();
        assert_eq!(aud_names, vec!["movie_name.eng.ac3".to_string()]);
    }

    // ------------------------------------------------------------ E2E extraction

    /// Build a small but fully valid synthetic disc (two playlists, both above libbluray's
    /// 180 s title floor) and extract it through the real bluray: protocol.
    #[test]
    fn extract_playlist_produces_working_mkv_with_chapters() {
        let dir = crate::test_utils::test_dir().join("bd_e2e");
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("TEST_MOVIE");
        write_bd_skeleton(&root);
        let ff = crate::embed::ffmpeg_path();
        // Two clips: 00888 = main (200 s, 4 chapter marks), 00000 = bonus (185 s).
        for (name, secs) in [("00888", 200u32), ("00000", 185)] {
            let out = root.join("BDMV").join("STREAM").join(format!("{name}.m2ts"));
            let status = std::process::Command::new(&ff)
                .args([
                    "-hide_banner", "-loglevel", "error", "-y",
                    "-f", "lavfi", "-i", &format!("testsrc2=d={}:r=25:s=160x120", secs),
                    "-f", "lavfi", "-i", &format!("sine=f=440:d={}", secs),
                    "-c:v", "libx264", "-preset", "ultrafast", "-crf", "30", "-pix_fmt", "yuv420p",
                    "-c:a", "ac3", "-b:a", "128k", "-shortest",
                ])
                .arg(&out)
                .status();
            assert!(status.map(|s| s.success()).unwrap_or(false), "clip {name} generation failed");
            // CLPI: num_source_packets = filesize // 192 (libbluray bounds reads with it).
            let packets = (std::fs::metadata(&out).unwrap().len() / 192) as u32;
            let mut clpi: Vec<u8> = Vec::new();
            clpi.extend_from_slice(b"HDMV");
            clpi.extend_from_slice(b"0200");
            let addr_pos = clpi.len();
            clpi.extend_from_slice(&[0u8; 20]); // 5 addresses, patched below
            clpi.resize(40, 0);
            // ClipInfo
            clpi.extend_from_slice(&0u32.to_be_bytes()); // length (skipped)
            clpi.extend_from_slice(&0u16.to_be_bytes()); // reserved
            clpi.push(0); // clip stream type: main TS
            clpi.push(0); // application type
            clpi.extend_from_slice(&0u32.to_be_bytes()); // is_atc_delta
            clpi.extend_from_slice(&27_000_000u32.to_be_bytes()); // recording rate
            clpi.extend_from_slice(&packets.to_be_bytes()); // num_source_packets
            clpi.extend_from_slice(&[0u8; 128]); // reserved
            clpi.extend_from_slice(&5u16.to_be_bytes()); // TS type info length
            clpi.push(1); // validity
            clpi.extend_from_slice(b"BDAV");
            let seq_addr = clpi.len();
            // Sequence info
            clpi.extend_from_slice(&[0u8; 5]);
            clpi.push(1); // num_atc_seq
            clpi.extend_from_slice(&0u32.to_be_bytes());
            clpi.push(1); // num_stc_seq
            clpi.push(0); // offset_stc_id
            clpi.extend_from_slice(&0x100u16.to_be_bytes()); // pcr_pid
            clpi.extend_from_slice(&0u32.to_be_bytes()); // spn_stc_start
            clpi.extend_from_slice(&0u32.to_be_bytes()); // presentation start
            clpi.extend_from_slice(&((secs as u64 * 45000) as u32).to_be_bytes()); // end
            let prog_addr = clpi.len();
            // Program info: video (AVC) + audio (AC-3)
            clpi.extend_from_slice(&[0u8; 5]);
            clpi.push(1); // num_prog
            clpi.extend_from_slice(&0u32.to_be_bytes());
            clpi.extend_from_slice(&0u16.to_be_bytes()); // program_map_pid
            clpi.push(2); // num_streams
            clpi.push(0); // num_groups
            // stream attr: pid u16 + len u8 + payload 17 bytes
            clpi.extend_from_slice(&0x100u16.to_be_bytes());
            clpi.push(17);
            clpi.extend_from_slice(&[0x1B, 0x44, 0x20, 0x00, 0x00]);
            clpi.extend_from_slice(&[0u8; 12]);
            clpi.extend_from_slice(&0x101u16.to_be_bytes());
            clpi.push(17);
            clpi.extend_from_slice(&[0x80, 0x21]);
            clpi.extend_from_slice(b"ita");
            clpi.extend_from_slice(&[0u8; 12]);
            let cpi_addr = clpi.len();
            clpi.extend_from_slice(&0u32.to_be_bytes()); // CPI length 0 (no EP map)
            clpi[addr_pos..addr_pos + 20].copy_from_slice(&[
                (seq_addr as u32).to_be_bytes(),
                (prog_addr as u32).to_be_bytes(),
                (cpi_addr as u32).to_be_bytes(),
                0u32.to_be_bytes(),
                0u32.to_be_bytes(),
            ].concat());
            std::fs::write(root.join("BDMV").join("CLIPINF").join(format!("{name}.clpi")), clpi).unwrap();
        }
        // Playlists: 00888 (main, longest) with chapter marks, 00000 (bonus).
        std::fs::write(
            root.join("BDMV").join("PLAYLIST").join("00888.mpls"),
            synth_mpls("00888", 200.0, &[(0, 0), (0, 60 * 45000), (0, 120 * 45000)]),
        ).unwrap();
        std::fs::write(
            root.join("BDMV").join("PLAYLIST").join("00000.mpls"),
            synth_mpls("00000", 185.0, &[]),
        ).unwrap();

        let log = crate::ffmpeg::CmdLog::default();
        let output = dir.join("TEST_MOVIE.av1.mkv");

        // Auto-selection extracts the longest playlist (00888, 200 s) with chapters.
        let ext = extract_playlist(&root, None, &output.to_string_lossy(), &log, None, None)
            .expect("auto extraction must succeed");
        assert_eq!(ext.playlist.number, 888);
        assert!(ext.work.is_file());
        assert!(std::fs::metadata(&ext.work).unwrap().len() > 100_000);
        let chapters = ext.chapters.clone().expect("chapters file must exist");
        assert!(chapters.is_file());
        let ct = std::fs::read_to_string(&chapters).unwrap();
        assert_eq!(ct.matches("[CHAPTER]").count(), 3);
        // The working MKV carries the video + audio streams.
        let probe = crate::ffmpeg::probe_stream_info(&ext.work.to_string_lossy(), &log, None, None);
        let probe = probe.expect("working MKV must probe");
        assert_eq!(probe.codec, "h264");
        assert!((probe.duration - 200.0).abs() < 2.0, "duration {} ~= 200", probe.duration);
        assert!(!probe.audio_codecs.is_empty());
        std::fs::remove_file(&ext.work).ok();
        std::fs::remove_file(&chapters).ok();

        // Explicit override extracts the bonus playlist (00000, 185 s, no chapters).
        let ext2 = extract_playlist(&root, Some(0), &output.to_string_lossy(), &log, None, None)
            .expect("override extraction must succeed");
        assert_eq!(ext2.playlist.number, 0);
        assert!(ext2.work.is_file());
        let probe2 = crate::ffmpeg::probe_stream_info(&ext2.work.to_string_lossy(), &log, None, None)
            .expect("working MKV must probe");
        assert!((probe2.duration - 185.0).abs() < 2.0, "duration {} ~= 185", probe2.duration);
        std::fs::remove_file(&ext2.work).ok();

        // Unknown override: a clear error.
        let err = extract_playlist(&root, Some(4242), &output.to_string_lossy(), &log, None, None)
            .expect_err("unknown playlist must fail");
        assert!(err.contains("4242"), "error mentions the playlist: {err}");
    }

    #[test]
    fn playlist_size_bytes_sums_referenced_clip_files() {
        let dir = crate::test_utils::test_dir().join("bd_size");
        let _ = std::fs::remove_dir_all(&dir);
        write_bd_skeleton(&dir);
        let a = dir.join("BDMV").join("STREAM").join("00888.m2ts");
        std::fs::write(&a, vec![7u8; 1234]).unwrap();
        let b = dir.join("BDMV").join("STREAM").join("00000.m2ts");
        std::fs::write(&b, vec![7u8; 567]).unwrap();
        let pl = BdPlaylist {
            number: 888,
            duration_secs: 1.0,
            file_name: "00888.mpls".into(),
            marks: vec![],
            clips: vec![
                BdClip { name: "00888".into(), in_ticks: 0, out_ticks: 45000 },
                BdClip { name: "00000".into(), in_ticks: 0, out_ticks: 45000 },
                BdClip { name: "99999".into(), in_ticks: 0, out_ticks: 45000 }, // missing file
            ],
            richness: None,
        };
        assert_eq!(playlist_size_bytes(&dir, &pl), 1234 + 567);
    }
}