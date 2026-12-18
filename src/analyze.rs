// Scene detection + per-scene bitrate distribution (no re-encoding).

#[derive(Clone, Debug)]
pub struct Segment {
    pub start: f64,   // seconds
    pub end: f64,     // seconds
    pub duration: f64,
    pub size_bytes: u64,
    pub bitrate_bps: f64,  // bits/sec within this segment
}

impl std::fmt::Display for Segment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{:.3}s - {:.3}s] dur={:.2}s size={}B bitrate={}kbps", self.start, self.end, self.duration, self.size_bytes, (self.bitrate_bps / 1000.0) as u64)
    }
}

/// Detect scene change timestamps via ffmpeg's scene detector filter.
/// Returns a sorted list of boundary times (in seconds).
#[allow(dead_code)]
fn detect_scenes(input: &str) -> Vec<f64> {
    let ff = crate::embed::ffmpeg_path();
    let args: Vec<String> = vec![
        ff.to_string_lossy().to_string(),
        "-v".into(), "error".into(),
        "-i".into(), input.into(),
        "-vf".into(), "select='gt(scene,0.3)',showinfo".into(),
        "-vsync".into(), "0".into(),
        "-f".into(), "null".into(),
    ];
    let child = match crate::ffmpeg::spawn_cmd(&args, None) {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let out = child.wait_with_output().ok();
    let out = match out { Some(o) => o, None => return vec![] };
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    // showinfo lines look like: [INFO] ... pts_time=1.234567, n=..., scene_score=...
    let mut times: Vec<f64> = Vec::new();
    for line in stderr.lines() {
        if line.contains("pts_time=")
            && let Some(pos) = line.find("pts_time=")
                && let Ok(v) = line[pos + "pts_time=".len()..].trim().parse::<f64>() {
                    times.push(v);
                }
    }
    times.sort_by(f64::total_cmp);
    times
}

/// Get all video packets (pts_time + size) via ffprobe -show_packets in csv form.
/// csv instead of json: the json value tree of a multi-hour 4K source costs hundreds of
/// MB of small allocations before any parsing; csv lines parse into the same Vec at a
/// fraction of that (the line text itself is ~3x smaller than the json text).
/// Only the regression test uses this now: analyze() takes scene sizes from the
/// frame probe's pkt_size (same real compressed sizes, one full pass less).
#[allow(dead_code)]
pub fn get_video_packets(input: &str, log: &crate::ffmpeg::CmdLog, cancelled: Option<&std::sync::atomic::AtomicBool>, registry: Option<&crate::ffmpeg::ProcessRegistry>) -> Vec<(f64, u64)> {
    let ff = crate::embed::ffprobe_path();
    // Single ffprobe pass: this bundled ffprobe build has no -ss/-to, so the
    // packet demux cannot be segmented either.
    let args: Vec<String> = vec![
        ff.to_string_lossy().to_string(), "-v".into(), "error".into(),
        "-select_streams".into(), "v:0".into(),
        "-show_entries".into(), "packet=pts_time,size".into(), "-of".into(), "csv=p=0".into(), input.into(),
    ];
    crate::ffmpeg::set_proc_label("scene analysis");
    let (ok, out, _) = crate::ffmpeg::run_cmd_cancelled(&args, log, cancelled, registry, None);
    if !ok { return vec![]; }
    let mut pkts = Vec::with_capacity(out.len() / 24);
    for line in out.lines() {
        let mut fields = line.split(',');
        let pts = fields.next().and_then(|s| s.parse::<f64>().ok());
        let sz = fields.next().and_then(|s| s.parse::<u64>().ok());
        if let (Some(pt), Some(sz)) = (pts, sz) {
            pkts.push((pt, sz));
        }
    }
    pkts
}

/// A simple summary of the distribution for display (min/max/avg).
pub struct DistributionSummary {
    pub min_bitrate_bps: f64,
    pub max_bitrate_bps: f64,
    pub avg_bitrate_bps: f64,
    pub num_segments: usize,
}

impl DistributionSummary {
    pub fn from(segments: &[Segment]) -> Self {
        if segments.is_empty() {
            return Self { min_bitrate_bps: 0.0, max_bitrate_bps: 0.0, avg_bitrate_bps: 0.0, num_segments: 0 };
        }
        let bps: Vec<f64> = segments.iter().map(|s| s.bitrate_bps).collect();
        Self {
            min_bitrate_bps: *bps.iter().min_by(|a, b| a.total_cmp(b)).unwrap(),
            max_bitrate_bps: *bps.iter().max_by(|a, b| a.total_cmp(b)).unwrap(),
            avg_bitrate_bps: bps.iter().sum::<f64>() / bps.len() as f64,
            num_segments: segments.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    /// Regression test for filenames that carry an apostrophe inside a word, square brackets
    /// around a quality tag, and unquoted spaces (the common TV-rip title form). Before the
    /// lavfi `movie=` escaping was hardened, ffprobe failed to parse the filter graph on such
    /// names and returned zero frames, silently degrading the whole run to a single-file encode.
    #[test]
    fn scene_analysis_survives_apostrophe_and_brackets_in_filename() {
        let input = crate::test_utils::test_video();
        assert!(input.exists(), "test fixture missing");
        let dir = crate::test_utils::test_dir();
        let target = dir.join("Geronimo Stilton - 1x16 - Che Pasticcio L'amore! [WEBRip 1080p].mp4");
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::copy(&input, &target).expect("copy fixture to special-character name");
        let log: Arc<Mutex<crate::ffmpeg::LogStore>> = Arc::new(Mutex::new(crate::ffmpeg::LogStore::default()));
        let frames = crate::chunk_encode::probe_frames(&target.to_string_lossy(), &log, None, None);
        assert!(!frames.is_empty(), "no frames parsed for apostrophe+bracket filename (lavfi movie= parse failure)");
        let _ = std::fs::remove_file(&target);
    }
}
