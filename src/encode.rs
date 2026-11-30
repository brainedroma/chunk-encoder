// AV1 encoding with per-encoder option handling.

use std::fs;
use std::path::{Path, PathBuf};

/// Encode input to output using the given AV1 encoder at a target bitrate (bps).
/// Returns (success, stderr_tail).
pub fn encode_av1(input: &str, output: &str, encoder: &str, bitrate_bps: f64, log: &crate::ffmpeg::CmdLog) -> (bool, String) {
    let ff = crate::embed::ffmpeg_path();
    // Build encoder-specific preset options.
    let mut args: Vec<String> = vec![
        ff.to_string_lossy().to_string(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
        "-y".into(),
        "-i".into(), input.into(),
    ];
    args.push("-c:v".into());
    args.push(encoder.into());

    // Encoder-specific presets (safe defaults).
    match encoder {
        "libsvtav1" => {
            args.extend(["-preset".into(), "8".into()]);  // fast, good quality-per-time
        }
        "librav1e" => {
            // raV1e is CRF-based; use -b:v as a soft target plus a modest crf.
            args.extend(["-crf".into(), "32".into()]);
        }
        "libaom-av1" => {
            args.extend(["-preset".into(), "6".into()]);   // AOM preset 6 = medium speed
        }
        _ => {}
    }

    // Target bitrate (bits/sec). Works with CBR/VBR-capable encoders.
    args.push("-b:v".into());
    args.push(format!("{:.0}", bitrate_bps));

    // Force output to mp4 container for portability.
    args.push("-f".into());
    args.push("mp4".into());
    args.push(output.into());

    let (ok, _, err) = crate::ffmpeg::run_cmd(&args, log);
    (ok, err.chars().take(500).collect::<String>())
}

/// Pick a good default encoder: prefer GPU if available, else SVT-AV1.
pub fn default_encoder(available: &[String]) -> String {
    crate::config::default_encoder(available)
}
